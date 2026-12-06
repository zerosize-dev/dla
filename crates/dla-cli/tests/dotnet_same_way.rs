//! A .NET dump series compares dumps taken the same way: when at least three dumps were taken
//! while Main ran, the exit dumps are left out, because an exit dump cannot see objects held
//! by Main's locals. Runs `dla summarize heap-graph` over synthetic helper summaries.

use std::{fs, path::Path};

use assert_cmd::Command;
use serde_json::{Value, json};

const T0: u64 = 1_800_000_000_000;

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

/// One helper summary: the via holder grows with `bytes`, or is absent when `bytes` is 0.
fn summary(i: u64, taken: Option<&str>, bytes: u64) -> String {
    let text = include_str!("fixtures/summarize/dla-clrmd/heap-via.json");
    let mut v: Value = serde_json::from_str(text).unwrap();
    v["holders"] = json!([]);
    v["header"]["timestamp_ms"] = json!(T0 + 30_000 * i);
    if let Some(t) = taken {
        v["header"]["taken"] = json!(t);
    }
    if bytes == 0 {
        v.as_object_mut().unwrap().remove("via_holders");
    } else {
        v["via_holders"][0]["retained"] = json!(bytes);
        v["via_holders"][0]["dominated_count"] = json!(bytes / 1000);
    }
    serde_json::to_string_pretty(&v).unwrap()
}

/// Runs the series; the files are `(taken, retained bytes of the via holder)`.
fn series(files: &[(Option<&str>, u64)]) -> Value {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("dumps")).unwrap();
    fs::write(dir.path().join("dumps/.keep"), "").unwrap();
    run(dir.path(), &["run", "init", "--session-id", "t"]);
    let mut args = vec!["summarize".to_owned(), "heap-graph".to_owned()];
    for (i, (taken, bytes)) in files.iter().enumerate() {
        let rel = format!("dumps/dotnet-{}.heap.json", i + 1);
        fs::write(dir.path().join(&rel), summary(i as u64 + 1, *taken, *bytes)).unwrap();
        args.push(rel);
    }
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    run(dir.path(), &a)
}

fn left_out(v: &Value) -> Vec<String> {
    v["dumps_left_out"]
        .as_array()
        .map(|a| a.iter().map(|s| s.as_str().unwrap().to_owned()).collect())
        .unwrap_or_default()
}

#[test]
fn an_exit_dump_is_left_out_when_three_were_taken_in_the_run() {
    let v = series(&[
        (Some("exit"), 0),
        (Some("in-run:85"), 2_000_000),
        (Some("in-run:90"), 3_000_000),
        (Some("in-run:95"), 5_000_000),
    ]);
    assert_eq!(v["gate"], "pass", "{v}");
    assert_eq!(
        v["via_holders"][0]["key"],
        "field:Reports.ReportScheduler._timers"
    );
    let lines = left_out(&v);
    assert_eq!(lines.len(), 1, "{v}");
    assert!(
        lines[0].contains("dotnet-1.heap.json (x=1) left out"),
        "{lines:?}"
    );
    assert!(lines[0].contains("3 dumps of this series were taken while Main ran"));
    assert_eq!(v["dumps"].as_array().unwrap().len(), 3, "{v}");
    assert!(
        v["series"].as_str().is_some() || v["series"].is_object(),
        "{v}"
    );
}

#[test]
fn two_exit_and_two_in_run_dumps_keep_all_four() {
    let v = series(&[
        (Some("exit"), 1_000_000),
        (Some("in-run:85"), 2_000_000),
        (Some("exit"), 3_000_000),
        (Some("in-run:95"), 5_000_000),
    ]);
    assert!(left_out(&v).is_empty(), "{v}");
    assert_eq!(v["dumps"].as_array().unwrap().len(), 4, "{v}");
}

#[test]
fn a_dump_with_no_record_is_kept() {
    let v = series(&[
        (None, 0),
        (Some("in-run:85"), 2_000_000),
        (Some("in-run:90"), 3_000_000),
        (Some("in-run:95"), 5_000_000),
    ]);
    assert!(left_out(&v).is_empty(), "{v}");
    assert_eq!(v["dumps"].as_array().unwrap().len(), 4, "{v}");
    assert_eq!(v["gate"], "fail", "{v}");
    assert!(v.to_string().contains("holder absent from dump 1"), "{v}");
}

#[test]
fn a_series_of_exit_dumps_is_unchanged() {
    let v = series(&[
        (Some("exit"), 1_000_000),
        (Some("exit"), 2_000_000),
        (Some("exit"), 3_000_000),
    ]);
    assert!(left_out(&v).is_empty(), "{v}");
    assert_eq!(v["dumps"].as_array().unwrap().len(), 3, "{v}");
    assert_eq!(v["gate"], "pass", "{v}");
}

#[test]
fn a_left_out_dump_keeps_its_own_digest_in_the_ledger() {
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("dumps")).unwrap();
    run(dir.path(), &["run", "init", "--session-id", "t"]);
    let takens = [
        (Some("exit"), 0),
        (Some("in-run:85"), 2_000_000),
        (Some("in-run:90"), 3_000_000),
        (Some("in-run:95"), 5_000_000),
    ];
    let mut args = vec!["summarize".to_owned(), "heap-graph".to_owned()];
    let mut first = String::new();
    for (i, (taken, bytes)) in takens.iter().enumerate() {
        let rel = format!("dumps/dotnet-{}.heap.json", i + 1);
        let text = summary(i as u64 + 1, *taken, *bytes);
        if i == 0 {
            first = format!("{:x}", Sha256::digest(text.as_bytes()));
        }
        fs::write(dir.path().join(&rel), text).unwrap();
        args.push(rel);
    }
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let v = run(dir.path(), &a);
    assert_eq!(v["gate"], "pass", "{v}");
    let mut found = false;
    let mut stack = vec![dir.path().join(".dla")];
    while let Some(p) = stack.pop() {
        if p.is_dir() {
            stack.extend(fs::read_dir(&p).unwrap().map(|e| e.unwrap().path()));
        } else if let Ok(t) = fs::read_to_string(&p) {
            found |= t.contains(&first);
        }
    }
    assert!(
        found,
        "digest {first} of the left-out dump is not in the ledger"
    );
}
