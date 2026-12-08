//! `dla probe`: what runtimes, tools, privileges, test runners and libraries the project has.
//!
//! # Contract
//!
//! The crate exposes ONE entry point, [`run`]. It does its own writes through the
//! [`ToolCtx`] (see `dla_core::toolctx` for the design and the rules every stage
//! follows) and returns a bounded [`StageOutcome`]. The CLI (`dla-cli`,
//! `probe_cmd.rs`) only parses arguments, builds the context and prints the outcome.
//!
//! What [`run`] writes:
//!
//! * `.dla/<run>/probe/probe.json`: the full `dla_core::probe::ProbeReport`;
//! * one evidence record of kind `probe` (bounded summary, `raw` = `probe/probe.json`);
//! * `coverage.json` via `CoverageManifest::update`: for every detected runtime
//!   (worker key = the runtime name) each registry backend as `missing` (with the
//!   install hint) or, when found, recorded as available (status `ran`, `version` set,
//!   `enumerated` 0) until a sweep updates it. An entry a later stage already filled
//!   (a sweep that enumerated, a blocked run) is never downgraded.
//!
//! Probe adds no candidates and never writes into the project, except what the
//! project's own build command writes when `--build` is given.
//!
//! # Modules
//!
//! * `scan`: the file walk, runtime detection, declared versions, test runners and
//!   libraries with their harness flags;
//! * `ffi`: foreign-function boundaries (a JNI library loaded by JVM sources and the native
//!   code that exports it), written to the report's `boundaries`;
//! * `registry`: the backend registry (binary names, install hints) and tool lookup on
//!   PATH and in the tools directory;
//! * `privilege`: uid, ptrace scope, container hints, macOS SIP;
//! * `project_copy`: the file list and symlink rule shared by the build copy and the harness's
//!   scratch copy;
//! * `build`: the per-runtime build command and its timeout handling;
//! * `exec`: child processes with a timeout.

mod build;
pub mod dotnet_toolchain;
mod exec;
mod ffi;
pub mod go_toolchain;
pub mod known_leaks;
mod manifests;
mod privilege;
pub mod project_copy;
mod registry;
mod scan;
mod tier3;

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use dla_core::{
    CoverageManifest, Refusal,
    coverage::{BackendCoverage, BackendStatus},
    error::Error,
    evidence::{CoverageStatus, EvidenceCoverage, EvidenceKind},
    fsutil::{to_pretty_json, write_atomic},
    probe::{BuildProbe, BuildStatus, ProbeReport, ToolVersion},
    runtime::Runtime,
    toolctx::{EvidenceSpec, StageOutcome, ToolCtx},
};
use serde_json::json;

pub use registry::{
    BACKENDS, Backend, DOTNET_TOOLS_HINT, DotnetTools, resolve_dotnet_tools,
    resolve_dotnet_tools_in,
};
pub use tier3::native_worker;

/// Schema version of `probe.json`.
const PROBE_SCHEMA_VERSION: u32 = 1;

/// Options of `dla probe`.
#[derive(Debug, Clone)]
pub struct ProbeOptions {
    /// `--build`: also run each detected runtime's build command. Requires consent tier
    /// 1 (`ctx.require_tier(1, ..)`, whose fix is `dla consent --tiers 1-4`); without
    /// it the call refuses and writes nothing.
    pub build: bool,
    /// Time allowed for each build command.
    pub build_timeout: Duration,
    /// Time allowed for each version query.
    pub tool_timeout: Duration,
    /// Restrict detection, tool queries and builds to this runtime. The CLI sets it in
    /// worker mode (a worker's name is its runtime's name).
    pub runtime: Option<Runtime>,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        Self {
            build: false,
            build_timeout: Duration::from_secs(300),
            tool_timeout: Duration::from_secs(15),
            runtime: None,
        }
    }
}

/// Probes the project at `ctx.project`.
///
/// Detects runtimes from build files and sources, reads toolchain versions (each with a
/// timeout; failures are recorded, never fatal), finds every registry backend on PATH
/// or in the tools directories (`ctx.tools_search()`), collects privilege facts, test runners and the library
/// harness flags, and optionally builds. Writes the files listed in the crate docs and
/// returns the evidence ID in [`StageOutcome::evidence`] and a summary
/// (runtimes, tools found/missing, build results) in [`StageOutcome::summary`].
///
/// Returns a [`Refusal`] when `opts.build` is set without consent tier 1.
pub fn run(ctx: &ToolCtx, opts: &ProbeOptions) -> Result<StageOutcome, Refusal> {
    let path_var = std::env::var_os("PATH");
    run_with(ctx, opts, &ctx.tools_search(), path_var.as_deref())
}

