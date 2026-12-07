//! The M6 part of the fixed policy: label, explain, intervene, strong and the final gate.
//!
//! It runs once per fixture after the investigation steps ([`super::drive`]) and reads only
//! the JSON that `dla` prints and the ledger file. The investigation itself is unchanged.
//!
//! 1. Explain. Every confirmed leak-side finding is explained, with flags and text built
//!    from ledger facts: the site, the holder, the owner, and the recorded writers and
//!    removers. The mechanical policy cannot read the code, so when no writer is recorded
//!    (the census found none and nobody annotated one) it records the finding's site as the
//!    adding site: the site is the line the leak was located at. A refused explain is a
//!    failure. A finding with no site (an artifact run has no source) cannot get a writer;
//!    it is reported as a gap of the gate, not as a failure of the policy.
//! 2. Intervene. On a repository fixture, `dla intervene --stub-writer` for each confirmed
//!    leak with recorded writers, on the harness the finding was confirmed on. The effect is
//!    reported; it never fails the fixture. It runs before the label because some rows accept
//!    an intervention as their second record.
//! 3. Label. Every confirmed leak-side finding that matches an expected leak whose cause is
//!    a shipped archetype row gets `ledger label F --as <cause>`; a leak whose cause is
//!    `UNCLASSIFIED` gets `--as UNCLASSIFIED --note`. When the ledger refuses for missing
//!    evidence the policy follows the fix it prints (`--evidence E..`, or the summarize
//!    commands that already ran, again with `--finding F`). A refused label of a shipped row
//!    is a failure (the report says whether the label is reachable). With archetypes off the
//!    labels of shipped rows must be refused with `archetypes-off`; `UNCLASSIFIED` stays
//!    allowed; `--suggest` must say that archetypes are off. The final gate wants a label
//!    decision for every confirmed leak-side finding, so a finding the policy did not label
//!    with an archetype (no expected leak, a holder that differs, a cause without a shipped
//!    row, a refused label) is read from `--suggest` (its rows are recorded in the note) and
//!    gets `--as UNCLASSIFIED --note`: the policy cannot read the code, so it never picks an
//!    archetype it was not given. A `label` item that still names a finding at the final
//!    gate is answered the same way.
//! 4. Strong. `ledger strong` with each eligible record (an intervention that removed the
//!    growth, or a retention record) when one exists. Reported, never gating.
//! 5. Close-out. `dla gate check --final` must pass. What it names is done with the command
//!    it names (answer the intake checklist, analyse a series, tie a trend column to a
//!    finding and disposition that finding, resolve the residual open item); a column that
//!    only a re-run of `dla trend` is offered for cannot be reached and is reported as a gap.
//!    Anything else still missing fails the fixture and is named in the failure.

use std::{collections::BTreeSet, fs, path::Path};

use serde::Serialize;
use serde_json::Value;

use super::{Fnd, Fx, Out, View, ops, strings};
use crate::{
    grade::{self, State},
    model::{Entry, Expected, Leak},
};

/// The archetype rows with a prose row in a shipped `references/<lang>-archetypes.md`
/// (spec D1). `tests/archetype_lists.rs` keeps this equal to the rows of those files.
pub const SHIPPED_ROWS: [&str; 10] = [
    "L-CAPTURE",
    "L-COLLECT",
    "L-CYCLE",
    "L-HANDLE",
    "L-OWNERSHIP",
    "L-REGISTER",
    "L-STALE",
    "L-TLS",
    "L-UNLOAD",
    "L-WORKER",
];

/// Rounds of the close-out loop at most.
const MAX_ROUNDS: usize = 6;

/// Writers one intervention stubs at most.
const MAX_STUBS: usize = 3;

/// Remedy text of the dispositions the close-out records.
const REMEDY: &str = "the fixed bench policy does not investigate this further; re-run dla alloc-test or dla trend with a narrower probe";

/// One step of the policy for one finding.
#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct Note {
    /// The finding.
    pub finding: String,
    /// What was asked (the expected leak and cause, the stubbed writers, the evidence).
    pub detail: String,
    /// What `dla` answered: `ok`, `refused <code>`, or why the step did not run.
    pub result: String,
}

/// The final gate of a fixture.
#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct GateNote {
    /// `dla gate check --final` exits 0 (possibly after the close-out steps).
    pub passed: bool,
    /// Nothing is missing except known gaps of the gate itself (`passed`, or the rest is
    /// listed in `known_gaps`).
    pub ok: bool,
    /// Rounds of the close-out loop that ran.
    pub rounds: usize,
    /// Items the gate named at the start.
    pub first_missing: usize,
    /// Items still missing at the end, as `kind id: description`, outside the known gaps.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
    /// Items left that the policy cannot reach, with the reason.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub known_gaps: Vec<String>,
}

/// What the policy did for one fixture.
#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct PolicyRow {
    /// Labels.
    pub labels: Vec<Note>,
    /// Explanations.
    pub explains: Vec<Note>,
    /// Interventions.
    pub interventions: Vec<Note>,
    /// `ledger strong` attempts.
    pub strong: Vec<Note>,
    /// The final gate.
    pub gate: Option<GateNote>,
}

impl PolicyRow {
    /// Nothing was recorded.
    pub fn is_empty(&self) -> bool {
        *self == PolicyRow::default()
    }
}

/// A confirmed or strong leak-side finding and the expected leak it matches.
struct Target {
    f: Fnd,
    leak: Option<Leak>,
}

fn as_graded(f: &Fnd) -> grade::Finding {
    grade::Finding {
        state: State::Confirmed,
        site: f.site.clone(),
        owner: f.owner.clone(),
        worker: None,
        holder: f.holder.clone(),
        label: f.label.clone(),
        hypothesis: false,
        discriminator: false,
    }
}

fn targets(view: &View, expected: &Expected) -> Vec<Target> {
    view.findings
        .iter()
        .filter(|f| matches!(f.state.as_str(), "confirmed" | "strong") && !f.is_nonleak())
        .map(|f| {
            let g = as_graded(f);
            Target {
                leak: expected
                    .leak
                    .iter()
                    .find(|l| grade::site_matches(&g, l))
                    .cloned(),
                f: f.clone(),
            }
        })
        .collect()
}

/// The writers and removers the census recorded for the finding's owner.
fn census_sites(run_dir: &Path, f: &Fnd) -> (Vec<String>, Vec<String>) {
    let mut writers = Vec::new();
    let mut removers = Vec::new();
    let Ok(rd) = fs::read_dir(run_dir.join("census")) else {
        return (writers, removers);
    };
    let mut files: Vec<_> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    for p in files {
        let Some(v) = fs::read_to_string(&p)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        else {
            continue;
        };
        for e in v["entries"].as_array().into_iter().flatten() {
            let same_owner = f
                .owner
                .as_deref()
                .is_some_and(|o| e["owner"].as_str() == Some(o));
            // `ledger explain` resolves the census by the finding's owner only, so the
            // facts used here have to come the same way.
            if same_owner {
                for w in strings(&e["writers"]) {
                    if !writers.contains(&w) {
                        writers.push(w);
                    }
                }
                for r in strings(&e["removers"]) {
                    if !removers.contains(&r) {
                        removers.push(r);
                    }
                }
            }
        }
    }
    (writers, removers)
}

/// The recorded writers and removers of a finding: annotations, then the census.
fn recorded_sites(run_dir: &Path, f: &Fnd) -> (Vec<String>, Vec<String>) {
    let (cw, cr) = census_sites(run_dir, f);
    let mut writers = f.writers.clone();
    let mut removers = f.removers.clone();
    for w in cw {
        if !writers.contains(&w) {
            writers.push(w);
        }
    }
    for r in cr {
        if !removers.contains(&r) {
            removers.push(r);
        }
    }
    (writers, removers)
}

fn short(msg: &str) -> String {
    msg.chars().take(160).collect()
}

/// `refused <code>` or `no JSON`.
fn refusal(out: &Out) -> String {
    if out.code().is_empty() {
        format!("failed: {}", short(&out.message()))
    } else {
        format!("refused {}", out.code())
    }
}

// ---------------------------------------------------------------------------
// 1. Label
// ---------------------------------------------------------------------------

fn label_all(fx: &mut Fx, ts: &[Target], off: bool, row: &mut PolicyRow) {
    for t in ts {
        let id = t.f.id.clone();
        // `--suggest` is read only and works either way; with archetypes off it says so.
        let s = fx.call_quiet(&["ledger", "label", &id, "--suggest"]);
        if !s.ok {
            fx.row.failures.push(format!(
                "label {id} --suggest failed: {}",
                short(&s.message())
            ));
        } else if off && s.json["archetypes"].as_str() != Some("off") {
            fx.row.failures.push(format!(
                "label {id} --suggest does not say archetypes are off"
            ));
        } else if !off && s.json["archetypes"].as_str() != Some("on") {
            fx.row.failures.push(format!(
                "label {id} --suggest does not say archetypes are on"
            ));
        }
        let met = suggest_rows(&s);
        let Some(leak) = &t.leak else {
            let o = label_unclassified(fx, &id, "no expected leak matches this finding", &met);
            row.labels.push(Note {
                finding: id,
                detail: "no expected leak".to_owned(),
                result: format!("not labelled; {}", unclassified_result(&o, &met)),
            });
            continue;
        };
        let detail = format!("{} {}", leak.id, leak.cause);
        if t.f.holder.as_deref() != Some(leak.holder.as_str()) {
            // A wrong holder is a failure of the fixture already; the label rule on the
            // holder would only repeat it.
            let o = label_unclassified(fx, &id, "the holder differs from the expected one", &met);
            row.labels.push(Note {
                finding: id,
                detail,
                result: format!(
                    "not tried: holder {} differs from the expected {}; {}",
                    t.f.holder.as_deref().unwrap_or("none"),
                    leak.holder.as_str(),
                    unclassified_result(&o, &met)
                ),
            });
            continue;
        }
        let cause = leak.cause.as_str();
        if cause == "UNCLASSIFIED" {
            let o = fx.call_quiet(&[
                "ledger",
                "label",
                &id,
                "--as",
                "UNCLASSIFIED",
                "--note",
                "the holder and the mechanism are stated; no shipped row describes this growth",
            ]);
            let result = if o.ok { "ok".to_owned() } else { refusal(&o) };
            if !o.ok {
                fx.row.failures.push(format!(
                    "leak {} (UNCLASSIFIED) label {}",
                    leak.id,
                    refusal(&o)
                ));
                fx.row
                    .errors
                    .push(format!("dla ledger label {id}: {}", o.message()));
            }
            row.labels.push(Note {
                finding: id,
                detail,
                result,
            });
        } else if SHIPPED_ROWS.contains(&cause) {
            let (o, followed) = label_with_the_printed_fixes(fx, &id, cause, off);
            let result = match (off, o.ok, o.code()) {
                (false, true, _) => "ok".to_owned(),
                (true, false, "archetypes-off") => "refused archetypes-off (expected)".to_owned(),
                _ => refusal_or_accept(&o),
            };
            let result = if followed.is_empty() {
                result
            } else {
                format!("{result} (after {})", followed.join(", "))
            };
            match (off, o.ok, o.code()) {
                (false, true, _) | (true, false, "archetypes-off") => {}
                (false, false, _) => {
                    fx.row.failures.push(format!(
                        "leak {} ({cause}) label {}{}",
                        leak.id,
                        refusal(&o),
                        missing_evidence_steps(fx, &o)
                    ));
                    for line in missing_evidence_detail(fx, &o) {
                        fx.step(line);
                    }
                    fx.row.errors.push(format!(
                        "dla ledger label {id} --as {cause}: {}",
                        o.message()
                    ));
                }
                (true, true, _) => fx.row.failures.push(format!(
                    "leak {} ({cause}) label was accepted with archetypes off",
                    leak.id
                )),
                (true, false, _) => fx.row.failures.push(format!(
                    "leak {} ({cause}) label {}, expected archetypes-off",
                    leak.id,
                    refusal(&o)
                )),
            }
            // A refused label (expected with archetypes off, a failure otherwise) leaves the
            // finding without a decision; UNCLASSIFIED with a note stands in.
            let result = if o.ok {
                result
            } else {
                let u = label_unclassified(fx, &id, &format!("{cause} was refused"), &met);
                format!("{result}; {}", unclassified_result(&u, &met))
            };
            row.labels.push(Note {
                finding: id,
                detail,
                result,
            });
        } else {
            let u = label_unclassified(fx, &id, &format!("{cause} has no shipped row"), &met);
            row.labels.push(Note {
                finding: id,
                detail,
                result: format!(
                    "not tried: {cause} has no shipped row; {}",
                    unclassified_result(&u, &met)
                ),
            });
        }
    }
}

