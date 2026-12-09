//! Raw captures of `dla harness run --capture` and `--tool`.
//!
//! The JVM agent (`harness/jvm/DlaCapture.java`) writes heap dumps, class histograms, a flight
//! recording and the non-heap reports of a measured process into
//! `out/<label>/capture/<pid>/`; `--tool valgrind|heaptrack` runs a point under the tool and
//! leaves its output in `out/<label>/<tool>/`. This module chooses which points capture what,
//! lists the files that exist after the run (with size, capture time and the agent's cost
//! figures) and builds the `dla summarize` commands that read them.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    str::FromStr,
};

use dla_core::{
    harness::{CaptureFile, CaptureKind, DumpCapture},
    runtime::Runtime,
};

/// Directory (inside `out/<label>/`) the JVM agent writes to.
pub const DIR: &str = "capture";
/// SHA-256 of a capture file (lowercase hex); `None` when it cannot be read.
pub fn sha256_file(path: &Path) -> Option<String> {
    dla_core::capture_keep::sha256_file(path)
}
/// Heap dumps a driver takes by default.
pub const DEFAULT_DUMPS: u32 = 4;
/// Points a tool run (valgrind, heaptrack) measures in command mode.
pub const TOOL_POINTS: u32 = 3;
/// Bytes the `summary` of `dla harness run` may take in all (the rest of the 2048-byte
/// output is the envelope: effects, artifacts, evidence).
pub const SUMMARY_BUDGET: usize = 1120;
/// Fewest command-mode heap dumps (one per point) the printed heap-graph command lists.
pub const PER_POINT_MIN: usize = 3;
/// Most class histograms one printed command lists (the full command is in `captures.json`).
pub const COMPACT_HISTOGRAMS: usize = 4;

/// Which captures were asked for (`--capture heap,histogram,jfr,nonheap`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CaptureSet {
    /// HPROF heap dumps.
    pub heap: bool,
    /// Full class histogram text.
    pub histogram: bool,
    /// Flight recording with old-object samples.
    pub jfr: bool,
    /// Thread dump, class loader statistics, native memory (JVM); active resources by
    /// creation site (Node).
    pub nonheap: bool,
    /// Sampling allocation profile of the objects still alive (Node `.heapprofile`).
    pub alloc: bool,
}

impl CaptureSet {
    /// Nothing is captured.
    pub fn is_empty(&self) -> bool {
        !(self.heap || self.histogram || self.jfr || self.nonheap || self.alloc)
    }

    /// The kinds of `self` that are also in `other`.
    pub fn intersect(&self, other: &Self) -> Self {
        Self {
            heap: self.heap && other.heap,
            histogram: self.histogram && other.histogram,
            jfr: self.jfr && other.jfr,
            nonheap: self.nonheap && other.nonheap,
            alloc: self.alloc && other.alloc,
        }
    }

    /// The kinds, in the order they are listed.
    pub fn names(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        for (on, n) in [
            (self.heap, "heap"),
            (self.histogram, "histogram"),
            (self.jfr, "jfr"),
            (self.nonheap, "nonheap"),
            (self.alloc, "alloc"),
        ] {
            if on {
                v.push(n);
            }
        }
        v
    }

    /// The `DLA_CAPTURE` value for one process. `full` is false for a point that only
    /// writes the cheap histogram (command mode, points outside the selection).
    pub fn env_value(&self, full: bool) -> String {
        let mut v = Vec::new();
        if self.histogram {
            v.push("histogram");
        }
        if full {
            if self.heap {
                v.push("heap");
            }
            if self.jfr {
                v.push("jfr");
            }
            if self.nonheap {
                v.push("nonheap");
            }
            if self.alloc {
                v.push("alloc");
            }
        }
        v.join(",")
    }
}

impl FromStr for CaptureSet {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let mut set = Self::default();
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            match part {
                "heap" => set.heap = true,
                "histogram" => set.histogram = true,
                "jfr" => set.jfr = true,
                "nonheap" | "non-heap" => set.nonheap = true,
                "alloc" => set.alloc = true,
                "all" => {
                    set = Self {
                        heap: true,
                        histogram: true,
                        jfr: true,
                        nonheap: true,
                        alloc: true,
                    }
                }
                "none" => set = Self::default(),
                other => {
                    return Err(format!(
                        "{other:?} is not a capture kind (heap, histogram, jfr, nonheap, alloc, all, none)"
                    ));
                }
            }
        }
        Ok(set)
    }
}

/// The capture kinds the agent of `rt` writes (`--capture` asks for more than a runtime has
/// at its own risk: the run drops the rest and says so).
pub fn supported(rt: Runtime) -> CaptureSet {
    match rt {
        Runtime::Jvm => CaptureSet {
            heap: true,
            histogram: true,
            jfr: true,
            nonheap: true,
            alloc: false,
        },
        Runtime::Node => CaptureSet {
            heap: true,
            histogram: false,
            jfr: false,
            nonheap: true,
            alloc: true,
        },
        // Go: heap profiles (alloc) and goroutine profiles with the goroutineleak profile
        // (nonheap).
        Runtime::Go => CaptureSet {
            heap: false,
            histogram: false,
            jfr: false,
            nonheap: true,
            alloc: true,
        },
        // Python: type counters (histogram), tracemalloc and memray stacks (alloc), threads,
        // tasks and ResourceWarnings by creation site (nonheap), and the holder chains of the
        // objects made at the growing lines (heap).
        Runtime::Python => CaptureSet {
            heap: true,
            histogram: true,
            jfr: false,
            nonheap: true,
            alloc: true,
        },
        // .NET: type tables (histogram, `dotnet-gcdump`), heap graphs read from a dump by the
        // helper (heap) and allocation stacks of the runtime's own trace (alloc).
        Runtime::Dotnet => CaptureSet {
            heap: true,
            histogram: true,
            jfr: false,
            nonheap: false,
            alloc: true,
        },
        _ => CaptureSet::default(),
    }
}

/// True for a runtime whose `heap` capture is the holder chains of the objects made at the lines
/// that grew (Python), not a dump of the whole heap: it answers who keeps the objects of an
/// allocation line, so the capture that explains such a line is `alloc,heap`.
pub fn heap_is_holder_chains(rt: Runtime) -> bool {
    rt == Runtime::Python && supported(rt).heap
}

/// The `--capture` value that captures the stacks and, where it exists, the holders of a growing
/// allocation line.
pub fn stacks_capture(rt: Runtime) -> &'static str {
    if heap_is_holder_chains(rt) {
        "alloc,heap"
    } else {
        "alloc"
    }
}

/// A native tool a point can run under (`--tool`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeTool {
    /// `valgrind --tool=memcheck` with XML output.
    Valgrind,
    /// `heaptrack` with a `heaptrack_print` report.
    Heaptrack,
}

impl NativeTool {
    /// The tool name as the CLI and the coverage rows spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Valgrind => "valgrind",
            Self::Heaptrack => "heaptrack",
        }
    }

    /// Binary to find on PATH or in the tools directory.
    pub fn binary(self) -> &'static str {
        self.as_str()
    }

    /// The command that installs the tool.
    pub fn install_hint(self) -> &'static str {
        match self {
            Self::Valgrind => {
                "install valgrind (Linux): apt-get install valgrind, or put it in $DLA_DATA_DIR/tools/bin"
            }
            Self::Heaptrack => {
                "install heaptrack (Linux): apt-get install heaptrack, or put it in $DLA_DATA_DIR/tools/bin"
            }
        }
    }

    /// The capture kind of the files the tool writes.
    pub fn kind(self) -> CaptureKind {
        match self {
            Self::Valgrind => CaptureKind::Valgrind,
            Self::Heaptrack => CaptureKind::Heaptrack,
        }
    }
}

impl FromStr for NativeTool {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "valgrind" => Ok(Self::Valgrind),
            "heaptrack" => Ok(Self::Heaptrack),
            other => Err(format!("{other:?} is not valgrind or heaptrack")),
        }
    }
}

/// The label of the dump-only process of point `k`: `p<k>-dump-native`. It keeps the `-native`
/// suffix the summaries read a command-mode series by, and it is unique among the heap captures.
pub fn dump_label(k: u32) -> String {
    format!("p{k}-dump-native")
}

/// Whether `label` (or a directory name under `out/`) is that of a dump-only process.
pub fn is_dump_label(label: &str) -> bool {
    label.starts_with('p') && label.ends_with("-dump-native")
}

/// The points `k` (1-based, of `total`) that take the heavy captures in command mode: the
/// end of the warm-up, the last point and evenly spaced points between, at most `want`.
pub fn select_points(total: u32, warmup: u32, want: u32) -> BTreeSet<u32> {
    let mut set = BTreeSet::new();
    if total == 0 {
        return set;
    }
    let want = want.max(1);
    if total <= want {
        set.extend(1..=total);
        return set;
    }
    let first = warmup.clamp(1, total);
    set.insert(first);
    set.insert(total);
    let interior = want.saturating_sub(2);
    for j in 1..=interior {
        let at =
            f64::from(first) + f64::from(total - first) * f64::from(j) / f64::from(interior + 1);
        set.insert(at.round() as u32);
    }
    set
}

/// True for the half-written file of the Python agent (`py-<n>.<what>.json.tmp`) and the
/// leftovers of the .NET agent (`dotnet-<n>.<what>.json.tmp`, `.txt.tmp`, `.dmp.tmp` and
/// `.tmp.gcdump`; the dump holds object contents).
fn is_agent_tmp(name: &str) -> bool {
    (name.starts_with("py-") && name.ends_with(".json.tmp"))
        || (name.starts_with("dotnet-")
            && [".json.tmp", ".txt.tmp", ".dmp.tmp", ".tmp.gcdump"]
                .iter()
                .any(|t| name.ends_with(t)))
}

