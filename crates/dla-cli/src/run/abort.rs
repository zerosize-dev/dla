//! `dla run abort`: stop what the run started, undo what it attached, mark it aborted. The
//! stopping itself is shared with `dla run stop` (`stop_processes`), which leaves the run open.

use std::path::{Component, Path};

use chrono::{DateTime, Utc};
use clap::Args;
use dla_core::{
    RunState, RunView, abort_rule,
    error::codes as core_codes,
    proc::{self, CLEANUP_TIMEOUT, CleanupAction, RunOutcome},
    state::{ProcessRecord, ProcessRole, RunStatus, now_utc},
};
use serde_json::{Value, json};

use crate::{
    ctx::Ctx,
    fail::{Failure, Res},
};

/// Flags of `dla run abort`.
#[derive(Args, Debug)]
pub struct AbortArgs {
    /// Why the run is abandoned (recorded as the run's incomplete reason).
    #[arg(long)]
    reason: Option<String>,
    /// What stands in the way of the run, when it is abandoned while budget is left and
    /// something is open: user, tool, build, environment, privilege or refusal. The reason
    /// then names it.
    #[arg(long, value_name = "KIND")]
    blocker: Option<String>,
    /// The code of the refusal the run cannot satisfy (with `--blocker refusal`).
    #[arg(long, value_name = "CODE")]
    code: Option<String>,
    /// The harness (`H<n>`) or checklist item of this run that recorded the failure, with
    /// `--blocker tool|build|environment|privilege` while budget is left and work is open.
    #[arg(long, value_name = "HARNESS_OR_ITEM")]
    evidence: Option<String>,
}

/// What `dla run abort` prints about the run it ended.
const ENDED: &str = "this run ends here: it is marked aborted for good and nothing more can be recorded in it that counts, except a verifier's record (dla bundle F, dla ledger verify F), which is still taken and counted; dla run init starts a new run; to stop only what a cut command left and keep the run, use dla run stop";

/// What happened to one record.
enum Fate {
    Killed,
    Cleaned,
    Gone(String),
    Failed(String),
}

/// A record's identity in the state file: pid plus both timestamps.
type Key = (u32, Option<String>, DateTime<Utc>);

fn key(p: &ProcessRecord) -> Key {
    (p.pid, p.start_time.clone(), p.started_at)
}

/// SIGTERM to the group, a grace period, SIGKILL; the identity was verified before.
fn stop_started(pid: u32) -> Fate {
    match proc::stop_started(pid) {
        Ok(()) => Fate::Killed,
        Err(why) => Fate::Failed(why),
    }
}

