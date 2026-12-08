//! .NET operations: type histogram (`dotnet-gcdump`), heap dump read by the helper
//! (`dotnet-dump` then `DlaDotnetTools heap`), runtime counters (`dotnet-counters`) and an
//! allocation recording (`dotnet-trace` then `DlaDotnetTools alloc`).
//!
//! The tools come from `dla install dotnet-diagnostics`: `<tools>/dotnet/tools` holds the four
//! `dotnet-*` executables and `<tools>/dotnet/helper/DlaDotnetTools.dll` the helper.

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};

use super::{
    Backend, Detail, Done, Op, Plan, Request, Tracker,
    resources::{Estimate, dotnet_dump_estimate},
    util::{AttachError, Cleanup, clip, first_error_line, output_name},
};
use crate::exec;

const MIB: u64 = 1 << 20;
const INSTALL_FIX: &str = "dla install dotnet-diagnostics";
const HELPER_DLL: &str = "DlaDotnetTools.dll";
/// The GC keyword (0x1) and, on runtime 10 and newer, the allocation sampling keyword
/// (0x80000000000) together.
const KEYWORDS_RUNTIME_10: &str = "0x80000000001";
/// The `dotnet` verbs whose process is the SDK and not the app (the app is a child of it).
const SDK_VERBS: [&str; 7] = [
    "run", "watch", "test", "build", "publish", "msbuild", "restore",
];

pub(crate) struct Prep {
    tool: PathBuf,
    /// The helper assembly, for the operations that read a file.
    helper: Option<PathBuf>,
    /// The `dotnet` host that runs the helper.
    host: Option<PathBuf>,
    /// Major version of the target's runtime, when its maps show it.
    runtime_major: Option<u32>,
}

/// The tool directory and helper assembly: an explicit tools directory first, then
/// `DLA_DOTNET_TOOLS` (the helper is `../helper`), then `PATH`.
fn find_tools(name: &str, req: &Request) -> (Option<PathBuf>, Option<PathBuf>) {
    let mut tool_dirs: Vec<PathBuf> = req
        .tool_dirs
        .iter()
        .map(|d| d.join("dotnet").join("tools"))
        .collect();
    if let Some(d) = std::env::var_os("DLA_DOTNET_TOOLS").filter(|d| !d.is_empty()) {
        tool_dirs.push(PathBuf::from(d));
    }
    find_tools_in(name, &tool_dirs)
}

/// [`find_tools`] over an explicit list of `.../dotnet/tools` directories.
fn find_tools_in(name: &str, tool_dirs: &[PathBuf]) -> (Option<PathBuf>, Option<PathBuf>) {
    let helper_of = |d: &Path| d.parent().map(|p| p.join("helper").join(HELPER_DLL));
    // A half install in one directory must not lend its tool to another directory's helper,
    // so the first directory that holds both wins, as for `resolve_dotnet_tools_in`.
    let file = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };
    for d in tool_dirs {
        let tool = d.join(&file);
        if let Some(helper) = helper_of(d).filter(|h| h.is_file())
            && tool.is_file()
        {
            return (Some(tool), Some(helper));
        }
    }
    // No directory has both: keep the helper with the directory the tool came from. A tool
    // found on `PATH` has no directory of ours, so any helper will do.
    let tool = exec::find_exe(name, tool_dirs);
    let from_dir = tool
        .as_deref()
        .and_then(Path::parent)
        .filter(|p| tool_dirs.iter().any(|d| d == p));
    let helper = match from_dir {
        Some(d) => helper_of(d).filter(|h| h.is_file()),
        None => tool_dirs
            .iter()
            .filter_map(|d| helper_of(d))
            .find(|h| h.is_file()),
    };
    (tool, helper)
}

fn find_host() -> Option<PathBuf> {
    let root = std::env::var_os("DOTNET_ROOT")
        .filter(|r| !r.is_empty())
        .map(PathBuf::from);
    exec::find_exe("dotnet", &root.into_iter().collect::<Vec<_>>())
}

