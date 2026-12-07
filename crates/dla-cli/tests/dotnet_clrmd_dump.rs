//! The ClrMD helper on a real dump, on every OS.
//!
//! The test installs `dotnet-dump` into a temporary tool path, builds the helper and a tiny
//! app with a named static holder (`Holder.Items`, a `List<byte[]>` that grows), takes a heap
//! dump of the running app, runs `DlaDotnetTools heap` on it and reads the answer as a
//! `HeapSummary`.
//!
//! Without `dotnet` the test prints why and passes, unless `DLA_EXPECT_DOTNET=1` is set: then
//! a missing `dotnet` fails it. Only the child process this test starts is ever killed.

use std::{
    ffi::OsStr,
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use dla_parsers::hprof::{HeapSummary, HolderKind};

const DUMP_TOOL_VERSION: &str = "10.0.750501";

// The app puts 2000 arrays of 4096 bytes into the holder before it prints its PID, and only
// adds more afterwards. 2000 * 4096 = 8,192,000 bytes is the least the holder can retain.
const RETAINED_FLOOR: u64 = 8_000_000;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root")
}

fn expect_dotnet() -> bool {
    std::env::var("DLA_EXPECT_DOTNET").is_ok_and(|v| v == "1")
}

fn dotnet() -> Command {
    let mut c = Command::new("dotnet");
    c.env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
        .env("DOTNET_NOLOGO", "1")
        .env("DOTNET_SKIP_FIRST_TIME_EXPERIENCE", "1")
        .env("DOTNET_ROLL_FORWARD", "LatestMajor");
    c
}

/// Runs a command to the end within `limit`, output going to files in `dir`. Returns the
/// stdout text; panics with both outputs when the command fails or runs out of time.
fn run_checked(mut cmd: Command, what: &str, dir: &Path, limit: Duration) -> String {
    let out = dir.join(format!("{}.out", what.replace([' ', '/'], "_")));
    let err = dir.join(format!("{}.err", what.replace([' ', '/'], "_")));
    cmd.stdout(fs::File::create(&out).unwrap())
        .stderr(fs::File::create(&err).unwrap())
        .stdin(Stdio::null());
    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("{what}: cannot start: {e}"));
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{what}: no answer within {limit:?}");
        }
        thread::sleep(Duration::from_millis(50));
    };
    let stdout = fs::read_to_string(&out).unwrap_or_default();
    let stderr = fs::read_to_string(&err).unwrap_or_default();
    assert!(
        status.success(),
        "{what} failed ({status})\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    stdout
}

/// Copies the files of `from` to `to`, leaving out build output.
fn copy_sources(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let name = e.file_name();
        if name == OsStr::new("bin") || name == OsStr::new("obj") {
            continue;
        }
        let dest = to.join(&name);
        if e.file_type().unwrap().is_dir() {
            copy_sources(&e.path(), &dest);
        } else {
            fs::copy(e.path(), dest).unwrap();
        }
    }
}

/// A directory with a short path for the runtime's diagnostic socket (Unix only), or None.
fn short_tmpdir() -> Option<tempfile::TempDir> {
    if cfg!(unix) {
        tempfile::Builder::new().prefix("d").tempdir_in("/tmp").ok()
    } else {
        None
    }
}

/// Deletes the dump on every path, including a panic.
struct DumpFile(PathBuf);

impl Drop for DumpFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// The child process this test started. It is killed on every path, including a panic.
struct Holder {
    child: Child,
}

