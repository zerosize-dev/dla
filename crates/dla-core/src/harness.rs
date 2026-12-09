//! The harness: the manifest `dla harness gen` writes and the dump records the
//! measured processes write.
//!
//! * [`HarnessManifest`] lives at `.dla/<run>/harness/H<n>/harness.json`.
//! * [`HarnessDump`] is one JSON line of `<harness dir>/out/<pid>.jsonl`, shared by
//!   every per-runtime agent, shim and driver. It is parsed leniently: agents are
//!   small scripts in six languages and a missing or extra field must not lose a
//!   measurement.
//!
//! A `workload` evidence record written by `harness gen` or `harness run` carries the
//! harness ID in `result.harness`; the ledger's `under_test` rule looks for it
//! ([`harness_id_of`]).

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    error::Error,
    fsutil::{to_pretty_json, write_atomic},
    ids::FindingId,
    runtime::Runtime,
    series::{KeyMode, numbered},
    version::{SchemaError, SchemaErrorKind, read_version},
};

/// Schema version of a harness manifest.
pub const HARNESS_SCHEMA_VERSION: u32 = 1;
/// The most findings one harness declares as targets.
pub const MAX_TARGETS: usize = 8;
/// The most findings one harness declares when `--next` adds the siblings of its targets.
pub const MAX_TARGETS_WITH_SIBLINGS: usize = 16;
/// Directory (inside the run directory) holding harness directories.
pub const HARNESS_DIR: &str = "harness";
/// Manifest file name inside a harness directory.
pub const MANIFEST_FILE: &str = "harness.json";
/// The file `dla harness run` writes in a harness directory on every attempt.
pub const ATTEMPT_FILE: &str = "attempt.json";
/// The `reason` of an attempt that failed on a driver whose DLA-HOOK bodies were still the
/// template's: it does not count as a run of the harness.
pub const ATTEMPT_HOOKS_UNFILLED: &str = "hooks_unfilled";
/// The `reason` of an attempt that SIGINT or SIGTERM ended. Like [`ATTEMPT_HOOKS_UNFILLED`]
/// it does not count as a run of the harness: nothing was measured.
pub const ATTEMPT_INTERRUPTED: &str = "interrupted";
/// The `reason` of an attempt `dla harness run` refused for time (`time-budget`: the deadline
/// passed, or the plan would end after it). Nothing was measured and nothing was tried, so it
/// is no more a run of the harness than the two above, whether or not the budget was extended
/// afterwards.
pub const ATTEMPT_TIME_BUDGET: &str = "time_budget";
/// Version written in `dla_harness` by agents.
pub const DUMP_VERSION: u32 = 1;

/// Environment variable naming the file a measured process writes its dump lines to.
pub const ENV_OUT: &str = "DLA_HARNESS_OUT";
/// Environment variable naming the `probes.json` file.
pub const ENV_PROBES: &str = "DLA_HARNESS_PROBES";
/// Environment variable naming the purge to apply at exit.
pub const ENV_PURGE: &str = "DLA_PURGE";
/// Environment variable naming the scratch project root (to relativise sites).
pub const ENV_PROJECT: &str = "DLA_PROJECT";
/// Environment variable with the optional periodic dump interval in milliseconds.
pub const ENV_TICK_MS: &str = "DLA_TICK_MS";
/// Environment variable with the iteration count of this process.
pub const ENV_ITER: &str = "DLA_ITER";
/// Environment variable with the comma-separated capture kinds (`heap,histogram,jfr,nonheap`).
pub const ENV_CAPTURE: &str = "DLA_CAPTURE";
/// Environment variable naming the directory capture files are written to.
pub const ENV_CAPTURE_DIR: &str = "DLA_CAPTURE_DIR";
/// Environment variable with the number of heap dumps a driver takes (default 4).
pub const ENV_CAPTURE_DUMPS: &str = "DLA_CAPTURE_DUMPS";
/// Environment variable with the time, in milliseconds on the agent's own clock, at which a
/// .NET command-mode process takes its in-run heap dump.
pub const ENV_CAPTURE_AT_MS: &str = "DLA_CAPTURE_AT_MS";
/// Environment variable with the number of bytes a .NET command-mode process has allocated
/// (`GC.GetTotalAllocatedBytes`) when it takes its in-run heap dump. It is the same
/// `CAPTURE_AT_FRACTION` of what the calibration run allocated, so the dump is set by work
/// done and not by the clock. Without it the time in `DLA_CAPTURE_AT_MS` decides.
pub const ENV_CAPTURE_AT_ALLOC: &str = "DLA_CAPTURE_AT_ALLOC";
/// Environment variable with the share target of a .NET command-mode process's in-run heap dump
/// in milliseconds of `Main`: the dump is requested no earlier than this long after the start
/// of `Main`, which the agent stamps as the last statement of its start-up hook (the run's own
/// clock, so the run's start-up is not counted). The share of the calibration run's `Main`
/// time. Without it `DLA_CAPTURE_AT_MS` is an absolute time.
pub const ENV_CAPTURE_MAIN_MS: &str = "DLA_CAPTURE_MAIN_MS";
/// Environment variable with the share target in bytes of `Main`: the in-run heap dump is
/// requested when the process has allocated this many bytes more than it had at the start of
/// `Main` (the agent adds its own start bytes). A share of the calibration run's `Main` bytes
/// ([`ENV_CAPTURE_CAL_MAIN_ALLOC`]).
pub const ENV_CAPTURE_MAIN_ALLOC: &str = "DLA_CAPTURE_MAIN_ALLOC";
/// Environment variable with the bytes `Main` allocated in the calibration run (its
/// whole-run bytes less its bytes at the start of `Main`). The agent writes it back in the
/// note of its heap capture (`cal_main_bytes`): the base the share of the dump is counted in.
pub const ENV_CAPTURE_CAL_MAIN_ALLOC: &str = "DLA_CAPTURE_CAL_MAIN_ALLOC";
/// Environment variable with the factor `m` of a dump-only process (it runs at `n = m * n_k`
/// of the point `k` whose dump it takes). Only written back in the heap capture note.
pub const ENV_CAPTURE_DUMP_SCALE: &str = "DLA_CAPTURE_DUMP_SCALE";
/// Environment variable that makes the process end, through its normal exit path, as soon as
/// its in-run heap dump is taken: a dump-only process. Never set on a measured process.
pub const ENV_CAPTURE_STOP_AFTER_DUMP: &str = "DLA_CAPTURE_STOP_AFTER_DUMP";
/// Environment variable with the number of bytes the calibration run of a .NET command-mode
/// point allocated (`GC.GetTotalAllocatedBytes`). The agent writes it back in the note of
/// its heap capture (`alloc_cal`), so a reader can tell how far into its work the process
/// was when the dump froze it.
pub const ENV_CAPTURE_CAL_ALLOC: &str = "DLA_CAPTURE_CAL_ALLOC";
/// The part of a point's own run at which its in-run heap dump is taken. `dla harness run`
/// first runs the point once without captures and reads the length of that run (`end_ms`
/// of its exit record); the dump is requested at this fraction of it.
///
/// One half is the margin against the run-to-run variation of a point's length. That
/// variation was measured on the development machine (a 4-core container), with the
/// calibration run repeated for the same x; `W` is the length in ms, `end_ms` of the exit
/// record, and the range is over 3 to 9 repeats of each heavy point (points 1, 4, 6, 9):
///
/// - dotnet-poller: p1 101-125, p4 213-232, p6 300-314, p9 434-464 (spread 5 to 22 % of the mean)
/// - dotnet-price-feed: p1 57-73, p4 119-151, p6 207-258, p9 354-406 (spread 10 to 25 %)
/// - dotnet-order-cache: p1 48-69, p4 69-72, p6 78-89, p9 88-96 (spread 4 to 36 %)
///
/// The largest spreads are the shortest runs (point 1, 50 to 125 ms). A run that is 25 %
/// shorter than its calibration still gets a dump requested at two thirds of its length,
/// and one that is 25 % longer gets it at 40 %; with the 3 to 20 ms between the request
/// and the moment the runtime freezes the heap, the dump falls inside `Main` for every
/// point of 100 ms and more. A later fraction would meet the end of a short run; an
/// earlier one would leave too little of the run's growth in the dump. Runs under about
/// 80 ms (order-cache points 1, 4 and 6) end before the diagnostics endpoint is ready and take
/// the exit capture instead, with a limitation that says so.
pub const CAPTURE_AT_FRACTION: f64 = 0.5;
/// Environment variable that lets a Python agent write raw values (`1`) into its captures.
pub const ENV_RAW_VALUES: &str = "DLA_RAW_VALUES";

string_enum! {
    /// How the harness drives the workload.
    pub enum HarnessMode {
        /// DLA runs the workload's own command once per point.
        Command = "command",
        /// A generated loop test runs inside one process.
        Driver = "driver",
    }
}

string_enum! {
    /// What a harness was generated for, when that is more than reaching its targets.
    pub enum HarnessPurpose {
        /// A hook driver whose units call only the project's public entry points with data a
        /// caller controls (`dla harness gen --driver --entry`): growth in it shows that a
        /// caller can make new keys reach the holder.
        EntryPath = "entry-path",
        /// A hook driver of at most three targets that an earlier harness declared and whose
        /// code did not run there (`dla harness gen --next` when the best-ranked pending
        /// candidate was missed). `focus.json` in the harness directory says which harness
        /// missed each target.
        Focus = "focus",
        /// A focus harness for candidates that one flat run of one driver settled while
        /// budget was left: a different driver (other orders, derived-from-derived objects,
        /// failing and cancelling paths, overlapping lifetimes), with a `VARIES.txt` line per
        /// target. `focus.json` names the earlier harness.
        SecondLook = "second-look",
    }
}

string_enum! {
    /// What measures the process.
    pub enum AgentKind {
        /// JVM premain agent.
        JvmAgent = "jvm-agent",
        /// Python `sitecustomize` module.
        PySitecustomize = "py-sitecustomize",
        /// Node `--require` preload.
        NodePreload = "node-preload",
        /// Go test wrapper around `main`.
        GoTestWrapper = "go-test-wrapper",
        /// `LD_PRELOAD` allocator shim.
        AllocShim = "alloc-shim",
        /// JVM loop test.
        DriverJvm = "driver-jvm",
        /// Python loop test.
        DriverPython = "driver-python",
        /// Node loop test.
        DriverNode = "driver-node",
        /// Go loop test.
        DriverGo = "driver-go",
        /// Rust loop test.
        DriverRust = "driver-rust",
        /// C or C++ loop test.
        DriverNative = "driver-native",
        /// .NET startup hook (`DOTNET_STARTUP_HOOKS`).
        DotnetStartupHook = "dotnet-startup-hook",
        /// .NET loop test.
        DriverDotnet = "driver-dotnet",
        /// Nothing beyond OS sampling.
        None = "none",
    }
}

string_enum! {
    /// What `dla harness run --capture` writes next to the series.
    pub enum CaptureKind {
        /// Heap dump (HPROF) of the measured process.
        Heap = "heap",
        /// Full class histogram text.
        Histogram = "histogram",
        /// Flight recording with old-object samples and paths to GC roots.
        Jfr = "jfr",
        /// Thread dump, class loader statistics and native memory summary.
        NonHeap = "nonheap",
        /// Sampling allocation profile (Node `.heapprofile`).
        Alloc = "alloc",
        /// Valgrind memcheck XML (`--tool valgrind`).
        Valgrind = "valgrind",
        /// Heaptrack data and its printed report (`--tool heaptrack`).
        Heaptrack = "heaptrack",
    }
}

