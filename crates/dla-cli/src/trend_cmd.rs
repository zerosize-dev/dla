//! `dla trend <S|path> [--column <name>]... [--against <S2>] [--finding <F>]`.
//!
//! Reads a measurement series, takes the post-warm-up points of every column (or the
//! named ones), runs the `dla-stats` analysis (every-delta gate for counters, slope gate
//! for gauges), ties the columns to findings by site, writes `trend/T<n>.json` and adds
//! one `growth-series` and/or one `unit-count-series` evidence record. With `--against`
//! it also compares the columns with a repeated-keys series and adds a `keys`
//! discriminator.

use std::{
    fs,
    path::{Path, PathBuf},
};

use clap::Args;
use dla_core::{
    CoverageManifest, EvidenceId, FindingId, FindingState, Ledger, MAX_RESULT_BYTES, RunState,
    discriminator::{DiscriminatorResult, Favors},
    error::codes,
    evidence::{
        Authority, CoverageStatus, EvidenceCoverage, EvidenceKind, Signal, Source, tool_class,
    },
    finding::Polarity,
    fsutil::{to_pretty_json, write_atomic},
    paths::to_slash,
    series::{ColumnKind, KeyMode, SeriesFile, SeriesSourceKind, numbered},
    toolctx::{EvidenceSpec, ToolCtx},
    trend::{ColumnTrend, TREND_DIR, TrendReport, finding_region, finding_shape},
};
use dla_stats::GateThresholds;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    ctx::Ctx,
    fail::{Failure, Res},
    parse::parse_enum,
    stage,
};

#[path = "trend/against.rs"]
mod against;
#[path = "trend/analysis.rs"]
pub(crate) mod analysis;
#[path = "trend/candidates.rs"]
mod candidates;
#[path = "trend/short.rs"]
mod short;
#[path = "trend/summary.rs"]
mod summary;
#[path = "trend/verdicts.rs"]
pub(crate) mod verdicts;

/// Flags of `dla trend`.
#[derive(Args, Debug)]
pub struct TrendArgs {
    /// The series: an ID in this run's series/ directory (S3) or a path to a series file.
    series: String,
    /// Analyse only this column (repeatable); default: every column.
    #[arg(long = "column", value_name = "NAME")]
    columns: Vec<String>,
    /// A repeated-keys series (S4) to compare with this fresh-keys series: writes one
    /// `keys` discriminator.
    #[arg(long, value_name = "S2")]
    against: Option<String>,
    /// With --against: the finding the discriminator is bound to.
    #[arg(long, value_parser = parse_enum::<FindingId>, requires = "against")]
    finding: Option<FindingId>,
}

/// A series read from disk, with where it came from.
struct Loaded {
    series: SeriesFile,
    /// Path relative to the run directory when the file lives there.
    rel: Option<String>,
    path: PathBuf,
}

fn load(tc: &ToolCtx, arg: &str) -> Res<Loaded> {
    let in_run = numbered('S', arg).map(|_| SeriesFile::path_in(&tc.run_dir, arg));
    if let Some(p) = in_run.as_ref().filter(|p| p.is_file()) {
        return Ok(Loaded {
            series: SeriesFile::load_path(p)?,
            rel: Some(format!("series/{arg}.json")),
            path: p.clone(),
        });
    }
    let path = PathBuf::from(arg);
    if !path.is_file() {
        let have = existing_series(&tc.run_dir);
        return Err(Failure::refuse(
            codes::INVALID_VALUE,
            format!(
                "{arg:?} is neither a series in run {} nor a file",
                tc.run_id
            ),
            "an existing series ID (S3) or a path to a series file",
            if have.is_empty() {
                "dla harness run H1 --mode both   (or dla sample --pid <pid>) to write a series"
                    .to_owned()
            } else {
                format!(
                    "dla trend {}   (series in this run: {})",
                    have[0],
                    have.join(", ")
                )
            },
        ));
    }
    let abs = std::path::absolute(&path).unwrap_or(path);
    let rel = abs.strip_prefix(&tc.run_dir).ok().map(to_slash);
    Ok(Loaded {
        series: SeriesFile::load_path(&abs)?,
        rel,
        path: abs,
    })
}

fn existing_series(run_dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(run_dir.join(dla_core::series::SERIES_DIR)) else {
        return Vec::new();
    };
    let mut ids: Vec<(u32, String)> = rd
        .filter_map(Result::ok)
        // An empty file is an id reserved by a writer that has not finished.
        .filter(|e| dla_core::fsutil::is_written(&e.path()))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.strip_suffix(".json")?.to_owned();
            Some((numbered('S', &id)?, id))
        })
        .collect();
    ids.sort();
    ids.into_iter().map(|(_, id)| id).take(8).collect()
}

/// The `Artifact` source of a series file.
fn series_source(tc: &ToolCtx, l: &Loaded) -> Res<Source> {
    if let Some(rel) = &l.rel {
        return Ok(tc.artifact_source(rel)?);
    }
    let bytes = fs::read(&l.path).map_err(|e| dla_core::Error::io(&l.path, e))?;
    Ok(Source::Artifact {
        path: to_slash(&l.path),
        sha256: hex::encode(Sha256::digest(&bytes)),
    })
}

fn check_modes(a: &Loaded, b: &Loaded, a_arg: &str, b_arg: &str) -> Res<()> {
    let ok = matches!(a.series.source.mode, None | Some(KeyMode::Fresh))
        && matches!(b.series.source.mode, None | Some(KeyMode::Repeated));
    if ok {
        return Ok(());
    }
    let swapped = matches!(a.series.source.mode, Some(KeyMode::Repeated))
        && matches!(b.series.source.mode, Some(KeyMode::Fresh));
    let (msg, fix) = if swapped {
        (
            format!("{a_arg} is a repeated-keys series and {b_arg} a fresh-keys series"),
            format!("dla trend {b_arg} --against {a_arg}"),
        )
    } else {
        (
            format!(
                "--against compares a fresh-keys series with a repeated-keys one, but {a_arg} is {} and {b_arg} is {}",
                mode_name(&a.series),
                mode_name(&b.series)
            ),
            "dla harness run H1 --mode both   (a driver harness writes a fresh and a repeated series)"
                .to_owned(),
        )
    };
    Err(Failure::refuse(
        codes::INVALID_VALUE,
        msg,
        "a fresh-keys series and a repeated-keys series",
        fix,
    ))
}

fn mode_name(s: &SeriesFile) -> &'static str {
    s.source.mode.map_or("of unknown mode", |m| m.as_str())
}

