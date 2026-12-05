//! Trend reports: `.dla/<run>/trend/T<n>.json`, and the bounded summary `dla trend`
//! writes into the `result` of its growth evidence.
//!
//! The statistics themselves live in `dla-stats`; this module holds the file format
//! and the summary shape the ledger reads when it checks the growth gate.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use dla_stats::{
    EveryDelta, GateThresholds, GateVerdict, HalfSplit, MannKendall, TheilSen, TrendShape,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    error::Error,
    finding::{Region, Shape},
    fsutil::{to_pretty_json, write_atomic},
    ids::FindingId,
    series::{ColumnKind, IN_RUN_LIVE_HEAP_COLUMNS, SeriesRegion, Unit, numbered},
    version::{SchemaError, SchemaErrorKind, read_version},
};

/// Schema version of a trend file.
pub const TREND_SCHEMA_VERSION: u32 = 1;
/// Directory (inside the run directory) holding trend files.
pub const TREND_DIR: &str = "trend";

fn default_one() -> u32 {
    TREND_SCHEMA_VERSION
}

/// The trend of one series column over its post-warm-up points.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct ColumnTrend {
    /// Column name.
    pub name: String,
    /// Unit of the column.
    pub unit: Unit,
    /// Gauge or counter.
    pub kind: ColumnKind,
    /// Region of the column.
    pub region: SeriesRegion,
    /// `file:line` the column is tied to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    /// Finding the column was probed for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding: Option<FindingId>,
    /// Findings whose site matches the column.
    #[serde(default)]
    pub candidates: Vec<FindingId>,
    /// Post-warm-up points with a value.
    pub n: u32,
    /// Mann-Kendall test.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mk: Option<MannKendall>,
    /// Theil-Sen slope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sen: Option<TheilSen>,
    /// Slopes of the two halves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub halves: Option<HalfSplit>,
    /// Every-delta rule (counters only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_delta: Option<EveryDelta>,
    /// Robust residual standard deviation around the Sen fit.
    pub noise: f64,
    /// Slope times the x span of the post-warm-up points.
    pub rise: f64,
    /// Shape of the curve.
    pub shape: TrendShape,
    /// Gate verdict.
    pub gate: GateVerdict,
    /// Why the gate failed, one reason per failed condition.
    #[serde(default)]
    pub gate_failed: Vec<String>,
    /// Why the gate passed though its slope test would have failed it (a gauge that grew in steps
    /// that come further apart: its flat end is shorter than the next step is expected to be).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_note: Option<String>,
    /// Set on a column of a capture series (`dla summarize`) that passed because its block count
    /// was one constant positive number whose bytes grew at every capture: a buffer that is
    /// resized, not added to. The count column of such a site reads `resized` here, not flat.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resized: bool,
}

impl ColumnTrend {
    /// Orders by the Sen slope, the larger first; a column without a slope comes last.
    pub fn larger_slope_first(&self, other: &Self) -> std::cmp::Ordering {
        match (self.sen, other.sen) {
            (Some(a), Some(b)) => b.slope.total_cmp(&a.slope),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
    }
}

/// `trend/T<n>.json`.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct TrendReport {
    /// Schema version (1).
    #[serde(default = "default_one")]
    pub schema_version: u32,
    /// `T2`.
    pub id: String,
    /// The series analysed (`S3`).
    pub series: String,
    /// Thresholds the gate used.
    pub thresholds: GateThresholds,
    /// One entry per analysed column.
    pub columns: Vec<ColumnTrend>,
    /// One verdict per declared target of the series' harness and per candidate an
    /// automatic probe of that harness stands for (`dla trend` computes them once; nothing
    /// recomputes them later).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<TargetVerdict>,
}

/// The live heap columns of a series, in the order an alloc-test summarizes the heap region by
/// (the first one the series has): the bytes a runtime holds right now, never a high-water mark
/// (`native.peak_bytes`, `os.vm_hwm`) or a process column (`os.rss`, `os.vm_data`).
pub const LIVE_HEAP_COLUMNS: [&str; 6] = [
    "jvm.heap_used",
    "go.heap_live",
    "node.heap_used",
    "py.traced",
    "native.live_bytes",
    "dotnet.heap_used",
];