/// The directory name of a JVM attach file `.java_pid<pid>` / `.attach_pid<pid>`.
fn is_jvm_attach_file(name: &str) -> bool {
    [".java_pid", ".attach_pid"].iter().any(|p| {
        name.strip_prefix(p)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Whether `path` is a plain absolute path with no `.` or `..` parts.
fn is_plain_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|c| !matches!(c, Component::ParentDir | Component::CurDir))
}

/// Whether `rm <path>` may run: DLA only ever registers files inside the run
/// directory, the JVM attach files `.java_pid<pid>` / `.attach_pid<pid>` and the
/// heaptrack fifo `/tmp/heaptrack_fifo<pid>`. `state.json` can come from a cloned
/// repository, so nothing else is deleted.
fn rm_allowed(run_dir: &Path, path: &Path) -> bool {
    if !is_plain_absolute(path) {
        return false;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if is_jvm_attach_file(name) {
        return true;
    }
    if name
        .strip_prefix("heaptrack_fifo")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        && path.parent() == Some(Path::new("/tmp"))
    {
        return true;
    }
    // Inside the run directory, compared on resolved paths so a symlink cannot lead out.
    let Ok(base) = std::fs::canonicalize(run_dir) else {
        return false;
    };
    let Some(parent) = path.parent().and_then(|p| std::fs::canonicalize(p).ok()) else {
        return false;
    };
    parent.starts_with(&base)
}

/// Whether `run <argv>` may run: the program is one DLA registers, `jcmd`, `memray`, a `dotnet-*` tool
/// (or the python interpreter running `-m memray`), or the heaptrack stop shim
/// `attach/<id>/.shim/gdb` inside the run directory.
fn run_allowed(run_dir: &Path, argv: &[String]) -> bool {
    let Some(program) = argv.first() else {
        return false;
    };
    let path = Path::new(program);
    let file = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    // Windows programs carry an `.exe` suffix (`jcmd.exe`); elsewhere the name is exact.
    let base = if cfg!(windows) {
        file.strip_suffix(".exe")
            .or_else(|| file.strip_suffix(".EXE"))
            .unwrap_or(file)
    } else {
        file
    };
    match base {
        "jcmd" | "memray" | "dotnet-gcdump" | "dotnet-dump" | "dotnet-trace"
        | "dotnet-counters" => path.is_absolute() || path.components().count() == 1,
        "gdb" => {
            let attach = run_dir.join("attach");
            is_plain_absolute(path)
                && path.starts_with(&attach)
                && path.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new(".shim"))
                && argv.get(1).map(String::as_str) == Some("--dla-stop")
        }
        b if b == "python3" || b == "python" => {
            path.is_absolute()
                && argv.get(1).map(String::as_str) == Some("-m")
                && argv.get(2).map(String::as_str) == Some("memray")
        }
        _ => false,
    }
}

/// Runs the recorded cleanup. With `process_gone` the `run` actions (which name the
/// pid) are skipped: the pid is no longer the recorded process.
fn run_cleanup(run_dir: &Path, p: &ProcessRecord, process_gone: bool) -> Fate {
    let mut failures = Vec::new();
    let mut skipped = false;
    for entry in &p.cleanup {
        match CleanupAction::parse(entry) {
            Ok(CleanupAction::Note(_)) => {}
            Ok(CleanupAction::Rm(path)) => {
                if !rm_allowed(run_dir, &path) {
                    failures.push(format!(
                        "refused rm {}: not a file DLA registers",
                        dla_core::paths::to_slash(&path)
                    ));
                    continue;
                }
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        failures.push(format!("rm {}: {e}", dla_core::paths::to_slash(&path)));
                    }
                }
            }
            Ok(CleanupAction::Run(argv)) => {
                if !run_allowed(run_dir, &argv) {
                    failures.push(format!("refused run {}: not a tool DLA registers", argv[0]));
                } else if process_gone {
                    skipped = true;
                } else {
                    match proc::run_bounded(&argv, CLEANUP_TIMEOUT) {
                        RunOutcome::Ok => {}
                        RunOutcome::Failed(why) => failures.push(why),
                        RunOutcome::TimedOut => {
                            failures.push(format!("{}: timed out after 10 s", argv[0]));
                        }
                    }
                }
            }
            Err(why) => failures.push(why),
        }
    }
    if !failures.is_empty() {
        Fate::Failed(failures.join("; "))
    } else if skipped {
        Fate::Gone(format!(
            "pid {} no longer is the attached process; its detach commands were not run",
            p.pid
        ))
    } else {
        Fate::Cleaned
    }
}

fn handle(run_dir: &Path, p: &ProcessRecord, verb: &str) -> Fate {
    match p.role {
        ProcessRole::Attached => {
            // With a recorded start time the target must still be that process;
            // otherwise a reused pid would be attached to by gdb or memray.
            let gone = p.start_time.is_some() && {
                let live = dla_sample::os::process_start_time(p.pid);
                !proc::is_alive(p.pid) || !proc::identity_matches(p, live.as_deref())
            };
            run_cleanup(run_dir, p, gone)
        }
        ProcessRole::Started => {
            let live = dla_sample::os::process_start_time(p.pid);
            if !proc::is_alive(p.pid) {
                Fate::Gone(format!("process was already gone at {verb}"))
            } else if proc::identity_matches(p, live.as_deref()) {
                stop_started(p.pid)
            } else {
                Fate::Gone(format!(
                    "pid {} no longer is the recorded process (start time {} now {}); not signalled",
                    p.pid,
                    p.start_time.as_deref().unwrap_or("unknown"),
                    live.as_deref().unwrap_or("unreadable"),
                ))
            }
        }
    }
}

/// Whether the recorded project root names `project` (compared as resolved paths).
fn same_project(recorded: &str, project: &Path) -> bool {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(Path::new(recorded)) == canon(project)
}

