//! A target that a batch missed gets a harness of its own.
//!
//! A hook-driver run MISSES a target when its verdict is constant, not_loaded, not_executed
//! or unknown. A missed candidate stays pending; when the best-ranked pending candidate is a
//! missed one `dla harness gen --next` gives a FOCUS harness (at most three targets, no
//! siblings, no fresh candidates); a candidate is settled as not reached only when two
//! different drivers missed it and one of the harnesses was focused.

use std::{fs, path::Path};

use assert_cmd::Command;
use serde_json::Value;

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

/// Six modules, each a module-level dict with a writer function.
fn project(dir: &Path) {
    write(dir, "shop/__init__.py", "");
    for i in 1..=6 {
        write(
            dir,
            &format!("shop/m{i}.py"),
            &format!("_d{i} = {{}}\n\n\ndef put_{i}(key):\n    _d{i}[key] = 1\n"),
        );
    }
}

struct Out {
    code: i32,
    json: Value,
    text: String,
}

struct Run {
    dir: tempfile::TempDir,
    run_dir: std::path::PathBuf,
}

fn command(project: &Path) -> Command {
    let mut c = Command::cargo_bin("dla").unwrap();
    c.arg("--project").arg(project);
    for var in [
        "DLA_RUN",
        "DLA_WORKER",
        "DLA_DEFAULT_BUDGET",
        "DLA_CONSENT_TIERS",
        "DLA_CONSENT_RAW_VALUES",
        "CLAUDE_SESSION_ID",
        "CLAUDE_CODE_SESSION_ID",
        "DLA_DATA_DIR",
    ] {
        c.env_remove(var);
    }
    c
}