/// `dla trend`.
pub fn run(ctx: &Ctx, project: &Path, data: Option<&PathBuf>, a: TrendArgs) -> Res<Value> {
    RunState::load(&ctx.run_dir)?;
    let tc = stage::tool_ctx(project, ctx, data);
    let main = load(&tc, &a.series)?;
    let idx = analysis::select(&main.series, &a.columns)?;
    let other = match &a.against {
        Some(arg) => {
            let o = load(&tc, arg)?;
            check_modes(&main, &o, &a.series, arg)?;
            Some(o)
        }
        None => None,
    };
    let mut ledger = tc.ledger()?;
    if let Some(f) = &a.finding
        && ledger.finding(f).is_none()
    {
        return Err(Failure::refuse(
            codes::UNKNOWN_FINDING,
            format!("{f} is not in the ledger"),
            "an existing finding for --finding",
            "dla run status   (lists findings)",
        ));
    }

    // A series `dla summarize` wrote from captures is judged by the capture rule it was judged by
    // there, not by the slope gate: the report's thresholds say so (its fewest points are the
    // rule's, not the gate's eight), the evidence's limitations name the rule, and a series of
    // three captures is not a short one.
    let capture = analysis::is_capture_series(&main.series);
    let judged_by = analysis::rule_line(&main.series);
    let th = if capture {
        GateThresholds {
            min_points: crate::summarize::rule::MIN_DUMPS as u32,
            ..GateThresholds::default()
        }
    } else {
        GateThresholds::default()
    };
    let mut cols = analysis::analyze_series(&main.series, &idx, &th);
    candidates::Matcher::new(project, &ledger)
        .with_census(&ctx.run_dir)
        .fill(&mut cols);

    // One verdict per targeted finding, stored with the report and never recomputed.
    let target_verdicts = verdicts::compute(&verdicts::Inputs {
        project,
        run_dir: &ctx.run_dir,
        ledger: &ledger,
        series: &main.series,
        columns: &cols,
        too_short: (!capture && short::is_short(&main.series, &th))
            .then(|| short::points(&main.series, &th)),
        executed: None,
    });

    // Persist the full report first: the evidence points at it.
    let trend_id = tc.next_trend_id();
    let report = TrendReport {
        targets: target_verdicts.clone(),
        schema_version: dla_core::trend::TREND_SCHEMA_VERSION,
        id: trend_id.clone(),
        series: main.series.id.clone(),
        thresholds: th,
        columns: cols.clone(),
    };
    report.save(&tc.run_dir)?;
    let raw = format!("{TREND_DIR}/{trend_id}.json");
    let source = series_source(&tc, &main)?;
    let authority = crate::gap_cmd::series_authority(&main.series);
    // The growth measurement's own signal: `dla ledger strong` judges it independent of a
    // retention record or an intervention by tool, class and source.
    let signal = Signal::new(
        "dla-trend",
        tool_class::HARNESS_SERIES,
        match &source {
            Source::Artifact { sha256, .. } => sha256,
            _ => "",
        },
    );

    let (gauges, counters) = summary::by_kind(&cols);
    let mut evidence: Vec<(EvidenceKind, EvidenceId)> = Vec::new();
    for (kind, group, ckind) in [
        (EvidenceKind::GrowthSeries, &gauges, ColumnKind::Gauge),
        (
            EvidenceKind::UnitCountSeries,
            &counters,
            ColumnKind::Counter,
        ),
    ] {
        if group.is_empty() {
            continue;
        }
        let total = main
            .series
            .columns
            .iter()
            .filter(|c| c.kind == ckind)
            .count() as u64;
        let mut spec = EvidenceSpec::new(
            kind,
            "dla",
            env!("CARGO_PKG_VERSION"),
            summary::summarize(&trend_id, &main.series, group, &target_verdicts, &signal),
        );
        spec.authority = authority;
        spec.raw = Some(raw.clone());
        spec.source = Some(source.clone());
        spec.coverage = EvidenceCoverage {
            status: if group.len() as u64 == total {
                CoverageStatus::Complete
            } else {
                CoverageStatus::Partial
            },
            examined: Some(group.len() as u64),
            total: Some(total),
        };
        spec.limitations = main.series.limitations.clone();
        spec.limitations.push(
            judged_by
                .clone()
                .unwrap_or_else(|| "gate thresholds are provisional (not calibrated)".to_owned()),
        );
        let id = tc.add_evidence(&mut ledger, spec)?;
        evidence.push((kind, id));
    }

    // Key-mode comparison.
    let keys = match &other {
        Some(o) => Some(keys_test(
            &tc,
            &mut ledger,
            &main,
            o,
            &cols,
            &idx,
            &a,
            &trend_id,
            &source,
        )?),
        None => None,
    };

    // The residual rows of the series, as `dla gap <S> --residual` writes them: the gate and the
    // capture item read them, and a model that was never told to run that command still gets
    // them. A series of another source than a harness or a sample, a series outside the run and
    // a series with no byte column to total get none and nothing else changes.
    let residual = if main.rel.is_some() && main.series.source.kind != SeriesSourceKind::Gap {
        crate::gap_cmd::write_residual_rows(&tc, &main.series)?
    } else {
        None
    };
    if residual.is_some() {
        ledger = tc.ledger()?;
    }

    let mut out = Map::new();
    out.insert("ok".into(), json!(true));
    out.insert("command".into(), json!("trend"));
    out.insert("trend".into(), json!(trend_id));
    out.insert("series".into(), json!(main.series.id));
    out.insert("columns".into(), json!(cols.len()));
    let mut ev: Vec<String> = evidence.iter().map(|(_, e)| e.to_string()).collect();
    if let Some(k) = &keys {
        ev.push(k.evidence.to_string());
    }
    out.insert("evidence".into(), json!(ev));
    let all: Vec<&ColumnTrend> = cols.iter().collect();
    let mut passed = summary::passing(&all);
    // The columns of the findings the harness was made for come first (stable): a series can
    // hold other growing columns (another cache the same tests touch), and the steps below name
    // the first column's finding.
    let declared: Vec<FindingId> = target_verdicts
        .iter()
        .filter(|v| v.declared)
        .map(|v| v.finding.clone())
        .collect();
    summary::declared_first(&mut passed, &declared);
    // The column of a detector hit's registration site leads: its finding is the one the
    // ledger lines below should name.
    if let Some(site) = detector_site(ctx, &main.series) {
        passed.sort_by_key(|c| c.site.as_deref() != Some(site.as_str()));
    }
    summary::live_heap_first(&mut passed);
    out.insert(
        "by_region".into(),
        Value::Object(summary::by_region(&passed)),
    );
    out.insert(
        "passed".into(),
        Value::Array(
            passed
                .iter()
                .take(8)
                .map(|c| {
                    let mut e = json!({
                        "column": c.name,
                        "shape": c.shape,
                        // One decimal: the full figure is in the stored trend.
                        "slope": c.sen.map(|s| (s.slope * 10.0).round() / 10.0),
                    });
                    // Only a column that points at a finding says so: the bound of the output
                    // is tight, and an empty list says nothing.
                    if !c.candidates.is_empty() {
                        e["candidates"] = json!(
                            c.candidates
                                .iter()
                                .map(ToString::to_string)
                                .collect::<Vec<_>>()
                        );
                    }
                    e
                })
                .collect(),
        ),
    );
    out.insert("failed".into(), json!(cols.len() - passed.len()));
    let short_cols = short::columns(&cols, &th);
    if !short_cols.is_empty() {
        out.insert("short".into(), short::json_list(&short_cols));
    }
    if !target_verdicts.is_empty() {
        let (declared, rest): (Vec<_>, Vec<_>) = target_verdicts.iter().partition(|v| v.declared);
        // A test-loop harness declares up to 16 targets and the output is bounded: one short
        // entry each (`F21 executed`), the reasons are in the stored report.
        let many = declared.len() > 8;
        if many {
            out.insert(
                "targets".into(),
                Value::Array(
                    declared
                        .iter()
                        .map(|v| json!(format!("{} {}", v.finding, v.verdict.as_str())))
                        .collect(),
                ),
            );
            out.insert(
                "targets_full".into(),
                json!(ctx.pointer(&format!("trend/{trend_id}.json"))),
            );
        }
        if !many {
            out.insert(
                "targets".into(),
                Value::Array(
                    declared
                        .iter()
                        .take(8)
                        .map(|v| {
                            let mut e = json!({
                                "finding": v.finding,
                                "verdict": v.verdict.as_str(),
                                "column": v.column,
                                "detail": v.detail,
                            });
                            // The lines that add to the holder did not run: what to change.
                            if let Some(r) = verdicts::writer_remedy(project, v) {
                                e["remedy"] = json!(r);
                            }
                            e
                        })
                        .collect(),
                ),
            );
        }
        if !rest.is_empty() {
            let rest: Vec<_> = rest.into_iter().cloned().collect();
            out.insert(
                "other_targets".into(),
                Value::Object(verdicts::counts(&rest)),
            );
        }
    }
    entry_path_triggers(ctx, &main.series, &mut out);
    if let Some(k) = &keys {
        out.insert("keys".into(), k.summary.clone());
    }
    // Close to the rule of `dla gate check --final`, but over all of the series' rows (the
    // gate looks only at the rows of the column's own region): `dla gap` is named only while
    // the series has no row, or a row over its threshold has no open item and no other row
    // has one to resolve; otherwise the final gate lists what is left.
    let has_gap_row = CoverageManifest::load(&ctx.run_dir)
        .ok()
        .flatten()
        .is_some_and(|m| {
            let rows: Vec<_> = m
                .residual
                .iter()
                .filter(|r| r.series.as_deref() == Some(main.series.id.as_str()))
                .collect();
            let open_item = rows.iter().any(|r| {
                r.residual > r.threshold
                    && r.open_item.as_ref().is_some_and(|id| {
                        !ledger.open_item(id).is_some_and(|o| o.resolution.is_some())
                    })
            });
            let orphan = rows
                .iter()
                .any(|r| r.residual > r.threshold && r.open_item.is_none());
            !rows.is_empty() && (open_item || !orphan)
        });
    // The language of a test loop that measured this series (a loop re-runs every test per
    // alloc-test run, so a driver of its own for the line comes first).
    let loop_lang = main
        .series
        .source
        .harness
        .as_deref()
        .and_then(|h| dla_core::HarnessManifest::load(&ctx.run_dir, h).ok())
        .and_then(|m| {
            if m.is_pytest_loop() {
                Some("python")
            } else if m.is_dotnet_loop() {
                Some("dotnet")
            } else {
                None
            }
        });
    let next = suggestions(
        &ledger,
        has_gap_row,
        &main.series,
        &passed,
        &evidence,
        keys.as_ref(),
        a.finding.as_ref(),
        &declared,
        loop_lang,
    );
    let mut next = next;
    if let Some(entry) = missed_targets_entry(ctx, &main.series, &target_verdicts) {
        next.insert(0, entry);
    }
    // While test-loop batches are left, the queue's next step is the test loop, with the count.
    if let Some(entry) = test_loop_entry(ctx, &main.series) {
        out.insert("queue_next".into(), json!(entry));
    }
    let counter_evidence = evidence
        .iter()
        .find(|(k, _)| *k == EvidenceKind::UnitCountSeries)
        .or_else(|| evidence.first())
        .map(|(_, e)| e.to_string());
    if let Some(entry) = detector_entry(
        ctx,
        &ledger,
        &main.series,
        counter_evidence.as_deref(),
        &passed,
        &evidence,
    ) {
        next.insert(0, entry);
    }
    if !capture && (!short_cols.is_empty() || short::is_short(&main.series, &th)) {
        let rerun = main
            .series
            .source
            .harness
            .as_deref()
            .map(|h| format!("dla harness run {h} --mode {}", mode_name(&main.series)));
        next.insert(
            0,
            short::next_line(
                &ledger,
                &short_cols,
                short::points(&main.series, &th),
                short::is_short(&main.series, &th),
                rerun.as_deref(),
            ),
        );
    }
    // An unexplained heap growth over its threshold whose harness has no summarized capture
    // leads: the capture says who keeps the objects, and the gate lists it before everything else.
    if residual.is_some()
        && let Some((entry, attention)) = capture_entry(ctx, &main.series.id)
    {
        // A Rust harness's whole-process column proposes the same capture further down.
        next.retain(|n| !n.starts_with("dla harness run ") || !n.contains("--capture alloc"));
        next.insert(0, entry);
        next.truncate(MAX_NEXT);
        out.insert("_attention".into(), json!([attention]));
    }
    // The heap of a harness made for findings grew and nothing measured their holder: the
    // alloc-test on that harness decides each, and comes before everything else.
    if let Some(h) = main.series.source.run_harness() {
        let leads: Vec<String> = target_verdicts
            .iter()
            .filter(|v| v.declared && v.verdict == dla_core::trend::Verdict::GrewUntied)
            .map(|v| format!("dla alloc-test {h} --finding {}", v.finding))
            .collect();
        for cmd in leads.into_iter().rev() {
            next.retain(|n| *n != cmd);
            next.insert(0, cmd);
        }
        next.truncate(MAX_NEXT);
    }
    if let Some(hint) = holders_hint(ctx, &main.series, &next) {
        out.insert("holders_hint".into(), json!(hint));
    }
    // Growing lines that only the test code holds are no finding: said once, in one line.
    {
        let held = dla_core::measured_holders::scan_in(&ledger, Some(&ctx.run_dir)).tests_only;
        let n = cols
            .iter()
            .filter(|c| {
                dla_core::grown::is_alloc_site_column(&c.name) && dla_core::gate::non_flat(c)
            })
            .filter(|c| dla_core::grown::column_site(c).is_some_and(|s| held.contains(s)))
            .count();
        if let Some(note) = dla_core::measured_holders::Scan::note_for(n) {
            out.insert("test_code".into(), json!(note));
        }
    }
    out.insert("next".into(), json!(next));
    if let Some(line) = dla_core::series::choices_line(&main.series) {
        out.insert("choices".into(), json!(line));
    }
    if let Some(t) = dla_core::series::unit_threads(&main.series) {
        out.insert("unit_threads".into(), json!(t));
    }
    if let Some(h) = main.series.source.run_harness()
        && let Ok(m) = dla_core::HarnessManifest::load(&ctx.run_dir, h)
        && m.is_second_look()
    {
        let given = dla_core::harness::slots_given_up_lines(&dla_core::harness::slot_report(
            &ctx.run_dir,
            h,
            m.runtime,
        ));
        if !given.is_empty() {
            out.insert("slots_given_up".into(), json!(given));
        }
    }
    Ok(Value::Object(out))
}

