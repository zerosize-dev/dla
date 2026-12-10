//! Stage and final gates: `dla gate check`.
//!
//! [`evaluate`] is a pure function of a [`RunView`]: the same list feeds `dla gate check`,
//! the stop hooks and `dla run status`, so there is one source of truth for what is still
//! missing. Stages are cumulative: `--stage X` also requires everything the stages before
//! it require. `--final` requires everything the report needs.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use dla_stats::{GateVerdict, TrendShape};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    checklist::AnswerStatus,
    coverage::{BackendStatus, CoverageManifest},
    evidence::EvidenceKind,
    finding::{Finding, FindingState, Polarity, Region, UnresolvedReason},
    ids::FindingId,
    series::ColumnKind,
    state::{EntryPath, Stage},
    trend::{ColumnTrend, TrendReport},
    view::{BlockingItem, BlockingKind, RunView, status},
};

/// Start of the `incomplete_reason` the stop hook writes when it let a run stop at the
/// third stop attempt with no change to the ledger (the first two were blocked).
pub const STOP_BLOCKED_REASON: &str = "stop hook let the stop through after";

/// How many missing items `dla gate check` prints; the full list goes to a file.
pub const SHOWN_MISSING: usize = 5;

/// A run the `dla` rules do not govern before it has a ledger of its own: artifact and
/// symptom runs have no probe, sweep or series.
fn probes_and_sweeps(view: &RunView) -> bool {
    matches!(view.state.entry, EntryPath::Repository | EntryPath::Process)
}

/// What a gate checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateTarget {
    /// The requirements of one stage (cumulative).
    Stage(Stage),
    /// Everything the report needs.
    Final,
}

/// One thing that keeps a gate from passing.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Eq)]
pub struct Missing {
    /// What kind of item (`finding`, `open_item`, `checklist_item`, `run`, `coverage`, ...).
    pub kind: String,
    /// The finding, open item, checklist item or run ID the item is about.
    pub id: String,
    /// Short description.
    pub description: String,
    /// The command that clears it.
    pub fix: String,
}

/// The result of a gate.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Eq)]
pub struct GateReport {
    /// True when nothing is missing.
    pub ok: bool,
    /// The stage name, or `final`.
    pub stage: String,
    /// Number of actions that are missing: items that wait for the same thing count once.
    pub missing_total: usize,
    /// How many further items wait on those actions (whole-process columns on an open item,
    /// candidates on the queue, findings with one fix). The full list is in the stored file.
    #[serde(default)]
    pub missing_dependents: usize,
    /// The first [`SHOWN_MISSING`] items; the full list is in `<run>/gate/<stage>.json`.
    pub missing: Vec<Missing>,
    /// Where the full list is.
    pub pointer: String,
}

impl GateTarget {
    /// The name used in output and file names: the stage, or `final`.
    pub fn name(self) -> &'static str {
        match self {
            GateTarget::Stage(s) => s.as_str(),
            GateTarget::Final => "final",
        }
    }

    /// True when the target includes the requirements of `stage`.
    fn includes(self, stage: Stage) -> bool {
        match self {
            GateTarget::Stage(s) => s.rank() >= stage.rank(),
            GateTarget::Final => true,
        }
    }
}

/// The stored file for the full list: `gate/<name>.json` relative to the run directory.
pub fn pointer_for(target: GateTarget) -> String {
    format!("gate/{}.json", target.name())
}

/// The missing items as actions: items that wait for the same thing are one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Actions {
    /// One item per action, most urgent first: the measurement queue, findings whose column
    /// grew, triggers, open items, findings still to close, the rest. A line that stands for others says how many
    /// wait on it and names three of them.
    pub list: Vec<Missing>,
    /// How many items were folded into the lines of `list`.
    pub dependents: usize,
}

/// Open item ids (`O13`, `jvm/O1`) named in a fix text.
fn open_items_named(fix: &str) -> Vec<String> {
    fix.split(|c: char| !(c.is_ascii_alphanumeric() || c == '/'))
        .filter(|w| {
            let n = w.rsplit('/').next().unwrap_or("");
            n.len() > 1 && n.starts_with('O') && n[1..].bytes().all(|b| b.is_ascii_digit())
        })
        .map(str::to_owned)
        .collect()
}

/// True when `fix` runs a confirm with its evidence (`dla ledger confirm <F> --evidence <E>`):
/// the route of a finding a measurement decided for leak. The generic hint of a finding under
/// test (`dla ledger confirm F2 or dla ledger refute F2`) names no evidence and is not one.
fn confirms_with_evidence(fix: &str) -> bool {
    fix.match_indices("dla ledger confirm ").any(|(i, m)| {
        let mut words = fix[i + m.len()..].split_whitespace();
        words.next().is_some() && words.next() == Some("--evidence")
    })
}

/// Groups `all` into actions. A whole-process column or residual row whose fix names an open
/// item that is itself listed waits on that open item; a finding whose fix is the batch
/// command of a listed queue item waits on the queue; the rest with the same kind and fix are
/// one action. Nothing is dropped: the full list stays in the stored gate file.
pub fn actions(all: &[Missing]) -> Actions {
    let mut list: Vec<(Missing, Vec<String>)> = Vec::new();
    let mut place: Vec<usize> = Vec::new();
    // Primary lines first: queue and open items (the lines others wait on) and every item that
    // is neither a column, a residual row nor a finding.
    for m in all {
        if !matches!(m.kind.as_str(), "trend_column" | "residual" | "finding") {
            list.push((m.clone(), Vec::new()));
            place.push(list.len() - 1);
        }
    }
    let find = |list: &[(Missing, Vec<String>)], pred: &dyn Fn(&Missing) -> bool| {
        list.iter().position(|(m, _)| pred(m))
    };
    for m in all
        .iter()
        .filter(|m| matches!(m.kind.as_str(), "trend_column" | "residual" | "finding"))
    {
        let mut target: Option<usize> = None;
        if m.kind != "finding" {
            for o in open_items_named(&m.fix) {
                target = find(&list, &|x| x.kind == "open_item" && x.id == o);
                if target.is_some() {
                    break;
                }
            }
        } else {
            target = find(&list, &|x| {
                x.kind == "queue" && !m.fix.is_empty() && x.fix.starts_with(m.fix.as_str())
            });
        }
        if target.is_none() {
            target = find(&list, &|x| x.kind == m.kind && x.fix == m.fix);
        }
        match target {
            Some(i) => list[i].1.push(m.id.clone()),
            None => list.push((m.clone(), Vec::new())),
        }
    }
    let rank = |m: &Missing| match m.kind.as_str() {
        // What a measurement showed and nothing yet acts on leads everything, the queue included.
        HOLDER_KIND | CAPTURE_KIND | RESIDUAL_CAPTURE_KIND => 0,
        "queue" => 1,
        "growth" => 2,
        // A finding a measurement decided for leak, or whose growth a dump measured, waits only
        // on its alloc-test or on its confirm: its route is the fix.
        "finding" if m.fix.contains("alloc-test") || confirms_with_evidence(&m.fix) => 2,
        "trigger" => 3,
        "open_item" => 4,
        // Findings still to close come before the checklist and the other bookkeeping.
        "finding" => 5,
        // What the tool failed at twice, or could not install tools for, is not asked for: it comes after everything that can be
        // done.
        TOOL_FAILED_KIND => 7,
        _ => 6,
    };
    list.sort_by_key(|(m, _)| rank(m));
    let dependents = list.iter().map(|(_, d)| d.len()).sum();
    Actions {
        list: list
            .into_iter()
            .map(|(mut m, deps)| {
                if !deps.is_empty() {
                    // Names of other things only: one finding with several items is not an
                    // example of itself.
                    let mut ex: Vec<&str> = Vec::new();
                    for d in &deps {
                        if *d != m.id && !ex.contains(&d.as_str()) {
                            ex.push(d);
                        }
                    }
                    let more = ex.len() > 3;
                    ex.truncate(3);
                    m.description = if ex.is_empty() {
                        format!(
                            "{} (+{} more item(s) with the same fix)",
                            m.description,
                            deps.len()
                        )
                    } else {
                        format!(
                            "{} (+{} waiting on it: {}{})",
                            m.description,
                            deps.len(),
                            ex.join(", "),
                            if more { ", ..." } else { "" }
                        )
                    };
                }
                m
            })
            .collect(),
        dependents,
    }
}

/// Evaluates a gate on `view`. `worker` limits the check to one worker's slice.
pub fn evaluate(view: &RunView, target: GateTarget, worker: Option<&str>) -> GateReport {
    let all = missing(view, target, worker);
    let acts = actions(&all);
    GateReport {
        ok: all.is_empty(),
        stage: target.name().to_owned(),
        missing_total: acts.list.len(),
        missing_dependents: acts.dependents,
        missing: acts.list.into_iter().take(SHOWN_MISSING).collect(),
        pointer: pointer_for(target),
    }
}

fn kind_name(k: BlockingKind) -> String {
    serde_json::to_value(k)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn from_blocking(b: BlockingItem) -> Missing {
    Missing {
        kind: kind_name(b.kind),
        id: b.id,
        description: b.description,
        fix: b.fix,
    }
}

struct Out(Vec<Missing>);

impl Out {
    fn add(
        &mut self,
        kind: &str,
        id: impl Into<String>,
        description: impl Into<String>,
        fix: impl Into<String>,
    ) {
        self.0.push(Missing {
            kind: kind.to_owned(),
            id: id.into(),
            description: description.into(),
            fix: fix.into(),
        });
    }
}

/// The full list of what a gate still needs, in a stable order: the blockers of
/// [`status`] first (findings, open items, checklist, run), then the stage and final
/// requirements.
pub fn missing(view: &RunView, target: GateTarget, worker: Option<&str>) -> Vec<Missing> {
    match worker {
        Some(w) => worker_missing(view, target, w),
        None => core_missing(view, target),
    }
}

fn core_missing(view: &RunView, target: GateTarget) -> Vec<Missing> {
    let mut out = Out(Vec::new());
    let is_final = target == GateTarget::Final;
    // What a measurement showed and no finding covers leads the list.
    // A parked capture has no command to offer: only the final gate lists it (from the status
    // blockers below), never a stage check.
    if target.includes(Stage::Classify) && probes_and_sweeps(view) {
        out.0.extend(
            measured_lead(view)
                .into_iter()
                .filter(|m| m.kind != TOOL_FAILED_KIND),
        );
    }
    // A contradictory coverage comes first: the step it names is what the open findings'
    // closes wait for, and a list cut short (the Stop hook shows three items) must show it.
    let base = status(view).blocking;
    // An open measurement queue leads whatever else is listed.
    if is_final {
        for b in base.iter().filter(|b| b.kind == BlockingKind::Queue) {
            out.0.push(from_blocking(b.clone()));
        }
        for b in base.iter().filter(|b| b.kind == BlockingKind::Trigger) {
            out.0.push(from_blocking(b.clone()));
        }
        for b in base.iter().filter(|b| b.kind == BlockingKind::Growth) {
            out.0.push(from_blocking(b.clone()));
        }
        coverage_contradiction_items(view, &mut out);
    }
    for b in base {
        let keep = is_final
            || match b.kind {
                BlockingKind::Run | BlockingKind::ChecklistItem | BlockingKind::Integrity => true,
                BlockingKind::Finding
                | BlockingKind::OpenItem
                | BlockingKind::Queue
                | BlockingKind::Trigger
                | BlockingKind::Growth
                | BlockingKind::ToolFailed => false,
            };
        if keep
            && !(is_final
                && matches!(
                    b.kind,
                    BlockingKind::Queue | BlockingKind::Trigger | BlockingKind::Growth
                ))
        {
            out.0.push(from_blocking(b));
        }
    }
    if target.includes(Stage::Intake) {
        intake(view, &mut out);
    }
    if target.includes(Stage::Probe) && probes_and_sweeps(view) {
        probe(view, &mut out);
    }
    if target.includes(Stage::Sweep) && probes_and_sweeps(view) {
        sweep(view, &mut out);
    }
    if target.includes(Stage::Classify) {
        classify(view, is_final, &mut out);
    }
    if target.includes(Stage::Confirm) {
        confirm(view, &mut out);
    }
    if target.includes(Stage::Attribute) {
        attribute(view, &mut out);
    }
    if target.includes(Stage::RuleOut) {
        rule_out(view, &mut out);
    }
    if is_final {
        final_items(view, &mut out);
    }
    out.0
}

// ------------------------------------------------------------------- intake

fn intake(view: &RunView, out: &mut Out) {
    // (d) the checklist, re-validated at gate time: the cited evidence must exist in the
    // merged ledger, an unresolved answer needs its reason and remedy.
    for c in &view.checklist {
        let Some(a) = &c.answer else { continue };
        let id = c.item.id.clone();
        match a.status {
            AnswerStatus::Answered | AnswerStatus::Partial => {
                if a.evidence.is_empty() {
                    out.add(
                        "checklist_item",
                        id.clone(),
                        format!("checklist item {id} is {} and cites no evidence", a.status),
                        format!("dla ledger resolve {id} --status answered --evidence E1"),
                    );
                    continue;
                }
                if let Some(bad) = a
                    .evidence
                    .iter()
                    .find(|e| view.ledger.evidence_by_id(e).is_none())
                {
                    out.add(
                        "checklist_item",
                        id.clone(),
                        format!("checklist item {id} cites {bad}, which is not in the ledger"),
                        format!("dla ledger resolve {id} --status answered --evidence E1"),
                    );
                }
            }
            AnswerStatus::Unresolved => {
                if a.reason.is_none() || a.remedy.as_deref().is_none_or(|r| r.trim().is_empty()) {
                    out.add(
                        "checklist_item",
                        id.clone(),
                        format!("checklist item {id} is unresolved without a reason and a remedy"),
                        format!(
                            "dla ledger resolve {id} --status unresolved --reason tool_missing --remedy \"<text>\""
                        ),
                    );
                }
            }
        }
    }
    let consent_unresolved = view
        .checklist
        .iter()
        .find(|c| c.item.id == "intake.consent")
        .and_then(|c| c.answer.as_ref())
        .is_some_and(|a| a.status == AnswerStatus::Unresolved);
    if view.state.consent.is_none() && !consent_unresolved {
        out.add(
            "consent",
            view.state.run_id.clone(),
            "no consent is recorded for this run",
            "dla consent --tiers 1,2",
        );
    }
}

// -------------------------------------------------------------------- probe

fn probe(view: &RunView, out: &mut Out) {
    if !view
        .ledger
        .evidence()
        .any(|e| e.kind == EvidenceKind::Probe)
    {
        out.add(
            "probe",
            view.state.run_id.clone(),
            "no probe evidence is recorded",
            "dla probe",
        );
    }
    let workers = view.coverage.as_ref().map_or(0, |c| c.workers.len());
    // No runtime was detected: the answer to `intake.runtimes` may say so as unresolved.
    let runtimes_unresolved = view
        .checklist
        .iter()
        .find(|c| c.item.id == "intake.runtimes")
        .and_then(|c| c.answer.as_ref())
        .is_some_and(|a| a.status == AnswerStatus::Unresolved);
    if workers == 0 && !runtimes_unresolved {
        out.add(
            "coverage",
            view.state.run_id.clone(),
            "coverage.json has no runtime row: no runtime was detected or probed",
            "dla probe",
        );
    }
    if let Some(cov) = &view.coverage {
        for (w, wc) in &cov.workers {
            for (b, bc) in &wc.backends {
                let silent = match bc.status {
                    BackendStatus::Ran => false,
                    BackendStatus::Blocked => {
                        bc.reason.as_deref().is_none_or(|r| r.trim().is_empty())
                    }
                    BackendStatus::Missing => {
                        bc.reason.as_deref().is_none_or(|r| r.trim().is_empty())
                            && bc
                                .install_hint
                                .as_deref()
                                .is_none_or(|r| r.trim().is_empty())
                    }
                };
                if silent {
                    out.add(
                        "coverage",
                        format!("{w}/{b}"),
                        format!(
                            "backend {b} of {w} is {} with no reason or install hint",
                            bc.status
                        ),
                        format!("dla sweep --lang {w}"),
                    );
                }
            }
        }
    }
}

// -------------------------------------------------------------------- sweep

/// The runtimes `dla probe` detected from the project's sources and build files, over
/// every probe of the run. `None` when no probe evidence names any (the probe gate says
/// so): every runtime with a coverage row is then held to the sweep.
fn probed_runtimes(view: &RunView) -> Option<BTreeSet<String>> {
    let found: BTreeSet<String> = view
        .ledger
        .evidence()
        .filter(|e| e.kind == EvidenceKind::Probe)
        .filter_map(|e| e.result.get("runtimes").and_then(|v| v.as_array()))
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    (!found.is_empty()).then_some(found)
}

fn sweep(view: &RunView, out: &mut Out) {
    let Some(cov) = &view.coverage else { return };
    // A capture tool (valgrind, heaptrack) adds the `native` runtime to the coverage of a
    // Rust or JVM project: only a runtime the probe found in the sources needs its own
    // census and sweep.
    let probed = probed_runtimes(view);
    for (w, wc) in cov
        .workers
        .iter()
        .filter(|(w, _)| probed.as_ref().is_none_or(|p| p.contains(*w)))
    {
        if !wc.backends.contains_key("census") {
            out.add(
                "coverage",
                format!("{w}/census"),
                format!("no census has run for runtime {w}"),
                format!("dla census --lang {w}"),
            );
        }
        // The built-in `dla` rules run in every sweep, so their row says a sweep happened.
        // `dla probe` does not write that row: it is not a sweep.
        if !wc.backends.contains_key("dla") {
            out.add(
                "coverage",
                format!("{w}/sweep"),
                format!("no sweep has run for runtime {w}"),
                format!("dla sweep --lang {w}"),
            );
        }
    }
    for a in accounting(view).iter().filter(|a| a.hits > a.enumerated) {
        out.add(
            "accounting",
            format!("{}/{}", a.worker, a.backend),
            format!(
                "backend {} of {} reported {} hit(s) and the ledger accounts for {} (hits without a candidate)",
                a.backend, a.worker, a.hits, a.enumerated
            ),
            format!("dla sweep --lang {}   (a hit needs a candidate or a recorded duplicate)", a.worker),
        );
    }
}

// ---------------------------------------------------------------- accounting

/// Disposition accounting of one backend of one worker, derived from the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendAccount {
    /// The coverage worker key (the runtime).
    pub worker: String,
    /// The backend (`census` for the census).
    pub backend: String,
    /// What the backend reported in `coverage.json` (hits).
    pub hits: u64,
    /// Findings of this backend plus recorded duplicates.
    pub enumerated: u64,
    /// Those in a dispositioned state; a duplicate counts when its twin does.
    pub dispositioned: u64,
    /// The findings of this backend that are not dispositioned.
    pub open: Vec<FindingId>,
}

fn backend_of(origin: &str) -> Option<String> {
    if origin == "census" {
        return Some("census".to_owned());
    }
    let rest = origin.strip_prefix("detector:")?;
    Some(rest.split_once('/').map_or(rest, |(b, _)| b).to_owned())
}

/// The coverage worker key of a finding: the runtime of its worker prefix, else the
/// `lang` of the sweep or census evidence it cites, else the only worker there is.
fn worker_key(view: &RunView, cov: &CoverageManifest, f: &Finding) -> Option<String> {
    if let Some(p) = f.id.prefix() {
        let rt = view.state.worker(p).map_or(p, |w| w.runtime.as_str());
        return Some(rt.to_owned());
    }
    for e in &f.supports {
        if let Some(rec) = view.ledger.evidence_by_id(e)
            && matches!(
                rec.kind,
                EvidenceKind::StaticHit | EvidenceKind::CensusHolder
            )
            && let Some(l) = rec.result.get("lang").and_then(|v| v.as_str())
        {
            return Some(l.to_owned());
        }
    }
    (cov.workers.len() == 1)
        .then(|| cov.workers.keys().next().cloned())
        .flatten()
}

/// The accounting of every sweep and census backend in `coverage.json`: findings with
/// that origin backend plus recorded duplicates against the findings that are dispositioned.
/// Backends that are not a source of findings (sampling, harness tools) are not listed.
pub fn accounting(view: &RunView) -> Vec<BackendAccount> {
    let Some(cov) = &view.coverage else {
        return Vec::new();
    };
    // Which (runtime, backend) pairs produced hit evidence at all.
    let mut sources: BTreeSet<(String, String)> = BTreeSet::new();
    for e in view.ledger.evidence() {
        let lang = e.result.get("lang").and_then(|v| v.as_str());
        match (e.kind, lang) {
            (EvidenceKind::StaticHit, Some(l)) => {
                sources.insert((l.to_owned(), e.tool.name.clone()));
            }
            (EvidenceKind::CensusHolder, Some(l)) => {
                sources.insert((l.to_owned(), "census".to_owned()));
            }
            _ => {}
        }
    }
    // (runtime, backend) -> (findings, dispositioned findings, open ids)
    let mut by: BTreeMap<(String, String), (u64, u64, Vec<FindingId>)> = BTreeMap::new();
    for f in view.ledger.findings() {
        let Some(backend) = backend_of(f.origin.as_str()) else {
            continue;
        };
        let Some(w) = worker_key(view, cov, f) else {
            continue;
        };
        let twin = view.ledger.merged_into(&f.id);
        let disp = match twin {
            Some(c) => view
                .ledger
                .finding(c)
                .is_some_and(|c| c.state.is_dispositioned()),
            None => f.state.is_dispositioned(),
        };
        let slot = by.entry((w, backend)).or_default();
        slot.0 += 1;
        if disp {
            slot.1 += 1;
        } else {
            slot.2.push(f.id.clone());
        }
    }
    let mut out = Vec::new();
    for (w, wc) in &cov.workers {
        for (b, bc) in &wc.backends {
            let key = (w.clone(), b.clone());
            if !sources.contains(&key) {
                continue;
            }
            let (n, d, open) = by.remove(&key).unwrap_or_default();
            // A duplicate counts as dispositioned when its twin does; a backend with an
            // open finding cannot say which twin that is, so none is counted then.
            let dup_disp = if open.is_empty() { bc.duplicates } else { 0 };
            out.push(BackendAccount {
                worker: w.clone(),
                backend: b.clone(),
                hits: bc.enumerated,
                enumerated: n + bc.duplicates,
                dispositioned: d + dup_disp,
                open,
            });
        }
    }
    out
}

/// Writes the derived `dispositioned` counts into `coverage.json`.
pub fn write_back_accounting(
    run_dir: &std::path::Path,
    accounts: &[BackendAccount],
) -> Result<(), crate::error::Error> {
    if accounts.is_empty() {
        return Ok(());
    }
    let current = CoverageManifest::load(run_dir)?;
    let unchanged = current.as_ref().is_some_and(|m| {
        accounts.iter().all(|a| {
            m.workers
                .get(&a.worker)
                .and_then(|w| w.backends.get(&a.backend))
                .is_some_and(|b| b.dispositioned == a.dispositioned)
        })
    });
    if unchanged {
        return Ok(());
    }
    CoverageManifest::update(run_dir, |m| {
        for a in accounts {
            if let Some(b) = m
                .workers
                .get_mut(&a.worker)
                .and_then(|w| w.backends.get_mut(&a.backend))
            {
                b.dispositioned = a.dispositioned;
            }
        }
    })?;
    Ok(())
}

// ----------------------------------------------------------------- classify

/// A trend column that is not flat: its gate passed, or its shape is steady or stair.
pub fn non_flat(c: &ColumnTrend) -> bool {
    !not_a_growth_signal(c)
        && (c.gate == GateVerdict::Pass
            || matches!(c.shape, TrendShape::Steady | TrendShape::Stair))
}

/// A column that rises with the work whatever the program holds, so it never passes as growth
/// and is not listed as "not flat": a cumulative time (`jvm.jit_seconds`) and the bytes the Go
/// runtime has released to the operating system (`go.released`).
pub fn not_a_growth_signal(c: &ColumnTrend) -> bool {
    c.unit == crate::series::Unit::Seconds
        || c.name
            .strip_suffix(".pre_gc")
            .unwrap_or(&c.name)
            .eq("go.released")
}

fn evidence_for_column(view: &RunView, t: &TrendReport, c: &ColumnTrend) -> Option<String> {
    let want = match c.kind {
        ColumnKind::Gauge => EvidenceKind::GrowthSeries,
        ColumnKind::Counter => EvidenceKind::UnitCountSeries,
    };
    view.ledger
        .evidence_in_order()
        .filter(|e| e.kind == want)
        .find(|e| e.result.get("trend").and_then(|v| v.as_str()) == Some(t.id.as_str()))
        .map(|e| e.evidence_id.to_string())
}

/// True for a column that measures the whole process or a runtime total (`os.*`, `cgroup.*`,
/// `fd.*`, `jvm.*`, `go.*`, `node.*`, `py.*` and `native.*` totals, `metric:*/total`, the gap
/// split). Such a column is never tied to a finding (the tie rule): no single holder or site
/// explains it. A site-group column (`name@file:line`), a holder or probe column and a
/// per-type count are not whole-process columns.
pub fn is_whole_process(name: &str) -> bool {
    let base = name.strip_suffix(".pre_gc").unwrap_or(name);
    if base.contains('@') {
        return false;
    }
    if base.starts_with("jvm.class:")
        || base.starts_with("py.type:")
        || base.starts_with("dotnet.type:")
    {
        return false;
    }
    if base.starts_with("metric:") {
        return base.ends_with("/total");
    }
    [
        "os.", "cgroup.", "fd.", "gap.", "jvm.", "go.", "node.", "py.", "native.", "dotnet.",
    ]
    .iter()
    .any(|p| base.starts_with(p))
}

/// True for a per-type instance count of a JVM heap (`jvm.class:<name>.count`). It belongs to
/// the heap, but the tie rule ties a type to a finding only through its accumulation class or
/// its field's element type, and never for the generic types (`byte[]`, `String`, collection
/// nodes), so most of these columns have no finding to tie to. The heap residual rows account
/// for them, as they do for a total.
pub fn is_type_count(name: &str) -> bool {
    let base = name.strip_suffix(".pre_gc").unwrap_or(name);
    !base.contains('@') && (base.starts_with("jvm.class:") || base.starts_with("dotnet.type:"))
}

/// The findings tied to a trend column: the one it was probed for, its candidates, and
/// the findings that cite the growth evidence `dla trend` wrote for it. A whole-process
/// column has none.
fn tied_findings<'a>(view: &'a RunView, t: &TrendReport, c: &ColumnTrend) -> Vec<&'a Finding> {
    if is_whole_process(&c.name) {
        return Vec::new();
    }
    let mut ids: Vec<FindingId> = Vec::new();
    ids.extend(c.finding.iter().cloned());
    ids.extend(c.candidates.iter().cloned());
    // A count of what one line allocated ties to the findings at that line and to no other: a
    // finding that cites the growth evidence of the series (it covers every count column of
    // the trend) is not tied to it by that.
    let at_line = crate::grown::is_alloc_site_column(&c.name);
    // A finding at the site of any per-site column (`native.live_blocks@f.rs:9`) is a candidate
    // of it, as `dla trend` lists it. The trend file keeps the candidates of the moment it ran,
    // so a finding added from this very column afterwards is read here, as it is for a line.
    if (at_line || c.name.contains('@'))
        && let Some(site) = crate::grown::column_site(c)
    {
        ids.extend(
            view.ledger
                .findings()
                .filter(|f| crate::grown::finding_is_at_site(&view.ledger, f, site))
                .map(|f| f.id.clone()),
        );
    }
    // A line a holder keeps alive is accounted for by the finding at that holder (see
    // [`held_by_findings`]); it is not growth of a finding of its own.
    if at_line && let Some(site) = crate::grown::column_site(c) {
        ids.extend(
            held_by_findings(view, site)
                .into_iter()
                .map(|f| f.id.clone()),
        );
    }
    if !at_line {
        // The evidence `dla trend` wrote for the column (its gauge group or its counter group).
        // A capture summary's gauge and counter columns are the bytes and the block count of the
        // same stacks, so a finding made from either record ties both.
        let mut evidence: Vec<String> = evidence_for_column(view, t, c).into_iter().collect();
        if view.summary_series.contains(&t.series) {
            for kind in [EvidenceKind::GrowthSeries, EvidenceKind::UnitCountSeries] {
                evidence.extend(
                    view.ledger
                        .evidence_in_order()
                        .filter(|e| e.kind == kind)
                        .filter(|e| {
                            e.result.get("trend").and_then(|v| v.as_str()) == Some(t.id.as_str())
                        })
                        .map(|e| e.evidence_id.to_string()),
                );
            }
        }
        for eid in evidence
            .iter()
            .filter_map(|e| e.parse::<crate::ids::EvidenceId>().ok())
        {
            ids.extend(
                view.ledger
                    .findings()
                    .filter(|f| f.supports.contains(&eid))
                    .map(|f| f.id.clone()),
            );
        }
    }
    // `dla alloc-test` writes a trend for its plateau and purge test and a discriminator
    // that names the trend and the columns it tested: a finding that cites that
    // discriminator is tied to the columns it names.
    for e in view.ledger.evidence().filter(|e| {
        e.kind == EvidenceKind::Discriminator
            && e.result.get("trend").and_then(|v| v.as_str()) == Some(t.id.as_str())
            && e.result
                .get("columns")
                .and_then(|v| v.as_array())
                .is_some_and(|cols| {
                    cols.iter()
                        .any(|x| x.get("name").and_then(|n| n.as_str()) == Some(c.name.as_str()))
                })
    }) {
        ids.extend(
            view.ledger
                .findings()
                .filter(|f| {
                    f.supports.contains(&e.evidence_id) || f.contradicts.contains(&e.evidence_id)
                })
                .map(|f| f.id.clone()),
        );
    }
    ids.sort();
    ids.dedup();
    let mut found: Vec<&Finding> = ids.iter().filter_map(|i| view.ledger.finding(i)).collect();
    // A per-type count (`py.type:<T>.count`) that no rule above ties belongs to the holder that
    // keeps objects of that type, when a retention record names a finding for it.
    if found.is_empty() && py_type_of(&c.name).is_some() {
        found = held_column_findings(view, c);
        found.sort_by(|a, b| a.id.cmp(&b.id));
    }
    found
}