impl Run {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path());
        let o = command(dir.path())
            .env("DLA_CONSENT_TIERS", "1,2,3")
            .args(["run", "init", "--session-id", "t", "--budget", "3h"])
            .output()
            .unwrap();
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(v["ok"], true, "{v}");
        let run_dir = dir.path().join(".dla").join(v["run_id"].as_str().unwrap());
        let r = Self { dir, run_dir };
        for a in [
            &["sweep", "--lang", "python"][..],
            &["census", "--lang", "python"][..],
            &["workload", "discover", "--lang", "python"][..],
        ] {
            r.ok(a);
        }
        r
    }

    fn run(&self, args: &[&str]) -> Out {
        let o = command(self.dir.path()).args(args).output().unwrap();
        let text = String::from_utf8(o.stdout).unwrap();
        Out {
            code: o.status.code().unwrap(),
            json: serde_json::from_str(&text).unwrap_or(Value::Null),
            text,
        }
    }

    fn ok(&self, args: &[&str]) -> Value {
        let o = self.run(args);
        assert_eq!(o.code, 0, "{args:?}: {}", o.text);
        o.json
    }

    fn list(&self) -> Vec<Value> {
        let o = command(self.dir.path())
            .args(["ledger", "list", "--all"])
            .output()
            .unwrap();
        String::from_utf8(o.stdout)
            .unwrap()
            .lines()
            .skip(1)
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn id_at(&self, site: &str) -> String {
        self.list()
            .iter()
            .find(|l| l["site"].as_str() == Some(site))
            .unwrap_or_else(|| panic!("no finding at {site}"))["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn driver(&self, h: &str) -> std::path::PathBuf {
        self.run_dir
            .join("harness")
            .join(h)
            .join("driver/dla_harness.py")
    }

    /// Fills the hooks: setup imports every module; the unit calls the writers of the first
    /// `reach` modules with a new key (none for 0); `tag` makes the driver text differ.
    fn fill(&self, h: &str, reach: u32, tag: &str) {
        let p = self.driver(h);
        let text = fs::read_to_string(&p).unwrap();
        let imports: String = (1..=6)
            .map(|i| format!("    from shop import m{i}\n    _state['m{i}'] = m{i}\n"))
            .collect();
        let calls: String = (1..=reach)
            .map(|i| format!("        _state['m{i}'].put_{i}(key)\n"))
            .collect();
        // One unit in sixteen reaches the targets: the growth is steady and the heap it leaves
        // stays under the floor below which a heap residual demands no capture (64 KiB).
        let unit = format!("    # {tag}\n    if i % 16 == 0:\n{calls}        pass");
        let text = text
            .replace(
                "    raise NotImplementedError(\"DLA-HOOK setup has not been filled in\")",
                imports.trim_end_matches('\n'),
            )
            .replace(
                "    raise NotImplementedError(\"DLA-HOOK unit has not been filled in\")",
                &unit,
            );
        fs::write(p, text).unwrap();
    }
}

/// The verdicts of the stored trend report (the command's output is bounded).
fn verdicts(r: &Run, t: &Value) -> Vec<(String, String)> {
    let stored: Value = serde_json::from_str(
        &fs::read_to_string(
            r.run_dir
                .join(format!("trend/{}.json", t["trend"].as_str().unwrap())),
        )
        .unwrap(),
    )
    .unwrap();
    stored["targets"]
        .as_array()
        .unwrap_or_else(|| panic!("no targets: {t}"))
        .iter()
        .map(|v| {
            (
                v["finding"].as_str().unwrap().to_owned(),
                v["verdict"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
fn a_missed_target_gets_a_focus_harness_and_is_given_up_only_by_the_rule() {
    let r = Run::new();
    let ids: Vec<String> = (1..=6)
        .map(|i| r.id_at(&format!("shop/m{i}.py:1")))
        .collect();

    // Batch 1 is broad: six targets (more than three), the unit reaches two of them.
    let gen1 = r.ok(&["harness", "gen", "--lang", "python", "--driver", "--next"]);
    let m1: Value = serde_json::from_str(
        &fs::read_to_string(r.run_dir.join("harness/H1/harness.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(m1["targets"].as_array().unwrap().len(), 6, "{m1}");
    assert!(m1.get("purpose").is_none(), "{m1}");
    assert!(gen1["summary"].get("focus").is_none(), "{gen1}");
    let block = fs::read_to_string(r.driver("H1")).unwrap();
    assert!(
        block.contains("# A target whose code does not run in this harness comes back in a small harness of its own"),
        "{block}"
    );
    r.fill("H1", 2, "first");
    let ran = r.ok(&["harness", "run", "H1", "--mode", "both"]);
    let s1 = ran["summary"]["series"][0].as_str().unwrap().to_owned();
    let trend = r.ok(&["trend", &s1]);
    let v = verdicts(&r, &trend);
    let grew: Vec<&String> = v
        .iter()
        .filter(|(_, x)| x == "grew")
        .map(|(f, _)| f)
        .collect();
    let missed: Vec<String> = v
        .iter()
        .filter(|(_, x)| x == "constant" || x == "not_loaded")
        .map(|(f, _)| f.clone())
        .collect();
    assert_eq!((grew.len(), missed.len()), (2, 4), "{trend}");
    // `trend` names the missed targets and the batch command first.
    let first = trend["next"][0].as_str().unwrap();
    assert!(
        first.starts_with("H1 missed 4 target(s): ")
            && first.contains("dla harness gen --lang python --driver --next"),
        "{first}"
    );
    for f in &missed {
        assert!(first.contains(f.as_str()), "{first}");
    }

    // The missed ones are pending and missed; the queue's next batch is a focus batch.
    let st = r.ok(&["run", "status"]);
    assert_eq!(st["queue"]["python"]["focus"], true, "{st}");
    // (the status output is bounded: the full batch is in the unit tests of the queue)
    assert!(
        missed.contains(
            &st["queue"]["python"]["next"][0]
                .as_str()
                .unwrap()
                .to_owned()
        ),
        "{st}"
    );
    let row = r
        .list()
        .into_iter()
        .find(|l| l["id"] == missed[0].as_str())
        .unwrap();
    assert_eq!(row["queue"], "pending", "{row}");
    assert!(
        row["missed_in"].as_str().unwrap().starts_with("H1 "),
        "{row}"
    );
    assert!(
        row["focus"].as_str().unwrap().starts_with("pending"),
        "{row}"
    );

    // A missed candidate cannot be closed as not exercised: the fix names the focus batch.
    let o = r.run(&[
        "ledger",
        "resolve",
        &missed[0],
        "--as",
        "suspected_static_only",
        "--reason",
        "not_exercised",
        "--remedy",
        "x",
    ]);
    assert_ne!(o.code, 0, "{}", o.text);
    assert_eq!(o.json["error"]["code"], "target-pending", "{}", o.text);
    let fix = o.json["error"]["fix"].as_str().unwrap();
    assert!(
        fix.contains("dla harness gen --lang python --driver --next")
            && fix.contains("focus batch")
            && fix.contains("--runtime python (that closes the queue of python only)"),
        "{fix}"
    );
    // CHANGED ON PURPOSE (round AD): `env_unavailable` on a finding used to be accepted with
    // nothing behind it. It is now accepted only after a run of a harness that declared the
    // finding failed (see `env_unavailable_needs_a_failed_run`). H1 ran and read the target
    // constant, so the close is refused and says so; the target stays pending. The promise this
    // step pins is still that a missed target is given up only by a rule, not by a word.
    let o = r.run(&[
        "ledger",
        "resolve",
        &missed[3],
        "--as",
        "unresolved",
        "--reason",
        "env_unavailable",
        "--remedy",
        "needs a container",
    ]);
    assert_ne!(o.code, 0, "{}", o.text);
    assert_eq!(o.json["error"]["code"], "env-not-shown", "{}", o.text);
    assert!(
        o.json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("H1 ran and recorded no failure"),
        "{}",
        o.text
    );

    // --next gives a focus harness: three targets of the four missed ones left, no fresh.
    let gen2 = r.ok(&[
        "harness", "gen", "--lang", "python", "--driver", "--next", "8",
    ]);
    let s = &gen2["summary"];
    let t2: Vec<String> = s["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["finding"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(t2.len(), 3, "{gen2}");
    assert!(t2.iter().all(|f| missed.contains(f)), "{t2:?} {missed:?}");
    assert!(s["focus"].as_str().unwrap().contains("focus batch"), "{s}");
    assert!(s["focus"].as_str().unwrap().contains("capped at 3"), "{s}");
    let m: Value = serde_json::from_str(
        &fs::read_to_string(r.run_dir.join("harness/H2/harness.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(m["purpose"], "focus", "{m}");
    assert!(r.run_dir.join("harness/H2/focus.json").is_file());
    let block = fs::read_to_string(r.driver("H2")).unwrap();
    for needle in [
        "# Focus harness: these targets were declared in an earlier harness and their code did not run there. This harness exists for them alone.",
        "Call the writer function of each (named below) with a new key per unit.",
        "dla ledger resolve <F> --as unresolved --reason env_unavailable",
        "env_unavailable on a finding is accepted only after a run of a harness that declared it failed",
        "Build both ends of a connection in the driver the way the project's own tests do.",
        &format!("#   {} was declared in H1 and read", t2[0]),
    ] {
        assert!(block.contains(needle), "{needle}\n{block}");
    }
    assert!(!block.contains("A target whose code does not run in this harness comes back"));
    // Round AD: the old sentence that sent a target "that needs a peer" to env_unavailable is gone.
    // Round AE: the `Ways out:` line of every block names "a peer that goes away" as one way to
    // end an object's life, so that line is left out of this check; no other line may say it.
    assert!(
        block
            .lines()
            .filter(|l| !l.contains("Ways out:"))
            .all(|l| !l.contains("a peer")),
        "{block}"
    );
    assert!(
        block.contains("Ways out: a unit covers the life"),
        "{block}"
    );
    let _ = &ids;

    // The focus harness misses again with another driver: one focused harness and two
    // different drivers settle the three as not reached.
    r.fill("H2", 0, "second");
    let ran = r.ok(&["harness", "run", "H2", "--mode", "both"]);
    let s2 = ran["summary"]["series"][0].as_str().unwrap().to_owned();
    let trend = r.ok(&["trend", &s2]);
    assert!(
        verdicts(&r, &trend).iter().all(|(_, x)| x != "grew"),
        "{trend}"
    );
    let rows = r.list();
    for f in &t2 {
        let row = rows.iter().find(|l| l["id"] == f.as_str()).unwrap();
        assert_eq!(row["queue"], "settled", "{row}");
        assert_eq!(row["settled_by"], "not_reached", "{row}");
    }
    // The fourth missed target was not closed (env_unavailable was refused above): it is the one
    // still pending.
    let st = r.ok(&["run", "status"]);
    assert_eq!(st["queue"]["python"]["pending"], 1, "{st}");
    let out = r.ok(&["ledger", "close-rest"]);
    assert!(out["closed"].as_u64().unwrap() >= 3, "{out}");
    let md =
        String::from_utf8(command(r.dir.path()).arg("report").output().unwrap().stdout).unwrap();
    assert!(
        md.contains("grew 2") && md.contains("not reached 3"),
        "{md}"
    );
}

/// A target whose probe read nothing (`not_wired`) is not a miss: the refusal, the list entry
/// and the next batch say "not measured: the probe was never wired" and name the fix, and the
/// target is never counted as "not reached".
#[test]
fn a_not_wired_target_is_told_to_track_its_object_and_is_not_a_miss() {
    let r = Run::new();
    let ids: Vec<String> = (1..=6)
        .map(|i| r.id_at(&format!("shop/m{i}.py:1")))
        .collect();
    r.ok(&["harness", "gen", "--lang", "python", "--driver", "--next"]);
    r.fill("H1", 2, "first");
    let ran = r.ok(&["harness", "run", "H1", "--mode", "both"]);
    let s1 = ran["summary"]["series"][0].as_str().unwrap().to_owned();
    let trend = r.ok(&["trend", &s1]);
    let v = verdicts(&r, &trend);
    let wired_off = v
        .iter()
        .find(|(_, x)| x == "constant" || x == "not_loaded")
        .map(|(f, _)| f.clone())
        .unwrap();
    // The stored report says what a Go field probe with no tracked object says.
    let path = r
        .run_dir
        .join(format!("trend/{}.json", trend["trend"].as_str().unwrap()));
    let mut stored: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    for t in stored["targets"].as_array_mut().unwrap() {
        if t["finding"] == wired_off.as_str() {
            t["verdict"] = "not_wired".into();
            t["detail"] = "probe P1 (shop.m.C.f) was never wired: no tracked object of type C: call dlaTrack(<your C>) in setup".into();
        }
    }
    fs::write(&path, serde_json::to_string(&stored).unwrap()).unwrap();

    let row = r
        .list()
        .into_iter()
        .find(|l| l["id"] == wired_off.as_str())
        .unwrap();
    assert_eq!(row["queue"], "pending", "{row}");
    assert!(row.get("missed_in").is_none(), "{row}");
    let wiring = row["wiring"].as_str().unwrap();
    assert!(
        wiring.contains("not measured") && wiring.contains("dlaTrack"),
        "{row}"
    );
    // The same reading from a tracked field with no size is not a dlaTrack fix.
    let set_detail = |d: &str| {
        let mut stored: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        for t in stored["targets"].as_array_mut().unwrap() {
            if t["finding"] == wired_off.as_str() {
                t["detail"] = d.into();
            }
        }
        fs::write(&path, serde_json::to_string(&stored).unwrap()).unwrap();
    };
    let untracked = "probe P1 (shop.m.C.f) was never wired: no tracked object of type C: call dlaTrack(<your C>) in setup";
    set_detail("probe P1 (shop.m.C.f) could not read the field (type M has no length)");
    let row = r
        .list()
        .into_iter()
        .find(|l| l["id"] == wired_off.as_str())
        .unwrap();
    let wiring = row["wiring"].as_str().unwrap();
    assert!(
        wiring.contains("cannot read a size") && !wiring.contains("dlaTrack"),
        "{row}"
    );
    let o = r.run(&[
        "ledger",
        "resolve",
        &wired_off,
        "--as",
        "suspected_static_only",
        "--reason",
        "not_exercised",
        "--remedy",
        "x",
    ]);
    assert_eq!(o.json["error"]["code"], "target-pending", "{}", o.text);
    assert!(
        !o.text.contains("dlaTrack") && !o.text.contains("never wired"),
        "{}",
        o.text
    );
    assert!(
        o.text.contains("count column") && !o.text.contains("--mode both"),
        "{}",
        o.text
    );
    // A partial read: a cheaper driver may read all of it, so the fix is no other reading.
    set_detail("probe P1 (shop.m.C.f) partial read: the walk stopped at the deadline");
    let o = r.run(&[
        "ledger",
        "resolve",
        &wired_off,
        "--as",
        "suspected_static_only",
        "--reason",
        "not_exercised",
        "--remedy",
        "x",
    ]);
    assert_eq!(o.json["error"]["code"], "target-pending", "{}", o.text);
    assert!(
        o.text.contains("cheaper driver")
            && !o.text.contains("count column")
            && !o.text.contains("dlaTrack"),
        "{}",
        o.text
    );
    // A failed path: a driver that calls the code of the holder's writers, no other reading.
    set_detail("probe P1 (shop.m.C.f) attribute path failed at 'x': AttributeError");
    let o = r.run(&[
        "ledger",
        "resolve",
        &wired_off,
        "--as",
        "suspected_static_only",
        "--reason",
        "not_exercised",
        "--remedy",
        "x",
    ]);
    assert_eq!(o.json["error"]["code"], "target-pending", "{}", o.text);
    assert!(
        o.json["error"]["missing"]
            .as_str()
            .unwrap()
            .contains("a changed driver of")
            && o.text.contains("calls the code of the holder's writers")
            && !o.text.contains("count column")
            && !o.text.contains("dlaTrack"),
        "{}",
        o.text
    );
    // No reason recorded: the fix is the cause's own advice (read the limitations), the same
    // text the queue line and the view give; never another driver and never another reading.
    set_detail("probe P1 (shop.m.C.f) read nothing and no reason was recorded");
    let o = r.run(&[
        "ledger",
        "resolve",
        &wired_off,
        "--as",
        "suspected_static_only",
        "--reason",
        "not_exercised",
        "--remedy",
        "x",
    ]);
    assert_eq!(o.json["error"]["code"], "target-pending", "{}", o.text);
    assert!(
        o.text
            .contains("read the limitations of the run for why the probe read nothing")
            && !o.text.contains("count column")
            && !o.text.contains("dlaTrack"),
        "{}",
        o.text
    );
    // No live instance: the driver keeps one alive until the last checkpoint.
    set_detail("probe P1 (shop.m.C.f) found no live instance of shop.m.C");
    let o = r.run(&[
        "ledger",
        "resolve",
        &wired_off,
        "--as",
        "suspected_static_only",
        "--reason",
        "not_exercised",
        "--remedy",
        "x",
    ]);
    assert_eq!(o.json["error"]["code"], "target-pending", "{}", o.text);
    assert!(
        o.text
            .contains("an instance of its class kept alive until the last checkpoint")
            && !o.text.contains("dlaTrack"),
        "{}",
        o.text
    );
    set_detail(untracked);
    let o = r.run(&[
        "ledger",
        "resolve",
        &wired_off,
        "--as",
        "suspected_static_only",
        "--reason",
        "not_exercised",
        "--remedy",
        "x",
    ]);
    assert_ne!(o.code, 0, "{}", o.text);
    assert_eq!(o.json["error"]["code"], "target-pending", "{}", o.text);
    let msg = o.json["error"]["message"].as_str().unwrap();
    let fix = o.json["error"]["fix"].as_str().unwrap();
    assert!(
        msg.contains("not measured: the probe was never wired")
            && !msg.contains("did not reach it"),
        "{msg}"
    );
    assert!(
        fix.contains("dlaTrack") || o.text.contains("dlaTrack"),
        "{}",
        o.text
    );
    assert!(
        !o.text
            .contains("fill the hooks so each unit calls the writer"),
        "{}",
        o.text
    );
    // The close-rest list says the same for the pending target.
    let out = r.ok(&["ledger", "close-rest"]);
    let left = out["left"].to_string();
    assert!(
        left.contains("not measured: the probe was never wired") && left.contains("dlaTrack"),
        "{left}"
    );
    let _ = ids;
}

/// `env_unavailable` on a finding says the environment cannot run it. It is accepted only after
/// a run of a harness that declared the finding failed: with no harness, or one never run, or
/// one that ran clean, it is refused (`env-not-shown`) and the fix names the harness to run.
/// A blocker recorded on `intake.workload` and a run with no harness directory stay as they were.
#[test]
fn env_unavailable_needs_a_failed_run() {
    let close = |r: &Run, id: &str| {
        r.run(&[
            "ledger",
            "resolve",
            id,
            "--as",
            "unresolved",
            "--reason",
            "env_unavailable",
            "--remedy",
            "needs a container",
        ])
    };
    let r = Run::new();
    let id = r.id_at("shop/m3.py:1");

    // (v) A run with no harness directory (an attach run has none): accepted as before.
    let r5 = Run::new();
    let id5 = r5.id_at("shop/m3.py:1");
    let o = close(&r5, &id5);
    assert_eq!(o.code, 0, "{}", o.text);

    // (iv) A blocker recorded on intake.workload closes the queue of the runtime: accepted.
    let r4 = Run::new();
    let id4 = r4.id_at("shop/m3.py:1");
    r4.ok(&["harness", "gen", "--lang", "python", "--driver", "--next"]);
    r4.ok(&[
        "ledger",
        "resolve",
        "intake.workload",
        "--status",
        "unresolved",
        "--reason",
        "env_unavailable",
        "--remedy",
        "needs a database",
        "--runtime",
        "python",
    ]);
    let o = close(&r4, &id4);
    assert_eq!(o.code, 0, "{}", o.text);

    // H1 declares the six targets and misses four of them; H2 is the focus harness of three.
    r.ok(&["harness", "gen", "--lang", "python", "--driver", "--next"]);
    // The harness exists and was never run: refused, and it is the harness the fix names.
    let o = close(&r, &id);
    assert_eq!(o.json["error"]["code"], "env-not-shown", "{}", o.text);
    assert!(
        o.json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("H1 declared it and was never run"),
        "{}",
        o.text
    );
    r.fill("H1", 2, "first");
    let ran = r.ok(&["harness", "run", "H1", "--mode", "both"]);
    let s1 = ran["summary"]["series"][0].as_str().unwrap().to_owned();
    let trend = r.ok(&["trend", &s1]);
    let missed: Vec<String> = verdicts(&r, &trend)
        .into_iter()
        .filter(|(_, x)| x == "constant" || x == "not_loaded")
        .map(|(f, _)| f)
        .collect();
    assert!(missed.len() >= 3, "{trend}");
    let target = missed[0].clone();
    r.ok(&["harness", "gen", "--lang", "python", "--driver", "--next"]);
    // (i) H2 declares the target and its hooks are not filled in: refused, never run.
    let o = close(&r, &target);
    assert_eq!(o.json["error"]["code"], "env-not-shown", "{}", o.text);
    assert!(
        o.json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("H2 declared it and was never run"),
        "{}",
        o.text
    );
    // (vi) The fix names the harness to run and what a failed run does.
    let fix = o.json["error"]["fix"].as_str().unwrap();
    assert!(
        fix.contains("dla harness run H2 --mode both") && fix.contains("is accepted"),
        "{fix}"
    );

    // (ii) H2 ran and every exit was 0: nothing failed, still refused.
    r.fill("H2", 0, "second");
    r.ok(&["harness", "run", "H2", "--mode", "both"]);
    let o = close(&r, &target);
    assert_eq!(o.json["error"]["code"], "env-not-shown", "{}", o.text);
    assert!(
        o.json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("H2 ran and recorded no failure"),
        "{}",
        o.text
    );

    // (iii) The latest run record of H2 has only exits with a code other than 0: a run of a
    // harness that declared the target failed, so it is accepted.
    let rec = fs::read_dir(r.run_dir.join("harness/H2"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("run-") && n.ends_with(".json"))
        })
        .expect("a run record of H2");
    let mut doc: Value = serde_json::from_str(&fs::read_to_string(&rec).unwrap()).unwrap();
    let exits = doc["exits"].as_array_mut().expect("exits");
    assert!(!exits.is_empty(), "{doc}");
    for e in exits.iter_mut() {
        e["code"] = 1.into();
    }
    fs::write(&rec, serde_json::to_string(&doc).unwrap()).unwrap();
    let o = close(&r, &target);
    assert_eq!(o.code, 0, "{}", o.text);
    // A close with another blocker reason (and a missed candidate that no failed run backs) is
    // not touched by this rule: build_fails stays accepted, never refused as env-not-shown.
    let other = missed
        .iter()
        .find(|f| **f != target)
        .expect("a second missed target");
    let o = r.run(&[
        "ledger",
        "resolve",
        other,
        "--as",
        "unresolved",
        "--reason",
        "build_fails",
        "--remedy",
        "the project does not build",
    ]);
    assert_ne!(o.json["error"]["code"], "env-not-shown", "{}", o.text);
}

/// The other reasons that name a blocker are not touched by the `env_unavailable` rule: with a
/// harness that declared the finding and was never run, `env_unavailable` is refused and
/// `build_fails`, `tool_missing` and `privilege_declined` are accepted.
#[test]
fn the_other_blocker_reasons_are_still_accepted() {
    let r = Run::new();
    r.ok(&["harness", "gen", "--lang", "python", "--driver", "--next"]);
    let close = |site: &str, reason: &str| {
        let id = r.id_at(site);
        r.run(&[
            "ledger",
            "resolve",
            &id,
            "--as",
            "unresolved",
            "--reason",
            reason,
            "--remedy",
            "the project needs it",
        ])
    };
    let o = close("shop/m1.py:1", "env_unavailable");
    assert_eq!(o.json["error"]["code"], "env-not-shown", "{}", o.text);
    for (site, reason) in [
        ("shop/m2.py:1", "build_fails"),
        ("shop/m3.py:1", "tool_missing"),
        ("shop/m4.py:1", "privilege_declined"),
    ] {
        let o = close(site, reason);
        assert_eq!(o.code, 0, "{reason}: {}", o.text);
    }
}
