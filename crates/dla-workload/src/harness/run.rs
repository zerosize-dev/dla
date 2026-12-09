//! `dla harness run` and the point runner `dla alloc-test` reuses (spec 4.3).
//!
//! # Flow
//!
//! 1. [`run_points`] needs consent tier 1, builds the harness once (the build marker
//!    `.built` in the harness directory stops a second build), then measures:
//!    * command mode: one process per point `k = 1..=warmup+iterations+extra` with
//!      `n = step * k`, key mode `native`;
//!    * driver mode: one process per key mode whose checkpoint records are the points.
//! 2. Every measured process is registered in `state.json`, sampled with
//!    [`dla_sample::os::Sampler`] (process tree, 100 ms) and killed with its process group
//!    at `timeout_secs`.
//! 3. [`super::dumps`] chooses the measured process's record, [`super::symbolize`] maps
//!    allocator sites to source lines, [`super::build`] writes one series per key mode and
//!    [`super::cover`] records iterations and exercised entry points.
//! 4. [`run`] adds the `workload` evidence (authority test) naming the harness.
//! 5. [`run`] writes `harness/H<n>/attempt.json` ([`dla_core::harness::HarnessAttempt`]) on every path
//!    once the manifest has loaded, whether the run succeeded, was cut short or failed, and
//!    also when SIGINT or SIGTERM stops it (reason `interrupted`). A panic or SIGKILL writes
//!    nothing. It is not sealed and not in the ledger; the final gate reads it to tell a
//!    harness that was tried from one never run (`hooks_unfilled` and `interrupted` are not
//!    a try).
//!
//! # A driver that does not exit
//!
//! A driver writes one checkpoint row per planned round. While its process runs, the runner
//! counts those rows ([`finish`]). Once all are written, the series is complete: the process is
//! given an exit grace (three times the time to that point, 10 to 120 s, at least 60 s with a
//! capture or the allocator shim; `DLA_EXIT_GRACE_SECS` sets it, the timeout is never moved by
//! it) that any new row other than a tick, or any file written under the point's output
//! directory, restarts. Then the process group is stopped and the limitation says "all N rounds
//! were written; the process did not exit after S s", the label goes into `hung_at_exit`, and no
//! coverage process is run. A run cut before its last checkpoint keeps the "did not finish"
//! wording. Before any stop on Unix (this one or the timeout) the runtime is asked for a stack
//! (Go and the JVM: SIGQUIT; the Python agent: SIGQUIT with `faulthandler`; the Node agent: a
//! report on SIGUSR2 into `DLA_STACK_FILE`), for at most 3 s; Rust, native and Windows runs are
//! not asked and the limitation says so. The log is opened empty and written through append
//! handles only, so the runner's `dla:` marker lines and the process's own lines keep their order.
//!
//! # A capture run's time limit and a series ended on purpose
//!
//! A capture driver gets `DLA_TIME_LIMIT_SECS` lowered by what the capture of its last checkpoint
//! may take ([`limit::Plan::driver_loop_secs`]); a Python capture run (driver or test loop) also
//! gets `DLA_KILL_AT`, the epoch second of the kill (spawn plus the final timeout, the exit grace
//! never added). The tool never cuts `DLA_ROUNDS`. The Python agent measures its checkpoints and
//! may make one the last (its row carries `series_end`): the runner words that as "stopped its
//! series at round K of N on purpose", never as a cut, lists the label in `stopped_early`, and the
//! finish line counts the row as the last planned one. A capture run's wall time is not pushed
//! into the plain pace.
//!
//! # Environment of a measured process
//!
//! The manifest's `run.env` is merged over the inherited environment (`JAVA_TOOL_OPTIONS`
//! and `NODE_OPTIONS` appended with a space; `PYTHONPATH`, `LD_PRELOAD` and
//! `DYLD_INSERT_LIBRARIES` prepended with the path separator), then `DLA_HARNESS_OUT`,
//! `DLA_HARNESS_PROBES`, `DLA_PROJECT`, `DLA_SOURCE_ROOT` (Python: the project the scratch copy was made from), `DLA_PROJECT_PACKAGES` (JVM: the packages the scratch
//! copy's sources declare), `DLA_ITER`, `DLA_TICK_MS`, `DLA_PURGE` (last point
//! only, command mode) and, in driver mode, `DLA_KEY_MODE`, `DLA_STEP`, `DLA_WARMUP`,
//! `DLA_ROUNDS` (the measured rounds: `iterations + extra`), `DLA_REPEAT` are set. Tokens
//! `{n}`, `{label}`, `{mode}`, `{out}` and `{cov}` in argv and env values are replaced.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs::{self, File},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use dla_core::{
    Refusal,
    error::Error,
    evidence::{Authority, CoverageStatus, EvidenceCoverage, EvidenceKind},
    harness::{
        AttemptOutcome, CaptureFile, CommandSpec, DumpCoverage, HarnessAttempt, HarnessManifest,
        HarnessMode,
    },
    series::{Axis, KeyMode, SeriesSourceKind},
    state::{ProcessKind, ProcessRecord, RunState, now_utc},
    toolctx::{EvidenceSpec, StageOutcome, ToolCtx},
};
use dla_sample::os::{self, OsSample, Sampler, SamplerConfig, SamplerOutput};
use regex::Regex;
use serde_json::{Value, json};

mod finish;
mod goleak;
mod tool;
mod vgdb;

use super::{
    AGENT, COV, DRIVER, LOGS, OUT, PROBES,
    build::{PointInput, SeriesParams, build_series},
    capture::{self, AgentNotes, CaptureSet, NativeTool},
    cover::{self, CoverageOutcome},
    cover_cache::{self, Cached, LongerPlan},
    dump_plan,
    dumps::{self, DumpFile, Rec},
    harness_dir, keep, limit, lines,
    pace::{self, Pace},
    pymemray, scratch,
    symbolize::{Sites, symbolize},
};

/// Default per-process timeout when the manifest has none.
const DEFAULT_TIMEOUT_SECS: u64 = 300;
/// Timeout of the build step.
const BUILD_TIMEOUT_SECS: u64 = 600;
/// OS sampling interval.
const SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
/// Default size of the repeated key space of a driver.
const DEFAULT_REPEAT: u64 = 64;
/// File in the harness directory recording the build that was done.
pub const BUILD_MARKER: &str = ".built";
/// Detector hits kept.
const MAX_DETECTORS: usize = 50;
/// Deleted capture sets the run's summary lists (the rest is counted).
const PRUNED_LISTED: usize = 3;

/// Options of one harness execution.
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Key modes to run; empty means the manifest's `key_modes`.
    pub modes: Vec<KeyMode>,
    /// Post-warm-up points, overriding the manifest.
    pub iterations: Option<u32>,
    /// Extra points after the post-warm-up points (alloc-test plateau window).
    pub extra: u32,
    /// Purge applied at the last point (`DLA_PURGE`).
    pub purge: Option<String>,
    /// Source kind written into the series (`harness` or `alloc-test`).
    pub source_kind: SeriesSourceKind,
    /// Command mode only: the first point `k` to run (1 = all). `dla alloc-test` runs
    /// only the extra points after a complete harness series and joins the two.
    pub first_point: u32,
    /// Per-process timeout in seconds, overriding the manifest.
    pub timeout_secs: Option<u64>,
    /// Raw captures of the JVM agent (`--capture`); empty means none.
    pub capture: CaptureSet,
    /// Heap dumps a driver takes and command-mode points that take heavy captures
    /// (default [`capture::DEFAULT_DUMPS`]).
    pub capture_dumps: Option<u32>,
    /// Run the points under this tool instead of measuring them (`--tool`): no series is
    /// written, the tool's output is.
    pub tool: Option<NativeTool>,
    /// `(x, seconds)` pairs to estimate the run's duration from when the harness has no
    /// series of its own (a clone made by `dla intervene` borrows its control's).
    pub pace_seed: Vec<(f64, f64)>,
    /// A test-loop harness only: the static field whose growth is attributed to the test class
    /// that fed it, and the finding it belongs to. The loop writes its per-class figures to
    /// `harness/<H>/attribution-<F>.json` ([`dla_core::testloop::attribution_path`]).
    pub attribute: Option<Attribution>,
    /// Python: lines (`file:line`) whose executions the agent counts besides the sites of the
    /// harness's targets (`DLA_LINES`): the site of the finding an alloc-test is about.
    pub lines: Vec<String>,
    /// Take the coverage processes of a Go or Rust driver again even when a cached profile of
    /// the same driver, step and key mode exists.
    pub no_cover_cache: bool,
}

/// The holder a test loop attributes to its test classes (`dla alloc-test <H> --finding <F>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribution {
    /// The finding the holder belongs to.
    pub finding: String,
    /// The holder's class, as its probe spells it.
    pub class: String,
    /// The holder's static field.
    pub field: String,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            modes: Vec::new(),
            iterations: None,
            extra: 0,
            purge: None,
            source_kind: SeriesSourceKind::Harness,
            first_point: 1,
            timeout_secs: None,
            capture: CaptureSet::default(),
            capture_dumps: None,
            tool: None,
            pace_seed: Vec::new(),
            attribute: None,
            lines: Vec::new(),
            no_cover_cache: false,
        }
    }
}

/// A native allocation site tied to the managed method that calls into it.
#[derive(Debug, Clone, PartialEq)]
pub struct FfiSite {
    /// `native/src/lib.rs:40`.
    pub site: String,
    /// The exported symbol the site is in (`Java_shop_codec_Native_open`).
    pub export: String,
    /// The managed method (`shop.codec.Native.open`).
    pub managed: String,
    /// Where that method is declared (`kotlin/shop/Native.kt:7`).
    pub declared_at: Option<String>,
    /// Live bytes at the site in the last point.
    pub live_bytes: f64,
}

/// The sites of the last point that sit in a JNI export of the manifest's boundary, largest
/// first.
fn ffi_sites(manifest: &HarnessManifest, points: &[PointInput]) -> Vec<FfiSite> {
    let (Some(ffi), Some(sites)) = (
        manifest.ffi.as_ref(),
        points.iter().rev().find_map(|p| p.sites.as_ref()),
    ) else {
        return Vec::new();
    };
    let mut out: Vec<FfiSite> = sites
        .functions
        .iter()
        .filter_map(|(site, func)| {
            let m = ffi.methods.iter().find(|m| m.export == *func)?;
            Some(FfiSite {
                site: site.clone(),
                export: m.export.clone(),
                managed: m.managed.clone(),
                declared_at: m.declared_at.clone(),
                live_bytes: sites.by_site.get(site).map_or(0.0, |t| t.bytes),
            })
        })
        .collect();
    out.sort_by(|a, b| b.live_bytes.total_cmp(&a.live_bytes));
    out
}

/// What one execution produced.
#[derive(Debug, Clone, Default)]
pub struct RunOutput {
    /// Series IDs written, one per key mode, in mode order.
    pub series: Vec<String>,
    /// Points per series (warm-up included).
    pub points: u32,
    /// Measured processes started.
    pub processes: u32,
    /// Library detector hits (`{lib, text, site}`).
    pub detectors: Vec<Value>,
    /// Missing named tools and other gaps.
    pub gaps: Vec<String>,
    /// What this execution could not see.
    pub limitations: Vec<String>,
    /// The names of the probe columns (`probe:<path>...`) the series of this execution have.
    pub probe_columns: Vec<String>,
    /// Run-relative log paths.
    pub logs: Vec<String>,
    /// Key modes run, in order.
    pub modes: Vec<KeyMode>,
    /// Smallest and largest `x` of the points kept.
    pub x_range: Option<(f64, f64)>,
    /// Exit codes of the measured processes by label (`None`: killed or no code).
    pub exits: Vec<(String, Option<i32>)>,
    /// Post-warm-up units measured (post-warm-up points times step).
    pub units: u64,
    /// Files `--capture` or `--tool` left in the harness `out/` directory.
    pub captures: Vec<CaptureFile>,
    /// Capture sets of other harnesses deleted by this run to stay under the size limit
    /// (before the run to make room, after it to keep the total under `DLA_CAPTURE_KEEP_MB`).
    pub pruned_captures: Vec<keep::Pruned>,
    /// The tool the points ran under, when `--tool` was given.
    pub tool: Option<NativeTool>,
    /// Native allocation sites in the JNI exports of the project (JVM harness with a
    /// native library).
    pub ffi_sites: Vec<FfiSite>,
    /// Why the run stopped before its plan, when it did: the run deadline cut a point
    /// or kept later points from starting. The series it wrote is partial and never
    /// refutes anything.
    pub partial: Vec<String>,
    /// The dependency variables (`PYTHONPATH`...) the run's processes used, as the run
    /// record keeps them: this environment's values, and the ones taken from the last run.
    pub dependency_env: BTreeMap<String, String>,
    /// Of those, the names that were unset here and taken from the last run of the harness.
    pub env_reused: Vec<String>,
    /// What a test-loop process was given of the command's time (`DLA_COMMAND_SECS`).
    pub time_plan: Option<limit::Plan>,
    /// One sentence per process an earlier command of this harness left running that this
    /// command stopped (or could not stop).
    pub left_stopped: Vec<String>,
    /// Labels of the drivers that wrote all their rounds and did not exit: the series is
    /// complete, what holds the process is in the log.
    pub hung_at_exit: Vec<String>,
    /// Labels of the drivers that ended their series on purpose (the Python agent made a
    /// checkpoint the last one because the time before the kill would not hold more): the series
    /// is short, the retention record was taken, and the process was not killed for it.
    pub stopped_early: Vec<String>,
    /// The run asked for a capture the runtime writes.
    pub capture_run: bool,
    /// A series of this harness with enough points for the gate existed before this run.
    pub earlier_full_series: bool,
    /// The `dla summarize` commands that read this run's captures, most useful first.
    pub capture_commands: Vec<String>,
    /// The factor `m` of the dump-only processes of a short .NET series (their dumps were taken
    /// at `n = m * n_k`, see [`dump_plan`]); `None` when the dumps were taken in the measured runs.
    pub dump_scale: Option<u32>,
    /// The allocator-shim records of `--capture alloc` on a Rust harness
    /// (`out/p<k>-alloc/shim-dump.jsonl`): capture files too, counted in the run record.
    pub shim_dumps: Vec<ShimDumpFile>,
}

/// One `out/p<k>-alloc/shim-dump.jsonl` a Rust `--capture alloc` run wrote.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ShimDumpFile {
    /// Run-relative path.
    pub path: String,
    /// The measured point (`p3-alloc`).
    pub label: String,
    /// Size in bytes.
    pub bytes: u64,
}

fn failed(why: impl Into<String>, missing: impl Into<String>, fix: impl Into<String>) -> Refusal {
    Refusal::new("harness-failed", why, missing, fix)
}

/// The fix text of a harness whose every measured process failed. A JUnit repeat harness
/// (made by `--junit`) has no hooks: its failure is the project's tests failing in the
/// loop, so the text names the log tail and the usual cause, a service the tests need.
fn harness_failed_fix(manifest: &HarnessManifest, logs: &str) -> String {
    let id = &manifest.id;
    let rt = manifest.runtime.as_str();
    if manifest.is_pytest_loop() {
        return format!(
            "read the tail of the logs ({logs}); the pytest loop has no hooks to fill. The reason is the DLA-PYTEST line of the log. If the tests import the project from outside it, build or install the project in place (python3 -m pip install -e . , or python3 setup.py build_ext --inplace for extension modules) and run dla harness gen --lang python --pytest again (the scratch copy is made at generation); if they need a service that is not running (a database, a broker, a cache), start it and dla harness run {id}; if it cannot be started, record dla ledger resolve intake.workload --status unresolved --reason env_unavailable --remedy \"<what {id} needs>\" --runtime {rt} (that closes the queue of {rt} only). The other way on is a driver with hooks: dla harness gen --lang python --driver --next"
        );
    }
    if manifest.is_dotnet_loop() {
        return format!(
            "read the tail of the logs ({logs}); the .NET test loop has no hooks to fill. The reason is the DLA-DOTNET line of the log. If the tests need a service that is not running (a database, a broker, a cache), start it and dla harness run {id}; if it cannot be started, record dla ledger resolve intake.workload --status unresolved --reason env_unavailable --remedy \"<what {id} needs>\" --runtime {rt} (that closes the queue of {rt} only). The other way on is a driver with hooks: dla harness gen --lang dotnet --driver --next"
        );
    }
    if manifest
        .tools
        .iter()
        .any(|t| t == dla_core::harness::JUNIT_TOOL)
    {
        let fallback = if manifest.is_test_loop() {
            format!(". {}", driver_fallback(manifest))
        } else {
            String::new()
        };
        format!(
            "read the tail of the logs ({logs}); a JUnit repeat harness has no hooks to fill. If the tests need a service that is not running (a database, a broker, a cache), start it and dla harness run {id}; if it cannot be started, record dla ledger resolve intake.workload --status unresolved --reason env_unavailable --remedy \"<the service {id} needs>\" --runtime {rt} (that closes the queue of {rt} only){fallback}"
        )
    } else {
        format!("read the logs, fix the harness or its hooks, then dla harness run {id}")
    }
}

/// The reason line of a pytest loop that stopped: the first `DLA-PYTEST` line of its log that
/// is not an output block, a drop, a cut of the rounds or the summary.
fn pytest_reason(logs: &[(String, PathBuf)]) -> Option<String> {
    logs.iter().find_map(|(_, path)| {
        let text = fs::read_to_string(path).ok()?;
        text.lines()
            .find(|l| {
                l.starts_with("DLA-PYTEST ")
                    && !l.starts_with("DLA-PYTEST summary")
                    && !l.starts_with("DLA-PYTEST output of unit")
                    && !l.starts_with("DLA-PYTEST dropped test file")
                    && !l.starts_with("DLA-PYTEST the test loop cut its rounds")
                    && !l.starts_with("DLA-PYTEST the time limit is short for a capture")
            })
            .map(|l| clip(l, 600))
    })
}

/// The reason line of a .NET test loop that stopped: the first `DLA-DOTNET` line of its log
/// that is not the summary.
fn dotnet_reason(logs: &[(String, PathBuf)]) -> Option<String> {
    logs.iter().find_map(|(_, path)| {
        let text = fs::read_to_string(path).ok()?;
        text.lines()
            .find(|l| l.starts_with("DLA-DOTNET ") && !l.starts_with("DLA-DOTNET summary"))
            .map(|l| clip(l, 600))
    })
}

/// What to do for the targets of a test-loop harness that could not measure them (it did not
/// build, or every unit failed): a driver with hooks for the same targets. The queue stops
/// offering the harness, and its targets are not counted as measured. Empty for a harness
/// that declares no target.
fn driver_fallback(manifest: &HarnessManifest) -> String {
    use dla_core::harness::MAX_TARGETS;
    if manifest.targets.is_empty() {
        return String::new();
    }
    let probes: Vec<String> = manifest
        .targets
        .iter()
        .take(MAX_TARGETS)
        .map(|t| format!("--probe {t}"))
        .collect();
    let rest = manifest.targets.len().saturating_sub(MAX_TARGETS);
    format!(
        "The tests did not measure {} target(s), so they are not counted as measured and the queue no longer offers this harness: write a driver for them instead (hooks to fill): dla harness gen --lang {} --driver {}{}",
        manifest.targets.len(),
        manifest.runtime.as_str(),
        probes.join(" "),
        if rest > 0 {
            format!(
                "   (at most {MAX_TARGETS} targets a harness; the other {rest} follow with dla harness gen --lang {} --driver --next)",
                manifest.runtime.as_str()
            )
        } else {
            String::new()
        }
    )
}

fn io_refusal(path: &Path, e: std::io::Error) -> Refusal {
    Error::io(path, e).to_refusal()
}

// ---------------------------------------------------------------------------------------
// Environment and tokens

/// Replaces the tokens of a command in `s`.
fn subst(s: &str, tokens: &[(&str, String)]) -> String {
    let mut out = s.to_owned();
    for (k, v) in tokens {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

/// How a manifest env key combines with the inherited value.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Merge {
    Replace,
    Append(char),
    Prepend(char),
}

fn merge_rule(key: &str) -> Merge {
    let path_sep = if cfg!(windows) { ';' } else { ':' };
    match key {
        "JAVA_TOOL_OPTIONS" | "NODE_OPTIONS" | "GRADLE_OPTS" => Merge::Append(' '),
        "PYTHONPATH" => Merge::Prepend(path_sep),
        "LD_PRELOAD" | "DYLD_INSERT_LIBRARIES" | "LD_LIBRARY_PATH" | "DYLD_LIBRARY_PATH" => {
            Merge::Prepend(':')
        }
        _ => Merge::Replace,
    }
}

/// The environment variables to set for `spec_env`, merged over the inherited values
/// (and over earlier entries of the same key).
fn merged_env(spec_env: &[(String, String)], tokens: &[(&str, String)]) -> Vec<(String, String)> {
    let mut cur: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in spec_env {
        let v = subst(v, tokens);
        let old = cur
            .get(k)
            .cloned()
            .or_else(|| std::env::var(k).ok())
            .filter(|o| !o.is_empty());
        let new = match (merge_rule(k), old) {
            (Merge::Append(sep), Some(o)) => format!("{o}{sep}{v}"),
            (Merge::Prepend(sep), Some(o)) => format!("{v}{sep}{o}"),
            _ => v,
        };
        cur.insert(k.clone(), new);
    }
    cur.into_iter().collect()
}

// ---------------------------------------------------------------------------------------
// Dependency variables of the last run

/// `(name, value)` pairs of environment variables.
type EnvPairs = Vec<(String, String)>;

thread_local! {
    /// The harness and the dependency variables (`dla_core::harness::DEPENDENCY_ENV`) the
    /// last successful run of it used and this environment lacks: every process the run on
    /// this thread starts gets them.
    static ENV_REUSE: RefCell<Option<(String, EnvPairs)>> = const { RefCell::new(None) };
}

/// Holds [`ENV_REUSE`] for the length of one `run_points`.
struct EnvReuseGuard;

impl EnvReuseGuard {
    fn set(harness: &str, vars: EnvPairs) -> Self {
        ENV_REUSE.with(|r| *r.borrow_mut() = Some((harness.to_owned(), vars)));
        Self
    }
}

impl Drop for EnvReuseGuard {
    fn drop(&mut self) {
        ENV_REUSE.with(|r| *r.borrow_mut() = None);
    }
}

/// `env` with the reused dependency variables put in: a variable the spec sets too keeps its
/// own value and takes the reused one as the inherited value it merges with (as
/// [`merged_env`] does with a set one). Returns the variables that were put in, and the
/// harness they come from.
fn with_reused_env(env: &[(String, String)]) -> (EnvPairs, Option<(String, Vec<String>)>) {
    let Some((harness, vars)) = ENV_REUSE.with(|r| r.borrow().clone()) else {
        return (env.to_vec(), None);
    };
    if vars.is_empty() {
        return (env.to_vec(), None);
    }
    let mut out = env.to_vec();
    for (k, old) in &vars {
        match out.iter_mut().find(|(ek, _)| ek == k) {
            Some((_, cur)) => {
                if let Merge::Prepend(sep) | Merge::Append(sep) = merge_rule(k) {
                    let joined = match merge_rule(k) {
                        Merge::Append(_) => format!("{old}{sep}{cur}"),
                        _ => format!("{cur}{sep}{old}"),
                    };
                    *cur = joined;
                }
            }
            None => out.push((k.clone(), old.clone())),
        }
    }
    let names = vars.into_iter().map(|(k, _)| k).collect();
    (out, Some((harness, names)))
}

// ---------------------------------------------------------------------------------------
// Running one process

struct ExecSpec<'a> {
    argv: Vec<String>,
    cwd: PathBuf,
    env: Vec<(String, String)>,
    log: PathBuf,
    /// Standard error goes here instead of `log` (a command whose standard output is a
    /// report that must stay clean).
    stderr_log: Option<PathBuf>,
    timeout: Duration,
    sample: bool,
    command: &'a str,
    /// Ask the stopped process questions through `vgdb` (valgrind runs only).
    vgdb: Option<vgdb::VgdbPlan>,
    /// A driver process whose checkpoint count is fixed: stopped after an exit grace once all of
    /// them are written (see [`finish`]).
    finish: Option<finish::FinishLine>,
    /// The runtime of the process, to ask it for a stack before a kill; `None` sends nothing
    /// (builds, tools).
    runtime: Option<dla_core::runtime::Runtime>,
}

#[derive(Default)]
struct ExecResult {
    pid: Option<u32>,
    code: Option<i32>,
    timed_out: bool,
    wall_ms: u64,
    sampler: Option<SamplerOutput>,
    spawn_error: Option<String>,
    /// What the vgdb chain wrote, when one ran.
    vgdb: Option<vgdb::VgdbOutcome>,
    /// Set when the runner stopped the process because it did not exit after its last planned
    /// checkpoint (`timed_out` is then false and `code` is `None`).
    finish_stop: Option<FinishStop>,
    /// Milliseconds from the start to the planned checkpoint count, when the watch saw it.
    reached_ms: Option<u64>,
    /// The size of the last checkpoint the watch saw and the milliseconds to it.
    progress: Option<(f64, u64)>,
    /// What was asked of the process before a stop.
    stack: finish::StackAsk,
    /// The file a Node process writes its report to.
    stack_file: Option<PathBuf>,
}

/// A process stopped at the finish line.
struct FinishStop {
    grace_secs: u64,
}

impl ExecResult {
    /// Whether the runner killed the process (the timeout or the finish line).
    fn stopped(&self) -> bool {
        self.timed_out || self.finish_stop.is_some()
    }

    fn stack_clause(&self) -> String {
        finish::stack_clause(
            self.stack,
            self.stack_file.as_deref().filter(|p| p.is_file()),
        )
    }
}

/// Stops the process group of a running child: asks for a stack first (a signal, Unix only,
/// at most [`finish::STACK_WAIT`] to answer), says so in the log, then kills the group.
fn stop_with_stack(
    spec: &ExecSpec<'_>,
    child: &mut Child,
    pid: u32,
    res: &mut ExecResult,
    why: &str,
) {
    let plan = finish::stack_plan(cfg!(unix), spec.runtime);
    res.stack = plan;
    // Only the Sent line is written while the child lives (its stack output must follow it).
    // The other marker lines come after the stop: a child with a plain log handle could write
    // over them.
    if let finish::StackAsk::Sent(sig) = plan {
        finish::append_log(
            &spec.log,
            &format!("dla: {why}; asking for a stack with SIG{sig}"),
        );
        if !dla_core::proc::kill_group(pid, sig) {
            res.stack = finish::StackAsk::Unsupported("the signal could not be sent");
        } else {
            let until = Instant::now() + finish::STACK_WAIT;
            while Instant::now() < until && matches!(child.try_wait(), Ok(None)) {
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
    // The exit status of a stopped process is never read into `res.code`.
    kill_group(pid);
    let _ = child.kill();
    let _ = child.wait();
    // `res.stack`, not `plan`: a signal that could not be sent is said here too.
    if let finish::StackAsk::Unsupported(reason) = res.stack {
        finish::append_log(
            &spec.log,
            &format!("dla: {why}; no stack was asked: {reason}"),
        );
    }
    finish::append_log(&spec.log, "dla: stopped the process group");
}

/// Kills the process group of `pid` (`dla_core::proc`: `kill -s KILL -- -pgid`, or
/// `taskkill /T /F` on Windows).
fn kill_group(pid: u32) {
    let _ = dla_core::proc::kill_group(pid, "KILL");
}

/// Starts the process log empty and returns the handle the child gets for its output.
///
/// On Unix the handle appends, so the runner's marker lines and the process never overwrite
/// each other. On Windows an append-only handle has no plain write right, and a POSIX shell
/// there writes at an explicit offset and is refused; the child gets a plain write handle and
/// the runner writes its lines after the process has stopped.
fn open_process_log(path: &Path) -> std::io::Result<File> {
    let plain = File::create(path)?;
    #[cfg(unix)]
    {
        drop(plain);
        fs::OpenOptions::new().append(true).open(path)
    }
    #[cfg(not(unix))]
    {
        Ok(plain)
    }
}

/// Spawns, registers, samples and waits for one process; kills its group at the timeout.
fn exec(ctx: &ToolCtx, spec: &ExecSpec<'_>) -> Result<ExecResult, Refusal> {
    let mut res = ExecResult::default();
    let Some((program, args)) = spec.argv.split_first() else {
        res.spawn_error = Some("the command has an empty argv".to_owned());
        return Ok(res);
    };
    if let Some(dir) = spec.log.parent() {
        fs::create_dir_all(dir).map_err(|e| io_refusal(dir, e))?;
    }
    let mut log = open_process_log(&spec.log).map_err(|e| io_refusal(&spec.log, e))?;
    let (env, reused) = with_reused_env(&spec.env);
    if let Some((harness, names)) = &reused {
        use std::io::Write as _;
        let _ = writeln!(
            log,
            "dla: reused from the last run of {harness}: {} (not set in this environment)",
            names.join(", ")
        );
    }
    let log2 = match &spec.stderr_log {
        Some(p) => File::create(p).map_err(|e| io_refusal(p, e))?,
        None => log.try_clone().map_err(|e| io_refusal(&spec.log, e))?,
    };
    let program_path = if program.contains(['/', '\\']) && Path::new(program).is_relative() {
        spec.cwd.join(program)
    } else {
        PathBuf::from(program)
    };
    let mut cmd = Command::new(&program_path);
    cmd.args(args)
        .current_dir(&spec.cwd)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log2));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    // A Python point is a fresh process whose resident file-backed pages vary with where the
    // loader put its libraries; a fixed layout keeps that column from scattering across the
    // points of a series (see `dla_sample::proc::without_address_randomization`).
    if spec.runtime == Some(dla_core::runtime::Runtime::Python) {
        dla_sample::proc::without_address_randomization(&mut cmd);
    }
    // The stop handler sweeps the live list under this lock: a process is spawned and
    // registered while the handler cannot sweep, so the sweep sees it with its record, or the
    // handler has already run and no process is started.
    let live = live_handle();
    let mut live_held = live.as_ref().and_then(|l| l.lock().ok());
    if live_held.as_ref().is_some_and(|l| l.stopping) {
        res.spawn_error = Some(format!(
            "cannot start {program}: the run is being stopped by a signal"
        ));
        return Ok(res);
    }
    let started = Instant::now();
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            res.spawn_error = Some(format!("cannot start {program}: {e}"));
            return Ok(res);
        }
    };
    let pid = child.id();
    res.pid = Some(pid);
    let start_time = os::process_start_time(pid);
    let mut guard = ChildGuard {
        ctx,
        child,
        pid,
        start_time: start_time.clone(),
        registered: false,
        done: false,
    };
    #[cfg(test)]
    test_hooks::before_register();
    let registered = ctx.register_process(ProcessRecord {
        pid,
        start_time: start_time.clone(),
        kind: ProcessKind::Harness,
        command: spec.command.to_owned(),
        started_at: now_utc(),
        stopped_at: None,
        role: dla_core::state::ProcessRole::Started,
        worker: ctx.worker.clone(),
        cleanup: Vec::new(),
    });
    if let Err(e) = registered {
        // The guard's drop takes the live lock: release it first.
        drop(live_held);
        return Err(e);
    }
    guard.registered = true;
    if let Some(l) = live_held.as_mut() {
        l.procs.push((pid, start_time.clone()));
    }
    drop(live_held);
    let sampler = spec
        .sample
        .then(|| {
            Sampler::start(
                pid,
                SamplerConfig {
                    interval: SAMPLE_INTERVAL,
                    tree: true,
                },
            )
            .ok()
        })
        .flatten();
    let stop = Arc::new(AtomicBool::new(false));
    let chain = spec.vgdb.clone().map(|plan| {
        let stop = Arc::clone(&stop);
        let timeout = spec.timeout;
        thread::spawn(move || {
            vgdb::drive(&plan, pid, &stop, move || {
                timeout.saturating_sub(started.elapsed())
            })
        })
    });
    let mut watcher = spec
        .finish
        .as_ref()
        .map(|f| finish::Watcher::new(f, started));
    loop {
        match guard.child.try_wait() {
            Ok(Some(status)) => {
                res.code = status.code();
                break;
            }
            Ok(None) => {
                if started.elapsed() >= spec.timeout {
                    let why = format!("the run reached its {} s timeout", spec.timeout.as_secs());
                    stop_with_stack(spec, &mut guard.child, pid, &mut res, &why);
                    res.timed_out = true;
                    break;
                }
                if let Some(grace) = watcher.as_mut().and_then(|w| w.check(started)) {
                    let why = format!(
                        "all rounds were written and the process had not exited after {grace} s"
                    );
                    stop_with_stack(spec, &mut guard.child, pid, &mut res, &why);
                    res.finish_stop = Some(FinishStop { grace_secs: grace });
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                res.spawn_error = Some(format!("waiting for {program} failed: {e}"));
                kill_group(pid);
                let _ = guard.child.kill();
                let _ = guard.child.wait();
                break;
            }
        }
    }
    res.wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if let Some(w) = &watcher {
        res.reached_ms = w.reached_ms(started);
        res.progress = w.progress(started);
    }
    if matches!(res.stack, finish::StackAsk::Sent(_)) {
        // A process that died of the signal, or exited by itself after a stack dump, did not
        // exit on its own: `res.code` stays `None` for it (the stop path never reads a status).
        res.stack_file = spec
            .env
            .iter()
            .rev()
            .find(|(k, _)| k == finish::STACK_FILE_ENV)
            .map(|(_, v)| PathBuf::from(v));
        if let Some(p) = res.stack_file.as_ref().filter(|p| p.is_file())
            && let Ok(text) = fs::read_to_string(p)
        {
            for l in finish::node_report_extract(&text) {
                finish::append_log(&spec.log, &l);
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    res.vgdb = chain.and_then(|t| t.join().ok());
    // Anything the process left running in its group goes with it.
    kill_group(pid);
    res.sampler = sampler.map(Sampler::stop);
    guard.finish()?;
    Ok(res)
}

/// Owns a spawned measured process: unless [`ChildGuard::finish`] ran, dropping it (an
/// early `?` return, a panic) kills the process group and marks the record stopped.
struct ChildGuard<'a> {
    ctx: &'a ToolCtx,
    child: Child,
    pid: u32,
    start_time: Option<String>,
    registered: bool,
    done: bool,
}

impl ChildGuard<'_> {
    /// Marks the record stopped; the process has ended.
    fn finish(&mut self) -> Result<(), Refusal> {
        self.finish_with(|| {})
    }

    /// [`ChildGuard::finish`] with a hook between its two steps (tests inject a stop signal
    /// there). The record is marked stopped before the live entry goes, so at every point
    /// either the stop handler's sweep still sees the process or its record is stopped.
    fn finish_with(&mut self, between: impl FnOnce()) -> Result<(), Refusal> {
        self.done = true;
        let marked = if self.registered {
            self.ctx
                .mark_process_stopped(self.pid, self.start_time.as_deref())
                .map(|_| ())
        } else {
            Ok(())
        };
        between();
        live_remove(self.pid);
        marked
    }
}

impl Drop for ChildGuard<'_> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        kill_group(self.pid);
        let _ = self.child.kill();
        let _ = self.child.wait();
        if self.registered {
            let _ = self
                .ctx
                .mark_process_stopped(self.pid, self.start_time.as_deref());
        }
        // `try_lock`: a panic in `register_process` unwinds here while this thread still
        // holds the live lock (nothing was pushed yet), and a plain `lock` would deadlock.
        live_remove_nowait(self.pid);
    }
}

// ---------------------------------------------------------------------------------------
// Signals

/// The processes of this run that are alive, and whether a signal is stopping the run.
#[derive(Default)]
struct LiveState {
    /// `(pid, start_time)` of each live process.
    procs: Vec<(u32, Option<String>)>,
    /// Set by the stop handler, under the lock, before it sweeps: nothing starts after it.
    stopping: bool,
}

type Live = Arc<Mutex<LiveState>>;

thread_local! {
    /// The live list of the run executing on this thread.
    static LIVE: RefCell<Option<Live>> = const { RefCell::new(None) };
}

/// The live list of the run executing on this thread.
fn live_handle() -> Option<Live> {
    LIVE.with(|l| l.borrow().clone())
}

fn live_remove(pid: u32) {
    LIVE.with(|l| {
        if let Some(live) = l.borrow().as_ref()
            && let Ok(mut v) = live.lock()
        {
            v.procs.retain(|(p, _)| *p != pid);
        }
    });
}

/// [`live_remove`] that never waits: the lock is held by this thread (a panic unwinding
/// through the spawn section) or by the stop handler, which exits the process.
fn live_remove_nowait(pid: u32) {
    LIVE.with(|l| {
        if let Some(live) = l.borrow().as_ref()
            && let Ok(mut v) = live.try_lock()
        {
            v.procs.retain(|(p, _)| *p != pid);
        }
    });
}

thread_local! {
    /// The harness id and start time of the `dla harness run` in progress on this thread:
    /// the stop handler of [`SignalGuard`] writes its `attempt.json` before it exits.
    static PENDING_ATTEMPT: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
}

/// For the duration of a run: SIGINT and SIGTERM kill the process groups of the run's
/// measured processes, mark them stopped in `state.json` and end `dla` with a non-zero
/// status (128 + the signal number).
struct SignalGuard {
    #[cfg(unix)]
    handle: Option<signal_hook::iterator::Handle>,
    #[cfg(unix)]
    thread: Option<thread::JoinHandle<()>>,
}