/// One file `dla harness run --capture` or `--tool` left in the harness `out/` directory.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct CaptureFile {
    /// What the file is.
    pub kind: CaptureKind,
    /// Run-relative path, for example `harness/H1/out/p1-fresh/capture/812/heap-2.hprof`.
    pub path: String,
    /// The measured point (`p3-native`, `p1-fresh`).
    pub label: String,
    /// Sequence number within the kind and label (1-based).
    pub seq: u32,
    /// Position on the axis (units completed or `n`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    /// For a .NET heap dump of a command-mode point: the iterations done when the process
    /// froze, estimated as the point's `n` times `(alloc_frozen - alloc_start) /
    /// (alloc_cal - alloc_start)`. Absent when any of the three numbers is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_work: Option<f64>,
    /// What this file is, in a few words (`threads.json`, `nmt summary`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// For a .NET heap dump taken in a dump-only process (see `dump_only`): the factor `m`, so
    /// the process ran at `n = m * n_k` of the point `k` it belongs to, and `x` is that `n`
    /// (the iterations the process was run for), not a point of the measured series.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dump_scale: Option<u32>,
    /// The file was taken in a process that was started only for it, at `n = dump_scale * n_k`;
    /// no calibration run of its own, its share is counted against the estimate of its `Main`
    /// bytes (an affine fit over the calibrations of the heavy points).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dump_only: bool,
    /// Size in bytes.
    pub bytes: u64,
    /// Size in bytes of the dump a small capture file was made from (a .NET heap summary
    /// is read from a dump that is deleted afterwards).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dump_bytes: Option<u64>,
    /// Time the capture took in the measured process, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    /// When the file was written (UTC, RFC 3339).
    pub captured_at: String,
    /// SHA-256 of the file's bytes (lowercase hex), taken when the file was listed. A summary
    /// record lists the digest of each input it read, so this ties a summary to the capture
    /// without reading the file again, and still does after the file was deleted
    /// ([`CaptureFile::pruned`]). Absent in a `captures.json` an older version wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// The tool deleted the file to keep the large captures of the run under
    /// `DLA_CAPTURE_KEEP_MB` (see [`crate::capture_keep`]). The entry stays, with its digest.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pruned: bool,
}

impl CaptureFile {
    /// The file's SHA-256: the stored digest, else (a list an older version wrote) the digest
    /// of the file on disk under `run_dir`, `None` when the file cannot be read.
    pub fn digest(&self, run_dir: &Path) -> Option<String> {
        self.sha256
            .clone()
            .or_else(|| crate::capture_keep::sha256_file(&run_dir.join(&self.path)))
    }
}

/// A command to run in the scratch copy.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct CommandSpec {
    /// Program and arguments.
    pub argv: Vec<String>,
    /// Working directory, relative to the scratch root.
    pub cwd: String,
    /// Extra environment variables.
    #[serde(default)]
    pub env: Vec<(String, String)>,
}

/// The start of the text a Go probe record carries when no object of its type was tracked
/// (`dlaTrack`). The trend reads it, the run warns on it, and the Go templates must carry it.
pub const GO_UNTRACKED_MARK: &str = "no tracked object of type ";

/// The text a `not_wired` detail carries when the probe had a tracked object but could not read a
/// size from the field (a map type with no length).
pub const WIRING_NO_SIZE_MARK: &str = "could not read the field";

/// The text a `not_wired` detail carries when no `probe <path>:` limitation said why it read nothing.
pub const WIRING_UNRECORDED_MARK: &str = "read nothing and no reason was recorded";

/// The text a Node agent writes after `probe <path>: ` for an ES module it cannot check (no
/// `module.registerHooks`): the module may or may not have loaded. Never "not loaded", never a
/// failed path.
pub const NODE_ESM_UNKNOWN_MARK: &str = "could not tell whether the module loaded";

/// The text a `not_wired` detail carries when the Python probe found its module loaded and the
/// attribute path of the holder failed (the agent says it after `probe <path>: `).
pub const WIRING_PATH_FAILED_MARK: &str = "attribute path failed";

/// The text of the Python agent's status line for a module that was loaded and had no container the
/// probe could read (`probe <module>: loaded, no container`).
pub const PY_NO_CONTAINER_MARK: &str = "loaded, no container";

/// The start of the status a Python or Node agent writes for a module the workload did not import
/// (`probe <module>: module not loaded ...`). Any other status says the module loaded.
pub const PY_NOT_LOADED_MARK: &str = "module not loaded";

/// The text of the Python agent's status line for a probe that read a holder.
pub const PY_PROBE_OK_MARK: &str = "ok";

/// The start of the text a Python instance probe carries when no live instance of its class
/// existed at a checkpoint (`probe <path>: no live instance of <class> ...`). The trend reads
/// it, and the run warns on it.
pub const PY_NO_INSTANCE_MARK: &str = "no live instance of ";

/// The start of the text a Python instance probe carries when the agent did not build its index
/// of live instances at a checkpoint (no time was left before the limit): nothing was measured.
pub const PY_INSTANCE_UNBUILT_MARK: &str = "instance index not built";

/// The text a `not_wired` detail carries when a Python probe read only part of its holder: the
/// instances it could not scan (Python: objects frozen with `gc.freeze`), a value with no
/// readable length, a read the time limit stopped, or a walk the object cap cut (Python and
/// Node). A rerun or a cheaper driver can change the time limit's cut, never the object cap's.
pub const WIRING_PARTIAL_MARK: &str = "partial read";

/// True when an agent's probe error says a limit (the object cap or the deadline) stopped the walk
/// of a holder. The count it holds is then the cap or the time, never a reading of the holder.
pub fn is_walk_cut(error: &str) -> bool {
    error.starts_with("walk truncated") || error.starts_with("walk stopped")
}

/// The text a `not_wired` detail carries when the coverage of the same run shows the function
/// that holds the target's writers ran. A path the tool could not resolve in such a run is the
/// tool's fault, not a driver that never called the code, so one run settles it.
pub const WIRING_CODE_RAN_MARK: &str = "coverage shows the code ran";

/// Why a probe read nothing under the one verdict `not_wired`. Read it from the detail with
/// [`WiringCause::of_detail`]; every text that explains the verdict takes its words from here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WiringCause {
    /// No object of the probe's type was tracked (`dlaTrack` was never called for it).
    Untracked,
    /// The object was tracked but the field has no size the probe can read.
    NoSize,
    /// The probe read nothing and no reason was recorded.
    Unrecorded,
    /// Python: the module was loaded and the attribute path of the holder failed. The tool could
    /// not resolve the path; it is no driver fault.
    PathFailed,
    /// Python instance probe: the class was found and no live instance of it existed at any
    /// checkpoint. The fix is in the driver: keep one instance alive.
    NoInstance,
    /// Python: the probe read only part of the holder (frozen instances, a value of a kind it
    /// cannot size, or a read the time limit cut). A sum of the part may show growth, but a flat
    /// one says nothing. A rerun or a cheaper driver can change it.
    Partial,
}

impl WiringCause {
    /// The cause a `not_wired` detail says. An empty or unknown detail is [`Self::Unrecorded`].
    pub fn of_detail(detail: &str) -> Self {
        if detail.contains(WIRING_PARTIAL_MARK) {
            Self::Partial
        } else if detail.contains(WIRING_PATH_FAILED_MARK) {
            Self::PathFailed
        } else if detail.contains(WIRING_NO_SIZE_MARK) {
            Self::NoSize
        } else if detail.contains(GO_UNTRACKED_MARK) {
            Self::Untracked
        } else if detail.contains(PY_NO_INSTANCE_MARK) {
            Self::NoInstance
        } else {
            Self::Unrecorded
        }
    }

    /// What was not measured, and why, in one phrase.
    pub fn not_measured(self) -> &'static str {
        match self {
            Self::Untracked => "not measured: the probe was never wired",
            Self::NoSize => "not measured: the probe cannot read a size of that field kind",
            Self::Unrecorded => "not measured: the probe read nothing and no reason was recorded",
            Self::PathFailed => {
                "not measured: the module loaded and the tool could not resolve the path of the holder"
            }
            Self::NoInstance => "not measured: no live instance of the class existed to read",
            Self::Partial => {
                "not measured: the probe read only part of the holder (frozen objects, a value it cannot size, the time limit or the object cap), and a part that stays flat says nothing"
            }
        }
    }

    /// What to do about it. Only the untracked cause is a `dlaTrack` fix.
    pub fn advice(self) -> &'static str {
        match self {
            Self::Untracked => "call dlaTrack(<your T>) in setup of the driver",
            Self::NoSize => {
                "the target needs another reading (a site or a count column), not another driver"
            }
            Self::Unrecorded => "read the limitations of the run for why the probe read nothing",
            Self::PathFailed => {
                "the tool could not resolve the holder's path (see the failed part in the limitations); a driver that calls the code of the holder's writers is tried once, and a run whose coverage shows that code ran settles it as not measured"
            }
            Self::NoInstance => {
                "keep one instance of the class alive until the last checkpoint (build it in setup or keep it in the state the units share)"
            }
            Self::Partial => {
                "when the time limit cut the read, a rerun with a cheaper driver may read all of it; when the object cap cut the walk, the holder is larger than the cap and no driver reads it all (the size of the holder is the reading); in Python, objects that were frozen with gc.freeze while an instance of the class was alive are read only by a driver that does not freeze after it builds instances (a freeze before any instance existed hides nothing), and a value with no length stays unread; where a sum is written, growth is the only reading the probe can give"
            }
        }
    }

    /// True when the fix is a change of the driver, so a changed driver is worth a run.
    pub fn is_driver_fix(self) -> bool {
        matches!(self, Self::Untracked | Self::NoInstance)
    }

    /// What the driver must hold, in a few words (for the ledger refusal text).
    pub fn driver_needs(self) -> &'static str {
        match self {
            Self::NoInstance => "an instance of its class kept alive until the last checkpoint",
            _ => "the object of its type tracked in setup",
        }
    }
}

/// The fix text of a probe that found nothing to read, by the probe's target: Go tracks the
/// object, a Python instance probe needs one live instance. `type_name` is the class or type.
pub fn not_wired_remedy(target: &ProbeTarget, type_name: &str) -> String {
    match target {
        ProbeTarget::PyInstance { .. } => format!(
            "{}{PY_REMEDY_WHERE}",
            not_wired_remedy_short(target, type_name)
        ),
        _ => not_wired_remedy_short(target, type_name),
    }
}

/// The where of the Python remedy, which the short form leaves out.
const PY_REMEDY_WHERE: &str = " (build it in setup or keep it in the state the units share)";

/// [`not_wired_remedy`] without the hint of where to keep the object, for a line with no room.
pub fn not_wired_remedy_short(target: &ProbeTarget, type_name: &str) -> String {
    match target {
        ProbeTarget::GoField { .. } => {
            format!("call dlaTrack(<your {type_name}>) in setup of the driver")
        }
        ProbeTarget::PyInstance { .. } => {
            format!("keep an instance of {type_name} alive until the last checkpoint")
        }
        _ => WiringCause::Unrecorded.advice().to_owned(),
    }
}

/// What a probe reads.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ProbeTarget {
    /// Every static field of a JVM class.
    JvmClass {
        /// Fully qualified class name.
        class: String,
    },
    /// One static field of a JVM class.
    JvmStatic {
        /// Fully qualified class name.
        class: String,
        /// Field name.
        field: String,
    },
    /// One instance field of the live instances of a JVM class (a subclass counts). The agent
    /// finds the instances reachable from the static fields of the project's classes, the
    /// thread-local values of the live threads and the driver's fields, and records the
    /// number of instances, the sum of the field's sizes and the objects reachable from it.
    JvmInstance {
        /// Fully qualified class name.
        class: String,
        /// Instance field name.
        field: String,
    },
    /// Every module-level name of a Python module.
    PyModule {
        /// Module name.
        module: String,
    },
    /// One module-level Python name.
    PyGlobal {
        /// Module name.
        module: String,
        /// Name.
        name: String,
    },
    /// One attribute of the live instances of a Python class (a subclass counts), read by the
    /// agent from the objects the process holds at a checkpoint. Nothing is wired: no project
    /// code runs and the driver tracks nothing.
    PyInstance {
        /// Module name.
        module: String,
        /// Qualified name of the class inside the module (`Outer.Inner`).
        qualname: String,
        /// Attribute name.
        attr: String,
    },
    /// A Python attribute path such as `ReportBuilder.category_totals`. When the class does not
    /// hold the last name as a value (a field its base class or decorator moved to the
    /// instances), the probe reads the field from the live instances of the class instead.
    PyAttr {
        /// Module name.
        module: String,
        /// Qualified name inside the module.
        qualname: String,
    },
    /// Every top-level binding of a Node module file.
    NodeModule {
        /// Project-relative file.
        file: String,
    },
    /// One top-level binding of a Node module file.
    NodeBinding {
        /// Project-relative file.
        file: String,
        /// Binding name.
        name: String,
    },
    /// A Go package variable, reachable only from a driver test in that package.
    GoVar {
        /// Package directory.
        package_dir: String,
        /// Variable name.
        name: String,
    },
    /// A field of a Go struct type, read by reflection from the objects the driver registers
    /// with `dlaTrack` (the engine sums the field's length over the tracked objects of the
    /// type).
    GoField {
        /// Package directory.
        package_dir: String,
        /// The struct type's name.
        type_name: String,
        /// Field name.
        field: String,
    },
    /// A static field of a .NET type, read by reflection.
    DotnetStatic {
        /// Type name with its namespace (`Shop.OrderCache`).
        type_name: String,
        /// Field name.
        field: String,
    },
    /// Instance fields of a .NET type: needs a heap walk, so the agent refuses it.
    DotnetInstance {
        /// Type name with its namespace.
        type_name: String,
    },
    /// Every static field of a .NET type.
    DotnetClass {
        /// Type name with its namespace.
        type_name: String,
    },
}