/// The leak-side findings that a `retention-path` record names for a holder that holds `site`
/// (the Python holder chains, `holders[].sites`): a finding whose owner is the holder's, or that
/// is at a site the holder holds (`finding_is_at_site`). A record that names no finding for the
/// holder ties nothing, and a non-leak sibling never ties. This is how one finding at the
/// holder accounts for every line whose objects it keeps.
fn held_by_findings<'a>(view: &'a RunView, site: &str) -> Vec<&'a Finding> {
    let mut out: Vec<&Finding> = Vec::new();
    for rec in view.ledger.evidence() {
        for entry in crate::holders::entries_holding(rec, site) {
            findings_of_entry(view, entry, &mut out);
        }
    }
    // The record keeps only the first lines of a holder (its size is bounded); the raw file has
    // them all: a finding at a holder of the project covers every line the holder keeps.
    let site = site.trim();
    for h in &view.measured_holders().project {
        if h.lines.iter().any(|l| l == site) {
            for f in view.ledger.findings() {
                if crate::measured_holders::finding_covers(f, &h.owner)
                    && !out.iter().any(|o| o.id == f.id)
                {
                    out.push(f);
                }
            }
        }
    }
    out
}

/// The leak-side findings that a `retention-path` record names for a holder that lists the object
/// type `ty` among those it keeps (`holders[].types`), by the rule of [`held_by_findings`]: the
/// `py.type:<T>.count` column of such a type is the holder's, not a finding of its own.
fn held_type_findings<'a>(view: &'a RunView, ty: &str) -> Vec<&'a Finding> {
    let mut out: Vec<&Finding> = Vec::new();
    for rec in view.ledger.evidence() {
        for entry in crate::holders::entries_with_type(rec, ty) {
            findings_of_entry(view, entry, &mut out);
        }
    }
    out
}

/// The type of a `py.type:<T>.count` column (`.pre_gc` left off).
fn py_type_of(column: &str) -> Option<&str> {
    let base = column.strip_suffix(".pre_gc").unwrap_or(column);
    base.strip_prefix("py.type:")?.strip_suffix(".count")
}

/// The findings a retention record holds a column for: the line of a `py.blocks@` column, the
/// type of a `py.type:` column.
fn held_column_findings<'a>(view: &'a RunView, c: &ColumnTrend) -> Vec<&'a Finding> {
    if crate::grown::is_alloc_site_column(&c.name) {
        return crate::grown::column_site(c)
            .map(|site| held_by_findings(view, site))
            .unwrap_or_default();
    }
    py_type_of(&c.name)
        .map(|ty| held_type_findings(view, ty))
        .unwrap_or_default()
}

/// Adds to `out` the leak-side findings of one holder entry: its owner is the holder's, or it is at
/// a line the holder keeps.
fn findings_of_entry<'a>(view: &'a RunView, entry: &serde_json::Value, out: &mut Vec<&'a Finding>) {
    use crate::finding::Polarity;
    let held = crate::holders::entry_sites(entry);
    for f in view.ledger.findings() {
        if f.polarity() != Polarity::Leak || out.iter().any(|o| o.id == f.id) {
            continue;
        }
        let by_owner = f
            .owner
            .as_deref()
            .is_some_and(|o| crate::holders::entry_is_owner(entry, o));
        if by_owner
            || held
                .iter()
                .any(|s| crate::grown::finding_is_at_site(&view.ledger, f, s))
        {
            out.push(f);
        }
    }
}

/// The number in a trend id (`T3` is 3).
fn trend_number(id: &str) -> Option<u64> {
    id.strip_prefix('T')?.parse().ok()
}

/// True when a later trend of the same series analysed the column again and that newer
/// measurement is itself non-flat: the gate holds the column to the newer trend. A later
/// trend in which the column is flat (a shorter window, other options) does not retire the
/// older growth.
fn superseded(view: &RunView, t: &TrendReport, c: &ColumnTrend) -> bool {
    let Some(mine) = trend_number(&t.id) else {
        return false;
    };
    view.trends.iter().any(|u| {
        u.series == t.series
            && trend_number(&u.id).is_some_and(|n| n > mine)
            && u.columns.iter().any(|d| d.name == c.name && non_flat(d))
    })
}

/// Where the item of a growing column goes among the trends of one harness.
#[derive(Debug, PartialEq)]
enum SiteItem {
    /// One item for this trend (a column with no site, a type count, a series with no harness).
    Own,
    /// A newer trend of the harness carries the item: this trend has none.
    Newer,
    /// This is the newest trend of the harness in which the column is non-flat; the older ones
    /// (in order, possibly none) are named in its item.
    Newest(Vec<String>),
}

/// A growing column with a site (`node.listeners@src/x.ts:12`, an allocation-site count) is
/// one obligation per harness: a finding at its site ties it in every trend. Its item belongs
/// to the newest trend of the series of the harness in which a column of that name is
/// non-flat, and the older trends are named in it.
fn site_item(view: &RunView, t: &TrendReport, c: &ColumnTrend) -> SiteItem {
    let Some(harness) = view.series_harness.get(&t.series) else {
        return SiteItem::Own;
    };
    let (Some(_), false, Some(mine)) = (
        crate::grown::column_site(c),
        is_type_count(&c.name),
        trend_number(&t.id),
    ) else {
        return SiteItem::Own;
    };
    let mut others: Vec<(u64, &str)> = Vec::new();
    for u in &view.trends {
        if u.id == t.id
            || view.gap_series.contains(&u.series)
            || view.series_harness.get(&u.series) != Some(harness)
            || !u.columns.iter().any(|d| d.name == c.name && non_flat(d))
        {
            continue;
        }
        let Some(n) = trend_number(&u.id) else {
            continue;
        };
        if n > mine {
            return SiteItem::Newer;
        }
        others.push((n, u.id.as_str()));
    }
    others.sort();
    SiteItem::Newest(others.into_iter().map(|(_, id)| id.to_owned()).collect())
}

/// The residual rows that account for column `c` of `series`: the rows of the column's own
/// region (all of the series' rows for a column of no region), or all of the series' rows
/// when none is of that region. A row that does not record its series covers nothing.
fn column_rows<'a>(
    cov: &'a crate::coverage::CoverageManifest,
    series: &str,
    c: &ColumnTrend,
) -> Vec<&'a crate::coverage::ResidualRow> {
    use crate::{finding::Region, series::SeriesRegion};
    let all: Vec<_> = cov
        .residual
        .iter()
        .filter(|r| r.series.as_deref() == Some(series))
        .collect();
    let region = match crate::series::column_meta(&c.name).region {
        SeriesRegion::Heap => Some(Region::Heap),
        SeriesRegion::OffHeap => Some(Region::OffHeap),
        SeriesRegion::NonHeap => Some(Region::NonHeap),
        SeriesRegion::Process => None,
    };
    let own: Vec<_> = all
        .iter()
        .copied()
        .filter(|r| region.is_none_or(|g| r.region == g))
        .collect();
    if own.is_empty() { all } else { own }
}

/// True when the residual accounting covers a whole-process column: `dla gap --residual`
/// wrote rows for the series the column's trend analysed (`series`; a row that does not
/// record its series covers nothing), and the rows of the column's region (all of that
/// series' rows for a column of no region) are under their threshold or have a resolved
/// open item.
fn residual_covers(view: &RunView, series: &str, c: &ColumnTrend) -> bool {
    let Some(cov) = &view.coverage else {
        return false;
    };
    let rows = column_rows(cov, series, c);
    if rows.is_empty() {
        return false;
    }
    rows.iter()
        .all(|r| r.residual <= r.threshold || residual_row_covered(view, r))
}

/// More series than this without a residual row make the gate name `dla gap --residual --all`.
const ALL_ROWS_FROM: usize = 3;

/// The series whose trend has a non-flat whole-process column or per-type count (which the
/// residual rows account for) and that have no residual row of their own.
fn series_without_row(view: &RunView) -> BTreeSet<&str> {
    let has_row = |series: &str| {
        view.coverage.as_ref().is_some_and(|c| {
            c.residual
                .iter()
                .any(|r| r.series.as_deref() == Some(series))
        })
    };
    view.trends
        .iter()
        .filter(|t| !view.gap_series.contains(&t.series))
        .filter(|t| {
            t.columns
                .iter()
                .any(|c| non_flat(c) && (is_whole_process(&c.name) || is_type_count(&c.name)))
        })
        .map(|t| t.series.as_str())
        .filter(|s| !has_row(s))
        .collect()
}

/// The fix for a whole-process column (or per-type count) that the residual accounting of
/// `series` does not yet cover. Before the series has a gap row, `dla gap` writes it. Once
/// it has one, running `dla gap` again only reopens or keeps items, so the fix lists the
/// open items to resolve instead (a resolved item makes the row cover the column).
fn residual_fix(view: &RunView, series: &str, c: &ColumnTrend) -> String {
    let gap = format!(
        "dla gap {series} --residual   (rows under the threshold, or over it with a resolved open item, account for the column)"
    );
    // Many series without a row: one command writes them all.
    let missing = series_without_row(view);
    let all = (missing.len() > ALL_ROWS_FROM).then(|| {
        format!(
            "dla gap --residual --all   (writes the residual row of each of the {} series that have none, as dla gap <S> --residual does for one; rows under the threshold, or over it with a resolved open item, account for a column)",
            missing.len()
        )
    });
    let Some(cov) = &view.coverage else {
        return all.unwrap_or(gap);
    };
    let rows = column_rows(cov, series, c);
    if rows.is_empty() {
        return all.unwrap_or(gap);
    }
    let open: Vec<(String, Region)> = rows
        .iter()
        .filter(|r| r.residual > r.threshold)
        .filter_map(|r| r.open_item.as_ref().map(|id| (id, r)))
        .filter(|(_, r)| !residual_row_covered(view, r))
        .map(|(id, r)| (id.to_string(), r.region))
        .collect();
    if open.is_empty() {
        // A row over its threshold without an item: only `dla gap` raises it.
        return gap;
    }
    open.iter()
        .map(|(id, region)| residual_item_fix(view, id, *region, Some(series)))
        .collect::<Vec<_>>()
        .join("   ;   ")
}

/// The harness that produced `series` (`source.harness` of its file), the one a non-heap
/// route names: the alloc-test must run on the harness that made the growing series, not
/// on the first harness directory of the run. `None` for a series with no harness (a live
/// `dla sample`) or no series.
fn series_harness(view: &RunView, series: Option<&str>) -> Option<HarnessId> {
    let run_dir = view.run_dir.as_deref()?;
    crate::series::SeriesFile::load(run_dir, series?)
        .ok()?
        .source
        .run_harness()
        .map(str::to_owned)
}

/// The residual evidence `dla gap --residual` wrote for `series` (the newest one).
fn residual_evidence_of(view: &RunView, series: Option<&str>) -> Option<String> {
    let series = series?;
    view.ledger
        .evidence_in_order()
        .filter(|e| {
            e.kind == EvidenceKind::Residual
                && e.result.get("series").and_then(|v| v.as_str()) == Some(series)
        })
        .last()
        .map(|e| e.evidence_id.to_string())
}

/// The fix of an over-threshold residual row whose open item `id` is not resolved. A
/// non-heap residual whose series came from a harness goes through the alloc-test route
/// (a plateau in the extra window decides warm-up); any other region is resolved by a
/// finding or closed with the reason the evidence supports.
fn residual_item_fix(view: &RunView, id: &str, region: Region, series: Option<&str>) -> String {
    if region == Region::NonHeap
        && let Some(h) = series_harness(view, series)
    {
        let ev = residual_evidence_of(view, series).unwrap_or_else(|| "E<residual>".to_owned());
        return nonheap_alloc_route(id, &ev, &h);
    }
    let reason = id
        .parse::<crate::ids::OpenItemId>()
        .map(|i| view.ledger.open_item_supported_reason(&i))
        .unwrap_or(UnresolvedReason::NotExercised);
    let close = format!(
        "dla ledger resolve {id} --by <F>   or   dla ledger resolve {id} --as unresolved --reason {reason} --remedy \"<text>\""
    );
    // A growth a live heap column measured and nothing decided: the measurement comes first,
    // and what the capture of the harness already said is said once.
    match undecided_heap_of(view, id) {
        Some(u) => format!(
            "{}; decide it first: {}; then {close}",
            u.text(),
            u.commands().join("   ;   ")
        ),
        None => close,
    }
}

/// The route that decides a non-heap residual with evidence: a finding for the residual,
/// an N-WARM sibling, the alloc-test on the harness, then refute and confirm, and the
/// open item resolved by the confirmed sibling.
pub fn nonheap_alloc_route(item: &str, evidence: &str, harness: &str) -> String {
    format!(
        "{item} is non-heap growth; decide it with evidence: (1) dla ledger add --origin residual --region non-heap --evidence {evidence} -> F; (2) dla ledger add --origin hypothesis --sibling-of F --hypothesis \"N-WARM: <warm-up that levels off>\" --refute-if \"<the column keeps rising over the extra window>\" --evidence {evidence}; (3) dla ledger test F --evidence <workload id>; (4) dla alloc-test {harness} --finding F; (5) dla ledger refute F / confirm F.n1 as it prints; (6) dla ledger resolve {item} --by F.n1; if the alloc-test favours leak instead, confirm F as it prints and resolve the item with dla ledger resolve {item} --by F. If the alloc-test is inconclusive and its next names a larger --step (a small JVM's own checkpoint work), run that harness first; if it stays inconclusive: dla ledger resolve {item} --as unresolved --reason inconclusive --remedy \"<text>\""
    )
}

/// True for the total of a summarize-made series (`metric:<category>/total`): the sum of the
/// group columns the same snapshots produced.
pub fn is_group_total(name: &str) -> bool {
    let base = name.strip_suffix(".pre_gc").unwrap_or(name);
    base.starts_with("metric:") && base.ends_with("/total")
}

/// What the total of a summary waits for, as something to run: the capture's own
/// `ledger add` for the evidence of an untied group, or a re-check after the findings the
/// other open groups are tied to have their disposition (their own items name the command).
fn total_fix(view: &RunView, t: &TrendReport, open: &[&str]) -> String {
    let mut adds: Vec<String> = Vec::new();
    let mut findings: Vec<String> = Vec::new();
    for name in open {
        let Some(g) = t.columns.iter().find(|c| c.name == *name) else {
            continue;
        };
        let tied = tied_findings(view, t, g);
        if tied.is_empty() {
            if let Some(e) = evidence_for_column(view, t, g) {
                let untied = untied_of_evidence(view, t, Some(e.as_str()));
                let names: Vec<String> = untied
                    .iter()
                    .take(3)
                    .map(|c| readable_column(&c.name))
                    .collect();
                let cmd = capture_fix(view, t, Some(e.as_str()), untied.len(), &names);
                if !adds.contains(&cmd) {
                    adds.push(cmd);
                }
            }
        } else {
            for f in tied.iter().filter(|f| !f.state.is_dispositioned()) {
                if !findings.contains(&f.id.to_string()) {
                    findings.push(f.id.to_string());
                }
            }
        }
    }
    let mut parts: Vec<String> = adds;
    if !findings.is_empty() {
        // Never a closing command here: the finding's own item names its route.
        parts.push(format!(
            "dla gate check --final   # after {} has a disposition (its own item in this list names the command): it holds a group column of {}",
            findings.join(", "),
            t.id
        ));
    }
    if parts.is_empty() {
        format!("dla trend {}", t.series)
    } else {
        parts.join("   then   ")
    }
}

/// The group columns of a trend that are not flat, and those of them that are not yet
/// tied to a finding (a dispositioned one for the final gate).
fn group_columns_state<'a>(
    view: &RunView,
    t: &'a TrendReport,
    is_final: bool,
) -> (usize, Vec<&'a str>) {
    let mut non_flat_groups = 0;
    let mut open = Vec::new();
    for g in t
        .columns
        .iter()
        .filter(|g| g.name.starts_with("group:") && non_flat(g))
    {
        non_flat_groups += 1;
        let tied = tied_findings(view, t, g);
        let ok = if is_final {
            tied.iter().any(|f| f.state.is_dispositioned())
        } else {
            !tied.is_empty()
        };
        // An untied group of a capture summary is accounted for by its capture (the capture's
        // own item lists what is missing, never the group).
        let by_capture = tied.is_empty()
            && view.summary_series.contains(&t.series)
            && capture_accounted(view, t, evidence_for_column(view, t, g).as_deref());
        if !(ok || by_capture || superseded(view, t, g) || covered_by_open_item(view, t, g)) {
            open.push(g.name.as_str());
        }
    }
    (non_flat_groups, open)
}

/// True when a resolved open item mentions the column and its trend or series.
fn covered_by_open_item(view: &RunView, t: &TrendReport, c: &ColumnTrend) -> bool {
    view.ledger.open_items().any(|o| {
        o.resolution.is_some()
            && o.item.text.contains(&c.name)
            && (o.item.text.contains(&t.id) || o.item.text.contains(&t.series))
    })
}

/// The columns with the allocation-site columns put in order of their Sen slope, the larger
/// first, in the places the site columns already hold: the items for the lines that grow most
/// come first, and the other columns keep their order and their place.
fn site_columns_largest_first(mut cols: Vec<&ColumnTrend>) -> Vec<&ColumnTrend> {
    let slots: Vec<usize> = (0..cols.len())
        .filter(|&i| crate::grown::is_alloc_site_column(&cols[i].name))
        .collect();
    let mut sites: Vec<&ColumnTrend> = slots.iter().map(|&i| cols[i]).collect();
    sites.sort_by(|a, b| a.larger_slope_first(b));
    for (slot, c) in slots.into_iter().zip(sites) {
        cols[slot] = c;
    }
    cols
}

/// Kind of the item for a holder of the project that no finding covers.
pub const HOLDER_KIND: &str = "measured_holder";
/// Kind of the item for a series of growing lines whose harness has no retention record.
pub const CAPTURE_KIND: &str = "measured_capture";

/// Kind of the item for a heap residual above its threshold whose harness has no summarized
/// capture.
pub const RESIDUAL_CAPTURE_KIND: &str = "residual_capture";

/// Kind of a capture item the tool failed at twice with the current driver, or whose tools could
/// not be installed (see [`crate::tool_failed`]): it stays in the final gate and is not asked for
/// again.
pub const TOOL_FAILED_KIND: &str = "tool_failed";

/// True for a runtime whose harness takes `--capture` (the agents of the JVM, Node, Go and
/// Python write captures, and a Rust harness writes allocation stacks with the allocator shim;
/// the others have none).
pub fn supports_capture(rt: crate::runtime::Runtime) -> bool {
    use crate::runtime::Runtime;
    matches!(
        rt,
        Runtime::Jvm
            | Runtime::Node
            | Runtime::Go
            | Runtime::Python
            | Runtime::Rust
            | Runtime::Dotnet
    )
}

/// The start of every limitation line of a capture run that asked for allocation stacks and
/// could not write them (no allocator shim in the harness, no allocation-stack process that
/// completed, fewer than three that left stacks): `dla harness run --capture alloc` of a Rust
/// harness records them in `harness/<H>/captures.json`, and the run that wrote one has nothing
/// to summarize, so the harness is not held to a summarized capture after it.
pub const ALLOC_CAPTURE_FAILED: &str = "--capture alloc";

/// True when the latest capturing run of harness `h` recorded that it could not write
/// allocation stacks: a limitation of its `captures.json` that starts with
/// [`ALLOC_CAPTURE_FAILED`]. The crate's own `#[global_allocator]` is no such line: the shim
/// still sees the system allocator. Read for Rust harnesses only: an agent's
/// `--capture alloc: no file was written` can sit beside a heap dump that is still to be
/// summarized.
pub fn capture_wrote_no_stacks(run_dir: &std::path::Path, h: &str) -> bool {
    let path = crate::harness::HarnessManifest::dir_in(run_dir, h).join("captures.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("limitations").and_then(|l| l.as_array()).cloned())
        .is_some_and(|l| {
            l.iter()
                .filter_map(|x| x.as_str())
                .any(|x| x.starts_with(ALLOC_CAPTURE_FAILED))
        })
}

/// The heap residual rows above their threshold, with an open item nobody resolved, of the
/// series of one harness that has no summarized capture and whose runtime supports `--capture`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UncapturedResidual {
    /// The harness (`H1`).
    pub harness: String,
    /// The mode its series was measured in, as `dla harness run --mode` spells it.
    pub mode: String,
    /// The runtime of the harness: what `--capture` takes depends on it.
    pub runtime: crate::runtime::Runtime,
    /// The series (`S1`) of those rows.
    pub series: Vec<String>,
    /// Their open items (`O1`).
    pub items: Vec<String>,
    /// What the summary of a capture of the harness said when it was blind (could not see
    /// growth the process measured): such a summary is no capture.
    pub blind: Option<String>,
    /// What the time limit cut in the retention walk of the harness's record (see
    /// `Scan::walk_cut`): such a record is no capture of this growth.
    pub cut: Option<String>,
    /// Set when the capture failed twice with the current driver, or its tools could not be
    /// installed: the item is parked and the capture is not asked for again.
    pub parked: Option<crate::tool_failed::Failed>,
    /// The backends the capture needs that are not installed (never tried, or a failed install
    /// that left another one to try): `dla install` of each comes before the capture.
    pub install_first: Vec<String>,
}

impl UncapturedResidual {
    /// The `--capture` value that names who keeps the growth: a Rust harness writes allocation
    /// stacks only (`alloc,heap` makes it print a limitation); the others take stacks and heap.
    pub fn capture_kinds(&self) -> &'static str {
        if self.runtime == crate::runtime::Runtime::Rust {
            "alloc"
        } else {
            "alloc,heap"
        }
    }

    /// The sentence for a harness whose capture was summarized and is blind; empty otherwise.
    pub fn blind_text(&self) -> String {
        self.blind.as_ref().map_or_else(String::new, |t| {
            format!(
                "the capture of {} was summarized and is blind ({t}), so it is not a capture of this growth",
                self.harness
            )
        })
    }

    /// What makes the summarized record of the harness no capture of this growth, ready to
    /// append after a `;` (blind, or a cut walk); empty when there is none.
    pub fn note(&self) -> String {
        let said = [self.blind_text(), self.cut_text()]
            .into_iter()
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("; ");
        if said.is_empty() {
            said
        } else {
            format!("; {said}")
        }
    }

    /// The sentence for a harness whose retention record is a cut walk; empty otherwise.
    pub fn cut_text(&self) -> String {
        self.cut.as_ref().map_or_else(String::new, |c| {
            format!(
                "the retention record of {} is a cut walk ({c}), so it is not a capture of this growth; give the run more time (timeout_secs) or use a smaller driver",
                self.harness
            )
        })
    }

    /// The command that takes the capture; the `dla summarize` commands come from its output.
    pub fn fix(&self) -> String {
        let install: String = self
            .install_first
            .iter()
            .map(|b| format!("dla install {b}, then "))
            .collect();
        format!("{install}{}", self.capture_fix())
    }

    /// The capture command alone, without the installs that come before it.
    fn capture_fix(&self) -> String {
        if self.blind.is_some() {
            return format!(
                "dla harness run {} --mode {} --capture {} with a driver that takes the allocator shim's snapshot after its last unit (dla harness gen again for a harness made before it), then the `dla summarize` commands it prints; or, for a declared target of the harness, dla alloc-test {} --finding <F>",
                self.harness,
                self.mode,
                self.capture_kinds(),
                self.harness
            );
        }
        format!(
            "dla harness run {} --mode {} --capture {}, then the `dla summarize` commands it prints",
            self.harness,
            self.mode,
            self.capture_kinds()
        )
    }
}

/// Least unattributed heap growth, in bytes over the measured span of its series, for which a
/// heap residual row demands a capture. A capture cannot attribute less than that: a profile is
/// sampled and a dump is rounded by the allocator, so a row that grew by a few bytes (a row
/// barely over a tiny threshold) is noise, and such a row stays an open item that can be
/// resolved as unresolved without a capture.
pub const MIN_CAPTURE_GROWTH_BYTES: f64 = 64.0 * 1024.0;

/// The bytes a residual row left unattributed over the measured span of its series: the
/// residual (bytes per unit of the series axis) times the units between the first and the last
/// point of the series file.
pub fn residual_growth_bytes(residual: f64, series: &crate::series::SeriesFile) -> f64 {
    let (Some(first), Some(last)) = (series.points.first(), series.points.last()) else {
        return 0.0;
    };
    residual * (last.x - first.x).max(0.0)
}

/// True when a series has fewer points after its warm-up than the trend gate needs: nothing of
/// it can pass, so its residual is no reason for a capture; the longer run comes first.
fn too_short_for_the_gate(series: &crate::series::SeriesFile) -> bool {
    let need = dla_stats::GateThresholds::default().min_points as usize;
    series.points.len().saturating_sub(series.warmup as usize) < need
        || crate::series::stopped_early(series)
}

/// True when a capture of `harness` was summarized after the first series of the driver that
/// wrote `series` was written: the capture of that driver, not one taken before it. A summary of
/// the first captures of a harness says nothing of a later series of a driver that was changed
/// since (its hooks differ), while a later run of the same driver (the same `driver_digest` in
/// the run records of the harness) is the one that capture explained. A series with no run
/// record (an alloc-test writes none) is of the driver of the newest run record. A series file
/// whose time cannot be read counts any summary of the harness.
fn capture_of_series(
    scan: &crate::measured_holders::Scan,
    run_dir: &std::path::Path,
    harness: &str,
    series: &str,
    of_harness: &std::collections::BTreeMap<String, String>,
) -> bool {
    let Some(at) = scan.summarized_at.get(harness) else {
        return scan.summarized.contains(harness);
    };
    let written = |s: &str| {
        std::fs::metadata(crate::series::SeriesFile::path_in(run_dir, s))
            .and_then(|m| m.modified())
            .ok()
            .map(chrono::DateTime::<chrono::Utc>::from)
            .and_then(|t| chrono::DateTime::from_timestamp_millis(t.timestamp_millis()))
    };
    let all: Vec<&str> = of_harness
        .iter()
        .filter(|(_, h)| h.as_str() == harness)
        .map(|(s, _)| s.as_str())
        .collect();
    let known = |s: &str| crate::harness::run_record_of(run_dir, harness, s)?.driver_digest;
    // The driver of the newest series that has a run record.
    let newest = all
        .iter()
        .filter_map(|s| Some((written(s)?, known(s)?)))
        .max()
        .map(|(_, d)| d);
    let driver = |s: &str| known(s).or_else(|| newest.clone());
    let mine = driver(series);
    let first = all
        .iter()
        .filter(|s| **s == series || driver(s) == mine)
        .filter_map(|s| written(s))
        .min();
    first.is_none_or(|w| *at >= w)
}