impl SignalGuard {
    fn install(ctx: &ToolCtx) -> Self {
        let live: Live = Arc::new(Mutex::new(LiveState::default()));
        LIVE.with(|l| *l.borrow_mut() = Some(Arc::clone(&live)));
        #[cfg(unix)]
        {
            let pending = PENDING_ATTEMPT.with(|p| p.borrow().clone());
            use signal_hook::{
                consts::{SIGINT, SIGTERM},
                iterator::Signals,
            };
            let Ok(mut signals) = Signals::new([SIGINT, SIGTERM]) else {
                return Self {
                    handle: None,
                    thread: None,
                };
            };
            let handle = signals.handle();
            let ctx = ctx.clone();
            let thread = thread::spawn(move || {
                if let Some(sig) = signals.forever().next() {
                    // The lock stays held to the exit: a process being started waits for it,
                    // then finds `stopping` set and does not start.
                    let mut state = live.lock().unwrap_or_else(|e| e.into_inner());
                    state.stopping = true;
                    for (pid, start) in &state.procs {
                        kill_group(*pid);
                        let _ = ctx.mark_process_stopped(*pid, start.as_deref());
                    }
                    if let Some((id, started)) = pending {
                        let reason = if dla_core::harness::hooks_unfilled(&ctx.run_dir, &id) {
                            dla_core::harness::ATTEMPT_HOOKS_UNFILLED
                        } else {
                            dla_core::harness::ATTEMPT_INTERRUPTED
                        };
                        let _ = HarnessAttempt {
                            harness: id,
                            started_at: started,
                            finished_at: HarnessAttempt::now(),
                            outcome: AttemptOutcome::Failed,
                            reason: Some(reason.to_owned()),
                            message: Some(format!("stopped by signal {sig}")),
                        }
                        .save(&ctx.run_dir);
                    }
                    std::process::exit(128 + sig);
                }
            });
            Self {
                handle: Some(handle),
                thread: Some(thread),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (ctx, live);
            Self {}
        }
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        LIVE.with(|l| *l.borrow_mut() = None);
        #[cfg(unix)]
        {
            if let Some(h) = self.handle.take() {
                h.close();
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// Paths of a harness run

struct Paths {
    hdir: PathBuf,
    work: PathBuf,
    out: PathBuf,
    logs: PathBuf,
    cov: PathBuf,
    probes: Option<PathBuf>,
    /// JVM: the packages the scratch copy's sources declare (`DLA_PROJECT_PACKAGES`).
    packages: Option<String>,
    /// Python: the project the scratch copy was made from (`DLA_SOURCE_ROOT`). A library
    /// installed in editable mode runs from there, not from the copy.
    source: Option<String>,
    /// The run's consent allows raw values in captures (`DLA_RAW_VALUES` for a Python agent).
    raw_values: bool,
    /// C#: the tools directories the installed diagnostic tools are looked for in (the first
    /// one that has them gives `DLA_DOTNET_TOOLS`), and the major version of the newest
    /// installed runtime (which allocation keywords the trace asks for).
    tools_dirs: Vec<PathBuf>,
    dotnet_runtime_major: Option<u32>,
    /// Python: the lines whose executions the agent counts (`DLA_LINES`): the sites of the
    /// harness's targets, and what the run adds.
    lines: Vec<String>,
    /// The shared lock on `work/`, held for as long as the run reads or runs in it; `None` in
    /// tests that build a `Paths` by hand.
    _work_lock: Option<scratch::WorkGuard>,
}

/// The major version of the newest installed .NET runtime (`dotnet --list-runtimes`).
fn newest_dotnet_runtime_major() -> Option<u32> {
    let out = std::process::Command::new("dotnet")
        .arg("--list-runtimes")
        .output()
        .ok()?;
    dla_probe::dotnet_toolchain::parse_runtimes(&String::from_utf8_lossy(&out.stdout))
        .iter()
        .filter(|r| r.starts_with("Microsoft.NETCore.App "))
        .filter_map(|r| r.split(' ').nth(1)?.split('.').next()?.parse::<u32>().ok())
        .max()
}

impl Paths {
    fn new(ctx: &ToolCtx, manifest: &HarnessManifest) -> Result<Self, Refusal> {
        let hdir = harness_dir(&ctx.run_dir, &manifest.id);
        for sub in [OUT, LOGS, COV] {
            let d = hdir.join(sub);
            fs::create_dir_all(&d).map_err(|e| io_refusal(&d, e))?;
        }
        // Plain, not verbatim, on Windows: these paths reach the measured process
        // (`{out}` in the JFR file name, DLA_PROJECT, DLA_HARNESS_OUT) and Java rejects `\\?\`.
        let hdir = dla_core::paths::plain(hdir.canonicalize().map_err(|e| io_refusal(&hdir, e))?);
        // A copy that was thinned gets its files back first; the lock keeps the thinner away
        // until this run is done with `work/`.
        let work_lock = scratch::use_work(&hdir, &ctx.project, manifest.runtime.as_str())?;
        let work = ctx.run_dir.join(&manifest.scratch);
        let work = work.canonicalize().map_err(|_| {
            failed(
                format!(
                    "the scratch project of {} does not exist at {}",
                    manifest.id,
                    work.display()
                ),
                format!("{} (scratch copy of the project)", manifest.scratch),
                "dla harness gen to write the harness again",
            )
        })?;
        let work = dla_core::paths::plain(work);
        let probes = hdir.join(PROBES);
        let packages = (manifest.runtime == dla_core::runtime::Runtime::Jvm)
            .then(|| cover::jvm_project_packages(&work))
            .filter(|p| !p.is_empty());
        let source = (manifest.runtime == dla_core::runtime::Runtime::Python)
            .then(|| ctx.project.canonicalize().ok())
            .flatten()
            .map(|p| dla_core::paths::plain(p).to_string_lossy().into_owned());
        let raw_values = RunState::load(&ctx.run_dir)
            .ok()
            .and_then(|s| s.consent)
            .is_some_and(|c| c.raw_values);
        let lines = if manifest.runtime == dla_core::runtime::Runtime::Python {
            target_lines(ctx, manifest)
        } else {
            Vec::new()
        };
        let dotnet = manifest.runtime == dla_core::runtime::Runtime::Dotnet;
        Ok(Self {
            packages,
            source,
            raw_values,
            tools_dirs: if dotnet {
                ctx.tools_search()
            } else {
                Vec::new()
            },
            dotnet_runtime_major: dotnet.then(newest_dotnet_runtime_major).flatten(),
            lines,
            out: hdir.join(OUT),
            logs: hdir.join(LOGS),
            cov: hdir.join(COV),
            probes: probes.is_file().then_some(probes),
            hdir,
            work,
            _work_lock: Some(work_lock),
        })
    }

    fn rel(&self, ctx: &ToolCtx, p: &Path) -> String {
        let run = ctx
            .run_dir
            .canonicalize()
            .unwrap_or_else(|_| ctx.run_dir.clone());
        let run = dla_core::paths::plain(run);
        p.strip_prefix(&run)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/")
    }
}

/// Writes `harness/<H>/lines-<S>.json` when the records of the points carry line counts, or say
/// the agent could not count (see [`line_runs_of`]). Never fails the run (the file is a reading
/// aid).
fn write_line_runs(ctx: &ToolCtx, manifest: &HarnessManifest, series: &str, points: &[PointInput]) {
    if let Some(runs) = line_runs_of(series, points) {
        let _ = runs.save(&ctx.run_dir, &manifest.id);
    }
}

/// The content of the lines file of a series: per line, one count per point of the series. When
/// no point carries counts but a record says the agent could not count them (another tool traces
/// the process, or the tracer could not be installed: a limitation that starts with
/// [`dla_core::harness::LINE_COUNTS_UNAVAILABLE`]), the file has no sites and carries that note,
/// so a run whose release cannot be counted is told apart from a run that left no record. `None`
/// when the records say nothing about lines.
fn line_runs_of(series: &str, points: &[PointInput]) -> Option<dla_core::harness::LineRuns> {
    let mut sites: std::collections::BTreeMap<String, Vec<Option<f64>>> = Default::default();
    for p in points {
        for site in p
            .rec
            .iter()
            .filter_map(|r| r.dump.line_counts.as_ref())
            .flat_map(|c| c.keys())
        {
            sites.entry(site.clone()).or_default();
        }
    }
    if sites.is_empty() {
        let why = points
            .iter()
            .filter_map(|p| p.rec.as_ref()?.dump.limitations.as_ref())
            .find_map(|l| {
                dla_core::harness::LineRuns::unavailable_note(l.iter().map(String::as_str))
            })?;
        return Some(dla_core::harness::LineRuns {
            dla_line_runs: 1,
            series: series.to_owned(),
            sites,
            unavailable: Some(why.to_owned()),
        });
    }
    for (site, counts) in &mut sites {
        *counts = points
            .iter()
            .map(|p| {
                p.rec
                    .as_ref()
                    .and_then(|r| r.dump.line_counts.as_ref())
                    .and_then(|c| c.get(site).copied())
            })
            .collect();
    }
    Some(dla_core::harness::LineRuns {
        dla_line_runs: 1,
        series: series.to_owned(),
        sites,
        unavailable: None,
    })
}

/// The writer lines (project-relative file, 1-based line) of the findings a harness targets or
/// probes: the lines that add to their holders, whose executions the coverage record counts
/// (Rust, Go, Node). Empty when the ledger cannot be read.
fn writer_lines(ctx: &ToolCtx, manifest: &HarnessManifest) -> Vec<lines::Wanted> {
    let Ok(ledger) = ctx.ledger() else {
        return Vec::new();
    };
    let mut ids: Vec<&dla_core::FindingId> = manifest.targets.iter().collect();
    ids.extend(manifest.probes.iter().filter_map(|p| p.finding.as_ref()));
    // The release lines an `N-RELEASE` sibling of a target names come first: whether they ran
    // is what decides that sibling, and the list is cut at [`lines::MAX_LINES`].
    let mut out: Vec<lines::Wanted> = release_sites(&ledger, ids.iter().copied())
        .iter()
        .filter_map(|r| dla_core::ledger::site_parts(r))
        .collect();
    for id in ids {
        if let Some(a) = ledger.annotation(id) {
            // The remover lines come after the adding lines of the target: a unit that ran both
            // as often undid every add (the trend reads the two counts).
            for w in a.adding_writer_lines().into_iter().chain(remover_lines(a)) {
                if !out.contains(&w) {
                    out.push(w);
                }
            }
        }
    }
    out.truncate(lines::MAX_LINES);
    out
}

/// The remover sites of a finding's annotation as (project-relative file, 1-based line): the
/// lines the trend counts ([`dla_core::ledger::Annotation::counted_remover_lines`]).
fn remover_lines(a: &dla_core::ledger::Annotation) -> Vec<(String, u32)> {
    a.counted_remover_lines(dla_core::ledger::COUNTED_REMOVERS)
}

/// The remover lines (`file:line`) of the `N-RELEASE` siblings of the roots of `ids`: the lines
/// that release the holder, whose executions a run has to show before it decides the sibling.
fn release_sites<'a>(
    ledger: &dla_core::Ledger,
    ids: impl Iterator<Item = &'a dla_core::FindingId>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        let root = ledger.finding(id).map_or_else(
            || id.parent().unwrap_or_else(|| id.clone()),
            |f| f.root_id(),
        );
        for s in dla_core::release::release_siblings(ledger, &root) {
            if let Some(r) = &s.remover
                && !out.contains(r)
            {
                out.push(r.clone());
            }
        }
    }
    out
}

/// The most lines the agent is asked to count.
const MAX_LINES: usize = 200;

/// The sites (`file:line`) of the findings a Python harness targets: the lines whose executions
/// the agent counts (`DLA_LINES`).
fn target_lines(ctx: &ToolCtx, manifest: &HarnessManifest) -> Vec<String> {
    let Ok(ledger) = ctx.ledger() else {
        return Vec::new();
    };
    let mut out: Vec<String> = release_sites(&ledger, manifest.targets.iter());
    for id in &manifest.targets {
        let site = ledger.finding(id).and_then(|f| {
            f.site
                .clone()
                .or_else(|| ledger.finding(&f.root_id()).and_then(|r| r.site.clone()))
        });
        if let Some(site) = site
            && !out.contains(&site)
        {
            out.push(site);
        }
        // After the site of each target, in rank order: the lines that add to its holder and
        // its remover lines, whose counts the trend compares. The cap of [`MAX_LINES`] then cuts
        // the lowest-ranked targets first.
        if let Some(a) = ledger.annotation(id) {
            for (file, line) in a.adding_writer_lines().into_iter().chain(remover_lines(a)) {
                let at = format!("{file}:{line}");
                if !out.contains(&at) {
                    out.push(at);
                }
            }
        }
    }
    out
}

/// `DLA_LINES`: the lines the agent counts, at most [`MAX_LINES`], without a repeat.
fn lines_env(lines: &[String]) -> Option<String> {
    let mut all: Vec<&str> = Vec::new();
    for l in lines {
        if !all.contains(&l.as_str()) && !l.contains(',') {
            all.push(l);
        }
    }
    all.truncate(MAX_LINES);
    (!all.is_empty()).then(|| all.join(","))
}

fn cwd_of(paths: &Paths, spec: &CommandSpec) -> PathBuf {
    paths.work.join(&spec.cwd)
}

// ---------------------------------------------------------------------------------------
// Build

/// FNV-1a content hash of the files under `dir` (names and bytes, sorted); 0 when absent.
pub(super) fn hash_dir(dir: &Path) -> u64 {
    fn feed(h: &mut u64, bytes: &[u8]) {
        for b in bytes {
            *h ^= u64::from(*b);
            *h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if e.file_name() != "__pycache__" {
                    stack.push(e.path());
                }
            } else if ft.is_file() {
                files.push(e.path());
            }
        }
    }
    files.sort();
    for f in files {
        let rel = f
            .strip_prefix(dir)
            .unwrap_or(&f)
            .to_string_lossy()
            .into_owned();
        feed(&mut h, rel.as_bytes());
        feed(&mut h, &[0]);
        feed(&mut h, &fs::read(&f).unwrap_or_default());
        feed(&mut h, &[0xff]);
    }
    h
}

/// The program path `gen` narrowed the shim to: the first word of the run piece. That is
/// `argv[0]`, or, for the `sh -c "<piece>"` form a piece takes when it cannot be split into
/// words, the first word of the body after any `NAME=value` words.
fn narrowed_program(argv: &[String]) -> Option<String> {
    let first = argv.first()?;
    let body = match argv {
        [sh, flag, body, ..] if matches!(sh.as_str(), "sh" | "bash") && flag == "-c" => body,
        _ => return Some(first.clone()),
    };
    let words = body.split_whitespace().map(str::to_owned).collect();
    let (_, rest) = super::commands::split_env(words);
    rest.first()
        .map(|w| w.trim_matches(|c| c == '"' || c == '\'').to_owned())
}

/// `gen` narrows the allocator shim to the run command's program (`DLA_SHIM_ONLY`), also for
/// a program a build step in front of it has yet to produce. The shim compares the name of
/// the running executable with its links resolved (`/proc/self/exe`; `realpath` of the
/// executable path on macOS). After the build step the file exists, and two cases need
/// another value for this run:
/// - a wrapper script (a libtool `#!/bin/sh` stub that execs `.libs/prog`): no process carries
///   its name, so `DLA_SHIM_ONLY` is removed and the shim is loaded in every process;
/// - a symbolic link to a native executable of another name: the shim is narrowed to that
///   name.
///
/// Returns the changed manifest and says why in `limitations`; `None` when nothing changes.
fn settle_shim_only(
    manifest: &HarnessManifest,
    paths: &Paths,
    limitations: &mut Vec<String>,
) -> Option<HarnessManifest> {
    let narrowed = manifest
        .run
        .env
        .iter()
        .find(|(k, _)| k == "DLA_SHIM_ONLY")
        .map(|(_, v)| v.as_str())?;
    let program = narrowed_program(&manifest.run.argv)?;
    // Only a narrowing `gen` took from the program's own name: another value (the JVM
    // harnesses narrow to `java`) names a process the wrapper does not hide.
    if program.rsplit('/').next() != Some(narrowed) {
        return None;
    }
    let path = cwd_of(paths, &manifest.run).join(&program);
    if !path.is_file() {
        return None;
    }
    let mut m = manifest.clone();
    if super::commands::is_native_binary(&path) {
        let real = fs::canonicalize(&path).ok()?;
        let real_name = real.file_name()?.to_str()?.to_owned();
        if real_name == narrowed {
            return None;
        }
        for (k, v) in &mut m.run.env {
            if k == "DLA_SHIM_ONLY" {
                v.clone_from(&real_name);
            }
        }
        limitations.push(format!(
            "the allocator shim is narrowed to {real_name}: {program} is a link to it, and the shim matches the executable's resolved name"
        ));
        return Some(m);
    }
    m.run.env.retain(|(k, _)| k != "DLA_SHIM_ONLY");
    limitations.push(format!(
        "the allocator shim is loaded in every process: {program} is not a native executable (a wrapper script such as a libtool stub), so it was not narrowed to that name"
    ));
    Some(m)
}

/// The channel a Rust project pins with `rust-toolchain.toml` or `rust-toolchain` at or above
/// `cwd` (not above `work`), and the file name.
fn pinned_toolchain(work: &Path, cwd: &Path) -> Option<(String, String)> {
    let mut dir = Some(cwd);
    while let Some(d) = dir.filter(|d| d.starts_with(work)) {
        for name in ["rust-toolchain.toml", "rust-toolchain"] {
            let Ok(text) = fs::read_to_string(d.join(name)) else {
                continue;
            };
            let channel = text
                .parse::<toml::Table>()
                .ok()
                .and_then(|t| {
                    t.get("toolchain")
                        .and_then(|x| x.get("channel"))
                        .and_then(toml::Value::as_str)
                        .map(str::to_owned)
                })
                .or_else(|| {
                    // The legacy form is the bare channel name on the first line.
                    text.lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty() && !l.starts_with('#') && !l.contains('='))
                        .map(str::to_owned)
                });
            if let Some(c) = channel {
                return Some((c, name.to_owned()));
            }
        }
        dir = d.parent();
    }
    None
}

/// Runs the build step once. A failed build is the refusal `harness-failed`.
fn build_once(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    paths: &Paths,
    out: &mut RunOutput,
) -> Result<(), Refusal> {
    let Some(build) = &manifest.build else {
        return Ok(());
    };
    let marker = paths.hdir.join(BUILD_MARKER);
    // The build step may only copy the driver into the scratch copy, so the fingerprint
    // covers the content of the driver and agent files too: an edited driver rebuilds.
    let fingerprint = format!(
        "{}\ndriver={:016x} agent={:016x}",
        serde_json::to_string(build).unwrap_or_default(),
        hash_dir(&paths.hdir.join(DRIVER)),
        hash_dir(&paths.hdir.join(AGENT)),
    );
    if fs::read_to_string(&marker).is_ok_and(|m| m == fingerprint) {
        return Ok(());
    }
    let tokens = [
        ("cov", paths.cov.to_string_lossy().into_owned()),
        ("out", paths.out.to_string_lossy().into_owned()),
    ];
    let log = paths.logs.join("build.log");
    out.logs.push(paths.rel(ctx, &log));
    let command = subst(&build.argv.join(" "), &tokens);
    let res = exec(
        ctx,
        &ExecSpec {
            argv: build.argv.iter().map(|a| subst(a, &tokens)).collect(),
            cwd: cwd_of(paths, build),
            env: merged_env(&build.env, &tokens),
            log: log.clone(),
            stderr_log: None,
            timeout: Duration::from_secs(BUILD_TIMEOUT_SECS),
            sample: false,
            command: &command,
            vgdb: None,
            finish: None,
            runtime: None,
        },
    )?;
    let log_rel = paths.rel(ctx, &log);
    let why = if let Some(e) = &res.spawn_error {
        Some(e.clone())
    } else if res.timed_out {
        Some(format!(
            "the build did not finish in {BUILD_TIMEOUT_SECS} s and was killed"
        ))
    } else if res.code != Some(0) {
        Some(format!(
            "the build exited with {}",
            res.code
                .map_or_else(|| "a signal".to_owned(), |c| format!("code {c}"))
        ))
    } else {
        None
    };
    if let Some(why) = why {
        cover::record(
            ctx,
            manifest.runtime,
            &CoverageOutcome::Failed {
                reason: crate::BUILD_FAILS,
            },
        )?;
        // A project that pins its toolchain builds the harness with it: say which compiler spoke.
        let pinned = if manifest.runtime == dla_core::runtime::Runtime::Rust {
            pinned_toolchain(&paths.work, &cwd_of(paths, build))
                .map(|(channel, file)| format!(" with the pinned toolchain {channel} ({file})"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        return Err(failed(
            format!("harness {} did not build{pinned}: {why}", manifest.id),
            format!("{BUILD_MISSING}; see {}", ctx.pointer(&log_rel)),
            // A hook driver's own hook body is what does not compile (the build log names the
            // file), not the work copy of the project; a JUnit repeat has no hooks.
            if manifest.is_hook_driver() {
                format!(
                    "fix the build error in {} (the build log names the file), then dla harness run {}",
                    ctx.pointer(&format!(
                        "{}/{}/driver",
                        dla_core::harness::HARNESS_DIR,
                        manifest.id
                    )),
                    manifest.id
                )
            } else if manifest.is_test_loop() {
                format!(
                    "fix the build in {}, then dla harness run {}. {}",
                    ctx.pointer(&manifest.scratch),
                    manifest.id,
                    driver_fallback(manifest)
                )
            } else {
                format!(
                    "fix the build in {}, then dla harness run {}",
                    ctx.pointer(&manifest.scratch),
                    manifest.id
                )
            },
        ));
    }
    fs::write(&marker, fingerprint).map_err(|e| io_refusal(&marker, e))?;
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Points

/// Environment every measured process gets.
struct PointEnv<'a> {
    manifest: &'a HarnessManifest,
    paths: &'a Paths,
    label: String,
    mode: KeyMode,
    n: u64,
    purge: Option<&'a str>,
    /// Driver rounds after the warm-up.
    rounds: u32,
    /// `--capture` kinds, with whether this point takes the heavy ones.
    capture: Option<(CaptureSet, bool)>,
    /// Heap dumps a driver takes.
    dumps: u32,
}

impl PointEnv<'_> {
    /// Whether this point is a .NET point that takes the in-run heap dump: it first runs once
    /// without captures to learn how long its run is (see [`calibrate`]).
    fn calibrates(&self) -> bool {
        self.manifest.runtime == dla_core::runtime::Runtime::Dotnet
            && self.capture.is_some_and(|(kinds, full)| full && kinds.heap)
    }

    fn dump_path(&self) -> PathBuf {
        self.paths.out.join(&self.label).join("dump.jsonl")
    }

    fn capture_dir(&self) -> PathBuf {
        self.paths.out.join(&self.label).join(capture::DIR)
    }

    fn exec_spec<'a>(
        &self,
        timeout: Duration,
        command: &'a str,
        env_extra: &[(&str, String)],
    ) -> ExecSpec<'a> {
        let m = self.manifest;
        let tokens = [
            ("n", self.n.to_string()),
            ("label", self.label.clone()),
            ("mode", self.mode.as_str().to_owned()),
            ("out", self.dump_path().to_string_lossy().into_owned()),
            ("cov", self.paths.cov.to_string_lossy().into_owned()),
        ];
        let mut env = merged_env(&m.run.env, &tokens);
        let mut set = |k: &str, v: String| {
            env.retain(|(ek, _)| ek != k);
            env.push((k.to_owned(), v));
        };
        set(
            "DLA_HARNESS_OUT",
            self.dump_path().to_string_lossy().into_owned(),
        );
        if let Some(p) = &self.paths.probes {
            set("DLA_HARNESS_PROBES", p.to_string_lossy().into_owned());
        }
        set(
            "DLA_PROJECT",
            self.paths.work.to_string_lossy().into_owned(),
        );
        if let Some(p) = &self.paths.packages {
            set("DLA_PROJECT_PACKAGES", p.clone());
        }
        if let Some(p) = &self.paths.source {
            set("DLA_SOURCE_ROOT", p.clone());
        }
        // A Python process writes no bytecode cache: the first process of a harness would compile the
        // agent and the project's modules and leave more objects alive than the later ones that
        // load the cache (the first point of a series would read high), and a library run from
        // its source tree would get `__pycache__` written into the user's project. A value the
        // environment already has is kept.
        if m.runtime == dla_core::runtime::Runtime::Python
            && !m
                .run
                .env
                .iter()
                .any(|(k, _)| k == "PYTHONDONTWRITEBYTECODE")
            && std::env::var_os("PYTHONDONTWRITEBYTECODE").is_none()
        {
            set("PYTHONDONTWRITEBYTECODE", "1".to_owned());
        }
        if let Some(v) = lines_env(&self.paths.lines) {
            set("DLA_LINES", v);
        }
        set("DLA_ITER", self.n.to_string());
        set("DLA_TICK_MS", "100".to_owned());
        if let Some(p) = self.purge {
            set("DLA_PURGE", p.to_owned());
        }
        if let Some((kinds, full)) = self.capture {
            let v = kinds.env_value(full);
            if !v.is_empty() {
                let heap = v.split(',').any(|k| k == "heap");
                set(dla_core::harness::ENV_CAPTURE, v);
                set(
                    dla_core::harness::ENV_CAPTURE_DIR,
                    self.capture_dir().to_string_lossy().into_owned(),
                );
                set(dla_core::harness::ENV_CAPTURE_DUMPS, self.dumps.to_string());
                if m.runtime == dla_core::runtime::Runtime::Dotnet {
                    // The agent runs the diagnostic tools from here; the runtime writes the
                    // allocation trace itself when asked.
                    if let Ok(vars) = capture::dotnet_tools_env(&self.paths.tools_dirs) {
                        for (k, v) in vars {
                            set(&k, v);
                        }
                    }
                    if kinds.alloc {
                        for (k, v) in capture::dotnet_eventpipe_env(
                            &self.capture_dir(),
                            self.paths.dotnet_runtime_major,
                        ) {
                            set(&k, v);
                        }
                    }
                }
                // The Python agent writes dict keys into its holder chains only with this switch.
                if self.paths.raw_values && m.runtime == dla_core::runtime::Runtime::Python && heap
                {
                    set(dla_core::harness::ENV_RAW_VALUES, "1".to_owned());
                }
            }
        }
        if m.mode == HarnessMode::Driver {
            set("DLA_KEY_MODE", self.mode.as_str().to_owned());
            set("DLA_STEP", m.step.to_string());
            set("DLA_WARMUP", m.warmup.to_string());
            set("DLA_ROUNDS", self.rounds.to_string());
            // Drivers fit their rounds into the process's time limit.
            set("DLA_TIME_LIMIT_SECS", timeout.as_secs().to_string());
            if !m.run.env.iter().any(|(k, _)| k == "DLA_REPEAT") {
                set("DLA_REPEAT", DEFAULT_REPEAT.to_string());
            }
        }
        for (k, v) in env_extra {
            set(k, (*v).to_owned());
        }
        let log = self.paths.logs.join(format!("{}.log", self.label));
        // A Node process writes its report here when it is asked for a stack.
        if m.runtime == dla_core::runtime::Runtime::Node && cfg!(unix) {
            let report = self
                .paths
                .logs
                .join(format!("{}.node-report.json", self.label));
            // An old report must not be shown as this run's stack.
            let _ = fs::remove_file(&report);
            set(
                finish::STACK_FILE_ENV,
                dla_core::paths::plain(report)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        // A driver with a fixed number of checkpoints has a finish line (a test loop does not).
        let finish = (m.mode == HarnessMode::Driver && !m.is_test_loop())
            .then(|| {
                finish::FinishLine::of_env(
                    &env,
                    self.dump_path(),
                    self.paths.out.join(&self.label),
                    m.step,
                )
            })
            .flatten();
        ExecSpec {
            argv: m.run.argv.iter().map(|a| subst(a, &tokens)).collect(),
            cwd: cwd_of(self.paths, &m.run),
            env,
            log,
            stderr_log: None,
            timeout,
            sample: true,
            command,
            vgdb: None,
            finish,
            runtime: Some(m.runtime),
        }
    }
}

/// The OS figures of the sampler at `t_ms` (or the last ones when `None`) and the largest
/// value of each column up to then.
fn os_at(
    sampler: Option<&SamplerOutput>,
    t_ms: Option<u64>,
) -> (BTreeMap<String, f64>, BTreeMap<String, f64>) {
    let Some(s) = sampler else {
        return Default::default();
    };
    let pick: Option<&OsSample> = match t_ms {
        None => s.samples.last(),
        Some(t) => s.samples.iter().min_by_key(|x| x.t_ms.abs_diff(t)),
    };
    let upto = pick.map_or(0, |p| p.t_ms);
    let mut peaks: BTreeMap<String, f64> = BTreeMap::new();
    if t_ms.is_none() {
        peaks.clone_from(&s.peaks);
    } else {
        for x in s.samples.iter().filter(|x| x.t_ms <= upto) {
            for (k, v) in &x.values {
                let e = peaks.entry(k.clone()).or_insert(*v);
                *e = e.max(*v);
            }
        }
    }
    (pick.map(|p| p.values.clone()).unwrap_or_default(), peaks)
}

fn sites_of(rec: &Rec, paths: &Paths) -> Option<Sites> {
    let raw = rec.raw_sites.as_ref()?;
    Some(symbolize(
        raw,
        rec.modules.as_ref(),
        rec.dump.exe.as_deref(),
        &paths.work,
    ))
}

/// Everything a mode's run collects.
#[derive(Default)]
struct ModeRun {
    points: Vec<PointInput>,
    warmup: u32,
    limitations: Vec<String>,
    dump_cov: Vec<DumpCoverage>,
    detectors: Vec<Value>,
    processes: u32,
    logs: Vec<String>,
    exits: Vec<(String, Option<i32>)>,
    /// Processes that exited with a non-zero code.
    failed_exits: u32,
    /// Labels whose log is scanned for detector lines.
    scan_logs: Vec<(String, PathBuf)>,
    /// Capture files of the points.
    captures: Vec<CaptureFile>,
    /// Why this mode stopped before its plan (the run deadline).
    partial: Vec<String>,
    /// The time the process of a test loop was given.
    plan: Option<limit::Plan>,
    /// Labels of the drivers that wrote all their rounds and did not exit.
    hung_at_exit: Vec<String>,
    /// Labels of the drivers that ended their series on purpose.
    stopped_early: Vec<String>,
    /// The factor of the dump-only processes, when the series took its heap dumps in them.
    dump_scale: Option<u32>,
    /// Dump-only processes run (their own counter: never in `processes` or `exits`).
    dump_processes: u32,
    /// Dump-only processes whose dump was dropped (a non-zero exit, a timeout, no dump).
    dump_dropped: u32,
}

/// The time the run may still use: the nearest deadline less a reserve for the work that
/// follows the points. Read once when the command starts; the clock runs from then.
struct Allowance {
    left: f64,
    started: Instant,
    reserve: f64,
    deadline: String,
}

impl Allowance {
    fn of(ctx: &ToolCtx) -> Option<Self> {
        let (left, deadline) = ctx.time_left()?;
        let left = left.as_secs_f64();
        Some(Self {
            left,
            started: Instant::now(),
            reserve: pace::reserve_secs(left),
            deadline,
        })
    }

    /// Seconds still usable for points.
    fn usable(&self) -> f64 {
        (self.left - self.started.elapsed().as_secs_f64() - self.reserve).max(0.0)
    }

    /// `timeout` cut to the usable time (at least one second); the flag says it was cut.
    fn cap(&self, timeout: Duration) -> (Duration, bool) {
        let u = self.usable();
        if u < timeout.as_secs_f64() {
            (Duration::from_secs_f64(u.max(1.0)), true)
        } else {
            (timeout, false)
        }
    }
}

/// The `(x, seconds)` pairs a series gives: one per point of a command-mode series
/// (each point is a process), one `(last x, total seconds)` for a driver-mode series.
pub fn pace_samples(series: &dla_core::series::SeriesFile, mode: HarnessMode) -> Vec<(f64, f64)> {
    if mode == HarnessMode::Command {
        series
            .points
            .iter()
            .map(|p| (p.x, p.t_ms as f64 / 1000.0))
            .collect()
    } else {
        series
            .points
            .last()
            .map(|p| (p.x, p.t_ms as f64 / 1000.0))
            .into_iter()
            .collect()
    }
}

/// The pace of the earlier series of `manifest` in `mode`, else `opts.pace_seed`.
fn seed_pace(ctx: &ToolCtx, manifest: &HarnessManifest, opts: &RunOptions, mode: KeyMode) -> Pace {
    use dla_core::series::{SERIES_DIR, SeriesFile};
    let mut pace = Pace::new();
    let mut samples = opts.pace_seed.clone();
    if let Ok(rd) = fs::read_dir(ctx.run_dir.join(SERIES_DIR)) {
        let mut ids: Vec<(u32, String)> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let id = name.strip_suffix(".json")?.to_owned();
                Some((dla_core::series::numbered('S', &id)?, id))
            })
            .collect();
        ids.sort();
        let found = ids.into_iter().rev().find_map(|(_, id)| {
            let s = SeriesFile::load(&ctx.run_dir, &id).ok()?;
            (s.source.run_harness() == Some(manifest.id.as_str())
                && s.source.mode == Some(mode)
                && !s.points.is_empty())
            .then_some(s)
        });
        if let Some(s) = found {
            samples = pace_samples(&s, manifest.mode);
        }
    }
    for (x, secs) in samples {
        pace.push(x, secs);
    }
    pace
}

/// The refusal for a driver whose single process is estimated to outlast the run.
fn too_long_driver(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    opts: &RunOptions,
    a: &Allowance,
    pace: &Pace,
    estimate: f64,
) -> Refusal {
    let usable = a.usable();
    let iterations = opts.iterations.unwrap_or(manifest.iterations);
    let step = manifest.step;
    let alloc = opts.source_kind == SeriesSourceKind::AllocTest;
    let at = |rounds: u32, st: u64| st.saturating_mul(u64::from(manifest.warmup + rounds)) as f64;
    let suggestion = if alloc {
        pace::largest_count(pace, usable, opts.extra, |c| vec![at(iterations + c, step)])
            .filter(|c| *c >= pace::MIN_EXTRA)
            .map(|c| format!("dla alloc-test {} --extra {c}", manifest.id))
            .unwrap_or_default()
    } else {
        let count = pace::largest_count(pace, usable, iterations, |c| vec![at(c, step)]);
        let by_step = pace::largest_step(pace, usable, step, |s| vec![at(iterations, s)]);
        let mut parts = Vec::new();
        if let Some(c) = count {
            parts.push(format!("dla harness run {} --iterations {c}", manifest.id));
        }
        if let Some(s) = by_step {
            parts.push(format!(
                "dla harness gen --lang {} --driver --step {s} --iterations {iterations}   (a smaller step, same number of rounds)",
                manifest.runtime.as_str()
            ));
        }
        parts.join("   or   ")
    };
    let what = if alloc {
        format!("dla alloc-test {}", manifest.id)
    } else {
        format!("dla harness run {}", manifest.id)
    };
    ctx.time_budget_refusal(
        &what,
        estimate.ceil().max(1.0) as u64,
        usable.floor() as u64,
        &a.deadline,
        &suggestion,
    )
}

/// The refusal for a run that has no time left for its next point.
fn a_nothing_left(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    a: &Allowance,
    predicted: f64,
) -> Refusal {
    ctx.time_budget_refusal(
        &format!("dla harness run {}", manifest.id),
        predicted.ceil().max(1.0) as u64,
        a.usable().floor() as u64,
        &a.deadline,
        "",
    )
}

/// The refusal for a run whose estimate does not fit: names the estimate, what is left
/// and a smaller command. `spent` is what the points already run in this command took.
#[allow(clippy::too_many_arguments)]
fn too_long(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    opts: &RunOptions,
    allow: &Allowance,
    pace: &Pace,
    spent: f64,
    estimate: f64,
    first_k: u32,
) -> Refusal {
    let usable = allow.usable() + spent;
    let step = manifest.step;
    let alloc = opts.source_kind == SeriesSourceKind::AllocTest;
    let (what, suggestion) = if alloc {
        let base = manifest.warmup + opts.iterations.unwrap_or(manifest.iterations);
        let fit = pace::largest_count(pace, usable, opts.extra, |c| {
            (first_k..=base + c)
                .map(|k| (step * u64::from(k)) as f64)
                .collect()
        })
        .filter(|c| *c >= pace::MIN_EXTRA);
        (
            format!("dla alloc-test {}", manifest.id),
            fit.map(|c| format!("dla alloc-test {} --extra {c}", manifest.id))
                .unwrap_or_default(),
        )
    } else {
        let iterations = opts.iterations.unwrap_or(manifest.iterations);
        let count = pace::largest_count(pace, usable, iterations, |c| {
            (1..=manifest.warmup + c)
                .map(|k| (step * u64::from(k)) as f64)
                .collect()
        });
        let by_step = pace::largest_step(pace, usable, step, |s| {
            (1..=manifest.warmup + iterations)
                .map(|k| (s * u64::from(k)) as f64)
                .collect()
        });
        let mut parts = Vec::new();
        if let Some(c) = count {
            parts.push(format!("dla harness run {} --iterations {c}", manifest.id));
        }
        if let Some(s) = by_step {
            parts.push(format!(
                "dla harness gen --lang {} --step {s} --iterations {iterations}   (a smaller step, same number of points)",
                manifest.runtime.as_str()
            ));
        }
        (
            format!("dla harness run {}", manifest.id),
            parts.join("   or   "),
        )
    };
    ctx.time_budget_refusal(
        &what,
        estimate.ceil() as u64,
        usable.floor() as u64,
        &allow.deadline,
        &suggestion,
    )
}

/// Whether this run asks the agent of the harness's runtime for raw captures.
/// Whether a series of `manifest` with at least as many measured points as the gate needs
/// exists already (a run made with `--capture` after it is for the capture, not for the series).
fn earlier_full_series(ctx: &ToolCtx, manifest: &HarnessManifest) -> bool {
    use dla_core::series::{SERIES_DIR, SeriesFile};
    let need = dla_stats::GateThresholds::default().min_points as usize;
    let Ok(rd) = fs::read_dir(ctx.run_dir.join(SERIES_DIR)) else {
        return false;
    };
    rd.flatten().any(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        name.strip_suffix(".json")
            .and_then(|id| SeriesFile::load(&ctx.run_dir, id).ok())
            .is_some_and(|s| {
                s.source.run_harness() == Some(manifest.id.as_str())
                    && s.points.len().saturating_sub(s.warmup as usize) >= need
            })
    })
}

fn capture_active(manifest: &HarnessManifest, opts: &RunOptions) -> bool {
    !opts.capture.is_empty() && !capture::supported(manifest.runtime).is_empty()
}

/// Lists the capture files of the point `pe` after its process ended, using what the agent
/// said about them, and notes the captures that failed.
#[allow(clippy::too_many_arguments)]
fn gather_captures(
    ctx: &ToolCtx,
    paths: &Paths,
    pe: &PointEnv<'_>,
    pid: Option<u32>,
    file: &DumpFile,
    x: Option<f64>,
    killed: bool,
    run: &mut ModeRun,
) {
    let mut notes = AgentNotes::default();
    for r in file
        .records
        .iter()
        .filter(|r| pid.is_none() || r.dump.pid == pid)
    {
        if let Some(c) = &r.dump.captures {
            notes.records.push((r.dump.x, c.clone()));
        }
    }
    let label_dir = paths.out.join(&pe.label);
    let rel = paths.rel(ctx, &label_dir);
    let (files, left_out) = capture::gather(
        &label_dir,
        &rel,
        &pe.label,
        pid,
        &notes,
        x,
        killed,
        &paths.tools_dirs,
    );
    if !left_out.is_empty() {
        run.limitations.push(format!(
            "{}: {} capture file(s) were not listed because the agent did not confirm them (the process was killed or the capture failed): {}",
            pe.label,
            left_out.len(),
            clip(&left_out.join(", "), 160)
        ));
    }
    for (kind, error) in notes.errors() {
        run.limitations.push(format!(
            "{}: {kind} capture failed: {}",
            pe.label,
            clip(&error, 160)
        ));
    }
    for f in files.iter().filter(|f| {
        f.role
            .as_deref()
            .is_some_and(|r| r.contains(capture::LOST_ROW_ROLE))
    }) {
        let name = f.path.rsplit('/').next().unwrap_or(&f.path);
        run.limitations.push(format!(
            "{}: {name} was written whole before the kill; its round record was lost, so it is listed from the file itself",
            pe.label
        ));
    }
    pymemray::note(ctx, &notes.errors(), &files);
    run.captures.extend(files);
}