/// The `next` entry and the `_attention` line for a heap row of series `id` over its threshold
/// whose harness has no summarized capture (the open `residual_capture` item of the gate): the
/// capture command, and one short line for `_attention`. `None` when there is no such item.
fn capture_entry(ctx: &Ctx, id: &str) -> Option<(String, String)> {
    let view = dla_core::RunView::load_for(&ctx.run_dir, ctx.worker.as_deref()).ok()?;
    let u = dla_core::gate::uncaptured_residuals(&view)
        .into_iter()
        .find(|u| u.series.iter().any(|s| s == id))
        .filter(|u| u.parked.is_none())?;
    // The capture was taken and not summarized: the `dla summarize` command whose records clear
    // the item (allocation stacks, or the heap summary: `measured_holders` counts retention paths
    // and allocation stacks only), not the capture again and not a histogram or non-heap command
    // that would leave the item open (the run printed them and `captures.json` keeps them).
    let taken = std::fs::read_to_string(
        dla_core::HarnessManifest::dir_in(&ctx.run_dir, &u.harness).join("captures.json"),
    )
    .ok()
    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    .and_then(|v| {
        let cmds: Vec<String> = v
            .get("summarize")?
            .as_array()?
            .iter()
            .filter_map(|c| c.as_str().map(str::to_owned))
            .collect();
        ["dla summarize alloc-stack-diff", "dla summarize heap-graph"]
            .iter()
            .find_map(|lead| cmds.iter().find(|c| c.starts_with(lead)))
            .cloned()
    });
    if let Some(cmd) = taken {
        let attention = format!(
            "{id} heap grows unexplained: summarize the capture of {} first",
            u.harness
        );
        return Some((cmd, attention));
    }
    let entry = u.fix();
    let attention = format!("{id} heap grows unexplained: capture {} first", u.harness);
    Some((entry, attention))
}