/// The over-threshold heap residual rows whose harness has no summarized capture, one entry per
/// harness. A row counts only when its unattributed growth over the span of its series is at
/// least [`MIN_CAPTURE_GROWTH_BYTES`]. A harness has a summarized capture when the run holds a
/// retention or allocation-stack record computed from its capture files: its source lies under
/// `harness/<H>/`, or the capture files its raw file lists do
/// ([`crate::measured_holders::Scan::summarized`]).
pub fn uncaptured_residuals(view: &RunView) -> Vec<UncapturedResidual> {
    let (Some(cov), Some(run_dir)) = (&view.coverage, view.run_dir.as_deref()) else {
        return Vec::new();
    };
    let scan = view.measured_holders();
    let mut out: Vec<UncapturedResidual> = Vec::new();
    for r in cov
        .residual
        .iter()
        .filter(|r| r.region == Region::Heap && r.residual > r.threshold)
    {
        let (Some(id), Some(series)) = (&r.open_item, &r.series) else {
            continue;
        };
        if residual_row_covered(view, r) {
            continue;
        }
        // An item that lists several rows asks for the capture of its largest one above its
        // threshold (in the same unit): a capture of a small row's series says nothing of a row
        // two orders larger, and a row under its threshold asks for nothing.
        if cov.residual.iter().any(|o| {
            o.open_item.as_ref() == Some(id)
                && o.unit == r.unit
                && o.residual > o.threshold
                && o.residual > r.residual
        }) {
            continue;
        }
        let Some(harness) = view.series_harness.get(series) else {
            continue;
        };
        let Ok(file) = crate::series::SeriesFile::load(run_dir, series) else {
            continue;
        };
        let Some(runtime) = file.source.runtime.filter(|rt| supports_capture(*rt)) else {
            continue;
        };
        // A record whose walk the time limit cut is no capture of this growth.
        if (capture_of_series(scan, run_dir, harness, series, &view.series_harness)
            && !scan.walk_cut.contains_key(harness))
            || (runtime == crate::runtime::Runtime::Rust
                && capture_wrote_no_stacks(run_dir, harness))
            || residual_growth_bytes(r.residual, &file) < MIN_CAPTURE_GROWTH_BYTES
            || too_short_for_the_gate(&file)
        {
            continue;
        }
        let mode = file
            .source
            .mode
            .map_or_else(|| "fresh".to_owned(), |m| m.as_str().to_owned());
        match out.iter_mut().find(|u| u.harness == *harness) {
            Some(u) => {
                if !u.series.contains(series) {
                    u.series.push(series.clone());
                }
                if !u.items.contains(&id.to_string()) {
                    u.items.push(id.to_string());
                }
            }
            None => out.push(UncapturedResidual {
                harness: harness.clone(),
                mode,
                runtime,
                series: vec![series.clone()],
                items: vec![id.to_string()],
                blind: scan
                    .blind
                    .get(harness)
                    .filter(|_| !scan.summarized.contains(harness))
                    .cloned(),
                cut: scan.walk_cut.get(harness).cloned(),
                parked: None,
                install_first: Vec::new(),
            }),
        }
    }
    for u in &mut out {
        let kinds: Vec<&str> = u.capture_kinds().split(',').collect();
        u.parked = crate::tool_failed::capture_failure(run_dir, &u.harness, &u.mode, &kinds);
        // Tools that could not be installed make the capture impossible, whatever runs were made:
        // that cause is the one the item names.
        let installs = crate::tool_failed::install_check(cov, u.runtime, &kinds);
        if installs.parked.is_some() {
            u.parked = installs.parked;
        } else if !installs.to_install.is_empty() {
            // Capture runs made before the tools were installed say nothing of the capture: the
            // item asks for the install first, which the two-run text ("none to run") never does.
            u.parked = None;
        }
        u.install_first = installs.to_install;
    }
    out
}

/// A heap growth that nothing decided while the budget allows more: the open item of a heap
/// residual row above its threshold whose series passed a live heap column in its trend, whose
/// harness has no summarized capture that shows a growing stack (a blind one is none) and no
/// alloc-test that measured. Text cannot close it: it is closed by a measurement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndecidedHeap {
    /// The open item (`O1`).
    pub item: String,
    /// The series (`S5`) of its rows above their threshold, largest row first.
    pub series: Vec<String>,
    /// The harness that measured the largest row's series.
    pub harness: String,
    /// The live heap column that passed in the trend of that series (`native.live_bytes`).
    pub column: String,
    /// The declared targets of the harness a trend read `grew_untied`: each is decided by an
    /// alloc-test on the harness.
    pub leads: Vec<FindingId>,
    /// The mode its series was measured in, as `dla harness run --mode` spells it.
    pub mode: String,
    /// What a summarized capture of the harness said, when one exists: blind, with its numbers,
    /// or flat.
    pub capture: Option<CaptureSaid>,
}

/// What the summarized capture of a harness said of a heap growth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureSaid {
    /// It could not see the state the process measured (see `dla summarize`): the sentence.
    Blind(String),
    /// It could see the state and no stack grew across its captures.
    Flat,
}

impl UndecidedHeap {
    /// The commands that can decide it. One alloc-test per lead. With no lead: the capture that
    /// takes the snapshot first when none was summarized yet, then an alloc-test of the harness.
    /// After a summarized capture (flat or blind) taking it again cannot change what it said, so
    /// only the alloc-test is named: it is what releases the refusal.
    pub fn commands(&self) -> Vec<String> {
        if !self.leads.is_empty() {
            return self
                .leads
                .iter()
                .map(|f| format!("dla alloc-test {} --finding {f}", self.harness))
                .collect();
        }
        let alloc_test = format!("dla alloc-test {}", self.harness);
        if self.capture.is_some() {
            return vec![alloc_test];
        }
        vec![
            format!(
                "dla harness run {} --mode {} --capture alloc   (a driver that takes the allocator shim's snapshot after its last unit: dla harness gen again for a harness made before it)",
                self.harness, self.mode
            ),
            alloc_test,
        ]
    }

    /// What was measured and what is left, in one sentence.
    pub fn text(&self) -> String {
        let said = match &self.capture {
            Some(CaptureSaid::Blind(t)) => format!(
                "; the capture of {} was summarized and is blind ({t})",
                self.harness
            ),
            Some(CaptureSaid::Flat) => format!(
                "; the capture of {} was summarized and no stack grew across it",
                self.harness
            ),
            None => String::new(),
        };
        format!(
            "{} of {} passed its growth gate in {} ({}){said}, and neither a capture that shows the growing stack nor an alloc-test decided it",
            self.column,
            self.series.join(", "),
            self.harness,
            self.item
        )
    }
}

/// The open item `id` as an undecided heap growth ([`UndecidedHeap`]), while the budget is over
/// its floor; `None` otherwise (the rule drops at the floor: the run can always finish).
pub fn undecided_heap_of(view: &RunView, id: &str) -> Option<UndecidedHeap> {
    budget_over_floor(&view.state, view.worker.as_deref())?;
    let cov = view.coverage.as_ref()?;
    let mut rows: Vec<&crate::coverage::ResidualRow> = cov
        .residual
        .iter()
        .filter(|r| r.region == Region::Heap && r.residual > r.threshold)
        .filter(|r| r.open_item.as_ref().is_some_and(|o| o.to_string() == id))
        .collect();
    rows.sort_by(|a, b| b.residual.total_cmp(&a.residual));
    // The rows whose series passed a live heap column in their trend.
    let mut passed: Vec<(&str, &str)> = Vec::new();
    for r in &rows {
        let Some(series) = r.series.as_deref() else {
            continue;
        };
        let Some(t) = view.trends.iter().rev().find(|t| t.series == series) else {
            continue;
        };
        if let Some(c) = t
            .columns
            .iter()
            .find(|c| c.gate == GateVerdict::Pass && crate::trend::is_live_heap_column(&c.name))
        {
            passed.push((series, c.name.as_str()));
        }
    }
    let &(series, column) = passed.first()?;
    let harness = view.series_harness.get(series)?.clone();
    let scan = view.measured_holders();
    if scan.grew.contains(&harness)
        && !scan.walk_cut.contains_key(&harness)
        && capture_newer_than_series(view, scan, &harness, series)
    {
        return None;
    }
    if crate::grown::alloc_measured_on(view, &harness) {
        return None;
    }
    let trend = view.trends.iter().rev().find(|t| t.series == series)?;
    let leads: Vec<FindingId> = trend
        .targets
        .iter()
        .filter(|v| v.declared && v.verdict == crate::trend::Verdict::GrewUntied)
        .map(|v| v.finding.clone())
        .collect();
    let mode = crate::series::SeriesFile::load(view.run_dir.as_deref()?, series)
        .ok()
        .and_then(|f| f.source.mode)
        .map_or_else(|| "fresh".to_owned(), |m| m.as_str().to_owned());
    let capture = scan
        .blind
        .get(&harness)
        .filter(|_| !scan.summarized.contains(&harness))
        .map(|t| CaptureSaid::Blind(t.clone()))
        .or_else(|| scan.captured(&harness).then_some(CaptureSaid::Flat));
    Some(UndecidedHeap {
        item: id.to_owned(),
        series: passed.iter().map(|(s, _)| (*s).to_owned()).collect(),
        harness,
        column: column.to_owned(),
        leads,
        mode,
        capture,
    })
}

/// Whether the summary that shows growth was written after the series (see
/// [`capture_of_series`]); a summary of an earlier driver decides nothing about a later one.
fn capture_newer_than_series(
    view: &RunView,
    scan: &crate::measured_holders::Scan,
    harness: &str,
    series: &str,
) -> bool {
    match view.run_dir.as_deref() {
        Some(dir) => capture_of_series(scan, dir, harness, series, &view.series_harness),
        None => true,
    }
}

/// The text of an open item as the gate shows it. The advice "attribute it first: <capture
/// command>; then ..." of a heap residual item is dropped once the capture was taken and
/// summarized, and says what the summary showed (blind, with its numbers, flat, or a growing
/// stack) instead of sending the reader to take it again.
pub fn open_item_text(view: &RunView, id: &str, text: &str) -> String {
    const MARK: &str = "attribute it first: ";
    let Some(start) = text.find(MARK) else {
        return text.to_owned();
    };
    let Some(row) = view.coverage.as_ref().and_then(|c| {
        c.residual
            .iter()
            .filter(|r| r.region == Region::Heap)
            .filter(|r| r.open_item.as_ref().is_some_and(|o| o.to_string() == id))
            .max_by(|a, b| a.residual.total_cmp(&b.residual))
    }) else {
        return text.to_owned();
    };
    let Some(harness) = row.series.as_ref().and_then(|s| view.series_harness.get(s)) else {
        return text.to_owned();
    };
    let scan = view.measured_holders();
    let said = if scan.walk_cut.contains_key(harness) {
        // A cut walk is no capture: the text keeps its advice to take it again.
        return text.to_owned();
    } else if scan.grew.contains(harness) {
        format!("the capture of {harness} was summarized and shows a growing stack")
    } else if scan.summarized.contains(harness) {
        format!("the capture of {harness} was summarized and no stack grew across it")
    } else if let Some(b) = scan.blind.get(harness) {
        format!("the capture of {harness} was summarized and is blind ({b})")
    } else {
        return text.to_owned();
    };
    let tail = text[start..]
        .find("; then ")
        .map_or(text.len(), |i| start + i + "; then ".len());
    format!("{}{said}; {}", &text[..start], &text[tail..])
}

/// The series (`S5`) of the rows of open item `id` that are above their threshold, one entry
/// each, in the order of the coverage file.
pub fn rows_above_threshold(view: &RunView, id: &str) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for r in view.coverage.iter().flat_map(|c| c.residual.iter()) {
        if r.residual > r.threshold
            && r.open_item.as_ref().is_some_and(|o| o.to_string() == id)
            && let Some(s) = &r.series
            && !v.contains(s)
        {
            v.push(s.clone());
        }
    }
    v
}

/// The series of `wanted` that the text of `remedy` does not name as a whole word (`S1` is not
/// named by `S12`).
pub fn series_not_named(remedy: &str, wanted: &[String]) -> Vec<String> {
    let bytes = remedy.as_bytes();
    let named = |s: &str| {
        remedy.match_indices(s).any(|(i, _)| {
            let before = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let after = bytes
                .get(i + s.len())
                .is_none_or(|b| !b.is_ascii_alphanumeric());
            before && after
        })
    };
    wanted.iter().filter(|s| !named(s)).cloned().collect()
}

/// The entry of [`uncaptured_residuals`] that has the open item `id`.
pub fn uncaptured_residual_of(view: &RunView, id: &str) -> Option<UncapturedResidual> {
    uncaptured_residuals(view)
        .into_iter()
        .find(|u| u.items.iter().any(|i| i == id))
}

/// Why a growing allocation-site line that is tied to no finding is not an item of its own.
enum Deferred {
    /// A holder of the project that no finding covers keeps it: the holder has the item.
    Holder,
    /// Only holders in test code keep it: it is no finding of the project.
    Tests,
    /// Its harness has no retention record: the capture of the series has the item.
    Capture(String),
}

/// Whether the untied allocation-site column `c` of trend `t` waits for the item of a holder or
/// of a capture, or belongs to the tests.
fn deferred(view: &RunView, t: &TrendReport, c: &ColumnTrend) -> Option<Deferred> {
    let site = crate::grown::column_site(c)?;
    let scan = view.measured_holders();
    if scan
        .uncovered(&view.ledger)
        .iter()
        .any(|h| h.lines.iter().any(|l| l == site))
    {
        return Some(Deferred::Holder);
    }
    if scan.tests_only.contains(site) {
        return Some(Deferred::Tests);
    }
    let harness = view.series_harness.get(&t.series)?;
    (!scan.harnesses.contains(harness) || scan.walk_cut.contains_key(harness))
        .then(|| Deferred::Capture(harness.clone()))
}

/// Why the capture of `harness` has no usable retention record, when a series of that harness
/// says so: its capture run was killed by the time limit, or the process ended its series early;
/// or the record exists and its walk was cut by the time limit.
fn capture_cause(view: &RunView, harness: &str) -> Option<String> {
    let scan = view.measured_holders();
    if let Some(cut) = scan.walk_cut.get(harness) {
        return Some(format!(
            "its record is a cut walk ({cut}); give the run more time (timeout_secs) or use a smaller driver"
        ));
    }
    let run_dir = view.run_dir.as_deref()?;
    let mut stopped = false;
    for (s, h) in &view.series_harness {
        if h != harness {
            continue;
        }
        let Ok(file) = crate::series::SeriesFile::load(run_dir, s) else {
            continue;
        };
        if file
            .limitations
            .iter()
            .any(|l| l.contains(" and was killed ("))
        {
            return Some(
                "a capture run was killed by the time limit before it wrote the record; give the run more time (timeout_secs) or use a smaller driver"
                    .to_owned(),
            );
        }
        stopped |= crate::series::stopped_early(&file);
    }
    stopped.then(|| {
        "a capture run stopped its series early and the record was not read; run the capture again with more time (timeout_secs)"
            .to_owned()
    })
}

/// The mode a series was measured in, as `dla harness run --mode` spells it.
fn series_mode(view: &RunView, series: &str) -> Option<String> {
    let run_dir = view.run_dir.as_deref()?;
    let s = crate::series::SeriesFile::load(run_dir, series).ok()?;
    Some(s.source.mode?.as_str().to_owned())
}

/// The items that lead a gate: a holder of the project that keeps growing lines and that no
/// finding covers (one `dla ledger add` at it accounts for every line it keeps), and, for a
/// series with growing `py.blocks` lines that no finding covers and whose harness has no
/// retention record, one capture. Only the holder items refuse `dla harness gen --next`.
pub fn measured_lead(view: &RunView) -> Vec<Missing> {
    lead_items(view).into_iter().map(|(_, m)| m).collect()
}

/// The capture items the tool failed at twice with the current driver, or whose tools could not
/// be installed, with their harness: they are in [`measured_lead`] as `tool_failed` items.
pub fn parked_items(view: &RunView) -> Vec<(String, Missing)> {
    lead_items(view)
        .into_iter()
        .filter(|(_, m)| m.kind == TOOL_FAILED_KIND)
        .filter_map(|(h, m)| Some((h?, m)))
        .collect()
}

/// True for a parked item whose capture tools could not be installed (its fix is the install,
/// where another parked item has none to run).
pub fn parked_for_install(m: &Missing) -> bool {
    m.kind == TOOL_FAILED_KIND && m.fix.starts_with("dla install ")
}

/// [`measured_lead`] with the harness of each capture item.
fn lead_items(view: &RunView) -> Vec<(Option<String>, Missing)> {
    let mut out: Vec<(Option<String>, Missing)> = measured_holder_items(view)
        .into_iter()
        .map(|m| (None, m))
        .collect();
    // One item per harness and mode: the series of a rerun and of the two key modes of one
    // harness share the capture.
    let mut captures: Vec<(String, String, Vec<String>, usize)> = Vec::new();
    for t in &view.trends {
        if view.gap_series.contains(&t.series) || view.summary_series.contains(&t.series) {
            continue;
        }
        let mut lines = 0usize;
        let mut harness = None;
        for c in t
            .columns
            .iter()
            .filter(|c| non_flat(c) && crate::grown::is_alloc_site_column(&c.name))
        {
            if !tied_findings(view, t, c).is_empty()
                || superseded(view, t, c)
                || covered_by_open_item(view, t, c)
            {
                continue;
            }
            if let Some(Deferred::Capture(h)) = deferred(view, t, c) {
                lines += 1;
                harness = Some(h);
            }
        }
        let Some(h) = harness else { continue };
        let mode = series_mode(view, &t.series).unwrap_or_else(|| "fresh".to_owned());
        match captures
            .iter_mut()
            .find(|(ch, cm, ..)| *ch == h && *cm == mode)
        {
            Some((_, _, series, n)) => {
                series.push(t.series.clone());
                *n = (*n).max(lines);
            }
            None => captures.push((h, mode, vec![t.series.clone()], lines)),
        }
    }
    for (h, mode, series, lines) in captures {
        // The item is about a missing retention record, which only the heap capture writes: a
        // written allocation file does not make it, so the heap kind alone decides.
        let failed = view
            .run_dir
            .as_deref()
            .and_then(|d| crate::tool_failed::capture_failure(d, &h, &mode, &["heap"]));
        let growth = format!(
            "{} growing py.blocks line{} of {} tied to no finding",
            lines,
            if lines == 1 { "" } else { "s" },
            series.join(", ")
        );
        let item = match failed {
            Some(f) => Missing {
                kind: TOOL_FAILED_KIND.to_owned(),
                id: format!("{}:capture", series[0]),
                description: format!(
                    "{}. {growth} grew and was measured; who keeps it was not measured. {}",
                    f.text(&h),
                    f.again()
                ),
                fix: f.fix(),
            },
            None => Missing {
                kind: CAPTURE_KIND.to_owned(),
                id: format!("{}:capture", series[0]),
                description: format!(
                    "{growth} and {h} has no retention record{}",
                    capture_cause(view, &h).map_or_else(String::new, |c| format!(": {c}"))
                ),
                fix: format!(
                    "dla harness run {h} --mode {mode} --capture alloc,heap, then the two dla summarize commands it prints"
                ),
            },
        };
        out.push((Some(h), item));
    }
    // One item per harness for the heap residual rows over their threshold: the open item of such
    // a row is not left unresolved before the harness that showed the growth has a summarized
    // capture.
    for u in uncaptured_residuals(view) {
        if let Some(f) = &u.parked {
            out.push((
                Some(u.harness.clone()),
                Missing {
                    kind: TOOL_FAILED_KIND.to_owned(),
                    id: format!("{}:residual-capture", u.harness),
                    description: format!(
                        "{}. {} heap residual row{} of {} over the threshold ({}) stay unexplained: who keeps the growth was not measured. {}",
                        f.text(&u.harness),
                        u.items.len(),
                        if u.items.len() == 1 { "" } else { "s" },
                        u.series.join(", "),
                        u.items.join(", "),
                        f.again()
                    ),
                    fix: f.fix(),
                },
            ));
            continue;
        }
        out.push((Some(u.harness.clone()), Missing {
            kind: RESIDUAL_CAPTURE_KIND.to_owned(),
            id: format!("{}:residual-capture", u.harness),
            description: format!(
                "{} heap residual row{} of {} over the threshold ({}) and {} has no summarized capture (no retention or allocation-stack summary computed from capture files under harness/{}/){}",
                u.items.len(),
                if u.items.len() == 1 { "" } else { "s" },
                u.series.join(", "),
                u.items.join(", "),
                u.harness,
                u.harness,
                u.note()
            ),
            fix: u.fix(),
        }));
    }
    out
}

/// The items for the holders of the project that keep growing lines and that no finding covers:
/// their fix is the `dla ledger add` command. `dla harness gen --next` is refused while there
/// is one.
pub fn measured_holder_items(view: &RunView) -> Vec<Missing> {
    view.measured_holders()
        .uncovered(&view.ledger)
        .into_iter()
        .map(|h| Missing {
            kind: HOLDER_KIND.to_owned(),
            id: format!("holder:{}", h.owner),
            description: crate::measured_holders::item_text(h),
            fix: crate::measured_holders::add_command(&h.evidence, &h.owner, &h.site),
        })
        .collect()
}

fn classify(view: &RunView, is_final: bool, out: &mut Out) {
    if !probes_and_sweeps(view) {
        return;
    }
    // Every series was analysed.
    let analysed: BTreeSet<&str> = view.trends.iter().map(|t| t.series.as_str()).collect();
    for s in &view.series_ids {
        // A series `dla gap` derived is the residual accounting of another series; the
        // residual rows of that series (and their open items) govern it.
        if !analysed.contains(s.as_str()) && !view.gap_series.contains(s) {
            out.add(
                "series",
                s.clone(),
                format!("series {s} has no trend analysis"),
                format!("dla trend {s}"),
            );
        }
    }
    // (c) every non-flat column is tied to a finding (dispositioned for the final gate) or
    // covered by a resolved open item.
    let mut captured: BTreeMap<(String, String), Vec<(&TrendReport, &ColumnTrend)>> =
        BTreeMap::new();
    // The sites a bare add command is already named for in this list: the count of blocks and the
    // bytes of one line are two columns, and one finding at the line ties both.
    let mut site_added: BTreeSet<String> = BTreeSet::new();
    for t in &view.trends {
        // The trend of a series `dla gap` derived measures the accounting, not the target:
        // its gap.unexplained growth is governed by the residual rows of the source series.
        if view.gap_series.contains(&t.series) {
            continue;
        }
        for c in site_columns_largest_first(t.columns.iter().filter(|c| non_flat(c)).collect()) {
            // A holder of the measurement (the driver's statics, the agent, the profiler) is no
            // growth of the project: it makes no item and no finding.
            if view.measurement().is_own_column(&c.name) {
                continue;
            }
            if is_whole_process(&c.name) {
                // Never tied to a finding. The classify stage leaves it to the final gate,
                // which takes the residual accounting, an open item, or, for the total of
                // a summarize-made series, its groups: the total is their sum, so it is
                // accounted for when every non-flat group column of the trend is tied to a
                // dispositioned finding (and at least one group is non-flat).
                let groups = is_group_total(&c.name).then(|| group_columns_state(view, t, true));
                if !is_final
                    || groups
                        .as_ref()
                        .is_some_and(|(n, open)| *n > 0 && open.is_empty())
                    || residual_covers(view, &t.series, c)
                    || superseded(view, t, c)
                    || covered_by_open_item(view, t, c)
                {
                    continue;
                }
                if let Some((n, open)) = groups {
                    let (why, fix) = if n == 0 {
                        (
                            "is the total of its group columns, none of which is non-flat, so nothing accounts for it".to_owned(),
                            format!(
                                "dla trend {}   (after dla summarize on more snapshots; the groups must show the growth)",
                                t.series
                            ),
                        )
                    } else {
                        (
                            format!(
                                "is never tied to a finding; it is the sum of its group columns, which account for it once each non-flat one is tied to a dispositioned finding (not yet: {})",
                                open.join(", ")
                            ),
                            total_fix(view, t, &open),
                        )
                    };
                    out.add(
                        "trend_column",
                        format!("{}:{}", t.id, c.name),
                        format!("column {} of {} ({}) {why}", c.name, t.id, c.shape_name()),
                        fix,
                    );
                    continue;
                }
                out.add(
                    "trend_column",
                    format!("{}:{}", t.id, c.name),
                    format!(
                        "column {} of {} ({}) measures the whole process, is not flat and is never tied to a finding; it is accounted for by the residual rows, which are missing or over their threshold without a resolved open item",
                        readable_column(&c.name),
                        t.id,
                        c.shape_name()
                    ),
                    residual_fix(view, &t.series, c),
                );
                continue;
            }
            let tied = tied_findings(view, t, c);
            let ok = if is_final {
                tied.iter().any(|f| f.state.is_dispositioned())
            } else {
                !tied.is_empty()
            };
            if ok || superseded(view, t, c) || covered_by_open_item(view, t, c) {
                continue;
            }
            // A line of a holder that has its own item, of the test code, or of a series whose
            // capture has one is no item of its own (see [`measured_lead`]).
            if tied.is_empty()
                && crate::grown::is_alloc_site_column(&c.name)
                && deferred(view, t, c).is_some()
            {
                continue;
            }
            // A per-type count that ties to no finding is accounted for by the residual rows
            // of its series (the classify stage leaves that to the final gate, as it does for
            // a whole-process column). A count tied only to undispositioned findings needs
            // their disposition, below.
            if is_type_count(&c.name) && tied.is_empty() {
                if !is_final || residual_covers(view, &t.series, c) {
                    continue;
                }
                out.add(
                    "trend_column",
                    format!("{}:{}", t.id, c.name),
                    format!(
                        "column {} of {} ({}) counts the instances of one type and is tied to no finding (a generic type never ties); it is accounted for by the residual rows, which are missing or over their threshold without a resolved open item",
                        c.name,
                        t.id,
                        c.shape_name()
                    ),
                    residual_fix(view, &t.series, c),
                );
                continue;
            }
            // A column of a capture summary (a stack, type or histogram diff): all the growing
            // columns of one summary that tie to no finding are one obligation, listed once
            // after the loop. One tied only to findings without a disposition waits on
            // those findings' own items.
            if view.summary_series.contains(&t.series) {
                // Only growth that passed the capture rule (the summary's own gate, which `dla
                // trend` applies to the series): a column that failed it is no growth to explain.
                if tied.is_empty() && c.gate == GateVerdict::Pass {
                    // One action per evidence: a trend has one for its gauge columns and one
                    // for its counters.
                    let key = (
                        t.id.clone(),
                        evidence_for_column(view, t, c).unwrap_or_default(),
                    );
                    captured.entry(key).or_default().push((t, c));
                }
                continue;
            }
            // A line a holder keeps alive, tied to the finding at that holder: the finding's own
            // item names its route, so this one names the finding and never an add command.
            // A per-site column grows in every trend of a harness alike: one item, on the
            // newest trend.
            let site_others = match site_item(view, t, c) {
                SiteItem::Newer => continue,
                SiteItem::Newest(others) => others,
                SiteItem::Own => Vec::new(),
            };
            let by_holder: Vec<String> = held_column_findings(view, c)
                .iter()
                .filter(|f| !f.state.is_dispositioned())
                .map(|f| f.id.to_string())
                .collect();
            let fix = match evidence_for_column(view, t, c) {
                // Tied to findings that have no disposition: another finding would tie the same
                // column; the items of those findings name what closes them.
                _ if !tied.is_empty() && by_holder.is_empty() && c.name.contains('@') => format!(
                    "dla gate check --final   # after {} has a disposition (its own item in this list names the command): it is at {}",
                    tied.iter()
                        .filter(|f| !f.state.is_dispositioned())
                        .map(|f| f.id.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                    readable_column(&c.name)
                ),
                _ if !tied.is_empty() && !by_holder.is_empty() => format!(
                    "dla gate check --final   # after {} has a disposition (its own item in this list names the command): its holder keeps the objects of {}",
                    by_holder.join(", "),
                    readable_column(&c.name)
                ),
                // An allocation-site count that no finding is at: the add command names the line.
                Some(e) => tied
                    .is_empty()
                    .then(|| {
                        crate::grown::column_site(c)
                            .and_then(|site| crate::grown::site_column_add(&c.name, site, &e))
                    })
                    .flatten()
                    .unwrap_or_else(|| untied_site_add(c, &tied, &e)),
                None => format!("dla trend {}", t.series),
            };
            if tied.is_empty()
                && !crate::grown::is_alloc_site_column(&c.name)
                && fix.contains(" --site ")
                && let Some(site) = crate::grown::column_site(c)
                && !site_added.insert(site.to_owned())
            {
                continue;
            }
            let why = if tied.is_empty() {
                "is tied to no finding"
            } else {
                "is tied only to findings that have no disposition"
            };
            out.add(
                "trend_column",
                format!("{}:{}", t.id, c.name),
                format!(
                    "column {} of {} ({}) is not flat and {why}{}",
                    readable_column(&c.name),
                    t.id,
                    c.shape_name(),
                    if site_others.is_empty() {
                        String::new()
                    } else {
                        format!(" (also not flat in {})", site_others.join(", "))
                    }
                ),
                fix,
            );
        }
    }
    for (_, cols) in captured {
        capture_item(view, &cols, out);
    }
}

/// The add command of a growing column that no finding is tied to. A column with a site names
/// it: without `--site` the finding takes the site of the largest passing column of the
/// evidence, which is another column's when several grow, and the named column is then tied
/// only by the evidence of this one trend. Every later trend of the harness (each alloc-test
/// writes one) lists it again and asks for one more finding, which is made at the same other
/// site. A finding at the column's own site is tied to it in every trend (the candidates of
/// `dla trend`), so one add ends the obligation.
fn untied_site_add(c: &ColumnTrend, tied: &[&Finding], evidence: &str) -> String {
    let site = tied
        .is_empty()
        .then(|| crate::grown::column_site(c))
        .flatten()
        .filter(|_| c.name.contains('@'))
        .map(|s| format!(" --site {s}"))
        .unwrap_or_default();
    format!(
        "dla ledger add --origin growth-series --evidence {evidence}{site}   # column {}",
        c.name
    )
}

/// Whether the untied growing columns of the capture summary evidence `evidence` of trend `t`
/// are accounted for by their capture: a finding the evidence ties to (canonical when merged)
/// was decided by an alloc-test and the stacks are its context, or a not-merged growth-series
/// finding supports the evidence and stands for it. One predicate for the capture's own item
/// and for the total of the summary, so they cannot drift.
fn capture_accounted(view: &RunView, t: &TrendReport, evidence: Option<&str>) -> bool {
    let decided = t
        .columns
        .iter()
        .filter(|c| evidence_for_column(view, t, c).as_deref() == evidence)
        .any(|c| {
            tied_findings(view, t, c).iter().any(|f| {
                let canonical = view
                    .ledger
                    .merged_into(&f.id)
                    .cloned()
                    .unwrap_or(f.root_id());
                crate::grown::alloc_tested(view, &canonical)
            })
        });
    let stands_for = evidence
        .and_then(|e| e.parse::<crate::ids::EvidenceId>().ok())
        .is_some_and(|eid| {
            view.ledger.findings().any(|f| {
                f.origin.as_str() == "growth-series"
                    && f.supports.contains(&eid)
                    && view.ledger.merged_into(&f.id).is_none()
                    && accounts_for_growth(view, f)
            })
        });
    decided || stands_for
}

/// Whether finding `f`, which was made from a capture summary's growing columns, accounts for
/// them as it stands: it is open (its own item asks for its measurement), or decided (an
/// alloc-test or a confirm or refute), or closed for a reason the budget or the environment
/// gives: `time_budget`, `not_exercised` or `no_harness` once the budget is at its floor, or a
/// blocker (`env_unavailable`, `tool_missing`, `build_fails`, `privilege_declined`). A finding
/// closed by text alone (`inconclusive` and a remedy that is a hypothesis) accounts for
/// nothing: growth that passed the capture rule is decided by a measurement, not by a reading
/// of it.
fn accounts_for_growth(view: &RunView, f: &Finding) -> bool {
    match f.state {
        FindingState::Candidate
        | FindingState::UnderTest
        | FindingState::Confirmed
        | FindingState::Strong
        | FindingState::Refuted => true,
        FindingState::Unresolved | FindingState::SuspectedStaticOnly => {
            let canonical = view
                .ledger
                .merged_into(&f.id)
                .cloned()
                .unwrap_or(f.root_id());
            if crate::grown::alloc_tested(view, &canonical) {
                return true;
            }
            match f.reason {
                Some(
                    UnresolvedReason::TimeBudget
                    | UnresolvedReason::NotExercised
                    | UnresolvedReason::NoHarness,
                ) => budget_over_floor(&view.state, None).is_none(),
                Some(r) => is_blocker_reason(r),
                None => false,
            }
        }
    }
}

/// The fix of a capture summary's one item: `ledger add` for its evidence. The total of the
/// summary names the same line, so the two are one action. The evidence is one whose gate
/// passed (the trend of a capture series is judged by the summary's own rule, so its growth
/// record passes where the summary's did); the finding takes its site from the largest passing
/// column.
fn capture_fix(
    view: &RunView,
    t: &TrendReport,
    evidence: Option<&str>,
    n: usize,
    names: &[String],
) -> String {
    // The harness the captures came from, when the series names it.
    let harness = view.capture_harness.get(&t.series).map_or_else(
        || "<the harness the captures came from>".to_owned(),
        Clone::clone,
    );
    match evidence {
        Some(e) => format!(
            "dla ledger add --origin growth-series --evidence {e}   # one finding for the capture summary {}, whose gate passed: it stands for its {n} untied growing columns, the largest {}, and takes the site of the largest passing column; then dla alloc-test {harness} --finding <that finding>",
            t.id,
            names.first().cloned().unwrap_or_default()
        ),
        None => format!("dla trend {}", t.series),
    }
}

/// The untied growing columns of a capture summary that have `evidence`, largest first: the
/// columns the capture's one item stands for.
fn untied_of_evidence<'a>(
    view: &RunView,
    t: &'a TrendReport,
    evidence: Option<&str>,
) -> Vec<&'a ColumnTrend> {
    let mut cols: Vec<&ColumnTrend> = t
        .columns
        .iter()
        .filter(|c| non_flat(c) && !is_whole_process(&c.name) && !is_type_count(&c.name))
        .filter(|c| c.gate == GateVerdict::Pass)
        .filter(|c| evidence_for_column(view, t, c).as_deref() == evidence)
        .filter(|c| tied_findings(view, t, c).is_empty())
        .collect();
    cols.sort_by(|a, b| b.rise.abs().total_cmp(&a.rise.abs()));
    cols
}

