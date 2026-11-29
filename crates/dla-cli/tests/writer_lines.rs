//! "The function ran" is not "the line that adds to the holder ran": a Rust crate, a Go module and
//! a Node package each hold a collection that a function fills only behind a state check (a
//! drain that has started, a delegate that is set). A driver whose set-up makes the check true
//! runs the function and never the line that adds: `dla trend` reads `writer_not_executed` with
//! the counts, the queue keeps the target and offers a focus harness whose block shows the
//! writer line and the lines that decide whether it runs, and `dla ledger close-rest` leaves it.
//! A driver that does not make that set-up runs the line and reads as before.
//!
//! The tests build and run real drivers: each skips, printing the reason, when its tools are not
//! installed (cargo with the llvm-tools component, go, node and git).
#![cfg(unix)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command as Std, Stdio},
};

use assert_cmd::Command;
use serde_json::Value;

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn have(tool: &str, flag: &str) -> bool {
    let ok = Std::new(tool)
        .arg(flag)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("skipping: {tool} is not on PATH");
    }
    ok
}

/// True when the toolchain that builds a Rust driver has `llvm-profdata` and `llvm-cov` of its
/// own LLVM (the `llvm-tools` component).
fn have_llvm_tools() -> bool {
    let out = |args: &[&str]| {
        Std::new("rustc")
            .args(args)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    };
    let sysroot = out(&["--print", "sysroot"]).trim().to_owned();
    let host = out(&["-vV"])
        .lines()
        .find_map(|l| l.strip_prefix("host: ").map(str::to_owned))
        .unwrap_or_default();
    let bin = Path::new(&sysroot)
        .join("lib/rustlib")
        .join(host)
        .join("bin");
    let ok = bin.join("llvm-profdata").is_file() && bin.join("llvm-cov").is_file();
    if !ok {
        eprintln!("skipping: the toolchain has no llvm-tools component");
    }
    ok
}

struct Out {
    text: String,
    json: Value,
}

fn dla(project: &Path, args: &[&str]) -> Out {
    let mut c = Command::cargo_bin("dla").unwrap();
    c.arg("--project").arg(project);
    for var in [
        "DLA_RUN",
        "DLA_WORKER",
        "DLA_DEFAULT_BUDGET",
        "CLAUDE_SESSION_ID",
        "CLAUDE_CODE_SESSION_ID",
        "DLA_DATA_DIR",
        "DLA_CAPTURE",
        "DLA_CAPTURE_DIR",
    ] {
        c.env_remove(var);
    }
    c.env("DLA_CONSENT_TIERS", "1-4")
        .env("DLA_CONSENT_RAW_VALUES", "1");
    let o = c.args(args).output().unwrap();
    let text = String::from_utf8(o.stdout).unwrap();
    let json: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    assert!(
        o.status.success() && (json["ok"] == true || json.is_null()),
        "{args:?}: {text}\n{}",
        String::from_utf8_lossy(&o.stderr)
    );
    Out { text, json }
}

struct Proj {
    _dir: tempfile::TempDir,
    p: PathBuf,
    run_dir: PathBuf,
}

impl Proj {
    /// A project written by `make`, a run, the census of `lang` and the workload discovered.
    fn new(make: fn(&Path), lang: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("project");
        make(&p);
        let init = dla(&p, &["run", "init", "--session-id", "t", "--budget", "3h"]);
        let run_dir = p.join(".dla").join(init.json["run_id"].as_str().unwrap());
        dla(&p, &["census", "--lang", lang]);
        dla(&p, &["workload", "discover", "--lang", lang]);
        Self {
            _dir: dir,
            p,
            run_dir,
        }
    }

    fn dla(&self, args: &[&str]) -> Out {
        dla(&self.p, args)
    }

    /// `dla harness gen --lang <lang> --driver --next`, the hooks filled by `fill` (the driver
    /// text in, the filled text out), and the harness run in both key modes.
    fn driver(&self, lang: &str, file: &str, fill: &dyn Fn(String) -> String) -> Out {
        let gen_out = self.dla(&["harness", "gen", "--lang", lang, "--driver", "--next"]);
        let h = gen_out.json["summary"]["harness"].as_str().unwrap();
        let edit = self
            .p
            .join(gen_out.json["summary"]["edit"].as_str().unwrap());
        assert!(edit.ends_with(file), "{edit:?}");
        let text = fill(fs::read_to_string(&edit).unwrap());
        assert!(!text.contains("has not been filled in"), "{text}");
        fs::write(&edit, text).unwrap();
        self.dla(&["harness", "run", h, "--mode", "both"]);
        gen_out
    }

    /// [`Proj::driver`], and the first series its run wrote (the fresh one). A capture the
    /// gate asked for writes a series of its own, so the numbers are read, never assumed.
    fn driver_series(&self, lang: &str, file: &str, fill: &dyn Fn(String) -> String) -> String {
        let gen_out = self.dla(&["harness", "gen", "--lang", lang, "--driver", "--next"]);
        let h = gen_out.json["summary"]["harness"]
            .as_str()
            .unwrap()
            .to_owned();
        let edit = self
            .p
            .join(gen_out.json["summary"]["edit"].as_str().unwrap());
        assert!(edit.ends_with(file), "{edit:?}");
        let text = fill(fs::read_to_string(&edit).unwrap());
        assert!(!text.contains("has not been filled in"), "{text}");
        fs::write(&edit, text).unwrap();
        self.run_series(&h)
    }