/// What a file in a capture directory is: kind, sequence number and role.
pub fn classify(name: &str) -> Option<(CaptureKind, u32, &'static str)> {
    let seq_of = |prefix: &str, suffix: &str| -> Option<u32> {
        name.strip_prefix(prefix)?
            .strip_suffix(suffix)?
            .parse()
            .ok()
    };
    if let Some(n) = seq_of("heap-", ".hprof") {
        return Some((CaptureKind::Heap, n, "heap dump (HPROF)"));
    }
    if let Some(n) = seq_of("heap-", ".heapsnapshot") {
        return Some((CaptureKind::Heap, n, "heap snapshot (v8)"));
    }
    if let Some(n) = seq_of("alloc-", ".heapprofile") {
        return Some((
            CaptureKind::Alloc,
            n,
            "sampling heap profile (live objects)",
        ));
    }
    // Go: go-<n>.<what>.<ext>
    if let Some(n) = seq_of("go-", ".heap.pb.gz") {
        return Some((
            CaptureKind::Alloc,
            n,
            "heap profile (in-use bytes by stack, after GC)",
        ));
    }
    if let Some(n) = seq_of("go-", ".goroutine.pb.gz") {
        return Some((CaptureKind::NonHeap, n, "goroutine profile (protobuf)"));
    }
    if let Some(n) = seq_of("go-", ".goroutine.txt") {
        return Some((
            CaptureKind::NonHeap,
            n,
            "goroutine dump (debug=2, created-by frames)",
        ));
    }
    if let Some(n) = seq_of("go-", ".goroutineleak.txt") {
        return Some((CaptureKind::NonHeap, n, "goroutineleak profile (debug=2)"));
    }
    // .NET: dotnet-<n>.<what>
    if let Some(n) = seq_of("dotnet-", ".types.txt") {
        return Some((
            CaptureKind::Histogram,
            n,
            "type table (dotnet-gcdump report)",
        ));
    }
    if let Some(n) = seq_of("dotnet-", ".heap.json") {
        return Some((
            CaptureKind::Heap,
            n,
            "heap graph with holders and retention paths (ClrMD)",
        ));
    }
    if let Some(n) = seq_of("dotnet-", ".alloc.json") {
        return Some((
            CaptureKind::Alloc,
            n,
            "allocation stacks (EventPipe trace; bytes allocated, not live)",
        ));
    }
    // Python: py-<n>.<what>.json
    if let Some(n) = seq_of("py-", ".alloc.json") {
        return Some((
            CaptureKind::Alloc,
            n,
            "tracemalloc live bytes by allocation stack",
        ));
    }
    if let Some(n) = seq_of("py-", ".memray.json") {
        return Some((
            CaptureKind::Alloc,
            n,
            "memray allocations still live at the end",
        ));
    }
    if let Some(n) = seq_of("py-", ".retain.json") {
        return Some((
            CaptureKind::Heap,
            n,
            "python objects that keep the growing lines alive (holder chains)",
        ));
    }
    if let Some(n) = seq_of("py-", ".types.json") {
        return Some((CaptureKind::Histogram, n, "python object counts by type"));
    }
    if let Some(n) = seq_of("py-", ".nonheap.json") {
        return Some((
            CaptureKind::NonHeap,
            n,
            "threads, asyncio tasks and resource warnings by creation site",
        ));
    }
    if let Some(n) = seq_of("histogram-", ".txt") {
        return Some((CaptureKind::Histogram, n, "class histogram"));
    }
    match name {
        "recording.jfr" => Some((
            CaptureKind::Jfr,
            1,
            "flight recording with old-object samples",
        )),
        "threads.json" => Some((CaptureKind::NonHeap, 1, "thread dump (json)")),
        "classloader-stats.txt" => Some((CaptureKind::NonHeap, 2, "class loader statistics")),
        "nmt-summary.txt" => Some((CaptureKind::NonHeap, 3, "native memory summary")),
        "nmt-diff.txt" => Some((
            CaptureKind::NonHeap,
            4,
            "native memory change since baseline",
        )),
        "resources.json" => Some((
            CaptureKind::NonHeap,
            5,
            "active resources by type and creation site",
        )),
        "scripts.json" => Some((
            CaptureKind::NonHeap,
            6,
            "script id to url map (sidecar of the heap snapshots)",
        )),
        "valgrind.xml" => Some((CaptureKind::Valgrind, 1, "valgrind memcheck XML")),
        "vgdb-1-leak.txt" => Some((CaptureKind::Valgrind, 2, "vgdb leak_check answer")),
        "vgdb-2-blocks.txt" => Some((CaptureKind::Valgrind, 3, "vgdb block_list answer")),
        "vgdb-3-who.txt" => Some((CaptureKind::Valgrind, 4, "vgdb who_points_at walk")),
        "heaptrack.txt" => Some((CaptureKind::Heaptrack, 1, "heaptrack_print report")),
        "heaptrack-diff.txt" => Some((
            CaptureKind::Heaptrack,
            2,
            "heaptrack_print diff, first to last point",
        )),
        _ => None,
    }
}

/// RFC 3339 UTC text of a file time, to whole seconds.
pub fn rfc3339(t: std::time::SystemTime) -> String {
    let secs = t
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// The agent's own account of the captures of one point: file name to (record, x).
#[derive(Debug, Clone, Default)]
pub struct AgentNotes {
    /// `(x of the record, capture entries)` for every record that listed captures.
    pub records: Vec<(Option<f64>, Vec<DumpCapture>)>,
}

impl AgentNotes {
    fn find(&self, file: &str) -> Option<(Option<f64>, &DumpCapture)> {
        self.records.iter().find_map(|(x, caps)| {
            caps.iter()
                .find(|c| c.file.as_deref() == Some(file))
                .map(|c| (*x, c))
        })
    }

    /// Entries the agent reported as failed: `(kind, error)`.
    pub fn errors(&self) -> Vec<(String, String)> {
        self.records
            .iter()
            .flat_map(|(_, caps)| caps)
            .filter_map(|c| {
                Some((
                    c.kind.clone().unwrap_or_else(|| "capture".to_owned()),
                    c.error.clone()?,
                ))
            })
            .collect()
    }
}

/// Removes the capture directories of processes other than `keep` (the test and tool JVMs a
/// build script starts) and returns the directory of the measured one.
fn prune(base: &Path, keep: Option<u32>) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(base) else {
        return Vec::new();
    };
    let mut kept = Vec::new();
    for e in rd.flatten() {
        let path = e.path();
        if !path.is_dir() {
            continue;
        }
        let pid: Option<u32> = e.file_name().to_string_lossy().parse().ok();
        if keep.is_some() && pid != keep {
            let _ = fs::remove_dir_all(&path);
        } else {
            kept.push(path);
        }
    }
    kept.sort();
    kept
}

/// The environment that makes a .NET process write an EventPipe trace of the runtime's
/// allocation events for its whole life: `DOTNET_EnableEventPipe=1`, the output path
/// `<capture_dir>/dotnet-{pid}.nettrace` (the runtime fills in the process id) and the config
/// `Microsoft-Windows-DotNETRuntime:<keywords>:5`. The keywords are the GC keyword `0x1`
/// (allocation ticks), plus `0x80000000000` (allocation sampling) only when the runtime that
/// will run the process is 10 or newer (`runtime_major`); an unknown runtime gets `0x1` only.
/// The runtime finishes the file when the process ends; [`gather`] converts it then. The
/// capture directory is made here: the runtime writes no trace into a missing one.
pub fn dotnet_eventpipe_env(
    capture_dir: &Path,
    runtime_major: Option<u32>,
) -> Vec<(String, String)> {
    let keywords = if runtime_major.is_some_and(|m| m >= 10) {
        "0x80000000001"
    } else {
        "0x1"
    };
    // The runtime does not create the directory and writes no trace without it.
    let _ = std::fs::create_dir_all(capture_dir);
    let path = capture_dir.join("dotnet-{pid}.nettrace");
    vec![
        ("DOTNET_EnableEventPipe".to_owned(), "1".to_owned()),
        (
            "DOTNET_EventPipeOutputPath".to_owned(),
            path.display().to_string(),
        ),
        (
            "DOTNET_EventPipeConfig".to_owned(),
            format!("Microsoft-Windows-DotNETRuntime:{keywords}:5"),
        ),
    ]
}

/// Where the .NET tools are and the variable that tells the agent: `DLA_DOTNET_TOOLS` is
/// `<tools>/dotnet/tools`, the helper is `<tools>/dotnet/helper/DlaDotnetTools.dll`, in the
/// first of the tools directories `tools` that has both. The error names what is missing and
/// `dla install dotnet-diagnostics`.
pub fn dotnet_tools_env(tools: &[PathBuf]) -> Result<Vec<(String, String)>, String> {
    let t = dla_probe::resolve_dotnet_tools_in(tools)?;
    Ok(vec![(
        "DLA_DOTNET_TOOLS".to_owned(),
        t.tool_dir.display().to_string(),
    )])
}

/// True when this environment refuses to create a Unix socket (a sandbox that blocks them): the
/// bind fails with `PermissionDenied`. Any other error, or success, is false; always false off
/// unix. The probe socket file is removed again.
pub fn unix_sockets_blocked() -> bool {
    #[cfg(unix)]
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "dla-socket-probe-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let r = std::os::unix::net::UnixListener::bind(&path);
        let _ = std::fs::remove_file(&path);
        matches!(r, Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// The helper assembly [`gather`] converts traces with: next to the tool directory of
/// `DLA_DOTNET_TOOLS`, else in the first of `tools_dirs` that has the .NET tools (the
/// process's own tools directories when the caller knows none).
fn dotnet_helper_from_env(tools_dirs: &[PathBuf]) -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("DLA_DOTNET_TOOLS").filter(|d| !d.is_empty()) {
        let h = Path::new(&d)
            .parent()?
            .join("helper")
            .join("DlaDotnetTools.dll");
        return h.is_file().then_some(h);
    }
    let own;
    let dirs = if tools_dirs.is_empty() {
        own = dla_core::paths::tools_search(None);
        &own[..]
    } else {
        tools_dirs
    };
    dla_probe::resolve_dotnet_tools_in(dirs)
        .ok()
        .map(|t| t.helper_dll)
}

fn dotnet_host() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "dotnet.exe"
    } else {
        "dotnet"
    };
    let root = std::env::var_os("DOTNET_ROOT").filter(|r| !r.is_empty());
    let path = std::env::var_os("PATH").unwrap_or_default();
    root.iter()
        .map(PathBuf::from)
        .chain(std::env::split_paths(&path))
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// Runs `dotnet <helper> alloc <trace>` and writes its JSON to `out` through a temporary
/// file. `Err` carries the reason (the helper's first error line, a timeout, a missing file).
fn run_alloc_helper(host: &Path, helper: &Path, trace: &Path, out: &Path) -> Result<(), String> {
    let tmp = out.with_extension("json.tmp");
    let err_path = out.with_extension("err.tmp");
    let result = (|| {
        let stdout = fs::File::create(&tmp).map_err(|e| e.to_string())?;
        let stderr = fs::File::create(&err_path).map_err(|e| e.to_string())?;
        let mut child = std::process::Command::new(host)
            .arg(helper)
            .arg("alloc")
            .arg(trace)
            .env(
                "DOTNET_ROLL_FORWARD",
                std::env::var("DOTNET_ROLL_FORWARD").unwrap_or_else(|_| "LatestMajor".to_owned()),
            )
            .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
            .env("DOTNET_NOLOGO", "1")
            .env_remove("DOTNET_STARTUP_HOOKS")
            .env_remove("DOTNET_EnableEventPipe")
            .stdin(std::process::Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .map_err(|e| format!("cannot start the helper: {e}"))?;
        let start = std::time::Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) if start.elapsed() > std::time::Duration::from_secs(300) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("the helper did not finish in 300 s".to_owned());
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
                Err(e) => return Err(e.to_string()),
            }
        };
        if !status.success() || fs::metadata(&tmp).map_or(true, |m| m.len() == 0) {
            let text = fs::read_to_string(&err_path).unwrap_or_default();
            let line = text
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("no output");
            return Err(format!("helper alloc: {line}"));
        }
        fs::rename(&tmp, out).map_err(|e| e.to_string())
    })();
    let _ = fs::remove_file(&err_path);
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// The step after a .NET process ended: for each allocation note of the agent whose file is
/// not there, runs the helper `alloc` on `<base>/dotnet-<pid>.nettrace` and writes
/// `<base>/<pid>/dotnet-<n>.alloc.json`. Every `dotnet-*.nettrace` of `base` is deleted
/// afterwards. Returns the files that could not be made, as `<pid>/<file>: <reason>`.
/// `helper` is `(dotnet host, helper assembly)`; without it nothing is converted and the
/// reason says what to install.
pub fn convert_dotnet_alloc(
    base: &Path,
    dirs: &[PathBuf],
    notes: &AgentNotes,
    helper: Option<(&Path, &Path)>,
) -> Vec<String> {
    let mut failed = Vec::new();
    let wanted: Vec<&str> = notes
        .records
        .iter()
        .flat_map(|(_, caps)| caps)
        .filter(|c| c.kind.as_deref() == Some("alloc") && c.error.is_none())
        .filter_map(|c| c.file.as_deref())
        .filter(|f| f.starts_with("dotnet-") && f.ends_with(".alloc.json"))
        .collect();
    for dir in dirs {
        let pid_name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let trace = base.join(format!("dotnet-{pid_name}.nettrace"));
        for file in &wanted {
            let out = dir.join(file);
            if out.is_file() {
                continue;
            }
            let why = match helper {
                _ if !trace.is_file() => {
                    "no EventPipe trace was written (the process was killed before the runtime finished it, or tracing was off)".to_owned()
                }
                None => format!(
                    "the .NET helper is not installed; run: {}",
                    dla_probe::DOTNET_TOOLS_HINT
                ),
                Some((host, h)) => match run_alloc_helper(host, h, &trace, &out) {
                    Ok(()) => continue,
                    Err(e) => e,
                },
            };
            failed.push(format!("{pid_name}/{file}: {why}"));
        }
    }
    if let Ok(rd) = fs::read_dir(base) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("dotnet-") && name.ends_with(".nettrace") {
                let _ = fs::remove_file(e.path());
            }
        }
    }
    failed
}