/// What stopping the run's processes did, to be applied to `state.json` by the caller.
pub(super) struct Stopped {
    pub killed: u64,
    pub cleaned: u64,
    pub gone: u64,
    pub skipped: u64,
    pub failed: u64,
    /// At most three, kept for the output.
    pub notes: Vec<String>,
    done: Vec<(Key, Option<String>)>,
}

impl Stopped {
    /// Marks the records this call stopped, in `st`, as stopped at `stamp`; a note is kept on a
    /// record whose process was already gone, under the name of the command (`verb`).
    pub(super) fn apply(&self, st: &mut RunState, stamp: DateTime<Utc>, verb: &str) {
        for p in st.processes.iter_mut().filter(|p| p.stopped_at.is_none()) {
            if let Some((_, note)) = self.done.iter().find(|(k, _)| *k == key(p)) {
                p.stopped_at = Some(stamp);
                if let Some(n) = note {
                    p.cleanup.push(format!("note {verb}: {n}"));
                }
            }
        }
    }
}

/// Stops the processes the run started and undoes what it attached (the records of `only`'s
/// worker alone when given), without touching the run's status. `state.json` can come from a
/// cloned repository: it must be this project's run before anything it names is executed or
/// deleted.
pub(super) fn stop_processes(
    ctx: &Ctx,
    project: &Path,
    only: Option<&str>,
    verb: &str,
) -> Res<Stopped> {
    // Snapshot, then act without holding the run lock (a stop takes seconds); the caller applies
    // the outcome to the then-current state in one locked update.
    let snapshot = RunState::load(&ctx.run_dir)?;
    if !same_project(&snapshot.project_root, project) {
        return Err(Failure::refuse(
            dla_core::error::codes::INVALID_VALUE,
            format!(
                "run {} records project {}, which is not this project ({}); nothing was stopped or deleted",
                ctx.run_id,
                snapshot.project_root,
                dla_core::paths::to_slash(project)
            ),
            "a run created by dla run init in this project",
            "dla run init",
        ));
    }
    let mut out = Stopped {
        killed: 0,
        cleaned: 0,
        gone: 0,
        skipped: 0,
        failed: 0,
        notes: Vec::new(),
        done: Vec::new(),
    };
    for p in &snapshot.processes {
        if p.stopped_at.is_some() || only.is_some_and(|w| p.worker.as_deref() != Some(w)) {
            out.skipped += u64::from(p.stopped_at.is_some());
            continue;
        }
        match handle(&ctx.run_dir, p, verb) {
            Fate::Killed => {
                out.killed += 1;
                out.done.push((key(p), None));
            }
            Fate::Cleaned => {
                out.cleaned += 1;
                out.done.push((key(p), None));
            }
            Fate::Gone(note) => {
                out.gone += 1;
                out.notes.push(format!("pid {}: {note}", p.pid));
                out.done.push((key(p), Some(note)));
            }
            Fate::Failed(why) => {
                out.failed += 1;
                out.notes.push(format!("pid {}: {why}", p.pid));
            }
        }
    }
    out.notes.truncate(3);
    Ok(out)
}

