//! The run as a report sees it, and the completeness gate.

use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    checklist::ChecklistEntry,
    coverage::CoverageManifest,
    error::Error,
    evidence::{Authority, EvidenceKind, EvidenceRecord},
    finding::FindingState,
    integrity::{self, Tamper},
    ledger::Ledger,
    slice::{self, SliceSummary},
    state::{REPORT_FILE, RunState, RunStatus},
    trend::TrendReport,
};

/// Everything the report and `dla run status` need.
#[derive(Debug, Clone)]
pub struct RunView {
    /// `state.json`.
    pub state: RunState,
    /// The replayed ledger.
    pub ledger: Ledger,
    /// `coverage.json`, when present.
    pub coverage: Option<CoverageManifest>,
    /// The standard checklist with the latest answers.
    pub checklist: Vec<ChecklistEntry>,
    /// The slice files present in the run directory (empty for a view built in memory).
    pub slices: Vec<SliceSummary>,
    /// The run directory, for a view loaded from disk.
    pub run_dir: Option<PathBuf>,
    /// The worker whose slice this view replays (worker mode), whose deadline also counts.
    pub worker: Option<String>,
    /// The trend reports (`trend/T<n>.json`), oldest first.
    pub trends: Vec<TrendReport>,
    /// The series files present (`S1`, `S2`, ...), for a view loaded from disk.
    pub series_ids: Vec<String>,
    /// The series `dla gap` derived (source kind `gap`: the accounted and unexplained
    /// split of another series). They are the residual accounting itself, so the gates do
    /// not ask for their trend or for a disposition of their columns.
    pub gap_series: std::collections::BTreeSet<String>,
    /// The series `dla summarize` wrote from a capture (source kind `dump`: stack, type and
    /// histogram diffs, heap graphs). Their growing columns that tie to no finding are one
    /// obligation per trend, not one each.
    pub summary_series: std::collections::BTreeSet<String>,
    /// The harnesses (`H1`) that some series names as its source (`source.harness`),
    /// built in the same pass over the series files as `gap_series`.
    pub harness_series: std::collections::BTreeSet<String>,
    /// The harness (`H2`) each harness series (`S3`) was measured by. A series `dla summarize`
    /// wrote from the captures of one harness is not in it: no run of the harness wrote it (see
    /// [`Self::capture_harness`]).
    pub series_harness: std::collections::BTreeMap<String, String>,
    /// The harness (`H2`) whose capture files each summary series (`S3`, source kind `dump`)
    /// was read from, when every capture lies under that one harness. It says what the series is
    /// about (an alloc-test of the harness can decide a finding that cites the series), and it
    /// never counts as a run of the harness: it is in neither `series_harness` nor
    /// `harness_series`.
    pub capture_harness: std::collections::BTreeMap<String, String>,
    /// Protected files other than `report.md` that no longer match their seal.
    pub tamper: Vec<Tamper>,
    /// True when `report.md` differs from the seal `dla` wrote at render time.
    pub report_modified: bool,
    /// True when the run has no `integrity/` directory (written before schema 6): nothing
    /// is sealed, which is not tampering.
    pub unsealed_run: bool,
    /// What the Python retention records say about whose each holder is; read on first use (see
    /// [`RunView::measured_holders`]).
    measured: std::cell::OnceCell<crate::measured_holders::Scan>,
    /// The driver and agent classes and modules of the run's harnesses (see
    /// [`RunView::measurement`]).
    own: std::cell::OnceCell<crate::measurement::Measurement>,
}

impl RunView {
    /// Whose each holder of the Python retention records is, read once per view.
    pub fn measured_holders(&self) -> &crate::measured_holders::Scan {
        self.measured
            .get_or_init(|| crate::measured_holders::scan(self))
    }

    /// What belongs to the measurement and not to the project (the driver and agent sources of the
    /// run's harnesses, the JVM agent and the profiler), read once per view.
    pub fn measurement(&self) -> &crate::measurement::Measurement {
        self.own.get_or_init(|| {
            self.run_dir
                .as_deref()
                .map(crate::measurement::Measurement::of_run)
                .unwrap_or_default()
        })
    }