impl ProbeTarget {
    /// The `(module, class, attr)` of a probe the Python agent can read from the live
    /// instances of a class: a `py-instance` target, and a `py-attr` target with a dotted
    /// qualname (whose class may not hold the name as a value). `None` for any other target.
    /// The path the agent names in its lines is `module.class.attr` for both.
    pub fn instance_shape(&self) -> Option<(&str, &str, &str)> {
        match self {
            Self::PyInstance {
                module,
                qualname,
                attr,
            } => Some((module, qualname, attr)),
            Self::PyAttr { module, qualname } => {
                let (class, attr) = qualname.rsplit_once('.')?;
                Some((module, class, attr))
            }
            _ => None,
        }
    }
}

/// One holder probe.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct ProbeSpec {
    /// `P1`.
    pub id: String,
    /// The finding the probe was derived from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding: Option<FindingId>,
    /// What to read.
    pub target: ProbeTarget,
    /// Definition site (`file:line`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
}

fn default_one() -> u32 {
    HARNESS_SCHEMA_VERSION
}

/// `harness/H<n>/harness.json`.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct HarnessManifest {
    /// Schema version (1).
    #[serde(default = "default_one")]
    pub schema_version: u32,
    /// `H2`.
    pub id: String,
    /// Runtime of the workload.
    pub runtime: Runtime,
    /// Command or driver.
    pub mode: HarnessMode,
    /// Workload ID from discovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<String>,
    /// Run-relative path of the scratch copy, for example `harness/H2/work`.
    pub scratch: String,
    /// Built once before measuring.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<CommandSpec>,
    /// The measured command; `{n}` is replaced by the iteration count in command mode.
    pub run: CommandSpec,
    /// How the iteration count is passed (`--iterations {n}`, `-n {n}`, `{n}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iter_arg: Option<String>,
    /// Leading points that are warm-up (default 1).
    pub warmup: u32,
    /// Points after the warm-up (default 8).
    pub iterations: u32,
    /// Command mode: `n_k = step * k`; driver mode: units per round.
    pub step: u64,
    /// Driver mode: fresh and repeated; command mode: native.
    pub key_modes: Vec<KeyMode>,
    /// Holder probes.
    #[serde(default)]
    pub probes: Vec<ProbeSpec>,
    /// The findings this harness was generated to reach (`--probe` and `--next`), at most
    /// [`MAX_TARGETS`]. A target may have no probe of its own.
    #[serde(default)]
    pub targets: Vec<FindingId>,
    /// What the harness was generated for: `entry-path` for a driver whose units call the
    /// project's public entry points. Absent for every other harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<HarnessPurpose>,
    /// Targets that `--next` added because they hold state of the same owner as an earlier
    /// target (fields of one struct or class): the added finding, and the target it came
    /// with. Absent for a target asked for by rank or by `--probe`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub sibling_of: std::collections::BTreeMap<FindingId, FindingId>,
    /// What measures the process.
    pub agent: AgentKind,
    /// Library detector flags switched on.
    #[serde(default)]
    pub detectors: Vec<String>,
    /// Named tools used (junit, pytest-memray, goleak, dhat).
    #[serde(default)]
    pub tools: Vec<String>,
    /// Gaps, for example "pytest-memray not installed: standard-library driver used".
    #[serde(default)]
    pub gaps: Vec<String>,
    /// Timeout per measured process in seconds (default 300).
    pub timeout_secs: u64,
    /// The allocator shim is loaded into the JVM because the project calls a native library
    /// (a JNI boundary found by `dla probe`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffi: Option<FfiHarness>,
    /// Files written by `dla harness run --capture` or `--tool`, replaced by each run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub captures: Vec<CaptureFile>,
}

/// The foreign-function boundary a JVM harness measures.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct FfiHarness {
    /// `jni`.
    pub kind: String,
    /// The native library (`codec` for `System.loadLibrary("codec")`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
    /// Project-relative directory of the native crate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_dir: Option<String>,
    /// The exported JNI functions and the managed methods they implement.
    #[serde(default)]
    pub methods: Vec<FfiMethod>,
}

/// One JNI function and the managed method it implements.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct FfiMethod {
    /// The exported symbol (`Java_shop_codec_Native_open`).
    pub export: String,
    /// The managed method (`shop.codec.Native.open`).
    pub managed: String,
    /// Where the `native` or `external` declaration is (`kotlin/shop/Native.kt:7`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_at: Option<String>,
}

/// File `dla intervene` writes into the harness directory of the edited clone it makes,
/// holding the ID of the harness it was cloned from.
pub const CLONE_MARKER: &str = "clone-of";

impl HarnessManifest {
    /// `<run_dir>/harness/<id>`.
    pub fn dir_in(run_dir: &Path, id: &str) -> PathBuf {
        run_dir.join(HARNESS_DIR).join(id)
    }

    /// `<run_dir>/harness/<id>/harness.json`.
    pub fn path_in(run_dir: &Path, id: &str) -> PathBuf {
        Self::dir_in(run_dir, id).join(MANIFEST_FILE)
    }

    /// Loads a manifest.
    pub fn load(run_dir: &Path, id: &str) -> Result<Self, Error> {
        let path = Self::path_in(run_dir, id);
        let text = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        let malformed = |message: String| Error::Malformed {
            path: path.clone(),
            message,
        };
        let doc: Value = serde_json::from_str(&text).map_err(|e| malformed(e.to_string()))?;
        if let Some(found) = read_version(&doc)
            && found > HARNESS_SCHEMA_VERSION
        {
            return Err(Error::Schema(SchemaError {
                what: format!("{id}/{MANIFEST_FILE}"),
                found,
                supported: HARNESS_SCHEMA_VERSION,
                kind: SchemaErrorKind::Newer,
            }));
        }
        serde_json::from_value(doc).map_err(|e| malformed(e.to_string()))
    }

    /// Writes the manifest atomically, creating the harness directory.
    pub fn save(&self, run_dir: &Path) -> Result<PathBuf, Error> {
        let path = Self::path_in(run_dir, &self.id);
        if numbered('H', &self.id).is_none() {
            return Err(Error::Malformed {
                path,
                message: format!("harness id {:?} is not H<n>", self.id),
            });
        }
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        }
        write_atomic(&path, to_pretty_json(self).as_bytes())?;
        Ok(path)
    }
}

/// How a `dla harness run` attempt ended.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AttemptOutcome {
    /// Every planned point was measured.
    Ran,
    /// The run deadline cut it short; a partial series was written.
    Partial,
    /// Refused or failed; nothing usable was measured.
    Failed,
}

/// `harness/H<n>/attempt.json`: the record that someone tried to run the harness, written
/// by `dla harness run` on every path once the manifest has loaded (success, partial run,
/// build failure, no usable point, time-budget refusal, timeout, SIGINT or SIGTERM; a panic
/// writes nothing). It is not sealed and not in the ledger: the final gate reads its presence
/// to tell a harness that was generated and tried from one that was generated and never run
/// ([`crate::gate::harness_not_run`]).
/// A later attempt replaces the file.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct HarnessAttempt {
    /// `H2`.
    pub harness: String,
    /// When the attempt began (UTC, RFC 3339).
    pub started_at: String,
    /// When it ended (UTC, RFC 3339).
    pub finished_at: String,
    /// How it ended.
    pub outcome: AttemptOutcome,
    /// Why it failed: `no_harness`, `build_fails`, [`ATTEMPT_TIME_BUDGET`],
    /// [`ATTEMPT_HOOKS_UNFILLED`], `interrupted` (SIGINT or SIGTERM) or the refusal code. Absent
    /// when it ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The refusal message, or a note on a partial run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// `harness/pytest-loop-attempt.json`: the attempt record of a pytest loop that no harness
/// directory holds, because `dla harness gen --lang python --pytest` refused (pytest does not
/// import in the harness interpreter). The queue reads it like the `attempt.json` of a failed
/// test loop: the loop was tried, so the queue goes on with the driver batches.
pub const PYTEST_ATTEMPT_FILE: &str = "pytest-loop-attempt.json";

/// `harness/dotnet-loop-attempt.json`: the attempt record of a .NET test loop that no harness
/// directory holds, because `dla harness gen --lang dotnet --dotnet-test` refused. The queue
/// reads it like [`PYTEST_ATTEMPT_FILE`].
pub const DOTNET_LOOP_ATTEMPT_FILE: &str = "dotnet-loop-attempt.json";

/// `harness/driver-unavailable.json`: the findings a driver made for them was refused for
/// (`driver-unavailable`), with the runtime; see [`HarnessAttempt::save_driver_unavailable`].
pub const DRIVER_UNAVAILABLE_FILE: &str = "driver-unavailable.json";

impl HarnessAttempt {
    /// `<run_dir>/harness/pytest-loop-attempt.json`.
    pub fn pytest_loop_path(run_dir: &Path) -> PathBuf {
        run_dir.join(HARNESS_DIR).join(PYTEST_ATTEMPT_FILE)
    }

    /// Writes the record of a refused pytest-loop generation (a failed attempt).
    pub fn save_pytest_loop_refusal(
        run_dir: &Path,
        reason: &str,
        message: &str,
    ) -> Result<(), Error> {
        let path = Self::pytest_loop_path(run_dir);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        }
        let now = Self::now();
        let rec = HarnessAttempt {
            harness: "pytest-loop".to_owned(),
            started_at: now.clone(),
            finished_at: now,
            outcome: AttemptOutcome::Failed,
            reason: Some(reason.to_owned()),
            message: Some(message.to_owned()),
        };
        write_atomic(&path, to_pretty_json(&rec).as_bytes())
    }

    /// True when a pytest-loop generation was refused in this run.
    pub fn pytest_loop_refused(run_dir: &Path) -> bool {
        Self::pytest_loop_path(run_dir).is_file()
    }

    /// `<run_dir>/harness/dotnet-loop-attempt.json`.
    pub fn dotnet_loop_path(run_dir: &Path) -> PathBuf {
        run_dir.join(HARNESS_DIR).join(DOTNET_LOOP_ATTEMPT_FILE)
    }

    /// Writes the record of a refused .NET test loop generation (a failed attempt).
    pub fn save_dotnet_loop_refusal(
        run_dir: &Path,
        reason: &str,
        message: &str,
    ) -> Result<(), Error> {
        let path = Self::dotnet_loop_path(run_dir);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        }
        let now = Self::now();
        let rec = HarnessAttempt {
            harness: "dotnet-loop".to_owned(),
            started_at: now.clone(),
            finished_at: now,
            outcome: AttemptOutcome::Failed,
            reason: Some(reason.to_owned()),
            message: Some(message.to_owned()),
        };
        write_atomic(&path, to_pretty_json(&rec).as_bytes())
    }

    /// True when a .NET test loop generation was refused in this run.
    pub fn dotnet_loop_refused(run_dir: &Path) -> bool {
        Self::dotnet_loop_path(run_dir).is_file()
    }

    /// `<run_dir>/harness/driver-unavailable.json`.
    pub fn driver_unavailable_path(run_dir: &Path) -> PathBuf {
        run_dir.join(HARNESS_DIR).join(DRIVER_UNAVAILABLE_FILE)
    }

    /// Records that `dla harness gen --lang <lang> --driver --probe <findings>` was refused with
    /// `driver-unavailable`: no driver made for these findings can be built in this project.
    pub fn save_driver_unavailable(
        run_dir: &Path,
        lang: &str,
        findings: &[crate::ids::FindingId],
        message: &str,
    ) -> Result<(), Error> {
        let path = Self::driver_unavailable_path(run_dir);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        }
        let mut all: Vec<Value> = fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        for f in findings {
            all.push(serde_json::json!({
                "lang": lang, "finding": f.to_string(), "message": message,
            }));
        }
        write_atomic(&path, to_pretty_json(&all).as_bytes())
    }

    /// True when a driver made for one of `family` was refused with `driver-unavailable` for
    /// runtime `lang` in this run ([`Self::save_driver_unavailable`]).
    pub fn driver_unavailable(
        run_dir: &Path,
        lang: &str,
        family: &[crate::ids::FindingId],
    ) -> bool {
        let Some(all) = fs::read_to_string(Self::driver_unavailable_path(run_dir))
            .ok()
            .and_then(|t| serde_json::from_str::<Vec<Value>>(&t).ok())
        else {
            return false;
        };
        all.iter().any(|r| {
            r["lang"].as_str() == Some(lang)
                && r["finding"]
                    .as_str()
                    .is_some_and(|f| family.iter().any(|m| m.to_string() == f))
        })
    }

    /// The current time as the timestamps of this record are written.
    pub fn now() -> String {
        crate::state::now_utc().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    /// `<run_dir>/harness/<id>/attempt.json`.
    pub fn path_in(run_dir: &Path, id: &str) -> PathBuf {
        HarnessManifest::dir_in(run_dir, id).join(ATTEMPT_FILE)
    }

    /// Writes the record atomically.
    pub fn save(&self, run_dir: &Path) -> Result<PathBuf, Error> {
        let path = Self::path_in(run_dir, &self.harness);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        }
        write_atomic(&path, to_pretty_json(self).as_bytes())?;
        Ok(path)
    }
}

