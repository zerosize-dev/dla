//! Turning dump records and OS samples into series files.
//!
//! [`build_series`] takes the measured points of one key mode (the chosen dump record, the
//! symbolized allocator sites and the OS figures of each) and produces the
//! [`SeriesFile`]: one column per reported figure, named by the catalog in
//! `dla_core::series::column_meta`, capped at [`MAX_COLUMNS`].

use std::collections::{BTreeMap, BTreeSet, HashMap};

use dla_core::{
    FindingId,
    harness::{DumpPhase, HarnessManifest, ProbeTarget},
    runtime::Runtime,
    series::{
        Axis, Column, KeyMode, MAX_COLUMNS, Point, SERIES_SCHEMA_VERSION, SeriesEvent, SeriesFile,
        SeriesRegion, SeriesSource, SeriesSourceKind, column_meta,
    },
    toolctx::ToolCtx,
};
use serde_json::json;

use std::path::{Path, PathBuf};

use super::{dumps::Rec, probes::resolve_site, symbolize::Sites};

/// Most types of one point a .NET type table contributes: the largest by bytes and the most
/// numerous by count (a leak grows in count, not always in bytes).
const DOTNET_TYPES_PER_KIND: usize = 60;

/// Finds `<run>/harness/<id>/out/<label>/capture/<pid>/<file>`: the capture directory of a
/// process is unique by pid, whatever the label of the point.
fn find_capture(run_dir: &Path, harness: &str, pid: u32, file: &str) -> Option<PathBuf> {
    let out = run_dir
        .join(dla_core::harness::HARNESS_DIR)
        .join(harness)
        .join(super::OUT);
    std::fs::read_dir(out)
        .ok()?
        .flatten()
        .map(|e| {
            e.path()
                .join(super::capture::DIR)
                .join(pid.to_string())
                .join(file)
        })
        .find(|p| p.is_file())
}

/// The type counts of a .NET point, read from the `dotnet-gcdump` type table the agent listed
/// in the record's captures (`dotnet-<n>.types.txt`). Empty when the record lists none, the
/// file is gone or it is not a report: the point then has no `dotnet.type:` column.
fn dotnet_type_counts(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    rec: &Rec,
    root_pid: Option<u32>,
) -> BTreeMap<String, f64> {
    let Some(pid) = rec.dump.pid.or(root_pid) else {
        return BTreeMap::new();
    };
    let file = rec
        .dump
        .captures
        .iter()
        .flatten()
        .filter(|c| c.error.is_none() && c.kind.as_deref() == Some("histogram"))
        .filter_map(|c| c.file.as_deref())
        .find(|f| f.starts_with("dotnet-") && f.ends_with(".types.txt"));
    let Some(file) = file else {
        return BTreeMap::new();
    };
    let Some(path) = find_capture(&ctx.run_dir, &manifest.id, pid, file) else {
        return BTreeMap::new();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let Some(h) = dla_parsers::dotnet::parse_gcdump_report(&text) else {
        return BTreeMap::new();
    };
    let mut by_bytes: Vec<_> = h.rows.iter().collect();
    by_bytes.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));
    let mut by_count: Vec<_> = h.rows.iter().collect();
    by_count.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
    by_bytes
        .into_iter()
        .take(DOTNET_TYPES_PER_KIND)
        .chain(by_count.into_iter().take(DOTNET_TYPES_PER_KIND))
        .map(|r| (r.name.clone(), r.count as f64))
        .collect()
}

/// OS columns in the order they lead a series.
const OS_ORDER: &[&str] = &[
    "os.rss",
    "os.rss_anon",
    "os.rss_file",
    "os.rss_shmem",
    "os.swap",
    "os.vm_data",
    "os.vm_hwm",
    "os.pss",
    "os.pss_anon",
    "os.private_dirty",
    "os.phys_footprint",
    "os.private",
    "os.pagefile",
    "os.fds",
    "os.handles",
    "os.threads",
    "cgroup.current",
    "cgroup.anon",
    "cgroup.file",
];

/// One measured point of a series.
#[derive(Debug, Clone, Default)]
pub struct PointInput {
    /// Axis value: iteration count `n`, or units completed.
    pub x: f64,
    /// Milliseconds since the measured process started.
    pub t_ms: u64,
    /// The chosen dump record; `None` when the agent wrote nothing for this point.
    pub rec: Option<Rec>,
    /// The record's allocator sites, symbolized.
    pub sites: Option<Sites>,
    /// The process the sampler followed (the root of the measured process tree).
    pub root_pid: Option<u32>,
    /// The OS sampler's last reading before the point ended.
    pub os_last: BTreeMap<String, f64>,
    /// The OS sampler's largest value per column up to the point.
    pub os_peak: BTreeMap<String, f64>,
}

/// What a series is about, apart from its points.
#[derive(Debug, Clone)]
pub struct SeriesParams {
    /// `S<n>`.
    pub id: String,
    /// Harness, alloc-test, ...
    pub kind: SeriesSourceKind,
    /// Key mode of the points.
    pub mode: KeyMode,
    /// What `x` means.
    pub axis: Axis,
    /// Leading warm-up points among the points given.
    pub warmup: u32,
    /// The measured command line.
    pub command: String,
    /// Notes the caller already has (selection fallbacks, missing points).
    pub limitations: Vec<String>,
    /// The purge asked for (`DLA_PURGE`), to attach the purge event of the last point.
    pub purge: Option<String>,
}

#[derive(Default)]
struct Acc {
    site: Option<String>,
    finding: Option<FindingId>,
    source: String,
    vals: Vec<Option<f64>>,
}

struct Table {
    cols: BTreeMap<String, Acc>,
    points: usize,
}

impl Table {
    fn set(&mut self, name: &str, i: usize, v: f64, source: &str) -> &mut Acc {
        let n = self.points;
        let acc = self.cols.entry(name.to_owned()).or_insert_with(|| Acc {
            source: source.to_owned(),
            vals: vec![None; n],
            ..Acc::default()
        });
        if v.is_finite() {
            acc.vals[i] = Some(v);
        }
        acc
    }
}

/// What the figures of a runtime's agent are called in `Column::source`.
fn source_tag(runtime: Runtime, phase: DumpPhase) -> &'static str {
    if phase == DumpPhase::Checkpoint {
        return "driver";
    }
    match runtime {
        Runtime::Jvm => "jvm-agent",
        Runtime::Python => "py-agent",
        Runtime::Node => "node-agent",
        Runtime::Go => "go-harness",
        Runtime::Rust | Runtime::Native => "shim",
        Runtime::Dotnet => "dotnet-agent",
    }
}

/// A `file:line` site the catalog may carry: ends in `:<digits>`.
fn looks_like_site(s: &str) -> bool {
    s.rsplit_once(':').is_some_and(|(f, l)| {
        !f.is_empty() && !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit())
    })
}

fn type_prefix(runtime: Runtime) -> Option<&'static str> {
    match runtime {
        Runtime::Jvm => Some("jvm.class:"),
        Runtime::Python => Some("py.type:"),
        Runtime::Dotnet => Some("dotnet.type:"),
        _ => None,
    }
}

/// Probe specs that name one value, so that their site and finding describe the result.
fn specific(t: &ProbeTarget) -> bool {
    !matches!(
        t,
        ProbeTarget::JvmClass { .. }
            | ProbeTarget::PyModule { .. }
            | ProbeTarget::NodeModule { .. }
    )
}

/// Class of a column for capping, lowest value dropped first when over the cap.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Class {
    Type,
    Group,
    Other,
    Probe,
    /// The allocation-site columns of a Python driver (`py.blocks@<site>`, at most 12: the
    /// agent kept only the sites that grew) and every other column of one `file:line` (the
    /// native allocation sites of the shim, the per-site counts of the agents): none of them is
    /// dropped for a probe column.
    Site,
    Baseline,
}