    /// Assembles a view; the checklist is derived from the ledger.
    pub fn new(state: RunState, ledger: Ledger, coverage: Option<CoverageManifest>) -> Self {
        let checklist = ledger.checklist();
        Self {
            state,
            ledger,
            coverage,
            checklist,
            slices: Vec::new(),
            run_dir: None,
            worker: None,
            trends: Vec::new(),
            series_ids: Vec::new(),
            gap_series: std::collections::BTreeSet::new(),
            summary_series: std::collections::BTreeSet::new(),
            harness_series: std::collections::BTreeSet::new(),
            series_harness: std::collections::BTreeMap::new(),
            capture_harness: std::collections::BTreeMap::new(),
            tamper: Vec::new(),
            report_modified: false,
            unsealed_run: false,
            measured: std::cell::OnceCell::new(),
            own: std::cell::OnceCell::new(),
        }
    }

    /// The same view with the slice files found next to the ledger.
    pub fn with_slices(mut self, slices: Vec<SliceSummary>) -> Self {
        self.slices = slices;
        self
    }

    /// Loads `state.json`, replays `ledger.jsonl`, reads `coverage.json` if present and
    /// summarises the worker slices next to the ledger.
    pub fn load(run_dir: &Path) -> Result<Self, Error> {
        let state = RunState::load(run_dir)?;
        let ledger = Ledger::load(run_dir)?;
        let coverage = CoverageManifest::load(run_dir)?;
        let slices = slice::summaries(run_dir)?;
        Ok(Self::new(state, ledger, coverage)
            .with_slices(slices)
            .with_disk_facts(run_dir))
    }

    /// Worker mode: `worker`'s slice replayed on top of the main ledger (see
    /// [`Ledger::load_for`]). `None` loads the whole run.
    pub fn load_for(run_dir: &Path, worker: Option<&str>) -> Result<Self, Error> {
        let Some(w) = worker else {
            return Self::load(run_dir);
        };
        let state = RunState::load(run_dir)?;
        let ledger = Ledger::load_for(run_dir, Some(w))?;
        let coverage = CoverageManifest::load(run_dir)?;
        let slices = slice::summaries(run_dir)?;
        let mut view = Self::new(state, ledger, coverage)
            .with_slices(slices)
            .with_disk_facts(run_dir);
        view.worker = Some(w.to_owned());
        Ok(view)
    }

    /// Adds what lives next to the ledger: the trend reports, the series files and the
    /// integrity check.
    pub fn with_disk_facts(mut self, run_dir: &Path) -> Self {
        self.run_dir = Some(run_dir.to_path_buf());
        self.trends = TrendReport::load_all(run_dir);
        self.series_ids = crate::series::list_ids(run_dir);
        self.gap_series.clear();
        self.summary_series.clear();
        self.harness_series.clear();
        self.series_harness.clear();
        self.capture_harness.clear();
        for id in &self.series_ids {
            let Ok(f) = crate::series::SeriesFile::load(run_dir, id) else {
                continue;
            };
            if f.source.kind == crate::series::SeriesSourceKind::Gap {
                self.gap_series.insert(id.clone());
            }
            if f.source.kind == crate::series::SeriesSourceKind::Dump {
                self.summary_series.insert(id.clone());
            }
            if let Some(h) = f.source.capture_harness() {
                self.capture_harness.insert(id.clone(), h.to_owned());
            } else if let Some(h) = f.source.harness {
                self.series_harness.insert(id.clone(), h.clone());
                self.harness_series.insert(h);
            }
        }
        self.unsealed_run = !integrity::is_sealed_run(run_dir);
        for t in integrity::verify(run_dir) {
            if t.file == REPORT_FILE {
                self.report_modified = true;
            } else {
                self.tamper.push(t);
            }
        }
        self
    }

    /// The harness a series is about: the one whose run measured it, or, for a summary series,
    /// the one whose capture files it was read from.
    pub fn harness_of_series(&self, series: &str) -> Option<&str> {
        self.series_harness
            .get(series)
            .or_else(|| self.capture_harness.get(series))
            .map(String::as_str)
    }