impl Holder {
    /// Asks the app to stop by creating its stop file, and waits for a normal exit so the
    /// runtime removes its diagnostic files. Only a timeout ends it by force (in `Drop`).
    fn stop(&mut self, stop_file: &Path) {
        let _ = fs::write(stop_file, b"stop");
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(30) {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn clrmd_helper_names_the_static_holder_of_a_real_dump() {
    let version = Command::new("dotnet").arg("--version").output();
    if !version.as_ref().is_ok_and(|o| o.status.success()) {
        assert!(
            !expect_dotnet(),
            "DLA_EXPECT_DOTNET=1 but `dotnet --version` does not run: {version:?}"
        );
        println!(
            "skipped: `dotnet` is not on PATH (set DLA_EXPECT_DOTNET=1 to make this a failure)"
        );
        return;
    }

    let root = repo_root();
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let long = Duration::from_secs(600);

    // 1. dotnet-dump, installed the way the install recipe does.
    let tools = t.join("tools");
    let mut install = dotnet();
    install.args(["tool", "install", "--tool-path"]).arg(&tools);
    install.args(["dotnet-dump", "--version", DUMP_TOOL_VERSION]);
    run_checked(install, "tool install", t, long);
    let dump_tool = tools.join(if cfg!(windows) {
        "dotnet-dump.exe"
    } else {
        "dotnet-dump"
    });
    assert!(
        dump_tool.is_file(),
        "{} was not installed",
        dump_tool.display()
    );

    // 2. The helper and the app, built from copies of their sources.
    let helper_src = t.join("helper-src");
    copy_sources(&root.join("harness/dotnet/tools"), &helper_src);
    let helper_out = t.join("helper");
    let mut build = dotnet();
    build
        .arg("build")
        .arg(&helper_src)
        .args(["-c", "Release", "-o"])
        .arg(&helper_out);
    run_checked(build, "build helper", t, long);
    let helper_dll = helper_out.join("DlaDotnetTools.dll");
    assert!(
        helper_dll.is_file(),
        "{} was not built",
        helper_dll.display()
    );

    let app_src = t.join("app-src");
    copy_sources(&root.join("harness/dotnet/tests/apps/holder"), &app_src);
    let app_out = t.join("app");
    let mut build = dotnet();
    build
        .arg("build")
        .arg(&app_src)
        .args(["-c", "Release", "-o"])
        .arg(&app_out);
    run_checked(build, "build app", t, long);

    // 3. Run the app and wait for its PID line. It stops by itself after 120 seconds.
    let stop_file = t.join("stop-holder");
    let short_tmp = short_tmpdir();
    let mut app = dotnet();
    // A short TMPDIR keeps the runtime's diagnostic socket path under the OS limit.
    if let Some(s) = &short_tmp {
        app.env("TMPDIR", s.path());
    }
    app.arg(app_out.join("holder.dll"))
        .arg(&stop_file)
        .arg("120")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    let mut holder = Holder {
        child: app.spawn().expect("cannot start the holder app"),
    };
    let stdout = holder.child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = tx.send(line);
    });
    let line = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the holder app printed no PID within 60 s");
    let pid: u32 = line
        .trim()
        .strip_prefix("PID=")
        .unwrap_or_else(|| panic!("unexpected first line of the app: {line:?}"))
        .parse()
        .unwrap();

    // 4. Heap dump, helper, then the dump is deleted whatever the helper said.
    let dump = t.join("holder.dmp");
    let dump_guard = DumpFile(dump.clone());
    let mut collect = Command::new(&dump_tool);
    if let Some(s) = &short_tmp {
        collect.env("TMPDIR", s.path());
    }
    collect
        .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
        .env("DOTNET_ROLL_FORWARD", "LatestMajor")
        .args(["collect", "-p", &pid.to_string(), "--type", "Heap", "-o"])
        .arg(&dump);
    run_checked(collect, "dump collect", t, long);
    let dump_bytes = fs::metadata(&dump).expect("no dump file").len();
    assert!(dump_bytes > 1_000_000, "dump is only {dump_bytes} bytes");

    let mut heap = dotnet();
    heap.arg(&helper_dll).arg("heap").arg(&dump);
    let started = Instant::now();
    let json = run_checked(heap, "helper heap", t, long);
    let took = started.elapsed();
    drop(dump_guard);
    assert!(!dump.exists());
    holder.stop(&stop_file);
    drop(holder);
    println!("dump {dump_bytes} bytes, helper heap took {took:?}");

    // 5. The answer.
    let summary: HeapSummary = serde_json::from_str(&json)
        .unwrap_or_else(|e| panic!("helper output is not a HeapSummary: {e}\n{json}"));
    assert_eq!(summary.header.version, "dotnet-clrmd");
    assert!(
        summary.counts.objects > 1000,
        "objects: {}",
        summary.counts.objects
    );
    assert!(!summary.truncated);

    let keys: Vec<&str> = summary.holders.iter().map(|h| h.key.as_str()).collect();
    let h = summary
        .holders
        .iter()
        .find(|h| h.key == "static:Holder.Items")
        .unwrap_or_else(|| panic!("no holder static:Holder.Items among {keys:?}"));
    assert_eq!(h.kind, HolderKind::Static);
    assert_eq!(h.owner_class, "Holder");
    assert_eq!(h.field.as_deref(), Some("Items"));
    assert!(
        h.retained >= RETAINED_FLOOR,
        "retained {} is under {RETAINED_FLOOR}",
        h.retained
    );
    assert!(!h.path.is_empty(), "empty path");
    assert_eq!(h.path[0], "root class Holder");
    assert!(
        h.path[1].starts_with("static Holder.Items -> "),
        "path: {:?}",
        h.path
    );
    assert!(
        h.path.iter().any(|p| p.starts_with("List._items -> ")),
        "no field-name edge in {:?}",
        h.path
    );
}