/// The archetype rows `--suggest` lists as met: `L-COLLECT` for the row
/// `L-COLLECT met [E1,E2]: <summary>`. The closing UNCLASSIFIED row and the rows missing
/// evidence or blocked are not listed.
fn suggest_rows(s: &Out) -> Vec<String> {
    s.json["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|r| {
            let mut w = r.split_whitespace();
            let (id, state) = (w.next()?, w.next()?);
            (state == "met").then(|| id.to_owned())
        })
        .collect()
}

/// `ledger label F --as UNCLASSIFIED --note`, with the reason and the rows `--suggest` met.
fn label_unclassified(fx: &mut Fx, id: &str, why: &str, met: &[String]) -> Out {
    let rows = if met.is_empty() {
        "no row is met".to_owned()
    } else {
        format!("rows met: {}", met.join(", "))
    };
    let note = format!(
        "the policy cannot read the code and picks no archetype it was not given: {why} ({rows})"
    );
    fx.call_quiet(&[
        "ledger",
        "label",
        id,
        "--as",
        "UNCLASSIFIED",
        "--note",
        &note,
    ])
}

fn unclassified_result(o: &Out, met: &[String]) -> String {
    let met = if met.is_empty() {
        String::new()
    } else {
        format!(" (suggest met {})", met.join(", "))
    };
    if o.ok {
        format!("UNCLASSIFIED{met}")
    } else {
        format!("UNCLASSIFIED {}{met}", refusal(o))
    }
}

/// `ledger label F --as C`, then what a refusal for missing evidence prints as its fix:
/// `--evidence E..` when the ledger has the records but the finding does not cite them, and
/// `dla summarize <op> <inputs> --finding F` when the records have to be tied to the finding
/// first (the summarize commands that already ran are run again narrowed to the finding).
/// Returns the last answer and what was followed.
fn label_with_the_printed_fixes(
    fx: &mut Fx,
    id: &str,
    cause: &str,
    off: bool,
) -> (Out, Vec<String>) {
    let mut followed: Vec<String> = Vec::new();
    // The note that keeps a cause whose row is in another runtime's reference
    // (`label-runtime-row`); empty until the refusal asks for it.
    let mut note: Vec<&str> = Vec::new();
    let mut o = label_call(fx, id, cause, None, &note);
    if o.code() == "label-runtime-row" {
        followed.push("--note".to_owned());
        note = vec!["--note", RUNTIME_NOTE];
        o = label_call(fx, id, cause, None, &note);
    }
    let mut narrowed: BTreeSet<String> = BTreeSet::new();
    for _ in 0..4 {
        if off || o.ok || o.code() != "label-evidence-missing" {
            break;
        }
        let fix = o.json["error"]["fix"].as_str().unwrap_or("").to_owned();
        if let Some(ev) = evidence_in_label_fix(&fix) {
            followed.push(format!("--evidence {ev}"));
            o = label_call(fx, id, cause, Some(&ev), &note);
            continue;
        }
        // `dla trend <S>`: the growth records of a series made by a summarize step (the
        // heap-graph dumps) exist only after the series is trended.
        if fix.contains("dla trend ") {
            let mut trended = 0;
            for s in fx
                .run_dir()
                .map(|d| untrended_series(&d))
                .unwrap_or_default()
            {
                if narrowed.insert(format!("trend {s}")) {
                    fx.call_quiet(&["trend", &s]);
                    trended += 1;
                }
            }
            if trended > 0 {
                followed.push("trend".to_owned());
                o = label_call(fx, id, cause, None, &note);
                continue;
            }
        }
        let mut ran = 0;
        for op in summarize_ops_in(&fix) {
            if !narrowed.insert(op.clone()) {
                continue;
            }
            let cmds: Vec<Vec<String>> = fx
                .row
                .summarize_cmds
                .iter()
                .filter(|c| c.get(1).map(String::as_str) == Some(op.as_str()))
                .take(MAX_NARROWED)
                .cloned()
                .collect();
            for mut c in cmds {
                c.extend(["--finding".to_owned(), id.to_owned()]);
                let args: Vec<&str> = c.iter().map(String::as_str).collect();
                fx.call_quiet(&args);
                ran += 1;
            }
            if ran > 0 {
                followed.push(format!("summarize {op} --finding"));
            }
        }
        if ran == 0 {
            break;
        }
        o = label_call(fx, id, cause, None, &note);
    }
    (o, followed)
}

/// The series of the run that no trend report covers yet, in id order.
fn untrended_series(run_dir: &Path) -> Vec<String> {
    let ids = |dir: &str, key: Option<&str>| -> Vec<String> {
        let Ok(rd) = fs::read_dir(run_dir.join(dir)) else {
            return Vec::new();
        };
        rd.flatten()
            .filter_map(|e| {
                let path = e.path();
                if path.extension().is_none_or(|x| x != "json") {
                    return None;
                }
                match key {
                    None => path.file_stem().map(|n| n.to_string_lossy().into_owned()),
                    Some(k) => fs::read_to_string(&path)
                        .ok()
                        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                        .and_then(|v| v[k].as_str().map(str::to_owned)),
                }
            })
            .collect()
    };
    let done = ids("trend", Some("series"));
    let mut out: Vec<String> = ids("series", None)
        .into_iter()
        .filter(|s| !done.contains(s))
        .collect();
    out.sort_by_key(|s| {
        (
            s.trim_start_matches('S').parse::<u32>().unwrap_or(u32::MAX),
            s.clone(),
        )
    });
    out
}

/// For a label refused for missing evidence: the gate result and reasons of each summarize
/// step that could have produced the missing kind (the operations the refusal's fix names), so
/// a failure in CI explains itself. Empty for any other refusal.
fn missing_evidence_steps(fx: &Fx, o: &Out) -> String {
    if o.code() != "label-evidence-missing" {
        return String::new();
    }
    let fix = o.json["error"]["fix"].as_str().unwrap_or("");
    let mut parts: Vec<String> = Vec::new();
    for op in summarize_ops_in(fix) {
        let steps: Vec<&crate::dynamic_cmd::SummarizeStep> =
            fx.row.summarize_log.iter().filter(|s| s.op == op).collect();
        if steps.is_empty() {
            parts.push(format!("summarize {op}: did not run"));
        }
        for s in steps {
            let why = if s.reasons.is_empty() {
                String::new()
            } else {
                format!(", reasons: {}", s.reasons.join("; "))
            };
            parts.push(format!(
                "summarize {} via {}: gate {}, tied {}{why}",
                s.op, s.backend, s.gate, s.tied
            ));
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" [{}]", parts.join(" | "))
    }
}

/// For a label refused for missing evidence: the detail lines of each summarize step of the
/// fix's operations whose gate failed (limitations, the holder's figures per capture and, for
/// the first capture and the first few the holder is absent from, the process each was read
/// from), so the CI log shows what the gate saw. Empty for any other refusal.
fn missing_evidence_detail(fx: &Fx, o: &Out) -> Vec<String> {
    if o.code() != "label-evidence-missing" {
        return Vec::new();
    }
    let fix = o.json["error"]["fix"].as_str().unwrap_or("");
    ops::failed_summary_detail(&fx.row.summarize_log, Some(&summarize_ops_in(fix)), false)
}

/// The note the policy gives when the expected cause has no row in the finding's runtime
/// reference (a row of another runtime, such as L-OWNERSHIP on native code).
const RUNTIME_NOTE: &str = "the fixture's expected cause is this row; the runtime reference has no row for it, none of the runtime's rows fits this mechanism";

fn label_call(fx: &mut Fx, id: &str, cause: &str, evidence: Option<&str>, note: &[&str]) -> Out {
    let mut args: Vec<&str> = vec!["ledger", "label", id, "--as", cause];
    if let Some(ev) = evidence {
        args.extend(["--evidence", ev]);
    }
    args.extend(note);
    fx.call_quiet(&args)
}

/// Summarize commands run again per operation at most.
const MAX_NARROWED: usize = 3;

/// The `--evidence` list of a printed `dla ledger label ... --evidence E1,E2` fix.
fn evidence_in_label_fix(fix: &str) -> Option<String> {
    if !fix.starts_with("dla ledger label ") {
        return None;
    }
    let words: Vec<&str> = fix.split_whitespace().collect();
    let i = words.iter().position(|w| *w == "--evidence")?;
    let ev = words.get(i + 1)?;
    (!ev.starts_with('<') && !ev.is_empty()).then(|| (*ev).to_owned())
}

/// The operations of the `dla summarize <op> ...` commands a fix text names, in order.
fn summarize_ops_in(fix: &str) -> Vec<String> {
    let mut ops: Vec<String> = Vec::new();
    for part in fix.split("dla summarize ").skip(1) {
        let op: String = part
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        if !op.is_empty() && !ops.contains(&op) {
            ops.push(op);
        }
    }
    ops
}

fn refusal_or_accept(o: &Out) -> String {
    if o.ok {
        "accepted".to_owned()
    } else {
        refusal(o)
    }
}

// ---------------------------------------------------------------------------
// 2. Explain
// ---------------------------------------------------------------------------

/// The text of an explanation, built from the ledger facts only.
fn explanation_text(
    site: &str,
    holder: &str,
    owner: Option<&str>,
    add: &str,
    remover: Option<&str>,
) -> String {
    let held = match owner {
        Some(o) => format!("{holder} holder {o}"),
        None => format!("{holder} holder"),
    };
    match remover {
        None => format!(
            "{site} is where the {held} gains entries, added at {add}; nothing removes entries from it (never removed), so every cycle leaves its entries behind."
        ),
        Some(r) => format!(
            "{site} is where the {held} gains entries, added at {add}; the remover at {r} runs only when its condition holds, so entries it does not match stay and the holder grows."
        ),
    }
}

/// The explanation of an artifact finding: a dump holds no source, so only the owner, the
/// holder and the absence of a remover can be stated.
fn artifact_explain(fx: &mut Fx, id: &str, holder: &str, owner: &str) -> Out {
    let text = format!(
        "{owner} is the {holder} holder that keeps the entries of {id} alive; the dump shows no code, and no remover found for it."
    );
    fx.call_quiet(&[
        "ledger",
        "explain",
        id,
        "--tag",
        "inferred",
        "--removal",
        "not-found",
        "--text",
        &text,
    ])
}