fn classify(name: &str) -> Class {
    let meta = column_meta(name);
    if name.starts_with("jvm.class:")
        || name.starts_with("py.type:")
        || name.starts_with("dotnet.type:")
    {
        Class::Type
    } else if name.starts_with("probe:") {
        Class::Probe
    } else if name.starts_with("py.blocks@") {
        Class::Site
    } else if name.contains('@') {
        Class::Group
    } else if meta.baseline {
        Class::Baseline
    } else {
        Class::Other
    }
}

/// Last minus first post-warm-up value; columns with fewer than two values grow by 0.
fn growth(vals: &[Option<f64>], warmup: usize) -> f64 {
    let v: Vec<f64> = vals.iter().skip(warmup).flatten().copied().collect();
    match (v.first(), v.last()) {
        (Some(a), Some(b)) if v.len() >= 2 => b - a,
        _ => 0.0,
    }
}

fn order_key(name: &str) -> (usize, String) {
    match OS_ORDER.iter().position(|n| *n == name) {
        Some(i) => (i, String::new()),
        None => (OS_ORDER.len(), name.to_owned()),
    }
}

/// Most sites of one grouped counter that get a column.
const MAX_SITE_COLUMNS: usize = 12;

/// Turns the `group_counts` of the records into columns `<base>@<site>`. A site is kept when its
/// count at the last point that has counts is above its count at the first such point after the
/// warm-up; at most [`MAX_SITE_COLUMNS`], the largest growth first. A kept site reads 0 at a
/// point whose record lists the base without it. A record the agent cut at its bound
/// (`group_capped`) may lack a site that exists: that point is left empty (not 0), and a site
/// with no reading at the first or the last of these points is not judged. A process cut
/// before its last checkpoint is judged on the records it wrote.
fn site_columns(
    t: &mut Table,
    points: &[PointInput],
    warmup: usize,
    runtime: Runtime,
    limitations: &mut Vec<String>,
) {
    let mut bases: BTreeSet<&str> = BTreeSet::new();
    for p in points {
        for b in p.rec.iter().filter_map(|r| r.dump.group_counts.as_ref()) {
            bases.extend(b.keys().map(String::as_str));
        }
    }
    for base in bases {
        // (point, counts, capped) of the records that have this base.
        let have: Vec<(usize, &BTreeMap<String, f64>, bool)> = points
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let d = &p.rec.as_ref()?.dump;
                let counts = d.group_counts.as_ref()?.get(base)?;
                let capped = d
                    .group_capped
                    .as_ref()
                    .is_some_and(|c| c.iter().any(|b| b == base));
                Some((i, counts, capped))
            })
            .collect();
        let Some(first) = have.iter().find(|(i, ..)| *i >= warmup) else {
            continue;
        };
        let last = have[have.len() - 1];
        if last.0 <= first.0 {
            continue;
        }
        let read = |(_, counts, capped): (usize, &BTreeMap<String, f64>, bool), site: &str| {
            counts.get(site).copied().or((!capped).then_some(0.0))
        };
        let mut grown: Vec<(f64, &str)> = Vec::new();
        for site in last.1.keys() {
            if let (Some(a), Some(b)) = (read(*first, site), read(last, site))
                && b > a
            {
                grown.push((b - a, site.as_str()));
            }
        }
        grown.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(b.1)));
        if grown.len() > MAX_SITE_COLUMNS {
            limitations.push(format!(
                "{} more allocation sites grew and have no column",
                grown.len() - MAX_SITE_COLUMNS
            ));
        }
        let cut: Vec<usize> = have.iter().filter(|h| h.2).map(|h| h.0 + 1).collect();
        if !cut.is_empty() {
            limitations.push(format!(
                "{base}: the agent keeps only its largest sites at point{} {}, so a site missing there is left empty, not 0, and a site with no reading at the first or the last point is not judged",
                if cut.len() > 1 { "s" } else { "" },
                cut.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
            ));
        }
        for (_, site) in grown.into_iter().take(MAX_SITE_COLUMNS) {
            let name = format!("{base}@{site}");
            for &h in &have {
                if let Some(v) = read(h, site) {
                    let src = source_tag(
                        runtime,
                        points[h.0]
                            .rec
                            .as_ref()
                            .map_or(DumpPhase::Exit, |r| r.dump.phase),
                    );
                    let acc = t.set(&name, h.0, v, src);
                    if looks_like_site(site) {
                        acc.site = Some(site.to_owned());
                    }
                }
            }
        }
    }
}