/// [`run`] with the tools directory and PATH given explicitly.
pub fn run_with(
    ctx: &ToolCtx,
    opts: &ProbeOptions,
    tools_dirs: &[PathBuf],
    path_var: Option<&std::ffi::OsStr>,
) -> Result<StageOutcome, Refusal> {
    if opts.build {
        ctx.require_time("dla probe --build")?;
        ctx.require_tier(1, "dla probe --build")?;
    }
    let stage = ctx.stage_dir("probe")?;
    let tmp = ctx.tmp_dir()?;
    let defaults = ctx.static_scope()?.defaults;
    let tree = scan::Tree::walk_with(&ctx.project, &defaults);
    let mut detected = scan::detect(&tree);
    let left_out = tree.left_out_for(&detected);
    if let Some(rt) = opts.runtime {
        detected.retain(|d| d.probe.runtime == rt);
    }
    let runtimes: Vec<Runtime> = detected.iter().map(|d| d.probe.runtime).collect();

    for d in &mut detected {
        d.probe.toolchain = toolchain(d, opts.tool_timeout);
    }
    let tools = registry::probe_tools(&runtimes, tools_dirs, path_var, opts.tool_timeout);
    let found = scan::find_runners_and_libraries(&tree, &runtimes);
    let privilege = privilege::collect(opts.tool_timeout);
    let (known_leaks, known_leaks_note) = known_leak_verdicts(ctx, &tree, &detected);
    let builds: Vec<BuildProbe> = if opts.build {
        detected
            .iter()
            .map(|d| build::run_one(&tree, d, &tmp, opts.build_timeout))
            .collect()
    } else {
        Vec::new()
    };

    let report = ProbeReport {
        schema_version: PROBE_SCHEMA_VERSION,
        project: dla_core::paths::to_slash(&ctx.project),
        runtimes: detected.iter().map(|d| d.probe.clone()).collect(),
        tools,
        privilege,
        test_runners: found.test_runners,
        libraries: found.libraries,
        builds,
        boundaries: ffi::detect(&tree),
        go: runtimes
            .contains(&Runtime::Go)
            .then(|| go_toolchain::probe(&ctx.project, opts.tool_timeout)),
        dotnet: runtimes.contains(&Runtime::Dotnet).then(|| {
            dotnet_toolchain::probe(
                &ctx.project,
                tree.files.iter().any(|f| f.ends_with(".slnx")),
                tools_dirs,
                path_var,
                opts.tool_timeout,
            )
        }),
        known_leaks,
        left_out,
    };

    let report_name = report_file(ctx.worker.as_deref());
    let raw_path = stage.join(&report_name);
    write_atomic(&raw_path, to_pretty_json(&report).as_bytes()).map_err(|e| e.to_refusal())?;

    let summary = summarize(&report);
    let mut ledger = ctx.ledger()?;
    let mut spec = EvidenceSpec::new(
        EvidenceKind::Probe,
        "dla-probe",
        env!("CARGO_PKG_VERSION"),
        bounded(summary.evidence_result.clone(), &summary.counts),
    );
    spec.raw = Some(format!("probe/{report_name}"));
    spec.coverage = EvidenceCoverage {
        status: if tree.truncated {
            CoverageStatus::Partial
        } else {
            CoverageStatus::Complete
        },
        examined: Some(tree.files.len() as u64),
        total: None,
    };
    if tree.truncated {
        spec.limitations
            .push("the file walk stopped at its file limit".to_owned());
    }
    if let Some(note) = known_leaks_note {
        spec.limitations.push(note);
    }
    let evidence = ctx.add_evidence(&mut ledger, spec)?;

    record_coverage(ctx, &report, tools_dirs)?;

    Ok(StageOutcome {
        evidence: vec![evidence.to_string()],
        candidates: 0,
        skipped_duplicates: 0,
        artifacts: vec![ctx.pointer(&format!("probe/{report_name}"))],
        summary: summary.cli,
    })
}

