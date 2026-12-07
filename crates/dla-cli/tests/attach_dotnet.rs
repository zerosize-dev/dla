//! `dla install dotnet-diagnostics` and `dla attach dotnet` on a real process.
//!
//! The test installs the tools into a temporary data directory, builds a tiny app (a static
//! holder and a thread-static holder), starts it, and attaches: a histogram, then a heap dump
//! read through the helper. Without `dotnet` the test prints why and passes, unless
//! `DLA_EXPECT_DOTNET=1` is set. Only the child this test started is stopped, by its stop file.

use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command as Proc, Stdio},
    thread,
    time::{Duration, Instant},
};

use assert_cmd::Command;
use serde_json::Value;

const PROGRAM: &str = r#"using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Threading;

public static class Holder
{
    public static readonly List<byte[]> Items = new List<byte[]>();
    [ThreadStatic] public static List<byte[]>? Local;
}

public static class Program
{
    public static int Main(string[] args)
    {
        string stop = args[0];
        Holder.Local = new List<byte[]>();
        for (int i = 0; i < 2000; i++)
        {
            Holder.Items.Add(new byte[4096]);
            Holder.Local.Add(new byte[2048]);
        }
        Console.WriteLine("PID=" + Process.GetCurrentProcess().Id);
        Console.Out.Flush();
        var end = DateTime.UtcNow.AddSeconds(240);
        while (DateTime.UtcNow < end && !File.Exists(stop))
        {
            Holder.Items.Add(new byte[4096]);
            Thread.Sleep(20);
        }
        return 0;
    }
}
"#;

const CSPROJ: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <OutputType>Exe</OutputType>
    <TargetFramework>net10.0</TargetFramework>
    <Nullable>enable</Nullable>
    <AssemblyName>Holder</AssemblyName>
    <RollForward>LatestMajor</RollForward>
  </PropertyGroup>
</Project>
"#;

fn expect_dotnet() -> bool {
    std::env::var("DLA_EXPECT_DOTNET").is_ok_and(|v| v == "1")
}

fn dotnet() -> Proc {
    let mut c = Proc::new("dotnet");
    c.env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
        .env("DOTNET_NOLOGO", "1")
        .env("DOTNET_SKIP_FIRST_TIME_EXPERIENCE", "1")
        .env("DOTNET_ROLL_FORWARD", "LatestMajor");
    c
}

fn dla(project: &Path, data: &Path) -> Command {
    let mut c = Command::cargo_bin("dla").unwrap();
    c.arg("--project").arg(project).env("DLA_DATA_DIR", data);
    for var in [
        "DLA_RUN",
        "DLA_WORKER",
        "DLA_DEFAULT_BUDGET",
        "DLA_CONSENT_TIERS",
        "CLAUDE_SESSION_ID",
        "CLAUDE_CODE_SESSION_ID",
    ] {
        c.env_remove(var);
    }
    c
}

fn call(project: &Path, data: &Path, args: &[&str]) -> (i32, Value) {
    let out = dla(project, data).args(args).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    (out.status.code().unwrap(), v)
}

fn ok(project: &Path, data: &Path, args: &[&str]) -> Value {
    let (code, v) = call(project, data, args);
    assert_eq!(code, 0, "{args:?}: {v}");
    assert_eq!(v["ok"], true, "{v}");
    v
}

fn run_checked(mut cmd: Proc, what: &str, dir: &Path) {
    let out = dir.join(format!("{what}.out"));
    cmd.stdout(fs::File::create(&out).unwrap())
        .stderr(Stdio::from(
            fs::File::create(dir.join(format!("{what}.err"))).unwrap(),
        ))
        .stdin(Stdio::null());
    let status = cmd.status().unwrap_or_else(|e| panic!("{what}: {e}"));
    assert!(
        status.success(),
        "{what} failed: {}",
        fs::read_to_string(&out).unwrap_or_default()
    );
}