/// True for a live heap column ([`LIVE_HEAP_COLUMNS`], and the runtime heap read while the
/// workload ran, [`IN_RUN_LIVE_HEAP_COLUMNS`]).
pub fn is_live_heap_column(name: &str) -> bool {
    IN_RUN_LIVE_HEAP_COLUMNS.contains(&name) || LIVE_HEAP_COLUMNS.contains(&name)
}

/// How far a column leads in a passed list: a live heap column first, then the other heap
/// columns (`native.peak_bytes`, `go.heap_*`, `jvm.nmt.*`, `py.*`, site columns), then the
/// process columns (`os.*`) and the rest.
pub fn column_lead_rank(name: &str, region_is_heap: bool) -> u8 {
    if is_live_heap_column(name) {
        0
    } else if region_is_heap {
        1
    } else {
        2
    }
}

/// What a run showed about one targeted finding.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// A column tied to the finding passed the gate.
    Grew,
    /// A probe column of the finding did not pass, and its values are not all equal.
    Changed,
    /// No probe and no column tied to the finding, but the harness made for it measured a
    /// growth of its live heap (a region-primary live column passed) and the finding's writer
    /// lines ran: a lead, not a measurement of its holder. An alloc-test on the harness decides
    /// it. Not settled by the queue and never credited to a finding before that decision.
    GrewUntied,
    /// A probe column of the finding stayed at one value.
    Constant,
    /// The harness has a probe for the finding and the series has no column for it.
    NotLoaded,
    /// The harness has a probe for the finding and the probe read nothing because it was never
    /// wired to an object to read (a Go field probe with no tracked object, or a tracked field
    /// with no readable size). The code may or may not have run: not measured. It is not a miss.
    NotWired,
    /// No probe: the function enclosing the site or a writer ran.
    Executed,
    /// No probe: none of those functions ran.
    NotExecuted,
    /// No probe: the function ran, and the lines that add to the holder did not (each has a
    /// known count of 0 in the coverage run, or the units barely reach them).
    WriterNotExecuted,
    /// Nothing can tell.
    Unknown,
}

impl Verdict {
    /// The name as printed.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Grew => "grew",
            Self::Changed => "changed",
            Self::GrewUntied => "grew_untied",
            Self::Constant => "constant",
            Self::NotLoaded => "not_loaded",
            Self::NotWired => "not_wired",
            Self::Executed => "executed",
            Self::NotExecuted => "not_executed",
            Self::WriterNotExecuted => "writer_not_executed",
            Self::Unknown => "unknown",
        }
    }
}

/// One finding's verdict in a trend report.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct TargetVerdict {
    /// The finding.
    pub finding: FindingId,
    /// The verdict.
    pub verdict: Verdict,
    /// The column the verdict rests on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// One short sentence a reader can act on.
    pub detail: String,
    /// True when the finding is a declared target of the harness (not only a candidate an
    /// automatic probe stands for).
    #[serde(default)]
    pub declared: bool,
    /// The lines that add to the holder and how often each ran in the run's coverage, for a
    /// verdict `writer_not_executed` (empty for any other).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writers: Vec<WriterCount>,
    /// True when the adding lines and the remover lines of the target were all counted and the
    /// removers ran at least as often as the adders did: the unit took only paths that remove, so
    /// a flat holder says nothing (see [`UNDONE_TEXT`]). Read as a miss by the queue.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undone: bool,
    /// True when a second look of a holder kept per thread read `constant` and the threads it
    /// ran on do not show a reused thread (see [`threads_miss_text`]). Read as a miss.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub threads_missed: bool,
}

/// The sentence a verdict gets when every add of the unit was undone.
pub const UNDONE_TEXT: &str = "every add was undone: the unit took only paths that remove; take a way out listed under the target in some units";

/// The counts sentence of a detail: `adders ran {a} times, removers {r} times`.
pub fn counts_text(adders: u64, removers: u64) -> String {
    format!("adders ran {adders} times, removers {removers} times")
}