fn explain_all(fx: &mut Fx, ts: &[Target], row: &mut PolicyRow) {
    for t in ts {
        let id = t.f.id.clone();
        if t.f.site.is_none()
            && let (Some(owner), Some(holder)) = (t.f.owner.clone(), t.f.holder.clone())
        {
            let o = artifact_explain(fx, &id, &holder, &owner);
            let result = if o.ok { "ok".to_owned() } else { refusal(&o) };
            if !o.ok {
                fx.row
                    .failures
                    .push(format!("explain of {id} {}", refusal(&o)));
            }
            row.explains.push(Note {
                finding: id,
                detail: "artifact: owner and holder, no remover found".to_owned(),
                result,
            });
            continue;
        }
        let (Some(site), Some(holder)) = (t.f.site.clone(), t.f.holder.clone()) else {
            row.explains.push(Note {
                finding: id,
                detail: String::new(),
                result: "not tried: no site, so no writer can be recorded".to_owned(),
            });
            continue;
        };
        let Ok(run_dir) = fx.run_dir() else { return };
        let view = fx.view();
        let cur = view.finding(&id).cloned().unwrap_or_else(|| t.f.clone());
        let (mut writers, removers) = recorded_sites(&run_dir, &cur);
        if writers.is_empty() {
            let a = fx.call_quiet(&["ledger", "annotate", &id, "--writer", &site]);
            if a.ok {
                fx.step(format!(
                    "{id}: no writer recorded, the site {site} stands as the adding site"
                ));
                writers.push(site.clone());
            } else {
                fx.row.failures.push(format!(
                    "ledger annotate {id} --writer {site} {}",
                    refusal(&a)
                ));
                row.explains.push(Note {
                    finding: id,
                    detail: format!("writer {site}"),
                    result: refusal(&a),
                });
                continue;
            }
        }
        let adds: Vec<String> = writers.iter().take(MAX_STUBS).cloned().collect();
        let remover = removers.first().cloned();
        let text = explanation_text(
            &site,
            &holder,
            cur.owner.as_deref(),
            &adds[0],
            remover.as_deref(),
        );
        let adds_arg = adds.join(",");
        let explain = |fx: &mut Fx, remover: Option<&str>, text: &str| {
            let mut args = vec![
                "ledger",
                "explain",
                id.as_str(),
                "--tag",
                "inferred",
                "--adds",
                adds_arg.as_str(),
            ];
            match remover {
                Some(r) => args.extend(["--removal", "conditional", "--remover", r]),
                None => args.extend(["--removal", "never"]),
            }
            args.extend(["--text", text]);
            fx.call_quiet(&args)
        };
        let mut o = explain(fx, remover.as_deref(), &text);
        let mut remover = remover;
        if !o.ok && remover.is_some() && o.code() == "explain-remover" {
            // The ledger does not know the remover this policy read from the census (the
            // census is resolved by owner there): say that nothing removes.
            fx.step(format!(
                "{id}: the ledger does not record the remover, explained as never removed"
            ));
            remover = None;
            let text = explanation_text(&site, &holder, cur.owner.as_deref(), &adds[0], None);
            o = explain(fx, None, &text);
        }
        let result = if o.ok { "ok".to_owned() } else { refusal(&o) };
        if !o.ok {
            fx.row
                .failures
                .push(format!("explain of {id} {}", refusal(&o)));
            fx.row
                .errors
                .push(format!("dla ledger explain {id}: {}", o.message()));
        }
        row.explains.push(Note {
            finding: id,
            detail: format!(
                "adds {adds_arg}; {}",
                remover
                    .as_deref()
                    .map_or("never removed".to_owned(), |r| format!("remover {r}"))
            ),
            result,
        });
    }
}

// ---------------------------------------------------------------------------
// 3. Intervene, 4. Strong
// ---------------------------------------------------------------------------

/// The harness a finding was confirmed on: the `harness` of the evidence it cites, or of the
/// workload record that lists the series of that evidence.
fn harness_of(view: &View, f: &Fnd, fallback: Option<&str>) -> Option<String> {
    let cited = f
        .confirmed
        .as_ref()
        .map(|c| c.1.clone())
        .unwrap_or_default();
    for id in cited.iter().chain(f.supports.iter()) {
        let Some(e) = view.evidence.get(id) else {
            continue;
        };
        if let Some(h) = e.result["harness"].as_str() {
            return Some(h.to_owned());
        }
        if let Some(series) = e.result["series"].as_str() {
            let hit = view.order.iter().rev().find_map(|w| {
                let w = &view.evidence[w];
                (w.kind == "workload" && strings(&w.result["series"]).iter().any(|s| s == series))
                    .then(|| w.result["harness"].as_str().map(str::to_owned))
                    .flatten()
            });
            if hit.is_some() {
                return hit;
            }
        }
    }
    fallback.map(str::to_owned)
}

/// The effect an `intervene` answer names.
fn effect_of(o: &Out, view: &View) -> Option<String> {
    for p in ["/effect", "/intervention/effect", "/result/effect"] {
        if let Some(e) = o.json.pointer(p).and_then(Value::as_str) {
            return Some(e.to_owned());
        }
    }
    o.evidence().iter().find_map(|id| {
        view.evidence
            .get(id)
            .and_then(|e| e.result["effect"].as_str().map(str::to_owned))
    })
}