/// The first argument after the program that is not an option, when the program is `dotnet`
/// and the argument is an SDK verb.
pub(crate) fn sdk_verb(exe_name: &str, args: &[String]) -> Option<String> {
    let base = exe_name.trim_end_matches(".exe");
    if base != "dotnet" {
        return None;
    }
    let verb = args.iter().skip(1).find(|a| !a.starts_with('-'))?;
    if SDK_VERBS.contains(&verb.as_str()) {
        return Some(verb.clone());
    }
    // The SDK started by path: `dotnet <sdk>/MSBuild.dll ...` or `dotnet <sdk>/dotnet.dll ...`.
    let file = verb.rsplit(['/', '\\']).next().unwrap_or(verb);
    let file = file.to_ascii_lowercase();
    (file == "msbuild.dll" || file == "dotnet.dll").then_some(file)
}

/// The major version in the `Microsoft.NETCore.App/<version>/` path of a maps text.
pub(crate) fn runtime_major(maps: &str) -> Option<u32> {
    let at = maps.find("Microsoft.NETCore.App/")? + "Microsoft.NETCore.App/".len();
    let rest = &maps[at..];
    let end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
    rest[..end].split('.').next()?.parse().ok()
}

/// Whether a maps text lists the runtime library.
pub(crate) fn maps_show_coreclr(maps: &str) -> bool {
    maps.lines().any(|l| {
        l.rsplit('/')
            .next()
            .is_some_and(|f| f.starts_with("libcoreclr.") || f == "coreclr.dll")
    })
}

/// Direct children of `pid` (Linux): their pid and executable name.
fn children_of(pid: u32) -> Vec<(u32, String)> {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in rd.filter_map(Result::ok) {
        let Some(child) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{child}/stat")) else {
            continue;
        };
        // "pid (comm) S ppid ...": comm may hold spaces and parentheses, so split after the last ')'.
        let Some((head, tail)) = stat.rsplit_once(')') else {
            continue;
        };
        let ppid = tail
            .split_whitespace()
            .nth(1)
            .and_then(|p| p.parse::<u32>().ok());
        if ppid == Some(pid) {
            let name = head.split_once('(').map_or("", |(_, c)| c).to_owned();
            out.push((child, name));
        }
    }
    out.sort();
    out
}

fn tool_env(cmd: &mut Command) {
    cmd.env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
        .env("DOTNET_NOLOGO", "1")
        .env_remove("DOTNET_STARTUP_HOOKS")
        .env_remove("DOTNET_EnableEventPipe");
    for (k, _) in std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v))) {
        if k.starts_with("DOTNET_EventPipe") {
            cmd.env_remove(k);
        }
    }
    if std::env::var_os("DOTNET_ROLL_FORWARD").is_none() {
        cmd.env("DOTNET_ROLL_FORWARD", "LatestMajor");
    }
}

fn call(program: &Path, args: &[&str], timeout: Duration, label: &str) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    tool_env(&mut cmd);
    let run = exec::run(cmd, timeout).map_err(|e| format!("{label}: {e}"))?;
    if run.success {
        return Ok(run.stdout);
    }
    Err(format!(
        "{label}: {}",
        first_error_line(&run.stderr, &run.stdout)
    ))
}

fn default_file(op: Op) -> (&'static str, &'static str) {
    match op {
        Op::Histogram => ("types", "txt"),
        Op::HeapDump => ("heap", "json"),
        Op::Memory => ("counters", "json"),
        _ => ("alloc", "json"),
    }
}

fn hms(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
}

fn missing(what: &str, name: &str) -> AttachError {
    AttachError::tool_missing(
        format!("{what} is not installed, so the .NET process cannot be inspected"),
        &format!("{name} in the DLA tools directory (dotnet/tools) or DLA_DOTNET_TOOLS"),
        INSTALL_FIX,
    )
}

