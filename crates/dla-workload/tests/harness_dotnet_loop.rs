//! The C# harnesses end to end: a hook driver on a leaking and on a steady library, and the
//! xUnit 2 and xUnit 3 loops (`dla harness gen --lang dotnet --dotnet-test`).
//!
//! The tests run real `dotnet` processes and need a .NET SDK. Without one they print why they
//! did nothing and pass; with `DLA_EXPECT_DOTNET=1` a missing SDK fails them. The test that
//! reads per-type counts also needs the installed diagnostic tools (`DLA_DATA_DIR`); without
//! them it says so and does nothing.
#![cfg(unix)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use dla_core::{
    Ledger, Refusal,
    harness::HarnessAttempt,
    runtime::Runtime,
    series::{KeyMode, SeriesFile},
    state::{Consent, ConsentGiver, RunState, now_utc},
    toolctx::{StageOutcome, ToolCtx},
};
use dla_workload::harness::{
    capture::CaptureSet,
    r#gen::{GenOptions, generate},
    run::{RunOptions, RunOutput, run_points},
};
use tempfile::TempDir;

/// Whether the canary asks for a failure: `DLA_EXPECT_DOTNET=1` and no `dotnet`.
fn canary(has_dotnet: bool, expect: Option<&str>) -> Result<bool, String> {
    if has_dotnet {
        return Ok(true);
    }
    if expect == Some("1") {
        return Err("DLA_EXPECT_DOTNET=1 but no working `dotnet` was found on PATH".to_owned());
    }
    Ok(false)
}

fn has_dotnet() -> bool {
    Command::new("dotnet")
        .arg("--version")
        .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
        .env("DOTNET_NOLOGO", "1")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// True when the test can run; prints the reason and returns false when it cannot, and panics
/// when `DLA_EXPECT_DOTNET=1` says dotnet must be there.
fn dotnet_or_skip() -> bool {
    match canary(
        has_dotnet(),
        std::env::var("DLA_EXPECT_DOTNET").ok().as_deref(),
    ) {
        Ok(true) => true,
        Ok(false) => {
            eprintln!(
                "skipped: no `dotnet` on PATH (set DLA_EXPECT_DOTNET=1 to make this a failure)"
            );
            false
        }
        Err(why) => panic!("{why}"),
    }
}

#[test]
fn the_canary_fails_only_when_dotnet_is_expected() {
    assert_eq!(canary(true, None), Ok(true));
    assert_eq!(canary(true, Some("1")), Ok(true));
    assert_eq!(canary(false, None), Ok(false));
    assert_eq!(canary(false, Some("0")), Ok(false));
    assert!(canary(false, Some("1")).is_err());
}

fn apps_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../harness/dotnet/tests/apps")
}

/// Copies a test app without its build output.
fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap().flatten() {
        let name = e.file_name();
        let path = e.path();
        if path.is_dir() {
            if matches!(name.to_string_lossy().as_ref(), "bin" | "obj") {
                continue;
            }
            copy_tree(&path, &to.join(&name));
        } else {
            fs::copy(&path, to.join(&name)).unwrap();
        }
    }
}

struct Fx {
    _dir: TempDir,
    ctx: ToolCtx,
}

/// A project made of the files of the apps `apps` (each in the project root), an initialised
/// run with consent for tier 1, and the C# workload discovery done.
fn project_of(apps: &[&str], edit: impl Fn(&Path)) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    for app in apps {
        copy_tree(&apps_dir().join(app), &project);
    }
    edit(&project);
    let run_dir = project.join(".dla/r1");
    fs::create_dir_all(&run_dir).unwrap();
    let mut st =
        RunState::init(project.to_str().unwrap(), Some("s"), 3600, None, now_utc()).unwrap();
    st.run_id = "r1".into();
    st.consent = Some(Consent {
        tiers: vec![1],
        raw_values: false,
        given_by: ConsentGiver::Runner,
        recorded_at: now_utc(),
    });
    st.save(&run_dir).unwrap();
    Ledger::create(&run_dir).unwrap();
    let ctx = ToolCtx {
        project,
        run_dir,
        run_id: "r1".into(),
        source_commit: "abc".into(),
        data_flag: None,
        worker: None,
    };
    dla_workload::discover(&ctx, Some(Runtime::Dotnet)).unwrap();
    Fx { _dir: dir, ctx }
}

