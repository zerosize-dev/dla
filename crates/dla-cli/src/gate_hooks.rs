//! The hook entry points of `dla gate`: `stop-hook`, `read-hook`, `write-hook` and
//! `bash-hook`.
//!
//! Claude Code runs these as command hooks and pipes the event JSON on stdin. They never
//! take `--run`: the project comes from the event's `cwd` (the git toplevel, else the
//! directory itself) and the run from `<project>/.dla/current`. With no active run they
//! allow silently.
//!
//! The PreToolUse gates fail closed: input that cannot be read, or a panic, ends in exit
//! 2 with a message. The stop hooks fail open: a failure prints a note on stderr and exits
//! 0, so a broken hook never traps a session. Hooks are a guard rail. `Bash`, `Grep` and
//! `@file` mentions reach the same files by other routes, and the guarantee is the
//! integrity seals inside `dla` (see `dla_core::integrity`).

use std::{
    io::Read,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
};

use dla_core::{
    RunState, RunView,
    gate::{self, GateTarget, Missing},
    ids::valid_worker_name,
    state::{self, DLA_DIR, RunStatus, Stage},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::git;

/// Largest hook input read from stdin. A `Write` of a very large file is the only thing
/// that gets near it; anything bigger is refused as malformed.
const MAX_INPUT: u64 = 32 * 1024 * 1024;

/// Consecutive failing stop attempts with an unchanged digest before the hook lets the
/// session stop and stamps the run (or the worker) instead.
pub const STOP_LIMIT: u32 = 3;

/// How long a registered `dla` command may keep the stop hook from counting a stop attempt:
/// the same command running for longer than this is taken for hung, and the hook goes back
/// to counting attempts and stamping.
pub const RUNNING_COMMAND_LIMIT_SECS: i64 = 30 * 60;

/// The longest block reason handed back to the model, in bytes.
const MAX_REASON: usize = 1000;

/// File names the read gate protects until the classify gate has passed.
const LOCKED_SUFFIXES: [&str; 4] = [
    "-archetypes.md",
    "known-leaks.md",
    "archetypes.toml",
    "known-leaks.toml",
];

/// Which hook entry point to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hook {
    /// Stop (`subagent` false) or SubagentStop (`subagent` true).
    Stop {
        /// SubagentStop: gate the worker named in the subagent transcript.
        subagent: bool,
    },
    /// PreToolUse for Read, Grep, Glob (and Bash text).
    Read,
    /// PreToolUse for Write, Edit, NotebookEdit (and Bash text).
    Write,
    /// PreToolUse for Bash: both checks.
    Bash,
}

impl Hook {
    fn pre_tool_use(self) -> bool {
        !matches!(self, Hook::Stop { .. })
    }
}

/// What a hook prints and how it exits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookOut {
    /// Printed on stdout (empty for an allow).
    pub stdout: String,
    /// Printed on stderr.
    pub stderr: String,
    /// Process exit code.
    pub code: u8,
}

impl HookOut {
    fn allow() -> Self {
        Self {
            stdout: String::new(),
            stderr: String::new(),
            code: 0,
        }
    }

    fn deny(reason: &str) -> Self {
        Self {
            stdout: json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": reason,
                }
            })
            .to_string(),
            stderr: String::new(),
            code: 0,
        }
    }

    fn block(reason: &str) -> Self {
        Self {
            stdout: json!({"decision": "block", "reason": reason}).to_string(),
            stderr: String::new(),
            code: 0,
        }
    }

    /// PreToolUse failure: exit 2, the message on stderr is shown to the model.
    fn fail_closed(why: &str) -> Self {
        Self {
            stdout: String::new(),
            stderr: format!(
                "dla gate: {why}. The call is blocked because the gate cannot tell whether it is allowed."
            ),
            code: 2,
        }
    }

    /// Stop failure: a note, and the session may stop.
    fn fail_open(why: &str) -> Self {
        Self {
            stdout: String::new(),
            stderr: format!("dla gate: {why}; the stop is allowed"),
            code: 0,
        }
    }
}

/// The fields of the hook event that the gates read. Unknown fields are ignored.
#[derive(Debug, Default, Deserialize)]
struct Input {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    tool_name: Option<String>,
    #[serde(default)]
    tool_input: Option<Value>,
    #[serde(default)]
    agent_transcript_path: Option<String>,
    /// Set on every hook call made inside a subagent (absent in the main session).
    #[serde(default)]
    agent_id: Option<String>,
    /// The main session's transcript. A subagent's own transcript sits next to it, see
    /// [`subagent_transcript`].
    #[serde(default)]
    transcript_path: Option<String>,
}

impl Input {
    fn field(&self, name: &str) -> Option<&str> {
        self.tool_input.as_ref()?.get(name)?.as_str()
    }
}

/// Runs a hook: reads stdin, never panics out. `project_arg` is the global `--project`.
pub fn run(project_arg: Option<&Path>, hook: Hook) -> HookOut {
    let mut text = String::new();
    let read = std::io::stdin()
        .lock()
        .take(MAX_INPUT + 1)
        .read_to_string(&mut text);
    run_with(project_arg, hook, read.map(|_| text))
}

/// [`run`] with the stdin text (or the read error) given, for tests.
pub fn run_with(project_arg: Option<&Path>, hook: Hook, stdin: std::io::Result<String>) -> HookOut {
    let result = catch_unwind(AssertUnwindSafe(|| inner(project_arg, hook, stdin)));
    match result {
        Ok(Ok(out)) => out,
        Ok(Err(why)) => fail(hook, &why),
        Err(p) => {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_owned());
            fail(hook, &format!("internal error ({msg})"))
        }
    }
}

fn fail(hook: Hook, why: &str) -> HookOut {
    if hook.pre_tool_use() {
        HookOut::fail_closed(why)
    } else {
        HookOut::fail_open(why)
    }
}

fn inner(
    project_arg: Option<&Path>,
    hook: Hook,
    stdin: std::io::Result<String>,
) -> Result<HookOut, String> {
    if std::env::var_os("DLA_HOOK_TEST_PANIC").is_some() {
        // Lets the tests prove the panic path of the gates (never set outside tests).
        panic!("forced by DLA_HOOK_TEST_PANIC");
    }
    let text = stdin.map_err(|e| format!("cannot read the hook input: {e}"))?;
    if text.len() as u64 > MAX_INPUT {
        return Err("the hook input is larger than 32 MB".to_owned());
    }
    let input: Input =
        serde_json::from_str(&text).map_err(|e| format!("malformed hook input: {e}"))?;
    match hook {
        Hook::Stop { subagent } => stop(project_arg, &input, subagent),
        Hook::Read => pre_tool(project_arg, &input, false, true),
        Hook::Write => pre_tool(project_arg, &input, true, false),
        Hook::Bash => pre_tool(project_arg, &input, true, true),
    }
}

// ----------------------------------------------------------------- locating

/// A run found from the hook's `cwd`.
struct Found {
    project: PathBuf,
    run_dir: PathBuf,
    /// `None` when `state.json` cannot be read.
    state: Option<RunState>,
}

impl Found {
    /// A run in progress. An unreadable state counts as active for the write gate (fail
    /// closed) and is handled by the callers that need the state.
    fn active(&self) -> bool {
        self.state
            .as_ref()
            .is_none_or(|s| s.status == RunStatus::Active)
    }
}