pub(crate) fn plan(req: &Request) -> Result<Plan, AttachError> {
    let pid = req.target.pid;
    let name = req.target.exe_name();
    if let Some(verb) = sdk_verb(&name, &req.target.args) {
        let kids = children_of(pid);
        let hint = if kids.is_empty() {
            "attach to the app process, which is a child of `dotnet run`; list it with `ps --ppid <pid>`"
                .to_owned()
        } else {
            let list: Vec<String> = kids.iter().map(|(p, n)| format!("{p} ({n})")).collect();
            format!(
                "attach to the app, a child of this process: {}",
                list.join(", ")
            )
        };
        return Err(AttachError::not_ready(
            format!(
                "{pid} is the dotnet CLI (dotnet {verb}), not the app: attach to its child; the tools would measure the SDK"
            ),
            "the pid of the app process (the child of `dotnet run`), or run the app as `dotnet <app>.dll`",
            hint,
        ));
    }
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).ok();
    if let Some(m) = &maps
        && !maps_show_coreclr(m)
    {
        return Err(AttachError::not_ready(
            format!("process {pid} ({name}) does not have the .NET runtime loaded"),
            "a .NET process (libcoreclr in its maps)",
            "check the pid with `dotnet-counters ps` or `ps`",
        ));
    }
    let runtime_major = maps.as_deref().and_then(runtime_major);

    let tool_name = match req.op {
        Op::Histogram => "dotnet-gcdump",
        Op::HeapDump => "dotnet-dump",
        Op::Memory => "dotnet-counters",
        _ => "dotnet-trace",
    };
    let (tool, helper) = find_tools(tool_name, req);
    let Some(tool) = tool else {
        return Err(missing(tool_name, tool_name));
    };
    let helper = if matches!(req.op, Op::HeapDump | Op::Record) {
        let Some(h) = helper else {
            return Err(AttachError::tool_missing(
                format!(
                    "the DLA .NET helper ({HELPER_DLL}) is not installed, so the file cannot be read"
                ),
                "dotnet/helper/DlaDotnetTools.dll in the DLA tools directory",
                INSTALL_FIX,
            ));
        };
        Some(h)
    } else {
        None
    };
    let host = if helper.is_some() {
        let Some(h) = find_host() else {
            return Err(AttachError::tool_missing(
                "the dotnet host is not on PATH, so the DLA helper cannot run",
                "dotnet on PATH or DOTNET_ROOT",
                "install the .NET SDK or runtime (8 or newer)",
            ));
        };
        Some(h)
    } else {
        None
    };

    let (stem, ext) = default_file(req.op);
    let file = match &req.out_name {
        Some(n) => output_name(n, ext).map_err(|m| {
            AttachError::not_ready(
                m,
                "--out as a plain file name",
                "dla attach dotnet ... --out heap.json",
            )
        })?,
        None => format!("{stem}.{ext}"),
    };
    // The runtime writes the dump and the tools write the other files, so the target's user
    // must be able to write the directory for the dump.
    if req.op == Op::HeapDump
        && let Some(uid) = req.target.uid
        && let Err(why) = super::util::dir_writable_by(&req.dump_root, uid, &req.target.gids)
    {
        return Err(AttachError::not_ready(
            format!("the process (user {uid}) cannot write under the run directory: {why}"),
            "a dump directory the target's user can write",
            "start the run from a directory the process's user can write, or run dla as that user",
        ));
    }

    let rss = req.target.rss.unwrap_or(1 << 30);
    let secs = req.duration.as_secs().clamp(2, 600);
    let (estimate, signal, stopping, effects): (Estimate, String, String, Vec<String>) = match req.op {
        Op::Histogram => (
            Estimate {
                dump_bytes: (rss / 4).max(8 * MIB),
                peak_bytes: (rss / 2).max(64 * MIB),
                basis: format!("the type table is far smaller than the heap; a quarter of the {rss} resident bytes is assumed"),
            },
            "a table of types with size, count and bytes, largest first".into(),
            "the command returns".into(),
            vec![
                "dotnet-gcdump collect: the runtime forces a full blocking collection and walks the heap (the process pauses while it runs; up to 30 s before the tool gives up)".into(),
                "the tool talks to the process over its diagnostics socket in the temp directory".into(),
            ],
        ),
        Op::HeapDump => (
            Estimate {
                dump_bytes: dotnet_dump_estimate(rss),
                peak_bytes: (rss * 2).max(256 * MIB),
                basis: format!("a heap dump was measured at about 2.7 x the resident size; 4 x the {rss} resident bytes is assumed"),
            },
            "heap.json: holders with retention paths, class counts and sizes".into(),
            "the dump is written by the runtime, read by the helper, then deleted".into(),
            vec![
                "dotnet-dump collect --type Heap: the runtime suspends all threads while it writes the dump".into(),
                format!("the runtime writes a temporary dump under {}/<attach dir>, which holds the values of live objects and may contain secrets; it is deleted after the helper read it", req.dump_root.display()),
                "only heap.json (types, sizes, holder names and paths, no object contents) stays".into(),
            ],
        ),
        Op::Memory => (
            Estimate {
                dump_bytes: MIB,
                peak_bytes: 64 * MIB,
                basis: "a JSON file of runtime counter samples, about 55 records per second".into(),
            },
            "System.Runtime counters (working set, GC heap, generations, allocation rate)".into(),
            format!("the session ends after {secs}s"),
            vec![format!(
                "dotnet-counters collect --counters System.Runtime for {secs}s: an event session at a very small cost"
            )],
        ),
        _ => (
            Estimate {
                dump_bytes: 64 * MIB,
                peak_bytes: 128 * MIB,
                basis: "an allocation trace is a few MiB per second; 64 MiB assumed".into(),
            },
            format!("alloc.json: allocation stacks over {secs}s (bytes allocated, never bytes still live)"),
            format!("the trace ends after {secs}s"),
            vec![
                format!("dotnet-trace collect {secs}s with the runtime allocation events: a few percent overhead while it runs"),
                "the trace holds stacks and type names, no object contents; it is deleted after the helper read it".into(),
            ],
        ),
    };
    let mut notes = vec![format!("{tool_name} {}", tool.display())];
    if let Some(m) = runtime_major {
        notes.push(format!("target runtime {m}"));
    }
    let cleanup = vec!["the artifact stays under the attach directory".to_owned()];
    Ok(Plan {
        backend: Backend::Dotnet,
        op: req.op,
        tool: tool_name.to_owned(),
        expected_signal: signal,
        stopping,
        effects,
        cleanup,
        estimate,
        notes,
        unverified: false,
        file,
        detail: Detail::Dotnet(Prep {
            tool,
            helper,
            host,
            runtime_major,
        }),
    })
}