fn intervene_all(
    fx: &mut Fx,
    ts: &[Target],
    row: &mut PolicyRow,
    grew: &mut Vec<(String, Vec<String>)>,
) {
    if fx.plan.entry != Entry::Repository || fx.worker.is_some() {
        return;
    }
    if fx.plan.runtimes >= 2 {
        // The harnesses belong to the workers' slices, which the merge has closed.
        for t in ts {
            row.interventions.push(Note {
                finding: t.f.id.clone(),
                detail: String::new(),
                result: "not tried: the harness belongs to a worker".to_owned(),
            });
        }
        return;
    }
    for t in ts {
        let id = t.f.id.clone();
        let Ok(run_dir) = fx.run_dir() else { return };
        let view = fx.view();
        let cur = view.finding(&id).cloned().unwrap_or_else(|| t.f.clone());
        let (writers, _) = recorded_sites(&run_dir, &cur);
        if writers.is_empty() {
            row.interventions.push(Note {
                finding: id,
                detail: String::new(),
                result: "not tried: no recorded writer".to_owned(),
            });
            continue;
        }
        let fallback = fx.row.harnesses.last().cloned();
        let Some(harness) = harness_of(&view, &cur, fallback.as_deref()) else {
            row.interventions.push(Note {
                finding: id,
                detail: String::new(),
                result: "not tried: no harness".to_owned(),
            });
            continue;
        };
        let stubs: Vec<&String> = writers.iter().take(MAX_STUBS).collect();
        let mut args = vec!["intervene", harness.as_str(), "--finding", id.as_str()];
        for w in &stubs {
            args.extend(["--stub-writer", w.as_str()]);
        }
        let o = fx.call_quiet(&args);
        let after = fx.view();
        let result = if o.ok {
            let effect = effect_of(&o, &after).unwrap_or_else(|| "no effect named".to_owned());
            if effect == "growth-removed" {
                grew.push((id.clone(), o.evidence()));
            }
            effect
        } else {
            refusal(&o)
        };
        row.interventions.push(Note {
            finding: id,
            detail: format!(
                "{harness}: stub {}",
                stubs
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            result,
        });
    }
}

fn strong_all(fx: &mut Fx, ts: &[Target], removed: &[(String, Vec<String>)], row: &mut PolicyRow) {
    for t in ts {
        let id = t.f.id.clone();
        let view = fx.view();
        if view.finding(&id).is_some_and(|f| f.state == "strong") {
            continue;
        }
        let mut cands: Vec<String> = removed
            .iter()
            .filter(|(f, _)| *f == id)
            .flat_map(|(_, ev)| ev.iter().cloned())
            .filter(|e| {
                view.evidence
                    .get(e)
                    .is_some_and(|x| x.kind == "intervention")
            })
            .collect();
        cands.extend(
            view.order
                .iter()
                .rev()
                .filter(|e| view.evidence[*e].kind == "retention-path")
                .take(3)
                .cloned(),
        );
        if cands.is_empty() {
            row.strong.push(Note {
                finding: id,
                detail: String::new(),
                result: "no eligible record".to_owned(),
            });
            continue;
        }
        for e in cands {
            let o = fx.call_quiet(&["ledger", "strong", &id, "--evidence", &e]);
            let result = if o.ok { "ok".to_owned() } else { refusal(&o) };
            let done = o.ok;
            row.strong.push(Note {
                finding: id.clone(),
                detail: e,
                result,
            });
            if done {
                break;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Close-out
// ---------------------------------------------------------------------------

/// One item of the final gate.
#[derive(Debug, Clone, PartialEq)]
struct Item {
    kind: String,
    id: String,
    description: String,
    fix: String,
}

fn items_of(fx: &Fx, out: &Out) -> Vec<Item> {
    let from_file = out.json["pointer"]
        .as_str()
        .and_then(|p| fs::read_to_string(fx.project.join(p)).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let list = from_file
        .as_ref()
        .map(|v| v["missing"].clone())
        .unwrap_or_else(|| out.json["missing"].clone());
    list.as_array()
        .into_iter()
        .flatten()
        .map(|m| Item {
            kind: m["kind"].as_str().unwrap_or("").to_owned(),
            id: m["id"].as_str().unwrap_or("").to_owned(),
            description: m["description"].as_str().unwrap_or("").to_owned(),
            fix: m["fix"].as_str().unwrap_or("").to_owned(),
        })
        .collect()
}

/// The gate items the policy cannot reach, with the reason. None: every item the gate prints
/// is followed; an item left over is a failure of the fixture. The list is kept (and shown in
/// the JSON as `known_gaps`) so that a gap can be named again if DLA cannot satisfy an item.
fn known_gap(_item: &Item, _view: &View, _run_dir: &Path) -> Option<&'static str> {
    None
}

/// A candidate that a detector or the census found, or that cites static evidence: the only
/// evidence it has is static.
fn has_static_evidence(view: &View, id: &str) -> bool {
    view.finding(id).is_some_and(|f| {
        f.state == "candidate"
            && (f.origin.starts_with("detector:")
                || f.origin == "census"
                || f.supports.iter().any(|e| {
                    view.evidence
                        .get(e)
                        .is_some_and(|e| e.authority == "static")
                }))
    })
}

/// Splits the fix text at the comment the gate appends (`   # column os.rss`).
fn fix_command(fix: &str) -> &str {
    // The gate adds a comment after a `#` or, for the residual command, a parenthesis
    // set off by spaces.
    let cut = fix.split(" #").next().unwrap_or(fix);
    cut.split("   (").next().unwrap_or(cut).trim()
}

fn run_dla_line(fx: &mut Fx, line: &str) -> Out {
    let words = ops::split_command(line);
    let args: Vec<&str> = words.iter().skip(1).map(String::as_str).collect();
    fx.call_quiet(&args)
}

/// Runs a command line the gate printed. A refusal `capture-first` (`dla harness gen --next`
/// while a heap residual has no summarized capture) is followed as a model follows it: take the
/// capture and its summaries (once per harness), then repeat the command.
fn run_line_capture_first(fx: &mut Fx, line: &str, tried: &mut BTreeSet<String>) -> Out {
    let o = run_dla_line(fx, line);
    if o.code() == "capture-first" {
        let fix = o.json["error"]["fix"].as_str().unwrap_or("").to_owned();
        if let Some(said) = take_capture(fx, &fix, tried) {
            fx.step(format!("final gate: {said}"));
            return run_dla_line(fx, line);
        }
    }
    o
}

/// Closes a finding or open item unresolved with the reason the evidence supports. The fix
/// the gate printed names it (`--reason not_exercised` when nothing was measured for the
/// item, `--reason inconclusive` when something was): `hint` is that fix. Without one,
/// `inconclusive` is tried first and the ledger decides: it refuses it with
/// `measurement-required` when no measurement is tied to the item, and the close is then
/// repeated as `not_exercised`.
fn resolve_unresolved(
    fx: &mut Fx,
    target: &str,
    hint: Option<&str>,
    tried: &mut BTreeSet<String>,
) -> Out {
    let mut o = resolve_unresolved_once(fx, target, hint);
    // A heap residual above its threshold is not left unresolved before its harness has a
    // summarized capture: take the capture the refusal prints, then close the item again.
    if o.code() == "capture-not-summarized" {
        let fix = o.json["error"]["fix"].as_str().unwrap_or("").to_owned();
        if let Some(said) = take_capture(fx, &fix, tried) {
            fx.step(format!("final gate: {said}"));
            o = resolve_unresolved_once(fx, target, hint);
        }
    }
    // A heap growth a live heap column measured is decided by a measurement while the budget
    // allows one: run what the refusal names (an alloc-test per lead, or the capture), then
    // close the item again; when that was not enough, the alloc-test of the harness.
    if o.code() == "heap-growth-undecided" {
        let fix = o.json["error"]["fix"].as_str().unwrap_or("").to_owned();
        for said in follow_undecided_heap(fx, &fix, tried) {
            fx.step(format!("final gate: {said}"));
        }
        o = resolve_unresolved_once(fx, target, hint);
        if o.code() == "heap-growth-undecided"
            && let Some(h) = harness_of_undecided(&fix)
            && tried.insert(format!("alloc-test {h}"))
        {
            let out = run_dla_line(fx, &format!("dla alloc-test {h}"));
            fx.step(format!(
                "final gate: dla alloc-test {h}: {}",
                if out.ok {
                    "ok".to_owned()
                } else {
                    refusal(&out)
                }
            ));
            o = resolve_unresolved_once(fx, target, hint);
        }
    }
    o
}

/// The harness a `heap-growth-undecided` fix names: its first alloc-test or capture command.
fn harness_of_undecided(fix: &str) -> Option<String> {
    fix.split("   ;   ").map(fix_command).find_map(|c| {
        c.strip_prefix("dla alloc-test ")
            .or_else(|| c.strip_prefix("dla harness run "))
            .and_then(|rest| rest.split_whitespace().next())
            .map(str::to_owned)
    })
}

/// Runs the commands of a `heap-growth-undecided` fix once each: `dla alloc-test H --finding F`
/// as printed, the capture with its summaries through [`take_capture`].
fn follow_undecided_heap(fx: &mut Fx, fix: &str, tried: &mut BTreeSet<String>) -> Vec<String> {
    let mut said = Vec::new();
    for c in fix.split("   ;   ") {
        let cmd = fix_command(c).to_owned();
        if cmd.starts_with("dla alloc-test ") && !cmd.contains('<') {
            if tried.insert(cmd.clone()) {
                let o = run_dla_line(fx, &cmd);
                said.push(format!(
                    "{cmd}: {}",
                    if o.ok { "ok".to_owned() } else { refusal(&o) }
                ));
            }
        } else if cmd.starts_with("dla harness run ")
            && let Some(m) = take_capture(fx, c, tried)
        {
            said.push(m);
        }
    }
    said
}

/// The harness a capture fix (`dla harness run H --mode M --capture alloc,heap, then ...`) is
/// for, and the capture command itself (the text before the `, then` that names the summaries).
fn capture_fix(fix: &str) -> Option<(String, String)> {
    let cmd = fix.split(", then").next().unwrap_or(fix).trim();
    let rest = cmd.strip_prefix("dla harness run ")?;
    let harness = rest.split_whitespace().next()?;
    Some((harness.to_owned(), cmd.to_owned()))
}

/// Takes the capture a `residual_capture` item (or a `capture-not-summarized` refusal) asks
/// for, as a model is told to: runs the capture command of the fix and then every `dla
/// summarize` command that run printed. Once per harness. Returns what was done.
fn take_capture(fx: &mut Fx, fix: &str, tried: &mut BTreeSet<String>) -> Option<String> {
    let (harness, cmd) = capture_fix(fix)?;
    if !tried.insert(format!("capture {harness}")) {
        return None;
    }
    let out = run_dla_line(fx, &cmd);
    fx.row.captures.push(format!("{harness}:residual-capture"));
    if !out.ok {
        let msg = format!("{cmd}: {}", refusal(&out));
        fx.row.errors.push(format!("residual capture: {msg}"));
        return Some(msg);
    }
    let cmds = ops::printed_commands(fx, &out);
    let mut ran = 0;
    for c in cmds.iter().take(ops::MAX_COMMANDS) {
        ops::run_summarize(fx, c);
        ran += 1;
    }
    Some(format!("{cmd}: ok, {ran} summarize command(s) run"))
}

fn resolve_unresolved_once(fx: &mut Fx, target: &str, hint: Option<&str>) -> Out {
    let mut remedy = REMEDY.to_owned();
    let mut close = |fx: &mut Fx, reason: &str| {
        let mut o = fx.call_quiet(&[
            "ledger",
            "resolve",
            target,
            "--as",
            "unresolved",
            "--reason",
            reason,
            "--remedy",
            &remedy,
        ]);
        // An item with rows of several series above their thresholds wants each series named.
        if o.code() == "remedy-misses-series" {
            let msg = o.json["error"]["message"].as_str().unwrap_or("").to_owned();
            let series: Vec<String> = msg
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|w| {
                    w.len() > 1 && w.starts_with('S') && w[1..].chars().all(|c| c.is_ascii_digit())
                })
                .map(str::to_owned)
                .collect();
            remedy = format!("{REMEDY} (series {})", series.join(", "));
            o = fx.call_quiet(&[
                "ledger",
                "resolve",
                target,
                "--as",
                "unresolved",
                "--reason",
                reason,
                "--remedy",
                &remedy,
            ]);
        }
        o
    };
    if hint.is_some_and(|h| h.contains("--reason not_exercised")) {
        return close(fx, "not_exercised");
    }
    let o = close(fx, "inconclusive");
    if o.ok || o.code() == "capture-not-summarized" || o.code() == "heap-growth-undecided" {
        return o;
    }
    close(fx, "not_exercised")
}

/// The route the tool prints for a finding whose passed growth column no alloc-test decided
/// (the fix of a `growth-not-measured` refusal, or of a `growth` item of the final gate), taken
/// as a model would take it: part of the measured finding when `dla ledger duplicate ... --of`
/// is offered and the ledger accepts it; else the commands in the order printed (the non-leak
/// sibling, `ledger test`, `dla alloc-test H --finding F`) and then the commands the alloc-test
/// prints as `next`. A command with a placeholder is not run. Returns what was done.
fn follow_growth_route(fx: &mut Fx, fix: &str) -> String {
    let mut said: Vec<String> = Vec::new();
    let mut own = fix.to_owned();
    if fix.starts_with("dla ledger duplicate") {
        let cmd = fix.split("   (").next().unwrap_or(fix).trim().to_owned();
        let o = run_dla_line(fx, &cmd);
        said.push(format!(
            "{cmd}: {}",
            if o.ok { "ok".to_owned() } else { refusal(&o) }
        ));
        if o.ok {
            return said.join("; ");
        }
        // The ledger does not accept it as the same leak: decide it by its own alloc-test.
        own = fix
            .split_once("if it is a leak of its own: ")
            .map_or(String::new(), |(_, rest)| {
                rest.trim_end_matches(')').to_owned()
            });
    }
    let mut measured = false;
    for cmd in own.split("   then   ").map(|c| fix_command(c).to_owned()) {
        if !cmd.starts_with("dla ") || cmd.contains('<') {
            // A command that needs an annotation the policy cannot fill (`--site <file:line>`,
            // `--holder <holder>`, a record to cite): the mechanical stand-in for a model that
            // would annotate or measure is the alloc-test of the finding on the harness that
            // measured it, followed by the commands that alloc-test prints. Once per route, and
            // not when the route already ran one.
            if !measured
                && cmd.starts_with("dla ledger ")
                && let Some(finding) = finding_of_command(&cmd)
                && let Some(harness) = harness_of_route(fx, &own)
            {
                let alloc = format!("dla alloc-test {harness} --finding {finding}");
                said.push(format!(
                    "{cmd}: not run (it carries a placeholder); instead"
                ));
                run_alloc_test(fx, &alloc, &mut said);
            } else {
                said.push(format!("{cmd}: not run (it carries a placeholder)"));
            }
            break;
        }
        let o = run_dla_line(fx, &cmd);
        said.push(format!(
            "{cmd}: {}",
            if o.ok { "ok".to_owned() } else { refusal(&o) }
        ));
        if !o.ok {
            break;
        }
        if cmd.starts_with("dla alloc-test ") {
            measured = true;
            follow_alloc_test_next(fx, &o, &mut said);
        }
    }
    said.join("; ")
}

/// The commands an alloc-test printed as `next` (the ledger ones without a placeholder), run in
/// order until one is refused.
fn follow_alloc_test_next(fx: &mut Fx, alloc_test: &Out, said: &mut Vec<String>) {
    let next: Vec<String> = alloc_test.json["next"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str())
        .map(|n| fix_command(n).to_owned())
        .collect();
    for n in next {
        if !n.starts_with("dla ledger ") || n.contains('<') {
            continue;
        }
        let r = run_dla_line(fx, &n);
        said.push(format!(
            "{n}: {}",
            if r.ok { "ok".to_owned() } else { refusal(&r) }
        ));
        if !r.ok {
            break;
        }
    }
}

/// Runs the alloc-test `cmd` and follows what it prints.
fn run_alloc_test(fx: &mut Fx, cmd: &str, said: &mut Vec<String>) {
    let o = run_dla_line(fx, cmd);
    said.push(format!(
        "{cmd}: {}",
        if o.ok { "ok".to_owned() } else { refusal(&o) }
    ));
    if o.ok {
        follow_alloc_test_next(fx, &o, said);
    }
}

/// The finding a `dla ledger <verb> <F> ...` command names (the root of a sibling's id).
fn finding_of_command(cmd: &str) -> Option<String> {
    let words = ops::split_command(cmd);
    if words.get(1).map(String::as_str) != Some("ledger") {
        return None;
    }
    let id = words.get(3)?;
    let root = id.split(".n").next().unwrap_or(id);
    let digits = root.strip_prefix('F')?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| root.to_owned())
}

/// The harness the measurement of a route ran on: the one its own `dla alloc-test H` names, else
/// the harness of the newest workload evidence of the ledger.
fn harness_of_route(fx: &mut Fx, route: &str) -> Option<String> {
    let named = route
        .split("   then   ")
        .map(fix_command)
        .find_map(|c| c.strip_prefix("dla alloc-test "))
        .and_then(|rest| rest.split_whitespace().next())
        .filter(|h| !h.contains('<'))
        .map(str::to_owned);
    named.or_else(|| {
        let view = fx.view();
        view.order.iter().rev().find_map(|id| {
            let e = view.evidence.get(id)?;
            (e.kind == "workload")
                .then(|| e.result["harness"].as_str().map(str::to_owned))
                .flatten()
        })
    })
}

/// [`follow_growth_route`] for the finding `target`, then, as a model does when `dla harness gen
/// --driver --probe` was refused with `driver-unavailable` (the run records it, and the growth
/// measured on a harness not made for the finding is then decided by that harness's alloc-test),
/// the close of `target` once more.
fn follow_growth_route_then_close(fx: &mut Fx, target: &str, fix: &str) -> String {
    let mut said = follow_growth_route(fx, fix);
    if said.contains("refused driver-unavailable") {
        let o = resolve_unresolved_once(fx, target, None);
        said.push_str(&format!(
            "; no driver can be made, resolve {target} unresolved again: {}",
            if o.ok { "ok".to_owned() } else { refusal(&o) }
        ));
    }
    said
}

/// Whether `o` is the refusal of closing a finding whose growth was measured and not decided.
fn growth_not_measured(o: &Out) -> Option<String> {
    (o.code() == "growth-not-measured")
        .then(|| o.json["error"]["fix"].as_str().unwrap_or("").to_owned())
}

/// One item, with the command the gate names for it. Returns what was done, if anything.
fn fix_item(fx: &mut Fx, item: &Item, tried: &mut BTreeSet<String>) -> Option<String> {
    let cmd = fix_command(&item.fix).to_owned();
    match item.kind.as_str() {
        "checklist_item" | "series" | "slice" | "coverage" => {
            if cmd.contains('<') || !tried.insert(cmd.clone()) {
                return None;
            }
            let o = run_line_capture_first(fx, &cmd, tried);
            Some(format!(
                "{cmd}: {}",
                if o.ok { "ok".to_owned() } else { refusal(&o) }
            ))
        }
        "open_item" | "finding" => {
            // The fix text carries a placeholder for the remedy; the disposition is the
            // same as the one the investigation steps give: static evidence only, else
            // unresolved.
            if !tried.insert(format!("resolve {}", item.id)) {
                return None;
            }
            let statics = item.kind == "finding" && has_static_evidence(&fx.view(), &item.id);
            let o = if statics {
                fx.call_quiet(&[
                    "ledger",
                    "resolve",
                    &item.id,
                    "--as",
                    "suspected_static_only",
                    "--reason",
                    "not_exercised",
                    "--remedy",
                    REMEDY,
                ])
            } else {
                resolve_unresolved(fx, &item.id, Some(&item.fix), tried)
            };
            let mut said = format!(
                "resolve {} {}: {}",
                item.id,
                if statics {
                    "suspected_static_only"
                } else {
                    "unresolved"
                },
                if o.ok { "ok".to_owned() } else { refusal(&o) }
            );
            if let Some(route) = growth_not_measured(&o) {
                said.push_str(&format!(
                    "; route: {}",
                    follow_growth_route_then_close(fx, &item.id, &route)
                ));
            }
            Some(said)
        }
        "growth" => {
            // A finding closed or open whose passed column no alloc-test decided: the gate prints
            // the route in the item's fix.
            if !tried.insert(format!("growth {}", item.id)) {
                return None;
            }
            Some(format!(
                "growth {}: {}",
                item.id,
                follow_growth_route_then_close(fx, &item.id, &item.fix)
            ))
        }
        "residual_capture" => take_capture(fx, &item.fix, tried),
        "label" => {
            // A finding that came after the label step: no archetype is picked for it.
            if !tried.insert(format!("label {}", item.id)) {
                return None;
            }
            let s = fx.call_quiet(&["ledger", "label", &item.id, "--suggest"]);
            let met = suggest_rows(&s);
            let o = label_unclassified(fx, &item.id, "found after the label step", &met);
            Some(format!(
                "label {} UNCLASSIFIED: {}",
                item.id,
                if o.ok { "ok".to_owned() } else { refusal(&o) }
            ))
        }
        "explanation" => {
            let f = fx.view().finding(&item.id).cloned()?;
            let (None, Some(owner), Some(holder)) = (f.site, f.owner, f.holder) else {
                return None;
            };
            if !tried.insert(format!("explain {}", item.id)) {
                return None;
            }
            let o = artifact_explain(fx, &item.id, &holder, &owner);
            Some(format!(
                "explain {} (artifact): {}",
                item.id,
                if o.ok { "ok".to_owned() } else { refusal(&o) }
            ))
        }
        "trend_column" if cmd.starts_with("dla trend ") || cmd.starts_with("dla gap ") => {
            // The gate asks for the trend of the series, or for the residual rows of a
            // whole-process column; the next round prints the follow-up.
            if !tried.insert(cmd.clone()) {
                return None;
            }
            let o = run_dla_line(fx, &cmd);
            Some(format!(
                "{cmd}: {}",
                if o.ok { "ok".to_owned() } else { refusal(&o) }
            ))
        }
        "trend_column" => {
            if !cmd.starts_with("dla ledger add --origin growth-series")
                || !tried.insert(cmd.clone())
            {
                return None;
            }
            let o = run_dla_line(fx, &cmd);
            let mut said = format!(
                "{cmd}: {}",
                if o.ok { "ok".to_owned() } else { refusal(&o) }
            );
            if o.ok
                && let Some(new) = o.json["id"].as_str()
            {
                let r = resolve_unresolved(fx, new, None, tried);
                said.push_str(&format!(
                    "; resolve {new} unresolved: {}",
                    if r.ok { "ok".to_owned() } else { refusal(&r) }
                ));
                if let Some(route) = growth_not_measured(&r) {
                    said.push_str(&format!(
                        "; route: {}",
                        follow_growth_route_then_close(fx, new, &route)
                    ));
                }
            }
            Some(said)
        }
        _ => None,
    }
}

fn close_out(fx: &mut Fx, row: &mut PolicyRow) {
    let mut tried = BTreeSet::new();
    let mut note = GateNote::default();
    let mut last: Vec<Item> = Vec::new();
    for round in 0..=MAX_ROUNDS {
        let g = fx.call_quiet(&["gate", "check", "--final"]);
        if g.json.is_null() {
            fx.row.failures.push(format!(
                "gate check --final failed: {}",
                short(&g.message())
            ));
            row.gate = Some(note);
            return;
        }
        if g.ok {
            note.passed = true;
            note.ok = true;
            note.rounds = round;
            last.clear();
            break;
        }
        last = items_of(fx, &g);
        if round == 0 {
            note.first_missing = g.json["missing_total"]
                .as_u64()
                .map_or(last.len(), |n| n as usize);
        }
        note.rounds = round;
        if round == MAX_ROUNDS {
            break;
        }
        let mut did = 0;
        for item in &last {
            if let Some(said) = fix_item(fx, item, &mut tried) {
                fx.step(format!("final gate: {said}"));
                did += 1;
            }
        }
        if did == 0 {
            break;
        }
    }
    if !note.ok {
        let view = fx.view();
        let run_dir = fx.run_dir().unwrap_or_default();
        for item in &last {
            match known_gap(item, &view, &run_dir) {
                Some(why) => note
                    .known_gaps
                    .push(format!("{} {}: {why}", item.kind, item.id)),
                None => note.missing.push(format!(
                    "{} {}: {}",
                    item.kind,
                    item.id,
                    short(&item.description)
                )),
            }
        }
        // The gap list repeats per column; keep each reason once with a count.
        note.known_gaps = collapse(&note.known_gaps);
        if note.missing.is_empty() {
            note.ok = true;
        } else {
            let first: Vec<String> = note.missing.iter().take(4).cloned().collect();
            fx.row.failures.push(format!(
                "gate check --final: {} item(s) missing: {}",
                note.missing.len(),
                first.join(" | ")
            ));
        }
    }
    row.gate = Some(note);
}

/// `kind id: reason` lines with the same reason become one line `kind id, id2 (n): reason`.
fn collapse(lines: &[String]) -> Vec<String> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for l in lines {
        let (head, why) = l.split_once(": ").unwrap_or((l.as_str(), ""));
        match out.iter_mut().find(|(w, _)| w == why) {
            Some((_, heads)) => heads.push(head.to_owned()),
            None => out.push((why.to_owned(), vec![head.to_owned()])),
        }
    }
    out.into_iter()
        .map(|(why, heads)| {
            let n = heads.len();
            let shown: Vec<&str> = heads.iter().take(3).map(String::as_str).collect();
            format!(
                "{}{}: {why}",
                shown.join(", "),
                if n > 3 {
                    format!(" and {} more", n - 3)
                } else {
                    String::new()
                }
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Runs the M6 steps for one fixture.
pub(super) fn run(fx: &mut Fx, expected: &Expected, off: bool) {
    if fx.timed_out || fx.run_dir().is_err() {
        return;
    }
    let mut row = PolicyRow::default();
    let view = fx.view();
    let ts = targets(&view, expected);
    // The explanation records the writers; the intervention stubs them; the label can then
    // cite the intervention (some rows accept it as their second record).
    explain_all(fx, &ts, &mut row);
    let mut removed = Vec::new();
    intervene_all(fx, &ts, &mut row, &mut removed);
    label_all(fx, &ts, off, &mut row);
    strong_all(fx, &ts, &removed, &mut row);
    close_out(fx, &mut row);
    // The report shows the labels, explanations and strong states just recorded.
    fx.call_quiet(&["report"]);
    fx.row.policy = row;
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- against a stand-in dla

    #[cfg(unix)]
    const FAKE: &str = r#"
. ./fake.env
shift 2
echo "$*" >> "$FAKE_LOG"
case "$1 $2" in
"ledger label")
  case "$*" in
  *--suggest*) echo "{\"ok\":true,\"archetypes\":\"$FAKE_ARCH\",\"rows\":[\"L-COLLECT met [E6]: s\",\"L-TLS missing growth-series: s\",\"UNCLASSIFIED none-fits: c\"]}";;
  *"--as UNCLASSIFIED"*) echo '{"ok":true}';;
  *) if [ -n "$FAKE_NEEDS_NOTE" ]; then
       case "$*" in *--note*) ;; *)
         echo '{"ok":false,"error":{"code":"label-runtime-row","message":"m","fix":"f"}}'; exit 2;;
       esac
     fi
     if [ -n "$FAKE_LABEL_CODE" ]; then
       echo "{\"ok\":false,\"error\":{\"code\":\"$FAKE_LABEL_CODE\",\"message\":\"m\"}}"; exit 2
     fi
     case "$*" in *--evidence*) echo '{"ok":true}'; exit 0;; esac
     if [ -n "$FAKE_LABEL_FIX" ] && [ ! -f narrowed ]; then
       echo "{\"ok\":false,\"error\":{\"code\":\"label-evidence-missing\",\"message\":\"m\",\"fix\":\"$FAKE_LABEL_FIX\"}}"; exit 2
     fi
     echo '{"ok":true}';;
  esac;;
