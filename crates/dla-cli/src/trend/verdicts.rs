//! The verdict of `dla trend` for every targeted finding of a harness series.
//!
//! The targets are the findings the series' harness declared (`--probe`, `--next`) and every
//! finding an automatic probe of the harness stands for. Per finding, the first that applies:
//! `grew`, `changed`, `constant`, `not_loaded` (or `not_wired`: a Go field probe nothing was tracked for), then (no probe) `executed` or `not_executed`
//! from the run's coverage, else `unknown`.

use std::{collections::BTreeMap, fs, path::Path};

use dla_census::parse::{Lang, parse};
use dla_core::{
    FindingId, Ledger,
    harness::HarnessManifest,
    series::SeriesFile,
    trend::{ColumnTrend, TargetVerdict, Verdict, probe_column_matches_owner},
};
use dla_stats::GateVerdict;
use serde_json::Value;

use super::candidates::{CLASSES, FUNCTIONS};

/// Everything a verdict reads.
pub struct Inputs<'a> {
    /// The project root.
    pub project: &'a Path,
    /// The run directory.
    pub run_dir: &'a Path,
    /// The ledger.
    pub ledger: &'a Ledger,
    /// The series.
    pub series: &'a SeriesFile,
    /// The analysed columns, with their candidates.
    pub columns: &'a [ColumnTrend],
    /// `(points, needed)` when the series has fewer points after warm-up than the gate needs.
    pub too_short: Option<(usize, usize)>,
    /// The coverage file to read in place of the one a `dla harness run` record names: the
    /// `executed.json` an alloc-test run leaves in the harness directory (its series has no run
    /// record of its own).
    pub executed: Option<&'a Path>,
}

/// The verdicts of the series, declared targets first. Empty for a series that no harness
/// measured.
pub fn compute(inp: &Inputs<'_>) -> Vec<TargetVerdict> {
    if let Some(h) = inp.series.source.capture_harness() {
        return capture_verdicts(inp, h);
    }
    let Some(h) = inp.series.source.run_harness() else {
        return Vec::new();
    };
    let Ok(m) = HarnessManifest::load(inp.run_dir, h) else {
        return Vec::new();
    };
    let mut ids: Vec<(FindingId, bool)> = m.targets.iter().map(|f| (f.clone(), true)).collect();
    for p in &m.probes {
        if let Some(f) = &p.finding
            && !ids.iter().any(|(x, _)| x == f)
        {
            ids.push((f.clone(), false));
        }
    }
    let chosen = chosen_tests(inp.run_dir, &m);
    let dropped = dropped_classes(inp.series);
    let features = dla_core::features::HarnessFeatures::load(inp.run_dir, h);
    let verdicts: Vec<TargetVerdict> = ids
        .into_iter()
        .filter(|(f, _)| inp.ledger.finding(f).is_some())
        .map(|(f, declared)| {
            let mut v = one(inp, &m, &f);
            // A flat reading of a test-loop target whose chosen test classes were all dropped
            // from the loop is no reading: no test chosen for it ran in the measured rounds
            // (its code may have run once, in the run that failed). It is a miss.
            if declared
                && matches!(v.verdict, Verdict::Executed | Verdict::Constant)
                && let Some(classes) = chosen.get(&f.to_string())
                && !classes.is_empty()
                && classes.iter().all(|c| dropped.contains(&c.as_str()))
            {
                v.verdict = Verdict::NotExecuted;
                v.detail = format!(
                    "the test class chosen for it ({}) was dropped from the loop (see the limitations of the series), so no test chosen for it ran in the measured rounds: this is a miss, not a flat reading",
                    classes.join(", ")
                );
            }
            // "The code ran and no column passed" says nothing about a series the gate could
            // not judge: unknown does not settle the target.
            demote_short(inp, &mut v);
            thread_reading(inp, &m, &f, &mut v);
            v.declared = declared;
            // Rust: a feature of the crate with gated sites that the harness was built without
            // is the first thing a target that did not run is told: its code cannot run
            // in that build.
            let gaps = features.as_ref().map_or(&[][..], |x| x.gaps_of(&f));
            if v.verdict == Verdict::NotExecuted
                && !gaps.is_empty()
                && let Some(x) = &features
            {
                v.detail = format!(
                    "{}. Then: {}",
                    dla_core::features::lead(gaps, &x.command),
                    v.detail
                );
            }
            v
        })
        .collect();
    heap_lead(inp, verdicts)
}

/// The verdicts of a series `dla summarize` wrote from the captures of harness `h` (source kind
/// `dump`). A capture series can say that a column grew, and nothing else: it never saw a line
/// run or a holder stay flat. So a declared target of `h` that a passed column of the series is
/// tied to (the column's `finding` or one of its `candidates`, the tie [`tied_to`] reads for
/// every series) is `grew`, and every other target has no verdict here.
fn capture_verdicts(inp: &Inputs<'_>, h: &str) -> Vec<TargetVerdict> {
    let Ok(m) = HarnessManifest::load(inp.run_dir, h) else {
        return Vec::new();
    };
    let captures = inp.series.points.len();
    m.targets
        .iter()
        .filter(|f| inp.ledger.finding(f).is_some())
        .filter_map(|f| {
            let c = inp
                .columns
                .iter()
                .find(|c| tied_to(c, f) && c.gate == GateVerdict::Pass)?;
            let shape = serde_json::to_value(c.shape)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            let rate = c
                .sen
                .filter(|s| s.slope.is_finite() && s.slope != 0.0)
                .map(|s| {
                    let unit = if c.unit == dla_core::series::Unit::Bytes {
                        "B"
                    } else {
                        "blocks"
                    };
                    format!(", {:+.0} {unit}/unit", s.slope)
                })
                .unwrap_or_default();
            let what = match &c.site {
                Some(site) => format!("the allocation stack {} ({site})", c.name),
                None => format!("the column {}", c.name),
            };
            Some(TargetVerdict {
                undone: false,
                threads_missed: false,
                finding: f.clone(),
                verdict: Verdict::Grew,
                column: Some(c.name.clone()),
                detail: format!(
                    "{what} grew across the {captures} captures of {h} ({shape}{rate})"
                ),
                declared: true,
                writers: Vec::new(),
            })
        })
        .collect()
}

/// The growth of the heap of a harness made for findings that have no probe: a live heap
/// column of the series passed ([`dla_core::trend::is_live_heap_column`]: not a high-water or a
/// process column), no column with a site or a probe ties it to a declared target, and a
/// declared target in the heap region has writer lines that ran. Such a target is not
/// `executed` (a flat reading of its code) but `grew_untied`: a lead an alloc-test on the
/// harness decides. Never a measurement of the holder, never credited to the finding, never
/// given to a target whose writer lines did not run.
fn heap_lead(inp: &Inputs<'_>, verdicts: Vec<TargetVerdict>) -> Vec<TargetVerdict> {
    heap_lead_over(
        inp.columns,
        &|f| {
            inp.ledger
                .finding(f)
                .is_some_and(|x| x.region == Some(dla_core::finding::Region::Heap))
        },
        inp.series.source.run_harness().unwrap_or("the harness"),
        &inp.series.id,
        verdicts,
    )
}

/// [`heap_lead`] over what it reads: the columns, whether a finding is in the heap region, the
/// harness and series ids for the sentence.
fn heap_lead_over(
    columns: &[ColumnTrend],
    in_heap: &dyn Fn(&FindingId) -> bool,
    h: &str,
    series_id: &str,
    mut verdicts: Vec<TargetVerdict>,
) -> Vec<TargetVerdict> {
    let declared: Vec<&FindingId> = verdicts
        .iter()
        .filter(|v| v.declared)
        .map(|v| &v.finding)
        .collect();
    // A passed column tied to a declared target is a `grew`, not this.
    if columns.iter().any(|c| {
        c.gate == GateVerdict::Pass
            && declared
                .iter()
                .any(|f| c.finding.as_ref() == Some(*f) || c.candidates.contains(f))
    }) {
        return verdicts;
    }
    let Some(col) = columns.iter().find(|c| {
        c.gate == GateVerdict::Pass
            && dla_core::trend::is_live_heap_column(&c.name)
            && c.site.is_none()
            && c.finding.is_none()
            && c.candidates.is_empty()
            && c.rise > 0.0
    }) else {
        return verdicts;
    };
    let heap_targets: Vec<usize> = verdicts
        .iter()
        .enumerate()
        .filter(|(_, v)| v.declared && v.verdict == Verdict::Executed)
        .filter(|(_, v)| v.writers.iter().any(|w| w.count.is_some_and(|c| c > 0)))
        .filter(|(_, v)| in_heap(&v.finding))
        .map(|(i, _)| i)
        .collect();
    if heap_targets.is_empty() {
        return verdicts;
    }
    let shape = serde_json::to_value(col.shape)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let grew = if col.unit == dla_core::series::Unit::Bytes {
        format!("+{:.2} MB", col.rise / 1e6)
    } else {
        format!("+{}", num(col.rise))
    };
    let all: Vec<String> = heap_targets
        .iter()
        .map(|i| verdicts[*i].finding.to_string())
        .collect();
    for i in heap_targets {
        let ran: u64 = verdicts[i].writers.iter().filter_map(|w| w.count).sum();
        let others: Vec<&String> = all
            .iter()
            .filter(|f| **f != verdicts[i].finding.to_string())
            .collect();
        let also = if others.is_empty() {
            String::new()
        } else {
            format!(
                "; the same lead is open for {}",
                others
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let v = &mut verdicts[i];
        v.verdict = Verdict::GrewUntied;
        v.column = Some(col.name.clone());
        v.detail = format!(
            "the heap of {h} grew ({series_id} {} {shape}, {grew}) and nothing measured its holder; its writer lines ran {ran} times{also}",
            col.name
        );
    }
    verdicts
}

/// The test classes a test-loop harness chose for each of its targets (`tests.json` of the
/// harness, written by `dla harness gen --junit --next`), by finding id. Empty for any other
/// harness.
fn chosen_tests(run_dir: &Path, m: &HarnessManifest) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if !m.is_test_loop() {
        return out;
    }
    let path = run_dir.join("harness").join(&m.id).join("tests.json");
    let Some(doc) = fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return out;
    };
    for c in doc["classes"].as_array().into_iter().flatten() {
        let Some(class) = c["class"].as_str() else {
            continue;
        };
        for f in c["for"].as_array().into_iter().flatten() {
            if let Some(id) = f["finding"].as_str() {
                out.entry(id.to_owned()).or_default().push(class.to_owned());
            }
        }
    }
    out
}

/// The test classes the loop dropped (none of its tests passed, or it did not fit the time
/// limit), from the limitations of the series: `dropped test class <name>: <why>`.
fn dropped_classes(series: &SeriesFile) -> Vec<&str> {
    const MARK: &str = "dropped test class ";
    series
        .limitations
        .iter()
        .filter_map(|l| l.find(MARK).map(|i| &l[i + MARK.len()..]))
        .filter_map(|rest| rest.split_once(':').map(|(class, _)| class.trim()))
        .collect()
}

fn tied_to(c: &ColumnTrend, f: &FindingId) -> bool {
    c.finding.as_ref() == Some(f) || c.candidates.contains(f)
}

/// The post-warm-up values of a column in the series.
fn values(series: &SeriesFile, name: &str) -> Vec<f64> {
    let Some(i) = series.columns.iter().position(|c| c.name == name) else {
        return Vec::new();
    };
    series
        .points
        .iter()
        .skip(series.warmup as usize)
        .filter_map(|p| p.values.get(i).copied().flatten())
        .collect()
}

fn num(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{v:.0}")
    } else {
        format!("{v:.3}")
    }
}

/// The verdict of one finding for the series of `inp`, whether or not the harness declares it
/// (an alloc-test reads the line of a finding the harness was made for, or reached by itself).
pub fn verdict_of(inp: &Inputs<'_>, m: &HarnessManifest, f: &FindingId) -> TargetVerdict {
    let mut v = one(inp, m, f);
    demote_short(inp, &mut v);
    thread_reading(inp, m, f, &mut v);
    v
}

/// A flat reading of a series the gate could not judge is no reading: "the code ran and no column
/// passed" (`executed`) says nothing, and neither does a flat probe column (`constant`) of a
/// series the process ended on purpose, whose tail has only a few points.
fn demote_short(inp: &Inputs<'_>, v: &mut TargetVerdict) {
    if let Some((n, need)) = inp.too_short
        && (v.verdict == Verdict::Executed
            || (v.verdict == Verdict::Constant && dla_core::series::stopped_early(inp.series)))
    {
        v.verdict = Verdict::Unknown;
        v.detail = super::short::too_short_detail(n, need);
    }
}