/// True when a source file under `harness/<id>/driver/` still has a template hook body
/// (`DLA-HOOK <name> has not been filled in`): the driver was generated and not filled.
pub fn hooks_unfilled(run_dir: &Path, id: &str) -> bool {
    fn scan(dir: &Path, depth: u32) -> bool {
        let Ok(rd) = fs::read_dir(dir) else {
            return false;
        };
        rd.flatten().any(|e| {
            let p = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => depth < 4 && scan(&p, depth + 1),
                Ok(t) if t.is_file() => {
                    e.metadata().is_ok_and(|m| m.len() <= 1 << 20)
                        && fs::read_to_string(&p).is_ok_and(|s| {
                            s.lines().any(|l| {
                                l.contains("DLA-HOOK") && l.contains("has not been filled in")
                            })
                        })
                }
                _ => false,
            }
        })
    }
    scan(&HarnessManifest::dir_in(run_dir, id).join("driver"), 0)
}

/// The tool a JUnit repeat harness lists: such a harness runs the project's own tests, so
/// its units are fixed and its verdicts settle only by growth.
pub const JUNIT_TOOL: &str = "junit-platform-launcher";

/// The tool a pytest loop lists (`dla harness gen --lang python --pytest`): the project's own
/// tests in one process, in a loop, with no hooks.
pub const PYTEST_TOOL: &str = "pytest-loop";

/// Listed next to [`PYTEST_TOOL`] by a pytest loop generated with `--tests`: it runs the files
/// that were named, not every test file of the working directory.
pub const PYTEST_NARROWED_TOOL: &str = "pytest-narrowed";

/// The tool a .NET test loop lists (`dla harness gen --lang dotnet --dotnet-test`): the
/// project's own xUnit tests in one process, in a loop, with no hooks.
pub const DOTNET_TEST_TOOL: &str = "dotnet-test-loop";

impl HarnessManifest {
    /// True for a driver whose units the model writes (hooks to fill), as opposed to a
    /// command or a test loop, which run the project's own tests.
    pub fn is_hook_driver(&self) -> bool {
        self.mode == HarnessMode::Driver && !self.names_a_test_loop_tool()
    }

    /// True for a test-loop harness: the project's own tests in a loop, no hooks (a JUnit 5
    /// loop, `dla harness gen --lang jvm --junit`, or a pytest loop, `dla harness gen --lang
    /// python --pytest`).
    pub fn is_test_loop(&self) -> bool {
        self.mode == HarnessMode::Driver && self.names_a_test_loop_tool()
    }

    /// True for the pytest loop: a test loop of a Python project.
    pub fn is_pytest_loop(&self) -> bool {
        self.mode == HarnessMode::Driver && self.tools.iter().any(|t| t == PYTEST_TOOL)
    }

    /// True for the .NET test loop: a test loop of a C# project.
    pub fn is_dotnet_loop(&self) -> bool {
        self.mode == HarnessMode::Driver && self.tools.iter().any(|t| t == DOTNET_TEST_TOOL)
    }

    /// True for a pytest loop generated with `--tests`: it runs part of the test files, so it
    /// does not stand for the loop over all of them.
    pub fn is_pytest_narrowed(&self) -> bool {
        self.is_pytest_loop() && self.tools.iter().any(|t| t == PYTEST_NARROWED_TOOL)
    }

    fn names_a_test_loop_tool(&self) -> bool {
        self.tools
            .iter()
            .any(|t| t == JUNIT_TOOL || t == PYTEST_TOOL || t == DOTNET_TEST_TOOL)
    }
}

impl HarnessManifest {
    /// True for an entry-path harness (`dla harness gen --driver --entry`).
    pub fn is_entry_path(&self) -> bool {
        self.purpose == Some(HarnessPurpose::EntryPath)
    }

    /// True for a second-look harness (`purpose: second-look`).
    pub fn is_second_look(&self) -> bool {
        self.purpose == Some(HarnessPurpose::SecondLook)
    }

    /// True for a focus harness (`purpose: focus`).
    pub fn is_focus(&self) -> bool {
        self.purpose == Some(HarnessPurpose::Focus)
    }
}

/// The file in the driver directory of an entry-path harness that says, in one line, what a
/// caller varies per unit.
pub const VARIES_FILE: &str = "VARIES.txt";
/// What the first line of an unfilled [`VARIES_FILE`] starts with.
pub const VARIES_PLACEHOLDER: &str = "DLA-VARIES-PLACEHOLDER";
/// The longest `varies` line kept.
pub const VARIES_MAX: usize = 300;

/// The text `dla harness gen --entry` writes in [`VARIES_FILE`].
pub fn varies_template() -> String {
    format!(
        "{VARIES_PLACEHOLDER}: replace this whole line with one line that says what a caller varies per unit (for example: the request path, a different one per unit)\n"
    )
}

/// The one line of `harness/<id>/driver/VARIES.txt` that says what a caller varies per
/// unit: its first line that is not empty and not a `#` comment, cut to [`VARIES_MAX`]
/// characters. `None` when the file is missing or empty, or still holds the placeholder.
pub fn varies_line(run_dir: &Path, id: &str) -> Option<String> {
    let path = HarnessManifest::dir_in(run_dir, id)
        .join("driver")
        .join(VARIES_FILE);
    let text = fs::read_to_string(path).ok()?;
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))?;
    if line.starts_with(VARIES_PLACEHOLDER) {
        return None;
    }
    Some(line.chars().take(VARIES_MAX).collect())
}

/// The lines of `VARIES.txt` of harness `id` that say something: not empty, not a `#` comment,
/// not the placeholder, each cut to [`VARIES_MAX`] characters.
pub fn varies_lines(run_dir: &Path, id: &str) -> Vec<String> {
    let path = HarnessManifest::dir_in(run_dir, id)
        .join("driver")
        .join(VARIES_FILE);
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with(VARIES_PLACEHOLDER))
        .map(|l| l.chars().take(VARIES_MAX).collect())
        .collect()
}

/// The text `dla harness gen` writes in [`VARIES_FILE`] of a second-look harness: one
/// placeholder line per target.
pub fn second_look_varies_template(targets: &[FindingId]) -> String {
    targets
        .iter()
        .map(|f| {
            format!(
                "{VARIES_PLACEHOLDER}: {f}: replace this whole line with one line that says what this driver does that the first driver of {f} did not (for example: cancels the parent before the child, derives a child of a child)\n"
            )
        })
        .collect()
}

/// The name of the choice helper in the driver template of `rt`: `dla_choice(key, slot, n)` is
/// choice number `slot` of `n` options from the digits of `key` in mixed radix.
pub fn choice_helper(rt: Runtime) -> &'static str {
    match rt {
        Runtime::Python | Runtime::Native => "dla_choice",
        Runtime::Node | Runtime::Go => "dlaChoice",
        Runtime::Jvm | Runtime::Rust => "choice",
        Runtime::Dotnet => "Choice",
    }
}

/// How many calls of the choice helper the driver files of harness `id` hold: lines that are
/// not comments and not a definition (`def`, `fn`, `function`, `func`, `static`, `pub`,
/// `private`), occurrences of the helper name followed by `(` and not part of a longer name.
/// A unit that takes at least two choices from the key has at least two.
pub fn choice_calls(run_dir: &Path, id: &str, helper: &str) -> usize {
    let dir = HarnessManifest::dir_in(run_dir, id).join("driver");
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        if e.file_name() == VARIES_FILE {
            continue;
        }
        let Ok(text) = fs::read_to_string(e.path()) else {
            continue;
        };
        n += choice_calls_in(&text, helper);
    }
    n
}

/// [`choice_calls`] over one text.
pub fn choice_calls_in(text: &str, helper: &str) -> usize {
    let needle = format!("{helper}(");
    let mut n = 0;
    for line in text.lines() {
        let l = line.trim();
        if ["#", "//", "/*", "*"].iter().any(|c| l.starts_with(c))
            || [
                "def ",
                "fn ",
                "function ",
                "func ",
                "static ",
                "pub ",
                "private ",
            ]
            .iter()
            .any(|d| l.starts_with(d))
        {
            continue;
        }
        let mut from = 0;
        while let Some(at) = line[from..].find(&needle) {
            let i = from + at;
            let before = line[..i].chars().next_back();
            if !before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                n += 1;
            }
            from = i + needle.len();
        }
    }
    n
}

/// The five choices of a second look: the slot variable of the generated unit skeleton, the
/// number of options and what the slot means (the same words as the block).
pub const SECOND_LOOK_SLOTS: [(&str, usize, &str); 5] = [
    (
        "depth",
        3,
        "how deep to derive when objects of the type are made from objects of the same type: depth + 1 levels, 1 to 3",
    ),
    (
        "ending",
        4,
        "which object of the chain gets the ending call (cancel, close, abort, shutdown, remove, unsubscribe): 0 none, 1 the first, 2 a middle one, 3 the last",
    ),
    (
        "when",
        3,
        "when the intermediate objects are released: 0 at once (a temporary), 1 before the ending call, 2 after it",
    ),
    (
        "order",
        2,
        "the order of the remaining releases: 0 forward, 1 reversed",
    ),
    (
        "outcome",
        2,
        "the success or the failure path where the API has one: 0 success, 1 failure (fail, or drop the object early: never forget or leak it)",
    ),
];

/// The sixth choice of a second look, for a target whose holder is kept per thread: which
/// threads the unit runs on. Its index in the choice helper's `slot` argument is 5. It cannot
/// be given up: a holder kept per thread grows only with the threads the units come from.
pub const THREADS_SLOT: (&str, usize, &str) = (
    "threads",
    4,
    "which threads the unit runs on (the holder is kept per thread), through the helper that counts them: 0 the caller's thread, 1 on(pool), 2 on(shared), 3 on(fresh); the helper is dla_on(where, fn) in Python and on(where, task) in the JVM driver, where being \"caller\", \"pool\" (4 threads kept across units), \"shared\" (the runtime's common pool; the same as pool in Python) or \"fresh\" (a new thread that ends); other runtimes: run the unit on such threads yourself",
);

/// The slots of a second look: the five of [`SECOND_LOOK_SLOTS`], and [`THREADS_SLOT`] when a
/// target is thread-keyed.
pub fn second_look_slots(threads: bool) -> Vec<(&'static str, usize, &'static str)> {
    let mut v = SECOND_LOOK_SLOTS.to_vec();
    if threads {
        v.push(THREADS_SLOT);
    }
    v
}

/// The most slots a second look may give up (explicitly, with a reason).
pub const SLOTS_GIVEN_UP_MAX: usize = 2;

/// The line-comment marker of the driver language.
pub fn line_comment(rt: Runtime) -> &'static str {
    if rt == Runtime::Python { "#" } else { "//" }
}

/// The form in which a slot is given up: the whole line of its definition replaced by this
/// comment.
pub fn slot_given_up_form(rt: Runtime, name: &str) -> String {
    format!("{} slot {name}: not applicable: <reason>", line_comment(rt))
}

/// The unit skeleton of a second-look harness: one named variable per slot, taken with the
/// choice helper, the options in a comment on the same line. It goes above the marker line
/// that says the hook is not filled in; the unit body goes below it.
pub fn unit_skeleton(rt: Runtime) -> String {
    unit_skeleton_with(rt, false)
}

/// [`unit_skeleton`] with the `threads` slot when `threads` is set (a target is kept per
/// thread).
pub fn unit_skeleton_with(rt: Runtime, threads: bool) -> String {
    let helper = choice_helper(rt);
    let c = line_comment(rt);
    let mut out = String::new();
    for (i, (name, n, meaning)) in second_look_slots(threads).iter().enumerate() {
        let call = format!("{helper}(key, {i}, {n})");
        let decl = match rt {
            Runtime::Python => format!("    {name} = {call}"),
            Runtime::Node => format!("  const {name} = {call};"),
            Runtime::Go => format!("\t{name} := {call}"),
            Runtime::Jvm | Runtime::Dotnet => format!("        int {name} = {call};"),
            Runtime::Rust => format!("    let {name} = {call};"),
            Runtime::Native => format!("    unsigned long {name} = {call};"),
        };
        out.push_str(&format!(
            "{decl} {c} slot {name}: {meaning} (every slot variable must be used by the unit)\n"
        ));
    }
    out
}