fn failed(e: String) -> AttachError {
    AttachError::failed(
        e,
        "repeat the command; check the process is still running, runs as the same user and shares this temp directory",
    )
}

fn write(path: &Path, text: &str) -> Result<(), AttachError> {
    std::fs::write(path, text).map_err(|e| {
        AttachError::failed(
            format!("cannot write {}: {e}", path.display()),
            "check free disk",
        )
    })
}

fn remove(t: &mut Tracker<'_>, path: &Path) {
    let c = Cleanup::Rm(path.to_path_buf());
    if std::fs::remove_file(path).is_ok() || !path.exists() {
        t.keep(&c);
    }
}

pub(crate) fn run(
    p: &Prep,
    plan: &Plan,
    req: &Request,
    out_dir: &Path,
    t: &mut Tracker<'_>,
) -> Result<Done, AttachError> {
    let pid = req.target.pid;
    let pid_s = pid.to_string();
    let path = out_dir.join(&plan.file);
    let mut done = Done::default();
    let mut dur = Map::new();
    match req.op {
        Op::Histogram => {
            let gcdump = out_dir.join("heap.gcdump");
            t.need(Cleanup::Rm(gcdump.clone()));
            let g = gcdump.display().to_string();
            let t0 = Instant::now();
            call(
                &p.tool,
                &["collect", "-p", &pid_s, "-o", &g, "-t", "120"],
                Duration::from_secs(180),
                "dotnet-gcdump collect",
            )
            .map_err(failed)?;
            dur.insert("collect_ms".into(), json!(t0.elapsed().as_millis() as u64));
            let text = call(
                &p.tool,
                &["report", &g],
                Duration::from_secs(120),
                "dotnet-gcdump report",
            )
            .map_err(failed)?;
            remove(t, &gcdump);
            write(&path, &text)?;
            let h = dla_parsers::dotnet::parse_gcdump_report(&text).ok_or_else(|| {
                AttachError::failed(
                    "the gcdump type table was not recognised",
                    "repeat the command",
                )
            })?;
            let total_instances: u64 = h.rows.iter().map(|r| r.count).sum();
            let total_bytes: u64 = h.rows.iter().map(|r| r.bytes).sum();
            done.summary = json!({
                "classes": h.rows.len(),
                "total_instances": total_instances,
                "total_bytes": total_bytes,
                "top": h.rows.iter().take(5).map(|r| json!({
                    "class": clip(&r.name, 60), "instances": r.count, "bytes": r.bytes
                })).collect::<Vec<_>>(),
            });
            done.limitations.push(
                "the table is a walk of the live heap after a full collection; a runtime older than 11 may cut a very large heap short"
                    .into(),
            );
        }
        Op::HeapDump => {
            let dump = out_dir.join("heap.dmp");
            t.need(Cleanup::Rm(dump.clone()));
            let d = dump.display().to_string();
            let t0 = Instant::now();
            let r = call(
                &p.tool,
                &["collect", "-p", &pid_s, "--type", "Heap", "-o", &d],
                Duration::from_secs(900),
                "dotnet-dump collect",
            );
            dur.insert("dump_ms".into(), json!(t0.elapsed().as_millis() as u64));
            let dump_bytes = std::fs::metadata(&dump).map(|m| m.len()).unwrap_or(0);
            if let Err(e) = r {
                remove(t, &dump);
                return Err(failed(e));
            }
            if dump_bytes == 0 {
                remove(t, &dump);
                return Err(AttachError::failed(
                    "the heap dump was not written",
                    "check that the process's user can write the attach directory, then repeat",
                ));
            }
            let (Some(host), Some(helper)) = (&p.host, &p.helper) else {
                remove(t, &dump);
                return Err(missing("the DLA .NET helper", HELPER_DLL));
            };
            let t1 = Instant::now();
            let h = call(
                host,
                &[
                    &helper.display().to_string(),
                    "heap",
                    &d,
                    "--taken",
                    "attach",
                ],
                Duration::from_secs(900),
                "helper heap",
            );
            dur.insert("read_ms".into(), json!(t1.elapsed().as_millis() as u64));
            remove(t, &dump);
            let json_text = h.map_err(failed)?;
            write(&path, &json_text)?;
            done.summary = heap_summary(&json_text, dump_bytes);
            done.limitations.push(
                "the dump was taken without a full collection first, so unreachable objects are counted apart from the reachable ones"
                    .into(),
            );
            done.limitations
                .push("the dump file was deleted; only the reduced heap.json stays".into());
        }
        Op::Memory => {
            let secs = req.duration.as_secs().clamp(2, 10);
            let stem = out_dir.join(path.file_stem().unwrap_or_default());
            let produced = stem.with_extension("json");
            t.need(Cleanup::Rm(produced.clone()));
            let s = stem.display().to_string();
            let dur_arg = hms(Duration::from_secs(secs));
            call(
                &p.tool,
                &[
                    "collect",
                    "-p",
                    &pid_s,
                    "--format",
                    "json",
                    "-o",
                    &s,
                    "--refresh-interval",
                    "1",
                    "--duration",
                    &dur_arg,
                    "--counters",
                    "System.Runtime",
                ],
                Duration::from_secs(secs + 60),
                "dotnet-counters collect",
            )
            .map_err(failed)?;
            let text = std::fs::read_to_string(&produced).map_err(|e| {
                AttachError::failed(
                    format!(
                        "the counters file {} was not written: {e}",
                        produced.display()
                    ),
                    "repeat the command",
                )
            })?;
            let summary = counters_summary(&text).ok_or_else(|| {
                AttachError::failed(
                    "the counters file had no samples",
                    "repeat with a longer --duration",
                )
            })?;
            t.keep(&Cleanup::Rm(produced));
            done.summary = summary;
            done.limitations.push(format!(
                "the counters were sampled for {secs}s, once per second; the figures are the last sample"
            ));
        }
        _ => {
            let secs = req.duration.as_secs().clamp(2, 600);
            let trace = out_dir.join("trace.nettrace");
            t.need(Cleanup::Rm(trace.clone()));
            let tr = trace.display().to_string();
            let mut provider = String::from("Microsoft-Windows-DotNETRuntime:0x1:5");
            if p.runtime_major.is_some_and(|m| m >= 10) {
                provider = format!("Microsoft-Windows-DotNETRuntime:{KEYWORDS_RUNTIME_10}:5");
            }
            let dur_arg = hms(Duration::from_secs(secs));
            call(
                &p.tool,
                &[
                    "collect",
                    "-p",
                    &pid_s,
                    "--providers",
                    &provider,
                    "--duration",
                    &dur_arg,
                    "-o",
                    &tr,
                    "--format",
                    "nettrace",
                ],
                Duration::from_secs(secs + 120),
                "dotnet-trace collect",
            )
            .map_err(failed)?;
            let bytes = std::fs::metadata(&trace).map(|m| m.len()).unwrap_or(0);
            if bytes == 0 {
                return Err(AttachError::failed(
                    "the trace was not written",
                    "repeat the command",
                ));
            }
            let (Some(host), Some(helper)) = (&p.host, &p.helper) else {
                return Err(missing("the DLA .NET helper", HELPER_DLL));
            };
            let json_text = call(
                host,
                &[&helper.display().to_string(), "alloc", &tr],
                Duration::from_secs(300),
                "helper alloc",
            )
            .map_err(failed)?;
            write(&path, &json_text)?;
            remove(t, &trace);
            done.summary = alloc_summary(&json_text, secs, bytes);
            done.limitations.push(
                "allocation events give bytes allocated per stack, never bytes still live; small sites may be absent"
                    .into(),
            );
        }
    }
    done.files.push(plan.file.clone());
    done.durations = dur;
    Ok(done)
}