    /// Slices that hold lines the main ledger has not merged yet.
    pub fn unmerged_slices(&self) -> Vec<&SliceSummary> {
        self.slices
            .iter()
            .filter(|s| s.lines > self.ledger.merged_lines(&s.worker))
            .collect()
    }
}

/// What kind of thing blocks completeness.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BlockingKind {
    /// A finding in `candidate` or `under_test`.
    Finding,
    /// An open item without a resolution.
    OpenItem,
    /// A checklist item without an answer.
    ChecklistItem,
    /// The run is aborted or incomplete.
    Run,
    /// A protected file no longer matches the seal `dla` wrote.
    Integrity,
    /// A runtime's measurement queue is open: ranked candidates still need a workload that
    /// reaches them.
    Queue,
    /// A confirmed or strong leak-side finding grew when a harness fed it new keys, and
    /// nothing shows that a caller of the public API can do that.
    Trigger,
    /// A finding a passed growth column points at (or a detector hit with a site) that no
    /// alloc-test or measurement decided.
    Growth,
    /// A capture the tool failed at twice with the current driver, or whose tools could not be
    /// installed: it is not asked for again, and the run stays incomplete with it named.
    ToolFailed,
}

/// One thing that must be dispositioned, with the command that does it.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Eq)]
pub struct BlockingItem {
    /// What kind of item.
    pub kind: BlockingKind,
    /// Finding, open item or checklist item ID (the run ID for `run`).
    pub id: String,
    /// Short description.
    pub description: String,
    /// The command that clears it.
    pub fix: String,
}

/// Number of findings in each state.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StateCounts {
    /// `candidate`.
    pub candidate: usize,
    /// `under_test`.
    pub under_test: usize,
    /// `confirmed`.
    pub confirmed: usize,
    /// `strong`.
    pub strong: usize,
    /// `refuted`.
    pub refuted: usize,
    /// `suspected_static_only`.
    pub suspected_static_only: usize,
    /// `unresolved`.
    pub unresolved: usize,
}

impl StateCounts {
    /// This count less `other`, state by state (saturating).
    pub fn minus(&self, other: &StateCounts) -> StateCounts {
        StateCounts {
            candidate: self.candidate.saturating_sub(other.candidate),
            under_test: self.under_test.saturating_sub(other.under_test),
            confirmed: self.confirmed.saturating_sub(other.confirmed),
            strong: self.strong.saturating_sub(other.strong),
            refuted: self.refuted.saturating_sub(other.refuted),
            suspected_static_only: self
                .suspected_static_only
                .saturating_sub(other.suspected_static_only),
            unresolved: self.unresolved.saturating_sub(other.unresolved),
        }
    }

    /// The count for one state.
    pub fn get(&self, s: FindingState) -> usize {
        match s {
            FindingState::Candidate => self.candidate,
            FindingState::UnderTest => self.under_test,
            FindingState::Confirmed => self.confirmed,
            FindingState::Strong => self.strong,
            FindingState::Refuted => self.refuted,
            FindingState::SuspectedStaticOnly => self.suspected_static_only,
            FindingState::Unresolved => self.unresolved,
        }
    }

    /// Adds one finding in state `s`.
    pub fn bump(&mut self, s: FindingState) {
        let slot = match s {
            FindingState::Candidate => &mut self.candidate,
            FindingState::UnderTest => &mut self.under_test,
            FindingState::Confirmed => &mut self.confirmed,
            FindingState::Strong => &mut self.strong,
            FindingState::Refuted => &mut self.refuted,
            FindingState::SuspectedStaticOnly => &mut self.suspected_static_only,
            FindingState::Unresolved => &mut self.unresolved,
        };
        *slot += 1;
    }
}

/// Counts shown in the report header.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StatusCounts {
    /// All findings.
    pub enumerated: usize,
    /// Findings in confirmed, strong, refuted, suspected_static_only or unresolved.
    pub dispositioned: usize,
    /// Per-state counts of all findings, leak hypotheses and non-leak explanations alike.
    pub by_state: StateCounts,
    /// Per-state counts of the non-leak explanations (`N-*` siblings) alone; the leak
    /// hypotheses are `by_state` less this.
    #[serde(default)]
    pub non_leak: StateCounts,
    /// Open items without a resolution.
    pub open_items: usize,
    /// Checklist items without an answer.
    pub checklist_missing: usize,
    /// Checklist items in total.
    pub checklist_total: usize,
    /// True when something was measured: see [`measured`].
    pub measured: bool,
}