/// What the unit of a second-look harness does with its five slots.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SlotReport {
    /// Slots (indexes into [`SECOND_LOOK_SLOTS`]) whose variable is not used in the unit and
    /// that are not given up.
    pub unused: Vec<usize>,
    /// Slots given up in the fixed form, with the reason.
    pub given_up: Vec<(usize, String)>,
}

fn strip_trailing_comment(line: &str, rt: Runtime) -> &str {
    let at = line.find(line_comment(rt)).unwrap_or(line.len());
    &line[..at]
}

fn has_word(line: &str, word: &str) -> bool {
    let mut from = 0;
    while let Some(at) = line[from..].find(word) {
        let i = from + at;
        let before = line[..i].chars().next_back();
        let after = line[i + word.len()..].chars().next();
        let ident = |c: char| c.is_alphanumeric() || c == '_';
        if !before.is_some_and(ident) && !after.is_some_and(ident) {
            return true;
        }
        from = i + word.len();
    }
    false
}

/// The lines of the unit body: from the `DLA-HOOK unit` line to the end of the function (by
/// indentation for Python, by braces otherwise).
fn unit_region(text: &str, rt: Runtime) -> Vec<&str> {
    let lines: Vec<&str> = text.lines().collect();
    let Some(start) = lines.iter().position(|l| l.contains("DLA-HOOK unit")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if rt == Runtime::Python {
        for l in &lines[start..] {
            if !l.trim().is_empty() && !l.starts_with([' ', '\t']) {
                break;
            }
            out.push(*l);
        }
        return out;
    }
    let mut depth = 1i32;
    for l in &lines[start..] {
        out.push(*l);
        let code = strip_trailing_comment(l, rt);
        for ch in code.chars() {
            match ch {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
        }
        if depth <= 0 {
            break;
        }
    }
    out
}

/// [`slot_report`] over one text.
pub fn slot_report_in(text: &str, rt: Runtime) -> SlotReport {
    slot_report_in_with(text, rt, false)
}

/// [`slot_report_in`] with the `threads` slot checked when `threads` is set. That slot cannot
/// be given up.
pub fn slot_report_in_with(text: &str, rt: Runtime, threads: bool) -> SlotReport {
    let helper = choice_helper(rt);
    let c = line_comment(rt);
    let region = unit_region(text, rt);
    let mut report = SlotReport::default();
    for (i, (name, _, _)) in second_look_slots(threads).iter().enumerate() {
        let form = format!("slot {name}: not applicable:");
        let reason = region.iter().find_map(|l| {
            if i >= SECOND_LOOK_SLOTS.len() {
                return None;
            }
            let l = l.trim();
            let rest = l.strip_prefix(c)?.trim_start().strip_prefix(&form)?;
            let rest = rest.trim().trim_end_matches("*/").trim();
            (!rest.is_empty() && rest != "<reason>").then(|| rest.to_owned())
        });
        if let Some(r) = reason {
            report.given_up.push((i, r));
            continue;
        }
        let def = format!("{helper}(key,{i},");
        let code: Vec<&str> = region
            .iter()
            .map(|l| strip_trailing_comment(l, rt))
            .collect();
        let def_at = code.iter().position(|l| l.replace(' ', "").contains(&def));
        let used = def_at.is_some()
            && code
                .iter()
                .enumerate()
                .any(|(k, l)| Some(k) != def_at && has_word(l, name));
        if !used {
            report.unused.push(i);
        }
    }
    report
}

/// True when a target of harness `id` is kept per thread (`targets.json`, written when the
/// harness was generated): its second look has the `threads` slot.
pub fn has_threads_slot(run_dir: &Path, id: &str) -> bool {
    let path = HarnessManifest::dir_in(run_dir, id).join("targets.json");
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    v["targets"]
        .as_array()
        .is_some_and(|t| t.iter().any(|x| x["thread_keyed"] == true))
}

/// The slots of the second-look harness `id`: the unit of its driver files.
pub fn slot_report(run_dir: &Path, id: &str, rt: Runtime) -> SlotReport {
    let threads = has_threads_slot(run_dir, id);
    let dir = HarnessManifest::dir_in(run_dir, id).join("driver");
    let Ok(rd) = fs::read_dir(dir) else {
        return SlotReport::default();
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| e.file_name() != VARIES_FILE)
        .map(|e| e.path())
        .collect();
    files.sort();
    for f in files {
        let Ok(text) = fs::read_to_string(&f) else {
            continue;
        };
        if text.contains("DLA-HOOK unit") {
            return slot_report_in_with(&text, rt, threads);
        }
    }
    SlotReport {
        unused: (0..second_look_slots(threads).len()).collect(),
        given_up: Vec::new(),
    }
}

/// "slot when: not applicable: <reason>" lines of a report, for the run output and the trend.
pub fn slots_given_up_lines(r: &SlotReport) -> Vec<String> {
    r.given_up
        .iter()
        .map(|(i, why)| format!("slot {}: not applicable: {why}", SECOND_LOOK_SLOTS[*i].0))
        .collect()
}

/// The code of the driver files of harness `id` with comments and whitespace removed: what
/// two drivers are compared by (the generated block and the model's comments are not code).
/// `None` when there is no driver directory.
fn driver_code(run_dir: &Path, id: &str) -> Option<String> {
    let dir = HarnessManifest::dir_in(run_dir, id).join("driver");
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n != VARIES_FILE))
        .collect();
    files.sort();
    let mut out = String::new();
    for f in files {
        let Ok(text) = fs::read_to_string(&f) else {
            continue;
        };
        for line in text.lines() {
            let l = line.trim();
            if !is_code_line(l) {
                continue;
            }
            out.extend(l.chars().filter(|c| !c.is_whitespace()));
        }
        out.push('|');
    }
    Some(out)
}

/// A trimmed driver line that is code: not blank, not a comment, not a generated slot line.
fn is_code_line(l: &str) -> bool {
    // The generated slot lines of a second-look skeleton are the same in every harness: they
    // are no part of what makes two units different.
    !(l.is_empty()
        || ["#", "//", "/*", "*"].iter().any(|c| l.starts_with(c))
        || l.contains("(every slot variable must be used by the unit)"))
}

/// The code of the set-up of harness `id`: the lines after the `DLA-HOOK setup` marker up to the
/// next `DLA-HOOK` marker (or the generated choice block), comments and whitespace removed like
/// [`driver_code`]. The generated lines around the hook are the same in every driver of a
/// runtime, so two set-ups differ exactly when the model wrote different code. `None` when no
/// driver file has the marker.
pub fn setup_code(run_dir: &Path, id: &str) -> Option<String> {
    let dir = HarnessManifest::dir_in(run_dir, id).join("driver");
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .collect();
    files.sort();
    let mut out: Option<String> = None;
    for f in files {
        let Ok(text) = fs::read_to_string(&f) else {
            continue;
        };
        let mut inside = false;
        for line in text.lines() {
            let l = line.trim();
            if l.contains("DLA-HOOK setup") {
                inside = true;
                out.get_or_insert_with(String::new);
                continue;
            }
            if !inside {
                continue;
            }
            if l.contains("DLA-HOOK ") || l.contains("DLA-CHOICE-BEGIN") {
                inside = false;
                continue;
            }
            if is_code_line(l)
                && let Some(o) = out.as_mut()
            {
                o.extend(l.chars().filter(|c| !c.is_whitespace()));
            }
        }
        if let Some(o) = out.as_mut() {
            o.push('|');
        }
    }
    out
}

/// A digest of [`setup_code`]: two runs whose digests differ ran a different set-up. `None` when
/// the driver has no `DLA-HOOK setup` marker.
pub fn setup_digest(run_dir: &Path, id: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    let code = setup_code(run_dir, id)?;
    Some(hex::encode(Sha256::digest(code.as_bytes()))[..16].to_owned())
}

/// The earlier harness of the same runtime that declares one of the targets of harness `id`
/// and whose driver code (comments and whitespace aside) is the same as that of `id`.
pub fn same_driver_as_earlier(run_dir: &Path, id: &str) -> Option<String> {
    let me = HarnessManifest::load(run_dir, id).ok()?;
    let mine = driver_code(run_dir, id)?;
    let n = crate::series::numbered('H', id)?;
    crate::gate::harness_ids(run_dir)
        .into_iter()
        .filter(|(k, _)| *k < n)
        .filter_map(|(_, h)| {
            let m = HarnessManifest::load(run_dir, &h).ok()?;
            (m.runtime == me.runtime
                && m.is_hook_driver()
                && m.targets.iter().any(|t| me.targets.contains(t)))
            .then_some(h)
        })
        .find(|h| driver_code(run_dir, h).is_some_and(|c| c == mine))
}

/// A digest of the files under `harness/<id>/driver/`: their relative paths and contents,
/// sorted by path. `None` when there is no driver directory. Two runs of a driver whose
/// digests differ ran different code.
pub fn driver_digest(run_dir: &Path, id: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    fn walk(dir: &Path, rel: &str, depth: u32, out: &mut Vec<(String, PathBuf)>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            match e.file_type() {
                Ok(t) if t.is_dir() && depth < 6 => walk(&e.path(), &rel, depth + 1, out),
                Ok(t) if t.is_file() => out.push((rel, e.path())),
                _ => {}
            }
        }
    }
    let dir = HarnessManifest::dir_in(run_dir, id).join("driver");
    if !dir.is_dir() {
        return None;
    }
    let mut files = Vec::new();
    walk(&dir, "", 0, &mut files);
    files.sort();
    let mut h = Sha256::new();
    for (rel, path) in files {
        h.update(rel.as_bytes());
        h.update([0]);
        h.update(fs::read(&path).unwrap_or_default());
        h.update([0]);
    }
    Some(hex::encode(h.finalize())[..16].to_owned())
}

/// What a harness run left in `harness/<id>/run-<first series>.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecord {
    /// The first series of the run, which names the file.
    pub first: String,
    /// The digest of the driver directory when the run started.
    pub driver_digest: Option<String>,
    /// The digest of the `DLA-HOOK setup` body when the run started (`None` in an older record
    /// or a driver without the marker).
    pub setup_digest: Option<String>,
    /// What a caller varies per unit, from the `VARIES.txt` of an entry-path harness when
    /// the run started.
    pub varies: Option<String>,
    /// The detector hits of the run (`lib`, `text`, `site`, `sites`, `count`), as written.
    pub detectors: Vec<Value>,
    /// The limitation lines of the run.
    pub limitations: Vec<String>,
}

/// The run record of harness `id` that wrote `series`.
pub fn run_record_of(run_dir: &Path, id: &str, series: &str) -> Option<RunRecord> {
    let rd = fs::read_dir(HarnessManifest::dir_in(run_dir, id)).ok()?;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(first) = name
            .strip_prefix("run-")
            .and_then(|r| r.strip_suffix(".json"))
        else {
            continue;
        };
        let Ok(text) = fs::read_to_string(e.path()) else {
            continue;
        };
        let Ok(doc) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let listed = doc
            .get("series")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(series)));
        if listed {
            return Some(RunRecord {
                first: first.to_owned(),
                driver_digest: doc
                    .get("driver_digest")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                setup_digest: doc
                    .get("setup_digest")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                varies: doc.get("varies").and_then(Value::as_str).map(str::to_owned),
                detectors: doc
                    .get("detectors")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                limitations: doc
                    .get("limitations")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect(),
            });
        }
    }
    None
}

/// The variables a harness run records and a rerun puts back when its own environment lacks
/// them: the paths its dependencies were found through. Nothing else is ever recorded (no
/// token, no `PATH`).
pub const DEPENDENCY_ENV: [&str; 8] = [
    "PYTHONPATH",
    "NODE_PATH",
    "CLASSPATH",
    "GOFLAGS",
    "GOWORK",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "VIRTUAL_ENV",
];

/// The key of the run record that holds the dependency variables the run used.
pub const RUN_DEPENDENCY_ENV: &str = "dependency_env";

/// The values of [`DEPENDENCY_ENV`] that are set in this process's environment.
pub fn current_dependency_env() -> BTreeMap<String, String> {
    DEPENDENCY_ENV
        .iter()
        .filter_map(|k| Some(((*k).to_owned(), std::env::var(k).ok()?)))
        .collect()
}