/// Runs `dla run abort`.
pub fn run(ctx: &Ctx, project: &Path, a: AbortArgs) -> Res<Value> {
    if let Some(w) = &ctx.worker {
        return Err(Failure::refuse(
            dla_core::error::codes::INVALID_VALUE,
            format!("run abort is a core command and this call carries --worker {w}"),
            "a call without --worker",
            format!("dla --run {} run abort", ctx.run_id),
        ));
    }
    // Budget left and work open: an abort needs a blocker the run cannot pass, and a blocker that
    // something fails needs a failure the run recorded.
    let kind = a.blocker.as_deref();
    let needs_record =
        kind.is_some_and(|k| abort_rule::EVIDENCE_KINDS.contains(&k)) && a.code.is_none();
    // A run that cannot be loaded has no work to point at: the abort goes on to its own checks.
    let view = RunView::load(&ctx.run_dir).ok();
    let open = view
        .as_ref()
        .and_then(|view| abort_rule::open_work(view, &ctx.run_dir));
    if let (true, Some(view), Some(open), Some(kind)) = (needs_record, &view, &open, kind) {
        abort_rule::check_evidence(view, &ctx.run_dir, kind, a.evidence.as_deref(), open).map_err(
            |(message, fix)| {
                Failure::refuse(
                    core_codes::BLOCKER_NOT_RECORDED,
                    message,
                    "a failure this run recorded, named with --evidence",
                    fix,
                )
            },
        )?;
    }
    let blocker = match kind {
        Some(kind) => Some(
            abort_rule::check_blocker(
                kind,
                a.reason.as_deref(),
                a.code.as_deref(),
                a.evidence.as_deref(),
            )
            .map_err(|(code, message, fix)| {
                Failure::refuse(
                    code,
                    message,
                    "a blocker of the run, with the reason that names it",
                    fix,
                )
            })?,
        ),
        None => None,
    };
    if blocker.is_none()
        && let Some(open) = open
    {
        return Err(Failure::refuse(
            core_codes::BUDGET_LEFT,
            format!(
                "{} of {} budget minutes remain and work is open ({}); an abort is no way out while the run can still measure",
                open.left,
                open.total,
                open.describe()
            ),
            "the open work done, or a blocker the run cannot pass",
            format!(
                "{}   or   {}   or   {}   or   {}",
                open.first,
                abort_rule::ABORT_BLOCKER_COMMAND,
                abort_rule::ABORT_USER_COMMAND,
                abort_rule::ABORT_REFUSAL_COMMAND
            ),
        ));
    }
    let stopped = stop_processes(ctx, project, None, "abort")?;
    let given = match &blocker {
        Some(b) => Some(b.incomplete_reason()),
        None => a.reason.filter(|r| !r.trim().is_empty()),
    };
    let stamp = now_utc();
    let status = RunState::update(&ctx.run_dir, |st| {
        stopped.apply(st, stamp, "abort");
        // A repeated abort without a new reason keeps the first one.
        let keep = st.status == RunStatus::Aborted && given.is_none();
        st.status = RunStatus::Aborted;
        if !keep || st.incomplete_reason.is_none() {
            st.incomplete_reason = Some(
                given
                    .clone()
                    .unwrap_or_else(|| "aborted by dla run abort".to_owned()),
            );
        }
        Ok((st.status, st.incomplete_reason.clone().unwrap_or_default()))
    })?;
    let (status, reason) = status;
    // The verifier is not skipped by an abort: the confirmed findings it has not read are
    // listed with what to run.
    let unverified: Vec<Value> = RunView::load(&ctx.run_dir)
        .map(|v| abort_rule::unverified_confirmed(&v))
        .unwrap_or_default()
        .iter()
        .map(|id| json!({"finding": id.to_string(), "verify": abort_rule::verify_steps(id)}))
        .collect();
    let mut out = json!({
        "ok": stopped.failed == 0,
        "run_id": ctx.run_id,
        "message": ENDED,
        "status": status.as_str(),
        "reason": reason,
        "killed": stopped.killed,
        "cleaned": stopped.cleaned,
        "gone": stopped.gone,
        "skipped": stopped.skipped,
        "failed": stopped.failed,
        "notes": stopped.notes,
    });
    if !unverified.is_empty() {
        out["unverified"] = Value::Array(unverified.clone());
        out["next"] = json!(format!(
            "{} confirmed finding(s) have no verification record: run the verifier for each (dla bundle F, one dla:verifier subagent, dla ledger verify); the Stop hook holds the stop until they are verified",
            unverified.len()
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// A printed command with its `<placeholders>` filled in and split the way a shell splits
    /// it (double quotes keep a reason together). A `|` outside `<...>` would be a pipe to a
    /// shell, so it is refused; one `<a|b|c>` choice gives one command per alternative.
    fn filled(fix: &str) -> Vec<Vec<String>> {
        let mut texts = vec![String::new()];
        let mut chars = fix.chars();
        let mut choices = 0;
        while let Some(c) = chars.next() {
            if c == '|' {
                panic!("a `|` outside `<...>` is a shell pipe: {fix}");
            }
            if c != '<' {
                texts.iter_mut().for_each(|t| t.push(c));
                continue;
            }
            let name: String = chars.by_ref().take_while(|c| *c != '>').collect();
            if name.contains('|') {
                choices += 1;
                assert_eq!(choices, 1, "more than one choice: {fix}");
                let base = std::mem::take(&mut texts);
                for alt in name.split('|') {
                    assert!(!alt.is_empty(), "an empty alternative: {fix}");
                    texts.extend(base.iter().map(|t| format!("{t}{alt}")));
                }
            } else {
                let fill = if name.starts_with("refusal code") {
                    "time-left"
                } else if name.starts_with("harness id") {
                    "H1"
                } else {
                    "the go toolchain is not installed"
                };
                texts.iter_mut().for_each(|t| t.push_str(fill));
            }
        }
        texts.iter().map(|t| shell_words(t)).collect()
    }

    fn shell_words(text: &str) -> Vec<String> {
        let (mut words, mut word, mut quoted, mut any) = (Vec::new(), String::new(), false, false);
        for c in text.chars() {
            match c {
                '"' => {
                    quoted = !quoted;
                    any = true;
                }
                c if c.is_whitespace() && !quoted => {
                    if any || !word.is_empty() {
                        words.push(std::mem::take(&mut word));
                    }
                    any = false;
                }
                c => word.push(c),
            }
        }
        if any || !word.is_empty() {
            words.push(word);
        }
        words
    }

    /// Every fix `check_blocker` can return is one or more whole commands (joined by `   or   `),
    /// each with one `--blocker`, that the argument parser accepts once filled in (every
    /// alternative of its choice), and whose arguments `check_blocker` then accepts. The fix of
    /// an unknown kind offers every kind.
    #[test]
    fn every_fix_of_a_failed_blocker_check_runs_as_printed() {
        let reason = Some("the capture needs a privilege the run does not have");
        type Case<'a> = (&'a str, Option<&'a str>, Option<&'a str>, Option<&'a str>);
        let cases: [Case; 12] = [
            ("sleepy", None, None, None),
            ("sleepy", reason, Some("time-left"), None),
            ("tool", reason, Some("time-left"), None),
            ("build", reason, Some("time-left"), Some("H1")),
            ("user", None, Some("time-left"), None),
            ("user", reason, None, Some("H1")),
            ("refusal", reason, None, None),
            ("refusal", reason, Some("Not A Code"), None),
            ("refusal", reason, Some("time-left"), Some("H1")),
            ("tool", Some("no go"), None, None),
            ("environment", Some("no go"), None, Some("H1")),
            ("refusal", Some("no go"), Some("time-left"), None),
        ];
        for (kind, reason, code, evidence) in cases {
            let (_, _, fix) = abort_rule::check_blocker(kind, reason, code, evidence).expect_err(
                &format!("{kind} {reason:?} {code:?} {evidence:?} is refused"),
            );
            let mut offered: Vec<String> = Vec::new();
            for command in fix.split("   or   ") {
                assert!(
                    command.starts_with("dla run abort "),
                    "{kind}: a whole command: {fix}"
                );
                assert_eq!(command.matches("--blocker").count(), 1, "{kind}: {fix}");
                assert!(command.matches("--reason").count() <= 1, "{kind}: {fix}");
                for words in filled(command) {
                    let cli = crate::Cli::try_parse_from(&words)
                        .unwrap_or_else(|e| panic!("{kind}: {command}\n{e}"));
                    let crate::Command::Run(crate::run::RunCmd::Abort(a)) = cli.command else {
                        panic!("{kind}: not `dla run abort`: {command}");
                    };
                    let blocker = a.blocker.as_deref().expect("a blocker");
                    assert!(
                        abort_rule::check_blocker(
                            blocker,
                            a.reason.as_deref(),
                            a.code.as_deref(),
                            a.evidence.as_deref()
                        )
                        .is_ok(),
                        "{kind}: the fix is refused again: {command}"
                    );
                    offered.push(blocker.to_owned());
                }
            }
            if kind == "sleepy" {
                for k in abort_rule::BLOCKER_KINDS {
                    assert!(
                        offered.iter().any(|o| o == k),
                        "the unknown-kind fix never offers {k}: {fix}"
                    );
                }
            }
        }
    }

    /// The fix of a `blocker-not-recorded` refusal is the queue's next command and whole abort
    /// commands that run as printed once filled in: the blocker kinds need the evidence the
    /// refusal asks for, and the refused abort is not offered back unchanged.
    #[test]
    fn the_fix_of_a_blocker_not_recorded_refusal_runs_as_printed() {
        let first = "dla harness gen --lang python --driver --next";
        let fix = abort_rule::evidence_refusal_fix(first);
        let mut parts = fix.split("   or   ");
        assert_eq!(parts.next(), Some(first));
        let mut kinds = Vec::new();
        for command in parts {
            assert!(command.starts_with("dla run abort "), "{command}");
            assert!(command.contains(" --evidence <harness id"), "{command}");
            for words in filled(command) {
                let cli =
                    crate::Cli::try_parse_from(&words).unwrap_or_else(|e| panic!("{command}\n{e}"));
                let crate::Command::Run(crate::run::RunCmd::Abort(a)) = cli.command else {
                    panic!("not `dla run abort`: {command}");
                };
                assert_eq!(a.evidence.as_deref(), Some("H1"), "{command}");
                let kind = a.blocker.as_deref().expect("a blocker");
                abort_rule::check_blocker(
                    kind,
                    a.reason.as_deref(),
                    a.code.as_deref(),
                    a.evidence.as_deref(),
                )
                .unwrap_or_else(|e| panic!("refused as printed: {command}\n{e:?}"));
                kinds.push(kind.to_owned());
            }
        }
        kinds.sort();
        assert_eq!(kinds, ["build", "environment", "privilege", "tool"]);
    }

    /// Every command the `budget-left` refusal and the Stop hook print for ending a run on a
    /// blocker runs as printed for every choice of the blocker: the argument parser accepts it
    /// and `check_blocker` accepts its arguments.
    #[test]
    fn every_choice_of_the_printed_abort_commands_runs_as_printed() {
        let hook = crate::gate_hooks::abort_offer(None);
        assert!(crate::gate_hooks::abort_offer(Some("w")).is_empty());
        let refusal_fix = format!(
            "dla ledger add   or   {}   or   {}   or   {}",
            abort_rule::ABORT_BLOCKER_COMMAND,
            abort_rule::ABORT_USER_COMMAND,
            abort_rule::ABORT_REFUSAL_COMMAND
        );
        let mut seen: Vec<String> = Vec::new();
        for printed in [hook.as_str(), refusal_fix.as_str()] {
            // The commands inside the text: each starts at `dla run abort`.
            for part in printed.split("dla run abort").skip(1) {
                let end = part.find("   or   ").unwrap_or(part.len());
                let command = format!("dla run abort{}", part[..end].trim_end_matches('.'));
                // Fill the one choice `<a|b|c>` with each alternative.
                let alternatives: Vec<String> = match (command.find('<'), command.find('>')) {
                    (Some(a), Some(b)) if command[a..b].contains('|') => command[a + 1..b]
                        .split('|')
                        .map(|alt| format!("{}{alt}{}", &command[..a], &command[b + 1..]))
                        .collect(),
                    _ => vec![command.clone()],
                };
                for c in alternatives {
                    let words = filled(&c).pop().expect("one command");
                    let cli = crate::Cli::try_parse_from(&words)
                        .unwrap_or_else(|e| panic!("does not parse: {c}\n{e}"));
                    let crate::Command::Run(crate::run::RunCmd::Abort(a)) = cli.command else {
                        panic!("not `dla run abort`: {c}");
                    };
                    let blocker = a.blocker.as_deref().expect("a blocker");
                    abort_rule::check_blocker(
                        blocker,
                        a.reason.as_deref(),
                        a.code.as_deref(),
                        a.evidence.as_deref(),
                    )
                    .unwrap_or_else(|e| panic!("refused as printed: {c}\n{e:?}"));
                    seen.push(blocker.to_owned());
                }
            }
        }
        // Every kind is offered, and the refusal with its code.
        for kind in abort_rule::BLOCKER_KINDS {
            assert!(
                seen.iter().any(|k| k == kind),
                "{kind} is never offered: {seen:?}"
            );
        }
    }
}