fn project_candidates(project_arg: Option<&Path>, input: &Input) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(p) = project_arg {
        out.push(std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()));
        return out;
    }
    let cwd = input
        .cwd
        .as_deref()
        .filter(|c| !c.trim().is_empty())
        .map(|c| PathBuf::from(c.replace('\\', "/")))
        .or_else(|| std::env::current_dir().ok());
    if let Some(cwd) = cwd {
        out.push(git::find_root(&cwd).unwrap_or(cwd));
    }
    if let Some(env) = std::env::var_os("CLAUDE_PROJECT_DIR").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env);
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// The project and current run for the event, or `None` when there is no run.
fn find_run(project_arg: Option<&Path>, input: &Input) -> Result<Option<Found>, String> {
    for project in project_candidates(project_arg, input) {
        let run_id = match state::read_current(&project) {
            Ok(Some(id)) => id,
            Ok(None) => continue,
            Err(e) => return Err(format!("cannot read .dla/current: {e}")),
        };
        if run_id.contains(['/', '\\']) || run_id.starts_with('.') {
            continue;
        }
        let run_dir = state::run_dir(&project, &run_id);
        if !run_dir.is_dir() {
            continue;
        }
        let state = RunState::load(&run_dir).ok();
        return Ok(Some(Found {
            project,
            run_dir,
            state,
        }));
    }
    Ok(None)
}

// ------------------------------------------------------------ path handling

fn slash(s: &str) -> String {
    s.replace('\\', "/")
}

fn has_drive(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn is_absolute(p: &str) -> bool {
    p.starts_with('/') || has_drive(p)
}

/// Git Bash and WSL spell `C:/x` as `/c/x` or `/mnt/c/x`; both become `c:/x`.
fn unmsys(p: &str) -> String {
    for prefix in ["/mnt/", "/"] {
        if let Some(rest) = p.strip_prefix(prefix) {
            let b = rest.as_bytes();
            if b.len() >= 2
                && b[0].is_ascii_alphabetic()
                && b[1] == b'/'
                && (prefix == "/mnt/" || cfg!(windows))
            {
                return format!("{}:{}", &rest[..1], &rest[1..]);
            }
        }
    }
    p.to_owned()
}

/// Resolves `.` and `..` lexically in a `/`-separated absolute path.
fn lexical(p: &str) -> String {
    let (root, rest) = if has_drive(p) {
        (&p[..2], &p[2..])
    } else {
        ("", p)
    };
    let mut parts: Vec<&str> = Vec::new();
    for c in rest.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    format!("{root}/{}", parts.join("/"))
}

/// Resolves symlinks in the longest existing prefix of `p` and appends the rest.
fn real(p: &str) -> String {
    let mut rest: Vec<String> = Vec::new();
    let mut cur = PathBuf::from(p);
    loop {
        if let Ok(c) = std::fs::canonicalize(&cur) {
            let mut out = slash(&c.to_string_lossy());
            if let Some(stripped) = out.strip_prefix("//?/") {
                out = stripped.to_owned();
            }
            out.truncate(out.trim_end_matches('/').len());
            for r in rest.iter().rev() {
                out.push('/');
                out.push_str(r);
            }
            if out.is_empty() {
                out.push('/');
            }
            return out;
        }
        let Some(name) = cur.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            return p.to_owned();
        };
        rest.push(name);
        if !cur.pop() {
            return p.to_owned();
        }
    }
}

/// A path as the gates compare it: `/` separators, absolute against `cwd`, `..` and
/// symlinks resolved. On Windows (and for drive paths) the comparison ignores case.
fn normalize(path: &str, cwd: &str) -> String {
    let mut p = slash(path.trim());
    if let Some(s) = p.strip_prefix("//?/") {
        p = s.to_owned();
    }
    let p = unmsys(&p);
    let abs = if is_absolute(&p) {
        p
    } else {
        format!("{}/{p}", slash(cwd).trim_end_matches('/'))
    };
    let abs = lexical(&unmsys(&abs));
    fold(&real(&abs))
}

fn fold(p: &str) -> String {
    if cfg!(windows) || has_drive(p) {
        p.to_lowercase()
    } else {
        p.to_owned()
    }
}

fn base_name(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

// ------------------------------------------------------------- PreToolUse

fn cwd_of(input: &Input, project: &Path) -> String {
    input
        .cwd
        .clone()
        .filter(|c| !c.trim().is_empty())
        .unwrap_or_else(|| slash(&project.to_string_lossy()))
}

fn pre_tool(
    project_arg: Option<&Path>,
    input: &Input,
    write: bool,
    read: bool,
) -> Result<HookOut, String> {
    let Some(found) = find_run(project_arg, input)? else {
        return Ok(HookOut::allow());
    };
    let tool = input.tool_name.as_deref().unwrap_or("");
    if write
        && found.active()
        && let Some(why) = check_write(input, tool, &found)
    {
        return Ok(HookOut::deny(&why));
    }
    if read
        && let Some(state) = found
            .state
            .as_ref()
            .filter(|s| s.status == RunStatus::Active)
        && !state.stage_passed(Stage::Classify)
        && !worker_passed_classify(input, state)
        && let Some(why) = check_read(input, tool, &found)
    {
        return Ok(HookOut::deny(&why));
    }
    Ok(HookOut::allow())
}

/// The reason to deny a write, or `None`.
fn check_write(input: &Input, tool: &str, found: &Found) -> Option<String> {
    match tool {
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            let path = input
                .field("file_path")
                .or_else(|| input.field("notebook_path"))
                .or_else(|| input.field("path"))?;
            protected_path(path, input, found)
        }
        "Bash" => bash_write(input.field("command")?, found),
        _ => None,
    }
}

fn dla_dir_of(found: &Found) -> String {
    let project = slash(&found.project.to_string_lossy());
    fold(&real(&lexical(&unmsys(&format!(
        "{}/{DLA_DIR}",
        project.trim_end_matches('/')
    )))))
}

/// True for `<run>/harness/H<n>/driver/<file>`: the one place under `.dla/` where the skill
/// has the model edit a file (the generated driver whose `DLA-HOOK` bodies it fills in).
/// `rest` is the path below `.dla/`, with `/` separators and no `..`.
fn editable_rest(rest: &str) -> bool {
    let comps: Vec<&str> = rest.split('/').collect();
    comps.len() >= 5
        && comps
            .iter()
            .all(|c| !c.is_empty() && *c != "." && *c != "..")
        && comps[1].eq_ignore_ascii_case("harness")
        // `normalize` lowercases paths on case-insensitive filesystems (Windows, macOS),
        // so the harness directory can read `h1` there.
        && comps[2]
            .strip_prefix(['H', 'h'])
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        && comps[3].eq_ignore_ascii_case("driver")
}

/// Denies a path under `<project>/.dla/` that is not a driver file. Everything else there is
/// written by `dla`: the ledger, the state, the coverage manifest and the report (sealed),
/// and the files the gates read (`trend/`, `series/`, `gate/`, `integrity/`, `bundle/`,
/// `intervene/`, the harness output and every evidence file), which no seal covers.
fn protected_path(path: &str, input: &Input, found: &Found) -> Option<String> {
    let norm = normalize(path, &cwd_of(input, &found.project));
    let dla_dir = dla_dir_of(found);
    let rest = norm.strip_prefix(&format!("{dla_dir}/"))?;
    if editable_rest(rest) {
        return None;
    }
    let name = base_name(rest);
    Some(format!(
        "{name} under .dla/ is written by dla only. Use the dla commands (dla ledger ..., dla report, dla run ...). The only files there you edit are the harness driver files (.dla/<run>/harness/H<n>/driver/). Protected run files edited by hand fail the integrity check and the report says INCOMPLETE; the files the gates read (trend, series, gate, bundle, intervene, harness output) are not sealed, so an edit there is refused here."
    ))
}