/// The dependency variables of the latest successful run of harness `id` (an edited clone of
/// a harness: of the harness it was cloned from) that are unset in this process's
/// environment, with the values that run used. A variable set here, even to an empty
/// string, is not listed: the current environment wins.
pub fn dependency_env_to_reuse(run_dir: &Path, id: &str) -> Vec<(String, String)> {
    dependency_env_to_reuse_with(run_dir, id, |k| std::env::var_os(k).is_some())
}

/// [`dependency_env_to_reuse`] with the answer to "is this variable set here" given.
pub fn dependency_env_to_reuse_with(
    run_dir: &Path,
    id: &str,
    is_set: impl Fn(&str) -> bool,
) -> Vec<(String, String)> {
    let dir = HarnessManifest::dir_in(run_dir, id);
    let Some(recorded) = latest_dependency_env(&dir).or_else(|| {
        let from = fs::read_to_string(dir.join(CLONE_MARKER)).ok()?;
        latest_dependency_env(&HarnessManifest::dir_in(run_dir, from.trim()))
    }) else {
        return Vec::new();
    };
    DEPENDENCY_ENV
        .iter()
        .filter(|k| !is_set(k))
        .filter_map(|k| Some(((*k).to_owned(), recorded.get(*k)?.clone())))
        .collect()
}

/// The `dependency_env` of the newest `run-<first series>.json` in a harness directory (the
/// one with the newest modification time; the larger series number breaks a tie).
fn latest_dependency_env(dir: &Path) -> Option<BTreeMap<String, String>> {
    let mut newest: Option<((std::time::SystemTime, u32), Value)> = None;
    for e in fs::read_dir(dir).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(first) = name
            .strip_prefix("run-")
            .and_then(|r| r.strip_suffix(".json"))
        else {
            continue;
        };
        let Ok(text) = fs::read_to_string(e.path()) else {
            continue;
        };
        let Ok(doc) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let at = e
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        let key = (at, numbered('S', first).unwrap_or(0));
        if newest.as_ref().is_none_or(|(k, _)| key > *k) {
            newest = Some((key, doc));
        }
    }
    let (_, doc) = newest?;
    let map = doc.get(RUN_DEPENDENCY_ENV)?.as_object()?;
    Some(
        map.iter()
            .filter(|(k, _)| DEPENDENCY_ENV.contains(&k.as_str()))
            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
            .collect(),
    )
}

/// The harness ID a `workload` evidence `result` names in `harness`, if any.
pub fn harness_id_of(result: &Value) -> Option<&str> {
    result
        .get("harness")?
        .as_str()
        .filter(|h| numbered('H', h).is_some())
}

string_enum! {
    /// When in the process a dump line was written.
    pub enum DumpPhase {
        /// One round of a driver.
        Checkpoint = "checkpoint",
        /// The end of the process.
        Exit = "exit",
        /// A periodic dump.
        Tick = "tick",
    }
}

/// A purge applied around the last reading. The Python, JVM and Go agents apply a `gc`
/// purge just before the last reading (its `before` is read before the collection) and
/// their trim-type purges (`trim`, `trim-native-heap`, `free-os-memory`) after it; the Node
/// agent applies it after the last point (its `before` is that point's own post-GC reading,
/// its `after` is taken after one more forced GC when `gc` is available).
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Default)]
pub struct DumpPurge {
    /// `trim`, `gc`, `free-os-memory`, ...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Values before the purge.
    #[serde(default)]
    pub before: BTreeMap<String, Option<f64>>,
    /// Values after the purge.
    #[serde(default)]
    pub after: BTreeMap<String, Option<f64>>,
}

/// One probe reading.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Default)]
pub struct DumpProbe {
    /// Probe ID (`P1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Short name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Full path of the probed thing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Entries in the holder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<f64>,
    /// Objects reachable from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reachable: Option<f64>,
    /// Estimated bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<f64>,
    /// Classes a probed class loader defined (JVM `ClassLoader` holders only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classes: Option<f64>,
    /// Live instances found (JVM instance-field probes only): `size`, `reachable` and `bytes`
    /// are summed over them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instances: Option<f64>,
    /// How `size` was made: `sum` is the exact sum over the live instances that hold the
    /// attribute (Python instance probes). Absent: `size` is one holder's own size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agg: Option<String>,
    /// Largest single instance's size (instance probes with `agg` `sum`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// The read of the instances was cut short: no sum is written, because a partial sum would
    /// read as flat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial: Option<bool>,
    /// Why it could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A type with many instances.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Default)]
pub struct DumpType {
    /// Type name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Live instances.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<f64>,
    /// Bytes they hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<f64>,
}

/// What the process exercised.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Default)]
pub struct DumpCoverage {
    /// `classes` or `functions`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The items, inline.
    #[serde(default)]
    pub items: Vec<String>,
    /// Or a file holding them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// JVM: how many distinct top-level classes of the project were loaded (classes under
    /// `DLA_PROJECT`, or in a package the project's sources declare).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<u64>,
    /// JVM: the source file of each loaded project class, as `package/path/File.kt` (the
    /// class file's `SourceFile` attribute under the package directory).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
}

/// A library detector hit.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Default)]
pub struct DumpDetector {
    /// Library name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lib: Option<String>,
    /// The log line or message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Where it was raised (for a registration warning: the site holding most listeners).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    /// Sites that hold what the hit is about, with counts, most first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sites: Option<Vec<DetectorSite>>,
}

/// A site and how many of the things a detector hit counts it holds.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Default)]
pub struct DetectorSite {
    /// `file:line`.
    pub site: String,
    /// Count held there.
    pub count: u64,
}

/// One JSON line of `out/<pid>.jsonl`. Only `dla_harness` and `phase` are required.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct HarnessDump {
    /// Dump format version ([`DUMP_VERSION`]).
    pub dla_harness: u32,
    /// Checkpoint, exit or tick.
    pub phase: DumpPhase,
    /// For the allocator shim's exit record: when it was taken (`exit`, `snapshot` or
    /// `signal`). A snapshot holds the live state; an exit record only what survives `exit()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// The process's own last checkpoint, kept with the shim record of the same process by
    /// `dla harness run`, so a summary can compare the exit view with what the process measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<DumpDriver>,
    /// Process ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Command line of the process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    /// Executable path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe: Option<String>,
    /// Runtime name (`jvm`, `go`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    /// Position on the axis (units completed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    /// .NET command mode, exit record: milliseconds on the agent's clock when `Main` started
    /// (the start-up hook's last statement), stamped in every run, a calibration run too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_start_ms: Option<f64>,
    /// .NET command mode, exit record: the bytes allocated when `Main` started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_start_bytes: Option<u64>,
    /// Milliseconds since the process started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub t_ms: Option<u64>,
    /// True when a collection was forced before reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gc_forced: Option<bool>,
    /// Readings (after the forced collection where the runtime has one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<BTreeMap<String, Option<f64>>>,
    /// Readings taken just before the forced collection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values_pre_gc: Option<BTreeMap<String, Option<f64>>>,
    /// Readings taken while the workload ran (Go command mode): the floor envelope of the
    /// after-collection readings, read at three quarters of the run time. Absent when no sample
    /// ended before the exit record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values_in_run: Option<BTreeMap<String, Option<f64>>>,
    /// How the in-run readings were taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_run: Option<DumpInRun>,
    /// The purge applied, when `DLA_PURGE` was set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purge: Option<DumpPurge>,
    /// Grouped counters: base name to site to value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<BTreeMap<String, BTreeMap<String, f64>>>,
    /// Counts of every site of a grouped counter, written by each record of a driver run (the
    /// Python agent's `py.blocks`): base name to site to count. Unlike `groups`, the series
    /// builder chooses which sites become columns, from the records of the whole run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_counts: Option<BTreeMap<String, BTreeMap<String, f64>>>,
    /// The bases of `group_counts` whose site list was cut at the agent's bound: a site missing
    /// from such a record may exist with a smaller count, so its absence is not a zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_capped: Option<Vec<String>>,
    /// How often each line the run asked about (`DLA_LINES`) was executed since the process
    /// started: `file:line` to count, a line never executed 0 (the Python agent's `line_counts`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_counts: Option<BTreeMap<String, f64>>,
    /// Unsymbolized allocation stacks from the allocator shim: stack key to
    /// `{live_bytes, live_blocks, allocs, frames: [{a, m, o}]}` (hex strings), kept as
    /// JSON because its shape belongs to the shim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_sites: Option<serde_json::Value>,
    /// Loaded modules the shim's frames refer to: `[{path, bias}]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modules: Option<serde_json::Value>,
    /// The shim's own bookkeeping counters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shim: Option<serde_json::Value>,
    /// Probe readings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probes: Option<Vec<DumpProbe>>,
    /// Top types by count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub types: Option<Vec<DumpType>>,
    /// What was exercised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<DumpCoverage>,
    /// Library detector hits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detectors: Option<Vec<DumpDetector>>,
    /// Known limits of this dump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limitations: Option<Vec<String>>,
    /// Files the agent wrote for `DLA_CAPTURE` at this record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captures: Option<Vec<DumpCapture>>,
    /// True on the last checkpoint record of a series the agent ended on purpose (see
    /// `series_end`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<bool>,
    /// Set by the Python agent on the checkpoint it made the last one because the time before the
    /// kill would not hold another round and the last checkpoint with its retention record. The
    /// series is short on purpose: it is no killed run and shows no flat line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_end: Option<DumpSeriesEnd>,
}

/// Why and where a process ended its series on purpose.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Default)]
pub struct DumpSeriesEnd {
    /// `deadline`: the time limit left no room for more.
    #[serde(default)]
    pub why: String,
    /// The checkpoint that was made the last one.
    #[serde(default)]
    pub round: u32,
    /// The checkpoints the process planned (warm-up plus rounds).
    #[serde(default)]
    pub planned: u32,
    /// Seconds before the kill when the agent decided.
    #[serde(default)]
    pub left_secs: f64,
    /// Seconds the agent expected the last checkpoint with its captures to need.
    #[serde(default)]
    pub need_secs: f64,
}

/// The file of a series that holds how often the lines the harness run asked about were
/// executed at each of its points: `harness/<H>/lines-<S>.json`.
pub fn line_runs_path(run_dir: &Path, harness: &str, series: &str) -> PathBuf {
    HarnessManifest::dir_in(run_dir, harness).join(format!("lines-{series}.json"))
}

/// How often a line was executed, at each point of a series (the Python agent's `line_counts`,
/// per point): written by `dla harness run` beside the series, read by `dla alloc-test`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct LineRuns {
    /// Version of this file (1).
    #[serde(default)]
    pub dla_line_runs: u32,
    /// The series the points belong to.
    #[serde(default)]
    pub series: String,
    /// `file:line` to one count per point of the series, `null` where the point's record had no
    /// count for the line (a point that lost its sections, an agent that does not count).
    #[serde(default)]
    pub sites: BTreeMap<String, Vec<Option<f64>>>,
    /// Why the agent could not count lines in this run (its own note, which starts with
    /// [`LINE_COUNTS_UNAVAILABLE`]); the file then has no `sites`, and that says nothing about
    /// whether any line ran. Files written before this field existed load without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
}

/// What every note of the Python agent that says it could not count lines starts with (its
/// `limitations` entries "line counts unavailable: another tool already traces this process" and
/// "line counts unavailable: sys.settrace could not be installed"). The agent has no code for it,
/// only this lead, so it is the one stable marker; a test reads the agent's source for it.
pub const LINE_COUNTS_UNAVAILABLE: &str = "line counts unavailable";

impl LineRuns {
    /// The note of `limitations` that says the agent could not count lines, if any.
    pub fn unavailable_note<'a>(limitations: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
        limitations
            .into_iter()
            .find(|l| l.starts_with(LINE_COUNTS_UNAVAILABLE))
    }

    /// Reads the file of `series`; `None` when there is none or it cannot be read.
    pub fn load(run_dir: &Path, harness: &str, series: &str) -> Option<Self> {
        let text = fs::read_to_string(line_runs_path(run_dir, harness, series)).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Writes the file atomically.
    pub fn save(&self, run_dir: &Path, harness: &str) -> Result<(), Error> {
        let path = line_runs_path(run_dir, harness, &self.series);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        }
        write_atomic(&path, to_pretty_json(self).as_bytes())
    }

    /// What the counts of `site` say over the points after the `warmup` ones: `Some((first,
    /// last))`, the count at the first and at the last of them that has one, when two points have
    /// one; `None` when the series has no count of the line (or only one point has).
    pub fn span(&self, site: &str, warmup: usize) -> Option<(f64, f64)> {
        let counts: Vec<f64> = self
            .sites
            .get(site)?
            .iter()
            .skip(warmup)
            .flatten()
            .copied()
            .collect();
        (counts.len() >= 2).then(|| (counts[0], counts[counts.len() - 1]))
    }
}