/// The result of the completeness gate.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Eq)]
pub struct ReportStatus {
    /// True iff nothing blocks.
    pub complete: bool,
    /// Blocking items in a stable order: findings, open items, checklist, run.
    pub blocking: Vec<BlockingItem>,
    /// Counts.
    pub counts: StatusCounts,
}

/// The arguments that disposition a finding or open item as unresolved, with the reason
/// the evidence supports: `inconclusive` when it was measured, else `not_exercised`.
/// `time_budget` is never pre-filled here: it is true only when the deadline is near.
fn resolve_args(reason: crate::finding::UnresolvedReason) -> String {
    format!("--as unresolved --reason {reason} --remedy \"<text>\"")
}

/// The item of an open queue: how many candidates wait, how much budget is left, which ones
/// are next and the command that targets them.
pub fn queue_item(q: &crate::queue::RuntimeQueue) -> BlockingItem {
    let (left, total) = q.minutes.unwrap_or((0, 0));
    let next: Vec<String> = q
        .batch
        .iter()
        .map(|f| match q.siblings.get(f) {
            Some(with) => format!("{f} (same owner as {with})"),
            None => f.to_string(),
        })
        .collect();
    let test_batch = !q.test_loop.batches.is_empty();
    let kind = if test_batch {
        "Next batch (test loop, nothing to write"
    } else if q.focus && q.missed.is_empty() && !q.second.is_empty() {
        "Next batch (second look"
    } else if q.focus {
        "Next batch (focus"
    } else {
        "Next batch ("
    };
    let next = if next.is_empty() {
        String::new()
    } else {
        match (&q.package, q.focus) {
            (Some(p), _) => format!(
                " {kind}{}all in package {}): {}.",
                if q.focus { ", " } else { "" },
                crate::queue::package_label(p),
                next.join(", ")
            ),
            (None, true) => format!(" {kind}): {}.", next.join(", ")),
            (None, false) if test_batch => format!(" {kind}): {}.", next.join(", ")),
            (None, false) => format!(" Next batch: {}.", next.join(", ")),
        }
    };
    let missed_note = if q.missed.is_empty() && !q.second.is_empty() {
        let ids: Vec<String> = q.second.keys().take(8).map(ToString::to_string).collect();
        format!(
            " Second look, a different driver for one flat run: {}.",
            ids.join(", ")
        )
    } else if q.missed.is_empty() {
        String::new()
    } else {
        use crate::harness::WiringCause;
        let miss_ids = || -> Vec<String> {
            q.missed
                .iter()
                .filter(|(_, m)| m.verdict != crate::trend::Verdict::NotWired)
                .take(8)
                .map(|(f, _)| f.to_string())
                .collect()
        };
        let miss_n = q
            .missed
            .values()
            .filter(|m| m.verdict != crate::trend::Verdict::NotWired)
            .count();
        let part = |ids: &[String], n: usize, head: &str| {
            if ids.is_empty() {
                String::new()
            } else {
                format!(
                    " {head}: {}{}.",
                    ids.join(", "),
                    if n > ids.len() {
                        format!(" and {} more", n - ids.len())
                    } else {
                        String::new()
                    }
                )
            }
        };
        // A target whose probe read nothing was not measured: it is not "missed". One part per
        // cause, because only the untracked and no-instance causes are driver fixes.
        let mut text = String::new();
        for cause in [
            WiringCause::Untracked,
            WiringCause::NoSize,
            WiringCause::Unrecorded,
            WiringCause::PathFailed,
            WiringCause::NoInstance,
            WiringCause::Partial,
        ] {
            let of_cause = || {
                q.missed
                    .iter()
                    .filter(|(_, m)| {
                        m.verdict == crate::trend::Verdict::NotWired && m.wiring_cause() == cause
                    })
                    .map(|(f, _)| f.to_string())
            };
            let n = of_cause().count();
            let ids: Vec<String> = of_cause().take(8).collect();
            let head = format!(
                "{} ({})",
                cause
                    .not_measured()
                    .replacen("not measured: ", "Not measured, ", 1),
                cause.advice().replace("<your T>", "<T>")
            );
            text.push_str(&part(&ids, n, &head));
        }
        text.push_str(&part(&miss_ids(), miss_n, "Missed once"));
        text
    };
    let lead = if test_batch {
        format!(" {}.", q.test_loop.sentence())
    } else if let Some(why) = &q.dotnet_refusal {
        format!(" The project's own tests do not run in a loop: {why}.")
    } else {
        String::new()
    };
    BlockingItem {
        kind: BlockingKind::Queue,
        id: q.runtime.clone(),
        description: format!(
            "{} candidate(s) of {} are ranked for measurement and not targeted yet; {left} of {total} budget minutes remain.{lead}{next}{}{missed_note}",
            q.pending.len(),
            q.runtime,
            if q.no_coverage.is_empty() {
                String::new()
            } else {
                format!(
                    " {} candidate(s) had a driver run with no coverage data: {}.",
                    q.no_coverage.len(),
                    crate::queue::NO_COVERAGE
                )
            }
        ),
        fix: if q.in_flight_test_loop
            && let Some(h) = &q.in_flight
        {
            format!(
                "dla harness run {h} (the project's own tests in a loop; nothing to fill), dla trend S<n>"
            )
        } else if let Some(first) = q.first_loop() {
            format!(
                "{first}{}, dla trend S<n>   (first the project's own tests in a loop, nothing to write; a line of the project that grows there gets a finding, the trend prints the command; then, for the candidates: {}, fill the hooks, dla harness run <H> --mode both, dla trend S<n>)",
                if first.starts_with("dla harness run") {
                    ""
                } else {
                    ", dla harness run <H>"
                },
                crate::queue::batch_command(&q.runtime, false)
            )
        } else if test_batch {
            format!(
                "{}, dla harness run <H>, dla trend S<n>   (the project's own tests in a loop; nothing to fill; then, for the candidates that need a driver: {}, fill the hooks, dla harness run <H> --mode both, dla trend S<n>)",
                q.batch_command,
                crate::queue::batch_command(&q.runtime, false)
            )
        } else if let (Some(h), true) = (&q.in_flight, q.batch.is_empty()) {
            format!(
                "fill the hooks of {h} so each unit reaches the targets listed in its driver with a new key, {}, dla trend S<n>",
                q.command
            )
        } else {
            format!(
                "{}, fill the hooks so each unit reaches the listed targets with a new key, dla harness run <H> --mode both, dla trend S<n>",
                q.batch_command
            )
        },
    }
}