"ledger annotate")
  printf '{"type":"finding_annotated","finding":"%s","writers":["%s"],"removers":[]}\n' "$3" "$5" >> .dla/R1/ledger.jsonl
  echo '{"ok":true}';;
"ledger explain")
  if [ -n "$FAKE_EXPLAIN_CODE" ]; then
    echo "{\"ok\":false,\"error\":{\"code\":\"$FAKE_EXPLAIN_CODE\",\"message\":\"m\"}}"; exit 2
  fi
  echo '{"ok":true}';;
"summarize heap-graph") touch narrowed; echo '{"ok":true}';;
"trend S9") touch narrowed; echo '{"ok":true}';;
"ledger add") echo '{"ok":true,"id":"F12"}';;
"ledger duplicate") echo '{"ok":true}';;
"alloc-test H1")
  echo '{"ok":true,"next":["dla ledger confirm F12 --evidence E30","dla ledger refute <F>"]}';;
"harness gen")
  if [ -n "$FAKE_CAPTURE_FIRST" ] && [ ! -f captured ]; then
    echo '{"ok":false,"error":{"code":"capture-first","message":"m","fix":"dla harness run H1 --mode fresh --capture alloc,heap, then the `dla summarize` commands it prints"}}'; exit 2
  fi
  echo '{"ok":true}';;
"harness run")
  touch captured
  echo '{"ok":true,"summary":{"summarize":["dla summarize alloc-stack-diff a b","dla summarize non-heap c"]}}';;
"ledger resolve")
  if [ -n "$FAKE_CAPTURE_REFUSE" ] && [ "$3" = O1 ] && [ ! -f captured ]; then
    echo '{"ok":false,"error":{"code":"capture-not-summarized","message":"m","fix":"dla harness run H1 --mode fresh --capture alloc,heap, then the `dla summarize` commands it prints"}}'; exit 2
  fi
  if [ "$FAKE_GROWTH" = dup ] && [ "$3" = F12 ]; then
    echo '{"ok":false,"error":{"code":"growth-not-measured","message":"m","fix":"dla ledger duplicate F12 --of F1   (same site: the same leak as F1, whose alloc-test on H1 favored leak; if it is a leak of its own: dla alloc-test H1 --finding F12)"}}'; exit 2
  fi
  if [ "$FAKE_GROWTH" = alloc ] && [ "$3" = F12 ]; then
    echo '{"ok":false,"error":{"code":"growth-not-measured","message":"m","fix":"dla ledger add --sibling-of F12 --origin hypothesis --hypothesis N-WARM --refute-if \"growth continues\" --evidence E6   then   dla alloc-test H1 --finding F12"}}'; exit 2
  fi
  if [ "$FAKE_GROWTH" = placeholder ] && [ "$3" = F12 ]; then
    echo '{"ok":false,"error":{"code":"growth-not-measured","message":"m","fix":"dla ledger add --sibling-of F12 --origin hypothesis --hypothesis N-WARM --refute-if \"growth continues\" --evidence E6   then   dla ledger test F12 --evidence E5   then   dla ledger annotate F12 --site <file:line>   then   dla ledger confirm F12 --evidence E6"}}'; exit 2
  fi
  if [ -n "$FAKE_NOTHING_MEASURED" ]; then
    case "$*" in *"--reason inconclusive"*)
      echo '{"ok":false,"error":{"code":"measurement-required","message":"m","fix":"f"}}'; exit 2;;
    esac
  fi
  echo '{"ok":true}';;
"trend S2") echo '{"ok":true}';;
"gate check")
  n=$(cat gate.count 2>/dev/null || echo 0)
  echo $((n + 1)) > gate.count
  if [ "$n" = 0 ]; then
    echo '{"ok":false,"missing_total":6,"pointer":"gate1.json","missing":[]}'; exit 1
  fi
  if [ -n "$FAKE_GAPS" ]; then
    echo '{"ok":false,"missing_total":2,"pointer":"gate2.json","missing":[]}'; exit 1
  fi
  echo '{"ok":true}';;
"intervene H1")
  echo '{"ok":true,"effect":"growth-removed","evidence":["E9"]}';;
"ledger strong")
  if [ -n "$FAKE_STRONG_CODE" ]; then
    echo "{\"ok\":false,\"error\":{\"code\":\"$FAKE_STRONG_CODE\",\"message\":\"m\"}}"; exit 2
  fi
  echo '{"ok":true}';;