/// A driver's own last checkpoint of the process that wrote the shim record it is kept with.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Default)]
pub struct DumpDriver {
    /// Units completed at that checkpoint.
    pub x: u64,
    /// `native.live_bytes` the driver counted at it.
    pub live_bytes: u64,
    /// `native.live_blocks` the driver counted at it, when it counts blocks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_blocks: Option<u64>,
}

/// How the in-run readings of a record were taken (Go command mode).
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Default)]
pub struct DumpInRun {
    /// Samples that ended before the exit path started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samples: Option<u32>,
    /// Samples that ended in the last third of the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_samples: Option<u32>,
    /// Milliseconds since the process started at which the reading stands (three quarters of the run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reading_ms: Option<f64>,
    /// Milliseconds since the process started when the sampler was stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<f64>,
    /// Milliseconds spent inside samples (collection, reading, profile).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spent_ms: Option<f64>,
    /// The statistic the reading is: `floor-at-three-quarters`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statistic: Option<String>,
    /// .NET: when `Main` had allocated half of the bytes it allocated in all, in ms on the
    /// agent's clock, from the sampler's (time, bytes) pairs. Absent when it cannot be derived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub half_ms: Option<f64>,
}

/// One file an agent wrote next to a dump record (`DLA_CAPTURE`).
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Default)]
pub struct DumpCapture {
    /// `heap`, `histogram`, `jfr`, `nonheap` or `alloc`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// File name inside `DLA_CAPTURE_DIR`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// What the file is (`threads.json`, `nmt summary`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// Size in bytes of the dump the file was made from, before it was deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dump_bytes: Option<u64>,
    /// Milliseconds the capture took.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    /// Why it was not written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// .NET heap capture: bytes the process had allocated when the dump froze it. For an
    /// in-run dump this is read by the agent as it was frozen; for an exit capture it is read
    /// right before the dump starts. Absent when the freeze was not seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alloc_frozen: Option<u64>,
    /// .NET heap capture: bytes the process had allocated before `Main` started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alloc_start: Option<u64>,
    /// .NET heap capture: bytes the calibration run allocated (`DLA_CAPTURE_CAL_ALLOC`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alloc_cal: Option<u64>,
    /// .NET heap capture: the dump was requested while `Main` ran but frozen after `Main`
    /// returned (an exit dump). Written only when true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_main: Option<bool>,
    /// .NET heap capture: when the dump froze the process, in ms on the agent's clock (the
    /// start of the pause its freeze witness saw). Absent when the freeze was not seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub froze_at_ms: Option<f64>,
    /// .NET heap capture: when the dump was requested, in ms on the agent's clock, stamped
    /// before any `DLA_TEST_FREEZE_DELAY_MS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_ms: Option<f64>,
    /// .NET heap capture: bytes allocated when `Main` started (the start-up hook's last
    /// statement), the base of the shares.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_start_bytes: Option<u64>,
    /// .NET heap capture: milliseconds on the agent's clock when `Main` started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_start_ms: Option<f64>,
    /// .NET heap capture: the bytes `Main` allocated in the calibration run
    /// (`DLA_CAPTURE_CAL_MAIN_ALLOC`); the dump's share of the work is counted against them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cal_main_bytes: Option<u64>,
    /// .NET heap capture: the factor `m` of a dump-only process (`DLA_CAPTURE_DUMP_SCALE`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dump_scale: Option<u32>,
    /// .NET heap capture: the process was run only for this dump. Written only when true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dump_only: Option<bool>,
}

impl HarnessDump {
    /// Parses one line of a dump file. Unknown fields are ignored.
    pub fn parse_line(line: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(line)
    }