/// Reads the two counts back from a detail that has [`counts_text`].
pub fn counts_of(detail: &str) -> Option<(u64, u64)> {
    let rest = detail.split_once("adders ran ")?.1;
    let (a, rest) = rest.split_once(" times, removers ")?;
    let r = rest.split_once(" times")?.0;
    Some((a.trim().parse().ok()?, r.trim().parse().ok()?))
}

/// How a driver of `runtime` spells the thread helper: Python `dla_on("pool")` and
/// `dla_on("fresh")`, .NET `On("pool")` and `On("shared")`, the others `on("pool")` and
/// `on("shared")`.
fn thread_helper_names(runtime: crate::runtime::Runtime) -> (&'static str, &'static str) {
    if runtime == crate::runtime::Runtime::Python {
        (r#"dla_on("pool") and dla_on("fresh")"#, "dla_on(...)")
    } else if runtime == crate::runtime::Runtime::Dotnet {
        (r#"On("pool") and On("shared")"#, "On(...)")
    } else {
        (r#"on("pool") and on("shared")"#, "on(...)")
    }
}

/// The detail of a second look of a holder kept per thread that ran no unit on a reused thread.
pub fn threads_miss_text(tasks: u64, distinct: u64, runtime: crate::runtime::Runtime) -> String {
    let (route, _) = thread_helper_names(runtime);
    format!(
        "no thread was reused: the units ran {tasks} tasks on {distinct} threads; route the unit through {route}"
    )
}

/// The detail when a JVM or Python second look of such a holder counted no threads at all.
pub fn threads_none_text(runtime: crate::runtime::Runtime) -> String {
    let (route, any) = thread_helper_names(runtime);
    format!(
        "no thread was reused: the run counted no unit threads; the helper {any} is how the tool counts threads; route the unit through {route}"
    )
}

/// The detail when a JVM or Python second look of such a holder counted no threads because its
/// series ended early, before the last round wrote the thread counts.
pub fn threads_early_text(runtime: crate::runtime::Runtime) -> String {
    let (route, any) = thread_helper_names(runtime);
    format!(
        "no thread was reused: the series ended early before the thread counts were written; the helper {any} is how the tool counts threads; route the unit through {route} and keep the unit short enough for the series to reach its last round"
    )
}

/// True when the threads a second look ran on show a reused thread: at least two threads, and a
/// tenth of the tasks or more on a thread that had already run one.
pub fn threads_reused(tasks: u64, distinct: u64, reused: u64) -> bool {
    distinct >= 2 && reused.saturating_mul(10) >= tasks
}

/// How often one writer line ran in a coverage run.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Eq)]
pub struct WriterCount {
    /// Project-relative file.
    pub file: String,
    /// 1-based line.
    pub line: u32,
    /// Executions in the coverage run; `None` when the line could not be counted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
}

impl TrendReport {
    /// `<run_dir>/trend/<id>.json`.
    pub fn path_in(run_dir: &Path, id: &str) -> PathBuf {
        run_dir.join(TREND_DIR).join(format!("{id}.json"))
    }

    /// Loads `<run_dir>/trend/<id>.json`.
    pub fn load(run_dir: &Path, id: &str) -> Result<Self, Error> {
        let path = Self::path_in(run_dir, id);
        let text = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        let malformed = |message: String| Error::Malformed {
            path: path.clone(),
            message,
        };
        let doc: Value = serde_json::from_str(&text).map_err(|e| malformed(e.to_string()))?;
        if let Some(found) = read_version(&doc)
            && found > TREND_SCHEMA_VERSION
        {
            return Err(Error::Schema(SchemaError {
                what: format!("{id}.json"),
                found,
                supported: TREND_SCHEMA_VERSION,
                kind: SchemaErrorKind::Newer,
            }));
        }
        serde_json::from_value(doc).map_err(|e| malformed(e.to_string()))
    }

    /// Every readable `trend/T<n>.json` of the run, in numeric order. A file that cannot be
    /// read is skipped.
    pub fn load_all(run_dir: &Path) -> Vec<Self> {
        let Ok(entries) = fs::read_dir(run_dir.join(TREND_DIR)) else {
            return Vec::new();
        };
        let mut ids: Vec<(u32, String)> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let id = name.strip_suffix(".json")?.to_owned();
                numbered('T', &id).map(|n| (n, id))
            })
            .collect();
        ids.sort();
        ids.into_iter()
            .filter_map(|(_, id)| Self::load(run_dir, &id).ok())
            .collect()
    }

    /// Writes `<run_dir>/trend/<id>.json` atomically.
    pub fn save(&self, run_dir: &Path) -> Result<PathBuf, Error> {
        let path = Self::path_in(run_dir, &self.id);
        if numbered('T', &self.id).is_none() {
            return Err(Error::Malformed {
                path,
                message: format!("trend id {:?} is not T<n>", self.id),
            });
        }
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        }
        write_atomic(&path, to_pretty_json(self).as_bytes())?;
        Ok(path)
    }
}