/// The one item of a capture summary's untied growing columns. They are accounted for together
/// by a finding the evidence ties to that an alloc-test decided (the stacks are context of it),
/// or by one `dla ledger add --origin growth-series --evidence E`: the finding it makes
/// stands for the evidence, and its other columns are listed under it in the report.
fn capture_item(view: &RunView, cols: &[(&TrendReport, &ColumnTrend)], out: &mut Out) {
    let Some(&(t, first)) = cols.first() else {
        return;
    };
    let evidence = evidence_for_column(view, t, first);
    if capture_accounted(view, t, evidence.as_deref()) {
        return;
    }
    let mut sorted: Vec<&ColumnTrend> = cols.iter().map(|(_, c)| *c).collect();
    sorted.sort_by(|a, b| b.rise.abs().total_cmp(&a.rise.abs()));
    let names: Vec<String> = sorted
        .iter()
        .take(3)
        .map(|c| readable_column(&c.name))
        .collect();
    let fix = capture_fix(view, t, evidence.as_deref(), sorted.len(), &names);
    out.add(
        "trend_column",
        format!("{}:{}", t.id, sorted[0].name),
        format!(
            "{} growing column(s) of the capture summary {} ({}) passed its gate and are tied to no finding; the largest: {}",
            sorted.len(),
            t.id,
            sorted[0].shape_name(),
            names.join(", ")
        ),
        fix,
    );
}

trait ShapeName {
    fn shape_name(&self) -> String;
}

impl ShapeName for ColumnTrend {
    fn shape_name(&self) -> String {
        serde_json::to_value(self.shape)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default()
    }
}

// ------------------------------------------------------------------ confirm

fn confirm(view: &RunView, out: &mut Out) {
    for f in view.ledger.findings() {
        if view.ledger.merged_into(&f.id).is_some() {
            continue;
        }
        if f.state == FindingState::UnderTest {
            out.add(
                "finding",
                f.id.to_string(),
                format!("finding {} is under test and has no result", f.id),
                match crate::grown::route_for(view, &f.id) {
                    Some(route) => route.fix(),
                    None => format!(
                        "dla ledger confirm {}   or   dla ledger refute {}   (with --evidence)",
                        f.id, f.id
                    ),
                },
            );
        }
    }
    // A finding tied to growth that passed the gate must have been tested.
    let grown = crate::grown::grown_unmeasured(view);
    for t in &view.trends {
        for c in t.columns.iter().filter(|c| c.gate == GateVerdict::Pass) {
            for f in tied_findings(view, t, c) {
                if f.state == FindingState::Candidate && view.ledger.merged_into(&f.id).is_none() {
                    out.add(
                        "finding",
                        f.id.to_string(),
                        format!(
                            "finding {} is tied to growth that passed the gate ({} of {}) and was never tested",
                            f.id,
                            readable_column(&c.name),
                            t.id
                        ),
                        // Growth the run measured is decided by an alloc-test, not closed.
                        match (
                            crate::grown::route_for(view, &f.id),
                            grown.iter().find(|g| g.finding == f.id),
                        ) {
                            (Some(route), _) => route.fix(),
                            (None, Some(g)) => g.commands().join("   then   "),
                            (None, None) => format!(
                                "dla ledger test {}   or   dla ledger resolve {} --as unresolved --reason not_exercised --remedy \"<text>\"",
                                f.id, f.id
                            ),
                        },
                    );
                }
            }
        }
    }
}

/// A column name for a person: a Go probe of a package in the project root has an empty
/// package part (`probe:.ServiceConfig.Methods`), which reads as a typo.
fn readable_column(name: &str) -> String {
    match name.strip_prefix("probe:.") {
        Some(rest) => format!("probe:(root package).{rest}"),
        None => name.to_owned(),
    }
}

// ---------------------------------------------------------------- attribute

fn is_leak_side(f: &Finding) -> bool {
    f.polarity() == Polarity::Leak
}

fn confirmed_leaks(view: &RunView) -> impl Iterator<Item = &Finding> {
    view.ledger.findings().filter(|f| {
        matches!(f.state, FindingState::Confirmed | FindingState::Strong)
            && is_leak_side(f)
            && view.ledger.merged_into(&f.id).is_none()
    })
}

fn attribute(view: &RunView, out: &mut Out) {
    for f in confirmed_leaks(view) {
        let has_where = f.site.is_some() || f.owner.is_some();
        if f.holder.is_none() || !has_where {
            let mut missing = Vec::new();
            if f.holder.is_none() {
                missing.push("a holder");
            }
            if !has_where {
                missing.push("a site or owner");
            }
            out.add(
                "attribution",
                f.id.to_string(),
                format!(
                    "finding {} is {} and has no {}",
                    f.id,
                    f.state,
                    missing.join(" and ")
                ),
                format!(
                    "dla ledger annotate {} --holder <kind> --owner <field> --evidence E..",
                    f.id
                ),
            );
        }
    }
}

// ------------------------------------------------------------------ rule out

fn rule_out(view: &RunView, out: &mut Out) {
    for f in view.ledger.findings() {
        if view.ledger.merged_into(&f.id).is_some()
            || !is_leak_side(f)
            || !matches!(
                f.state,
                FindingState::Confirmed | FindingState::Strong | FindingState::UnderTest
            )
        {
            continue;
        }
        let root = f.root_id();
        let siblings: Vec<&Finding> = view
            .ledger
            .findings()
            .filter(|s| s.parent.as_ref() == Some(&root) && s.polarity() == Polarity::NonLeak)
            .collect();
        if siblings.is_empty() {
            out.add(
                "rule_out",
                f.id.to_string(),
                format!("finding {} has no non-leak sibling hypothesis", f.id),
                format!(
                    "dla ledger add --sibling-of {root} --origin hypothesis --hypothesis N-WARM --refute-if \"<result>\" --evidence E.."
                ),
            );
            continue;
        }
        for s in siblings.iter().filter(|s| !s.state.is_dispositioned()) {
            out.add(
                "rule_out",
                s.id.to_string(),
                format!(
                    "sibling {} ({}) of {} has no disposition",
                    s.id,
                    s.hypothesis.as_deref().unwrap_or("N-*"),
                    f.id
                ),
                format!("dla alloc-test <harness> --finding {root}   then   dla ledger refute {} --evidence <discriminator id>", s.id),
            );
        }
    }
}

// -------------------------------------------------------------------- final

/// The resolved open item a residual row names. A worker raises `O1` in its
/// slice and the merge renames it `<worker>/O1`, while the coverage row keeps the plain
/// id: an unprefixed id also matches the same number under a worker prefix when that
/// item is about the same region and resolved.
fn resolved_item_of(
    view: &RunView,
    id: &crate::ids::OpenItemId,
    region: &str,
) -> Option<crate::ids::OpenItemId> {
    if view
        .ledger
        .open_item(id)
        .is_some_and(|o| o.resolution.is_some())
    {
        return Some(id.clone());
    }
    if id.prefix().is_some() {
        return None;
    }
    let tag = format!(" in {region} (");
    view.ledger
        .open_items()
        .find(|o| {
            o.item.id.prefix().is_some()
                && o.item.id.number() == id.number()
                && o.resolution.is_some()
                && o.item.text.contains(&tag)
        })
        .map(|o| o.item.id.clone())
}

/// How the open item a residual row names was resolved; `None` while it is open.
pub fn residual_row_resolution<'a>(
    view: &'a RunView,
    r: &crate::coverage::ResidualRow,
) -> Option<&'a crate::record::Resolution> {
    let id = r.open_item.as_ref()?;
    let resolved = resolved_item_of(view, id, &r.region.to_string())?;
    view.ledger
        .open_item(&resolved)
        .and_then(|o| o.resolution.as_ref())
}

/// True when the open item a residual row names is resolved and the resolution covers the row:
/// it was made after the row was listed on the item (`listed`). A row listed after the
/// resolution is one the resolver never saw. A row that records no listing is covered by any
/// resolution, as before.
pub fn residual_row_covered(view: &RunView, r: &crate::coverage::ResidualRow) -> bool {
    let Some(id) = &r.open_item else {
        return false;
    };
    let Some(resolved) = resolved_item_of(view, id, &r.region.to_string()) else {
        return false;
    };
    let listed = r
        .listed
        .as_ref()
        .and_then(|e| view.ledger.evidence_order(e));
    match (listed, view.ledger.open_item_resolved_order(&resolved)) {
        (Some(l), Some(res)) => l < res,
        _ => true,
    }
}

fn final_items(view: &RunView, out: &mut Out) {
    unrun_harness_items(view, None, out);
    budget_left_unrevisited_items(view, out);
    // (b) per backend: every hit has a candidate and every candidate a disposition. The
    // undispositioned findings themselves are listed by `status`.
    for a in accounting(view) {
        if a.hits <= a.enumerated && a.dispositioned != a.enumerated && a.open.is_empty() {
            out.add(
                "accounting",
                format!("{}/{}", a.worker, a.backend),
                format!(
                    "backend {} of {}: {} of {} enumerated item(s) are dispositioned",
                    a.backend, a.worker, a.dispositioned, a.enumerated
                ),
                "dla ledger resolve <F> --as unresolved --reason not_exercised --remedy \"<text>\"",
            );
        }
    }
    // (e) residual rows over their threshold have a resolved open item.
    if let Some(cov) = &view.coverage {
        for r in cov.residual.iter().filter(|r| r.residual > r.threshold) {
            if !residual_row_covered(view, r) {
                out.add(
                    "residual",
                    r.region.to_string(),
                    format!(
                        "residual growth in {} ({:.3} {}, threshold {:.3}) has no resolved open item",
                        r.region, r.residual, r.unit, r.threshold
                    ),
                    match &r.open_item {
                        Some(id) => residual_item_fix(
                            view,
                            &id.to_string(),
                            r.region,
                            r.series.as_deref(),
                        ),
                        None => "dla gap --residual   then resolve the open item it raises".to_owned(),
                    },
                );
            }
        }
    }
    // Every confirmed or strong leak-side finding is explained (schema 6 ledgers).
    for f in confirmed_leaks(view) {
        if view.ledger.explanation(&f.id).is_none() {
            out.add(
                "explanation",
                f.id.to_string(),
                format!("finding {} is {} and has no stored explanation", f.id, f.state),
                if view.state.entry == EntryPath::Artifact {
                    format!(
                        "dla ledger explain {} --tag inferred --removal not-found --text \"<owner, holder, what adds to it, no remover found>\"   (an artifact run has no source: no --adds)",
                        f.id
                    )
                } else {
                    format!(
                        "dla ledger explain {} --tag inferred --adds FILE:LINE --removal never --text \"<site, holder, who adds, why nothing removes>\"",
                        f.id
                    )
                },
            );
        }
    }
    release_untested_items(view, out);
    // Every confirmed or strong leak-side finding has a label decision: an archetype ID, or
    // UNCLASSIFIED with a note (the only label with archetypes off).
    for f in confirmed_leaks(view) {
        if view.ledger.label_record(&f.id).is_none() {
            // Another finding of the same leak (same owner or site) already carries a
            // label: one leak is one finding, so the duplicate is merged into it.
            let twins = crate::duplicate::labelled_twins(&view.ledger, f);
            let fix = match twins.first() {
                Some(g) => format!(
                    "dla ledger duplicate {} --of {}   ({} is the same leak as {}, which is labelled: merge it); if it is another leak: dla ledger label {} --suggest, then dla ledger label {} --as <ID>, or dla ledger label {} --as UNCLASSIFIED --note \"<holder and mechanism in words>\"",
                    f.id, g.id, f.id, g.id, f.id, f.id, f.id
                ),
                None => format!(
                    "dla ledger label {} --suggest, then dla ledger label {} --as <ID>, or dla ledger label {} --as UNCLASSIFIED --note \"<holder and mechanism in words>\"",
                    f.id, f.id, f.id
                ),
            };
            out.add(
                "label",
                f.id.to_string(),
                format!(
                    "finding {} is {} and has no label decision (an archetype ID, or UNCLASSIFIED with a note)",
                    f.id, f.state
                ),
                fix,
            );
        }
    }
    // No slice left unmerged, no torn tail.
    for s in view.unmerged_slices() {
        out.add(
            "slice",
            s.worker.clone(),
            format!(
                "slice of worker {} has {} line(s) and {} merged",
                s.worker,
                s.lines,
                view.ledger.merged_lines(&s.worker)
            ),
            "dla ledger merge",
        );
    }
    // A torn line a merge has already seen and dropped is accounted for.
    for s in view.slices.iter().filter(|s| {
        s.torn_tail
            && !(view.ledger.merged_torn_tail(&s.worker)
                && view.ledger.merged_lines(&s.worker) == s.lines)
    }) {
        out.add(
            "slice",
            s.worker.clone(),
            format!(
                "slice of worker {} ends in a torn line (the worker was killed mid-write)",
                s.worker
            ),
            "dla ledger merge",
        );
    }
}

/// An item `release-untested` for every confirmed or strong leak-side finding whose explanation
/// says `removal: on-release` with a remover and whose release no run decided: no `N-RELEASE`
/// sibling of its root is confirmed (whatever line it names: the growth exists only while callers
/// skip the release, which the report counts apart from the leaks) and none that names that
/// remover line is refuted (the holder grows with the release called). A refuted sibling that
/// names another release decides nothing about this one.
fn release_untested_items(view: &RunView, out: &mut Out) {
    for f in confirmed_leaks(view) {
        let Some(u) = crate::release::release_untested(&view.ledger, f) else {
            continue;
        };
        out.add(
            crate::release::codes::RELEASE_UNTESTED,
            f.id.to_string(),
            format!(
                "finding {} is {} and its explanation says the holder is released by {} only when the caller calls the release; no run called that release (no N-RELEASE sibling is confirmed and none naming {} is refuted), so the growth may exist only while callers skip it",
                f.id, f.state, u.remover, u.remover
            ),
            crate::release::release_route(view, &f.root_id(), Some(&u.remover), None),
        );
    }
}

// ------------------------------------------------------------ unrun harnesses

/// The rule for a generated harness that was never run applies only while more than
/// `max(HARNESS_MIN_LEFT_SECS, HARNESS_MIN_LEFT_PERCENT % of the budget)` is left: below
/// that a finding closed with `time_budget` is honest.
pub const HARNESS_MIN_LEFT_SECS: u64 = 600;
/// See [`HARNESS_MIN_LEFT_SECS`].
pub const HARNESS_MIN_LEFT_PERCENT: u64 = 20;

/// A harness ID (`H1`).
pub type HarnessId = String;

/// A generated harness that was never run, with the budget left that makes that matter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnrunHarness {
    /// `H1`.
    pub id: HarnessId,
    /// Its runtime (`jvm`).
    pub runtime: String,
    /// Whole minutes of budget left (the nearest of the run's and the worker's deadline).
    pub minutes_left: u64,
    /// Whole minutes of the run's budget.
    pub minutes_total: u64,
    /// The driver's DLA-HOOK bodies are still the template's.
    pub hooks_unfilled: bool,
    /// The reason of its last attempt when one exists but is not a try (`hooks_unfilled`,
    /// `interrupted`, `time_budget`), for the wording of a refusal.
    pub last_attempt: Option<String>,
    /// The harness never built and no harness of the runtime ran: the way on is its build.
    pub build_failed: bool,
    /// The harness is a test loop (the project's own tests in a loop, nothing to fill): the way
    /// on is its run, never a blocker.
    pub test_loop: bool,
}

impl UnrunHarness {
    /// What happened to the harness, for a refusal or a missing item: "was generated and
    /// never run", or what the last attempt shows.
    pub fn state(&self) -> &'static str {
        if self.build_failed {
            return "did not build (its attempt record says build_fails) and nothing has run";
        }
        match self.last_attempt.as_deref() {
            Some(crate::harness::ATTEMPT_HOOKS_UNFILLED) => {
                "was never run with its DLA-HOOK bodies filled in"
            }
            Some(crate::harness::ATTEMPT_INTERRUPTED) => {
                "was interrupted before it measured anything"
            }
            Some(crate::harness::ATTEMPT_TIME_BUDGET) => {
                "was refused for time before it measured anything"
            }
            _ => "was generated and never run",
        }
    }

    /// The command that clears the rule, for a refusal or a missing item.
    pub fn fix(&self, run_id: &str) -> String {
        let h = &self.id;
        let rt = &self.runtime;
        if self.test_loop && !self.build_failed {
            return format!(
                "dla harness run {h} as a plain foreground command with the tool's longest timeout and wait for its end (it stops by itself within its time limit); a run that fails records why and the queue goes on with the driver batches"
            );
        }
        let run = if self.build_failed {
            format!(
                "fix the build error that `dla harness run {h}` prints, then dla harness run {h}"
            )
        } else if self.hooks_unfilled {
            let junit = match self.runtime.as_str() {
                "jvm" => {
                    "; for a JVM project with JUnit 5 tests, dla harness gen --lang jvm --junit runs an existing test in a loop instead".to_owned()
                }
                "dotnet" => {
                    "; for a C# project with xUnit tests, dla harness gen --lang dotnet --dotnet-test runs the existing tests in a loop instead".to_owned()
                }
                _ => String::new(),
            };
            format!(
                "dla harness run {h} (a driver harness: fill the DLA-HOOK bodies in .dla/{run_id}/harness/{h}/driver/ first{junit})"
            )
        } else {
            format!("dla harness run {h}")
        };
        format!(
            "{run}. If {h} cannot run, record why: dla ledger resolve intake.workload --status unresolved --reason <env_unavailable|tool_missing|build_fails|privilege_declined> --remedy \"<what blocks {h}>\" --runtime {rt} (that closes the queue of {rt} only; it is refused when a harness of {rt} wrote a series). If only the user can unblock it (services, credentials, data), ask the user before closing the run."
        )
    }
}

/// True for the reasons that close a finding without exercising it: the ones the rule
/// covers. `build_fails`, `tool_missing` and `privilege_declined` name a blocker and are never
/// refused here. `env_unavailable` on a finding is not covered by this rule either, but it has
/// its own: it is accepted only after a run of a harness that declared the finding failed
/// ([`env_shown`]). `inconclusive` is not here either: the ledger accepts it only when a
/// measurement is tied to the finding's family, so something ran.
pub fn closes_without_exercise(reason: UnresolvedReason) -> bool {
    match reason {
        UnresolvedReason::NoHarness
        | UnresolvedReason::NotExercised
        | UnresolvedReason::TimeBudget => true,
        UnresolvedReason::EnvUnavailable
        | UnresolvedReason::BuildFails
        | UnresolvedReason::PrivilegeDeclined
        | UnresolvedReason::ToolMissing
        | UnresolvedReason::Inconclusive => false,
    }
}

/// Why a finding cannot be closed with `env_unavailable`: no run of a harness that declared it
/// failed. The words say "a run failed", never "the environment is missing": a driver that is
/// broken fails a run too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvNotShown {
    /// No harness of the run declared the finding.
    NoHarnessDeclared,
    /// The harness declared it and was never run.
    NeverRun(HarnessId),
    /// The harness ran and recorded no failure; `read` is what its trend read for the finding.
    RanWithoutFailure {
        /// The harness.
        harness: HarnessId,
        /// The verdict its latest trend gave the finding (empty when no trend was read).
        read: String,
    },
}

impl EnvNotShown {
    /// The harness the fix names, when one declared the finding.
    pub fn harness(&self) -> Option<&str> {
        match self {
            Self::NoHarnessDeclared => None,
            Self::NeverRun(h) | Self::RanWithoutFailure { harness: h, .. } => Some(h),
        }
    }

    /// Why, in a few words.
    pub fn why(&self) -> String {
        match self {
            Self::NoHarnessDeclared => "no harness declared it".to_owned(),
            Self::NeverRun(h) => format!("{h} declared it and was never run"),
            Self::RanWithoutFailure { harness, read } if read.is_empty() => {
                format!("{harness} ran and recorded no failure")
            }
            Self::RanWithoutFailure { harness, read } => {
                format!("{harness} ran and recorded no failure (it read {read})")
            }
        }
    }
}

/// The failure a run recorded for a harness that declared `id`: `Ok` with what it recorded
/// when one of them failed (its latest attempt failed, or every exit of its latest run was a
/// bad one), else why none did. Pure: it reads the run directory and the view's trends.
/// A harness that is a clone of another is skipped, as in the queue.
pub fn env_shown(view: &RunView, id: &FindingId) -> Result<String, EnvNotShown> {
    let Some(run_dir) = view.run_dir.as_deref() else {
        return Err(EnvNotShown::NoHarnessDeclared);
    };
    let mut declaring: Vec<HarnessId> = Vec::new();
    for (_, h) in harness_ids(run_dir) {
        let Ok(m) = crate::harness::HarnessManifest::load(run_dir, &h) else {
            continue;
        };
        if crate::harness::HarnessManifest::dir_in(run_dir, &h)
            .join(crate::harness::CLONE_MARKER)
            .is_file()
        {
            continue;
        }
        if m.targets.contains(id) {
            declaring.push(h);
        }
    }
    for h in &declaring {
        if let Some(why) = crate::abort_rule::harness_failure(run_dir, h) {
            return Ok(why);
        }
    }
    let Some(last) = declaring.last() else {
        return Err(EnvNotShown::NoHarnessDeclared);
    };
    let ran = |h: &HarnessId| view.series_harness.values().any(|x| x == h);
    if let Some(never) = declaring.iter().find(|h| !ran(h)) {
        return Err(EnvNotShown::NeverRun(never.clone()));
    }
    let read = view
        .trends
        .iter()
        .rev()
        .filter(|t| {
            view.series_harness
                .get(&t.series)
                .is_some_and(|h| h == last)
        })
        .find_map(|t| t.targets.iter().find(|x| &x.finding == id))
        .map(|x| x.verdict.as_str().to_owned())
        .unwrap_or_default();
    Err(EnvNotShown::RanWithoutFailure {
        harness: last.clone(),
        read,
    })
}