/// Checks `data/known-leaks.toml` against the project. A missing data directory or file
/// gives no verdicts (the ablation removes the file); an invalid file gives none and a
/// note for the evidence limitations.
fn known_leak_verdicts(
    ctx: &ToolCtx,
    tree: &scan::Tree,
    detected: &[scan::Detected],
) -> (Vec<dla_core::probe::KnownLeakVerdict>, Option<String>) {
    let (verdicts, note) = match ctx.data_files_dir() {
        Err(_) => (Vec::new(), None),
        Ok(dir) => match known_leaks::load(&dir) {
            Ok(Some(file)) => (known_leaks::evaluate(tree, detected, &file), None),
            Ok(None) => (Vec::new(), None),
            Err(e) => (Vec::new(), Some(format!("known leaks not checked: {e}"))),
        },
    };
    // Runtimes without entries (dotnet) are said to have none, whether or not the data
    // file was read.
    let note = match (note, known_leaks::no_entries_note(detected)) {
        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
        (a, b) => a.or(b),
    };
    (verdicts, note)
}

/// The known-leak IDs that hold or may hold, for the bounded summaries.
fn known_leak_ids(r: &ProbeReport) -> serde_json::Value {
    use dla_core::probe::Verdict;
    let ids = |v: Verdict| -> Vec<&str> {
        r.known_leaks
            .iter()
            .filter(|k| k.verdict == v)
            .map(|k| k.id.as_str())
            .collect()
    };
    json!({"true": ids(Verdict::True), "maybe": ids(Verdict::Maybe)})
}

/// Pieces of the summaries derived from a report.
struct Summary {
    evidence_result: serde_json::Value,
    counts: serde_json::Value,
    cli: serde_json::Value,
}

fn summarize(r: &ProbeReport) -> Summary {
    let runtimes: Vec<&str> = r.runtimes.iter().map(|x| x.runtime.as_str()).collect();
    let present: Vec<String> = r
        .tools
        .iter()
        .filter(|t| t.available && t.name != "dla")
        .map(|t| format!("{}:{}", t.runtime.as_str(), t.name))
        .collect();
    let missing: Vec<String> = r
        .tools
        .iter()
        // Sonar is server-only (a blocked row), not a tool to install.
        .filter(|t| !t.available && t.name != "sonar")
        .map(|t| format!("{}:{}", t.runtime.as_str(), t.name))
        .collect();
    let builds: serde_json::Map<String, serde_json::Value> = r
        .builds
        .iter()
        .map(|b| (b.runtime.as_str().to_owned(), json!(b.status.as_str())))
        .collect();
    let runners: Vec<&str> = r.test_runners.iter().map(|t| t.name.as_str()).collect();
    let libs: Vec<&str> = r.libraries.iter().map(|l| l.library.as_str()).collect();
    let flags: usize = r.libraries.iter().map(|l| l.harness_flags.len()).sum();
    let left_out = left_out_lines(r);
    let mut evidence_result = json!({
        "runtimes": runtimes,
        "tools_found": present,
        "tools_missing": missing,
        "test_runners": runners,
        "libraries": libs,
        "builds": builds,
        "root": r.privilege.root,
        "ptrace_scope": r.privilege.ptrace_scope,
        "go": go_summary(r),
        "known_leaks": known_leak_ids(r),
    });
    if r.dotnet.is_some() {
        evidence_result["dotnet"] = dotnet_summary(r);
    }
    if !left_out.is_empty() {
        evidence_result["left_out"] = json!(left_out);
    }
    let counts = json!({
        "runtimes": runtimes,
        "tools_found": present.len(),
        "tools_missing": missing.len(),
        "test_runners": runners.len(),
        "libraries": libs.len(),
        "builds": builds,
        "known_leaks": r.known_leaks.iter().filter(|k| k.verdict != dla_core::probe::Verdict::False).count(),
    });
    let mut cli = json!({
        "runtimes": runtimes,
        "tools_found": present,
        "tools_missing": missing,
        "test_runners": runners,
        "libraries": libs,
        "harness_flags": flags,
        "builds": builds,
        "go": go_summary(r),
        "known_leaks": known_leak_ids(r),
        "boundaries": r.boundaries.iter().map(|b| format!("{}:{}", b.kind, b.library.as_deref().unwrap_or("?"))).collect::<Vec<_>>(),
        "privilege": {
            "root": r.privilege.root,
            "ptrace_scope": r.privilege.ptrace_scope,
            "container": !r.privilege.container.is_empty(),
        },
    });
    if r.dotnet.is_some() {
        cli["dotnet"] = dotnet_summary(r);
    }
    if !left_out.is_empty() {
        cli["left_out"] = json!(left_out);
        cli["left_out_note"] = json!(LEFT_OUT_NOTE);
    }
    Summary {
        evidence_result,
        counts,
        cli,
    }
}