/// What the role of a retention file says when its round record was lost to the kill.
pub const LOST_ROW_ROLE: &str = "written whole; its round record was lost to the kill";

/// Whether the file is a Python retention record that was written whole: it parses as JSON and
/// holds the marker and the walk.
fn whole_retention_file(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .is_some_and(|v| v.get("dla_pyretain").is_some() && v.get("walk").is_some())
}

/// Lists the capture files of one point after its process ended. `label_dir` is
/// `out/<label>`, `run_rel` the run-relative path of that directory. Directories of other
/// processes than `pid` are deleted when `pid` is known.
///
/// A heap dump or histogram is listed only when the agent's note names the file and has no
/// error: a process killed during `dumpHeap` leaves a truncated HPROF with no note. The flight
/// recording has no note (the JVM writes it at exit), so it is listed only when the process
/// ended by itself (`killed` false). The second value names the files left out.
/// `tools_dirs` are the tools directories the .NET helper is looked for in.
#[allow(clippy::too_many_arguments)]
pub fn gather(
    label_dir: &Path,
    run_rel: &str,
    label: &str,
    pid: Option<u32>,
    notes: &AgentNotes,
    x_default: Option<f64>,
    killed: bool,
    tools_dirs: &[PathBuf],
) -> (Vec<CaptureFile>, Vec<String>) {
    let base = label_dir.join(DIR);
    let mut out = Vec::new();
    let mut left_out = Vec::new();
    let dirs = prune(&base, pid);
    // .NET: the runtime wrote an EventPipe trace; the allocation capture is made from it now.
    let tools = dotnet_helper_from_env(tools_dirs).zip(dotnet_host());
    left_out.extend(convert_dotnet_alloc(
        &base,
        &dirs,
        notes,
        tools.as_ref().map(|(h, d)| (d.as_path(), h.as_path())),
    ));
    for dir in dirs {
        let pid_name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        let mut files: Vec<_> = rd.flatten().collect();
        files.sort_by_key(|e| e.file_name());
        for e in files {
            let name = e.file_name().to_string_lossy().into_owned();
            // The Python agent writes `<file>.tmp` and renames it: a process killed between the
            // two leaves the half file, which no reader lists and no size count sees.
            if is_agent_tmp(&name) {
                let _ = fs::remove_file(e.path());
                continue;
            }
            let Some((kind, seq, role)) = classify(&name) else {
                continue;
            };
            let Ok(md) = e.metadata() else { continue };
            if !md.is_file() || md.len() == 0 {
                // An empty file is the leftover of a failed capture.
                continue;
            }
            let note = notes.find(&name);
            let mut confirmed = match kind {
                CaptureKind::Heap | CaptureKind::Histogram | CaptureKind::Alloc => {
                    note.is_some_and(|(_, c)| c.error.is_none())
                }
                CaptureKind::Jfr => !killed,
                _ => true,
            };
            // The Python agent writes a retention file whole or not at all, and it takes the
            // walk before the rest of its last record. A process killed after the walk has the
            // file but not the row that names it: the file is listed when it parses and holds
            // the walk.
            let mut lost_row = false;
            if !confirmed
                && note.is_none()
                && killed
                && kind == CaptureKind::Heap
                && name.ends_with(".retain.json")
                && whole_retention_file(&e.path())
            {
                confirmed = true;
                lost_row = true;
            }
            if !confirmed {
                left_out.push(format!("{pid_name}/{name}"));
                continue;
            }
            out.push(CaptureFile {
                kind,
                path: format!("{run_rel}/{DIR}/{pid_name}/{name}"),
                label: label.to_owned(),
                seq,
                x: note.and_then(|(x, _)| x).or(x_default),
                role: Some(if lost_row {
                    format!("{role}; {LOST_ROW_ROLE}")
                } else {
                    note.and_then(|(_, c)| c.role.clone())
                        .unwrap_or_else(|| role.to_owned())
                }),
                bytes: md.len(),
                dump_bytes: note.and_then(|(_, c)| c.dump_bytes),
                ms: note.and_then(|(_, c)| c.ms),
                captured_at: rfc3339(md.modified().unwrap_or(std::time::UNIX_EPOCH)),
                sha256: sha256_file(&e.path()),
                pruned: false,
                x_work: if kind == CaptureKind::Heap {
                    let x = note.and_then(|(x, _)| x).or(x_default);
                    note.and_then(|(_, c)| x_work(c, x))
                } else {
                    None
                },
                dump_scale: if kind == CaptureKind::Heap {
                    note.and_then(|(_, c)| c.dump_scale)
                } else {
                    None
                },
                dump_only: kind == CaptureKind::Heap
                    && note.is_some_and(|(_, c)| c.dump_only == Some(true)),
            });
        }
    }
    (out, left_out)
}

/// The iterations a .NET command-mode heap dump had done when it froze the process: the
/// point's `x` times the share of `Main`'s allocated bytes done by then.
///
/// A new record (the agent stamped the start of `Main`, `main_start_bytes`, and was given the
/// calibration run's `Main` bytes, `cal_main_bytes`) counts the share as `(alloc_frozen -
/// main_start_bytes) / cal_main_bytes`: the base is `Main`'s own work in the calibration run
/// (its whole-run bytes less its own start bytes), and the start is this run's own stamp, so
/// neither the run's start-up nor the exit-time allocation after `Main` is counted twice. An
/// old record (without the two fields) keeps the old share, `(alloc_frozen - alloc_start) /
/// (alloc_cal - alloc_start)`, `alloc_start` being the bytes before the warm-up of the request.
/// `None` when a number is missing or out of range. One decimal.
pub(crate) fn x_work(c: &DumpCapture, x: Option<f64>) -> Option<f64> {
    let frozen = c.alloc_frozen?;
    let share = match (c.main_start_bytes, c.cal_main_bytes) {
        (Some(start), Some(base)) => {
            if base == 0 || frozen < start {
                return None;
            }
            (frozen - start) as f64 / base as f64
        }
        _ => {
            let (start, cal) = (c.alloc_start?, c.alloc_cal?);
            if cal <= start || frozen < start {
                return None;
            }
            (frozen - start) as f64 / (cal - start) as f64
        }
    };
    let w = x? * share;
    let w = (w * 10.0).round() / 10.0;
    (w.is_finite() && w > 0.0).then_some(w)
}

/// The `dla summarize` commands that read `files`, most useful first. `pointer` turns a
/// run-relative path into the path printed in the command.
pub fn summarize_commands(
    files: &[CaptureFile],
    pointer: &dyn Fn(&str) -> String,
    compact: bool,
) -> Vec<String> {
    // Group by the series the files belong to: one group per driver label; command mode
    // has one file set per point, so the labels are merged into one group.
    let command_mode = files.iter().all(|f| f.label.ends_with("-native"));
    let mut groups: Vec<(String, Vec<&CaptureFile>)> = Vec::new();
    for f in files {
        let key = if command_mode {
            "native".to_owned()
        } else {
            f.label.clone()
        };
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, v)) => v.push(f),
            None => groups.push((key, vec![f])),
        }
    }
    // Fresh keys first: the repeated series is the plateau control.
    groups.sort_by_key(|(k, _)| k.ends_with("repeated"));
    let order = |f: &&CaptureFile| (f.x.map_or(0, |x| x as u64), f.label.clone(), f.seq);
    let mut cmds = Vec::new();
    let mut push = |op: &str, kind: CaptureKind, tail: &[&str], group: &[&CaptureFile]| {
        let mut sel: Vec<&CaptureFile> = group
            .iter()
            .copied()
            .filter(|f| {
                // Python and .NET files have formats of their own: they are listed by their tail
                // only.
                let python = f
                    .path
                    .rsplit('/')
                    .next()
                    .is_some_and(|n| n.starts_with("py-") || n.starts_with("dotnet-"));
                f.kind == kind
                    && if tail.is_empty() {
                        !python
                    } else {
                        tail.iter().any(|t| f.path.ends_with(t))
                    }
            })
            .collect();
        sel.sort_by_key(order);
        if sel.is_empty() {
            return;
        }
        // The holder chains are taken once, at the last dump point of a process: a command-mode
        // series has one file per point, and the newest is the one the lines that grew show in.
        if tail == [".retain.json"] {
            sel = vec![sel[sel.len() - 1]];
        }
        if compact && kind == CaptureKind::Histogram && sel.len() > COMPACT_HISTOGRAMS {
            // First, last and evenly spaced files between.
            let n = sel.len();
            let keep: Vec<usize> = (0..COMPACT_HISTOGRAMS)
                .map(|i| i * (n - 1) / (COMPACT_HISTOGRAMS - 1))
                .collect();
            sel = keep.into_iter().map(|i| sel[i]).collect();
        }
        let paths: Vec<String> = sel.iter().map(|f| pointer(&f.path)).collect();
        cmds.push(format!("dla summarize {op} {}", paths.join(" ")));
    };
    // Driver mode: the dumps of one process are a series for heap-graph. Command mode: each
    // point is a process of its own, and three or more dumps, one per point, are a per-point
    // series over n (heap-graph reads the format of the files, so one command per format).
    for (_, g) in &groups {
        // Python: the holder chains of one process (one file per process).
        push("heap-graph", CaptureKind::Heap, &[".retain.json"], g);
        // .NET: the heap graphs of one process (driver) or of the points (command mode).
        if !command_mode
            || g.iter()
                .filter(|f| f.kind == CaptureKind::Heap && f.path.ends_with(".heap.json"))
                .count()
                >= PER_POINT_MIN
        {
            push("heap-graph", CaptureKind::Heap, &[".heap.json"], g);
        }
        if !command_mode {
            push("heap-graph", CaptureKind::Heap, &[], g);
            continue;
        }
        for tail in [".hprof", ".heapsnapshot"] {
            let files = g
                .iter()
                .filter(|f| f.kind == CaptureKind::Heap && f.path.ends_with(tail))
                .count();
            if files >= PER_POINT_MIN {
                push("heap-graph", CaptureKind::Heap, &[tail], g);
            }
        }
    }
    for (_, g) in &groups {
        push("type-histogram-diff", CaptureKind::Histogram, &[], g);
        // Python: object counts by type.
        push(
            "type-histogram-diff",
            CaptureKind::Histogram,
            &[".types.json"],
            g,
        );
        // .NET: the type tables of `dotnet-gcdump report`.
        push(
            "type-histogram-diff",
            CaptureKind::Histogram,
            &[".types.txt"],
            g,
        );
        // Node: the class histogram of the snapshots (several processes are fine here).
        push(
            "type-histogram-diff",
            CaptureKind::Heap,
            &[".heapsnapshot"],
            g,
        );
    }
    if let Some((_, g)) = groups.first() {
        push("alloc-stack-diff", CaptureKind::Jfr, &[], g);
        // Node: one command per series of sampling profiles.
        push("alloc-stack-diff", CaptureKind::Alloc, &[], g);
        // Python: tracemalloc stacks and memray's live-at-exit report are two formats.
        push("alloc-stack-diff", CaptureKind::Alloc, &[".alloc.json"], g);
        push("alloc-stack-diff", CaptureKind::Alloc, &[".memray.json"], g);
        // One command per file kind: each format has its own adapter, and `summarize`
        // refuses inputs of mixed formats.
        for tail in [
            "threads.json",
            "classloader-stats.txt",
            "nmt-diff.txt",
            "resources.json",
            ".nonheap.json",
            // Go: the goroutine dumps (growth by creation site) and the leak profiles.
            ".goroutine.txt",
            ".goroutineleak.txt",
        ] {
            push("non-heap", CaptureKind::NonHeap, &[tail], g);
        }
        // Valgrind: the vgdb answers are a heap-graph input, the XML an alloc-stack-diff
        // input. Heaptrack reports and its diff are two formats.
        push(
            "heap-graph",
            CaptureKind::Valgrind,
            &["vgdb-1-leak.txt", "vgdb-2-blocks.txt", "vgdb-3-who.txt"],
            g,
        );
        push(
            "alloc-stack-diff",
            CaptureKind::Valgrind,
            &["valgrind.xml"],
            g,
        );
        push(
            "alloc-stack-diff",
            CaptureKind::Heaptrack,
            &["heaptrack.txt"],
            g,
        );
        push(
            "alloc-stack-diff",
            CaptureKind::Heaptrack,
            &["heaptrack-diff.txt"],
            g,
        );
    }
    cmds
}