/// The reasons that record a blocker on `intake.workload`. `inconclusive` is not one: it
/// says a measurement could not decide, not that something stopped the harness.
pub fn is_blocker_reason(reason: UnresolvedReason) -> bool {
    match reason {
        UnresolvedReason::EnvUnavailable
        | UnresolvedReason::ToolMissing
        | UnresolvedReason::BuildFails
        | UnresolvedReason::PrivilegeDeclined => true,
        UnresolvedReason::NoHarness
        | UnresolvedReason::NotExercised
        | UnresolvedReason::TimeBudget
        | UnresolvedReason::Inconclusive => false,
    }
}

/// The harness and series that contradict a blocker recorded on `intake.workload` for
/// `runtime`: a harness of that runtime wrote a series in this run, so a workload of the
/// runtime could be run. `None` when no harness of the runtime has a series (the blocker may
/// be about it); the series of other runtimes say nothing about it.
pub fn workload_ran(view: &RunView, runtime: &str) -> Option<(String, String)> {
    let run_dir = view.run_dir.as_deref()?;
    view.series_harness.iter().find_map(|(series, h)| {
        crate::harness::HarnessManifest::load(run_dir, h)
            .ok()
            .filter(|m| m.runtime.as_str() == runtime)
            .map(|_| (h.clone(), series.clone()))
    })
}

/// The test loop (a JUnit repeat or a pytest loop) of `runtime`, or of any runtime when
/// `runtime` is `None`, that `dla harness gen` wrote and whose run never reached an end: it
/// has no series and no recorded finished attempt (`harness_tried`: a run that was cut leaves
/// no `attempt.json`, or one that says it was interrupted). A blocker for the runtime is not
/// accepted while one exists: a test loop needs nothing written, so nothing says the
/// environment cannot run the workload until the loop was run to an end. Returns the harness
/// and its runtime.
pub fn unfinished_test_loop(view: &RunView, runtime: Option<&str>) -> Option<(HarnessId, String)> {
    let run_dir = view.run_dir.as_deref()?;
    harness_ids(run_dir).into_iter().find_map(|(_, id)| {
        let m = crate::harness::HarnessManifest::load(run_dir, &id).ok()?;
        (m.is_test_loop()
            && runtime.is_none_or(|rt| m.runtime.as_str() == rt)
            && generated_at(view, &id).is_some()
            && !harness_tried(view, run_dir, &id))
        .then(|| (id, m.runtime.as_str().to_owned()))
    })
}

/// The harness directories of the run, `H1`, `H2`, ... in numeric order.
pub(crate) fn harness_ids(run_dir: &Path) -> Vec<(u32, HarnessId)> {
    let Ok(rd) = std::fs::read_dir(run_dir.join(crate::harness::HARNESS_DIR)) else {
        return Vec::new();
    };
    let mut ids: Vec<(u32, HarnessId)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            Some((crate::series::numbered('H', &name)?, name))
        })
        .collect();
    ids.sort();
    ids
}

/// Where the ledger recorded that harness `h` was generated: the chronological key of its
/// first `workload` evidence without a `series` key (a run's evidence has one). The key is
/// time, not a line number: in a worker's view `lines()` holds only the slice's lines, and a
/// harness generated in the main ledger is still found.
fn generated_at(view: &RunView, h: &str) -> Option<crate::RecordOrder> {
    view.ledger.evidence_in_order().find_map(|e| {
        (e.kind == EvidenceKind::Workload
            && crate::harness::harness_id_of(&e.result) == Some(h)
            && e.result.get("series").is_none())
        .then(|| view.ledger.evidence_order(&e.evidence_id))
        .flatten()
    })
}

/// True when `intake.workload` was answered `unresolved` with a blocker reason and a
/// remedy after harness `h` (of `runtime`) was generated, for `runtime` or for none.
fn blocker_recorded(view: &RunView, h: &str, runtime: &str) -> bool {
    let after = generated_at(view, h);
    view.ledger.answers_in_order().into_iter().any(|(key, a)| {
        after.is_none_or(|g| key > g)
            && a.item == "intake.workload"
            && answer_covers(a, runtime)
            && a.status == AnswerStatus::Unresolved
            && a.reason.is_some_and(is_blocker_reason)
            && a.remedy.as_deref().is_some_and(|r| !r.trim().is_empty())
    })
}

/// True when a checklist answer applies to `runtime`: it names that runtime, or names none
/// (an answer of an older ledger, or one recorded when no runtime had candidates, is about
/// every runtime).
fn answer_covers(a: &crate::checklist::ChecklistAnswer, runtime: &str) -> bool {
    a.runtime.as_deref().is_none_or(|r| r == runtime)
}

/// The attempt record of harness `h`, when one was written and parses.
pub(crate) fn attempt_of(run_dir: &Path, h: &str) -> Option<crate::harness::HarnessAttempt> {
    let text = std::fs::read_to_string(crate::harness::HarnessAttempt::path_in(run_dir, h)).ok()?;
    serde_json::from_str(&text).ok()
}

/// True when harness `h` measured something: an attempt that ran (or ran partly), a
/// `run-*.json`, or a series whose source is the harness (`view.harness_series`, read
/// once with the series files).
fn harness_ran(view: &RunView, run_dir: &Path, h: &str) -> bool {
    use crate::harness::AttemptOutcome;
    if attempt_of(run_dir, h).is_some_and(|a| a.outcome != AttemptOutcome::Failed) {
        return true;
    }
    let dir = crate::harness::HarnessManifest::dir_in(run_dir, h);
    let has_run_file = std::fs::read_dir(&dir).is_ok_and(|rd| {
        rd.flatten().any(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with("run-") && n.ends_with(".json")
        })
    });
    has_run_file || view.harness_series.contains(h)
}

/// True when harness `h` was tried: it measured something, or `dla harness run` wrote a
/// failed attempt for it. A failure on a driver whose hooks were never filled in is not a
/// try (the template's own error says nothing about the workload), and neither is a run
/// the caller stopped (`interrupted`).
fn harness_tried(view: &RunView, run_dir: &Path, h: &str) -> bool {
    harness_ran(view, run_dir, h)
        || attempt_of(run_dir, h).is_some_and(|a| !attempt_is_no_try(a.reason.as_deref()))
}

/// An attempt reason that says nothing about the workload: the driver's template hooks
/// failed, the caller stopped the run before it measured, or the run was refused for time
/// (the plan did not fit, which says nothing about the harness).
pub(crate) fn attempt_is_no_try(reason: Option<&str>) -> bool {
    matches!(
        reason,
        Some(
            crate::harness::ATTEMPT_HOOKS_UNFILLED
                | crate::harness::ATTEMPT_INTERRUPTED
                | crate::harness::ATTEMPT_TIME_BUDGET
        )
    )
}

/// The first harness of `runtime` that `dla harness gen` wrote and nothing tried: its
/// `harness.json` loads, the ledger has its generation evidence (a clone made by
/// `dla intervene` has none), it was not tried (see `harness_tried`), and the blocker is
/// not recorded (`intake.workload` answered `unresolved` with a blocker reason and a remedy
/// after the harness was generated). `None` when another harness of the runtime measured
/// something (an abandoned driver does not hold the rule), and for a view without a run
/// directory. Pure of the clock; see [`harness_not_run`] for the budget part.
pub fn unrun_harness(view: &RunView, runtime: &str) -> Option<HarnessId> {
    let run_dir = view.run_dir.as_deref()?;
    let generated: Vec<HarnessId> = harness_ids(run_dir)
        .into_iter()
        .filter_map(|(_, id)| {
            let m = crate::harness::HarnessManifest::load(run_dir, &id).ok()?;
            (m.runtime.as_str() == runtime && generated_at(view, &id).is_some()).then_some(id)
        })
        .collect();
    if generated.iter().any(|id| harness_ran(view, run_dir, id)) {
        return None;
    }
    generated
        .into_iter()
        .find(|id| !harness_tried(view, run_dir, id) && !blocker_recorded(view, id, runtime))
}

/// Minutes left to the nearest deadline (the worker's, in worker mode, and the run's) and
/// the budget in minutes, when the rule applies: the run is still going and more than
/// the floor is left.
fn budget_for_rule(view: &RunView, worker: Option<&str>) -> Option<(u64, u64)> {
    budget_over_floor(&view.state, worker)
}

/// Minutes left to the nearest deadline and the budget in minutes while more than the
/// shared floor, `max(10 min, 20 % of the budget)`, is left (and the run is going); `None`
/// otherwise. The unrun-harness rule and the refusal of `time_budget` share it. `worker` is
/// the worker whose deadline also counts, in worker mode.
pub fn budget_over_floor(
    state: &crate::state::RunState,
    worker: Option<&str>,
) -> Option<(u64, u64)> {
    use crate::state::RunStatus;
    // An aborted run, or one a merge made incomplete, is over. A stop-hook stamp is not: the
    // run goes on with the next command that works on it, so the time left decides.
    if matches!(state.status, RunStatus::Aborted | RunStatus::Incomplete) && !state.stop_stamped() {
        return None;
    }
    let now = crate::state::now_utc();
    let mut deadline = state.budget.deadline;
    if let Some(w) = worker.and_then(|w| state.worker(w)) {
        deadline = deadline.min(w.deadline);
    }
    let left = u64::try_from((deadline - now).num_seconds()).unwrap_or(0);
    let total = state.budget.seconds;
    let floor = HARNESS_MIN_LEFT_SECS.max(total * HARNESS_MIN_LEFT_PERCENT / 100);
    (left > floor).then_some((left / 60, total / 60))
}

/// The unrun harness of `runtime` while the rule applies (the run is going and more than
/// the floor of budget is left), else `None`. `worker` is the worker whose slice `view`
/// is, in worker mode.
pub fn harness_not_run(
    view: &RunView,
    runtime: &str,
    worker: Option<&str>,
) -> Option<UnrunHarness> {
    let (minutes_left, minutes_total) = budget_for_rule(view, worker)?;
    let (id, build_failed) = match unrun_harness(view, runtime) {
        Some(id) => (id, false),
        None => (failed_build_unrun(view, runtime)?, true),
    };
    let hooks_unfilled = view
        .run_dir
        .as_deref()
        .is_some_and(|d| crate::harness::hooks_unfilled(d, &id));
    let last_attempt = view
        .run_dir
        .as_deref()
        .and_then(|d| attempt_of(d, &id))
        .and_then(|a| a.reason)
        .filter(|r| attempt_is_no_try(Some(r)));
    let test_loop = view
        .run_dir
        .as_deref()
        .is_some_and(|d| is_test_loop_harness(d, runtime, &id));
    Some(UnrunHarness {
        id,
        build_failed,
        last_attempt,
        hooks_unfilled,
        test_loop,
        runtime: runtime.to_owned(),
        minutes_left,
        minutes_total,
    })
}

/// The harness whose build failed when that is all `runtime` has: it was generated, no
/// harness of the runtime measured anything, no hook driver of the runtime built, and the blocker
/// is not recorded. A run that cannot build its harness measured nothing, so its findings are not
/// closed `no_harness`, `not_exercised` or `time_budget` while the budget has room; the build
/// step is the way on and `build_fails` on `intake.workload` the way out.
fn failed_build_unrun(view: &RunView, runtime: &str) -> Option<HarnessId> {
    let run_dir = view.run_dir.as_deref()?;
    let any_ran = harness_ids(run_dir).into_iter().any(|(_, id)| {
        crate::harness::HarnessManifest::load(run_dir, &id)
            .is_ok_and(|m| m.runtime.as_str() == runtime)
            && harness_ran(view, run_dir, &id)
    });
    if any_ran {
        return None;
    }
    let id = build_failed_harness(view, runtime)?;
    (last_attempt_is_build_failure(run_dir, &id)
        && generated_at(view, &id).is_some()
        && !blocker_recorded(view, &id, runtime))
    .then_some(id)
}

/// The fix of an open finding whose default close the harness rules would refuse: the step
/// that clears the rule (run the harness, fix its build, or make one) instead of a close the
/// ledger would turn down. `None` when the close would be accepted: the reason is one the rules
/// leave alone (`reason` is the one the evidence supports), the run has no directory, no harness is
/// owed, or the budget is no longer over the floor. `cache` holds the answer per runtime and
/// `only` the runtime fallback of [`finding_runtime_with`], both for one pass over the findings.
pub fn open_finding_step(
    view: &RunView,
    f: &Finding,
    reason: UnresolvedReason,
    cache: &mut BTreeMap<String, Option<String>>,
    only: &mut Option<Option<String>>,
    loops: &BTreeMap<String, String>,
) -> Option<String> {
    if !closes_without_exercise(reason) || view.run_dir.is_none() {
        return None;
    }
    // A worker's finding is judged against that worker's own deadline too.
    if let Some(w) = f.id.prefix()
        && view.state.worker(w).is_some()
        && budget_over_floor(&view.state, Some(w)).is_none()
    {
        return None;
    }
    let rt = finding_runtime_with(view, f, only)?;
    cache
        .entry(rt.clone())
        .or_insert_with(|| {
            harness_not_run(view, &rt, None)
                .map(|u| u.fix(&view.state.run_id))
                .or_else(|| {
                    harness_not_generated(view, &rt, None)
                        .map(|n| n.fix_with(loops.get(&rt).map(String::as_str)))
                })
        })
        .clone()
}

/// The runtime of a finding for the rule: [`worker_key`], else the only runtime that has a
/// harness.
pub fn finding_runtime(view: &RunView, f: &Finding) -> Option<String> {
    finding_runtime_with(view, f, &mut None)
}

/// [`finding_runtime`] with the only-runtime-that-has-a-harness fallback computed once per
/// caller: `only` holds it after the first use (`Some(None)`: there is no single runtime).
pub fn finding_runtime_with(
    view: &RunView,
    f: &Finding,
    only: &mut Option<Option<String>>,
) -> Option<String> {
    let empty;
    let cov = match &view.coverage {
        Some(c) => c,
        None => {
            empty = CoverageManifest::new(None);
            &empty
        }
    };
    worker_key(view, cov, f).or_else(|| {
        only.get_or_insert_with(|| {
            let run_dir = view.run_dir.as_deref()?;
            let mut rts: BTreeSet<String> = BTreeSet::new();
            for (_, id) in harness_ids(run_dir) {
                if let Ok(m) = crate::harness::HarnessManifest::load(run_dir, &id) {
                    rts.insert(m.runtime.as_str().to_owned());
                }
            }
            (rts.len() == 1).then(|| rts.into_iter().next()).flatten()
        })
        .clone()
    })
}

/// One missing item per unrun harness that has a finding closed without exercise while the
/// rule applies. `worker` limits the findings to a worker's own. The answer for a runtime
/// is computed once, not once per finding: the cost is one pass over the findings plus one
/// evaluation per runtime.
fn unrun_harness_items(view: &RunView, worker: Option<&str>, out: &mut Out) {
    let mut only: Option<Option<String>> = None;
    let mut by_runtime: BTreeMap<String, Option<UnrunHarness>> = BTreeMap::new();
    let mut counts: BTreeMap<HarnessId, (UnrunHarness, usize)> = BTreeMap::new();
    for f in view.ledger.findings() {
        let closed = matches!(
            f.state,
            FindingState::Unresolved | FindingState::SuspectedStaticOnly
        ) && f.reason.is_some_and(closes_without_exercise);
        if !closed {
            continue;
        }
        if let Some(w) = worker
            && f.id.prefix() != Some(w)
        {
            continue;
        }
        let Some(rt) = finding_runtime_with(view, f, &mut only) else {
            continue;
        };
        let unrun = by_runtime
            .entry(rt.clone())
            .or_insert_with(|| harness_not_run(view, &rt, worker));
        if let Some(u) = unrun {
            counts.entry(u.id.clone()).or_insert((u.clone(), 0)).1 += 1;
        }
    }
    let mut items: Vec<_> = counts.into_values().collect();
    items.sort_by_key(|(u, _)| crate::series::numbered('H', &u.id));
    for (u, n) in items {
        out.add(
            "harness_not_run",
            u.id.clone(),
            format!(
                "harness {} ({}) {}, {n} finding(s) are closed with no_harness, not_exercised or time_budget, and {} of {} budget minutes remain",
                u.id, u.runtime, u.state(), u.minutes_left, u.minutes_total
            ),
            u.fix(&view.state.run_id),
        );
    }
}

// ------------------------------------------------- no harness, unspent budget

/// A runtime whose entry points were discovered and for which no harness was ever
/// generated, while the budget has room to make one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoHarness {
    /// Its runtime (`jvm`).
    pub runtime: String,
    /// Discovered entry points that are not marked not exercisable.
    pub entry_points: usize,
    /// Whole minutes of budget left (the nearest of the run's and the worker's deadline).
    pub minutes_left: u64,
    /// Whole minutes of the run's budget.
    pub minutes_total: u64,
    /// True when `dla harness gen --lang <runtime>` would refuse for lack of a workload
    /// with an iteration argument, so the way to a harness is a driver.
    pub needs_driver: bool,
}

impl NoHarness {
    /// The command that clears the rule, for a refusal or a missing item: the same step
    /// the report's coverage warning gives for a run with no harness.
    pub fn fix(&self) -> String {
        self.fix_with(None)
    }

    /// [`NoHarness::fix`] with the step that makes the harness replaced by `loop_first`
    /// while the Python test loop is the queue's first step: the text of the queue item,
    /// which starts with the loop and then names the driver batch. The sentence about
    /// recording the blocker stays.
    pub fn fix_with(&self, loop_first: Option<&str>) -> String {
        let rt = &self.runtime;
        let make = if let Some(first) = loop_first {
            first.to_owned()
        } else if self.needs_driver {
            make_driver_step(rt)
        } else {
            format!("dla harness gen --lang {rt}, then dla harness run <H>")
        };
        format!(
            "{make}. If no harness can be made, close the finding with the reason that names the blocker (build_fails, tool_missing, privilege_declined; env_unavailable only after a run of a harness that declared it failed), or record it once: dla ledger resolve intake.workload --status unresolved --reason <env_unavailable|tool_missing|build_fails|privilege_declined> --remedy \"<what blocks the harness>\" --runtime {rt} (that closes the queue of {rt} only). If only the user can unblock it (services, credentials, data), ask the user before closing the run."
        )
    }
}

/// True when `intake.workload` was ever answered `unresolved` with a remedy and a reason
/// that `blocker_only` accepts: a blocker reason (`env_unavailable`, `tool_missing`,
/// `build_fails`, `privilege_declined`), or any reason when `blocker_only` is false,
/// except `time_budget` while more than the shared floor of the budget is left (the
/// answer must not be the early stop the rule exists to close). Only an answer that names
/// `runtime`, or names none, counts.
pub(crate) fn workload_unresolved(view: &RunView, blocker_only: bool, runtime: &str) -> bool {
    workload_answer(view, blocker_only, runtime).is_some()
}

/// The first answer [`workload_unresolved`] counts, so a caller can tell whether it names
/// the runtime.
pub(crate) fn workload_answer<'a>(
    view: &'a RunView,
    blocker_only: bool,
    runtime: &str,
) -> Option<&'a crate::checklist::ChecklistAnswer> {
    let time_left = !blocker_only && budget_over_floor(&view.state, None).is_some();
    view.ledger
        .answers_in_order()
        .into_iter()
        .map(|(_, a)| a)
        .find(|a| {
            a.item == "intake.workload"
                && answer_covers(a, runtime)
                && a.status == AnswerStatus::Unresolved
                && a.reason.is_some_and(|r| {
                    if blocker_only {
                        is_blocker_reason(r)
                    } else {
                        !(time_left && r == UnresolvedReason::TimeBudget)
                    }
                })
                && a.remedy.as_deref().is_some_and(|r| !r.trim().is_empty())
        })
}

/// True when the run has a harness directory of `runtime` with a manifest, generated by
/// `dla harness gen` or cloned by `dla intervene`.
fn runtime_has_harness(run_dir: &Path, runtime: &str) -> bool {
    harness_ids(run_dir).into_iter().any(|(_, id)| {
        crate::harness::HarnessManifest::load(run_dir, &id)
            .is_ok_and(|m| m.runtime.as_str() == runtime)
    })
}

/// True when harness `h` of `runtime` is a test loop (a JUnit repeat or a pytest loop: its
/// manifest says the harness runs the project's own tests and has no DLA-HOOK bodies to fill).
pub(crate) fn is_test_loop_harness(run_dir: &Path, runtime: &str, h: &str) -> bool {
    crate::harness::HarnessManifest::load(run_dir, h)
        .is_ok_and(|m| m.runtime.as_str() == runtime && m.is_test_loop())
}

/// True when harness `h` is the treated clone `dla intervene` made: it keeps its source's
/// mode and tools, but its code is an edit, not a driver to fill. The clone carries a marker
/// file from the moment it is made (an intervention that stops early writes no record); runs
/// made before the marker are told by the `intervention` record.
fn is_intervention_clone(view: &RunView, h: &str) -> bool {
    if view.run_dir.as_deref().is_some_and(|d| {
        crate::harness::HarnessManifest::dir_in(d, h)
            .join(crate::harness::CLONE_MARKER)
            .is_file()
    }) {
        return true;
    }
    view.ledger.evidence().any(|e| {
        e.kind == EvidenceKind::Intervention
            && e.result.get("treated_harness").and_then(|v| v.as_str()) == Some(h)
    })
}

/// The harnesses of `runtime` that are drivers with DLA-HOOK bodies to fill, oldest
/// first. A test loop is a driver too, but it has no hooks, so it is passed over, and
/// so is the edited clone of an intervention.
fn hook_drivers_in(view: &RunView, run_dir: &Path, runtime: &str) -> Vec<HarnessId> {
    harness_ids(run_dir)
        .into_iter()
        .filter(|(_, id)| {
            !is_intervention_clone(view, id)
                && crate::harness::HarnessManifest::load(run_dir, id)
                    .is_ok_and(|m| m.runtime.as_str() == runtime && m.is_hook_driver())
        })
        .map(|(_, id)| id)
        .collect()
}

/// True when the last attempt of harness `h` is a failed build.
fn last_attempt_is_build_failure(run_dir: &Path, h: &str) -> bool {
    attempt_of(run_dir, h).is_some_and(|a| {
        a.outcome == crate::harness::AttemptOutcome::Failed
            && a.reason.as_deref() == Some(UnresolvedReason::BuildFails.as_str())
    })
}

/// The newest hook driver of `runtime` that built: it ran, or its last attempt is not a
/// build failure. This is the harness whose DLA-HOOK bodies the model fills next; an older
/// driver that never built is not.
fn built_hook_driver(view: &RunView, run_dir: &Path, runtime: &str) -> Option<HarnessId> {
    hook_drivers_in(view, run_dir, runtime)
        .into_iter()
        .rev()
        .find(|h| harness_ran(view, run_dir, h) || !last_attempt_is_build_failure(run_dir, h))
}

/// The newest harness of `runtime` that was tried (it measured, or has an attempt record)
/// when that harness never measured and its last attempt is a build failure. The report
/// names it as the cause of a missing iteration when the step is about another harness; a
/// newer harness that was tried and failed another way is the latest reason, so then
/// nothing is named.
pub fn unbuilt_harness(view: &RunView, runtime: &str) -> Option<HarnessId> {
    let run_dir = view.run_dir.as_deref()?;
    let (_, id) = harness_ids(run_dir).into_iter().rev().find(|(_, id)| {
        crate::harness::HarnessManifest::load(run_dir, id)
            .is_ok_and(|m| m.runtime.as_str() == runtime)
            && (harness_ran(view, run_dir, id) || attempt_of(run_dir, id).is_some())
    })?;
    (!harness_ran(view, run_dir, &id) && last_attempt_is_build_failure(run_dir, &id)).then_some(id)
}

/// The harness whose build failure `open_harness_step` gives as the step, when it does:
/// no harness is waiting to be run, nothing blocks, and `build_failed_harness` has one.
pub fn build_step_harness(view: &RunView, runtime: &str) -> Option<HarnessId> {
    let run_dir = view.run_dir.as_deref()?;
    if unrun_harness(view, runtime).is_some()
        || workload_blocker(view, runtime).is_some()
        || !runtime_has_harness(run_dir, runtime)
    {
        return None;
    }
    build_failed_harness(view, runtime)
}

/// The harness of `runtime` whose build failure is the step to take: no hook driver of the
/// runtime has built (one that did is the harness to fill, whatever failed around it), and
/// either a harness whose last attempt failed to build and which was generated after every
/// harness that ran (making another driver would only meet the same build), or a hook
/// driver that never built (filling its hooks would meet the same error). A build failure of
/// an older harness, passed over by a later one that ran, is not what stops measuring.
pub fn build_failed_harness(view: &RunView, runtime: &str) -> Option<HarnessId> {
    let run_dir = view.run_dir.as_deref()?;
    if built_hook_driver(view, run_dir, runtime).is_some() {
        return None;
    }
    let mut last_ran = 0;
    let mut failed: Option<(u32, HarnessId)> = None;
    for (n, id) in harness_ids(run_dir) {
        let Ok(m) = crate::harness::HarnessManifest::load(run_dir, &id) else {
            continue;
        };
        if m.runtime.as_str() != runtime {
            continue;
        }
        if harness_ran(view, run_dir, &id) {
            last_ran = last_ran.max(n);
        } else if last_attempt_is_build_failure(run_dir, &id) {
            failed = Some((n, id));
        }
    }
    failed
        .filter(|(n, _)| *n > last_ran)
        .map(|(_, id)| id)
        .or_else(|| hook_drivers_in(view, run_dir, runtime).pop())
}

/// The command that makes a driver of `runtime` and what to do with it.
fn make_driver_step(runtime: &str) -> String {
    format!(
        "dla harness gen --lang {runtime} --driver, fill the DLA-HOOK bodies of the harness it prints so the driver calls the entry points, then dla harness run <the harness it prints>"
    )
}

/// How to get a driver of `runtime` whose DLA-HOOK bodies call an entry point: fill the
/// hooks of the driver harness the run has, or make one (`dla harness gen` always makes a
/// new harness, so the step names the one it prints, never the command harness that
/// produced the zero). A harness whose build failed gets its build fixed first, and a run
/// whose only harness is a JUnit repeat (no hooks) is told to make a hook driver.
fn driver_step(view: &RunView, runtime: &str) -> String {
    let dir = view.run_dir.as_deref();
    let build_step = |h: &HarnessId| {
        format!(
            "harness {h} did not build (its attempt record says build_fails): fix the build error that `dla harness run {h}` prints, then run it again, or record the blocker with dla ledger resolve intake.workload --status unresolved --reason build_fails --remedy \"<what breaks the build>\" --runtime {runtime}"
        )
    };
    if let Some(h) = build_failed_harness(view, runtime) {
        return build_step(&h);
    }
    if let Some(h) = dir.and_then(|d| built_hook_driver(view, d, runtime)) {
        return format!(
            "fill the DLA-HOOK bodies of {h} so its driver calls the entry points, then dla harness run {h}"
        );
    }
    // The tests' own count is only the answer when a test loop ran and no other
    // harness of the runtime did.
    let junit_only = dir.is_some_and(|d| {
        let ran: Vec<HarnessId> = harness_ids(d)
            .into_iter()
            .map(|(_, id)| id)
            .filter(|id| {
                crate::harness::HarnessManifest::load(d, id)
                    .is_ok_and(|m| m.runtime.as_str() == runtime)
                    && harness_ran(view, d, id)
            })
            .collect();
        !ran.is_empty() && ran.iter().all(|id| is_test_loop_harness(d, runtime, id))
    });
    if junit_only && let Some(w) = view.coverage.as_ref().and_then(|c| c.workers.get(runtime)) {
        return format!(
            "the project's tests reach {} of {} entry points; make a hook driver with {}",
            w.entry_points.exercised.len(),
            w.entry_points.discovered.len(),
            make_driver_step(runtime)
        );
    }
    make_driver_step(runtime)
}

/// The runtime for the rule "no harness generated" when its precondition holds: the run
/// is going, more than the shared floor of budget is left, entry points of `runtime` were
/// discovered (one marked not exercisable does not count, unless the mark is `no_harness`), no
/// harness of the runtime exists, and `intake.workload` carries no blocker. `None` for a
/// view without a run directory. `worker` is the worker whose deadline also counts.
pub fn harness_not_generated(
    view: &RunView,
    runtime: &str,
    worker: Option<&str>,
) -> Option<NoHarness> {
    let run_dir = view.run_dir.as_deref()?;
    let (minutes_left, minutes_total) = budget_over_floor(&view.state, worker)?;
    let w = view.coverage.as_ref()?.workers.get(runtime)?;
    let ep = &w.entry_points;
    let entry_points = ep
        .discovered
        .iter()
        .filter(|e| {
            // `no_harness` is what discovery writes for an entry point no test or main
            // workload names: exactly what a driver harness would reach.
            !ep.not_exercisable
                .iter()
                .any(|n| &n.entry == *e && n.reason != "no_harness")
        })
        .count();
    if entry_points == 0
        || runtime_has_harness(run_dir, runtime)
        || workload_unresolved(view, true, runtime)
    {
        return None;
    }
    Some(NoHarness {
        runtime: runtime.to_owned(),
        entry_points,
        minutes_left,
        minutes_total,
        needs_driver: gen_needs_driver(view, runtime),
    })
}

