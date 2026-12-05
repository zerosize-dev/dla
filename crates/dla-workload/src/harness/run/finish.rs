//! The finish-line rule of a driver process, and the stack asked of a process before a kill.
//!
//! A driver writes one checkpoint row per planned round. When the dump holds all of them, the
//! series is complete: what the process still does is its exit. A process that does not exit
//! (model-written cleanup that waits for ever) is given an idle grace and then stopped, instead
//! of waiting for the whole timeout. Before any kill on Unix the runtime is asked for a stack
//! (a signal its agent or runtime answers by printing one), so the log says what held it.
//!
//! Everything that can be decided without a process is a pure function here, so the tests run
//! it with no clock and no child.

use std::{
    collections::HashMap,
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use dla_core::runtime::Runtime;
use serde_json::Value;

/// Shortest exit grace.
pub(super) const EXIT_GRACE_MIN_SECS: u64 = 10;
/// Longest exit grace.
pub(super) const EXIT_GRACE_MAX_SECS: u64 = 120;
/// Shortest exit grace when the process writes a capture or the allocator shim's record at exit.
pub(super) const EXIT_GRACE_SLOW_SECS: u64 = 60;
/// Longest wait for a stack after the signal.
pub(super) const STACK_WAIT: Duration = Duration::from_secs(3);
/// How often the dump is read for the finish line.
pub(super) const FINISH_POLL: Duration = Duration::from_millis(250);
/// Environment variable that sets the exit grace in seconds (tests, and a user who knows the
/// exit is slow). It moves the stop only; the timeout is never changed by it.
pub(super) const GRACE_ENV: &str = "DLA_EXIT_GRACE_SECS";
/// Environment variable naming the file a Node process writes its report to.
pub(super) const STACK_FILE_ENV: &str = "DLA_STACK_FILE";
/// Most lines of a Node report copied to the log.
const REPORT_LINES: usize = 40;
/// Of those, at most this many are script stack lines and this many handles.
const REPORT_STACK_LINES: usize = 25;
const REPORT_HANDLES: usize = 12;

/// What the runner needs to see that a driver reached its finish line.
#[derive(Debug, Clone)]
pub(super) struct FinishLine {
    pub dump: PathBuf,
    /// The point's output directory: a file written there after the last checkpoint (a capture)
    /// holds the grace open.
    pub activity_dir: PathBuf,
    /// Warm-up plus rounds: the checkpoint rows of a complete run.
    pub planned: u32,
    /// Units of one round, to name the size of the last checkpoint when its row has none.
    pub step: u64,
    /// The process writes more at exit than a plain one (a capture, the allocator shim).
    pub slow_exit: bool,
    /// Grace in seconds set by the user or a test.
    pub grace_override: Option<u64>,
}

impl FinishLine {
    /// The finish line of a process that gets `env`, or `None` when the environment does not
    /// say how many checkpoints it will write.
    pub fn of_env(
        env: &[(String, String)],
        dump: PathBuf,
        activity_dir: PathBuf,
        step: u64,
    ) -> Option<Self> {
        let get = |k: &str| env.iter().rev().find(|(ek, _)| ek == k).map(|(_, v)| v);
        let warmup: u32 = get("DLA_WARMUP")?.trim().parse().ok()?;
        let rounds: u32 = get("DLA_ROUNDS")?.trim().parse().ok()?;
        let planned = warmup.checked_add(rounds)?;
        if planned == 0 {
            return None;
        }
        let preload =
            get(crate::harness::commands::preload_var()).is_some_and(|v| v.contains("libdlashim"));
        let capture = get(dla_core::harness::ENV_CAPTURE).is_some_and(|v| !v.is_empty());
        let grace_override = get(GRACE_ENV)
            .cloned()
            .or_else(|| std::env::var(GRACE_ENV).ok())
            .and_then(|v| v.trim().parse().ok());
        Some(Self {
            dump,
            activity_dir,
            planned,
            step,
            slow_exit: preload || capture,
            grace_override,
        })
    }
}

/// The idle time after the last checkpoint that a process is given to exit. Three times the
/// time it took to get there, between 10 and 120 s, and at least 60 s when it writes a capture
/// or the shim's record at exit. `over` replaces all of that.
pub(super) fn exit_grace(reach: Duration, slow_exit: bool, over: Option<u64>) -> Duration {
    if let Some(s) = over {
        return Duration::from_secs(s);
    }
    let base = (3.0 * reach.as_secs_f64())
        .ceil()
        .clamp(EXIT_GRACE_MIN_SECS as f64, EXIT_GRACE_MAX_SECS as f64) as u64;
    Duration::from_secs(if slow_exit {
        base.max(EXIT_GRACE_SLOW_SECS)
    } else {
        base
    })
}

/// What a read of new dump bytes found.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Fed {
    /// The planned count was reached by this read.
    pub reached_now: bool,
    /// A row that is not a tick came after the planned count was reached.
    pub activity: bool,
    /// The largest per-process checkpoint count grew.
    pub advanced: bool,
}