/// A bounded summary of the helper's heap JSON.
pub(crate) fn heap_summary(text: &str, dump_bytes: u64) -> Value {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let holders = v["holders"].as_array();
    json!({
        "dump_bytes": dump_bytes,
        "objects": v["counts"]["objects"],
        "classes": v["counts"]["classes"],
        "reachable": v["counts"]["reachable"],
        "unreachable": v["counts"]["unreachable"],
        "holders": holders.map_or(0, Vec::len),
        "top_holders": holders.map(|h| h.iter().take(5).map(|h| json!({
            "key": h["key"], "retained": h["retained"],
        })).collect::<Vec<_>>()).unwrap_or_default(),
    })
}

/// The last sample of the counters worth showing, from a `dotnet-counters` JSON file.
pub(crate) fn counters_summary(text: &str) -> Option<Value> {
    const SHOWN: [(&str, &str); 7] = [
        ("Working Set (MB)", "working_set_mb"),
        ("GC Heap Size (MB)", "gc_heap_mb"),
        ("GC Committed Bytes (MB)", "gc_committed_mb"),
        ("Gen 2 Size (B)", "gen2_bytes"),
        ("LOH Size (B)", "loh_bytes"),
        ("Allocation Rate (B / 1 sec)", "alloc_rate_bytes_s"),
        ("ThreadPool Thread Count", "threadpool_threads"),
    ];
    let v: Value = serde_json::from_str(text).ok()?;
    let events = v["Events"].as_array()?;
    let mut out = Map::new();
    for e in events {
        let (Some(name), Some(val)) = (e["name"].as_str(), e["value"].as_f64()) else {
            continue;
        };
        if let Some((_, key)) = SHOWN.iter().find(|(n, _)| *n == name) {
            out.insert((*key).to_owned(), json!(val));
        }
    }
    out.insert("samples".into(), json!(events.len()));
    (out.len() > 1).then_some(Value::Object(out))
}