    /// Parses every parseable line of a dump file's text; the second value counts the
    /// non-blank lines that did not parse.
    pub fn parse_lines(text: &str) -> (Vec<Self>, usize) {
        let mut bad = 0;
        let dumps = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| Self::parse_line(l).inspect_err(|_| bad += 1).ok())
            .collect();
        (dumps, bad)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_heap_capture_note_reads_after_main_and_leaves_it_out_when_absent() {
        let c: DumpCapture =
            serde_json::from_value(json!({"kind": "heap", "after_main": true})).unwrap();
        assert_eq!(c.after_main, Some(true));
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            json!({"kind": "heap", "after_main": true})
        );
        let c: DumpCapture = serde_json::from_value(json!({"kind": "heap"})).unwrap();
        assert_eq!(c.after_main, None);
        assert_eq!(serde_json::to_value(&c).unwrap(), json!({"kind": "heap"}));
    }

    #[test]
    fn the_python_no_instance_cause_is_a_driver_fix_that_never_names_dla_track() {
        let go = ProbeTarget::GoField {
            package_dir: "pkg".into(),
            type_name: "Cache".into(),
            field: "items".into(),
        };
        let py = ProbeTarget::PyInstance {
            module: "pkg.m".into(),
            qualname: "Cache".into(),
            attr: "items".into(),
        };
        assert!(not_wired_remedy(&go, "Cache").contains("dlaTrack(<your Cache>)"));
        let said = not_wired_remedy(&py, "Cache");
        assert!(
            said.contains("keep an instance of Cache alive") && !said.contains("dlaTrack"),
            "{said}"
        );
        // The short form is the same remedy without the hint of where to keep the object, and
        // the long form is built from it (a changed text can never leave the short one stale).
        let short = not_wired_remedy_short(&py, "Cache");
        assert!(
            !short.contains("(build it in setup") && said.starts_with(&short),
            "{short} / {said}"
        );
        assert!(said.len() > short.len());
        // A partial read is its own cause, even when its words also name a missing instance or
        // a failed path; a rerun can change it, so it is no driver fix.
        let partial = WiringCause::of_detail(
            "probe P1 (a.C.f) partial read: no instance of the class was found, attribute path failed",
        );
        assert_eq!(partial, WiringCause::Partial);
        assert!(!partial.is_driver_fix() && partial.not_measured().contains("part of the holder"));
        // A walk the object cap cut is no driver's: the advice says so, for both agents.
        assert!(
            partial.advice().contains("object cap cut the walk")
                && partial.advice().contains("no driver reads it all")
                && partial.not_measured().contains("object cap"),
            "{}",
            partial.advice()
        );
        // The freeze rule is exact: a freeze while an instance was alive hides it, one before any
        // instance existed hides nothing; the advice is no blanket ban on freezing.
        assert!(
            partial
                .advice()
                .contains("while an instance of the class was alive")
                && partial
                    .advice()
                    .contains("a freeze before any instance existed hides nothing")
                && !partial.advice().contains("before the instances exist"),
            "{}",
            partial.advice()
        );
        let cause = WiringCause::of_detail(
            "probe P1 found no live instance of pkg.m.Cache at any checkpoint",
        );
        assert_eq!(cause, WiringCause::NoInstance);
        assert!(cause.is_driver_fix() && WiringCause::Untracked.is_driver_fix());
        assert!(!WiringCause::NoSize.is_driver_fix() && !WiringCause::PathFailed.is_driver_fix());
        assert!(
            !cause.advice().contains("dlaTrack") && !cause.not_measured().contains("never wired")
        );
        // A target made of the new kind is read back from its JSON.
        let back: ProbeTarget = serde_json::from_value(json!({
            "kind": "py-instance", "module": "pkg.m", "qualname": "Cache", "attr": "items"
        }))
        .unwrap();
        assert_eq!(back, py);
    }

    // A `py-attr` with a dotted name is read from the instances when its class does not hold the
    // value, so it has the shape of an instance probe: the same path, its parent as the class.
    #[test]
    fn an_instance_shape_is_a_py_instance_or_a_dotted_py_attr_and_nothing_else() {
        let inst = ProbeTarget::PyInstance {
            module: "pkg.m".into(),
            qualname: "Outer.Cache".into(),
            attr: "items".into(),
        };
        assert_eq!(
            inst.instance_shape(),
            Some(("pkg.m", "Outer.Cache", "items"))
        );
        let dotted = ProbeTarget::PyAttr {
            module: "pkg.m".into(),
            qualname: "Outer.Cache.items".into(),
        };
        assert_eq!(
            dotted.instance_shape(),
            Some(("pkg.m", "Outer.Cache", "items"))
        );
        let bare = ProbeTarget::PyAttr {
            module: "pkg.m".into(),
            qualname: "ITEMS".into(),
        };
        assert_eq!(bare.instance_shape(), None);
        let global = ProbeTarget::PyGlobal {
            module: "pkg.m".into(),
            name: "ITEMS".into(),
        };
        assert_eq!(global.instance_shape(), None);
    }

    /// The set-up body of every runtime's driver template is what the model writes after the
    /// marker: a different unit does not change it, a different body does.
    #[test]
    fn the_setup_code_of_each_runtimes_driver_is_the_body_after_its_marker() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../harness");
        let templates = [
            ("python", "dla_harness.py"),
            ("node", "dla-harness.cjs"),
            ("rust", "dla_harness.rs"),
            ("go", "zz_dla_driver_test.go.tmpl"),
            ("jvm", "DlaHarness.java"),
        ];
        let filled = |text: &str, setup: &str, unit: &str| -> String {
            text.lines()
                .map(|l| {
                    if l.contains("DLA-HOOK setup has not been filled in") {
                        format!("{setup};")
                    } else if l.contains("DLA-HOOK unit has not been filled in") {
                        format!("{unit};")
                    } else {
                        l.to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        for (rt, file) in templates {
            let text = fs::read_to_string(root.join(rt).join(file)).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path().join("harness").join("H1").join("driver");
            fs::create_dir_all(&d).unwrap();
            let code = |setup: &str, unit: &str| {
                fs::write(d.join(file), filled(&text, setup, unit)).unwrap();
                (
                    setup_code(dir.path(), "H1").unwrap(),
                    setup_digest(dir.path(), "H1").unwrap(),
                )
            };
            let (a, da) = code("setupA(1)", "unitA(1)");
            assert!(a.contains("setupA(1);"), "{rt}: {a}");
            assert!(!a.contains("unitA"), "{rt}: {a}");
            let (b, db) = code("setupA(1)", "unitB(2)");
            assert_eq!((&a, &da), (&b, &db), "{rt}: the unit is not the set-up");
            let (_, dc) = code("setupC(1)", "unitA(1)");
            assert_ne!(da, dc, "{rt}: another body, another digest");
            // The template as generated has a body too (the same in every driver).
            fs::write(d.join(file), &text).unwrap();
            assert!(setup_code(dir.path(), "H1").is_some(), "{rt}");
        }
    }

    #[test]
    fn the_line_runs_of_a_series_are_read_over_the_points_after_the_warm_up() {
        let runs = LineRuns {
            dla_line_runs: 1,
            series: "S1".into(),
            sites: BTreeMap::from([
                (
                    "a.py:1".to_owned(),
                    vec![Some(4.0), Some(10.0), None, Some(30.0)],
                ),
                ("a.py:2".to_owned(), vec![Some(0.0), Some(0.0), Some(0.0)]),
                ("a.py:3".to_owned(), vec![Some(1.0), None, None]),
            ]),
            unavailable: None,
        };
        // The warm-up point is skipped, a point with no count is skipped.
        assert_eq!(runs.span("a.py:1", 1), Some((10.0, 30.0)));
        assert_eq!(runs.span("a.py:1", 0), Some((4.0, 30.0)));
        // A line that never ran has a span that did not rise; a line with one count has none.
        assert_eq!(runs.span("a.py:2", 1), Some((0.0, 0.0)));
        assert_eq!(runs.span("a.py:3", 0), None);
        assert_eq!(runs.span("other.py:1", 0), None);
        let dir = tempfile::tempdir().unwrap();
        runs.save(dir.path(), "H1").unwrap();
        assert_eq!(LineRuns::load(dir.path(), "H1", "S1"), Some(runs));
        assert_eq!(LineRuns::load(dir.path(), "H1", "S2"), None);
    }

    fn manifest() -> HarnessManifest {
        HarnessManifest {
            sibling_of: Default::default(),
            purpose: None,
            targets: Vec::new(),
            schema_version: 1,
            id: "H2".into(),
            runtime: Runtime::Go,
            mode: HarnessMode::Command,
            workload: Some("go:main:./cmd/x".into()),
            scratch: "harness/H2/work".into(),
            build: None,
            run: CommandSpec {
                argv: vec!["./x".into(), "-n".into(), "{n}".into()],
                cwd: ".".into(),
                env: vec![("A".into(), "1".into())],
            },
            iter_arg: Some("-n {n}".into()),
            warmup: 1,
            iterations: 8,
            step: 500,
            key_modes: vec![KeyMode::Native],
            probes: vec![ProbeSpec {
                id: "P1".into(),
                finding: Some(FindingId::new(1)),
                target: ProbeTarget::GoVar {
                    package_dir: "cmd/x".into(),
                    name: "cache".into(),
                },
                site: None,
            }],
            agent: AgentKind::GoTestWrapper,
            detectors: vec![],
            tools: vec![],
            gaps: vec!["goleak not available".into()],
            timeout_secs: 300,
            ffi: None,
            captures: vec![],
        }
    }

    #[test]
    fn manifest_round_trips_and_tags_the_probe_target() {
        let dir = tempfile::tempdir().unwrap();
        let m = manifest();
        let p = m.save(dir.path()).unwrap();
        assert_eq!(p, dir.path().join("harness/H2/harness.json"));
        assert_eq!(HarnessManifest::load(dir.path(), "H2").unwrap(), m);
        let v = serde_json::to_value(&m.probes[0]).unwrap();
        assert_eq!(v["target"]["kind"], "go-var");
        assert_eq!(v["target"]["package_dir"], "cmd/x");
    }

    #[test]
    fn dump_needs_only_the_marker_and_the_phase() {
        let d = HarnessDump::parse_line(r#"{"dla_harness":1,"phase":"exit"}"#).unwrap();
        assert_eq!(d.phase, DumpPhase::Exit);
        assert!(d.values.is_none() && d.pid.is_none());
        assert!(HarnessDump::parse_line(r#"{"phase":"exit"}"#).is_err());
        assert!(HarnessDump::parse_line(r#"{"dla_harness":1}"#).is_err());
    }

    #[test]
    fn dump_ignores_unknown_fields_and_reads_the_full_record() {
        let line = json!({
            "dla_harness":1,"phase":"checkpoint","pid":123,"argv":["a"],"exe":"/x","runtime":"jvm",
            "x":2000,"t_ms":1234,"gc_forced":true,
            "values":{"jvm.heap_used":123456,"jvm.threads":null},
            "values_pre_gc":{"jvm.heap_used":456789},
            "values_in_run":{"go.heap_live":7000000,"go.heap_objects":null},
            "in_run":{"samples":9,"window_samples":3,"reading_ms":812.5,"end_ms":900.2,"spent_ms":120.4,"statistic":"floor-last-third"},
            "purge":{"kind":"trim","before":{"os.rss":10},"after":{"os.rss":5}},
            "groups":{"go.goroutines":{"a.go:3":8001}},
            "raw_sites":{"native.live_bytes":{"0x55":81920}},
            "probes":[{"id":"P1","name":"ORDERS","path":"shop.O.ORDERS","size":1750,"reachable":5400,"bytes":null,"error":null}],
            "types":[{"name":"shop.Order","count":1750,"bytes":84000}],
            "coverage":{"kind":"classes","items":["shop.O"]},
            "detectors":[{"lib":"netty","text":"LEAK","site":"x"}],
            "limitations":["l"],"future_field":{"a":1}
        });
        let d: HarnessDump = serde_json::from_value(line).unwrap();
        assert_eq!(d.pid, Some(123));
        assert_eq!(d.values.as_ref().unwrap()["jvm.threads"], None);
        assert_eq!(
            d.groups.as_ref().unwrap()["go.goroutines"]["a.go:3"],
            8001.0
        );
        assert_eq!(d.probes.as_ref().unwrap()[0].size, Some(1750.0));
        assert_eq!(d.purge.as_ref().unwrap().after["os.rss"], Some(5.0));
        assert_eq!(
            d.values_in_run.as_ref().unwrap()["go.heap_live"],
            Some(7_000_000.0)
        );
        let in_run = d.in_run.as_ref().unwrap();
        assert_eq!((in_run.samples, in_run.window_samples), (Some(9), Some(3)));
        assert_eq!(in_run.reading_ms, Some(812.5));
        assert_eq!(in_run.statistic.as_deref(), Some("floor-last-third"));
        // The record serializes back with both fields, and a record without them has neither.
        let back = serde_json::to_value(&d).unwrap();
        assert_eq!(back["in_run"]["end_ms"], 900.2);
        assert!(back["values_in_run"].is_object());
        let plain = HarnessDump::parse_line(r#"{"dla_harness":1,"phase":"exit"}"#).unwrap();
        let plain = serde_json::to_value(&plain).unwrap();
        assert!(plain.get("values_in_run").is_none() && plain.get("in_run").is_none());
    }

    #[test]
    fn parse_lines_counts_bad_lines() {
        let text = "{\"dla_harness\":1,\"phase\":\"tick\"}\n\nnot json\n{\"dla_harness\":1,\"phase\":\"exit\"}\n";
        let (dumps, bad) = HarnessDump::parse_lines(text);
        assert_eq!((dumps.len(), bad), (2, 1));
    }

    #[test]
    fn harness_id_is_read_from_the_result() {
        assert_eq!(harness_id_of(&json!({"harness":"H2"})), Some("H2"));
        assert_eq!(harness_id_of(&json!({"harness":"x"})), None);
        assert_eq!(harness_id_of(&json!({"top":[]})), None);
    }
    #[test]
    fn varies_is_the_first_real_line_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let d = HarnessManifest::dir_in(dir.path(), "H3").join("driver");
        std::fs::create_dir_all(&d).unwrap();
        // Missing, the placeholder, empty and comments only: nothing is said yet.
        assert_eq!(varies_line(dir.path(), "H3"), None);
        for text in [varies_template(), String::new(), "\n  \n# a note\n".into()] {
            std::fs::write(d.join(VARIES_FILE), text).unwrap();
            assert_eq!(varies_line(dir.path(), "H3"), None);
        }
        std::fs::write(
            d.join(VARIES_FILE),
            "# what a caller varies\n\n  the request path, new per unit  \nsecond line\n",
        )
        .unwrap();
        assert_eq!(
            varies_line(dir.path(), "H3").as_deref(),
            Some("the request path, new per unit")
        );
        std::fs::write(d.join(VARIES_FILE), "x".repeat(VARIES_MAX + 50)).unwrap();
        assert_eq!(varies_line(dir.path(), "H3").unwrap().len(), VARIES_MAX);
    }

    #[test]
    fn the_purpose_is_optional_and_named_entry_path() {
        let mut m = manifest();
        assert!(!m.is_entry_path());
        assert!(!serde_json::to_string(&m).unwrap().contains("purpose"));
        m.purpose = Some(HarnessPurpose::EntryPath);
        let text = serde_json::to_string(&m).unwrap();
        assert!(text.contains(r#""purpose":"entry-path""#), "{text}");
        let back: HarnessManifest = serde_json::from_str(&text).unwrap();
        assert!(back.is_entry_path());
    }
    /// A unit of `rt` made of the skeleton, `body` and the closing of the function.
    fn unit_text(rt: Runtime, body: &str) -> String {
        let c = line_comment(rt);
        let open = format!("    {c} DLA-HOOK unit: x\n{}{body}", unit_skeleton(rt));
        match rt {
            Runtime::Python => format!("def unit(i, key):\n{open}\ndef other():\n    pass\n"),
            _ => format!("fn unit() {{\n{open}}}\nfn other() {{ let order = 1; }}\n"),
        }
    }

    #[test]
    fn a_slot_is_used_given_up_or_reported_unused_in_every_language() {
        for rt in [
            Runtime::Python,
            Runtime::Node,
            Runtime::Go,
            Runtime::Jvm,
            Runtime::Rust,
            Runtime::Native,
        ] {
            let all: Vec<usize> = (0..SECOND_LOOK_SLOTS.len()).collect();
            // The skeleton alone: nothing is used (the `order` of `other()` is no use).
            let r = slot_report_in(&unit_text(rt, "    todo();\n"), rt);
            assert_eq!(r.unused, all, "{rt:?}");
            assert!(r.given_up.is_empty());
            // Each variable used on a line of its own.
            let uses: String = SECOND_LOOK_SLOTS
                .iter()
                .map(|(n, _, _)| format!("    use_it({n});\n"))
                .collect();
            assert_eq!(
                slot_report_in(&unit_text(rt, &uses), rt),
                SlotReport::default(),
                "{rt:?}"
            );
            // One left out is named.
            let some: String = SECOND_LOOK_SLOTS
                .iter()
                .filter(|(n, _, _)| *n != "when")
                .map(|(n, _, _)| format!("    use_it({n});\n"))
                .collect();
            assert_eq!(
                slot_report_in(&unit_text(rt, &some), rt).unused,
                [2],
                "{rt:?}"
            );
            // A use in a comment is no use; a longer name is no use.
            let c = line_comment(rt);
            let fake = format!("    {c} when\n    use_it(whenever); {c} when\n");
            assert!(
                slot_report_in(&unit_text(rt, &fake), rt)
                    .unused
                    .contains(&2)
            );
            // Given up in the fixed form, with a reason: listed, not unused.
            let given = format!(
                "{}    {c} slot when: not applicable: nothing is released early\n",
                uses.replace("    use_it(when);\n", "")
            );
            let r = slot_report_in(&unit_text(rt, &given), rt);
            assert!(r.unused.is_empty(), "{rt:?} {r:?}");
            assert_eq!(r.given_up, [(2, "nothing is released early".to_owned())]);
            // The form without a reason is no give-up.
            let empty = format!("{}    {c} slot when: not applicable:\n", some);
            assert_eq!(slot_report_in(&unit_text(rt, &empty), rt).unused, [2]);
        }
    }

    /// [`unit_text`] with the `threads` slot in the skeleton.
    fn unit_text_threads(rt: Runtime, body: &str) -> String {
        let c = line_comment(rt);
        let open = format!(
            "    {c} DLA-HOOK unit: x\n{}{body}",
            unit_skeleton_with(rt, true)
        );
        match rt {
            Runtime::Python => format!("def unit(i, key):\n{open}\ndef other():\n    pass\n"),
            _ => format!("fn unit() {{\n{open}}}\nfn other() {{ let order = 1; }}\n"),
        }
    }

    #[test]
    fn the_threads_slot_is_in_the_skeleton_only_for_a_thread_keyed_target_and_cannot_be_given_up() {
        for rt in [
            Runtime::Python,
            Runtime::Node,
            Runtime::Go,
            Runtime::Jvm,
            Runtime::Rust,
        ] {
            let helper = choice_helper(rt);
            assert!(!unit_skeleton(rt).contains("threads"));
            assert!(unit_skeleton_with(rt, true).contains(&format!("{helper}(key, 5, 4)")));
            let uses: String = second_look_slots(true)
                .iter()
                .map(|(n, _, _)| format!("    use_it({n});\n"))
                .collect();
            assert_eq!(
                slot_report_in_with(&unit_text_threads(rt, &uses), rt, true),
                SlotReport::default(),
                "{rt:?}"
            );
            // The unit that leaves the threads out is reported, the rest used.
            let five: String = SECOND_LOOK_SLOTS
                .iter()
                .map(|(n, _, _)| format!("    use_it({n});\n"))
                .collect();
            assert_eq!(
                slot_report_in_with(&unit_text_threads(rt, &five), rt, true).unused,
                [5],
                "{rt:?}"
            );
            // The same unit is complete for a target that is not kept per thread.
            assert_eq!(
                slot_report_in_with(&unit_text(rt, &five), rt, false),
                SlotReport::default()
            );
            // Giving it up in the fixed form does not count.
            let c = line_comment(rt);
            let given = format!("{five}    {c} slot threads: not applicable: single threaded\n");
            let r = slot_report_in_with(&unit_text_threads(rt, &given), rt, true);
            assert_eq!(r.unused, [5], "{rt:?}");
            assert!(r.given_up.is_empty());
        }
    }

    #[test]
    fn the_threads_slot_names_the_helper_that_counts_the_threads() {
        // The helper's place names and its spelling in the two runtimes that have one.
        let meaning = THREADS_SLOT.2;
        for word in [
            "0 the caller's thread",
            "1 on(pool)",
            "2 on(shared)",
            "3 on(fresh)",
            "dla_on(where, fn)",
            "on(where, task)",
        ] {
            assert!(meaning.contains(word), "{word}");
        }
        assert_eq!(THREADS_SLOT.1, 4);
        // The skeleton line carries it.
        assert!(unit_skeleton_with(Runtime::Python, true).contains("3 on(fresh)"));
        assert!(unit_skeleton_with(Runtime::Jvm, true).contains("1 on(pool)"));
    }
}