/// The child this test started: stopped by its stop file, killed on a panic.
struct App {
    child: Child,
    stop: PathBuf,
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = fs::write(&self.stop, b"stop");
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn install_then_attach_histogram_and_heap_dump_name_the_holder() {
    let version = Proc::new("dotnet").arg("--version").output();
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
    // A short path: the runtime's diagnostic socket needs one on Unix. Windows has no /tmp and
    // uses a named pipe, so the system temp directory serves there.
    let base = if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let tmp = tempfile::Builder::new()
        .prefix("da")
        .tempdir_in(&base)
        .unwrap();
    let t = tmp.path();
    let data = t.join("data");
    let project = t.join("project");
    fs::create_dir_all(&project).unwrap();

    let init = ok(&project, &data, &["run", "init", "--session-id", "t"]);
    assert!(init["run_id"].is_string());
    ok(&project, &data, &["consent", "--tiers", "1-4"]);

    // Install, then a second install takes the update path and still succeeds.
    let first = ok(&project, &data, &["install", "dotnet-diagnostics"]);
    assert!(
        data.join("tools").join("dotnet").join("tools").is_dir(),
        "no tools directory: {first}"
    );
    let second = ok(&project, &data, &["install", "dotnet-diagnostics"]);
    assert_eq!(second["ok"], true);

    // The app.
    let app_src = t.join("app");
    fs::create_dir_all(&app_src).unwrap();
    fs::write(app_src.join("Holder.csproj"), CSPROJ).unwrap();
    fs::write(app_src.join("Program.cs"), PROGRAM).unwrap();
    let app_out = t.join("appout");
    let mut b = dotnet();
    b.arg("build")
        .arg(&app_src)
        .args(["-c", "Release", "-o"])
        .arg(&app_out);
    run_checked(b, "build-app", t);

    let stop = t.join("stop");
    let mut cmd = dotnet();
    cmd.arg(app_out.join("Holder.dll"))
        .arg(&stop)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    let mut child = cmd.spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    lines.read_line(&mut line).unwrap();
    let app = App { child, stop };
    let pid: u32 = line
        .trim()
        .strip_prefix("PID=")
        .unwrap_or_else(|| panic!("no PID line: {line:?}"))
        .parse()
        .unwrap();
    assert_eq!(pid, app.child.id());
    let pid = pid.to_string();

    // Histogram.
    let h = ok(
        &project,
        &data,
        &["attach", "dotnet", "--pid", &pid, "--op", "histogram"],
    );
    let text = h.to_string();
    assert!(
        text.contains("artifact") || text.contains("attach"),
        "{text}"
    );

    // Heap dump, read through the helper.
    let d = ok(
        &project,
        &data,
        &["attach", "dotnet", "--pid", &pid, "--op", "heap-dump"],
    );
    let all = fs::read_dir(project.join(".dla"))
        .unwrap()
        .flatten()
        .flat_map(|e| walk(&e.path()))
        .collect::<Vec<_>>();
    let heap = all
        .iter()
        .find(|p| {
            p.extension().is_some_and(|e| e == "json") && p.to_string_lossy().contains("heap")
        })
        .unwrap_or_else(|| panic!("no heap summary under .dla: {all:?}\n{d}"));
    let s = fs::read_to_string(heap).unwrap();
    assert!(
        s.contains("static:Holder.Items") || s.contains("Holder.Items"),
        "{s}"
    );
    let j: Value = serde_json::from_str(&s).unwrap();
    let holders = j["holders"].as_array().unwrap();
    let find = |key: &str| {
        holders
            .iter()
            .find(|h| h["key"] == key)
            .unwrap_or_else(|| panic!("no holder {key}"))
    };
    let items = find("static:Holder.Items");
    assert_eq!(items["kind"], "static");
    let path: Vec<&str> = items["path"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        path.iter()
            .any(|p| p.starts_with("static Holder.Items -> ")),
        "{path:?}"
    );
    assert!(path.contains(&"List._items -> System.Byte[][]"), "{path:?}");
    assert!(items["retained"].as_u64().unwrap() > 8_000_000);
    // A thread-static field is a holder of its own kind, never a static one.
    let local = find("thread-local:Holder.Local");
    assert_eq!(local["kind"], "thread-local");
    assert!(local["retained"].as_u64().unwrap() > 4_000_000);
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                v.extend(walk(&p));
            } else {
                v.push(p);
            }
        }
    }
    v
}