/// File name of the allocator shim's exit records, split out of a JVM process's dump.
pub const SHIM_DUMP: &str = "shim-dump.jsonl";

/// What [`split_shim_dump`] did for one point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShimSplit {
    /// The dump holds no record of a managed runtime (it is the shim's own, or empty):
    /// there is nothing to split.
    NotApplicable,
    /// The measured process's shim record was written to [`SHIM_DUMP`].
    Written,
    /// The dump has a managed runtime's records but no shim record with stacks for the
    /// measured process; nothing was written. `others` counts the shim records with stacks
    /// of other processes, which are never used instead.
    Missing {
        /// Shim records with stacks that belong to other processes.
        others: usize,
    },
}

/// Splits the allocator shim's exit record (with allocation stacks) of the measured process
/// out of `<label_dir>/dump.jsonl`, which also holds a managed runtime's records, into
/// `<label_dir>/shim-dump.jsonl`. The `shim-stack-groups` adapter refuses a dump whose head
/// carries the runtime's `types` rows, so it reads the split file.
///
/// The record is chosen by identity: the shim record of process `measured` (the process the
/// harness measured for this point, the same one whose shim figures the series carries),
/// never by size and never another process's. Without a shim record with stacks for that
/// process nothing is written and the file of an earlier run is removed. A dump of a native
/// harness (already the shim's own) is left alone.
///
/// The process's own last checkpoint (same pid) is kept with the record as
/// `"driver":{"x","live_bytes","live_blocks"}` (see [`driver_reading`]), so that
/// `dla summarize` can compare the exit view with what the process itself measured.
pub fn split_shim_dump(label_dir: &Path, measured: Option<u32>) -> ShimSplit {
    let file = label_dir.join(SHIM_DUMP);
    let _ = fs::remove_file(&file);
    let Ok(text) = fs::read_to_string(label_dir.join("dump.jsonl")) else {
        return ShimSplit::NotApplicable;
    };
    let mut mine: Vec<&str> = Vec::new();
    let mut others = 0;
    let mut managed = false;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("dla_harness").is_none() {
            continue;
        }
        let native = v
            .get("runtime")
            .and_then(|r| r.as_str())
            .is_some_and(|r| r.eq_ignore_ascii_case("native"));
        if !native {
            managed = true;
        } else if v.get("phase").and_then(|p| p.as_str()) == Some("exit")
            && v.get("raw_sites")
                .and_then(|r| r.as_object())
                .is_some_and(|o| !o.is_empty())
        {
            let pid = v.get("pid").and_then(serde_json::Value::as_u64);
            if pid.is_some() && pid == measured.map(u64::from) {
                mine.push(line);
            } else {
                others += 1;
            }
        }
    }
    if !managed {
        return ShimSplit::NotApplicable;
    }
    // A process writes one exit record; if it somehow wrote several, the last is its final one.
    let Some(last) = mine.last() else {
        return ShimSplit::Missing { others };
    };
    let record = measured
        .and_then(|pid| driver_reading(&text, pid))
        .and_then(|d| {
            let mut v: serde_json::Value = serde_json::from_str(last).ok()?;
            v["driver"] = d;
            Some(v.to_string())
        })
        .unwrap_or_else(|| (*last).to_owned());
    if fs::write(&file, format!("{record}\n")).is_err() {
        return ShimSplit::Missing { others };
    }
    ShimSplit::Written
}

/// The last checkpoint of process `pid` in `dump_text` that carries the driver's
/// `native.live_bytes`, as `{"x","live_bytes","live_blocks"}` (`live_blocks` only when the
/// checkpoint has it). `None` when the process wrote no such checkpoint (a command-mode capture
/// of the project's own process has none).
pub fn driver_reading(dump_text: &str, pid: u32) -> Option<serde_json::Value> {
    let mut best = None;
    for v in dump_text
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
    {
        let driver = v.get("dla_harness").is_some()
            && v.get("phase").and_then(|p| p.as_str()) == Some("checkpoint")
            && !v
                .get("runtime")
                .and_then(|r| r.as_str())
                .is_some_and(|r| r.eq_ignore_ascii_case("native"))
            && v.get("pid").and_then(serde_json::Value::as_u64) == Some(u64::from(pid));
        let live = v
            .get("values")
            .and_then(|m| m.get("native.live_bytes"))
            .and_then(serde_json::Value::as_u64);
        if let (true, Some(live), Some(x)) =
            (driver, live, v.get("x").and_then(serde_json::Value::as_u64))
        {
            let mut d = serde_json::json!({"x": x, "live_bytes": live});
            if let Some(b) = v
                .get("values")
                .and_then(|m| m.get("native.live_blocks"))
                .and_then(serde_json::Value::as_u64)
            {
                d["live_blocks"] = b.into();
            }
            best = Some(d);
        }
    }
    best
}

/// The units a Rust driver did in one process: the largest `x` of its own `checkpoint` records
/// in `dump_text` (the cumulative unit count; the driver lowers its step when the rounds would not
/// fit the time limit, so this can be less than `step` times the rounds). `None` when the dump
/// holds no such record.
pub fn driver_units(dump_text: &str) -> Option<u64> {
    checkpoint_units(dump_text, "rust")
}

/// The largest `x` of the `checkpoint` records the driver of `runtime` (`rust`, `go`) wrote in
/// `dump_text`: the units that process did. `None` when the dump holds no such record.
pub fn checkpoint_units(dump_text: &str, runtime: &str) -> Option<u64> {
    dump_text
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| {
            v.get("dla_harness").is_some()
                && v.get("runtime").and_then(|r| r.as_str()) == Some(runtime)
                && v.get("phase").and_then(|p| p.as_str()) == Some("checkpoint")
        })
        .filter_map(|v| v.get("x").and_then(serde_json::Value::as_u64))
        .max()
}

/// The `x` of an allocation-stack point of a Rust driver: the units the driver did when its
/// dump says (see [`driver_units`]), else the `expected` units (`step` times the rounds).
pub fn alloc_point_x(dump_text: &str, expected: u64) -> u64 {
    driver_units(dump_text).unwrap_or(expected)
}

/// Sets the `x` of the record in `<label_dir>/shim-dump.jsonl` (what the shim copied from
/// `DLA_ITER`). Returns whether the file was rewritten.
pub fn set_shim_x(label_dir: &Path, x: u64) -> bool {
    let file = label_dir.join(SHIM_DUMP);
    let Ok(text) = fs::read_to_string(&file) else {
        return false;
    };
    let mut out = String::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(mut v) = serde_json::from_str::<serde_json::Value>(line) else {
            return false;
        };
        v["x"] = x.into();
        out.push_str(&v.to_string());
        out.push('\n');
    }
    fs::write(&file, out).is_ok()
}

/// For a native-only dump (a command-mode harness whose measured process has the shim preloaded,
/// so the dump is the shim's own), copies the last exit record with stacks to
/// `<label_dir>/shim-dump.jsonl`, where the summarize commands of [`shim_dump_commands`] read it.
/// Returns whether a file was written; one that an earlier run left is removed first.
pub fn copy_native_shim_dump(label_dir: &Path) -> bool {
    let file = label_dir.join(SHIM_DUMP);
    let _ = fs::remove_file(&file);
    let Ok(text) = fs::read_to_string(label_dir.join("dump.jsonl")) else {
        return false;
    };
    let mut last: Option<&str> = None;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let native = v
            .get("runtime")
            .and_then(|r| r.as_str())
            .is_some_and(|r| r.eq_ignore_ascii_case("native"));
        if native
            && v.get("phase").and_then(|p| p.as_str()) == Some("exit")
            && v.get("raw_sites")
                .and_then(|r| r.as_object())
                .is_some_and(|o| !o.is_empty())
        {
            last = Some(line);
        }
    }
    last.is_some_and(|l| fs::write(&file, format!("{l}\n")).is_ok())
}

/// The `dla summarize type-histogram-diff` commands that read the shim records split out by
/// [`split_shim_dump`] into `<out_dir>/<label>/shim-dump.jsonl` (one per series: fresh
/// keys first, then the repeated control). A harness without a shim, or a native one whose
/// dump already is the shim's, has no such files and gets no command.
pub fn shim_dump_commands(
    out_dir: &Path,
    harness_id: &str,
    pointer: &dyn Fn(&str) -> String,
) -> Vec<String> {
    let Ok(rd) = fs::read_dir(out_dir) else {
        return Vec::new();
    };
    // (series suffix, point number, label)
    let mut found: Vec<(String, u64, String)> = Vec::new();
    for e in rd.flatten() {
        let label = e.file_name().to_string_lossy().into_owned();
        // A dump-only process of a short .NET point is no point of the series: whatever it left is not read as one.
        if is_dump_label(&label) || !e.path().join(SHIM_DUMP).is_file() {
            continue;
        }
        let rest = label.strip_prefix('p').unwrap_or(&label);
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let suffix = rest[digits.len()..].trim_start_matches('-').to_owned();
        found.push((suffix, digits.parse().unwrap_or(0), label));
    }
    found.sort_by(|a, b| {
        (a.0.ends_with("repeated"), &a.0, a.1, &a.2).cmp(&(
            b.0.ends_with("repeated"),
            &b.0,
            b.1,
            &b.2,
        ))
    });
    let mut cmds: Vec<String> = Vec::new();
    let mut i = 0;
    while i < found.len() {
        let j = found[i..]
            .iter()
            .position(|f| f.0 != found[i].0)
            .map_or(found.len(), |n| i + n);
        let paths: Vec<String> = found[i..j]
            .iter()
            .map(|f| {
                pointer(&format!(
                    "harness/{harness_id}/{}/{}/{SHIM_DUMP}",
                    super::OUT,
                    f.2
                ))
            })
            .collect();
        cmds.push(format!(
            "dla summarize type-histogram-diff {}",
            paths.join(" ")
        ));
        // The same stacks as allocation-stack evidence (a label such as L-HANDLE asks for
        // that kind); the first series only, to keep the list short.
        if cmds.len() == 1 {
            cmds.push(format!(
                "dla summarize alloc-stack-diff {}",
                paths.join(" ")
            ));
        }
        i = j;
    }
    cmds
}