/// Whether the harness preloads the allocator shim into the program: only then can a point
/// be missing the shim's record. A JVM without a JNI library, Node and Python harnesses have
/// no shim, and their dumps hold no shim record by design.
fn shim_preloaded(manifest: &HarnessManifest) -> bool {
    manifest
        .run
        .env
        .iter()
        .any(|(k, v)| k == super::commands::preload_var() && v.contains("libdlashim"))
}

/// The limitation for a point whose measured process left no shim record with stacks; none
/// when the harness has no shim or the record was written.
fn shim_missing_note(
    label: &str,
    preloaded: bool,
    pid: Option<u32>,
    split: capture::ShimSplit,
) -> Option<String> {
    let capture::ShimSplit::Missing { others } = split else {
        return None;
    };
    if !preloaded {
        return None;
    }
    let who = pid.map_or_else(|| "the measured process".to_owned(), |p| format!("pid {p}"));
    let other = if others == 0 {
        String::new()
    } else {
        format!("; the {others} shim record(s) of other processes were not used in its place")
    };
    Some(format!(
        "{label}: {who} wrote no allocator shim record with stacks, so this point has no shim-dump.jsonl{other}"
    ))
}

/// Removes the shim file and the capture directory an earlier run left at a point, at the
/// start of a capturing run only: a run without `--capture` leaves them, since `captures.json`
/// still lists them.
fn clear_stale_capture_files(paths: &Paths, label: &str, capturing: bool) {
    if capturing {
        let dir = paths.out.join(label);
        let _ = fs::remove_file(dir.join(capture::SHIM_DUMP));
        let _ = fs::remove_dir_all(dir.join(capture::DIR));
    }
}

/// Writes the measured process's allocator shim record of a capturing point next to its dump
/// (see [`capture::split_shim_dump`]) and notes a point whose measured process left none. A
/// run without `--capture` leaves the file of an earlier capturing run alone: the commands in
/// `captures.json` still read it.
fn split_shim(
    manifest: &HarnessManifest,
    paths: &Paths,
    label: &str,
    opts: &RunOptions,
    pid: Option<u32>,
    run: &mut ModeRun,
) {
    if opts.capture.is_empty() {
        return;
    }
    let split = capture::split_shim_dump(&paths.out.join(label), pid);
    run.limitations.extend(shim_missing_note(
        label,
        shim_preloaded(manifest),
        pid,
        split,
    ));
}

/// The file an agent writes the phase it is in to, next to its dump file.
fn phase_path(dump: &Path) -> PathBuf {
    let mut s = dump.as_os_str().to_owned();
    s.push(".phase");
    PathBuf::from(s)
}

/// Deletes the phase file of an earlier process, so a timeout never reports a stale phase.
fn clear_phase(dump: &Path) {
    let _ = fs::remove_file(phase_path(dump));
}

/// The sentence a timeout adds to say where the killed process was: what its agent wrote last
/// (the import of the driver, a named hook, a named probe at a checkpoint), or that it wrote
/// nothing (agents of other runtimes, or a process stuck before the agent started).
fn phase_note(dump: &Path) -> String {
    match phase_line(dump) {
        Some(line) => format!("; it was killed in: {line}"),
        None => "; the agent recorded no phase, so where it was stuck is not known".to_owned(),
    }
}

/// What the agent wrote last into the phase file, when it wrote anything.
fn phase_line(dump: &Path) -> Option<String> {
    let text = fs::read_to_string(phase_path(dump)).ok()?;
    let line: String = text.trim().lines().next()?.chars().take(300).collect();
    (!line.is_empty()).then_some(line)
}

fn exit_note(label: &str, res: &ExecResult) -> Option<String> {
    match res.code {
        Some(0) => None,
        Some(c) => Some(format!("{label} exited with code {c}")),
        None => Some(format!("{label} ended without an exit code (signal)")),
    }
}

/// What the calibration run of a .NET heap point found.
#[derive(Clone)]
struct Calibration {
    /// Seconds the calibration process took.
    secs: f64,
    /// The length of the run in milliseconds on the agent's clock, when the run gave it.
    run_ms: Option<f64>,
    /// The bytes the run allocated (`dotnet.allocated_bytes` of its exit record), when it gave them.
    allocated: Option<f64>,
    /// When `Main` started, ms on the agent's clock (the start-up hook's last statement).
    main_start_ms: Option<f64>,
    /// The bytes allocated when `Main` started.
    main_start_bytes: Option<f64>,
    /// When `Main` had allocated half of its bytes (the sampler's pairs), ms.
    half_ms: Option<f64>,
    /// Why there is no length.
    failure: Option<String>,
}

impl Calibration {
    /// The time `Main` ran, ms (its end less its start), when the run stamped its start.
    fn main_ms(&self) -> Option<f64> {
        let (end, start) = (self.run_ms?, self.main_start_ms?);
        (end > start).then_some(end - start)
    }

    /// The bytes `Main` allocated: the whole run's less the bytes at its start.
    fn main_bytes(&self) -> Option<f64> {
        dump_plan::main_bytes(self.allocated, self.main_start_bytes)
    }
}

/// Runs the point of `pe` once more with no capture: the same command and environment, its own
/// dump file and log (label `<label>-cal`), never a point of the series. The length of that run
/// (`in_run.end_ms` of its exit record) says when the capture run takes its in-run heap dump.
fn calibrate(
    ctx: &ToolCtx,
    pe: &PointEnv<'_>,
    paths: &Paths,
    timeout: Duration,
) -> Result<Calibration, Refusal> {
    let label = format!("{}-cal", pe.label);
    let cal = PointEnv {
        manifest: pe.manifest,
        paths,
        label: label.clone(),
        mode: pe.mode,
        n: pe.n,
        purge: None,
        rounds: 0,
        capture: None,
        dumps: pe.dumps,
    };
    let dump = cal.dump_path();
    if let Some(d) = dump.parent() {
        fs::create_dir_all(d).map_err(|e| io_refusal(d, e))?;
    }
    let _ = fs::remove_file(&dump);
    clear_phase(&dump);
    let command = subst(
        &pe.manifest.run.argv.join(" "),
        &[("n", pe.n.to_string()), ("label", label.clone())],
    );
    let spec = cal.exec_spec(timeout, &command, &[]);
    let res = exec(ctx, &spec)?;
    let secs = res.wall_ms as f64 / 1000.0;
    let log = paths.rel(ctx, &spec.log);
    let failed = |why: String| Calibration {
        secs,
        run_ms: None,
        allocated: None,
        main_start_ms: None,
        main_start_bytes: None,
        half_ms: None,
        failure: Some(format!("{why} (log {log})")),
    };
    if let Some(e) = &res.spawn_error {
        return Ok(failed(e.clone()));
    }
    if res.timed_out {
        return Ok(failed(format!(
            "it did not finish in {} s and was killed",
            timeout.as_secs()
        )));
    }
    if res.code != Some(0) {
        return Ok(failed(
            exit_note(&label, &res).unwrap_or_else(|| format!("{label} did not exit cleanly")),
        ));
    }
    let file = dumps::read_dumps(&dump);
    let chosen = dumps::select_measured(&file, pe.manifest.runtime, Some(pe.n));
    let end = chosen
        .as_ref()
        .and_then(|s| s.rec.dump.in_run.as_ref().and_then(|i| i.end_ms))
        .filter(|ms| ms.is_finite() && *ms > 0.0);
    let allocated = chosen
        .as_ref()
        .and_then(|s| s.rec.value("dotnet.allocated_bytes"))
        .filter(|b| b.is_finite() && *b > 0.0);
    let main_start_ms = chosen
        .as_ref()
        .and_then(|s| s.rec.dump.main_start_ms)
        .filter(|ms| ms.is_finite() && *ms >= 0.0);
    let main_start_bytes = chosen
        .as_ref()
        .and_then(|s| s.rec.dump.main_start_bytes)
        .map(|b| b as f64);
    let half_ms = chosen
        .as_ref()
        .and_then(|s| s.rec.dump.in_run.as_ref().and_then(|i| i.half_ms))
        .filter(|ms| ms.is_finite() && *ms > 0.0);
    Ok(match end {
        Some(ms) => Calibration {
            secs,
            run_ms: Some(ms),
            allocated,
            main_start_ms,
            main_start_bytes,
            half_ms,
            failure: None,
        },
        None => failed("its exit record has no in-run end time".to_owned()),
    })
}

/// Whether point `k` of a command-mode series runs a calibration run first.
fn calibrating_point(
    manifest: &HarnessManifest,
    opts: &RunOptions,
    heavy: &std::collections::BTreeSet<u32>,
    k: u32,
) -> bool {
    manifest.runtime == dla_core::runtime::Runtime::Dotnet
        && opts.capture.heap
        && heavy.contains(&k)
}

/// The `DLA_CAPTURE_AT_MS` of a point whose calibration run lasted `run_ms`.
fn capture_at_ms(run_ms: f64) -> u64 {
    ((dla_core::harness::CAPTURE_AT_FRACTION * run_ms).round() as u64).max(1)
}

/// The environment that sets when a point's in-run heap dump is taken. The time
/// (`DLA_CAPTURE_AT_MS`) always goes: it times the connection to the runtime, and it is the
/// whole rule when the calibration run gave no allocated bytes. With the bytes, the dump is
/// taken by work done: `DLA_CAPTURE_AT_ALLOC` is the same fraction of what the calibration
/// run allocated, so a run that is slower or faster than its calibration run is still frozen
/// at the same share of its work.
fn capture_env(run_ms: f64, allocated: Option<f64>) -> Vec<(&'static str, String)> {
    let mut env = vec![(
        dla_core::harness::ENV_CAPTURE_AT_MS,
        capture_at_ms(run_ms).to_string(),
    )];
    if let Some(b) = allocated {
        let at = (dla_core::harness::CAPTURE_AT_FRACTION * b).round() as u64;
        env.push((
            dla_core::harness::ENV_CAPTURE_AT_ALLOC,
            at.max(1).to_string(),
        ));
        // The calibration run's own bytes, so the agent's note says how far into its work the
        // process was when the dump froze it.
        if b.is_finite() && b >= 0.5 {
            env.push((
                dla_core::harness::ENV_CAPTURE_CAL_ALLOC,
                (b.round() as u64).to_string(),
            ));
        }
    }
    env
}

/// The part of `Main`'s work and time at which the rerun of a point asks for its in-run heap
/// dump, when the first dump was frozen after `Main` returned (30%, see
/// [`dump_plan::RETRY_AT_FRACTION`]).
const RETRY_AT_FRACTION: f64 = dump_plan::RETRY_AT_FRACTION;

/// What the capture note of a point whose in-run heap dump froze after `Main` returned says
/// about the dump.
#[derive(Debug, PartialEq)]
struct AfterMain {
    /// The time the dump was requested at (ms into the run), when the note's role says it.
    requested_ms: Option<u64>,
    /// Bytes the process had allocated before `Main` started.
    alloc_start: Option<u64>,
}

/// Reads the heap capture note of the measured record of `file`: `Some` when the agent marked
/// the in-run dump as frozen after `Main` returned (`after_main`).
fn retry_after_main(
    file: &dumps::DumpFile,
    runtime: dla_core::runtime::Runtime,
    n: u64,
) -> Option<AfterMain> {
    let sel = dumps::select_measured(file, runtime, Some(n))?;
    let note = sel
        .rec
        .dump
        .captures
        .as_ref()?
        .iter()
        .find(|c| c.kind.as_deref() == Some("heap") && c.after_main == Some(true))?;
    let requested_ms = note.role.as_deref().and_then(|r| {
        let rest = r.split("requested in the run at ").nth(1)?;
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    });
    Some(AfterMain {
        requested_ms,
        alloc_start: note.alloc_start,
    })
}

/// Whether the rerun of a point whose in-run heap dump froze after `Main` returned may run:
/// at least twice the first run's length must be left before the deadline. `usable_secs` is
/// read after the first run, so the clock has already counted it. With no deadline (`None`)
/// it always may.
fn retry_has_time(usable_secs: Option<f64>, first_run_secs: f64) -> bool {
    usable_secs.is_none_or(|u| u >= 2.0 * first_run_secs)
}

/// The environment of the rerun of a point whose in-run heap dump froze after `Main` returned,
/// when the calibration run did not stamp the start of `Main` (an old agent): the dump is asked
/// for at [`RETRY_AT_FRACTION`] of the calibration run's work (counted from the bytes allocated
/// before `Main` started, when the note has them) and of its time. A calibration run that
/// stamped `Main`'s start gives [`retry_share_env`].
fn retry_env(run_ms: f64, allocated: f64, alloc_start: Option<u64>) -> Vec<(&'static str, String)> {
    let at_ms = ((RETRY_AT_FRACTION * run_ms).round() as u64).max(1);
    let mut env = vec![(dla_core::harness::ENV_CAPTURE_AT_MS, at_ms.to_string())];
    let start = alloc_start.map(|s| s as f64).filter(|s| allocated > *s);
    let at = match start {
        Some(s) => s + RETRY_AT_FRACTION * (allocated - s),
        None => RETRY_AT_FRACTION * allocated,
    };
    env.push((
        dla_core::harness::ENV_CAPTURE_AT_ALLOC,
        (at.round() as u64).max(1).to_string(),
    ));
    if allocated.is_finite() && allocated >= 0.5 {
        env.push((
            dla_core::harness::ENV_CAPTURE_CAL_ALLOC,
            (allocated.round() as u64).to_string(),
        ));
    }
    env
}

/// The environment of the rerun of a point (or of a dump-only process) whose in-run heap dump
/// froze after `Main` returned: a [`RETRY_AT_FRACTION`] share of the calibration run's `Main`
/// bytes and time, counted from the rerun's own start of `Main`.
fn retry_share_env(cal: &Calibration, alloc_start: Option<u64>) -> Vec<(&'static str, String)> {
    match (cal.main_ms(), cal.run_ms, cal.allocated) {
        (Some(ms), _, _) => dump_plan::share_env(RETRY_AT_FRACTION, ms, cal.main_bytes()),
        (None, Some(run), Some(bytes)) => retry_env(run, bytes, alloc_start),
        (None, Some(run), None) => vec![(
            dla_core::harness::ENV_CAPTURE_AT_MS,
            ((RETRY_AT_FRACTION * run).round() as u64)
                .max(1)
                .to_string(),
        )],
        (None, None, _) => Vec::new(),
    }
}

/// What the calibration run of a heavy point left for the dump phase.
struct CalPoint {
    n: u64,
    /// Seconds the calibration process took.
    secs: f64,
    /// Bytes `Main` allocated.
    main_bytes: Option<f64>,
}

/// Where the heap dumps of the series are taken, and what the dump phase needs.
#[derive(Default)]
struct DumpState {
    /// Decided at the first heavy point's calibration: `Some(true)` the dumps are taken in
    /// dump-only processes (that point is too short for a dump while `Main` runs), `Some(false)`
    /// in the measured runs; `None` before it.
    dump_only: Option<bool>,
    cals: Vec<CalPoint>,
    /// The heavy points whose measured run finished.
    done: Vec<u32>,
}