    /// Runs harness `h` in both key modes and returns the first series it wrote.
    fn run_series(&self, h: &str) -> String {
        let run = self.dla(&["harness", "run", h, "--mode", "both"]);
        run.json["summary"]["series"][0]
            .as_str()
            .unwrap_or_else(|| panic!("no series: {}", run.text))
            .to_owned()
    }

    /// The verdict of finding `F1` in `dla trend <series>`.
    fn verdict(&self, series: &str) -> Value {
        let t = self.dla(&["trend", series]);
        t.json["targets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["finding"] == "F1")
            .unwrap_or_else(|| panic!("no verdict for F1: {}", t.text))
            .clone()
    }

    /// The row of `F1` in `dla ledger list --all`.
    fn row(&self) -> Value {
        self.dla(&["ledger", "list", "--all"])
            .text
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|v| v["id"] == "F1")
            .expect("F1 is listed")
    }

    fn executed(&self, harness: &str, series: &str) -> Value {
        let path = self
            .run_dir
            .join(format!("harness/{harness}/executed-{series}.json"));
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    /// What every one of the three languages shows once the first driver read the target
    /// `writer_not_executed`: the queue keeps it and offers a focus harness, `close-rest` leaves
    /// it, and the next driver's block shows the writer line and the lines that decide.
    /// Takes the capture of `harness` and runs every summary it prints when `dla run status`
    /// lists a `residual_capture` item for it; does nothing otherwise.
    fn capture_if_the_gate_asks(&self, harness: &str) {
        let status = self.dla(&["run", "status"]);
        let asked = status.json["blocking"].as_array().is_some_and(|b| {
            b.iter().any(|i| {
                i["kind"] == "residual_capture"
                    && i["id"].as_str().is_some_and(|id| id.starts_with(harness))
            })
        });
        if !asked {
            return;
        }
        let run = self.dla(&[
            "harness",
            "run",
            harness,
            "--mode",
            "fresh",
            "--capture",
            "alloc,heap",
        ]);
        let cmds: Vec<String> = run.json["summary"]["summarize"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            !cmds.is_empty(),
            "the capture printed no summary: {}",
            run.text
        );
        for c in cmds {
            let words: Vec<&str> = c.split_whitespace().collect();
            assert_eq!(words.first(), Some(&"dla"), "{c}");
            self.dla(&words[1..]);
        }
    }

    fn queue_keeps_the_target_and_the_next_block_shows_the_lines(
        &self,
        lang: &str,
        writer_line_text: &str,
        guards: &[&str],
    ) {
        let row = self.row();
        assert_eq!(row["harnesses"]["H1"], "writer_not_executed", "{row}");
        assert!(row.get("settled_by").is_none(), "{row}");
        assert!(
            row["focus"]
                .as_str()
                .unwrap()
                .contains("gives it a harness of its own"),
            "{row}"
        );
        let status = self.dla(&["run", "status"]);
        assert_eq!(status.json["queue"][lang]["open"], true, "{}", status.text);
        assert_eq!(status.json["queue"][lang]["focus"], true, "{}", status.text);
        let rest = self.dla(&["ledger", "close-rest"]);
        assert_eq!(rest.json["closed"], 0, "{}", rest.text);
        assert_eq!(rest.json["left"][0]["id"], "F1", "{}", rest.text);
        // The heap of the scene may grow by itself past the floor on a slow machine (the drain
        // runs on a timer); the gate then asks for a capture before the next batch, and the scene
        // takes it as a model is told to.
        self.capture_if_the_gate_asks("H1");
        // The next harness is a focus harness; its block shows what did not run.
        let next = self.dla(&["harness", "gen", "--lang", lang, "--driver", "--next"]);
        assert_eq!(next.json["summary"]["purpose"], "focus", "{}", next.text);
        let attention = next.json["_attention"][0].as_str().unwrap();
        assert!(
            attention.contains("F1 read writer_not_executed in H1") && attention.len() < 160,
            "{attention}"
        );
        let edit = self.p.join(next.json["summary"]["edit"].as_str().unwrap());
        let block = fs::read_to_string(edit).unwrap();
        assert!(
            block.contains(&format!("ran 0 times in the last run: {writer_line_text}")),
            "{block}"
        );
        assert!(
            block.contains(
                "the unit must put the object in the state in which these lines let the writer run"
            ),
            "{block}"
        );
        for g in guards {
            assert!(
                block.contains(&format!("above it, line {g}")),
                "{g}: {block}"
            );
        }
    }
}

// ---------------------------------------------------------------------------------------
// Rust

fn rust_project(dir: &Path) {
    write(
        dir,
        "Cargo.toml",
        "[package]\nname = \"gated\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        dir,
        "src/lib.rs",
        "use std::sync::{\n    Mutex,\n    atomic::{AtomicBool, Ordering},\n};\n\nstatic PENDING: Mutex<Vec<u32>> = Mutex::new(Vec::new());\nstatic DRAINING: AtomicBool = AtomicBool::new(false);\n\n/// From now on `submit` hands values over at once and keeps nothing.\npub fn start_drain() {\n    DRAINING.store(true, Ordering::SeqCst);\n}\n\n/// Keeps the value until a drain starts.\npub fn submit(value: u32) {\n    if DRAINING.load(Ordering::SeqCst) {\n        return;\n    }\n    PENDING.lock().unwrap().push(value);\n}\n",
    );
}

/// The Rust driver with the set-up `setup` and the unit `unit`.
fn rust_fill(setup: &'static str, unit: &'static str) -> impl Fn(String) -> String {
    move |t| {
        t.replace(
            "    todo!(\"DLA-HOOK setup has not been filled in\")",
            setup,
        )
        .replace(
            "    let _ = (state, i, key);\n    todo!(\"DLA-HOOK unit has not been filled in\")",
            &format!("    let _ = (state, i);\n    {unit}"),
        )
    }
}

const START_DRAIN: &str = "    gated::start_drain();\n    State {}";
const NO_SETUP: &str = "    State {}";

fn rust_ready() -> bool {
    have("cargo", "--version") && have_llvm_tools()
}

#[test]
fn a_rust_driver_whose_setup_closes_the_guard_reads_writer_not_executed() {
    if !rust_ready() {
        return;
    }
    let r = Proj::new(rust_project, "rust");
    r.driver(
        "rust",
        "dla_harness.rs",
        &rust_fill(START_DRAIN, "gated::submit(key as u32);"),
    );
    let v = r.verdict("S1");
    assert_eq!(v["verdict"], "writer_not_executed", "{v}");
    assert_eq!(
        v["detail"],
        "function submit at src/lib.rs:15 ran; the lines that add to the holder did not: :19 0"
    );
    // The remedy: the sentence, the writer line with its text and count, the guard above it.
    let remedy: Vec<&str> = v["remedy"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        remedy[0].contains(
            "the unit must put the object in the state in which these lines let the writer run"
        ),
        "{remedy:?}"
    );
    assert_eq!(
        remedy[1],
        "src/lib.rs:19 ran 0 times in the last run: PENDING.lock().unwrap().push(value);"
    );
    assert_eq!(
        remedy[2],
        "  above it, line 16: if DRAINING.load(Ordering::SeqCst) {"
    );
    // The count is read from the coverage record, next to the functions.
    let rec = r.executed("H1", "S1");
    assert_eq!(
        rec["lines"],
        serde_json::json!([{"file": "src/lib.rs", "line": 19, "count": 0, "fresh": 0}]),
        "{rec}"
    );
    r.queue_keeps_the_target_and_the_next_block_shows_the_lines(
        "rust",
        "PENDING.lock().unwrap().push(value);",
        &["16: if DRAINING.load(Ordering::SeqCst) {"],
    );
}

/// A holder that is pushed only after a bounded buffer of `SLOTS` slots is full: the first
/// `SLOTS` calls fill the buffer (an occupancy count here), every later call pushes.
fn rust_threshold_project(dir: &Path) {
    write(
        dir,
        "Cargo.toml",
        "[package]\nname = \"ringed\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        dir,
        "src/lib.rs",
        "use std::sync::{\n    Mutex,\n    atomic::{AtomicUsize, Ordering},\n};\n\nconst SLOTS: usize = 3000;\nstatic PENDING: Mutex<Vec<u32>> = Mutex::new(Vec::new());\nstatic FILLED: AtomicUsize = AtomicUsize::new(0);\n\n/// Fills the buffer first; the values past its last slot go to the overflow list.\npub fn submit(value: u32) {\n    if FILLED.fetch_add(1, Ordering::SeqCst) < SLOTS {\n        return;\n    }\n    PENDING.lock().unwrap().push(value);\n}\n",
    );
}

#[test]
fn a_rust_writer_that_starts_after_a_threshold_is_counted_at_the_series_length() {
    if !rust_ready() {
        return;
    }
    let r = Proj::new(rust_threshold_project, "rust");
    let gen_out = r.dla(&["harness", "gen", "--lang", "rust", "--driver", "--next"]);
    let edit = r.p.join(gen_out.json["summary"]["edit"].as_str().unwrap());
    let text =
        rust_fill(NO_SETUP, "ringed::submit(key as u32);")(fs::read_to_string(&edit).unwrap());
    fs::write(&edit, text).unwrap();
    // One step is 440 units and the series 8 rounds of them (3520): the buffer of 3000 slots is
    // not full after one step.
    let manifest: Value = serde_json::from_str(
        &fs::read_to_string(r.run_dir.join("harness/H1/harness.json")).unwrap(),
    )
    .unwrap();
    let (step, rounds) = (
        manifest["step"].as_u64().unwrap(),
        manifest["iterations"].as_u64().unwrap(),
    );
    assert!(step < 3000 && 3000 < step * rounds, "{manifest}");
    let run = r.dla(&["harness", "run", "H1", "--mode", "both"]);
    let series = run.json["summary"]["series"][0]
        .as_str()
        .unwrap()
        .to_owned();
    let v = r.verdict(&series);
    assert_eq!(v["verdict"], "executed", "{v}");
    let rec = r.executed("H1", &series);
    assert_eq!(rec["fresh_units"], step * rounds, "{rec}");
    let line = &rec["lines"][0];
    assert!(line["count"].as_u64().unwrap() > 0, "{rec}");
    // Per unit, the writer ran 520 times in 3520 units: it feeds the holder, so the verdict
    // is not the one a rare writer gets.
    assert!(line["fresh"].as_u64().unwrap() > 0, "{rec}");
    let said = fs::read_to_string(r.run_dir.join(format!("harness/H1/run-{series}.json"))).unwrap();
    assert!(
        said.contains(&format!("was taken again at {} units", step * rounds))
            && said.contains("a writer that starts after a threshold"),
        "{said}"
    );
}

#[test]
fn a_longer_coverage_run_records_the_units_the_driver_did_when_it_lowered_its_step() {
    if !rust_ready() {
        return;
    }
    let r = Proj::new(rust_threshold_project, "rust");
    let gen_out = r.dla(&["harness", "gen", "--lang", "rust", "--driver", "--next"]);
    let edit = r.p.join(gen_out.json["summary"]["edit"].as_str().unwrap());
    // A slow unit: the series does not fit the time limit of the harness, so the driver lowers
    // its step in the longer coverage process (it gets the time left of the limit) and exits 0.
    let text = rust_fill(
        NO_SETUP,
        "std::thread::sleep(std::time::Duration::from_millis(4));\n    ringed::submit(key as u32);",
    )(fs::read_to_string(&edit).unwrap());
    fs::write(&edit, text).unwrap();
    let file = r.run_dir.join("harness/H1/harness.json");
    let mut manifest: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    manifest["timeout_secs"] = 20.into();
    fs::write(&file, manifest.to_string()).unwrap();
    let (step, rounds) = (
        manifest["step"].as_u64().unwrap(),
        manifest["iterations"].as_u64().unwrap(),
    );
    let run = r.dla(&["harness", "run", "H1", "--mode", "both"]);
    let series = run.json["summary"]["series"][0]
        .as_str()
        .unwrap()
        .to_owned();
    let rec = r.executed("H1", &series);
    let units = rec["fresh_units"].as_u64().unwrap();
    // The units are what the driver did (read from its own dump), not step times the rounds.
    assert!(units > step && units < step * rounds, "{rec}");
    let said = fs::read_to_string(r.run_dir.join(format!("harness/H1/run-{series}.json"))).unwrap();
    assert!(
        said.contains(&format!("was taken again at {units} units"))
            && said.contains("the driver did"),
        "{said}"
    );
}

#[test]
fn a_rust_cache_without_the_current_writer_line_is_taken_again() {
    if !rust_ready() {
        return;
    }
    let r = Proj::new(rust_threshold_project, "rust");
    let gen_out = r.dla(&["harness", "gen", "--lang", "rust", "--driver", "--next"]);
    let edit = r.p.join(gen_out.json["summary"]["edit"].as_str().unwrap());
    fs::write(
        &edit,
        rust_fill(NO_SETUP, "ringed::submit(key as u32);")(fs::read_to_string(&edit).unwrap()),
    )
    .unwrap();
    let hdir = r.run_dir.join("harness/H1");
    let file = hdir.join("cov/p1-fresh-cover.rust.json");
    let build_log = hdir.join("logs/p1-fresh-cover-build.log");
    let run_said =
        |series: &str| fs::read_to_string(hdir.join(format!("run-{series}.json"))).unwrap();
    let first = r.run_series("H1");
    assert!(run_said(&first).contains("was taken again at"));
    assert!(hdir.join("cov/p1-fresh-cover.key.json").is_file());
    let (stamp, built) = (mtime(&file), mtime(&build_log));
    // The same driver: both modes reuse their profile; no build, no process.
    let second = r.run_series("H1");
    let said = run_said(&second);
    assert_eq!(
        said.matches("was reused from an earlier run of this driver")
            .count(),
        2,
        "{said}"
    );
    assert!(said.contains("from an earlier run: the coverage of p1-fresh-cover was taken again"));
    assert_eq!((mtime(&file), mtime(&build_log)), (stamp, built));
    // A profile that lacks a writer line the targets have is not enough.
    let mut doc: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert!(!doc["lines"].as_array().unwrap().is_empty(), "{doc}");
    doc["lines"] = Value::Array(Vec::new());
    fs::write(&file, doc.to_string()).unwrap();
    let third = r.run_series("H1");
    let said = run_said(&third);
    assert!(
        said.contains("the cached coverage of p1-fresh-cover was not used: it did not count every writer line of the targets"),
        "{said}"
    );
    let doc: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert!(!doc["lines"].as_array().unwrap().is_empty(), "{doc}");
}

#[test]
fn a_rust_longer_coverage_run_that_failed_is_not_taken_and_not_tried_again() {
    if !rust_ready() {
        return;
    }
    let r = Proj::new(rust_threshold_project, "rust");
    let gen_out = r.dla(&["harness", "gen", "--lang", "rust", "--driver", "--next"]);
    let edit = r.p.join(gen_out.json["summary"]["edit"].as_str().unwrap());
    // A coverage process (it has a profile file name in its environment) that is asked for more
    // than a thousand units exits 1 after the profile of the units it did is written.
    let unit = "static DONE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);\n    if std::env::var_os(\"LLVM_PROFILE_FILE\").is_some() && DONE.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 1000 {\n        std::process::exit(1);\n    }\n    ringed::submit(key as u32);";
    fs::write(
        &edit,
        rust_fill(NO_SETUP, unit)(fs::read_to_string(&edit).unwrap()),
    )
    .unwrap();
    let hdir = r.run_dir.join("harness/H1");
    let manifest: Value =
        serde_json::from_str(&fs::read_to_string(hdir.join("harness.json")).unwrap()).unwrap();
    let step = manifest["step"].as_u64().unwrap();
    let said = |series: &str| fs::read_to_string(hdir.join(format!("run-{series}.json"))).unwrap();
    let first = r.run_series("H1");
    let text = said(&first);
    assert!(text.contains("could not be taken again at"), "{text}");
    assert!(!text.contains("was taken again at"), "{text}");
    // The counts of the first process stay.
    let rec = r.executed("H1", &first);
    assert_eq!(rec["fresh_units"], step, "{rec}");
    let side: Value = serde_json::from_str(
        &fs::read_to_string(hdir.join("cov/p1-fresh-cover.key.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(side["failed"].as_array().unwrap().len(), 1, "{side}");
    assert_eq!(side["longer_asked"], 0, "{side}");
    // The next run reuses the first counts and does not try the longer run again.
    let build_log = hdir.join("logs/p1-fresh-cover-long.log");
    let tried = mtime(&build_log);
    let second = r.run_series("H1");
    let text = said(&second);
    assert!(
        text.contains("that run failed in an earlier run of this driver"),
        "{text}"
    );
    assert_eq!(mtime(&build_log), tried);
}

#[test]
fn a_rust_writer_that_ran_in_one_step_is_not_counted_again() {
    if !rust_ready() {
        return;
    }
    let r = Proj::new(rust_project, "rust");
    let gen_out = r.dla(&["harness", "gen", "--lang", "rust", "--driver", "--next"]);
    let edit = r.p.join(gen_out.json["summary"]["edit"].as_str().unwrap());
    let text =
        rust_fill(NO_SETUP, "gated::submit(key as u32);")(fs::read_to_string(&edit).unwrap());
    fs::write(&edit, text).unwrap();
    let run = r.dla(&["harness", "run", "H1", "--mode", "both"]);
    assert!(!run.text.contains("was taken again"), "{}", run.text);
    let series = run.json["summary"]["series"][0]
        .as_str()
        .unwrap()
        .to_owned();
    let rec = r.executed("H1", &series);
    assert_eq!(rec["fresh_units"], 440, "{rec}");
}

#[test]
fn a_rust_driver_that_leaves_the_guard_open_runs_the_writer_and_reads_as_before() {
    if !rust_ready() {
        return;
    }
    let r = Proj::new(rust_project, "rust");
    r.driver(
        "rust",
        "dla_harness.rs",
        &rust_fill(NO_SETUP, "gated::submit(key as u32);"),
    );
    let v = r.verdict("S1");
    assert_eq!(v["verdict"], "executed", "{v}");
    assert_eq!(
        v["detail"],
        "function submit at src/lib.rs:15 was executed; a line that adds to the holder ran"
    );
    assert!(v.get("remedy").is_none(), "{v}");
    // The line ran at least once per unit of one step (it ran, so the coverage was not taken again).
    let rec = r.executed("H1", "S1");
    let line = &rec["lines"][0];
    assert_eq!(line["line"], 19, "{rec}");
    assert!(line["count"].as_u64().unwrap() >= 100, "{rec}");
    let row = r.row();
    assert_eq!(row["harnesses"]["H1"], "executed", "{row}");
    assert!(row.get("focus").is_none(), "{row}");
}

#[test]
fn two_rust_drivers_that_never_run_the_writer_settle_it_and_the_remedy_says_so() {
    if !rust_ready() {
        return;
    }
    let r = Proj::new(rust_project, "rust");
    r.driver(
        "rust",
        "dla_harness.rs",
        &rust_fill(START_DRAIN, "gated::submit(key as u32);"),
    );
    assert_eq!(r.verdict("S1")["verdict"], "writer_not_executed");
    // The focus harness with another driver that still closes the guard, by another set-up
    // (the same set-up would leave the target pending: see the Node scene below).
    r.driver(
        "rust",
        "dla_harness.rs",
        &rust_fill(
            "    gated::start_drain();\n    let _again = 1;\n    State {}",
            "gated::submit(key as u32 + 1);",
        ),
    );
    let v = r.verdict("S3");
    assert_eq!(v["verdict"], "writer_not_executed", "{v}");
    let row = r.row();
    assert_eq!(row["settled_by"], "not_reached", "{row}");
    let rest = r.dla(&["ledger", "close-rest"]);
    assert_eq!(rest.json["closed"], 1, "{}", rest.text);
    // The disposition `close-rest` wrote says the lines that add to the holder never ran.
    let ledger = fs::read_to_string(r.run_dir.join("ledger.jsonl")).unwrap();
    let transition = ledger
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["type"] == "transition" && v["finding"] == "F1")
        .expect("F1 was dispositioned");
    let remedy = transition["remedy"].as_str().unwrap();
    assert!(
        remedy.contains("its function ran but the lines that add to the holder never ran")
            && remedy.contains("puts the object in the state in which those lines run"),
        "{remedy}"
    );
    assert!(remedy.starts_with("targeted in H1 and H2"), "{remedy}");
}

// ---------------------------------------------------------------------------------------
// Go

fn go_project(dir: &Path) {
    write(dir, "go.mod", "module example.test/gated\n\ngo 1.21\n");
    write(
        dir,
        "registry/registry.go",
        "package registry\n\nimport (\n\t\"errors\"\n\t\"sync\"\n\t\"sync/atomic\"\n)\n\n// Counter is one entry of a registry.\ntype Counter struct{ name string }\n\n// Registry hands out counters; until a delegate is set it keeps each one it made.\ntype Registry struct {\n\tdelegate    atomic.Value\n\tmtx         sync.Mutex\n\tentries []*Counter\n}\n\n// SetDelegate makes later calls go to the delegate and keep nothing.\nfunc (m *Registry) SetDelegate(d func(string) (*Counter, error)) {\n\tm.delegate.Store(d)\n}\n\n// NewCounter returns a counter by name.\nfunc (m *Registry) NewCounter(name string) (*Counter, error) {\n\tif del, ok := m.delegate.Load().(func(string) (*Counter, error)); ok {\n\t\treturn del(name)\n\t}\n\tif name == \"\" {\n\t\treturn nil, errors.New(\"empty name\")\n\t}\n\tm.mtx.Lock()\n\tdefer m.mtx.Unlock()\n\tc := &Counter{name: name}\n\tm.entries = append(m.entries, c)\n\treturn c, nil\n}\n\n// NewRegistry makes a registry.\nfunc NewRegistry() *Registry { return &Registry{} }\n",
    );
}

fn go_fill(delegate: bool) -> impl Fn(String) -> String {
    move |t| {
        let set = if delegate {
            "\tdlaReg.SetDelegate(func(string) (*Counter, error) { return nil, nil })\n"
        } else {
            ""
        };
        let mut t = t
            .replace(
                "\tpanic(\"DLA-HOOK setup has not been filled in\")",
                &format!("\tdlaReg = NewRegistry()\n{set}\tdlaTrack(dlaReg)"),
            )
            .replace(
                "\tpanic(\"DLA-HOOK unit has not been filled in\")",
                "\t_, _ = dlaReg.NewCounter(\"c\" + dlastrconv.Itoa(key))",
            );
        t.push_str("\nvar dlaReg *Registry\n");
        t
    }
}

#[test]
fn a_go_driver_that_sets_the_delegate_reads_writer_not_executed() {
    if !have("go", "version") {
        return;
    }
    let r = Proj::new(go_project, "go");
    r.driver("go", "zz_dla_driver_test.go", &go_fill(true));
    let v = r.verdict("S1");
    assert_eq!(v["verdict"], "writer_not_executed", "{v}");
    assert!(
        v["detail"].as_str().unwrap().starts_with(
            "function NewCounter at registry/registry.go:25 ran; the lines that add to the holder did not: :35 0"
        ),
        "{v}"
    );
    let rec = r.executed("H1", "S1");
    assert_eq!(
        rec["lines"],
        serde_json::json!([{"file": "registry/registry.go", "line": 35, "count": 0}]),
        "{rec}"
    );
    r.queue_keeps_the_target_and_the_next_block_shows_the_lines(
        "go",
        "m.entries = append(m.entries, c)",
        &[
            "29: if name == \"\" {",
            "26: if del, ok := m.delegate.Load().(func(string) (*Counter, error)); ok {",
        ],
    );
}

/// A registry that keeps an entry only after its first 3000 calls (a bounded buffer that has to
/// fill first).
fn go_threshold_project(dir: &Path) {
    write(dir, "go.mod", "module example.test/gated\n\ngo 1.21\n");
    write(
        dir,
        "registry/registry.go",
        "package registry\n\nimport \"sync\"\n\n// Counter is one entry of a registry.\ntype Counter struct{ name string }\n\n// Registry hands out counters; past its first 3000 calls it keeps each one it made.\ntype Registry struct {\n\tmtx     sync.Mutex\n\tcalls   int\n\tentries []*Counter\n}\n\n// NewCounter returns a counter by name.\nfunc (m *Registry) NewCounter(name string) (*Counter, error) {\n\tm.mtx.Lock()\n\tdefer m.mtx.Unlock()\n\tm.calls++\n\tc := &Counter{name: name}\n\tif m.calls <= 3000 {\n\t\treturn c, nil\n\t}\n\tm.entries = append(m.entries, c)\n\treturn c, nil\n}\n\n// NewRegistry makes a registry.\nfunc NewRegistry() *Registry { return &Registry{} }\n",
    );
}

#[test]
fn a_go_writer_that_starts_after_a_threshold_is_counted_at_the_series_length() {
    if !have("go", "version") {
        return;
    }
    let r = Proj::new(go_threshold_project, "go");
    let gen_out = r.dla(&["harness", "gen", "--lang", "go", "--driver", "--next"]);
    let edit = r.p.join(gen_out.json["summary"]["edit"].as_str().unwrap());
    let text = go_fill(false)(fs::read_to_string(&edit).unwrap());
    fs::write(&edit, text).unwrap();
    let manifest: Value = serde_json::from_str(
        &fs::read_to_string(r.run_dir.join("harness/H1/harness.json")).unwrap(),
    )
    .unwrap();
    let (step, rounds) = (
        manifest["step"].as_u64().unwrap(),
        manifest["iterations"].as_u64().unwrap(),
    );
    assert!(step < 3000 && 3000 < step * rounds, "{manifest}");
    let run = r.dla(&["harness", "run", "H1", "--mode", "both"]);
    let series = run.json["summary"]["series"][0]
        .as_str()
        .unwrap()
        .to_owned();
    let rec = r.executed("H1", &series);
    let line = rec["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["line"] == 24)
        .unwrap_or_else(|| panic!("{rec}"));
    assert!(line["count"].as_u64().unwrap() > 0, "{rec}");
    let said = fs::read_to_string(r.run_dir.join(format!("harness/H1/run-{series}.json"))).unwrap();
    // The units in the note are what the driver did (its own dump), which can be more than
    // step times the rounds: a Go driver keeps one warm-up round.
    let units: u64 = said
        .split("was taken again at ")
        .nth(1)
        .and_then(|t| t.split(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("{said}"));
    let dump = fs::read_to_string(r.run_dir.join("harness/H1/out/p1-fresh-cover/dump.jsonl"))
        .unwrap_or_else(|e| panic!("{e}: {said}"));
    let did = dump
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["phase"] == "checkpoint")
        .filter_map(|v| v["x"].as_u64())
        .max()
        .unwrap();
    assert_eq!(units, did, "{said}");
}

/// The modification time of a file, as a stamp to compare.
fn mtime(path: &Path) -> std::time::SystemTime {
    fs::metadata(path)
        .unwrap_or_else(|e| panic!("{path:?}: {e}"))
        .modified()
        .unwrap()
}

#[test]
fn a_go_threshold_writer_is_counted_after_the_cache_reuse_in_alloc_test() {
    if !have("go", "version") {
        return;
    }
    let r = Proj::new(go_threshold_project, "go");
    let gen_out = r.dla(&["harness", "gen", "--lang", "go", "--driver", "--next"]);
    let edit = r.p.join(gen_out.json["summary"]["edit"].as_str().unwrap());
    fs::write(&edit, go_fill(false)(fs::read_to_string(&edit).unwrap())).unwrap();
    let cov = r.run_dir.join("harness/H1/cov");
    let count_of = |rec: &Value| {
        rec["lines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["line"] == 24)
            .unwrap_or_else(|| panic!("{rec}"))["count"]
            .as_u64()
            .unwrap()
    };
    let first = r.run_series("H1");
    let count = count_of(&r.executed("H1", &first));
    assert!(count > 0);
    let profile = cov.join("p1-fresh-cover.out");
    let (bytes, stamp) = (fs::read(&profile).unwrap(), mtime(&profile));
    assert!(cov.join("p1-fresh-cover.key.json").is_file());
    // The same driver again: both key modes reuse their profile and the line counts the same.
    let second = r.run_series("H1");
    assert_ne!(first, second);
    let said = fs::read_to_string(r.run_dir.join(format!("harness/H1/run-{second}.json"))).unwrap();
    assert_eq!(
        said.matches("was reused from an earlier run of this driver")
            .count(),
        2,
        "{said}"
    );
    assert!(
        said.contains("from an earlier run: the coverage of p1-fresh-cover was taken again"),
        "{said}"
    );
    assert_eq!(count_of(&r.executed("H1", &second)), count);
    assert_eq!(mtime(&profile), stamp);
    // An alloc-test of the finding asks for more rounds, but its writer line counted more than
    // 0: no coverage process is taken again, and the line is still counted.
    r.dla(&["alloc-test", "H1", "--finding", "F1"]);
    assert_eq!(mtime(&profile), stamp);
    assert_eq!(fs::read(&profile).unwrap(), bytes);
    let latest: Value = serde_json::from_str(
        &fs::read_to_string(r.run_dir.join("harness/H1/executed.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(count_of(&latest), count, "{latest}");
}

#[test]
fn a_go_driver_that_leaves_the_delegate_unset_grows_the_field() {
    if !have("go", "version") {
        return;
    }
    let r = Proj::new(go_project, "go");
    r.driver("go", "zz_dla_driver_test.go", &go_fill(false));
    let v = r.verdict("S1");
    assert_eq!(v["verdict"], "grew", "{v}");
    let rec = r.executed("H1", "S1");
    assert_eq!(rec["lines"][0]["line"], 35, "{rec}");
    assert!(rec["lines"][0]["count"].as_u64().unwrap() > 0, "{rec}");
}

// ---------------------------------------------------------------------------------------
// Node

fn node_project(dir: &Path) {
    write(
        dir,
        "package.json",
        "{\"name\":\"gated\",\"version\":\"1.0.0\",\"main\":\"src/queue.js\"}\n",
    );
    write(
        dir,
        "src/queue.js",
        "'use strict';\n\nconst pending = [];\nlet draining = false;\n\nfunction startDrain() {\n  draining = true;\n}\n\nfunction submit(value) {\n  if (draining) {\n    return;\n  }\n  pending.push(value);\n}\n\nmodule.exports = { submit, startDrain };\n",
    );
    let ok = Std::new("git")
        .arg("-C")
        .arg(dir)
        .args(["init", "-q"])
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(ok, "git init failed");
    let ok = Std::new("git")
        .arg("-C")
        .arg(dir)
        .args(["add", "-A"])
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(ok, "git add failed");
}

fn node_fill(drain: bool) -> impl Fn(String) -> String {
    move |t| {
        let setup = if drain {
            "  state.q = projectRequire('src/queue.js');\n  state.q.startDrain();"
        } else {
            "  state.q = projectRequire('src/queue.js');"
        };
        t.replace(
            "  throw new Error('DLA-HOOK setup has not been filled in');",
            setup,
        )
        .replace(
            "  throw new Error('DLA-HOOK unit has not been filled in');",
            "  state.q.submit(key);",
        )
    }
}

#[test]
fn a_node_function_whose_writer_sits_in_a_branch_that_never_ran_reads_writer_not_executed() {
    if !have("node", "--version") || !have("git", "--version") {
        return;
    }
    let r = Proj::new(node_project, "node");
    r.driver("node", "dla-harness.cjs", &node_fill(true));
    let v = r.verdict("S1");
    assert_eq!(v["verdict"], "writer_not_executed", "{v}");
    assert!(
        v["detail"].as_str().unwrap().starts_with(
            "function submit at src/queue.js:10 ran; the lines that add to the holder did not: :14 0"
        ),
        "{v}"
    );
    let rec = r.executed("H1", "S1");
    assert_eq!(
        rec["lines"],
        serde_json::json!([{"file": "src/queue.js", "line": 14, "count": 0}]),
        "{rec}"
    );
    r.queue_keeps_the_target_and_the_next_block_shows_the_lines(
        "node",
        "pending.push(value);",
        &["11: if (draining) {"],
    );
}

#[test]
fn a_node_driver_that_never_drains_runs_the_writer() {
    if !have("node", "--version") || !have("git", "--version") {
        return;
    }
    let r = Proj::new(node_project, "node");
    r.driver("node", "dla-harness.cjs", &node_fill(false));
    let v = r.verdict("S1");
    assert_ne!(v["verdict"], "writer_not_executed", "{v}");
    let rec = r.executed("H1", "S1");
    assert!(rec["lines"][0]["count"].as_u64().unwrap() > 0, "{rec}");
}

// ---------------------------------------------------------------------------------------
// A guarded writer is "not reached" only after drivers with different set-ups missed it

/// The Node driver with the set-up lines `setup` and the unit `unit`.
fn node_fill_with(setup: &'static str, unit: &'static str) -> impl Fn(String) -> String {
    move |t| {
        t.replace(
            "  throw new Error('DLA-HOOK setup has not been filled in');",
            &format!("  state.q = projectRequire('src/queue.js');\n{setup}"),
        )
        .replace(
            "  throw new Error('DLA-HOOK unit has not been filled in');",
            unit,
        )
    }
}

const NODE_DRAIN: &str = "  state.q.startDrain();";

#[test]
fn two_drivers_with_one_setup_do_not_settle_a_guarded_writer_a_third_with_another_setup_does() {
    if !have("node", "--version") || !have("git", "--version") {
        return;
    }
    let r = Proj::new(node_project, "node");
    let s1 = r.driver_series(
        "node",
        "dla-harness.cjs",
        &node_fill_with(NODE_DRAIN, "  state.q.submit(key);"),
    );
    assert_eq!(r.verdict(&s1)["verdict"], "writer_not_executed");
    r.capture_if_the_gate_asks("H1");
    // The focus harness copies the set-up and loops the unit: the lines still do not run.
    let s2 = r.driver_series(
        "node",
        "dla-harness.cjs",
        &node_fill_with(
            "  // the same set-up as H1\n  state.q.startDrain();",
            "  for (let n = 0; n < 8; n++) state.q.submit(key * 8 + n);",
        ),
    );
    assert_eq!(r.verdict(&s2)["verdict"], "writer_not_executed");
    // Two different drivers missed it, with one set-up: it stays pending, and says why.
    let row = r.row();
    assert!(row.get("settled_by").is_none(), "{row}");
    let focus = row["focus"].as_str().unwrap();
    assert!(
        focus.contains("H1 and H2 missed its adding lines with the same set-up")
            && focus.contains("F1: change `setup()`: leave out what consumes or resets the state (absent, not slowed")
            && focus.contains("or resolve F1 with the reason the state cannot be reached"),
        "{row}"
    );
    let rest = r.dla(&["ledger", "close-rest"]);
    assert_eq!(rest.json["closed"], 0, "{}", rest.text);
    assert!(
        rest.text.contains("with the same set-up"),
        "close-rest names the set-up: {}",
        rest.text
    );
    // The trend names it in its next step.
    let trend = r.dla(&["trend", &s2]);
    assert!(
        trend.text.contains("with the same set-up"),
        "{}",
        trend.text
    ); // The entry is cut by the output bound: it opens with the action.
    let entry = trend.json["next"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .find(|n| n.contains("with the same set-up"))
        .unwrap_or_else(|| panic!("{}", trend.text));
    let head: String = entry.chars().take(160).collect();
    assert!(
        head.starts_with("F1: change `setup()`: leave out")
            && head.contains("leave out")
            && head.contains("absent"),
        "{entry}"
    );
    // The next focus harness's block says it, beside the guard line.
    r.capture_if_the_gate_asks("H2");
    let next = r.dla(&["harness", "gen", "--lang", "node", "--driver", "--next"]);
    let block =
        fs::read_to_string(r.p.join(next.json["summary"]["edit"].as_str().unwrap())).unwrap();
    assert!(
        block.contains("missed its adding lines with the same set-up; the guard above them (line 11: if (draining) {)"),
        "{block}"
    );
    // The target's first line under its own names the change and where it is made: the set-up
    // function of this runtime's skeleton, with the consumer absent (not slowed).
    let lines: Vec<&str> = block.lines().collect();
    let at = lines
        .iter()
        .position(|l| l.contains("F1 at "))
        .unwrap_or_else(|| panic!("no target line in {block}"));
    let first = lines[at + 1];
    assert!(
        first.contains("F1: change `setup()`: leave out what consumes or resets the state (absent, not slowed: a slow consumer still drains it)")
            && first.contains("`async function setup()` in dla-harness.cjs"),
        "the first line of a held target: {first}"
    );
    // A third driver whose set-up differs and still closes the guard lets the target close.
    let h = next.json["summary"]["harness"].as_str().unwrap().to_owned();
    let edit = r.p.join(next.json["summary"]["edit"].as_str().unwrap());
    let text = node_fill_with(
        "  state.q.startDrain();\n  state.also = 1;",
        "  state.q.submit(key + 5);",
    )(fs::read_to_string(&edit).unwrap());
    fs::write(&edit, text).unwrap();
    let s3 = r.run_series(&h);
    assert_eq!(r.verdict(&s3)["verdict"], "writer_not_executed");
    let row = r.row();
    assert_eq!(row["settled_by"], "not_reached", "{row}");
    let rest = r.dla(&["ledger", "close-rest"]);
    assert_eq!(rest.json["closed"], 1, "{}", rest.text);
}

#[test]
fn a_driver_whose_setup_leaves_the_guard_open_grows_the_holder_the_others_missed() {
    if !have("node", "--version") || !have("git", "--version") {
        return;
    }
    let r = Proj::new(node_project, "node");
    let s1 = r.driver_series(
        "node",
        "dla-harness.cjs",
        &node_fill_with(NODE_DRAIN, "  state.q.submit(key);"),
    );
    assert_eq!(r.verdict(&s1)["verdict"], "writer_not_executed");
    r.capture_if_the_gate_asks("H1");
    // The set-up leaves out what closes the guard: the writer lines run and the holder grows.
    let s2 = r.driver_series(
        "node",
        "dla-harness.cjs",
        &node_fill_with("", "  state.q.submit(key);"),
    );
    assert_eq!(r.verdict(&s2)["verdict"], "grew");
}