/// Counts the checkpoint rows of a dump as it is written.
#[derive(Debug)]
pub(super) struct DumpWatch {
    path: PathBuf,
    planned: u32,
    step: u64,
    offset: u64,
    tail: Vec<u8>,
    counts: HashMap<Option<u64>, u32>,
    reached: bool,
    /// A checkpoint row said the process ended its series on purpose: nothing more is planned.
    stopped: bool,
    /// Size of the last checkpoint of the process that wrote the most.
    last_x: Option<f64>,
    best: u32,
}

impl DumpWatch {
    pub fn new(f: &FinishLine) -> Self {
        Self {
            path: f.dump.clone(),
            planned: f.planned,
            step: f.step,
            offset: 0,
            tail: Vec::new(),
            counts: HashMap::new(),
            reached: false,
            stopped: false,
            last_x: None,
            best: 0,
        }
    }

    #[cfg(test)]
    pub fn reached(&self) -> bool {
        self.reached
    }

    /// The size of the last checkpoint seen.
    pub fn last_x(&self) -> Option<f64> {
        match (self.last_x, self.best) {
            (Some(x), _) => Some(x),
            (None, 0) => None,
            (None, n) => Some(self.step as f64 * f64::from(n)),
        }
    }

    /// Takes new bytes of the dump: complete lines are read, a torn last line waits for the
    /// rest of it. A line that is not a record is skipped.
    pub fn feed(&mut self, bytes: &[u8]) -> Fed {
        self.tail.extend_from_slice(bytes);
        let mut fed = Fed::default();
        let Some(end) = self.tail.iter().rposition(|b| *b == b'\n') else {
            return fed;
        };
        let rest = self.tail.split_off(end + 1);
        let done = std::mem::replace(&mut self.tail, rest);
        for line in done.split(|b| *b == b'\n') {
            if !contains(line, b"\"phase\"") {
                continue;
            }
            let Ok(row) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            let Some(phase) = row.get("phase").and_then(Value::as_str) else {
                continue;
            };
            if phase == "checkpoint" {
                // The agent ended its series here on purpose (the time before the kill would not
                // hold another round and the last checkpoint): this row is the last one planned.
                if row.get("series_end").is_some_and(Value::is_object) {
                    self.stopped = true;
                }
                let pid = row.get("pid").and_then(Value::as_u64);
                let n = self.counts.entry(pid).or_insert(0);
                *n += 1;
                if *n >= self.best {
                    if *n > self.best {
                        fed.advanced = true;
                    }
                    self.best = *n;
                    self.last_x = row.get("x").and_then(Value::as_f64);
                }
            }
            if self.reached && phase != "tick" {
                fed.activity = true;
            }
            if !self.reached && (self.best >= self.planned || self.stopped) {
                self.reached = true;
                fed.reached_now = true;
            }
        }
        fed
    }

    /// Reads what the process wrote since the last read.
    pub fn poll(&mut self) -> Fed {
        let Ok(mut f) = fs::File::open(&self.path) else {
            return Fed::default();
        };
        let len = f.metadata().map_or(0, |m| m.len());
        if len < self.offset {
            // The file was started again: its rows are a new run's.
            self.offset = 0;
            self.tail.clear();
        }
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return Fed::default();
        }
        let mut buf = Vec::new();
        if f.take(len - self.offset).read_to_end(&mut buf).is_err() {
            return Fed::default();
        }
        self.offset += buf.len() as u64;
        self.feed(&buf)
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// The newest change time of a file under `dir` (three levels down) that is not a dump or a
/// phase file.
fn newest_activity(dir: &Path, depth: u32) -> Option<SystemTime> {
    let mut newest: Option<SystemTime> = None;
    for e in fs::read_dir(dir).ok()?.filter_map(Result::ok) {
        let path = e.path();
        let Ok(meta) = e.metadata() else { continue };
        let found = if meta.is_dir() {
            if depth == 0 {
                continue;
            }
            newest_activity(&path, depth - 1)
        } else {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.ends_with(".jsonl") || name.ends_with(".phase") {
                continue;
            }
            meta.modified().ok()
        };
        newest = match (newest, found) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
    }
    newest
}

/// The runner's view of a driver's finish line while the process runs.
pub(super) struct Watcher {
    watch: DumpWatch,
    activity_dir: PathBuf,
    slow_exit: bool,
    over: Option<u64>,
    last_poll: Instant,
    reached_at: Option<Instant>,
    quiet_since: Instant,
    quiet_wall: SystemTime,
    last_cp_at: Option<Instant>,
}

impl Watcher {
    pub fn new(f: &FinishLine, now: Instant) -> Self {
        Self {
            watch: DumpWatch::new(f),
            activity_dir: f.activity_dir.clone(),
            slow_exit: f.slow_exit,
            over: f.grace_override,
            last_poll: now,
            reached_at: None,
            quiet_since: now,
            quiet_wall: SystemTime::now(),
            last_cp_at: None,
        }
    }

