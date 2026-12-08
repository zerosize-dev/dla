//! Where `dla install` puts tools, and that the readers find them there. A sandboxed Claude
//! Code session keeps the plugin data directory read-only; the tests make that directory
//! unusable by putting `DLA_DATA_DIR` below a regular file, which fails for root too.

#![cfg(unix)]

use std::{
    fs,
    path::{Path, PathBuf},
};

use assert_cmd::Command;
use serde_json::Value;

fn command(project: &Path, data: &Path, path: Option<&Path>) -> Command {
    let mut c = Command::cargo_bin("dla").unwrap();
    c.arg("--project").arg(project);
    for var in [
        "DLA_RUN",
        "DLA_WORKER",
        "DLA_DEFAULT_BUDGET",
        "DLA_CONSENT_RAW_VALUES",
        "DLA_TOOLS_DIR",
        "CLAUDE_SESSION_ID",
        "CLAUDE_CODE_SESSION_ID",
    ] {
        c.env_remove(var);
    }
    c.env("DLA_CONSENT_TIERS", "1,2,3");
    c.env("DLA_DATA_DIR", data);
    if let Some(p) = path {
        c.env("PATH", p);
    }
    c
}

struct Fx {
    _dir: tempfile::TempDir,
    project: PathBuf,
    /// A plugin data directory that cannot be created.
    blocked: PathBuf,
    /// A plugin data directory that can.
    open: PathBuf,
}

fn fixture() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("proj");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("a.py"), "def f():\n    pass\n").unwrap();
    let blocker = dir.path().join("blocker");
    fs::write(&blocker, "a regular file").unwrap();
    let fx = Fx {
        blocked: blocker.join("data"),
        open: dir.path().join("data"),
        project,
        _dir: dir,
    };
    let o = command(&fx.project, &fx.open, None)
        .args(["run", "init", "--session-id", "t"])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
    fx
}

fn json(out: &std::process::Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!("{e}: {}", String::from_utf8_lossy(&out.stdout));
    })
}

fn install_dla(fx: &Fx, data: &Path, tools_override: Option<&Path>) -> (bool, Value) {
    let mut c = command(&fx.project, data, None);
    if let Some(t) = tools_override {
        c.env("DLA_TOOLS_DIR", t);
    }
    let o = c.args(["install", "dla"]).output().unwrap();
    (o.status.success(), json(&o))
}

#[test]
fn an_unwritable_plugin_data_directory_sends_the_install_to_the_project() {
    let fx = fixture();
    let (ok, v) = install_dla(&fx, &fx.blocked, None);
    assert!(ok, "{v}");
    let s = &v["summary"];
    let dir = s["tools_dir"].as_str().unwrap();
    assert!(dir.ends_with("/proj/.dla/tools"), "{dir}");
    assert!(Path::new(dir).join(".install.lock").is_file());
    let note = s["tools_dir_note"].as_str().unwrap();
    assert!(
        note.contains("not writable") && note.contains(".dla/tools"),
        "{note}"
    );
    assert!(!fx.blocked.exists());
}

#[test]
fn a_writable_plugin_data_directory_stays_the_install_directory_without_a_note() {
    let fx = fixture();
    let (ok, v) = install_dla(&fx, &fx.open, None);
    assert!(ok, "{v}");
    let dir = v["summary"]["tools_dir"].as_str().unwrap();
    assert!(
        dir.ends_with("/data/tools") && !dir.contains(".dla"),
        "{dir}"
    );
    assert!(v["summary"].get("tools_dir_note").is_none(), "{v}");
    assert!(!fx.project.join(".dla/tools").exists());
}

#[test]
fn dla_tools_dir_wins_over_both() {
    let fx = fixture();
    let over = fx.project.parent().unwrap().join("elsewhere");
    for data in [&fx.blocked, &fx.open] {
        let (ok, v) = install_dla(&fx, data, Some(&over));
        assert!(ok, "{v}");
        let dir = v["summary"]["tools_dir"].as_str().unwrap();
        assert!(dir.ends_with("/elsewhere"), "{dir}");
        assert!(v["summary"].get("tools_dir_note").is_none(), "{v}");
    }
    assert!(over.join(".install.lock").is_file());
    assert!(!fx.project.join(".dla/tools").exists());
}

fn fake_ruff(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("venv/bin");
    fs::create_dir_all(&bin).unwrap();
    let f = bin.join("ruff");
    fs::write(&f, "#!/bin/sh\necho 'ruff 0.9.9'\n").unwrap();
    fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
}