/// What the probe tells a reader about the paths it left out.
pub const LEFT_OUT_NOTE: &str = "vendored directories and generated files are not analysed by default; dla run init --include <path> brings a path back";

/// The left-out lines of a report, at most 20 (the rest counted in a last line).
fn left_out_lines(r: &ProbeReport) -> Vec<String> {
    let mut lines = r.left_out.lines();
    if lines.len() > 20 {
        let more = lines.len() - 19;
        lines.truncate(19);
        lines.push(format!("... and {more} more (see probe.json)"));
    }
    lines
}

/// The Go toolchain facts as a small JSON object (`null` for a project with no Go).
fn go_summary(r: &ProbeReport) -> serde_json::Value {
    match &r.go {
        Some(g) => json!({
            "version": g.version,
            "goroutineleak": g.goroutineleak,
            "leak_toolchain": g.leak_toolchain,
        }),
        None => serde_json::Value::Null,
    }
}

/// The .NET toolchain facts as a small JSON object (`null` for a project with no C#).
fn dotnet_summary(r: &ProbeReport) -> serde_json::Value {
    match &r.dotnet {
        Some(d) => json!({
            "sdks": d.sdks,
            "runtimes": d.runtimes.len(),
            "global_json": d.global_json.as_ref().map(|g| json!({
                "sdk_version": g.sdk_version,
                "roll_forward": g.roll_forward,
                "resolves": g.resolves,
            })),
            "tools_missing": d.tools.iter().filter(|t| !t.available).map(|t| t.name.as_str()).collect::<Vec<_>>(),
            "notes": d.notes,
        }),
        None => serde_json::Value::Null,
    }
}

/// `full` when it fits the evidence size limit, else the compact `counts` form.
fn bounded(full: serde_json::Value, counts: &serde_json::Value) -> serde_json::Value {
    let limit = dla_core::MAX_RESULT_BYTES - 200;
    if full.to_string().len() <= limit {
        full
    } else if counts.to_string().len() <= limit {
        counts.clone()
    } else {
        json!({"note": "summary too large; see probe.json"})
    }
}

/// The `sonar` row's reason before a sweep adds the backends that ran.
const SONAR_REASON: &str = "server-only: S5164 and S2095 are evaluated on a SonarQube or SonarCloud server, which DLA does not query";

fn record_coverage(ctx: &ToolCtx, r: &ProbeReport, tools_dirs: &[PathBuf]) -> Result<(), Refusal> {
    CoverageManifest::update(&ctx.run_dir, |m| {
        m.left_out = r.left_out.clone();
        for t in &r.tools {
            // The built-in rules are always available; their row says that a sweep ran
            // (the stage gate reads it), so only `dla sweep` writes it.
            if t.name == "dla" {
                continue;
            }
            let key = t.runtime.as_str();
            let keep = m
                .workers
                .get(key)
                .and_then(|w| w.backends.get(&t.name))
                .is_some_and(|b| match b.status {
                    BackendStatus::Blocked => true,
                    BackendStatus::Ran => b.enumerated > 0 || b.dispositioned > 0,
                    BackendStatus::Missing => false,
                });
            if keep {
                continue;
            }
            let cov = if t.available {
                BackendCoverage::ran(t.version.clone(), 0)
            } else if t.name == "sonar" {
                // Not a gap an install can close: the sweep writes the same row, naming the
                // offline backends that ran.
                BackendCoverage::blocked(SONAR_REASON)
            } else {
                let note = BACKENDS
                    .iter()
                    .find(|b| b.name == t.name)
                    .map_or("", |b| b.hint_note);
                let mut reason = "not found on PATH or in the tools directory".to_owned();
                if !note.is_empty() {
                    reason.push_str("; ");
                    reason.push_str(note);
                }
                BackendCoverage::missing(reason, t.install_hint.clone().unwrap_or_default())
            };
            // A tool that is still not there keeps the row of the install that failed: the probe
            // cannot say more than "not installed", and the gate reads the failure.
            if cov.status == BackendStatus::Missing && has_failed_install(m, key, &t.name) {
                continue;
            }
            m.set_backend(key, &t.name, cov);
        }
        for rt in &r.runtimes {
            m.worker_mut(rt.runtime.as_str());
        }
        let found: Vec<Runtime> = r.runtimes.iter().map(|rt| rt.runtime).collect();
        tier3::note(m, &found);
        // The goroutineleak profile is decided from the toolchain version, not from PATH.
        if let Some(g) = &r.go {
            let keep = m
                .workers
                .get("go")
                .and_then(|w| w.backends.get("goroutineleak"))
                .is_some_and(|b| b.status == BackendStatus::Ran && b.enumerated > 0);
            let cov = go_leak_coverage(g);
            if !keep
                && !(cov.status == BackendStatus::Missing
                    && has_failed_install(m, "go", "goroutineleak"))
            {
                m.set_backend("go", "goroutineleak", cov);
            }
        }
        // The .NET heap and allocation captures need the diagnostic tools and the helper
        // that `dla install dotnet-diagnostics` puts in the tools directory.
        if let Some(d) = &r.dotnet {
            let cov = dotnet_coverage(d, tools_dirs);
            if !(cov.status == BackendStatus::Missing
                && has_failed_install(m, "dotnet", DOTNET_BACKEND))
            {
                m.set_backend("dotnet", DOTNET_BACKEND, cov);
            }
        }
    })
    .map_err(|e: Error| e.to_refusal())?;
    Ok(())
}

