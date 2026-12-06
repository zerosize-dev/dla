//! A thread holder that holds the same set as a via holder is not a second finding: when the
//! via holder is dominated by that thread and keeps at least half of what the thread keeps,
//! the thread's column ties to the via holder's finding. Runs `dla summarize heap-graph` over
//! synthetic helper summaries.

use std::{fs, path::Path};

use assert_cmd::Command;
use serde_json::{Value, json};

const T0: u64 = 1_800_000_000_000;
const THREAD: &str = "thread:managed-1";
const VIA: &str = "field:Reports.ReportScheduler._timers";

fn dla(project: &Path) -> Command {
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
    ] {
        c.env_remove(var);
    }
    c
}

fn run(project: &Path, args: &[&str]) -> Value {
    let out = dla(project).args(args).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    assert_eq!(out.status.code(), Some(0), "{args:?}: {v}");
    v
}

/// One helper summary: the via holder keeps `via` bytes, the thread that dominates it
/// `thread` bytes; both grow with `i`.
fn summary(i: u64, via: u64, thread: u64) -> String {
    let text = include_str!("fixtures/summarize/dla-clrmd/heap-via.json");
    let mut v: Value = serde_json::from_str(text).unwrap();
    v["header"]["timestamp_ms"] = json!(T0 + 30_000 * i);
    v["header"]["taken"] = json!("in-run:90");
    v["holders"] = json!([{
        "key": THREAD,
        "kind": "thread",
        "owner_class": "managed-1",
        "retained": thread,
        "dominated_count": thread / 1000 + 5,
        "path": ["root thread managed-1", "stack local -> Reports.ReportScheduler"],
        "accumulation": {"class": "System.Threading.Timer[]", "children": 1000}
    }]);
    v["via_holders"][0]["retained"] = json!(via);
    v["via_holders"][0]["dominated_count"] = json!(via / 1000);
    serde_json::to_string_pretty(&v).unwrap()
}

/// Runs a series of `(via bytes, thread bytes)` and returns the output and the ledger text.
fn series(points: &[(u64, u64)]) -> (Value, String) {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("dumps")).unwrap();
    fs::write(dir.path().join("dumps/.keep"), "").unwrap();
    run(dir.path(), &["run", "init", "--session-id", "t"]);
    let mut args = vec!["summarize".to_owned(), "heap-graph".to_owned()];
    for (i, (via, thread)) in points.iter().enumerate() {
        let rel = format!("dumps/dotnet-{}.heap.json", i + 1);
        fs::write(dir.path().join(&rel), summary(i as u64 + 1, *via, *thread)).unwrap();
        args.push(rel);
    }
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let v = run(dir.path(), &a);
    let mut ledger = String::new();
    let mut stack = vec![dir.path().join(".dla")];
    while let Some(p) = stack.pop() {
        if p.is_dir() {
            stack.extend(fs::read_dir(&p).unwrap().map(|e| e.unwrap().path()));
        } else if p.file_name().is_some_and(|n| n == "ledger.jsonl") {
            ledger.push_str(&fs::read_to_string(&p).unwrap());
        }
    }
    (v, ledger)
}

fn findings_added(ledger: &str) -> Vec<Value> {
    ledger
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["type"] == "finding_added")
        .map(|v| v["finding"].clone())
        .collect()
}

/// The passing column `holder:<key>` of the series evidence in the ledger.
fn passed(ledger: &str, key: &str) -> Value {
    let column = format!("holder:{key}");
    ledger
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["type"] == "evidence" && v["kind"] == "growth-series")
        .filter_map(|v| v["result"]["passed"].as_array().cloned())
        .flatten()
        .find(|p| p["column"] == column)
        .unwrap_or_else(|| panic!("{column} did not pass: {ledger}"))
}

#[test]
fn a_thread_that_holds_the_same_set_ties_to_the_via_holders_finding() {
    let (v, ledger) = series(&[
        (2_000_000, 2_010_000),
        (3_000_000, 3_010_000),
        (5_000_000, 5_010_000),
    ]);
    assert_eq!(v["gate"], "pass", "{v}");
    let added = findings_added(&ledger);
    assert_eq!(added.len(), 1, "{added:?}");
    let via = passed(&ledger, VIA);
    let thread = passed(&ledger, THREAD);
    assert_eq!(via["finding"], thread["finding"], "{v}");
    assert_eq!(
        thread["tie"]["key"],
        format!("same set as {VIA}"),
        "{thread}"
    );
}

#[test]
fn a_via_holder_with_less_than_half_of_the_thread_keeps_two_findings() {
    let (v, ledger) = series(&[
        (1_000_000, 4_000_000),
        (1_500_000, 6_000_000),
        (2_000_000, 8_000_000),
    ]);
    assert_eq!(v["gate"], "pass", "{v}");
    assert_eq!(findings_added(&ledger).len(), 2, "{ledger}");
    assert_ne!(
        passed(&ledger, VIA)["finding"],
        passed(&ledger, THREAD)["finding"],
        "{v}"
    );
}

#[test]
fn a_thread_that_holds_no_via_holders_set_keeps_its_place_in_the_retained_order() {
    // The thread keeps four times what the via holder keeps, so it is not the same set: it is
    // the larger holder and is added first, as it was before the same-set rule.
    let (v, ledger) = series(&[
        (1_000_000, 4_000_000),
        (1_500_000, 6_000_000),
        (2_000_000, 8_000_000),
    ]);
    assert_eq!(v["gate"], "pass", "{v}");
    let added = findings_added(&ledger);
    assert_eq!(added.len(), 2, "{added:?}");
    assert_eq!(added[0]["owner"], THREAD, "{added:?}");
}