/// The fix text for a run that is aborted or incomplete, by the reason it was stamped.
fn incomplete_fix(view: &RunView) -> String {
    let reason = view.state.incomplete_reason.as_deref().unwrap_or("");
    if view.state.status == RunStatus::Incomplete
        && reason.starts_with(crate::merge::UNFINISHED_REASON)
    {
        "let the unfinished workers end (dla --worker <name> ledger done), then dla ledger merge"
            .to_owned()
    } else if view.state.status == RunStatus::Incomplete
        && reason.starts_with(crate::gate::STOP_BLOCKED_REASON)
    {
        "the stop hook stamped this run: the report lists what was still open. Disposition those items (dla ledger resolve <F> --as unresolved --reason <reason> --remedy \"<text>\") and run dla report, or dla run init to start a new run"
            .to_owned()
    } else {
        "dla run init".to_owned()
    }
}

/// Applies the gate: COMPLETE iff nothing blocks. An `unresolved` finding with a
/// valid reason does not block. A finding merged into another worker's (`finding_merged`)
/// is neither enumerated nor dispositioned: its twin carries it.
pub fn status(view: &RunView) -> ReportStatus {
    status_for(view, None)
}

/// [`status`] for the gate of `worker`: the same items, and the fix of a finding that waits
/// for a harness names the Python test loop first when the worker's own queue has it as its
/// first step (the test files are found where the worker's discovery put them).
pub fn status_for(view: &RunView, worker: Option<&str>) -> ReportStatus {
    let mut blocking = Vec::new();
    let mut counts = StatusCounts::default();
    // The harness step per runtime, computed once for the pass (see `open_finding_step`).
    let mut step_cache = std::collections::BTreeMap::new();
    let mut only_runtime = None;

    // The measurement queue: one item per runtime with an open queue leads the list, and a
    // pending candidate's fix is the batch command, never the close.
    let queues = crate::queue::queues(view, None);
    // While the Python test loop is a queue's first step, the fix of a finding that waits for
    // a harness is the queue item's: the loop first, then the driver batch.
    let mut loops = std::collections::BTreeMap::new();
    for q in queues.iter().filter(|q| q.open()) {
        blocking.push(queue_item(q));
    }
    // Parked captures are run-level: a worker's slice does not carry them.
    if worker.is_none() {
        for (_, m) in crate::gate::parked_items(view) {
            blocking.push(BlockingItem {
                kind: BlockingKind::ToolFailed,
                id: m.id,
                description: m.description,
                fix: m.fix,
            });
        }
    }
    let own;
    let loop_queues = if worker.is_some() {
        own = crate::queue::queues(view, worker);
        &own
    } else {
        &queues
    };
    for q in loop_queues
        .iter()
        .filter(|q| q.open() && q.first_loop().is_some())
    {
        loops.insert(q.runtime.clone(), queue_item(q).fix);
    }
    // Right after the queue: a leak that grew under direct injection and whose trigger is
    // not checked.
    blocking.extend(crate::trigger::items(view));
    // Growth the run measured and nobody decided (a passed column points at the finding, a
    // detector hit names a site): listed with the commands that decide it.
    let grown = crate::grown::grown_unmeasured(view);
    blocking.extend(crate::grown::items(view, &grown));
    let queue_on = view.state.queue && view.run_dir.is_some();
    let ranked: std::collections::BTreeMap<_, _> = if queue_on {
        crate::queue::ranked(view)
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect()
    } else {
        std::collections::BTreeMap::new()
    };

    for f in view.ledger.findings() {
        // A duplicate merged into another worker's finding is counted there.
        if view.ledger.merged_into(&f.id).is_some() {
            continue;
        }
        counts.enumerated += 1;
        counts.by_state.bump(f.state);
        if f.polarity() == crate::finding::Polarity::NonLeak {
            counts.non_leak.bump(f.state);
        }
        if f.state.is_dispositioned() {
            counts.dispositioned += 1;
        } else {
            // A finding whose column grew was measured: it is never `not_exercised`, even when
            // the growth evidence lists only the columns whose gate passed.
            let reason = if grown.iter().any(|g| g.finding == f.id) {
                crate::finding::UnresolvedReason::Inconclusive
            } else {
                view.ledger.supported_reason(&f.id)
            };
            // Where the ledger would refuse that close for an unrun, unbuilt or missing
            // harness, the fix is the step that clears the rule.
            let step = crate::gate::open_finding_step(
                view,
                f,
                reason,
                &mut step_cache,
                &mut only_runtime,
                &loops,
            );
            let pending_in = ranked
                .get(&f.id)
                .filter(|r| r.state == FindingState::Candidate)
                .and_then(|r| r.runtime.as_ref())
                .and_then(|rt| queues.iter().find(|q| &q.runtime == rt && q.open()))
                .filter(|q| q.pending.contains(&f.id));
            // An alloc-test that favors leak decided it: the fix is the route to confirm.
            let fix = if let Some(route) = crate::grown::route_for(view, &f.id) {
                route.fix()
            } else if let Some(g) = grown.iter().find(|g| g.finding == f.id) {
                g.commands().join("   then   ")
            } else if let Some(q) = pending_in {
                // A candidate with no test class waits for a driver while the test loop runs.
                match loops.get(&q.runtime) {
                    // Only a step that would generate a harness gives way to the loop: a
                    // harness that is generated and waits for its hooks or its run keeps
                    // its own command.
                    Some(first) if q.after_loop == q.batch_command => first.clone(),
                    _ => q.command_for(&f.id),
                }
            } else if let Some(step) = step {
                step
            } else if queue_on
                && f.state == FindingState::Candidate
                && reason != crate::finding::UnresolvedReason::Inconclusive
            {
                "dla ledger close-rest".to_owned()
            } else {
                format!("dla ledger resolve {} {}", f.id, resolve_args(reason))
            };
            blocking.push(BlockingItem {
                kind: BlockingKind::Finding,
                id: f.id.to_string(),
                description: format!("finding {} is {} and has no disposition", f.id, f.state),
                fix,
            });
        }
    }
    for o in view.ledger.open_items() {
        if o.resolution.is_none() {
            counts.open_items += 1;
            blocking.push(BlockingItem {
                kind: BlockingKind::OpenItem,
                id: o.item.id.to_string(),
                description: format!(
                    "open item {}: {}",
                    o.item.id,
                    crate::gate::open_item_text(view, &o.item.id.to_string(), &o.item.text)
                ),
                fix: format!(
                    "dla ledger resolve {} {}",
                    o.item.id,
                    resolve_args(view.ledger.open_item_supported_reason(&o.item.id))
                ),
            });
        }
    }
    counts.checklist_total = view.checklist.len();
    for c in &view.checklist {
        if c.answer.is_none() {
            counts.checklist_missing += 1;
            blocking.push(BlockingItem {
                kind: BlockingKind::ChecklistItem,
                id: c.item.id.clone(),
                description: format!(
                    "checklist item {} is unanswered: {}",
                    c.item.id, c.item.question
                ),
                fix: format!(
                    "dla ledger resolve {} --status answered --evidence E1",
                    c.item.id
                ),
            });
        }
    }
    if matches!(
        view.state.status,
        RunStatus::Aborted | RunStatus::Incomplete
    ) {
        let why = view
            .state
            .incomplete_reason
            .as_deref()
            .map(|r| format!(": {r}"))
            .unwrap_or_default();
        blocking.push(BlockingItem {
            kind: BlockingKind::Run,
            id: view.state.run_id.clone(),
            description: format!("run is {}{why}", view.state.status),
            fix: incomplete_fix(view),
        });
    }
    for t in &view.tamper {
        // A write killed before its seal is not an edit: a merge (or the worker's next
        // write) settles it.
        let interrupted = view
            .run_dir
            .as_deref()
            .is_some_and(|d| crate::integrity::interrupted(d, &t.file));
        let (what, fix) = if interrupted {
            (
                "a dla write of this file was interrupted before it was sealed",
                "dla ledger merge (a worker's own dla ledger done also settles its slice)"
                    .to_owned(),
            )
        } else {
            (
                "",
                "restore the file from a copy, or, if the change is intended, dla run reseal --reason \"<why the file changed outside dla>\""
                    .to_owned(),
            )
        };
        let note = if what.is_empty() {
            String::new()
        } else {
            format!(" ({what})")
        };
        blocking.push(BlockingItem {
            kind: BlockingKind::Integrity,
            id: t.file.clone(),
            description: format!("tamper: {}{note}", t.describe()),
            fix,
        });
    }
    counts.measured = measured(view).any();
    ReportStatus {
        complete: blocking.is_empty(),
        blocking,
        counts,
    }
}