/// Whether the row of `backend` in worker `key` records a failed `dla install`.
fn has_failed_install(m: &CoverageManifest, key: &str, backend: &str) -> bool {
    m.workers
        .get(key)
        .and_then(|w| w.backends.get(backend))
        .is_some_and(|b| b.install_failure().is_some())
}

/// The install target and coverage row name of the .NET diagnostic tools.
pub const DOTNET_BACKEND: &str = "dotnet-diagnostics";

/// The diagnostic tools the .NET heap and allocation captures run.
const DOTNET_CAPTURE_TOOLS: [&str; 2] = ["dotnet-gcdump", "dotnet-dump"];

/// The coverage row of the .NET diagnostic tools: `ran` when the capture tools and the
/// helper assembly are installed, else `missing` with the install command.
pub fn dotnet_coverage(
    d: &dla_core::probe::DotnetProbe,
    tools_dirs: &[PathBuf],
) -> BackendCoverage {
    let mut absent: Vec<String> = d
        .tools
        .iter()
        .filter(|t| !t.available && DOTNET_CAPTURE_TOOLS.contains(&t.name.as_str()))
        .map(|t| t.name.clone())
        .collect();
    let helper = tools_dirs
        .iter()
        .any(|t| t.join("dotnet/helper/DlaDotnetTools.dll").is_file());
    if !helper {
        absent.push("the DLA .NET helper".to_owned());
    }
    if absent.is_empty() {
        BackendCoverage::ran(None, 0)
    } else {
        BackendCoverage::missing(
            format!("not installed: {}", absent.join(", ")),
            DOTNET_TOOLS_HINT,
        )
    }
}

/// The coverage row of the goroutineleak profile for a probed toolchain.
pub fn go_leak_coverage(g: &dla_core::probe::GoProbe) -> BackendCoverage {
    match g.goroutineleak.as_str() {
        "missing" => BackendCoverage::missing(
            format!(
                "the goroutineleak profile needs Go 1.27 or newer ({} here)",
                g.version.as_deref().unwrap_or("no go command found")
            ),
            g.install_hint
                .clone()
                .unwrap_or_else(|| go_toolchain::INSTALL_HINT.to_owned()),
        ),
        _ => BackendCoverage::ran(g.version.clone(), 0),
    }
}