/// Removes the directories of the dump-only processes of an earlier run (`p*-dump-native`).
fn clear_dump_dirs(paths: &Paths) {
    let Ok(rd) = fs::read_dir(&paths.out) else {
        return;
    };
    for e in rd.flatten() {
        if capture::is_dump_label(&e.file_name().to_string_lossy()) {
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

/// The measured point `label` of a dump-only process: the heap capture alone, at `n`.
fn dump_point_env<'a>(
    manifest: &'a HarnessManifest,
    paths: &'a Paths,
    mode: KeyMode,
    label: String,
    n: u64,
    dumps: u32,
) -> PointEnv<'a> {
    PointEnv {
        manifest,
        paths,
        label,
        mode,
        n,
        purge: None,
        rounds: 0,
        capture: Some((
            CaptureSet {
                heap: true,
                ..CaptureSet::default()
            },
            true,
        )),
        dumps,
    }
}

/// Where the heap note of a dump-only process says its dump froze, and at what share of `Main`'s
/// work. A heap capture with no request time is an exit capture: the process ended before the
/// request went out.
fn heap_landing(
    file: &DumpFile,
    runtime: dla_core::runtime::Runtime,
    n: u64,
) -> (dump_plan::Landing, Option<f64>) {
    use dump_plan::Landing;
    let Some(sel) = dumps::select_measured(file, runtime, Some(n)) else {
        return (Landing::NoDump, None);
    };
    let Some(note) = sel
        .rec
        .dump
        .captures
        .as_ref()
        .and_then(|c| c.iter().find(|c| c.kind.as_deref() == Some("heap")))
    else {
        return (Landing::NoDump, None);
    };
    if note.error.is_some() || note.file.is_none() {
        return (Landing::NoDump, None);
    }
    let share = dump_plan::realised_share(
        note.alloc_frozen,
        note.main_start_bytes,
        note.cal_main_bytes,
    );
    if note.after_main == Some(true) || note.requested_ms.is_none() {
        return (Landing::AfterMain, share);
    }
    (Landing::InMain(share), share)
}

/// One dump-only process that ran.
struct DumpRun {
    res: ExecResult,
    file: DumpFile,
    landing: dump_plan::Landing,
    share: Option<f64>,
    secs: f64,
}

impl DumpRun {
    /// Why the process is dropped (no dump is read from it), when it is.
    fn dropped(&self) -> Option<String> {
        if let Some(e) = &self.res.spawn_error {
            return Some(e.clone());
        }
        if self.res.timed_out {
            return Some("it did not finish in its time and was killed".to_owned());
        }
        match self.res.code {
            Some(0) => None,
            Some(c) => Some(format!("it exited with code {c}")),
            None => Some("it ended without an exit code (signal)".to_owned()),
        }
    }
}

/// Runs the dump-only process `label` at `n`, with `env` on top of the capture environment.
#[allow(clippy::too_many_arguments)]
fn exec_dump(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    paths: &Paths,
    mode: KeyMode,
    label: &str,
    n: u64,
    dumps: u32,
    timeout: Duration,
    env: &[(&'static str, String)],
    run: &mut ModeRun,
) -> Result<DumpRun, Refusal> {
    let pe = dump_point_env(manifest, paths, mode, label.to_owned(), n, dumps);
    let dump = pe.dump_path();
    if let Some(d) = dump.parent() {
        fs::create_dir_all(d).map_err(|e| io_refusal(d, e))?;
    }
    let _ = fs::remove_file(&dump);
    clear_phase(&dump);
    let command = subst(
        &manifest.run.argv.join(" "),
        &[("n", n.to_string()), ("label", label.to_owned())],
    );
    let spec = pe.exec_spec(timeout, &command, env);
    let res = exec(ctx, &spec)?;
    // Its own counter: a dump-only process is no point of the series (not in `processes`,
    // `exits`, `failed_exits`, the detectors, the coverage or the pace).
    run.dump_processes += 1;
    let log = paths.rel(ctx, &spec.log);
    if !run.logs.contains(&log) {
        run.logs.push(log);
    }
    let file = dumps::read_dumps(&dump);
    let (landing, share) = heap_landing(&file, manifest.runtime, n);
    let secs = res.wall_ms as f64 / 1000.0;
    Ok(DumpRun {
        res,
        file,
        landing,
        share,
        secs,
    })
}

/// The heap dumps of a series whose first heavy point is too short for a dump while `Main`
/// runs, taken in separate dump-only processes at `n = m * n_k` of each heavy point `k`
/// (see [`dump_plan`]). The measured series is already written: this adds capture files only.
///
/// `m` is the smallest of 2, 3, 4, 6, 8 that lands at the first heavy point (its dump froze
/// while `Main` ran), with no retry at a lower share; the other points use the same `m` and get
/// one retry at 30% of `Main`'s work when theirs froze after `Main` returned. A process's
/// bytes target is an affine fit of `Main`'s bytes against n over the calibrations. The cost is
/// projected from a fit over the calibrations and checked before every process; after each process the projections of the rest are multiplied by the larger of the factor so far and its actual/projected time (a ratio rescale, never below 1: no fit is made over the dump processes, so the projection stays pessimistic).
#[allow(clippy::too_many_arguments)]
fn run_dump_processes(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    opts: &RunOptions,
    paths: &Paths,
    mode: KeyMode,
    base_timeout: Duration,
    allow: Option<&Allowance>,
    dumps: u32,
    st: &DumpState,
    run: &mut ModeRun,
) -> Result<(), Refusal> {
    use dump_plan::{Affine, Landing, TimeFit};
    let _ = opts;
    let mut ks = st.done.clone();
    ks.sort_unstable();
    ks.dedup();
    let n_of = |k: u32| manifest.step.saturating_mul(u64::from(k));
    let series_max = ks.last().map_or(0, |k| n_of(*k));
    let Some(&k1) = ks.first() else {
        run.limitations.push(
            "no heavy point of the series finished, so no dump-only process was run for the heap dumps"
                .to_owned(),
        );
        return Ok(());
    };
    let need = dump_plan::MIN_DUMP_PROCESSES.min(ks.len());
    let share = dla_core::harness::CAPTURE_AT_FRACTION;
    let bytes_pairs: Vec<(f64, f64)> = st
        .cals
        .iter()
        .filter_map(|c| c.main_bytes.map(|b| (c.n as f64, b)))
        .collect();
    let bytes_fit = Affine::fit(&bytes_pairs);
    let time_pairs: Vec<(f64, f64)> = st.cals.iter().map(|c| (c.n as f64, c.secs)).collect();
    let fit = TimeFit::fit(&time_pairs).or_else(|| {
        // One calibration (or one n): the whole time taken as quadratic in n.
        st.cals.iter().max_by_key(|c| c.n).map(|c| TimeFit {
            a: 0.0,
            b: c.secs / (c.n as f64).powi(2),
            e: 2.0,
        })
    });
    let Some(fit) = fit else {
        run.limitations.push(
            "no calibration run of a heavy point gave a time, so the dump-only processes were not run and the heap dumps are missing"
                .to_owned(),
        );
        return Ok(());
    };
    let est_bytes = |n: f64| bytes_fit.map(|f| f.at(n));
    let est_ms = |n: f64| (fit.at(n) * 1000.0).max(1.0);
    let free = dump_plan::free_memory();
    let rungs = dump_plan::ladder(|m| {
        dump_plan::memory_ok(
            est_bytes(f64::from(m) * series_max as f64).unwrap_or(0.0),
            free,
        )
    });
    if rungs.is_empty() {
        run.limitations.push(format!(
            "the dump-only processes were not run: at 2 times the largest n of the series ({}) Main would allocate about {:.0} MB, over half of the {} MB of free memory, so the heap dumps are missing",
            series_max,
            est_bytes(2.0 * series_max as f64).unwrap_or(0.0) / 1_048_576.0,
            free.map_or(0, |f| f / 1_048_576)
        ));
        return Ok(());
    }
    let usable = || allow.map_or(f64::INFINITY, Allowance::usable);
    let timeout_for = || allow.map_or(base_timeout, |a| a.cap(base_timeout).0);
    let write = dump_plan::DUMP_WRITE_SECS;
    let scaled = |scale: f64| TimeFit {
        a: fit.a * scale,
        b: fit.b * scale,
        e: fit.e,
    };
    let list = |m: u32, from: usize| -> Vec<(u32, f64)> {
        ks[from..]
            .iter()
            .map(|k| (*k, (u64::from(m) * n_of(*k)) as f64))
            .collect()
    };
    // Fewer than three that can finish: none, and the series says so.
    let first_try = dump_plan::plan_dumps(&list(rungs[0], 0), &fit, write, usable(), need);
    if first_try.len() < need {
        run.limitations.push(format!(
            "the dump-only processes for the heap dumps were not run: at {} times n the {} of them need about {:.0} s together and {:.0} s remain before the {}, which would not finish three dumps; the heap dumps are missing",
            rungs[0],
            ks.len(),
            ks.iter()
                .map(|k| fit.at((u64::from(rungs[0]) * n_of(*k)) as f64) + write)
                .sum::<f64>(),
            usable().min(1e9),
            allow.map_or("run deadline", |a| a.deadline.as_str())
        ));
        return Ok(());
    }
    let env_for = |m: u32, n_d: u64, share: f64| {
        let nf = n_d as f64;
        let mut env = dump_plan::dump_env(share, m, est_ms(nf), est_bytes(nf).unwrap_or(0.0));
        if est_bytes(nf).is_none() {
            // The calibrations gave no bytes: the time decides.
            env.retain(|(k, _)| {
                *k != dla_core::harness::ENV_CAPTURE_MAIN_ALLOC
                    && *k != dla_core::harness::ENV_CAPTURE_CAL_MAIN_ALLOC
            });
        }
        env
    };
    let mut scale = 1.0_f64;
    let mut taken: Vec<(u32, u64, Option<f64>)> = Vec::new();
    let mut dropped: Vec<String> = Vec::new();
    let mut attempts: Vec<String> = Vec::new();
    let mut m_used = 0u32;

    // The first heavy point: the smallest m of the ladder that lands.
    let label1 = capture::dump_label(k1);
    let mut stop_all = false;
    for &m in &rungs {
        let n_d = u64::from(m) * n_of(k1);
        let projected = (scaled(scale).at(n_d as f64) + write * scale).max(0.0);
        if usable() < projected {
            attempts.push(format!(
                "m={m} (n={n_d}) was not run: it needs about {projected:.0} s and {:.0} s remain before the {}",
                usable().min(1e9),
                allow.map_or("run deadline", |a| a.deadline.as_str())
            ));
            if m_used > 0 {
                // The earlier attempt froze after Main returned and was not gathered: it takes
                // no dump of this point, and its files (a dump of about 150 MB) are not kept.
                let _ = fs::remove_dir_all(paths.out.join(&label1));
                run.dump_dropped += 1;
            }
            break;
        }
        // The directory of the label holds one attempt only: an earlier one appears in the notes.
        let _ = fs::remove_dir_all(paths.out.join(&label1));
        let d = exec_dump(
            ctx,
            manifest,
            paths,
            mode,
            &label1,
            n_d,
            dumps,
            timeout_for(),
            &env_for(m, n_d, share),
            run,
        )?;
        scale = dump_plan::rescale(scale, d.secs, projected);
        m_used = m;
        if let Some(why) = d.dropped() {
            // No retry at a higher m: the process did not fail for want of length.
            run.dump_dropped += 1;
            dropped.push(format!("{label1} (m={m}, n={n_d}): {why}"));
            let _ = fs::remove_dir_all(paths.out.join(&label1).join(capture::DIR));
            break;
        }
        let last_rung = dump_plan::next_rung(&rungs, m).is_none();
        if d.landing.landed() || last_rung || d.landing == Landing::NoDump {
            if !d.landing.landed() {
                attempts.push(format!(
                    "m={m} (n={n_d}): {}",
                    if d.landing == Landing::NoDump {
                        "no heap dump was written"
                    } else {
                        "the dump froze after Main returned and no larger factor is left; it is kept as an exit dump"
                    }
                ));
            }
            let pe = dump_point_env(manifest, paths, mode, label1.clone(), n_d, dumps);
            let pid =
                dumps::select_measured(&d.file, manifest.runtime, Some(n_d)).and_then(|s| s.pid);
            gather_captures(ctx, paths, &pe, pid, &d.file, Some(n_d as f64), false, run);
            taken.push((k1, n_d, d.share));
            stop_all = d.landing == Landing::NoDump;
            break;
        }
        attempts.push(format!(
            "m={m} (n={n_d}): the dump froze after Main returned (at {} of Main's work); the next factor was tried",
            d.share.map_or("an unknown share".to_owned(), |s| format!("{:.0}%", s * 100.0))
        ));
    }
    if m_used == 0 || stop_all {
        run.limitations.push(format!(
            "{label1}: the dump-only processes for the heap dumps stopped at the first heavy point ({}); the heap dumps of the other points were not taken",
            if attempts.is_empty() { "it could not run in the time left".to_owned() } else { attempts.join("; ") }
        ));
        if m_used > 0 {
            run.dump_scale = Some(m_used);
        }
        return Ok(());
    }
    let m = m_used;
    // The others, at the same m, in ascending k.
    for (at, &k) in ks.iter().enumerate().skip(1) {
        let n_d = u64::from(m) * n_of(k);
        let remaining = list(m, at);
        let plan = dump_plan::plan_dumps(
            &remaining,
            &scaled(scale),
            write * scale,
            usable(),
            need.saturating_sub(taken.len()),
        );
        if !plan.contains(&k) {
            let left: Vec<String> = ks[at..].iter().map(|k| capture::dump_label(*k)).collect();
            dropped.push(format!(
                "{} left out for time: {} needs about {:.0} s and {:.0} s remain before the {}",
                left.join(", "),
                capture::dump_label(k),
                scaled(scale).at(n_d as f64) + write * scale,
                usable().min(1e9),
                allow.map_or("run deadline", |a| a.deadline.as_str())
            ));
            run.dump_dropped += left.len() as u32;
            break;
        }
        let label = capture::dump_label(k);
        let projected = scaled(scale).at(n_d as f64) + write * scale;
        let _ = fs::remove_dir_all(paths.out.join(&label));
        let mut d = exec_dump(
            ctx,
            manifest,
            paths,
            mode,
            &label,
            n_d,
            dumps,
            timeout_for(),
            &env_for(m, n_d, share),
            run,
        )?;
        scale = dump_plan::rescale(scale, d.secs, projected);
        if d.dropped().is_none() && d.landing == Landing::AfterMain {
            // One retry at the same n, asking for the dump at 30% of Main's work, or more when
            // that would sort it before the dump taken before it (x is n_dump times the share).
            let retry_at = dump_plan::retry_share(
                taken.last().and_then(|t| t.2.map(|s| s * t.1 as f64)),
                n_d,
                share,
            );
            let again = scaled(scale).at(n_d as f64) + write * scale;
            if retry_at.is_none() {
                dropped.push(format!(
                    "{label}: the dump froze after Main returned and a retry could not freeze it at a share that keeps the dumps in the order of their work: it is kept as an exit dump"
                ));
            } else if usable() < again {
                dropped.push(format!(
                    "{label}: the dump froze after Main returned and the retry needs about {again:.0} s with {:.0} s left: it is kept as an exit dump",
                    usable().min(1e9)
                ));
            } else if let Some(retry) = retry_at {
                run.limitations.push(format!(
                    "{label}: the dump froze after Main returned (n={n_d}); the process ran again with the dump requested at {:.0}% of Main's work",
                    retry * 100.0
                ));
                let _ = fs::remove_dir_all(paths.out.join(&label));
                let again_run = exec_dump(
                    ctx,
                    manifest,
                    paths,
                    mode,
                    &label,
                    n_d,
                    dumps,
                    timeout_for(),
                    &env_for(m, n_d, retry),
                    run,
                )?;
                scale = dump_plan::rescale(scale, again_run.secs, again);
                d = again_run;
            }
        }
        if let Some(why) = d.dropped() {
            run.dump_dropped += 1;
            dropped.push(format!("{label} (n={n_d}): {why}"));
            let _ = fs::remove_dir_all(paths.out.join(&label).join(capture::DIR));
            continue;
        }
        if d.landing == Landing::NoDump {
            // A process that wrote no heap dump takes none: it is no taken dump.
            run.dump_dropped += 1;
            dropped.push(format!("{label} (n={n_d}): no heap dump was written"));
            let _ = fs::remove_dir_all(paths.out.join(&label).join(capture::DIR));
            continue;
        }
        let pe = dump_point_env(manifest, paths, mode, label.clone(), n_d, dumps);
        let pid = dumps::select_measured(&d.file, manifest.runtime, Some(n_d)).and_then(|s| s.pid);
        gather_captures(ctx, paths, &pe, pid, &d.file, Some(n_d as f64), false, run);
        taken.push((k, n_d, d.share));
    }
    if !taken.is_empty() {
        run.dump_scale = Some(m);
    }
    // What was done, in the plain words of the other limitation lines.
    let shares: Vec<String> = taken
        .iter()
        .map(|(k, n, s)| {
            format!(
                "{} n={n} {}",
                capture::dump_label(*k),
                s.map_or("share unknown".to_owned(), |s| format!(
                    "froze at {:.0}% of Main's work",
                    s * 100.0
                ))
            )
        })
        .collect();
    run.limitations.push(format!(
        "the heap dumps of this series were taken in separate dump-only processes at m={m} times n of each heavy point (the measured runs took none): {}{}; each ran only until its dump was written, and n beyond the series' largest ({series_max}) was run, up to {}; their bytes target was an affine fit of Main's bytes against n over {} calibration(s)",
        shares.join("; "),
        if attempts.is_empty() {
            String::new()
        } else {
            format!(" (first heavy point: {})", attempts.join("; "))
        },
        taken.iter().map(|t| t.1).max().unwrap_or(0),
        bytes_pairs.len()
    ));
    if !dropped.is_empty() {
        run.limitations.push(format!(
            "dump-only processes dropped: {}",
            dropped.join("; ")
        ));
    }
    Ok(())
}

/// Seconds the calibration runs of the heavy points `ks` add, estimated as one more run of each.
fn calibration_extra(
    manifest: &HarnessManifest,
    opts: &RunOptions,
    heavy: &std::collections::BTreeSet<u32>,
    pace: &Pace,
    ks: impl Iterator<Item = u32>,
) -> f64 {
    ks.filter(|k| calibrating_point(manifest, opts, heavy, *k))
        .map(|k| pace.predict(manifest.step.saturating_mul(u64::from(k)) as f64))
        .sum()
}

#[allow(clippy::too_many_arguments)]
fn run_command_mode(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    opts: &RunOptions,
    paths: &Paths,
    mode: KeyMode,
    timeout: Duration,
    allow: Option<&Allowance>,
    pace: &mut Pace,
) -> Result<ModeRun, Refusal> {
    let iterations = opts.iterations.unwrap_or(manifest.iterations);
    let total = manifest.warmup + iterations + opts.extra;
    let first = opts.first_point.max(1);
    let mut run = ModeRun::default();
    let mut spent = 0.0_f64;
    let size = |k: u32| manifest.step.saturating_mul(u64::from(k)) as f64;
    // Known pace (an earlier series of this harness): refuse before the first point.
    let mut decided = !pace.is_empty();
    let dumps = opts.capture_dumps.unwrap_or(capture::DEFAULT_DUMPS);
    let heavy = capture::select_points(total, manifest.warmup, dumps);
    if let Some(a) = allow
        && !pace.is_empty()
    {
        let estimate = pace.total((first..=total).map(size))
            + calibration_extra(manifest, opts, &heavy, pace, first..=total);
        if estimate > a.usable() {
            return Err(too_long(ctx, manifest, opts, a, pace, 0.0, estimate, first));
        }
    }
    let mut kept_warm = 0;
    let capturing = capture_active(manifest, opts);
    let base_timeout = timeout;
    // A dump-only process of an earlier run is no point of this one.
    if capturing {
        clear_dump_dirs(paths);
    }
    let mut dump_state = DumpState::default();
    for k in first..=total {
        let n = manifest.step.saturating_mul(u64::from(k));
        let label = format!("p{k}-{}", mode.as_str());
        let last = k == total;
        let (timeout, capped) = match allow {
            Some(a) => {
                let usable = a.usable();
                // A heavy .NET point runs twice: the calibration run, then the capture run.
                let predicted = pace.predict(n as f64)
                    * if calibrating_point(manifest, opts, &heavy, k) {
                        2.0
                    } else {
                        1.0
                    };
                if usable < 1.0 || (!pace.is_empty() && predicted > usable) {
                    if run.processes == 0 {
                        return Err(a_nothing_left(ctx, manifest, a, predicted));
                    }
                    run.partial.push(format!(
                        "stopped before point {label} (n={n}): it needs about {} s and {} s remain before the {}; the series ends at the previous point",
                        predicted.ceil() as u64,
                        usable.floor() as u64,
                        a.deadline
                    ));
                    break;
                }
                a.cap(timeout)
            }
            None => (timeout, false),
        };
        let mut pe = PointEnv {
            manifest,
            paths,
            label: label.clone(),
            mode,
            n,
            purge: if last { opts.purge.as_deref() } else { None },
            rounds: 0,
            capture: capturing.then_some((opts.capture, heavy.contains(&k))),
            dumps,
        };
        let dump = pe.dump_path();
        if let Some(d) = dump.parent() {
            fs::create_dir_all(d).map_err(|e| io_refusal(d, e))?;
        }
        let _ = fs::remove_file(&dump);
        clear_phase(&dump);
        clear_stale_capture_files(paths, &label, capturing);
        let command = subst(
            &manifest.run.argv.join(" "),
            &[("n", n.to_string()), ("label", label.clone())],
        );
        // A .NET heap point learns the length of its run first and takes its in-run heap dump
        // at a fixed part of it (the harness's `DLA_CAPTURE_AT_MS`).
        let mut env_extra: Vec<(&str, String)> = Vec::new();
        let mut timeout = timeout;
        let mut capped = capped;
        // The calibration run, for the rerun of a point whose dump froze after Main returned.
        let mut cal_run: Option<Calibration> = None;
        // Read before the capture set is cut: calibration does not depend on the measured run
        // taking the heap dump (it does not, when the dump is taken in a dump-only process).
        let needs_cal = pe.calibrates();
        if needs_cal {
            let cal = calibrate(ctx, &pe, paths, timeout)?;
            let cal_secs = cal.secs;
            // The first heavy point (the shortest) decides where the series takes its dumps.
            if dump_state.dump_only.is_none() {
                let verdict = cal
                    .run_ms
                    .and_then(|end| dump_plan::judge(cal.main_start_ms, end, cal.half_ms));
                match verdict {
                    Some(v) => {
                        dump_state.dump_only = Some(v.too_short);
                        run.limitations.push(v.line(&label));
                    }
                    None => {
                        dump_state.dump_only = Some(false);
                        if cal.run_ms.is_none() {
                            run.limitations.push(format!(
                                "{label}: the length of Main is not known (the calibration run failed), so whether a dump can freeze while it runs is not known: the heap dumps are taken in the measured runs, and one may freeze after Main returned"
                            ));
                        }
                    }
                }
            }
            let dump_only = dump_state.dump_only == Some(true);
            match (cal.run_ms, cal.failure.clone()) {
                (Some(ms), _) => {
                    let pct = dla_core::harness::CAPTURE_AT_FRACTION * 100.0;
                    if let Some(main_ms) = cal.main_ms() {
                        // The targets are shares of Main's own work; the agent counts them from its
                        // own start of Main.
                        let bytes = cal.main_bytes();
                        env_extra.extend(dump_plan::share_env(
                            dla_core::harness::CAPTURE_AT_FRACTION,
                            main_ms,
                            bytes,
                        ));
                        let what = if dump_only {
                            "the histogram round"
                        } else {
                            "the in-run heap dump"
                        };
                        run.limitations.push(match bytes {
                            Some(b) => format!(
                                "{label}: {what} was set for when Main had allocated {} bytes, {pct:.0}% of the {b:.0} bytes Main allocated in the calibration run of this point",
                                (dla_core::harness::CAPTURE_AT_FRACTION * b).round() as u64,
                            ),
                            None => format!(
                                "{label}: {what} was set for {} ms after Main started, {pct:.0}% of the {main_ms:.0} ms Main ran in the calibration run of this point (its exit record had no allocated bytes)",
                                (dla_core::harness::CAPTURE_AT_FRACTION * main_ms).round() as u64,
                            ),
                        });
                    } else {
                        // No stamp of Main's start (an agent from before it): absolute targets.
                        env_extra.extend(capture_env(ms, cal.allocated));
                        run.limitations.push(match cal.allocated {
                            Some(b) => format!(
                                "{label}: the in-run heap dump was set for when the run had allocated {} bytes, {pct:.0}% of the {b:.0} bytes the calibration run of this point allocated",
                                (dla_core::harness::CAPTURE_AT_FRACTION * b).round() as u64,
                            ),
                            None => format!(
                                "{label}: the in-run heap dump was set for {} ms, {pct:.0}% of the {ms:.0} ms the calibration run of this point lasted (its exit record had no allocated bytes)",
                                capture_at_ms(ms),
                            ),
                        });
                    }
                    if dump_only {
                        dump_state.cals.push(CalPoint {
                            n,
                            secs: cal_secs,
                            main_bytes: cal.main_bytes(),
                        });
                    }
                    if cal.allocated.is_some() {
                        cal_run = Some(cal.clone());
                    }
                }
                (None, why) => run.limitations.push(format!(
                    "{label}: the calibration run failed ({}); the in-run heap dump follows the agent's own schedule, which may fall after the run",
                    why.unwrap_or_default()
                )),
            }
            if dump_only {
                // The measured run takes no heap dump (it is taken in a dump-only process); its
                // histogram round still fires once, at the same share.
                if let Some((kinds, full)) = pe.capture {
                    pe.capture = Some((
                        CaptureSet {
                            heap: false,
                            ..kinds
                        },
                        full,
                    ));
                }
                cal_run = None;
            }
            if let Some(a) = allow {
                spent += cal_secs;
                (timeout, capped) = a.cap(base_timeout);
            }
        }
        let mut spec = pe.exec_spec(timeout, &command, &env_extra);
        let mut res = exec(ctx, &spec)?;
        run.processes += 1;
        let mut early_file = dumps::read_dumps(&dump);
        // A heap dump that was requested while Main ran but frozen after it returned cannot
        // see what Main's locals held: run the point once more with the dump asked for earlier.
        if res.code == Some(0)
            && !res.timed_out
            && res.spawn_error.is_none()
            && let Some(cal) = &cal_run
            && let Some(cal_ms) = cal.run_ms
            && let Some(am) = retry_after_main(&early_file, manifest.runtime, n)
        {
            let first_secs = res.wall_ms as f64 / 1000.0;
            let at = am
                .requested_ms
                .map_or_else(|| capture_at_ms(cal_ms).to_string(), |ms| ms.to_string());
            if !retry_has_time(allow.map(Allowance::usable), first_secs) {
                // Not enough time for another run: the first run's point stands as it is.
                run.limitations.push(format!(
                    "{label}: the in-run heap dump froze after Main returned (requested at {at} ms); the point was not run again: one run of it took {first_secs:.1} s and {:.1} s remain before the {}",
                    allow.map_or(0.0, Allowance::usable),
                    allow.map_or("run deadline", |a| a.deadline.as_str())
                ));
            } else {
                // The first run's log is kept apart: the rerun writes the log of the same label.
                let first_log = spec.log.with_file_name(format!("{label}-first.log"));
                // When the rename fails the rerun writes over the first log, which is then
                // listed once, as the rerun's, below.
                if fs::rename(&spec.log, &first_log).is_ok() {
                    run.logs.push(paths.rel(ctx, &first_log));
                    run.scan_logs.push((label.clone(), first_log));
                }
                if let Some(a) = allow {
                    spent += first_secs;
                    (timeout, capped) = a.cap(base_timeout);
                }
                run.limitations.push(format!(
                    "{label}: the in-run heap dump froze after Main returned (requested at {at} ms); the point ran again with the dump requested at {:.0}% of its work",
                    RETRY_AT_FRACTION * 100.0
                ));
                let retry = retry_share_env(cal, am.alloc_start);
                let _ = fs::remove_file(&dump);
                clear_phase(&dump);
                clear_stale_capture_files(paths, &label, capturing);
                spec = pe.exec_spec(timeout, &command, &retry);
                res = exec(ctx, &spec)?;
                run.processes += 1;
                early_file = dumps::read_dumps(&dump);
            }
        }
        let log_rel = paths.rel(ctx, &spec.log);
        run.logs.push(log_rel.clone());
        run.scan_logs.push((label.clone(), spec.log.clone()));
        run.exits.push((label.clone(), res.code));
        if capturing {
            let pid =
                dumps::select_measured(&early_file, manifest.runtime, Some(n)).and_then(|s| s.pid);
            gather_captures(
                ctx,
                paths,
                &pe,
                pid,
                &early_file,
                Some(n as f64),
                res.timed_out,
                &mut run,
            );
        }
        if let Some(e) = &res.spawn_error {
            run.limitations.push(format!(
                "point {label} (n={n}): {e}; later points were not run"
            ));
            break;
        }
        if res.timed_out {
            let note = format!(
                "point {label} (n={n}) did not finish in {} s and was killed (log {log_rel}){}; it is missing and larger points were not run{}",
                timeout.as_secs(),
                res.stack_clause(),
                phase_note(&dump)
            );
            if capped {
                run.partial.push(format!(
                    "{note}: the limit was the time left before the {}",
                    allow.map_or("run deadline", |a| a.deadline.as_str())
                ));
            }
            run.limitations.push(note);
            break;
        }
        if res.code == Some(0)
            && let Some(a) = allow
        {
            let secs = res.wall_ms as f64 / 1000.0;
            spent += secs;
            // The pace is of one run; the calibration runs are added to the estimates apart.
            pace.push(n as f64, secs);
            // No earlier series: decide once two points (or the last) are measured.
            if !decided && (pace.has_slope() || k == total) {
                decided = true;
                let estimate = pace.total(((k + 1)..=total).map(size))
                    + calibration_extra(manifest, opts, &heavy, pace, (k + 1)..=total);
                if estimate > a.usable() {
                    return Err(too_long(
                        ctx,
                        manifest,
                        opts,
                        a,
                        pace,
                        spent,
                        spent + estimate,
                        first,
                    ));
                }
            }
        }
        if let Some(c) = res.code.filter(|c| *c != 0) {
            // A crashed point (the agent's exit hook still writes a record) is not a
            // measurement of the workload.
            run.failed_exits += 1;
            run.limitations.push(format!(
                "point {label} (n={n}) exited with code {c}; it is dropped (log {log_rel})"
            ));
            continue;
        }
        let file = early_file;
        if file.bad_lines > 0 {
            run.limitations.push(format!(
                "{label}: {} unreadable dump lines were skipped",
                file.bad_lines
            ));
        }
        let sel = dumps::select_measured(&file, manifest.runtime, Some(n));
        split_shim(
            manifest,
            paths,
            &label,
            opts,
            sel.as_ref().and_then(|s| s.pid),
            &mut run,
        );
        let (os_last, os_peak) = os_at(res.sampler.as_ref(), None);
        if let Some(s) = &res.sampler {
            run.limitations.extend(s.limitations.iter().cloned());
        }
        let (rec, sites) = match sel {
            Some(sel) => {
                run.limitations
                    .extend(sel.limitations.iter().map(|l| format!("{label}: {l}")));
                let rec = dumps::merge_shim(sel.rec, &file);
                let sites = sites_of(&rec, paths);
                (Some(rec), sites)
            }
            None => (None, None),
        };
        if rec.is_none() {
            if res.code != Some(0) {
                run.limitations.push(format!(
                    "point {label} (n={n}) {} and wrote no dump record; it is missing (log {log_rel})",
                    exit_note(&label, &res).unwrap_or_default()
                ));
                continue;
            }
            run.limitations.push(format!(
                "point {label} (n={n}) wrote no dump record: only operating-system figures are available (log {log_rel})"
            ));
        } else if let Some(note) = exit_note(&label, &res) {
            run.limitations
                .push(format!("{note}; its dump record was used (log {log_rel})"));
        }
        if let Some(r) = &rec {
            run.dump_cov.extend(r.dump.coverage.clone());
            run.detectors.extend(
                r.dump
                    .detectors
                    .iter()
                    .flatten()
                    .map(|d| json!({"lib": d.lib, "text": d.text, "site": d.site, "sites": d.sites, "label": label})),
            );
        }
        if k <= manifest.warmup {
            kept_warm += 1;
        }
        let t_ms = rec
            .as_ref()
            .and_then(|r| r.dump.t_ms)
            .unwrap_or(res.wall_ms);
        run.points.push(PointInput {
            x: n as f64,
            t_ms,
            rec,
            sites,
            root_pid: res.pid,
            os_last,
            os_peak,
        });
        if needs_cal {
            dump_state.done.push(k);
        }
    }
    run.warmup = kept_warm;
    if dump_state.dump_only == Some(true) {
        run_dump_processes(
            ctx,
            manifest,
            opts,
            paths,
            mode,
            base_timeout,
            allow,
            dumps,
            &dump_state,
            &mut run,
        )?;
    }
    Ok(run)
}

/// The seconds a driver process is estimated to take, from the pace of an earlier series of the
/// harness. The pytest loop fits its own rounds into the timeout (it lowers its step and drops
/// files), so `predicted`, which counts every planned run of the tests, overstates it: the
/// process cannot outlast the timeout.
fn driver_estimate(manifest: &HarnessManifest, predicted: f64, timeout: Duration) -> f64 {
    if manifest.is_pytest_loop() || manifest.is_dotnet_loop() {
        predicted.min(timeout.as_secs_f64())
    } else {
        predicted
    }
}

#[allow(clippy::too_many_arguments)]
fn run_driver_mode(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    opts: &RunOptions,
    paths: &Paths,
    mode: KeyMode,
    timeout: Duration,
    allow: Option<&Allowance>,
    pace: &mut Pace,
    first_process: bool,
    started: Instant,
    modes_left: usize,
) -> Result<ModeRun, Refusal> {
    let rounds = opts.iterations.unwrap_or(manifest.iterations) + opts.extra;
    let total_rounds = manifest.warmup + rounds;
    // One process runs all rounds, so the pace is the whole run's: an earlier series of
    // this harness, or the mode that just ran.
    let planned = manifest.step.saturating_mul(u64::from(total_rounds)) as f64;
    let capturing = capture_active(manifest, opts);
    let dumps_wanted = opts.capture_dumps.unwrap_or(capture::DEFAULT_DUMPS);
    // A test loop ends by itself within the command's time: its process gets what is left of
    // `DLA_COMMAND_SECS` after the start-up and reading time and the capture (see `limit`).
    let plan: Option<Option<limit::Plan>> = manifest.is_test_loop().then(|| {
        limit::Plan::of(
            started,
            modes_left,
            &if capturing {
                opts.capture
            } else {
                CaptureSet::default()
            },
            dumps_wanted,
            manifest.runtime == dla_core::runtime::Runtime::Python,
            timeout,
        )
    });
    let mut plan = plan.flatten();
    let timeout = plan
        .as_ref()
        .map_or(timeout, |p| Duration::from_secs(p.process));
    let (timeout, capped) = match allow {
        Some(a) => {
            let estimate = driver_estimate(manifest, pace.predict(planned), timeout);
            if a.usable() < 1.0 || (!pace.is_empty() && estimate > a.usable()) {
                if first_process {
                    return Err(too_long_driver(ctx, manifest, opts, a, pace, estimate));
                }
                let mut skipped = ModeRun::default();
                skipped.partial.push(format!(
                    "mode {} was not run: it needs about {} s and {} s remain before the {}",
                    mode.as_str(),
                    estimate.ceil() as u64,
                    a.usable().floor() as u64,
                    a.deadline
                ));
                return Ok(skipped);
            }
            a.cap(timeout)
        }
        None => (timeout, false),
    };
    let label = format!("p1-{}", mode.as_str());
    // The run's own deadline may have cut the process further: the loop gets the cut limit
    // minus what the capture needs.
    if let Some(p) = plan.as_mut() {
        p.process = timeout.as_secs();
        p.loop_secs = p
            .process
            .saturating_sub(p.capture)
            .max(p.process / 3)
            .max(1);
    }
    let pe = PointEnv {
        manifest,
        paths,
        label: label.clone(),
        mode,
        n: manifest.step.saturating_mul(u64::from(total_rounds)),
        purge: opts.purge.as_deref(),
        rounds,
        capture: capturing.then_some((opts.capture, true)),
        dumps: dumps_wanted,
    };
    let dump = pe.dump_path();
    if let Some(d) = dump.parent() {
        fs::create_dir_all(d).map_err(|e| io_refusal(d, e))?;
    }
    let _ = fs::remove_file(&dump);
    clear_phase(&dump);
    clear_stale_capture_files(paths, &label, capturing);
    let command = manifest.run.argv.join(" ");
    let mut attribution: Vec<(&str, String)> = match &opts.attribute {
        Some(a) if manifest.is_test_loop() => {
            let out = paths
                .hdir
                .join(dla_core::testloop::attribution_file(&a.finding));
            // A file of an earlier run is not this run's figures.
            let _ = fs::remove_file(&out);
            vec![
                ("DLA_ATTRIBUTE", format!("{}#{}", a.class, a.field)),
                (
                    "DLA_ATTRIBUTE_OUT",
                    dla_core::paths::plain(out).to_string_lossy().into_owned(),
                ),
            ]
        }
        _ => Vec::new(),
    };
    if let Some(p) = &plan {
        // The loop fits its rounds into this, not into the time before the kill.
        attribution.push(("DLA_TIME_LIMIT_SECS", p.loop_secs.to_string()));
    }
    let python = manifest.runtime == dla_core::runtime::Runtime::Python;
    let mut reserve_note = None;
    if capturing && !manifest.is_test_loop() {
        // A capture driver keeps back what the capture of its last checkpoint may take: only the
        // limit the process fits its rounds into is lowered, never the time before the kill.
        let heap = limit::heap_secs();
        let reserve = limit::Plan::capture_secs(&opts.capture, dumps_wanted, python, heap);
        let loop_secs =
            limit::Plan::driver_loop_secs(timeout, &opts.capture, dumps_wanted, python, heap);
        attribution.push(("DLA_TIME_LIMIT_SECS", loop_secs.to_string()));
        if reserve > 0 {
            reserve_note = Some(limit::Plan::capture_reserve_note(
                timeout.as_secs(),
                reserve,
                python,
            ));
        }
    }
    if capturing && python {
        // When the runner kills the process (epoch seconds): the agent measures what a checkpoint
        // costs and ends the series in time for the last one. The exit grace is not part of it.
        attribution.push(("DLA_KILL_AT", kill_at_value(timeout)));
    }
    if trace_after(manifest, capturing, &opts.capture) {
        attribution.push(("DLA_TRACE_AFTER", "1".to_owned()));
    }
    let spec = pe.exec_spec(timeout, &command, &attribution);
    let res = exec(ctx, &spec)?;
    let mut run = ModeRun {
        processes: 1,
        plan,
        ..ModeRun::default()
    };
    run.limitations.extend(reserve_note);
    let log_rel = paths.rel(ctx, &spec.log);
    run.logs.push(log_rel.clone());
    run.scan_logs.push((label.clone(), spec.log.clone()));
    run.exits.push((label.clone(), res.code));
    run.failed_exits = u32::from(res.code.is_some_and(|c| c != 0));
    if let Some(e) = &res.spawn_error {
        run.limitations.push(format!("driver {label}: {e}"));
        return Ok(run);
    }
    if let Some(s) = &res.sampler {
        run.limitations.extend(s.limitations.iter().cloned());
    }
    let go_cover = manifest.runtime == dla_core::runtime::Runtime::Go;
    let rust_cover = manifest.runtime == dla_core::runtime::Runtime::Rust
        && manifest.mode == HarnessMode::Driver;
    if (go_cover || rust_cover) && res.stopped() {
        if res.finish_stop.is_some() {
            // The profile of a process is written when it exits: this one did not.
            run.limitations.push(format!(
                "driver {label}: the coverage process was not run because the driver did not exit after its last round (a coverage run of it would hang the same way): which entry points ran is not known from this run"
            ));
        }
        // A profile left by an earlier driver must not be read for this one.
        drop_stale_cover(
            ctx,
            manifest,
            paths,
            mode,
            if go_cover { "go" } else { "rust" },
            opts.no_cover_cache,
        );
    }
    if go_cover && !res.timed_out && res.finish_stop.is_none() {
        go_cover_point(
            ctx,
            manifest,
            paths,
            mode,
            timeout,
            rounds,
            opts.no_cover_cache,
            &mut run,
        )?;
    }
    if rust_cover && !res.timed_out && res.finish_stop.is_none() {
        rust_cover_point(
            ctx,
            manifest,
            paths,
            mode,
            timeout,
            rounds,
            opts.no_cover_cache,
            &mut run,
        )?;
    }
    let file: DumpFile = dumps::read_dumps(&dump);
    if file.bad_lines > 0 {
        run.limitations.push(format!(
            "{label}: {} unreadable dump lines were skipped",
            file.bad_lines
        ));
    }
    let (cps, pid, notes) = dumps::select_checkpoints(&file, manifest.runtime);
    run.limitations.extend(notes);
    split_shim(manifest, paths, &label, opts, pid, &mut run);
    if capturing {
        gather_captures(ctx, paths, &pe, pid, &file, None, res.stopped(), &mut run);
    }
    // A series the process ended on purpose is a short series, not a killed one.
    let series_end = cps.iter().find_map(|r| r.dump.series_end.clone());
    let complete = cps.len() >= total_rounds as usize || series_end.is_some();
    if let Some(e) = &series_end {
        run.stopped_early.push(label.clone());
        run.limitations.push(series_end_limitation(
            &label,
            e,
            total_rounds,
            timeout.as_secs(),
            cps.len(),
        ));
    }
    if res.stopped() {
        stop_limitations(
            &mut run,
            &StopFacts {
                label: &label,
                log_rel: &log_rel,
                total_rounds,
                written: cps.len(),
                complete,
                last_t_ms: cps.last().and_then(|r| r.dump.t_ms),
                timeout,
                capped,
                deadline: allow.map(|a| a.deadline.as_str()),
                phase: phase_line(&dump),
                series_end: series_end.as_ref(),
            },
            &res,
        );
        // A capture run's clock holds its snapshots: it would make the next plain plan too
        // cautious.
        if !capturing && let Some((x, secs)) = stop_pace_sample(complete, planned, &res) {
            pace.push(x, secs);
        }
    } else if res.code == Some(0) {
        if !capturing {
            pace.push(planned, res.wall_ms as f64 / 1000.0);
        }
    } else if let Some(note) = exit_note(&label, &res) {
        run.limitations.push(format!("{note} (log {log_rel})"));
    }
    if cps.is_empty() {
        run.limitations.push(format!(
            "driver {label} wrote no checkpoint record (log {log_rel}): did the hooks run?"
        ));
        return Ok(run);
    }
    if cps.len() < total_rounds as usize && series_end.is_none() {
        run.limitations.push(format!(
            "driver {label} wrote {} of {total_rounds} rounds",
            cps.len()
        ));
    }
    let last = cps.len() - 1;
    for (i, rec) in cps.into_iter().enumerate() {
        // The allocator shim of a JVM that calls a native library reports once, at exit:
        // its figures belong to the last round.
        let merged;
        let rec: &Rec = if i == last {
            merged = dumps::merge_shim(rec, &file);
            &merged
        } else {
            rec
        };
        let t_ms = rec.dump.t_ms;
        let (os_last, os_peak) = os_at(res.sampler.as_ref(), t_ms);
        let x = rec
            .dump
            .x
            .unwrap_or_else(|| manifest.step as f64 * (i + 1) as f64);
        run.dump_cov.extend(rec.dump.coverage.clone());
        run.detectors.extend(
            rec.dump
                .detectors
                .iter()
                .flatten()
                .map(|d| json!({"lib": d.lib, "text": d.text, "site": d.site, "sites": d.sites, "label": label})),
        );
        let sites = if i == last || rec.raw_sites.is_some() {
            sites_of(rec, paths)
        } else {
            None
        };
        run.points.push(PointInput {
            x,
            t_ms: t_ms.unwrap_or(res.wall_ms),
            rec: Some(rec.clone()),
            sites,
            root_pid: res.pid,
            os_last,
            os_peak,
        });
    }
    run.warmup = manifest
        .warmup
        .min(u32::try_from(run.points.len()).unwrap_or(0));
    Ok(run)
}

/// When the runner kills a process that gets `timeout`, as epoch seconds with one decimal.
fn kill_at_value(timeout: Duration) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{:.1}", (now + timeout).as_secs_f64())
}

/// The limitation of a series the process ended on purpose.
fn series_end_limitation(
    label: &str,
    e: &dla_core::harness::DumpSeriesEnd,
    total_rounds: u32,
    limit_secs: u64,
    points: usize,
) -> String {
    format!(
        "driver {label}{}{} of {} on purpose: {:.0} s were left before the {limit_secs} s time limit and the last checkpoint with the retention record needs about {:.0} s. The record was taken at round {}; the series has {points} points. For a longer series give the harness more time (timeout_secs in harness.json) or use a cheaper unit.",
        dla_core::series::SERIES_STOPPED_MARK,
        e.round,
        e.planned.max(total_rounds),
        e.left_secs,
        e.need_secs,
        e.round
    )
}

/// The pace sample of a driver the runner stopped, a lower bound on the clock of a run that
/// exits 0 (the runner's own, from the start of the process): a driver that wrote all its rounds
/// gives the planned size at the time the last one was seen; a cut one gives the size of its
/// last checkpoint at the time it was seen.
fn stop_pace_sample(complete: bool, planned: f64, res: &ExecResult) -> Option<(f64, f64)> {
    if complete {
        res.reached_ms.map(|ms| (planned, ms as f64 / 1000.0))
    } else {
        res.progress.map(|(x, ms)| (x, ms as f64 / 1000.0))
    }
}

/// What the limitation of a stopped driver says.
struct StopFacts<'a> {
    label: &'a str,
    log_rel: &'a str,
    total_rounds: u32,
    written: usize,
    complete: bool,
    last_t_ms: Option<u64>,
    timeout: Duration,
    capped: bool,
    deadline: Option<&'a str>,
    phase: Option<String>,
    /// Set when the process ended its series on purpose.
    series_end: Option<&'a dla_core::harness::DumpSeriesEnd>,
}

/// The limitations of a driver the runner stopped: at the timeout, or at the finish line. A
/// driver that wrote all its rounds and did not exit has a complete series; one cut before its
/// last checkpoint keeps the plain wording.
fn stop_limitations(run: &mut ModeRun, f: &StopFacts<'_>, res: &ExecResult) {
    let label = f.label;
    let log = f.log_rel;
    let stack = res.stack_clause();
    if f.complete {
        let after = match &res.finish_stop {
            Some(s) => format!("the process did not exit after {} s", s.grace_secs),
            None => format!(
                "the process did not exit before the {} s limit",
                f.timeout.as_secs()
            ),
        };
        let last = f.last_t_ms.map_or(String::new(), |t| {
            format!(" (the last checkpoint at {} s)", t / 1000)
        });
        let seen = match res.stack {
            finish::StackAsk::Sent(_) => format!("; its stack is in {log}"),
            _ => format!("; log {log}{stack}"),
        };
        let phase = f
            .phase
            .as_ref()
            .map_or(String::new(), |p| format!("; it was last in: {p}"));
        if let Some(e) = f.series_end {
            run.limitations.push(format!(
                "driver {label}: stopped its series at round {} of {} on purpose and {after}{last}{seen}{phase}; the series is short and its record was taken",
                e.round,
                e.planned.max(f.total_rounds)
            ));
        } else {
            run.limitations.push(format!(
                "driver {label}: all {} rounds were written; {after}{last}{seen}{phase}; the series is complete",
                f.total_rounds
            ));
        }
        run.limitations.push(format!(
            "driver {label}: a hook, test cleanup, thread, timer or goroutine of the workload still holds the process at exit; if it is not the hooks' own cleanup, it may itself be a leak (see the stack)"
        ));
        run.hung_at_exit.push(label.to_owned());
        return;
    }
    let phase = f.phase.as_ref().map_or_else(
        || "; the agent recorded no phase, so where it was stuck is not known".to_owned(),
        |p| format!("; it was killed in: {p}"),
    );
    let note = if res.timed_out {
        format!(
            "driver {label} did not finish in {} s and was killed (log {log}){stack}; the rounds written so far are kept{phase}",
            f.timeout.as_secs()
        )
    } else {
        let grace = res.finish_stop.as_ref().map_or(0, |s| s.grace_secs);
        format!(
            "driver {label} was stopped {grace} s after its last planned checkpoint, with {} of {} rounds read (log {log}){stack}",
            f.written, f.total_rounds
        )
    };
    if f.capped && res.timed_out {
        run.partial.push(format!(
            "{note}: the limit was the time left before the {}",
            f.deadline.unwrap_or("run deadline")
        ));
    }
    run.limitations.push(note);
}

/// The module paths a Go coverage profile should cover: `go list -m` in the harness's
/// working directory (every module of a `go.work` workspace, one pattern each), as
/// `<module>/...`; `./...` when the go command cannot say. The driver package is rarely the
/// package of a target, so the patterns name the modules, not the driver's package.
fn go_coverpkg(spec: &ExecSpec<'_>) -> String {
    let mut cmd = std::process::Command::new("go");
    cmd.args(["list", "-m"])
        .current_dir(&spec.cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    let modules: Vec<String> = cmd
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.contains(' '))
                .map(|m| format!("{m}/..."))
                .collect()
        })
        .unwrap_or_default();
    if modules.is_empty() {
        "-coverpkg=./...".to_owned()
    } else {
        format!("-coverpkg={}", modules.join(","))
    }
}

/// A Go driver run measures without coverage instrumentation, so the points are the
/// uninstrumented program's. What the driver's hooks reach is read from one more, short
/// process: the same driver for one round of `step` units, no warm-up, no captures, no
/// sampler, built with `-coverprofile` and `-coverpkg` over the whole module (or every module of
/// the workspace). Its profile goes to `cov/` like a command-mode one, and `dla trend` and
/// the entry-point coverage read it from there. Its failure is a limitation, never a refusal.
/// When every writer line of a target counted 0 in that one round and the measured process ran
/// more than one round, the process is run once more for `rounds` rounds (see [`longer_cover`])
/// and its profile replaces the first; a longer run that fails leaves the first profile.
///
/// A profile of a process that exited 0 is kept (see [`cover_cache`]) and read again by a later
/// run of the same driver, step and key mode; the longer run is then taken only when a writer
/// line of the targets at hand still counts 0 and none was taken at that many units.
#[allow(clippy::too_many_arguments)]
fn go_cover_point(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    paths: &Paths,
    mode: KeyMode,
    timeout: Duration,
    rounds: u32,
    no_cache: bool,
    run: &mut ModeRun,
) -> Result<(), Refusal> {
    let label = format!("p1-{}-cover", mode.as_str());
    let key = if no_cache {
        None
    } else {
        cover_cache::cover_key(ctx, manifest, &paths.hdir, &paths.work, mode)
    };
    let mut state = CoverState {
        cache: None,
        valid: false,
    };
    let done = go_cover_steps(
        ctx, manifest, paths, mode, timeout, rounds, key, &label, run, &mut state,
    );
    state.store(paths, &label);
    done
}

/// Removes the stored coverage of a driver whose coverage process is skipped (it was stopped or
/// timed out), unless the cached profile is a clean one for the key of this run: the files in
/// `cov/` are read for the driver at hand, and an older driver's lines must not be credited to
/// it.
fn drop_stale_cover(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    paths: &Paths,
    mode: KeyMode,
    runtime: &str,
    no_cache: bool,
) {
    let label = format!("p1-{}-cover", mode.as_str());
    if !no_cache
        && let Some(k) = cover_cache::cover_key(ctx, manifest, &paths.hdir, &paths.work, mode)
        && cover_cache::load(&paths.cov, &label, runtime, &k).is_ok()
    {
        return;
    }
    cover_cache::clear(&paths.cov, &label);
    let _ = fs::remove_file(paths.cov.join(format!("{label}.out")));
    let _ = fs::remove_file(
        paths
            .cov
            .join(format!("{label}{}", cover::RUST_COVER_SUFFIX)),
    );
}

/// What the coverage point of a driver may write to the cache when it ends.
struct CoverState {
    /// The sidecar to write: the loaded one, or one for the profile just taken; `None` when the
    /// run has no key.
    cache: Option<Cached>,
    /// Whether the profile on disk is a clean one (reused, or taken by a process that exited 0).
    valid: bool,
}

impl CoverState {
    /// Writes the sidecar when the profile is a clean one. The stamp of the sources is taken
    /// again: a coverage process may rewrite a lock file.
    fn store(&mut self, paths: &Paths, label: &str) {
        if let (Some(c), true) = (self.cache.as_mut(), self.valid) {
            c.key.work = cover_cache::work_stamp(&paths.work);
            cover_cache::store(&paths.cov, label, c);
        }
    }
}

/// The limitation a reused coverage leaves in the run record.
fn cover_reuse_note(label: &str, c: &Cached) -> String {
    format!(
        "the coverage of {label} was reused from an earlier run of this driver (driver {}, step {}, counted at {} units): no coverage process was run",
        c.key.digest, c.key.step, c.units
    )
}

/// The limitation for a longer run that is not taken again.
fn cover_settled_note(label: &str, missed: &[String], did: u64, asked: u64) -> String {
    format!(
        "the coverage of {label} was not taken again: a writer line of {} still counted 0 in the cached coverage, which was already taken again at {did} units (asked {asked}); it reads as not run",
        missed.join(", ")
    )
}

/// The limitation for a longer run that failed in an earlier run and is not tried again.
fn cover_failed_note(label: &str, missed: &[String], units: u64, step: u64) -> String {
    format!(
        "the coverage of {label} was not taken again at {units} units: that run failed in an earlier run of this driver for {} and is not tried again (the counts of one round of {step} units are kept; run with --no-cover-cache to try it once more)",
        missed.join(", ")
    )
}

#[allow(clippy::too_many_arguments)]
fn go_cover_steps(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    paths: &Paths,
    mode: KeyMode,
    timeout: Duration,
    rounds: u32,
    key: Option<cover_cache::CoverKey>,
    label: &str,
    run: &mut ModeRun,
    state: &mut CoverState,
) -> Result<(), Refusal> {
    let label = label.to_owned();
    let pe = PointEnv {
        manifest,
        paths,
        label: label.clone(),
        mode,
        n: manifest.step,
        purge: None,
        rounds: 1,
        capture: None,
        dumps: 0,
    };
    let dump = pe.dump_path();
    if let Some(d) = dump.parent() {
        fs::create_dir_all(d).map_err(|e| io_refusal(d, e))?;
    }
    fs::create_dir_all(&paths.cov).map_err(|e| io_refusal(&paths.cov, e))?;
    let profile = paths.cov.join(format!("{label}.out"));
    let loaded = key
        .as_ref()
        .map(|k| cover_cache::load(&paths.cov, &label, "go", k));
    let mut first_wall = 0u64;
    match loaded {
        Some(Ok(c)) => {
            run.limitations.push(cover_reuse_note(&label, &c));
            if let Some(n) = &c.note {
                run.limitations.push(format!("from an earlier run: {n}"));
            }
            state.cache = Some(c);
            state.valid = true;
        }
        other => {
            if let Some(Err(why)) = &other
                && !why.is_empty()
            {
                run.limitations.push(format!(
                    "the cached coverage of {label} was not used: {why}"
                ));
            }
            // Cleared with or without a key: a profile rewritten here must not keep a sidecar
            // that describes an earlier one.
            cover_cache::clear(&paths.cov, &label);
            let _ = fs::remove_file(&profile);
            let Some((res, log_rel)) = go_cover_process(ctx, &pe, &profile, timeout, None)? else {
                return Ok(());
            };
            run.logs.push(log_rel.clone());
            if let Some(e) = &res.spawn_error {
                run.limitations
                    .push(format!("the coverage run {label} did not start: {e}"));
            } else if res.timed_out {
                run.limitations.push(format!(
                    "the coverage run {label} did not finish in {} s and was killed (log {log_rel}){}: which entry points ran is not known",
                    timeout.as_secs(),
                    res.stack_clause()
                ));
            } else if res.finish_stop.is_some() {
                run.limitations.push(format!(
                    "the coverage run {label} wrote all its rounds, did not exit and was stopped (log {log_rel}){}: it wrote no profile, so which entry points ran is not known",
                    res.stack_clause()
                ));
            } else if res.code != Some(0) {
                run.limitations.push(format!(
                    "the coverage run {label} exited with {} (log {log_rel}): which entry points ran may be incomplete",
                    res.code
                        .map_or_else(|| "a signal".to_owned(), |c| format!("code {c}"))
                ));
            }
            if res.spawn_error.is_some() || res.stopped() || !profile.is_file() {
                return Ok(());
            }
            first_wall = res.wall_ms;
            // Only a profile of a process that exited 0 is kept for a later run.
            state.valid = res.code == Some(0);
            state.cache = key.map(|k| Cached::fresh(k, "go", manifest.step));
        }
    }
    let counted = lines::go_line_counts(&paths.cov, &writer_lines(ctx, manifest));
    let missed = longer_cover(&writer_groups(ctx, manifest), &counted, rounds);
    let units = manifest.step.saturating_mul(u64::from(rounds));
    let plan = match &state.cache {
        Some(c) => cover_cache::longer_plan(
            &missed,
            units,
            c.longer_asked,
            c.units,
            c.has_failed(units, missed.as_deref().unwrap_or_default()),
        ),
        None if missed.is_some() => LongerPlan::Run,
        None => LongerPlan::None,
    };
    let missed = missed.unwrap_or_default();
    match plan {
        LongerPlan::None => return Ok(()),
        LongerPlan::Settled { did, .. } => {
            let asked = state.cache.as_ref().map_or(0, Cached::last_asked);
            run.limitations
                .push(cover_settled_note(&label, &missed, did, asked));
            return Ok(());
        }
        LongerPlan::Failed => {
            run.limitations
                .push(cover_failed_note(&label, &missed, units, manifest.step));
            return Ok(());
        }
        LongerPlan::Run => {}
    }
    let left = timeout.saturating_sub(Duration::from_millis(first_wall));
    if left < Duration::from_secs(1) {
        run.limitations.push(format!(
            "the coverage of {label} was not taken again at {units} units: no time was left of the {} s limit (the counts of one round of {} units are kept)",
            timeout.as_secs(),
            manifest.step
        ));
        return Ok(());
    }
    // The longer run writes beside the first profile; it replaces it only when it finished.
    let long_pe = PointEnv {
        n: units,
        rounds,
        ..pe
    };
    let long_profile = paths.cov.join(format!("{label}-long.out.tmp"));
    let _ = fs::remove_file(&long_profile);
    let _ = fs::remove_file(long_pe.dump_path());
    let log = paths.logs.join(format!("{label}-long.log"));
    let Some((long, long_rel)) = go_cover_process(ctx, &long_pe, &long_profile, left, Some(&log))?
    else {
        return Ok(());
    };
    run.logs.push(long_rel.clone());
    let failed = if let Some(e) = &long.spawn_error {
        Some(format!("it did not start: {e}"))
    } else if long.timed_out {
        Some(format!(
            "it did not finish in {} s and was killed{}",
            left.as_secs(),
            long.stack_clause()
        ))
    } else if long.finish_stop.is_some() {
        Some(format!(
            "it wrote all its rounds and did not exit, so it was stopped{}",
            long.stack_clause()
        ))
    } else if long.code != Some(0) {
        Some(format!(
            "it exited with {}",
            long.code
                .map_or_else(|| "a signal".to_owned(), |c| format!("code {c}"))
        ))
    } else if !long_profile.is_file() {
        Some("it wrote no profile".to_owned())
    } else {
        None
    };
    match failed {
        None => {
            fs::rename(&long_profile, &profile).map_err(|e| io_refusal(&profile, e))?;
            let did = longer_cover_units(
                fs::read_to_string(long_pe.dump_path()).ok().as_deref(),
                "go",
                units,
            );
            let note = longer_cover_note(&label, did, units, &missed, manifest.step);
            if let Some(c) = state.cache.as_mut() {
                c.record_longer(units, did, &missed, &note);
            }
            run.limitations.push(note);
        }
        Some(why) => {
            let _ = fs::remove_file(&long_profile);
            if let Some(c) = state.cache.as_mut() {
                c.record_failed(units, &missed);
            }
            run.limitations.push(format!(
                "the coverage of {label} could not be taken again at {units} units: {why} (log {long_rel}); the counts of one round of {} units are kept",
                manifest.step
            ));
        }
    }
    Ok(())
}

/// One process of the Go coverage point: the driver under `go test` with `-coverprofile`
/// writing `profile` and `-coverpkg` over the module, for the units and rounds of `pe`. `log`
/// is its log file when it is not the label's own. Returns the result and the log's run-relative
/// path, or `None` when the command has no `go test` to add the flags to.
fn go_cover_process(
    ctx: &ToolCtx,
    pe: &PointEnv<'_>,
    profile: &Path,
    timeout: Duration,
    log: Option<&Path>,
) -> Result<Option<(ExecResult, String)>, Refusal> {
    let mut spec = pe.exec_spec(timeout, "", &[("DLA_WARMUP", "0".to_owned())]);
    let Some(at) = spec.argv.iter().position(|a| a == "test") else {
        return Ok(None);
    };
    // An earlier run's rows must not pass for this process's checkpoints.
    let _ = fs::remove_file(pe.dump_path());
    clear_phase(&pe.dump_path());
    let pkgs = go_coverpkg(&spec);
    spec.argv.splice(
        at + 1..at + 1,
        [
            "-coverprofile".to_owned(),
            profile.to_string_lossy().into_owned(),
            pkgs,
        ],
    );
    spec.sample = false;
    if let Some(l) = log {
        spec.log = l.to_path_buf();
    }
    let command = spec.argv.join(" ");
    spec.command = &command;
    let res = exec(ctx, &spec)?;
    let log_rel = pe.paths.rel(ctx, &spec.log);
    Ok(Some((res, log_rel)))
}

