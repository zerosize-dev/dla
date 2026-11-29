//! What a measured Python holder implies.
//!
//! `dla summarize heap-graph` over the Python harness's holder chains writes a `retention-path`
//! record whose `holders` say who keeps the objects of the growing lines, and whose entries say
//! whose each holder is (`of`):
//!
//! * `project`: the root is a module global or a class attribute of a module whose file is a
//!   project source file that is not test code;
//! * `tests`: the root is in test code (the driver module, the generated harness module, a file
//!   under a directory named `test` or `tests`, `test_*.py`, `*_test.py`, `conftest.py`) or in a
//!   module of the test runner.
//!
//! A holder of the project that keeps at least one major line and that no finding covers is the
//! first thing to act on: one `dla ledger add` at the holder accounts for every line it keeps.
//! A line whose only major holders are of the tests is no finding; the gate says how many there
//! are. A growing line with no retention record of its harness gets one capture item for its
//! series, not one add command per line.
//!
//! The record in the ledger is bounded, so the full holders are read from its raw file when that
//! is there; the bounded entries serve when it is not.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use serde_json::Value;

use crate::{
    attribution::owners_match,
    evidence::{Authority, EvidenceKind, EvidenceRecord, Source},
    finding::{Finding, Polarity},
    ledger::Ledger,
    view::RunView,
};

/// The tool name of the Python holder-chain reader in the evidence.
pub const TOOL: &str = "dla-py-retain";

/// The holder kind of a holder added from a module global or a class attribute.
pub const HOLDER_KIND: &str = "static/global";

/// A holder of the project that keeps at least one major line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectHolder {
    /// The retention record it was read from (the latest that names it).
    pub evidence: String,
    /// The harness whose capture that record was read from, when its path says.
    pub harness: Option<String>,
    /// `static:<module>.<name>`.
    pub key: String,
    /// `<module>.<name>`, the owner a finding at it has.
    pub owner: String,
    /// The major lines it keeps, `file:line`.
    pub lines: Vec<String>,
    /// The line the adapter's `finding_site` picks.
    pub site: String,
}

/// One allocation-stack summary of a harness, kept until the newest per harness is known.
struct StackSummary {
    /// Where its line lies in time; `None` counts as the oldest.
    order: Option<crate::ledger::RecordOrder>,
    /// What it said when it was marked blind.
    blind_text: Option<String>,
    /// At least one stack grows at every capture.
    shows_growth: bool,
}

/// What the retention records of a run say about whose the holders are.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scan {
    /// Holders of the project, one per owner.
    pub project: Vec<ProjectHolder>,
    /// Lines whose only major holders are of the tests.
    pub tests_only: BTreeSet<String>,
    /// Harnesses (`H3`) some retention record was read from.
    pub harnesses: BTreeSet<String>,
    /// Harnesses (`H3`) whose newest retention record is a walk the time limit cut with some
    /// of the kept objects not walked: the record is no holder reading, and the capture item
    /// of the harness stays open. The text says how much was walked.
    pub walk_cut: std::collections::BTreeMap<String, String>,
    /// Harnesses (`H3`) with a summarized capture of any tool: a retention record or an
    /// allocation-stack record (when the newest allocation-stack summary of the harness is not
    /// blind) whose source lies under `harness/<H>/`, or an allocation-stack
    /// record whose raw file lists capture files under `harness/<H>/` (its result file lies in
    /// `allocs/`, so the captures it was computed from name the harness).
    pub summarized: BTreeSet<String>,
    /// When the newest of those summaries of each harness was written (the `ts` of its line).
    pub summarized_at: std::collections::BTreeMap<String, chrono::DateTime<chrono::Utc>>,
    /// Harnesses (`H3`) whose allocation-stack summary was marked blind (its captures could not
    /// see growth the process measured; `blind_text` of its result): what the summary said. Only
    /// the NEWEST allocation-stack summary of a harness decides: when it is blind, the harness's
    /// allocation-stack summaries count for nothing (they are in none of `summarized`,
    /// `summarized_at` and `grew`); when a newer one is not blind, there is no entry. Retention
    /// records are never blind and are not revoked by a blind allocation-stack record.
    pub blind: std::collections::BTreeMap<String, String>,
    /// Harnesses (`H3`) with a summary that shows growth: a retention record, or an
    /// allocation-stack record (not blind) with at least one stack that grows at every capture.
    pub grew: BTreeSet<String>,
}