    /// Reads the dump when it is due. Returns the grace seconds once the process has been idle
    /// for longer than the grace after its last planned checkpoint.
    pub fn check(&mut self, started: Instant) -> Option<u64> {
        let now = Instant::now();
        if now.duration_since(self.last_poll) < FINISH_POLL {
            return None;
        }
        self.last_poll = now;
        let fed = self.watch.poll();
        if fed.advanced {
            self.last_cp_at = Some(now);
        }
        if fed.reached_now {
            self.reached_at = Some(now);
            self.quiet_since = now;
            self.quiet_wall = SystemTime::now();
        }
        let reach = self.reached_at?;
        if fed.activity
            || newest_activity(&self.activity_dir, 3).is_some_and(|t| t > self.quiet_wall)
        {
            self.quiet_since = now;
            self.quiet_wall = SystemTime::now();
        }
        let grace = exit_grace(reach.duration_since(started), self.slow_exit, self.over);
        (now.duration_since(self.quiet_since) >= grace).then_some(grace.as_secs())
    }

    /// Milliseconds from `started` to the planned count.
    pub fn reached_ms(&self, started: Instant) -> Option<u64> {
        self.reached_at.map(|r| ms(r.duration_since(started)))
    }

    /// The size of the last checkpoint seen and the milliseconds from `started` to it.
    pub fn progress(&self, started: Instant) -> Option<(f64, u64)> {
        let at = self.last_cp_at?;
        Some((self.watch.last_x()?, ms(at.duration_since(started))))
    }
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// What was asked of a process before it was killed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum StackAsk {
    /// The run has no runtime to ask (a build, a tool).
    #[default]
    None,
    /// This signal was sent to the process group.
    Sent(&'static str),
    /// No stack was asked, for this reason.
    Unsupported(&'static str),
}

/// The signal that gets a stack out of a process of `runtime`. `os_has_signals` is false on
/// Windows, which has no signal for it.
pub(super) fn stack_plan(os_has_signals: bool, runtime: Option<Runtime>) -> StackAsk {
    let Some(rt) = runtime else {
        return StackAsk::None;
    };
    if !os_has_signals {
        return StackAsk::Unsupported("Windows has no signal for a stack");
    }
    match rt {
        Runtime::Go | Runtime::Jvm | Runtime::Python => StackAsk::Sent("QUIT"),
        Runtime::Node => StackAsk::Sent("USR2"),
        Runtime::Rust | Runtime::Native => {
            StackAsk::Unsupported("this runtime has no stack on signal")
        }
        Runtime::Dotnet => StackAsk::Unsupported("not supported for dotnet: stack on timeout"),
    }
}

/// The clause a limitation gets after the log path when the process was stopped.
pub(super) fn stack_clause(ask: StackAsk, node_file: Option<&Path>) -> String {
    match ask {
        StackAsk::None => String::new(),
        StackAsk::Sent(_) => {
            let mut s =
                "; a stack was asked of it before the stop, it is at the end of the log".to_owned();
            if let Some(p) = node_file {
                s.push_str(&format!("; the node report is {}", p.display()));
            }
            s
        }
        StackAsk::Unsupported(why) => format!("; no stack was asked: {why}"),
    }
}

/// Lines of a Node report worth reading: the script stack and the handles that keep the loop
/// alive, at most 40. A text that is not a report gives one line saying so.
pub(super) fn node_report_extract(text: &str) -> Vec<String> {
    let unreadable = || vec!["dla: node report not readable".to_owned()];
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return unreadable();
    };
    let mut out = vec!["dla: node report at the stop".to_owned()];
    if let Some(stack) = v
        .pointer("/javascriptStack/stack")
        .and_then(Value::as_array)
    {
        out.push("javascript stack:".to_owned());
        out.extend(
            stack
                .iter()
                .filter_map(Value::as_str)
                .take(REPORT_STACK_LINES)
                .map(|l| format!("  {l}")),
        );
    }
    // The report's own key for the event loop handles.
    if let Some(h) = v.get("libuv").and_then(Value::as_array) {
        out.push("event loop handles:".to_owned());
        for e in h.iter().take(REPORT_HANDLES) {
            let kind = e.get("type").and_then(Value::as_str).unwrap_or("?");
            let active = e.get("is_active").and_then(Value::as_bool).unwrap_or(false);
            out.push(format!("  {kind} active={active}"));
        }
    }
    if out.len() == 1 {
        return unreadable();
    }
    out.truncate(REPORT_LINES);
    out
}

/// Appends one line to a log through its own handle (the process writes through another).
pub(super) fn append_log(log: &Path, line: &str) {
    use std::io::Write as _;
    if let Ok(mut f) = fs::OpenOptions::new().append(true).open(log) {
        let _ = writeln!(f, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_of(phase: &str, pid: u64) -> String {
        format!("{{\"dla_harness\":1,\"phase\":\"{phase}\",\"pid\":{pid},\"x\":10}}\n")
    }

    fn watch(planned: u32) -> DumpWatch {
        DumpWatch::new(&FinishLine {
            dump: PathBuf::from("none"),
            activity_dir: PathBuf::from("none"),
            planned,
            step: 5,
            slow_exit: false,
            grace_override: None,
        })
    }

    #[test]
    fn exit_grace_scales_with_the_run_and_is_bounded() {
        let g = |ms: u64, slow: bool| exit_grace(Duration::from_millis(ms), slow, None).as_secs();
        assert_eq!(g(46, false), 10);
        assert_eq!(g(20_000, false), 60);
        assert_eq!(g(300_000, false), 120);
        assert_eq!(g(46, true), 60);
        // A set grace replaces the rule, slow or not.
        let set = exit_grace(Duration::from_secs(300), true, Some(2));
        assert_eq!(set, Duration::from_secs(2));
    }

    #[test]
    fn the_dump_watch_counts_checkpoints_per_pid_and_ignores_ticks_and_torn_lines() {
        let mut w = watch(3);
        let mut text = String::new();
        for _ in 0..2 {
            text.push_str(&line_of("checkpoint", 1));
        }
        for _ in 0..5 {
            text.push_str(&line_of("tick", 1));
        }
        text.push_str(&line_of("checkpoint", 2));
        text.push_str("not a record\n");
        let third = line_of("checkpoint", 1);
        let (head, rest) = third.split_at(20);
        text.push_str(head);
        let fed = w.feed(text.as_bytes());
        // The third checkpoint of pid 1 is torn: not counted yet.
        assert!(!w.reached());
        assert!(!fed.reached_now);
        let fed = w.feed(rest.as_bytes());
        assert!(fed.reached_now && w.reached());
        // Two processes do not add up: pid 2 wrote one.
        let mut w = watch(4);
        w.feed(text.as_bytes());
        w.feed(rest.as_bytes());
        assert!(!w.reached());
        // After the finish line a tick is no activity, an exit row is.
        let mut w = watch(1);
        assert!(w.feed(line_of("checkpoint", 1).as_bytes()).reached_now);
        assert!(!w.feed(line_of("tick", 1).as_bytes()).activity);
        assert!(w.feed(line_of("exit", 1).as_bytes()).activity);
    }

    #[test]
    fn the_last_checkpoint_size_comes_from_the_row_or_the_step() {
        let mut w = watch(9);
        assert_eq!(w.last_x(), None);
        w.feed(line_of("checkpoint", 1).as_bytes());
        assert_eq!(w.last_x(), Some(10.0));
        let mut w = watch(9);
        w.feed(b"{\"phase\":\"checkpoint\",\"pid\":1}\n{\"phase\":\"checkpoint\",\"pid\":1}\n");
        assert_eq!(w.last_x(), Some(10.0));
    }

    #[test]
    fn a_stack_is_asked_by_signal_and_never_on_windows_or_for_rust_and_native() {
        assert_eq!(stack_plan(true, Some(Runtime::Go)), StackAsk::Sent("QUIT"));
        assert_eq!(stack_plan(true, Some(Runtime::Jvm)), StackAsk::Sent("QUIT"));
        assert_eq!(
            stack_plan(true, Some(Runtime::Python)),
            StackAsk::Sent("QUIT")
        );
        assert_eq!(
            stack_plan(true, Some(Runtime::Node)),
            StackAsk::Sent("USR2")
        );
        assert!(matches!(
            stack_plan(true, Some(Runtime::Rust)),
            StackAsk::Unsupported(_)
        ));
        assert!(matches!(
            stack_plan(true, Some(Runtime::Native)),
            StackAsk::Unsupported(_)
        ));
        assert_eq!(
            stack_plan(false, Some(Runtime::Go)),
            StackAsk::Unsupported("Windows has no signal for a stack")
        );
        assert_eq!(stack_plan(true, None), StackAsk::None);
        assert_eq!(stack_plan(false, None), StackAsk::None);
    }

    #[test]
    fn the_stack_clause_says_what_was_asked() {
        assert_eq!(stack_clause(StackAsk::None, None), "");
        assert!(stack_clause(StackAsk::Sent("QUIT"), None).contains("a stack was asked"));
        let node = stack_clause(StackAsk::Sent("USR2"), Some(Path::new("r.json")));
        assert!(node.contains("the node report is r.json"), "{node}");
        let none = stack_clause(StackAsk::Unsupported("no way"), None);
        assert_eq!(none, "; no stack was asked: no way");
    }

    #[test]
    fn the_node_report_extract_is_bounded_and_failure_is_a_log_line() {
        let stack: Vec<String> = (0..100).map(|i| format!("at f{i} (a.js:1)")).collect();
        let report = serde_json::json!({
            "javascriptStack": {"message": "m", "stack": stack},
            "libuv": [{"type": "timer", "is_active": true}, {"type": "tcp", "is_active": false}],
        });
        let lines = node_report_extract(&report.to_string());
        assert!(lines.len() <= 40, "{}", lines.len());
        assert!(lines.iter().any(|l| l.contains("at f24 (a.js:1)")));
        assert!(!lines.iter().any(|l| l.contains("at f25 (a.js:1)")));
        assert!(lines.iter().any(|l| l.contains("tcp active=false")));
        let small = serde_json::json!({
            "javascriptStack": {"stack": ["at f (a.js:1)"]},
            "libuv": [{"type": "timer", "is_active": true}],
        });
        let lines = node_report_extract(&small.to_string());
        assert!(
            lines.iter().any(|l| l.contains("timer active=true")),
            "{lines:?}"
        );
        assert_eq!(
            node_report_extract("{ not json"),
            ["dla: node report not readable"]
        );
        assert_eq!(node_report_extract("{}"), ["dla: node report not readable"]);
    }

    #[test]
    fn a_finish_line_needs_the_planned_count_in_the_environment() {
        let env = |v: &[(&str, &str)]| -> Vec<(String, String)> {
            v.iter()
                .map(|(k, x)| ((*k).to_owned(), (*x).to_owned()))
                .collect()
        };
        let line = |e: &[(String, String)]| {
            FinishLine::of_env(e, PathBuf::from("d"), PathBuf::from("a"), 5)
        };
        assert!(line(&env(&[("DLA_WARMUP", "1")])).is_none());
        assert!(line(&env(&[("DLA_WARMUP", "x"), ("DLA_ROUNDS", "3")])).is_none());
        let f = line(&env(&[("DLA_WARMUP", "1"), ("DLA_ROUNDS", "3")])).unwrap();
        assert_eq!(f.planned, 4);
        assert!(!f.slow_exit);
        // The later value wins (the cover run sets its own warm-up).
        let f = line(&env(&[
            ("DLA_WARMUP", "1"),
            ("DLA_ROUNDS", "3"),
            ("DLA_WARMUP", "0"),
            (dla_core::harness::ENV_CAPTURE, "heap"),
            (GRACE_ENV, "2"),
        ]))
        .unwrap();
        assert_eq!(f.planned, 3);
        assert!(f.slow_exit);
        assert_eq!(f.grace_override, Some(2));
        let shim = env(&[
            ("DLA_WARMUP", "0"),
            ("DLA_ROUNDS", "1"),
            (crate::harness::commands::preload_var(), "/x/libdlashim.so"),
        ]);
        assert!(line(&shim).unwrap().slow_exit);
    }
}