fn one(inp: &Inputs<'_>, m: &HarnessManifest, f: &FindingId) -> TargetVerdict {
    let make = |verdict, column: Option<&str>, detail: String| TargetVerdict {
        undone: false,
        threads_missed: false,
        finding: f.clone(),
        verdict,
        column: column.map(str::to_owned),
        detail,
        declared: false,
        writers: Vec::new(),
    };
    // grew: a column tied to the finding passed the gate. The side columns of an instance probe
    // (live instances, largest instance, sampled walk) are its context: they do not stand for the
    // holder when the sum itself did not pass.
    let side_of_unpassed_sum = |c: &ColumnTrend| {
        side_column_path(inp, m, &c.name).is_some_and(|path| {
            let sum = format!("probe:{path}");
            c.name != sum
                && inp
                    .columns
                    .iter()
                    .any(|p| p.name == sum && p.gate != GateVerdict::Pass)
        })
    };
    if let Some(c) = inp
        .columns
        .iter()
        .find(|c| tied_to(c, f) && c.gate == GateVerdict::Pass && !side_of_unpassed_sum(c))
    {
        let reading = instance_probe_path(m, &c.name)
            .and_then(|path| instance_reading(inp, &path, true))
            .map(|r| format!("; {r}"))
            .unwrap_or_default();
        return make(
            Verdict::Grew,
            Some(&c.name),
            format!(
                "column {} passed the growth gate ({} shape){reading}",
                c.name,
                serde_json::to_value(c.shape)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default()
            ),
        );
    }
    // The probe columns of the finding.
    let owner = inp
        .ledger
        .finding(f)
        .and_then(|x| x.owner.clone())
        .unwrap_or_default();
    let probe_cols: Vec<&ColumnTrend> = inp
        .columns
        .iter()
        .filter(|c| c.name.starts_with("probe:"))
        .filter(|c| {
            c.finding.as_ref() == Some(f)
                || (!owner.is_empty() && probe_column_matches_owner(&c.name, &owner))
                || (c.finding.is_none() && c.candidates.contains(f))
        })
        .collect();
    if !probe_cols.is_empty() {
        // An instance probe that read only part of its holder (frozen instances, a value it
        // cannot size, a read the time limit cut) shows growth when the part grew, which the
        // gate above already took. A part that stayed flat or changed a little says nothing
        // about the holder: it is not measured, whatever the columns do.
        if let Some(v) = partial_instance_verdict(
            inp,
            m,
            f,
            &probe_cols,
            dla_core::harness::WIRING_PARTIAL_MARK,
        ) {
            return v;
        }
        // The same for a probe of one holder or one module whose walk a limit cut: the count at
        // the cut is flat by construction.
        if let Some(v) = partial_probe_verdict(inp, m, f, &probe_cols) {
            return v;
        }
        let mut stayed: Option<(String, f64, usize)> = None;
        for c in &probe_cols {
            // The side columns of an instance probe (the number of live instances, the largest
            // instance, the sampled walk) are the reading's own context, not the holder: a sum
            // that stayed flat over a changing set of instances is said as such below.
            if side_column_path(inp, m, &c.name)
                .is_some_and(|path| c.name != format!("probe:{path}"))
            {
                continue;
            }
            let v = values(inp.series, &c.name);
            if v.len() < 2 {
                continue;
            }
            let (lo, hi) = v
                .iter()
                .fold((f64::MAX, f64::MIN), |(l, h), x| (l.min(*x), h.max(*x)));
            if lo != hi {
                return make(
                    Verdict::Changed,
                    Some(&c.name),
                    format!(
                        "{} went from {} to {} over {} points but did not pass the growth gate",
                        c.name,
                        num(v[0]),
                        num(v[v.len() - 1]),
                        v.len()
                    ),
                );
            }
            stayed.get_or_insert((c.name.clone(), lo, v.len()));
        }
        // An instance probe whose read could not be made at some points wrote values only for the
        // points it could read: a flat reading of those is not a measurement of the run.
        // The same when the scan guard left the index unbuilt at some points: those are the late
        // ones, so a flat sum of the early points is not a measurement of the run.
        for mark in [
            dla_core::harness::WIRING_NO_SIZE_MARK,
            dla_core::harness::PY_INSTANCE_UNBUILT_MARK,
        ] {
            if let Some(v) = partial_instance_verdict(inp, m, f, &probe_cols, mark) {
                return v;
            }
        }
        // A holder that stayed flat says nothing when the lines that add to it never ran in the
        // run: the coverage of the run is asked, and its answer replaces the flat reading.
        if let Some((name, _, n)) = &stayed {
            let by_lines = coverage_verdict(inp, f);
            if by_lines.verdict == Verdict::WriterNotExecuted {
                return TargetVerdict {
                    column: Some(name.clone()),
                    detail: format!("{}; {name} stayed flat over {n} points", by_lines.detail),
                    ..by_lines
                };
            }
        }
        let reading = match stayed {
            Some((name, value, n)) => make(
                Verdict::Constant,
                Some(&name),
                format!(
                    "{name} stayed {} over {n} points: every unit used the same key or never reached a writer{}{}",
                    num(value),
                    // An instance probe reads whatever instances live at each point.
                    instance_probe_path(m, &name)
                        .and_then(|path| instance_reading(inp, &path, false))
                        .map(|r| format!("; {r}"))
                        .unwrap_or_default(),
                    // The key comes from the caller: one shared object is one key.
                    if inp
                        .ledger
                        .annotation(f)
                        .is_some_and(|a| a.facts.key_from_caller())
                    {
                        "; the key of this holder comes from the caller, so constant can also mean the unit passed the same keys every time (a key compared by identity needs a fresh object per unit: see the key line of the target in the driver file)"
                    } else {
                        ""
                    }
                ),
            ),
            None => {
                // An instance probe that has fewer than two values read the holder at one
                // checkpoint at most (no live instance at the others): that is no flat reading.
                if let Some(path) = probe_cols
                    .iter()
                    .find_map(|c| instance_probe_path(m, &c.name))
                {
                    let (probe, class) = instance_probe_of(m, &path);
                    let own = format!(
                        "probe {probe} ({path}) read the holder at fewer than two checkpoints; one reading shows no trend, so this target is not measured (the code may have run)"
                    );
                    return instance_status_verdict(inp, f, &probe, &m.id, &path, &class)
                        .unwrap_or_else(|| unread_verdict(inp, f, own));
                }
                make(
                    Verdict::Constant,
                    probe_cols.first().map(|c| c.name.as_str()),
                    "the probe has fewer than two points with a value".to_owned(),
                )
            }
        };
        // A flat holder says nothing when the unit removed as often as it added.
        return add_counts(inp, f, executed_doc(inp).as_ref(), reading);
    }
    // The harness has a probe for the finding and the series has no column for it.
    if let Some(p) = m.probes.iter().find(|p| p.finding.as_ref() == Some(f)) {
        // A reduced record may have carried that column: nothing says the code never loaded.
        if inp
            .series
            .limitations
            .iter()
            .any(|l| l.starts_with("reduced record"))
        {
            return make(
                Verdict::Unknown,
                None,
                format!(
                    "probe {} has no column, and the series has a reduced record (see its limitations): the column may have been lost with it, so whether the code loaded is not known: dla harness run {} again",
                    p.id, m.id
                ),
            );
        }
        // A `py-attr` the agent read from the live instances (its class does not hold the value)
        // says so when there was no instance to read: the same cause and remedy as an instance
        // probe, never a failed path.
        if let dla_core::harness::ProbeTarget::PyAttr { module, .. } = &p.target
            && let Some((_, class, attr)) = p.target.instance_shape()
            && let path = format!("{module}.{class}.{attr}")
            && instance_read_said(inp, &path)
            && let Some(v) =
                instance_status_verdict(inp, f, &p.id, &m.id, &path, &format!("{module}.{class}"))
        {
            return v;
        }
        // Python and Node: the agent says what each probe saw (`probe <path>: <status>`), outside the
        // column cap, so a failed read is told from a module that never loaded.
        if let Some(path) = status_path(&p.target)
            && let Some(v) = probe_status_verdict(
                inp,
                f,
                &p.id,
                &path,
                matches!(
                    p.target,
                    dla_core::harness::ProbeTarget::PyModule { .. }
                        | dla_core::harness::ProbeTarget::NodeModule { .. }
                ),
            )
        {
            return v;
        }
        let what = match &p.target {
            dla_core::harness::ProbeTarget::PyGlobal { module, name } => format!("{module}.{name}"),
            dla_core::harness::ProbeTarget::PyAttr { module, qualname } => {
                format!("{module}.{qualname}")
            }
            dla_core::harness::ProbeTarget::PyModule { module } => module.clone(),
            dla_core::harness::ProbeTarget::PyInstance {
                module,
                qualname,
                attr,
            } => {
                // A module that was not imported has no status for this path: `not_loaded`.
                // Every other reading of nothing is a probe that measured nothing of code that
                // may have run: never a miss and never "executed".
                let path = format!("{module}.{qualname}.{attr}");
                if let Some(v) = instance_status_verdict(
                    inp,
                    f,
                    &p.id,
                    &m.id,
                    &path,
                    &format!("{module}.{qualname}"),
                ) {
                    return v;
                }
                path
            }
            dla_core::harness::ProbeTarget::NodeModule { file } => file.clone(),
            dla_core::harness::ProbeTarget::NodeBinding { file, name } => format!("{file} {name}"),
            dla_core::harness::ProbeTarget::JvmStatic { class, field } => {
                // The agent found the class and it has no static field of that name (the
                // holder is an initialiser, `<clinit>`, or an instance field): the class
                // loaded, so the reading is the coverage's, not "never loaded".
                let said = format!("probe {class}.{field}: no such field");
                if inp.series.limitations.iter().any(|l| l == &said) {
                    let mut v = coverage_verdict(inp, f);
                    v.detail = format!(
                        "{class} loaded and has no static field {field}: the holder is not a static field, so its size is not measured; {}",
                        v.detail
                    );
                    return v;
                }
                format!("{class}.{field}")
            }
            dla_core::harness::ProbeTarget::JvmInstance { class, field } => {
                // The agent says `class not loaded: <class>` for a class that is not loaded. Any
                // other reason it gives (no live instance found, no such field) is a probe that
                // measured nothing of a class that did load: the coverage speaks, and the detail
                // says why the field was not read.
                let said = format!("class not loaded: {class}");
                if !inp.series.limitations.iter().any(|l| l.ends_with(&said)) {
                    let prefix = format!("probe {class}.{field}: ");
                    let why = inp
                        .series
                        .limitations
                        .iter()
                        .find_map(|l| l.strip_prefix(&prefix))
                        .unwrap_or("the probe read no instance");
                    let mut v = coverage_verdict(inp, f);
                    v.detail = format!(
                        "the instance field {class}.{field} was not measured ({why}); {}",
                        v.detail
                    );
                    return v;
                }
                format!("{class}.{field}")
            }
            dla_core::harness::ProbeTarget::JvmClass { class } => {
                // The agent says `class not loaded: <class>` (the class as the probe spells it)
                // for a class that is not loaded, and nothing for a class that is loaded but has
                // no static field of reference type: an instance-field holder. No such limitation
                // means the class loaded, so the code ran or did not by coverage, not by this probe.
                let said = format!("class not loaded: {class}");
                if !inp.series.limitations.iter().any(|l| l.ends_with(&said)) {
                    let mut v = coverage_verdict(inp, f);
                    v.detail = format!(
                        "the probe read no static field of {class}: the holder is not a static field, so its size is not measured; {}",
                        v.detail
                    );
                    return v;
                }
                class.clone()
            }
            dla_core::harness::ProbeTarget::DotnetStatic { type_name, field } => {
                format!("{type_name}.{field}")
            }
            dla_core::harness::ProbeTarget::DotnetClass { type_name } => type_name.clone(),
            dla_core::harness::ProbeTarget::DotnetInstance { type_name } => {
                // The agent reads no instance field: the coverage speaks and the detail says
                // why the field was not read.
                let mut v = coverage_verdict(inp, f);
                v.detail = format!(
                    "the instance fields of {type_name} were not measured (not supported for dotnet: instance probes need a heap walk; use the heap capture); {}",
                    v.detail
                );
                return v;
            }
            dla_core::harness::ProbeTarget::GoVar { package_dir, name } => {
                format!("{package_dir}.{name}")
            }
            dla_core::harness::ProbeTarget::GoField {
                package_dir,
                type_name,
                field,
            } => {
                // Only Go has a probe that is read from objects the driver must register. A
                // Python or Node probe reads what the process holds, but it can still read
                // nothing from a module that loaded: the agent says why in a status line (see
                // `probe_status_verdict`), and only "module not loaded" is `not_loaded`.
                // Here "no column" means the probe was never wired.
                let path = format!("{package_dir}.{type_name}.{field}");
                // The untracked cause only when its mark was seen; with no limitation the
                // reason is unknown and no dlaTrack advice is given.
                let why = inp
                    .series
                    .limitations
                    .iter()
                    .find_map(|l| l.strip_prefix(&format!("probe {path}: ")));
                let detail = match why {
                    Some(w) if w.starts_with(dla_core::harness::GO_UNTRACKED_MARK) => format!(
                        "probe {} ({path}) was never wired: {w}; its size was not read, so this target is not measured (the code may have run)",
                        p.id
                    ),
                    Some(w) => format!(
                        "probe {} ({path}) {} ({w}); its size was not read, so this target is not measured (the code may have run)",
                        p.id,
                        dla_core::harness::WIRING_NO_SIZE_MARK
                    ),
                    None => format!(
                        "probe {} ({path}) {}; its size was not read, so this target is not measured (the code may have run)",
                        p.id,
                        dla_core::harness::WIRING_UNRECORDED_MARK
                    ),
                };
                return make(Verdict::NotWired, None, detail);
            }
        };
        return make(
            Verdict::NotLoaded,
            None,
            format!(
                "probe {} ({what}) has no column: the workload never loaded that code, and a probe never imports it",
                p.id
            ),
        );
    }
    coverage_verdict(inp, f)
}

/// A probe that read nothing from a target whose code the run may have executed: the coverage
/// says so when the function or its writer lines did not run (that miss), else the target is
/// `not_wired` (not measured), with `own` leading its detail.
fn unread_verdict(inp: &Inputs<'_>, f: &FindingId, own: String) -> TargetVerdict {
    let cov = coverage_verdict(inp, f);
    if matches!(
        cov.verdict,
        Verdict::NotExecuted | Verdict::WriterNotExecuted
    ) {
        let mut v = cov;
        v.detail = format!("{own}; {}", v.detail);
        return v;
    }
    // The coverage of the run says the code ran: a probe that still read nothing is not for want
    // of a driver that never called the code, and the queue may settle on that one run.
    let ran = if cov.verdict == Verdict::Executed && cov.detail.contains(WRITER_LINES_RAN) {
        format!(" ({})", dla_core::harness::WIRING_CODE_RAN_MARK)
    } else {
        String::new()
    };
    TargetVerdict {
        undone: false,
        threads_missed: false,
        finding: f.clone(),
        verdict: Verdict::NotWired,
        column: None,
        detail: format!("{own}; {}{ran}", cov.detail),
        declared: false,
        writers: Vec::new(),
    }
}

/// The path a Python or Node agent names in its `probe <path>: <status>` line for a probe of
/// `target` (not an instance probe, which has its own reader).
fn status_path(target: &dla_core::harness::ProbeTarget) -> Option<String> {
    use dla_core::harness::ProbeTarget as T;
    match target {
        T::PyGlobal { module, name } => Some(format!("{module}.{name}")),
        T::PyAttr { module, qualname } => Some(format!("{module}.{qualname}")),
        T::PyModule { module } => Some(module.clone()),
        T::NodeModule { file } => Some(file.clone()),
        T::NodeBinding { file, name } => Some(format!("{file}:{name}")),
        _ => None,
    }
}

/// The verdict of a probe of `f` that has a column and whose agent said `partial read` for its
/// path (a walk the object cap or the deadline cut): the count at the cut is no reading of the
/// holder, so a flat or changed column is `not_wired`. Growth was taken by the caller before.
fn partial_probe_verdict(
    inp: &Inputs<'_>,
    m: &HarnessManifest,
    f: &FindingId,
    probe_cols: &[&ColumnTrend],
) -> Option<TargetVerdict> {
    m.probes.iter().find_map(|p| {
        let path = status_path(&p.target)?;
        let has_col = probe_cols.iter().any(|c| {
            c.name.strip_prefix("probe:").is_some_and(|n| {
                n == path
                    || n.strip_prefix(path.as_str())
                        .is_some_and(|rest| rest.starts_with(['.', ':']))
            })
        });
        has_col.then(|| partial_read_verdict(inp, f, &p.id, &path))?
    })
}

/// `not_wired` from the `partial read` line the agent wrote for `path`, if it wrote one.
fn partial_read_verdict(
    inp: &Inputs<'_>,
    f: &FindingId,
    probe: &str,
    path: &str,
) -> Option<TargetVerdict> {
    let prefix = format!("probe {path}: ");
    let w = inp
        .series
        .limitations
        .iter()
        .filter_map(|l| l.strip_prefix(&prefix))
        .find(|w| w.starts_with(dla_core::harness::WIRING_PARTIAL_MARK))?;
    Some(unread_verdict(
        inp,
        f,
        format!(
            "probe {probe} ({path}) {w}; its holder was not read to the end, so this target is not measured (the code may have run)"
        ),
    ))
}

/// The text of an `executed` detail that carries the proof: a line that adds to the holder ran.
/// Only that proof lets a path failure settle after one run (the function alone is not enough).
const WRITER_LINES_RAN: &str = "a line that adds to the holder ran";

/// The verdict of an instance probe of `f` that has a column and whose agent said (`mark`) that
/// it read the holder only in part or not at every point: `not_wired`, from what it said.
fn partial_instance_verdict(
    inp: &Inputs<'_>,
    m: &HarnessManifest,
    f: &FindingId,
    probe_cols: &[&ColumnTrend],
    mark: &str,
) -> Option<TargetVerdict> {
    m.probes.iter().find_map(|p| {
        // A `py-attr` whose class does not hold the value is read from the instances too: the
        // path is the same, and it has instance columns or an instance status line only then.
        let (module, qualname, attr) = p.target.instance_shape()?;
        let path = format!("{module}.{qualname}.{attr}");
        let said = format!("probe {path}: {mark}");
        let has_col = probe_cols
            .iter()
            .any(|c| instance_probe_path(m, &c.name).as_deref() == Some(path.as_str()));
        // The probe is found by its columns, not by the finding the spec names: one probe
        // serves every finding tied to its holder, and each of them reads the same partial sum.
        if has_col && inp.series.limitations.iter().any(|l| l.starts_with(&said)) {
            instance_status_verdict(inp, f, &p.id, &m.id, &path, &format!("{module}.{qualname}"))
        } else {
            None
        }
    })
}

/// The verdict of a Python instance probe with no column, from what the agent said about it
/// (`probe <path>: no live instance of <class> ...`, `could not read the field ...`,
/// `attribute path failed ...`). `None` when it said nothing for the path (the module was not
/// imported: the caller says `not_loaded`). Zero live instances says nothing about the code, so
/// it is `not_wired` (not measured) unless the coverage says the code did not run.
fn instance_status_verdict(
    inp: &Inputs<'_>,
    f: &FindingId,
    probe: &str,
    harness: &str,
    path: &str,
    class: &str,
) -> Option<TargetVerdict> {
    use dla_core::harness::{
        PY_INSTANCE_UNBUILT_MARK, PY_NO_INSTANCE_MARK, WIRING_NO_SIZE_MARK, WIRING_PARTIAL_MARK,
        WIRING_PATH_FAILED_MARK, not_wired_remedy,
    };
    let prefix = format!("probe {path}: ");
    let said: Vec<&str> = inp
        .series
        .limitations
        .iter()
        .filter_map(|l| l.strip_prefix(&prefix))
        .collect();
    if said.is_empty() {
        return None;
    }
    // The class name the remedy uses is the last part of the qualified name.
    let short = class.rsplit('.').next().unwrap_or(class);
    let frozen = if said.iter().any(|w| w.contains(PY_FROZEN_MARK)) {
        "; objects frozen by gc.freeze are not scanned, so an instance among them is not read"
    } else {
        ""
    };
    let own = if let Some(w) = said.iter().find(|w| w.starts_with(WIRING_PARTIAL_MARK)) {
        format!(
            "probe {probe} ({path}) {w}; a sum of part of the holder (where one is written) shows growth but never a flat reading, so this target is not measured (the code may have run)"
        )
    } else if let Some(w) = said.iter().find(|w| w.starts_with(WIRING_PATH_FAILED_MARK)) {
        format!(
            "probe {probe} ({path}) {w}; its holder was not read, so this target is not measured (the code may have run)"
        )
    } else if let Some(w) = said.iter().find(|w| w.starts_with(WIRING_NO_SIZE_MARK)) {
        format!(
            "probe {probe} ({path}) {w}; its size was not read, so this target is not measured (the code may have run)"
        )
    } else if said.iter().any(|w| w.starts_with(PY_INSTANCE_UNBUILT_MARK)) {
        format!(
            "probe {probe} ({path}) {PY_INSTANCE_UNBUILT_MARK} at some checkpoints (time limit), so a flat sum covers only the points read and this target is not measured (the code may have run)"
        )
    } else if said.iter().any(|w| w.starts_with(PY_NO_INSTANCE_MARK)) {
        let target = dla_core::harness::ProbeTarget::PyInstance {
            module: String::new(),
            qualname: class.to_owned(),
            attr: String::new(),
        };
        format!(
            "probe {probe} ({path}) found {PY_NO_INSTANCE_MARK}{class} at any checkpoint, so its size was not read and this target is not measured (the code may have run): {}, then run {harness} again{frozen}",
            not_wired_remedy(&target, short)
        )
    } else {
        // Another text the agent wrote: not measured, with its words.
        format!(
            "probe {probe} ({path}) {WIRING_NO_SIZE_MARK} ({}); its size was not read, so this target is not measured (the code may have run)",
            said[0]
        )
    };
    Some(unread_verdict(inp, f, own))
}

/// True when the agent said, for `path`, that it read from the live instances and found none
/// (`no live instance of ...`) or never built the instance index at that point.
fn instance_read_said(inp: &Inputs<'_>, path: &str) -> bool {
    let prefix = format!("probe {path}: ");
    inp.series
        .limitations
        .iter()
        .filter_map(|l| l.strip_prefix(&prefix))
        .any(|w| {
            w.starts_with(dla_core::harness::PY_NO_INSTANCE_MARK)
                || w.starts_with(dla_core::harness::PY_INSTANCE_UNBUILT_MARK)
        })
}

/// The marker of the agent's limitation about objects hidden from the instance scan.
const PY_FROZEN_MARK: &str = "objects are frozen (gc.freeze)";

/// The probe id and the class path (`module.qualname`) of the instance probe of `m` at `path`.
fn instance_probe_of(m: &HarnessManifest, path: &str) -> (String, String) {
    m.probes
        .iter()
        .find_map(|p| {
            let (module, qualname, attr) = p.target.instance_shape()?;
            (format!("{module}.{qualname}.{attr}") == path)
                .then(|| (p.id.clone(), format!("{module}.{qualname}")))
        })
        .unwrap_or_default()
}

/// The path of the instance probe of `m` whose column `column` is (the primary or a sibling),
/// `None` for any other column.
fn instance_probe_path(m: &HarnessManifest, column: &str) -> Option<String> {
    let name = column.strip_prefix("probe:")?;
    m.probes.iter().find_map(|p| {
        let (module, qualname, attr) = p.target.instance_shape()?;
        let path = format!("{module}.{qualname}.{attr}");
        (name == path
            || [".instances", ".max", ".reachable", ".bytes"]
                .iter()
                .any(|s| name.strip_suffix(s) == Some(path.as_str())))
        .then_some(path)
    })
}

/// The path of the instance probe whose side column `column` is, or whose primary column it is.
/// `.bytes` is a side column only of a summed read (the series then has `.instances`): a
/// non-summed probe writes `.bytes` as an ordinary column of its holder.
fn side_column_path(inp: &Inputs<'_>, m: &HarnessManifest, column: &str) -> Option<String> {
    let path = instance_probe_path(m, column)?;
    let summed = inp
        .series
        .columns
        .iter()
        .any(|c| c.name == format!("probe:{path}.instances"));
    (summed || column != format!("probe:{path}.bytes")).then_some(path)
}

/// First and last post-warm-up value of a column of the series, when it has at least one.
fn first_last(series: &SeriesFile, name: &str) -> Option<(f64, f64)> {
    let v = values(series, name);
    Some((*v.first()?, *v.last()?))
}

/// What a growing or flat instance probe says about its instances: the sum, the number of live
/// instances and the largest one, and whether the growth follows the number of instances.
fn instance_reading(inp: &Inputs<'_>, path: &str, growing: bool) -> Option<String> {
    let base = format!("probe:{path}");
    let (s0, s1) = first_last(inp.series, &base)?;
    let (c0, c1) = first_last(inp.series, &format!("{base}.instances"))?;
    let (m0, m1) = first_last(inp.series, &format!("{base}.max"))?;
    let inst = values(inp.series, &format!("{base}.instances"));
    let lo = inst.iter().copied().fold(f64::MAX, f64::min);
    let hi = inst.iter().copied().fold(f64::MIN, f64::max);
    // The mark is per path: another probe's frozen note says nothing about this one.
    let own_prefix = format!("probe {path}: ");
    let frozen = inp
        .series
        .limitations
        .iter()
        .any(|l| l.starts_with(&own_prefix) && l.contains(PY_FROZEN_MARK));
    let mut text = if growing {
        // The number of instances moved by at least half of the sum's own factor: the growth
        // follows the instances, not one field.
        let follows = c0 > 0.0 && s0 > 0.0 && c1 > c0 && (c1 / c0 - 1.0) >= 0.5 * (s1 / s0 - 1.0);
        let reading = if follows {
            "the growth follows the number of live instances, not one field; look at what holds the instances"
        } else if c0 == 1.0 && c1 == 1.0 {
            "the field grew in one instance"
        } else {
            "the fields grew inside the instances"
        };
        format!(
            "sum {} -> {}, instances {} -> {}, largest {} -> {}: {reading}",
            num(s0),
            num(s1),
            num(c0),
            num(c1),
            num(m0),
            num(m1)
        )
    } else {
        format!(
            "read over {}..{} live instances; a point with no live instance has no value",
            num(lo),
            num(hi)
        )
    };
    if frozen {
        text.push_str("; objects frozen by gc.freeze are not scanned");
    }
    let own_partial = format!("probe {path}: {}", dla_core::harness::WIRING_PARTIAL_MARK);
    if inp
        .series
        .limitations
        .iter()
        .any(|l| l.starts_with(&own_partial) && !l.contains(PY_FROZEN_MARK))
    {
        text.push_str("; the sum leaves out instances it could not size");
    }
    Some(text)
}