/// A bounded summary of the helper's allocation JSON.
pub(crate) fn alloc_summary(text: &str, secs: u64, trace_bytes: u64) -> Value {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let groups = v["groups"].as_array();
    json!({
        "recording_s": secs,
        "trace_bytes": trace_bytes,
        "sites": groups.map_or(0, Vec::len),
        "top": groups.map(|g| g.iter().take(5).map(|g| json!({
            "at": g["frames"][0]["function"],
            "kind": g["kind"],
            "bytes": g["total_bytes"],
        })).collect::<Vec<_>>()).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "x").unwrap();
    }

    #[test]
    fn the_tool_and_the_helper_come_from_the_same_tools_directory() {
        let t = tempfile::tempdir().unwrap();
        let exe = if cfg!(windows) {
            "dotnet-gcdump.exe"
        } else {
            "dotnet-gcdump"
        };
        // A half install: the tool is there, the helper build failed.
        let half = t.path().join("proj/dotnet");
        touch(&half.join("tools").join(exe));
        // A complete install further down the list.
        let full = t.path().join("data/dotnet");
        touch(&full.join("tools").join(exe));
        touch(&full.join("helper").join(HELPER_DLL));
        let dirs = vec![half.join("tools"), full.join("tools")];
        let (tool, helper) = find_tools_in("dotnet-gcdump", &dirs);
        assert_eq!(tool, Some(full.join("tools").join(exe)));
        assert_eq!(helper, Some(full.join("helper").join(HELPER_DLL)));
        // With no complete install the helper is not borrowed from another directory.
        let (tool, helper) = find_tools_in("dotnet-gcdump", &dirs[..1]);
        assert_eq!(tool, Some(half.join("tools").join(exe)));
        assert_eq!(helper, None);
    }

    #[test]
    fn dotnet_run_is_the_sdk_and_not_the_app() {
        assert_eq!(
            sdk_verb("dotnet", &args(&["dotnet", "run", "--project", "x"])),
            Some("run".into())
        );
        assert_eq!(
            sdk_verb("dotnet", &args(&["dotnet", "-d", "test"])),
            Some("test".into())
        );
        assert_eq!(
            sdk_verb("dotnet.exe", &args(&["dotnet.exe", "watch"])),
            Some("watch".into())
        );
        assert_eq!(
            sdk_verb("dotnet", &args(&["dotnet", "app.dll", "run"])),
            None
        );
        assert_eq!(
            sdk_verb("dotnet", &args(&["dotnet", "exec", "app.dll"])),
            None
        );
        assert_eq!(sdk_verb("myapp", &args(&["myapp", "run"])), None);
    }

    #[test]
    fn the_sdk_started_by_dll_path_is_the_sdk_and_not_the_app() {
        for a in [
            &[
                "dotnet",
                "/usr/lib/dotnet/sdk/10.0.115/MSBuild.dll",
                "/nodemode:1",
            ][..],
            &["dotnet", "/usr/lib/dotnet/sdk/10.0.115/dotnet.dll", "run"][..],
            &["dotnet", "-d", "C:\\sdk\\MSBuild.dll"][..],
        ] {
            assert!(sdk_verb("dotnet", &args(a)).is_some(), "{a:?}");
        }
        assert_eq!(
            sdk_verb("dotnet", &args(&["dotnet", "/srv/app/MyMSBuild.dll"])),
            None
        );
    }

    #[test]
    fn runtime_library_and_version_come_from_the_maps() {
        let m = "7f-80 r-xp 0 08:01 5 /usr/lib/dotnet/shared/Microsoft.NETCore.App/10.0.9/libcoreclr.so\n";
        assert!(maps_show_coreclr(m));
        assert_eq!(runtime_major(m), Some(10));
        assert!(!maps_show_coreclr(
            "7f-80 r-xp 0 08:01 5 /usr/lib/libc.so.6\n"
        ));
        assert_eq!(runtime_major("nothing"), None);
        let m8 = "/x/Microsoft.NETCore.App/8.0.34/System.Private.CoreLib.dll";
        assert_eq!(runtime_major(m8), Some(8));
    }

    #[test]
    fn durations_print_as_hh_mm_ss() {
        assert_eq!(hms(Duration::from_secs(5)), "00:00:05");
        assert_eq!(hms(Duration::from_secs(3725)), "01:02:05");
    }

    #[test]
    fn default_files_have_an_extension_each() {
        assert_eq!(default_file(Op::Histogram), ("types", "txt"));
        assert_eq!(default_file(Op::HeapDump), ("heap", "json"));
        assert_eq!(default_file(Op::Record), ("alloc", "json"));
    }

    #[test]
    fn counters_keep_the_last_sample_of_each_shown_counter() {
        let j = r#"{"Events":[
            {"name":"Working Set (MB)","value":40.0},
            {"name":"Working Set (MB)","value":47.5},
            {"name":"GC Heap Size (MB)","value":9.9},
            {"name":"Other","value":1.0}]}"#;
        let s = counters_summary(j).unwrap();
        assert_eq!(s["working_set_mb"], 47.5);
        assert_eq!(s["gc_heap_mb"], 9.9);
        assert_eq!(s["samples"], 4);
        assert!(counters_summary(r#"{"Events":[]}"#).is_none());
        assert!(counters_summary("nope").is_none());
    }

    #[test]
    fn heap_and_alloc_summaries_are_bounded() {
        let h = r#"{"counts":{"objects":9,"classes":2,"reachable":7,"unreachable":2},
            "holders":[{"key":"static:A.B","retained":5},{"key":"x","retained":1}]}"#;
        let s = heap_summary(h, 100);
        assert_eq!(s["holders"], 2);
        assert_eq!(s["top_holders"][0]["key"], "static:A.B");
        let a = r#"{"groups":[{"frames":[{"function":"A.M"}],"kind":"System.Byte[]","total_bytes":64}]}"#;
        let s = alloc_summary(a, 3, 10);
        assert_eq!(s["sites"], 1);
        assert_eq!(s["top"][0]["at"], "A.M");
    }
}