/// The finding shape a trend shape stands for: steady, stair, spike and plateau map;
/// the others (flat, declining, insufficient) describe no leak shape.
pub fn finding_shape(shape: TrendShape) -> Option<Shape> {
    match shape {
        TrendShape::Steady => Some(Shape::Steady),
        TrendShape::Stair => Some(Shape::Stair),
        TrendShape::Spike => Some(Shape::Spike),
        TrendShape::Plateau => Some(Shape::Plateau),
        TrendShape::Insufficient | TrendShape::Flat | TrendShape::Declining => None,
    }
}

/// The finding region a series region stands for; `process` maps to none.
pub fn finding_region(region: SeriesRegion) -> Option<Region> {
    match region {
        SeriesRegion::Heap => Some(Region::Heap),
        SeriesRegion::OffHeap => Some(Region::OffHeap),
        SeriesRegion::NonHeap => Some(Region::NonHeap),
        SeriesRegion::Process => None,
    }
}

/// One entry of the `passed` list in a growth evidence `result`.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Default)]
pub struct PassedColumn {
    /// Column name.
    #[serde(default)]
    pub column: String,
    /// Region of the column; absent in records written by older or foreign tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<SeriesRegion>,
    /// `file:line` the column is tied to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    /// Finding the column was probed for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding: Option<String>,
    /// Findings whose site matches the column.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<String>,
    /// Theil-Sen slope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slope: Option<f64>,
    /// Lower end of the slope interval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lo: Option<f64>,
    /// One-sided Mann-Kendall p-value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p: Option<f64>,
    /// Second-half to first-half slope ratio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratio: Option<f64>,
    /// Curve shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape: Option<TrendShape>,
    /// Unit of the column, when the writer recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<Unit>,
    /// The column of a capture series passed as one constant number of blocks whose bytes grew
    /// at every capture (a buffer that is resized).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resized: bool,
}

/// True when the probe column `column` (`probe:<Class>.<field>`, optionally with a
/// `.size`, `.bytes` or `.classes` suffix; `.classes` is the classes a probed JVM class loader
/// defined) measures the holder named `owner` (`<Class>.<field>`,
/// possibly package-qualified). A probe column matches when the names are equal or one is
/// a trailing run of dotted components of the other (probes may be named without the
/// package). A heap-dump column (`holder:<key>[.count]`) always carries the qualified
/// name, so it matches only the same holder: equal names after
/// [`crate::attribution::canonical`], never a same-named holder of another package.
pub fn probe_column_matches_owner(column: &str, owner: &str) -> bool {
    let name = if let Some(n) = column.strip_prefix("probe:") {
        n
    } else if let Some(n) = column.strip_prefix("holder:") {
        let n = n.strip_suffix(".count").unwrap_or(n);
        let owner = owner.trim();
        return !owner.is_empty()
            && match (
                crate::attribution::canonical(n),
                crate::attribution::canonical(owner),
            ) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            };
    } else {
        return false;
    };
    let stem = ["size", "bytes", "classes", "instances", "max", "reachable"]
        .iter()
        .find_map(|s| name.strip_suffix(s).and_then(|n| n.strip_suffix('.')));
    let dotted_suffix = |long: &str, short: &str| {
        long == short
            || long
                .strip_suffix(short)
                .is_some_and(|rest| rest.ends_with('.'))
    };
    let owner = owner.trim();
    !owner.is_empty()
        && [Some(name), stem]
            .into_iter()
            .flatten()
            .any(|n| !n.is_empty() && (dotted_suffix(owner, n) || dotted_suffix(n, owner)))
}