/// What opens the way to measuring a runtime: a step to take, or the blocker the run
/// recorded that says no step can be taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessStep {
    /// The command (or commands) to run next.
    Do(String),
    /// The blocker recorded on `intake.workload`: its reason and remedy.
    Blocked(String),
}

/// The latest blocker recorded on `intake.workload` (a reason that says the environment,
/// a tool, the build or the user's consent stops measuring) for `runtime` or for none, as
/// `reason: remedy` (`reason for <runtime>: remedy` when the answer names the runtime).
fn workload_blocker(view: &RunView, runtime: &str) -> Option<String> {
    view.ledger
        .answers_in_order()
        .into_iter()
        .rev()
        .find_map(|(_, a)| {
            if a.item == "intake.workload"
                && answer_covers(a, runtime)
                && a.status == AnswerStatus::Unresolved
                && a.reason.is_some_and(is_blocker_reason)
            {
                let remedy = a
                    .remedy
                    .as_deref()
                    .map(str::trim)
                    .filter(|r| !r.is_empty())?;
                let reason = a.reason?.as_str();
                Some(match &a.runtime {
                    Some(rt) => format!("{reason} for {rt}: {remedy}"),
                    None => format!("{reason}: {remedy}"),
                })
            } else {
                None
            }
        })
}

/// True when `dla harness gen --lang <runtime>` (no `--driver`) would refuse for lack of a
/// workload: the run has no main or script workload of the runtime with an iteration
/// argument. A run with no discovery result counts as having none.
fn gen_needs_driver(view: &RunView, runtime: &str) -> bool {
    use crate::workload::{WorkloadKind, WorkloadReport};
    let Some(dir) = view.run_dir.as_deref() else {
        return true;
    };
    let Ok(files) = std::fs::read_dir(dir.join("workload")) else {
        return true;
    };
    !files.flatten().any(|f| {
        let path = f.path();
        path.extension().is_some_and(|e| e == "json")
            && std::fs::read_to_string(&path)
                .ok()
                .and_then(|t| serde_json::from_str::<WorkloadReport>(&t).ok())
                .is_some_and(|r| {
                    r.workloads.iter().any(|w| {
                        w.runtime.as_str() == runtime
                            && matches!(w.kind, WorkloadKind::Main | WorkloadKind::Script)
                            && w.iteration_arg.is_some()
                    })
                })
    })
}

/// The step that opens the way to measuring `runtime`: run the harness that was generated
/// and never run; when `intake.workload` records a blocker, say so instead; fix the build
/// of one that did not build; fill the driver's hooks of one that ran without reaching an
/// entry point (or only a few); generate a harness when there is none, the way `dla
/// harness gen` would take it (a driver when it refuses for lack of a workload). Pure of
/// the clock and of the budget; used by the report's coverage warning.
pub fn open_harness_step(view: &RunView, runtime: &str) -> HarnessStep {
    if let Some(h) = unrun_harness(view, runtime) {
        return HarnessStep::Do(format!("dla harness run {h}"));
    }
    if let Some(b) = workload_blocker(view, runtime) {
        return HarnessStep::Blocked(b);
    }
    let any = view
        .run_dir
        .as_deref()
        .is_some_and(|d| runtime_has_harness(d, runtime));
    HarnessStep::Do(if any {
        driver_step(view, runtime)
    } else if gen_needs_driver(view, runtime) {
        make_driver_step(runtime)
    } else {
        format!("dla harness gen --lang {runtime}")
    })
}

/// How many harnesses `dla harness gen` generated for the run and how many of them
/// measured something (`dla run status`): the numbers behind "a harness was never run".
pub fn harness_counts(view: &RunView) -> (usize, usize) {
    let Some(run_dir) = view.run_dir.as_deref() else {
        return (0, 0);
    };
    let generated: Vec<HarnessId> = harness_ids(run_dir)
        .into_iter()
        .filter_map(|(_, id)| {
            crate::harness::HarnessManifest::load(run_dir, &id).ok()?;
            generated_at(view, &id).map(|_| id)
        })
        .collect();
    let ran = generated
        .iter()
        .filter(|id| harness_ran(view, run_dir, id))
        .count();
    (generated.len(), ran)
}

/// Text every blind spot carries when a runtime cannot say which entry points ran
/// (the allocator shim of Rust and native).
pub const EXERCISED_UNMEASURED: &str = "which entry points ran";

/// True when `exercised` means something for `runtime`: Rust and native never record
/// calls, and a runtime whose coverage carries the blind spot above could not either.
/// Then "0 exercised" is a limit of the measurement, not a finding about the driver.
/// (A Python without `sys.monitoring` records the same blind spot, so its coverage is not
/// judged either.)
pub fn exercised_is_measured(cov: &crate::coverage::CoverageManifest, runtime: &str) -> bool {
    !matches!(runtime, "rust" | "native")
        && !cov
            .blind_spots
            .iter()
            .any(|b| b.runtime == runtime && b.text.contains(EXERCISED_UNMEASURED))
}

/// `coverage_contradiction`: a runtime that ran iterations, has discovered entry points
/// and exercised none of them. The driver never called the code under test, or the
/// match between entry points and what ran is blind; either way "0 of N exercised" after
/// a run is not a result. Cleared by a driver that reaches an entry point, or by
/// `intake.workload` answered `unresolved` with a remedy that says why it cannot.
fn coverage_contradiction_items(view: &RunView, out: &mut Out) {
    let Some(cov) = &view.coverage else {
        return;
    };
    for (rt, w) in &cov.workers {
        if !exercised_is_measured(cov, rt) {
            continue;
        }
        let iterations = w.iterations.unwrap_or(0);
        let discovered = w.entry_points.discovered.len();
        if iterations == 0 || discovered == 0 || !w.entry_points.exercised.is_empty() {
            continue;
        }
        if workload_unresolved(view, false, rt) {
            continue;
        }
        let loaded = match w.project_classes {
            Some(1) => ", 1 project class loaded".to_owned(),
            Some(n) if n > 1 => format!(", {n} project classes loaded"),
            _ => String::new(),
        };
        out.add(
            "coverage_contradiction",
            rt.clone(),
            format!(
                "{rt}: {iterations} iteration(s) ran and 0 of {discovered} entry points were exercised{loaded}: the driver did not call the code under test, so the run says nothing about the entry points"
            ),
            format!(
                "{}. If the driver cannot reach them, record why: dla ledger resolve intake.workload --status unresolved --reason {} --remedy \"<why no entry point can be called>\" --runtime {rt} (that closes the queue of {rt} only)",
                driver_step(view, rt),
                // While the runtime's queue is open only a blocker closes it.
                if crate::queue::open_queue(view, rt, None).is_some() {
                    "<env_unavailable|tool_missing|build_fails|privilege_declined>"
                } else {
                    "not_exercised"
                }
            ),
        );
    }
}

/// `budget_left_unrevisited`: more than the shared floor of the budget is left while
/// findings are closed in a way the remaining time could still change. Two shapes:
/// findings closed `time_budget` although no command of the core was refused with nothing
/// smaller that fits since they were added, and findings closed without exercise in a runtime
/// that has discovered entry points and no harness at all. Cleared by measuring (the fix names
/// the command) or by the blocker on `intake.workload` (a closed finding cannot be closed
/// again, only tested).
fn budget_left_unrevisited_items(view: &RunView, out: &mut Out) {
    let Some(run_dir) = view.run_dir.as_deref() else {
        return;
    };
    let Some((left, total)) = budget_over_floor(&view.state, None) else {
        return;
    };
    let mut only: Option<Option<String>> = None;
    let mut by_runtime: BTreeMap<String, Option<NoHarness>> = BTreeMap::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut early: Vec<(&Finding, Option<String>)> = Vec::new();
    for f in view.ledger.findings() {
        let closed = matches!(
            f.state,
            FindingState::Unresolved | FindingState::SuspectedStaticOnly
        );
        if !closed || view.ledger.merged_into(&f.id).is_some() {
            continue;
        }
        let Some(reason) = f.reason else {
            continue;
        };
        let rt = finding_runtime_with(view, f, &mut only);
        // A blocker recorded on the workload item for the runtime says nothing more can be
        // measured there.
        // A finding of no known runtime is excused only by an answer that names none.
        if workload_unresolved(view, true, rt.as_deref().unwrap_or("")) {
            continue;
        }
        if reason == UnresolvedReason::TimeBudget {
            let since = view
                .ledger
                .finding_added_at(&f.id)
                .unwrap_or(chrono::DateTime::<chrono::Utc>::MIN_UTC);
            if !crate::toolctx::nothing_fits_since(run_dir, None, since) {
                early.push((f, rt));
                continue;
            }
        }
        if !closes_without_exercise(reason) {
            continue;
        }
        let Some(rt) = rt else {
            continue;
        };
        if by_runtime
            .entry(rt.clone())
            .or_insert_with(|| harness_not_generated(view, &rt, None))
            .is_some()
        {
            *counts.entry(rt).or_default() += 1;
        }
    }
    if let Some((first, first_rt)) = early.first() {
        let n = early.len();
        let first_rt = first_rt.as_deref().unwrap_or("<runtime of the finding>");
        out.add(
            "budget_left_unrevisited",
            first.id.to_string(),
            format!(
                "{n} finding(s) are closed with time_budget (first {}) although {left} of {total} budget minutes remain and no command of the core was refused with nothing smaller that fits since they were added",
                first.id
            ),
            format!(
                "measure it with the command its remedy names (dla run status lists the revisit items); dla ledger test {} --evidence <harness evidence id> puts it back under test. If nothing can be measured, record why: dla ledger resolve intake.workload --status unresolved --reason <env_unavailable|tool_missing|build_fails|privilege_declined> --remedy \"<what blocks it>\" --runtime {first_rt} (that closes the queue of {first_rt} only)",
                first.id
            ),
        );
    }
    for (rt, n) in counts {
        let Some(Some(u)) = by_runtime.get(&rt) else {
            continue;
        };
        out.add(
            "budget_left_unrevisited",
            rt.clone(),
            format!(
                "{n} finding(s) of {rt} are closed without exercise, its {} discovered entry point(s) have no harness, and {} of {} budget minutes remain",
                u.entry_points, u.minutes_left, u.minutes_total
            ),
            u.fix(),
        );
    }
}

// ------------------------------------------------------------------- worker

/// The gate for one worker's slice: its own findings and open items are dispositioned,
/// the backends it ran account for their hits, and for the final target its slice is done.
fn worker_missing(view: &RunView, target: GateTarget, w: &str) -> Vec<Missing> {
    let mut out = Out(Vec::new());
    let mine = |id: &str| id.split_once('/').is_some_and(|(p, _)| p == w);
    if target == GateTarget::Final {
        for q in crate::queue::queues(view, Some(w))
            .iter()
            .filter(|q| q.open())
        {
            out.0.push(from_blocking(crate::view::queue_item(q)));
        }
    }
    for b in crate::view::status_for(view, Some(w)).blocking {
        let keep = match b.kind {
            BlockingKind::Finding | BlockingKind::OpenItem => mine(&b.id),
            BlockingKind::Trigger => target == GateTarget::Final && mine(&b.id),
            BlockingKind::ChecklistItem
            | BlockingKind::Integrity
            | BlockingKind::Queue
            | BlockingKind::Growth
            | BlockingKind::ToolFailed => false,
            BlockingKind::Run => true,
        };
        if keep {
            out.0.push(from_blocking(b));
        }
    }
    // Time budget: the worker's own deadline and the run's.
    let now = crate::state::now_utc();
    let deadline = view
        .state
        .worker(w)
        .map(|e| (format!("worker {w}"), e.deadline));
    for (who, at) in deadline
        .into_iter()
        .chain([("run".to_owned(), view.state.budget.deadline)])
    {
        if now > at {
            out.add(
                "run",
                view.state.run_id.clone(),
                format!(
                    "the {who} time budget is spent (deadline {}); no new stage may start",
                    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                ),
                format!(
                    "dla --worker {w} ledger resolve <F> --as unresolved --reason time_budget --remedy \"<text>\", then dla --worker {w} ledger done"
                ),
            );
            break;
        }
    }
    let runtime = view.state.worker(w).map_or(w, |e| e.runtime.as_str());
    for a in accounting(view).into_iter().filter(|a| a.worker == runtime) {
        if a.hits > a.enumerated {
            out.add(
                "accounting",
                format!("{}/{}", a.worker, a.backend),
                format!(
                    "backend {} reported {} hit(s) and the ledger accounts for {}",
                    a.backend, a.hits, a.enumerated
                ),
                format!("dla --worker {w} sweep --lang {}", a.worker),
            );
        }
    }
    if target == GateTarget::Final {
        unrun_harness_items(view, Some(w), &mut out);
        let done = view.slices.iter().any(|s| s.worker == w && s.done)
            || view.ledger.slice_info(w).is_some_and(|s| s.done.is_some());
        if !done {
            out.add(
                "slice",
                w.to_owned(),
                format!("worker {w} has not ended its slice"),
                format!("dla --worker {w} ledger done"),
            );
        }
    }
    out.0
}

#[cfg(test)]
mod in_run_column_tests {
    use super::*;
    use crate::{
        coverage::{CoverageManifest, ResidualRow},
        finding::Region,
        series::{ColumnKind, Unit},
    };

    fn trend_of(name: &str) -> ColumnTrend {
        ColumnTrend {
            name: name.to_owned(),
            unit: Unit::Bytes,
            kind: ColumnKind::Gauge,
            region: crate::series::column_meta(name).region,
            site: None,
            finding: None,
            candidates: vec![],
            n: 8,
            mk: None,
            sen: None,
            halves: None,
            every_delta: None,
            noise: 1.0,
            rise: 1e5,
            shape: TrendShape::Steady,
            gate: GateVerdict::Pass,
            gate_failed: vec![],
            gate_note: None,
            resized: false,
        }
    }

    fn row(region: Region, residual: f64) -> ResidualRow {
        ResidualRow {
            series: Some("S1".to_owned()),
            region,
            total_slope: 10.0,
            attributed_slope: 10.0 - residual,
            residual,
            unit: "bytes/n".into(),
            threshold: 2.5,
            open_item: None,
            listed: None,
        }
    }

    #[test]
    fn a_go_in_run_column_is_a_whole_process_heap_column_judged_by_the_heap_residual_row() {
        assert!(is_whole_process("go.heap_live.in_run"));
        assert!(is_whole_process("go.heap_objects.in_run"));
        assert!(is_whole_process("dotnet.heap_used.in_run"));
        let mut cov = CoverageManifest::new(None);
        cov.residual = vec![row(Region::Heap, 1.0), row(Region::NonHeap, 9.0)];
        let rows = column_rows(&cov, "S1", &trend_of("go.heap_live.in_run"));
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].region, Region::Heap);
        // A column of no known region (the default arm) would be judged against every row.
        assert_eq!(column_rows(&cov, "S1", &trend_of("zz.unknown")).len(), 2);
    }

    fn view_with_series(n: u32, with_row: &[&str]) -> RunView {
        let mut cov = CoverageManifest::new(None);
        cov.residual = with_row
            .iter()
            .map(|s| ResidualRow {
                series: Some((*s).to_owned()),
                ..row(Region::Heap, 1.0)
            })
            .collect();
        let state =
            crate::state::RunState::init("/p", None, 3600, None, crate::state::now_utc()).unwrap();
        let mut view = RunView::new(state, crate::Ledger::from_text("").unwrap(), Some(cov));
        view.trends = (1..=n)
            .map(|i| TrendReport {
                schema_version: 1,
                id: format!("T{i}"),
                series: format!("S{i}"),
                thresholds: dla_stats::GateThresholds::default(),
                columns: vec![trend_of("os.rss")],
                targets: vec![],
            })
            .collect();
        view
    }

    #[test]
    fn more_than_three_series_without_a_residual_row_name_the_one_command() {
        let col = trend_of("os.rss");
        let view = view_with_series(5, &[]);
        let fix = residual_fix(&view, "S2", &col);
        assert!(fix.starts_with("dla gap --residual --all"), "{fix}");
        assert!(fix.contains("5 series"), "{fix}");
        // Three or fewer: the command of the series; rows already written do not count.
        let view = view_with_series(3, &[]);
        assert!(residual_fix(&view, "S2", &col).starts_with("dla gap S2 --residual"));
        let view = view_with_series(6, &["S1", "S2", "S3"]);
        let fix = residual_fix(&view, "S4", &col);
        assert!(fix.starts_with("dla gap S4 --residual"), "{fix}");
    }

    #[test]
    fn released_bytes_and_cumulative_times_are_not_listed_as_not_flat() {
        let col = |name: &str, unit: &str| -> ColumnTrend {
            serde_json::from_value(serde_json::json!({
                "name": name, "unit": unit, "kind": "gauge", "region": "process",
                "n": 8, "noise": 0.0, "rise": 100.0, "shape": "steady", "gate": "pass"
            }))
            .unwrap()
        };
        assert!(non_flat(&col("go.heap_live", "bytes")));
        assert!(!non_flat(&col("go.released", "bytes")));
        assert!(!non_flat(&col("go.released.pre_gc", "bytes")));
        assert!(!non_flat(&col("jvm.jit_seconds", "seconds")));
    }

    #[test]
    fn the_make_a_driver_step_gives_way_to_the_loop_text_and_keeps_the_blocker_sentence() {
        let n = NoHarness {
            runtime: "python".into(),
            entry_points: 3,
            minutes_left: 50,
            minutes_total: 60,
            needs_driver: true,
        };
        let plain = n.fix();
        assert_eq!(plain, n.fix_with(None));
        assert!(
            plain.starts_with("dla harness gen --lang python --driver, fill the DLA-HOOK"),
            "{plain}"
        );
        let first = "dla harness gen --lang python --pytest, dla harness run <H>, dla trend S<n>";
        let with = n.fix_with(Some(first));
        assert!(
            with.starts_with(&format!("{first}. If no harness can be made, ")),
            "{with}"
        );
        assert!(!with.contains("--driver, fill"), "{with}");
        // Everything after the step is the same text.
        let tail = |t: &str| t.split_once(". If no harness").unwrap().1.to_owned();
        assert_eq!(tail(&plain), tail(&with));
    }

    // The finding may be closed with a blocker reason when no harness can be made, but
    // `env_unavailable` on a finding is accepted only after a failed run of its harness: the
    // text must not list it with the reasons that are never refused. The workload route stays.
    #[test]
    fn the_no_harness_text_offers_env_unavailable_on_a_finding_only_after_a_failed_run() {
        let n = NoHarness {
            runtime: "python".into(),
            entry_points: 3,
            minutes_left: 50,
            minutes_total: 60,
            needs_driver: true,
        };
        let text = n.fix();
        assert!(
            text.contains("(build_fails, tool_missing, privilege_declined; env_unavailable only after a run of a harness that declared it failed)")
                && !text.contains("(build_fails, env_unavailable,"),
            "{text}"
        );
        assert!(
            text.contains("--reason <env_unavailable|tool_missing|build_fails|privilege_declined>")
                && text.contains("--runtime python (that closes the queue of python only)"),
            "{text}"
        );
    }
}

#[cfg(test)]
mod holder_chain_tests {
    use super::*;
    use crate::{
        Ledger, NewFinding, Origin,
        evidence::{Authority, EvidenceCoverage, NewEvidence, Source, Tool},
    };

    /// A run with a Python harness series S1 whose trend has the non-flat site columns
    /// `py.blocks@a.py:1` and `py.blocks@a.py:2`, a retention record of authority `authority`
    /// whose holder `static:pkg.m._reg` holds both lines, and the findings `findings` as
    /// `(owner, site, sibling_of_first)`.
    fn scene(
        authority: Authority,
        findings: &[(&str, &str, bool)],
    ) -> (tempfile::TempDir, RunView) {
        let dir = tempfile::tempdir().unwrap();
        let mut l = Ledger::create(dir.path()).unwrap();
        let mut add = |kind: EvidenceKind, authority: Authority, result: serde_json::Value| {
            // The holder chains are the capture of harness H1 (a harness with growing lines and no
            // retention record gets a capture item instead of one item per line).
            let retention = kind == EvidenceKind::RetentionPath;
            l.add_evidence(NewEvidence {
                source: if retention {
                    Source::Artifact {
                        path: "harness/H1/out/p1/capture/1/py-1.retain.json".into(),
                        sha256: "0".into(),
                    }
                } else {
                    Source::Repo {
                        commit: "c".into(),
                        path: None,
                    }
                },
                tool: Tool {
                    name: if retention { "dla-py-retain" } else { "t" }.into(),
                    version: "1".into(),
                },
                authority,
                kind,
                result,
                raw: None,
                coverage: EvidenceCoverage::default(),
                limitations: vec![],
                unknowns: vec![],
            })
            .unwrap();
        };
        add(
            EvidenceKind::StaticHit,
            Authority::Static,
            serde_json::json!({}),
        );
        add(
            EvidenceKind::RetentionPath,
            authority,
            serde_json::json!({"holders": [
                {"key": "static:pkg.m._reg", "types": ["frame", "traceback"],
                 "sites": [{"site": "a.py:1"}, {"site": "a.py:2"}]},
                {"key": "stack:w@a.py:9", "sites": [{"site": "a.py:5"}]}
            ]}),
        );
        for (owner, site, sibling) in findings {
            let mut nf = NewFinding::new(
                Origin::parse(if *sibling { "hypothesis" } else { "census" }).unwrap(),
                vec![crate::EvidenceId::new(1)],
            );
            if !owner.is_empty() {
                nf.owner = Some((*owner).into());
            }
            nf.site = Some((*site).into());
            if *sibling {
                nf.sibling_of = Some(FindingId::new(1));
                nf.hypothesis = Some("N-WARM: warm-up".into());
                nf.refute_if = Some(crate::grown::REFUTE_IF.into());
            }
            l.add_finding(nf).unwrap();
        }
        let state =
            crate::state::RunState::init("/p", None, 3600, None, crate::state::now_utc()).unwrap();
        let mut view = RunView::new(state, l, None);
        let col = |name: &str| -> ColumnTrend {
            serde_json::from_value(serde_json::json!({
                "name": name, "unit": "count", "kind": "counter", "region": "heap",
                "n": 8, "noise": 0.0, "rise": 100.0, "shape": "steady", "gate": "pass",
                "gate_failed": [],
            }))
            .unwrap()
        };
        view.trends = vec![TrendReport {
            schema_version: 1,
            id: "T1".into(),
            series: "S1".into(),
            thresholds: dla_stats::GateThresholds::default(),
            columns: vec![
                col("py.blocks@a.py:1"),
                col("py.blocks@a.py:2"),
                col("py.blocks@a.py:5"),
                col("py.blocks@a.py:9"),
                col("py.type:frame.count"),
                col("py.type:traceback.count.pre_gc"),
                col("py.type:dict.count"),
            ],
            targets: vec![],
        }];
        view.series_harness.insert("S1".into(), "H1".into());
        (dir, view)
    }

    fn tied(view: &RunView, column: &str) -> Vec<String> {
        let t = &view.trends[0];
        let c = t.columns.iter().find(|c| c.name == column).unwrap();
        tied_findings(view, t, c)
            .iter()
            .map(|f| f.id.to_string())
            .collect()
    }

    #[test]
    fn the_finding_at_the_holder_accounts_for_every_line_the_holder_keeps() {
        // F1's owner is the holder; no finding is at either line.
        let (_d, v) = scene(Authority::Live, &[("pkg.m._reg", "a.py:50", false)]);
        assert_eq!(tied(&v, "py.blocks@a.py:1"), ["F1"]);
        assert_eq!(tied(&v, "py.blocks@a.py:2"), ["F1"]);
        // A line the holder does not keep, and a holder that no finding names, tie nothing.
        assert!(tied(&v, "py.blocks@a.py:9").is_empty());
        assert!(tied(&v, "py.blocks@a.py:5").is_empty());
    }

    #[test]
    fn a_finding_at_a_line_the_holder_keeps_is_tied_to_the_other_lines_too() {
        let (_d, v) = scene(Authority::Live, &[("", "a.py:2", false)]);
        assert_eq!(tied(&v, "py.blocks@a.py:1"), ["F1"]);
        // A holder with no owner in the record (a stack): the finding at its line, and nothing else.
        let (_d, v) = scene(Authority::Live, &[("other.mod.attr", "a.py:5", false)]);
        assert_eq!(tied(&v, "py.blocks@a.py:5"), ["F1"]);
        assert!(tied(&v, "py.blocks@a.py:1").is_empty());
    }

    #[test]
    fn a_record_that_names_no_finding_and_a_record_read_from_source_tie_nothing() {
        let (_d, v) = scene(Authority::Live, &[("another.owner", "a.py:77", false)]);
        for c in ["py.blocks@a.py:1", "py.blocks@a.py:2", "py.blocks@a.py:5"] {
            assert!(tied(&v, c).is_empty(), "{c}");
        }
        let (_d, v) = scene(Authority::Static, &[("pkg.m._reg", "a.py:50", false)]);
        assert!(tied(&v, "py.blocks@a.py:1").is_empty());
    }

    #[test]
    fn the_types_a_holder_keeps_are_its_own_columns_and_the_other_types_are_not() {
        let (_d, v) = scene(Authority::Live, &[("pkg.m._reg", "a.py:50", false)]);
        assert_eq!(tied(&v, "py.type:frame.count"), ["F1"]);
        assert_eq!(tied(&v, "py.type:traceback.count.pre_gc"), ["F1"]);
        // A type that is only a link in a chain is not listed, so it ties to nothing.
        assert!(tied(&v, "py.type:dict.count").is_empty());
        // No finding names the holder: nothing is tied; a sibling never ties.
        let (_d, v) = scene(Authority::Live, &[("other.owner", "a.py:77", false)]);
        assert!(tied(&v, "py.type:frame.count").is_empty());
        let (_d, v) = scene(
            Authority::Live,
            &[
                ("other.owner", "a.py:40", false),
                ("pkg.m._reg", "a.py:1", true),
            ],
        );
        assert!(tied(&v, "py.type:frame.count").is_empty());
        // The item of such a column names the finding and no add command.
        let (_d, v) = scene(Authority::Live, &[("pkg.m._reg", "a.py:50", false)]);
        let all = missing(&v, GateTarget::Final, None);
        let item = all
            .iter()
            .find(|m| m.id == "T1:py.type:frame.count")
            .unwrap_or_else(|| panic!("{all:?}"));
        assert!(
            item.fix.contains("F1") && !item.fix.contains("dla ledger add"),
            "{item:?}"
        );
    }

    #[test]
    fn a_sibling_never_ties() {
        // F1.n1 has the holder's owner and a held site and is a non-leak hypothesis.
        let (_d, v) = scene(
            Authority::Live,
            &[
                ("other.owner", "a.py:40", false),
                ("pkg.m._reg", "a.py:1", true),
            ],
        );
        assert!(
            tied(&v, "py.blocks@a.py:1").is_empty(),
            "{:?}",
            tied(&v, "py.blocks@a.py:1")
        );
        assert!(tied(&v, "py.blocks@a.py:2").is_empty());
    }

    #[test]
    fn the_item_of_a_held_line_names_the_finding_while_it_has_no_disposition() {
        let (_d, v) = scene(Authority::Live, &[("pkg.m._reg", "a.py:50", false)]);
        let all = missing(&v, GateTarget::Final, None);
        let item = all
            .iter()
            .find(|m| m.id == "T1:py.blocks@a.py:1")
            .unwrap_or_else(|| panic!("{all:?}"));
        assert!(item.description.contains("no disposition"), "{item:?}");
        assert!(
            item.fix.contains("F1") && !item.fix.contains("dla ledger add"),
            "{item:?}"
        );
        // A line no holder keeps is tied to no finding.
        let item = all
            .iter()
            .find(|m| m.id == "T1:py.blocks@a.py:9")
            .unwrap_or_else(|| panic!("{all:?}"));
        assert!(item.description.contains("tied to no finding"), "{item:?}");
        assert!(!item.fix.contains("F1"), "{item:?}");
    }
}