/// The sentence that rides with the add command of a growing `py.blocks@<file:line>` line that no
/// finding is at, while the harness has no holder-chains capture: the line says where the objects
/// were made, a `--capture heap` run says who keeps them. Once per trend, in a key the output
/// bound never cuts.
fn holders_hint(ctx: &Ctx, series: &dla_core::SeriesFile, next: &[String]) -> Option<String> {
    next.iter().find(|n| {
        n.starts_with("dla ledger add --origin growth-series ")
            && n.contains("# no finding there; py.blocks@")
    })?;
    let h = series.source.run_harness()?;
    let m = dla_core::HarnessManifest::load(&ctx.run_dir, h).ok()?;
    if !dla_workload::harness::capture::heap_is_holder_chains(m.runtime)
        || m.captures.iter().any(|f| f.path.ends_with(".retain.json"))
    {
        return None;
    }
    Some(format!(
        "a py.blocks@ line says where the objects were made, not who keeps them: run `dla harness run {h} --mode {} --capture alloc,heap` and the two `dla summarize` commands it prints (stacks and holders); add the finding at the holder, not one per line",
        mode_name(series)
    ))
}

/// A Python `ResourceWarning` hit of an object the collector freed before exit: a missing
/// close, not retained memory.
fn is_collected_python_hit(d: &serde_json::Value) -> bool {
    d["lib"] == "python" && d["kind"] == "resource-warning"
}

/// The one `next` line of a Python hit alive at exit: something held the object until
/// shutdown. There are no listeners and no column to follow. `None` for any other hit.
fn python_exit_entry(hit: &serde_json::Value) -> Option<String> {
    if hit["lib"] != "python" {
        return None;
    }
    let site = hit["site"].as_str().filter(|s| !s.is_empty())?;
    Some(format!(
        "DETECTOR HIT (unclosed object alive at exit, made at {site}): check what holds it"
    ))
}

/// The registration site of the first detector hit with one, in the run that wrote `series`.
fn detector_site(ctx: &Ctx, series: &dla_core::SeriesFile) -> Option<String> {
    let h = series.source.run_harness()?;
    let rec = dla_core::harness::run_record_of(&ctx.run_dir, h, &series.id)?;
    first_hit_site(&rec.detectors)
}