fn loop_opts() -> GenOptions {
    GenOptions {
        lang: Runtime::Dotnet,
        workload: None,
        driver: false,
        iter_arg: None,
        step: None,
        iterations: 6,
        warmup: 1,
        probe_findings: Vec::new(),
        entry: Vec::new(),
        next: None,
        auto_probes: true,
        package: None,
        junit: false,
        test_loop: true,
        tests: Vec::new(),
        features: Vec::new(),
        no_default_features: false,
    }
}

fn driver_opts(package: &str) -> GenOptions {
    GenOptions {
        test_loop: false,
        driver: true,
        package: Some(package.to_owned()),
        step: Some(200),
        iterations: 8,
        ..loop_opts()
    }
}

fn gen_ok(fx: &Fx, o: &GenOptions) -> StageOutcome {
    generate(&fx.ctx, o).unwrap_or_else(|r| panic!("gen refused: {r:?}"))
}

fn gen_err(fx: &Fx, o: &GenOptions) -> Refusal {
    generate(&fx.ctx, o).expect_err("gen should refuse")
}

fn run_ok(fx: &Fx, id: &str, o: &RunOptions) -> RunOutput {
    let m = fx.ctx.harness(id).unwrap();
    run_points(&fx.ctx, &m, o).unwrap_or_else(|r| {
        let ls = Command::new("ls")
            .args(["-la", "-R"])
            .arg(fx.ctx.run_dir.join("harness").join(id).join("agent"))
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        panic!(
            "run refused: {r:?}\nlogs:\n{}\nagent:\n{ls}",
            logs_of(fx, id)
        )
    })
}

fn series_of(fx: &Fx, out: &RunOutput) -> SeriesFile {
    assert_eq!(out.series.len(), 1, "{:?}", out.series);
    SeriesFile::load(&fx.ctx.run_dir, &out.series[0]).unwrap()
}

fn column(s: &SeriesFile, name: &str) -> Vec<Option<f64>> {
    let i = s.column_index(name).unwrap_or_else(|| {
        panic!(
            "no column {name}; have {:?}",
            s.columns.iter().map(|c| &c.name).collect::<Vec<_>>()
        )
    });
    s.values(i)
}

fn logs_of(fx: &Fx, id: &str) -> String {
    let dir = fx.ctx.run_dir.join("harness").join(id).join("logs");
    let mut files: Vec<_> = fs::read_dir(dir).unwrap().flatten().collect();
    files.sort_by_key(|e| e.file_name());
    files
        .iter()
        .map(|e| fs::read_to_string(e.path()).unwrap_or_default())
        .collect()
}

/// Fills the two hooks of the generated driver with one call each.
fn fill_hooks(fx: &Fx, id: &str, setup: &str, unit: &str) {
    let path = fx
        .ctx
        .run_dir
        .join("harness")
        .join(id)
        .join("driver/DlaHarness.cs");
    let text = fs::read_to_string(&path).unwrap();
    let text = text
        .replace(
            "throw new NotImplementedException(\"DLA-HOOK setup not filled\");",
            setup,
        )
        .replace(
            "throw new NotImplementedException(\"DLA-HOOK unit not filled\");",
            unit,
        );
    assert!(!text.contains("not filled"), "a hook is still empty");
    fs::write(path, text).unwrap();
}

/// Runs the harnesses of the end-to-end tests one at a time: each starts real processes.
static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------------------
// Hook driver
// ---------------------------------------------------------------------------------------