impl PassedColumn {
    /// True when the column is tied to the finding `id` with `site`: by its `finding`,
    /// by an equal site, or by listing the finding among its candidates. `dla trend`
    /// lists as candidates the findings at the column's site, in its enclosing body, or with a
    /// census writer at exactly that site (for a per-site count column of listeners, timers or
    /// goroutines: only the findings at that line); a finding that only shares the file is
    /// never listed, so this method does not re-check the candidates.
    pub fn tied_to(&self, id: &FindingId, site: Option<&str>) -> bool {
        let id = id.to_string();
        self.finding.as_deref() == Some(id.as_str())
            || site.is_some() && self.site.as_deref() == site
            || self.candidates.contains(&id)
    }

    /// [`Self::tied_to`], or a probe column named after the finding's `owner`
    /// (`probe:Audit.trail` for the owner `shop.codec.Audit.trail`).
    pub fn tied_to_owner(&self, id: &FindingId, site: Option<&str>, owner: Option<&str>) -> bool {
        self.tied_to(id, site) || owner.is_some_and(|o| probe_column_matches_owner(&self.column, o))
    }
}

/// The bounded `result` of a `growth-series` or `unit-count-series` evidence.
///
/// Parsing is lenient: any field may be missing, and unknown fields are ignored.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Default)]
pub struct GrowthSummary {
    /// Trend ID (`T2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trend: Option<String>,
    /// Series ID (`S3`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series: Option<String>,
    /// Workload ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<String>,
    /// Key mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Axis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub axis: Option<String>,
    /// Post-warm-up points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    /// Columns that passed the gate, most important first.
    #[serde(default)]
    pub passed: Vec<PassedColumn>,
    /// Number of columns that failed the gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<u32>,
    /// Of the failed columns, how many are not whole-process columns
    /// ([`crate::gate::is_whole_process`]): the ones a finding could be made from. Zero
    /// with no passed column means the trend measured only the process. Absent in a record
    /// written before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_beyond_process: Option<u32>,
    /// Count of columns per shape.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub shapes: BTreeMap<String, u32>,
    /// `pass` when at least one column of this kind passed. Written by `dla trend` only;
    /// the raw `growth-series` record of `dla sample` has no gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateVerdict>,
    /// How many passed columns were cut to keep the result bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<u32>,
    /// The verdicts `dla trend` gave the declared targets of the series' harness, so the
    /// ledger rule "a measurement tied to the finding" can read them from evidence alone.
    /// Absent in a record written before it existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<GrowthTarget>,
}

/// One declared target's verdict as the growth evidence of `dla trend` carries it.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct GrowthTarget {
    /// The finding.
    pub finding: FindingId,
    /// The verdict.
    pub verdict: Verdict,
    /// True when the harness declared the finding a target (an automatic probe's candidate
    /// is not a measurement of it).
    #[serde(default)]
    pub declared: bool,
}

impl GrowthTarget {
    /// True for a verdict that measured the finding's own code or holder: `constant`,
    /// `changed` or `executed`. `not_executed`, `writer_not_executed`, `not_loaded` and `unknown` measured nothing
    /// of it, and `grew` is a growth column the ledger reads as such.
    pub fn is_measurement(&self) -> bool {
        self.declared
            && matches!(
                self.verdict,
                Verdict::Constant | Verdict::Changed | Verdict::Executed
            )
    }
}

impl GrowthSummary {
    /// Reads a summary from an evidence `result`; `None` when it is not an object of
    /// this shape (for example a `gate` that is neither `pass` nor `fail`).
    pub fn from_result(result: &Value) -> Option<Self> {
        if !result.is_object() {
            return None;
        }
        serde_json::from_value(result.clone()).ok()
    }