/// The site of the first detector hit that has one and is not a collected unclosed object.
fn first_hit_site(detectors: &[serde_json::Value]) -> Option<String> {
    detectors.iter().find_map(|d| {
        if is_collected_python_hit(d) {
            return None;
        }
        d["site"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

/// The `next` entry for a runtime detector hit of the run that wrote `series` whose registration
/// site is known: the hit, the site, the finding at the site, and what to do with it. `None`
/// when the run had no such hit.
fn detector_entry(
    ctx: &Ctx,
    ledger: &Ledger,
    series: &dla_core::SeriesFile,
    evidence: Option<&str>,
    passed: &[&ColumnTrend],
    growth_evidence: &[(EvidenceKind, EvidenceId)],
) -> Option<String> {
    let h = series.source.run_harness()?;
    let rec = dla_core::harness::run_record_of(&ctx.run_dir, h, &series.id)?;
    let hit = rec.detectors.iter().find(|d| {
        !is_collected_python_hit(d) && d["site"].as_str().is_some_and(|s| !s.is_empty())
    })?;
    let site = hit["site"].as_str()?;
    if let Some(line) = python_exit_entry(hit) {
        return Some(line);
    }
    let held = hit["sites"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|s| s["count"].as_u64())
        .map_or(String::new(), |c| format!(" ({c} registered there)"));
    let at: Vec<FindingId> = ledger
        .findings()
        .filter(|f| f.site.as_deref() == Some(site))
        .map(|f| f.id.clone())
        .collect();
    let m = dla_core::HarnessManifest::load(&ctx.run_dir, h).ok()?;
    let head = format!("DETECTOR HIT (listeners added at {site}{held})");
    Some(match at.first() {
        Some(f)
            if m.targets.contains(f) || m.probes.iter().any(|p| p.finding.as_ref() == Some(f)) =>
        {
            format!(
                "{head}: finding {f} is a target of {h}; follow the ledger lines for node.listeners@{site}, at full length"
            )
        }
        // Decided already: nothing to measure there.
        Some(f)
            if ledger.finding(f).is_some_and(|x| {
                matches!(
                    x.state,
                    FindingState::Confirmed | FindingState::Strong | FindingState::Refuted
                )
            }) =>
        {
            let state = ledger
                .finding(f)
                .map_or(String::new(), |x| x.state.to_string());
            format!("{head}: finding {f} is already {state}")
        }
        // The column at the site passed in this series: the finding is measured, and what is
        // left is to decide it, not to build another harness.
        Some(f)
            if passed.iter().any(|c| {
                c.site.as_deref() == Some(site) && evidence_of(growth_evidence, c).is_some()
            }) =>
        {
            let col = passed.iter().find(|c| {
                c.site.as_deref() == Some(site) && evidence_of(growth_evidence, c).is_some()
            })?;
            let e = evidence_of(growth_evidence, col);
            let root = ledger.finding(f).map_or_else(|| f.clone(), |x| x.root_id());
            let has_sibling = ledger
                .findings()
                .any(|s| s.parent.as_ref() == Some(&root) && s.polarity() == Polarity::NonLeak);
            let can_test = ledger.finding(&root).is_some_and(|r| {
                matches!(
                    r.state,
                    FindingState::Candidate
                        | FindingState::Unresolved
                        | FindingState::SuspectedStaticOnly
                )
            });
            let cmds = dla_core::grown::commands(
                &root,
                h,
                e.as_deref(),
                harness_evidence(ledger, series).as_deref(),
                has_sibling,
                can_test,
                if m.is_pytest_loop() {
                    dla_core::grown::DriverRoute::PytestLoop
                } else {
                    dla_core::grown::DriverRoute::Own
                },
            );
            format!(
                "{head}: {f} holds it and its column {} passed in this series: {}",
                col.name,
                cmds.join("   then   ")
            )
        }
        Some(f) => format!(
            "{head}: dla harness gen --lang {} --driver --probe {f}   # {f} holds it, {h} did not target it; copy the hooks of {h}",
            m.runtime.as_str()
        ),
        None => {
            let e = evidence.unwrap_or("<evidence>");
            format!(
                "{head}: dla ledger add --origin growth-series --evidence {e} --site {site} --holder registration-table   # no finding there; node.listeners@{site} then ties to it"
            )
        }
    })
}

/// The `next` entry of a JVM series while the measurement queue has test-loop batches left: the
/// count, and the command that makes the next one. `None` otherwise.
fn test_loop_entry(ctx: &Ctx, series: &dla_core::SeriesFile) -> Option<String> {
    let h = series.source.run_harness()?;
    let m = dla_core::HarnessManifest::load(&ctx.run_dir, h).ok()?;
    if m.runtime == dla_core::runtime::Runtime::Dotnet {
        // The C# test loop is one step, not batches: named while it has not run.
        let view = dla_core::RunView::load_for(&ctx.run_dir, ctx.worker.as_deref()).ok()?;
        let step = dla_core::queue::queues(&view, ctx.worker.as_deref())
            .into_iter()
            .find(|q| q.runtime == "dotnet" && q.open())?
            .dotnet_loop?;
        return Some(format!(
            "the project's own xUnit tests have not run in a loop: {step} (nothing to write)"
        ));
    }
    if m.runtime != dla_core::runtime::Runtime::Jvm {
        return None;
    }
    let view = dla_core::RunView::load_for(&ctx.run_dir, ctx.worker.as_deref()).ok()?;
    let q = dla_core::queue::queues(&view, ctx.worker.as_deref())
        .into_iter()
        .find(|q| q.runtime == "jvm" && q.open())?;
    q.test_loop_line()
}

/// The note for targets whose probe read nothing in `harness`: one part per cause, with the fix of
/// that cause (only the untracked and no-instance causes are driver fixes, and say "run again").
fn unwired_note(verdicts: &[dla_core::trend::TargetVerdict], h: &str) -> String {
    let mut unwired_note = String::new();
    for cause in [
        dla_core::harness::WiringCause::Untracked,
        dla_core::harness::WiringCause::NoSize,
        dla_core::harness::WiringCause::Unrecorded,
        dla_core::harness::WiringCause::PathFailed,
        dla_core::harness::WiringCause::NoInstance,
        dla_core::harness::WiringCause::Partial,
    ] {
        let unwired: Vec<String> = verdicts
            .iter()
            .filter(|v| {
                v.declared
                    && v.verdict == dla_core::trend::Verdict::NotWired
                    && dla_core::harness::WiringCause::of_detail(&v.detail) == cause
            })
            .map(|v| v.finding.to_string())
            .collect();
        if unwired.is_empty() {
            continue;
        }
        unwired_note.push_str(&format!(
            "{} for {}{}: {}{}. ",
            cause.not_measured(),
            unwired
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            if unwired.len() > 8 {
                format!(" and {} more", unwired.len() - 8)
            } else {
                String::new()
            },
            cause.advice(),
            if cause.is_driver_fix() {
                format!(", run {h} again")
            } else {
                String::new()
            }
        ));
    }
    unwired_note
}

/// The first `next` entry of a hook-driver series of the measurement queue that missed some
/// of its declared targets: their ids (at most 8, then a count) and the batch command that
/// gives them a harness of their own. `None` for other series, or when the queue is off.
fn missed_targets_entry(
    ctx: &Ctx,
    series: &dla_core::SeriesFile,
    verdicts: &[dla_core::trend::TargetVerdict],
) -> Option<String> {
    let h = series.source.run_harness()?;
    let m = dla_core::HarnessManifest::load(&ctx.run_dir, h).ok()?;
    if !m.is_hook_driver() || m.is_entry_path() {
        return None;
    }
    let missed: Vec<String> = verdicts
        .iter()
        .filter(|v| v.declared && dla_core::queue::is_miss(v.verdict))
        .map(|v| v.finding.to_string())
        .collect();
    let unwired_note = unwired_note(verdicts, h);
    if missed.is_empty() {
        return (!unwired_note.is_empty()).then(|| unwired_note.trim_end().to_owned());
    }
    let shown: Vec<&str> = missed.iter().take(8).map(String::as_str).collect();
    let more = if missed.len() > 8 {
        format!(" and {} more", missed.len() - 8)
    } else {
        String::new()
    };
    // A guarded writer that drivers with one set-up have missed stays pending: say so.
    let held: Vec<String> = dla_core::RunView::load(&ctx.run_dir)
        .map(|view| {
            let ix = dla_core::queue::Index::of(&view);
            missed
                .iter()
                .filter_map(|id| {
                    let id = id.parse::<dla_core::FindingId>().ok()?;
                    let h = ix.setup_hold(&id)?;
                    Some(dla_core::queue::setup_hold_sentence(&id, &h, None))
                })
                .collect()
        })
        .unwrap_or_default();
    // A set-up hold comes first: it holds the action ("change `setup()`"), and the output bound
    // cuts an entry after its first 160 characters.
    let held = if held.is_empty() {
        String::new()
    } else {
        format!("{}. ", held.join(". "))
    };
    Some(format!(
        "{unwired_note}{held}{h} missed {} target(s): {}{more}; give them a harness of their own (3 at most): dla harness gen --lang {} --driver --next",
        missed.len(),
        shown.join(", "),
        m.runtime.as_str()
    ))
}

/// For the series of an entry-path harness: the trigger of each declared target now (the
/// report just stored counts), `trigger: reproduced` and the command that comes next.
fn entry_path_triggers(ctx: &Ctx, series: &dla_core::SeriesFile, out: &mut Map<String, Value>) {
    use dla_core::trigger::{Trigger, Triggers};
    let Some(h) = series.source.run_harness() else {
        return;
    };
    let Ok(m) = dla_core::HarnessManifest::load(&ctx.run_dir, h) else {
        return;
    };
    if !m.is_entry_path() {
        return;
    }
    let Ok(view) = dla_core::RunView::load(&ctx.run_dir) else {
        return;
    };
    let t = Triggers::of(&view);
    let (mut reproduced, mut unchecked, mut not_found, mut unmeasured) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut unread = Vec::new();
    let mut direct: Vec<String> = Vec::new();
    if let Some(Value::Array(list)) = out.get_mut("targets") {
        for e in list {
            let Some(id) = e["finding"].as_str().map(str::to_owned) else {
                continue;
            };
            let Ok(fid) = id.parse::<dla_core::FindingId>() else {
                continue;
            };
            let trig = t.trigger(&fid);
            e["trigger"] = json!(trig.name());
            match trig {
                Trigger::Reproduced { .. } => reproduced.push(id),
                Trigger::Direct { .. } => direct.push(id),
                Trigger::NotFound { .. } => not_found.push(id),
                Trigger::Unmeasured { .. } => unmeasured.push(id),
                // One run that did not grow it: flat when measured, else not measured at all.
                Trigger::Unchecked if e["verdict"] == "constant" => unchecked.push(id),
                Trigger::Unchecked => unread.push(id),
            }
        }
    }
    let next = if !unmeasured.is_empty() {
        format!(
            "{} ran in two entry-path harnesses but nothing measured the holder there: give the harness a size reading (a probe of the holder), run it again, dla trend; the report says \"not checked\"",
            unmeasured.join(", ")
        )
    } else if !unread.is_empty() {
        format!(
            "{} was not measured here (its verdict is not constant): give the harness a size reading (a probe of the holder; a Python instance attribute is read by itself while an instance is alive at the checkpoints; for Go track the object, see the driver's hook comment), run it again, dla trend; a flat holder is shown only by a size reading",
            unread.join(", ")
        )
    } else if !unchecked.is_empty() {
        format!(
            "{} did not grow here: dla harness gen --lang {} --driver --entry {} for a second, different driver (other entry points, inputs, rejected-input paths), fill, VARIES.txt, run, trend",
            unchecked.join(", "),
            m.runtime.as_str(),
            unchecked.join(",")
        )
    } else if !direct.is_empty() {
        format!(
            "{} grew only because the unit calls the registration function itself: reach the holder through a run-time entry (a request, a message, a connection), not by calling the writer with new names",
            direct.join(", ")
        )
    } else if !reproduced.is_empty() {
        format!(
            "the trigger of {} is reproduced through the public API; dla run status shows what else is open",
            reproduced.join(", ")
        )
    } else {
        format!(
            "no trigger was found for {}: the report says so; dla run status shows what else is open",
            not_found.join(", ")
        )
    };
    out.insert("trigger_next".into(), json!(next));
}

/// What the key-mode comparison produced.
struct Keys {
    evidence: EvidenceId,
    favors: Favors,
    summary: Value,
}

#[allow(clippy::too_many_arguments)]
fn keys_test(
    tc: &ToolCtx,
    ledger: &mut Ledger,
    main: &Loaded,
    other: &Loaded,
    fresh: &[ColumnTrend],
    idx: &[usize],
    a: &TrendArgs,
    trend_id: &str,
    source: &Source,
) -> Res<Keys> {
    let th = GateThresholds::default();
    let names: Vec<&str> = idx
        .iter()
        .map(|&i| main.series.columns[i].name.as_str())
        .collect();
    let oidx: Vec<usize> = (0..other.series.columns.len())
        .filter(|&i| names.contains(&other.series.columns[i].name.as_str()))
        .collect();
    let repeated = analysis::analyze_series(&other.series, &oidx, &th);
    let tie = a
        .finding
        .as_ref()
        .and_then(|f| ledger.finding(f).map(|fi| (f.clone(), fi.site.clone())));
    let decision = against::compare(
        fresh,
        &repeated,
        tie.as_ref().map(|(f, s)| (f, s.as_deref())),
    );

    // Full comparison file next to the trend report.
    let keys_rel = format!("{TREND_DIR}/{trend_id}-keys.json");
    let (all_cols, _) = decision.columns_json(usize::MAX);
    let full = json!({
        "trend": trend_id, "series": main.series.id, "against": other.series.id,
        "finding": a.finding, "favors": decision.favors, "supports": decision.supports,
        "columns": all_cols,
    });
    write_atomic(
        &tc.run_dir.join(&keys_rel),
        to_pretty_json(&full).as_bytes(),
    )?;

    let mut result = DiscriminatorResult::new("keys", decision.favors);
    result.supports.clone_from(&decision.supports);
    if !decision.untied {
        result.finding.clone_from(&a.finding);
    }
    result.extra.insert("series".into(), json!(main.series.id));
    result
        .extra
        .insert("against".into(), json!(other.series.id));
    result.extra.insert("trend".into(), json!(trend_id));
    result
        .extra
        .insert("compared".into(), json!(decision.columns.len()));
    // The most telling column: the first by verdict rank.
    if let Some(t) = decision.columns_json(1).0.first() {
        result.extra.insert("column".into(), t["column"].clone());
    }
    let mut max = 8;
    let value = loop {
        let (cols, cut) = decision.columns_json(max);
        result.extra.insert("columns".into(), Value::Array(cols));
        if cut > 0 {
            result.extra.insert("truncated".into(), json!(cut));
        }
        let v = result.to_value();
        if serde_json::to_string(&v).map_or(usize::MAX, |s| s.len()) <= MAX_RESULT_BYTES || max == 0
        {
            break v;
        }
        max /= 2;
    };
    let mut spec = EvidenceSpec::new(
        EvidenceKind::Discriminator,
        "dla",
        env!("CARGO_PKG_VERSION"),
        value,
    );
    spec.authority = Authority::Test;
    spec.raw = Some(keys_rel);
    spec.source = Some(source.clone());
    spec.limitations = vec![
        "gate thresholds are provisional (not calibrated)".to_owned(),
        format!(
            "fresh keys {} against repeated keys {}",
            main.series.id, other.series.id
        ),
    ];
    if decision.untied {
        spec.limitations.push(
            "no column of the series is tied to the finding, so the comparison is not bound to it"
                .to_owned(),
        );
    }
    let evidence = tc.add_evidence(ledger, spec)?;
    let (cols, cut) = decision.columns_json(6);
    Ok(Keys {
        evidence,
        favors: decision.favors,
        summary: json!({
            "favors": decision.favors,
            "supports": decision.supports,
            "finding": if decision.untied { None } else { a.finding.clone() },
            "against": other.series.id,
            "compared": decision.columns.len(),
            "columns": cols,
            "columns_more": cut,
        }),
    })
}

/// The evidence recorded for the kind of `c`.
fn evidence_of(evidence: &[(EvidenceKind, EvidenceId)], c: &ColumnTrend) -> Option<String> {
    let want = match c.kind {
        ColumnKind::Gauge => EvidenceKind::GrowthSeries,
        ColumnKind::Counter => EvidenceKind::UnitCountSeries,
    };
    evidence
        .iter()
        .find(|(k, _)| *k == want)
        .map(|(_, e)| e.to_string())
}

/// The latest `workload` evidence of the series' harness.
fn harness_evidence(ledger: &Ledger, series: &SeriesFile) -> Option<String> {
    let h = series.source.run_harness()?;
    ledger
        .evidence_in_order()
        .filter(|e| e.kind == EvidenceKind::Workload)
        .filter(|e| e.result.get("harness").and_then(Value::as_str) == Some(h))
        .last()
        .map(|e| e.evidence_id.to_string())
}

const REFUTE_IF: &str = "growth continues over the extra cycles";
const MAX_NEXT: usize = 8;

/// The hint for a whole-process or type-count column of a series that has a gap row.
fn gap_row_hint(series: &str) -> String {
    format!(
        "dla gate check --final   # {series} has a gap row: the final gate lists what is left (an open item is resolved with dla ledger resolve O<n> ...); do not run dla gap again"
    )
}

#[allow(clippy::too_many_arguments)]
fn suggestions(
    ledger: &Ledger,
    has_gap_row: bool,
    series: &SeriesFile,
    passed: &[&ColumnTrend],
    evidence: &[(EvidenceKind, EvidenceId)],
    keys: Option<&Keys>,
    bound: Option<&FindingId>,
    declared: &[FindingId],
    loop_lang: Option<&str>,
) -> Vec<String> {
    let mut next: Vec<String> = Vec::new();
    let mut seen_roots: Vec<FindingId> = Vec::new();
    let mut unbound = 0;
    let harness = harness_evidence(ledger, series).unwrap_or_else(|| "<harness evidence>".into());
    for c in passed {
        let Some(e) = evidence_of(evidence, c) else {
            continue;
        };
        // The finding the harness declared that this column is tied to, else the first one.
        let cand = c
            .candidates
            .iter()
            .filter(|f| declared.contains(f))
            .chain(c.candidates.iter())
            .find_map(|f| ledger.finding(f));
        let site_add = c
            .site
            .as_deref()
            .and_then(|site| dla_core::grown::site_column_add(&c.name, site, &e));
        match cand {
            Some(f) => {
                let root = f.root_id();
                if seen_roots.contains(&root) {
                    continue;
                }
                seen_roots.push(root.clone());
                let has_nonleak = ledger
                    .findings()
                    .any(|s| s.parent.as_ref() == Some(&root) && s.polarity() == Polarity::NonLeak);
                if !has_nonleak {
                    next.push(format!(
                        "dla ledger add --sibling-of {root} --origin hypothesis --hypothesis N-WARM --refute-if \"{REFUTE_IF}\" --evidence {e}"
                    ));
                }
                if ledger
                    .finding(&root)
                    .is_some_and(|r| r.state == FindingState::Candidate)
                {
                    next.push(format!("dla ledger test {root} --evidence {harness}"));
                }
                if let Some(h) = series.source.run_harness() {
                    if let Some(lang) = loop_lang {
                        // An alloc-test on the loop re-runs the whole test suite per run.
                        next.push(format!(
                            "dla harness gen --lang {lang} --driver --probe {root}   # a small driver of its own for the line: a unit that calls the function of that line; a run takes seconds, where an alloc-test on {h} re-runs the whole test suite per run (minutes)"
                        ));
                        next.push(format!(
                            "dla harness run <H>, dla trend <S>, then dla alloc-test <H> --finding {root}   # on the harness just made"
                        ));
                    } else {
                        next.push(format!("dla alloc-test {h} --finding {root}"));
                    }
                }
            }
            // The total of a summarize-made series is the sum of its group columns: the
            // ledger lines for the groups account for it, and the residual cannot (it
            // needs a byte column).
            None if dla_core::gate::is_group_total(&c.name) => {}
            None if dla_core::gate::is_whole_process(&c.name) => {
                // The gate never ties a whole-process column to a finding: the residual
                // accounting covers it, so a `ledger add` would open a finding that can
                // never be tied.
                // A Rust harness has no size probe: the allocation stacks of
                // `--capture alloc` are what name the site of the growth.
                if series.source.runtime == Some(dla_core::runtime::Runtime::Rust)
                    && let Some(h) = series.source.run_harness()
                    // Not again once this harness has allocation stacks of this run.
                    && !ledger
                        .path()
                        .and_then(std::path::Path::parent)
                        .map(|d| d.join("harness").join(h).join("out"))
                        .and_then(|d| std::fs::read_dir(d).ok())
                        .into_iter()
                        .flatten()
                        .flatten()
                        .any(|e| {
                            e.file_name().to_string_lossy().ends_with("-alloc")
                                && e.path().join("shim-dump.jsonl").is_file()
                        })
                {
                    let cmd = format!(
                        "dla harness run {h} --mode fresh --capture alloc   # allocation stacks name the site of the growth of {}",
                        c.name
                    );
                    if !next.iter().any(|n| n.contains("--capture alloc")) {
                        next.push(cmd);
                    }
                }
                let hint = if has_gap_row {
                    gap_row_hint(&series.id)
                } else {
                    format!(
                        "dla gap {} --residual   # column {} measures the whole process: account for it with the residual rows",
                        series.id, c.name
                    )
                };
                if !next.contains(&hint)
                    && next.iter().filter(|n| n.starts_with("dla gap ")).count() < 1
                {
                    next.push(hint);
                }
            }
            None if dla_core::gate::is_type_count(&c.name) => {
                // The gate accounts for a type count that ties to no finding through the
                // residual rows of its series; a `ledger add` would open a finding that
                // can never be tied (generic types never tie).
                let hint = if has_gap_row {
                    gap_row_hint(&series.id)
                } else {
                    format!(
                        "dla gap {} --residual   # column {} counts the instances of one type and ties to no finding: account for it with the residual rows",
                        series.id, c.name
                    )
                };
                if !next.contains(&hint)
                    && next.iter().filter(|n| n.starts_with("dla gap ")).count() < 1
                {
                    next.push(hint);
                }
            }
            // An allocation-site count of a Python driver run that no finding is at: the add
            // command names the site and what to read to choose the holder.
            None if unbound < 3 && site_add.is_some() => {
                unbound += 1;
                next.extend(site_add);
            }
            None if unbound < 3 => {
                unbound += 1;
                let mut cmd = format!("dla ledger add --origin growth-series --evidence {e}");
                // The finding is at the column's own site, not at the largest passing column's
                // (the default), so that every later trend of the harness ties the column to it.
                if c.name.contains('@')
                    && let Some(site) = dla_core::grown::column_site(c)
                {
                    cmd.push_str(&format!(" --site {site}"));
                }
                if let Some(r) = finding_region(c.region) {
                    cmd.push_str(&format!(" --region {r}"));
                }
                if let Some(s) = finding_shape(c.shape) {
                    cmd.push_str(&format!(" --shape {s}"));
                }
                cmd.push_str(&format!("   # column {}", c.name));
                next.push(cmd);
            }
            None => {}
        }
    }
    if let (Some(k), Some(f)) = (keys, bound) {
        let root = ledger.finding(f).map_or_else(|| f.clone(), |x| x.root_id());
        match k.favors {
            Favors::NonLeak => next.push(format!(
                "dla ledger refute {root} --evidence {}",
                k.evidence
            )),
            Favors::Leak => {
                for s in ledger.findings() {
                    if s.parent.as_ref() == Some(&root)
                        && s.polarity() == Polarity::NonLeak
                        && !s.state.is_dispositioned()
                    {
                        next.push(format!(
                            "dla ledger refute {} --evidence {}",
                            s.id, k.evidence
                        ));
                    }
                }
            }
            Favors::Inconclusive => {}
        }
    }
    next.truncate(MAX_NEXT);
    next
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_collected_python_hit_names_no_column_and_no_entry_but_node_and_exit_hits_do() {
        let collected =
            json!({"lib": "python", "kind": "resource-warning", "site": "app/io.py:12"});
        let exit =
            json!({"lib": "python", "kind": "resource-warning-exit", "site": "app/io.py:30"});
        let node = json!({"lib": "node", "site": "src/a.js:9"});
        assert_eq!(first_hit_site(std::slice::from_ref(&collected)), None);
        assert_eq!(
            first_hit_site(&[collected.clone(), node.clone()]).as_deref(),
            Some("src/a.js:9")
        );
        assert_eq!(
            first_hit_site(&[collected.clone(), exit.clone()]).as_deref(),
            Some("app/io.py:30")
        );
        assert_eq!(
            python_exit_entry(&exit).as_deref(),
            Some(
                "DETECTOR HIT (unclosed object alive at exit, made at app/io.py:30): check what holds it"
            )
        );
        // Node keeps its own text, which the exit line must not replace.
        assert_eq!(python_exit_entry(&node), None);
        assert!(is_collected_python_hit(&collected));
        assert!(!is_collected_python_hit(&exit) && !is_collected_python_hit(&node));
    }

    fn verdict(detail: &str) -> dla_core::trend::TargetVerdict {
        dla_core::trend::TargetVerdict {
            finding: "F1".parse().unwrap(),
            verdict: dla_core::trend::Verdict::NotWired,
            column: None,
            detail: detail.into(),
            declared: true,
            writers: Vec::new(),
            undone: false,
            threads_missed: false,
        }
    }

    #[test]
    fn a_partial_read_target_gets_its_own_note_and_no_run_again() {
        let v = [verdict(&format!(
            "probe P1 (a.Reg._items) {}: objects are frozen",
            dla_core::harness::WIRING_PARTIAL_MARK
        ))];
        let note = unwired_note(&v, "H1");
        assert!(
            note.contains(dla_core::harness::WiringCause::Partial.not_measured())
                && note.contains("for F1")
                && !note.contains(", run H1 again"),
            "{note}"
        );
        // A cause that is a driver fix says to run again.
        let v = [verdict(
            "probe P1 (a.Reg._items) found no live instance of a.Reg",
        )];
        assert!(unwired_note(&v, "H1").contains(", run H1 again"));
    }
}