/// The writer lines of each finding a harness targets or probes, by finding id: the lines that
/// add to the holder (`adding_writer_lines`), without the release lines [`writer_lines`] puts
/// first. Empty when the ledger cannot be read.
fn writer_groups(ctx: &ToolCtx, manifest: &HarnessManifest) -> Vec<(String, Vec<lines::Wanted>)> {
    let Ok(ledger) = ctx.ledger() else {
        return Vec::new();
    };
    let mut ids: Vec<&dla_core::FindingId> = manifest.targets.iter().collect();
    ids.extend(manifest.probes.iter().filter_map(|p| p.finding.as_ref()));
    let mut out: Vec<(String, Vec<lines::Wanted>)> = Vec::new();
    for id in ids {
        let Some(a) = ledger.annotation(id) else {
            continue;
        };
        let w = a.adding_writer_lines();
        if !w.is_empty() && !out.iter().any(|(i, _)| *i == id.to_string()) {
            out.push((id.to_string(), w));
        }
    }
    out
}

/// Whether a coverage process of one step has to be run again for the length of the series, and
/// for which findings. A finding is `missed` when it has writer lines and every one of them
/// counted 0 (a line that could not be counted, `count: null`, is not 0, and a line the record
/// does not list is not 0): a writer that starts after a threshold, such as a full buffer, has
/// not run in one step. The answer is `None` when no finding is missed, or when the measured
/// process ran one round or fewer (a longer run would be the same run).
fn longer_cover(
    groups: &[(String, Vec<lines::Wanted>)],
    counted: &[Value],
    rounds: u32,
) -> Option<Vec<String>> {
    if rounds <= 1 {
        return None;
    }
    let count_of = |file: &str, line: u32| -> Option<u64> {
        counted
            .iter()
            .find(|e| {
                e.get("file").and_then(Value::as_str) == Some(file)
                    && e.get("line").and_then(Value::as_u64) == Some(u64::from(line))
            })
            .and_then(|e| e.get("count"))
            .and_then(Value::as_u64)
    };
    let missed: Vec<String> = groups
        .iter()
        .filter(|(_, w)| w.iter().all(|(f, l)| count_of(f, *l) == Some(0)))
        .map(|(id, _)| id.clone())
        .collect();
    (!missed.is_empty()).then_some(missed)
}

/// The units the longer coverage run did: what the driver's own `checkpoint` records say (the
/// driver lowers its step to fit the time limit and still exits 0), else the `asked` units.
fn longer_cover_units(dump_text: Option<&str>, runtime: &str, asked: u64) -> u64 {
    dump_text
        .and_then(|t| capture::checkpoint_units(t, runtime))
        .unwrap_or(asked)
}

/// The note a coverage run that was taken again leaves in the run record. `did` is the units the
/// process did, `asked` the units it was asked for; they differ when the driver lowered its step.
fn longer_cover_note(label: &str, did: u64, asked: u64, missed: &[String], step: u64) -> String {
    let mut note = format!(
        "the coverage of {label} was taken again at {did} units: a writer line of {} had not run in one step of {step} (a writer that starts after a threshold, such as a full buffer)",
        missed.join(", ")
    );
    if did != asked {
        note.push_str(&format!(
            "; the driver did {did} units, not the {asked} asked (a driver lowers its step to fit the time limit)"
        ));
    }
    note
}

/// Process counts of the allocation-stack points of a Rust driver.
const ALLOC_POINTS: u32 = 4;

/// The rounds of the allocation-stack point `k` (1-based) of a Rust driver: `1, 2, 4, 8`, so its
/// units are `step` times that. A container that grows its capacity by a factor of at most two
/// reallocates between any two points whose units differ by a factor of two or more, so its
/// bytes rise from one point to the next (with evenly spaced points `1, 2, 3, 4`, a capacity
/// that doubles is equal at two of them). The cost is `1 + 2 + 4 + 8 = 15` rounds against
/// `1 + 2 + 3 + 4 = 10`; each point is still its own process under the harness's timeout.
fn alloc_point_rounds(k: u32) -> u32 {
    1 << (k - 1)
}

/// The `(rounds, units)` of each allocation-stack point of a Rust driver; the units are the `x`
/// the shim records (`DLA_ITER`) for the point.
fn alloc_points(step: u64) -> Vec<(u32, u64)> {
    (1..=ALLOC_POINTS)
        .map(|k| {
            let rounds = alloc_point_rounds(k);
            (rounds, step.saturating_mul(u64::from(rounds)))
        })
        .collect()
}

/// `--capture alloc` for a Rust driver. The driver counts allocations itself and the shim
/// writes at process exit, so the stacks come from separate short processes (like the Go and
/// Rust coverage points, the measured points stay as they are): the same binary
/// (`line-tables-only` debug info) with the allocator shim preloaded and narrowed to it, run
/// for 1, 2, 4 and 8 rounds of `step` units without a warm-up (see [`alloc_point_rounds`]; the
/// units are the `x` the shim writes into its record), key mode `fresh`. Each process
/// leaves `out/p<k>-alloc/dump.jsonl` (the driver's records and the shim's exit record) and the
/// shim's record is split out into `shim-dump.jsonl` next to it, which
/// `dla summarize alloc-stack-diff` reads. Problems are limitations, never refusals.
fn rust_alloc_points(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    paths: &Paths,
    timeout: Duration,
    out: &mut RunOutput,
) -> Result<(), Refusal> {
    let shim = paths
        .hdir
        .join(super::AGENT)
        .join(super::commands::shim_file());
    if cfg!(windows) || !shim.is_file() {
        out.limitations.push(format!(
            "{} needs the allocator shim in the harness's agent directory (cc builds it at dla harness gen; this harness has none: generate it again with cc on PATH)",
            dla_core::gate::ALLOC_CAPTURE_FAILED
        ));
        return Ok(());
    }
    // A crate with its own global allocator is not seen by the shim.
    let mut stack = vec![paths.work.clone()];
    let mut own_allocator = false;
    let mut seen = 0;
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.filter_map(Result::ok) {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if p.is_dir() {
                if name != "target" && !name.starts_with('.') {
                    stack.push(p);
                }
                continue;
            }
            seen += 1;
            if seen > 2000 || !name.ends_with(".rs") || name == "dla_harness.rs" {
                continue;
            }
            if fs::read_to_string(&p).is_ok_and(|t| t.contains("#[global_allocator]")) {
                own_allocator = true;
            }
        }
    }
    if own_allocator {
        out.limitations.push(
            "the crate sets a #[global_allocator]: the shim sees the system allocator only, so the stacks may miss what that allocator serves"
                .to_owned(),
        );
    }
    let Some(program) = manifest.run.argv.first() else {
        return Ok(());
    };
    let base = Path::new(program)
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let mode = KeyMode::Fresh;
    let mut written = 0;
    for (k, (rounds, units)) in (1..).zip(alloc_points(manifest.step)) {
        let label = format!("p{k}-alloc");
        let pe = PointEnv {
            manifest,
            paths,
            label: label.clone(),
            mode,
            n: units,
            purge: None,
            rounds,
            capture: None,
            dumps: 0,
        };
        let dump = pe.dump_path();
        if let Some(d) = dump.parent() {
            fs::create_dir_all(d).map_err(|e| io_refusal(d, e))?;
        }
        let _ = fs::remove_file(&dump);
        let mut spec = pe.exec_spec(
            timeout,
            "",
            &[
                ("DLA_WARMUP", "0".to_owned()),
                (
                    super::commands::preload_var(),
                    shim.to_string_lossy().into_owned(),
                ),
                ("DLA_SHIM_ONLY", base.clone()),
            ],
        );
        spec.env.retain(|(k, _)| k != "DLA_SHIM_DISABLE");
        spec.sample = false;
        // A run stopped at the finish line has no dump of the shim: it times out like before.
        spec.finish = None;
        let command = spec.argv.join(" ");
        spec.command = &command;
        let res = exec(ctx, &spec)?;
        out.logs.push(paths.rel(ctx, &spec.log));
        if res.spawn_error.is_some() || res.timed_out || res.code != Some(0) {
            out.limitations.push(format!(
                "the allocation-stack run {label} did not complete (log {})",
                paths.rel(ctx, &spec.log)
            ));
            continue;
        }
        let label_dir = paths.out.join(&label);
        if capture::split_shim_dump(&label_dir, res.pid) == capture::ShimSplit::Written {
            written += 1;
            let shim_file = label_dir.join(capture::SHIM_DUMP);
            out.shim_dumps.push(ShimDumpFile {
                path: paths.rel(ctx, &shim_file),
                label: label.clone(),
                bytes: fs::metadata(&shim_file).map_or(0, |m| m.len()),
            });
            // The driver lowers its step when the rounds would not fit the time limit and still
            // exits 0: the point's x is the units it did, not the units asked for.
            let did = fs::read_to_string(label_dir.join("dump.jsonl"))
                .map_or(units, |t| capture::alloc_point_x(&t, units));
            if did != units {
                out.limitations.push(format!(
                    "the allocation-stack run {label} did {did} units, not the {units} asked for (the driver lowered its step to fit the time limit): its x is {did}"
                ));
                capture::set_shim_x(&label_dir, did);
            }
        }
    }
    if written < 3 {
        out.limitations.push(format!(
            "{}: {written} of {ALLOC_POINTS} allocation-stack runs left shim stacks (dla summarize alloc-stack-diff needs 3 or more; does the program use the system allocator?)",
            dla_core::gate::ALLOC_CAPTURE_FAILED
        ));
    }
    Ok(())
}

/// The calls of a Rust driver's own code (its hooks: the unit and the set-up the model wrote)
/// that leak what they are given on purpose: `mem::forget`, `Box::leak`, `ManuallyDrop::new`. The
/// driver then leaks by itself, and its series reads as growth of the project. A warning only:
/// the call may be right (an object that must outlive the unit); project code the unit merely
/// calls is not scanned. `None` when the driver has none.
fn driver_leak_note(driver_dir: &Path) -> Option<String> {
    const CALLS: [&str; 3] = ["mem::forget(", "Box::leak(", "ManuallyDrop::new("];
    let mut hits: Vec<String> = Vec::new();
    let mut stack = vec![(driver_dir.to_path_buf(), 0u32)];
    while let Some((d, depth)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.filter_map(Result::ok) {
            let p = e.path();
            if p.is_dir() {
                if depth < 3 {
                    stack.push((p, depth + 1));
                }
                continue;
            }
            if p.extension().is_none_or(|x| x != "rs") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&p) else {
                continue;
            };
            for (i, l) in text.lines().enumerate() {
                if l.trim_start().starts_with("//") {
                    continue;
                }
                if let Some(c) = CALLS.iter().find(|c| l.contains(**c)) {
                    let name = p
                        .file_name()
                        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                    hits.push(format!("{} at {name}:{}", c.trim_end_matches('('), i + 1));
                }
            }
        }
    }
    hits.sort();
    hits.dedup();
    (!hits.is_empty()).then(|| {
        format!(
            "the driver's own code leaks on purpose: {}. The driver itself then leaks, and a growth of this series may be the driver's, not the project's: drop the object early instead of forgetting it (warning only)",
            hits.join(", ")
        )
    })
}

/// `rustc -vV` in `cwd`: `(host triple, LLVM major version)`.
fn rustc_host_llvm(cwd: &Path, env: &[(String, String)]) -> Option<(String, Option<u32>)> {
    let mut cmd = Command::new("rustc");
    cmd.arg("-vV")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().ok().filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let host = text
        .lines()
        .find_map(|l| l.strip_prefix("host: "))?
        .to_owned();
    let llvm = text
        .lines()
        .find_map(|l| l.strip_prefix("LLVM version: "))
        .and_then(|v| v.split('.').next())
        .and_then(|v| v.trim().parse().ok());
    Some((host, llvm))
}

/// The major version in the first line of `<tool> --version` that names `LLVM version`.
fn llvm_tool_major(tool: &Path) -> Option<u32> {
    let out = Command::new(tool)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.split("LLVM version ").nth(1))
        .and_then(|v| v.split('.').next())
        .and_then(|v| v.trim().parse().ok())
}

/// `llvm-profdata` and `llvm-cov` of the toolchain that builds the harness
/// (`<sysroot>/lib/rustlib/<host>/bin`, the `llvm-tools` component), else the ones on PATH
/// when their LLVM major version is the one rustc was built with. `Err` is the limitation text.
fn rust_llvm_tools(cwd: &Path, env: &[(String, String)]) -> Result<(PathBuf, PathBuf), String> {
    let exe = if cfg!(windows) { ".exe" } else { "" };
    let (host, llvm) = rustc_host_llvm(cwd, env).ok_or_else(|| {
        "rustc did not report its host: coverage tools were not looked for".to_owned()
    })?;
    let mut sysroot = Command::new("rustc");
    sysroot
        .args(["--print", "sysroot"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in env {
        sysroot.env(k, v);
    }
    if let Some(root) = sysroot
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    {
        let bin = Path::new(&root).join("lib/rustlib").join(&host).join("bin");
        let (prof, cov) = (
            bin.join(format!("llvm-profdata{exe}")),
            bin.join(format!("llvm-cov{exe}")),
        );
        if prof.is_file() && cov.is_file() {
            return Ok((prof, cov));
        }
    }
    let on_path = |name: &str| -> Option<PathBuf> {
        let paths = std::env::var_os("PATH")?;
        std::env::split_paths(&paths)
            .map(|d| d.join(format!("{name}{exe}")))
            .find(|p| p.is_file())
    };
    let (Some(prof), Some(cov)) = (on_path("llvm-profdata"), on_path("llvm-cov")) else {
        return Err("no llvm-profdata and llvm-cov for the toolchain (rustup component add llvm-tools): the targets read unknown".to_owned());
    };
    match (llvm, llvm_tool_major(&cov), llvm_tool_major(&prof)) {
        (Some(want), Some(c), Some(p)) if c == want && p == want => Ok((prof, cov)),
        (want, c, _) => Err(format!(
            "llvm-cov on PATH is LLVM {}, the toolchain's rustc uses LLVM {}: a profile of one cannot be read by the other (rustup component add llvm-tools): the targets read unknown",
            c.map_or_else(|| "?".to_owned(), |v| v.to_string()),
            want.map_or_else(|| "?".to_owned(), |v| v.to_string())
        )),
    }
}

/// A Rust driver run measures without coverage instrumentation, so the points are the
/// uninstrumented program's. What the driver's hooks reach is read from one more, short
/// process: the driver built again with `-C instrument-coverage` into its own target
/// directory under the harness directory (`cov-build/`), run for one round of `step` units
/// (no warm-up, no captures, no sampler), its `.profraw` merged with `llvm-profdata` and the
/// functions that ran exported with `llvm-cov` into `cov/<label>.rust.json`. `dla trend` and
/// the entry-point coverage read that file. Its failure, or tools that are missing or of
/// another LLVM version, is a limitation (the targets read `unknown`), never a refusal.
///
/// One step can end before a writer that starts after a threshold (a bounded buffer that has
/// to fill first) has run. When every writer line of a target counted 0 in that step and the
/// measured process ran more than one round, the process is run once more for the `rounds` of
/// the measured process (one process, no warm-up) within the time left of `timeout`, and its
/// counts and units replace the first ones (see [`longer_cover`]). The file is kept like a Go
/// profile (see [`cover_cache`]) and read again while the driver is unchanged and it lists every
/// writer line of the targets.
#[allow(clippy::too_many_arguments)]
fn rust_cover_point(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    paths: &Paths,
    mode: KeyMode,
    timeout: Duration,
    rounds: u32,
    no_cache: bool,
    run: &mut ModeRun,
) -> Result<(), Refusal> {
    let label = format!("p1-{}-cover", mode.as_str());
    if manifest.build.is_none() {
        return Ok(());
    }
    let key = if no_cache {
        None
    } else {
        cover_cache::cover_key(ctx, manifest, &paths.hdir, &paths.work, mode)
    };
    let file = paths
        .cov
        .join(format!("{label}{}", cover::RUST_COVER_SUFFIX));
    // The writer lines of the targets, counted from the regions of the same export, with the
    // key mode and the units of this point (what the counts are per unit of).
    let wanted = writer_lines(ctx, manifest);
    let pe = PointEnv {
        manifest,
        paths,
        label: label.clone(),
        mode,
        n: manifest.step,
        purge: None,
        rounds: 1,
        capture: None,
        dumps: 0,
    };
    let loaded = key
        .as_ref()
        .map(|k| cover_cache::load(&paths.cov, &label, "rust", k));
    // A cached profile is used only when it lists every writer line the targets have now.
    let hit = match loaded {
        Some(Ok(c)) => {
            let cached_lines = fs::read_to_string(&file)
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v.get("lines").and_then(Value::as_array).cloned())
                .unwrap_or_default();
            if cover_cache::rust_lines_listed(&cached_lines, &wanted) {
                Some((c, cached_lines))
            } else {
                run.limitations.push(format!(
                    "the cached coverage of {label} was not used: it did not count every writer line of the targets"
                ));
                None
            }
        }
        Some(Err(why)) => {
            if !why.is_empty() {
                run.limitations.push(format!(
                    "the cached coverage of {label} was not used: {why}"
                ));
            }
            None
        }
        None => None,
    };
    let units_asked = manifest.step.saturating_mul(u64::from(rounds));
    let mut cache: Option<Cached>;
    let mut counted: Vec<Value>;
    let mut doc: Option<Value> = None;
    let mut units = manifest.step;
    let mut built: Option<RustBuilt> = None;
    let mut wall_ms = 0u64;
    let mut clean = false;
    let mut reused = false;
    match hit {
        Some((c, cached_lines)) => {
            run.limitations.push(cover_reuse_note(&label, &c));
            if let Some(n) = &c.note {
                run.limitations.push(format!("from an earlier run: {n}"));
            }
            units = c.units;
            counted = cached_lines;
            cache = Some(c);
            reused = true;
        }
        None => {
            cover_cache::clear(&paths.cov, &label);
            // A profile of another driver must not feed the readers of `cov/`.
            let _ = fs::remove_file(&file);
            let Some(b) = rust_cover_build(ctx, manifest, paths, &label, run)? else {
                return Ok(());
            };
            let first_log = paths.logs.join(format!("{label}.log"));
            run.logs.push(paths.rel(ctx, &first_log));
            let mut notes: Vec<String> = Vec::new();
            let (d, wall) =
                rust_cover_process(ctx, paths, &pe, &b.0, &b.1, timeout, &first_log, &mut notes)?;
            clean = notes.is_empty();
            run.limitations.append(&mut notes);
            let Some(d) = d else {
                return Ok(());
            };
            counted = lines::rust_line_counts(&d, &paths.work, &wanted);
            doc = Some(d);
            wall_ms = wall;
            built = Some(b);
            cache = key.map(|k| Cached::fresh(k, "rust", manifest.step));
        }
    }
    let missed = longer_cover(&writer_groups(ctx, manifest), &counted, rounds);
    let plan = match &cache {
        Some(c) => cover_cache::longer_plan(
            &missed,
            units_asked,
            c.longer_asked,
            c.units,
            c.has_failed(units_asked, missed.as_deref().unwrap_or_default()),
        ),
        None if missed.is_some() => LongerPlan::Run,
        None => LongerPlan::None,
    };
    let missed = missed.unwrap_or_default();
    let mut rewrite = !reused;
    match plan {
        LongerPlan::None => {}
        LongerPlan::Settled { did, .. } => {
            let asked = cache.as_ref().map_or(0, Cached::last_asked);
            run.limitations
                .push(cover_settled_note(&label, &missed, did, asked));
        }
        LongerPlan::Failed => {
            run.limitations.push(cover_failed_note(
                &label,
                &missed,
                units_asked,
                manifest.step,
            ));
        }
        LongerPlan::Run => {
            let long_units = units_asked;
            let left = timeout.saturating_sub(Duration::from_millis(wall_ms));
            let log = paths.logs.join(format!("{label}-long.log"));
            let log_rel = paths.rel(ctx, &log);
            if left < Duration::from_secs(1) {
                run.limitations.push(format!(
                    "the coverage of {label} was not taken again at {long_units} units: no time was left of the {} s limit (the counts of one step of {} units are kept)",
                    timeout.as_secs(),
                    manifest.step
                ));
            } else if let Some(b) = match built.take() {
                Some(b) => Some(b),
                // A reused profile has no build in hand; cargo only checks the coverage build.
                None => rust_cover_build(ctx, manifest, paths, &label, run)?,
            } {
                let long = PointEnv {
                    n: long_units,
                    rounds,
                    ..pe
                };
                let mut notes: Vec<String> = Vec::new();
                run.logs.push(log_rel.clone());
                // The first process left its dump here: the units read back must be the longer
                // run's.
                let _ = fs::remove_file(long.dump_path());
                let (again_doc, _) =
                    rust_cover_process(ctx, paths, &long, &b.0, &b.1, left, &log, &mut notes)?;
                match again_doc {
                    // Taken only when its process was clean, like the first one.
                    Some(d) if notes.is_empty() => {
                        counted = lines::rust_line_counts(&d, &paths.work, &wanted);
                        doc = Some(d);
                        units = longer_cover_units(
                            fs::read_to_string(long.dump_path()).ok().as_deref(),
                            "rust",
                            long_units,
                        );
                        let note =
                            longer_cover_note(&label, units, long_units, &missed, manifest.step);
                        if let Some(c) = cache.as_mut() {
                            c.record_longer(long_units, units, &missed, &note);
                        }
                        run.limitations.push(note);
                        rewrite = true;
                        clean = clean || reused;
                    }
                    _ => {
                        if let Some(c) = cache.as_mut() {
                            c.record_failed(long_units, &missed);
                        }
                        run.limitations.push(format!(
                            "the coverage of {label} could not be taken again at {long_units} units (log {log_rel}); the counts of one step of {} units are kept: {}",
                            manifest.step,
                            notes.join("; ")
                        ));
                    }
                }
            }
        }
    }
    if rewrite && let Some(doc) = &doc {
        let functions = cover::rust_export_functions(doc, &paths.work);
        fs::write(
            &file,
            json!({
                "functions": functions, "lines": counted,
                "mode": mode.as_str(), "units": units,
            })
            .to_string(),
        )
        .map_err(|e| io_refusal(&file, e))?;
    }
    // Only a clean first process, or a profile that was reused, is kept for a later run.
    let mut state = CoverState {
        cache,
        valid: (clean || reused) && (rewrite || reused),
    };
    state.store(paths, &label);
    Ok(())
}

/// The llvm tools `(llvm-profdata, llvm-cov)` and the path of the instrumented driver binary.
type RustBuilt = ((PathBuf, PathBuf), String);

/// The instrumented build of a Rust coverage point: the llvm tools, the same build command in
/// its own target directory with `-C instrument-coverage`, and the driver binary's path in that
/// directory. `None` after a limitation when a step cannot be made.
fn rust_cover_build(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    paths: &Paths,
    label: &str,
    run: &mut ModeRun,
) -> Result<Option<RustBuilt>, Refusal> {
    let Some(build) = &manifest.build else {
        return Ok(None);
    };
    let cwd = cwd_of(paths, build);
    let tokens = [
        ("cov", paths.cov.to_string_lossy().into_owned()),
        ("out", paths.out.to_string_lossy().into_owned()),
    ];
    let mut env = merged_env(&build.env, &tokens);
    let tools = match rust_llvm_tools(&cwd, &env) {
        Ok(t) => t,
        Err(why) => {
            run.limitations
                .push(format!("the coverage run {label} was not made: {why}"));
            return Ok(None);
        }
    };
    // The coverage build: the same command, its own target directory, instrumented.
    let cov_target = paths.hdir.join("cov-build");
    let old_target = env
        .iter()
        .find(|(k, _)| k == "CARGO_TARGET_DIR")
        .map(|(_, v)| v.clone());
    let flags = {
        let old = env
            .iter()
            .find(|(k, _)| k == "RUSTFLAGS")
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var("RUSTFLAGS").ok())
            .unwrap_or_default();
        format!("{old} -C instrument-coverage").trim().to_owned()
    };
    env.retain(|(k, _)| k != "CARGO_TARGET_DIR" && k != "RUSTFLAGS");
    env.push((
        "CARGO_TARGET_DIR".to_owned(),
        cov_target.to_string_lossy().into_owned(),
    ));
    env.push(("RUSTFLAGS".to_owned(), flags));
    let build_log = paths.logs.join(format!("{label}-build.log"));
    run.logs.push(paths.rel(ctx, &build_log));
    let command = subst(&build.argv.join(" "), &tokens);
    let res = exec(
        ctx,
        &ExecSpec {
            argv: build.argv.iter().map(|a| subst(a, &tokens)).collect(),
            cwd,
            env,
            log: build_log.clone(),
            stderr_log: None,
            timeout: Duration::from_secs(BUILD_TIMEOUT_SECS),
            sample: false,
            command: &command,
            vgdb: None,
            finish: None,
            runtime: None,
        },
    )?;
    let build_rel = paths.rel(ctx, &build_log);
    if res.spawn_error.is_some() || res.timed_out || res.code != Some(0) {
        run.limitations.push(format!(
            "the instrumented build for {label} failed (log {build_rel}): the targets read unknown"
        ));
        return Ok(None);
    }
    let Some(program) = manifest.run.argv.first() else {
        return Ok(None);
    };
    let exe = match old_target.as_deref().and_then(|t| program.strip_prefix(t)) {
        Some(rest) => format!("{}{rest}", cov_target.to_string_lossy()),
        None => {
            run.limitations.push(format!(
                "the coverage run {label} was not made: the driver binary {program} is not in the build's target directory"
            ));
            return Ok(None);
        }
    };
    Ok(Some((tools, exe)))
}

/// One process of the Rust coverage point: `exe` run under `pe` (its units and rounds), its
/// `.profraw` merged and exported. Returns the `llvm-cov export` document, or `None` with the
/// reason in `notes` (a process that exits with an error but wrote a profile is still read, its
/// exit is a note), and the wall time of the process in milliseconds. `log` is its log file.
#[allow(clippy::too_many_arguments)]
fn rust_cover_process(
    ctx: &ToolCtx,
    paths: &Paths,
    pe: &PointEnv<'_>,
    tools: &(PathBuf, PathBuf),
    exe: &str,
    timeout: Duration,
    log: &Path,
    notes: &mut Vec<String>,
) -> Result<(Option<Value>, u64), Refusal> {
    let label = &pe.label;
    let dump = pe.dump_path();
    if let Some(d) = dump.parent() {
        fs::create_dir_all(d).map_err(|e| io_refusal(d, e))?;
    }
    let _ = fs::remove_file(&dump);
    clear_phase(&dump);
    fs::create_dir_all(&paths.cov).map_err(|e| io_refusal(&paths.cov, e))?;
    let raw = |name: &str| paths.cov.join(format!("{label}{name}"));
    if let Ok(rd) = fs::read_dir(&paths.cov) {
        for e in rd.filter_map(Result::ok) {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with(label.as_str())
                && (n.ends_with(".profraw") || n.ends_with(".profdata"))
            {
                let _ = fs::remove_file(e.path());
            }
        }
    }
    let mut spec = pe.exec_spec(
        timeout,
        "",
        &[
            ("DLA_WARMUP", "0".to_owned()),
            (
                "LLVM_PROFILE_FILE",
                paths
                    .cov
                    .join(format!("{label}-%p.profraw"))
                    .to_string_lossy()
                    .into_owned(),
            ),
        ],
    );
    spec.argv[0] = exe.to_owned();
    spec.sample = false;
    spec.log = log.to_path_buf();
    let command = spec.argv.join(" ");
    spec.command = &command;
    let res = exec(ctx, &spec)?;
    let log_rel = paths.rel(ctx, &spec.log);
    if let Some(e) = &res.spawn_error {
        notes.push(format!("the coverage run {label} did not start: {e}"));
        return Ok((None, res.wall_ms));
    }
    if res.timed_out {
        notes.push(format!(
            "the coverage run {label} did not finish in {} s and was killed (log {log_rel}){}: which entry points ran is not known",
            timeout.as_secs(),
            res.stack_clause()
        ));
    } else if res.finish_stop.is_some() {
        notes.push(format!(
            "the coverage run {label} wrote all its rounds, did not exit and was stopped (log {log_rel}){}: the profile may be missing",
            res.stack_clause()
        ));
    } else if res.code != Some(0) {
        notes.push(format!(
            "the coverage run {label} exited with {} (log {log_rel}): which entry points ran may be incomplete",
            res.code
                .map_or_else(|| "a signal".to_owned(), |c| format!("code {c}"))
        ));
    }
    let profraws: Vec<PathBuf> = fs::read_dir(&paths.cov)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(label.as_str()) && n.ends_with(".profraw"))
        })
        .collect();
    if profraws.is_empty() {
        notes.push(format!(
            "the coverage run {label} wrote no profile (log {log_rel}): the targets read unknown"
        ));
        return Ok((None, res.wall_ms));
    }
    let profdata = raw(".profdata");
    let merged = Command::new(&tools.0)
        .args(["merge", "-sparse"])
        .args(&profraws)
        .arg("-o")
        .arg(&profdata)
        .stdin(Stdio::null())
        .output();
    let tidy = |files: &[PathBuf]| {
        for f in files {
            let _ = fs::remove_file(f);
        }
    };
    match merged {
        Ok(o) if o.status.success() => {}
        other => {
            let why = match other {
                Ok(o) => String::from_utf8_lossy(&o.stderr)
                    .lines()
                    .find(|l| l.contains("error") || l.contains("version"))
                    .unwrap_or("it failed")
                    .trim()
                    .to_owned(),
                Err(e) => e.to_string(),
            };
            tidy(&profraws);
            notes.push(format!(
                "llvm-profdata could not merge the profile of {label}: {why}: the targets read unknown"
            ));
            return Ok((None, res.wall_ms));
        }
    }
    tidy(&profraws);
    let exported = Command::new(&tools.1)
        .arg("export")
        .arg(exe)
        .arg(format!("-instr-profile={}", profdata.display()))
        .arg("--ignore-filename-regex=/\\.cargo/|/\\.rustup/|/rustc/")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let _ = fs::remove_file(&profdata);
    let doc = exported
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok());
    if doc.is_none() {
        notes.push(format!(
            "llvm-cov could not export the profile of {label}: the targets read unknown"
        ));
    }
    Ok((doc, res.wall_ms))
}

// ---------------------------------------------------------------------------------------
// Detectors

/// Environment of the extra detector pass, from the manifest's abort-type detectors
/// (`-W error::ResourceWarning`, `PYTHONWARNINGS=error::ResourceWarning`, a
/// `MaxListenersExceededWarning` capture); empty when there are none.
fn abort_detector_env(manifest: &HarnessManifest) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    for d in &manifest.detectors {
        let lower = d.to_lowercase();
        if let Some((k, v)) = d.split_once('=')
            && k.chars()
                .all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit())
            && (lower.contains("error::") || lower.contains("maxlisteners"))
        {
            env.push((k.to_owned(), v.to_owned()));
        } else if lower.contains("error::") {
            let filter = d
                .trim_start_matches("-W")
                .trim()
                .trim_start_matches('=')
                .to_owned();
            env.push(("PYTHONWARNINGS".to_owned(), filter));
        } else if lower.contains("maxlisteners") || lower.contains("node-warning") {
            env.push(("NODE_OPTIONS".to_owned(), "--trace-warnings".to_owned()));
        }
    }
    env
}

/// What the extra detector pass adds to the process env besides the manifest's detector
/// settings: the Python agent keeps 10 frames and names the project line that made each unclosed
/// object. No other runtime and no other pass gets it.
fn detect_pass_env(manifest: &HarnessManifest) -> Vec<(&'static str, String)> {
    if manifest.runtime == dla_core::runtime::Runtime::Python {
        vec![("DLA_DETECT", "1".to_owned())]
    } else {
        Vec::new()
    }
}

/// True when the agent starts tracing after the loop's warm-up: a capture run of a Python test
/// loop that takes allocation profiles and not the non-heap record (which wants the creation
/// sites from the first unit). Drivers and other runtimes trace from the start as before.
fn trace_after(manifest: &HarnessManifest, capturing: bool, capture: &CaptureSet) -> bool {
    capturing
        && manifest.runtime == dla_core::runtime::Runtime::Python
        && manifest.is_test_loop()
        && capture.alloc
        && !capture.nonheap
}

/// The `kind` of a Python `ResourceWarning` hit: the object was collected before exit.
pub const KIND_RESOURCE_WARNING: &str = "resource-warning";
/// The `kind` of a Python `ResourceWarning` hit that was still alive at exit.
pub const KIND_RESOURCE_WARNING_EXIT: &str = "resource-warning-exit";
/// What the Python agent appends to a detector line for an object alive at exit.
const ALIVE_AT_EXIT: &str = "(alive at exit)";

/// The log lines that mark a leak a library reported.
fn scan_log(label: &str, text: &str, site_re: &Regex) -> Vec<Value> {
    let rules: [(&str, &str); 5] = [
        ("LEAK:", "netty"),
        ("ResourceWarning", "python"),
        ("Task was destroyed but it is pending", "asyncio"),
        ("MaxListenersExceededWarning", "node"),
        ("Connection leak detection triggered", "hikari"),
    ];
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((_, lib)) = rules.iter().find(|(pat, _)| line.contains(pat)) else {
            continue;
        };
        let t: String = line.trim().chars().take(200).collect();
        let site = site_re.find(line).map(|m| m.as_str().to_owned());
        let mut hit = json!({"lib": lib, "text": t, "site": site, "label": label});
        if *lib == "python" {
            // The agent's own line is `ResourceWarning: <kind> made at <site>`; it ends with
            // ` (alive at exit)` when the object was still held at shutdown. The interpreter's
            // stock `<sys>:0: ResourceWarning` line is printed at shutdown, so that object was
            // alive too. Any other line (a library or pytest line) gets no kind: it stays a lead.
            let own = line.contains("ResourceWarning: ") && line.contains(" made at ");
            let stock_exit = line.trim_start().starts_with("<sys>:0:");
            if line.contains(ALIVE_AT_EXIT) || stock_exit {
                hit["kind"] = json!(KIND_RESOURCE_WARNING_EXIT);
            } else if own {
                hit["kind"] = json!(KIND_RESOURCE_WARNING);
            }
        }
        out.push(hit);
    }
    out
}