/// Builds the series of one key mode. `points` are in x order; the first `warmup` are
/// warm-up. Never fails: whatever could not be read is a null value or a limitation.
pub fn build_series(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    params: &SeriesParams,
    points: &[PointInput],
) -> SeriesFile {
    let runtime = manifest.runtime;
    let n = points.len();
    let mut t = Table {
        cols: BTreeMap::new(),
        points: n,
    };
    let mut limitations = params.limitations.clone();
    let note = |s: String, l: &mut Vec<String>| {
        if !l.contains(&s) {
            l.push(s);
        }
    };
    // (point, base) pairs for which an absent site means zero.
    let mut present_bases: Vec<BTreeSet<String>> = vec![BTreeSet::new(); n];
    let mut site_cache: HashMap<String, (Option<String>, Option<FindingId>)> = HashMap::new();
    let mut type_counts: Vec<BTreeMap<String, f64>> = vec![BTreeMap::new(); n];
    let with_rec = points.iter().filter(|p| p.rec.is_some()).count();
    // Points whose record lost sections: `(point number, sections)`.
    let mut reduced: Vec<(usize, Vec<String>)> = Vec::new();

    // The probes (by path) a limit cut at any point of the series: such a column is the size of
    // the holder at every point, never the reachable count at one point and the size at another.
    let cut_paths: BTreeSet<String> = points
        .iter()
        .filter_map(|p| p.rec.as_ref())
        .flat_map(|r| r.dump.probes.iter().flatten())
        .filter(|probe| {
            probe.agg.as_deref() != Some("sum")
                && probe
                    .error
                    .as_deref()
                    .is_some_and(dla_core::harness::is_walk_cut)
        })
        .filter_map(|probe| probe.path.clone().or_else(|| probe.name.clone()))
        .collect();

    for (i, p) in points.iter().enumerate() {
        if let Some(rec) = &p.rec {
            let src = source_tag(runtime, rec.dump.phase);
            let d = &rec.dump;
            for (name, v) in d.values.iter().flatten() {
                if let Some(v) = v {
                    // A shim preloaded into a managed runtime (a JVM calling a native
                    // library) supplies the native.* and fd.* figures of the record.
                    let from = if runtime != Runtime::Rust
                        && runtime != Runtime::Native
                        && (name.starts_with("native.") || name.starts_with("fd."))
                    {
                        "shim"
                    } else {
                        src
                    };
                    t.set(name, i, *v, from);
                }
            }
            for (name, v) in d.values_pre_gc.iter().flatten() {
                if let (Some(v), false) = (v, name.starts_with("os.")) {
                    t.set(&format!("{name}.pre_gc"), i, *v, src);
                }
            }
            for (name, v) in d.values_in_run.iter().flatten() {
                if let (Some(v), false) = (v, name.starts_with("os.")) {
                    t.set(&format!("{name}.in_run"), i, *v, src);
                }
            }
            for (base, sites) in d.groups.iter().flatten() {
                present_bases[i].insert(base.clone());
                for (site, v) in sites {
                    let acc = t.set(&format!("{base}@{site}"), i, *v, src);
                    if looks_like_site(site) {
                        acc.site = Some(site.clone());
                    }
                }
            }
            for probe in d.probes.iter().flatten() {
                let Some(path) = probe.path.clone().or_else(|| probe.name.clone()) else {
                    continue;
                };
                // `agg` `sum` (a Python instance probe): the primary figure is the exact sum of the
                // sizes over the live instances; a record with no sum (no instance, or a read cut
                // short) has no column at that point, never a 0 and never a partial sum.
                let summed = probe.agg.as_deref() == Some("sum");
                // A walk a limit cut counts the cap, not the holder. One measure per column for the
                // whole series: once any point of the probe was cut, the column is the size at every
                // point and the reachable count is left out (the agent says `partial read`).
                let reached = if cut_paths.contains(&path) {
                    None
                } else {
                    probe.reachable
                };
                let primary = if summed {
                    probe.size
                } else {
                    reached.or(probe.size)
                };
                if primary.is_none() && (probe.bytes.is_none() || summed) {
                    if let Some(e) = &probe.error {
                        note(format!("probe {path}: {e}"), &mut limitations);
                    }
                    continue;
                }
                let (site, finding) = site_cache
                    .entry(path.clone())
                    .or_insert_with(|| {
                        let spec = probe.id.as_deref().and_then(|id| {
                            manifest
                                .probes
                                .iter()
                                .find(|s| s.id == id && specific(&s.target))
                        });
                        let mut site = spec.and_then(|s| s.site.clone());
                        let mut finding = spec.and_then(|s| s.finding.clone());
                        if site.is_none() || finding.is_none() {
                            let (s, f) = resolve_site(ctx, manifest, &path);
                            site = site.or(s);
                            finding = finding.or(f);
                        }
                        (site, finding)
                    })
                    .clone();
                let base = format!("probe:{path}");
                let put = |t: &mut Table, name: String, v: f64| {
                    let acc = t.set(&name, i, v, src);
                    acc.site.clone_from(&site);
                    acc.finding.clone_from(&finding);
                };
                if let Some(v) = primary {
                    put(&mut t, base.clone(), v);
                }
                if summed {
                    for (suffix, v) in [
                        ("instances", probe.instances),
                        ("max", probe.max),
                        ("reachable", probe.reachable),
                    ] {
                        if let Some(v) = v {
                            put(&mut t, format!("{base}.{suffix}"), v);
                        }
                    }
                } else if let (Some(_), Some(s)) = (reached, probe.size) {
                    put(&mut t, format!("{base}.size"), s);
                }
                if let Some(b) = probe.bytes {
                    put(&mut t, format!("{base}.bytes"), b);
                }
                if let Some(c) = probe.classes {
                    put(&mut t, format!("{base}.classes"), c);
                }
            }
            for ty in d.types.iter().flatten() {
                if let (Some(name), Some(c)) = (&ty.name, ty.count) {
                    type_counts[i].insert(name.clone(), c);
                }
            }
            if runtime == Runtime::Dotnet && type_counts[i].is_empty() {
                type_counts[i] = dotnet_type_counts(ctx, manifest, rec, p.root_pid);
            }
            for l in d.limitations.iter().flatten() {
                note(l.clone(), &mut limitations);
            }
            let mut lost: Vec<String> = rec.dropped.clone();
            // A full Python record (it has the readings before the collection) always carries
            // these sections: a missing one is a record that was cut short.
            if runtime == Runtime::Python && d.phase != DumpPhase::Tick && d.values_pre_gc.is_some()
            {
                for (name, missing) in [
                    ("types", d.types.is_none()),
                    ("probes", d.probes.is_none()),
                    ("limitations", d.limitations.is_none()),
                ] {
                    if missing && !lost.iter().any(|l| l == name) {
                        lost.push(name.to_owned());
                    }
                }
            }
            if !lost.is_empty() {
                reduced.push((i + 1, lost));
            }
        }
        if let Some(sites) = &p.sites {
            present_bases[i].insert("native.live_bytes".into());
            present_bases[i].insert("native.live_blocks".into());
            for (site, tot) in &sites.by_site {
                for (base, v) in [
                    ("native.live_bytes", tot.bytes),
                    ("native.live_blocks", tot.blocks),
                ] {
                    let acc = t.set(&format!("{base}@{site}"), i, v, "shim");
                    acc.site = Some(site.clone());
                }
            }
            for l in &sites.limitations {
                note(l.clone(), &mut limitations);
            }
        }
        // OS figures. The sampler sums the whole process tree, which is right for a bare
        // process and wrong when a wrapper (`go test`, `sh`, `npm`) compiles or spawns
        // other work: then the measured process's own figures are all there is.
        let agent_os = p.rec.as_ref().is_some_and(|r| r.value("os.rss").is_some());
        let same_process = p
            .rec
            .as_ref()
            .is_some_and(|r| r.dump.pid.is_some() && r.dump.pid == p.root_pid);
        let sampler_os = !agent_os || same_process;
        if agent_os && !same_process {
            note(
                "os.* columns are the measured process's own figures: the sampled process tree (wrapper, build and sibling processes) is not mixed in".to_owned(),
                &mut limitations,
            );
        }
        for (name, v) in &p.os_last {
            let wanted = name.starts_with("cgroup.")
                || ((name.starts_with("os.") || name.starts_with("fd.")) && sampler_os);
            if wanted && t.cols.get(name).is_none_or(|a| a.vals[i].is_none()) {
                t.set(name, i, *v, "os-sampler");
            }
        }
        let peak = p
            .os_peak
            .get("os.vm_hwm")
            .or_else(|| p.os_peak.get("os.rss"))
            .copied();
        let own = t.cols.get("os.vm_hwm").and_then(|a| a.vals[i]);
        match (own, peak) {
            (Some(o), Some(pk)) if sampler_os => {
                t.set("os.vm_hwm", i, o.max(pk), "os-sampler");
            }
            (None, Some(pk)) => {
                t.set("os.vm_hwm", i, pk, "os-sampler");
            }
            _ => {}
        }
    }

    // Counts of every site of a grouped counter (`py.blocks`), one set per record: the columns
    // are chosen here, from the records of the whole run.
    site_columns(
        &mut t,
        points,
        params.warmup as usize,
        runtime,
        &mut limitations,
    );

    if !reduced.is_empty() {
        let mut sections: Vec<&str> = reduced
            .iter()
            .flat_map(|(_, s)| s.iter().map(String::as_str))
            .collect();
        sections.sort_unstable();
        sections.dedup();
        let points: Vec<String> = reduced.iter().take(4).map(|(i, _)| i.to_string()).collect();
        note(
            format!(
                "reduced record: the record of point{} {}{} lost {}, so the columns they carry (probe readings, type counts, groups such as py.gc_frozen) are missing from this series; a target with no column is unknown here, not unloaded: run dla harness run {} again",
                if reduced.len() > 1 { "s" } else { "" },
                points.join(", "),
                if reduced.len() > 4 { " and more" } else { "" },
                sections.join(", "),
                manifest.id
            ),
            &mut limitations,
        );
    }

    // A site missing from a record that lists its metric holds nothing at that point.
    for (name, acc) in &mut t.cols {
        let Some((base, _)) = name.split_once('@') else {
            continue;
        };
        for (i, v) in acc.vals.iter_mut().enumerate() {
            if v.is_none() && present_bases[i].contains(base) {
                *v = Some(0.0);
            }
        }
    }

    // Types seen in at least half of the points that have a record.
    if let Some(prefix) = type_prefix(runtime) {
        let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
        for tc in &type_counts {
            for name in tc.keys() {
                *seen.entry(name.as_str()).or_default() += 1;
            }
        }
        let keep: Vec<String> = seen
            .into_iter()
            .filter(|(_, c)| with_rec > 0 && *c * 2 >= with_rec)
            .map(|(n, _)| n.to_owned())
            .collect();
        for name in keep {
            for (i, tc) in type_counts.iter().enumerate() {
                if let Some(c) = tc.get(&name) {
                    let src = source_tag(runtime, DumpPhase::Exit);
                    t.set(&format!("{prefix}{name}.count"), i, *c, src);
                }
            }
        }
    }

    // Columns with no value at all say nothing.
    t.cols.retain(|_, a| a.vals.iter().any(Option::is_some));

    // Cap.
    let warm = params.warmup as usize;
    if t.cols.len() > MAX_COLUMNS {
        let mut excess = t.cols.len() - MAX_COLUMNS;
        // The probe column of a declared target ranks above everything else: it goes last.
        let mut ranked: Vec<(bool, Class, f64, String)> = t
            .cols
            .iter()
            .map(|(name, a)| {
                let declared = a
                    .finding
                    .as_ref()
                    .is_some_and(|f| manifest.targets.contains(f));
                // A column of one `file:line` (a native allocation site of the shim, a per-site
                // count of an agent) ranks as a site, whatever its name: it is what ties growth
                // to a line. Its first value may come late, so its growth can read 0.
                let class = if a.site.is_some() {
                    Class::Site
                } else {
                    classify(name)
                };
                (declared, class, growth(&a.vals, warm), name.clone())
            })
            .collect();
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(a.1.cmp(&b.1))
                .then(a.2.total_cmp(&b.2))
                .then(a.3.cmp(&b.3))
        });
        let mut dropped: BTreeMap<&'static str, usize> = BTreeMap::new();
        for (_, class, _, name) in ranked {
            if excess == 0 {
                break;
            }
            t.cols.remove(&name);
            excess -= 1;
            let label = match class {
                Class::Type => "per-type",
                Class::Group => "grouped",
                Class::Other => "other",
                Class::Probe => "probe",
                Class::Site => "per-site",
                Class::Baseline => "baseline",
            };
            *dropped.entry(label).or_default() += 1;
        }
        for (label, c) in dropped {
            limitations.push(format!(
                "dropped {c} {label} columns (cap of {MAX_COLUMNS}, lowest growth first)"
            ));
        }
    }

    let mut names: Vec<String> = t.cols.keys().cloned().collect();
    names.sort_by_key(|n| {
        let class = classify(n);
        (std::cmp::Reverse(class), order_key(n))
    });
    let columns: Vec<Column> = names
        .iter()
        .map(|name| {
            let meta = column_meta(name);
            let a = &t.cols[name];
            // The primary figure of a probed class loader is its defined classes plus the
            // objects of its own fields: the classes are not heap, so with a `.classes`
            // sibling the column is filed as non-heap, like the sibling.
            let loader = name.starts_with("probe:")
                && !name.ends_with(".size")
                && !name.ends_with(".bytes")
                && !name.ends_with(".classes")
                && t.cols.contains_key(&format!("{name}.classes"));
            Column {
                name: name.clone(),
                unit: meta.unit,
                kind: meta.kind,
                region: if loader {
                    SeriesRegion::NonHeap
                } else {
                    meta.region
                },
                baseline: meta.baseline,
                after_gc: meta.after_gc,
                scope: meta.scope,
                site: a.site.clone(),
                finding: a.finding.clone(),
                source: a.source.clone(),
            }
        })
        .collect();
    let mut last_x = f64::NEG_INFINITY;
    let pts: Vec<Point> = points
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let x = if p.x.is_finite() && p.x >= last_x {
                p.x
            } else {
                last_x.max(0.0)
            };
            last_x = x;
            Point {
                x,
                t_ms: p.t_ms,
                values: names.iter().map(|n| t.cols[n].vals[i]).collect(),
            }
        })
        .collect();

    let mut events = Vec::new();
    if let (Some(kind), Some(last)) = (&params.purge, points.last())
        && let Some(purge) = last.rec.as_ref().and_then(|r| r.dump.purge.as_ref())
    {
        let kind = purge.kind.clone().unwrap_or_else(|| kind.clone());
        events.push(SeriesEvent {
            after_point: u32::try_from(n - 1).unwrap_or(u32::MAX),
            kind: format!("purge:{kind}"),
            detail: Some(
                json!({"kind": kind, "before": purge.before, "after": purge.after}).to_string(),
            ),
        });
    } else if params.purge.is_some() && n > 0 {
        limitations.push(format!(
            "purge {} was requested but the last point's record carries no purge result",
            params.purge.as_deref().unwrap_or("")
        ));
    }

    let mut source = SeriesSource::new(params.kind);
    source.harness = Some(manifest.id.clone());
    source.workload = manifest.workload.clone();
    source.mode = Some(params.mode);
    source.runtime = Some(runtime);
    source.command = Some(params.command.clone());
    SeriesFile {
        schema_version: SERIES_SCHEMA_VERSION,
        id: params.id.clone(),
        source,
        axis: params.axis,
        warmup: params.warmup.min(u32::try_from(n).unwrap_or(u32::MAX)),
        columns,
        points: pts,
        events,
        limitations,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::dumps::parse_record;
    use dla_core::harness::{AgentKind, CommandSpec, HarnessMode};
    use serde_json::{Value, json};

    fn manifest(runtime: Runtime) -> HarnessManifest {
        HarnessManifest {
            sibling_of: Default::default(),
            purpose: None,
            targets: Vec::new(),
            schema_version: 1,
            id: "H1".into(),
            runtime,
            mode: HarnessMode::Command,
            workload: Some("w".into()),
            scratch: "harness/H1/work".into(),
            build: None,
            run: CommandSpec {
                argv: vec!["x".into()],
                cwd: ".".into(),
                env: vec![],
            },
            iter_arg: None,
            warmup: 1,
            iterations: 3,
            step: 100,
            key_modes: vec![KeyMode::Native],
            probes: vec![],
            agent: AgentKind::None,
            detectors: vec![],
            tools: vec![],
            gaps: vec![],
            timeout_secs: 60,
            ffi: None,
            captures: vec![],
        }
    }

    fn ctx() -> ToolCtx {
        let d = std::env::temp_dir();
        ToolCtx {
            project: d.clone(),
            run_dir: d,
            run_id: "r".into(),
            source_commit: "c".into(),
            data_flag: None,
            worker: None,
        }
    }

    fn pt(x: f64, rec: Value) -> PointInput {
        PointInput {
            x,
            t_ms: x as u64,
            rec: parse_record(&rec.to_string()),
            ..PointInput::default()
        }
    }

    fn params() -> SeriesParams {
        SeriesParams {
            id: "S1".into(),
            kind: SeriesSourceKind::Harness,
            mode: KeyMode::Native,
            axis: Axis::N,
            warmup: 1,
            command: "x".into(),
            limitations: vec![],
            purge: None,
        }
    }

    /// 70 probes, the first of them the probe of a finding the harness declared a target:
    /// its column never grows, so by growth it would be the first to go at the cap of 64.
    fn capped(declared: &[&str]) -> (Vec<String>, Vec<String>) {
        let mut m = manifest(Runtime::Python);
        m.probes = (1..=70)
            .map(|i| dla_core::harness::ProbeSpec {
                id: format!("P{i}"),
                finding: (i == 1).then(|| "F9".parse().unwrap()),
                target: dla_core::harness::ProbeTarget::PyGlobal {
                    module: "m".into(),
                    name: format!("v{i}"),
                },
                site: None,
            })
            .collect();
        m.targets = declared.iter().map(|d| d.parse().unwrap()).collect();
        let pts: Vec<PointInput> = (1..=4)
            .map(|k| {
                let probes: Vec<Value> = (1..=70)
                    .map(|i| {
                        let size = if i == 1 { 1.0 } else { f64::from(k * i) };
                        json!({"id": format!("P{i}"), "path": format!("m.v{i}"), "size": size})
                    })
                    .collect();
                pt(
                    f64::from(k) * 100.0,
                    json!({"dla_harness":1,"phase":"exit","pid":1,"runtime":"python",
                        "values":{"os.rss": 5e6}, "probes": probes}),
                )
            })
            .collect();
        let s = build_series(&ctx(), &m, &params(), &pts);
        (
            s.columns.iter().map(|c| c.name.clone()).collect(),
            s.limitations.clone(),
        )
    }

    #[test]
    fn the_probe_column_of_a_declared_target_is_never_dropped_by_the_cap() {
        let (names, limits) = capped(&[]);
        assert!(
            !names.contains(&"probe:m.v1".to_owned()),
            "dropped by growth: {names:?}"
        );
        assert!(limits.iter().any(|l| l.contains("dropped")), "{limits:?}");
        let (names, _) = capped(&["F9"]);
        assert_eq!(names.len(), MAX_COLUMNS, "{}", names.len());
        assert!(names.contains(&"probe:m.v1".to_owned()), "{names:?}");
    }

    #[test]
    fn values_groups_probes_and_pre_gc_become_catalog_columns() {
        let pts: Vec<PointInput> = (1..=4)
            .map(|k| {
                let n = 100.0 * f64::from(k);
                pt(
                    n,
                    json!({"dla_harness":1,"phase":"exit","pid":1,"runtime":"node",
                    "values":{"node.heap_used": 1000.0*n, "os.rss": 5e6},
                    "values_pre_gc":{"node.heap_used": 2000.0*n},
                    "groups":{"node.timers":{"src/heartbeat.js:15": n}},
                    "probes":[{"id":"P1","path":"src/s.js:latest","size":1,"reachable":n*3.0,"bytes":null}]}),
                )
            })
            .collect();
        let s = build_series(&ctx(), &manifest(Runtime::Node), &params(), &pts);
        s.validate().unwrap();
        let names: Vec<_> = s.columns.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"node.heap_used.pre_gc"));
        assert!(names.contains(&"node.timers@src/heartbeat.js:15"));
        assert!(names.contains(&"probe:src/s.js:latest"));
        assert!(names.contains(&"probe:src/s.js:latest.size"));
        assert_eq!(names[0], "os.rss");
        let g = s.column_index("node.timers@src/heartbeat.js:15").unwrap();
        assert_eq!(s.columns[g].site.as_deref(), Some("src/heartbeat.js:15"));
        assert_eq!(
            s.values(g),
            [Some(100.0), Some(200.0), Some(300.0), Some(400.0)]
        );
    }

    #[test]
    fn in_run_readings_become_catalog_columns_and_only_where_a_point_has_them() {
        let pts: Vec<PointInput> = (1..=4)
            .map(|k| {
                let n = 100.0 * f64::from(k);
                let mut rec = json!({"dla_harness":1,"phase":"exit","pid":1,"runtime":"go",
                    "values":{"go.heap_live": 180e3, "go.heap_objects": 190e3, "os.rss": 5e6}});
                if k != 2 {
                    rec["values_in_run"] = json!({"go.heap_live": 1e6*n, "go.heap_objects": 2e6*n,
                        "os.rss": 9e9});
                }
                pt(n, rec)
            })
            .collect();
        let s = build_series(&ctx(), &manifest(Runtime::Go), &params(), &pts);
        s.validate().unwrap();
        let names: Vec<_> = s.columns.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"go.heap_live.in_run"), "{names:?}");
        assert!(names.contains(&"go.heap_objects.in_run"));
        assert!(
            !names.iter().any(|n| n.starts_with("os.rss.")),
            "an os. key gives no in-run column: {names:?}"
        );
        let i = s.column_index("go.heap_live.in_run").unwrap();
        let c = &s.columns[i];
        assert_eq!(
            (c.unit, c.region, c.after_gc, c.baseline),
            (
                dla_core::series::Unit::Bytes,
                SeriesRegion::Heap,
                true,
                false
            )
        );
        assert_eq!(
            s.values(i),
            [Some(100e6), None, Some(300e6), Some(400e6)],
            "a point without a reading has none"
        );
        // The base column keeps the exit-time figures.
        let b = s.column_index("go.heap_live").unwrap();
        assert_eq!(s.values(b), [Some(180e3); 4]);
        // A series of points with no in-run reading has no in-run column.
        let plain: Vec<PointInput> = (1..=4)
            .map(|k| {
                pt(
                    100.0 * f64::from(k),
                    json!({"dla_harness":1,"phase":"exit","pid":1,"runtime":"go",
                        "values":{"go.heap_live": 180e3}}),
                )
            })
            .collect();
        let s = build_series(&ctx(), &manifest(Runtime::Go), &params(), &plain);
        assert!(s.column_index("go.heap_live.in_run").is_none());
    }

    #[test]
    fn a_dotnet_in_run_reading_becomes_a_heap_column_after_gc() {
        let pts: Vec<PointInput> = (1..=4)
            .map(|k| {
                let n = 100.0 * f64::from(k);
                pt(
                    n,
                    json!({"dla_harness":1,"phase":"exit","pid":1,"runtime":"dotnet",
                        "values":{"dotnet.heap_used": 180e3},
                        "values_in_run":{"dotnet.heap_used": 1e6*n}}),
                )
            })
            .collect();
        let s = build_series(&ctx(), &manifest(Runtime::Dotnet), &params(), &pts);
        s.validate().unwrap();
        let i = s.column_index("dotnet.heap_used.in_run").unwrap();
        let c = &s.columns[i];
        assert_eq!(
            (c.region, c.after_gc, c.baseline),
            (SeriesRegion::Heap, true, false)
        );
        assert_eq!(
            s.values(i),
            [Some(100e6), Some(200e6), Some(300e6), Some(400e6)]
        );
    }

    #[test]
    fn a_class_loader_probe_is_a_non_heap_primary_column_with_classes_and_bytes_of_its_fields() {
        let pts: Vec<PointInput> = (1..=4)
            .map(|k| {
                let n = 100.0 * f64::from(k);
                pt(
                    n,
                    json!({"dla_harness":1,"phase":"exit","pid":1,"runtime":"jvm",
                    "values":{"os.rss": 5e6},
                    "probes":[{"id":"P1","path":"quotes.PricingRules.LOADER","size":null,
                        "reachable":n*0.9+4.0*n,"bytes":2048.0*n,"classes":n*0.9}]}),
                )
            })
            .collect();
        let s = build_series(&ctx(), &manifest(Runtime::Jvm), &params(), &pts);
        s.validate().unwrap();
        let names: Vec<_> = s.columns.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"probe:quotes.PricingRules.LOADER"));
        assert!(names.contains(&"probe:quotes.PricingRules.LOADER.classes"));
        assert!(
            names.contains(&"probe:quotes.PricingRules.LOADER.bytes"),
            "{names:?}"
        );
        let c = s
            .column_index("probe:quotes.PricingRules.LOADER.classes")
            .unwrap();
        assert_eq!(s.values(c)[3], Some(360.0));
        // The primary column mixes the classes with heap objects: it is filed non-heap,
        // as its `.classes` sibling, while the byte estimate of the fields stays heap.
        let region = |n: &str| s.columns[s.column_index(n).unwrap()].region;
        assert_eq!(
            region("probe:quotes.PricingRules.LOADER"),
            SeriesRegion::NonHeap
        );
        assert_eq!(
            region("probe:quotes.PricingRules.LOADER.bytes"),
            SeriesRegion::Heap
        );
        // A probe with no `.classes` column keeps the heap figure.
        let plain: Vec<PointInput> = (1..=4)
            .map(|k| {
                pt(
                    f64::from(k),
                    json!({"dla_harness":1,"phase":"exit","pid":1,"runtime":"jvm",
                    "values":{"os.rss": 5e6},
                    "probes":[{"id":"P1","path":"shop.Cache.M","size":3,"reachable":9.0,"bytes":null}]}),
                )
            })
            .collect();
        let s2 = build_series(&ctx(), &manifest(Runtime::Jvm), &params(), &plain);
        let i = s2.column_index("probe:shop.Cache.M").unwrap();
        assert_eq!(s2.columns[i].region, SeriesRegion::Heap);
    }

    #[test]
    fn a_walk_a_limit_cut_never_puts_its_cap_in_the_column() {
        let point = |k: u32, probe: serde_json::Value| {
            pt(
                f64::from(k),
                json!({"dla_harness":1,"phase":"exit","pid":1,"runtime":"python",
                "values":{"os.rss": 5e6},"probes":[probe]}),
            )
        };
        let rec = |size: f64, reachable: f64, error: serde_json::Value| json!({"id":"P1","path":"pkg.CACHE","size":size,"reachable":reachable,"bytes":null,"error":error});
        let pts = vec![
            point(1, rec(10.0, 40.0, json!(null))),
            // The walk hit the cap: `reachable` is the cap, the holder holds `size` entries.
            point(
                2,
                rec(50.0, 1000.0, json!("walk truncated at 1000 objects")),
            ),
            point(3, rec(90.0, 1000.0, json!("walk stopped at the deadline"))),
        ];
        let s = build_series(&ctx(), &manifest(Runtime::Python), &params(), &pts);
        let i = s.column_index("probe:pkg.CACHE").unwrap();
        // One measure for the whole column: the size at every point (a point before the cut does
        // not read the reachable count), never the cap. No side column of sizes is written.
        assert_eq!(s.values(i), [Some(10.0), Some(50.0), Some(90.0)]);
        assert!(s.column_index("probe:pkg.CACHE.size").is_none());
    }

    #[test]
    fn a_summed_instance_record_is_a_sum_column_with_siblings_and_no_value_when_it_has_no_sum() {
        let rec = |size: serde_json::Value, extra: serde_json::Value| {
            let mut p = json!({"id":"P1","path":"pkg.Reg._items","size":size,"reachable":9.0,
                "bytes":null,"instances":2.0,"max":3.0,"agg":"sum","error":null});
            for (k, v) in extra.as_object().unwrap() {
                p[k] = v.clone();
            }
            p
        };
        let point = |k: u32, probe: serde_json::Value| {
            pt(
                f64::from(k),
                json!({"dla_harness":1,"phase":"exit","pid":1,"runtime":"python",
                "values":{"os.rss": 5e6},"probes":[probe]}),
            )
        };
        let pts = vec![
            point(1, rec(json!(5.0), json!({}))),
            // A point with no sum (no live instance, or a read cut short): no value, never 0.
            point(
                2,
                rec(
                    json!(null),
                    json!({"instances":0.0,"max":null,"reachable":null,"error":"no live instance of pkg.Reg at this checkpoint: nothing measured"}),
                ),
            ),
            point(
                3,
                rec(
                    json!(null),
                    json!({"partial":true,"error":"could not read the field: instance read stopped"}),
                ),
            ),
            point(4, rec(json!(7.0), json!({}))),
        ];
        let s = build_series(&ctx(), &manifest(Runtime::Python), &params(), &pts);
        s.validate().unwrap();
        let names: Vec<_> = s.columns.iter().map(|c| c.name.as_str()).collect();
        // The primary is the sum (not the reachable count); the siblings are named; no `.size`.
        let i = s.column_index("probe:pkg.Reg._items").unwrap();
        assert_eq!(s.values(i), [Some(5.0), None, None, Some(7.0)]);
        let n = s.column_index("probe:pkg.Reg._items.instances").unwrap();
        assert_eq!(s.values(n)[0], Some(2.0));
        assert!(names.contains(&"probe:pkg.Reg._items.max"), "{names:?}");
        assert!(
            names.contains(&"probe:pkg.Reg._items.reachable"),
            "{names:?}"
        );
        assert!(!names.contains(&"probe:pkg.Reg._items.size"), "{names:?}");
        // The limitation says why two points have no value.
        assert!(
            s.limitations
                .iter()
                .any(|l| l.starts_with("probe pkg.Reg._items: no live instance of ")),
            "{:?}",
            s.limitations
        );
        assert!(
            s.limitations
                .iter()
                .any(|l| l.contains("instance read stopped")),
            "{:?}",
            s.limitations
        );
        // A record with no `agg` keeps the reachable figure as the primary and a `.size` sibling.
        let plain = vec![
            point(
                1,
                json!({"id":"P1","path":"pkg.Reg._items","size":3,"reachable":9.0,"bytes":null}),
            ),
            point(
                2,
                json!({"id":"P1","path":"pkg.Reg._items","size":4,"reachable":10.0,"bytes":null}),
            ),
        ];
        let s2 = build_series(&ctx(), &manifest(Runtime::Python), &params(), &plain);
        let i = s2.column_index("probe:pkg.Reg._items").unwrap();
        assert_eq!(s2.values(i), [Some(9.0), Some(10.0)]);
        assert!(s2.column_index("probe:pkg.Reg._items.size").is_some());
    }

    #[test]
    fn a_site_missing_from_a_listing_record_is_zero_and_sampler_fills_os() {
        let mut a = pt(
            100.0,
            json!({"dla_harness":1,"phase":"exit","pid":1,"runtime":"go","groups":{"go.goroutines":{"a.go:3":5}},"values":{"go.heap_live":1}}),
        );
        a.os_last.insert("os.rss".into(), 123.0);
        a.os_peak.insert("os.vm_hwm".into(), 200.0);
        let b = pt(
            200.0,
            json!({"dla_harness":1,"phase":"exit","pid":1,"runtime":"go","groups":{"go.goroutines":{}},"values":{"go.heap_live":2}}),
        );
        let s = build_series(&ctx(), &manifest(Runtime::Go), &params(), &[a, b]);
        let g = s.column_index("go.goroutines@a.go:3").unwrap();
        assert_eq!(s.values(g), [Some(5.0), Some(0.0)]);
        let r = s.column_index("os.rss").unwrap();
        assert_eq!(s.values(r), [Some(123.0), None]);
        let h = s.column_index("os.vm_hwm").unwrap();
        assert_eq!(s.values(h), [Some(200.0), None]);
        assert_eq!(s.columns[r].source, "os-sampler");
    }

    #[test]
    fn the_cap_drops_the_slowest_growing_groups_first_and_says_so() {
        let pts: Vec<PointInput> = (1..=4)
            .map(|k| {
                let mut groups = serde_json::Map::new();
                let mut sites = serde_json::Map::new();
                for j in 0..80 {
                    sites.insert(format!("f{j}.go:1"), json!(f64::from(k) * f64::from(j)));
                }
                groups.insert("go.goroutines".into(), Value::Object(sites));
                pt(
                    f64::from(k),
                    json!({"dla_harness":1,"phase":"exit","pid":1,"runtime":"go",
                    "values":{"go.heap_live": 10.0*f64::from(k)}, "groups": groups}),
                )
            })
            .collect();
        let s = build_series(&ctx(), &manifest(Runtime::Go), &params(), &pts);
        assert_eq!(s.columns.len(), MAX_COLUMNS);
        assert!(s.column_index("go.heap_live").is_some());
        assert!(s.column_index("go.goroutines@f79.go:1").is_some());
        assert!(s.column_index("go.goroutines@f1.go:1").is_none());
        assert!(
            s.limitations
                .iter()
                .any(|l| l.starts_with("dropped 17 per-site"))
        );
        s.validate().unwrap();
    }

    /// Checkpoint records of a Python driver; point `k` (0-based) carries `counts[k]` for
    /// `py.blocks` (`capped` lists the points whose record was cut at the agent's bound).
    fn blocks_points(xs: &[f64], counts: &[Value], capped: &[usize]) -> Vec<PointInput> {
        xs.iter()
            .enumerate()
            .map(|(i, x)| {
                let mut rec = json!({"dla_harness":1,"phase":"checkpoint","pid":1,"runtime":"python",
                    "x": x, "values":{"py.traced": 100.0 + x}});
                if let Some(c) = counts.get(i) {
                    rec["group_counts"] = json!({"py.blocks": c});
                }
                if capped.contains(&i) {
                    rec["group_capped"] = json!(["py.blocks"]);
                }
                pt(*x, rec)
            })
            .collect()
    }

    const XS: [f64; 5] = [100.0, 200.0, 300.0, 400.0, 500.0];

    fn blocks_series(counts: &[Value], capped: &[usize]) -> dla_core::series::SeriesFile {
        // `params()` has one warm-up point.
        build_series(
            &ctx(),
            &manifest(Runtime::Python),
            &params(),
            &blocks_points(&XS[..counts.len().max(1)], counts, capped),
        )
    }

    fn blocks_cols(s: &dla_core::series::SeriesFile) -> Vec<&str> {
        s.columns
            .iter()
            .filter(|c| c.name.starts_with("py.blocks@"))
            .map(|c| c.name.as_str())
            .collect()
    }

    #[test]
    fn the_records_counts_give_every_point_a_value_and_the_column_its_site_and_meaning() {
        let counts: Vec<Value> = (0..5)
            .map(|k| json!({"src/a.py:3": 10 + 5 * k, "src/b.py:7": 2 * k, "src/flat.py:1": 9}))
            .collect();
        let s = blocks_series(&counts, &[]);
        assert_eq!(
            blocks_cols(&s),
            ["py.blocks@src/a.py:3", "py.blocks@src/b.py:7"]
        );
        let a = s.column_index("py.blocks@src/a.py:3").unwrap();
        assert_eq!(s.values(a), [10.0, 15.0, 20.0, 25.0, 30.0].map(Some));
        let c = &s.columns[a];
        assert_eq!(c.site.as_deref(), Some("src/a.py:3"));
        assert_eq!(
            (c.unit, c.kind, c.region, c.source.as_str()),
            (
                dla_core::series::Unit::Count,
                dla_core::series::ColumnKind::Counter,
                SeriesRegion::Heap,
                "driver"
            )
        );
        // No counts in any record: no column.
        assert!(blocks_cols(&blocks_series(&[], &[])).is_empty());
    }

    #[test]
    fn a_site_that_does_not_grow_after_the_warm_up_has_no_column_and_equal_is_not_growth() {
        // Grows only between the warm-up point and the first measured one; equal at the end.
        let early: Vec<Value> = [0, 40, 40, 40, 40]
            .iter()
            .map(|n| json!({"e.py:1": n}))
            .collect();
        assert!(blocks_cols(&blocks_series(&early, &[])).is_empty());
        // Strictly above: one block more is growth.
        let one: Vec<Value> = [0, 40, 40, 40, 41]
            .iter()
            .map(|n| json!({"e.py:1": n}))
            .collect();
        assert_eq!(blocks_cols(&blocks_series(&one, &[])), ["py.blocks@e.py:1"]);
    }

    #[test]
    fn at_most_twelve_sites_the_largest_growth_first_and_the_rest_are_counted() {
        let counts: Vec<Value> = (0..5)
            .map(|k| {
                let mut m = serde_json::Map::new();
                for j in 0..15 {
                    m.insert(format!("m.py:{}", j + 1), json!(k * (j + 1)));
                }
                Value::Object(m)
            })
            .collect();
        let s = blocks_series(&counts, &[]);
        let cols = blocks_cols(&s);
        assert_eq!(cols.len(), 12, "{cols:?}");
        // Sites 1..=3 grow the least and have none.
        for j in 1..=15 {
            assert_eq!(
                cols.contains(&format!("py.blocks@m.py:{j}").as_str()),
                j > 3,
                "{j}"
            );
        }
        assert!(
            s.limitations
                .iter()
                .any(|l| l == "3 more allocation sites grew and have no column")
        );
    }

    #[test]
    fn a_kept_site_reads_zero_where_its_record_lists_the_counter_without_it() {
        let counts = vec![
            json!({"a.py:1": 1}),
            json!({"x.py:9": 1}),
            json!({"a.py:1": 3}),
            json!({"a.py:1": 5}),
            json!({"a.py:1": 9}),
        ];
        let s = blocks_series(&counts, &[]);
        let a = s.column_index("py.blocks@a.py:1").unwrap();
        assert_eq!(
            s.values(a),
            [Some(1.0), Some(0.0), Some(3.0), Some(5.0), Some(9.0)]
        );
    }

    #[test]
    fn a_record_cut_at_the_bound_leaves_a_missing_site_empty_and_says_so() {
        let counts = vec![
            json!({"a.py:1": 1}),
            json!({"a.py:1": 2}),
            json!({"a.py:1": 3}),
            json!({"b.py:1": 50}),
            json!({"a.py:1": 9}),
        ];
        let s = blocks_series(&counts, &[3]);
        let a = s.column_index("py.blocks@a.py:1").unwrap();
        assert_eq!(
            s.values(a),
            [Some(1.0), Some(2.0), Some(3.0), None, Some(9.0)]
        );
        assert!(
            s.limitations
                .iter()
                .any(|l| l
                    .starts_with("py.blocks: the agent keeps only its largest sites at point 4")),
            "{:?}",
            s.limitations
        );
        // Cut at the first measured point: the site there has no reading, so it is not judged.
        let s = blocks_series(&counts, &[1]);
        assert!(blocks_cols(&s).is_empty() || s.column_index("py.blocks@a.py:1").is_some());
        let counts = vec![
            json!({"a.py:1": 1}),
            json!({"b.py:1": 5}),
            json!({"b.py:1": 6}),
            json!({"a.py:1": 8}),
            json!({"a.py:1": 9}),
        ];
        let s = blocks_series(&counts, &[1]);
        assert!(
            s.column_index("py.blocks@a.py:1").is_none(),
            "{:?}",
            blocks_cols(&s)
        );
    }

    #[test]
    fn a_process_cut_before_its_last_checkpoint_is_judged_on_the_records_it_wrote() {
        // Two points after the warm-up (one warm-up point here) are enough; the later points have no record.
        let counts: Vec<Value> = (0..3).map(|k| json!({"a.py:1": 5 + 4 * k})).collect();
        let mut pts = blocks_points(&XS[..3], &counts, &[]);
        pts.push(PointInput {
            x: 400.0,
            ..PointInput::default()
        });
        let s = build_series(&ctx(), &manifest(Runtime::Python), &params(), &pts);
        let a = s.column_index("py.blocks@a.py:1").unwrap();
        assert_eq!(s.values(a), [Some(5.0), Some(9.0), Some(13.0), None]);
        // Only one point after the warm-up: nothing to compare.
        let s = blocks_series(&counts[..2], &[]);
        assert!(blocks_cols(&s).is_empty());
    }

    #[test]
    fn a_native_site_column_with_one_late_value_is_not_dropped_for_probe_columns_at_the_cap() {
        let mut m = manifest(Runtime::Python);
        m.probes = (1..=70)
            .map(|i| dla_core::harness::ProbeSpec {
                id: format!("P{i}"),
                finding: None,
                target: dla_core::harness::ProbeTarget::PyGlobal {
                    module: "m".into(),
                    name: format!("v{i}"),
                },
                site: None,
            })
            .collect();
        let counts: Vec<Value> = (0..4).map(|_| json!({})).collect();
        let last = 3;
        let pts: Vec<PointInput> = blocks_points(&XS[..4], &counts, &[])
            .into_iter()
            .enumerate()
            .map(|(j, mut p)| {
                let k = p.x / 100.0;
                if let Some(rec) = &mut p.rec {
                    rec.dump.probes = Some(
                        (1..=70)
                            .map(|i| {
                                serde_json::from_value(json!({"id": format!("P{i}"),
                                    "path": format!("m.v{i}"), "size": k * f64::from(i)}))
                                .unwrap()
                            })
                            .collect(),
                    );
                }
                // The shim's sites arrive at the last point only, as a native capture does.
                if j == last {
                    let mut sites = Sites::default();
                    sites.by_site.insert(
                        "native/src/lib.rs:40".into(),
                        crate::harness::symbolize::SiteTotals {
                            bytes: 61_430_816.0,
                            blocks: 900.0,
                        },
                    );
                    p.sites = Some(sites);
                }
                p
            })
            .collect();
        let s = build_series(&ctx(), &m, &params(), &pts);
        assert_eq!(s.columns.len(), MAX_COLUMNS);
        assert!(
            s.column_index("native.live_bytes@native/src/lib.rs:40")
                .is_some(),
            "{:?}",
            s.limitations
        );
        assert!(
            s.column_index("native.live_blocks@native/src/lib.rs:40")
                .is_some()
        );
    }

    #[test]
    fn the_allocation_site_columns_are_not_dropped_for_probe_columns_at_the_cap() {
        let mut m = manifest(Runtime::Python);
        m.probes = (1..=70)
            .map(|i| dla_core::harness::ProbeSpec {
                id: format!("P{i}"),
                finding: None,
                target: dla_core::harness::ProbeTarget::PyGlobal {
                    module: "m".into(),
                    name: format!("v{i}"),
                },
                site: None,
            })
            .collect();
        let counts: Vec<Value> = (0..4)
            .map(|k| json!({"src/a.py:3": 10 + 5 * k, "src/b.py:7": 2 * k}))
            .collect();
        let pts: Vec<PointInput> = blocks_points(&XS[..4], &counts, &[])
            .into_iter()
            .map(|mut p| {
                let k = p.x / 100.0;
                if let Some(rec) = &mut p.rec {
                    rec.dump.probes = Some(
                        (1..=70)
                            .map(|i| {
                                serde_json::from_value(json!({"id": format!("P{i}"),
                                    "path": format!("m.v{i}"), "size": k * f64::from(i)}))
                                .unwrap()
                            })
                            .collect(),
                    );
                }
                p
            })
            .collect();
        let s = build_series(&ctx(), &m, &params(), &pts);
        assert_eq!(s.columns.len(), MAX_COLUMNS);
        assert!(s.column_index("py.blocks@src/a.py:3").is_some());
        assert!(s.column_index("py.blocks@src/b.py:7").is_some());
        assert!(
            s.column_index("py.traced").is_some(),
            "the baseline column stays"
        );
        assert!(
            s.limitations
                .iter()
                .any(|l| l.starts_with("dropped") && l.contains("probe columns")),
            "{:?}",
            s.limitations
        );
        s.validate().unwrap();
    }

    #[test]
    fn dotnet_types_come_from_the_type_table_captures_and_are_absent_without_them() {
        let d = tempfile::tempdir().unwrap();
        let cap = d.path().join("harness/H1/out/p1-fresh/capture/77");
        std::fs::create_dir_all(&cap).unwrap();
        let table = |n: u32| {
            format!(
                "  1,000  GC Heap bytes\n  10  GC Heap objects\n\n   Object Bytes     Count  Type\n      64  {n}  Shop.Order  [shop.dll]\n      24  3  System.Object  [System.Private.CoreLib.dll]\n"
            )
        };
        let mut ctx = ctx();
        ctx.run_dir = d.path().to_path_buf();
        let mk = |x: f64, with_capture: bool| {
            let file = format!("dotnet-{}.types.txt", x as u32);
            if with_capture {
                std::fs::write(cap.join(&file), table(x as u32 * 10)).unwrap();
            }
            let captures = if with_capture {
                json!([{"kind":"histogram","file":file}])
            } else {
                json!([])
            };
            pt(
                x,
                json!({"dla_harness":1,"phase":"exit","pid":77,"runtime":"dotnet","values":{"dotnet.heap_used":x},"captures":captures}),
            )
        };
        let with = vec![mk(1.0, true), mk(2.0, true), mk(3.0, true)];
        let s = build_series(&ctx, &manifest(Runtime::Dotnet), &params(), &with);
        let c = s
            .column_index("dotnet.type:Shop.Order.count")
            .expect("type column");
        assert_eq!(s.values(c), [Some(10.0), Some(20.0), Some(30.0)]);
        // No capture, no column.
        let without = vec![mk(4.0, false), mk(5.0, false), mk(6.0, false)];
        let s = build_series(&ctx, &manifest(Runtime::Dotnet), &params(), &without);
        assert!(!s.columns.iter().any(|c| c.name.starts_with("dotnet.type:")));
    }

    #[test]
    fn types_need_to_appear_in_half_of_the_points() {
        let mk = |x: f64, types: Value| {
            pt(
                x,
                json!({"dla_harness":1,"phase":"exit","pid":1,"runtime":"jvm","values":{"jvm.heap_used":x},"types":types}),
            )
        };
        let pts = vec![
            mk(
                1.0,
                json!([{"name":"shop.Order","count":1},{"name":"x.Rare","count":1}]),
            ),
            mk(2.0, json!([{"name":"shop.Order","count":2}])),
            mk(3.0, json!([{"name":"shop.Order","count":3}])),
            mk(4.0, json!([{"name":"shop.Order","count":4}])),
        ];
        let s = build_series(&ctx(), &manifest(Runtime::Jvm), &params(), &pts);
        assert!(s.column_index("jvm.class:shop.Order.count").is_some());
        assert!(s.column_index("jvm.class:x.Rare.count").is_none());
    }

    #[test]
    fn the_purge_event_carries_before_and_after_for_alloc_test() {
        let mut p = params();
        p.purge = Some("trim".into());
        let pts = vec![
            pt(
                1.0,
                json!({"dla_harness":1,"phase":"exit","pid":1,"values":{"native.live_bytes":1}}),
            ),
            pt(
                2.0,
                json!({"dla_harness":1,"phase":"exit","pid":1,"values":{"native.live_bytes":2},
                "purge":{"kind":"trim","before":{"os.rss":10},"after":{"os.rss":4}}}),
            ),
        ];
        let s = build_series(&ctx(), &manifest(Runtime::Native), &p, &pts);
        assert_eq!(s.events.len(), 1);
        assert_eq!(s.events[0].after_point, 1);
        assert_eq!(s.events[0].kind, "purge:trim");
        let d: Value = serde_json::from_str(s.events[0].detail.as_deref().unwrap()).unwrap();
        assert_eq!(d["after"]["os.rss"], 4.0);
    }
}
