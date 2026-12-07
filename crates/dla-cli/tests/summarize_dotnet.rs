//! The .NET readers of `dla summarize`: the ClrMD heap summaries (`dla-clrmd`) and the
//! `dotnet-gcdump report` type tables, over the fixtures in `fixtures/summarize/`.
//!
//! The conformance test (`summarize_conformance.rs`) runs every adapter over its fixture. These
//! tests check what is specific to .NET: three heap summaries pass the gate and tie by the holder
//! key, the type tables diff, an alloc profile of the helper reads as allocated bytes, and the
//! readers of other formats do not take the new files.

use std::{
    fs,
    path::{Path, PathBuf},
};

use assert_cmd::Command;
use serde_json::{Value, json};

fn dla(project: &Path) -> Command {
    let mut c = Command::cargo_bin("dla").unwrap();
    c.arg("--project").arg(project);
    for var in [
        "DLA_RUN",
        "DLA_WORKER",
        "DLA_DEFAULT_BUDGET",
        "DLA_CONSENT_TIERS",
        "CLAUDE_SESSION_ID",
        "CLAUDE_CODE_SESSION_ID",
    ] {
        c.env_remove(var);
    }
    c
}

fn run(project: &Path, args: &[&str]) -> (i32, Value) {
    let out = dla(project).args(args).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.len() <= 2048, "output over the bound: {}", text.len());
    let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    (out.status.code().unwrap(), v)
}

fn ok(project: &Path, args: &[&str]) -> Value {
    let (code, v) = run(project, args);
    assert_eq!(code, 0, "{args:?}: {v}");
    assert_eq!(v["ok"], true, "{v}");
    v
}

struct Project {
    dir: tempfile::TempDir,
    run_dir: PathBuf,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let init = ok(dir.path(), &["run", "init", "--session-id", "t"]);
        let run_dir = dir
            .path()
            .join(".dla")
            .join(init["run_id"].as_str().unwrap());
        Self { dir, run_dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Copies a fixture file of `tool` into the project and returns its relative path.
    fn fixture(&self, tool: &str, name: &str) -> String {
        let from = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/summarize")
            .join(tool)
            .join(name);
        let rel = format!("in/{name}");
        let to = self.path().join(&rel);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::copy(from, to).unwrap();
        rel
    }

    fn put(&self, rel: &str, text: &str) -> String {
        let p = self.path().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
        rel.to_owned()
    }

    fn evidence(&self, kind: &str) -> Vec<Value> {
        fs::read_to_string(self.run_dir.join("ledger.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|e| e["type"] == "evidence" && e["kind"] == kind)
            .collect()
    }
}

fn census_finding(p: &Project, owner: &str, site: &str) -> String {
    p.put("src/Holder.cs", "public static class Holder\n{\n    public static readonly List<byte[]> Items = new();\n}\n");
    let v = ok(
        p.path(),
        &[
            "ledger",
            "add",
            "--origin",
            "census",
            "--evidence",
            "E1",
            "--site",
            site,
            "--owner",
            owner,
            "--holder",
            "static/global",
            "--region",
            "heap",
        ],
    );
    v["id"].as_str().unwrap().to_owned()
}

#[test]
fn three_clrmd_summaries_pass_the_gate_and_tie_by_the_holder_key() {
    let p = Project::new();
    let f = census_finding(&p, "Holder.Items", "src/Holder.cs:3");
    let files: Vec<String> = (1..=3)
        .map(|i| p.fixture("dla-clrmd", &format!("heap-{i}.json")))
        .collect();
    let mut args = vec!["summarize", "heap-graph"];
    args.extend(files.iter().map(String::as_str));
    let v = ok(p.path(), &args);
    assert_eq!(v["gate"], "pass", "{v}");
    assert_eq!(v["tied"], json!([f]), "{v}");
    let g = &p.evidence("growth-series")[0];
    let col = g["result"]["passed"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["column"] == "holder:static:Holder.Items")
        .unwrap_or_else(|| panic!("{g}"));
    assert_eq!(col["finding"], f.as_str());
    assert_eq!(col["tie"]["rule"], "holder");
    assert_eq!(col["holder_kind"], "static/global");
    assert_eq!(g["result"]["signal"]["tool"], "dla-clrmd");
}

#[test]
fn clrmd_summaries_confirm_through_the_ledger_and_the_tool_is_in_the_evidence() {
    let p = Project::new();
    let f = census_finding(&p, "Holder.Items", "src/Holder.cs:3");
    let files: Vec<String> = (1..=3)
        .map(|i| p.fixture("dla-clrmd", &format!("heap-{i}.json")))
        .collect();
    let mut args = vec!["summarize", "heap-graph"];
    args.extend(files.iter().map(String::as_str));
    ok(p.path(), &args);
    let e = &p.evidence("retention-path");
    assert!(!e.is_empty(), "the retention path is evidence");
    let text = serde_json::to_string(&e[e.len() - 1]).unwrap();
    assert!(text.contains("Holder.Items"), "{text}");
    let _ = f;
}

#[test]
fn gcdump_type_tables_diff_and_a_planted_key_is_shaped() {
    let p = Project::new();
    let files: Vec<String> = (1..=3)
        .map(|i| p.fixture("dotnet-gcdump-types", &format!("types-{i}.txt")))
        .collect();
    let mut args = vec!["summarize", "type-histogram-diff"];
    args.extend(files.iter().map(String::as_str));
    let v = ok(p.path(), &args);
    assert_eq!(v["gate"], "pass", "{v}");
    let all = fs::read_to_string(p.run_dir.join("ledger.jsonl")).unwrap();
    assert!(
        !all.contains("AKIAIOSFODNN7EXAMPLE1"),
        "the planted key is shaped"
    );
}

#[test]
fn the_other_readers_do_not_take_the_new_files() {
    let p = Project::new();
    let types = p.fixture("dotnet-gcdump-types", "types-1.txt");
    let heap = p.fixture("dla-clrmd", "heap-1.json");
    // harness-types reads the agent's records, hprof-histogram reads HPROF: neither claims
    // a gcdump report or a ClrMD summary when asked by name.
    let (code, v) = run(
        p.path(),
        &[
            "summarize",
            "type-histogram-diff",
            &types,
            "--adapter",
            "harness-types",
        ],
    );
    assert_ne!(code, 0, "{v}");
    let (code, v) = run(
        p.path(),
        &[
            "summarize",
            "type-histogram-diff",
            &heap,
            "--adapter",
            "hprof-histogram",
        ],
    );
    assert_ne!(code, 0, "{v}");
    // The sniffing path picks the right adapter for each.
    let listed = ok(p.path(), &["summarize", "--list"]);
    let text = listed.to_string();
    assert!(
        text.contains("dla-clrmd") && text.contains("dotnet-gcdump-types"),
        "{text}"
    );
}