/// Merges duplicate detector hits (same lib and text) into one with a count.
fn dedupe_detectors(hits: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<(String, Value, u64)> = Vec::new();
    for h in hits {
        let key = format!("{}|{}", h["lib"], h["text"]);
        match out.iter_mut().find(|(k, _, _)| *k == key) {
            Some((_, _, c)) => *c += 1,
            None => out.push((key, h, 1)),
        }
    }
    out.into_iter()
        .take(MAX_DETECTORS)
        .map(|(_, mut v, c)| {
            v["count"] = json!(c);
            v
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// Entry points

/// Builds (once) and measures `manifest`, writing one series per key mode. Needs tier 1.
/// Writes no evidence: [`run`] and `dla alloc-test` add their own.
pub fn run_points(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    opts: &RunOptions,
) -> Result<RunOutput, Refusal> {
    ctx.require_tier(1, "dla harness run")?;
    let command_started = Instant::now();
    // The kinds this runtime's agent does not write are dropped here and named below.
    let masked = RunOptions {
        capture: opts
            .capture
            .intersect(&capture::supported(manifest.runtime)),
        ..opts.clone()
    };
    let (asked, opts) = (opts.capture, &masked);
    // A capture that would leave too little free disk is refused before anything is created or
    // started (the build step too); the sets this deletes are listed in the run's output.
    let pruned_captures = keep::preflight(ctx, manifest, opts)?;
    let mut paths = Paths::new(ctx, manifest)?;
    if manifest.runtime == dla_core::runtime::Runtime::Python {
        paths.lines.extend(opts.lines.iter().cloned());
    }
    let paths = paths;
    let reuse = dla_core::harness::dependency_env_to_reuse(&ctx.run_dir, &manifest.id);
    let mut dependency_env = dla_core::harness::current_dependency_env();
    dependency_env.extend(reuse.iter().cloned());
    // A command that was cut left its measured process running: it goes before this one starts.
    let left_stopped = limit::stop_leftovers(ctx, manifest);
    let mut out = RunOutput {
        left_stopped,
        capture_run: capture_active(manifest, opts) && opts.tool.is_none(),
        earlier_full_series: earlier_full_series(ctx, manifest),
        pruned_captures,
        gaps: manifest.gaps.clone(),
        env_reused: reuse.iter().map(|(k, _)| k.clone()).collect(),
        dependency_env,
        ..RunOutput::default()
    };
    let _reuse = EnvReuseGuard::set(&manifest.id, reuse);
    let _signals = SignalGuard::install(ctx);
    build_once(ctx, manifest, &paths, &mut out)?;
    if let Some(tool) = opts.tool {
        tool::run_tool_points(ctx, manifest, opts, &paths, tool, &mut out)?;
        return Ok(out);
    }
    if capture_active(manifest, opts) && opts.capture.heap && manifest.mode == HarnessMode::Command
    {
        out.limitations.push(
            "command-mode heap dumps come from separate processes: dla summarize heap-graph compares dumps of one process only, so use a driver (dla harness gen --driver) for a dump series"
                .to_owned(),
        );
    }
    let rust_alloc = manifest.runtime == dla_core::runtime::Runtime::Rust && asked.alloc;
    if rust_alloc && (asked.heap || asked.histogram || asked.jfr || asked.nonheap) {
        out.limitations.push(
            "--capture: rust harnesses write allocation stacks (alloc) only; the other kinds were not taken"
                .to_owned(),
        );
    } else if !asked.is_empty() && !rust_alloc && capture::supported(manifest.runtime).is_empty() {
        out.limitations.push(format!(
            "--capture is available for jvm and node harnesses; {} writes no capture files (use --tool for rust and native code)",
            manifest.runtime.as_str()
        ));
    } else if asked != opts.capture && !rust_alloc {
        let dropped = CaptureSet {
            heap: asked.heap && !opts.capture.heap,
            histogram: asked.histogram && !opts.capture.histogram,
            jfr: asked.jfr && !opts.capture.jfr,
            nonheap: asked.nonheap && !opts.capture.nonheap,
            alloc: asked.alloc && !opts.capture.alloc,
        };
        out.limitations.push(format!(
            "--capture {} is not written by {} harnesses",
            dropped.names().join(","),
            manifest.runtime.as_str()
        ));
    }

    if manifest.runtime == dla_core::runtime::Runtime::Rust
        && manifest.mode == HarnessMode::Driver
        && let Some(note) = driver_leak_note(&paths.hdir.join(super::DRIVER))
    {
        out.limitations.push(note);
    }
    let settled = settle_shim_only(manifest, &paths, &mut out.limitations);
    let manifest = settled.as_ref().unwrap_or(manifest);

    let secs = opts.timeout_secs.unwrap_or(manifest.timeout_secs);
    let timeout = Duration::from_secs(if secs == 0 {
        DEFAULT_TIMEOUT_SECS
    } else {
        secs
    });
    let command_mode = manifest.mode == HarnessMode::Command;
    let modes: Vec<KeyMode> = if command_mode {
        if opts.modes.iter().any(|m| *m != KeyMode::Native) {
            out.limitations.push(
                "command mode has one key mode (native): the requested fresh/repeated modes only exist in driver mode"
                    .to_owned(),
            );
        }
        vec![KeyMode::Native]
    } else {
        let m = if opts.modes.is_empty() {
            manifest.key_modes.clone()
        } else {
            // A manifest declares the key modes it supports (a JUnit repeat has one): run only
            // those, with a note, instead of running the same loop twice under two labels.
            let supported: Vec<KeyMode> = opts
                .modes
                .iter()
                .copied()
                .filter(|m| manifest.key_modes.is_empty() || manifest.key_modes.contains(m))
                .collect();
            if supported.len() < opts.modes.len() {
                out.limitations.push(format!(
                    "this harness supports the key mode(s) {} only (it has no keys to vary): the requested mode(s) it does not support were not run",
                    manifest
                        .key_modes
                        .iter()
                        .map(|m| m.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if supported.is_empty() {
                manifest.key_modes.clone()
            } else {
                supported
            }
        };
        if m.is_empty() {
            vec![KeyMode::Fresh, KeyMode::Repeated]
        } else {
            m
        }
    };

    // Go: how the goroutineleak profile is reached (see `goleak`).
    let leak_plan = goleak::plan(ctx, manifest, &paths, opts, &mut out.limitations)?;
    let patched = leak_plan.as_ref().and_then(|p| p.patched(manifest));
    let manifest = patched.as_ref().unwrap_or(manifest);

    let mut dump_cov: Vec<DumpCoverage> = Vec::new();
    let mut hits: Vec<Value> = Vec::new();
    let mut scan_logs: Vec<(String, PathBuf)> = Vec::new();
    let mut usable_modes = 0;
    let mut max_post_units = 0u64;
    let mut first_log = None;
    let mut harness_failed: Option<Refusal> = None;
    let allow = Allowance::of(ctx);
    let mut carried = Pace::new();
    let n_modes = modes.len();
    for (at, mode) in modes.into_iter().enumerate() {
        let mut pace = seed_pace(ctx, manifest, opts, mode);
        if pace.is_empty() {
            pace = carried.clone();
        }
        let mut run = if command_mode {
            run_command_mode(
                ctx,
                manifest,
                opts,
                &paths,
                mode,
                timeout,
                allow.as_ref(),
                &mut pace,
            )?
        } else {
            run_driver_mode(
                ctx,
                manifest,
                opts,
                &paths,
                mode,
                timeout,
                allow.as_ref(),
                &mut pace,
                out.processes == 0,
                command_started,
                n_modes - at,
            )?
        };
        out.partial.extend(run.partial.iter().cloned());
        if run.plan.is_some() {
            out.time_plan = run.plan.clone();
        }
        if !command_mode {
            carried = pace;
        }
        goleak::leak_pass(
            ctx,
            manifest,
            opts,
            &paths,
            mode,
            allow.as_ref().map_or(timeout, |a| a.cap(timeout).0),
            leak_plan.as_ref(),
            &mut run,
        )?;
        out.processes += run.processes;
        out.logs.extend(run.logs.iter().cloned());
        out.exits.extend(run.exits.iter().cloned());
        out.hung_at_exit.extend(run.hung_at_exit.iter().cloned());
        out.stopped_early.extend(run.stopped_early.iter().cloned());
        out.captures.extend(run.captures.iter().cloned());
        out.dump_scale = out.dump_scale.or(run.dump_scale);
        first_log = first_log.or_else(|| run.logs.first().cloned());
        scan_logs.extend(run.scan_logs.iter().cloned());
        dump_cov.extend(run.dump_cov.iter().cloned());
        hits.extend(run.detectors.iter().cloned());
        if run.processes > 0 && run.failed_exits == run.processes {
            let logs = run.logs.join(", ");
            let codes = run
                .exits
                .iter()
                .map(|(l, c)| {
                    format!(
                        "{l}: {}",
                        c.map_or_else(|| "signal".to_owned(), |c| c.to_string())
                    )
                })
                .take(4)
                .collect::<Vec<_>>()
                .join(", ");
            out.limitations.extend(run.limitations.iter().cloned());
            out.limitations.push(format!(
                "every measured process of mode {} exited with a non-zero code ({codes}); no series was written for it",
                mode.as_str()
            ));
            let reason = if manifest.is_pytest_loop() {
                pytest_reason(&run.scan_logs)
            } else if manifest.is_dotnet_loop() {
                dotnet_reason(&run.scan_logs)
            } else {
                None
            };
            harness_failed.get_or_insert_with(|| {
                failed(
                    format!(
                        "every measured process of mode {} exited with a non-zero code ({codes}): the harness itself failed, so no series was written{}",
                        mode.as_str(),
                        reason.map_or_else(String::new, |r| format!("; {r}"))
                    ),
                    format!("a harness that runs to completion; see the logs {logs}"),
                    harness_failed_fix(manifest, &logs),
                )
            });
            continue;
        }
        let mut limitations = run.limitations.clone();
        limitations.extend(run.partial.iter().map(|p| format!("partial run: {p}")));
        if run.points.is_empty() {
            out.limitations.extend(limitations);
            out.limitations
                .push(format!("no usable point in mode {}", mode.as_str()));
            continue;
        }
        if run.points.iter().any(|p| p.rec.is_none()) {
            limitations.push(
                "points without a dump record carry the sampler's last reading before exit (100 ms interval) for os.* columns"
                    .to_owned(),
            );
        }
        let sites_ffi = ffi_sites(manifest, &run.points);
        for f in sites_ffi.iter().take(3) {
            limitations.push(format!(
                "native.live_bytes@{} is {}, the native method {}{} ({} B live at the last point)",
                f.site,
                f.export,
                f.managed,
                f.declared_at
                    .as_ref()
                    .map_or_else(String::new, |d| format!(" declared at {d}")),
                f.live_bytes as u64
            ));
        }
        if !sites_ffi.is_empty() {
            out.ffi_sites = sites_ffi;
        }
        let params = SeriesParams {
            id: ctx.next_series_id(),
            kind: opts.source_kind,
            mode,
            axis: if command_mode {
                Axis::N
            } else {
                Axis::Iteration
            },
            warmup: run.warmup,
            command: manifest.run.argv.join(" "),
            limitations,
            purge: opts.purge.clone(),
        };
        let series = build_series(ctx, manifest, &params, &run.points);
        series.save(&ctx.run_dir).map_err(|e| e.to_refusal())?;
        write_line_runs(ctx, manifest, &series.id, &run.points);
        out.points = out
            .points
            .max(u32::try_from(series.points.len()).unwrap_or(u32::MAX));
        let post = series.points.len().saturating_sub(series.warmup as usize);
        max_post_units = max_post_units.max(post as u64 * manifest.step.max(1));
        let (lo, hi) = (
            series.points.first().map_or(0.0, |p| p.x),
            series.points.last().map_or(0.0, |p| p.x),
        );
        out.x_range = Some(match out.x_range {
            Some((a, b)) => (a.min(lo), b.max(hi)),
            None => (lo, hi),
        });
        for l in &series.limitations {
            if !out.limitations.contains(l) {
                out.limitations.push(l.clone());
            }
        }
        for c in series
            .columns
            .iter()
            .filter(|c| c.name.starts_with("probe:"))
        {
            if !out.probe_columns.contains(&c.name) {
                out.probe_columns.push(c.name.clone());
            }
        }
        out.modes.push(mode);
        out.series.push(series.id.clone());
        usable_modes += 1;
    }

    if asked.alloc && matches!(manifest.runtime, dla_core::runtime::Runtime::Rust) {
        if command_mode {
            // The shim is preloaded in every measured process: its dumps hold the stacks.
            let mut wrote = 0;
            if let Ok(rd) = fs::read_dir(&paths.out) {
                for e in rd.filter_map(Result::ok) {
                    if capture::copy_native_shim_dump(&e.path()) {
                        wrote += 1;
                    }
                }
            }
            if wrote == 0 {
                out.limitations.push(format!(
                    "{}: no measured process wrote allocator shim stacks (is the shim preloaded, and does the program use the system allocator?)",
                    dla_core::gate::ALLOC_CAPTURE_FAILED
                ));
            }
        } else if usable_modes > 0 {
            rust_alloc_points(ctx, manifest, &paths, timeout, &mut out)?;
        }
    }

    // Detector pass at the warm-up n: abort-type detectors would end a measured run.
    let det_env = abort_detector_env(manifest);
    let detect_time = allow.as_ref().map_or(timeout, |a| a.cap(timeout).0);
    let detect_late = allow.as_ref().is_some_and(|a| a.usable() < 1.0);
    if detect_late && command_mode && !det_env.is_empty() && usable_modes > 0 {
        out.partial
            .push("the detector pass was not run: no time remained before the deadline".to_owned());
    }
    if command_mode && !det_env.is_empty() && usable_modes > 0 && !detect_late {
        let n = manifest
            .step
            .saturating_mul(u64::from(manifest.warmup.max(1)));
        let pe = PointEnv {
            manifest,
            paths: &paths,
            label: "detect".to_owned(),
            mode: KeyMode::Native,
            n,
            purge: None,
            rounds: 0,
            capture: None,
            dumps: 0,
        };
        let dump = pe.dump_path();
        if let Some(d) = dump.parent() {
            fs::create_dir_all(d).map_err(|e| io_refusal(d, e))?;
        }
        let _ = fs::remove_file(&dump);
        clear_phase(&dump);
        // The Python agent keeps 10 frames in this pass and names the project line that made
        // each unclosed object; no other pass sets this.
        let extra = detect_pass_env(manifest);
        let command = format!("{} (detector pass)", manifest.run.argv.join(" "));
        let mut spec = pe.exec_spec(detect_time, &command, &extra);
        // Abort-type detector settings merge like the manifest's own env.
        let tokens: [(&str, String); 0] = [];
        for (k, v) in merged_env(&det_env, &tokens) {
            spec.env.retain(|(ek, _)| *ek != k);
            // Keep what the manifest already put in a combinable variable.
            let prior = manifest
                .run
                .env
                .iter()
                .find(|(ek, _)| *ek == k)
                .map(|(_, pv)| pv.clone());
            let v = match (merge_rule(&k), prior) {
                (Merge::Append(sep), Some(p)) => format!("{p}{sep}{v}"),
                (Merge::Prepend(sep), Some(p)) => format!("{v}{sep}{p}"),
                _ => v,
            };
            spec.env.push((k, v));
        }
        spec.sample = false;
        let res = exec(ctx, &spec)?;
        out.processes += 1;
        out.logs.push(paths.rel(ctx, &spec.log));
        if res.timed_out {
            out.limitations.push(format!(
                "the detector pass at n={n} did not finish in {} s and was killed{}",
                timeout.as_secs(),
                phase_note(&dump)
            ));
        }
        scan_logs.push(("detect".to_owned(), spec.log.clone()));
    }

    let site_re = Regex::new(r"[\w./-]+\.\w{1,4}:\d+").expect("static regex");
    for (label, log) in &scan_logs {
        if let Ok(text) = fs::read_to_string(log) {
            hits.extend(scan_log(label, &text, &site_re));
        }
    }
    out.detectors = dedupe_detectors(hits);

    if usable_modes == 0 {
        if let Some(r) = harness_failed {
            cover::record(
                ctx,
                manifest.runtime,
                &CoverageOutcome::Failed {
                    reason: crate::NO_HARNESS,
                },
            )?;
            return Err(r);
        }
        cover::record(
            ctx,
            manifest.runtime,
            &CoverageOutcome::Failed {
                reason: crate::NO_HARNESS,
            },
        )?;
        let log = first_log.unwrap_or_else(|| format!("harness/{}/logs", manifest.id));
        return Err(failed(
            format!(
                "harness {} produced no usable point: {}",
                manifest.id,
                out.limitations
                    .iter()
                    .take(2)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            format!("at least one measured point; see {}", ctx.pointer(&log)),
            format!(
                "fix the cause in the log, or regenerate with dla harness gen, then dla harness run {}{}",
                manifest.id,
                // The queue stops offering a test loop that measured nothing.
                if manifest.is_test_loop() && !manifest.targets.is_empty() {
                    format!(". {}", driver_fallback(manifest))
                } else {
                    String::new()
                }
            ),
        ));
    }

    if capture_active(manifest, opts) {
        record_capture_coverage(ctx, manifest, opts, &mut out)?;
    }
    let cov_limits = cover::record(
        ctx,
        manifest.runtime,
        &CoverageOutcome::Ran {
            iterations: max_post_units,
            dump_cov,
            hdir: &paths.hdir,
            cov_dir: &paths.cov,
            work: &paths.work,
            writers: writer_lines(ctx, manifest),
        },
    )?;
    out.limitations.extend(cov_limits);
    for p in out.partial.clone() {
        let l = format!("partial run: {p}");
        if !out.limitations.contains(&l) {
            out.limitations.push(l);
        }
    }
    out.units = max_post_units;
    Ok(out)
}

/// One coverage row per requested capture kind: `ran` with the number of files, or `blocked`
/// when the agent wrote none (the reason is among the run's limitations).
fn record_capture_coverage(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    opts: &RunOptions,
    out: &mut RunOutput,
) -> Result<(), Refusal> {
    use dla_core::{
        coverage::{BackendCoverage, CoverageManifest},
        harness::CaptureKind,
    };
    let rows = [
        (opts.capture.heap, "heap", CaptureKind::Heap),
        (opts.capture.histogram, "histogram", CaptureKind::Histogram),
        (opts.capture.jfr, "jfr", CaptureKind::Jfr),
        (opts.capture.nonheap, "nonheap", CaptureKind::NonHeap),
        (opts.capture.alloc, "alloc", CaptureKind::Alloc),
    ];
    let mut blocked = Vec::new();
    CoverageManifest::update(&ctx.run_dir, |m| {
        for (on, name, kind) in rows {
            if !on {
                continue;
            }
            let n = out.captures.iter().filter(|c| c.kind == kind).count() as u64;
            let cov = if n > 0 {
                BackendCoverage::ran(None, n)
            } else {
                blocked.push(name);
                BackendCoverage::blocked(format!(
                    "the {} agent wrote no {name} file (see the run's limitations)",
                    manifest.runtime.as_str()
                ))
            };
            m.note_backend(manifest.runtime.as_str(), &format!("harness-{name}"), cov);
        }
    })
    .map_err(|e| e.to_refusal())?;
    // A kind with no file whose tools are not installed: the run says nothing of the capture as it
    // will be once they are, and the line keeps it out of the two-run rule of `tool_failed`.
    // Only the .NET capture runs installed tools (`tool_failed::capture_backends`).
    let dotnet = dla_core::tool_failed::DOTNET_DIAGNOSTICS;
    let dotnet_blocked = !blocked.is_empty()
        && dla_core::tool_failed::capture_backends(manifest.runtime, &blocked).contains(&dotnet);
    // Looked up only for a failed .NET kind: the search can probe the data directory.
    let tools_found = dotnet_blocked && capture::dotnet_tools_env(&ctx.tools_search()).is_ok();
    for name in blocked {
        out.limitations
            .push(dla_core::tool_failed::capture_no_file_line(name));
    }
    out.limitations.extend(dotnet_capture_environment_line(
        dotnet_blocked,
        tools_found,
        capture::unix_sockets_blocked,
    ));
    Ok(())
}

/// The extra limitation line for a .NET capture kind that wrote no file: the tools-missing line
/// when the tools are not installed, else the sockets-blocked line when `sockets_blocked` (asked
/// only then) says this environment cannot create a Unix socket. None when no .NET kind failed.
fn dotnet_capture_environment_line(
    dotnet_blocked: bool,
    tools_found: bool,
    sockets_blocked: impl FnOnce() -> bool,
) -> Option<String> {
    if !dotnet_blocked {
        return None;
    }
    if !tools_found {
        return Some(dla_core::tool_failed::capture_tools_missing_line(
            dla_core::tool_failed::DOTNET_DIAGNOSTICS,
        ));
    }
    sockets_blocked().then(dla_core::tool_failed::capture_sockets_blocked_line)
}

fn ffi_site_json(f: &FfiSite) -> Value {
    json!({
        "site": f.site,
        "method": f.managed,
        "live_bytes": f.live_bytes as u64,
    })
}

/// Bytes and milliseconds of the captures, in total and by kind as `[files, bytes, ms]`
/// (bounded: one entry per kind).
fn capture_cost(out: &RunOutput) -> Value {
    let mut by_kind: BTreeMap<&str, (u64, u64, u64)> = BTreeMap::new();
    for c in &out.captures {
        let e = by_kind.entry(c.kind.as_str()).or_default();
        e.0 += 1;
        e.1 += c.bytes;
        e.2 += c.ms.unwrap_or(0);
    }
    // The shim records of a Rust allocation capture are capture files of kind alloc too.
    if !out.shim_dumps.is_empty() {
        let e = by_kind.entry("alloc").or_default();
        e.0 += out.shim_dumps.len() as u64;
        e.1 += out.shim_dumps.iter().map(|d| d.bytes).sum::<u64>();
    }
    let kinds: serde_json::Map<String, Value> = by_kind
        .iter()
        .map(|(k, (n, b, ms))| ((*k).to_owned(), json!([n, b, ms])))
        .collect();
    json!({
        "files": out.captures.len() + out.shim_dumps.len(),
        "bytes": out.captures.iter().map(|c| c.bytes).sum::<u64>()
            + out.shim_dumps.iter().map(|d| d.bytes).sum::<u64>(),
        "ms": out.captures.iter().filter_map(|c| c.ms).sum::<u64>(),
        "kinds": kinds,
    })
}

/// The full capture report written next to the manifest.
fn capture_report(out: &RunOutput, commands: &[String]) -> Value {
    json!({
        "tool": out.tool.map(NativeTool::as_str),
        "cost": capture_cost(out),
        "files": out.captures,
        "shim_dumps": out.shim_dumps,
        "summarize": commands,
        "limitations": out.limitations,
    })
}

/// Cuts text to `max` characters.
fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

/// `dla harness run <id>`: [`run_points`] plus one `workload` evidence (authority test)
/// whose result names the harness.
pub fn run(ctx: &ToolCtx, id: &str, opts: &RunOptions) -> Result<StageOutcome, Refusal> {
    let manifest = ctx.harness(id)?;
    let started = HarnessAttempt::now();
    PENDING_ATTEMPT.with(|p| *p.borrow_mut() = Some((id.to_owned(), started.clone())));
    let res = ctx
        .require_time("harness run")
        .and_then(|()| run_loaded(ctx, manifest, opts));
    PENDING_ATTEMPT.with(|p| *p.borrow_mut() = None);
    write_attempt(ctx, id, started, &res);
    res.map(|(outcome, _)| outcome)
}

/// Marker text in the `missing` of the refusal for a failed build, so the attempt record
/// can tell it from a run that failed.
const BUILD_MISSING: &str = "a successful build";

/// Writes `harness/<id>/attempt.json` for the attempt that ended in `res`: `ran`, `partial`
/// (the second value of `Ok`), or `failed` with the reason `time_budget`, `build_fails`,
/// `no_harness` (the harness itself failed or produced no usable point) or the refusal
/// code. Best effort: a run that cannot write the marker still reports its own result.
fn write_attempt(
    ctx: &ToolCtx,
    id: &str,
    started: String,
    res: &Result<(StageOutcome, bool), Refusal>,
) {
    let (outcome, reason, message) = match res {
        Ok((_, false)) => (AttemptOutcome::Ran, None, None),
        Ok((_, true)) => (
            AttemptOutcome::Partial,
            None,
            Some("the run deadline stopped it before its plan".to_owned()),
        ),
        Err(r) => {
            let reason = if dla_core::harness::hooks_unfilled(&ctx.run_dir, id) {
                dla_core::harness::ATTEMPT_HOOKS_UNFILLED.to_owned()
            } else if r.code == dla_core::error::codes::TIME_BUDGET {
                dla_core::harness::ATTEMPT_TIME_BUDGET.to_owned()
            } else if r.code == "harness-failed" && r.missing.starts_with(BUILD_MISSING) {
                crate::BUILD_FAILS.to_owned()
            } else if r.code == "harness-failed" {
                crate::NO_HARNESS.to_owned()
            } else {
                r.code.clone()
            };
            (
                AttemptOutcome::Failed,
                Some(reason),
                Some(clip(&r.message, 300)),
            )
        }
    };
    let rec = HarnessAttempt {
        harness: id.to_owned(),
        started_at: started,
        finished_at: HarnessAttempt::now(),
        outcome,
        reason,
        message,
    };
    let _ = rec.save(&ctx.run_dir);
}

fn run_loaded(
    ctx: &ToolCtx,
    mut manifest: HarnessManifest,
    opts: &RunOptions,
) -> Result<(StageOutcome, bool), Refusal> {
    // An entry-path harness says what a caller varies per unit before it runs: the line is
    // what the trigger of the findings it targets is judged by.
    let varies = dla_core::harness::varies_line(&ctx.run_dir, &manifest.id);
    if manifest.is_entry_path() && varies.is_none() {
        let varies_path = ctx.pointer(&format!(
            "harness/{}/driver/{}",
            manifest.id,
            dla_core::harness::VARIES_FILE
        ));
        return Err(Refusal::new(
            dla_core::error::codes::VARIES_MISSING,
            format!(
                "harness {} is an entry-path harness and {varies_path} is empty or still the placeholder",
                manifest.id,
            ),
            format!("one line in {varies_path}: what a caller varies per unit"),
            format!(
                "write one line in {varies_path} (for example: the request path, a different one per unit), then dla harness run {} --mode both",
                manifest.id
            ),
        ));
    }
    // A second look is a different driver: one `VARIES.txt` line per target says what differs
    // (the same file and wording as an entry-path harness), and the code of its hooks is not
    // that of an earlier harness of the same targets.
    if manifest.is_second_look() {
        let varies_path = ctx.pointer(&format!(
            "harness/{}/driver/{}",
            manifest.id,
            dla_core::harness::VARIES_FILE
        ));
        let lines = dla_core::harness::varies_lines(&ctx.run_dir, &manifest.id).len();
        if lines < manifest.targets.len() {
            return Err(Refusal::new(
                dla_core::error::codes::VARIES_MISSING,
                format!(
                    "harness {} is a second look and {varies_path} has {lines} of {} lines (one per target; the placeholder lines do not count)",
                    manifest.id,
                    manifest.targets.len()
                ),
                format!(
                    "one line per target in {varies_path}: what this driver does that the first did not"
                ),
                format!(
                    "write one line per target in {varies_path} (for example: cancels the parent before the child, derives a child of a child), then dla harness run {} --mode both",
                    manifest.id
                ),
            ));
        }
        if let Some(h) = dla_core::harness::same_driver_as_earlier(&ctx.run_dir, &manifest.id) {
            return Err(Refusal::new(
                dla_core::error::codes::INVALID_VALUE,
                format!(
                    "the hooks of harness {} are the same code as those of {h}, which declares the same targets: a second look needs a different driver",
                    manifest.id
                ),
                format!(
                    "hook bodies that differ from those of {h} (comments and whitespace do not count)"
                ),
                format!(
                    "read the unit of {h} (harness/{h}/driver) and change what a unit does (other call order, derived-from-derived objects, cancelling or failing paths, overlapping lifetimes), then dla harness run {} --mode both",
                    manifest.id
                ),
            ));
        }
        // The unit takes its sequence from the key: at least two calls of the choice helper in
        // the driver's code (not in comments, not its definition). A fixed sequence runs one
        // case for every unit.
        let helper = dla_core::harness::choice_helper(manifest.runtime);
        let calls = dla_core::harness::choice_calls(&ctx.run_dir, &manifest.id, helper);
        if calls < 2 {
            return Err(Refusal::new(
                dla_core::error::codes::INVALID_VALUE,
                format!(
                    "the unit of harness {} calls {helper}(key, slot, n) {calls} time(s) (calls outside comments and the helper's own definition are counted): a second look takes at least two choices from the key, because a fixed sequence runs one case for every unit",
                    manifest.id
                ),
                format!("at least two {helper}(key, slot, n) calls in the unit"),
                format!(
                    "write the unit as choices, as the recipe in the driver's block says: {helper}(key, 0, 3) for the depth of derivation, {helper}(key, 1, 4) for which object gets the ending call, {helper}(key, 2, 3) for when the intermediates are released, {helper}(key, 3, 2) for the order of releases, {helper}(key, 4, 2) for success or failure; then dla harness run {} --mode both",
                    manifest.id
                ),
            ));
        }
        // Every slot variable of the generated skeleton is used, or given up in the fixed form
        // (at most two), so the unit cannot leave out the slot it finds inconvenient.
        let slots = dla_core::harness::slot_report(&ctx.run_dir, &manifest.id, manifest.runtime);
        let too_many = slots.given_up.len() > dla_core::harness::SLOTS_GIVEN_UP_MAX;
        if !slots.unused.is_empty() || too_many {
            let names: Vec<String> = slots
                .unused
                .iter()
                .map(|i| {
                    let (name, _, meaning) = dla_core::harness::second_look_slots(true)[*i];
                    format!("{name} ({meaning})")
                })
                .collect();
            let form = dla_core::harness::slot_given_up_form(manifest.runtime, "<slot>");
            let message = if too_many {
                format!(
                    "the unit of harness {} gives up {} slots ({}): at most {} of the {} may be given up",
                    manifest.id,
                    slots.given_up.len(),
                    dla_core::harness::slots_given_up_lines(&slots).join("; "),
                    dla_core::harness::SLOTS_GIVEN_UP_MAX,
                    dla_core::harness::SECOND_LOOK_SLOTS.len()
                )
            } else {
                format!(
                    "the unit of harness {} does not use slot variable(s): {}{}",
                    manifest.id,
                    names.join("; "),
                    if slots
                        .unused
                        .contains(&dla_core::harness::SECOND_LOOK_SLOTS.len())
                    {
                        " (threads: a target of this harness is kept per thread, so a unit that stays on the caller's thread reads flat, and this slot cannot be given up)"
                    } else {
                        ""
                    }
                )
            };
            return Err(Refusal::new(
                dla_core::error::codes::INVALID_VALUE,
                message,
                "every slot variable of the unit skeleton used by the unit (a use beyond its own line), or given up in the fixed form with a reason".to_owned(),
                format!(
                    "use each slot variable in the unit (a fixed sequence runs one case for every unit); a slot that truly does not apply to the API of the targets is given up by replacing its line with `{form}` (at most {} of {}); then dla harness run {} --mode both",
                    dla_core::harness::SLOTS_GIVEN_UP_MAX,
                    dla_core::harness::SECOND_LOOK_SLOTS.len(),
                    manifest.id
                ),
            ));
        }
    }
    let mut out = run_points(ctx, &manifest, opts)?;
    // A start-up agent the build step added to the loop's JVM (a mocking library that would
    // otherwise attach to the running JVM): said once in the run output and in the manifest.
    let startup_agent = fs::read_to_string(
        harness_dir(&ctx.run_dir, &manifest.id)
            .join(DRIVER)
            .join("startup-agents.txt"),
    )
    .ok()
    .and_then(|t| t.lines().next().map(str::trim).map(str::to_owned))
    .filter(|l| !l.is_empty());
    if let Some(agent) = &startup_agent {
        let name = Path::new(agent)
            .file_name()
            .map_or_else(|| agent.clone(), |n| n.to_string_lossy().into_owned());
        let tool = format!("startup-agent:{name}");
        if !manifest.tools.contains(&tool) {
            manifest.tools.push(tool);
            manifest.save(&ctx.run_dir).map_err(|e| e.to_refusal())?;
        }
    }
    let partial = !out.partial.is_empty();
    let captured = !opts.capture.is_empty() || opts.tool.is_some();
    let mut commands = capture::summarize_commands(&out.captures, &|p| ctx.pointer(p), false);
    let mut compact = capture::summarize_commands(&out.captures, &|p| ctx.pointer(p), true);
    if captured && opts.tool.is_none() {
        // A JVM harness with the allocator shim: the shim's exit records are a
        // type-histogram-diff input of their own.
        let mut shim = capture::shim_dump_commands(
            &harness_dir(&ctx.run_dir, &manifest.id).join(OUT),
            &manifest.id,
            &|p| ctx.pointer(p),
        );
        // A Rust run asked for allocation stacks: that command comes first.
        if manifest.runtime == dla_core::runtime::Runtime::Rust
            && opts.capture.alloc
            && let Some(i) = shim
                .iter()
                .position(|c| c.starts_with("dla summarize alloc-stack-diff"))
        {
            let c = shim.remove(i);
            shim.insert(0, c);
        }
        for list in [&mut commands, &mut compact] {
            let at = list
                .iter()
                .rposition(|x| x.starts_with("dla summarize type-histogram-diff"))
                .map_or(0, |i| i + 1);
            list.splice(at..at, shim.iter().cloned());
        }
    }
    if captured {
        // The manifest lists what the latest capturing run left in out/.
        manifest.captures.clone_from(&out.captures);
        manifest.save(&ctx.run_dir).map_err(|e| e.to_refusal())?;
        let list = capture_report(&out, &commands);
        let path = ctx
            .run_dir
            .join("harness")
            .join(&manifest.id)
            .join("captures.json");
        let text = serde_json::to_string_pretty(&list).unwrap_or_default() + "\n";
        fs::write(&path, text).map_err(|e| io_refusal(&path, e))?;
        // The large captures of the run stay under the size limit: whole sets of other
        // harnesses that a summary read go, oldest first. This run's own sets stay.
        if opts.tool.is_none() {
            let limit = dla_core::capture_keep::megabytes_from_env(
                dla_core::capture_keep::KEEP_ENV,
                dla_core::capture_keep::DEFAULT_KEEP_MB,
            );
            let outcome = keep::enforce(ctx, &manifest.id, limit, 0);
            out.pruned_captures.extend(outcome.pruned);
        }
    }

    out.capture_commands = commands
        .iter()
        .filter(|c| c.starts_with("dla summarize"))
        .cloned()
        .collect();
    // Full result in a file; the evidence carries a bounded summary of it.
    let full = json!({
        "harness": manifest.id,
        "mode": manifest.mode.as_str(),
        "modes": out.modes.iter().map(|m| m.as_str()).collect::<Vec<_>>(),
        "series": out.series,
        "points": out.points,
        "x_range": out.x_range,
        "units": out.units,
        "processes": out.processes,
        "exits": out.exits.iter().map(|(l, c)| json!({"label": l, "code": c})).collect::<Vec<_>>(),
        "hung_at_exit": out.hung_at_exit,
        "stopped_early": out.stopped_early,
        "detectors": out.detectors,
        "gaps": out.gaps,
        "limitations": out.limitations,
        "partial": out.partial,
        "logs": out.logs,
        "tool": out.tool.map(NativeTool::as_str),
        "captures": out.captures,
        "pruned_captures": out.pruned_captures.iter().map(keep::Pruned::to_json).collect::<Vec<_>>(),
        "ffi_sites": out.ffi_sites.iter().map(ffi_site_json).collect::<Vec<_>>(),
        "driver_digest": dla_core::harness::driver_digest(&ctx.run_dir, &manifest.id),
        // The limit the run was made with: a parked capture asks again when it changes.
        "timeout_secs": opts.timeout_secs.unwrap_or(manifest.timeout_secs),
        // A run made with a limit other than the harness's own never parks a capture item.
        "timeout_override": opts.timeout_secs.is_some_and(|t| t != manifest.timeout_secs),
        "setup_digest": dla_core::harness::setup_digest(&ctx.run_dir, &manifest.id),
        "purpose": manifest.purpose.map(|p| p.as_str()),
        "varies": varies,
        dla_core::harness::RUN_DEPENDENCY_ENV: out.dependency_env,
        "env_reused": out.env_reused,
    });
    let first = out
        .series
        .first()
        .cloned()
        .or_else(|| out.tool.map(|t| t.as_str().to_owned()))
        .unwrap_or_default();
    let raw_rel = format!("harness/{}/run-{first}.json", manifest.id);
    let raw_path = ctx.run_dir.join(&raw_rel);
    let text = serde_json::to_string_pretty(&full).unwrap_or_default() + "\n";
    fs::write(&raw_path, text).map_err(|e| io_refusal(&raw_path, e))?;
    // What this run executed, named by the run's first series (`dla trend` reads it).
    let hdir_of_run = ctx.run_dir.join("harness").join(&manifest.id);
    let executed = hdir_of_run.join(cover::EXECUTED_FILE);
    if executed.is_file() {
        let _ = fs::rename(
            &executed,
            hdir_of_run.join(format!("executed-{first}.json")),
        );
    }

    let hits = &out.detectors;
    let ids: Vec<&str> = out.series.iter().map(String::as_str).collect();
    let mut result = json!({
        "harness": manifest.id,
        "workload": manifest.workload,
        "mode": manifest.mode.as_str(),
        "key_modes": out.modes.iter().map(|m| m.as_str()).collect::<Vec<_>>(),
        "points": out.points,
        "warmup": manifest.warmup,
        "series": ids,
        "processes": out.processes,
        "failed_processes": out
            .exits
            .iter()
            .filter(|(l, c)| *c != Some(0) && !out.hung_at_exit.contains(l))
            .count(),
        "detectors": {
            "count": hits.len(),
            "first": hits.iter().take(3).map(|h| json!({
                "lib": h["lib"], "text": h["text"].as_str().map(|t| clip(t, 100)),
            })).collect::<Vec<_>>(),
        },
        "gaps": out.gaps.iter().take(4).map(|g| clip(g, 120)).collect::<Vec<_>>(),
        "limitations": {
            "count": out.limitations.len(),
            "first": out.limitations.iter().take(3).map(|l| clip(l, 140)).collect::<Vec<_>>(),
        },
    });
    if !out.hung_at_exit.is_empty() {
        result["hung_at_exit"] = json!(out.hung_at_exit);
    }
    if !out.stopped_early.is_empty() {
        result["stopped_early"] = json!(out.stopped_early);
    }
    if !out.partial.is_empty() {
        result["partial"] = json!({
            "reason": "the run deadline stopped it before its plan",
            "first": out.partial.iter().take(2).map(|p| clip(p, 160)).collect::<Vec<_>>(),
        });
    }
    if manifest.mode == HarnessMode::Command {
        result["n_range"] = json!(out.x_range);
        result["step"] = json!(manifest.step);
        if let Some(m) = out.dump_scale {
            // The heap dumps were taken in separate processes at m times n of their points.
            result["dump_scale"] = json!(m);
        }
    } else {
        result["units"] = json!(out.units);
    }
    if captured {
        result["capture"] = capture_cost(&out);
        if let Some(t) = out.tool {
            result["tool"] = json!(t.as_str());
        }
    }
    if !out.ffi_sites.is_empty() {
        result["ffi"] = json!(
            out.ffi_sites
                .iter()
                .take(2)
                .map(ffi_site_json)
                .collect::<Vec<_>>()
        );
    }
    // Keep the evidence under its size bound whatever the run said.
    while serde_json::to_vec(&result).map_or(0, |v| v.len()) > 1900 {
        let trimmed = ["gaps", "limitations", "detectors"].iter().any(|k| {
            let arr = match k {
                &"gaps" => result.get_mut("gaps"),
                other => result.get_mut(*other).and_then(|v| v.get_mut("first")),
            };
            match arr.and_then(Value::as_array_mut) {
                Some(a) if !a.is_empty() => {
                    a.pop();
                    true
                }
                _ => false,
            }
        });
        if !trimmed {
            break;
        }
    }

    let source = ctx.artifact_source(&format!("harness/{}/harness.json", manifest.id))?;
    let mut spec = EvidenceSpec::new(
        EvidenceKind::Workload,
        "dla",
        env!("CARGO_PKG_VERSION"),
        result,
    );
    spec.authority = Authority::Test;
    spec.source = Some(source);
    spec.raw = Some(raw_rel.clone());
    spec.coverage = EvidenceCoverage {
        status: CoverageStatus::Partial,
        examined: Some(u64::from(out.points)),
        total: Some(u64::from(
            manifest.warmup + opts.iterations.unwrap_or(manifest.iterations) + opts.extra,
        )),
    };
    spec.limitations = out
        .limitations
        .iter()
        .take(8)
        .map(|l| clip(l, 200))
        .collect();
    let mut ledger = ctx.ledger()?;
    let ev = ctx.add_evidence(&mut ledger, spec)?;

    let mut artifacts: Vec<String> = out
        .series
        .iter()
        .map(|s| ctx.pointer(&format!("series/{s}.json")))
        .collect();
    artifacts.push(ctx.pointer(&raw_rel));
    let mut summary = json!({
        "harness": manifest.id,
        "series": out.series,
        "points": out.points,
    });
    if out.tool.is_some()
        && let Value::Object(m) = &mut summary
    {
        m.remove("points");
        m.remove("series");
    }
    if let Some(agent) = &startup_agent {
        summary["startup_agent"] = json!(format!(
            "{agent} is loaded as a start-up agent next to DLA's own, so the mocking library does not attach to the running JVM"
        ));
    }
    // A driver whose units took choices from the key says how many combinations they took.
    if let Some(line) = out
        .series
        .first()
        .and_then(|s| dla_core::series::SeriesFile::load(&ctx.run_dir, s).ok())
        .and_then(|s| dla_core::series::choices_line(&s).map(str::to_owned))
    {
        summary["choices"] = json!(line);
    }
    // The thread helper of the driver counts the tasks and the threads they ran on.
    if let Some(t) = out
        .series
        .first()
        .and_then(|s| dla_core::series::SeriesFile::load(&ctx.run_dir, s).ok())
        .and_then(|s| dla_core::series::unit_threads(&s))
    {
        summary["unit_threads"] = json!(t);
    }
    if manifest.is_second_look() {
        let given = dla_core::harness::slots_given_up_lines(&dla_core::harness::slot_report(
            &ctx.run_dir,
            &manifest.id,
            manifest.runtime,
        ));
        if !given.is_empty() {
            summary["slots_given_up"] = json!(given);
        }
    }
    if !out.ffi_sites.is_empty() {
        summary["ffi"] = json!(
            out.ffi_sites
                .iter()
                .take(2)
                .map(ffi_site_json)
                .collect::<Vec<_>>()
        );
    }
    if captured {
        artifacts.push(ctx.pointer(&format!("harness/{}/captures.json", manifest.id)));
        summary["capture"] = capture_cost(&out);
        if !out.pruned_captures.is_empty() {
            summary["pruned_captures"] = json!(
                out.pruned_captures
                    .iter()
                    .take(PRUNED_LISTED)
                    .map(keep::Pruned::to_json)
                    .collect::<Vec<_>>()
            );
            if out.pruned_captures.len() > PRUNED_LISTED {
                summary["pruned_more"] = json!(out.pruned_captures.len() - PRUNED_LISTED);
            }
        }
        if let Some(t) = out.tool {
            summary["tool"] = json!(t.as_str());
        }
        // The CLI output is bounded at 2048 bytes and the envelope around the summary takes
        // about 800: the commands get what is left, whole or not at all.
        let used = summary.to_string().len();
        let budget = capture::SUMMARY_BUDGET.saturating_sub(used + 40);
        let (shown, left) = capture::fit(&compact, budget);
        if !shown.is_empty() {
            summary["summarize"] = json!(shown);
        }
        if left > 0 {
            summary["more_commands"] = json!(format!(
                "{left} more in harness/{}/captures.json",
                manifest.id
            ));
        }
    }
    let next = out.series.first().map_or_else(
        || {
            commands
                .first()
                .map(|_| "run the dla summarize commands listed".to_owned())
                .unwrap_or_default()
        },
        |s| format!("dla trend {s}"),
    );
    summary["next"] = json!(next);
    if let Some(plan) = &out.time_plan {
        summary["ends_by_itself"] = json!(plan.ends_by_itself());
    } else if manifest.is_test_loop() {
        let secs = opts.timeout_secs.unwrap_or(manifest.timeout_secs);
        summary["ends_by_itself"] = json!(limit::Plan::plain_limit(secs));
    }
    if !out.env_reused.is_empty() {
        summary["env_reused"] = json!(out.env_reused);
    }
    if !out.hung_at_exit.is_empty() {
        summary["hung_at_exit"] = json!(out.hung_at_exit);
    }
    if !out.stopped_early.is_empty() {
        summary["stopped_early"] = json!(out.stopped_early);
    }
    let planned = manifest.warmup + opts.iterations.unwrap_or(manifest.iterations) + opts.extra;
    let attention = attention_lines(
        &manifest,
        &out,
        planned,
        &ledger,
        &hdir_of_run.join(format!("executed-{first}.json")),
    );
    let mut attention = attention;
    let hung_whole: Vec<&str> = out
        .hung_at_exit
        .iter()
        .filter(|l| !out.stopped_early.contains(l))
        .map(String::as_str)
        .collect();
    if !hung_whole.is_empty() {
        attention.push(format!(
            "DRIVER DID NOT EXIT: {} wrote all its rounds (the series is complete) and was stopped; the stack is at the end of its log. Fix the hooks' cleanup before the next harness on this package",
            hung_whole.join(", ")
        ));
    }
    attention.extend(keep::attention(
        &out.pruned_captures,
        dla_core::capture_keep::megabytes_from_env(
            dla_core::capture_keep::KEEP_ENV,
            dla_core::capture_keep::DEFAULT_KEEP_MB,
        ),
    ));
    if !attention.is_empty() {
        // `dla` prints it as the first key of the output.
        summary["_attention"] = json!(attention);
    }
    Ok((
        StageOutcome {
            evidence: vec![ev.to_string()],
            artifacts,
            summary,
            ..StageOutcome::default()
        },
        partial,
    ))
}

/// The probes of a series that read nothing for want of an object: `(probe path, type, python)`,
/// from the limitations `probe <path>: no tracked object of type <T>: ...` (Go) and
/// `probe <path>: no live instance of <module.Class> at this checkpoint ...` (Python). A probe
/// the series has a column for read something at some point (a driver that tracks late, an
/// instance built in a later round), so it is left out.
pub fn unwired_probes(limitations: &[String], columns: &[String]) -> Vec<(String, String, bool)> {
    let go_mark = format!(": {}", dla_core::harness::GO_UNTRACKED_MARK);
    let py_mark = format!(": {}", dla_core::harness::PY_NO_INSTANCE_MARK);
    limitations
        .iter()
        .filter_map(|l| {
            let rest = l.strip_prefix("probe ")?;
            let (path, ty, python) = if let Some((path, after)) = rest.split_once(&go_mark) {
                (path, after.split(':').next()?.trim(), false)
            } else {
                let (path, after) = rest.split_once(&py_mark)?;
                // `<module.Class> at this checkpoint`: the class is the last dotted part.
                let full = after.split_whitespace().next()?;
                (path, full.rsplit('.').next()?.trim(), true)
            };
            let has_column = columns.iter().any(|c| {
                c.strip_prefix("probe:").is_some_and(|rest| {
                    rest == path
                        || rest
                            .strip_prefix(path)
                            .is_some_and(|tail| tail.starts_with('.'))
                })
            });
            (!ty.is_empty() && !has_column).then(|| (path.to_owned(), ty.to_owned(), python))
        })
        .collect()
}

/// The attention line for listed probes that had no object to read, or `None`.
fn unwired_probe_line(out: &RunOutput, harness: &str) -> Option<String> {
    let probes = unwired_probes(&out.limitations, &out.probe_columns);
    if probes.is_empty() {
        return None;
    }
    let mut types: Vec<&str> = Vec::new();
    for (_, t, _) in &probes {
        if !types.contains(&t.as_str()) {
            types.push(t);
        }
    }
    // The first listed probe names the fix: Python keeps an instance alive, Go tracks one.
    let fix = if probes[0].2 {
        dla_core::harness::not_wired_remedy_short(
            &dla_core::harness::ProbeTarget::PyInstance {
                module: String::new(),
                qualname: String::new(),
                attr: String::new(),
            },
            types[0],
        )
    } else {
        format!("add dlaTrack(<your {}>) in dlaSetup", types[0])
    };
    let what = if probes[0].2 {
        format!("{} probe(s) found no live instance", probes.len())
    } else {
        format!("{} listed probe(s) have no tracked object", probes.len())
    };
    Some(clip(
        &format!(
            "PROBE NOT WIRED: {fix}, then dla harness run {harness} again ({what}: {})",
            types.join(", ")
        ),
        160,
    ))
}

/// What the first bytes of `dla harness run` say, at most 3 lines of under about 160 characters,
/// each starting with what to do: a detector hit with its site, a series too short for the gate
/// (or one the process did not finish) and a driver that lowered its step or found the unit too
/// slow, and coverage data that was not written.
pub fn attention_lines(
    manifest: &HarnessManifest,
    out: &RunOutput,
    planned: u32,
    ledger: &dla_core::Ledger,
    executed: &Path,
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let first_series = out.series.first().map(String::as_str).unwrap_or("S<n>");
    // First: a listed probe with no tracked object read nothing, so the trend would say
    // `not_wired`. The fix is one line in the driver, so the run says it at once.
    if let Some(l) = unwired_probe_line(out, &manifest.id) {
        lines.push(l);
    }
    // A hit the collector freed is a missing close, not the lead: it is shown only when no other
    // hit with a site exists.
    let has_site = |d: &&Value| d["site"].as_str().is_some_and(|s| !s.is_empty());
    let collected = |d: &&Value| d["lib"] == "python" && d["kind"] == KIND_RESOURCE_WARNING;
    if let Some(hit) = out
        .detectors
        .iter()
        .find(|d| has_site(d) && !collected(d))
        .or_else(|| out.detectors.iter().find(has_site))
    {
        let site = hit["site"].as_str().unwrap_or("");
        let held = hit["sites"][0]["count"]
            .as_u64()
            .map_or(String::new(), |c| format!(" ({c} registered)"));
        let finding = ledger
            .findings()
            .find(|f| f.site.as_deref() == Some(site))
            .map_or(String::new(), |f| format!(", finding {}", f.id));
        let kind = hit["kind"].as_str().unwrap_or("");
        let text = match (hit["lib"].as_str().unwrap_or(""), kind) {
            ("python", KIND_RESOURCE_WARNING) => format!(
                "READ THE DETECTOR HIT: an unclosed object made at {site} was closed by the collector: a missing close, not retained memory; check the os.fds column{finding}"
            ),
            ("python", KIND_RESOURCE_WARNING_EXIT) => format!(
                "READ THE DETECTOR HIT: an unclosed object made at {site} was still alive at exit: read what holds it{finding}"
            ),
            ("node", _) => format!(
                "READ THE DETECTOR HIT: listeners pile up at {site}{held}{finding}; dla trend {first_series} shows the rising column"
            ),
            (lib, _) => format!("READ THE DETECTOR HIT: {lib} reported {site}{finding}"),
        };
        lines.push(clip(&text, 160));
    }
    for l in &out.left_stopped {
        lines.push(clip(&format!("LEFTOVER STOPPED: {l}"), 160));
    }
    if let Some(l) = out
        .time_plan
        .as_ref()
        .and_then(|p| p.attention(&out.limitations))
    {
        lines.push(clip(&l, 160));
    }
    let need = dla_stats::GateThresholds::default().min_points;
    let measured = out.points.saturating_sub(manifest.warmup);
    // A series the process ended on purpose is short, not cut: its retention record exists.
    let stopped = !out.stopped_early.is_empty();
    if stopped {
        lines.push(clip(
            &format!(
                "SERIES STOPPED EARLY: {} of {planned} points; the time limit left no room for another round and the retention record. The record is taken; the series is short and shows no flat line",
                out.points
            ),
            160,
        ));
    }
    if out.capture_run
        && out.earlier_full_series
        && out.tool.is_none()
        && !out.series.is_empty()
        && (measured < need || out.points < planned)
    {
        // The series of this harness exists already: this run was for the capture, and what it
        // gives is read with the summarize commands.
        let names: Vec<String> = out
            .capture_commands
            .iter()
            .take(2)
            .map(|c| c.split(' ').take(3).collect::<Vec<_>>().join(" "))
            .collect();
        lines.push(clip(
            &format!(
                "THIS RUN WAS FOR THE CAPTURE: the series of {} exists already; read the capture with {}",
                manifest.id,
                if names.is_empty() {
                    "the dla summarize commands listed".to_owned()
                } else {
                    names.join(" and ")
                }
            ),
            160,
        ));
    } else if out.tool.is_none() && !out.series.is_empty() && measured < need {
        let cut = out.points < planned
            && !stopped
            && !out
                .limitations
                .iter()
                .any(|l| l.starts_with("the test loop cut its rounds"));
        let mode = out.modes.first().map_or("fresh", |m| m.as_str());
        lines.push(clip(
            &format!(
                "SERIES TOO SHORT ({measured} points after warm-up, the gate needs {need}{}): run dla harness run {} --mode {mode} without --iterations, then dla trend",
                if cut { "; the process was cut" } else { "" },
                manifest.id
            ),
            160,
        ));
    } else if out.tool.is_none() && out.points < planned && !out.series.is_empty() && !stopped {
        lines.push(clip(
            &format!(
                "PROCESS CUT: {} of {planned} points arrived; give the harness more time (timeout_secs in harness.json) or a cheaper unit before trusting the series",
                out.points
            ),
            160,
        ));
    }
    if let Some(l) = out.limitations.iter().find(|l| {
        l.starts_with("the driver lowered its step")
            || l.starts_with("the unit is too slow")
            || l.starts_with("the test loop lowered its step")
            || l.starts_with("the tests are too slow for a series")
    }) {
        lines.push(clip(&format!("DRIVER STEP: {l}"), 160));
    }
    // A test class (JUnit loop) or test file (pytest loop) the loop left out: the targets it was
    // chosen for were not measured by it, and what it runs is smaller than the suite.
    for (marker, label) in [
        ("dropped test class ", "TEST CLASS DROPPED"),
        ("dropped test file ", "TEST FILE DROPPED"),
    ] {
        let dropped: Vec<&str> = out
            .limitations
            .iter()
            .filter_map(|l| l.find(marker).map(|i| &l[i + marker.len()..]))
            .collect();
        if let Some(first) = dropped.first() {
            lines.push(clip(&format!("{label} ({}): {first}", dropped.len()), 160));
        }
    }
    if out
        .limitations
        .iter()
        .any(|l| l.starts_with("reduced record"))
    {
        lines.push(clip(
            &format!(
                "REDUCED RECORD: a point lost sections (probes, types, groups); targets with no column read unknown: dla harness run {} again before trusting the series",
                manifest.id
            ),
            160,
        ));
    }
    if let Ok(text) = fs::read_to_string(executed)
        && let Ok(doc) = serde_json::from_str::<Value>(&text)
        && doc["kind"] == "none"
        && let Some(note) = doc["note"].as_str().filter(|n| !n.is_empty())
    {
        let killed = out.exits.iter().any(|(_, c)| c.is_none());
        lines.push(clip(
            &format!(
                "NO COVERAGE DATA: {note}{}; targets read unknown",
                if killed {
                    " (a process was killed before it could write it)"
                } else {
                    ""
                }
            ),
            160,
        ));
    }
    lines.truncate(3);
    lines
}

#[cfg(test)]
mod test_hooks {
    use std::cell::RefCell;

    thread_local! {
        /// Runs just before `register_process`, with the live lock held.
        pub static BEFORE_REGISTER: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
    }

    pub fn before_register() {
        BEFORE_REGISTER.with(|h| {
            if let Some(f) = h.borrow().as_ref() {
                f();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::capture_env;
    use crate::harness::{build::PointInput, dumps::parse_record};
    use dla_core::harness::LINE_COUNTS_UNAVAILABLE;

    #[test]
    fn a_dotnet_capture_with_no_file_and_blocked_sockets_says_so() {
        let line = super::dotnet_capture_environment_line(true, true, || true);
        assert_eq!(
            line,
            Some(dla_core::tool_failed::capture_sockets_blocked_line())
        );
        assert!(line.unwrap().contains("allowAllUnixSockets"));
    }

    #[test]
    fn a_dotnet_capture_with_working_sockets_gets_no_socket_line() {
        assert_eq!(
            super::dotnet_capture_environment_line(true, true, || false),
            None
        );
    }

    #[test]
    fn missing_tools_get_the_tools_line_and_never_the_socket_line() {
        let line = super::dotnet_capture_environment_line(true, false, || panic!("not asked"));
        assert_eq!(
            line,
            Some(dla_core::tool_failed::capture_tools_missing_line(
                dla_core::tool_failed::DOTNET_DIAGNOSTICS
            ))
        );
    }

    #[test]
    fn no_dotnet_kind_without_a_file_adds_no_line() {
        let never = || panic!("not asked");
        assert_eq!(
            super::dotnet_capture_environment_line(false, true, never),
            None
        );
        assert_eq!(
            super::dotnet_capture_environment_line(false, false, never),
            None
        );
    }

    #[test]
    fn the_in_run_dump_is_set_by_allocated_bytes_when_the_calibration_run_gave_them() {
        let env = capture_env(120.0, Some(4_000_000.0));
        assert_eq!(
            env,
            vec![
                ("DLA_CAPTURE_AT_MS", "60".to_owned()),
                ("DLA_CAPTURE_AT_ALLOC", "2000000".to_owned()),
                ("DLA_CAPTURE_CAL_ALLOC", "4000000".to_owned())
            ]
        );
        let env = capture_env(120.0, None);
        assert_eq!(env, vec![("DLA_CAPTURE_AT_MS", "60".to_owned())]);
        // The calibration run's own bytes go to the agent as they are, rounded.
        let env = capture_env(120.0, Some(3_419_667.6));
        assert_eq!(
            env.last(),
            Some(&(
                dla_core::harness::ENV_CAPTURE_CAL_ALLOC,
                "3419668".to_owned()
            ))
        );
    }

    #[test]
    fn the_retry_runs_only_when_twice_the_first_run_is_left() {
        assert!(super::retry_has_time(Some(20.0), 10.0));
        assert!(super::retry_has_time(Some(25.0), 10.0));
        assert!(!super::retry_has_time(Some(19.9), 10.0));
        assert!(!super::retry_has_time(Some(0.0), 10.0));
        assert!(super::retry_has_time(None, 10_000.0));
    }

    #[test]
    fn the_retry_asks_for_the_dump_at_30_percent_of_the_work_past_the_start_bytes() {
        assert_eq!(super::RETRY_AT_FRACTION, 0.3);
        let env = super::retry_env(400.0, 5_000_000.0, Some(1_000_000));
        assert_eq!(
            env,
            vec![
                ("DLA_CAPTURE_AT_MS", "120".to_owned()),
                ("DLA_CAPTURE_AT_ALLOC", "2200000".to_owned()),
                ("DLA_CAPTURE_CAL_ALLOC", "5000000".to_owned())
            ]
        );
        // No start bytes in the note: 30% of the whole.
        let env = super::retry_env(400.0, 5_000_000.0, None);
        assert_eq!(env[1], ("DLA_CAPTURE_AT_ALLOC", "1500000".to_owned()));
        // Start bytes at or past the calibration bytes: 30% of the whole too.
        let env = super::retry_env(400.0, 5_000_000.0, Some(5_000_000));
        assert_eq!(env[1], ("DLA_CAPTURE_AT_ALLOC", "1500000".to_owned()));
        let env = super::retry_env(400.0, 5_000_000.0, Some(9_000_000));
        assert_eq!(env[1], ("DLA_CAPTURE_AT_ALLOC", "1500000".to_owned()));
        // The time is at least 1 ms.
        let env = super::retry_env(1.0, 5_000_000.0, None);
        assert_eq!(env[0], ("DLA_CAPTURE_AT_MS", "1".to_owned()));
    }

    fn calibration(
        run_ms: f64,
        allocated: f64,
        main_start_ms: Option<f64>,
        main_start_bytes: Option<f64>,
    ) -> super::Calibration {
        super::Calibration {
            secs: 0.1,
            run_ms: Some(run_ms),
            allocated: Some(allocated),
            main_start_ms,
            main_start_bytes,
            half_ms: None,
            failure: None,
        }
    }

    #[test]
    fn a_retry_counts_30_percent_from_the_start_of_main_when_the_calibration_stamped_it() {
        // Main ran 90 ms and allocated 3 MB of the run's 3.3 MB: 27 ms and 900 kB.
        let cal = calibration(100.0, 3_300_000.0, Some(10.0), Some(300_000.0));
        assert_eq!(
            super::retry_share_env(&cal, Some(650_000)),
            vec![
                ("DLA_CAPTURE_MAIN_MS", "27".to_owned()),
                ("DLA_CAPTURE_MAIN_ALLOC", "900000".to_owned()),
                ("DLA_CAPTURE_CAL_MAIN_ALLOC", "3000000".to_owned()),
            ]
        );
        // No stamp: the absolute targets of an old agent, 30% of the whole past the start bytes.
        let old = calibration(100.0, 3_300_000.0, None, None);
        let env = super::retry_share_env(&old, Some(300_000));
        assert_eq!(env[0], ("DLA_CAPTURE_AT_MS", "30".to_owned()));
        assert_eq!(env[1], ("DLA_CAPTURE_AT_ALLOC", "1200000".to_owned()));
    }

    #[test]
    fn a_calibration_gives_main_s_time_and_bytes_from_its_own_stamp() {
        let cal = calibration(100.0, 3_300_000.0, Some(10.0), Some(300_000.0));
        assert_eq!(cal.main_ms(), Some(90.0));
        assert_eq!(cal.main_bytes(), Some(3_000_000.0));
        let old = calibration(100.0, 3_300_000.0, None, None);
        assert_eq!((old.main_ms(), old.main_bytes()), (None, None));
    }

    fn heap_note_file(note: serde_json::Value) -> crate::harness::dumps::DumpFile {
        let rec = serde_json::json!({
            "dla_harness": 1, "phase": "exit", "runtime": "dotnet", "pid": 7,
            "captures": [{"kind": "heap", "file": "dotnet-1.heap.json", "ms": 30}],
        });
        let mut rec = rec;
        rec["captures"][0]
            .as_object_mut()
            .unwrap()
            .extend(note.as_object().unwrap().clone());
        let mut file = crate::harness::dumps::DumpFile::default();
        file.records
            .push(parse_record(&rec.to_string()).expect("a record"));
        file
    }

    #[test]
    fn a_point_is_run_again_only_when_its_heap_note_says_the_dump_froze_after_main() {
        use dla_core::runtime::Runtime;
        let file = heap_note_file(serde_json::json!({
            "role": "heap graph, requested in the run at 31 ms but frozen after Main returned (an exit dump)",
            "after_main": true, "alloc_start": 650000, "alloc_cal": 4000000,
        }));
        assert_eq!(
            super::retry_after_main(&file, Runtime::Dotnet, 100),
            Some(super::AfterMain {
                requested_ms: Some(31),
                alloc_start: Some(650_000)
            })
        );
        let file = heap_note_file(serde_json::json!({"after_main": true}));
        assert_eq!(
            super::retry_after_main(&file, Runtime::Dotnet, 100),
            Some(super::AfterMain {
                requested_ms: None,
                alloc_start: None
            })
        );
        let file =
            heap_note_file(serde_json::json!({"role": "heap graph, taken in the run at 31 ms"}));
        assert_eq!(super::retry_after_main(&file, Runtime::Dotnet, 100), None);
        let file = heap_note_file(serde_json::json!({"after_main": false}));
        assert_eq!(super::retry_after_main(&file, Runtime::Dotnet, 100), None);
        assert_eq!(
            super::retry_after_main(
                &crate::harness::dumps::DumpFile::default(),
                Runtime::Dotnet,
                100
            ),
            None
        );
    }

    #[test]
    fn the_remover_lines_asked_for_skip_an_adding_line_before_the_cap() {
        // Removers [A, R1, R2, R3] with A an adding line: the run asks for R1, R2 and R3, the
        // lines the trend counts, so that none of them has no count.
        let a = dla_core::ledger::Annotation {
            writers: vec!["src/a.py:5".into()],
            removers: vec![
                "src/a.py:5".into(),
                "src/a.py:11".into(),
                "src/a.py:12".into(),
                "src/a.py:13".into(),
            ],
            ..Default::default()
        };
        assert_eq!(
            super::remover_lines(&a),
            [
                ("src/a.py".to_owned(), 11),
                ("src/a.py".to_owned(), 12),
                ("src/a.py".to_owned(), 13)
            ]
        );
    }

    #[test]
    fn a_stopped_driver_feeds_the_pace_with_the_runners_clock_as_a_lower_bound() {
        let res = super::ExecResult {
            wall_ms: 60_000,
            reached_ms: Some(2_500),
            progress: Some((30.0, 1_200)),
            ..Default::default()
        };
        // All rounds written: the planned size at the time of the last one, not the kill's wall.
        assert_eq!(super::stop_pace_sample(true, 80.0, &res), Some((80.0, 2.5)));
        // Cut: the size of the last checkpoint at the time it was seen.
        assert_eq!(
            super::stop_pace_sample(false, 80.0, &res),
            Some((30.0, 1.2))
        );
        let none = super::ExecResult::default();
        assert_eq!(super::stop_pace_sample(true, 80.0, &none), None);
        assert_eq!(super::stop_pace_sample(false, 80.0, &none), None);
    }

    /// A run directory whose ledger has `n` census findings: finding `i` has its site at
    /// `a/m<i>.py:3`, an adding writer at line 9 and removers at lines 12, 14, 16 and 18 of the
    /// same file (four: only three are counted).
    fn ledger_with_removers(n: u32) -> (tempfile::TempDir, ToolCtx) {
        use dla_core::{
            NewEvidence, NewFinding, Origin,
            evidence::{Authority, EvidenceCoverage, EvidenceKind, Source, Tool},
        };
        let dir = tempfile::tempdir().unwrap();
        let mut l = dla_core::Ledger::create(dir.path()).unwrap();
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
            kind: EvidenceKind::CensusHolder,
            result: json!({"lang": "python"}),
            raw: None,
            coverage: EvidenceCoverage::default(),
            limitations: vec![],
            unknowns: vec![],
        })
        .unwrap();
        for i in 1..=n {
            let mut nf = NewFinding::new(
                Origin::parse("census").unwrap(),
                vec![dla_core::EvidenceId::new(1)],
            );
            nf.site = Some(format!("a/m{i}.py:3"));
            l.add_finding(nf).unwrap();
            l.annotate(
                &dla_core::FindingId::new(i),
                vec![format!("a/m{i}.py:9")],
                [12, 14, 16, 18]
                    .iter()
                    .map(|n| format!("a/m{i}.py:{n}"))
                    .collect(),
                Some("n".into()),
            )
            .unwrap();
        }
        let ctx = ToolCtx {
            project: dir.path().to_path_buf(),
            run_dir: dir.path().to_path_buf(),
            run_id: "r1".into(),
            source_commit: "abc".into(),
            data_flag: None,
            worker: None,
        };
        (dir, ctx)
    }

    fn manifest_of(n: u32, runtime: dla_core::runtime::Runtime) -> HarnessManifest {
        let mut m = tests_support::manifest();
        m.runtime = runtime;
        m.targets = (1..=n).map(dla_core::FindingId::new).collect();
        m
    }

    #[test]
    fn the_python_lines_of_a_target_are_its_site_its_adders_and_three_removers_in_rank_order() {
        let (_dir, ctx) = ledger_with_removers(2);
        let m = manifest_of(2, dla_core::runtime::Runtime::Python);
        assert_eq!(
            super::target_lines(&ctx, &m),
            [
                "a/m1.py:3",
                "a/m1.py:9",
                "a/m1.py:12",
                "a/m1.py:14",
                "a/m1.py:16",
                "a/m2.py:3",
                "a/m2.py:9",
                "a/m2.py:12",
                "a/m2.py:14",
                "a/m2.py:16",
            ]
        );
    }

    #[test]
    fn the_cap_of_python_lines_cuts_the_lowest_ranked_targets_first() {
        // 50 targets of 5 lines each: the 200 lines the agent is given are the first 40 targets.
        let (_dir, ctx) = ledger_with_removers(50);
        let m = manifest_of(50, dla_core::runtime::Runtime::Python);
        let env = super::lines_env(&super::target_lines(&ctx, &m)).unwrap();
        let given: Vec<&str> = env.split(',').collect();
        assert_eq!(given.len(), 200);
        assert_eq!(given[0], "a/m1.py:3");
        assert_eq!(given[199], "a/m40.py:16");
        assert!(!env.contains("a/m41.py"), "{env}");
    }

    #[test]
    fn the_counted_lines_of_rust_go_and_node_have_the_removers_after_the_adders_of_each_target() {
        let (_dir, ctx) = ledger_with_removers(2);
        for rt in [
            dla_core::runtime::Runtime::Rust,
            dla_core::runtime::Runtime::Go,
            dla_core::runtime::Runtime::Node,
        ] {
            let m = manifest_of(2, rt);
            let got: Vec<String> = super::writer_lines(&ctx, &m)
                .into_iter()
                .map(|(f, l)| format!("{f}:{l}"))
                .collect();
            assert_eq!(
                got,
                [
                    "a/m1.py:9",
                    "a/m1.py:12",
                    "a/m1.py:14",
                    "a/m1.py:16",
                    "a/m2.py:9",
                    "a/m2.py:12",
                    "a/m2.py:14",
                    "a/m2.py:16",
                ],
                "{rt:?}"
            );
        }
    }

    #[test]
    fn listed_probes_with_no_tracked_object_make_the_first_attention_line() {
        let limits = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let found = super::unwired_probes(
            &limits(&[
                "probe pkg.Cache.a: no tracked object of type Cache: call dlaTrack(<your Cache>) in setup",
                "probe pkg.Cache.b: no tracked object of type Cache: call dlaTrack(<your Cache>) in setup",
                "probe pkg.Pool.c: no tracked object of type Pool: call dlaTrack(<your Pool>) in setup",
                "probe pkg.Cache.d: type sync.Map has no length",
                "the unit is too slow",
            ]),
            &[],
        );
        assert_eq!(
            found,
            [
                ("pkg.Cache.a".to_owned(), "Cache".to_owned(), false),
                ("pkg.Cache.b".to_owned(), "Cache".to_owned(), false),
                ("pkg.Pool.c".to_owned(), "Pool".to_owned(), false),
            ]
        );
        assert!(super::unwired_probes(&limits(&["the unit is too slow"]), &[]).is_empty());
        // A probe the series has a column for (it tracked late) is dropped; others stay.
        let late = super::unwired_probes(
            &limits(&[
                "probe pkg.Cache.a: no tracked object of type Cache: call dlaTrack(<your Cache>) in setup",
                "probe pkg.Pool.c: no tracked object of type Pool: call dlaTrack(<your Pool>) in setup",
            ]),
            &[
                "probe:pkg.Cache.a".to_owned(),
                "probe:pkg.Pool.cx".to_owned(),
            ],
        );
        assert_eq!(late, [("pkg.Pool.c".to_owned(), "Pool".to_owned(), false)]);
        let sized = super::unwired_probes(
            &limits(&[
                "probe pkg.Cache.a: no tracked object of type Cache: call dlaTrack(<your Cache>) in setup",
            ]),
            &["probe:pkg.Cache.a.size".to_owned()],
        );
        assert!(sized.is_empty(), "{sized:?}");
        // The line comes first, names each type once, and survives the cut to three lines.
        let dir = tempfile::tempdir().unwrap();
        let ledger = dla_core::Ledger::create(dir.path()).unwrap();
        let m = tests_support::manifest();
        let out = RunOutput {
            series: vec!["S1".into()],
            points: 5,
            modes: vec![KeyMode::Fresh],
            detectors: vec![
                json!({"lib": "node", "text": "x", "site": "src/a.js:9", "sites": [{"site": "src/a.js:9", "count": 11}]}),
            ],
            limitations: limits(&[
                "probe pkg.Cache.a: no tracked object of type Cache: call dlaTrack(<your Cache>) in setup",
                "probe pkg.Cache.b: no tracked object of type Cache: call dlaTrack(<your Cache>) in setup",
                "probe pkg.Pool.c: no tracked object of type Pool: call dlaTrack(<your Pool>) in setup",
                "the driver lowered its step from 90 to 30 units per round after round 1: slow",
            ]),
            ..RunOutput::default()
        };
        let lines = attention_lines(&m, &out, 9, &ledger, &dir.path().join("none.json"));
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            lines[0].starts_with("PROBE NOT WIRED: add dlaTrack(<your Cache>)")
                && lines[0].contains("3 listed probe(s)")
                && lines[0].contains("Cache, Pool"),
            "{lines:?}"
        );
        assert!(
            lines[0].contains("dla harness run") && lines[0].contains("dlaTrack(<your Cache>)"),
            "{lines:?}"
        );
        assert!(lines.iter().all(|l| l.len() <= 160), "{lines:?}");
    }

    #[test]
    fn a_python_instance_probe_with_no_live_instance_makes_its_own_first_attention_line() {
        let limits = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let lim = limits(&[
            "probe pkg.mod.Registry._items: no live instance of pkg.mod.Registry at this checkpoint: nothing measured",
            "probe pkg.mod.Server._conns: no live instance of pkg.mod.Server at this checkpoint: nothing measured",
            "probe pkg.mod.Other.x: 2 live instances found, none has the attribute set",
        ]);
        let found = super::unwired_probes(&lim, &[]);
        assert_eq!(
            found,
            [
                (
                    "pkg.mod.Registry._items".to_owned(),
                    "Registry".to_owned(),
                    true
                ),
                (
                    "pkg.mod.Server._conns".to_owned(),
                    "Server".to_owned(),
                    true
                ),
            ]
        );
        // An instance built in a later round has a value at some point: not listed.
        let late = super::unwired_probes(&lim, &["probe:pkg.mod.Registry._items".to_owned()]);
        assert_eq!(late.len(), 1, "{late:?}");
        assert_eq!(late[0].1, "Server");
        let dir = tempfile::tempdir().unwrap();
        let ledger = dla_core::Ledger::create(dir.path()).unwrap();
        let m = tests_support::manifest();
        let out = RunOutput {
            series: vec!["S1".into()],
            points: 5,
            modes: vec![KeyMode::Fresh],
            limitations: lim,
            ..RunOutput::default()
        };
        let lines = attention_lines(&m, &out, 9, &ledger, &dir.path().join("none.json"));
        assert!(
            lines[0].starts_with(
                "PROBE NOT WIRED: keep an instance of Registry alive until the last checkpoint"
            ) && lines[0].contains("dla harness run")
                && lines[0].contains("2 probe(s) found no live instance"),
            "{lines:?}"
        );
        assert!(!lines[0].contains("dlaTrack"), "{lines:?}");
        assert!(lines[0].chars().count() <= 160, "{lines:?}");
    }

    #[test]
    fn the_allocation_stack_points_of_a_rust_driver_are_geometric() {
        // A container that doubles its capacity reallocates between two points whose units
        // differ by a factor of two or more: with step 2^20 and evenly spaced points its
        // capacities would be 2^20, 2^21, 2^22, 2^22 (equal at the last two).
        let pts = super::alloc_points(1 << 20);
        assert_eq!(pts.len(), super::ALLOC_POINTS as usize);
        let units: Vec<u64> = pts.iter().map(|p| p.1).collect();
        assert_eq!(units, [1 << 20, 1 << 21, 1 << 22, 1 << 23]);
        assert!(units.windows(2).all(|w| w[1] >= 2 * w[0]), "{units:?}");
        // The rounds a process runs are the units over the step; x is recorded as the units.
        assert!(pts.iter().all(|&(r, u)| u == (1 << 20) * u64::from(r)));
        assert_eq!(super::alloc_points(0).iter().map(|p| p.1).sum::<u64>(), 0);
    }

    fn point(mut rec: serde_json::Value) -> PointInput {
        rec["dla_harness"] = 1.into();
        rec["phase"] = "exit".into();
        PointInput {
            rec: parse_record(&rec.to_string()),
            ..PointInput::default()
        }
    }

    #[test]
    fn a_run_whose_agent_could_not_count_lines_writes_a_file_that_says_so() {
        let note = format!(
            "{LINE_COUNTS_UNAVAILABLE}: another tool already traces this process (sys.settrace)"
        );
        let blind = vec![
            point(serde_json::json!({"limitations": ["other", note]})),
            point(serde_json::json!({"limitations": [note]})),
        ];
        let runs = super::line_runs_of("S1", &blind).expect("a file is written");
        assert!(runs.sites.is_empty());
        assert_eq!(runs.unavailable.as_deref(), Some(note.as_str()));
        assert_eq!(runs.series, "S1");
        // Records that say nothing about lines write nothing (a missing file stays a missing record).
        let silent = vec![
            point(serde_json::json!({"limitations": ["other"]})),
            point(serde_json::json!({})),
        ];
        assert!(super::line_runs_of("S1", &silent).is_none());
        // Counts win over a note of another point: the counts are the record.
        let counted = vec![
            point(serde_json::json!({"line_counts": {"a.py:3": 4}})),
            point(serde_json::json!({"limitations": [note]})),
        ];
        let runs = super::line_runs_of("S1", &counted).unwrap();
        assert_eq!(runs.unavailable, None);
        assert_eq!(runs.sites["a.py:3"], vec![Some(4.0), None]);
    }

    #[test]
    fn every_note_the_python_agent_gives_for_lines_it_could_not_count_starts_with_the_marker() {
        let notes: Vec<&str> = crate::harness::templates::PY_AGENT
            .lines()
            .filter(|l| l.contains("_lines[\"note\"] = "))
            .collect();
        assert!(notes.len() >= 2, "{notes:?}");
        for n in notes {
            assert!(
                n.contains(&format!("\"{LINE_COUNTS_UNAVAILABLE}")),
                "an agent note that the marker does not match: {n}"
            );
        }
    }

    #[test]
    fn a_pinned_toolchain_is_read_from_the_toml_or_the_bare_file_at_or_above_the_crate() {
        let dir = tempfile::tempdir().unwrap();
        let w = dir.path();
        std::fs::create_dir_all(w.join("m/src")).unwrap();
        assert_eq!(super::pinned_toolchain(w, &w.join("m")), None);
        std::fs::write(
            w.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.80.0\"\n",
        )
        .unwrap();
        assert_eq!(
            super::pinned_toolchain(w, &w.join("m")),
            Some(("1.80.0".to_owned(), "rust-toolchain.toml".to_owned()))
        );
        std::fs::write(w.join("m/rust-toolchain"), "# pinned\nnightly-2024-05-01\n").unwrap();
        assert_eq!(
            super::pinned_toolchain(w, &w.join("m")),
            Some(("nightly-2024-05-01".to_owned(), "rust-toolchain".to_owned()))
        );
    }

    #[test]
    fn the_lines_the_agent_counts_are_listed_once_and_bounded() {
        let v = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(lines_env(&[]), None);
        assert_eq!(
            lines_env(&v(&["a.py:1", "b.py:2", "a.py:1", "x,y:3"])).as_deref(),
            Some("a.py:1,b.py:2")
        );
        let many: Vec<String> = (0..MAX_LINES + 50).map(|n| format!("a.py:{n}")).collect();
        assert_eq!(lines_env(&many).unwrap().split(',').count(), MAX_LINES);
    }

    use super::*;

    fn counted(entries: &[(&str, u32, Option<u64>)]) -> Vec<Value> {
        entries
            .iter()
            .map(|(f, l, c)| json!({"file": f, "line": l, "count": c}))
            .collect()
    }

    fn group(id: &str, lines: &[(&str, u32)]) -> (String, Vec<lines::Wanted>) {
        (
            id.to_owned(),
            lines.iter().map(|(f, l)| ((*f).to_owned(), *l)).collect(),
        )
    }

    #[test]
    fn a_coverage_run_is_taken_again_when_every_writer_line_of_a_target_counted_zero() {
        let groups = [group("F1", &[("a.rs", 5)]), group("F2", &[("a.rs", 9)])];
        let c = counted(&[("a.rs", 5, Some(0)), ("a.rs", 9, Some(30))]);
        assert_eq!(longer_cover(&groups, &c, 8), Some(vec!["F1".to_owned()]));
        // Every writer line ran: no second process.
        let ran = counted(&[("a.rs", 5, Some(2)), ("a.rs", 9, Some(30))]);
        assert_eq!(longer_cover(&groups, &ran, 8), None);
        // One writer line of a target ran: the target ran.
        let two = [group("F1", &[("a.rs", 5), ("a.rs", 6)])];
        let c = counted(&[("a.rs", 5, Some(0)), ("a.rs", 6, Some(1))]);
        assert_eq!(longer_cover(&two, &c, 8), None);
        let c = counted(&[("a.rs", 5, Some(0)), ("a.rs", 6, Some(0))]);
        assert_eq!(longer_cover(&two, &c, 8), Some(vec!["F1".to_owned()]));
    }

    #[test]
    fn a_line_that_could_not_be_counted_is_not_a_zero_and_no_lines_run_nothing_again() {
        let groups = [group("F1", &[("a.rs", 5)])];
        assert_eq!(
            longer_cover(&groups, &counted(&[("a.rs", 5, None)]), 8),
            None
        );
        // A line the record does not list is unknown too.
        assert_eq!(longer_cover(&groups, &[], 8), None);
        assert_eq!(
            longer_cover(&[], &counted(&[("a.rs", 5, Some(0))]), 8),
            None
        );
    }

    #[test]
    fn a_series_of_one_round_is_not_run_again_at_its_own_length() {
        let groups = [group("F1", &[("a.rs", 5)])];
        let c = counted(&[("a.rs", 5, Some(0))]);
        assert_eq!(longer_cover(&groups, &c, 1), None);
        assert_eq!(longer_cover(&groups, &c, 0), None);
        assert!(longer_cover(&groups, &c, 2).is_some());
    }

    #[test]
    fn the_note_of_a_longer_coverage_run_says_the_units_the_finding_and_why() {
        let note = longer_cover_note("p1-fresh-cover", 3960, 3960, &["F41".to_owned()], 440);
        assert_eq!(
            note,
            "the coverage of p1-fresh-cover was taken again at 3960 units: a writer line of F41 had not run in one step of 440 (a writer that starts after a threshold, such as a full buffer)"
        );
    }

    #[test]
    fn the_units_of_a_longer_coverage_run_are_what_the_driver_did_not_what_was_asked() {
        let dump = |x: u64| {
            format!(
                "{{\"dla_harness\":1,\"phase\":\"checkpoint\",\"runtime\":\"rust\",\"x\":440}}\n{{\"dla_harness\":1,\"phase\":\"checkpoint\",\"runtime\":\"rust\",\"x\":{x}}}\n"
            )
        };
        assert_eq!(longer_cover_units(Some(&dump(3960)), "rust", 3960), 3960);
        // The driver lowered its step to fit the time left: it did 1500 of the 3960 units.
        assert_eq!(longer_cover_units(Some(&dump(1500)), "rust", 3960), 1500);
        // A Go driver's records are read for Go only.
        assert_eq!(longer_cover_units(Some(&dump(1500)), "go", 3960), 3960);
        // No dump: the asked units.
        assert_eq!(longer_cover_units(None, "rust", 3960), 3960);
        assert_eq!(longer_cover_units(Some(""), "rust", 3960), 3960);
    }

    #[test]
    fn the_note_of_a_longer_coverage_run_says_when_the_driver_did_fewer_units() {
        let note = longer_cover_note("p1-fresh-cover", 1500, 3960, &["F41".to_owned()], 440);
        assert!(
            note.contains("taken again at 1500 units")
                && note.contains("the driver did 1500 units, not the 3960 asked"),
            "{note}"
        );
    }

    #[test]
    fn the_attention_lines_lead_with_a_detector_hit_a_short_series_and_missing_coverage() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dla_core::Ledger::create(dir.path()).unwrap();
        let m = tests_support::manifest();
        let executed = dir.path().join("executed-S1.json");
        fs::write(
            &executed,
            json!({"kind": "none", "note": "no NODE_V8_COVERAGE data was written to cov/"})
                .to_string(),
        )
        .unwrap();
        let out = RunOutput {
            series: vec!["S1".into()],
            points: 5,
            modes: vec![KeyMode::Fresh],
            exits: vec![("p1-fresh".into(), None)],
            detectors: vec![
                json!({"lib": "node", "text": "MaxListenersExceededWarning: 11 error listeners", "site": "src/a.js:9", "sites": [{"site": "src/a.js:9", "count": 11}]}),
            ],
            limitations: vec![
                "the driver lowered its step from 90 to 30 units per round after round 1: slow"
                    .into(),
            ],
            ..RunOutput::default()
        };
        let lines = attention_lines(&m, &out, 9, &ledger, &executed);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            lines[0].starts_with("READ THE DETECTOR HIT")
                && lines[0].contains("src/a.js:9 (11 registered)"),
            "{lines:?}"
        );
        assert!(
            lines[1].starts_with(
                "SERIES TOO SHORT (4 points after warm-up, the gate needs 8; the process was cut)"
            ),
            "{lines:?}"
        );
        assert!(lines[2].starts_with("DRIVER STEP"), "{lines:?}");
        assert!(lines.iter().all(|l| l.len() <= 160));
        // The test loop's own limitations are shown too: a lowered step and a dropped class.
        let loop_out = RunOutput {
            series: vec!["S1".into()],
            points: 9,
            modes: vec![KeyMode::Fresh],
            limitations: vec![
                "the test loop lowered its step from 2 to 1 runs of the tests per round in round 1: slow".into(),
                "dropped test class a.BrokenTests: none of its tests passed in the first run (x), so it is left out of the loop and the other classes are measured".into(),
                "dropped test class a.SlowTests: it was 9.0 s of the 10.0 s a run of the tests takes".into(),
            ],
            ..RunOutput::default()
        };
        let lines = attention_lines(&m, &loop_out, 9, &ledger, &dir.path().join("none.json"));
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("DRIVER STEP: the test loop lowered its step")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|l| l
                .starts_with("TEST CLASS DROPPED (2): a.BrokenTests: none of its tests passed")),
            "{lines:?}"
        );
        // Nothing to say: no lines.
        let quiet = RunOutput {
            series: vec!["S1".into()],
            points: 9,
            modes: vec![KeyMode::Fresh],
            ..RunOutput::default()
        };
        assert!(attention_lines(&m, &quiet, 9, &ledger, &dir.path().join("none.json")).is_empty());
        // Without room for three lines, coverage is the one left out.
        let cov_only = RunOutput {
            exits: vec![("p1-fresh".into(), None)],
            ..quiet
        };
        let l = attention_lines(&m, &cov_only, 9, &ledger, &executed);
        assert!(
            l[0].starts_with("NO COVERAGE DATA") && l[0].contains("killed"),
            "{l:?}"
        );
    }

    #[test]
    fn a_leftover_a_shortened_loop_and_a_run_for_the_capture_are_attention_lines() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dla_core::Ledger::create(dir.path()).unwrap();
        let m = tests_support::manifest();
        let none = dir.path().join("none.json");
        let plan = limit::Plan::compute(
            420,
            60.0,
            0,
            1,
            (
                &CaptureSet {
                    heap: true,
                    alloc: true,
                    ..CaptureSet::default()
                },
                4,
                true,
            ),
            Duration::from_secs(1800),
        );
        let out = RunOutput {
            series: vec!["S2".into()],
            points: 3,
            modes: vec![KeyMode::Fresh],
            left_stopped: vec![
                "stopped process 4242 that an earlier H1 command left running".into(),
            ],
            time_plan: Some(plan),
            capture_run: true,
            earlier_full_series: true,
            capture_commands: vec![
                "dla summarize heap-graph a.retain.json".into(),
                "dla summarize alloc-stack-diff a.alloc.json b.alloc.json".into(),
            ],
            limitations: vec![
                "the test loop cut its rounds from 9 to 3: one run takes 2.7 s".into(),
            ],
            ..RunOutput::default()
        };
        let lines = attention_lines(&m, &out, 9, &ledger, &none);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            lines[0].starts_with("LEFTOVER STOPPED: stopped process 4242"),
            "{lines:?}"
        );
        assert!(
            lines[1].starts_with("SHORTENED TO FIT 420 s: the loop got 311 s")
                && lines[1].contains("rounds 9 to 3"),
            "{lines:?}"
        );
        assert!(
            lines[2].starts_with("THIS RUN WAS FOR THE CAPTURE: the series of")
                && lines[2].contains("dla summarize heap-graph and dla summarize alloc-stack-diff"),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .all(|l| l.len() <= 160 && !l.contains("SERIES TOO SHORT"))
        );
        // Without a full series before it, the short series says so as before.
        let first = RunOutput {
            earlier_full_series: false,
            ..out
        };
        let lines = attention_lines(&m, &first, 9, &ledger, &none);
        assert!(
            lines.iter().any(|l| l.starts_with("SERIES TOO SHORT")),
            "{lines:?}"
        );
    }

    #[test]
    fn a_dropped_test_file_of_the_pytest_loop_is_an_attention_line_too() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dla_core::Ledger::create(dir.path()).unwrap();
        let m = tests_support::manifest();
        let out = RunOutput {
            series: vec!["S1".into()],
            points: 9,
            modes: vec![KeyMode::Fresh],
            limitations: vec![
                "the test loop lowered its step from 2 to 1 runs of the tests per round in round 1: slow".into(),
                "dropped test file tests/test_broken.py: none of its tests passed in the first run (first failure: tests/test_broken.py::test_one: AssertionError), so it is left out of the loop and the other files are measured".into(),
                "dropped test file tests/test_slow.py: it took 9.0 s of 10.0 s per run and the series would not fit 30 s (left out from run 2 on)".into(),
            ],
            ..RunOutput::default()
        };
        let lines = attention_lines(&m, &out, 9, &ledger, &dir.path().join("none.json"));
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("DRIVER STEP: the test loop lowered its step")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.starts_with(
                "TEST FILE DROPPED (2): tests/test_broken.py: none of its tests passed"
            )),
            "{lines:?}"
        );
        let slow = RunOutput {
            limitations: vec![
                "the tests are too slow for a series: even 1 run per round of 1 test file(s) needs 99 s".into(),
            ],
            ..out
        };
        let lines = attention_lines(&m, &slow, 9, &ledger, &dir.path().join("none.json"));
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("DRIVER STEP: the tests are too slow for a series")),
            "{lines:?}"
        );
    }

    #[test]
    fn the_fix_of_a_failed_pytest_loop_names_the_in_place_build_and_the_driver_not_hooks() {
        let mut m = tests_support::manifest();
        m.runtime = dla_core::runtime::Runtime::Python;
        m.mode = HarnessMode::Driver;
        m.tools.push(dla_core::harness::PYTEST_TOOL.to_owned());
        let fix = harness_failed_fix(&m, "harness/H1/logs/p1-fresh.log");
        for want in [
            "the pytest loop has no hooks to fill",
            "DLA-PYTEST line",
            "python3 -m pip install -e .",
            "setup.py build_ext --inplace",
            "dla harness gen --lang python --driver --next",
            "--runtime python",
        ] {
            assert!(fix.contains(want), "{want} missing from {fix}");
        }
        assert!(!fix.contains("JUnit"), "{fix}");
        // The JUnit loop keeps its own text.
        m.tools = vec![dla_core::harness::JUNIT_TOOL.to_owned()];
        assert!(harness_failed_fix(&m, "x").contains("a JUnit repeat harness has no hooks"));
    }

    #[test]
    fn the_reason_line_of_a_pytest_loop_is_the_first_line_that_is_no_output_drop_or_summary() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("p1-fresh.log");
        fs::write(
            &log,
            "noise\nDLA-PYTEST output of unit 1\nDLA-PYTEST dropped test file a.py: x\nDLA-PYTEST the tests are too slow for a series: even 1 run\nDLA-PYTEST summary: units=1\n",
        )
        .unwrap();
        assert_eq!(
            pytest_reason(&[("p1-fresh".into(), log)]).as_deref(),
            Some("DLA-PYTEST the tests are too slow for a series: even 1 run")
        );
        let quiet = dir.path().join("q.log");
        fs::write(&quiet, "DLA-PYTEST summary: units=9\n").unwrap();
        assert_eq!(pytest_reason(&[("q".into(), quiet)]), None);
    }

    #[test]
    fn the_estimate_of_a_pytest_loop_is_bounded_by_its_timeout_and_other_drivers_are_not() {
        let mut m = tests_support::manifest();
        m.mode = HarnessMode::Driver;
        let limit = Duration::from_secs(1800);
        // A hook driver or a JUnit loop: the pace's figure stands.
        assert_eq!(driver_estimate(&m, 5000.0, limit), 5000.0);
        m.tools.push(dla_core::harness::JUNIT_TOOL.to_owned());
        assert_eq!(driver_estimate(&m, 5000.0, limit), 5000.0);
        // The pytest loop lowers its own step and drops files to fit the timeout.
        m.tools = vec![dla_core::harness::PYTEST_TOOL.to_owned()];
        assert_eq!(driver_estimate(&m, 5000.0, limit), 1800.0);
        assert_eq!(driver_estimate(&m, 300.0, limit), 300.0);
    }

    #[test]
    fn a_phase_note_keeps_the_first_line_and_bounds_it() {
        let dir = tempfile::tempdir().unwrap();
        let dump = dir.path().join("p1.jsonl");
        // No phase file: the note says nothing is known.
        assert!(phase_note(&dump).contains("recorded no phase"));
        fs::write(phase_path(&dump), "   \n").unwrap();
        assert!(phase_note(&dump).contains("recorded no phase"), "blank");
        fs::write(phase_path(&dump), "hook setup (the imports)\nsecond line\n").unwrap();
        assert_eq!(
            phase_note(&dump),
            "; it was killed in: hook setup (the imports)"
        );
        fs::write(phase_path(&dump), format!("{}\n", "x".repeat(900))).unwrap();
        assert_eq!(phase_note(&dump).len(), "; it was killed in: ".len() + 300);
        // A phase of an earlier process is gone before the next one starts.
        clear_phase(&dump);
        assert!(phase_note(&dump).contains("recorded no phase"));
    }

    #[cfg(unix)]
    use dla_core::state::RunState;

    #[cfg(unix)]
    fn test_ctx(dir: &Path) -> ToolCtx {
        ToolCtx {
            project: dir.to_path_buf(),
            run_dir: dir.join(".dla/r1"),
            run_id: "r1".into(),
            source_commit: "abc".into(),
            data_flag: None,
            worker: None,
        }
    }

    /// A ctx over a run directory that has a saved state.
    #[cfg(unix)]
    fn ctx_with_state(dir: &Path) -> ToolCtx {
        let ctx = test_ctx(dir);
        fs::create_dir_all(&ctx.run_dir).unwrap();
        RunState::init(dir.to_str().unwrap(), Some("s"), 3600, None, now_utc())
            .unwrap()
            .save(&ctx.run_dir)
            .unwrap();
        ctx
    }

    #[cfg(unix)]
    fn sleeper_guard(ctx: &ToolCtx, register: bool) -> ChildGuard<'_> {
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let start_time = os::process_start_time(pid);
        if register {
            ctx.register_process(ProcessRecord {
                pid,
                start_time: start_time.clone(),
                kind: ProcessKind::Harness,
                command: "sleep".into(),
                started_at: now_utc(),
                stopped_at: None,
                role: dla_core::state::ProcessRole::Started,
                worker: None,
                cleanup: Vec::new(),
            })
            .unwrap();
        }
        ChildGuard {
            ctx,
            child,
            pid,
            start_time,
            registered: register,
            done: false,
        }
    }

    #[cfg(unix)]
    fn stopped(ctx: &ToolCtx, pid: u32) -> bool {
        RunState::load(&ctx.run_dir)
            .unwrap()
            .processes
            .iter()
            .any(|p| p.pid == pid && p.stopped_at.is_some())
    }

    /// A stop signal that lands between the two steps of `finish` sweeps the live list: at that
    /// point the process must still be listed or its record already stopped, or the sweep skips
    /// it and `stopped_at` stays unset.
    #[cfg(unix)]
    #[test]
    fn finish_never_leaves_a_process_neither_live_nor_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_with_state(dir.path());
        let live: Live = Arc::new(Mutex::new(LiveState::default()));
        LIVE.with(|l| *l.borrow_mut() = Some(Arc::clone(&live)));
        let mut guard = sleeper_guard(&ctx, true);
        let pid = guard.pid;
        live.lock()
            .unwrap()
            .procs
            .push((pid, guard.start_time.clone()));
        let seen = std::cell::Cell::new(None);
        guard
            .finish_with(|| {
                let listed = live.lock().unwrap().procs.iter().any(|(p, _)| *p == pid);
                seen.set(Some((listed, stopped(&ctx, pid))));
            })
            .unwrap();
        let (listed, marked) = seen.get().unwrap();
        assert!(listed || marked, "a sweep here would miss the process");
        assert!(stopped(&ctx, pid));
        assert!(live.lock().unwrap().procs.is_empty());
        LIVE.with(|l| *l.borrow_mut() = None);
        let _ = guard.child.kill();
        let _ = guard.child.wait();
    }

    /// A panic in `register_process` unwinds while the spawn section still holds the live lock;
    /// the child guard's drop must not wait for that lock.
    #[cfg(unix)]
    #[test]
    fn a_panic_while_registering_does_not_deadlock_the_guard_drop() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_ctx(dir.path());
        let live: Live = Arc::new(Mutex::new(LiveState::default()));
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx2 = ctx.clone();
        let dir2 = dir.path().to_path_buf();
        let t = thread::spawn(move || {
            LIVE.with(|l| *l.borrow_mut() = Some(live));
            test_hooks::BEFORE_REGISTER
                .with(|h| *h.borrow_mut() = Some(Box::new(|| panic!("injected"))));
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                exec(
                    &ctx2,
                    &ExecSpec {
                        argv: vec!["sleep".into(), "30".into()],
                        cwd: dir2.clone(),
                        env: Vec::new(),
                        log: dir2.join("out.log"),
                        stderr_log: None,
                        timeout: Duration::from_secs(60),
                        sample: false,
                        command: "sleep",
                        vgdb: None,
                        finish: None,
                        runtime: None,
                    },
                )
            }));
            let _ = tx.send(r.is_err());
        });
        let panicked = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the guard's drop deadlocked on the live lock");
        assert!(panicked);
        t.join().unwrap();
    }

    /// A signal that is stopping the run sets `stopping` under the live lock before it sweeps:
    /// a process that is started afterwards would be missed by the sweep, so none starts.
    #[cfg(unix)]
    #[test]
    fn no_process_starts_once_the_stop_handler_has_swept() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            project: dir.path().to_path_buf(),
            run_dir: dir.path().join(".dla/r1"),
            run_id: "r1".into(),
            source_commit: "abc".into(),
            data_flag: None,
            worker: None,
        };
        let live: Live = Arc::new(Mutex::new(LiveState {
            procs: Vec::new(),
            stopping: true,
        }));
        LIVE.with(|l| *l.borrow_mut() = Some(live));
        let marker = dir.path().join("started");
        let res = exec(
            &ctx,
            &ExecSpec {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    format!("touch {}", marker.display()),
                ],
                cwd: dir.path().to_path_buf(),
                env: Vec::new(),
                log: dir.path().join("out.log"),
                stderr_log: None,
                timeout: Duration::from_secs(5),
                sample: false,
                command: "touch",
                vgdb: None,
                finish: None,
                runtime: None,
            },
        )
        .unwrap();
        LIVE.with(|l| *l.borrow_mut() = None);
        assert!(res.pid.is_none());
        assert!(
            res.spawn_error
                .as_deref()
                .is_some_and(|e| e.contains("being stopped by a signal")),
            "{:?}",
            res.spawn_error
        );
        assert!(!marker.exists(), "the process ran");
    }

    fn sh_on_path() -> bool {
        Command::new("sh")
            .args(["-c", "true"])
            .status()
            .is_ok_and(|s| s.success())
    }

    fn plain_ctx(dir: &Path) -> ToolCtx {
        let ctx = ToolCtx {
            project: dir.to_path_buf(),
            run_dir: dir.join(".dla/r1"),
            run_id: "r1".into(),
            source_commit: "abc".into(),
            data_flag: None,
            worker: None,
        };
        fs::create_dir_all(&ctx.run_dir).unwrap();
        dla_core::state::RunState::init(dir.to_str().unwrap(), Some("s"), 3600, None, now_utc())
            .unwrap()
            .save(&ctx.run_dir)
            .unwrap();
        ctx
    }

    fn sh_spec<'a>(
        dir: &Path,
        script: &str,
        secs: u64,
        runtime: Option<dla_core::runtime::Runtime>,
    ) -> ExecSpec<'a> {
        ExecSpec {
            argv: vec!["sh".into(), "-c".into(), script.into()],
            cwd: dir.to_path_buf(),
            env: Vec::new(),
            log: dir.join("out.log"),
            stderr_log: None,
            timeout: Duration::from_secs(secs),
            sample: false,
            command: "sh",
            vgdb: None,
            finish: None,
            runtime,
        }
    }

    /// On Windows a POSIX shell cannot write through an append-only handle; this runs there
    /// too. On Linux the defect cannot show: an append handle is writable by a shell.
    #[test]
    fn a_shells_stdout_and_stderr_both_reach_the_process_log() {
        if !sh_on_path() {
            eprintln!("skipped: no sh on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let spec = sh_spec(
            dir.path(),
            "echo dla-out; echo dla-err >&2; echo dla-end",
            20,
            None,
        );
        let res = exec(&plain_ctx(dir.path()), &spec).unwrap();
        assert!(res.spawn_error.is_none(), "{:?}", res.spawn_error);
        let log = fs::read_to_string(&spec.log).unwrap();
        let at = |n: &str| log.find(n).unwrap_or_else(|| panic!("{n} in {log:?}"));
        assert!(at("dla-out") < at("dla-err"), "{log:?}");
        assert!(at("dla-err") < at("dla-end"), "{log:?}");
    }

    /// The child keeps writing until it is killed, so a marker written before the kill would
    /// be followed by more of its lines.
    #[test]
    fn the_stop_lines_are_written_after_the_process_is_gone() {
        if !sh_on_path() {
            eprintln!("skipped: no sh on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // Rust has no stack on signal: the Unsupported marker is written on every platform.
        // The loop runs shell builtins only: an external command (sleep) forks through MSYS on
        // Windows, and a half-forked child orphaned by the kill writes its own errors over the
        // stop lines.
        let spec = sh_spec(
            dir.path(),
            "while :; do echo tick; i=0; while [ $i -lt 2000 ]; do i=$((i+1)); done; done",
            1,
            Some(dla_core::runtime::Runtime::Rust),
        );
        let res = exec(&plain_ctx(dir.path()), &spec).unwrap();
        assert!(res.timed_out, "the child was to be stopped");
        let log = fs::read_to_string(&spec.log).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        let n = lines.len();
        assert!(n >= 3, "{log:?}");
        assert!(
            lines[0].starts_with("tick") || lines[0].contains("tick"),
            "{log:?}"
        );
        assert!(lines[n - 2].contains("no stack was asked"), "{log:?}");
        assert_eq!(lines[n - 1], "dla: stopped the process group", "{log:?}");
        assert!(lines[..n - 2].iter().all(|l| *l == "tick"), "{log:?}");
    }

    #[test]
    fn tokens_are_replaced_everywhere_they_appear() {
        let t = [("n", "300".to_owned()), ("label", "p3-native".to_owned())];
        assert_eq!(subst("--n={n} {label} {n}", &t), "--n=300 p3-native 300");
        assert_eq!(subst("{unknown}", &t), "{unknown}");
    }

    #[test]
    fn gradle_options_and_library_paths_keep_the_inherited_value() {
        assert!(matches!(merge_rule("GRADLE_OPTS"), Merge::Append(' ')));
        assert!(matches!(merge_rule("LD_LIBRARY_PATH"), Merge::Prepend(':')));
        assert!(matches!(
            merge_rule("DYLD_LIBRARY_PATH"),
            Merge::Prepend(':')
        ));
    }

    #[test]
    fn env_keys_append_prepend_or_replace() {
        // SAFETY-free: only reads the process environment, which these keys are in.
        let key_a = "DLA_TEST_ONLY_UNSET_A";
        let env = merged_env(
            &[
                (
                    "JAVA_TOOL_OPTIONS".to_owned(),
                    "-javaagent:/a.jar".to_owned(),
                ),
                (key_a.to_owned(), "x".to_owned()),
                ("PYTHONPATH".to_owned(), "/agent".to_owned()),
            ],
            &[],
        );
        let get = |k: &str| env.iter().find(|(ek, _)| ek == k).map(|(_, v)| v.clone());
        let jto = get("JAVA_TOOL_OPTIONS").unwrap();
        assert!(jto.ends_with("-javaagent:/a.jar"));
        if let Ok(old) = std::env::var("JAVA_TOOL_OPTIONS")
            && !old.is_empty()
        {
            assert_eq!(jto, format!("{old} -javaagent:/a.jar"));
        }
        assert_eq!(get(key_a).as_deref(), Some("x"));
        let pp = get("PYTHONPATH").unwrap();
        assert!(pp.starts_with("/agent"));
    }

    #[test]
    fn library_lines_in_logs_become_detector_hits_once() {
        let re = Regex::new(r"[\w./-]+\.\w{1,4}:\d+").unwrap();
        let text = "ok\nLEAK: ByteBuf.release() was not called\nResourceWarning: unclosed file at app/io.py:12\nplain\n";
        let hits = scan_log("p1-native", text, &re);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[1]["lib"], "python");
        let again = dedupe_detectors([hits.clone(), hits].concat());
        assert_eq!(again.len(), 2);
        assert_eq!(again[0]["count"], 2);
    }

    #[test]
    fn scan_log_gives_a_python_resource_warning_its_kind_and_the_site_it_names() {
        let re = Regex::new(r"[\w./-]+\.\w{1,4}:\d+").unwrap();
        let text = "ResourceWarning: unclosed file made at app/io.py:12\nResourceWarning: unclosed file made at app/io.py:30 (alive at exit)\nResourceWarning: unclosed file made at no project frame (frames cut at 10)\nLEAK: ByteBuf.release() was not called\n";
        let hits = scan_log("detect", text, &re);
        assert_eq!(hits.len(), 4);
        assert_eq!(hits[0]["site"], "app/io.py:12");
        assert_eq!(hits[0]["kind"], "resource-warning");
        assert_eq!(hits[1]["site"], "app/io.py:30");
        assert_eq!(hits[1]["kind"], "resource-warning-exit");
        // No project frame: no site (the line holds no `path:line`), still a collected object.
        assert!(hits[2]["site"].is_null(), "{}", hits[2]);
        assert_eq!(hits[2]["kind"], "resource-warning");
        // A line of another library has no kind.
        assert_eq!(hits[3]["lib"], "netty");
        assert!(hits[3].get("kind").is_none(), "{}", hits[3]);
        // A stock line, one printed at shutdown or a library line: no collected kind.
        let stock = "<sys>:0: ResourceWarning: unclosed file <_io.TextIOWrapper name='a'>\n/site-packages/x/io.py:55: ResourceWarning: unclosed file <x>\n";
        let hits = scan_log("detect", stock, &re);
        assert_eq!(hits[0]["kind"], "resource-warning-exit", "{}", hits[0]);
        assert!(hits[1].get("kind").is_none(), "{}", hits[1]);
    }

    #[test]
    fn only_the_python_detector_pass_gets_dla_detect() {
        let mut m = super::tests_support::manifest();
        assert_eq!(detect_pass_env(&m), vec![("DLA_DETECT", "1".to_owned())]);
        m.runtime = dla_core::runtime::Runtime::Node;
        assert!(detect_pass_env(&m).is_empty());
    }

    #[test]
    fn only_a_python_test_loop_with_alloc_gets_trace_after() {
        use dla_core::{harness::HarnessMode, runtime::Runtime};
        let alloc = CaptureSet {
            alloc: true,
            ..CaptureSet::default()
        };
        let mut m = super::tests_support::manifest();
        m.mode = HarnessMode::Driver;
        m.tools = vec![dla_core::harness::PYTEST_TOOL.to_owned()];
        assert!(trace_after(&m, true, &alloc));
        // Not a capture run, or no allocation profiles asked for.
        assert!(!trace_after(&m, false, &alloc));
        assert!(!trace_after(&m, true, &CaptureSet::default()));
        let heap = CaptureSet {
            heap: true,
            ..CaptureSet::default()
        };
        assert!(!trace_after(&m, true, &heap));
        // The non-heap record needs the creation sites from the first unit.
        let both = CaptureSet {
            alloc: true,
            nonheap: true,
            ..CaptureSet::default()
        };
        assert!(!trace_after(&m, true, &both));
        // A driver of the model's own, and a test loop of another runtime.
        let mut driver = m.clone();
        driver.tools.clear();
        assert!(!trace_after(&driver, true, &alloc));
        let mut jvm = m.clone();
        jvm.runtime = Runtime::Jvm;
        jvm.tools = vec![dla_core::harness::JUNIT_TOOL.to_owned()];
        assert!(!trace_after(&jvm, true, &alloc));
    }

    #[test]
    fn a_python_detector_hit_is_worded_by_its_kind_and_node_keeps_listeners() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dla_core::Ledger::create(dir.path()).unwrap();
        let m = super::tests_support::manifest();
        let executed = dir.path().join("executed-S1.json");
        fs::write(&executed, json!({"kind": "none", "note": "x"}).to_string()).unwrap();
        let line_for = |hit: Value| -> String {
            let out = RunOutput {
                series: vec!["S1".into()],
                points: 9,
                modes: vec![KeyMode::Fresh],
                exits: vec![("p1-fresh".into(), None)],
                detectors: vec![hit],
                ..RunOutput::default()
            };
            attention_lines(&m, &out, 9, &ledger, &executed)
                .into_iter()
                .find(|l| l.starts_with("READ THE DETECTOR HIT"))
                .unwrap_or_default()
        };
        let collected = line_for(
            json!({"lib": "python", "kind": "resource-warning", "text": "x", "site": "app/io.py:12"}),
        );
        assert!(
            collected.contains("app/io.py:12")
                && collected.contains("missing close")
                && collected.contains("os.fds")
                && !collected.contains("listeners"),
            "{collected}"
        );
        let exit = line_for(
            json!({"lib": "python", "kind": "resource-warning-exit", "text": "x", "site": "app/io.py:12"}),
        );
        assert!(
            exit.contains("alive at exit") && !exit.contains("missing close"),
            "{exit}"
        );
        // A collected hit first and an exit hit second: the exit hit leads.
        let out = RunOutput {
            series: vec!["S1".into()],
            points: 9,
            modes: vec![KeyMode::Fresh],
            exits: vec![("p1-fresh".into(), None)],
            detectors: vec![
                json!({"lib": "python", "kind": "resource-warning", "text": "a", "site": "a.py:12"}),
                json!({"lib": "python", "kind": "resource-warning-exit", "text": "b", "site": "b.py:30"}),
            ],
            ..RunOutput::default()
        };
        let both = attention_lines(&m, &out, 9, &ledger, &executed)
            .into_iter()
            .find(|l| l.starts_with("READ THE DETECTOR HIT"))
            .unwrap_or_default();
        assert!(
            both.contains("b.py:30") && both.contains("alive at exit"),
            "{both}"
        );
        let other = line_for(json!({"lib": "netty", "text": "x", "site": "a/B.java:3"}));
        assert!(
            other.contains("netty reported a/B.java:3") && !other.contains("listeners"),
            "{other}"
        );
        let node = line_for(
            json!({"lib": "node", "text": "x", "site": "src/a.js:9", "sites": [{"site": "src/a.js:9", "count": 11}]}),
        );
        assert!(node.contains("listeners pile up at src/a.js:9"), "{node}");
    }

    #[test]
    fn native_sites_in_jni_exports_are_tied_to_the_managed_method() {
        use dla_core::harness::{FfiHarness, FfiMethod};
        let mut m = super::tests_support::manifest();
        m.runtime = dla_core::runtime::Runtime::Jvm;
        m.ffi = Some(FfiHarness {
            kind: "jni".into(),
            library: Some("codec".into()),
            native_dir: Some("native".into()),
            methods: vec![FfiMethod {
                export: "Java_shop_codec_Native_open".into(),
                managed: "shop.codec.Native.open".into(),
                declared_at: Some("kotlin/shop/Native.kt:9".into()),
            }],
        });
        let mut sites = Sites::default();
        sites.by_site.insert(
            "native/src/lib.rs:40".into(),
            crate::harness::symbolize::SiteTotals {
                bytes: 900.0,
                blocks: 3.0,
            },
        );
        sites.by_site.insert(
            "native/src/lib.rs:43".into(),
            crate::harness::symbolize::SiteTotals {
                bytes: 50.0,
                blocks: 1.0,
            },
        );
        sites.functions.insert(
            "native/src/lib.rs:40".into(),
            "Java_shop_codec_Native_open".into(),
        );
        sites.functions.insert(
            "native/src/lib.rs:43".into(),
            "Java_shop_codec_Native_other".into(),
        );
        let points = vec![PointInput {
            sites: Some(sites),
            ..PointInput::default()
        }];
        let found = ffi_sites(&m, &points);
        assert_eq!(found.len(), 1, "only the exports of the boundary count");
        assert_eq!(found[0].site, "native/src/lib.rs:40");
        assert_eq!(found[0].managed, "shop.codec.Native.open");
        assert_eq!(
            found[0].declared_at.as_deref(),
            Some("kotlin/shop/Native.kt:9")
        );
        // No boundary, no sites.
        m.ffi = None;
        assert!(ffi_sites(&m, &points).is_empty());
    }

    #[test]
    fn abort_detectors_map_to_an_environment() {
        let mut m = super::tests_support::manifest();
        m.detectors = vec![
            "-W error::ResourceWarning".into(),
            "PYTHONASYNCIODEBUG=1".into(),
        ];
        let env = abort_detector_env(&m);
        assert_eq!(
            env,
            vec![(
                "PYTHONWARNINGS".to_owned(),
                "error::ResourceWarning".to_owned()
            )]
        );
        m.detectors = vec!["MaxListenersExceededWarning".into()];
        assert_eq!(abort_detector_env(&m)[0].0, "NODE_OPTIONS");
        m.detectors.clear();
        assert!(abort_detector_env(&m).is_empty());
    }

    fn paths_in(dir: &Path) -> Paths {
        Paths {
            hdir: dir.to_path_buf(),
            work: dir.join("work"),
            out: dir.join("out"),
            logs: dir.join("logs"),
            cov: dir.join("cov"),
            probes: None,
            packages: None,
            source: None,
            raw_values: false,
            tools_dirs: Vec::new(),
            dotnet_runtime_major: None,
            lines: Vec::new(),
            _work_lock: None,
        }
    }

    fn jvm_dump_without_shim_record() -> String {
        format!(
            "{}\n",
            json!({"dla_harness": "H1", "runtime": "jvm", "phase": "exit", "pid": 7})
        )
    }

    #[test]
    fn a_missing_shim_record_is_noted_only_where_the_shim_is_preloaded() {
        let missing = capture::ShimSplit::Missing { others: 2 };
        let note = shim_missing_note("p1-native", true, Some(7), missing).unwrap();
        assert!(
            note.contains("pid 7 wrote no allocator shim record"),
            "{note}"
        );
        assert!(
            note.contains("2 shim record(s) of other processes"),
            "{note}"
        );
        // Python, Node and a JVM without a JNI library have no shim: nothing is missing.
        assert_eq!(
            shim_missing_note("p1-native", false, Some(7), missing),
            None
        );
        let written = capture::ShimSplit::Written;
        assert_eq!(shim_missing_note("p1-native", true, Some(7), written), None);
    }

    #[test]
    fn the_shim_counts_as_preloaded_only_with_the_shim_library_in_the_preload_variable() {
        let mut m = tests_support::manifest();
        assert!(!shim_preloaded(&m));
        m.run.env.push((
            crate::harness::commands::preload_var().into(),
            "/agent/libdlashim.so".into(),
        ));
        assert!(shim_preloaded(&m));
    }

    #[test]
    fn a_managed_dump_without_a_shim_harness_gets_no_limitation_and_a_run_without_capture_keeps_the_file()
     {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let label_dir = paths.out.join("p1-native");
        fs::create_dir_all(&label_dir).unwrap();
        fs::write(label_dir.join("dump.jsonl"), jvm_dump_without_shim_record()).unwrap();
        let m = tests_support::manifest();
        let capturing = RunOptions {
            capture: CaptureSet {
                histogram: true,
                ..CaptureSet::default()
            },
            ..RunOptions::default()
        };
        let mut run = ModeRun::default();
        split_shim(&m, &paths, "p1-native", &capturing, Some(7), &mut run);
        assert!(run.limitations.is_empty(), "{:?}", run.limitations);

        // A run without --capture leaves the shim file of an earlier capturing run.
        let kept = label_dir.join(capture::SHIM_DUMP);
        fs::write(&kept, "{}\n").unwrap();
        split_shim(
            &m,
            &paths,
            "p1-native",
            &RunOptions::default(),
            Some(7),
            &mut run,
        );
        assert!(kept.is_file());
    }

    #[test]
    fn stale_capture_files_are_removed_at_the_start_of_a_capturing_run_only() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let label_dir = paths.out.join("p1-native");
        let shim = label_dir.join(capture::SHIM_DUMP);
        let cap = label_dir.join(capture::DIR);
        let put = || {
            fs::create_dir_all(&cap).unwrap();
            fs::write(&shim, "{}\n").unwrap();
            fs::write(cap.join("c1"), "x").unwrap();
        };
        put();
        clear_stale_capture_files(&paths, "p1-native", false);
        assert!(shim.is_file() && cap.join("c1").is_file());
        clear_stale_capture_files(&paths, "p1-native", true);
        assert!(!shim.exists() && !cap.exists());
    }
}