/// Keeps the leading commands that fit `budget` bytes whole, and says how many were left
/// out (a cut command would be useless).
pub fn fit(commands: &[String], budget: usize) -> (Vec<String>, usize) {
    let mut used = 0;
    let mut out = Vec::new();
    for c in commands {
        if used + c.len() + 4 > budget {
            break;
        }
        used += c.len() + 4;
        out.push(c.clone());
    }
    let left = commands.len() - out.len();
    (out, left)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_socket_probe_is_false_where_sockets_work_and_leaves_no_file() {
        let count = || {
            std::fs::read_dir(std::env::temp_dir())
                .unwrap()
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(&format!("dla-socket-probe-{}-", std::process::id()))
                })
                .count()
        };
        assert!(!unix_sockets_blocked());
        assert_eq!(count(), 0);
    }

    #[test]
    fn the_dotnet_trace_directory_exists_before_the_process_starts() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("out/p1/capture");
        assert!(!dir.exists());
        let env = dotnet_eventpipe_env(&dir, Some(8));
        assert!(dir.is_dir());
        assert!(env.iter().any(
            |(k, v)| k == "DOTNET_EventPipeOutputPath" && v.ends_with("dotnet-{pid}.nettrace")
        ));
    }

    use super::*;

    fn file(kind: CaptureKind, label: &str, seq: u32, x: f64, path: &str) -> CaptureFile {
        CaptureFile {
            kind,
            path: path.to_owned(),
            label: label.to_owned(),
            seq,
            x: Some(x),
            role: None,
            bytes: 10,
            dump_bytes: None,
            ms: None,
            captured_at: "2026-01-01T00:00:00Z".to_owned(),
            sha256: None,
            pruned: false,
            x_work: None,
            dump_scale: None,
            dump_only: false,
        }
    }

    #[test]
    fn the_x_of_a_rust_alloc_point_is_what_the_driver_did_not_what_was_asked() {
        let full = "{\"dla_harness\":1,\"phase\":\"checkpoint\",\"runtime\":\"rust\",\"x\":440}\n{\"dla_harness\":1,\"phase\":\"checkpoint\",\"runtime\":\"rust\",\"x\":880}\n{\"dla_harness\":1,\"phase\":\"exit\",\"runtime\":\"native\",\"x\":1760}\n";
        // The shim's own record (x from DLA_ITER) is not the driver's.
        assert_eq!(alloc_point_x(full, 1760), 880);
        // Lowered step: 4 rounds of 440 asked, 1000 units done.
        let lowered = full.replace("880", "1000");
        assert_eq!(alloc_point_x(&lowered, 1760), 1000);
        assert_eq!(alloc_point_x("", 1760), 1760);
        let d = tempfile::tempdir().unwrap();
        fs::write(
            d.path().join(SHIM_DUMP),
            "{\"phase\":\"exit\",\"x\":1760}\n",
        )
        .unwrap();
        assert!(set_shim_x(d.path(), 1000));
        let t = fs::read_to_string(d.path().join(SHIM_DUMP)).unwrap();
        assert!(t.contains("\"x\":1000"), "{t}");
    }

    #[test]
    fn capture_set_parses_kinds_and_rejects_others() {
        let s: CaptureSet = "heap, histogram".parse().unwrap();
        assert!(s.heap && s.histogram && !s.jfr && !s.nonheap);
        assert_eq!(s.names(), ["heap", "histogram"]);
        let all: CaptureSet = "all".parse().unwrap();
        assert_eq!(all.names().len(), 5);
        let node: CaptureSet = "alloc,heap".parse().unwrap();
        assert!(node.alloc && node.heap && !node.jfr);
        assert_eq!(node.env_value(true), "heap,alloc");
        assert!("none".parse::<CaptureSet>().unwrap().is_empty());
        assert!("heap,bogus".parse::<CaptureSet>().is_err());
    }

    #[test]
    fn runtimes_keep_only_the_kinds_their_agent_writes() {
        let all: CaptureSet = "all".parse().unwrap();
        let jvm = all.intersect(&supported(Runtime::Jvm));
        assert_eq!(jvm.names(), ["heap", "histogram", "jfr", "nonheap"]);
        let node = all.intersect(&supported(Runtime::Node));
        assert_eq!(node.names(), ["heap", "nonheap", "alloc"]);
        let go = all.intersect(&supported(Runtime::Go));
        assert_eq!(go.names(), ["nonheap", "alloc"]);
        let py = all.intersect(&supported(Runtime::Python));
        assert_eq!(py.names(), ["heap", "histogram", "nonheap", "alloc"]);
        assert!(heap_is_holder_chains(Runtime::Python));
        assert!(!heap_is_holder_chains(Runtime::Node) && !heap_is_holder_chains(Runtime::Jvm));
        assert_eq!(stacks_capture(Runtime::Python), "alloc,heap");
        assert_eq!(stacks_capture(Runtime::Node), "alloc");
        assert!(all.intersect(&supported(Runtime::Rust)).is_empty());
    }

    #[test]
    fn go_file_names_classify() {
        let c = classify("go-3.heap.pb.gz").unwrap();
        assert_eq!((c.0, c.1), (CaptureKind::Alloc, 3));
        for name in [
            "go-2.goroutine.pb.gz",
            "go-2.goroutine.txt",
            "go-2.goroutineleak.txt",
        ] {
            let c = classify(name).unwrap();
            assert_eq!((c.0, c.1), (CaptureKind::NonHeap, 2), "{name}");
        }
        assert!(classify("go-x.heap.pb.gz").is_none());
        assert!(classify("go-1.heap.txt").is_none());
    }

    #[test]
    fn go_series_print_one_command_per_operation_and_format() {
        let f = |kind, k: u32, tail: &str| {
            file(
                kind,
                "p1-fresh",
                k,
                f64::from(k) * 100.0,
                &format!("p/capture/7/go-{k}.{tail}"),
            )
        };
        let mut files = Vec::new();
        for k in 1..=3 {
            files.push(f(CaptureKind::Alloc, k, "heap.pb.gz"));
            files.push(f(CaptureKind::NonHeap, k, "goroutine.pb.gz"));
            files.push(f(CaptureKind::NonHeap, k, "goroutine.txt"));
            files.push(f(CaptureKind::NonHeap, k, "goroutineleak.txt"));
        }
        let cmds = summarize_commands(&files, &|p| p.to_owned(), false);
        let heap = cmds
            .iter()
            .find(|c| c.contains("alloc-stack-diff"))
            .unwrap();
        assert!(heap.contains("go-1.heap.pb.gz") && heap.contains("go-3.heap.pb.gz"));
        // Goroutine dumps and leak profiles are separate commands (separate adapters), and
        // the protobuf goroutine profiles are not printed: they hold no creation site.
        let dumps = cmds
            .iter()
            .find(|c| c.ends_with("go-3.goroutine.txt"))
            .unwrap();
        assert!(dumps.starts_with("dla summarize non-heap "));
        assert!(!dumps.contains("leak"));
        let leaks = cmds
            .iter()
            .find(|c| c.ends_with("go-3.goroutineleak.txt"))
            .unwrap();
        assert!(!leaks.contains("go-1.goroutine.txt"));
        assert!(
            !cmds.iter().any(|c| c.contains("goroutine.pb.gz")),
            "{cmds:?}"
        );
    }

    #[test]
    fn node_file_names_classify() {
        let c = classify("heap-3.heapsnapshot").unwrap();
        assert_eq!((c.0, c.1), (CaptureKind::Heap, 3));
        let c = classify("alloc-2.heapprofile").unwrap();
        assert_eq!((c.0, c.1), (CaptureKind::Alloc, 2));
        assert_eq!(classify("resources.json").unwrap().0, CaptureKind::NonHeap);
        assert_eq!(classify("scripts.json").unwrap().0, CaptureKind::NonHeap);
        assert!(classify("alloc-x.heapprofile").is_none());
    }

    #[test]
    fn node_series_print_one_command_per_operation_and_format() {
        let snap = |k: u32, x: f64| {
            file(
                CaptureKind::Heap,
                "p1-fresh",
                k,
                x,
                &format!("p/capture/7/heap-{k}.heapsnapshot"),
            )
        };
        let mut files = vec![snap(1, 100.0), snap(2, 200.0), snap(3, 300.0)];
        files.push(file(
            CaptureKind::Alloc,
            "p1-fresh",
            1,
            100.0,
            "p/capture/7/alloc-1.heapprofile",
        ));
        files.push(file(
            CaptureKind::NonHeap,
            "p1-fresh",
            5,
            300.0,
            "p/capture/7/resources.json",
        ));
        files.push(file(
            CaptureKind::NonHeap,
            "p1-fresh",
            6,
            300.0,
            "p/capture/7/scripts.json",
        ));
        let cmds = summarize_commands(&files, &|p| p.to_owned(), false);
        let ops: Vec<&str> = cmds.iter().map(|c| c.split(' ').nth(2).unwrap()).collect();
        assert_eq!(
            ops,
            [
                "heap-graph",
                "type-histogram-diff",
                "alloc-stack-diff",
                "non-heap"
            ],
            "{cmds:?}"
        );
        assert!(cmds[0].ends_with(
            "heap-1.heapsnapshot p/capture/7/heap-2.heapsnapshot p/capture/7/heap-3.heapsnapshot"
        ));
        assert!(cmds[3].ends_with("resources.json"), "{cmds:?}");
        assert!(!cmds.iter().any(|c| c.contains("scripts.json")));
        // Snapshots of separate processes (command mode): a per-point series for heap-graph.
        let cmd_files: Vec<CaptureFile> = [1, 2, 3]
            .iter()
            .map(|k| {
                file(
                    CaptureKind::Heap,
                    &format!("p{k}-native"),
                    1,
                    f64::from(*k) * 100.0,
                    &format!("p{k}/capture/{k}/heap-1.heapsnapshot"),
                )
            })
            .collect();
        let cmds = summarize_commands(&cmd_files, &|p| p.to_owned(), false);
        assert_eq!(cmds.len(), 2, "{cmds:?}");
        assert!(cmds[0].starts_with("dla summarize heap-graph "));
        assert!(cmds[1].starts_with("dla summarize type-histogram-diff "));
    }

    #[test]
    fn env_value_keeps_heavy_kinds_for_selected_points_only() {
        let all: CaptureSet = "heap,histogram,jfr,nonheap".parse().unwrap();
        assert_eq!(all.env_value(true), "histogram,heap,jfr,nonheap");
        assert_eq!(all.env_value(false), "histogram");
    }

    #[test]
    fn point_selection_covers_warmup_end_middle_and_last() {
        assert_eq!(
            select_points(9, 1, 4).into_iter().collect::<Vec<_>>(),
            [1, 4, 6, 9]
        );
        assert_eq!(select_points(3, 1, 4).len(), 3);
        assert_eq!(
            select_points(9, 1, 3).into_iter().collect::<Vec<_>>(),
            [1, 5, 9]
        );
        assert!(select_points(0, 1, 3).is_empty());
        assert_eq!(select_points(9, 20, 3).into_iter().collect::<Vec<_>>(), [9]);
    }

    #[test]
    fn file_names_classify() {
        assert_eq!(classify("heap-3.hprof").unwrap().0, CaptureKind::Heap);
        assert_eq!(classify("heap-3.hprof").unwrap().1, 3);
        assert_eq!(
            classify("histogram-12.txt").unwrap().0,
            CaptureKind::Histogram
        );
        assert_eq!(classify("recording.jfr").unwrap().0, CaptureKind::Jfr);
        assert_eq!(classify("nmt-diff.txt").unwrap().0, CaptureKind::NonHeap);
        assert!(classify("heap-x.hprof").is_none());
        assert!(classify("notes.md").is_none());
    }

    #[test]
    fn time_formats_as_utc() {
        use std::time::{Duration, UNIX_EPOCH};
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            "2023-11-14T22:13:20Z"
        );
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(1_709_164_800)),
            "2024-02-29T00:00:00Z"
        );
    }

    #[test]
    fn gather_lists_the_measured_process_and_drops_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let label_dir = dir.path().join("p1-fresh");
        for (pid, name, size) in [
            ("100", "heap-1.hprof", 5),
            ("100", "histogram-1.txt", 7),
            ("100", "heap-2.hprof", 9),
            ("100", "recording.jfr", 4),
            ("100", "empty.jfr", 0),
            ("200", "heap-1.hprof", 5),
        ] {
            let d = label_dir.join(DIR).join(pid);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join(name), vec![b'x'; size]).unwrap();
        }
        let note = |kind: &str, file: &str, error: Option<&str>| DumpCapture {
            kind: Some(kind.into()),
            file: Some(file.into()),
            role: None,
            bytes: Some(5),
            dump_bytes: None,
            ms: Some(42),
            error: error.map(str::to_owned),
            ..DumpCapture::default()
        };
        let notes = AgentNotes {
            records: vec![(
                Some(2000.0),
                vec![
                    note("heap", "heap-1.hprof", None),
                    note("histogram", "histogram-1.txt", None),
                    // The dump failed part way: the file is incomplete.
                    note("heap", "heap-2.hprof", Some("IOException")),
                ],
            )],
        };
        let args = |killed| {
            gather(
                &label_dir,
                "harness/H1/out/p1-fresh",
                "p1-fresh",
                Some(100),
                &notes,
                None,
                killed,
                &[],
            )
        };
        // A killed process: the flight recording and the dump with an error note stay out,
        // and so does a dump without any note.
        fs::write(label_dir.join(DIR).join("100").join("heap-3.hprof"), b"cut").unwrap();
        let (files, left_out) = args(true);
        assert_eq!(files.len(), 2, "{files:?}");
        assert!(files.iter().all(|f| f.kind != CaptureKind::Jfr));
        assert_eq!(left_out.len(), 3, "{left_out:?}");
        assert!(left_out.iter().any(|l| l.ends_with("heap-3.hprof")));
        assert!(left_out.iter().any(|l| l.ends_with("heap-2.hprof")));
        // A process that ended by itself keeps its recording.
        let (files, left_out) = args(false);
        assert_eq!(files.len(), 3);
        assert_eq!(left_out.len(), 2);
        let heap = files.iter().find(|f| f.kind == CaptureKind::Heap).unwrap();
        assert_eq!(
            heap.path,
            "harness/H1/out/p1-fresh/capture/100/heap-1.hprof"
        );
        assert_eq!((heap.ms, heap.x, heap.bytes), (Some(42), Some(2000.0), 5));
        assert!(!label_dir.join(DIR).join("200").exists());
    }

    #[test]
    fn gather_places_a_dotnet_heap_dump_by_the_work_done_when_it_froze() {
        let dir = tempfile::tempdir().unwrap();
        let label_dir = dir.path().join("p6-native");
        let d = label_dir.join(DIR).join("100");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("dotnet-1.heap.json"), b"{}").unwrap();
        let note = |frozen, start, cal| DumpCapture {
            kind: Some("heap".into()),
            file: Some("dotnet-1.heap.json".into()),
            bytes: Some(2),
            alloc_frozen: frozen,
            alloc_start: start,
            alloc_cal: cal,
            ..DumpCapture::default()
        };
        let x_work = |n: DumpCapture, x: Option<f64>| {
            let notes = AgentNotes {
                records: vec![(x, vec![n])],
            };
            let (files, _) = gather(
                &label_dir,
                "harness/H1/out/p6-native",
                "p6-native",
                Some(100),
                &notes,
                None,
                false,
                &[],
            );
            assert_eq!(files.len(), 1, "{files:?}");
            files[0].x_work
        };
        // n * (frozen - start) / (cal - start), one decimal: 5340 * 4 / 6 = 3560.
        let x = Some(5340.0);
        assert_eq!(
            x_work(note(Some(4_500_000), Some(500_000), Some(6_500_000)), x),
            Some(3560.0)
        );
        // 1000 * 1 / 3 = 333.33..: one decimal.
        assert_eq!(
            x_work(note(Some(2_000), Some(1_000), Some(4_000)), Some(1000.0)),
            Some(333.3)
        );
        // A number missing, or out of range, or the file without an x: no x_work.
        assert_eq!(x_work(note(None, Some(1), Some(10)), x), None);
        assert_eq!(x_work(note(Some(5), None, Some(10)), x), None);
        assert_eq!(x_work(note(Some(5), Some(1), None), x), None);
        assert_eq!(x_work(note(Some(5), Some(10), Some(10)), x), None);
        assert_eq!(x_work(note(Some(5), Some(10), Some(8)), x), None);
        assert_eq!(x_work(note(Some(4), Some(5), Some(10)), x), None);
        assert_eq!(x_work(note(Some(5), Some(5), Some(10)), x), None);
        assert_eq!(x_work(note(Some(8), Some(1), Some(10)), None), None);
    }

    /// The `x_work` of one heap note read by `gather`, and the file it made.
    fn heap_file_of(note: DumpCapture, x: Option<f64>) -> CaptureFile {
        let dir = tempfile::tempdir().unwrap();
        let label_dir = dir.path().join("p1-dump-native");
        let d = label_dir.join(DIR).join("100");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("dotnet-1.heap.json"), b"{}").unwrap();
        let notes = AgentNotes {
            records: vec![(x, vec![note])],
        };
        let (mut files, _) = gather(
            &label_dir,
            "harness/H1/out/p1-dump-native",
            "p1-dump-native",
            Some(100),
            &notes,
            None,
            false,
            &[],
        );
        assert_eq!(files.len(), 1, "{files:?}");
        files.remove(0)
    }

    #[test]
    fn four_dump_only_heap_files_and_four_measured_alloc_files_give_one_heap_graph_command_in_x_order()
     {
        let dump = |k: u32, x: f64, seq: u32| {
            let mut f = file(
                CaptureKind::Heap,
                &dump_label(k),
                seq,
                x,
                &format!(
                    "harness/H1/out/{}/capture/1/dotnet-1.heap.json",
                    dump_label(k)
                ),
            );
            f.dump_scale = Some(4);
            f.dump_only = true;
            f
        };
        let alloc = |k: u32, x: f64| {
            file(
                CaptureKind::Alloc,
                &format!("p{k}-native"),
                1,
                x,
                &format!("harness/H1/out/p{k}-native/capture/1/dotnet-1.alloc.json"),
            )
        };
        // Listed out of order: the command reads the dumps by x, the dump-only n (4 times the point's).
        let files = vec![
            dump(9, 32040.0, 1),
            alloc(1, 890.0),
            dump(1, 3560.0, 1),
            alloc(4, 3560.0),
            dump(6, 21360.0, 1),
            alloc(6, 5340.0),
            dump(4, 14240.0, 1),
            alloc(9, 8010.0),
        ];
        let cmds = summarize_commands(&files, &|p| p.to_owned(), false);
        let graphs: Vec<&String> = cmds
            .iter()
            .filter(|c| c.starts_with("dla summarize heap-graph"))
            .collect();
        assert_eq!(graphs.len(), 1, "{cmds:?}");
        let paths: Vec<&str> = graphs[0]
            .strip_prefix("dla summarize heap-graph ")
            .unwrap()
            .split(' ')
            .collect();
        assert_eq!(
            paths,
            [1, 4, 6, 9]
                .map(|k| format!(
                    "harness/H1/out/{}/capture/1/dotnet-1.heap.json",
                    dump_label(k)
                ))
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
        // The labels are heap-unique and command-mode ones (`-native`), so no group per label is made.
        assert!(files.iter().all(|f| f.label.ends_with("-native")));
        assert!(
            !cmds
                .iter()
                .any(|c| c.contains("p1-native/capture") && c.contains("heap-graph"))
        );
    }

    #[test]
    fn a_dump_only_directory_is_no_point_for_the_shim_dump_commands() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        for label in ["p1-native", "p2-native", "p1-dump-native", "p4-dump-native"] {
            fs::create_dir_all(out.join(label)).unwrap();
            fs::write(out.join(label).join(SHIM_DUMP), b"{}\n").unwrap();
        }
        assert!(is_dump_label("p4-dump-native") && !is_dump_label("p4-native"));
        let cmds = shim_dump_commands(out, "H1", &|p| p.to_owned());
        assert!(!cmds.is_empty(), "the measured points are listed");
        assert!(cmds.iter().all(|c| !c.contains("dump-native")), "{cmds:?}");
        assert!(
            cmds[0].contains("p1-native") && cmds[0].contains("p2-native"),
            "{cmds:?}"
        );
    }

    #[test]
    fn x_work_counts_a_new_record_from_its_own_main_start_against_the_calibrations_main_bytes() {
        let heap = |frozen, start, cal_main, alloc_start, alloc_cal| DumpCapture {
            kind: Some("heap".into()),
            file: Some("dotnet-1.heap.json".into()),
            bytes: Some(2),
            alloc_frozen: frozen,
            main_start_bytes: start,
            cal_main_bytes: cal_main,
            alloc_start,
            alloc_cal,
            ..DumpCapture::default()
        };
        // New: n * (frozen - main_start) / cal_main_bytes. Frozen 1.25 MB after the stamp of a
        // 2.5 MB Main: half of 4000.
        let new = heap(
            Some(1_900_000),
            Some(650_000),
            Some(2_500_000),
            Some(10),
            Some(3_300_000),
        );
        assert_eq!(heap_file_of(new, Some(4000.0)).x_work, Some(2000.0));
        // The start before the warm-up (alloc_start) and the whole-run bytes (alloc_cal) of the old record are not used
        // when the two new fields are there: they would give 4000 * 1_899_990 / 3_299_990 = 2303.0.
        let old = heap(Some(1_900_000), None, None, Some(10), Some(3_300_000));
        assert_eq!(heap_file_of(old, Some(4000.0)).x_work, Some(2303.0));
        // One of the two new fields alone is an old record.
        let half = heap(
            Some(1_900_000),
            Some(650_000),
            None,
            Some(10),
            Some(3_300_000),
        );
        assert_eq!(heap_file_of(half, Some(4000.0)).x_work, Some(2303.0));
        // Frozen before the stamp, or an empty base: no x_work.
        let before = heap(Some(600_000), Some(650_000), Some(2_500_000), None, None);
        assert_eq!(heap_file_of(before, Some(4000.0)).x_work, None);
        let empty = heap(Some(900_000), Some(650_000), Some(0), None, None);
        assert_eq!(heap_file_of(empty, Some(4000.0)).x_work, None);
    }

    #[test]
    fn a_dump_only_note_makes_a_file_with_the_scale_and_the_flag_and_an_old_note_has_neither() {
        let note = |scale, only| DumpCapture {
            kind: Some("heap".into()),
            file: Some("dotnet-1.heap.json".into()),
            bytes: Some(2),
            dump_scale: scale,
            dump_only: only,
            ..DumpCapture::default()
        };
        let f = heap_file_of(note(Some(4), Some(true)), Some(3560.0));
        assert_eq!(
            (f.dump_scale, f.dump_only, f.x),
            (Some(4), true, Some(3560.0))
        );
        let f = heap_file_of(note(None, None), Some(890.0));
        assert_eq!((f.dump_scale, f.dump_only), (None, false));
        // A reader of an old captures.json: the fields are absent and read as unset.
        let old: CaptureFile = serde_json::from_value(serde_json::json!({
            "kind": "heap", "path": "p", "label": "p1-native", "seq": 1, "bytes": 1,
            "captured_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
        assert_eq!((old.dump_scale, old.dump_only), (None, false));
        assert!(
            !serde_json::to_string(&old).unwrap().contains("dump_"),
            "unset fields are left out"
        );
    }

    #[test]
    fn gather_removes_the_half_file_a_killed_python_agent_left() {
        let dir = tempfile::tempdir().unwrap();
        let label_dir = dir.path().join("p1-fresh");
        let pid_dir = label_dir.join(DIR).join("100");
        fs::create_dir_all(&pid_dir).unwrap();
        fs::write(pid_dir.join("py-3.retain.json.tmp"), b"{\"half").unwrap();
        fs::write(pid_dir.join("py-3.alloc.json"), b"{}").unwrap();
        let notes = AgentNotes { records: vec![] };
        let (files, _) = gather(
            &label_dir,
            "h/out/p1-fresh",
            "p1-fresh",
            Some(100),
            &notes,
            None,
            true,
            &[],
        );
        assert!(files.iter().all(|f| !f.path.ends_with(".tmp")), "{files:?}");
        assert!(!pid_dir.join("py-3.retain.json.tmp").exists());
        // The finished file next to it stays.
        assert!(pid_dir.join("py-3.alloc.json").exists());
    }

    #[test]
    fn commands_group_driver_files_by_label_and_fit_a_budget() {
        let mut files = Vec::new();
        for i in 1..=3 {
            files.push(file(
                CaptureKind::Heap,
                "p1-fresh",
                i,
                f64::from(i) * 100.0,
                &format!("h/p1-fresh/capture/9/heap-{i}.hprof"),
            ));
            files.push(file(
                CaptureKind::Histogram,
                "p1-fresh",
                i,
                f64::from(i) * 100.0,
                &format!("h/p1-fresh/capture/9/histogram-{i}.txt"),
            ));
        }
        files.push(file(
            CaptureKind::Jfr,
            "p1-fresh",
            1,
            300.0,
            "h/p1-fresh/capture/9/recording.jfr",
        ));
        files.push(file(
            CaptureKind::NonHeap,
            "p1-fresh",
            1,
            300.0,
            "h/p1-fresh/capture/9/threads.json",
        ));
        files.push(file(
            CaptureKind::NonHeap,
            "p1-fresh",
            2,
            300.0,
            "h/p1-fresh/capture/9/nmt-summary.txt",
        ));
        let cmds = summarize_commands(&files, &|p| format!(".dla/r/{p}"), false);
        assert_eq!(cmds.len(), 4);
        assert_eq!(
            cmds[0],
            "dla summarize heap-graph .dla/r/h/p1-fresh/capture/9/heap-1.hprof .dla/r/h/p1-fresh/capture/9/heap-2.hprof .dla/r/h/p1-fresh/capture/9/heap-3.hprof"
        );
        assert!(cmds[1].starts_with("dla summarize type-histogram-diff"));
        assert!(cmds[3].starts_with("dla summarize non-heap") && cmds[3].contains("threads.json"));
        assert!(!cmds[3].contains("nmt-summary"));
        let (kept, left) = fit(&cmds, cmds[0].len() + cmds[1].len() + 10);
        assert_eq!((kept.len(), left), (2, 2));
        let (none, all) = fit(&cmds, 10);
        assert_eq!((none.len(), all), (0, 4));
    }

    #[test]
    fn shim_records_of_a_jvm_dump_are_split_out_for_the_command() {
        let d = std::env::temp_dir().join(format!("dla-shimdump-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        for k in [1u32, 10, 2] {
            let dir = d.join(format!("p{k}-native"));
            fs::create_dir_all(&dir).unwrap();
            let text = concat!(
                r#"{"dla_harness":1,"phase":"exit","runtime":"jvm","pid":7,"types":[{"name":"A"}]}"#,
                "\n",
                r#"{"dla_harness":1,"phase":"exit","runtime":"native","pid":7,"raw_sites":{"0x1":{"bytes":8}}}"#,
                "\n"
            );
            fs::write(dir.join("dump.jsonl"), text).unwrap();
        }
        // A native-only dump gets no split file.
        let nat = d.join("p3-native");
        fs::create_dir_all(&nat).unwrap();
        fs::write(
            nat.join("dump.jsonl"),
            r#"{"dla_harness":1,"phase":"exit","runtime":"native","raw_sites":{"0x1":{"bytes":8}}}"#,
        )
        .unwrap();
        for k in [1u32, 10, 2] {
            let dir = d.join(format!("p{k}-native"));
            assert_eq!(split_shim_dump(&dir, Some(7)), ShimSplit::Written);
        }
        assert_eq!(split_shim_dump(&nat, None), ShimSplit::NotApplicable);
        let cmds = shim_dump_commands(&d, "H1", &|p| format!("r/{p}"));
        assert_eq!(cmds.len(), 2, "{cmds:?}");
        assert!(
            cmds[1].starts_with(
                "dla summarize alloc-stack-diff r/harness/H1/out/p1-native/shim-dump.jsonl"
            ),
            "{cmds:?}"
        );
        let c = &cmds[0];
        assert!(
            c.starts_with(
                "dla summarize type-histogram-diff r/harness/H1/out/p1-native/shim-dump.jsonl"
            ),
            "{c}"
        );
        assert!(
            c.find("p2-native").unwrap() < c.find("p10-native").unwrap(),
            "{c}"
        );
        assert!(!c.contains("p3-native"), "{c}");
        let split = fs::read_to_string(d.join("p1-native").join(SHIM_DUMP)).unwrap();
        assert_eq!(split.lines().count(), 1);
        assert!(!split.contains("\"types\""));
        let _ = fs::remove_dir_all(&d);
    }

    /// A command of two JVMs (the project's tests, then the program) with the shim preloaded:
    /// each writes a shim exit record, and the test JVM's is the larger one.
    fn two_process_dump(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        let text = concat!(
            r#"{"dla_harness":1,"phase":"exit","runtime":"jvm","pid":10,"argv":["java","T"],"types":[{"name":"A"}]}"#,
            "\n",
            r#"{"dla_harness":1,"phase":"exit","runtime":"native","pid":10,"argv":["java","T"],"raw_sites":{"0x1":{"live_bytes":90000000}}}"#,
            "\n",
            r#"{"dla_harness":1,"phase":"exit","runtime":"jvm","pid":20,"argv":["java","Main","500"],"types":[{"name":"A"}]}"#,
            "\n",
            r#"{"dla_harness":1,"phase":"exit","runtime":"native","pid":20,"argv":["java","Main","500"],"raw_sites":{"0x2":{"live_bytes":10}}}"#,
            "\n"
        );
        fs::write(dir.join("dump.jsonl"), text).unwrap();
    }

    #[test]
    fn the_split_keeps_the_measured_process_record_not_the_larger_one() {
        let d = std::env::temp_dir().join(format!("dla-shimpid-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        two_process_dump(&d);
        assert_eq!(split_shim_dump(&d, Some(20)), ShimSplit::Written);
        let split = fs::read_to_string(d.join(SHIM_DUMP)).unwrap();
        assert_eq!(split.lines().count(), 1, "{split}");
        assert!(
            split.contains("\"pid\":20") && split.contains("Main"),
            "{split}"
        );
        assert!(!split.contains("90000000"), "{split}");
        // Identity, not position: the first process's record when that one is measured.
        assert_eq!(split_shim_dump(&d, Some(10)), ShimSplit::Written);
        let split = fs::read_to_string(d.join(SHIM_DUMP)).unwrap();
        assert!(
            split.contains("\"pid\":10") && !split.contains("Main"),
            "{split}"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_measured_process_without_a_shim_record_gets_no_file_and_never_another_one() {
        let d = std::env::temp_dir().join(format!("dla-shimnone-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        two_process_dump(&d);
        fs::write(d.join(SHIM_DUMP), "stale\n").unwrap();
        // The measured process (pid 30) wrote none; the two others did.
        assert_eq!(
            split_shim_dump(&d, Some(30)),
            ShimSplit::Missing { others: 2 }
        );
        assert!(!d.join(SHIM_DUMP).exists(), "an earlier file must not stay");
        assert_eq!(split_shim_dump(&d, None), ShimSplit::Missing { others: 2 });
        assert!(!d.join(SHIM_DUMP).exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn compact_commands_list_four_histograms() {
        let files: Vec<_> = (1..=9u32)
            .map(|i| {
                file(
                    CaptureKind::Histogram,
                    "p1-fresh",
                    i,
                    f64::from(i),
                    &format!("h/histogram-{i}.txt"),
                )
            })
            .collect();
        let full = summarize_commands(&files, &|p| p.to_owned(), false);
        let short = summarize_commands(&files, &|p| p.to_owned(), true);
        assert_eq!(full[0].matches(".txt").count(), 9);
        assert_eq!(short[0].matches(".txt").count(), 4);
        assert!(short[0].contains("histogram-1.txt") && short[0].contains("histogram-9.txt"));
    }

    #[test]
    fn command_mode_files_of_many_points_form_one_group() {
        let files: Vec<_> = [(1u32, 1000.0), (5, 5000.0), (9, 9000.0)]
            .iter()
            .map(|(k, x)| {
                file(
                    CaptureKind::Histogram,
                    &format!("p{k}-native"),
                    1,
                    *x,
                    &format!("h/p{k}-native/capture/1/histogram-1.txt"),
                )
            })
            .collect();
        let cmds = summarize_commands(&files, &|p| p.to_owned(), false);
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].find("p1-native").unwrap() < cmds[0].find("p9-native").unwrap());
    }

    #[test]
    fn command_mode_heap_dumps_get_heap_graph_from_three_points() {
        let dumps = |ks: &[u32], ext: &str| -> Vec<CaptureFile> {
            ks.iter()
                .map(|k| {
                    file(
                        CaptureKind::Heap,
                        &format!("p{k}-native"),
                        1,
                        f64::from(*k) * 1000.0,
                        &format!("h/p{k}-native/capture/1/heap-1.{ext}"),
                    )
                })
                .collect()
        };
        // Two points are no series.
        assert!(summarize_commands(&dumps(&[1, 5], "hprof"), &|p| p.to_owned(), false).is_empty());
        // Three or more: one heap-graph command, points in n order.
        let cmds = summarize_commands(&dumps(&[9, 1, 5], "hprof"), &|p| p.to_owned(), false);
        assert_eq!(cmds.len(), 1, "{cmds:#?}");
        assert!(cmds[0].starts_with("dla summarize heap-graph h/p1-native/"));
        assert!(cmds[0].find("p1-native").unwrap() < cmds[0].find("p5-native").unwrap());
        assert!(cmds[0].find("p5-native").unwrap() < cmds[0].find("p9-native").unwrap());
        // Node snapshots: heap-graph plus the class histogram diff, one format per command.
        let cmds = summarize_commands(&dumps(&[1, 5, 9], "heapsnapshot"), &|p| p.to_owned(), false);
        assert_eq!(cmds.len(), 2, "{cmds:#?}");
        assert!(cmds[0].starts_with("dla summarize heap-graph "));
        assert!(cmds[1].starts_with("dla summarize type-histogram-diff "));
        // Mixed formats never share a command.
        let mut mixed = dumps(&[1, 5, 9], "hprof");
        mixed.extend(dumps(&[2, 6, 10], "heapsnapshot"));
        let cmds = summarize_commands(&mixed, &|p| p.to_owned(), false);
        let graphs: Vec<_> = cmds.iter().filter(|c| c.contains("heap-graph")).collect();
        assert_eq!(graphs.len(), 2);
        assert!(
            graphs.iter().all(
                |c| c.matches(".hprof").count() == 0 || c.matches(".heapsnapshot").count() == 0
            )
        );
    }

    #[test]
    fn tool_files_get_one_command_per_op_and_format() {
        let mut files = Vec::new();
        for (k, x) in [(1u32, 1000.0), (5, 5000.0), (9, 9000.0)] {
            let l = format!("p{k}-native");
            for (kind, seq, name) in [
                (CaptureKind::Valgrind, 1, "valgrind.xml"),
                (CaptureKind::Valgrind, 2, "vgdb-1-leak.txt"),
                (CaptureKind::Valgrind, 3, "vgdb-2-blocks.txt"),
                (CaptureKind::Valgrind, 4, "vgdb-3-who.txt"),
                (CaptureKind::Heaptrack, 1, "heaptrack.txt"),
            ] {
                files.push(file(kind, &l, seq, x, &format!("h/{l}/{name}")));
            }
        }
        files.push(file(
            CaptureKind::Heaptrack,
            "p9-native",
            2,
            9000.0,
            "h/p9-native/heaptrack-diff.txt",
        ));
        let cmds = summarize_commands(&files, &|p| p.to_owned(), false);
        assert_eq!(cmds.len(), 4, "{cmds:#?}");
        // vgdb answers: heap-graph, points in order, three files each, no XML.
        assert!(cmds[0].starts_with("dla summarize heap-graph h/p1-native/vgdb-1-leak.txt"));
        assert_eq!(cmds[0].matches("vgdb-").count(), 9);
        assert!(!cmds[0].contains(".xml") && !cmds[0].contains("heaptrack"));
        // XML: alloc-stack-diff.
        assert!(cmds[1].starts_with("dla summarize alloc-stack-diff h/p1-native/valgrind.xml"));
        assert_eq!(cmds[1].matches("valgrind.xml").count(), 3);
        // heaptrack reports and the diff are separate commands.
        assert_eq!(cmds[2].matches("heaptrack.txt").count(), 3);
        assert!(!cmds[2].contains("heaptrack-diff"));
        assert_eq!(
            cmds[3],
            "dla summarize alloc-stack-diff h/p9-native/heaptrack-diff.txt"
        );
    }

    #[test]
    fn vgdb_files_classify_as_valgrind_answers() {
        for (name, seq) in [
            ("vgdb-1-leak.txt", 2),
            ("vgdb-2-blocks.txt", 3),
            ("vgdb-3-who.txt", 4),
        ] {
            let (kind, s, _) = classify(name).unwrap();
            assert_eq!((kind, s), (CaptureKind::Valgrind, seq));
        }
    }
    #[test]
    fn the_shim_record_keeps_the_last_checkpoint_of_the_same_process() {
        let d = std::env::temp_dir().join(format!("dla-shimdriver-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let text = concat!(
            r#"{"dla_harness":1,"phase":"checkpoint","runtime":"rust","pid":7,"x":10,"values":{"native.live_bytes":100,"native.live_blocks":3}}"#,
            "\n",
            r#"{"dla_harness":1,"phase":"checkpoint","runtime":"rust","pid":7,"x":20,"values":{"native.live_bytes":900,"native.live_blocks":4}}"#,
            "\n",
            r#"{"dla_harness":1,"phase":"checkpoint","runtime":"rust","pid":8,"x":30,"values":{"native.live_bytes":5,"native.live_blocks":1}}"#,
            "\n",
            r#"{"dla_harness":1,"phase":"exit","runtime":"native","pid":7,"x":20,"raw_sites":{"0x1":{"bytes":8}}}"#,
            "\n"
        );
        fs::write(d.join("dump.jsonl"), text).unwrap();
        assert_eq!(split_shim_dump(&d, Some(7)), ShimSplit::Written);
        let v: serde_json::Value =
            serde_json::from_str(fs::read_to_string(d.join(SHIM_DUMP)).unwrap().trim()).unwrap();
        assert_eq!(v["driver"]["x"], 20);
        assert_eq!(v["driver"]["live_bytes"], 900);
        assert_eq!(v["driver"]["live_blocks"], 4);
        // A process with no checkpoint of its own gets no driver reading.
        assert!(driver_reading(text, 99).is_none());
        let _ = fs::remove_dir_all(&d);
    }

    fn dotnet_file(kind: CaptureKind, seq: u32, name: &str) -> CaptureFile {
        let mut f = file(
            kind,
            "p1-fresh",
            seq,
            seq as f64 * 100.0,
            &format!("p/capture/7/{name}"),
        );
        f.dump_bytes = None;
        f
    }

    #[test]
    fn dotnet_file_names_classify() {
        let c = classify("dotnet-2.types.txt").unwrap();
        assert_eq!((c.0, c.1), (CaptureKind::Histogram, 2));
        let c = classify("dotnet-3.heap.json").unwrap();
        assert_eq!((c.0, c.1), (CaptureKind::Heap, 3));
        let c = classify("dotnet-4.alloc.json").unwrap();
        assert_eq!((c.0, c.1), (CaptureKind::Alloc, 4));
        assert!(classify("dotnet-x.heap.json").is_none());
        assert!(classify("dotnet-7.nettrace").is_none());
        assert!(is_agent_tmp("dotnet-1.heap.json.tmp"));
        assert!(is_agent_tmp("dotnet-1.types.txt.tmp"));
        assert!(is_agent_tmp("dotnet-1.dmp.tmp"));
        assert!(is_agent_tmp("dotnet-1.tmp.gcdump"));
        assert!(!is_agent_tmp("dotnet-1.heap.json"));
    }

    #[test]
    fn dotnet_supports_heap_histogram_and_alloc() {
        let s = supported(Runtime::Dotnet);
        assert!(s.heap && s.histogram && s.alloc && !s.jfr && !s.nonheap);
    }

    #[test]
    fn dotnet_series_print_one_command_per_format() {
        let files = vec![
            dotnet_file(CaptureKind::Heap, 1, "dotnet-1.heap.json"),
            dotnet_file(CaptureKind::Heap, 2, "dotnet-2.heap.json"),
            dotnet_file(CaptureKind::Histogram, 1, "dotnet-1.types.txt"),
            dotnet_file(CaptureKind::Histogram, 2, "dotnet-2.types.txt"),
            dotnet_file(CaptureKind::Alloc, 2, "dotnet-2.alloc.json"),
        ];
        let cmds = summarize_commands(&files, &|p| p.to_owned(), false);
        let find = |op: &str| {
            cmds.iter()
                .find(|c| c.starts_with(&format!("dla summarize {op} ")))
                .cloned()
        };
        let heap = find("heap-graph").unwrap();
        assert!(
            heap.contains("dotnet-1.heap.json") && heap.contains("dotnet-2.heap.json"),
            "{cmds:?}"
        );
        assert!(!heap.contains("types.txt"), "{heap}");
        let hist = find("type-histogram-diff").unwrap();
        assert!(
            hist.contains("dotnet-1.types.txt") && !hist.contains("heap.json"),
            "{hist}"
        );
        let alloc = find("alloc-stack-diff").unwrap();
        assert!(alloc.ends_with("dotnet-2.alloc.json"), "{alloc}");
    }

    #[test]
    fn the_eventpipe_env_names_the_trace_and_the_keywords_of_the_runtime() {
        let dir = Path::new("/c/capture");
        let env = |major| -> std::collections::BTreeMap<String, String> {
            dotnet_eventpipe_env(dir, major).into_iter().collect()
        };
        let e8 = env(Some(8));
        assert_eq!(e8["DOTNET_EnableEventPipe"], "1");
        assert!(e8["DOTNET_EventPipeOutputPath"].ends_with("dotnet-{pid}.nettrace"));
        assert!(e8["DOTNET_EventPipeOutputPath"].starts_with("/c/capture"));
        assert_eq!(
            e8["DOTNET_EventPipeConfig"],
            "Microsoft-Windows-DotNETRuntime:0x1:5"
        );
        assert_eq!(
            env(None)["DOTNET_EventPipeConfig"],
            e8["DOTNET_EventPipeConfig"]
        );
        assert_eq!(
            env(Some(10))["DOTNET_EventPipeConfig"],
            "Microsoft-Windows-DotNETRuntime:0x80000000001:5"
        );
    }

    #[test]
    fn the_tools_env_names_the_install_command_when_missing() {
        let d = tempfile::tempdir().unwrap();
        let dirs = [d.path().to_path_buf()];
        let e = dotnet_tools_env(&dirs).unwrap_err();
        assert!(e.contains("dla install dotnet-diagnostics"), "{e}");
        fs::create_dir_all(d.path().join("dotnet/tools")).unwrap();
        fs::create_dir_all(d.path().join("dotnet/helper")).unwrap();
        fs::write(d.path().join("dotnet/helper/DlaDotnetTools.dll"), b"x").unwrap();
        let env = dotnet_tools_env(&dirs).unwrap();
        assert_eq!(env[0].0, "DLA_DOTNET_TOOLS");
        assert!(env[0].1.ends_with("dotnet/tools") || env[0].1.ends_with("dotnet\\tools"));
    }

    #[test]
    fn the_tools_env_and_the_helper_come_from_any_tools_directory() {
        let fallback = tempfile::tempdir().unwrap();
        let default = tempfile::tempdir().unwrap();
        let d = default.path();
        fs::create_dir_all(d.join("dotnet/tools")).unwrap();
        fs::create_dir_all(d.join("dotnet/helper")).unwrap();
        fs::write(d.join("dotnet/helper/DlaDotnetTools.dll"), b"x").unwrap();
        // Installed in the plugin data directory, the install directory is now the project's.
        let dirs = [fallback.path().to_path_buf(), default.path().to_path_buf()];
        let env = dotnet_tools_env(&dirs).unwrap();
        assert!(Path::new(&env[0].1).starts_with(default.path()), "{env:?}");
        // Installed in the project's `.dla/tools` while the default is not writable.
        fs::create_dir_all(fallback.path().join("dotnet/tools")).unwrap();
        fs::create_dir_all(fallback.path().join("dotnet/helper")).unwrap();
        fs::write(
            fallback.path().join("dotnet/helper/DlaDotnetTools.dll"),
            b"x",
        )
        .unwrap();
        let env = dotnet_tools_env(&dirs).unwrap();
        assert!(Path::new(&env[0].1).starts_with(fallback.path()), "{env:?}");
        // The helper that converts traces is found the same way.
        if std::env::var_os("DLA_DOTNET_TOOLS").is_none() {
            let h = dotnet_helper_from_env(&dirs).unwrap();
            assert!(h.starts_with(fallback.path()), "{h:?}");
            let h = dotnet_helper_from_env(&dirs[1..]).unwrap();
            assert!(h.starts_with(default.path()), "{h:?}");
        }
    }

    fn alloc_note(file: &str, error: Option<&str>) -> AgentNotes {
        AgentNotes {
            records: vec![(
                Some(900.0),
                vec![DumpCapture {
                    kind: Some("alloc".into()),
                    file: Some(file.into()),
                    error: error.map(str::to_owned),
                    ..DumpCapture::default()
                }],
            )],
        }
    }

    #[test]
    fn a_missing_trace_or_helper_is_reported_and_traces_are_deleted() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path().join(DIR);
        let dir = base.join("77");
        fs::create_dir_all(&dir).unwrap();
        let notes = alloc_note("dotnet-1.alloc.json", None);
        // No trace at all.
        let r = convert_dotnet_alloc(&base, std::slice::from_ref(&dir), &notes, None);
        assert_eq!(r.len(), 1);
        assert!(
            r[0].starts_with("77/dotnet-1.alloc.json: no EventPipe trace"),
            "{r:?}"
        );
        // A trace but no helper: says what to install; the trace is deleted either way.
        fs::write(base.join("dotnet-77.nettrace"), b"trace").unwrap();
        let r = convert_dotnet_alloc(&base, std::slice::from_ref(&dir), &notes, None);
        assert!(r[0].contains("dla install dotnet-diagnostics"), "{r:?}");
        assert!(!base.join("dotnet-77.nettrace").exists());
        // A note with an error is not converted.
        let bad = alloc_note("dotnet-1.alloc.json", Some("x"));
        assert!(convert_dotnet_alloc(&base, std::slice::from_ref(&dir), &bad, None).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn the_helper_output_becomes_the_alloc_file() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let base = d.path().join(DIR);
        let dir = base.join("77");
        fs::create_dir_all(&dir).unwrap();
        // A stand-in for `dotnet`: it prints the JSON for any arguments.
        let host = d.path().join("fake-dotnet");
        fs::write(
            &host,
            "#!/bin/sh\necho '{\"groups\":[],\"sampled\":true}'\n",
        )
        .unwrap();
        fs::set_permissions(&host, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(base.join("dotnet-77.nettrace"), b"trace").unwrap();
        let notes = alloc_note("dotnet-1.alloc.json", None);
        let helper = d.path().join("DlaDotnetTools.dll");
        let r = convert_dotnet_alloc(
            &base,
            std::slice::from_ref(&dir),
            &notes,
            Some((&host, &helper)),
        );
        assert!(r.is_empty(), "{r:?}");
        let text = fs::read_to_string(dir.join("dotnet-1.alloc.json")).unwrap();
        assert!(text.contains("\"sampled\""));
        assert!(!base.join("dotnet-77.nettrace").exists());
        assert!(!dir.join("dotnet-1.alloc.json.tmp").exists());
        // A helper that fails leaves no file and says why.
        fs::remove_file(dir.join("dotnet-1.alloc.json")).unwrap();
        fs::write(&host, "#!/bin/sh\necho 'trace not found' >&2\nexit 2\n").unwrap();
        fs::write(base.join("dotnet-77.nettrace"), b"trace").unwrap();
        let r = convert_dotnet_alloc(
            &base,
            std::slice::from_ref(&dir),
            &notes,
            Some((&host, &helper)),
        );
        assert!(r[0].contains("helper alloc: trace not found"), "{r:?}");
        assert!(!dir.join("dotnet-1.alloc.json").exists());
    }
}