fn ruff_row(fx: &Fx, data: &Path, empty_path: &Path) -> Value {
    let o = command(&fx.project, data, Some(empty_path))
        .args(["probe"])
        .output()
        .unwrap();
    let v = json(&o);
    let tools = v["summary"]["tools"].clone();
    let probe = fs::read_to_string(
        fs::read_dir(fx.project.join(".dla"))
            .unwrap()
            .flatten()
            .map(|e| e.path().join("probe/probe.json"))
            .find(|p| p.is_file())
            .unwrap_or_else(|| panic!("no probe.json: {v} {tools}")),
    )
    .unwrap();
    let report: Value = serde_json::from_str(&probe).unwrap();
    report["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "ruff")
        .cloned()
        .unwrap_or(Value::Null)
}

#[test]
fn a_tool_in_the_project_fallback_is_found_by_the_readers() {
    let fx = fixture();
    let empty_path = tempfile::tempdir().unwrap();
    // Nothing installed anywhere yet.
    let row = ruff_row(&fx, &fx.blocked, empty_path.path());
    assert_eq!(row["available"], false, "{row}");
    fake_ruff(&fx.project.join(".dla/tools"));
    let row = ruff_row(&fx, &fx.blocked, empty_path.path());
    assert_eq!(row["available"], true, "{row}");
    assert_eq!(row["source"], "tools-dir", "{row}");
    assert!(
        row["path"]
            .as_str()
            .unwrap()
            .contains("/.dla/tools/venv/bin/ruff"),
        "{row}"
    );
}

#[test]
fn a_tool_in_the_default_is_found_when_the_project_fallback_exists_too() {
    let fx = fixture();
    let empty_path = tempfile::tempdir().unwrap();
    fake_ruff(&fx.open.join("tools"));
    // The default is writable, so it is the install directory; the project's `.dla/tools`
    // (from an earlier sandboxed install) is searched after it.
    fs::create_dir_all(fx.project.join(".dla/tools")).unwrap();
    let row = ruff_row(&fx, &fx.open, empty_path.path());
    assert_eq!(row["available"], true, "{row}");
    assert!(
        row["path"]
            .as_str()
            .unwrap()
            .contains("/data/tools/venv/bin/ruff"),
        "{row}"
    );
}

#[test]
fn the_project_tools_directory_is_left_alone_and_is_no_run_or_source() {
    let fx = fixture();
    let (ok, v) = install_dla(&fx, &fx.blocked, None);
    assert!(ok, "{v}");
    // A source file inside the tools directory: the census must not count it.
    let tools = fx.project.join(".dla/tools");
    fs::write(tools.join("vendored.py"), "def g():\n    pass\n").unwrap();
    let before = list_tree(&tools);
    assert!(before.contains(&"vendored.py".to_owned()), "{before:?}");
    let empty_path = tempfile::tempdir().unwrap();
    let row = ruff_row(&fx, &fx.blocked, empty_path.path());
    assert_eq!(row["available"], false, "{row}");
    let probe = probe_json(&fx);
    assert_eq!(probe["runtimes"][0]["source_files"], 1, "{probe}");
    // The run commands name the run, not the tools directory.
    let o = command(&fx.project, &fx.blocked, None)
        .args(["run", "status"])
        .output()
        .unwrap();
    let s = json(&o);
    assert!(o.status.success(), "{s}");
    assert_ne!(s["run_id"], "tools", "{s}");
    let cur = fs::read_to_string(fx.project.join(".dla/current")).unwrap();
    assert_eq!(cur.trim(), s["run_id"].as_str().unwrap());
    assert_eq!(list_tree(&tools), before);
}

#[test]
fn looking_for_tools_creates_no_tools_directory() {
    let fx = fixture();
    let empty_path = tempfile::tempdir().unwrap();
    assert!(!fx.open.join("tools").exists());
    let _ = ruff_row(&fx, &fx.open, empty_path.path());
    assert!(!fx.open.join("tools").exists());
    assert!(!fx.project.join(".dla/tools").exists());
}

#[test]
fn a_relative_dla_tools_dir_is_recorded_as_an_absolute_path() {
    let fx = fixture();
    let mut c = command(&fx.project, &fx.open, None);
    c.current_dir(fx.project.parent().unwrap())
        .env("DLA_TOOLS_DIR", "rel-tools");
    let o = c.args(["install", "dla"]).output().unwrap();
    let v = json(&o);
    assert!(o.status.success(), "{v}");
    let dir = v["summary"]["tools_dir"].as_str().unwrap();
    assert!(
        Path::new(dir).is_absolute() && dir.ends_with("/rel-tools"),
        "{dir}"
    );
}

/// Every file and directory below `dir`, relative and sorted.
fn list_tree(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, at: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(at).unwrap().flatten() {
            let p = e.path();
            out.push(p.strip_prefix(base).unwrap().display().to_string());
            if p.is_dir() {
                walk(base, &p, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

fn probe_json(fx: &Fx) -> Value {
    let text = fs::read_dir(fx.project.join(".dla"))
        .unwrap()
        .flatten()
        .map(|e| e.path().join("probe/probe.json"))
        .find(|p| p.is_file())
        .expect("a probe.json");
    serde_json::from_str(&fs::read_to_string(text).unwrap()).unwrap()
}