/// What the run measured, as opposed to read. Every count comes from ledger evidence
/// whose authority is `test`, `live` or `dump` (run-config and probe records never
/// count), plus the coverage manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Measured {
    /// Harness runs: measured `workload` records (what `dla harness run` writes; workload
    /// discovery and `dla harness gen` records are static and do not count), or the
    /// coverage workers that record iterations or exercised entry points when there are
    /// more.
    pub harness_runs: usize,
    /// Series: the run's non-gap series files (a derived `gap` series is not counted).
    /// `dla trend` and the summarizers write several growth-series records per series, so
    /// records are not counted; only a view with no series files at all (not loaded from
    /// a run directory) falls back to its measured `growth-series` and `unit-count-series`
    /// records.
    pub series: usize,
    /// Captures: measured records of a capture kind (retention paths, allocation stacks,
    /// histogram diffs, blocked-stack profiles, unreachable-at-exit and should-be-dead
    /// sets, non-heap readings, attached artifacts). Residual rows, discriminator results,
    /// interventions and the split `dla gap` writes for a series are analysis, not captures, and are not counted.
    pub captures: usize,
    /// True when a coverage worker row records iterations or exercised entry points.
    pub exercised: bool,
    /// Measured ledger records of any kind (the counts above keep only some of them).
    pub records: usize,
}