#[test]
fn the_driver_measures_a_leak_as_a_heap_that_never_shrinks() {
    if !dotnet_or_skip() {
        return;
    }
    let _g = lock();
    let fx = project_of(&["leak"], |_| {});
    let out = gen_ok(&fx, &driver_opts("Leak.csproj"));
    assert_eq!(out.summary["hooks"].as_array().map(Vec::len), Some(2));
    let m = fx.ctx.harness("H1").unwrap();
    assert!(m.is_hook_driver() && !m.is_test_loop());
    assert!(
        m.run
            .env
            .iter()
            .any(|(k, v)| k == "DOTNET_STARTUP_HOOKS" && v.ends_with("DlaAgent.dll")),
        "{:?}",
        m.run.env
    );
    assert!(
        m.run
            .env
            .iter()
            .any(|(k, v)| k == "DLA_ENTRY_ASSEMBLY" && v == "DlaDriver")
    );
    fill_hooks(&fx, "H1", "", "Leaky.Registry.Remember(key);");
    let o = RunOptions {
        modes: vec![KeyMode::Fresh],
        ..RunOptions::default()
    };
    let out = run_ok(&fx, "H1", &o);
    let s = series_of(&fx, &out);
    let heap: Vec<f64> = column(&s, "dotnet.heap_used")
        .into_iter()
        .map(|v| v.expect("a record at every round"))
        .collect();
    assert!(heap.len() >= 6, "{heap:?}");
    assert!(
        heap.windows(2).all(|w| w[1] >= w[0]),
        "not monotone: {heap:?}"
    );
    // 200 units of 2 KiB a round: the last round holds at least 1 MiB more than the first.
    assert!(heap[heap.len() - 1] - heap[0] > 1024.0 * 1024.0, "{heap:?}");
}