/// The harness a file under `harness/<H>/...` belongs to.
pub fn harness_of_path(rel: &str) -> Option<&str> {
    let mut it = rel.split(['/', '\\']);
    while let Some(p) = it.next() {
        if p == "harness" {
            return it.next().filter(|h| !h.is_empty());
        }
    }
    None
}

/// True when `f` covers the holder whose owner is `owner`: a leak-side finding with that owner
/// (a shorter form of one, or a longer one, counts: [`owners_match`]).
pub fn finding_covers(f: &Finding, owner: &str) -> bool {
    f.polarity() == Polarity::Leak && f.owner.as_deref().is_some_and(|o| owners_match(owner, o))
}

/// True when some finding of the ledger covers the holder whose owner is `owner`.
pub fn covered(ledger: &Ledger, owner: &str) -> bool {
    ledger.findings().any(|f| finding_covers(f, owner))
}

/// The command that adds the finding a holder of the project needs.
pub fn add_command(evidence: &str, owner: &str, site: &str) -> String {
    format!(
        "dla ledger add --origin growth-series --evidence {evidence} --owner {owner} --site {site} --holder {HOLDER_KIND} --region heap"
    )
}

/// The `holders` of a retention record: the raw file's when it can be read, else the bounded
/// entries of the result.
fn holders_of(run_dir: Option<&Path>, rec: &EvidenceRecord) -> Vec<Value> {
    let from_raw = run_dir
        .zip(rec.raw.as_deref())
        .and_then(|(dir, raw)| fs::read_to_string(dir.join(raw)).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("holders").and_then(Value::as_array).cloned());
    from_raw.unwrap_or_else(|| {
        rec.result
            .get("holders")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    })
}

/// The growing lines of a `holders` entry. A site whose counts say it did not grow is not one:
/// `first` null (a file of one dump point, where growth was not computed and the sites are only
/// the largest at that point) or `last` not above `first`. A site that records no counts is
/// counted, as an older record lists only growing sites.
fn lines_of(entry: &Value) -> Vec<String> {
    let grew = |s: &Value| match s.get("first") {
        None => true,
        Some(first) => first
            .as_u64()
            .zip(s.get("last").and_then(Value::as_u64))
            .is_some_and(|(first, last)| last > first),
    };
    entry
        .get("sites")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| grew(s))
        .filter_map(|s| s.get("site").and_then(Value::as_str))
        .map(|s| s.trim().to_owned())
        .collect()
}

/// The harnesses whose capture files an allocation-stack summary was computed from: the
/// `captures[].label` of its raw file is the project-relative path of each input, so a file the
/// harness wrote lies under `harness/<H>/`.
pub(crate) fn capture_harnesses(run_dir: Option<&Path>, rec: &EvidenceRecord) -> BTreeSet<String> {
    run_dir
        .zip(rec.raw.as_deref())
        .and_then(|(dir, raw)| fs::read_to_string(dir.join(raw)).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("captures").and_then(Value::as_array).cloned())
        .into_iter()
        .flatten()
        .filter_map(|c| {
            c.get("label")
                .and_then(Value::as_str)
                .and_then(harness_of_path)
                .map(str::to_owned)
        })
        .collect()
}

/// The one harness every label lies under (`harness/<H>/...`): `None` when a label is outside any
/// harness, when they name several harnesses, or when there is none. The one rule for "this
/// summary was read from the captures of one harness", for [`capture_harness_strict`] (the raw
/// file of a record) and for `dla summarize` (the inputs of a call, which name the harness of the
/// series it writes).
pub fn harness_of_labels<'a>(labels: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut found: Option<&str> = None;
    for label in labels {
        let h = harness_of_path(label)?;
        if found.is_some_and(|f| f != h) {
            return None;
        }
        found = Some(h);
    }
    found.map(str::to_owned)
}

/// The one harness every capture an allocation-stack summary read lies under: `None` when a
/// capture label is outside any `harness/<H>/`, when they name several harnesses, or when the raw
/// file lists none (unlike [`capture_harnesses`], which drops such labels).
pub(crate) fn capture_harness_strict(
    run_dir: Option<&Path>,
    rec: &EvidenceRecord,
) -> Option<String> {
    let labels: Vec<Value> = run_dir
        .zip(rec.raw.as_deref())
        .and_then(|(dir, raw)| fs::read_to_string(dir.join(raw)).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("captures").and_then(Value::as_array).cloned())?;
    let names: Option<Vec<&str>> = labels
        .iter()
        .map(|c| c.get("label").and_then(Value::as_str))
        .collect();
    harness_of_labels(names?)
}