#[cfg(test)]
mod measured_holder_tests {
    use super::*;
    use crate::{
        Ledger, NewFinding, Origin,
        evidence::{Authority, EvidenceCoverage, NewEvidence, Source, Tool},
    };

    /// A run with a Python harness series S1 whose trend has the non-flat site columns of
    /// `lines`, the Python holder chains `holders` as the capture record of harness H1 (none
    /// with `holders` `None`), and the findings `(owner, site)` (the first is F1).
    fn scene(
        holders: Option<serde_json::Value>,
        lines: &[&str],
        findings: &[(&str, &str)],
    ) -> RunView {
        let dir = tempfile::tempdir().unwrap();
        let mut l = Ledger::create(dir.path()).unwrap();
        let mut add = |kind: EvidenceKind, retention: bool, result: serde_json::Value| {
            l.add_evidence(NewEvidence {
                source: if retention {
                    Source::Artifact {
                        path: "harness/H1/out/p1/capture/1/py-1.retain.json".into(),
                        sha256: "0".into(),
                    }
                } else {
                    Source::Repo {
                        commit: "c".into(),
                        path: None,
                    }
                },
                tool: Tool {
                    name: if retention { "dla-py-retain" } else { "t" }.into(),
                    version: "1".into(),
                },
                authority: if retention {
                    Authority::Live
                } else {
                    Authority::Static
                },
                kind,
                result,
                raw: None,
                coverage: EvidenceCoverage::default(),
                limitations: vec![],
                unknowns: vec![],
            })
            .unwrap();
        };
        add(EvidenceKind::StaticHit, false, serde_json::json!({}));
        if let Some(h) = holders {
            add(
                EvidenceKind::RetentionPath,
                true,
                // An object is the whole result (to carry more than holders).
                if h.is_object() {
                    h
                } else {
                    serde_json::json!({ "holders": h })
                },
            );
        }
        for (owner, site) in findings {
            let mut nf = NewFinding::new(
                Origin::parse("census").unwrap(),
                vec![crate::EvidenceId::new(1)],
            );
            if !owner.is_empty() {
                nf.owner = Some((*owner).into());
            }
            nf.site = Some((*site).into());
            l.add_finding(nf).unwrap();
        }
        let state =
            crate::state::RunState::init("/p", None, 3600, None, crate::state::now_utc()).unwrap();
        let mut view = RunView::new(state, l, None);
        let col = |name: String| -> ColumnTrend {
            serde_json::from_value(serde_json::json!({
                "name": name, "unit": "count", "kind": "counter", "region": "heap",
                "n": 8, "noise": 0.0, "rise": 100.0, "shape": "steady", "gate": "pass",
                "gate_failed": [],
            }))
            .unwrap()
        };
        view.trends = vec![TrendReport {
            schema_version: 1,
            id: "T1".into(),
            series: "S1".into(),
            thresholds: dla_stats::GateThresholds::default(),
            columns: lines
                .iter()
                .map(|l| col(format!("py.blocks@{l}")))
                .collect(),
            targets: vec![],
        }];
        view.series_harness.insert("S1".into(), "H1".into());
        // The ledger's files are in a directory that goes away with `dir`; the view reads none.
        drop(dir);
        view
    }

    fn project_holder() -> serde_json::Value {
        serde_json::json!([
            {"key": "static:pkg.m._providers", "of": "project", "kept": 40, "lines": 2,
             "finding_site": "a.py:2", "sites": [{"site": "a.py:1"}, {"site": "a.py:2"}]}
        ])
    }

    fn column_ids(all: &[Missing]) -> Vec<&str> {
        all.iter()
            .filter(|m| m.kind == "trend_column")
            .map(|m| m.id.as_str())
            .collect()
    }

    #[test]
    fn a_holder_of_the_project_that_no_finding_covers_is_the_first_item_with_the_add_command() {
        let v = scene(
            Some(project_holder()),
            &["a.py:1", "a.py:2", "a.py:9"],
            &[("other.mod.attr", "z.py:3")],
        );
        for target in [GateTarget::Stage(Stage::Classify), GateTarget::Final] {
            let all = missing(&v, target, None);
            let first = &all[0];
            assert_eq!(first.kind, HOLDER_KIND, "{all:?}");
            assert_eq!(first.id, "holder:pkg.m._providers");
            assert_eq!(
                first.fix,
                "dla ledger add --origin growth-series --evidence E2 --owner pkg.m._providers --site a.py:2 --holder static/global --region heap"
            );
            // The lines it keeps have no item of their own; a line it does not keep has.
            assert_eq!(column_ids(&all)[..1], ["T1:py.blocks@a.py:9"], "{all:?}");
            assert_eq!(actions(&all).list[0].kind, HOLDER_KIND);
        }
    }

    #[test]
    fn a_finding_with_the_holders_owner_covers_it_and_every_line_it_keeps() {
        let v = scene(
            Some(project_holder()),
            &["a.py:1", "a.py:2"],
            &[("pkg.m._providers", "z.py:3")],
        );
        let all = missing(&v, GateTarget::Final, None);
        assert!(all.iter().all(|m| m.kind != HOLDER_KIND), "{all:?}");
        assert!(measured_holder_items(&v).is_empty());
        // The lines are tied to it, so their items wait for its disposition (they name it).
        for c in &v.trends[0].columns {
            assert_eq!(
                tied_findings(&v, &v.trends[0], c)
                    .iter()
                    .map(|f| f.id.to_string())
                    .collect::<Vec<_>>(),
                ["F1"]
            );
        }
        // A finding at a kept line that has no owner is not the holder's.
        let v = scene(
            Some(project_holder()),
            &["a.py:1", "a.py:2"],
            &[("", "a.py:1")],
        );
        assert_eq!(measured_holder_items(&v).len(), 1);
    }

    #[test]
    fn a_line_only_the_tests_hold_is_no_item_and_the_gate_counts_it() {
        let v = scene(
            Some(serde_json::json!([
                {"key": "static:__main__._seen", "of": "tests", "kept": 9,
                 "sites": [{"site": "a.py:1"}, {"site": "a.py:2"}]},
                {"key": "stack:w@a.py:9", "kept": 3, "sites": [{"site": "a.py:2"}]}
            ])),
            &["a.py:1", "a.py:2", "a.py:7"],
            &[],
        );
        let all = missing(&v, GateTarget::Final, None);
        assert!(all.iter().all(|m| m.kind != HOLDER_KIND), "{all:?}");
        // a.py:1 is the tests' alone and a.py:2 is held by a frame as well.
        assert_eq!(
            column_ids(&all),
            ["T1:py.blocks@a.py:2", "T1:py.blocks@a.py:7"],
            "{all:?}"
        );
        let note = v.measured_holders().tests_note().unwrap();
        assert!(note.contains("test code holds 1 growing line "), "{note}");
    }

    #[test]
    fn untied_lines_of_a_harness_with_no_retention_record_are_one_capture_item() {
        let v = scene(None, &["a.py:1", "a.py:2", "a.py:9"], &[]);
        let all = missing(&v, GateTarget::Final, None);
        let items: Vec<&Missing> = all.iter().filter(|m| m.kind == CAPTURE_KIND).collect();
        assert_eq!(items.len(), 1, "{all:?}");
        assert_eq!(items[0].id, "S1:capture");
        assert!(
            items[0]
                .description
                .starts_with("3 growing py.blocks lines")
        );
        assert!(
            items[0].fix.starts_with(
                "dla harness run H1 --mode fresh --capture alloc,heap, then the two dla summarize commands"
            ),
            "{}",
            items[0].fix
        );
        assert!(column_ids(&all).is_empty(), "{all:?}");
        assert_eq!(actions(&all).list[0].kind, CAPTURE_KIND);
        // The capture item does not refuse `harness gen --next`: only a holder item does.
        assert!(measured_holder_items(&v).is_empty());
        // With a retention record of the harness that roots none of them, the per-line items
        // are back.
        let v = scene(
            Some(serde_json::json!([{"key": "stack:w@a.py:9", "kept": 3, "sites": []}])),
            &["a.py:1", "a.py:2", "a.py:9"],
            &[],
        );
        let all = missing(&v, GateTarget::Final, None);
        assert!(all.iter().all(|m| m.kind != CAPTURE_KIND), "{all:?}");
        assert_eq!(column_ids(&all).len(), 3, "{all:?}");
    }

    #[test]
    fn a_capture_item_names_a_kill_of_a_capture_run_of_its_harness_as_the_cause() {
        use crate::series::{Axis, SeriesFile, SeriesSource, SeriesSourceKind};
        let mut v = scene(None, &["a.py:1", "a.py:2"], &[]);
        let dir = tempfile::tempdir().unwrap();
        let file = |limitations: Vec<String>| SeriesFile {
            schema_version: 1,
            id: "S1".into(),
            source: SeriesSource::new(SeriesSourceKind::Harness),
            axis: Axis::Iteration,
            warmup: 0,
            columns: vec![],
            points: vec![],
            events: vec![],
            limitations,
        };
        v.run_dir = Some(dir.path().to_path_buf());
        file(vec![]).save(dir.path()).unwrap();
        assert_eq!(capture_cause(&v, "H1"), None);
        file(vec![
            "driver d did not finish in 420 s and was killed (log x); the rounds written so far are kept".into(),
        ])
        .save(dir.path())
        .unwrap();
        let cause = capture_cause(&v, "H1").unwrap();
        assert!(
            cause.starts_with("a capture run was killed by the time limit"),
            "{cause}"
        );
        let all = missing(&v, GateTarget::Final, None);
        let item = all.iter().find(|m| m.kind == CAPTURE_KIND).unwrap();
        assert!(
            item.description
                .ends_with(&format!("has no retention record: {cause}")),
            "{}",
            item.description
        );
        assert!(
            item.fix
                .starts_with("dla harness run H1 --mode fresh --capture alloc,heap")
        );
    }

    /// A run directory with the driver of `H1` and two capture runs of it that wrote no file.
    fn run_with_two_failed_captures() -> tempfile::TempDir {
        run_with_two_captures(true)
    }

    /// Two capture runs of `H1` that were cut. With `alloc_missing` neither wrote a file; without
    /// it each wrote an allocation file and missed only the heap one (the shape of a real run).
    fn run_with_two_captures(alloc_missing: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let drv = dir.path().join("harness/H1/driver");
        std::fs::create_dir_all(&drv).unwrap();
        std::fs::write(drv.join("driver.py"), "a").unwrap();
        std::fs::write(
            dir.path().join("harness/H1/harness.json"),
            serde_json::json!({"timeout_secs": 600}).to_string(),
        )
        .unwrap();
        let digest = crate::harness::driver_digest(dir.path(), "H1").unwrap();
        for n in [1, 2] {
            let doc = serde_json::json!({
                "series": [format!("S{n}")],
                "driver_digest": digest,
                "limitations": if alloc_missing {
                    vec![
                        crate::tool_failed::capture_no_file_line("alloc"),
                        crate::tool_failed::capture_no_file_line("heap"),
                    ]
                } else {
                    vec![crate::tool_failed::capture_no_file_line("heap")]
                },
                "captures": if alloc_missing {
                    serde_json::json!([])
                } else {
                    serde_json::json!([{"kind": "alloc"}])
                },
                "exits": [{"label": "p1-fresh", "code": null}],
                "mode": "driver",
                "modes": ["fresh"],
                "partial": [],
                "timeout_secs": 600,
            });
            std::fs::write(
                dir.path().join(format!("harness/H1/run-S{n}.json")),
                doc.to_string(),
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn a_capture_the_tool_failed_at_twice_is_parked_and_stays_in_the_final_gate() {
        let dir = run_with_two_failed_captures();
        let mut v = scene(None, &["a.py:1", "a.py:2", "a.py:9"], &[]);
        v.run_dir = Some(dir.path().to_path_buf());
        // A stage check has no command to offer for it: it is not listed there.
        let all = missing(&v, GateTarget::Stage(Stage::Classify), None);
        assert!(
            all.iter()
                .all(|m| m.kind != CAPTURE_KIND && m.kind != TOOL_FAILED_KIND),
            "{all:?}"
        );
        let target = GateTarget::Final;
        let all = missing(&v, target, None);
        assert!(all.iter().all(|m| m.kind != CAPTURE_KIND), "{all:?}");
        let items: Vec<&Missing> = all.iter().filter(|m| m.kind == TOOL_FAILED_KIND).collect();
        assert_eq!(items.len(), 1, "{all:?}");
        assert_eq!(items[0].id, "S1:capture");
        assert!(
            items[0]
                .description
                .contains("wrote no complete file in 2 runs of H1"),
            "{}",
            items[0].description
        );
        assert!(items[0].description.contains("cut at the time limit"));
        assert!(items[0].fix.starts_with("none to run."), "{}", items[0].fix);
        // The growing lines have no item of their own: the parked item is their only entry,
        // so it must stay in the gate.
        assert!(column_ids(&all).is_empty(), "{all:?}");
        assert!(!evaluate(&v, GateTarget::Final, None).ok);
        // It ranks after everything the model can still do.
        let all = vec![
            missing(&v, GateTarget::Final, None).remove(0),
            Missing {
                kind: "finding".into(),
                id: "F1".into(),
                description: String::new(),
                fix: String::new(),
            },
            Missing {
                kind: "open_item".into(),
                id: "O1".into(),
                description: String::new(),
                fix: String::new(),
            },
        ];
        let kinds: Vec<String> = actions(&all).list.into_iter().map(|m| m.kind).collect();
        assert_eq!(kinds, ["open_item", "finding", TOOL_FAILED_KIND]);
        // The parked item is named for the report and the abort refusal, with its harness.
        let parked = parked_items(&v);
        assert_eq!(parked.len(), 1);
        assert_eq!(parked[0].0, "H1");
    }

    #[test]
    fn a_heap_capture_that_failed_twice_parks_the_item_whatever_alloc_wrote() {
        let dir = run_with_two_captures(false);
        let mut v = scene(None, &["a.py:1", "a.py:2", "a.py:9"], &[]);
        v.run_dir = Some(dir.path().to_path_buf());
        let all = missing(&v, GateTarget::Final, None);
        assert!(all.iter().all(|m| m.kind != CAPTURE_KIND), "{all:?}");
        let items: Vec<&Missing> = all.iter().filter(|m| m.kind == TOOL_FAILED_KIND).collect();
        assert_eq!(items.len(), 1, "{all:?}");
        assert!(
            items[0].description.contains("capture of heap"),
            "{items:?}"
        );
    }

    #[test]
    fn a_parked_capture_makes_the_run_status_incomplete_and_names_it_once() {
        let dir = run_with_two_failed_captures();
        let mut v = scene(None, &["a.py:1", "a.py:2", "a.py:9"], &[]);
        v.run_dir = Some(dir.path().to_path_buf());
        let s = crate::view::status(&v);
        let parked: Vec<_> = s
            .blocking
            .iter()
            .filter(|b| b.kind == BlockingKind::ToolFailed)
            .collect();
        assert_eq!(parked.len(), 1, "{:?}", s.blocking);
        assert_eq!(parked[0].id, "S1:capture");
        assert!(!s.complete);
        let all = missing(&v, GateTarget::Final, None);
        assert_eq!(
            all.iter().filter(|m| m.kind == TOOL_FAILED_KIND).count(),
            1,
            "{all:?}"
        );
        // A worker's slice carries no parked item.
        let w = crate::view::status_for(&v, Some("w1"));
        assert!(
            w.blocking
                .iter()
                .all(|b| b.kind != BlockingKind::ToolFailed)
        );
    }

    #[test]
    fn a_worker_slice_neither_parks_nor_lists_the_capture_item() {
        let dir = run_with_two_failed_captures();
        let mut v = scene(None, &["a.py:1", "a.py:2", "a.py:9"], &[]);
        v.run_dir = Some(dir.path().to_path_buf());
        for target in [GateTarget::Stage(Stage::Classify), GateTarget::Final] {
            let all = missing(&v, target, Some("w1"));
            assert!(
                all.iter()
                    .all(|m| m.kind != CAPTURE_KIND && m.kind != TOOL_FAILED_KIND),
                "{all:?}"
            );
        }
    }

    #[test]
    fn a_changed_driver_makes_the_parked_capture_live_again() {
        let dir = run_with_two_failed_captures();
        let mut v = scene(None, &["a.py:1", "a.py:2"], &[]);
        v.run_dir = Some(dir.path().to_path_buf());
        assert!(parked_items(&v).len() == 1);
        std::fs::write(dir.path().join("harness/H1/driver/driver.py"), "b").unwrap();
        let all = missing(&v, GateTarget::Final, None);
        assert!(all.iter().all(|m| m.kind != TOOL_FAILED_KIND), "{all:?}");
        let item = all.iter().find(|m| m.kind == CAPTURE_KIND).unwrap();
        assert!(
            item.fix
                .starts_with("dla harness run H1 --mode fresh --capture alloc,heap")
        );
        // A harness with no driver directory has no digest: nothing is parked.
        std::fs::remove_dir_all(dir.path().join("harness/H1/driver")).unwrap();
        assert!(parked_items(&v).is_empty());
    }

    #[test]
    fn a_capture_that_failed_in_another_mode_is_not_parked_for_this_one() {
        let dir = run_with_two_failed_captures();
        let mut v = scene(None, &["a.py:1", "a.py:2"], &[]);
        v.run_dir = Some(dir.path().to_path_buf());
        assert_eq!(parked_items(&v).len(), 1);
        // The two runs were of the repeated mode: the fresh one was never tried.
        for n in [1, 2] {
            let path = dir.path().join(format!("harness/H1/run-S{n}.json"));
            let mut doc: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            doc["modes"] = serde_json::json!(["repeated"]);
            std::fs::write(&path, doc.to_string()).unwrap();
        }
        assert!(parked_items(&v).is_empty());
        let all = missing(&v, GateTarget::Final, None);
        assert!(all.iter().any(|m| m.kind == CAPTURE_KIND), "{all:?}");
        assert!(all.iter().all(|m| m.kind != TOOL_FAILED_KIND), "{all:?}");
    }

    #[test]
    fn a_live_capture_is_open_work_for_an_abort_and_a_parked_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = scene(None, &["a.py:1", "a.py:2"], &[]);
        v.run_dir = Some(dir.path().to_path_buf());
        let open =
            crate::abort_rule::open_work(&v, dir.path()).expect("a live capture is open work");
        assert_eq!(
            open.first,
            "dla harness run H1 --mode fresh --capture alloc,heap"
        );
        // Failed twice with the current driver: left open, and no reason to hold the run.
        let failed = run_with_two_failed_captures();
        v.run_dir = Some(failed.path().to_path_buf());
        assert_eq!(parked_items(&v).len(), 1);
        assert_eq!(crate::abort_rule::open_work(&v, failed.path()), None);
    }

    #[test]
    fn the_evidence_refusal_names_a_parked_capture_and_says_it_does_not_hold_the_run() {
        let failed = run_with_two_failed_captures();
        let mut v = scene(None, &["a.py:1", "a.py:2"], &[]);
        v.run_dir = Some(failed.path().to_path_buf());
        crate::harness::HarnessAttempt {
            harness: "H1".into(),
            started_at: crate::harness::HarnessAttempt::now(),
            finished_at: crate::harness::HarnessAttempt::now(),
            outcome: crate::harness::AttemptOutcome::Ran,
            reason: None,
            message: None,
        }
        .save(failed.path())
        .unwrap();
        let open = crate::abort_rule::OpenWork {
            left: 100,
            total: 180,
            queues: vec!["a queue".into()],
            growths: Vec::new(),
            first: "dla harness gen --lang python --driver --next".into(),
        };
        let (message, _) =
            crate::abort_rule::check_evidence(&v, failed.path(), "tool", Some("H1"), &open)
                .unwrap_err();
        assert!(
            message.contains(
                "S1:capture wrote no complete capture file in two runs. It is left open and does not hold the run, but it is no reason to end it: dla harness gen --lang python --driver --next can still be measured"
            ),
            "{message}"
        );
    }

    #[test]
    fn a_record_whose_walk_the_deadline_cut_keeps_the_capture_item_open_with_the_cause() {
        let cut = serde_json::json!({
            "holders": [{"key": "stack:w@a.py:9", "kept": 3, "sites": []}],
            "walk_cut": {"why": "deadline", "not_walked": 30, "kept": 40, "bound_secs": 8.0}
        });
        let v = scene(Some(cut), &["a.py:1", "a.py:2", "a.py:9"], &[]);
        let all = missing(&v, GateTarget::Final, None);
        let items: Vec<&Missing> = all.iter().filter(|m| m.kind == CAPTURE_KIND).collect();
        assert_eq!(items.len(), 1, "{all:?}");
        assert!(
            items[0].description.contains(
                "its record is a cut walk (30 of 40 kept objects were not walked: the time limit left 8 s for the walk); give the run more time (timeout_secs) or use a smaller driver"
            ),
            "{}",
            items[0].description
        );
        assert!(column_ids(&all).is_empty(), "{all:?}");
    }
}

#[cfg(test)]
mod site_column_item_tests {
    use super::*;
    use crate::{
        EvidenceId, FindingState, Ledger, NewFinding, Origin,
        evidence::{Authority, EvidenceCoverage, NewEvidence, Source, Tool},
    };

    const LISTENER: &str = "node.listeners@src/x.ts:12";
    const PYLINE: &str = "py.blocks@src/x.py:12";

    fn col(name: &str) -> ColumnTrend {
        serde_json::from_value(serde_json::json!({
            "name": name, "unit": "count", "kind": "counter", "region": "heap",
            "n": 8, "noise": 0.0, "rise": 100.0, "shape": "steady", "gate": "pass",
            "gate_failed": [],
        }))
        .unwrap()
    }

    fn trend(id: &str, series: &str, names: &[&str]) -> TrendReport {
        TrendReport {
            schema_version: 1,
            id: id.into(),
            series: series.into(),
            thresholds: dla_stats::GateThresholds::default(),
            columns: names.iter().map(|n| col(n)).collect(),
            targets: vec![],
        }
    }

    /// A run (its directory kept alive by the caller) with the trends `(trend, series,
    /// harness, columns)`.
    fn scene(trends: &[(&str, &str, &str, &[&str])]) -> (tempfile::TempDir, RunView) {
        let dir = tempfile::tempdir().unwrap();
        let mut l = Ledger::create(dir.path()).unwrap();
        l.add_evidence(NewEvidence {
            source: Source::Repo {
                commit: "c".into(),
                path: None,
            },
            tool: Tool {
                name: "t".into(),
                version: "1".into(),
            },
            authority: Authority::Static,
            kind: EvidenceKind::StaticHit,
            result: serde_json::json!({}),
            raw: None,
            coverage: EvidenceCoverage::default(),
            limitations: vec![],
            unknowns: vec![],
        })
        .unwrap();
        let state =
            crate::state::RunState::init("/p", None, 3600, None, crate::state::now_utc()).unwrap();
        let mut view = RunView::new(state, l, None);
        for (id, series, harness, cols) in trends {
            view.trends.push(trend(id, series, cols));
            view.series_harness
                .insert((*series).into(), (*harness).into());
        }
        (dir, view)
    }

    fn column_items(view: &RunView) -> Vec<Missing> {
        missing(view, GateTarget::Final, None)
            .into_iter()
            .filter(|m| m.kind == "trend_column")
            .collect()
    }

    fn ids(items: &[Missing]) -> Vec<&str> {
        items.iter().map(|m| m.id.as_str()).collect()
    }

    #[test]
    fn a_per_site_column_of_three_series_of_one_harness_is_one_item_on_the_newest_trend() {
        let (_d, v) = scene(&[
            ("T2", "S2", "H1", &[LISTENER]),
            ("T3", "S3", "H1", &[LISTENER]),
            ("T5", "S5", "H1", &[LISTENER]),
        ]);
        let items = column_items(&v);
        assert_eq!(ids(&items), [format!("T5:{LISTENER}")], "{items:?}");
        assert!(
            items[0].description.ends_with("(also not flat in T2, T3)"),
            "{}",
            items[0].description
        );
    }

    #[test]
    fn the_trend_order_is_the_trend_number_not_the_text() {
        let (_d, v) = scene(&[
            ("T10", "S10", "H1", &[LISTENER]),
            ("T9", "S9", "H1", &[LISTENER]),
            ("T2", "S2", "H1", &[LISTENER]),
        ]);
        let items = column_items(&v);
        assert_eq!(ids(&items), [format!("T10:{LISTENER}")], "{items:?}");
        assert!(items[0].description.ends_with("(also not flat in T2, T9)"));
    }

    #[test]
    fn a_trend_where_the_column_is_flat_is_neither_named_nor_the_holder_of_the_item() {
        let (_d, v) = scene(&[
            ("T2", "S2", "H1", &[LISTENER]),
            ("T3", "S3", "H1", &["node.listeners@src/y.ts:1"]),
        ]);
        let items = column_items(&v);
        assert_eq!(items.len(), 2, "{items:?}");
        assert!(items.iter().all(|m| !m.description.contains("also not")));
    }

    #[test]
    fn the_same_column_in_another_harness_is_its_own_item() {
        let (_d, v) = scene(&[
            ("T2", "S2", "H1", &[LISTENER]),
            ("T3", "S3", "H1", &[LISTENER]),
            ("T4", "S4", "H2", &[LISTENER]),
        ]);
        let items = column_items(&v);
        assert_eq!(
            ids(&items),
            [format!("T3:{LISTENER}"), format!("T4:{LISTENER}")],
            "{items:?}"
        );
        assert!(items[0].description.ends_with("(also not flat in T2)"));
        assert!(!items[1].description.contains("also not"));
    }

    #[test]
    fn a_series_with_no_harness_keeps_its_item_per_trend() {
        let (_d, mut v) = scene(&[
            ("T2", "S2", "H1", &[LISTENER]),
            ("T3", "S3", "H1", &[LISTENER]),
        ]);
        v.series_harness.remove("S2");
        let items = column_items(&v);
        assert_eq!(items.len(), 2, "{items:?}");
    }

    #[test]
    fn a_finding_at_the_site_that_is_closed_leaves_no_item_in_any_trend() {
        let (_d, mut v) = scene(&[
            ("T2", "S2", "H1", &[PYLINE]),
            ("T3", "S3", "H1", &[PYLINE]),
            ("T5", "S5", "H1", &[PYLINE]),
        ]);
        let mut nf = NewFinding::new(Origin::parse("census").unwrap(), vec![EvidenceId::new(1)]);
        nf.site = Some("src/x.py:12".into());
        v.ledger.add_finding(nf).unwrap();
        // Open finding: the column is tied, but to a finding with no disposition.
        let open = column_items(&v);
        assert_eq!(open.len(), 1, "{open:?}");
        assert!(open[0].description.contains("only to findings"), "{open:?}");
        v.ledger
            .transition(
                &"F1".parse().unwrap(),
                FindingState::Unresolved,
                Some(crate::finding::UnresolvedReason::NotExercised),
                Some("run it".into()),
                vec![EvidenceId::new(1)],
                "t",
            )
            .unwrap();
        let items = column_items(&v);
        assert!(items.is_empty(), "{items:?}");
    }

    #[test]
    fn a_whole_process_column_keeps_one_item_per_trend() {
        let (_d, v) = scene(&[
            ("T2", "S2", "H1", &["node.heap_used"]),
            ("T3", "S3", "H1", &["node.heap_used"]),
            ("T5", "S5", "H1", &["node.heap_used"]),
        ]);
        let items = column_items(&v);
        assert_eq!(
            ids(&items),
            [
                "T2:node.heap_used",
                "T3:node.heap_used",
                "T5:node.heap_used"
            ],
            "{items:?}"
        );
        assert!(items.iter().all(|m| !m.description.contains("also not")));
    }

    #[test]
    fn the_stop_hook_count_and_the_digest_follow_the_single_item() {
        let (_d, v) = scene(&[
            ("T2", "S2", "H1", &[LISTENER]),
            ("T3", "S3", "H1", &[LISTENER]),
            ("T5", "S5", "H1", &[LISTENER]),
        ]);
        let all = missing(&v, GateTarget::Final, None);
        let n = all.iter().filter(|m| m.kind == "trend_column").count();
        assert_eq!(n, 1);
        let list = actions(&all).list;
        assert_eq!(
            list.iter().filter(|a| a.kind == "trend_column").count(),
            1,
            "{list:?}"
        );
    }
}

#[cfg(test)]
mod action_rank_tests {
    use super::*;

    fn item(kind: &str, id: &str, fix: &str) -> Missing {
        Missing {
            kind: kind.to_owned(),
            id: id.to_owned(),
            description: format!("{id} item"),
            fix: fix.to_owned(),
        }
    }

    #[test]
    fn a_finding_whose_route_is_its_confirm_ranks_with_the_measured_growth() {
        let all = vec![
            item(
                "finding",
                "F9",
                "dla ledger resolve F9 --as unresolved --reason inconclusive --remedy \"<text>\"",
            ),
            item("open_item", "O1", "dla ledger resolve O1 --as unresolved"),
            item(
                "finding",
                "F2",
                "dla ledger add --sibling-of F2 --origin hypothesis --hypothesis N-WARM --refute-if \"growth continues over the extra cycles\" --evidence E7   then   dla ledger refute F2.n1 --evidence E7   then   dla ledger confirm F2 --evidence E6",
            ),
            item(
                "queue",
                "node",
                "dla harness gen --lang node --driver --next",
            ),
            // The generic hint of a finding under test is no confirm route.
            item(
                "finding",
                "F8",
                "dla ledger confirm F8 or dla ledger refute F8 (with --evidence)",
            ),
            item(
                "growth",
                "F3",
                "dla ledger test F3 --evidence E5   then   dla alloc-test H1 --finding F3",
            ),
        ];
        let ids: Vec<String> = actions(&all).list.into_iter().map(|m| m.id).collect();
        // The queue first; then the two measured ones (in either order); then the open item and
        // the plain finding.
        assert_eq!(ids[0], "node", "{ids:?}");
        let mut measured = ids[1..3].to_vec();
        measured.sort();
        assert_eq!(measured, ["F2", "F3"], "{ids:?}");
        assert_eq!(ids[3], "O1", "{ids:?}");
        let mut plain = ids[4..].to_vec();
        plain.sort();
        assert_eq!(plain, ["F8", "F9"], "{ids:?}");
    }
}

#[cfg(test)]
mod capture_account_tests {
    use super::*;
    use crate::{Ledger, NewEvidence, NewFinding, Origin, evidence::*};

    /// A view whose F1 (origin `growth-series`, made from the growth record E1) is closed as
    /// `state` and `reason` say; with `alloc_test` an alloc-test (a `plateau+purge`
    /// discriminator) names it. `left_secs` is the budget left.
    fn view_with(
        state: FindingState,
        reason: Option<UnresolvedReason>,
        alloc_test: bool,
        left_secs: i64,
    ) -> (tempfile::TempDir, RunView) {
        let dir = tempfile::tempdir().unwrap();
        let mut l = Ledger::create(dir.path()).unwrap();
        let mut add = |kind: EvidenceKind, result: serde_json::Value| {
            l.add_evidence(NewEvidence {
                source: Source::Repo {
                    commit: "c".into(),
                    path: None,
                },
                tool: Tool {
                    name: "t".into(),
                    version: "1".into(),
                },
                authority: Authority::Dump,
                kind,
                result,
                raw: None,
                coverage: EvidenceCoverage::default(),
                limitations: vec![],
                unknowns: vec![],
            })
            .unwrap();
        };
        add(
            EvidenceKind::GrowthSeries,
            serde_json::json!({"gate": "pass"}),
        );
        if alloc_test {
            add(
                EvidenceKind::Discriminator,
                serde_json::json!({"test": "plateau+purge", "favors": "leak",
                    "supports": ["leak"], "finding": "F1", "harness": "H1"}),
            );
        }
        l.add_finding(NewFinding::new(
            Origin::parse("growth-series").unwrap(),
            vec![crate::EvidenceId::new(1)],
        ))
        .unwrap();
        if state != FindingState::Candidate {
            l.transition(
                &FindingId::new(1),
                state,
                reason,
                Some("x".into()),
                vec![],
                "t",
            )
            .unwrap();
        }
        let mut run =
            crate::state::RunState::init("/p", None, 3600, None, crate::state::now_utc()).unwrap();
        run.budget.deadline = crate::state::now_utc() + chrono::Duration::seconds(left_secs);
        (dir, RunView::new(run, l, None))
    }

    fn accounts(
        state: FindingState,
        reason: Option<UnresolvedReason>,
        alloc_test: bool,
        left_secs: i64,
    ) -> bool {
        let (_d, v) = view_with(state, reason, alloc_test, left_secs);
        accounts_for_growth(&v, v.ledger.finding(&FindingId::new(1)).unwrap())
    }

    /// [`capture_accounted`] for the trend T1 of the growth record E1 that F1 was made from.
    fn capture_accounted_by(
        state: FindingState,
        reason: Option<UnresolvedReason>,
        left_secs: i64,
    ) -> bool {
        let (_d, v) = view_with(state, reason, false, left_secs);
        let t = TrendReport {
            schema_version: 1,
            id: "T1".into(),
            series: "S1".into(),
            thresholds: dla_stats::GateThresholds::default(),
            columns: vec![],
            targets: vec![],
        };
        capture_accounted(&v, &t, Some("E1"))
    }

    #[test]
    fn the_capture_is_accounted_for_by_the_finding_made_from_it_only_as_the_rule_says() {
        use FindingState::{Candidate, Unresolved};
        use UnresolvedReason::{Inconclusive, TimeBudget};
        assert!(capture_accounted_by(Candidate, None, 2700));
        assert!(!capture_accounted_by(Unresolved, Some(Inconclusive), 2700));
        assert!(!capture_accounted_by(Unresolved, Some(TimeBudget), 2700));
        assert!(capture_accounted_by(Unresolved, Some(TimeBudget), 30));
    }

    #[test]
    fn a_finding_closed_by_text_alone_does_not_account_for_a_passing_capture() {
        use FindingState::{Candidate, Unresolved};
        use UnresolvedReason::{Inconclusive, NotExercised, TimeBudget, ToolMissing};
        // Budget left (three quarters of an hour of an hour): only a decision accounts for it.
        assert!(accounts(Candidate, None, false, 2700), "open: its own item");
        assert!(!accounts(Unresolved, Some(Inconclusive), false, 2700));
        assert!(!accounts(Unresolved, Some(NotExercised), false, 2700));
        assert!(!accounts(Unresolved, Some(TimeBudget), false, 2700));
        // An alloc-test of the finding decided it, whatever the reason it was closed with.
        assert!(accounts(Unresolved, Some(Inconclusive), true, 2700));
        // A blocker of the environment accounts for it.
        assert!(accounts(Unresolved, Some(ToolMissing), false, 2700));
        // At the budget floor the time reasons do: no deadlock.
        assert!(accounts(Unresolved, Some(TimeBudget), false, 30));
        assert!(accounts(Unresolved, Some(NotExercised), false, 30));
        assert!(!accounts(Unresolved, Some(Inconclusive), false, 30));
    }
}

#[cfg(test)]
mod stopped_series_tests {
    use super::*;
    use crate::series::{Axis, Point, SeriesFile, SeriesSource, SeriesSourceKind};

    fn series(points: usize, limitations: Vec<String>) -> SeriesFile {
        SeriesFile {
            schema_version: 1,
            id: "S1".into(),
            source: SeriesSource::new(SeriesSourceKind::Harness),
            axis: Axis::Iteration,
            warmup: 1,
            columns: vec![],
            points: (0..points)
                .map(|i| Point {
                    x: i as f64,
                    t_ms: i as u64,
                    values: vec![],
                })
                .collect(),
            events: vec![],
            limitations,
        }
    }

    #[test]
    fn a_stopped_series_is_short_for_the_gate_whatever_its_point_count() {
        let stopped = format!(
            "driver d{} 12 of 40 on purpose: x",
            crate::series::SERIES_STOPPED_MARK
        );
        assert!(too_short_for_the_gate(&series(4, vec![])));
        assert!(!too_short_for_the_gate(&series(20, vec![])));
        assert!(too_short_for_the_gate(&series(20, vec![stopped])));
    }
}

#[cfg(test)]
mod env_shown_tests {
    use super::*;
    use crate::{
        Ledger,
        harness::{AttemptOutcome, HarnessAttempt, HarnessManifest},
    };

    fn manifest(id: &str, targets: &[u32]) -> HarnessManifest {
        serde_json::from_value(serde_json::json!({
            "id": id, "runtime": "python", "mode": "driver",
            "scratch": "x", "run": {"argv": ["x"], "cwd": "."},
            "warmup": 1, "iterations": 8, "step": 1, "key_modes": ["fresh"],
            "targets": targets.iter().map(|n| format!("F{n}")).collect::<Vec<_>>(),
            "agent": "driver-python", "timeout_secs": 60,
        }))
        .unwrap()
    }

    fn view(dir: &std::path::Path) -> RunView {
        let run =
            crate::state::RunState::init("/p", None, 3600, None, crate::state::now_utc()).unwrap();
        let mut v = RunView::new(run, Ledger::create(dir).unwrap(), None);
        v.run_dir = Some(dir.to_path_buf());
        v
    }

    fn attempt(dir: &std::path::Path, h: &str, outcome: AttemptOutcome) {
        HarnessAttempt {
            harness: h.into(),
            started_at: HarnessAttempt::now(),
            finished_at: HarnessAttempt::now(),
            outcome,
            reason: matches!(outcome, AttemptOutcome::Failed).then(|| "build_fails".to_owned()),
            message: None,
        }
        .save(dir)
        .unwrap();
    }

    // The gate for `env_unavailable` on a finding reads a failure a run recorded: with none, the
    // answer says why (nothing declared it, or it never ran, or it ran and did not fail).
    #[test]
    fn a_failed_run_of_a_declaring_harness_shows_it_and_a_declaration_alone_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = FindingId::new(1);
        // No harness at all.
        let mut v = view(dir.path());
        assert_eq!(env_shown(&v, &f1), Err(EnvNotShown::NoHarnessDeclared));
        // H1 declares F2 only: F1 is declared by none.
        manifest("H1", &[2]).save(dir.path()).unwrap();
        assert_eq!(env_shown(&v, &f1), Err(EnvNotShown::NoHarnessDeclared));
        // H2 declares F1 and was never run.
        manifest("H2", &[1]).save(dir.path()).unwrap();
        assert_eq!(
            env_shown(&v, &f1),
            Err(EnvNotShown::NeverRun("H2".to_owned()))
        );
        // H2 has a series and its attempt ran: no failure.
        v.series_harness.insert("S1".into(), "H2".into());
        attempt(dir.path(), "H2", AttemptOutcome::Ran);
        let err = env_shown(&v, &f1).unwrap_err();
        assert!(
            matches!(&err, EnvNotShown::RanWithoutFailure { harness, .. } if harness == "H2"),
            "{err:?}"
        );
        assert!(
            err.why().contains("H2 ran and recorded no failure"),
            "{err:?}"
        );
        // The latest attempt of H2 failed: shown.
        attempt(dir.path(), "H2", AttemptOutcome::Failed);
        let why = env_shown(&v, &f1).unwrap();
        assert!(why.contains("H2") && why.contains("failed"), "{why}");
        // A failure of a harness that did not declare F1 shows nothing for it.
        attempt(dir.path(), "H2", AttemptOutcome::Ran);
        attempt(dir.path(), "H1", AttemptOutcome::Failed);
        assert!(env_shown(&v, &f1).is_err());
    }
}

#[cfg(test)]
mod install_parked_tests {
    use super::*;
    use crate::{
        Ledger,
        coverage::{BackendCoverage, CoverageManifest, ResidualRow},
        finding::Region,
        runtime::Runtime,
        series::{Axis, KeyMode, Point, SeriesFile, SeriesSource, SeriesSourceKind},
    };