#[test]
fn the_driver_reads_a_bounded_cache_as_flat() {
    if !dotnet_or_skip() {
        return;
    }
    let _g = lock();
    let fx = project_of(&["decoy"], |_| {});
    gen_ok(&fx, &driver_opts("Decoy.csproj"));
    fill_hooks(&fx, "H1", "", "Steady.Window.Touch(key);");
    let o = RunOptions {
        modes: vec![KeyMode::Fresh],
        ..RunOptions::default()
    };
    let out = run_ok(&fx, "H1", &o);
    let s = series_of(&fx, &out);
    let heap: Vec<f64> = column(&s, "dotnet.heap_used")
        .into_iter()
        .map(|v| v.expect("a record at every round"))
        .collect();
    assert!(heap.len() >= 6, "{heap:?}");
    // Tolerance: the heap after the forced collection stays within 256 KiB of its first
    // value (the leak above gains more than 1 MiB over the same rounds).
    let (lo, hi) = heap
        .iter()
        .fold((f64::MAX, f64::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
    assert!(hi - lo < 256.0 * 1024.0, "not flat: {heap:?}");
}

#[test]
fn the_histogram_capture_gives_a_count_column_per_type() {
    if !dotnet_or_skip() {
        return;
    }
    let tools = dla_core::paths::tools_dir();
    if tools
        .as_deref()
        .is_none_or(|t| dla_probe::resolve_dotnet_tools(t).is_err())
    {
        eprintln!("skipped: the .NET diagnostic tools are not installed under DLA_DATA_DIR/tools");
        return;
    }
    let _g = lock();
    let fx = project_of(&["leak"], |_| {});
    gen_ok(&fx, &driver_opts("Leak.csproj"));
    fill_hooks(&fx, "H1", "", "Leaky.Registry.Remember(key);");
    let o = RunOptions {
        modes: vec![KeyMode::Fresh],
        capture: CaptureSet {
            histogram: true,
            ..CaptureSet::default()
        },
        ..RunOptions::default()
    };
    let out = run_ok(&fx, "H1", &o);
    assert!(!out.captures.is_empty(), "no capture file was kept");
    let s = series_of(&fx, &out);
    let counts: Vec<f64> = column(&s, "dotnet.type:Leaky.Entry.count")
        .into_iter()
        .flatten()
        .collect();
    assert!(counts.len() >= 2, "{counts:?}");
    assert!(counts.windows(2).all(|w| w[1] > w[0]), "{counts:?}");
}

// ---------------------------------------------------------------------------------------
// xUnit loops
// ---------------------------------------------------------------------------------------

/// The `DLA-DOTNET summary` line of a log: `(tests_run, failed_units)`.
fn summary(log: &str) -> (u64, u64) {
    // The runner's own colour codes can sit in front of the line.
    let line = log
        .lines()
        .find_map(|l| l.find("DLA-DOTNET summary:").map(|i| &l[i..]))
        .unwrap_or_else(|| panic!("no summary line in {log}"));
    let get = |key: &str| -> u64 {
        line.split_whitespace()
            .find_map(|w| w.strip_prefix(key))
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("no {key} in {line}"))
    };
    (get("tests_run="), get("failed_units="))
}

/// Makes the fifth test of the app fail in every run.
fn one_failing(project: &Path) {
    let p = project.join("LeakTests.cs");
    let text = fs::read_to_string(&p).unwrap();
    let text = text.replace(
        "Environment.GetEnvironmentVariable(\"DLA_APP_FAIL\") == \"1\"",
        "true",
    );
    assert!(
        text.contains("== \"1\"") || text.contains("if (true)"),
        "{text}"
    );
    fs::write(p, text).unwrap();
}

/// Makes every test of the app fail.
fn all_failing(project: &Path) {
    let body: String = ["First", "Second", "Third"]
        .iter()
        .map(|n| format!("    [Fact] public void {n}() {{ Assert.Equal(1, 2); }}\n"))
        .collect();
    fs::write(
        project.join("LeakTests.cs"),
        format!("using Xunit;\n\npublic class LeakTests\n{{\n{body}}}\n"),
    )
    .unwrap();
}

fn loop_passes(app: &str, framework: &str) {
    loop_passes_with(app, framework, |_| {});
}

fn loop_passes_with(app: &str, framework: &str, edit: impl Fn(&Path)) {
    let fx = project_of(&[app], edit);
    let out = gen_ok(&fx, &loop_opts());
    let m = fx.ctx.harness("H1").unwrap();
    assert!(m.is_test_loop() && m.is_dotnet_loop() && !m.is_hook_driver());
    assert_eq!(m.key_modes, [KeyMode::Fresh]);
    assert_eq!(m.tools, ["dotnet-test-loop"]);
    assert!(
        out.summary["instructions"]
            .as_str()
            .unwrap()
            .starts_with("nothing to fill"),
        "{}",
        out.summary
    );
    let doc = fs::read_to_string(fx.ctx.run_dir.join("harness/H1/dotnet-tests.json")).unwrap();
    assert!(doc.contains(framework), "{doc}");
    let run = run_ok(&fx, "H1", &RunOptions::default());
    let s = series_of(&fx, &run);
    let heap = column(&s, "dotnet.heap_used");
    assert!(
        heap.len() >= 7 && heap.iter().all(Option::is_some),
        "{heap:?}"
    );
    let (tests_run, failed) = summary(&logs_of(&fx, "H1"));
    assert!(tests_run > 0, "no test ran");
    assert_eq!(failed, 0);
}

#[test]
fn the_xunit2_loop_runs_the_tests_every_round() {
    if !dotnet_or_skip() {
        return;
    }
    let _g = lock();
    loop_passes("xunit2", "xunit2");
}

#[test]
fn the_xunit3_loop_runs_the_tests_every_round() {
    if !dotnet_or_skip() {
        return;
    }
    let _g = lock();
    loop_passes("xunit3", "xunit3");
}

/// Moves the package versions of the test project into a `Directory.Packages.props` at the
/// project root (central package management).
fn central_packages(project: &Path) {
    let csproj = project.join("Xunit2App.csproj");
    let text = fs::read_to_string(&csproj).unwrap();
    let mut versions = String::new();
    let mut out = String::new();
    for line in text.lines() {
        if let (Some(a), Some(b)) = (line.find("Include=\""), line.find(" Version=\"")) {
            let name = line[a + 9..].split('"').next().unwrap();
            let version = line[b + 10..].split('"').next().unwrap();
            versions.push_str(&format!(
                "    <PackageVersion Include=\"{name}\" Version=\"{version}\" />\n"
            ));
            out.push_str(&format!("    <PackageReference Include=\"{name}\" />\n"));
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    fs::write(&csproj, out).unwrap();
    fs::write(
        project.join("Directory.Packages.props"),
        format!(
            "<Project>\n  <PropertyGroup>\n    <ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally>\n  </PropertyGroup>\n  <ItemGroup>\n{versions}  </ItemGroup>\n</Project>\n"
        ),
    )
    .unwrap();
    fs::write(project.join("Directory.Build.props"), "<Project />\n").unwrap();
}

#[test]
fn the_xunit2_loop_builds_where_package_versions_are_central() {
    if !dotnet_or_skip() {
        return;
    }
    let _g = lock();
    loop_passes_with("xunit2", "xunit2", central_packages);
}

fn loop_failures(app: &str) {
    // One failing test: the series is kept and the failed units are counted.
    let fx = project_of(&[app], one_failing);
    gen_ok(&fx, &loop_opts());
    let run = run_ok(&fx, "H1", &RunOptions::default());
    let s = series_of(&fx, &run);
    assert!(column(&s, "dotnet.heap_used").len() >= 7);
    let (tests_run, failed) = summary(&logs_of(&fx, "H1"));
    assert!(tests_run > 0 && failed > 0, "{tests_run} {failed}");

    // Every test failing: the loop exits 2 and no series is written.
    let fx = project_of(&[app], all_failing);
    gen_ok(&fx, &loop_opts());
    let m = fx.ctx.harness("H1").unwrap();
    let r = run_points(&fx.ctx, &m, &RunOptions::default()).expect_err("every test fails");
    assert_eq!(r.code, "harness-failed", "{r:?}");
    assert!(r.message.contains("non-zero code"), "{}", r.message);
    assert!(
        logs_of(&fx, "H1").contains("DLA-DOTNET"),
        "{}",
        logs_of(&fx, "H1")
    );
}

#[test]
fn a_failing_xunit2_test_keeps_the_series_and_all_failing_exits_2() {
    if !dotnet_or_skip() {
        return;
    }
    let _g = lock();
    loop_failures("xunit2");
}

#[test]
fn a_failing_xunit3_test_keeps_the_series_and_all_failing_exits_2() {
    if !dotnet_or_skip() {
        return;
    }
    let _g = lock();
    loop_failures("xunit3");
}

// ---------------------------------------------------------------------------------------
// Refusals and the queue
// ---------------------------------------------------------------------------------------

const NUNIT_PROJECT: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>net8.0</TargetFramework>
    <IsPackable>false</IsPackable>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Microsoft.NET.Test.Sdk" Version="17.11.1" />
    <PackageReference Include="NUnit" Version="4.2.2" />
  </ItemGroup>
</Project>
"#;

#[test]
fn an_nunit_project_is_refused() {
    let fx = project_of(&[], |project| {
        fs::create_dir_all(project).unwrap();
        fs::write(project.join("Shop.Tests.csproj"), NUNIT_PROJECT).unwrap();
        fs::write(
            project.join("ShopTests.cs"),
            "using NUnit.Framework;\npublic class ShopTests { [Test] public void Works() { Assert.Pass(); } }\n",
        )
        .unwrap();
    });
    let r = gen_err(&fx, &loop_opts());
    assert_eq!(r.code, "invalid-value", "{r:?}");
    assert!(
        r.message
            .contains("not supported for dotnet: NUnit loop (after 1.0)"),
        "{}",
        r.message
    );
    assert!(HarnessAttempt::dotnet_loop_refused(&fx.ctx.run_dir));
    assert!(!fx.ctx.run_dir.join("harness/H1").exists());
}

#[test]
fn dotnet_test_is_refused_without_a_test_project() {
    let fx = project_of(&["leak"], |_| {});
    let r = gen_err(&fx, &loop_opts());
    assert_eq!(r.code, "workload-required", "{r:?}");
    assert!(r.message.contains("no .NET test project"), "{}", r.message);
}