/// Reads whose each holder of the retention records is.
pub fn scan(view: &RunView) -> Scan {
    scan_in(&view.ledger, view.run_dir.as_deref())
}

/// [`scan`] over a ledger and the run directory its raw files are in.
pub fn scan_in(ledger: &Ledger, run_dir: Option<&Path>) -> Scan {
    let mut out = Scan::default();
    let own = run_dir.map(crate::measurement::Measurement::of_run);
    let mut stacks: BTreeMap<String, Vec<StackSummary>> = BTreeMap::new();
    // The newest retention record of each harness decides its walk cut, whatever the scan order.
    let mut cut_at: BTreeMap<String, Option<crate::ledger::RecordOrder>> = BTreeMap::new();
    let mut tests_by_harness: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for rec in ledger.evidence() {
        if matches!(
            rec.kind,
            EvidenceKind::RetentionPath | EvidenceKind::AllocStack
        ) && rec.authority != Authority::Static
        {
            let mut hs: BTreeSet<String> = BTreeSet::new();
            if let Source::Artifact { path, .. } = &rec.source
                && let Some(h) = harness_of_path(path)
            {
                hs.insert(h.to_owned());
            }
            if rec.kind == EvidenceKind::AllocStack {
                hs.extend(capture_harnesses(run_dir, rec));
            }
            let shows_growth = rec.kind == EvidenceKind::RetentionPath
                || rec
                    .result
                    .get("monotone")
                    .and_then(Value::as_u64)
                    .is_some_and(|n| n > 0);
            if rec.kind == EvidenceKind::AllocStack {
                // Resolved per harness after the loop: the newest summary decides.
                let blind_text = (rec.result.get("blind").and_then(Value::as_bool) == Some(true))
                    .then(|| {
                        rec.result
                            .get("blind_text")
                            .and_then(Value::as_str)
                            .unwrap_or("the capture could not see growth the process measured")
                            .to_owned()
                    });
                let order = ledger.evidence_order(&rec.evidence_id);
                for h in hs {
                    stacks.entry(h).or_default().push(StackSummary {
                        order,
                        blind_text: blind_text.clone(),
                        shows_growth,
                    });
                }
            } else {
                if let Some(at) = ledger.evidence_order(&rec.evidence_id) {
                    for h in &hs {
                        let t = out.summarized_at.entry(h.clone()).or_insert(at.ts);
                        *t = (*t).max(at.ts);
                    }
                }
                if shows_growth {
                    out.grew.extend(hs.iter().cloned());
                }
                out.summarized.extend(hs);
            }
        }
        if rec.kind != EvidenceKind::RetentionPath
            || rec.authority == Authority::Static
            || rec.tool.name != TOOL
        {
            continue;
        }
        let mut harness: Option<String> = None;
        if let Source::Artifact { path, .. } = &rec.source
            && let Some(h) = harness_of_path(path)
        {
            out.harnesses.insert(h.to_owned());
            harness = Some(h.to_owned());
        }
        if let Some(h) = &harness {
            let at = ledger.evidence_order(&rec.evidence_id);
            if cut_at.get(h).is_none_or(|seen| at >= *seen) {
                cut_at.insert(h.clone(), at);
                match rec.result.get("walk_cut") {
                    Some(w) => {
                        let n = |k: &str| w.get(k).and_then(Value::as_u64).unwrap_or(0);
                        out.walk_cut.insert(
                            h.clone(),
                            format!(
                                "{} of {} kept objects were not walked: the time limit left {} s for the walk",
                                n("not_walked"),
                                n("kept"),
                                w.get("bound_secs").and_then(Value::as_f64).unwrap_or(0.0)
                            ),
                        );
                    }
                    None => {
                        out.walk_cut.remove(h);
                    }
                }
            }
        }
        let entries = holders_of(run_dir, rec);
        let mut tests: BTreeSet<String> = BTreeSet::new();
        let mut others: BTreeSet<String> = BTreeSet::new();
        for e in &entries {
            let lines = lines_of(e);
            match e.get("of").and_then(Value::as_str) {
                Some("tests") => tests.extend(lines),
                Some("project") => {
                    let key = e.get("key").and_then(Value::as_str).unwrap_or_default();
                    let owner = e
                        .get("owner")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or_else(|| {
                            key.strip_prefix("static:")
                                .map(|k| k.trim().to_owned())
                                .filter(|k| !k.is_empty())
                        });
                    // A holder of the measurement (the driver's module, the agent) is no holder of
                    // the project, whatever file the record read it from: its lines are the
                    // tests' to the gate.
                    if owner
                        .as_deref()
                        .is_some_and(|o| own.as_ref().is_some_and(|m| m.is_own(o)))
                    {
                        tests.extend(lines);
                        continue;
                    }
                    others.extend(lines.iter().cloned());
                    let Some(owner) = owner else { continue };
                    if lines.is_empty() {
                        continue;
                    }
                    let site = e
                        .get("finding_site")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| lines[0].clone());
                    let holder = ProjectHolder {
                        evidence: rec.evidence_id.to_string(),
                        harness: harness.clone(),
                        key: key.to_owned(),
                        owner,
                        lines,
                        site,
                    };
                    match out.project.iter_mut().find(|p| p.owner == holder.owner) {
                        Some(p) => {
                            let mut merged: BTreeSet<String> = p.lines.iter().cloned().collect();
                            merged.extend(holder.lines.iter().cloned());
                            *p = ProjectHolder {
                                lines: merged.into_iter().collect(),
                                ..holder
                            };
                        }
                        None => out.project.push(holder),
                    }
                }
                _ => others.extend(lines),
            }
        }
        let only: BTreeSet<String> = tests.difference(&others).cloned().collect();
        if let Some(h) = &harness {
            tests_by_harness
                .entry(h.clone())
                .or_default()
                .extend(only.iter().cloned());
        }
        out.tests_only.extend(only);
    }
    // A harness whose newest record is a cut walk has no holder reading: its "only the tests"
    // lines are no reading either, so the capture is still to be taken.
    for h in out.walk_cut.keys() {
        if let Some(lines) = tests_by_harness.get(h) {
            for l in lines {
                out.tests_only.remove(l);
            }
        }
    }
    // The newest allocation-stack summary of a harness decides. A blind one leaves the harness
    // with no allocation-stack summary at all. A missing order counts as the oldest.
    for (h, list) in stacks {
        let newest = list
            .iter()
            .max_by_key(|x| (x.order, x.blind_text.is_some()))
            .expect("a harness has at least one summary here");
        if let Some(text) = &newest.blind_text {
            out.blind.insert(h, text.clone());
            continue;
        }
        let mut any = false;
        for x in list.iter().filter(|x| x.blind_text.is_none()) {
            any = true;
            if let Some(at) = x.order {
                let t = out.summarized_at.entry(h.clone()).or_insert(at.ts);
                *t = (*t).max(at.ts);
            }
            if x.shows_growth {
                out.grew.insert(h.clone());
            }
        }
        if any {
            out.summarized.insert(h);
        }
    }
    // A line a holder of the project keeps is never "only the tests'".
    for p in &out.project {
        for l in &p.lines {
            out.tests_only.remove(l);
        }
    }
    out
}