// ----------------------------------------------------------- Bash, writing

fn word_basename(w: &str) -> String {
    let w = w.trim_matches(['"', '\'']);
    let b = w.rsplit(['/', '\\']).next().unwrap_or(w);
    b.to_ascii_lowercase()
}

fn is_dla_word(w: &str) -> bool {
    matches!(word_basename(w).as_str(), "dla" | "dla.exe")
}

/// Splits a command line at `&&`, `||`, `;`, `|` and newlines (quotes are not tracked:
/// this is a best-effort check).
fn segments(cmd: &str) -> Vec<&str> {
    cmd.split(['\n', ';', '|', '&'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

/// The first word of a segment, past `VAR=value` assignments.
fn first_word(seg: &str) -> &str {
    seg.split_whitespace()
        .find(|w| !(w.contains('=') && !w.starts_with(['/', '.', '"', '\''])))
        .unwrap_or("")
}

/// True when the text names the `.dla` directory: `.dla/`, `.dla\`, or `.dla` as a whole word.
fn mentions_dla(s: &str) -> bool {
    let mut from = 0;
    while let Some(i) = s[from..].find(".dla") {
        let at = from + i;
        let before_ok = s[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '-'));
        let after = s[at + 4..].chars().next();
        let after_ok = after.is_none_or(|c| matches!(c, '/' | '\\' | '\'' | '"' | ' ' | '\t'));
        if before_ok && after_ok {
            return true;
        }
        from = at + 4;
    }
    false
}

/// True when every word of the segment that names `.dla` points at a driver file (see
/// [`editable_rest`]).
fn only_driver_paths(seg: &str) -> bool {
    let mut any = false;
    for w in seg.split_whitespace() {
        let w = w
            .trim_matches(['"', '\'', '>', '<', '(', ')'])
            .replace('\\', "/");
        if !mentions_dla(&w) {
            continue;
        }
        any = true;
        let Some(i) = w.rfind(".dla/") else {
            return false;
        };
        let leading = &w[..i];
        if leading.contains("..") || !(leading.is_empty() || leading.ends_with('/')) {
            return false;
        }
        if !editable_rest(&w[i + 5..]) {
            return false;
        }
    }
    any
}

/// Targets of `>` and `>>` redirections in a segment.
fn redirect_targets(seg: &str) -> Vec<String> {
    let bytes = seg.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'>' {
            let mut j = i + 1;
            if j < bytes.len() && bytes[j] == b'>' {
                j += 1;
            }
            // `2>&1` and `>&2` duplicate a descriptor, they write no file.
            if j < bytes.len() && bytes[j] == b'&' {
                i = j + 1;
                continue;
            }
            let rest = seg[j..].trim_start();
            let target: String = rest
                .trim_start_matches(['"', '\''])
                .chars()
                .take_while(|c| !c.is_whitespace() && !matches!(c, ';' | '|' | '&' | '"' | '\''))
                .collect();
            if !target.is_empty() {
                out.push(target);
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

const WRITE_WORDS: [&str; 9] = [
    "tee", "cp", "mv", "rm", "truncate", "dd", "install", "ln", "rsync",
];
const INTERPRETERS: [&str; 8] = [
    "python", "python3", "python2", "node", "perl", "ruby", "php", "pwsh",
];
const SCRIPT_WRITES: [&str; 12] = [
    "write", "unlink", "remove", "rename", "truncate", "shutil", "system(", "append", "'w'",
    "\"w\"", "'a'", "\"a\"",
];

/// Best-effort check of a Bash command that names `.dla/` together with a write form.
/// Commands whose first word is `dla` (or the shim) are exempt, except that a redirection
/// out of them into `.dla/` is not.
fn bash_write(cmd: &str, found: &Found) -> Option<String> {
    let _ = found;
    for seg in segments(cmd) {
        let from_dla = is_dla_word(first_word(seg));
        let bad_redirect = redirect_targets(seg)
            .iter()
            .any(|t| mentions_dla(t) && !only_driver_paths(t));
        let mut bad = bad_redirect;
        if !from_dla && !bad && mentions_dla(seg) && !only_driver_paths(seg) {
            let lower = seg.to_ascii_lowercase();
            let words: Vec<String> = lower.split_whitespace().map(word_basename).collect();
            bad = words.iter().any(|w| WRITE_WORDS.contains(&w.as_str()))
                || (words.iter().any(|w| w == "sed")
                    && lower
                        .split_whitespace()
                        .any(|w| w.starts_with("-i") || w == "--in-place"))
                || (words.iter().any(|w| INTERPRETERS.contains(&w.as_str()))
                    && SCRIPT_WRITES.iter().any(|k| lower.contains(k)));
        }
        if bad {
            return Some(
                "This command writes under .dla/, which dla writes by itself. Use the dla commands (dla ledger ..., dla report, dla run ...). This check is best effort; the seals dla keeps on the run files make an edit visible and the report says INCOMPLETE."
                    .to_owned(),
            );
        }
    }
    None
}

// ------------------------------------------------------------ read gate

fn locked_name(s: &str) -> bool {
    let lower = s.to_ascii_lowercase().replace('\\', "/");
    LOCKED_SUFFIXES.iter().any(|n| lower.contains(n))
}

/// The transcript of the subagent a PreToolUse call runs in. SubagentStop names it
/// (`agent_transcript_path`); a PreToolUse call carries only `agent_id` and the main
/// session's `transcript_path`, and the subagent's file is
/// `<dir of the main transcript>/<its stem>/subagents/agent-<agent_id>.jsonl` (the layout
/// the Claude Code reference shows for SubagentStop; see docs/VERIFY.md).
fn subagent_transcript(input: &Input) -> Option<PathBuf> {
    if let Some(p) = input.agent_transcript_path.as_deref() {
        return Some(expand_home(p));
    }
    let id = input.agent_id.as_deref().filter(|i| !i.is_empty())?;
    let main = expand_home(input.transcript_path.as_deref()?);
    let stem = main.file_stem()?;
    let name = if id.starts_with("agent-") {
        format!("{id}.jsonl")
    } else {
        format!("agent-{id}.jsonl")
    };
    Some(main.parent()?.join(stem).join("subagents").join(name))
}

/// True when the call runs in a subagent whose worker passed the classify gate itself
/// (`dla --worker <name> gate check --stage classify`). The worker is found as the
/// SubagentStop gate finds it: the last `--worker <name>` on a `dla` command of the
/// subagent's transcript. A call that is not in a subagent, or whose worker cannot be
/// identified, gets the core's rule.
fn worker_passed_classify(input: &Input, state: &RunState) -> bool {
    input.agent_id.is_some()
        && subagent_transcript(input)
            .and_then(|p| worker_from_transcript(&p.to_string_lossy()))
            .is_some_and(|w| state.worker_stage_passed(&w, Stage::Classify))
}

const READ_REASON: &str = "The archetype and known-leak tables unlock after the classify gate, so that the first hypotheses come from the evidence and not from a list. Run `dla gate check --stage classify`; it lists what is still missing.";

/// The reason to deny a read of the archetype files before the classify gate, or `None`.
fn check_read(input: &Input, tool: &str, found: &Found) -> Option<String> {
    let _ = found;
    let hit = match tool {
        "Read" => input
            .field("file_path")
            .or_else(|| input.field("path"))
            .is_some_and(|p| {
                let b = base_name(&slash(p)).to_ascii_lowercase();
                LOCKED_SUFFIXES
                    .iter()
                    .any(|n| b.ends_with(n) || b == n.trim_start_matches('-'))
            }),
        "Grep" => ["path", "glob"]
            .iter()
            .any(|k| input.field(k).is_some_and(locked_name)),
        "Glob" => ["pattern", "path"]
            .iter()
            .any(|k| input.field(k).is_some_and(locked_name)),
        "Bash" => input.field("command").is_some_and(locked_name),
        _ => false,
    };
    hit.then(|| READ_REASON.to_owned())
}

// ------------------------------------------------------------------ stop

/// What "no change" means for a stop attempt: the ledger lines, the slice lines and the
/// missing items. A worker's digest counts its own slice only, so a sibling's writes do not
/// reset its counter.
fn digest_of(view: &RunView, missing: &[Missing], worker: Option<&str>) -> String {
    // Over the actions: a trend that finishes in the background adds columns that wait on an
    // open item and changes nothing the model must do, so it does not restart the count.
    // A parked item is not part of it: it is never asked for.
    let (demand, _) = split_parked(missing);
    let acts = gate::actions(&demand);
    let mut ids: Vec<String> = acts
        .list
        .iter()
        .map(|m| format!("{}:{}", m.kind, m.id))
        .collect();
    ids.sort();
    let slice_lines: u64 = view
        .slices
        .iter()
        .filter(|s| worker.is_none_or(|w| s.worker == w))
        .map(|s| s.lines)
        .sum();
    let mut h = Sha256::new();
    // The ledger's length counts what the model did (findings, answers, moves, open items, harness
    // runs), not the trend and residual records that commands finishing in the background write.
    let decided = view
        .ledger
        .lines()
        .iter()
        .filter(|l| {
            !matches!(&l.record, dla_core::Record::Evidence(e)
            if matches!(
                e.kind,
                dla_core::EvidenceKind::GrowthSeries
                    | dla_core::EvidenceKind::UnitCountSeries
                    | dla_core::EvidenceKind::Residual
            ))
        })
        .count();
    h.update(format!("{decided}:{slice_lines}:"));
    h.update(ids.join(","));
    hex::encode(h.finalize())
}

fn clip(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut cut = max;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
    s
}

/// `N of M budget minutes remain`, from the nearest deadline (the worker's, in a worker, and
/// the run's). Above the shared floor it says to keep measuring and never to ask or close,
/// unless a command was refused for time with nothing smaller that fits: that counts as being
/// at the floor.
/// At or under the floor, or once the run's deadline has passed, the core of an interactive
/// run is told to ask the user once whether to extend (`dla run extend`) and to close what
/// is open only if the user declines or does not answer; a worker (after its own deadline,
/// or under the floor) and an unattended run are told to close what is open with a reason
/// and a remedy, since neither extends.
fn budget_note(state: &RunState, worker: Option<&str>, run_dir: &Path) -> String {
    let minutes = |deadline: chrono::DateTime<chrono::Utc>| {
        u64::try_from((deadline - state::now_utc()).num_seconds()).unwrap_or(0) / 60
    };
    let total = state.budget.seconds / 60;
    let run_left = minutes(state.budget.deadline);
    let mut deadline = state.budget.deadline;
    if let Some(w) = worker.and_then(|w| state.worker(w)) {
        deadline = deadline.min(w.deadline);
    }
    let left = minutes(deadline);
    let asks_first = worker.is_none() && !dla_core::toolctx::is_unattended(state);
    let close = "close what is open with a reason and a remedy";
    let extend_first = "ask the user once whether to extend the budget (dla run extend <dur>); if the user declines or does not answer, close what is open with a reason and a remedy";
    if run_left == 0 {
        let next = if asks_first { extend_first } else { close };
        format!("The {total} budget minutes are spent: {next}.")
    } else if left == 0 {
        format!(
            "This worker's time is spent ({run_left} of {total} run budget minutes remain): {close}."
        )
    } else if gate::budget_over_floor(state, worker).is_some() {
        if dla_core::toolctx::nothing_fits_since(run_dir, worker, state.budget.started_at) {
            let next = if asks_first { extend_first } else { close };
            format!(
                "{left} of {total} budget minutes remain, but a command was refused with nothing smaller that fits: {next}."
            )
        } else {
            format!(
                "{left} of {total} budget minutes remain: measure what is open instead of stopping."
            )
        }
    } else if asks_first {
        format!(
            "{left} of {total} budget minutes remain, too few to start another measurement: {extend_first}."
        )
    } else {
        format!(
            "{left} of {total} budget minutes remain, too few to start another measurement: {close}."
        )
    }
}

/// The open item that holds a stop: the budget is over its floor, no command was refused for
/// time with nothing smaller that fits, and the final gate lists an open `queue` or, with no
/// queue, growth that was measured and not decided: a `growth` item (a closed finding, or a
/// detector lead, whose fix is the commands that decide it), or a `finding` item of a finding
/// still open whose growth no alloc-test decided ([`dla_core::grown::grown_unmeasured`]; its
/// fix is then the commands of that growth). A queue wins when both are listed.
/// A stop attempt then is not counted toward [`STOP_LIMIT`]: the run has time and ranked
/// candidates or measured growth it never decided, so giving up three times is no reason to
/// let it end. Other findings and open items never hold a stop, and neither does a queue that
/// closed (`intake.workload` resolved unresolved), because then none is listed.
fn held_item(
    state: Option<&RunState>,
    worker: Option<&str>,
    run_dir: &Path,
    missing: &[Missing],
) -> Option<Missing> {
    let state = state?;
    gate::budget_over_floor(state, worker)?;
    if dla_core::toolctx::nothing_fits_since(run_dir, worker, state.budget.started_at) {
        return None;
    }
    if let Some(m) = missing
        .iter()
        .find(|m| m.kind == "queue")
        .or_else(|| missing.iter().find(|m| m.kind == "growth"))
    {
        return Some(m.clone());
    }
    // A finding still open is listed as a `finding` item; its growth, when measured and not
    // decided, holds the stop like a closed one does.
    if !missing.iter().any(|m| m.kind == "finding") {
        return None;
    }
    let view = RunView::load_for(run_dir, worker).ok()?;
    let grown = dla_core::grown::grown_unmeasured(&view);
    missing
        .iter()
        .filter(|m| m.kind == "finding")
        .find_map(|m| grown.iter().find(|g| g.finding.to_string() == m.id))
        .map(|g| Missing {
            kind: "growth".to_owned(),
            id: g.finding.to_string(),
            description: g.grew_text(),
            fix: g.commands().join("   then   "),
        })
}

/// What a held stop offers when nothing can be measured: the command that ends the run on a
/// blocker, runnable as printed for each kind it lists. A refusal blocker also needs its `--code`;
/// it is left to the `budget-left` refusal of `dla run abort`, which prints both forms, because
/// the hook's text has a limit and the item texts after this note get only the room that is left.
/// A worker runs its slice: ending the whole run is not its call, so it is offered none.
pub(crate) fn abort_offer(worker: Option<&str>) -> String {
    if worker.is_some() {
        String::new()
    } else {
        format!(
            " Only a recorded failure ends it: {}.",
            dla_core::abort_rule::ABORT_BLOCKER_COMMAND
        )
    }
}

/// The line that says a stop was not counted, and what to do instead.
fn held_note(state: &RunState, worker: Option<&str>, held: &Missing) -> String {
    let (left, total) = gate::budget_over_floor(state, worker).unwrap_or((0, 0));
    let end = abort_offer(worker);
    if held.kind == "growth" {
        // The fix is the commands in order; the first is the one to run now, without its comment.
        let first = held.fix.split("   then   ").next().unwrap_or(&held.fix);
        let first = clip(
            first
                .split("   (")
                .next()
                .unwrap_or(first)
                .trim()
                .to_owned(),
            240,
        );
        return format!(
            "This stop is not counted: {left} of {total} budget minutes remain and growth that was measured is not decided ({}). Run {first}.{end}",
            held.id
        );
    }
    // The fix lists the whole round (generate, fill, run, trend); the next batch is its first command.
    let fix = held.fix.split(", ").next().unwrap_or(&held.fix);
    let fix = clip(fix.to_owned(), 240);
    format!(
        "This stop is not counted: {left} of {total} budget minutes remain and the {} queue is open. Run its next batch ({fix}).{end}",
        held.id
    )
}

/// The missing items split into what the hook asks for and the parked items (the tool failed at
/// twice, or its tools could not be installed).
fn split_parked(missing: &[Missing]) -> (Vec<Missing>, Vec<Missing>) {
    missing
        .iter()
        .cloned()
        .partition(|m| m.kind != gate::TOOL_FAILED_KIND)
}

/// The line that names the items left open and not asked for (at most five ids of each cause).
fn parked_line(parked: &[Missing]) -> String {
    let (no_tools, runs): (Vec<&Missing>, Vec<&Missing>) =
        parked.iter().partition(|m| gate::parked_for_install(m));
    let ids = |items: &[&Missing]| {
        let shown: Vec<&str> = items.iter().take(5).map(|m| m.id.as_str()).collect();
        format!(
            "{}{}",
            shown.join(", "),
            if items.len() > shown.len() {
                format!(", and {} more", items.len() - shown.len())
            } else {
                String::new()
            }
        )
    };
    let mut parts = Vec::new();
    if !runs.is_empty() {
        parts.push(format!(
            "{} item(s) are left open and not asked for: a capture wrote no usable file in two runs with the same driver at each ({}). They stay in the report as not measured (a changed driver or a larger timeout_secs asks for them again).",
            runs.len(),
            ids(&runs)
        ));
    }
    if !no_tools.is_empty() {
        parts.push(format!(
            "{} item(s) are left open and not asked for: the tools their capture needs could not be installed ({}). They stay in the report as not measured (a successful `dla install` of the tools asks for them again).",
            no_tools.len(),
            ids(&no_tools)
        ));
    }
    parts.push("Spend the time on the items below.".to_owned());
    parts.join(" ")
}

fn block_reason(
    missing: &[Missing],
    worker: Option<&str>,
    state: Option<&RunState>,
    run_dir: &Path,
) -> String {
    let full = match worker {
        Some(w) => format!("dla --worker {w} gate check --final"),
        None => "dla gate check --final".to_owned(),
    };
    // Parked items are not asked for: they are named in one line and take no
    // slot of the list, no part of the count and no part of the digest.
    let (demand, parked) = split_parked(missing);
    let missing_all = demand.as_slice();
    // The model reads the count: it is the number of actions, not of everything that waits.
    let acts = gate::actions(missing_all);
    let missing = acts.list.as_slice();
    let mut s = format!(
        "dla: {} item(s) are still missing before this {} can stop{}.",
        missing.len(),
        if worker.is_some() { "worker" } else { "run" },
        if acts.dependents > 0 {
            format!(" ({} more wait on them)", acts.dependents)
        } else {
            String::new()
        }
    );
    if let Some(st) = state {
        s.push('\n');
        s.push_str(&budget_note(st, worker, run_dir));
        if let Some(q) = held_item(state, worker, run_dir, missing_all) {
            s.push('\n');
            s.push_str(&held_note(st, worker, &q));
        }
    }
    if !parked.is_empty() {
        s.push('\n');
        s.push_str(&parked_line(&parked));
    }
    let tail = format!("\nThe full list: {full}");
    // The budget line (above) and the pointer to the full list always survive: the item
    // texts are clipped first, to what is left of the limit.
    let mut items = String::new();
    for m in missing.iter().take(3) {
        items.push_str(&format!(
            "\n- {}: {} Fix: {}",
            m.id,
            m.description.trim_end(),
            m.fix
        ));
    }
    let room = MAX_REASON.saturating_sub(s.len() + tail.len());
    if items.len() > room {
        items = clip(items, room.saturating_sub(3));
        items.push_str("...");
    }
    s.push_str(&items);
    s.push_str(&tail);
    clip(s, MAX_REASON)
}

fn stop(project_arg: Option<&Path>, input: &Input, subagent: bool) -> Result<HookOut, String> {
    let Some(found) = find_run(project_arg, input)? else {
        return Ok(HookOut::allow());
    };
    // An aborted run holds the stop of the main session while a confirmed finding has no
    // verification record: an abort does not skip the verifier.
    if !subagent
        && found
            .state
            .as_ref()
            .is_some_and(|s| s.status == RunStatus::Aborted)
    {
        return stop_aborted(&found);
    }
    let Some(state) = found
        .state
        .as_ref()
        .filter(|s| s.status == RunStatus::Active)
    else {
        return Ok(HookOut::allow());
    };
    if subagent {
        let Some(path) = input.agent_transcript_path.as_deref() else {
            return Ok(HookOut::allow());
        };
        let Some(worker) = worker_from_transcript(path) else {
            return Ok(HookOut::allow());
        };
        if state.worker(&worker).is_none() {
            return Ok(HookOut::allow());
        }
        return stop_worker(&found, &worker);
    }
    stop_core(&found)
}

/// The stop of an aborted run: held, within [`STOP_LIMIT`] attempts with the same findings
/// unverified, while a confirmed finding has no verification record. The run keeps its status
/// (an abort is not stamped incomplete); after the limit the stop is allowed with a note.
fn stop_aborted(found: &Found) -> Result<HookOut, String> {
    let view = RunView::load(&found.run_dir).map_err(|e| format!("cannot load the run: {e}"))?;
    let ids = dla_core::abort_rule::unverified_confirmed(&view);
    if ids.is_empty() {
        return Ok(HookOut::allow());
    }
    if let Some(reason) = running_command(&found.run_dir, None) {
        return Ok(HookOut::block(&reason));
    }
    let digest = format!(
        "aborted-unverified:{}",
        ids.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",")
    );
    let n = RunState::update(&found.run_dir, |s| {
        let n = if s.stop_block_digest.as_deref() == Some(digest.as_str()) {
            s.stop_blocks.saturating_add(1)
        } else {
            1
        };
        s.stop_blocks = n;
        s.stop_block_digest = Some(digest.clone());
        Ok(n)
    })
    .map_err(|e| format!("cannot update the run state: {e}"))?;
    if n >= STOP_LIMIT {
        return Ok(HookOut {
            stdout: String::new(),
            stderr: format!(
                "dla gate: {STOP_LIMIT} stop attempts with {} confirmed finding(s) of the aborted run still unverified; the stop is allowed and the report says they were not verified",
                ids.len()
            ),
            code: 0,
        });
    }
    let first = &ids[0];
    let list: Vec<String> = ids.iter().take(8).map(ToString::to_string).collect();
    let more = ids.len().saturating_sub(8);
    let reason = format!(
        "dla: this run was aborted, and {} confirmed finding(s) have no verification record: {}{}. An abort does not skip the verifier. For each: `dla bundle F`, then one `dla:verifier` subagent given only the bundle directory, the run id, F and the sha, then `dla ledger verify F --site <file:line|none> --holder <h> --mechanism \"<text>\" --label <ID|UNCLASSIFIED> --bundle <sha>`. Start with `dla bundle {first}`. Stop attempt {n} of {STOP_LIMIT}.",
        ids.len(),
        list.join(", "),
        if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        }
    );
    Ok(HookOut::block(&clip(reason, MAX_REASON)))
}

/// The `dla` command of the run that is still running (registered, its process alive and the
/// same one, started less than [`RUNNING_COMMAND_LIMIT_SECS`] ago), as the block reason that
/// tells the model to wait for it. `worker` limits it to that worker's commands.
fn running_command(run_dir: &Path, worker: Option<&str>) -> Option<String> {
    let state = RunState::load(run_dir).ok()?;
    let now = state::now_utc();
    let p = state.processes.iter().find(|p| {
        p.kind == dla_core::state::ProcessKind::Command
            && p.stopped_at.is_none()
            && worker.is_none_or(|w| p.worker.as_deref() == Some(w))
            && (now - p.started_at).num_seconds() < RUNNING_COMMAND_LIMIT_SECS
            && dla_core::proc::is_alive(p.pid)
            && (p.start_time.is_none()
                || dla_core::proc::identity_matches(
                    p,
                    dla_sample::os::process_start_time(p.pid).as_deref(),
                ))
    })?;
    let minutes = (now - p.started_at).num_seconds().max(0) / 60;
    Some(format!(
        "dla: `{}` of this run is still running (pid {}, started {}, {minutes} min ago). Wait for it in one command (`while kill -0 {} 2>/dev/null; do sleep 5; done`), then read its output and go on; this stop attempt is not counted.",
        p.command,
        p.pid,
        p.started_at.format("%H:%M:%SZ"),
        p.pid,
    ))
}

/// The stop when only items the tool failed at twice are left: nothing can be measured, so the
/// stop is allowed on the first attempt and the run is stamped INCOMPLETE with them named.
fn stop_only_parked(run_dir: &Path, parked: &[Missing]) -> Result<HookOut, String> {
    let ids: Vec<String> = parked.iter().take(5).map(|m| m.id.clone()).collect();
    // The cause is named once, whichever the items have.
    let cause = if parked.iter().any(gate::parked_for_install) {
        "captures that wrote no usable file twice or whose tools could not be installed"
    } else {
        "captures that wrote no usable file twice"
    };
    RunState::update(run_dir, |s| {
        s.stamp_stop(format!(
            "{} only {cause} are left: {}",
            gate::STOP_BLOCKED_REASON,
            ids.join(", ")
        ));
        Ok(())
    })
    .map_err(|e| format!("cannot update the run state: {e}"))?;
    Ok(HookOut {
        stdout: String::new(),
        stderr: format!(
            "dla gate: only {cause} are left; the stop is allowed and the run is INCOMPLETE with them named"
        ),
        code: 0,
    })
}

fn stop_core(found: &Found) -> Result<HookOut, String> {
    let view = RunView::load(&found.run_dir).map_err(|e| format!("cannot load the run: {e}"))?;
    let all = gate::missing(&view, GateTarget::Final, None);
    if all.is_empty() {
        return Ok(HookOut::allow());
    }
    // A command of the run is still working: the run is not stalled. Nothing is counted.
    if let Some(reason) = running_command(&found.run_dir, None) {
        return Ok(HookOut::block(&reason));
    }
    stop_after_gate(found, &view, &all)
}

/// The stop decision once the gate listed `all` and no command of the run is working.
fn stop_after_gate(found: &Found, view: &RunView, all: &[Missing]) -> Result<HookOut, String> {
    // What the hook asks for: the items the tool failed at twice are left out of every count.
    let (missing, parked) = split_parked(all);
    if missing.is_empty() {
        return stop_only_parked(&found.run_dir, &parked);
    }
    // Budget left and a queue open: the stop is blocked, not counted, and never stamped.
    if held_item(found.state.as_ref(), None, &found.run_dir, &missing).is_some() {
        return Ok(HookOut::block(&block_reason(
            all,
            None,
            found.state.as_ref(),
            &found.run_dir,
        )));
    }
    let digest = digest_of(view, &missing, None);
    let ids: Vec<String> = missing.iter().take(5).map(|m| m.id.clone()).collect();
    let stamped = RunState::update(&found.run_dir, |s| {
        let n = if s.stop_block_digest.as_deref() == Some(digest.as_str()) {
            s.stop_blocks.saturating_add(1)
        } else {
            1
        };
        s.stop_blocks = n;
        s.stop_block_digest = Some(digest.clone());
        if n >= STOP_LIMIT {
            s.stamp_stop(format!(
                "{} {STOP_LIMIT} stop attempts with no ledger change: {}",
                gate::STOP_BLOCKED_REASON,
                ids.join(", ")
            ));
        }
        Ok(n >= STOP_LIMIT)
    })
    .map_err(|e| format!("cannot update the run state: {e}"))?;
    if stamped {
        return Ok(HookOut {
            stdout: String::new(),
            stderr: format!(
                "dla gate: {STOP_LIMIT} stop attempts with no change to the ledger; the run is stamped INCOMPLETE and the stop is allowed"
            ),
            code: 0,
        });
    }
    Ok(HookOut::block(&block_reason(
        all,
        None,
        found.state.as_ref(),
        &found.run_dir,
    )))
}

fn stop_worker(found: &Found, worker: &str) -> Result<HookOut, String> {
    let view = RunView::load_for(&found.run_dir, Some(worker))
        .map_err(|e| format!("cannot load the worker's slice: {e}"))?;
    let missing = gate::missing(&view, GateTarget::Final, Some(worker));
    if missing.is_empty() {
        return Ok(HookOut::allow());
    }
    if let Some(reason) = running_command(&found.run_dir, Some(worker)) {
        return Ok(HookOut::block(&reason));
    }
    if held_item(found.state.as_ref(), Some(worker), &found.run_dir, &missing).is_some() {
        return Ok(HookOut::block(&block_reason(
            &missing,
            Some(worker),
            found.state.as_ref(),
            &found.run_dir,
        )));
    }
    let digest = digest_of(&view, &missing, Some(worker));
    // Release the slice lock before the state update.
    drop(view);
    let stalled = RunState::update(&found.run_dir, |s| {
        let n = s
            .worker_stop
            .entry(worker.to_owned())
            .or_default()
            .bump(&digest);
        if n >= STOP_LIMIT {
            if let Some(w) = s.workers.iter_mut().find(|w| w.name == worker) {
                w.stalled = true;
            }
            return Ok(true);
        }
        Ok(false)
    })
    .map_err(|e| format!("cannot update the run state: {e}"))?;
    if stalled {
        return Ok(HookOut {
            stdout: String::new(),
            stderr: format!(
                "dla gate: worker {worker} made {STOP_LIMIT} stop attempts with no change; it is marked stalled and may stop"
            ),
            code: 0,
        });
    }
    Ok(HookOut::block(&block_reason(
        &missing,
        Some(worker),
        found.state.as_ref(),
        &found.run_dir,
    )))
}

// ------------------------------------------------------------ transcripts

fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(p)
}

/// Every string under a `command` key, anywhere in a JSON value.
fn commands(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(o) => {
            for (k, x) in o {
                if k == "command"
                    && let Some(s) = x.as_str()
                {
                    out.push(s.to_owned());
                } else {
                    commands(x, out);
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| commands(x, out)),
        _ => {}
    }
}

/// The worker named by `--worker <name>` (or `--worker=<name>`) in one command that runs `dla`.
fn worker_in_command(cmd: &str) -> Option<String> {
    let words: Vec<&str> = cmd.split_whitespace().collect();
    if !words.iter().any(|w| is_dla_word(w)) {
        return None;
    }
    let mut found = None;
    for (i, w) in words.iter().enumerate() {
        let name = if let Some(v) = w.strip_prefix("--worker=") {
            Some(v)
        } else if *w == "--worker" {
            words.get(i + 1).copied()
        } else {
            None
        };
        if let Some(n) = name {
            let n = n.trim_matches(['"', '\'']);
            if valid_worker_name(n) {
                found = Some(n.to_owned());
            }
        }
    }
    found
}

/// The worker a subagent transcript belongs to: the last `--worker <name>` on a Bash
/// command that runs `dla`.
fn worker_from_transcript(path: &str) -> Option<String> {
    let text = std::fs::read_to_string(expand_home(path)).ok()?;
    let mut last = None;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let mut cmds = Vec::new();
        commands(&v, &mut cmds);
        for c in cmds {
            if let Some(w) = worker_in_command(&c) {
                last = Some(w);
            }
        }
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_handles_windows_separators_and_dots() {
        assert_eq!(
            normalize("C:\\proj\\.dla\\run\\..\\run\\state.json", "C:\\proj"),
            "c:/proj/.dla/run/state.json"
        );
        // On Windows a rooted path without a drive gets the current drive.
        let rel = normalize("a/./b/../c", "/nonexistent-root");
        assert!(rel.ends_with("/nonexistent-root/a/c"), "{rel}");
        #[cfg(unix)]
        assert_eq!(rel, "/nonexistent-root/a/c");
    }

    #[test]
    fn redirect_targets_skip_descriptor_duplication() {
        assert!(redirect_targets("dla run status 2>&1").is_empty());
        assert_eq!(
            redirect_targets("echo x >> .dla/r/ledger.jsonl"),
            [".dla/r/ledger.jsonl"]
        );
        assert_eq!(redirect_targets("echo x > \"a b\""), ["a"]);
    }

    #[test]
    fn mentions_dla_is_a_whole_directory_name() {
        assert!(mentions_dla("cat .dla/x"));
        assert!(mentions_dla("rm -rf .dla"));
        assert!(!mentions_dla("cat foo.dla.txt"));
        assert!(!mentions_dla("cat my.dla/x"));
    }

    #[test]
    fn worker_is_taken_from_a_dla_command_only() {
        assert_eq!(
            worker_in_command("dla --worker jvm ledger add --origin census"),
            Some("jvm".into())
        );
        assert_eq!(
            worker_in_command("\"/p/bin/dla\" --worker=go run status"),
            Some("go".into())
        );
        assert_eq!(worker_in_command("echo --worker jvm"), None);
    }

    #[test]
    fn locked_names() {
        assert!(locked_name("cat skills/x/references/go-archetypes.md"));
        assert!(locked_name("cat data\\Known-Leaks.toml"));
        assert!(!locked_name("cat README.md"));
    }

    #[test]
    fn editable_rest_accepts_a_lowercased_driver_path() {
        assert!(editable_rest("R1/harness/H1/driver/DlaHarness.java"));
        // What `normalize` produces on a case-insensitive filesystem.
        assert!(editable_rest("r1/harness/h1/driver/dlaharness.java"));
        assert!(!editable_rest("r1/harness/h1/out/x.json"));
        assert!(!editable_rest("r1/harness/hx/driver/a.py"));
    }

    fn item(kind: &str, id: &str, fix: &str) -> Missing {
        Missing {
            kind: kind.into(),
            id: id.into(),
            description: format!("{kind} {id}"),
            fix: fix.into(),
        }
    }

    /// One open item, a queue, and many items that wait on them.
    fn waiting(columns: usize) -> Vec<Missing> {
        let mut v = vec![
            item(
                "queue",
                "go",
                "dla harness gen --lang go --driver --next, fill the hooks",
            ),
            item("open_item", "O13", "dla ledger resolve O13 --by <F>"),
        ];
        for i in 0..columns {
            v.push(item(
                "trend_column",
                &format!("T{i}:go.heap_live"),
                "dla ledger resolve O13 --by <F>   ;   dla ledger resolve O14 --by <F>",
            ));
            v.push(item(
                "residual",
                &format!("S{i}"),
                "dla ledger resolve O13 --by <F>",
            ));
            v.push(item(
                "finding",
                &format!("F{i}"),
                "dla harness gen --lang go --driver --next",
            ));
        }
        v
    }

    #[test]
    fn items_that_wait_for_the_same_thing_are_one_action() {
        let acts = gate::actions(&waiting(40));
        // The queue, the open item: everything else waits on them.
        let kinds: Vec<&str> = acts.list.iter().map(|m| m.kind.as_str()).collect();
        assert_eq!(kinds, ["queue", "open_item"], "{acts:?}");
        assert_eq!(acts.dependents, 120);
        assert!(
            acts.list[0]
                .description
                .contains("(+40 waiting on it: F0, F1, F2, ...)")
        );
        assert!(acts.list[1].description.contains("(+80 waiting on it: "));
        // The block reason says the number of actions.
        let r = block_reason(&waiting(40), None, None, std::path::Path::new("."));
        assert!(r.contains("2 item(s) are still missing"), "{r}");
        assert!(r.contains("120 more wait on them"), "{r}");
        // An item that waits on nothing listed is its own action.
        let mut v = waiting(2);
        v.push(item(
            "trend_column",
            "T9:os.rss",
            "dla ledger resolve O99 --by <F>",
        ));
        assert_eq!(gate::actions(&v).list.len(), 3);
    }

    #[test]
    fn the_digest_follows_the_actions_and_what_was_done_not_the_dependents() {
        use dla_core::{Authority, EvidenceKind, Ledger, NewEvidence, Source, Tool};
        let state = RunState::init("/p", None, 3600, None, state::now_utc()).unwrap();
        let mut ledger = Ledger::from_text("").unwrap();
        let ev = |kind| NewEvidence {
            source: Source::Repo {
                commit: "c".into(),
                path: None,
            },
            tool: Tool {
                name: "t".into(),
                version: "1".into(),
            },
            authority: Authority::Test,
            kind,
            result: json!({}),
            raw: None,
            coverage: dla_core::evidence::EvidenceCoverage::default(),
            limitations: vec![],
            unknowns: vec![],
        };
        ledger.add_evidence(ev(EvidenceKind::StaticHit)).unwrap();
        let view = RunView::new(state.clone(), ledger, None);
        let base = digest_of(&view, &waiting(10), None);
        // More columns waiting on the same actions: the same digest.
        assert_eq!(digest_of(&view, &waiting(60), None), base);
        // An action gone: another digest.
        let mut fewer = waiting(10);
        fewer.retain(|m| m.kind != "open_item");
        assert_ne!(digest_of(&view, &fewer, None), base);
        // A trend finishing in the background does not change it; a harness run does.
        let mut l2 = view.ledger.clone();
        l2.add_evidence(ev(EvidenceKind::GrowthSeries)).unwrap();
        let v2 = RunView::new(state.clone(), l2.clone(), None);
        assert_eq!(digest_of(&v2, &waiting(10), None), base);
        l2.add_evidence(ev(EvidenceKind::Workload)).unwrap();
        let v3 = RunView::new(state, l2, None);
        assert_ne!(digest_of(&v3, &waiting(10), None), base);
    }

    fn parked(id: &str) -> Missing {
        item(gate::TOOL_FAILED_KIND, id, "none to run.")
    }

    #[test]
    fn items_the_tool_failed_at_twice_take_no_slot_no_count_and_no_part_of_the_digest() {
        let state = RunState::init("/p", None, 3600, None, state::now_utc()).unwrap();
        let view = RunView::new(state, dla_core::Ledger::from_text("").unwrap(), None);
        let live = waiting(3);
        let mut with = vec![parked("S1:capture")];
        with.extend(live.clone());
        assert_eq!(digest_of(&view, &with, None), digest_of(&view, &live, None));
        let dir = tempfile::tempdir().unwrap();
        let reason = block_reason(&with, None, None, dir.path());
        // The count and the list are the live actions: the parked one is named on its own line.
        let n = gate::actions(&live).list.len();
        assert!(
            reason.contains(&format!("dla: {n} item(s) are still missing")),
            "{reason}"
        );
        assert!(
            reason.contains("1 item(s) are left open and not asked for: a capture wrote no usable file in two runs with the same driver at each (S1:capture)"),
            "{reason}"
        );
        assert!(!reason.contains("- S1:capture"), "{reason}");
        assert!(reason.contains("- go: "), "{reason}");
        // Many of them: five ids and a count.
        let many: Vec<Missing> = (1..=7).map(|i| parked(&format!("S{i}:capture"))).collect();
        let line = parked_line(&many);
        assert!(line.contains("S5:capture, and 2 more"), "{line}");
        assert!(!line.contains("S6:capture"), "{line}");
    }

    #[test]
    fn items_whose_tools_could_not_be_installed_get_their_own_sentence_and_stamp() {
        let no_tools = |id: &str| {
            item(
                gate::TOOL_FAILED_KIND,
                id,
                "dla install dotnet-diagnostics; the capture is asked for again once it succeeds",
            )
        };
        let mixed = [parked("S1:capture"), no_tools("H2:residual-capture")];
        let line = parked_line(&mixed);
        assert!(
            line.contains("1 item(s) are left open and not asked for: a capture wrote no usable file in two runs with the same driver at each (S1:capture)."),
            "{line}"
        );
        assert!(
            line.contains("1 item(s) are left open and not asked for: the tools their capture needs could not be installed (H2:residual-capture). They stay in the report as not measured (a successful `dla install` of the tools asks for them again)."),
            "{line}"
        );
        assert!(
            line.ends_with("Spend the time on the items below."),
            "{line}"
        );
        let only = parked_line(&[no_tools("H2:residual-capture")]);
        assert!(!only.contains("in two runs"), "{only}");
        // The stamp of a stop with only such items names the cause.
        let dir = tempfile::tempdir().unwrap();
        let state = RunState::init("/p", None, 3600, None, state::now_utc()).unwrap();
        state.save(dir.path()).unwrap();
        let out = stop_only_parked(dir.path(), &[no_tools("H2:residual-capture")]).unwrap();
        assert!(
            out.stderr.contains("whose tools could not be installed"),
            "{}",
            out.stderr
        );
        let state = RunState::load(dir.path()).unwrap();
        assert!(
            format!("{state:?}")
                .contains("whose tools could not be installed are left: H2:residual-capture"),
            "{state:?}"
        );
    }

    #[test]
    fn a_stop_with_only_items_the_tool_failed_at_twice_left_is_allowed_and_stamps_them() {
        let dir = tempfile::tempdir().unwrap();
        RunState::init("/p", None, 3600, None, state::now_utc())
            .unwrap()
            .save(dir.path())
            .unwrap();
        let out =
            stop_only_parked(dir.path(), &[parked("S1:capture"), parked("S7:capture")]).unwrap();
        assert_eq!((out.code, out.stdout.as_str()), (0, ""));
        assert!(out.stderr.contains("INCOMPLETE"), "{}", out.stderr);
        let st = RunState::load(dir.path()).unwrap();
        assert_eq!(st.status, RunStatus::Incomplete);
        let why = st.incomplete_reason.unwrap();
        assert!(
            why.starts_with(&format!(
                "{} only captures that wrote no usable file twice are left: S1:capture, S7:capture",
                gate::STOP_BLOCKED_REASON
            )),
            "{why}"
        );
    }

    /// A run directory with a saved state, as the hook finds it.
    fn found_run() -> (tempfile::TempDir, Found) {
        let dir = tempfile::tempdir().unwrap();
        let st = RunState::init("/p", None, 3600, None, state::now_utc()).unwrap();
        st.save(dir.path()).unwrap();
        let found = Found {
            project: dir.path().to_path_buf(),
            run_dir: dir.path().to_path_buf(),
            state: Some(st),
        };
        (dir, found)
    }

    #[test]
    fn the_stop_with_only_a_parked_item_left_is_allowed_at_the_first_attempt() {
        let (dir, found) = found_run();
        let view = RunView::new(
            found.state.clone().unwrap(),
            dla_core::Ledger::from_text("").unwrap(),
            None,
        );
        let out = stop_after_gate(&found, &view, &[parked("S1:capture")]).unwrap();
        assert_eq!((out.code, out.stdout.as_str()), (0, ""), "{out:?}");
        let st = RunState::load(dir.path()).unwrap();
        assert_eq!(st.status, RunStatus::Incomplete);
        assert!(
            st.incomplete_reason
                .unwrap()
                .starts_with(&format!("{} only captures", gate::STOP_BLOCKED_REASON))
        );
    }

    #[test]
    fn the_stop_with_a_live_item_and_a_parked_one_blocks_and_names_the_parked_one_once() {
        let (dir, found) = found_run();
        let view = RunView::new(
            found.state.clone().unwrap(),
            dla_core::Ledger::from_text("").unwrap(),
            None,
        );
        let all = [parked("S1:capture"), item("finding", "F7", "do it.")];
        let out = stop_after_gate(&found, &view, &all).unwrap();
        assert!(out.stdout.contains("\"block\""), "{out:?}");
        assert!(out.stdout.contains("- F7: "), "{out:?}");
        assert_eq!(out.stdout.matches("S1:capture").count(), 1, "{out:?}");
        assert_eq!(
            RunState::load(dir.path()).unwrap().status,
            RunStatus::Active
        );
    }

    #[test]
    fn a_long_item_text_is_clipped_before_the_budget_line_and_the_pointer() {
        let dir = tempfile::tempdir().unwrap();
        let long = |id: &str| Missing {
            kind: "finding".into(),
            id: id.into(),
            description: "d".repeat(600),
            fix: "f".repeat(600),
        };
        let missing = [long("F1"), long("F2"), long("F3")];
        let r = block_reason(&missing, None, None, dir.path());
        assert!(r.len() <= MAX_REASON, "{}", r.len());
        assert!(r.ends_with("The full list: dla gate check --final"), "{r}");
        assert!(r.contains("- F1: "), "{r}");
        assert!(r.contains("..."), "{r}");
        let short = [Missing {
            kind: "finding".into(),
            id: "F1".into(),
            description: "d.".into(),
            fix: "f".into(),
        }];
        let r = block_reason(&short, None, None, dir.path());
        assert!(r.contains("- F1: d. Fix: f\nThe full list"), "{r}");
    }
}