*) echo '{"ok":true}';;
esac
"#;

    #[cfg(unix)]
    const GATE1: &str = r#"{"missing":[
      {"kind":"checklist_item","id":"intake.target","description":"d","fix":"dla ledger resolve intake.target --status answered --evidence E1"},
      {"kind":"series","id":"S2","description":"d","fix":"dla trend S2"},
      {"kind":"open_item","id":"O1","description":"d","fix":"dla ledger resolve O1 --as unresolved --reason inconclusive --remedy \"<text>\""},
      {"kind":"trend_column","id":"T1:os.rss","description":"d","fix":"dla ledger add --origin growth-series --evidence E11   # column os.rss"},
      {"kind":"trend_column","id":"T2:os.rss","description":"d","fix":"dla trend S3"},
      {"kind":"explanation","id":"F9","description":"d","fix":"dla ledger explain F9 ..."}]}"#;

    #[cfg(unix)]
    const GATE2: &str = r#"{"missing":[
      {"kind":"trend_column","id":"T2:os.rss","description":"d","fix":"dla trend S3"},
      {"kind":"explanation","id":"F9","description":"d","fix":"dla ledger explain F9 ..."}]}"#;

    #[cfg(unix)]
    const LEDGER: &str = concat!(
        r#"{"type":"evidence","evidence_id":"E5","kind":"workload","authority":"test","result":{"harness":"H1","series":["S1"]}}"#,
        "\n",
        r#"{"type":"evidence","evidence_id":"E6","kind":"growth-series","authority":"test","result":{"series":"S1","trend":"T1"}}"#,
        "\n",
        r#"{"type":"finding_added","finding":{"id":"F1","origin":"census","site":"src/Cache.java:20","owner":"app.Cache.map","holder":"container-field","supports":["E6"]}}"#,
        "\n",
        r#"{"type":"transition","finding":"F1","from":"under_test","to":"confirmed","evidence":["E6"]}"#,
        "\n",
        r#"{"type":"finding_added","finding":{"id":"F9","origin":"census","owner":"app.Other.table","holder":"static/global","supports":["E6"]}}"#,
        "\n",
        r#"{"type":"transition","finding":"F9","from":"under_test","to":"confirmed","evidence":["E6"]}"#,
        "\n",
    );

    #[cfg(unix)]
    fn expected(cause: &str, holder: &str) -> Expected {
        toml::from_str(&format!(
            r#"
schema_version = 1
id = "t"
runtime = "jvm"
category = "archetype-leak"
pair = "t-ctl"
dynamic_confirmation = true
[task]
prompt = "p"
[[leak]]
id = "L1"
site = "src/Cache.java:20"
holder = "{holder}"
region = "heap"
cause = "{cause}"
"#
        ))
        .expect("expected.toml parses")
    }

    /// Runs `run` against the stand-in; the row and the calls it made.
    #[cfg(unix)]
    fn drive_fake(
        expected: &Expected,
        off: bool,
        env: &[(&str, &str)],
    ) -> (super::super::FixtureRow, String) {
        drive_fake_with(expected, off, env, GATE2)
    }

    /// Like [`drive_fake`], with the items the gate names on its second answer.
    #[cfg(unix)]
    fn drive_fake_with(
        expected: &Expected,
        off: bool,
        env: &[(&str, &str)],
        gate2: &str,
    ) -> (super::super::FixtureRow, String) {
        drive_fake_full(expected, off, env, gate2, Vec::new())
    }

    /// Like [`drive_fake_with`], with the summarize steps that already ran.
    #[cfg(unix)]
    fn drive_fake_full(
        expected: &Expected,
        off: bool,
        env: &[(&str, &str)],
        gate2: &str,
        summarize_log: Vec<crate::dynamic_cmd::SummarizeStep>,
    ) -> (super::super::FixtureRow, String) {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("dla");
        fs::write(&bin, format!("#!/bin/sh\n{FAKE}")).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        let project = t.path().join("project");
        fs::create_dir_all(project.join(".dla/R1")).unwrap();
        fs::write(project.join(".dla/current"), "R1\n").unwrap();
        fs::write(project.join(".dla/R1/ledger.jsonl"), LEDGER).unwrap();
        // A series that no trend covers: the summarize step made it.
        fs::create_dir_all(project.join(".dla/R1/series")).unwrap();
        fs::write(project.join(".dla/R1/series/S9.json"), "{}").unwrap();
        fs::write(project.join("gate1.json"), GATE1).unwrap();
        fs::write(project.join("gate2.json"), gate2).unwrap();
        let log = t.path().join("calls.log");
        let mut settings = format!(
            "FAKE_LOG='{}'\nFAKE_ARCH='{}'\n",
            log.display(),
            if off { "off" } else { "on" }
        );
        for (k, v) in env {
            settings.push_str(&format!("{k}='{v}'\n"));
        }
        fs::write(project.join("fake.env"), settings).unwrap();
        let mut fx = Fx {
            plan: super::super::Plan {
                entry: Entry::Repository,
                runtimes: 1,
                artifacts: Vec::new(),
            },
            bin: &bin,
            project,
            plugin_root: t.path(),
            data_dir: t.path().join("data"),
            log_dir: t.path().join("logs"),
            seq: 0,
            row: super::super::FixtureRow::default(),
            timeout: std::time::Duration::from_secs(30),
            timed_out: false,
            worker: None,
            path_dir: None,
            unset_vars: Vec::new(),
            pending: Vec::new(),
            provided: None,
            last_harness_refusal: None,
        };
        fx.row.harnesses = vec!["H1".to_owned()];
        fx.row.summarize_cmds = vec![
            vec!["summarize".into(), "heap-graph".into(), "a.hprof".into()],
            vec![
                "summarize".into(),
                "type-histogram-diff".into(),
                "h.txt".into(),
            ],
        ];
        fx.row.summarize_log = summarize_log;
        run(&mut fx, expected, off);
        let calls = fs::read_to_string(&log).unwrap_or_default();
        (std::mem::take(&mut fx.row), calls)
    }

    #[cfg(unix)]
    #[test]
    fn a_shipped_row_is_labelled_with_its_cause() {
        let (row, calls) = drive_fake(&expected("L-COLLECT", "container-field"), false, &[]);
        assert!(
            calls.contains("ledger label F1 --as L-COLLECT\n"),
            "{calls}"
        );
        assert!(calls.contains("ledger label F1 --suggest\n"), "{calls}");
        let l = &row.policy.labels[0];
        assert_eq!((l.finding.as_str(), l.result.as_str()), ("F1", "ok"));
        assert_eq!(l.detail, "L1 L-COLLECT");
        // F9 matches no expected leak: the final gate needs a decision, and the policy
        // picks no archetype it was not given. It reads --suggest and records the rows met.
        assert!(
            row.policy.labels[1]
                .result
                .starts_with("not labelled; UNCLASSIFIED (suggest met L-COLLECT)"),
            "{:?}",
            row.policy.labels[1]
        );
        assert!(
            calls.contains("ledger label F9 --as UNCLASSIFIED --note"),
            "{calls}"
        );
        assert!(calls.contains("rows met: L-COLLECT"), "{calls}");
        assert!(!calls.contains("label F9 --as L-"), "{calls}");
        assert!(
            row.failures.iter().all(|f| !f.starts_with("label ")),
            "{:?}",
            row.failures
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_label_still_gets_a_label_decision_for_the_final_gate() {
        let (_, calls) = drive_fake(
            &expected("L-COLLECT", "container-field"),
            true,
            &[("FAKE_LABEL_CODE", "archetypes-off")],
        );
        assert!(
            calls.contains("ledger label F1 --as UNCLASSIFIED --note"),
            "{calls}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_label_item_at_the_final_gate_is_answered_with_unclassified() {
        let gate2 = r#"{"ok":false,"missing_total":1,"missing":[
          {"kind":"label","id":"F7","description":"d","fix":"dla ledger label F7 --suggest"}]}"#;
        let (_, calls) = drive_fake_with(
            &expected("L-COLLECT", "container-field"),
            false,
            &[("FAKE_GAPS", "1")],
            gate2,
        );
        assert!(
            calls.contains("ledger label F7 --as UNCLASSIFIED --note"),
            "{calls}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_label_of_a_shipped_row_is_a_failure() {
        let (row, _) = drive_fake(
            &expected("L-COLLECT", "container-field"),
            false,
            &[("FAKE_LABEL_CODE", "label-evidence-missing")],
        );
        assert!(
            row.failures
                .iter()
                .any(|f| f == "leak L1 (L-COLLECT) label refused label-evidence-missing"),
            "{:?}",
            row.failures
        );
        assert!(
            row.policy.labels[0]
                .result
                .starts_with("refused label-evidence-missing; UNCLASSIFIED"),
            "{:?}",
            row.policy.labels[0]
        );
    }

    #[cfg(unix)]
    #[test]
    fn with_archetypes_off_the_label_must_be_refused_with_archetypes_off() {
        let e = expected("L-COLLECT", "container-field");
        let (row, _) = drive_fake(&e, true, &[("FAKE_LABEL_CODE", "archetypes-off")]);
        assert!(
            row.failures.iter().all(|f| !f.starts_with("label ")),
            "{:?}",
            row.failures
        );
        assert!(
            row.policy.labels[0]
                .result
                .starts_with("refused archetypes-off (expected); UNCLASSIFIED"),
            "{:?}",
            row.policy.labels[0]
        );
        // Accepted with archetypes off: a failure.
        let (row, _) = drive_fake(&e, true, &[]);
        assert!(
            row.failures
                .iter()
                .any(|f| f == "leak L1 (L-COLLECT) label was accepted with archetypes off"),
            "{:?}",
            row.failures
        );
        // Another refusal is a failure too.
        let (row, _) = drive_fake(&e, true, &[("FAKE_LABEL_CODE", "label-state")]);
        assert!(
            row.failures
                .iter()
                .any(|f| f.contains("expected archetypes-off")),
            "{:?}",
            row.failures
        );
        // `--suggest` has to say that archetypes are off.
        let (row, _) = drive_fake(&e, false, &[]);
        assert!(row.failures.is_empty() || row.failures.iter().all(|f| !f.contains("suggest")));
    }

    #[cfg(unix)]
    #[test]
    fn a_cause_with_no_row_in_the_runtime_reference_is_labelled_with_a_note() {
        let e = expected("L-OWNERSHIP", "container-field");
        let (row, calls) = drive_fake(&e, false, &[("FAKE_NEEDS_NOTE", "1")]);
        assert!(
            calls.contains("ledger label F1 --as L-OWNERSHIP --note "),
            "{calls}"
        );
        assert_eq!(row.policy.labels[0].result, "ok (after --note)");
        assert!(
            row.failures.iter().all(|f| !f.starts_with("leak L1")),
            "{:?}",
            row.failures
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_refusal_for_missing_evidence_is_followed_through_its_printed_fix() {
        let e = expected("L-COLLECT", "container-field");
        // `--evidence E..`: the ledger has the records, the finding does not cite them.
        let (row, calls) = drive_fake(
            &e,
            false,
            &[(
                "FAKE_LABEL_FIX",
                "dla ledger label F1 --as L-COLLECT --evidence E5,E6",
            )],
        );
        assert!(
            calls.contains("ledger label F1 --as L-COLLECT --evidence E5,E6\n"),
            "{calls}"
        );
        assert_eq!(row.policy.labels[0].result, "ok (after --evidence E5,E6)");
        assert!(row.failures.iter().all(|f| !f.starts_with("label ")));
        // `dla summarize heap-graph ... --finding F1`: the command that ran is run again
        // narrowed to the finding (the other operations are left alone), then the label.
        let (row, calls) = drive_fake(
            &e,
            false,
            &[(
                "FAKE_LABEL_FIX",
                "dla harness run <H> --capture heap, dla summarize heap-graph <dumps> --finding F1   (native: the vgdb chain)",
            )],
        );
        let lines: Vec<&str> = calls.lines().collect();
        let narrowed = lines
            .iter()
            .position(|l| *l == "summarize heap-graph a.hprof --finding F1")
            .expect("narrowed summarize");
        assert!(lines[narrowed + 1..].contains(&"ledger label F1 --as L-COLLECT"));
        assert!(!calls.contains("type-histogram-diff"), "{calls}");
        assert_eq!(
            row.policy.labels[0].result,
            "ok (after summarize heap-graph --finding)"
        );
        // `dla trend <S>`: the series no trend covers is trended, then the label is tried.
        let (row, calls) = drive_fake(
            &e,
            false,
            &[(
                "FAKE_LABEL_FIX",
                "dla harness run <H>, dla trend <S>   (a passing column tied to F1)",
            )],
        );
        let lines: Vec<&str> = calls.lines().collect();
        let trended = lines
            .iter()
            .position(|l| *l == "trend S9")
            .expect("trend S9");
        assert!(lines[trended + 1..].contains(&"ledger label F1 --as L-COLLECT"));
        assert_eq!(row.policy.labels[0].result, "ok (after trend)");
        // A fix that names nothing the policy can do stays a refusal.
        let (row, _) = drive_fake(
            &e,
            false,
            &[("FAKE_LABEL_FIX", "dla summarize non-heap <captures>")],
        );
        assert!(
            row.failures
                .iter()
                .any(|f| f
                    == "leak L1 (L-COLLECT) label refused label-evidence-missing [summarize non-heap: did not run]")
        );
        // With archetypes off nothing is followed.
        let (_, calls) = drive_fake(
            &e,
            true,
            &[
                ("FAKE_LABEL_CODE", "archetypes-off"),
                (
                    "FAKE_LABEL_FIX",
                    "dla ledger label F1 --as L-COLLECT --evidence E5",
                ),
            ],
        );
        assert!(!calls.contains("--as L-COLLECT --evidence"), "{calls}");
    }

    #[cfg(unix)]
    #[test]
    fn a_label_refused_for_missing_evidence_prints_the_steps_that_could_have_produced_it() {
        let e = expected("L-COLLECT", "container-field");
        let step = |op: &str, backend: &str, gate: &str, reasons: &[&str]| {
            crate::dynamic_cmd::SummarizeStep {
                op: op.to_owned(),
                backend: backend.to_owned(),
                gate: gate.to_owned(),
                tied: "none".to_owned(),
                reasons: reasons.iter().map(|r| (*r).to_owned()).collect(),
                detail: if gate == "fail" {
                    vec!["holder X bytes/blocks per capture: 1:- 2:5B/1".to_owned()]
                } else {
                    Vec::new()
                },
            }
        };
        let (row, _) = drive_fake_full(
            &e,
            false,
            &[(
                "FAKE_LABEL_FIX",
                "dla summarize alloc-stack-diff <captures> --finding F1   or   dla summarize non-heap <captures>",
            )],
            GATE2,
            vec![
                step(
                    "alloc-stack-diff",
                    "shim-alloc-stacks",
                    "fail",
                    &["no stack grows at every step"],
                ),
                step("heap-graph", "hprof", "pass", &[]),
            ],
        );
        let f = row
            .failures
            .iter()
            .find(|f| f.starts_with("leak L1 (L-COLLECT) label refused label-evidence-missing"))
            .unwrap_or_else(|| panic!("{:?}", row.failures));
        assert!(
            f.contains(
                "summarize alloc-stack-diff via shim-alloc-stacks: gate fail, tied none, reasons: no stack grows at every step"
            ),
            "{f}"
        );
        assert!(f.contains("summarize non-heap: did not run"), "{f}");
        // A step of an operation the fix does not name is left out.
        assert!(!f.contains("heap-graph"), "{f}");
        // What the failed gate saw is printed with the decisions.
        assert!(
            row.steps.iter().any(|l| l
                == "alloc-stack-diff via shim-alloc-stacks: holder X bytes/blocks per capture: 1:- 2:5B/1"),
            "{:?}",
            row.steps
        );
    }

    #[test]
    fn the_printed_fix_is_read_for_evidence_and_operations() {
        assert_eq!(
            evidence_in_label_fix("dla ledger label F1 --as L-HANDLE --evidence E10,E14"),
            Some("E10,E14".to_owned())
        );
        assert_eq!(
            evidence_in_label_fix("dla ledger label F1 --as X --evidence <E>"),
            None
        );
        assert_eq!(
            evidence_in_label_fix("dla summarize heap-graph x --evidence E1"),
            None
        );
        assert_eq!(
            summarize_ops_in(
                "dla harness run <H> --capture heap, dla summarize heap-graph <dumps> --finding F6   or   dla summarize type-histogram-diff <captures> --finding F6"
            ),
            ["heap-graph", "type-histogram-diff"]
        );
        assert!(summarize_ops_in("dla gap   or   dla intervene <H> --finding F1").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn unclassified_needs_a_note_and_is_allowed_with_archetypes_off() {
        for off in [false, true] {
            let (row, calls) = drive_fake(&expected("UNCLASSIFIED", "container-field"), off, &[]);
            assert!(
                calls.contains("ledger label F1 --as UNCLASSIFIED --note "),
                "{calls}"
            );
            assert!(
                row.failures.iter().all(|f| !f.starts_with("label ")),
                "{:?}",
                row.failures
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_row_without_a_shipped_prose_row_and_a_wrong_holder_are_not_tried() {
        let (row, calls) = drive_fake(&expected("L-NOROW", "container-field"), false, &[]);
        assert!(!calls.contains("--as L-NOROW"), "{calls}");
        assert!(row.policy.labels[0].result.contains("no shipped row"));
        let (row, calls) = drive_fake(&expected("L-COLLECT", "static/global"), false, &[]);
        assert!(!calls.contains("--as L-COLLECT"), "{calls}");
        assert!(row.policy.labels[0].result.starts_with("not tried: holder"));
        assert!(row.failures.iter().all(|f| !f.starts_with("label ")));
    }

    #[cfg(unix)]
    #[test]
    fn the_label_comes_after_the_explanation_and_the_intervention() {
        let (_, calls) = drive_fake(&expected("L-COLLECT", "container-field"), false, &[]);
        let pos = |s: &str| calls.lines().position(|l| l.starts_with(s)).expect(s);
        assert!(pos("ledger explain F1") < pos("intervene H1"));
        assert!(pos("intervene H1") < pos("ledger label F1 --as L-COLLECT"));
        assert!(pos("ledger label F1 --as L-COLLECT") < pos("gate check --final"));
    }

    #[cfg(unix)]
    #[test]
    fn a_finding_without_a_writer_gets_its_site_as_the_writer_then_an_explanation() {
        let (row, calls) = drive_fake(&expected("L-COLLECT", "container-field"), false, &[]);
        let lines: Vec<&str> = calls.lines().collect();
        let annotate = lines
            .iter()
            .position(|l| *l == "ledger annotate F1 --writer src/Cache.java:20")
            .expect("annotate");
        let explain = lines
            .iter()
            .position(|l| l.starts_with("ledger explain F1 --tag inferred --adds src/Cache.java:20 --removal never --text "))
            .expect("explain");
        assert!(annotate < explain);
        assert_eq!(row.policy.explains[0].result, "ok");
        // F9 has an owner and no site (an artifact finding): the owner and holder are named
        // and no remover was found.
        assert_eq!(row.policy.explains[1].result, "ok");
        assert!(
            calls.lines().any(|l| l.starts_with(
                "ledger explain F9 --tag inferred --removal not-found --text app.Other.table is the static/global holder"
            )),
            "{calls}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_explanation_is_a_failure() {
        let (row, _) = drive_fake(
            &expected("L-COLLECT", "container-field"),
            false,
            &[("FAKE_EXPLAIN_CODE", "explain-adds")],
        );
        assert!(
            row.failures
                .iter()
                .any(|f| f == "explain of F1 refused explain-adds"),
            "{:?}",
            row.failures
        );
    }

    #[cfg(unix)]
    #[test]
    fn intervene_stubs_the_writers_on_the_confirming_harness_and_strong_follows() {
        let (row, calls) = drive_fake(&expected("L-COLLECT", "container-field"), false, &[]);
        assert!(
            calls.contains("intervene H1 --finding F1 --stub-writer src/Cache.java:20\n"),
            "{calls}"
        );
        let i = &row.policy.interventions[0];
        assert_eq!(i.result, "growth-removed");
        // The evidence the intervention wrote is not in the stand-in's ledger, so strong has
        // no eligible record and is not asked.
        assert_eq!(row.policy.strong[0].result, "no eligible record");
    }

    #[cfg(unix)]
    #[test]
    fn the_close_out_follows_the_commands_the_gate_names_and_reports_the_rest() {
        let (row, calls) = drive_fake(
            &expected("L-COLLECT", "container-field"),
            false,
            &[("FAKE_GAPS", "1")],
        );
        let c = |s: &str| calls.lines().any(|l| l.starts_with(s));
        assert!(
            c("ledger resolve intake.target --status answered --evidence E1"),
            "{calls}"
        );
        assert!(c("trend S2"));
        assert!(c(
            "ledger resolve O1 --as unresolved --reason inconclusive --remedy "
        ));
        assert!(c("ledger add --origin growth-series --evidence E11"));
        assert!(!calls.contains("# column"), "the gate's comment is cut");
        assert!(c(
            "ledger resolve F12 --as unresolved --reason inconclusive"
        ));
        // The gate's own fixes are followed, the artifact explanation included. The stand-in
        // gate never passes, so what it still names is missing, not a known gap.
        assert!(c("trend S3"));
        assert!(c(
            "ledger explain F9 --tag inferred --removal not-found --text "
        ));
        let g = row.policy.gate.as_ref().unwrap();
        assert!(!g.passed && !g.ok, "{g:?}");
        assert_eq!(g.first_missing, 6);
        assert!(g.known_gaps.is_empty(), "{:?}", g.known_gaps);
        assert_eq!(g.missing.len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_finding_added_from_a_column_takes_the_route_the_refusal_prints() {
        // Part of the measured finding when the refusal offers `ledger duplicate`.
        let (_, calls) = drive_fake(
            &expected("L-COLLECT", "container-field"),
            false,
            &[("FAKE_GAPS", "1"), ("FAKE_GROWTH", "dup")],
        );
        let c = |s: &str| calls.lines().any(|l| l.starts_with(s));
        assert!(c("ledger duplicate F12 --of F1"), "{calls}");
        assert!(!c("alloc-test H1 --finding F12"), "{calls}");
        // Else the alloc-test, then the step it prints (a command with a placeholder is not run).
        let (_, calls) = drive_fake(
            &expected("L-COLLECT", "container-field"),
            false,
            &[("FAKE_GAPS", "1"), ("FAKE_GROWTH", "alloc")],
        );
        let c = |s: &str| calls.lines().any(|l| l.starts_with(s));
        assert!(c("ledger add --sibling-of F12"), "{calls}");
        assert!(c("alloc-test H1 --finding F12"), "{calls}");
        assert!(c("ledger confirm F12 --evidence E30"), "{calls}");
        assert!(!c("ledger refute <F>"), "{calls}");
    }

    #[cfg(unix)]
    #[test]
    fn a_route_that_reaches_a_placeholder_runs_the_alloc_test_of_the_finding_instead() {
        // The route of a dump lead that needs a site nobody can give: the policy stops at the
        // placeholder and decides the finding by the alloc-test of the harness that measured it
        // (the newest workload evidence names it), then follows what the alloc-test prints.
        let (_, calls) = drive_fake(
            &expected("L-COLLECT", "container-field"),
            false,
            &[("FAKE_GAPS", "1"), ("FAKE_GROWTH", "placeholder")],
        );
        let c = |s: &str| calls.lines().any(|l| l.starts_with(s));
        assert!(c("ledger add --sibling-of F12"), "{calls}");
        assert!(c("ledger test F12 --evidence E5"), "{calls}");
        assert!(!c("ledger annotate F12"), "{calls}");
        assert!(c("alloc-test H1 --finding F12"), "{calls}");
        assert!(c("ledger confirm F12 --evidence E30"), "{calls}");
        // The route's own confirm (after the placeholder) is not run: the alloc-test's is.
        assert!(!c("ledger confirm F12 --evidence E6"), "{calls}");
    }

    #[test]
    fn the_finding_of_a_ledger_command_is_the_root_of_its_first_id() {
        assert_eq!(
            finding_of_command("dla ledger annotate F9 --site <file:line>").as_deref(),
            Some("F9")
        );
        assert_eq!(
            finding_of_command("dla ledger confirm F9.n2 --evidence <E>").as_deref(),
            Some("F9")
        );
        assert_eq!(finding_of_command("dla trend <S>"), None);
        assert_eq!(finding_of_command("dla ledger resolve O1 --as x"), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_close_out_falls_back_to_not_exercised_when_nothing_was_measured_for_the_item() {
        // The ledger refuses `inconclusive` with `measurement-required` for an item no
        // measurement is tied to; the close is then repeated with the reason that is true.
        let (_, calls) = drive_fake(
            &expected("L-COLLECT", "container-field"),
            false,
            &[("FAKE_GAPS", "1"), ("FAKE_NOTHING_MEASURED", "1")],
        );
        let c = |s: &str| calls.lines().any(|l| l.starts_with(s));
        assert!(
            c("ledger resolve O1 --as unresolved --reason inconclusive"),
            "{calls}"
        );
        assert!(
            c("ledger resolve O1 --as unresolved --reason not_exercised --remedy "),
            "{calls}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_close_out_takes_the_reason_the_gate_names_without_a_refused_try() {
        let gate2 = r#"{"missing":[
          {"kind":"open_item","id":"O5","description":"d","fix":"dla ledger resolve O5 --as unresolved --reason not_exercised --remedy \"<text>\""},
          {"kind":"open_item","id":"O6","description":"d","fix":"dla ledger resolve O6 --as unresolved --reason inconclusive --remedy \"<text>\""}]}"#;
        let (_, calls) = drive_fake_with(
            &expected("L-COLLECT", "container-field"),
            false,
            &[("FAKE_GAPS", "1"), ("FAKE_NOTHING_MEASURED", "1")],
            gate2,
        );
        let c = |s: &str| calls.lines().any(|l| l.starts_with(s));
        // Nothing measured for O5: one call, the reason that is true.
        assert!(
            c("ledger resolve O5 --as unresolved --reason not_exercised"),
            "{calls}"
        );
        assert!(
            !c("ledger resolve O5 --as unresolved --reason inconclusive"),
            "{calls}"
        );
        // O6 is tried as the gate names it (the stand-in refuses it here, so it falls back).
        assert!(
            c("ledger resolve O6 --as unresolved --reason inconclusive"),
            "{calls}"
        );
    }

    #[cfg(unix)]
    const GATE_RESIDUAL: &str = r#"{"missing":[
      {"kind":"residual_capture","id":"H1:residual-capture","description":"1 heap residual row of S1 over the threshold","fix":"dla harness run H1 --mode fresh --capture alloc,heap, then the `dla summarize` commands it prints"}]}"#;

    #[cfg(unix)]
    #[test]
    fn a_residual_capture_item_is_followed_by_the_capture_and_its_summaries_once() {
        let (_row, calls) = drive_fake_with(
            &expected("L-COLLECT", "container-field"),
            false,
            &[("FAKE_GAPS", "1")],
            GATE_RESIDUAL,
        );
        let lines: Vec<&str> = calls.lines().collect();
        let at = |s: &str| lines.iter().position(|l| l.starts_with(s));
        let run = at("harness run H1 --mode fresh --capture alloc,heap").expect(&calls);
        let first = at("summarize alloc-stack-diff a b").expect(&calls);
        let second = at("summarize non-heap c").expect(&calls);
        assert!(run < first && first < second, "{calls}");
        assert!(
            lines[second..].iter().any(|l| l.starts_with("gate check")),
            "the gate is asked again: {calls}"
        );
        // The gate names the item in every round; the capture is taken once per harness.
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.starts_with("harness run"))
                .count(),
            1,
            "{calls}"
        );
    }

    #[test]
    fn the_capture_of_a_rust_residual_item_is_read_as_printed() {
        // Rust takes `alloc` only: the text before `, then` is the whole command.
        assert_eq!(
            capture_fix(
                "dla harness run H1 --mode fresh --capture alloc, then the `dla summarize` commands it prints"
            ),
            Some((
                "H1".to_owned(),
                "dla harness run H1 --mode fresh --capture alloc".to_owned()
            ))
        );
    }

    #[cfg(unix)]
    const GATE_RESIDUAL_RUST: &str = r#"{"missing":[
      {"kind":"residual_capture","id":"H1:residual-capture","description":"1 heap residual row of S1 over the threshold","fix":"dla harness run H1 --mode fresh --capture alloc, then the `dla summarize` commands it prints"}]}"#;

    #[cfg(unix)]
    #[test]
    fn a_rust_residual_capture_item_is_followed_by_the_alloc_capture_and_its_summaries() {
        let (_row, calls) = drive_fake_with(
            &expected("L-COLLECT", "container-field"),
            false,
            &[("FAKE_GAPS", "1")],
            GATE_RESIDUAL_RUST,
        );
        let lines: Vec<&str> = calls.lines().collect();
        let at = |s: &str| lines.iter().position(|l| l.starts_with(s));
        let run = at("harness run H1 --mode fresh --capture alloc").expect(&calls);
        assert!(
            !lines[run].contains("alloc,heap"),
            "a Rust run takes alloc only: {calls}"
        );
        let first = at("summarize alloc-stack-diff a b").expect(&calls);
        assert!(run < first, "{calls}");
    }

    #[cfg(unix)]
    #[test]
    fn a_next_batch_refused_with_capture_first_takes_the_capture_and_is_repeated() {
        let gate = r#"{"missing":[
          {"kind":"series","id":"S9","description":"d","fix":"dla harness gen --lang python --driver --next"}]}"#;
        let (_row, calls) = drive_fake_with(
            &expected("L-COLLECT", "container-field"),
            false,
            &[("FAKE_GAPS", "1"), ("FAKE_CAPTURE_FIRST", "1")],
            gate,
        );
        let lines: Vec<&str> = calls.lines().collect();
        let gens: Vec<usize> = (0..lines.len())
            .filter(|&i| lines[i].starts_with("harness gen --lang python --driver --next"))
            .collect();
        let run = lines
            .iter()
            .position(|l| l.starts_with("harness run H1 --mode fresh --capture alloc,heap"))
            .expect(&calls);
        assert_eq!(gens.len(), 2, "{calls}");
        assert!(gens[0] < run && run < gens[1], "{calls}");
        assert!(calls.contains("summarize non-heap c"), "{calls}");
    }

    #[cfg(unix)]
    #[test]
    fn a_resolve_refused_for_a_missing_capture_takes_the_capture_and_is_repeated() {
        let (_row, calls) = drive_fake(
            &expected("L-COLLECT", "container-field"),
            false,
            &[("FAKE_CAPTURE_REFUSE", "1")],
        );
        let lines: Vec<&str> = calls.lines().collect();
        let resolves: Vec<usize> = (0..lines.len())
            .filter(|&i| lines[i].starts_with("ledger resolve O1 --as unresolved"))
            .collect();
        let run = lines
            .iter()
            .position(|l| l.starts_with("harness run H1 --mode fresh --capture alloc,heap"))
            .expect(&calls);
        assert_eq!(resolves.len(), 2, "{calls}");
        assert!(resolves[0] < run && run < resolves[1], "{calls}");
        assert!(calls.contains("summarize non-heap c"), "{calls}");
    }

    #[cfg(unix)]
    #[test]
    fn a_gate_that_passes_after_the_close_out_is_not_a_gap() {
        let (row, _) = drive_fake(&expected("L-COLLECT", "container-field"), false, &[]);
        let g = row.policy.gate.as_ref().unwrap();
        assert!(g.passed && g.ok && g.known_gaps.is_empty(), "{g:?}");
        assert_eq!(g.rounds, 1);
    }

    #[cfg(unix)]
    #[test]
    fn an_item_the_policy_cannot_fix_fails_the_fixture_and_is_named() {
        let gate2 = r#"{"missing":[
          {"kind":"accounting","id":"jvm/census","description":"backend census: 2 of 3 enumerated item(s) are dispositioned","fix":"dla ledger resolve <F> --as unresolved --reason not_exercised --remedy \"<text>\""},
          {"kind":"explanation","id":"F9","description":"d","fix":"dla ledger explain F9 ..."}]}"#;
        let (row, _) = drive_fake_with(
            &expected("L-COLLECT", "container-field"),
            false,
            &[("FAKE_GAPS", "1")],
            gate2,
        );
        let g = row.policy.gate.as_ref().unwrap();
        assert!(!g.passed && !g.ok, "{g:?}");
        assert!(g.missing[0].starts_with("accounting jvm/census: backend census"));
        assert!(g.known_gaps.is_empty());
        assert!(
            row.failures
                .iter()
                .any(|f| f
                    .starts_with("gate check --final: 2 item(s) missing: accounting jvm/census")),
            "{:?}",
            row.failures
        );
    }

    #[test]
    fn the_text_names_everything_the_explain_rules_look_for() {
        let t = explanation_text(
            "src/a/B.java:41",
            "static/global",
            Some("a.B.cache"),
            "src/a/B.java:41",
            None,
        );
        assert!((40..=600).contains(&t.chars().count()), "{t}");
        assert!(t.contains("src/a/B.java:41") && t.contains("static/global"));
        assert!(t.contains("a.B.cache") && t.contains("never"));
        let c = explanation_text("x.py:3", "container-field", None, "x.py:9", Some("x.py:20"));
        assert!(c.contains("x.py:20") && c.contains("only when"));
        assert!(!c.chars().any(char::is_control));
    }

    #[test]
    fn the_fix_comment_is_cut() {
        assert_eq!(
            fix_command("dla ledger add --origin growth-series --evidence E11   # column os.rss"),
            "dla ledger add --origin growth-series --evidence E11"
        );
        assert_eq!(fix_command("dla trend S2"), "dla trend S2");
        assert_eq!(
            fix_command(
                "dla gap S3 --residual   (rows under the threshold, or over it with a resolved open item, account for the column)"
            ),
            "dla gap S3 --residual"
        );
    }

    #[test]
    fn gaps_are_collapsed_by_reason() {
        let lines = vec![
            "trend_column T2:a: why".to_owned(),
            "trend_column T2:b: why".to_owned(),
            "explanation F4: other".to_owned(),
        ];
        let c = collapse(&lines);
        assert_eq!(c.len(), 2);
        assert!(c[0].starts_with("trend_column T2:a, trend_column T2:b: why"));
    }

    #[test]
    fn merged_lines_of_two_workers_do_not_collide_in_the_view() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("ledger.jsonl");
        let lines = [
            r#"{"type":"evidence","worker":"jvm","evidence_id":"E1","kind":"growth-series","authority":"test","result":{}}"#,
            r#"{"type":"finding_added","worker":"jvm","finding":{"id":"F1","origin":"census","site":"a.kt:1","supports":["E1"]}}"#,
            r#"{"type":"evidence","worker":"rust","evidence_id":"E1","kind":"growth-series","authority":"test","result":{}}"#,
            r#"{"type":"finding_added","worker":"rust","finding":{"id":"F1","origin":"census","site":"b.rs:2","supports":["E1"]}}"#,
            r#"{"type":"transition","worker":"rust","finding":"F1","from":"under_test","to":"confirmed","evidence":["E1"]}"#,
            r#"{"type":"finding_annotated","worker":"jvm","finding":"F1","writers":["a.kt:9"],"removers":[]}"#,
            r#"{"type":"finding_labeled","finding":"rust/F1","label":"L-OWNERSHIP"}"#,
        ];
        fs::write(&p, lines.join("\n")).unwrap();
        let v = View::read(&p);
        assert_eq!(v.findings.len(), 2);
        assert_eq!(v.evidence.len(), 2);
        let jvm = v.finding("jvm/F1").unwrap();
        let rust = v.finding("rust/F1").unwrap();
        assert_eq!(jvm.supports, ["jvm/E1"]);
        assert_eq!(jvm.writers, ["a.kt:9"]);
        assert_eq!(jvm.state, "candidate");
        assert_eq!(rust.state, "confirmed");
        assert_eq!(rust.confirmed.as_ref().unwrap().1, ["rust/E1"]);
        assert_eq!(rust.label.as_deref(), Some("L-OWNERSHIP"));
    }

    #[test]
    fn only_the_shipped_rows_are_labelled() {
        assert!(SHIPPED_ROWS.contains(&"L-COLLECT"));
        assert!(SHIPPED_ROWS.contains(&"L-STALE"));
        assert!(!SHIPPED_ROWS.contains(&"L-NOPE"));
        let mut sorted = SHIPPED_ROWS;
        sorted.sort_unstable();
        assert_eq!(sorted, SHIPPED_ROWS, "keep the list sorted");
    }
}
