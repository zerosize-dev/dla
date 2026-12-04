//! The measurement queue, through the binary, on a small Python project: a cached function
//! keyed by its argument, a class-level dict with a writer and no remover, a dict with a
//! writer and a remover, and a candidate in a test file.
//!
//! A candidate ranked for measurement cannot be closed as not exercised until a workload
//! has reached it; `dla harness gen --driver --next` targets the next batch, `dla trend`
//! gives each target a verdict, and `dla ledger close-rest` closes what is left.

use std::{fs, path::Path};

use assert_cmd::Command;
use serde_json::Value;

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn project(dir: &Path) {
    write(dir, "shop/__init__.py", "");
    write(
        dir,
        "shop/cache.py",
        "import functools\n\n\n@functools.lru_cache(None)\ndef price_for(handler, key):\n    return (handler, key)\n",
    );
    write(
        dir,
        "shop/reg.py",
        "class Registry:\n    _by_key = {}\n\n    def put(self, key, value):\n        Registry._by_key[key] = value\n\n\nclass Bounded:\n    _recent = {}\n\n    def put(self, key, value):\n        Bounded._recent[key] = value\n        if len(Bounded._recent) > 10:\n            Bounded._recent.pop(next(iter(Bounded._recent)))\n",
    );
    write(
        dir,
        "tests/test_cache.py",
        "import functools\n\n\n@functools.lru_cache(None)\ndef helper(x):\n    return x\n",
    );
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
    /// Project, `run init` with `init_args`, consent, sweep, census and workload discovery.
    fn new(init_args: &[&str]) -> Self {
        Self::with_files(init_args, &[])
    }

    /// [`Run::new`] on the project with `extra` files added.
    fn with_files(init_args: &[&str], extra: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        project(dir.path());
        for (rel, text) in extra {
            write(dir.path(), rel, text);
        }
        let mut args = vec!["run", "init", "--session-id", "t"];
        args.extend_from_slice(init_args);
        let o = command(dir.path())
            .env("DLA_CONSENT_TIERS", "1,2,3")
            .args(&args)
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

    /// `ledger resolve F --as unresolved --reason r --remedy x`.
    fn close(&self, id: &str, reason: &str) -> Out {
        self.run(&[
            "ledger",
            "resolve",
            id,
            "--as",
            "unresolved",
            "--reason",
            reason,
            "--remedy",
            "x",
        ])
    }

    /// The lines of `dla ledger list --all`: the totals, then one object per finding.
    fn list(&self) -> (Value, Vec<Value>) {
        let o = command(self.dir.path())
            .args(["ledger", "list", "--all"])
            .output()
            .unwrap();
        assert!(o.status.success());
        let text = String::from_utf8(o.stdout).unwrap();
        let mut lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let totals = lines.remove(0);
        (totals, lines)
    }

    /// The markdown of `dla report`.
    fn report(&self) -> String {
        let o = command(self.dir.path()).arg("report").output().unwrap();
        String::from_utf8(o.stdout).unwrap()
    }

    fn id_at(&self, site: &str) -> String {
        let (_, lines) = self.list();
        lines
            .iter()
            .find(|l| l["site"].as_str() == Some(site))
            .unwrap_or_else(|| panic!("no finding at {site}: {lines:?}"))["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// The items of `gate check --final`, from the full file.
    fn missing(&self) -> Vec<Value> {
        let _ = self.run(&["gate", "check", "--final"]);
        let full: Value = serde_json::from_str(
            &fs::read_to_string(self.run_dir.join("gate/final.json")).unwrap(),
        )
        .unwrap();
        full["missing"].as_array().unwrap().clone()
    }

    fn driver(&self, h: &str) -> std::path::PathBuf {
        self.run_dir
            .join("harness")
            .join(h)
            .join("driver/dla_harness.py")
    }

    /// Fills the hooks: `setup` imports both modules, `unit` calls the cached function with
    /// a new key per unit and `extra` more.
    fn fill(&self, h: &str, extra: &str) {
        let p = self.driver(h);
        let text = fs::read_to_string(&p).unwrap();
        let text = text
            .replace(
                "    raise NotImplementedError(\"DLA-HOOK setup has not been filled in\")",
                "    from shop import cache, reg\n    _state['cache'] = cache\n    _state['reg'] = reg",
            )
            .replace(
                "    raise NotImplementedError(\"DLA-HOOK unit has not been filled in\")",
                &format!("    _state['cache'].price_for('h', key)\n{extra}"),
            );
        fs::write(p, text).unwrap();
    }
}

impl Run {
    /// Changes the driver without changing what it does.
    fn fill_more(&self, h: &str) {
        let p = self.driver(h);
        let text = fs::read_to_string(&p).unwrap();
        fs::write(
            &p,
            text.replace(
                "def unit(i, key):",
                "def unit(i, key):\n    # a second attempt",
            ),
        )
        .unwrap();
    }
}

const BATCH: &str = "dla harness gen --lang python --driver --next";
/// The project has test files, so the first step of its queue is the project's own tests in a
/// loop (nothing to write); the driver batch follows it.
const LOOP: &str = "dla harness gen --lang python --pytest";

#[test]
fn a_candidate_cannot_be_closed_unmeasured_and_the_gate_and_status_lead_with_the_queue() {
    let r = Run::new(&["--budget", "3h"]);
    let (totals, lines) = r.list();
    let order: Vec<&str> = lines.iter().map(|l| l["site"].as_str().unwrap()).collect();
    // Tier 1 (a DLA rule joined to the census entry) first, in ledger order; the dict with
    // a remover (tier 4) after them.
    assert_eq!(
        order,
        ["shop/cache.py:4", "shop/reg.py:2", "shop/reg.py:9"],
        "{lines:?}"
    );
    assert_eq!(lines[0]["tier"], 1);
    assert_eq!(lines[2]["tier"], 4);
    assert_eq!(lines[0]["rank"], 1);
    assert_eq!(lines[2]["rank"], 3);
    assert_eq!(lines[0]["queue"], "pending");
    assert_eq!(totals["totals"]["queue"]["python"]["pending"], 3);

    let bounded = r.id_at("shop/reg.py:9");
    for reason in ["not_exercised", "no_harness", "time_budget"] {
        let o = r.close(&bounded, reason);
        assert_ne!(o.code, 0, "{reason}: {}", o.text);
        assert_eq!(o.json["error"]["code"], "target-pending", "{}", o.text);
        let fix = o.json["error"]["fix"].as_str().unwrap();
        assert!(
            fix.starts_with(&format!(
                "First the project's own tests in a loop, nothing to write: {LOOP}, "
            )),
            "{fix}"
        );
        assert!(fix.contains(BATCH), "{fix}");
        assert!(fix.contains("dla trend S<n>"), "{fix}");
        assert!(fix.contains("dla ledger resolve intake.workload"), "{fix}");
        let msg = o.json["error"]["message"].as_str().unwrap();
        assert!(msg.contains("ranked 3 (tier 4)"), "{msg}");
        assert!(msg.contains("of 180 budget minutes remain"), "{msg}");
    }
    // A blocker reason is not refused.
    let ok = r.close(&bounded, "build_fails");
    assert_eq!(ok.code, 0, "{}", ok.text);

    // The status and the final gate lead with one queue item and say the batch command.
    let st = r.ok(&["run", "status"]);
    assert_eq!(st["blocking"][0]["kind"], "queue", "{st}");
    assert_eq!(st["next_command"], LOOP, "{st}");
    let q = &st["queue"]["python"];
    assert_eq!(q["open"], true, "{st}");
    assert_eq!(q["pending"], 2, "{st}");
    assert_eq!(q["next"].as_array().unwrap().len(), 2);
    let missing = r.missing();
    assert_eq!(missing[0]["kind"], "queue", "{missing:?}");
    assert!(
        missing[0]["description"]
            .as_str()
            .unwrap()
            .contains("candidate(s) of python are ranked for measurement and not targeted yet"),
        "{missing:?}"
    );
    assert!(missing[0]["fix"].as_str().unwrap().starts_with(LOOP));
    assert!(missing[0]["fix"].as_str().unwrap().contains(BATCH));
    // The item of a pending candidate carries the queue's own fix while the loop is the first
    // step: the loop, then the batch command, never the close.
    let item = missing.iter().find(|m| m["kind"] == "finding").unwrap();
    assert!(item["fix"].as_str().unwrap().starts_with(LOOP), "{item}");
    assert!(item["fix"].as_str().unwrap().contains(BATCH), "{item}");
    assert!(!item["fix"].as_str().unwrap().contains("ledger resolve"));
}

#[test]
fn a_workload_answer_that_is_not_a_blocker_leaves_the_queue_open() {
    let r = Run::new(&["--budget", "3h"]);
    let pending = r.id_at("shop/reg.py:9");
    // The exit the final gate used to print: not_exercised on intake.workload.
    r.ok(&[
        "ledger",
        "resolve",
        "intake.workload",
        "--status",
        "unresolved",
        "--reason",
        "not_exercised",
        "--remedy",
        "x",
    ]);
    let o = r.close(&pending, "not_exercised");
    assert_eq!(o.json["error"]["code"], "target-pending", "{}", o.text);
    assert_eq!(r.missing()[0]["kind"], "queue");
    // A blocker reason on intake.workload closes the queue of the runtime.
    r.ok(&[
        "ledger",
        "resolve",
        "intake.workload",
        "--status",
        "unresolved",
        "--reason",
        "build_fails",
        "--remedy",
        "the project does not build here",
    ]);
    let st = r.ok(&["run", "status"]);
    assert_eq!(st["queue"]["python"]["open"], false, "{st}");
    assert_eq!(st["queue"]["python"]["closed"], "blocked", "{st}");
    assert_ne!(r.missing()[0]["kind"], "queue");
    let o = r.close(&pending, "not_exercised");
    assert_eq!(o.code, 0, "{}", o.text);
}

#[test]
fn with_the_queue_off_everything_is_as_before() {
    let r = Run::new(&["--budget", "3h", "--queue", "off"]);
    let state = fs::read_to_string(r.run_dir.join("state.json")).unwrap();
    assert!(state.contains("\"queue\": false"), "{state}");
    let st = r.ok(&["run", "status"]);
    assert_eq!(st["queue"]["python"]["open"], false, "{st}");
    assert_eq!(st["queue"]["python"]["closed"], "off", "{st}");
    assert_ne!(st["blocking"][0]["kind"], "queue", "{st}");
    assert_eq!(st["next_command"], "dla gate check --final", "{st}");
    let missing = r.missing();
    assert!(missing.iter().all(|m| m["kind"] != "queue"), "{missing:?}");
    let item = missing.iter().find(|m| m["kind"] == "finding").unwrap();
    // The fix is the one this item always had: the harness step, then the blocker.
    assert!(
        item["fix"]
            .as_str()
            .unwrap()
            .starts_with("dla harness gen --lang python --driver, fill the DLA-HOOK bodies"),
        "{item}"
    );
    assert!(!item["fix"].as_str().unwrap().contains("--next"), "{item}");
    let bounded = r.id_at("shop/reg.py:9");
    // The refusals that were there before are the only ones: no harness was generated for
    // the entry points the discovery found.
    let o = r.close(&bounded, "not_exercised");
    assert_eq!(
        o.json["error"]["code"], "harness-not-generated",
        "{}",
        o.text
    );
    assert_eq!(r.close(&bounded, "build_fails").code, 0);
    assert!(
        r.report().contains(
            "\nQueue: off: candidates the workloads did not reach were closed without a targeted workload\n"
        ),
        "{}",
        r.report()
    );
    assert!(!r.report().contains("Targeted:") && !r.report().contains("Not targeted"));
    let lines: Vec<String> = fs::read_to_string(r.run_dir.join("ledger.jsonl"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(lines[0].contains("\"queue\":\"off\""), "{}", lines[0]);
}

#[test]
fn under_the_budget_floor_the_close_is_accepted() {
    let r = Run::new(&["--budget", "90s"]);
    let st = r.ok(&["run", "status"]);
    assert_eq!(st["queue"]["python"]["open"], false, "{st}");
    assert_eq!(st["queue"]["python"]["closed"], "floor", "{st}");
    assert_ne!(st["blocking"][0]["kind"], "queue");
    let bounded = r.id_at("shop/reg.py:9");
    for reason in ["not_exercised", "no_harness"] {
        let id = if reason == "not_exercised" {
            bounded.clone()
        } else {
            r.id_at("shop/reg.py:2")
        };
        let o = r.close(&id, reason);
        assert_eq!(o.code, 0, "{reason}: {}", o.text);
    }
    // close-rest says time_budget for what the floor left.
    let out = r.ok(&["ledger", "close-rest"]);
    assert_eq!(out["closed"], 1, "{out}");
    assert_eq!(out["reason"]["time_budget"], 1, "{out}");
}

#[test]
fn next_declares_the_targets_prints_them_and_writes_the_block_in_the_driver() {
    let r = Run::new(&["--budget", "3h"]);
    let gen_out = r.ok(&["harness", "gen", "--lang", "python", "--driver", "--next"]);
    let s = &gen_out["summary"];
    let targets = s["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 3, "{gen_out}");
    assert_eq!(targets[0]["finding"], "F1");
    assert_eq!(targets[0]["probe"], true);
    assert!(
        s["next"]
            .as_str()
            .unwrap()
            .starts_with("fill the hooks so that each unit reaches the targets listed in the driver, then dla harness run H1 --mode both"),
        "{s}"
    );
    let manifest: Value = serde_json::from_str(
        &fs::read_to_string(r.run_dir.join("harness/H1/harness.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["targets"], serde_json::json!(["F1", "F2", "F3"]));
    let driver = fs::read_to_string(r.driver("H1")).unwrap();
    let block = driver.find("# Targets of harness H1").unwrap();
    let hook = driver.find("# DLA-HOOK setup:").unwrap();
    assert!(block < hook, "{driver}");
    for needle in [
        "# F1 at shop/cache.py:4: holder static/global, owner shop.cache.price_for",
        "call shop.cache.price_for with arguments that differ for every unit (derive them from key)",
        "writers: shop/reg.py:5 (Registry.put)",
        "removers: shop/reg.py:14 (Bounded.put)",
        "probe reads: size of shop.reg.Registry._by_key",
        "make every unit reach a writer so that it adds an entry whose key derives from the unit's key",
        "never reuse an earlier unit's key",
        // This round replaced the `Also:` life line by the `Ways out:` line.
        "Ways out: a unit covers the life of the objects it touches (create, derive, use, end), and a unit that only takes paths that reach a remover adds and removes and shows no growth: in some units end the life another way",
    ] {
        assert!(driver.contains(needle), "{needle}\n{driver}");
    }
    // The candidates are targeted but not measured: still pending, and the next batch is
    // empty, so the status names the harness to fill and run.
    let st = r.ok(&["run", "status"]);
    assert_eq!(st["queue"]["python"]["pending"], 3, "{st}");
    // The loop stays the queue's first command until it has run; the driver H1 is still named
    // by the item of the candidate it declares.
    assert_eq!(st["next_command"], LOOP, "{st}");
    assert!(
        st["blocking"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["kind"] == "finding"
                && b["fix"]
                    .as_str()
                    .is_some_and(|f| f.contains("dla harness run H1 --mode both"))),
        "{st}"
    );
    // --next again has nothing to declare and says so.
    let again = r.ok(&["harness", "gen", "--lang", "python", "--driver", "--next"]);
    assert!(
        again["summary"]["next_note"]
            .as_str()
            .unwrap()
            .contains("none was declared"),
        "{again}"
    );
    assert!(again["summary"].get("targets").is_none());
}

#[test]
fn more_than_eight_targets_are_refused() {
    let r = Run::new(&["--budget", "3h"]);
    let o = r.run(&[
        "harness", "gen", "--lang", "python", "--driver", "--next", "9",
    ]);
    assert_ne!(o.code, 0, "{}", o.text);
    assert_eq!(o.json["error"]["code"], "too-many-targets", "{}", o.text);
    assert!(
        o.json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("at most 8"),
        "{}",
        o.text
    );
    // Nothing was created.
    assert!(!r.run_dir.join("harness/H1").exists());
    // --probe and --next together over the limit.
    let o = r.run(&[
        "harness", "gen", "--lang", "python", "--driver", "--probe", "F1", "--next", "8",
    ]);
    assert_eq!(o.json["error"]["code"], "too-many-targets", "{}", o.text);
}

#[test]
fn verdicts_settle_candidates_and_close_rest_closes_the_rest() {
    let r = Run::new(&["--budget", "3h"]);
    let cached = r.id_at("shop/cache.py:4");
    let registry = r.id_at("shop/reg.py:2");
    let bounded = r.id_at("shop/reg.py:9");
    // A candidate in test code: not ranked, never held back.
    let tests_f = {
        let o = r.ok(&[
            "ledger",
            "add",
            "--origin",
            "census",
            "--evidence",
            "E1",
            "--site",
            "tests/test_cache.py:4",
        ]);
        o["id"].as_str().unwrap().to_owned()
    };
    let (_, lines) = r.list();
    let t = lines.iter().find(|l| l["id"] == tests_f.as_str()).unwrap();
    assert_eq!(t["tier"], 6, "{t}");
    assert_eq!(t["queue"], "not-eligible");
    assert_eq!(
        lines.last().unwrap()["id"],
        tests_f.as_str(),
        "the demoted one is last"
    );

    r.ok(&["harness", "gen", "--lang", "python", "--driver", "--next"]);
    // The driver was not filled: the harness cannot run.
    r.fill("H1", "");
    r.ok(&["harness", "run", "H1", "--mode", "both"]);
    let trend = r.ok(&["trend", "S1"]);
    let verdict = |f: &str| -> Value {
        trend["targets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["finding"] == f)
            .unwrap_or_else(|| panic!("no verdict for {f}: {trend}"))
            .clone()
    };
    // The unit calls the cached function with a new key: it grew. It touches neither dict:
    // their probes stayed at one value.
    assert_eq!(verdict(&cached)["verdict"], "grew", "{trend}");
    assert_eq!(verdict(&registry)["verdict"], "constant", "{trend}");
    assert_eq!(verdict(&bounded)["verdict"], "constant", "{trend}");
    assert!(
        verdict(&registry)["detail"]
            .as_str()
            .unwrap()
            .contains("stayed 1 over 8 points"),
        "{trend}"
    );
    // The verdicts are in the stored trend report.
    let stored: Value =
        serde_json::from_str(&fs::read_to_string(r.run_dir.join("trend/T1.json")).unwrap())
            .unwrap();
    assert_eq!(stored["targets"].as_array().unwrap().len(), 3);

    // The cached one is settled; the constant ones are pending and still cannot be closed.
    let st = r.ok(&["run", "status"]);
    assert_eq!(st["queue"]["python"]["settled"], 1, "{st}");
    assert_eq!(st["queue"]["python"]["pending"], 2, "{st}");
    assert_eq!(
        r.close(&registry, "not_exercised").json["error"]["code"],
        "target-pending"
    );
    // The same driver run again settles nothing.
    r.ok(&["harness", "run", "H1", "--mode", "both"]);
    r.ok(&["trend", "S3"]);
    let st = r.ok(&["run", "status"]);
    assert_eq!(st["queue"]["python"]["pending"], 2, "{st}");
    // A changed driver, run again: two drivers targeted them, whatever the verdicts.
    r.fill_more("H1");
    r.ok(&["harness", "run", "H1", "--mode", "both"]);
    let trend = r.ok(&["trend", "S5"]);
    assert!(
        trend["targets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["verdict"] == "constant"),
        "{trend}"
    );
    let st = r.ok(&["run", "status"]);
    assert_eq!(st["queue"]["python"]["pending"], 0, "{st}");
    assert_eq!(st["queue"]["python"]["open"], false, "{st}");
    assert_eq!(st["queue"]["python"]["closed"], "empty", "{st}");

    // close-rest closes what is left: static evidence gives suspected_static_only, the test
    // file's finding (a census hit with no census holder evidence it cites?) the other.
    let out = r.ok(&["ledger", "close-rest"]);
    assert!(out["closed"].as_u64().unwrap() >= 3, "{out}");
    // The cached one grew: it is left open to test, not closed.
    let left: Vec<&str> = out["left"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["id"].as_str().unwrap())
        .collect();
    assert_eq!(left, [cached.as_str()], "{out}");
    let (_, lines) = r.list();
    let state_of = |id: &str| {
        lines.iter().find(|l| l["id"] == id).unwrap()["state"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    // Their probes were read and stayed at one value: measured and undecided, not "not
    // exercised", whatever static evidence they also have.
    assert_eq!(state_of(&registry), "unresolved(inconclusive)");
    assert_eq!(state_of(&bounded), "unresolved(inconclusive)");
    assert_eq!(out["reason"]["inconclusive"], 2, "{out}");
    // The test file's finding was never targeted.
    assert_eq!(state_of(&tests_f), "unresolved(not_exercised)");
    assert_eq!(out["reason"]["not_exercised"], 1, "{out}");
    // The remedy names what was tried and what to do.
    let ledger = fs::read_to_string(r.run_dir.join("ledger.jsonl")).unwrap();
    assert!(
        ledger.contains("targeted in H1, its holder did not change: write a unit that adds a new key to shop.reg.Bounded._recent"),
        "{ledger}"
    );
    assert!(
        ledger.contains("tier 6 (not ranked for measurement), not targeted: dla harness gen --lang python --driver --probe"),
        "{ledger}"
    );
    assert!(
        ledger.contains("\"close_rest\""),
        "one run-config record lists what was closed"
    );

    // The one that grew is decided by an alloc-test, not closed: closing it is refused with
    // the commands that decide it. With an alloc-test evidence bound to it that ran on a driver
    // made for it (H1 targets it; written directly here: a real alloc-test needs the built
    // harness) the existing rules decide, and then nothing of the queue is left and the final
    // gate asks for no finding. One on a loop or workload harness would not decide it.
    let args = [
        "ledger",
        "resolve",
        &cached,
        "--as",
        "suspected_static_only",
        "--reason",
        "not_exercised",
        "--remedy",
        "x",
    ];
    let o = r.run(&args);
    assert_eq!(o.json["error"]["code"], "growth-not-measured", "{}", o.text);
    {
        use dla_core::{Authority, EvidenceKind, Ledger, NewEvidence, Source, Tool};
        let mut l = Ledger::load(&r.run_dir).unwrap();
        l.add_evidence(NewEvidence {
            source: Source::Repo {
                commit: "c".into(),
                path: None,
            },
            tool: Tool {
                name: "t".into(),
                version: "1".into(),
            },
            authority: Authority::Test,
            kind: EvidenceKind::Discriminator,
            result: serde_json::json!({"test": "plateau+purge", "favors": "inconclusive", "supports": [], "finding": cached, "harness": "H1"}),
            raw: None,
            coverage: dla_core::evidence::EvidenceCoverage::default(),
            limitations: vec![],
            unknowns: vec![],
        })
        .unwrap();
    }
    let o = r.run(&args);
    assert_eq!(o.code, 0, "{}", o.text);
    let left = r.missing();
    assert!(
        left.iter()
            .all(|m| m["kind"] != "queue" && m["kind"] != "finding"),
        "{left:?}"
    );

    // The report says how the candidates were targeted, in the header and per finding.
    let md = r.report();
    assert!(
        md.contains(
            "\nQueue: 3 of 3 ranked candidates targeted in 1 harness: grew 1, not reached 2; 0 not targeted\n"
        ),
        "{md}"
    );
    // (changed for the focus rule: the two drivers that missed it, one of a focused harness)
    assert!(
        md.contains("- Targeted: H1 constant; not reached (missed by two drivers, the focused harness H1 among them)\n"),
        "{md}"
    );
    assert!(
        md.contains("- Not targeted (tier 6, not ranked for measurement)\n"),
        "{md}"
    );
}

#[test]
fn the_stop_hook_leads_with_the_queue_item() {
    let r = Run::new(&["--budget", "3h"]);
    let away = tempfile::tempdir().unwrap();
    let stdin = serde_json::json!({
        "session_id": "0f7c2c1e-0000-4000-8000-000000000001",
        "transcript_path": "/tmp/t.jsonl",
        "cwd": r.dir.path(),
        "permission_mode": "default",
        "hook_event_name": "Stop",
        "stop_hook_active": false,
        "last_assistant_message": "done",
        "background_tasks": [],
        "session_crons": [],
    })
    .to_string();
    let mut c = command(r.dir.path());
    let o = c
        .current_dir(away.path())
        .args(["gate", "stop-hook"])
        .write_stdin(stdin)
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["decision"], "block", "{v}");
    let reason = v["reason"].as_str().unwrap();
    assert!(reason.len() <= 1000, "{} bytes", reason.len());
    let queue = reason
        .find("candidate(s) of python are ranked for measurement")
        .unwrap();
    let finding = reason.find("finding F1").unwrap_or(usize::MAX);
    assert!(queue < finding, "{reason}");
    assert!(reason.contains(BATCH), "{reason}");
}

impl Run {
    /// One new finding per `(verdict, declared)` at a test-file site (never held back by the
    /// queue), each with a growth record of `dla trend` that gives it that target verdict.
    /// The records are written into the ledger as `dla trend` writes them.
    fn add_verdicts(&self, verdicts: &[(&str, bool)]) -> Vec<String> {
        let r = self;
        let cases = verdicts;
        let mut ids = Vec::new();
        for (i, _) in cases.iter().enumerate() {
            let o = r.ok(&[
                "ledger",
                "add",
                "--origin",
                "census",
                "--evidence",
                "E1",
                "--site",
                &format!("tests/t{i}.py:4"),
            ]);
            ids.push(o["id"].as_str().unwrap().to_owned());
        }
        let path = r.run_dir.join("ledger.jsonl");
        let text = fs::read_to_string(&path).unwrap();
        let mut seq = text.lines().count();
        let mut n = text
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| {
                v["evidence_id"]
                    .as_str()?
                    .strip_prefix('E')?
                    .parse::<u32>()
                    .ok()
            })
            .max()
            .unwrap();
        let mut add = String::new();
        for ((verdict, declared), id) in cases.iter().zip(&ids) {
            seq += 1;
            n += 1;
            add.push_str(&format!(
            r#"{{"schema_version":7,"seq":{seq},"ts":"2026-01-02T03:09:00Z","type":"evidence","evidence_id":"E{n}","source":{{"repo":{{"commit":"abc"}}}},"tool":{{"name":"dla","version":"1"}},"authority":"test","kind":"growth-series","result":{{"trend":"T1","series":"S1","n":8,"passed":[],"failed":1,"failed_beyond_process":0,"gate":"fail","targets":[{{"finding":"{id}","verdict":"{verdict}","declared":{declared}}}]}}}}"#
        ));
            add.push('\n');
        }
        let mut all = text;
        if !all.ends_with('\n') {
            all.push('\n');
        }
        all.push_str(&add);
        fs::write(&path, all).unwrap();

        ids
    }
}

/// `dla ledger close-rest` names what happened: a candidate whose target verdict read its
/// code or holder (`constant`, `changed`, `executed`) from a harness that declared it is
/// measured and undecided (`inconclusive`), one nothing reached (`not_executed`,
/// `not_loaded`, `unknown`, or a verdict of an automatic probe) is `not_exercised`.
#[test]
fn close_rest_says_inconclusive_for_a_measured_candidate_and_not_exercised_for_the_rest() {
    let r = Run::new(&["--budget", "3h"]);
    // The queue holds nothing back: every ranked candidate gets a blocker answer first.
    r.ok(&[
        "ledger",
        "resolve",
        "intake.workload",
        "--status",
        "unresolved",
        "--reason",
        "build_fails",
        "--remedy",
        "no harness here",
    ]);
    let cases: [(&str, bool, &str); 8] = [
        ("constant", true, "unresolved(inconclusive)"),
        ("changed", true, "unresolved(inconclusive)"),
        ("executed", true, "unresolved(inconclusive)"),
        ("not_executed", true, "unresolved(not_exercised)"),
        ("not_loaded", true, "unresolved(not_exercised)"),
        ("not_wired", true, "unresolved(not_exercised)"),
        ("unknown", true, "unresolved(not_exercised)"),
        // An automatic probe's candidate that no harness declared.
        ("constant", false, "unresolved(not_exercised)"),
    ];
    let ids = r.add_verdicts(&cases.map(|(v, d, _)| (v, d)));
    let path = r.run_dir.join("ledger.jsonl");
    // The fix the gate prints for a finding follows the same rule.
    let missing = r.missing();
    let fix_of = |id: &str| {
        missing
            .iter()
            .find(|m| m["finding"] == id || m["id"] == id)
            .unwrap_or_else(|| panic!("no item for {id}: {missing:?}"))["fix"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(
        fix_of(&ids[0]).contains("--reason inconclusive"),
        "{missing:?}"
    );
    assert!(!fix_of(&ids[3]).contains("inconclusive"), "{missing:?}");

    let out = r.ok(&["ledger", "close-rest"]);
    assert_eq!(out["reason"]["inconclusive"], 3, "{out}");
    // The five above and the project's own three, which no harness reached.
    assert_eq!(out["reason"]["not_exercised"], 8, "{out}");
    assert_eq!(out["reason"]["time_budget"], 0, "{out}");
    let (_, lines) = r.list();
    for ((verdict, declared, want), id) in cases.iter().zip(&ids) {
        let got = lines.iter().find(|l| l["id"] == id.as_str()).unwrap()["state"]
            .as_str()
            .unwrap();
        assert_eq!(got, *want, "{verdict} declared {declared}");
    }
    let record = fs::read_to_string(&path).unwrap();
    assert!(record.contains("\"inconclusive\":3"), "{record}");
}

#[test]
fn at_the_budget_floor_a_measured_candidate_is_inconclusive_not_time_budget() {
    let r = Run::new(&["--budget", "90s"]);
    let ids = r.add_verdicts(&[("constant", true), ("not_executed", true)]);
    let bounded = r.id_at("shop/reg.py:9");
    r.ok(&[
        "ledger",
        "resolve",
        &bounded,
        "--as",
        "suspected_static_only",
        "--reason",
        "not_exercised",
        "--remedy",
        "x",
    ]);
    let out = r.ok(&["ledger", "close-rest"]);
    assert_eq!(out["reason"]["inconclusive"], 1, "{out}");
    let (_, lines) = r.list();
    let state = |id: &str| lines.iter().find(|l| l["id"] == id).unwrap()["state"].clone();
    assert_eq!(state(&ids[0]), "unresolved(inconclusive)");
    // What nothing reached keeps the floor's reason.
    assert_eq!(state(&ids[1]), "unresolved(time_budget)");
}

/// A series whose targets did nothing is flat, and `dla trend` still records the verdicts of
/// its declared targets in a growth record of the ledger, so `ledger list` and `close-rest`
/// read them.
#[test]
fn a_flat_series_still_records_the_verdicts_of_its_declared_targets() {
    let r = Run::new(&["--budget", "3h"]);
    r.ok(&["harness", "gen", "--lang", "python", "--driver", "--next"]);
    // Setup imports the modules; the unit touches none of the targets.
    let p = r.driver("H1");
    let text = fs::read_to_string(&p).unwrap();
    let text = text
        .replace(
            "    raise NotImplementedError(\"DLA-HOOK setup has not been filled in\")",
            "    from shop import cache, reg\n    _state['cache'] = cache",
        )
        .replace(
            "    raise NotImplementedError(\"DLA-HOOK unit has not been filled in\")",
            "    pass",
        );
    fs::write(&p, text).unwrap();
    r.ok(&["harness", "run", "H1", "--mode", "both"]);
    let trend = r.ok(&["trend", "S1"]);
    let verdicts: Vec<String> = trend["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["verdict"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(verdicts.len(), 3, "{trend}");
    assert!(verdicts.iter().all(|v| v != "grew"), "{trend}");
    // The ledger holds them: the growth record of the trend names each declared target.
    let ledger = fs::read_to_string(r.run_dir.join("ledger.jsonl")).unwrap();
    let rec: Value = ledger
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .rfind(|v| v["type"] == "evidence" && v["result"]["trend"] == "T1")
        .unwrap_or_else(|| panic!("no growth record of T1: {ledger}"));
    let recorded = rec["result"]["targets"].as_array().unwrap();
    assert_eq!(recorded.len(), 3, "{rec}");
    // A second, different driver settles them (the queue asks for two); then close-rest reads
    // the recorded verdicts of the flat series.
    r.fill_more("H1");
    r.ok(&["harness", "run", "H1", "--mode", "both"]);
    r.ok(&["trend", "S3"]);
    // ledger list reads them from the stored report, close-rest from the ledger.
    let (_, lines) = r.list();
    assert!(
        lines.iter().any(|l| l["harnesses"]["H1"].is_string()),
        "{lines:?}"
    );
    let out = r.ok(&["ledger", "close-rest"]);
    let measured = recorded
        .iter()
        .filter(|t| {
            matches!(
                t["verdict"].as_str(),
                Some("constant" | "changed" | "executed")
            )
        })
        .count();
    assert_eq!(out["reason"]["inconclusive"], measured, "{out} {rec}");
}

/// A target whose run had no coverage data (`unknown`) is not settled by it, and every text
/// that shows its standing says what `unknown` means.
#[test]
fn an_unknown_verdict_does_not_settle_and_is_explained() {
    let r = Run::new(&["--budget", "3h"]);
    let registry = r.id_at("shop/reg.py:2");
    r.ok(&["harness", "gen", "--lang", "python", "--driver", "--next"]);
    r.fill("H1", "");
    r.ok(&["harness", "run", "H1", "--mode", "both"]);
    r.ok(&["trend", "S1"]);
    // The registry's probe stayed flat; the stored report is read as if the run had no
    // coverage data for it.
    let path = r.run_dir.join("trend/T1.json");
    let mut stored: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    for t in stored["targets"].as_array_mut().unwrap() {
        if t["finding"] == registry.as_str() {
            t["verdict"] = Value::from("unknown");
        }
    }
    fs::write(&path, stored.to_string()).unwrap();
    const WHAT: &str = "the run has no coverage data, so whether its code ran is not known: run a second, different driver, or one with a size reading";

    let st = r.ok(&["run", "status"]);
    assert_eq!(st["queue"]["python"]["pending"], 2, "{st}");
    // The driver's untied growing line has no retention record: its capture item leads the
    // queue item (a measurement nothing acts on comes first).
    assert_eq!(st["blocking"][0]["kind"], "measured_capture", "{st}");
    let _ = r.run(&["gate", "check", "--final"]);
    let full: Value =
        serde_json::from_str(&fs::read_to_string(r.run_dir.join("gate/final.json")).unwrap())
            .unwrap();
    let item = full["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["kind"] == "queue")
        .unwrap_or_else(|| panic!("no queue item: {full}"))["description"]
        .as_str()
        .unwrap();
    assert!(
        item.contains("had a driver run with no coverage data"),
        "{item}"
    );
    let o = r.close(&registry, "not_exercised");
    assert_eq!(o.json["error"]["code"], "target-pending", "{}", o.text);
    assert!(
        o.json["error"]["fix"].as_str().unwrap().contains(WHAT),
        "{}",
        o.text
    );
    let (_, lines) = r.list();
    let line = lines.iter().find(|l| l["id"] == registry.as_str()).unwrap();
    assert_eq!(line["verdict_note"], WHAT, "{line}");
    assert!(line.get("settled_by").is_none(), "{line}");

    // A workload blocker is refused while a harness ran (`workload-ran`); the way to the close is
    // the floor of the time budget: the time is spent but for half a minute.
    dla_core::RunState::update(&r.run_dir, |s| {
        s.budget.deadline = dla_core::state::now_utc() + chrono::Duration::seconds(30);
        Ok(())
    })
    .unwrap();
    r.ok(&["ledger", "close-rest"]);
    let record = fs::read_to_string(r.run_dir.join("ledger.jsonl")).unwrap();
    assert!(record.contains(WHAT), "{}", record.len());
    assert!(r.report().contains(&format!("H1 unknown ({WHAT})")));
}

fn stamp(r: &Run) {
    dla_core::RunState::update(&r.run_dir, |s| {
        s.stamp_stop(format!(
            "{} 3 stop attempts with no ledger change: F1",
            dla_core::gate::STOP_BLOCKED_REASON
        ));
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_stamped_run_with_time_left_keeps_its_queue_and_close_rest_lifts_the_stamp() {
    let r = Run::new(&["--budget", "3h"]);
    stamp(&r);
    // The same queue and the same next command as a going run, and one field about the stamp.
    let st = r.ok(&["run", "status"]);
    assert_eq!(st["queue"]["python"]["open"], true, "{st}");
    assert_eq!(st["queue"]["python"]["pending"], 3, "{st}");
    assert_eq!(st["next_command"], LOOP, "{st}");
    assert!(
        st["stop_stamp"]
            .as_str()
            .unwrap()
            .contains("lifts the stamp"),
        "{st}"
    );
    // close-rest closes nothing a queue holds back, names the batch command, lifts the stamp.
    let out = r.ok(&["ledger", "close-rest"]);
    assert_eq!(out["closed"], 0, "{out}");
    assert_eq!(out["left_open"], 3, "{out}");
    assert_eq!(out["batch_command"], LOOP, "{out}");
    let st = r.ok(&["run", "status"]);
    assert_eq!(st["status"], "active", "{st}");
    assert!(st.get("stop_stamp").is_none(), "{st}");
    assert_eq!(st["queue"]["python"]["pending"], 3, "{st}");
    let state: Value =
        serde_json::from_str(&fs::read_to_string(r.run_dir.join("state.json")).unwrap()).unwrap();
    assert!(state["stop_stamps"][0]["lifted_at"].is_string(), "{state}");
}

#[test]
fn a_stamped_run_at_the_floor_closes_with_time_budget() {
    let r = Run::new(&["--budget", "90s"]);
    stamp(&r);
    let st = r.ok(&["run", "status"]);
    assert_eq!(st["queue"]["python"]["closed"], "floor", "{st}");
    let out = r.ok(&["ledger", "close-rest"]);
    assert!(out["closed"].as_u64().unwrap() >= 3, "{out}");
    assert_eq!(out["reason"]["time_budget"], out["closed"], "{out}");
}

#[test]
fn an_aborted_run_keeps_its_queue_over_and_nothing_lifts_it() {
    let r = Run::new(&["--budget", "3h"]);
    r.ok(&["run", "abort", "--blocker", "user", "--reason", "x"]);
    let st = r.ok(&["run", "status"]);
    assert_eq!(st["queue"]["python"]["closed"], "over", "{st}");
    let out = r.ok(&["ledger", "close-rest"]);
    assert_eq!(out["reason"]["time_budget"], 0, "{out}");
    assert_eq!(r.ok(&["run", "status"])["status"], "aborted");
}

/// A JVM project with a JUnit 5 test: the census writes the workload discovery result when the
/// run has none, so the queue offers the project's own tests in a loop without a separate
/// `dla workload discover`.
#[test]
fn a_jvm_census_discovers_the_tests_so_the_queue_starts_with_the_test_loop() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "pom.xml",
        "<project><modelVersion>4.0.0</modelVersion></project>\n",
    );
    write(root, "mvnw", "#!/bin/sh\n");
    write(
        root,
        "src/main/java/shop/Registry.java",
        "package shop;\n\nimport java.util.HashMap;\nimport java.util.Map;\n\npublic final class Registry {\n    private static final Map<String, Object> BY_KEY = new HashMap<>();\n\n    public static void put(String key, Object value) {\n        BY_KEY.put(key, value);\n    }\n}\n",
    );
    write(
        root,
        "src/test/java/shop/RegistryTests.java",
        "package shop;\n\nimport org.junit.jupiter.api.Test;\n\nclass RegistryTests {\n    @Test\n    void puts() {\n        Registry.put(\"a\", 1);\n    }\n}\n",
    );
    let run = |args: &[&str]| {
        let o = command(root)
            .env("DLA_CONSENT_TIERS", "1,2,3")
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8(o.stdout).unwrap();
        assert!(o.status.success(), "{args:?}: {text}");
        text
    };
    let init: Value = serde_json::from_str(&run(&["run", "init", "--session-id", "t"])).unwrap();
    let run_dir = root.join(".dla").join(init["run_id"].as_str().unwrap());
    let report = run_dir.join("workload").join("workloads.json");
    assert!(!report.exists());

    let census: Value = serde_json::from_str(&run(&["census", "--lang", "jvm"])).unwrap();
    assert!(census["candidates"].as_u64().unwrap() > 0, "{census}");
    assert!(
        census["workloads"]
            .as_str()
            .is_some_and(|w| w.starts_with("discovered for the measurement queue")),
        "{census}"
    );
    assert!(report.is_file());

    // The queue names the test loop first, with nothing else run in between.
    let status = run(&["run", "status"]);
    assert!(
        status.contains("dla harness gen --lang jvm --junit --next")
            && status.contains("test-loop batch"),
        "{status}"
    );

    // A result that is there is left alone.
    let again: Value = serde_json::from_str(&run(&["census", "--lang", "jvm"])).unwrap();
    assert!(again.get("workloads").is_none(), "{again}");
}

/// Census holders that the census alone leaves out of the queue (tier 5): code for another
/// operating system, a holder every write of which replaces its whole value, and a context
/// variable that is set and reset in one scope. The registry beside them stays ranked.
#[test]
fn holders_that_cannot_run_here_or_cannot_accumulate_are_not_ranked_and_close_rest_says_why() {
    // A module that exists on one kind of system only, so the file is foreign on any host.
    let foreign = if cfg!(windows) { "fcntl" } else { "msvcrt" };
    let host = std::env::consts::OS;
    let console = format!(
        "import {foreign}\n\n\nclass Console:\n    def __init__(self):\n        self.buffers = {{}}\n\n    def put(self, key, value):\n        self.buffers[key] = value\n\n\nconsole = Console()\n"
    );
    let files = [
        ("shop/win32/__init__.py", ""),
        ("shop/win32/console.py", console.as_str()),
        (
            "shop/session.py",
            "class Session:\n    def __init__(self):\n        self.tokens = {}\n\n    def refresh(self):\n        fresh = {1: 2}\n        self.tokens = fresh\n\n\nsession = Session()\n",
        ),
        (
            "shop/ctx.py",
            "from contextvars import ContextVar\n\ncurrent = ContextVar('current')\n\n\ndef handle(req):\n    tok = current.set(req)\n    try:\n        return req\n    finally:\n        current.reset(tok)\n",
        ),
    ];
    let r = Run::with_files(&["--budget", "3h"], &files);
    let (_, lines) = r.list();
    let by = |owner: &str| -> &Value {
        lines
            .iter()
            .find(|l| l["owner"].as_str().is_some_and(|o| o.ends_with(owner)))
            .unwrap_or_else(|| panic!("no {owner}: {lines:?}"))
    };
    for (owner, text) in [
        ("Console.buffers", "runs only on "),
        ("Session.tokens", "every write replaces the whole value"),
        ("ctx.current", "is set and reset on every path"),
    ] {
        let l = by(owner);
        assert_eq!(l["tier"], 5, "{owner}: {l}");
        assert_eq!(l["queue"], "not-eligible", "{owner}: {l}");
        assert!(l["rank"].is_null(), "{owner}: {l}");
        let why = l["not_ranked"].as_str().unwrap_or_default();
        assert!(why.contains(text), "{owner}: {l}");
    }
    let os = by("Console.buffers")["not_ranked"].as_str().unwrap();
    assert!(
        os.contains(foreign) && os.contains(&format!("this run is on {host}")),
        "{os}"
    );
    // The registry that adds entries keeps its tier (a rule hit) and its rank.
    let reg = by("Registry._by_key");
    assert_eq!(reg["tier"], 1, "{reg}");
    assert!(reg["not_ranked"].is_null(), "{reg}");
    assert!(reg["rank"].is_number(), "{reg}");

    // `harness gen --next` takes ranked candidates only: none of the three.
    let gen_out = r.ok(&["harness", "gen", "--lang", "python", "--driver", "--next"]);
    let targets = gen_out["summary"]["targets"].to_string();
    for owner in ["Console", "Session", "current"] {
        assert!(!targets.contains(owner), "{owner}: {gen_out}");
    }

    // close-rest, in a run no harness was generated in: the foreign holders (the field and the
    // module-level object of the same file) are `env_unavailable` with the remedy; the others
    // are `not_exercised` with theirs.
    let r = Run::with_files(&["--budget", "3h"], &files);
    // The queue holds nothing back: a blocker answer for the workload closes it.
    r.ok(&[
        "ledger",
        "resolve",
        "intake.workload",
        "--status",
        "unresolved",
        "--reason",
        "build_fails",
        "--remedy",
        "no harness here",
    ]);
    let c = r.ok(&["ledger", "close-rest"]);
    assert_eq!(c["reason"]["env_unavailable"], 2, "{c}");
    let (_, lines) = r.list();
    let log = fs::read_to_string(r.run_dir.join("ledger.jsonl")).unwrap();
    assert!(log.contains("\"env_unavailable\":2"), "{log}");
    for (owner, state, text) in [
        (
            "Console.buffers",
            "suspected_static_only(env_unavailable)",
            "run the project's tests or a driver on",
        ),
        (
            "Session.tokens",
            "suspected_static_only(not_exercised)",
            "so it cannot accumulate",
        ),
        (
            "ctx.current",
            "suspected_static_only(not_exercised)",
            "is set and reset on every path",
        ),
    ] {
        let l = lines
            .iter()
            .find(|l| l["owner"].as_str().is_some_and(|o| o.ends_with(owner)))
            .unwrap();
        assert_eq!(l["state"], state, "{owner}: {l}");
        assert!(log.contains(text), "{owner}: {text}");
    }
}

/// Code for another operating system is not a ranked candidate, so the rule that a finding is
/// closed `env_unavailable` only after a failed run of a harness that declared it does not
/// reach it: with a harness generated for the ranked holders, `close-rest` still closes the
/// foreign holder with the OS remedy (the closing goes through the same refusals as any other).
#[test]
fn close_rest_closes_code_for_another_system_although_a_harness_exists_and_no_run_failed() {
    let foreign = if cfg!(windows) { "fcntl" } else { "msvcrt" };
    let console = format!(
        "import {foreign}\n\n\nclass Console:\n    def __init__(self):\n        self.buffers = {{}}\n\n    def put(self, key, value):\n        self.buffers[key] = value\n\n\nconsole = Console()\n"
    );
    let files = [
        ("shop/win32/__init__.py", ""),
        ("shop/win32/console.py", console.as_str()),
    ];
    let r = Run::with_files(&["--budget", "3h"], &files);
    // A harness for the ranked candidates exists and was never run: a ranked candidate could
    // not be closed `env_unavailable` now.
    r.ok(&["harness", "gen", "--lang", "python", "--driver", "--next"]);
    assert!(r.run_dir.join("harness/H1/harness.json").is_file());
    let c = r.ok(&["ledger", "close-rest"]);
    assert_eq!(c["reason"]["env_unavailable"], 2, "{c}");
    let (_, lines) = r.list();
    let l = lines
        .iter()
        .find(|l| {
            l["owner"]
                .as_str()
                .is_some_and(|o| o.ends_with("Console.buffers"))
        })
        .unwrap();
    assert_eq!(l["state"], "suspected_static_only(env_unavailable)", "{l}");
    // The ranked registry was not closed by the same pass.
    let reg = lines
        .iter()
        .find(|l| {
            l["owner"]
                .as_str()
                .is_some_and(|o| o.ends_with("Registry._by_key"))
        })
        .unwrap();
    assert_eq!(reg["state"], "candidate", "{reg}");
}

#[test]
fn a_field_of_a_class_that_callers_build_is_listed_ranked_and_in_the_queue() {
    // `Sink` is built by its callers (no module-level instance, no long-lived name) and a
    // public method grows its list; `Emptied` has a method that clears it.
    let files = [
        (
            "shop/sink.py",
            "class Sink:\n    def __init__(self):\n        self._rows = []\n\n    def put(self, x):\n        self._rows.append(x)\n",
        ),
        (
            "shop/emptied.py",
            "class Emptied:\n    def __init__(self):\n        self._kept = []\n\n    def put(self, x):\n        self._kept.append(x)\n\n    def clear(self):\n        self._kept.clear()\n",
        ),
    ];
    let r = Run::with_files(&["--budget", "3h"], &files);
    let (_, lines) = r.list();
    let owners: Vec<&str> = lines.iter().filter_map(|l| l["owner"].as_str()).collect();
    assert!(
        owners.iter().any(|o| o.ends_with("Sink._rows")),
        "{owners:?}"
    );
    assert!(
        !owners.iter().any(|o| o.ends_with("Emptied._kept")),
        "{owners:?}"
    );
    let l = lines
        .iter()
        .find(|l| {
            l["owner"]
                .as_str()
                .is_some_and(|o| o.ends_with("Sink._rows"))
        })
        .unwrap();
    assert_eq!(l["tier"], 2, "{l}");
    assert!(l["rank"].is_number(), "{l}");
    assert_ne!(l["queue"], "not-eligible", "{l}");
    // The census file carries the fact the ranking reads.
    let census: Value =
        serde_json::from_str(&fs::read_to_string(r.run_dir.join("census/python.json")).unwrap())
            .unwrap();
    let e = census["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| {
            e["owner"]
                .as_str()
                .is_some_and(|o| o.ends_with("Sink._rows"))
        })
        .unwrap();
    assert_eq!(e["owner_ordinary"], true, "{e}");
}
