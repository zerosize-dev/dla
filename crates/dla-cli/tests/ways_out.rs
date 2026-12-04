//! The ways-out lines of a driver block, through the binary: under a target's `removers:` line
//! the block names the endings of an object's life that reach no remover, and after the
//! targets it says once that some units must take such an ending.

use std::{fs, path::Path};

use assert_cmd::Command;
use serde_json::Value;

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

const TABLE: &str = "class Table:\n    _rows = {}\n\n    def add(self, k, v):\n        Table._rows[k] = v\n\n    def close(self, k):\n        self._drop(k)\n\n    def refuse(self, k):\n        self._send()\n\n    def release(self, k):\n        if k is None:\n            return\n        del Table._rows[k]\n\n    def _drop(self, k):\n        del Table._rows[k]\n\n    def _send(self):\n        pass\n";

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

fn ok(dir: &Path, args: &[&str]) -> Value {
    let o = command(dir).args(args).output().unwrap();
    let text = String::from_utf8(o.stdout).unwrap();
    assert!(o.status.success(), "{args:?}: {text}");
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

#[test]
fn the_block_of_a_python_driver_names_the_ending_that_reaches_no_remover() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "shop/__init__.py", "");
    write(dir.path(), "shop/table.py", TABLE);
    let o = command(dir.path())
        .env("DLA_CONSENT_TIERS", "1,2,3")
        .args(["run", "init", "--session-id", "t", "--budget", "3h"])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    let run_dir = dir.path().join(".dla").join(v["run_id"].as_str().unwrap());
    for a in [
        &["sweep", "--lang", "python"][..],
        &["census", "--lang", "python"][..],
        &["workload", "discover", "--lang", "python"][..],
    ] {
        ok(dir.path(), a);
    }
    let out = ok(
        dir.path(),
        &["harness", "gen", "--lang", "python", "--driver", "--next"],
    );
    let targets = out["summary"]["targets"].as_array().unwrap();
    assert!(!targets.is_empty(), "{out}");
    let driver = fs::read_to_string(run_dir.join("harness/H1/driver/dla_harness.py")).unwrap();
    for needle in [
        "# Ways out: a unit covers the life of the objects it touches (create, derive, use, end)",
        "#   ends without a remover: Table.refuse (shop/table.py:10) (calls matched by name, 3 deep)",
        "#   skipped: the remover at shop/table.py:16 is not reached when `k is None` (leaves at line 15)",
    ] {
        assert!(driver.contains(needle), "{needle}\n{driver}");
    }
    // `close` reaches a remover and the removers themselves are never listed; one line, once.
    assert!(
        !driver.contains("ends without a remover: Table.close"),
        "{driver}"
    );
    assert!(
        !driver.contains("ends without a remover: Table.release"),
        "{driver}"
    );
    assert!(!driver.contains("# Also:"), "{driver}");
    assert_eq!(driver.matches("# Ways out:").count(), 1, "{driver}");
    // The lines stand under the target's `removers:` line, and the summary carries them.
    let at = driver.find("#   removers:").unwrap();
    assert!(
        driver[at..].find("ends without a remover").unwrap() < 600,
        "{driver}"
    );
    // targets.json carries them as `ways_out`.
    let full: Value =
        serde_json::from_str(&fs::read_to_string(run_dir.join("harness/H1/targets.json")).unwrap())
            .unwrap();
    let ways: Vec<String> = full["targets"][0]["ways_out"]
        .as_array()
        .unwrap_or_else(|| panic!("{full}"))
        .iter()
        .map(|l| l.as_str().unwrap().to_owned())
        .collect();
    assert!(
        ways.iter()
            .any(|l| l.starts_with("ends without a remover: Table.refuse")),
        "{ways:?}"
    );
}