    /// True when the top-level gate says `pass`.
    pub fn passed_gate(&self) -> bool {
        self.gate == Some(GateVerdict::Pass)
    }

    /// The first passing column bound to the finding `id` (or `site`), else the first
    /// passing column.
    pub fn best_column(&self, id: &FindingId, site: Option<&str>) -> Option<&PassedColumn> {
        self.best_column_for(id, site, None)
    }

    /// [`Self::best_column`], also tying a probe column to the finding's `owner`.
    pub fn best_column_for(
        &self,
        id: &FindingId,
        site: Option<&str>,
        owner: Option<&str>,
    ) -> Option<&PassedColumn> {
        self.passed
            .iter()
            .find(|c| c.tied_to_owner(id, site, owner))
            .or_else(|| self.passed.first())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_not_wired_verdict_is_its_own_name_in_json_and_the_schema() {
        assert_eq!(
            serde_json::to_string(&Verdict::NotWired).unwrap(),
            "\"not_wired\""
        );
        assert_eq!(Verdict::NotWired.as_str(), "not_wired");
        let back: Verdict = serde_json::from_str("\"not_wired\"").unwrap();
        assert_eq!(back, Verdict::NotWired);
        let schema = serde_json::to_string(&schemars::schema_for!(TrendReport)).unwrap();
        assert!(schema.contains("not_wired"), "{schema}");
    }

    #[test]
    fn a_probe_column_ties_to_the_owner_of_a_finding() {
        assert!(probe_column_matches_owner(
            "probe:Audit.trail",
            "shop.codec.Audit.trail"
        ));
        assert!(probe_column_matches_owner(
            "probe:Audit.trail.size",
            "shop.codec.Audit.trail"
        ));
        assert!(probe_column_matches_owner(
            "probe:Audit.trail.bytes",
            "Audit.trail"
        ));
        assert!(probe_column_matches_owner(
            "probe:shop.codec.Audit.trail",
            "Audit.trail"
        ));
        assert!(probe_column_matches_owner("probe:Cache.size", "Cache.size"));
        // The siblings of a Python instance probe tie by their owner.
        for suffix in ["instances", "max", "reachable"] {
            assert!(
                probe_column_matches_owner(
                    &format!("probe:pkg.Reg._items.{suffix}"),
                    "pkg.Reg._items"
                ),
                "{suffix}"
            );
        }
        // The classes a probed class loader defined are a measure of that holder.
        assert!(probe_column_matches_owner(
            "probe:quotes.PricingRules.LOADER.classes",
            "PricingRules.LOADER"
        ));
        assert!(!probe_column_matches_owner(
            "probe:quotes.PricingRules.LOADER.classes",
            "quotes.PricingRules.OTHER"
        ));
        assert!(!probe_column_matches_owner(
            "probe:Audit.trail",
            "shop.codec.Audit.other"
        ));
        assert!(!probe_column_matches_owner(
            "probe:Audit.trail",
            "xAudit.trail"
        ));
        assert!(!probe_column_matches_owner("os.rss", "Audit.trail"));
        assert!(!probe_column_matches_owner("probe:Audit.trail", ""));
        let col = PassedColumn {
            column: "probe:Audit.trail".into(),
            ..PassedColumn::default()
        };
        let id = FindingId::new(2);
        assert!(!col.tied_to(&id, None));
        assert!(col.tied_to_owner(&id, None, Some("shop.codec.Audit.trail")));
        // Heap-dump series columns tie by owner too.
        assert!(probe_column_matches_owner(
            "holder:static:quotes.RfqDesk.OPEN",
            "quotes.RfqDesk.OPEN"
        ));
        assert!(probe_column_matches_owner(
            "holder:static:quotes.RfqDesk.OPEN.count",
            "quotes.RfqDesk.OPEN"
        ));
        assert!(!probe_column_matches_owner(
            "holder:static:quotes.RfqDesk.RECENT",
            "quotes.RfqDesk.OPEN"
        ));
        // A heap-dump column names one qualified holder: a shorter owner, or the same
        // class name in another package, is not that holder.
        assert!(!probe_column_matches_owner(
            "holder:static:quotes.RfqDesk.OPEN.count",
            "RfqDesk.OPEN"
        ));
        assert!(!probe_column_matches_owner(
            "holder:static:b.Cache.MAP",
            "Cache.MAP"
        ));
        assert!(!probe_column_matches_owner(
            "holder:static:b.Cache.MAP",
            "a.Cache.MAP"
        ));
        // Kotlin names the census and the JVM spell differently are one holder.
        assert!(probe_column_matches_owner(
            "holder:static:shop.Svc.Companion.CACHE",
            "shop.Svc.CACHE"
        ));
    }

    fn trend() -> TrendReport {
        TrendReport {
            targets: Vec::new(),
            schema_version: 1,
            id: "T2".into(),
            series: "S3".into(),
            thresholds: GateThresholds::default(),
            columns: vec![ColumnTrend {
                name: "probe:CACHE".into(),
                unit: Unit::Count,
                kind: ColumnKind::Counter,
                region: SeriesRegion::Heap,
                site: Some("src/a.go:9".into()),
                finding: None,
                candidates: vec![FindingId::new(3)],
                n: 8,
                mk: None,
                sen: Some(TheilSen {
                    slope: 2.0,
                    intercept: 1.0,
                    lo: 1.5,
                    hi: 2.5,
                }),
                halves: None,
                every_delta: Some(EveryDelta {
                    deltas: 7,
                    all_at_least_one: true,
                    min: 1.0,
                    max: 3.0,
                }),
                noise: 0.1,
                rise: 14.0,
                shape: TrendShape::Steady,
                gate: GateVerdict::Pass,
                gate_failed: vec![],
                gate_note: None,
                resized: false,
            }],
        }
    }

    #[test]
    fn report_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let t = trend();
        let p = t.save(dir.path()).unwrap();
        assert_eq!(p, dir.path().join("trend/T2.json"));
        assert_eq!(TrendReport::load(dir.path(), "T2").unwrap(), t);
    }