impl Measured {
    /// True when anything was measured.
    pub fn any(&self) -> bool {
        self.records > 0 || self.exercised
    }
}

/// True for a record that measures something: authority `test`, `live` or `dump`, and a
/// kind that is neither `run-config` nor `probe`. A `workload` record counts here (the
/// harness ran); whether it says anything about one finding is a separate question.
pub fn is_measurement(e: &EvidenceRecord) -> bool {
    matches!(
        e.authority,
        Authority::Test | Authority::Live | Authority::Dump
    ) && !matches!(e.kind, EvidenceKind::RunConfig | EvidenceKind::Probe)
}

/// What the run measured. A pure function of the view, so the report, `dla run status`
/// and the stop hook agree. Static hits, census holders, the probe, workload discovery and
/// a generated (never run) harness measure nothing.
pub fn measured(view: &RunView) -> Measured {
    let mut m = Measured::default();
    let mut series_records = 0;
    for e in view.ledger.evidence() {
        if !is_measurement(e) {
            continue;
        }
        m.records += 1;
        match e.kind {
            EvidenceKind::Workload => m.harness_runs += 1,
            EvidenceKind::GrowthSeries | EvidenceKind::UnitCountSeries => series_records += 1,
            EvidenceKind::Residual | EvidenceKind::Discriminator | EvidenceKind::Intervention => {}
            // `dla gap S` records the split of a series as a non-heap record naming the
            // derived gap series: analysis of a series already counted, not a reading.
            EvidenceKind::NonHeap
                if e.result
                    .get("derived")
                    .and_then(|d| d.as_str())
                    .is_some_and(|d| view.gap_series.contains(d)) => {}
            _ => m.captures += 1,
        }
    }
    let files = view
        .series_ids
        .iter()
        .filter(|id| !view.gap_series.contains(*id))
        .count();
    m.series = if view.series_ids.is_empty() {
        series_records
    } else {
        files
    };
    let workers = view.coverage.as_ref().map_or(0, |c| {
        c.workers
            .values()
            .filter(|w| w.iterations.is_some_and(|n| n > 0) || !w.entry_points.exercised.is_empty())
            .count()
    });
    m.exercised = workers > 0;
    m.harness_runs = m.harness_runs.max(workers);
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view_of(series: &[(&str, serde_json::Value)]) -> RunView {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::create(dir.path()).unwrap();
        std::fs::create_dir_all(dir.path().join("series")).unwrap();
        for (id, source) in series {
            std::fs::write(
                dir.path().join(format!("series/{id}.json")),
                serde_json::json!({"id": id, "source": source, "axis": "n",
                    "columns": [], "points": []})
                .to_string(),
            )
            .unwrap();
        }
        let state = RunState::init("/p", None, 3600, None, crate::state::now_utc()).unwrap();
        RunView::new(state, ledger, None).with_disk_facts(dir.path())
    }

    #[test]
    fn a_summary_series_names_its_harness_without_being_a_run_of_it() {
        let v = view_of(&[
            (
                "S1",
                serde_json::json!({"kind": "harness", "harness": "H1"}),
            ),
            ("S2", serde_json::json!({"kind": "dump", "harness": "H4"})),
            ("S3", serde_json::json!({"kind": "dump"})),
        ]);
        // What a run of a harness wrote.
        assert_eq!(v.series_harness.get("S1").map(String::as_str), Some("H1"));
        assert!(v.harness_series.contains("H1"));
        // What was read from the captures of a harness: about it, never a run of it (the
        // attempts, the runs a queue counts and the budget rules read only the first).
        assert!(!v.series_harness.contains_key("S2"));
        assert!(!v.harness_series.contains("H4"));
        assert_eq!(v.capture_harness.get("S2").map(String::as_str), Some("H4"));
        assert_eq!(v.harness_of_series("S1"), Some("H1"));
        assert_eq!(v.harness_of_series("S2"), Some("H4"));
        assert_eq!(v.harness_of_series("S3"), None);
        assert!(v.summary_series.contains("S2") && v.summary_series.contains("S3"));
    }
}