impl Scan {
    /// Whether `harness` has a capture a reader may trust: summarized, and not a record whose walk
    /// the time limit cut (a cut record is no holder reading, so the capture is still to be taken).
    pub fn captured(&self, harness: &str) -> bool {
        self.summarized.contains(harness) && !self.walk_cut.contains_key(harness)
    }

    /// The holders of the project that no finding covers, in the order the records name them.
    pub fn uncovered(&self, ledger: &Ledger) -> Vec<&ProjectHolder> {
        self.project
            .iter()
            .filter(|h| !covered(ledger, &h.owner))
            .collect()
    }

    /// One sentence on how many growing lines the test code holds; `None` when it holds none.
    pub fn tests_note(&self) -> Option<String> {
        Self::note_for(self.tests_only.len())
    }

    /// The sentence for `n` lines.
    pub fn note_for(n: usize) -> Option<String> {
        (n > 0).then(|| {
            format!(
                "the test code holds {n} growing line{} (a holder in the driver or in the tests keeps their objects): {} not a finding of the project",
                if n == 1 { "" } else { "s" },
                if n == 1 { "it is" } else { "they are" }
            )
        })
    }
}

/// The description of the gate item for an uncovered holder of the project.
pub fn item_text(h: &ProjectHolder) -> String {
    format!(
        "{} keeps {} growing line{} and no finding has the owner {}: one finding at the holder covers them",
        h.key,
        h.lines.len(),
        if h.lines.len() == 1 { "" } else { "s" },
        h.owner
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        evidence::{EvidenceCoverage, NewEvidence, Tool},
        ledger::Ledger,
    };
    use serde_json::json;

    #[test]
    fn captures_name_one_harness_only_when_every_label_lies_under_it() {
        let one = [
            "harness/H4/out/p1-alloc/shim-dump.jsonl",
            "harness/H4/out/p2-alloc/shim-dump.jsonl",
        ];
        assert_eq!(harness_of_labels(one).as_deref(), Some("H4"));
        // Two harnesses, a label outside any harness, and no label at all name none.
        assert_eq!(
            harness_of_labels(["harness/H4/out/a", "harness/H5/out/b"]),
            None
        );
        assert_eq!(
            harness_of_labels(["harness/H4/out/a", "in/b/dump.jsonl"]),
            None
        );
        assert_eq!(harness_of_labels([] as [&str; 0]), None);
    }

    /// A ledger with one retention record of harness H4 whose bounded result lists `result` and
    /// whose raw file in the returned directory lists `raw`.
    fn ledger_with(result: Value, raw: Option<Value>) -> (tempfile::TempDir, Ledger) {
        let dir = tempfile::tempdir().unwrap();
        let mut l = Ledger::create(dir.path()).unwrap();
        let raw_rel = raw.map(|v| {
            fs::create_dir_all(dir.path().join("retain")).unwrap();
            fs::write(dir.path().join("retain/R1.json"), v.to_string()).unwrap();
            "retain/R1.json".to_owned()
        });
        l.add_evidence(NewEvidence {
            source: Source::Artifact {
                path: "harness/H4/out/p1/capture/1/py-1.retain.json".into(),
                sha256: "0".into(),
            },
            tool: Tool {
                name: TOOL.into(),
                version: "1".into(),
            },
            authority: Authority::Live,
            kind: EvidenceKind::RetentionPath,
            result,
            raw: raw_rel,
            coverage: EvidenceCoverage::default(),
            limitations: vec![],
            unknowns: vec![],
        })
        .unwrap();
        (dir, l)
    }

    #[test]
    fn the_raw_file_gives_every_line_a_holder_keeps_when_the_bounded_record_lists_few() {
        let entry = |lines: &[&str]| {
            json!({"key": "static:pkg.m._reg", "owner": "pkg.m._reg", "of": "project",
                "finding_site": lines[1],
                "sites": lines.iter().map(|l| json!({"site": l})).collect::<Vec<_>>()})
        };
        let (dir, l) = ledger_with(
            json!({"holders": [entry(&["a.py:1", "a.py:2"])]}),
            Some(json!({"holders": [entry(&["a.py:1", "a.py:2", "a.py:3", "a.py:4"])]})),
        );
        let s = scan_in(&l, Some(dir.path()));
        assert_eq!(s.project.len(), 1);
        assert_eq!(s.project[0].lines, ["a.py:1", "a.py:2", "a.py:3", "a.py:4"]);
        assert_eq!(s.project[0].site, "a.py:2");
        assert_eq!(s.project[0].evidence, "E1");
        assert_eq!(
            s.harnesses.iter().map(String::as_str).collect::<Vec<_>>(),
            ["H4"]
        );
        // A raw file that is gone leaves the bounded record's lines.
        let s = scan_in(&l, None);
        assert_eq!(s.project[0].lines, ["a.py:1", "a.py:2"]);
        // An older record has no `of`: no holder is the project's or the tests'.
        let (dir, l) = ledger_with(
            json!({"holders": [{"key": "static:pkg.m._reg", "sites": [{"site": "a.py:1"}]}]}),
            None,
        );
        let s = scan_in(&l, Some(dir.path()));
        assert!(s.project.is_empty() && s.tests_only.is_empty());
        assert_eq!(Scan::note_for(0), None);
        assert!(Scan::note_for(1).unwrap().contains("1 growing line "));
        assert!(Scan::note_for(3).unwrap().contains("3 growing lines "));
    }

    #[test]
    fn a_line_whose_counts_show_no_growth_is_not_a_growing_line() {
        let entry = |key: &str, of: &str, sites: Value| json!({"key": key, "owner": key.trim_start_matches("static:"), "of": of, "sites": sites});
        let (dir, l) = ledger_with(
            json!({"holders": [
                // One dump point: growth was not computed, the site is only the largest.
                entry("static:pkg.m.Kind", "project", json!([{"site": "a.py:6", "first": null, "last": 11}])),
                // Two dump points, no growth.
                entry("static:pkg.m._flat", "project", json!([{"site": "a.py:8", "first": 30, "last": 30}])),
                // Two dump points, growth: the one holder that leads.
                entry("static:pkg.m._reg", "project", json!([
                    {"site": "a.py:1", "first": 0, "last": 9},
                    {"site": "a.py:2", "first": null, "last": 40}])),
                entry("static:tests.t._seen", "tests", json!([{"site": "t.py:3", "first": null, "last": 5}]))
            ]}),
            None,
        );
        let s = scan_in(&l, Some(dir.path()));
        assert_eq!(
            s.project
                .iter()
                .map(|p| (p.owner.as_str(), p.lines.clone()))
                .collect::<Vec<_>>(),
            [("pkg.m._reg", vec!["a.py:1".to_owned()])]
        );
        assert!(s.tests_only.is_empty(), "{:?}", s.tests_only);
    }

    /// Records an allocation-stack summary of harness H4 (blind or not, growing or flat).
    fn add_stack(l: &mut Ledger, blind: bool, monotone: u64) {
        let mut result = json!({"monotone": monotone});
        if blind {
            result["blind"] = json!(true);
            result["blind_text"] = json!("the capture was blind");
        }
        l.add_evidence(NewEvidence {
            source: Source::Artifact {
                path: "harness/H4/out/p1/alloc.json".into(),
                sha256: "0".into(),
            },
            tool: Tool {
                name: "alloc-stack".into(),
                version: "1".into(),
            },
            authority: Authority::Live,
            kind: EvidenceKind::AllocStack,
            result,
            raw: None,
            coverage: EvidenceCoverage::default(),
            limitations: vec![],
            unknowns: vec![],
        })
        .unwrap();
    }

    /// Records a retention record of harness H4; `cut` adds the deadline-cut walk mark.
    fn add_retention(l: &mut Ledger, cut: bool) {
        let mut result = json!({"holders": []});
        if cut {
            result["walk_cut"] =
                json!({"why": "deadline", "not_walked": 30, "kept": 40, "bound_secs": 8.0});
        }
        l.add_evidence(NewEvidence {
            source: Source::Artifact {
                path: "harness/H4/out/p1/py-1.retain.json".into(),
                sha256: "0".into(),
            },
            tool: Tool {
                name: TOOL.into(),
                version: "1".into(),
            },
            authority: Authority::Live,
            kind: EvidenceKind::RetentionPath,
            result,
            raw: None,
            coverage: EvidenceCoverage::default(),
            limitations: vec![],
            unknowns: vec![],
        })
        .unwrap();
    }

    #[test]
    fn the_newest_retention_record_decides_whether_the_walk_was_cut_by_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        crate::state::RunState::init("/p", None, 3600, None, crate::state::now_utc())
            .unwrap()
            .save(dir.path())
            .unwrap();
        let mut l = Ledger::create(dir.path()).unwrap();
        add_retention(&mut l, true);
        let s = scan_in(&l, Some(dir.path()));
        assert!(s.harnesses.contains("H4"));
        let text = s.walk_cut.get("H4").unwrap();
        assert!(
            text.starts_with("30 of 40 kept objects were not walked"),
            "{text}"
        );
        tick();
        add_retention(&mut l, false);
        let s = scan_in(&l, Some(dir.path()));
        assert!(s.harnesses.contains("H4") && s.walk_cut.is_empty());
    }

    #[test]
    fn a_cut_walk_that_reached_only_test_holders_leaves_no_tests_only_line() {
        let dir = tempfile::tempdir().unwrap();
        crate::state::RunState::init("/p", None, 3600, None, crate::state::now_utc())
            .unwrap()
            .save(dir.path())
            .unwrap();
        let mut l = Ledger::create(dir.path()).unwrap();
        let put = |l: &mut Ledger, cut: bool| {
            let mut result = json!({"holders": [{"key": "static:tests.t._seen", "owner": "tests.t._seen",
                "of": "tests", "sites": [{"site": "t.py:3", "first": 0, "last": 5}]}]});
            if cut {
                result["walk_cut"] =
                    json!({"why": "deadline", "not_walked": 30, "kept": 40, "bound_secs": 8.0});
            }
            l.add_evidence(NewEvidence {
                source: Source::Artifact {
                    path: "harness/H4/out/p1/py-1.retain.json".into(),
                    sha256: "0".into(),
                },
                tool: Tool {
                    name: TOOL.into(),
                    version: "1".into(),
                },
                authority: Authority::Live,
                kind: EvidenceKind::RetentionPath,
                result,
                raw: None,
                coverage: EvidenceCoverage::default(),
                limitations: vec![],
                unknowns: vec![],
            })
            .unwrap();
        };
        put(&mut l, true);
        let s = scan_in(&l, Some(dir.path()));
        assert!(s.walk_cut.contains_key("H4"));
        assert!(s.tests_only.is_empty(), "{:?}", s.tests_only);
        tick();
        put(&mut l, false);
        let s = scan_in(&l, Some(dir.path()));
        assert!(s.tests_only.contains("t.py:3"), "{:?}", s.tests_only);
    }

    fn tick() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    /// Two summaries of H4, the older written by a worker (its id `w/E1` sorts after the main
    /// ledger's `E1`) when `older_in_worker`, else the newer one. Returns the merged scan.
    fn two_summaries(older: (bool, u64), newer: (bool, u64), older_in_worker: bool) -> Scan {
        let dir = tempfile::tempdir().unwrap();
        crate::state::RunState::init("/p", None, 3600, None, crate::state::now_utc())
            .unwrap()
            .save(dir.path())
            .unwrap();
        let mut main = Ledger::create(dir.path()).unwrap();
        let mut w = Ledger::load_for(dir.path(), Some("w")).unwrap();
        if older_in_worker {
            add_stack(&mut w, older.0, older.1);
            tick();
            add_stack(&mut main, newer.0, newer.1);
        } else {
            add_stack(&mut main, older.0, older.1);
            tick();
            add_stack(&mut w, newer.0, newer.1);
        }
        w.finish_slice().unwrap();
        crate::merge::merge(dir.path()).unwrap();
        let l = Ledger::load(dir.path()).unwrap();
        scan_in(&l, Some(dir.path()))
    }

    #[test]
    fn a_newer_blind_summary_hides_an_older_one_of_the_same_harness_whatever_the_id_order() {
        for older_in_worker in [true, false] {
            for older in [(false, 0), (false, 3)] {
                let s = two_summaries(older, (true, 0), older_in_worker);
                assert!(!s.summarized.contains("H4"), "{older_in_worker} {older:?}");
                assert!(!s.summarized_at.contains_key("H4"));
                assert!(!s.grew.contains("H4"));
                assert_eq!(
                    s.blind.get("H4").map(String::as_str),
                    Some("the capture was blind")
                );
            }
        }
    }

    #[test]
    fn a_newer_summary_revokes_an_older_blind_one_whatever_the_id_order() {
        for older_in_worker in [true, false] {
            let s = two_summaries((true, 0), (false, 2), older_in_worker);
            assert!(s.summarized.contains("H4"), "{older_in_worker}");
            assert!(s.summarized_at.contains_key("H4"));
            assert!(s.grew.contains("H4"));
            assert!(s.blind.is_empty());
        }
    }

    #[test]
    fn a_newer_cut_record_stays_cut_whatever_the_id_order() {
        for older_in_worker in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            crate::state::RunState::init("/p", None, 3600, None, crate::state::now_utc())
                .unwrap()
                .save(dir.path())
                .unwrap();
            let mut main = Ledger::create(dir.path()).unwrap();
            let mut w = Ledger::load_for(dir.path(), Some("w")).unwrap();
            // The older record is complete, the newer one is cut.
            if older_in_worker {
                add_retention(&mut w, false);
                tick();
                add_retention(&mut main, true);
            } else {
                add_retention(&mut main, false);
                tick();
                add_retention(&mut w, true);
            }
            w.finish_slice().unwrap();
            crate::merge::merge(dir.path()).unwrap();
            let l = Ledger::load(dir.path()).unwrap();
            let s = scan_in(&l, Some(dir.path()));
            assert!(s.walk_cut.contains_key("H4"), "{older_in_worker}");
            assert!(!s.captured("H4"), "{older_in_worker}");
        }
    }
}