#[cfg(test)]
mod tests_support {
    use dla_core::{
        harness::{AgentKind, CommandSpec, HarnessManifest, HarnessMode},
        runtime::Runtime,
        series::KeyMode,
    };

    pub fn manifest() -> HarnessManifest {
        HarnessManifest {
            sibling_of: Default::default(),
            purpose: None,
            targets: Vec::new(),
            schema_version: 1,
            id: "H1".into(),
            runtime: Runtime::Python,
            mode: HarnessMode::Command,
            workload: None,
            scratch: "harness/H1/work".into(),
            build: None,
            run: CommandSpec {
                argv: vec!["python3".into()],
                cwd: ".".into(),
                env: vec![],
            },
            iter_arg: None,
            warmup: 1,
            iterations: 8,
            step: 10,
            key_modes: vec![KeyMode::Native],
            probes: vec![],
            agent: AgentKind::None,
            detectors: vec![],
            tools: vec![],
            gaps: vec![],
            timeout_secs: 30,
            ffi: None,
            captures: vec![],
        }
    }

    #[test]
    fn a_rust_driver_that_forgets_or_leaks_its_objects_is_warned_about() {
        use std::fs;
        let d = std::env::temp_dir().join(format!("dla-driverleak-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("dla_harness.rs"),
            "fn unit() {\n    // std::mem::forget(c) is only said here\n    let c = make();\n    std::mem::forget(c);\n}\n",
        )
        .unwrap();
        let note = super::driver_leak_note(&d).unwrap();
        assert!(note.contains("mem::forget at dla_harness.rs:4"), "{note}");
        assert!(!note.contains(":2"), "{note}");
        fs::write(d.join("dla_harness.rs"), "fn unit() { drop(make()); }\n").unwrap();
        assert!(super::driver_leak_note(&d).is_none());
        let _ = fs::remove_dir_all(&d);
    }
}