    #[test]
    fn shapes_and_regions_map_to_finding_values() {
        assert_eq!(finding_shape(TrendShape::Stair), Some(Shape::Stair));
        assert_eq!(finding_shape(TrendShape::Flat), None);
        assert_eq!(finding_region(SeriesRegion::OffHeap), Some(Region::OffHeap));
        assert_eq!(finding_region(SeriesRegion::Process), None);
    }

    #[test]
    fn summary_parses_leniently_and_finds_the_bound_column() {
        let r = json!({"trend":"T2","series":"S3","gate":"pass","extra":1,
            "passed":[{"column":"a","region":"heap","shape":"steady"},
                      {"column":"b","region":"off-heap","finding":"F3","shape":"stair","novel":true}]});
        let s = GrowthSummary::from_result(&r).unwrap();
        assert!(s.passed_gate());
        let f3 = FindingId::new(3);
        assert_eq!(s.best_column(&f3, None).unwrap().column, "b");
        assert_eq!(s.best_column(&FindingId::new(9), None).unwrap().column, "a");
        assert!(GrowthSummary::from_result(&json!({"gate":"maybe"})).is_none());
        assert!(GrowthSummary::from_result(&json!([1])).is_none());
        assert!(
            !GrowthSummary::from_result(&json!({}))
                .unwrap()
                .passed_gate()
        );
    }

    #[test]
    fn tied_by_finding_site_or_candidates() {
        let f3 = FindingId::new(3);
        let by_site = PassedColumn {
            site: Some("a.go:1".into()),
            ..PassedColumn::default()
        };
        assert!(by_site.tied_to(&f3, Some("a.go:1")));
        assert!(!by_site.tied_to(&f3, Some("a.go:2")));
        assert!(!by_site.tied_to(&f3, None));
        let by_cand = PassedColumn {
            candidates: vec!["F3".into()],
            ..PassedColumn::default()
        };
        assert!(by_cand.tied_to(&f3, None));
    }
}