/// The verdict of a Python or Node probe with no column, from the statuses the agent wrote for it
/// (`probe <path>: ok`, `module not loaded`, `attribute path failed at <part>: <exception>`,
/// `loaded, no container`). `None` when the agent wrote none for the path: nothing then says why
/// there is no column, and the caller keeps the older reading. Only a module the workload did
/// not import is `not_loaded`; a failed path or a loaded module with no readable holder is
/// `not_wired` (the tool could not read it: not measured, never a miss), unless the coverage
/// says the function did not run, and then it is that miss.
fn probe_status_verdict(
    inp: &Inputs<'_>,
    f: &FindingId,
    probe: &str,
    path: &str,
    module_kind: bool,
) -> Option<TargetVerdict> {
    use dla_core::harness::{
        NODE_ESM_UNKNOWN_MARK, PY_NO_CONTAINER_MARK, PY_NOT_LOADED_MARK, PY_PROBE_OK_MARK,
        WIRING_NO_SIZE_MARK, WIRING_PATH_FAILED_MARK,
    };
    let prefix = format!("probe {path}: ");
    let said: Vec<&str> = inp
        .series
        .limitations
        .iter()
        .filter_map(|l| l.strip_prefix(&prefix))
        .collect();
    if said.is_empty() {
        return None;
    }
    // A later checkpoint can read what an earlier one could not: the best status leads.
    if said.contains(&PY_PROBE_OK_MARK) {
        let mut v = coverage_verdict(inp, f);
        // A module probe is `ok` when it read any container of the module, not this target's own.
        let said_ok = if module_kind {
            "read some container of the module"
        } else {
            "read its holder"
        };
        v.detail = format!(
            "probe {probe} ({path}) {said_ok} but no column of it was kept (see the limitations about dropped probe columns); {}",
            v.detail
        );
        return Some(v);
    }
    let unread = |own: String| unread_verdict(inp, f, own);
    // A read the deadline or a size limit cut, or one that left part of the holder out: growth
    // only, never a flat reading, and a rerun may change it.
    if let Some(v) = partial_read_verdict(inp, f, probe, path) {
        return Some(v);
    }
    // A Node binding the module has no top-level name for is the same fault as a Python path.
    const NO_BINDING: &str = "binding not found";
    if let Some(w) = said
        .iter()
        .find(|w| w.starts_with(WIRING_PATH_FAILED_MARK) || w.starts_with(NO_BINDING))
    {
        let w = if w.starts_with(NO_BINDING) {
            format!("{WIRING_PATH_FAILED_MARK}: {w}")
        } else {
            (*w).to_owned()
        };
        return Some(unread(format!(
            "probe {probe} ({path}) {w}; its holder was not read, so this target is not measured (the code may have run)"
        )));
    }
    // A fault of the read itself (not of the path): the field could not be read, a rerun may differ.
    if let Some(w) = said.iter().find(|w| w.starts_with(WIRING_NO_SIZE_MARK)) {
        return Some(unread(format!(
            "probe {probe} ({path}) {w}; its size was not read, so this target is not measured (the code may have run)"
        )));
    }
    if said.iter().any(|w| w.starts_with(PY_NO_CONTAINER_MARK)) {
        return Some(unread(format!(
            "probe {probe} ({path}) {WIRING_NO_SIZE_MARK} (the module is loaded and holds no container the probe reads); its size was not read, so this target is not measured (the code may have run)"
        )));
    }
    // An ES module the Node agent could not check: it does not know if the module loaded.
    if let Some(w) = said.iter().find(|w| w.starts_with(NODE_ESM_UNKNOWN_MARK)) {
        return Some(unread(format!(
            "probe {probe} ({path}) {w}; its holder was not read, so this target is not measured (the code may have run)"
        )));
    }
    // Only a module the workload did not import is `not_loaded`: the caller says that. Any other
    // status says the module loaded (a Node module with no probe accessor, an ES module the
    // agent cannot read, a text the agent added later): the tool could not read its holder.
    let loaded = said
        .iter()
        .find(|w| !w.starts_with(PY_NOT_LOADED_MARK) && !w.is_empty())?;
    Some(unread(format!(
        "probe {probe} ({path}) {WIRING_PATH_FAILED_MARK}: the module is loaded and the probe could not read it ({loaded}); its holder was not read, so this target is not measured (the code may have run)"
    )))
}

/// The function enclosing a site: its name (`Class.method`), start line and end line, and
/// the first line of its decorators.
struct Func {
    name: String,
    lo: u32,
    first: u32,
}

/// True when the two `file:line` sites lie in the same function of the same file (the same
/// name and the same first line). False when either is outside any function or cannot be read.
pub(crate) fn same_function(project: &Path, a: &str, b: &str) -> bool {
    match (
        enclosing_function(project, a),
        enclosing_function(project, b),
    ) {
        (Some((fa, x)), Some((fb, y))) => fa == fb && x.lo == y.lo && x.name == y.name,
        _ => false,
    }
}

fn enclosing_function(project: &Path, site: &str) -> Option<(String, Func)> {
    let (file, line) = site.rsplit_once(':')?;
    let file = file.replace('\\', "/");
    let file = file.strip_prefix("./").unwrap_or(&file).to_owned();
    let line: usize = line.trim().parse().ok()?;
    let lang = Lang::from_path(Path::new(&file))?;
    let src = fs::read_to_string(project.join(&file)).ok()?;
    let tree = parse(lang, &src).ok()?;
    let row = line.checked_sub(1)?;
    src.lines().nth(row)?;
    let mut node = super::candidates::node_at_line(&tree, &src, row);
    let mut found: Option<Func> = None;
    while let Some(n) = node {
        let name_of = |n: dla_census::parse::tree_sitter::Node<'_>| {
            n.child_by_field_name("name")
                .and_then(|c| c.utf8_text(src.as_bytes()).ok())
                .map(str::to_owned)
        };
        if let Some(func) = found.as_mut() {
            if CLASSES.contains(&n.kind()) {
                if let Some(c) = name_of(n) {
                    func.name = format!("{c}.{}", func.name);
                }
                break;
            }
        } else if FUNCTIONS.contains(&n.kind()) {
            let lo = u32::try_from(n.start_position().row + 1).unwrap_or(u32::MAX);
            // A decorated Python function starts at its first decorator.
            let first = n
                .parent()
                .filter(|p| p.kind() == "decorated_definition")
                .map_or(lo, |p| {
                    u32::try_from(p.start_position().row + 1).unwrap_or(lo)
                });
            found = Some(Func {
                name: name_of(n).unwrap_or_default(),
                lo,
                first,
            });
        }
        node = n.parent();
    }
    found.filter(|f| !f.name.is_empty()).map(|f| (file, f))
}

/// `Unknown` with the reason.
fn unknown(f: &FindingId, why: &str) -> TargetVerdict {
    TargetVerdict {
        undone: false,
        threads_missed: false,
        finding: f.clone(),
        verdict: Verdict::Unknown,
        column: None,
        detail: why.to_owned(),
        declared: false,
        writers: Vec::new(),
    }
}

/// The verdict the run's coverage gives for the code of `f`, whatever probes the harness has.
pub fn coverage_of(inp: &Inputs<'_>, f: &FindingId) -> TargetVerdict {
    coverage_verdict(inp, f)
}

fn coverage_verdict(inp: &Inputs<'_>, f: &FindingId) -> TargetVerdict {
    let none = |why: &str| unknown(f, why);
    let Some(h) = inp.series.source.run_harness() else {
        return none("no coverage data for this run");
    };
    let path = match inp.executed {
        Some(p) => p.to_path_buf(),
        None => {
            let Some(rec) = dla_core::harness::run_record_of(inp.run_dir, h, &inp.series.id) else {
                return none("no coverage data for this run");
            };
            HarnessManifest::dir_in(inp.run_dir, h).join(format!("executed-{}.json", rec.first))
        }
    };
    let Some(doc) = fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return none("no coverage data for this run");
    };
    let kind = doc.get("kind").and_then(Value::as_str).unwrap_or("none");
    if kind == "none" {
        let note = doc.get("note").and_then(Value::as_str).unwrap_or("");
        return none(&if note.is_empty() {
            "no coverage data for this run".to_owned()
        } else {
            format!("no coverage data for this run: {note}")
        });
    }
    let Some(finding) = inp.ledger.finding(f) else {
        return none("the finding is not in the ledger");
    };
    let mut sites: Vec<String> = finding.site.iter().cloned().collect();
    if let Some(a) = inp.ledger.annotation(f) {
        sites.extend(a.writers.iter().cloned());
    }
    if sites.is_empty() {
        return none("the finding has no site");
    }
    if kind == "classes" {
        return class_verdict(inp, f, &doc, &sites);
    }
    let covered: Vec<(&str, &str, u64)> = doc
        .get("functions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| {
            Some((
                v.get("file")?.as_str()?,
                v.get("name")?.as_str()?,
                v.get("line").and_then(Value::as_u64).unwrap_or(0),
            ))
        })
        .collect();
    let mut checked: Vec<(String, Func)> = Vec::new();
    for s in &sites {
        if let Some((file, func)) = enclosing_function(inp.project, s)
            && !checked.iter().any(|(f2, g)| *f2 == file && g.lo == func.lo)
        {
            checked.push((file, func));
        }
    }
    let Some((first_file, first_func)) = checked.first() else {
        return none("no function encloses the site or a writer of the finding");
    };
    let ran = |file: &str, func: &Func| {
        covered.iter().any(|(cf, name, line)| {
            (*cf == file || cf.ends_with(&format!("/{file}")))
                && ((*line >= u64::from(func.first) && *line <= u64::from(func.lo))
                    || *name == func.name
                    || name.ends_with(&format!(".{}", func.name)))
        })
    };
    let site_line = finding
        .site
        .as_deref()
        .and_then(|s| s.rsplit_once(':'))
        .map_or(first_func.lo.to_string(), |(_, l)| l.to_owned());
    if let Some((file, func)) = checked.iter().find(|(file, func)| ran(file, func)) {
        let ran_text = format!("function {} at {file}:{}", func.name, func.lo);
        let executed = TargetVerdict {
            undone: false,
            threads_missed: false,
            finding: f.clone(),
            verdict: Verdict::Executed,
            column: None,
            detail: format!("{ran_text} was executed"),
            declared: false,
            writers: Vec::new(),
        };
        let v = writer_lines_verdict(inp, f, &doc, &ran_text, file, executed);
        return add_counts(inp, f, Some(&doc), v);
    }
    let more = if checked.len() > 1 {
        format!(" (and {} writer function(s))", checked.len() - 1)
    } else {
        String::new()
    };
    TargetVerdict {
        undone: false,
        threads_missed: false,
        finding: f.clone(),
        verdict: Verdict::NotExecuted,
        column: None,
        detail: format!(
            "function {} at {first_file}:{site_line} was not executed{more}",
            first_func.name
        ),
        declared: false,
        writers: Vec::new(),
    }
}