    const INSTALL: &str = "dotnet-diagnostics";

    /// A run with harness `H1` of `runtime` that measured the series `S1`, a heap residual row
    /// over its threshold with the open item `O1`, and `row` as the coverage row of
    /// `dotnet-diagnostics`.
    fn residual_run(
        runtime: Runtime,
        row: Option<BackendCoverage>,
    ) -> (tempfile::TempDir, RunView) {
        let dir = tempfile::tempdir().unwrap();
        let mut source = SeriesSource::new(SeriesSourceKind::Harness);
        source.harness = Some("H1".to_owned());
        source.mode = Some(KeyMode::Fresh);
        source.runtime = Some(runtime);
        SeriesFile {
            schema_version: 1,
            id: "S1".into(),
            source,
            axis: Axis::Iteration,
            warmup: 0,
            columns: vec![],
            points: (0..10_u32)
                .map(|i| Point {
                    x: 10_000.0 * f64::from(i) / 9.0,
                    t_ms: 100 * u64::from(i),
                    values: vec![],
                })
                .collect(),
            events: vec![],
            limitations: vec![],
        }
        .save(dir.path())
        .unwrap();
        let mut ledger = Ledger::create(dir.path()).unwrap();
        ledger
            .open_item_add(
                "residual growth in heap is not explained by findings",
                None,
                "dla gap",
            )
            .unwrap();
        let mut cov = CoverageManifest::new(None);
        cov.set_residual(vec![ResidualRow {
            series: Some("S1".into()),
            region: Region::Heap,
            total_slope: 9.0,
            attributed_slope: 0.0,
            residual: 9.0,
            unit: "bytes/n".into(),
            threshold: 2.0,
            open_item: Some("O1".parse().unwrap()),
            listed: None,
        }]);
        if let Some(row) = row {
            cov.set_backend(Runtime::Dotnet.as_str(), INSTALL, row);
        }
        let state =
            crate::state::RunState::init("/p", None, 3600, None, crate::state::now_utc()).unwrap();
        let mut view = RunView::new(state, ledger, Some(cov));
        view.run_dir = Some(dir.path().to_path_buf());
        view.series_ids = vec!["S1".to_owned()];
        view.harness_series.insert("S1".to_owned());
        view.series_harness.insert("S1".to_owned(), "H1".to_owned());
        (dir, view)
    }

    fn failed() -> BackendCoverage {
        BackendCoverage::install_failed(
            "cannot lock the tools directory: /x/tools: Read-only file system (os error 30)",
            "dla install dotnet-diagnostics",
        )
    }

    fn final_items(v: &RunView, kind: &str) -> Vec<Missing> {
        missing(v, GateTarget::Final, None)
            .into_iter()
            .filter(|m| m.kind == kind)
            .collect()
    }

    #[test]
    fn a_failed_install_of_the_capture_tools_parks_the_residual_without_a_capture_run() {
        let (_d, v) = residual_run(Runtime::Dotnet, Some(failed()));
        let u = uncaptured_residuals(&v);
        assert_eq!(u.len(), 1, "{u:?}");
        let parked = u[0].parked.as_ref().expect("parked");
        assert_eq!(parked.runs, 0);
        assert_eq!(parked.install.as_ref().unwrap().backend, INSTALL);
        // The final gate lists it as a parked item, not as a capture to take.
        assert!(final_items(&v, RESIDUAL_CAPTURE_KIND).is_empty());
        let items = final_items(&v, TOOL_FAILED_KIND);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].id, "H1:residual-capture");
        let said = &items[0].description;
        assert!(
            said.starts_with(
                "the capture of alloc,heap needs dotnet-diagnostics, and `dla install dotnet-diagnostics` failed in this run: cannot lock the tools directory"
            ),
            "{said}"
        );
        assert!(said.contains("Read-only file system"), "{said}");
        assert!(
            said.ends_with(
                "It is not asked for again until `dla install dotnet-diagnostics` succeeds."
            ),
            "{said}"
        );
        assert!(
            items[0].fix.starts_with("dla install dotnet-diagnostics;"),
            "{}",
            items[0].fix
        );
        assert!(parked_for_install(&items[0]));
        // The run status names it and reads incomplete; the abort note says what it is.
        let s = crate::view::status(&v);
        assert!(
            s.blocking
                .iter()
                .any(|b| b.kind == BlockingKind::ToolFailed && b.id == "H1:residual-capture"),
            "{:?}",
            s.blocking
        );
        assert!(!s.complete);
        assert_eq!(parked_items(&v).len(), 1);
    }

    #[test]
    fn a_later_successful_install_makes_the_capture_live_again() {
        let (_d, mut v) = residual_run(Runtime::Dotnet, Some(failed()));
        assert_eq!(parked_items(&v).len(), 1);
        // `dla install` replaces the row of the backend with `ran`.
        v.coverage.as_mut().unwrap().set_backend(
            "dotnet",
            INSTALL,
            BackendCoverage::ran(Some("10.0".into()), 0),
        );
        assert!(parked_items(&v).is_empty());
        let u = uncaptured_residuals(&v);
        assert!(u[0].parked.is_none());
        assert!(u[0].install_first.is_empty());
        let items = final_items(&v, RESIDUAL_CAPTURE_KIND);
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(
            items[0]
                .fix
                .starts_with("dla harness run H1 --mode fresh --capture alloc,heap"),
            "{}",
            items[0].fix
        );
    }

    #[test]
    fn a_backend_that_was_never_installed_does_not_park_and_the_fix_installs_first() {
        let missing_row = BackendCoverage::missing(
            "not installed: dotnet-gcdump, dotnet-dump",
            "dla install dotnet-diagnostics",
        );
        let (_d, v) = residual_run(Runtime::Dotnet, Some(missing_row));
        assert!(parked_items(&v).is_empty());
        let u = uncaptured_residuals(&v);
        assert!(u[0].parked.is_none());
        assert_eq!(u[0].install_first, [INSTALL]);
        let want = "dla install dotnet-diagnostics, then dla harness run H1 --mode fresh --capture alloc,heap, then the `dla summarize` commands it prints";
        assert_eq!(u[0].fix(), want);
        let items = final_items(&v, RESIDUAL_CAPTURE_KIND);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].fix, want);
    }

    /// Two capture runs of `H1` with its current driver that wrote no file.
    fn two_capture_runs_without_a_file(dir: &std::path::Path) {
        let h = dir.join("harness/H1");
        std::fs::create_dir_all(h.join("driver")).unwrap();
        std::fs::write(h.join("driver/driver.cs"), "class D {}").unwrap();
        std::fs::write(h.join("harness.json"), "{\"timeout_secs\": 600}").unwrap();
        let digest = crate::harness::driver_digest(dir, "H1");
        for n in [1, 2] {
            let doc = serde_json::json!({
                "series": [format!("S{n}")],
                "driver_digest": digest,
                "limitations": [
                    crate::tool_failed::capture_no_file_line("alloc"),
                    crate::tool_failed::capture_no_file_line("heap"),
                ],
                "captures": [],
                "exits": [{"label": "p1-fresh", "code": 0}],
                "hung_at_exit": [],
                "mode": "driver",
                "modes": ["fresh"],
                "partial": [],
                "timeout_secs": 600,
                "timeout_override": false,
            });
            std::fs::write(h.join(format!("run-S{n}.json")), doc.to_string()).unwrap();
        }
    }

    #[test]
    fn two_capture_runs_before_any_install_ask_for_the_install_and_do_not_park() {
        let missing_row = BackendCoverage::missing(
            "not installed: dotnet-gcdump, dotnet-dump",
            "dla install dotnet-diagnostics",
        );
        let (dir, mut v) = residual_run(Runtime::Dotnet, Some(missing_row));
        two_capture_runs_without_a_file(dir.path());
        // The two runs wrote no file, but the tools were never there: the two-run text would say
        // "none to run" and never name the install.
        let u = uncaptured_residuals(&v);
        assert!(u[0].parked.is_none(), "{:?}", u[0].parked);
        assert!(
            u[0].fix()
                .starts_with("dla install dotnet-diagnostics, then ")
        );
        assert!(parked_items(&v).is_empty());
        // The install fails: parked for that cause.
        v.coverage
            .as_mut()
            .unwrap()
            .set_backend("dotnet", INSTALL, failed());
        let parked = uncaptured_residuals(&v)[0].parked.clone().expect("parked");
        assert!(parked.install.is_some());
        assert_eq!(parked_items(&v).len(), 1);
    }

    #[test]
    fn a_manifest_with_no_row_for_the_backend_keeps_the_capture_command_as_it_was() {
        let (_d, v) = residual_run(Runtime::Dotnet, None);
        let u = uncaptured_residuals(&v);
        assert!(u[0].parked.is_none());
        assert!(u[0].install_first.is_empty());
        assert!(
            u[0].fix()
                .starts_with("dla harness run H1 --mode fresh --capture alloc,heap")
        );
    }

    #[test]
    fn the_evidence_refusal_says_the_capture_tools_could_not_be_installed() {
        let (dir, v) = residual_run(Runtime::Dotnet, Some(failed()));
        let h = dir.path().join("harness/H1");
        std::fs::create_dir_all(&h).unwrap();
        std::fs::write(h.join("harness.json"), "{\"timeout_secs\": 600}").unwrap();
        crate::harness::HarnessAttempt {
            harness: "H1".into(),
            started_at: crate::harness::HarnessAttempt::now(),
            finished_at: crate::harness::HarnessAttempt::now(),
            outcome: crate::harness::AttemptOutcome::Ran,
            reason: None,
            message: None,
        }
        .save(dir.path())
        .unwrap();
        let open = crate::abort_rule::OpenWork {
            left: 100,
            total: 180,
            queues: vec!["a queue".into()],
            growths: Vec::new(),
            first: "dla harness gen --lang dotnet --driver --next".into(),
        };
        let (message, _) =
            crate::abort_rule::check_evidence(&v, dir.path(), "tool", Some("H1"), &open)
                .unwrap_err();
        assert!(
            message.contains(
                "H1:residual-capture has no capture tools: their install failed. It is left open and does not hold the run, but it is no reason to end it: dla harness gen --lang dotnet --driver --next can still be measured"
            ),
            "{message}"
        );
        assert!(!message.contains("in two runs"), "{message}");
    }

    #[test]
    fn a_failed_install_parks_no_capture_of_a_runtime_that_needs_no_installed_tool() {
        // A Python harness runs the agent that ships with DLA: a row of another runtime's
        // backend is none of its business.
        let (_d, v) = residual_run(Runtime::Python, Some(failed()));
        let u = uncaptured_residuals(&v);
        assert_eq!(u.len(), 1, "{u:?}");
        assert!(u[0].parked.is_none());
        assert!(u[0].install_first.is_empty());
        assert!(parked_items(&v).is_empty());
    }
}

#[cfg(test)]
mod site_column_add_tests {
    use super::*;
    use crate::{
        Ledger, NewFinding, Origin,
        evidence::{Authority, EvidenceCoverage, NewEvidence, Source, Tool},
    };

    /// A run whose trend T1 of series S1 (harness H1) has the non-flat native allocation-site
    /// counts of `sites` and the bytes of `byte_sites`, with the unit-count record E1 and the growth
    /// record E3 of that trend, and one finding at each of `findings`.
    fn native_scene(sites: &[&str], byte_sites: &[&str], findings: &[&str]) -> RunView {
        let dir = tempfile::tempdir().unwrap();
        let mut l = Ledger::create(dir.path()).unwrap();
        l.add_evidence(NewEvidence {
            source: Source::Repo {
                commit: "c".into(),
                path: None,
            },
            tool: Tool {
                name: "dla".into(),
                version: "1".into(),
            },
            authority: Authority::Test,
            kind: EvidenceKind::UnitCountSeries,
            result: serde_json::json!({ "trend": "T1" }),
            raw: None,
            coverage: EvidenceCoverage::default(),
            limitations: vec![],
            unknowns: vec![],
        })
        .unwrap();
        // The findings cite a record of no trend: only their site ties them to a column.
        l.add_evidence(NewEvidence {
            source: Source::Repo {
                commit: "c".into(),
                path: None,
            },
            tool: Tool {
                name: "t".into(),
                version: "1".into(),
            },
            authority: Authority::Static,
            kind: EvidenceKind::StaticHit,
            result: serde_json::json!({}),
            raw: None,
            coverage: EvidenceCoverage::default(),
            limitations: vec![],
            unknowns: vec![],
        })
        .unwrap();
        l.add_evidence(NewEvidence {
            source: Source::Repo {
                commit: "c".into(),
                path: None,
            },
            tool: Tool {
                name: "dla".into(),
                version: "1".into(),
            },
            authority: Authority::Test,
            kind: EvidenceKind::GrowthSeries,
            result: serde_json::json!({ "trend": "T1" }),
            raw: None,
            coverage: EvidenceCoverage::default(),
            limitations: vec![],
            unknowns: vec![],
        })
        .unwrap();
        for site in findings {
            let mut nf = NewFinding::new(
                Origin::parse("growth-series").unwrap(),
                vec![crate::EvidenceId::new(2)],
            );
            nf.site = Some((*site).into());
            l.add_finding(nf).unwrap();
        }
        let state =
            crate::state::RunState::init("/p", None, 3600, None, crate::state::now_utc()).unwrap();
        let mut view = RunView::new(state, l, None);
        let col = |name: String| -> ColumnTrend {
            let bytes = name.starts_with("native.live_bytes@");
            serde_json::from_value(serde_json::json!({
                "name": name, "unit": if bytes { "bytes" } else { "count" },
                "kind": if bytes { "gauge" } else { "counter" }, "region": "heap",
                "n": 8, "noise": 0.0, "rise": 100.0, "shape": "steady", "gate": "pass",
                "gate_failed": [],
            }))
            .unwrap()
        };
        view.trends = vec![TrendReport {
            schema_version: 1,
            id: "T1".into(),
            series: "S1".into(),
            thresholds: dla_stats::GateThresholds::default(),
            columns: sites
                .iter()
                .map(|s| col(format!("native.live_blocks@{s}")))
                .chain(
                    byte_sites
                        .iter()
                        .map(|s| col(format!("native.live_bytes@{s}"))),
                )
                .collect(),
            targets: vec![],
        }];
        view.series_harness.insert("S1".into(), "H1".into());
        drop(dir);
        view
    }

    /// The add command an untied native site column prints must make the finding at that column's
    /// own site. Without `--site` the finding takes the site of the largest passing column of the
    /// evidence, which is another column's when several grow: the named column is then tied
    /// only by the evidence of that one trend, every later trend of the harness (each alloc-test
    /// writes one) lists it again, and the close-out never ends.
    #[test]
    fn an_untied_native_site_column_names_its_own_site_in_the_add_command() {
        let v = native_scene(&["src/orders.rs:28", "src/task.rs:24"], &[], &[]);
        let all = missing(&v, GateTarget::Final, None);
        for site in ["src/orders.rs:28", "src/task.rs:24"] {
            let id = format!("T1:native.live_blocks@{site}");
            let item = all
                .iter()
                .find(|m| m.id == id)
                .unwrap_or_else(|| panic!("{all:?}"));
            assert!(
                item.fix.starts_with(&format!(
                    "dla ledger add --origin growth-series --evidence E1 --site {site}"
                )),
                "{item:?}"
            );
        }
    }
    /// A finding added from a column after the trend ran (the trend file lists the candidates it
    /// had then) is at the column's site and ties it, so the gate does not ask for another one in
    /// the next round.
    #[test]
    fn a_finding_at_the_site_of_a_native_column_ties_it_although_the_trend_listed_none() {
        let v = native_scene(
            &["src/orders.rs:28", "src/task.rs:24"],
            &[],
            &["src/orders.rs:28"],
        );
        let all = missing(&v, GateTarget::Final, None);
        let item = |site: &str| {
            all.iter()
                .find(|m| m.id == format!("T1:native.live_blocks@{site}"))
                .unwrap_or_else(|| panic!("{all:?}"))
        };
        let tied = item("src/orders.rs:28");
        assert!(
            tied.description
                .contains("tied only to findings that have no disposition"),
            "{tied:?}"
        );
        // It names the finding's own disposition, not one more finding for the same column.
        assert!(
            tied.fix.starts_with("dla gate check --final") && tied.fix.contains("F1"),
            "{tied:?}"
        );
        assert!(
            item("src/task.rs:24")
                .description
                .contains("tied to no finding")
        );
    }
    /// The blocks and the bytes of one line are two columns with two evidence records; one finding
    /// at the line ties both, so the list names the line once. A second add would make a
    /// duplicate at the same site.
    #[test]
    fn the_blocks_and_the_bytes_of_one_line_ask_for_one_finding() {
        let v = native_scene(&["src/orders.rs:28"], &["src/orders.rs:28"], &[]);
        let all = missing(&v, GateTarget::Final, None);
        let adds: Vec<&Missing> = all
            .iter()
            .filter(|m| m.kind == "trend_column" && m.fix.contains(" --site src/orders.rs:28"))
            .collect();
        assert_eq!(adds.len(), 1, "{all:?}");
    }
}