/// Toolchain versions for one detected runtime, queried in parallel.
fn toolchain(d: &scan::Detected, timeout: Duration) -> Vec<ToolVersion> {
    let has_file = |name: &str| {
        d.build_files
            .iter()
            .any(|f| f.rsplit('/').next() == Some(name))
    };
    let mut q: Vec<(&str, &[&str], &str)> = Vec::new();
    match d.probe.runtime {
        Runtime::Jvm => {
            q.push(("java", &["-version"], ""));
            q.push(("javac", &["-version"], ""));
            if d.has_kotlin {
                q.push(("kotlinc", &["-version"], ""));
            }
            if has_file("pom.xml") {
                q.push(("mvn", &["--version"], ""));
            }
            if d.build_files.iter().any(|f| f.contains("gradle")) {
                q.push(("gradle", &["--version"], "Gradle"));
            }
        }
        Runtime::Go => q.push(("go", &["version"], "")),
        Runtime::Rust => {
            q.push(("rustc", &["--version"], ""));
            q.push(("cargo", &["--version"], ""));
        }
        Runtime::Node => {
            q.push(("node", &["--version"], ""));
            if has_file("package.json") {
                q.push(("npm", &["--version"], ""));
            }
        }
        Runtime::Python => q.push((build::python_program(), &["--version"], "")),
        Runtime::Dotnet => q.push(("dotnet", &["--version"], "")),
        Runtime::Native => {
            q.push(("cc", &["--version"], ""));
            if d.build_files.iter().any(|f| f.ends_with("akefile")) {
                q.push(("make", &["--version"], ""));
            }
        }
    }
    let path_var: Option<OsString> = std::env::var_os("PATH");
    let results: Vec<ToolVersion> = std::thread::scope(|s| {
        let hs: Vec<_> = q
            .iter()
            .map(|(name, args, prefix)| {
                let pv = path_var.as_deref();
                s.spawn(move || tool_version(name, args, prefix, pv, timeout))
            })
            .collect();
        hs.into_iter()
            .zip(&q)
            .map(|(h, (name, _, _))| {
                h.join().unwrap_or(ToolVersion {
                    name: (*name).to_owned(),
                    version: None,
                    error: Some("version query panicked".into()),
                })
            })
            .collect()
    });
    results
}

fn tool_version(
    name: &str,
    args: &[&str],
    line_prefix: &str,
    path_var: Option<&std::ffi::OsStr>,
    timeout: Duration,
) -> ToolVersion {
    let fail = |e: &str| ToolVersion {
        name: name.to_owned(),
        version: None,
        error: Some(e.to_owned()),
    };
    let Some(found) = registry::locate(name, &[], path_var) else {
        return fail("not found on PATH");
    };
    let o = exec::run(&found.path, args, None, &[], timeout);
    if let Some(e) = o.spawn_error {
        return fail(&format!("could not start: {e}"));
    }
    if o.timed_out {
        return fail("timed out");
    }
    let text = if line_prefix.is_empty() {
        o.text.clone()
    } else {
        o.text
            .lines()
            .filter(|l| l.starts_with(line_prefix))
            .collect::<Vec<_>>()
            .join("\n")
    };
    // `dotnet --version` fails with code 155 when global.json pins an SDK that is not
    // installed, and prints an error text: that is no version (the dotnet probe says why).
    let usable = o.success || (!text.is_empty() && name != "dotnet");
    match registry::version_line(&text) {
        Some(v) if usable => ToolVersion {
            name: name.to_owned(),
            version: Some(v),
            error: None,
        },
        _ => fail(&format!("exited with {:?}", o.code)),
    }
}

/// File name of the probe report under `probe/`: `probe.json` for the core (it is run-level
/// and read by `dla ledger merge` and `dla run dispatch`), `<worker>.json` in worker mode,
/// so a worker's probe (restricted to its runtime) never replaces the core's.
pub fn report_file(worker: Option<&str>) -> String {
    worker.map_or_else(|| "probe.json".to_owned(), |w| format!("{w}.json"))
}

/// The path of `probe.json` under a run directory.
pub fn report_path(run_dir: &Path) -> PathBuf {
    run_dir.join("probe").join("probe.json")
}

/// The probe report a stage of `worker` reads: its own `probe/<worker>.json` when it
/// ran one, else the core's `probe/probe.json`.
pub fn report_path_for(run_dir: &Path, worker: Option<&str>) -> PathBuf {
    if let Some(w) = worker {
        let own = run_dir.join("probe").join(report_file(Some(w)));
        if own.is_file() {
            return own;
        }
    }
    report_path(run_dir)
}

/// Reads `probe.json` of a run, when present (used by later stages to see build
/// failures).
pub fn load_report(run_dir: &Path) -> Option<ProbeReport> {
    let text = std::fs::read_to_string(report_path(run_dir)).ok()?;
    serde_json::from_str(&text).ok()
}

/// True when the run's probe recorded a failed or timed-out build for `rt`.
pub fn build_failed(report: &ProbeReport, rt: Runtime) -> bool {
    report
        .builds
        .iter()
        .any(|b| b.runtime == rt && matches!(b.status, BuildStatus::Failed | BuildStatus::Timeout))
}

// Unix only: the tests stand in for tools with `#!/bin/sh` scripts made executable by
// mode bits, which Windows has no equivalent for.
#[cfg(all(test, unix))]
mod tests;