/// What the lines that add to the holder say about a function that ran. `executed` is the verdict
/// when they say nothing; `ran_text` names the function that ran.
///
/// The writer lines are the adding sites of the finding's annotation. The coverage record of a
/// runtime that counts lines (`lines`: Rust, Go, Node) has a count or `null` for each:
///
/// * every writer line has a known count of 0: `writer_not_executed`;
/// * a count above 0 on one of them: the verdict stays `executed`;
/// * the counts of a fresh-key coverage run (Rust) all known and every one under a tenth of the
///   units of that run: `writer_not_executed`, the units do not feed the holder;
/// * a count unknown and none above 0: `executed`, and the detail says why they were not counted.
///
/// A record with no `lines` (older, or of a runtime that does not count) changes nothing.
fn writer_lines_verdict(
    inp: &Inputs<'_>,
    f: &FindingId,
    doc: &Value,
    ran_text: &str,
    ran_file: &str,
    executed: TargetVerdict,
) -> TargetVerdict {
    let Some(counted) = doc.get("lines").and_then(Value::as_array) else {
        return executed;
    };
    let wanted = inp
        .ledger
        .annotation(f)
        .map(|a| a.adding_writer_lines())
        .unwrap_or_default();
    if wanted.is_empty() {
        return executed;
    }
    struct One {
        file: String,
        line: u32,
        count: Option<u64>,
        fresh: Option<u64>,
        why: String,
    }
    let ones: Vec<One> = wanted
        .into_iter()
        .map(|(file, line)| {
            let hit = counted.iter().find(|e| {
                e.get("file").and_then(Value::as_str) == Some(file.as_str())
                    && e.get("line").and_then(Value::as_u64) == Some(u64::from(line))
            });
            let count = hit.and_then(|e| e.get("count")).and_then(Value::as_u64);
            let why = match hit {
                None => "the coverage record did not ask about the line".to_owned(),
                Some(e) => e
                    .get("why")
                    .and_then(Value::as_str)
                    .unwrap_or("the line was not counted")
                    .to_owned(),
            };
            One {
                fresh: hit.and_then(|e| e.get("fresh")).and_then(Value::as_u64),
                file,
                line,
                count,
                why,
            }
        })
        .collect();
    let counts = |list: &[(&One, String)]| {
        list.iter()
            .map(|(o, c)| {
                if o.file == ran_file {
                    format!(":{} {c}", o.line)
                } else {
                    format!("{}:{} {c}", o.file, o.line)
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let writers_of = |show: &dyn Fn(&One) -> Option<u64>| -> Vec<dla_core::trend::WriterCount> {
        ones.iter()
            .map(|o| dla_core::trend::WriterCount {
                file: o.file.clone(),
                line: o.line,
                count: show(o),
            })
            .collect()
    };
    if ones.iter().any(|o| o.count.is_some_and(|c| c > 0)) {
        // One of them ran: a flat series says something about the holder.
        if let Some(fresh_units) = doc
            .get("fresh_units")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            && ones.iter().all(|o| o.fresh.is_some())
            && ones
                .iter()
                .all(|o| o.fresh.is_some_and(|k| k.saturating_mul(10) < fresh_units))
        {
            let shown: Vec<(&One, String)> = ones
                .iter()
                .map(|o| (o, o.fresh.unwrap_or(0).to_string()))
                .collect();
            let most = ones.iter().filter_map(|o| o.fresh).max().unwrap_or(0);
            return TargetVerdict {
                verdict: Verdict::WriterNotExecuted,
                detail: format!(
                    "{ran_text} ran; the lines that add to the holder ran {most} times in {fresh_units} units ({}): the units do not feed the holder",
                    counts(&shown)
                ),
                writers: writers_of(&|o| o.fresh),
                ..executed
            };
        }
        return TargetVerdict {
            detail: format!("{}; {WRITER_LINES_RAN}", executed.detail),
            ..executed
        };
    }
    if ones.iter().all(|o| o.count == Some(0)) {
        let shown: Vec<(&One, String)> = ones.iter().map(|o| (o, "0".to_owned())).collect();
        return TargetVerdict {
            verdict: Verdict::WriterNotExecuted,
            detail: format!(
                "{ran_text} ran; the lines that add to the holder did not: {}",
                counts(&shown)
            ),
            writers: writers_of(&|o| o.count),
            ..executed
        };
    }
    // Some count is unknown and none is above 0: nothing is said about the holder's writers.
    let why: Vec<String> = {
        let mut w: Vec<String> = ones
            .iter()
            .filter(|o| o.count.is_none())
            .map(|o| o.why.clone())
            .collect();
        w.sort();
        w.dedup();
        w
    };
    TargetVerdict {
        detail: format!(
            "{}; the lines that add to the holder could not be counted: {}",
            executed.detail,
            why.join("; ")
        ),
        ..executed
    }
}

/// The coverage record the run's verdicts read (see [`coverage_verdict`]), when there is one.
fn executed_doc(inp: &Inputs<'_>) -> Option<Value> {
    let path = match inp.executed {
        Some(p) => p.to_path_buf(),
        None => {
            let h = inp.series.source.run_harness()?;
            let rec = dla_core::harness::run_record_of(inp.run_dir, h, &inp.series.id)?;
            HarnessManifest::dir_in(inp.run_dir, h).join(format!("executed-{}.json", rec.first))
        }
    };
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

/// How often one line ran: the count of the coverage record (Rust, Go, Node), else the largest
/// count of the points of the series (the Python agent). `None` when it was not counted.
fn line_count(
    doc: Option<&Value>,
    runs: Option<&dla_core::harness::LineRuns>,
    file: &str,
    line: u32,
) -> Option<u64> {
    let from_doc = doc
        .and_then(|d| d.get("lines"))
        .and_then(Value::as_array)
        .and_then(|entries| {
            entries.iter().find(|e| {
                e.get("file").and_then(Value::as_str) == Some(file)
                    && e.get("line").and_then(Value::as_u64) == Some(u64::from(line))
            })
        })
        .and_then(|e| e.get("count"))
        .and_then(Value::as_u64);
    if from_doc.is_some() {
        return from_doc;
    }
    let runs = runs.filter(|r| r.unavailable.is_none())?;
    let (_, per_point) = runs.sites.iter().find(|(k, _)| {
        dla_core::ledger::site_parts(k).is_some_and(|(f, l)| f == file && l == line)
    })?;
    if per_point.iter().all(Option::is_none) {
        return None;
    }
    Some(per_point.iter().flatten().fold(0.0_f64, |a, b| a.max(*b)) as u64)
}

/// Adds how often the adding lines and the remover lines of `f` ran to the detail of a flat
/// reading (`executed` or `constant`): `adders ran {a} times, removers {r} times`, with `a` the
/// largest count of an adding line and `r` the sum of the counts of its remover lines. When the
/// removers ran at least as often as the adders did, every add was undone: the verdict gets
/// `undone`, which the queue reads as a miss. A count that is not known leaves the verdict as it
/// is.
fn add_counts(
    inp: &Inputs<'_>,
    f: &FindingId,
    doc: Option<&Value>,
    mut v: TargetVerdict,
) -> TargetVerdict {
    if !matches!(v.verdict, Verdict::Executed | Verdict::Constant) {
        return v;
    }
    let Some(ann) = inp.ledger.annotation(f) else {
        return v;
    };
    let adders = ann.adding_writer_lines();
    let removers = ann.counted_remover_lines(dla_core::ledger::COUNTED_REMOVERS);
    if adders.is_empty() || removers.is_empty() {
        return v;
    }
    let runs = inp
        .series
        .source
        .run_harness()
        .and_then(|h| dla_core::harness::LineRuns::load(inp.run_dir, h, &inp.series.id));
    let count = |(file, line): &(String, u32)| line_count(doc, runs.as_ref(), file, *line);
    let (Some(a), Some(r)) = (
        adders
            .iter()
            .map(count)
            .collect::<Option<Vec<u64>>>()
            .and_then(|c| c.into_iter().max()),
        removers
            .iter()
            .map(count)
            .collect::<Option<Vec<u64>>>()
            .map(|c| c.into_iter().sum::<u64>()),
    ) else {
        return v;
    };
    v.detail = format!("{}; {}", v.detail, dla_core::trend::counts_text(a, r));
    if a > 0 && r >= a {
        v.undone = true;
        v.detail = format!("{}; {}", v.detail, dla_core::trend::UNDONE_TEXT);
    }
    v
}

/// What the threads the units ran on add to the verdict of a holder kept per thread: the counts
/// of the series (`threads: {tasks} tasks on {distinct} threads, {reused} on a reused thread`) in
/// the detail of a first pass and of a second look, and for a second look that read `constant`
/// the rule that ends the wait: two threads or more and a tenth of the tasks on a reused thread
/// ([`dla_core::trend::threads_reused`]); otherwise the reading stays a miss. A JVM or Python
/// run that counted no thread (the unit never called the helper) is that miss too; the other
/// runtimes have no helper and read as before. A .NET run is the same (`On(...)`).
fn thread_reading(inp: &Inputs<'_>, m: &HarnessManifest, f: &FindingId, v: &mut TargetVerdict) {
    let kept = inp.ledger.finding(f).is_some_and(|x| {
        dla_core::census::thread_keyed(x.holder, inp.ledger.annotation(f).map(|a| &a.facts))
    });
    if !kept {
        return;
    }
    let counted = dla_core::series::unit_threads(inp.series);
    if let Some(t) = counted {
        v.detail = format!(
            "{}; threads: {} tasks on {} threads, {} on a reused thread",
            v.detail, t.tasks, t.distinct, t.reused
        );
    }
    if !m.is_second_look() || v.verdict != Verdict::Constant {
        return;
    }
    let helper = matches!(m.runtime.as_str(), "jvm" | "python" | "dotnet");
    let why = match counted {
        Some(t) if dla_core::trend::threads_reused(t.tasks, t.distinct, t.reused) => return,
        Some(t) => dla_core::trend::threads_miss_text(t.tasks, t.distinct, m.runtime),
        None if helper && dla_core::series::stopped_early(inp.series) => {
            dla_core::trend::threads_early_text(m.runtime)
        }
        None if helper => dla_core::trend::threads_none_text(m.runtime),
        None => return,
    };
    v.threads_missed = true;
    v.detail = format!("{why}; {}", v.detail);
}

/// The remedy `dla trend` prints for a target read `writer_not_executed`: one sentence on what
/// the unit must do, then per writer line that did not run (three at most) the line with its
/// source text and count and the lines above it that decide whether it runs. `None` for any
/// other verdict.
pub fn writer_remedy(project: &Path, v: &TargetVerdict) -> Option<Vec<String>> {
    if v.verdict != Verdict::WriterNotExecuted {
        return None;
    }
    let mut out = vec![format!(
        "the function ran and the lines that add to the holder did not: {}",
        dla_census::guards::INTRO
    )];
    for w in v.writers.iter().take(3) {
        out.extend(dla_census::guards::writer_lines(
            project, &w.file, w.line, w.count,
        ));
    }
    Some(out)
}

/// JVM: the class of the site or of a writer is among the loaded classes.
fn class_verdict(inp: &Inputs<'_>, f: &FindingId, doc: &Value, sites: &[String]) -> TargetVerdict {
    let loaded: Vec<&str> = doc
        .get("classes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let sources: Vec<&str> = doc
        .get("sources")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut names: Vec<String> = Vec::new();
    for s in sites {
        let file = s.rsplit_once(':').map_or(s.as_str(), |(f, _)| f);
        let file = file.replace('\\', "/");
        let Some((stem, _)) = file.rsplit('/').next().and_then(|b| b.rsplit_once('.')) else {
            continue;
        };
        let package = fs::read_to_string(inp.project.join(&file))
            .ok()
            .and_then(|t| {
                t.lines()
                    .find_map(|l| l.trim().strip_prefix("package "))
                    .map(|p| p.trim().trim_end_matches(';').trim().to_owned())
            })
            .unwrap_or_default();
        let fqcn = if package.is_empty() {
            stem.to_owned()
        } else {
            format!("{package}.{stem}")
        };
        let dir = package.replace('.', "/");
        let base = file.rsplit('/').next().unwrap_or(&file);
        let by_source = sources.iter().any(|x| {
            x.rsplit('/').next() == Some(base) && x.rsplit_once('/').map_or("", |(d, _)| d) == dir
        });
        let by_class = loaded
            .iter()
            .map(|c| c.replace('/', "."))
            .any(|c| c == fqcn || c.starts_with(&format!("{fqcn}$")));
        if by_class || by_source {
            return TargetVerdict {
                undone: false,
                threads_missed: false,
                finding: f.clone(),
                verdict: Verdict::Executed,
                column: None,
                detail: format!("class {fqcn} was loaded"),
                declared: false,
                writers: Vec::new(),
            };
        }
        if !names.contains(&fqcn) {
            names.push(fqcn);
        }
    }
    if names.is_empty() {
        return unknown(f, "no class could be derived from the site or a writer");
    }
    TargetVerdict {
        undone: false,
        threads_missed: false,
        finding: f.clone(),
        verdict: Verdict::NotExecuted,
        column: None,
        detail: format!("class {} was not loaded", names.join(", ")),
        declared: false,
        writers: Vec::new(),
    }
}

/// Counts of verdicts, for the `dla trend` output beyond the declared targets.
pub fn counts(list: &[TargetVerdict]) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    for v in list {
        let e = m
            .entry(v.verdict.as_str().to_owned())
            .or_insert_with(|| Value::from(0u64));
        *e = Value::from(e.as_u64().unwrap_or(0) + 1);
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trend_cmd::analysis::{
        analyze_series,
        testutil::{Col, rising, series},
    };
    use dla_core::{
        EvidenceId, Ledger, NewEvidence, NewFinding, Origin,
        evidence::{Authority, EvidenceCoverage, EvidenceKind, Source, Tool},
    };
    use dla_stats::GateThresholds;
    use serde_json::json;

    const PY: &str = "CACHE = {}\n\n\nclass Cart:\n    def add(self, k):\n        CACHE[k] = 1\n\n\ndef other():\n    return 1\n";

    struct Scene {
        dir: tempfile::TempDir,
        ledger: Ledger,
    }

    fn scene() -> Scene {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.py"), PY).unwrap();
        let mut ledger = Ledger::from_text("").unwrap();
        ledger
            .add_evidence(NewEvidence {
                source: Source::Repo {
                    commit: "c".into(),
                    path: None,
                },
                tool: Tool {
                    name: "t".into(),
                    version: "1".into(),
                },
                authority: Authority::Static,
                kind: EvidenceKind::CensusHolder,
                result: json!({}),
                raw: None,
                coverage: EvidenceCoverage::default(),
                limitations: vec![],
                unknowns: vec![],
            })
            .unwrap();
        // F1: the cache at line 1, written in Cart.add (line 6). F2: a site in `other`.
        for (site, writers) in [("a.py:1", vec!["a.py:6".to_owned()]), ("a.py:10", vec![])] {
            let mut nf =
                NewFinding::new(Origin::parse("census").unwrap(), vec![EvidenceId::new(1)]);
            nf.site = Some(site.into());
            let id = ledger.add_finding(nf).unwrap();
            if !writers.is_empty() {
                let f = ledger.findings().last().unwrap().id.clone();
                let _ = id;
                ledger
                    .annotate(&f, writers, vec![], Some("n".into()))
                    .unwrap();
            }
        }
        Scene { dir, ledger }
    }

    fn manifest(probes: serde_json::Value, targets: &[&str]) -> HarnessManifest {
        serde_json::from_value(json!({
            "id": "H1", "runtime": "python", "mode": "driver", "scratch": "x",
            "run": {"argv": ["x"], "cwd": "."}, "warmup": 1, "iterations": 8, "step": 1,
            "key_modes": ["fresh"], "probes": probes, "targets": targets,
            "agent": "driver-python", "timeout_secs": 60,
        }))
        .unwrap()
    }

    fn verdicts(
        s: &Scene,
        m: &HarnessManifest,
        cols: Vec<Col>,
        matcher_fill: impl FnMut(&mut Vec<ColumnTrend>),
    ) -> Vec<TargetVerdict> {
        verdicts_with(s, m, cols, matcher_fill, None)
    }

    fn verdicts_with(
        s: &Scene,
        m: &HarnessManifest,
        cols: Vec<Col>,
        matcher_fill: impl FnMut(&mut Vec<ColumnTrend>),
        too_short: Option<(usize, usize)>,
    ) -> Vec<TargetVerdict> {
        verdicts_lim(s, m, cols, matcher_fill, too_short, &[])
    }

    fn verdicts_lim(
        s: &Scene,
        m: &HarnessManifest,
        cols: Vec<Col>,
        mut matcher_fill: impl FnMut(&mut Vec<ColumnTrend>),
        too_short: Option<(usize, usize)>,
        limitations: &[&str],
    ) -> Vec<TargetVerdict> {
        m.save(s.dir.path()).unwrap();
        let mut file = series("S1", 1, cols);
        file.limitations = limitations.iter().map(|l| (*l).to_owned()).collect();
        let mut analysed = analyze_series(
            &file,
            &(0..file.columns.len()).collect::<Vec<_>>(),
            &GateThresholds::default(),
        );
        matcher_fill(&mut analysed);
        compute(&Inputs {
            project: s.dir.path(),
            run_dir: s.dir.path(),
            ledger: &s.ledger,
            series: &file,
            columns: &analysed,
            too_short,
            executed: None,
        })
    }

    fn py_probe(id: &str, finding: &str, name: &str) -> serde_json::Value {
        json!({"id": id, "finding": finding, "target": {"kind": "py-global", "module": "a", "name": name}, "site": "a.py:1"})
    }

    fn tie(cols: &mut [ColumnTrend], f: u32) {
        for c in cols {
            c.finding = Some(FindingId::new(f));
        }
    }

    /// The verdicts of a capture series of H1 (kind `dump`, three captures) with the given columns.
    fn capture_verdicts_of(
        s: &Scene,
        targets: &[&str],
        cols: Vec<Col>,
        mut fill: impl FnMut(&mut Vec<ColumnTrend>),
    ) -> Vec<TargetVerdict> {
        manifest(json!([]), targets).save(s.dir.path()).unwrap();
        let mut file = series("S1", 0, cols);
        file.source = dla_core::series::SeriesSource::new(dla_core::series::SeriesSourceKind::Dump);
        file.source.harness = Some("H1".into());
        for (p, x) in file.points.iter_mut().zip([440.0, 880.0, 1760.0]) {
            p.x = x;
        }
        let mut analysed = analyze_series(
            &file,
            &(0..file.columns.len()).collect::<Vec<_>>(),
            &GateThresholds::default(),
        );
        fill(&mut analysed);
        compute(&Inputs {
            project: s.dir.path(),
            run_dir: s.dir.path(),
            ledger: &s.ledger,
            series: &file,
            columns: &analysed,
            too_short: None,
            executed: None,
        })
    }

    #[test]
    fn a_capture_series_gives_grew_to_the_targets_a_passed_column_is_tied_to_and_nothing_to_the_others()
     {
        let s = scene();
        let grow = || Col::gauge("stack:push_overflow", &[1e6, 2e6, 4e6]).site("a.py:6");
        // F1 is tied by the column's finding; F2 (a target too) has no tied column.
        let v = capture_verdicts_of(&s, &["F1", "F2"], vec![grow()], |c| tie(c, 1));
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!(v[0].finding, FindingId::new(1));
        assert_eq!(v[0].verdict, Verdict::Grew);
        assert_eq!(v[0].column.as_deref(), Some("stack:push_overflow"));
        assert!(v[0].declared);
        assert!(
            v[0].detail
                .contains("the allocation stack stack:push_overflow (a.py:6) grew across the 3 captures of H1 (steady"),
            "{}",
            v[0].detail
        );
        // A tie by candidates counts too.
        let v = capture_verdicts_of(&s, &["F1", "F2"], vec![grow()], |c| {
            c[0].candidates = vec![FindingId::new(2)];
        });
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!(v[0].finding, FindingId::new(2));
        // A column that failed the rule, or that is tied to no target, gives no verdict at all:
        // never `constant`, `executed` or `writer_not_executed`.
        let flat = Col::gauge("stack:push_overflow", &[500.0, 800.0, 806.0]).site("a.py:6");
        let v = capture_verdicts_of(&s, &["F1", "F2"], vec![flat], |c| tie(c, 1));
        assert!(v.is_empty(), "{v:?}");
        let v = capture_verdicts_of(&s, &["F1", "F2"], vec![grow()], |_| {});
        assert!(v.is_empty(), "{v:?}");
        // A tied finding the harness did not declare is not a target of it.
        let v = capture_verdicts_of(&s, &["F2"], vec![grow()], |c| tie(c, 1));
        assert!(v.is_empty(), "{v:?}");
    }

    #[test]
    fn grew_when_a_tied_column_passed_the_gate() {
        let s = scene();
        let m = manifest(json!([py_probe("P1", "F1", "CACHE")]), &["F1"]);
        let v = verdicts(
            &s,
            &m,
            vec![Col::counter("probe:a.CACHE", &rising(1.0, 9.0))],
            |c| tie(c, 1),
        );
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].verdict, Verdict::Grew);
        assert_eq!(v[0].column.as_deref(), Some("probe:a.CACHE"));
        assert!(v[0].declared);
    }

    #[test]
    fn changed_when_the_probe_moved_but_did_not_pass() {
        let s = scene();
        let m = manifest(json!([py_probe("P1", "F1", "CACHE")]), &["F1"]);
        let wobble = [1.0, 2.0, 1.0, 2.0, 1.0, 2.0, 1.0, 2.0, 1.0];
        let v = verdicts(&s, &m, vec![Col::gauge("probe:a.CACHE", &wobble)], |c| {
            tie(c, 1)
        });
        assert_eq!(v[0].verdict, Verdict::Changed, "{v:?}");
        assert!(
            v[0].detail.contains("did not pass the growth gate"),
            "{}",
            v[0].detail
        );
    }

    #[test]
    fn a_flat_reading_of_a_test_loop_target_whose_test_class_was_dropped_is_a_miss() {
        let s = scene();
        let run = |junit: bool, classes: serde_json::Value, limitations: &[&str]| {
            let mut m = manifest(json!([py_probe("P1", "F1", "CACHE")]), &["F1"]);
            if junit {
                m.tools.push(dla_core::harness::JUNIT_TOOL.to_owned());
            }
            m.save(s.dir.path()).unwrap();
            fs::write(
                s.dir.path().join("harness").join("H1").join("tests.json"),
                json!({"classes": classes}).to_string(),
            )
            .unwrap();
            let mut file = series("S1", 1, vec![Col::gauge("probe:a.CACHE", &[1.0; 9])]);
            file.limitations = limitations.iter().map(|l| (*l).to_owned()).collect();
            let mut analysed = analyze_series(&file, &[0], &GateThresholds::default());
            tie(&mut analysed, 1);
            compute(&Inputs {
                project: s.dir.path(),
                run_dir: s.dir.path(),
                ledger: &s.ledger,
                series: &file,
                columns: &analysed,
                too_short: None,
                executed: None,
            })
            .remove(0)
        };
        let one = json!([{"class": "a.CartTests", "for": [{"finding": "F1", "by": "name"}]}]);
        let two = json!([
            {"class": "a.CartTests", "for": [{"finding": "F1", "by": "name"}]},
            {"class": "a.CartUnitTests", "for": [{"finding": "F1", "by": "name"}]},
        ]);
        let dropped = "dropped test class a.CartTests: none of its tests passed in the first run (java.lang.IllegalStateException), so it is left out of the loop and the other classes are measured";
        // Its only test class was dropped: the flat reading is a miss, and the detail says why.
        let v = run(true, one.clone(), &[dropped]);
        assert_eq!(v.verdict, Verdict::NotExecuted, "{v:?}");
        assert!(
            v.detail.contains("a.CartTests") && v.detail.contains("dropped from the loop"),
            "{}",
            v.detail
        );
        // Nothing dropped, another of its classes still ran, or another class was dropped: the
        // reading stands.
        assert_eq!(run(true, one.clone(), &[]).verdict, Verdict::Constant);
        assert_eq!(run(true, two, &[dropped]).verdict, Verdict::Constant);
        assert_eq!(
            run(
                true,
                one.clone(),
                &["dropped test class a.OtherTests: it was 3.0 s of the 4.0 s a run of the tests takes"]
            )
            .verdict,
            Verdict::Constant
        );
        // A harness that is not a test loop has no chosen tests.
        assert_eq!(run(false, one, &[dropped]).verdict, Verdict::Constant);
    }

    #[test]
    fn constant_when_the_probe_never_moved() {
        let s = scene();
        let m = manifest(json!([py_probe("P1", "F1", "CACHE")]), &["F1"]);
        let v = verdicts(&s, &m, vec![Col::gauge("probe:a.CACHE", &[1.0; 9])], |c| {
            tie(c, 1)
        });
        assert_eq!(v[0].verdict, Verdict::Constant, "{v:?}");
        assert!(
            v[0].detail.contains(
                "stayed 1 over 8 points: every unit used the same key or never reached a writer"
            ),
            "{}",
            v[0].detail
        );
    }

    #[test]
    fn a_constant_probe_of_a_key_the_caller_passes_says_the_unit_may_have_passed_the_same_objects()
    {
        use dla_core::census::{HolderFacts, SiteFact, SiteKind};
        let mut s = scene();
        let fact = |param: bool| SiteFact {
            site: "a.py:6".into(),
            kind: SiteKind::Insert,
            depth: 0,
            function: Some("add".into()),
            init: false,
            startup: false,
            startup_via: Vec::new(),
            param,
            constant: false,
            exported: true,
            thread_init: false,
        };
        let m = manifest(json!([py_probe("P1", "F1", "CACHE")]), &["F1"]);
        let flat = [1.0; 9];
        // No fact that the key is a parameter: the sentence of before.
        let v = verdicts(&s, &m, vec![Col::gauge("probe:a.CACHE", &flat)], |c| {
            tie(c, 1)
        });
        assert!(
            !v[0].detail.contains("comes from the caller"),
            "{}",
            v[0].detail
        );
        // The census says the key derives from a parameter: one more sentence.
        s.ledger
            .annotate_record(dla_core::FindingAnnotation {
                writers: vec!["a.py:6".into()],
                facts: HolderFacts {
                    writer_sites: vec![fact(true)],
                    ..HolderFacts::default()
                },
                ..dla_core::FindingAnnotation::new(FindingId::new(1))
            })
            .unwrap();
        let v = verdicts(&s, &m, vec![Col::gauge("probe:a.CACHE", &flat)], |c| {
            tie(c, 1)
        });
        assert_eq!(v[0].verdict, Verdict::Constant);
        assert!(
            v[0].detail.contains("stayed 1 over 8 points: every unit used the same key or never reached a writer; the key of this holder comes from the caller, so constant can also mean the unit passed the same keys every time"),
            "{}",
            v[0].detail
        );
    }

    #[test]
    fn not_loaded_when_the_probe_has_no_column() {
        let s = scene();
        let m = manifest(json!([py_probe("P1", "F1", "CACHE")]), &["F1"]);
        let v = verdicts(&s, &m, vec![Col::gauge("os.rss", &[5.0; 9])], |_| {});
        assert_eq!(v[0].verdict, Verdict::NotLoaded, "{v:?}");
        assert!(v[0].detail.contains("a.CACHE"), "{}", v[0].detail);
    }

    fn write_run(s: &Scene, doc: serde_json::Value) {
        let h = s.dir.path().join("harness/H1");
        fs::create_dir_all(&h).unwrap();
        fs::write(h.join("run-S1.json"), json!({"series": ["S1"]}).to_string()).unwrap();
        fs::write(h.join("executed-S1.json"), doc.to_string()).unwrap();
    }

    #[test]
    fn executed_when_the_function_of_a_writer_ran() {
        let s = scene();
        // The writer at a.py:6 is Cart.add (starts at line 5).
        write_run(
            &s,
            json!({"kind": "functions", "functions": [{"file": "a.py", "name": "Cart.add", "line": 5}]}),
        );
        let m = manifest(json!([]), &["F1"]);
        let v = verdicts(&s, &m, vec![Col::gauge("os.rss", &[5.0; 9])], |_| {});
        assert_eq!(v[0].verdict, Verdict::Executed, "{v:?}");
        assert!(v[0].detail.contains("Cart.add"), "{}", v[0].detail);
    }

    /// The record of a run that counted the writer line `a.py:6`, with `extra` merged in.
    fn counted(entry: serde_json::Value, extra: serde_json::Value) -> serde_json::Value {
        let mut doc = json!({
            "kind": "functions",
            "functions": [{"file": "a.py", "name": "Cart.add", "line": 5}],
            "lines": [entry],
        });
        for (k, v) in extra.as_object().into_iter().flatten() {
            doc[k] = v.clone();
        }
        doc
    }

    fn one_verdict(s: &Scene) -> TargetVerdict {
        let m = manifest(json!([]), &["F1"]);
        verdicts(s, &m, vec![Col::gauge("os.rss", &[5.0; 9])], |_| {}).remove(0)
    }

    #[test]
    fn a_function_that_ran_with_every_writer_line_at_zero_is_writer_not_executed() {
        let s = scene();
        write_run(
            &s,
            counted(json!({"file": "a.py", "line": 6, "count": 0}), json!({})),
        );
        let v = one_verdict(&s);
        assert_eq!(v.verdict, Verdict::WriterNotExecuted, "{v:?}");
        assert_eq!(
            v.detail,
            "function Cart.add at a.py:5 ran; the lines that add to the holder did not: :6 0"
        );
        assert_eq!(
            v.writers,
            [dla_core::trend::WriterCount {
                file: "a.py".into(),
                line: 6,
                count: Some(0)
            }]
        );
    }

    #[test]
    fn a_writer_line_that_ran_keeps_executed() {
        let s = scene();
        write_run(
            &s,
            counted(json!({"file": "a.py", "line": 6, "count": 3}), json!({})),
        );
        let v = one_verdict(&s);
        assert_eq!(v.verdict, Verdict::Executed, "{v:?}");
        assert_eq!(
            v.detail,
            "function Cart.add at a.py:5 was executed; a line that adds to the holder ran"
        );
        assert!(v.writers.is_empty());
    }

    /// F1 of `s` has the line `a.py:10` as a remover.
    fn with_remover(s: &mut Scene) {
        let f = s.ledger.findings().next().unwrap().id.clone();
        s.ledger
            .annotate(&f, vec![], vec!["a.py:10".to_owned()], None)
            .unwrap();
    }

    /// The record of a run that counted the adding line `a.py:6` and the remover line `a.py:10`.
    fn adds_and_removes(adds: serde_json::Value, removes: serde_json::Value) -> serde_json::Value {
        let mut doc = counted(json!({"file": "a.py", "line": 6, "count": adds}), json!({}));
        doc["lines"]
            .as_array_mut()
            .unwrap()
            .push(json!({"file": "a.py", "line": 10, "count": removes}));
        doc
    }

    #[test]
    fn a_unit_that_removed_as_often_as_it_added_is_undone_and_says_so() {
        let mut s = scene();
        with_remover(&mut s);
        write_run(&s, adds_and_removes(json!(10), json!(10)));
        let v = one_verdict(&s);
        assert_eq!(v.verdict, Verdict::Executed, "{v:?}");
        assert!(v.undone, "{v:?}");
        assert_eq!(
            v.detail,
            "function Cart.add at a.py:5 was executed; a line that adds to the holder ran; adders ran 10 times, removers 10 times; every add was undone: the unit took only paths that remove; take a way out listed under the target in some units"
        );
    }

    #[test]
    fn a_unit_that_removed_less_than_it_added_shows_the_counts_and_is_not_undone() {
        let mut s = scene();
        with_remover(&mut s);
        write_run(&s, adds_and_removes(json!(10), json!(3)));
        let v = one_verdict(&s);
        assert_eq!(v.verdict, Verdict::Executed, "{v:?}");
        assert!(!v.undone, "{v:?}");
        assert!(
            v.detail
                .ends_with("; adders ran 10 times, removers 3 times"),
            "{}",
            v.detail
        );
    }

    #[test]
    fn a_remover_count_that_is_unknown_leaves_the_reading_as_it_was() {
        let mut s = scene();
        with_remover(&mut s);
        write_run(&s, adds_and_removes(json!(10), serde_json::Value::Null));
        let v = one_verdict(&s);
        assert!(!v.undone, "{v:?}");
        assert_eq!(
            v.detail,
            "function Cart.add at a.py:5 was executed; a line that adds to the holder ran"
        );
        // A target with no remover has nothing to compare.
        let s = scene();
        write_run(&s, adds_and_removes(json!(10), json!(10)));
        let v = one_verdict(&s);
        assert!(!v.undone && !v.detail.contains("adders ran"), "{v:?}");
    }

    #[test]
    fn the_python_agents_line_counts_give_the_largest_adder_and_the_summed_removers() {
        let mut s = scene();
        with_remover(&mut s);
        // A second remover line: the removers are summed, not the largest taken.
        let f = s.ledger.findings().next().unwrap().id.clone();
        s.ledger
            .annotate(&f, vec![], vec!["a.py:9".to_owned()], None)
            .unwrap();
        // Only the function was covered; the counts per point are in lines-S1.json.
        write_run(
            &s,
            json!({"kind": "functions", "functions": [{"file": "a.py", "name": "Cart.add", "line": 5}]}),
        );
        let runs = dla_core::harness::LineRuns {
            dla_line_runs: 1,
            series: "S1".into(),
            sites: [
                ("a.py:6".to_owned(), vec![Some(2.0), Some(5.0)]),
                ("a.py:10".to_owned(), vec![Some(1.0), Some(3.0)]),
                ("a.py:9".to_owned(), vec![Some(0.0), Some(2.0)]),
            ]
            .into(),
            unavailable: None,
        };
        fs::write(
            dla_core::harness::line_runs_path(s.dir.path(), "H1", "S1"),
            serde_json::to_string(&runs).unwrap(),
        )
        .unwrap();
        let v = one_verdict(&s);
        assert!(v.undone, "{v:?}");
        assert!(
            v.detail.contains("adders ran 5 times, removers 5 times"),
            "{}",
            v.detail
        );
    }

    #[test]
    fn a_flat_probe_of_a_unit_that_undid_every_add_is_undone_too() {
        let mut s = scene();
        with_remover(&mut s);
        write_run(&s, adds_and_removes(json!(4), json!(4)));
        let m = manifest(json!([py_probe("P1", "F1", "CACHE")]), &["F1"]);
        let v = verdicts(&s, &m, vec![Col::gauge("probe:a.CACHE", &[1.0; 9])], |c| {
            tie(c, 1)
        });
        assert_eq!(v[0].verdict, Verdict::Constant, "{v:?}");
        assert!(v[0].undone, "{v:?}");
        assert!(
            v[0].detail
                .contains("adders ran 4 times, removers 4 times; every add was undone"),
            "{}",
            v[0].detail
        );
    }

    /// A second-look manifest of `runtime` for F1, whose holder is kept per thread.
    fn thread_kept(
        s: &mut Scene,
        runtime: dla_core::runtime::Runtime,
        second_look: bool,
    ) -> HarnessManifest {
        let f = s.ledger.findings().next().unwrap().id.clone();
        s.ledger
            .annotate_record(dla_core::FindingAnnotation {
                facts: dla_core::census::HolderFacts {
                    thread_class: true,
                    ..Default::default()
                },
                ..dla_core::FindingAnnotation::new(f)
            })
            .unwrap();
        let mut m = manifest(json!([py_probe("P1", "F1", "CACHE")]), &["F1"]);
        m.runtime = runtime;
        if second_look {
            m.purpose = Some(dla_core::harness::HarnessPurpose::SecondLook);
        }
        m
    }

    fn flat_with_threads(s: &Scene, m: &HarnessManifest, limitations: &[&str]) -> TargetVerdict {
        verdicts_lim(
            s,
            m,
            vec![Col::gauge("probe:a.CACHE", &[1.0; 9])],
            |c| tie(c, 1),
            None,
            limitations,
        )
        .remove(0)
    }

    #[test]
    fn a_second_look_on_a_reused_thread_keeps_its_flat_reading_and_prints_the_threads() {
        let mut s = scene();
        let m = thread_kept(&mut s, dla_core::runtime::Runtime::Python, true);
        let v = flat_with_threads(
            &s,
            &m,
            &["the units ran 20 tasks on 4 threads, 16 on a reused thread"],
        );
        assert_eq!(v.verdict, Verdict::Constant, "{v:?}");
        assert!(!v.threads_missed, "{v:?}");
        assert!(
            v.detail
                .contains("threads: 20 tasks on 4 threads, 16 on a reused thread"),
            "{}",
            v.detail
        );
        // The edge: two threads and a tenth of the tasks reused is enough.
        let v = flat_with_threads(
            &s,
            &m,
            &["the units ran 20 tasks on 2 threads, 2 on a reused thread"],
        );
        assert!(!v.threads_missed, "{v:?}");
    }

    #[test]
    fn a_second_look_that_reused_no_thread_stays_a_miss_with_the_reason() {
        let mut s = scene();
        let m = thread_kept(&mut s, dla_core::runtime::Runtime::Python, true);
        for line in [
            // One thread (the caller's), though every task but the first reused it.
            "the units ran 20 tasks on 1 threads, 19 on a reused thread",
            // Four threads, one reuse in twenty tasks: under a tenth.
            "the units ran 20 tasks on 4 threads, 1 on a reused thread",
        ] {
            let v = flat_with_threads(&s, &m, &[line]);
            assert!(v.threads_missed, "{line}: {v:?}");
            assert!(
                v.detail
                    .starts_with("no thread was reused: the units ran 20 tasks on "),
                "{}",
                v.detail
            );
            assert!(
                v.detail
                    .contains(r#"; route the unit through dla_on("pool") and dla_on("fresh")"#),
                "{}",
                v.detail
            );
        }
    }

    #[test]
    fn the_thread_texts_spell_the_helper_of_the_runtime() {
        let mut s = scene();
        let mut m = thread_kept(&mut s, dla_core::runtime::Runtime::Python, true);
        let line = "the units ran 20 tasks on 1 threads, 19 on a reused thread";
        let py = flat_with_threads(&s, &m, &[line]).detail;
        assert!(
            py.contains(r#"route the unit through dla_on("pool") and dla_on("fresh")"#),
            "{py}"
        );
        assert!(!py.contains("on(shared)"), "{py}");
        let py_none = flat_with_threads(&s, &m, &[]).detail;
        assert!(
            py_none.contains("the helper dla_on(...) is how the tool counts threads"),
            "{py_none}"
        );
        assert!(py_none.contains(r#"dla_on("pool")"#), "{py_none}");
        m.runtime = dla_core::runtime::Runtime::Jvm;
        let jvm = flat_with_threads(&s, &m, &[line]).detail;
        assert!(
            jvm.contains(r#"route the unit through on("pool") and on("shared")"#),
            "{jvm}"
        );
        let jvm_none = flat_with_threads(&s, &m, &[]).detail;
        assert!(
            jvm_none.contains("the helper on(...) is how the tool counts threads"),
            "{jvm_none}"
        );
        assert!(!jvm_none.contains("dla_on"), "{jvm_none}");
        m.runtime = dla_core::runtime::Runtime::Dotnet;
        let net = flat_with_threads(&s, &m, &[line]).detail;
        assert!(
            net.contains(r#"route the unit through On("pool") and On("shared")"#),
            "{net}"
        );
        let net_none = flat_with_threads(&s, &m, &[]).detail;
        assert!(
            net_none.contains("the helper On(...) is how the tool counts threads"),
            "{net_none}"
        );
    }

    #[test]
    fn a_series_that_ended_early_says_so_instead_of_that_no_threads_were_counted() {
        let mut s = scene();
        let mut m = thread_kept(&mut s, dla_core::runtime::Runtime::Python, true);
        let stopped = format!(
            "driver d1{}12 of 40 on purpose: x",
            dla_core::series::SERIES_STOPPED_MARK
        );
        for rt in [
            dla_core::runtime::Runtime::Python,
            dla_core::runtime::Runtime::Jvm,
        ] {
            m.runtime = rt;
            let v = flat_with_threads(&s, &m, &[&stopped]);
            // The target keeps waiting, and the text names the early end, not a missing helper.
            assert!(v.threads_missed, "{v:?}");
            assert!(
                v.detail
                    .contains("the series ended early before the thread counts were written"),
                "{}",
                v.detail
            );
            assert!(
                !v.detail.contains("counted no unit threads"),
                "{}",
                v.detail
            );
        }
        m.runtime = dla_core::runtime::Runtime::Python;
        assert!(
            flat_with_threads(&s, &m, &[&stopped])
                .detail
                .contains(r#"dla_on("pool")"#)
        );
        // A series that was not stopped keeps the other text.
        let v = flat_with_threads(&s, &m, &[]);
        assert!(v.detail.contains("counted no unit threads"), "{}", v.detail);
        // The trend path hands the short count in: the shortness demotion runs first, the series
        // reads unknown with the shortened detail and no thread text, and the target keeps waiting.
        let v = verdicts_lim(
            &s,
            &m,
            vec![Col::gauge("probe:a.CACHE", &[1.0; 9])],
            |c| tie(c, 1),
            Some((12, 8)),
            &[&stopped],
        )
        .remove(0);
        assert_eq!(v.verdict, Verdict::Unknown, "{v:?}");
        assert!(!v.threads_missed, "{v:?}");
        assert!(v.detail.contains("series SHORTENED"), "{}", v.detail);
        assert!(
            !v.detail.contains("ended early before the thread"),
            "{}",
            v.detail
        );
        assert!(
            !v.detail.contains("counted no unit threads"),
            "{}",
            v.detail
        );
    }

    #[test]
    fn a_jvm_or_python_second_look_with_no_thread_count_is_that_miss_and_other_runtimes_read_as_before()
     {
        let mut s = scene();
        let m = thread_kept(&mut s, dla_core::runtime::Runtime::Python, true);
        let v = flat_with_threads(&s, &m, &[]);
        assert!(v.threads_missed, "{v:?}");
        assert!(
            v.detail
                .contains("the helper dla_on(...) is how the tool counts threads"),
            "{}",
            v.detail
        );
        let mut m = m;
        m.runtime = dla_core::runtime::Runtime::Jvm;
        assert!(flat_with_threads(&s, &m, &[]).threads_missed);
        for rt in [
            dla_core::runtime::Runtime::Go,
            dla_core::runtime::Runtime::Node,
            dla_core::runtime::Runtime::Rust,
        ] {
            m.runtime = rt;
            let v = flat_with_threads(&s, &m, &[]);
            assert!(!v.threads_missed, "{rt:?}: {v:?}");
            assert!(!v.detail.contains("threads:"), "{}", v.detail);
        }
    }

    #[test]
    fn the_first_pass_prints_the_threads_and_is_never_a_thread_miss() {
        let mut s = scene();
        let m = thread_kept(&mut s, dla_core::runtime::Runtime::Python, false);
        let v = flat_with_threads(
            &s,
            &m,
            &["the units ran 20 tasks on 1 threads, 19 on a reused thread"],
        );
        assert!(!v.threads_missed, "{v:?}");
        assert!(
            v.detail
                .contains("threads: 20 tasks on 1 threads, 19 on a reused thread"),
            "{}",
            v.detail
        );
        assert!(!flat_with_threads(&s, &m, &[]).threads_missed);
        // A target not kept per thread is read as before.
        let s = scene();
        let mut m = manifest(json!([py_probe("P1", "F1", "CACHE")]), &["F1"]);
        m.purpose = Some(dla_core::harness::HarnessPurpose::SecondLook);
        let v = flat_with_threads(&s, &m, &[]);
        assert!(!v.threads_missed && !v.detail.contains("threads:"), "{v:?}");
    }

    #[test]
    fn a_writer_line_that_could_not_be_counted_keeps_executed_and_says_why() {
        let s = scene();
        write_run(
            &s,
            counted(
                json!({"file": "a.py", "line": 6, "count": null, "why": "no code region of the coverage export covers the line"}),
                json!({}),
            ),
        );
        let v = one_verdict(&s);
        assert_eq!(v.verdict, Verdict::Executed, "{v:?}");
        assert!(
            v.detail.contains("could not be counted: no code region"),
            "{}",
            v.detail
        );
        // A line the record did not ask about is the same.
        write_run(
            &s,
            counted(json!({"file": "a.py", "line": 99, "count": 0}), json!({})),
        );
        let v = one_verdict(&s);
        assert_eq!(v.verdict, Verdict::Executed, "{v:?}");
        assert!(
            v.detail.contains("did not ask about the line"),
            "{}",
            v.detail
        );
    }

    #[test]
    fn a_site_that_resets_or_reassigns_is_not_a_writer_line_to_count() {
        use dla_core::census::{HolderFacts, SiteFact, SiteKind};
        let mut s = scene();
        let fact = |kind| SiteFact {
            site: "a.py:6".into(),
            kind,
            depth: 0,
            function: Some("add".into()),
            init: false,
            startup: false,
            startup_via: Vec::new(),
            param: false,
            constant: false,
            exported: true,
            thread_init: false,
        };
        write_run(
            &s,
            counted(json!({"file": "a.py", "line": 6, "count": 0}), json!({})),
        );
        for (kind, want) in [
            (SiteKind::Reset, Verdict::Executed),
            (SiteKind::Reassign, Verdict::Executed),
            (SiteKind::Insert, Verdict::WriterNotExecuted),
        ] {
            s.ledger
                .annotate_record(dla_core::FindingAnnotation {
                    writers: vec!["a.py:6".into()],
                    facts: HolderFacts {
                        writer_sites: vec![fact(kind)],
                        ..HolderFacts::default()
                    },
                    ..dla_core::FindingAnnotation::new(FindingId::new(1))
                })
                .unwrap();
            // Each round adds a fact of its kind to the ones before it: a reset and a reassign
            // are not counted, and the insert that follows them is.
            let v = one_verdict(&s);
            assert_eq!(v.verdict, want, "{kind:?}: {v:?}");
        }
    }

    #[test]
    fn in_fresh_key_mode_a_writer_line_under_a_tenth_of_the_units_is_writer_not_executed() {
        let s = scene();
        let rec = |count, fresh, units| {
            counted(
                json!({"file": "a.py", "line": 6, "count": count, "fresh": fresh}),
                json!({"fresh_units": units}),
            )
        };
        write_run(&s, rec(3, 3, 100));
        let v = one_verdict(&s);
        assert_eq!(v.verdict, Verdict::WriterNotExecuted, "{v:?}");
        assert!(
            v.detail.contains("ran 3 times in 100 units")
                && v.detail.contains("the units do not feed the holder"),
            "{}",
            v.detail
        );
        // One in ten is enough; so is a run with no fresh units recorded.
        write_run(&s, rec(10, 10, 100));
        assert_eq!(one_verdict(&s).verdict, Verdict::Executed);
        write_run(
            &s,
            counted(json!({"file": "a.py", "line": 6, "count": 3}), json!({})),
        );
        assert_eq!(one_verdict(&s).verdict, Verdict::Executed);
    }

    #[test]
    fn a_flat_probe_column_whose_writer_lines_never_ran_is_writer_not_executed() {
        let s = scene();
        write_run(
            &s,
            counted(json!({"file": "a.py", "line": 6, "count": 0}), json!({})),
        );
        let m = manifest(json!([py_probe("P1", "F1", "CACHE")]), &["F1"]);
        let flat = [1.0; 9];
        let v = verdicts(&s, &m, vec![Col::gauge("probe:a.CACHE", &flat)], |c| {
            tie(c, 1)
        });
        assert_eq!(v[0].verdict, Verdict::WriterNotExecuted, "{v:?}");
        assert_eq!(v[0].column.as_deref(), Some("probe:a.CACHE"));
        assert!(
            v[0].detail.contains("stayed flat over 8 points"),
            "{}",
            v[0].detail
        );
        // With a count above 0 the flat reading stands.
        write_run(
            &s,
            counted(json!({"file": "a.py", "line": 6, "count": 2}), json!({})),
        );
        let v = verdicts(&s, &m, vec![Col::gauge("probe:a.CACHE", &flat)], |c| {
            tie(c, 1)
        });
        assert_eq!(v[0].verdict, Verdict::Constant, "{v:?}");
    }

    #[test]
    fn the_remedy_names_the_lines_that_decide_whether_the_writer_runs() {
        let s = scene();
        fs::write(
            s.dir.path().join("a.py"),
            "CACHE = {}\n\n\nclass Cart:\n    def add(self, k):\n        if self.frozen:\n            return\n        CACHE[k] = 1\n",
        )
        .unwrap();
        let v = TargetVerdict {
            undone: false,
            threads_missed: false,
            finding: FindingId::new(1),
            verdict: Verdict::WriterNotExecuted,
            column: None,
            detail: String::new(),
            declared: true,
            writers: vec![dla_core::trend::WriterCount {
                file: "a.py".into(),
                line: 8,
                count: Some(0),
            }],
        };
        let r = writer_remedy(s.dir.path(), &v).unwrap();
        assert!(
            r[0].contains("the unit must put the object in the state"),
            "{r:?}"
        );
        assert_eq!(r[1], "a.py:8 ran 0 times in the last run: CACHE[k] = 1");
        assert_eq!(r[2], "  above it, line 6: if self.frozen:");
        // Any other verdict has no remedy.
        let other = TargetVerdict {
            verdict: Verdict::Executed,
            ..v
        };
        assert!(writer_remedy(s.dir.path(), &other).is_none());
    }

    #[test]
    fn a_short_series_never_settles_a_target_as_executed() {
        let s = scene();
        write_run(
            &s,
            json!({"kind": "functions", "functions": [{"file": "a.py", "name": "Cart.add", "line": 5}]}),
        );
        let m = manifest(json!([]), &["F1"]);
        let v = verdicts_with(
            &s,
            &m,
            vec![Col::gauge("os.rss", &[5.0; 4])],
            |_| {},
            Some((4, 8)),
        );
        assert_eq!(v[0].verdict, Verdict::Unknown, "{v:?}");
        assert_eq!(v[0].detail, "series too short: 4 points, 8 needed");
    }

    #[test]
    fn the_function_around_the_last_line_is_found_with_a_trailing_comment_too() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("a.py"),
            "class Cart:\n    def add(self, k, v):\n        self.n = 1\n        self.items[k] = v  # last\n",
        )
        .unwrap();
        for line in [3, 4] {
            let (file, func) = enclosing_function(dir.path(), &format!("a.py:{line}")).unwrap();
            assert_eq!(
                (file.as_str(), func.name.as_str(), func.lo),
                ("a.py", "Cart.add", 2)
            );
        }
    }

    #[test]
    fn not_executed_when_no_enclosing_function_ran() {
        let s = scene();
        write_run(
            &s,
            json!({"kind": "functions", "functions": [{"file": "a.py", "name": "other", "line": 9}]}),
        );
        let m = manifest(json!([]), &["F1"]);
        let v = verdicts(&s, &m, vec![Col::gauge("os.rss", &[5.0; 9])], |_| {});
        assert_eq!(v[0].verdict, Verdict::NotExecuted, "{v:?}");
        assert!(v[0].detail.contains("was not executed"), "{}", v[0].detail);
    }

    #[test]
    fn unknown_without_coverage_data() {
        let s = scene();
        // No coverage record at all (a Go driver run writes no profile).
        let m = manifest(json!([]), &["F1"]);
        let v = verdicts(&s, &m, vec![Col::gauge("os.rss", &[5.0; 9])], |_| {});
        assert_eq!(v[0].verdict, Verdict::Unknown, "{v:?}");
        assert!(
            v[0].detail.contains("no coverage data for this run"),
            "{}",
            v[0].detail
        );
        // A record that says nothing could be measured is unknown too, never not_executed.
        write_run(
            &s,
            json!({"kind": "none", "note": "no Go coverage profile was written to cov/"}),
        );
        let v = verdicts(&s, &m, vec![Col::gauge("os.rss", &[5.0; 9])], |_| {});
        assert_eq!(v[0].verdict, Verdict::Unknown, "{v:?}");
        assert!(
            v[0].detail.contains("no coverage data for this run"),
            "{}",
            v[0].detail
        );
    }

    #[test]
    fn unknown_when_no_function_encloses_the_site() {
        let s = scene();
        // F1's site is the module-level dict but it has a writer; F2's site is in `other`.
        // Drop the writer by asking about a finding whose site is top level and unwritten.
        let mut l = s.ledger.clone();
        let mut nf = NewFinding::new(Origin::parse("census").unwrap(), vec![EvidenceId::new(1)]);
        nf.site = Some("a.py:1".into());
        let _ = l.add_finding(nf);
        let s2 = Scene {
            dir: s.dir,
            ledger: l,
        };
        write_run(&s2, json!({"kind": "functions", "functions": []}));
        let m = manifest(json!([]), &["F3"]);
        let v = verdicts(&s2, &m, vec![Col::gauge("os.rss", &[5.0; 9])], |_| {});
        assert_eq!(v[0].verdict, Verdict::Unknown, "{v:?}");
    }

    #[test]
    fn a_class_loaded_is_executed_for_a_jvm_run() {
        let s = scene();
        fs::write(
            s.dir.path().join("Cart.java"),
            "package shop;\nclass Cart {}\n",
        )
        .unwrap();
        let mut l = s.ledger.clone();
        let mut nf = NewFinding::new(Origin::parse("census").unwrap(), vec![EvidenceId::new(1)]);
        nf.site = Some("Cart.java:2".into());
        l.add_finding(nf).unwrap();
        let s2 = Scene {
            dir: s.dir,
            ledger: l,
        };
        let m = manifest(json!([]), &["F3"]);
        write_run(
            &s2,
            json!({"kind": "classes", "classes": ["shop.Other"], "sources": []}),
        );
        let v = verdicts(&s2, &m, vec![Col::gauge("os.rss", &[5.0; 9])], |_| {});
        assert_eq!(v[0].verdict, Verdict::NotExecuted, "{v:?}");
        write_run(
            &s2,
            json!({"kind": "classes", "classes": ["shop.Cart$Inner"], "sources": []}),
        );
        let v = verdicts(&s2, &m, vec![Col::gauge("os.rss", &[5.0; 9])], |_| {});
        assert_eq!(v[0].verdict, Verdict::Executed, "{v:?}");
    }

    /// A JVM scene: finding F3 at `Cart.java` (package `shop`), a `jvm-class` probe for
    /// `shop.Cart`, and the coverage record of the run.
    fn jvm_scene(classes: serde_json::Value) -> (Scene, HarnessManifest) {
        let s = scene();
        fs::write(
            s.dir.path().join("Cart.java"),
            "package shop;\nclass Cart {}\n",
        )
        .unwrap();
        let mut l = s.ledger.clone();
        let mut nf = NewFinding::new(Origin::parse("census").unwrap(), vec![EvidenceId::new(1)]);
        nf.site = Some("Cart.java:2".into());
        l.add_finding(nf).unwrap();
        let s2 = Scene {
            dir: s.dir,
            ledger: l,
        };
        write_run(
            &s2,
            json!({"kind": "classes", "classes": classes, "sources": []}),
        );
        let m = manifest(
            json!([{"id": "P1", "finding": "F3", "site": "Cart.java:2",
                    "target": {"kind": "jvm-class", "class": "shop.Cart"}}]),
            &["F3"],
        );
        (s2, m)
    }

    #[test]
    fn a_jvm_class_probe_with_no_column_and_no_unloaded_limitation_gives_the_coverage_verdict() {
        let cols = || vec![Col::gauge("os.rss", &[5.0; 9])];
        // The class loaded (the coverage lists it) and the probe had no static field to read.
        let (s, m) = jvm_scene(json!(["shop.Cart"]));
        let v = verdicts_lim(&s, &m, cols(), |_| {}, None, &[]);
        assert_eq!(v[0].verdict, Verdict::Executed, "{v:?}");
        assert!(
            v[0].detail.starts_with(
                "the probe read no static field of shop.Cart: the holder is not a static field, so its size is not measured; "
            ),
            "{}",
            v[0].detail
        );
        assert!(
            v[0].detail.contains("class shop.Cart was loaded"),
            "{}",
            v[0].detail
        );
        // Another limitation, about another class, does not say this one is not loaded.
        let other = "probe shop.Cartel: class not loaded: shop.Cartel";
        let v = verdicts_lim(&s, &m, cols(), |_| {}, None, &[other]);
        assert_eq!(v[0].verdict, Verdict::Executed, "{v:?}");
        // The class did not load by coverage either: not_executed, still not not_loaded.
        let (s, m) = jvm_scene(json!(["shop.Other"]));
        let v = verdicts_lim(&s, &m, cols(), |_| {}, None, &[]);
        assert_eq!(v[0].verdict, Verdict::NotExecuted, "{v:?}");
        assert!(
            v[0].detail
                .starts_with("the probe read no static field of shop.Cart"),
            "{}",
            v[0].detail
        );
    }

    #[test]
    fn a_go_field_probe_that_read_nothing_is_not_wired_and_python_stays_not_loaded() {
        let (s, _) = jvm_scene(json!([]));
        let m = manifest(
            json!([{"id": "P1", "finding": "F1", "site": "cache.go:3",
                    "target": {"kind": "go-field", "package_dir": "pkg", "type_name": "Cache", "field": "items"}}]),
            &["F1"],
        );
        let cols = || vec![Col::gauge("os.rss", &[5.0; 9])];
        use dla_core::harness::WiringCause;
        // Nothing tracked: the limitation says so.
        let v = verdicts_lim(
            &s,
            &m,
            cols(),
            |_| {},
            None,
            &[
                "probe pkg.Cache.items: no tracked object of type Cache: call dlaTrack(<your Cache>) in setup",
            ],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert_eq!(v[0].verdict.as_str(), "not_wired");
        assert!(v[0].detail.contains("was never wired"), "{}", v[0].detail);
        assert!(v[0].detail.contains("not measured"), "{}", v[0].detail);
        assert!(
            v[0].detail.contains("dlaTrack(<your Cache>)"),
            "{}",
            v[0].detail
        );
        assert_eq!(WiringCause::of_detail(&v[0].detail), WiringCause::Untracked);
        // A tracked field with no length: its own cause, and no dlaTrack advice.
        let v = verdicts_lim(
            &s,
            &m,
            cols(),
            |_| {},
            None,
            &["probe pkg.Cache.items: type sync.Map has no length"],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert!(
            v[0].detail.contains("could not read the field"),
            "{}",
            v[0].detail
        );
        assert!(!v[0].detail.contains("dlaTrack"), "{}", v[0].detail);
        assert!(!v[0].detail.contains("never wired"), "{}", v[0].detail);
        assert_eq!(WiringCause::of_detail(&v[0].detail), WiringCause::NoSize);
        // No limitation at all: the reason is unknown, not "never wired", and no dlaTrack advice.
        let v = verdicts_lim(&s, &m, cols(), |_| {}, None, &[]);
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert!(
            v[0].detail.contains("no reason was recorded"),
            "{}",
            v[0].detail
        );
        assert!(!v[0].detail.contains("dlaTrack"), "{}", v[0].detail);
        assert!(!v[0].detail.contains("never wired"), "{}", v[0].detail);
        assert_eq!(
            WiringCause::of_detail(&v[0].detail),
            WiringCause::Unrecorded
        );
        // A Python probe with no column still means the module never loaded.
        let s = scene();
        let m = manifest(json!([py_probe("P1", "F1", "CACHE")]), &["F1"]);
        let v = verdicts(&s, &m, vec![Col::gauge("os.rss", &[5.0; 9])], |_| {});
        assert_eq!(v[0].verdict, Verdict::NotLoaded, "{v:?}");
    }

    #[test]
    fn a_python_probe_with_a_status_is_not_loaded_only_when_the_module_was_not_imported() {
        use dla_core::harness::WiringCause;
        let s = scene();
        let m = manifest(json!([py_probe("P1", "F1", "CACHE")]), &["F1"]);
        let cols = || vec![Col::gauge("os.rss", &[5.0; 9])];
        let run = |lim: &[&str]| verdicts_lim(&s, &m, cols(), |_| {}, None, lim);
        // The module was not imported: the one case that is `not_loaded`.
        let v = run(&["probe a.CACHE: module not loaded by the workload at this checkpoint"]);
        assert_eq!(v[0].verdict, Verdict::NotLoaded, "{v:?}");
        // The module loaded and the attribute path failed: not measured, never "never loaded".
        let v =
            run(&["probe a.CACHE: attribute path failed at 'src': AttributeError: no attribute"]);
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert!(!v[0].detail.contains("never loaded"), "{}", v[0].detail);
        assert!(v[0].detail.contains("not measured"), "{}", v[0].detail);
        assert!(v[0].detail.contains("'src'"), "{}", v[0].detail);
        assert_eq!(
            WiringCause::of_detail(&v[0].detail),
            WiringCause::PathFailed
        );
        // The module loaded and holds nothing the probe reads: not measured, its own cause.
        let v = run(&["probe a.CACHE: loaded, no container (the module holds no container)"]);
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert_eq!(WiringCause::of_detail(&v[0].detail), WiringCause::NoSize);
        // A later checkpoint read it (the column was dropped by the cap): not a miss either.
        let v = run(&[
            "probe a.CACHE: module not loaded by the workload at this checkpoint",
            "probe a.CACHE: ok",
        ]);
        assert_ne!(v[0].verdict, Verdict::NotLoaded, "{v:?}");
        assert!(
            v[0].detail.contains("no column of it was kept"),
            "{}",
            v[0].detail
        );
        // No status at all (an older agent): the older reading stays.
        let v = run(&[]);
        assert_eq!(v[0].verdict, Verdict::NotLoaded, "{v:?}");
    }

    fn instance_probe() -> serde_json::Value {
        json!([{"id": "P1", "finding": "F1", "site": "a.py:1",
                "target": {"kind": "py-instance", "module": "a", "qualname": "Reg", "attr": "_items"}}])
    }

    #[test]
    fn an_instance_probe_with_no_instance_is_not_wired_never_a_miss_and_keeps_the_other_arms() {
        use dla_core::harness::WiringCause;
        let s = scene();
        let m = manifest(instance_probe(), &["F1"]);
        let run = |lim: &[&str]| {
            verdicts_lim(
                &s,
                &m,
                vec![Col::gauge("os.rss", &[5.0; 9])],
                |_| {},
                None,
                lim,
            )
        };
        // The class was found and no instance of it lived at any checkpoint: not measured, and
        // the fix is to keep an instance alive, never dlaTrack.
        let v = run(&[
            "probe a.Reg._items: no live instance of a.Reg at this checkpoint: nothing measured",
        ]);
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert_eq!(
            WiringCause::of_detail(&v[0].detail),
            WiringCause::NoInstance
        );
        assert!(
            v[0].detail
                .contains("keep an instance of Reg alive until the last checkpoint")
                && v[0].detail.contains("run H1 again")
                && !v[0].detail.contains("dlaTrack"),
            "{}",
            v[0].detail
        );
        // The module was never imported: the one `not_loaded` case.
        let v = run(&["probe a: module not loaded by the workload at this checkpoint"]);
        assert_eq!(v[0].verdict, Verdict::NotLoaded, "{v:?}");
        // The class is not at module level: the path failed, the tool's fault.
        let v = run(&[
            "probe a.Reg._items: attribute path failed: class Reg of a cannot be found at module level (a class made inside a function has no import path): nothing measured",
        ]);
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert_eq!(
            WiringCause::of_detail(&v[0].detail),
            WiringCause::PathFailed
        );
        assert!(
            v[0].detail.contains("cannot be found at module level"),
            "{}",
            v[0].detail
        );
        // A read the probe could not make (property, cut read): not measured, never executed.
        let v = run(&[
            "probe a.Reg._items: could not read the field: the name is a property or descriptor",
        ]);
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert_eq!(WiringCause::of_detail(&v[0].detail), WiringCause::NoSize);
        // Frozen objects are said in the detail of a read that found nothing. CHANGED ON PURPOSE
        // (round AD): the agent no longer writes one series-wide frozen line; the mark sits on the
        // probe's own line, and only that probe's verdict says it (see
        // `the_frozen_mark_is_read_per_path_not_from_any_line_of_the_series`).
        let v = run(&[
            "probe a.Reg._items: no live instance of a.Reg at this checkpoint: nothing measured",
            "probe a.Reg._items: objects are frozen (gc.freeze) and are not scanned",
        ]);
        assert!(
            v[0].detail.contains("frozen by gc.freeze"),
            "{}",
            v[0].detail
        );
    }

    fn attr_probe() -> serde_json::Value {
        json!([{"id": "P1", "finding": "F1", "site": "a.py:1",
                "target": {"kind": "py-attr", "module": "a", "qualname": "Model.rows"}}])
    }

    // A `py-attr` whose class does not hold the value is read from the live instances: its
    // columns are the instance probe's (sum, `.instances`, `.max`), and they read as one.
    #[test]
    fn a_py_attr_read_from_the_instances_reads_like_an_instance_probe() {
        let s = scene();
        let m = manifest(attr_probe(), &["F1"]);
        let ramp =
            |a: f64, step: f64| -> Vec<f64> { (0..9).map(|i| a + step * f64::from(i)).collect() };
        // A flat sum over live instances that went from 1 to 3 is not `changed` by its side column.
        let flat_over_three = || {
            vec![
                Col::gauge("probe:a.Model.rows", &[5.0; 9]),
                Col::gauge(
                    "probe:a.Model.rows.instances",
                    &[1.0, 1.0, 1.0, 2.0, 2.0, 2.0, 3.0, 3.0, 3.0],
                ),
                Col::gauge("probe:a.Model.rows.max", &[5.0; 9]),
            ]
        };
        let v = verdicts(&s, &m, flat_over_three(), |c| tie(c, 1));
        assert_eq!(v[0].verdict, Verdict::Constant, "{v:?}");
        assert_eq!(v[0].column.as_deref(), Some("probe:a.Model.rows"));
        assert!(
            v[0].detail.contains("read over 1..3 live instances"),
            "{}",
            v[0].detail
        );
        // A partial read of the same path: not measured, with the instance text.
        let v = verdicts_lim(
            &s,
            &m,
            flat_over_three(),
            |c| tie(c, 1),
            None,
            &[
                "probe a.Model.rows: partial read: some instances hold a value that is not a built-in container; its length is not read, so the sum leaves them out",
            ],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert!(
            v[0].detail.contains("a sum of part of the holder"),
            "{}",
            v[0].detail
        );
        // A growing sum still counts, and says what grew.
        let v = verdicts(
            &s,
            &m,
            vec![
                Col::counter("probe:a.Model.rows", &ramp(10.0, 10.0)),
                Col::counter("probe:a.Model.rows.instances", &[1.0; 9]),
                Col::counter("probe:a.Model.rows.max", &ramp(10.0, 10.0)),
            ],
            |c| tie(c, 1),
        );
        assert_eq!(v[0].verdict, Verdict::Grew, "{v:?}");
        assert!(
            v[0].detail.contains("the field grew in one instance"),
            "{}",
            v[0].detail
        );
    }

    // A class-read `py-attr` (not summed: no `.instances` column) writes `.bytes` as an ordinary
    // column of its holder. A flat count with growing bytes is growth, never a flat reading.
    #[test]
    fn a_class_read_py_attr_with_growing_bytes_grew() {
        let s = scene();
        let m = manifest(attr_probe(), &["F1"]);
        let ramp =
            |a: f64, step: f64| -> Vec<f64> { (0..9).map(|i| a + step * f64::from(i)).collect() };
        let v = verdicts(
            &s,
            &m,
            vec![
                Col::gauge("probe:a.Model.rows", &[5.0; 9]),
                Col::counter("probe:a.Model.rows.bytes", &ramp(100.0, 100.0)),
            ],
            |c| tie(c, 1),
        );
        assert_eq!(v[0].verdict, Verdict::Grew, "{v:?}");
        assert_eq!(v[0].column.as_deref(), Some("probe:a.Model.rows.bytes"));
    }

    // The scan guard leaves the index unbuilt at the late checkpoints: a flat sum of the early
    // points is not a measurement of the run, while growth in the points read still counts.
    #[test]
    fn a_flat_sum_with_unbuilt_index_points_is_not_measured() {
        let s = scene();
        let m = manifest(attr_probe(), &["F1"]);
        let unbuilt =
            ["probe a.Model.rows: instance index not built at this point: nothing measured"];
        let flat = || {
            vec![
                Col::gauge("probe:a.Model.rows", &[5.0; 9]),
                Col::gauge("probe:a.Model.rows.instances", &[1.0; 9]),
            ]
        };
        let v = verdicts_lim(&s, &m, flat(), |c| tie(c, 1), None, &unbuilt);
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert!(
            v[0].detail.contains("not built at some checkpoints"),
            "{}",
            v[0].detail
        );
        // Without the line the same flat column is a flat reading.
        let v = verdicts(&s, &m, flat(), |c| tie(c, 1));
        assert_eq!(v[0].verdict, Verdict::Constant, "{v:?}");
        // Growth in the points read is still growth.
        let ramp: Vec<f64> = (0..9).map(|i| 10.0 + 10.0 * f64::from(i)).collect();
        let v = verdicts_lim(
            &s,
            &m,
            vec![
                Col::counter("probe:a.Model.rows", &ramp),
                Col::gauge("probe:a.Model.rows.instances", &[1.0; 9]),
            ],
            |c| tie(c, 1),
            None,
            &unbuilt,
        );
        assert_eq!(v[0].verdict, Verdict::Grew, "{v:?}");
    }

    // A `py-attr` that was read from the instances and found none says so with the instance
    // remedy: not measured, never a failed path and never `not_loaded`.
    #[test]
    fn a_py_attr_with_no_live_instance_is_not_wired_with_the_keep_one_alive_remedy() {
        use dla_core::harness::WiringCause;
        let s = scene();
        let m = manifest(attr_probe(), &["F1"]);
        let v = verdicts_lim(
            &s,
            &m,
            vec![Col::gauge("os.rss", &[5.0; 9])],
            |_| {},
            None,
            &[
                "probe a.Model.rows: no live instance of a.Model at this checkpoint: nothing measured",
            ],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert_eq!(
            WiringCause::of_detail(&v[0].detail),
            WiringCause::NoInstance
        );
        assert!(
            v[0].detail
                .contains("keep an instance of Model alive until the last checkpoint")
                && !v[0].detail.contains("attribute path failed")
                && !v[0].detail.contains("dlaTrack"),
            "{}",
            v[0].detail
        );
        // The agent did not build its index at that point: not measured, never a miss.
        let v = verdicts_lim(
            &s,
            &m,
            vec![Col::gauge("os.rss", &[5.0; 9])],
            |_| {},
            None,
            &["probe a.Model.rows: instance index not built at this point: nothing measured"],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        // A class-read `py-attr` with a failed path keeps its own reading: the coverage speaks.
        let v = verdicts_lim(
            &s,
            &m,
            vec![Col::gauge("os.rss", &[5.0; 9])],
            |_| {},
            None,
            &[
                "probe a.Model.rows: attribute path failed at 'Model': the class cannot be found at module level",
            ],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert_eq!(
            WiringCause::of_detail(&v[0].detail),
            WiringCause::PathFailed
        );
    }

    // The mark of frozen objects is read from the probe's own line: another probe's note says
    // nothing about this one.
    #[test]
    fn the_frozen_mark_is_read_per_path_not_from_any_line_of_the_series() {
        let s = scene();
        let probes = json!([
            {"id": "P1", "finding": "F1", "site": "a.py:1",
             "target": {"kind": "py-instance", "module": "a", "qualname": "Reg", "attr": "_items"}},
            {"id": "P2", "finding": "F2", "site": "a.py:1",
             "target": {"kind": "py-instance", "module": "a", "qualname": "Pool", "attr": "_jobs"}},
        ]);
        let m = manifest(probes, &["F1", "F2"]);
        let hidden = "probe a.Reg._items: partial read: objects are frozen (gc.freeze) and are not scanned, so an instance among them is not read; the sum may leave instances out";
        let ramp = |step: f64| -> Vec<f64> { (0..9).map(|i| 10.0 + step * f64::from(i)).collect() };
        let cols = vec![
            Col::counter("probe:a.Reg._items", &ramp(10.0)),
            Col::counter("probe:a.Reg._items.instances", &[1.0; 9]),
            Col::counter("probe:a.Reg._items.max", &ramp(10.0)),
            Col::counter("probe:a.Pool._jobs", &ramp(10.0)),
            Col::counter("probe:a.Pool._jobs.instances", &[1.0; 9]),
            Col::counter("probe:a.Pool._jobs.max", &ramp(10.0)),
        ];
        let v = verdicts_lim(
            &s,
            &m,
            cols,
            |cs| {
                for c in cs {
                    c.finding = Some(FindingId::new(if c.name.contains("Reg") { 1 } else { 2 }));
                }
            },
            None,
            &[hidden],
        );
        let of = |n: u32| v.iter().find(|x| x.finding == FindingId::new(n)).unwrap();
        assert_eq!(of(1).verdict, Verdict::Grew, "{v:?}");
        assert!(
            of(1)
                .detail
                .contains("objects frozen by gc.freeze are not scanned"),
            "{}",
            of(1).detail
        );
        assert_eq!(of(2).verdict, Verdict::Grew, "{v:?}");
        assert!(
            !of(2).detail.contains("frozen"),
            "the clean probe must not carry the other's mark: {}",
            of(2).detail
        );
        // The same for a probe that read nothing: the other probe's mark is not its word.
        let v = verdicts_lim(
            &s,
            &m,
            vec![Col::gauge("os.rss", &[5.0; 9])],
            |_| {},
            None,
            &[
                hidden,
                "probe a.Pool._jobs: no live instance of a.Pool at this checkpoint: nothing measured",
            ],
        );
        let of = |n: u32| v.iter().find(|x| x.finding == FindingId::new(n)).unwrap();
        assert_eq!(of(2).verdict, Verdict::NotWired, "{v:?}");
        assert!(
            of(2).detail.contains("keep an instance of Pool alive")
                && !of(2).detail.contains("frozen"),
            "{}",
            of(2).detail
        );
    }

    #[test]
    fn a_flat_instance_probe_with_a_cut_read_is_not_constant() {
        let s = scene();
        let m = manifest(instance_probe(), &["F1"]);
        let v = verdicts_lim(
            &s,
            &m,
            vec![
                Col::gauge("probe:a.Reg._items", &[5.0; 9]),
                Col::gauge("probe:a.Reg._items.instances", &[1.0; 9]),
            ],
            |c| tie(c, 1),
            None,
            &["probe a.Reg._items: could not read the field: the read was cut by the deadline"],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert!(
            v[0].detail.contains("cut by the deadline"),
            "{}",
            v[0].detail
        );
    }

    #[test]
    fn a_partial_instance_sum_never_reads_as_flat_or_changed_but_its_growth_stays() {
        use dla_core::harness::WiringCause;
        let s = scene();
        let m = manifest(instance_probe(), &["F1"]);
        let partial = "probe a.Reg._items: partial read: objects are frozen (gc.freeze) and are not scanned, so an instance among them is not read";
        let ramp = |step: f64| -> Vec<f64> { (0..9).map(|i| 10.0 + step * f64::from(i)).collect() };
        let cols = |sum: Vec<f64>| {
            vec![
                Col::gauge("probe:a.Reg._items", &sum),
                Col::gauge("probe:a.Reg._items.instances", &[1.0; 9]),
                Col::gauge("probe:a.Reg._items.max", &sum),
            ]
        };
        // Flat: not measured, with the partial cause (a rerun can change it).
        let v = verdicts_lim(&s, &m, cols(vec![5.0; 9]), |c| tie(c, 1), None, &[partial]);
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert_eq!(WiringCause::of_detail(&v[0].detail), WiringCause::Partial);
        // A sum that moved but did not pass the gate is no `changed` either.
        let wobble = vec![5.0, 6.0, 5.0, 5.0, 6.0, 5.0, 5.0, 6.0, 5.0];
        let v = verdicts_lim(&s, &m, cols(wobble), |c| tie(c, 1), None, &[partial]);
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        // Growth of the part still counts, with the frozen objects named.
        let v = verdicts_lim(
            &s,
            &m,
            cols(ramp(10.0)),
            |c| tie(c, 1),
            None,
            &[
                partial,
                "instance probes: 4 objects are frozen (gc.freeze) and are not scanned",
            ],
        );
        assert_eq!(v[0].verdict, Verdict::Grew, "{v:?}");
        assert!(
            v[0].detail.contains("frozen by gc.freeze"),
            "{}",
            v[0].detail
        );
        // The same for a sum that left out instances it could not size.
        let unsized_note = "probe a.Reg._items: partial read: some instances hold a value that is not a built-in container; its length is not read, so the sum leaves them out";
        let v = verdicts_lim(
            &s,
            &m,
            cols(ramp(10.0)),
            |c| tie(c, 1),
            None,
            &[unsized_note],
        );
        assert_eq!(v[0].verdict, Verdict::Grew, "{v:?}");
        assert!(v[0].detail.contains("could not size"), "{}", v[0].detail);
    }

    #[test]
    fn a_second_finding_of_the_same_holder_reads_the_partial_sum_as_not_measured_too() {
        let s = scene();
        // One probe names F1; F2 is tied to the same columns by candidates.
        let m = manifest(instance_probe(), &["F1", "F2"]);
        let partial = "probe a.Reg._items: partial read: objects are frozen (gc.freeze) and are not scanned, so an instance among them is not read";
        let cols = vec![
            Col::gauge("probe:a.Reg._items", &[5.0; 9]),
            Col::gauge("probe:a.Reg._items.instances", &[1.0; 9]),
            Col::gauge("probe:a.Reg._items.max", &[5.0; 9]),
        ];
        let v = verdicts_lim(
            &s,
            &m,
            cols,
            |cs| {
                for c in cs {
                    c.finding = None;
                    c.candidates = vec![FindingId::new(1), FindingId::new(2)];
                }
            },
            None,
            &[partial],
        );
        assert_eq!(v.len(), 2, "{v:?}");
        for x in &v {
            assert_eq!(x.verdict, Verdict::NotWired, "{v:?}");
        }
    }

    #[test]
    fn an_instance_probe_read_at_one_checkpoint_is_not_a_flat_reading() {
        let s = scene();
        let m = manifest(instance_probe(), &["F1"]);
        let sparse = || {
            let mut c = Col::gauge("probe:a.Reg._items", &[5.0; 9]);
            for v in c.values.iter_mut().take(8) {
                *v = None;
            }
            c
        };
        let v = verdicts_lim(
            &s,
            &m,
            vec![sparse()],
            |c| tie(c, 1),
            None,
            &["probe a.Reg._items: no live instance of a.Reg at this checkpoint: nothing measured"],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        // Even with no word from the agent it is not a constant.
        let v = verdicts_lim(&s, &m, vec![sparse()], |c| tie(c, 1), None, &[]);
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
    }

    #[test]
    fn the_side_columns_of_an_instance_probe_are_never_the_holders_reading() {
        let s = scene();
        let m = manifest(instance_probe(), &["F1"]);
        // A flat sum with a largest instance and a sampled walk that moved a little.
        let v = verdicts(
            &s,
            &m,
            vec![
                Col::gauge("probe:a.Reg._items", &[5.0; 9]),
                Col::gauge("probe:a.Reg._items.instances", &[1.0; 9]),
                Col::gauge(
                    "probe:a.Reg._items.max",
                    &[5.0, 6.0, 5.0, 6.0, 5.0, 6.0, 5.0, 6.0, 5.0],
                ),
                Col::gauge(
                    "probe:a.Reg._items.reachable",
                    &[9.0, 8.0, 9.0, 7.0, 9.0, 8.0, 9.0, 7.0, 9.0],
                ),
            ],
            |c| tie(c, 1),
        );
        assert_eq!(v[0].verdict, Verdict::Constant, "{v:?}");
        assert_eq!(v[0].column.as_deref(), Some("probe:a.Reg._items"));
    }

    #[test]
    fn a_flat_probe_column_of_a_series_the_process_stopped_is_not_a_flat_reading() {
        let s = scene();
        let m = manifest(json!([py_probe("P1", "F1", "CACHE")]), &["F1"]);
        let cols = || vec![Col::gauge("probe:a.CACHE", &[5.0; 9])];
        let stopped = "driver D1 stopped its series at round 3 of 8 on purpose";
        // Stopped on purpose and short: unknown, the same as an `executed` reading.
        let v = verdicts_lim(&s, &m, cols(), |c| tie(c, 1), Some((9, 8)), &[stopped]);
        assert_eq!(v[0].verdict, Verdict::Unknown, "{v:?}");
        assert!(v[0].detail.contains("SHORTENED"), "{}", v[0].detail);
        // The same flat column of a series nothing stopped keeps its reading.
        let v = verdicts_lim(&s, &m, cols(), |c| tie(c, 1), Some((9, 8)), &[]);
        assert_eq!(v[0].verdict, Verdict::Constant, "{v:?}");
    }

    #[test]
    fn a_module_probe_that_hit_its_walk_deadline_is_a_partial_read_not_a_failed_path() {
        use dla_core::harness::WiringCause;
        let s = scene();
        let m = manifest(
            json!([{"id": "P1", "finding": "F1", "site": "a.py:1",
                    "target": {"kind": "py-module", "module": "a"}}]),
            &["F1"],
        );
        let v = verdicts_lim(
            &s,
            &m,
            vec![Col::gauge("os.rss", &[5.0; 9])],
            |_| {},
            None,
            &[
                "probe a: partial read: the walk stopped at the deadline after 60 s, so the holder was not read to the end",
            ],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert_eq!(WiringCause::of_detail(&v[0].detail), WiringCause::Partial);
        // Its own words, not the failed-path ones.
        assert!(
            v[0].detail.contains("not read to the end")
                && !v[0].detail.contains("could not read it"),
            "{}",
            v[0].detail
        );
    }

    #[test]
    fn a_read_fault_of_a_loaded_module_is_no_size_not_a_failed_path() {
        use dla_core::harness::WiringCause;
        let s = scene();
        let m = manifest(
            json!([{"id": "P1", "finding": "F1", "site": "a.py:1",
                    "target": {"kind": "py-global", "module": "a", "name": "CACHE"}}]),
            &["F1"],
        );
        let v = verdicts_lim(
            &s,
            &m,
            vec![Col::gauge("os.rss", &[5.0; 9])],
            |_| {},
            None,
            &["probe a.CACHE: could not read the field: TypeError: odd value"],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert_eq!(
            WiringCause::of_detail(&v[0].detail),
            WiringCause::NoSize,
            "{}",
            v[0].detail
        );
    }

    #[test]
    fn a_node_walk_cut_by_the_object_cap_is_a_partial_read_not_a_failed_path() {
        use dla_core::harness::WiringCause;
        let s = scene();
        let m = manifest(
            json!([{"id": "P1", "finding": "F1", "site": "a.py:1",
                    "target": {"kind": "node-module", "file": "src/store.js"}}]),
            &["F1"],
        );
        let said = "probe src/store.js: partial read: walk truncated at 2000000 objects, so the holder was not read to the end";
        let v = verdicts_lim(
            &s,
            &m,
            vec![Col::gauge("os.rss", &[5.0; 9])],
            |_| {},
            None,
            &[said],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert_eq!(WiringCause::of_detail(&v[0].detail), WiringCause::Partial);
    }

    #[test]
    fn a_flat_or_changed_column_of_a_cut_walk_is_not_wired_never_constant() {
        use dla_core::harness::WiringCause;
        let s = scene();
        // A Python module global and a Node module and binding: the count at the cut is the cap.
        let cases = [
            (
                json!({"kind": "py-global", "module": "a", "name": "CACHE"}),
                "probe:a.CACHE",
                "probe a.CACHE: partial read: walk truncated at 1000 objects, so the holder was not read to the end",
            ),
            (
                json!({"kind": "node-module", "file": "src/store.js"}),
                "probe:src/store.js:orders",
                "probe src/store.js: partial read: walk truncated at 2000000 objects, so the holder was not read to the end",
            ),
            (
                json!({"kind": "node-binding", "file": "src/store.js", "name": "orders"}),
                "probe:src/store.js:orders",
                "probe src/store.js:orders: partial read: walk stopped at the time budget, so the holder was not read to the end",
            ),
        ];
        for (target, column, said) in cases {
            let m = manifest(
                json!([{"id": "P1", "finding": "F1", "site": "a.py:1", "target": target}]),
                &["F1"],
            );
            // Flat at the cap, and a column that moved without passing the gate.
            for ramp in [
                vec![1000.0; 9],
                vec![
                    1000.0, 1000.0, 1000.0, 1000.0, 1000.0, 1000.0, 1000.0, 1001.0, 1000.0,
                ],
            ] {
                let v = verdicts_lim(
                    &s,
                    &m,
                    vec![Col::counter(column, &ramp)],
                    |c| tie(c, 1),
                    None,
                    &[said],
                );
                assert_eq!(v[0].verdict, Verdict::NotWired, "{said}: {v:?}");
                assert_eq!(
                    WiringCause::of_detail(&v[0].detail),
                    WiringCause::Partial,
                    "{}",
                    v[0].detail
                );
            }
            // The same column with no limitation is the flat reading it always was.
            let v = verdicts_lim(
                &s,
                &m,
                vec![Col::counter(column, &[1000.0; 9])],
                |c| tie(c, 1),
                None,
                &[],
            );
            assert_eq!(v[0].verdict, Verdict::Constant, "{column}: {v:?}");
            // A column that grew is growth whatever the status says.
            let ramp: Vec<f64> = (0..9).map(|i| 10.0 * f64::from(i + 1)).collect();
            let v = verdicts_lim(
                &s,
                &m,
                vec![Col::counter(column, &ramp)],
                |c| tie(c, 1),
                None,
                &[said],
            );
            assert_eq!(v[0].verdict, Verdict::Grew, "{said}: {v:?}");
        }
    }

    #[test]
    fn a_node_module_that_loaded_without_a_probe_accessor_is_not_wired_not_not_loaded() {
        use dla_core::harness::WiringCause;
        let s = scene();
        let m = manifest(
            json!([{"id": "P1", "finding": "F1", "site": "a.py:1",
                    "target": {"kind": "node-module", "file": "src/store.js"}}]),
            &["F1"],
        );
        let said = "probe src/store.js: module has no probe accessor (loaded before the agent)";
        let v = verdicts_lim(
            &s,
            &m,
            vec![Col::gauge("os.rss", &[5.0; 9])],
            |_| {},
            None,
            &[said],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{said}: {v:?}");
        assert!(!v[0].detail.contains("never loaded"), "{}", v[0].detail);
        assert_eq!(
            WiringCause::of_detail(&v[0].detail),
            WiringCause::PathFailed
        );
    }

    #[test]
    fn a_node_binding_whose_module_has_no_probe_accessor_is_not_wired_not_not_loaded() {
        use dla_core::harness::WiringCause;
        let s = scene();
        let m = manifest(
            json!([{"id": "P1", "finding": "F1", "site": "a.py:1",
                    "target": {"kind": "node-binding", "file": "src/store.js", "name": "orders"}}]),
            &["F1"],
        );
        let said =
            "probe src/store.js:orders: module has no probe accessor (loaded before the agent)";
        let v = verdicts_lim(
            &s,
            &m,
            vec![Col::gauge("os.rss", &[5.0; 9])],
            |_| {},
            None,
            &[said],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{said}: {v:?}");
        assert!(!v[0].detail.contains("never loaded"), "{}", v[0].detail);
        assert_eq!(
            WiringCause::of_detail(&v[0].detail),
            WiringCause::PathFailed
        );
    }

    #[test]
    fn an_es_module_the_node_agent_could_not_check_is_not_said_to_be_loaded() {
        use dla_core::harness::WiringCause;
        let s = scene();
        let m = manifest(
            json!([{"id": "P1", "finding": "F1", "site": "a.py:1",
                    "target": {"kind": "node-module", "file": "src/store.js"}}]),
            &["F1"],
        );
        let v = verdicts_lim(
            &s,
            &m,
            vec![Col::gauge("os.rss", &[5.0; 9])],
            |_| {},
            None,
            &[
                "probe src/store.js: could not tell whether the module loaded: module-level bindings of ES modules need Node 22.15+ or 23.5+ (module.registerHooks); this is Node 20.1.0",
            ],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert!(
            !v[0].detail.contains("is loaded") && !v[0].detail.contains("never loaded"),
            "{}",
            v[0].detail
        );
        assert_eq!(
            WiringCause::of_detail(&v[0].detail),
            WiringCause::Unrecorded
        );
    }

    #[test]
    fn a_growing_instance_probe_says_what_grew_and_a_flat_one_says_how_many_instances_it_read() {
        let s = scene();
        let m = manifest(instance_probe(), &["F1"]);
        let ramp =
            |a: f64, step: f64| -> Vec<f64> { (0..9).map(|i| a + step * f64::from(i)).collect() };
        // One instance, the field grew: the sum follows the field.
        let v = verdicts(
            &s,
            &m,
            vec![
                Col::counter("probe:a.Reg._items", &ramp(10.0, 10.0)),
                Col::counter("probe:a.Reg._items.instances", &[1.0; 9]),
                Col::counter("probe:a.Reg._items.max", &ramp(10.0, 10.0)),
            ],
            |c| tie(c, 1),
        );
        assert_eq!(v[0].verdict, Verdict::Grew, "{v:?}");
        assert!(
            v[0].detail.contains("over 1 instance")
                || v[0].detail.contains("the field grew in one instance"),
            "{}",
            v[0].detail
        );
        // The number of instances grew with the sum: the growth follows the instances.
        let v = verdicts(
            &s,
            &m,
            vec![
                Col::counter("probe:a.Reg._items", &ramp(10.0, 10.0)),
                Col::counter("probe:a.Reg._items.instances", &ramp(1.0, 1.0)),
                Col::counter("probe:a.Reg._items.max", &[10.0; 9]),
            ],
            |c| tie(c, 1),
        );
        assert_eq!(v[0].verdict, Verdict::Grew, "{v:?}");
        assert!(
            v[0].detail.contains("follows the number of live instances")
                && v[0].detail.contains("instances 2 -> 9"),
            "{}",
            v[0].detail
        );
        // A growing side column does not make a flat sum a growth of the holder.
        let v = verdicts(
            &s,
            &m,
            vec![
                Col::gauge("probe:a.Reg._items", &[5.0; 9]),
                Col::counter("probe:a.Reg._items.instances", &ramp(1.0, 1.0)),
                Col::counter("probe:a.Reg._items.reachable", &ramp(10.0, 10.0)),
            ],
            |c| tie(c, 1),
        );
        assert_ne!(v[0].verdict, Verdict::Grew, "{v:?}");
        // A flat sum over a changing set of instances says so.
        let v = verdicts(
            &s,
            &m,
            vec![
                Col::gauge("probe:a.Reg._items", &[5.0; 9]),
                Col::gauge(
                    "probe:a.Reg._items.instances",
                    &[1.0, 2.0, 3.0, 1.0, 2.0, 3.0, 1.0, 2.0, 3.0],
                ),
                Col::gauge("probe:a.Reg._items.max", &[5.0; 9]),
            ],
            |c| tie(c, 1),
        );
        assert_eq!(v[0].verdict, Verdict::Constant, "{v:?}");
        assert!(
            v[0].detail.contains("read over 1..3 live instances")
                && v[0]
                    .detail
                    .contains("a point with no live instance has no value"),
            "{}",
            v[0].detail
        );
    }

    #[test]
    fn a_node_module_that_loaded_with_no_readable_binding_is_not_wired_not_not_loaded() {
        use dla_core::harness::WiringCause;
        let s = scene();
        let m = manifest(
            json!([{"id": "P1", "finding": "F1", "site": "a.py:1",
                    "target": {"kind": "node-module", "file": "src/store.js"}}]),
            &["F1"],
        );
        let cols = || vec![Col::gauge("os.rss", &[5.0; 9])];
        let v = verdicts_lim(
            &s,
            &m,
            cols(),
            |_| {},
            None,
            &["probe src/store.js: loaded, no container (the module holds no container)"],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert_eq!(WiringCause::of_detail(&v[0].detail), WiringCause::NoSize);
        let v = verdicts_lim(
            &s,
            &m,
            cols(),
            |_| {},
            None,
            &["probe src/store.js: module not loaded"],
        );
        assert_eq!(v[0].verdict, Verdict::NotLoaded, "{v:?}");
    }

    #[test]
    fn a_node_binding_not_found_is_not_wired_with_the_path_cause() {
        use dla_core::harness::WiringCause;
        let s = scene();
        let m = manifest(
            json!([{"id": "P1", "finding": "F1", "site": "a.py:1",
                    "target": {"kind": "node-binding", "file": "src/store.js", "name": "name"}}]),
            &["F1"],
        );
        let v = verdicts_lim(
            &s,
            &m,
            vec![Col::gauge("os.rss", &[5.0; 9])],
            |_| {},
            None,
            &["probe src/store.js:name: binding not found at module top level"],
        );
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert_eq!(
            WiringCause::of_detail(&v[0].detail),
            WiringCause::PathFailed
        );
    }

    #[test]
    fn an_ok_module_probe_does_not_claim_it_read_the_targets_own_holder() {
        let s = scene();
        let m = manifest(
            json!([{"id": "P1", "finding": "F1", "site": "a.py:1",
                    "target": {"kind": "node-module", "file": "src/store.js"}}]),
            &["F1"],
        );
        let v = verdicts_lim(
            &s,
            &m,
            vec![Col::gauge("os.rss", &[5.0; 9])],
            |_| {},
            None,
            &["probe src/store.js: ok"],
        );
        assert!(
            v[0].detail.contains("read some container of the module"),
            "{}",
            v[0].detail
        );
        assert!(!v[0].detail.contains("read its holder"), "{}", v[0].detail);
    }

    #[test]
    fn a_python_path_failure_is_a_miss_only_when_the_coverage_says_the_function_did_not_run() {
        let lim = ["probe a.CACHE: attribute path failed at 'x': AttributeError: no attribute"];
        let cols = || vec![Col::gauge("os.rss", &[5.0; 9])];
        let m = manifest(json!([py_probe("P1", "F1", "CACHE")]), &["F1"]);
        // No coverage data for this run: not measured.
        let s = scene();
        let v = verdicts_lim(&s, &m, cols(), |_| {}, None, &lim);
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert!(v[0].detail.contains("no coverage data"), "{}", v[0].detail);
        // No proof that the code ran: the queue must not settle on this one run.
        assert!(
            !v[0]
                .detail
                .contains(dla_core::harness::WIRING_CODE_RAN_MARK),
            "{}",
            v[0].detail
        );
        // The writer function ran: not measured, and the detail says it ran.
        let s = scene();
        write_run(
            &s,
            json!({"kind": "functions", "functions": [{"file": "a.py", "name": "Cart.add", "line": 5}]}),
        );
        let v = verdicts_lim(&s, &m, cols(), |_| {}, None, &lim);
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert!(v[0].detail.contains("was executed"), "{}", v[0].detail);
        // The function ran but the record has no line counts: no proof, so no mark.
        assert!(
            !v[0]
                .detail
                .contains(dla_core::harness::WIRING_CODE_RAN_MARK),
            "{}",
            v[0].detail
        );
        // The counts of the lines that add to the holder are unknown: no proof either.
        let s = scene();
        write_run(
            &s,
            json!({"kind": "functions", "functions": [{"file": "a.py", "name": "Cart.add", "line": 5}],
                   "lines": [{"file": "a.py", "line": 6, "count": null, "why": "not counted"}]}),
        );
        let v = verdicts_lim(&s, &m, cols(), |_| {}, None, &lim);
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert!(
            !v[0]
                .detail
                .contains(dla_core::harness::WIRING_CODE_RAN_MARK),
            "{}",
            v[0].detail
        );
        // A line that adds to the holder ran: the proof, and one run settles it.
        let s = scene();
        write_run(
            &s,
            json!({"kind": "functions", "functions": [{"file": "a.py", "name": "Cart.add", "line": 5}],
                   "lines": [{"file": "a.py", "line": 6, "count": 4}]}),
        );
        let v = verdicts_lim(&s, &m, cols(), |_| {}, None, &lim);
        assert_eq!(v[0].verdict, Verdict::NotWired, "{v:?}");
        assert!(
            v[0].detail
                .contains(dla_core::harness::WIRING_CODE_RAN_MARK),
            "{}",
            v[0].detail
        );
        // The function did not run: that is the reading, and the path failure is kept as text.
        let s = scene();
        write_run(
            &s,
            json!({"kind": "functions", "functions": [{"file": "a.py", "name": "other", "line": 9}]}),
        );
        let v = verdicts_lim(&s, &m, cols(), |_| {}, None, &lim);
        assert_eq!(v[0].verdict, Verdict::NotExecuted, "{v:?}");
        assert!(
            v[0].detail.contains("attribute path failed"),
            "{}",
            v[0].detail
        );
    }

    #[test]
    fn a_jvm_class_probe_whose_class_the_agent_says_is_not_loaded_stays_not_loaded() {
        let (s, m) = jvm_scene(json!(["shop.Cart"]));
        let said = "probe shop.Cart: class not loaded: shop.Cart";
        let v = verdicts_lim(
            &s,
            &m,
            vec![Col::gauge("os.rss", &[5.0; 9])],
            |_| {},
            None,
            &[said],
        );
        assert_eq!(v[0].verdict, Verdict::NotLoaded, "{v:?}");
        assert!(v[0].detail.contains("shop.Cart"), "{}", v[0].detail);
    }

    #[test]
    fn a_jvm_static_probe_of_a_field_the_class_does_not_have_gives_the_coverage_verdict() {
        // The holder's owner is the class initialiser: the class loaded, and it has no static
        // field `<clinit>` to read.
        let (s, _) = jvm_scene(json!(["shop.Cart"]));
        let m = manifest(
            json!([{"id": "P1", "finding": "F3", "site": "Cart.java:2",
                    "target": {"kind": "jvm-static", "class": "shop.Cart", "field": "<clinit>"}}]),
            &["F3"],
        );
        let cols = || vec![Col::gauge("os.rss", &[5.0; 9])];
        let v = verdicts_lim(
            &s,
            &m,
            cols(),
            |_| {},
            None,
            &["probe shop.Cart.<clinit>: no such field"],
        );
        assert_eq!(v[0].verdict, Verdict::Executed, "{v:?}");
        assert!(
            v[0].detail.starts_with(
                "shop.Cart loaded and has no static field <clinit>: the holder is not a static field, so its size is not measured; "
            ),
            "{}",
            v[0].detail
        );
        // Without that statement of the agent nothing says the class loaded.
        let v = verdicts_lim(&s, &m, cols(), |_| {}, None, &[]);
        assert_eq!(v[0].verdict, Verdict::NotLoaded, "{v:?}");
    }

    // ---- a no-probe target in a harness whose live heap grew is a lead, not `executed`

    fn column(name: &str, gate: GateVerdict, rise: f64) -> ColumnTrend {
        ColumnTrend {
            name: name.into(),
            unit: dla_core::series::Unit::Bytes,
            kind: dla_core::series::ColumnKind::Gauge,
            region: dla_core::series::SeriesRegion::Heap,
            site: None,
            finding: None,
            candidates: vec![],
            n: 8,
            mk: None,
            sen: None,
            halves: None,
            every_delta: None,
            noise: 0.0,
            rise,
            shape: dla_stats::TrendShape::Stair,
            gate,
            gate_failed: vec![],
            gate_note: None,
            resized: false,
        }
    }

    /// An `executed` verdict of target `id` whose writer lines ran `counts` times each.
    fn executed(id: u32, counts: &[Option<u64>]) -> TargetVerdict {
        TargetVerdict {
            undone: false,
            threads_missed: false,
            finding: FindingId::new(id),
            verdict: Verdict::Executed,
            column: None,
            detail: "function send was executed".into(),
            declared: true,
            writers: counts
                .iter()
                .enumerate()
                .map(|(i, c)| dla_core::trend::WriterCount {
                    file: "src/q.rs".into(),
                    line: 30 + i as u32,
                    count: *c,
                })
                .collect(),
        }
    }

    fn lead(cols: &[ColumnTrend], v: Vec<TargetVerdict>) -> Vec<TargetVerdict> {
        heap_lead_over(cols, &|_| true, "H3", "S5", v)
    }

    #[test]
    fn a_target_whose_writer_lines_ran_in_a_harness_whose_live_heap_grew_is_a_lead() {
        let cols = [
            column("os.rss", GateVerdict::Pass, 9e6),
            column("native.live_bytes", GateVerdict::Pass, 3.44e6),
        ];
        let out = lead(
            &cols,
            vec![
                executed(41, &[Some(5733), Some(1913)]),
                executed(6, &[Some(2)]),
            ],
        );
        assert_eq!(out[0].verdict, Verdict::GrewUntied, "{out:?}");
        assert_eq!(out[0].column.as_deref(), Some("native.live_bytes"));
        assert!(
            out[0]
                .detail
                .contains("the heap of H3 grew (S5 native.live_bytes stair, +3.44 MB)")
                && out[0].detail.contains("nothing measured its holder")
                && out[0].detail.contains("ran 7646 times")
                && out[0].detail.contains("F6"),
            "{}",
            out[0].detail
        );
        // Several targets are all listed, each with the same lead.
        assert_eq!(out[1].verdict, Verdict::GrewUntied);
        assert!(out[1].detail.contains("F41"), "{}", out[1].detail);
    }

    #[test]
    fn a_peak_only_stair_gives_nothing() {
        let cols = [
            column("native.peak_bytes", GateVerdict::Pass, 3.44e6),
            column("os.vm_data", GateVerdict::Pass, 3.44e6),
            column("native.live_bytes", GateVerdict::Fail, 0.0),
        ];
        let out = lead(&cols, vec![executed(41, &[Some(100)])]);
        assert_eq!(out[0].verdict, Verdict::Executed, "{out:?}");
    }

    #[test]
    fn a_target_that_never_ran_or_has_no_count_gets_nothing() {
        let cols = [column("native.live_bytes", GateVerdict::Pass, 3.44e6)];
        let out = lead(
            &cols,
            vec![
                executed(21, &[Some(0)]),
                executed(22, &[None]),
                executed(23, &[]),
            ],
        );
        assert!(
            out.iter().all(|v| v.verdict == Verdict::Executed),
            "{out:?}"
        );
        let mut never = executed(6, &[Some(9)]);
        never.verdict = Verdict::NotExecuted;
        assert_eq!(lead(&cols, vec![never])[0].verdict, Verdict::NotExecuted);
    }

    #[test]
    fn a_column_tied_to_a_declared_target_is_a_growth_not_a_lead() {
        let mut tied = column("native.live_bytes@src/q.rs:35", GateVerdict::Pass, 1e6);
        tied.candidates = vec![FindingId::new(41)];
        let cols = [tied, column("native.live_bytes", GateVerdict::Pass, 3.44e6)];
        let out = lead(&cols, vec![executed(41, &[Some(100)])]);
        assert_eq!(out[0].verdict, Verdict::Executed, "{out:?}");
    }

    #[test]
    fn a_target_outside_the_heap_region_gets_nothing() {
        let cols = [column("native.live_bytes", GateVerdict::Pass, 3.44e6)];
        let out = heap_lead_over(
            &cols,
            &|_| false,
            "H3",
            "S5",
            vec![executed(41, &[Some(5)])],
        );
        assert_eq!(out[0].verdict, Verdict::Executed);
    }
}
