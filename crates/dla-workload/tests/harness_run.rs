//! End-to-end tests of `dla harness run` on copies of the benchmark fixtures.
//!
//! Unix only: on Windows the harness has no allocator shim, no process groups and no
//! `/proc`, and its command-mode support is a recorded gap (docs/VERIFY.md).
//!
//! Each test writes a manifest by hand (the way `dla harness gen` does), runs
//! [`run_points`] and checks the produced series: leak fixtures grow in the column that
//! names the leak, their paired controls stay flat. A test prints why it is skipped when
//! the toolchain it needs is missing.
#![cfg(unix)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use dla_core::{
    FindingId, Ledger,
    harness::{AgentKind, CommandSpec, HarnessManifest, HarnessMode, ProbeSpec, ProbeTarget},
    runtime::Runtime,
    series::{KeyMode, SeriesFile, SeriesRegion},
    state::{Consent, ConsentGiver, RunState, now_utc},
    toolctx::ToolCtx,
};
use dla_stats::{GateThresholds, GateVerdict, analyze};
use dla_workload::harness::run::{RunOptions, RunOutput, run, run_points};
use tempfile::TempDir;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Whether `tool` starts; prints the skip reason when not.
fn have(tools: &[&str]) -> bool {
    for t in tools {
        let args: &[&str] = match *t {
            "go" => &["version"],
            "java" | "javac" => &["-version"],
            "sh" => &["-c", "true"],
            _ => &["--version"],
        };
        let ok = Command::new(t)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            eprintln!("skipped: {t} is not available");
            return false;
        }
    }
    true
}

/// Major version of the `java` on the path (8 for `1.8.0`); 0 when it cannot be read.
fn java_major() -> u32 {
    let Ok(o) = Command::new("java")
        .arg("-version")
        .env_remove("JAVA_TOOL_OPTIONS")
        .output()
    else {
        return 0;
    };
    let text = String::from_utf8_lossy(&o.stderr).into_owned();
    let Some(v) = text.split('"').nth(1) else {
        return 0;
    };
    let mut parts = v.split(['.', '-', '+']);
    let first: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    if first == 1 {
        parts.next().and_then(|p| p.parse().ok()).unwrap_or(0)
    } else {
        first
    }
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if src.is_dir() {
            copy_dir(&src, &dst);
        } else {
            fs::copy(&src, &dst).unwrap();
        }
    }
}

struct Fx {
    _dir: TempDir,
    ctx: ToolCtx,
    hdir: PathBuf,
    work: PathBuf,
    agent: PathBuf,
}

/// A run directory with consent for `tiers`, and harness `H1` holding a scratch copy of
/// the fixture project and the agent files of `lang_dirs` (under `harness/`).
fn fixture(name: &str, lang_dirs: &[&str], tiers: &[u8]) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let run_dir = project.join(".dla/r1");
    fs::create_dir_all(&run_dir).unwrap();
    let mut st =
        RunState::init(project.to_str().unwrap(), Some("s"), 3600, None, now_utc()).unwrap();
    st.run_id = "r1".into();
    if !tiers.is_empty() {
        st.consent = Some(Consent {
            tiers: tiers.to_vec(),
            raw_values: false,
            given_by: ConsentGiver::Runner,
            recorded_at: now_utc(),
        });
    }
    st.save(&run_dir).unwrap();
    Ledger::create(&run_dir).unwrap();
    let ctx = ToolCtx {
        project,
        run_dir: run_dir.clone(),
        run_id: "r1".into(),
        source_commit: "abc".into(),
        data_flag: None,
        worker: None,
    };
    let hdir = run_dir.join("harness/H1");
    let work = hdir.join("work");
    let agent = hdir.join("agent");
    fs::create_dir_all(&agent).unwrap();
    if name.is_empty() {
        fs::create_dir_all(&work).unwrap();
    } else {
        copy_dir(
            &repo().join("bench/fixtures").join(name).join("project"),
            &work,
        );
    }
    for l in lang_dirs {
        for e in fs::read_dir(repo().join("harness").join(l)).unwrap() {
            let e = e.unwrap();
            if e.path().is_file() {
                fs::copy(e.path(), agent.join(e.file_name())).unwrap();
            }
        }
    }
    Fx {
        _dir: dir,
        ctx,
        hdir,
        work,
        agent,
    }
}

fn manifest(
    runtime: Runtime,
    argv: &[&str],
    env: Vec<(String, String)>,
    step: u64,
) -> HarnessManifest {
    HarnessManifest {
        sibling_of: Default::default(),
        purpose: None,
        targets: Vec::new(),
        schema_version: 1,
        id: "H1".into(),
        runtime,
        mode: HarnessMode::Command,
        workload: Some("test".into()),
        scratch: "harness/H1/work".into(),
        build: None,
        run: CommandSpec {
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            cwd: ".".into(),
            env,
        },
        iter_arg: Some("{n}".into()),
        warmup: 1,
        iterations: 8,
        step,
        key_modes: vec![KeyMode::Native],
        probes: vec![],
        agent: AgentKind::None,
        detectors: vec![],
        tools: vec![],
        gaps: vec![],
        timeout_secs: 120,
        ffi: None,
        captures: vec![],
    }
}

fn spec(argv: &[&str]) -> CommandSpec {
    CommandSpec {
        argv: argv.iter().map(|s| (*s).to_owned()).collect(),
        cwd: ".".into(),
        env: vec![],
    }
}

fn s(v: &str) -> String {
    v.to_owned()
}

fn write_manifest(fx: &Fx, m: &HarnessManifest) {
    m.save(&fx.ctx.run_dir).unwrap();
    let probes = serde_json::json!({"probes": m.probes});
    fs::write(fx.hdir.join("probes.json"), probes.to_string()).unwrap();
}

/// Post-warm-up `(x, y)` of a column.
fn post(series: &SeriesFile, name: &str) -> Vec<(f64, f64)> {
    let i = series.column_index(name).unwrap_or_else(|| {
        panic!(
            "no column {name}; have {:?}",
            series.columns.iter().map(|c| &c.name).collect::<Vec<_>>()
        )
    });
    series.post_warmup(i)
}

fn passes(series: &SeriesFile, name: &str) -> bool {
    let i = series.column_index(name).unwrap();
    let counter = series.columns[i].kind == dla_core::series::ColumnKind::Counter;
    let pts = post(series, name);
    let tail = (series.warmup > 0)
        .then(|| series.points.get(series.warmup as usize - 1))
        .flatten()
        .and_then(|p| Some((p.x, p.values.get(i).copied().flatten()?)));
    analyze(&pts, tail, counter, &GateThresholds::default()).gate == GateVerdict::Pass
}

fn ratio(series: &SeriesFile, name: &str) -> f64 {
    let p = post(series, name);
    p.last().unwrap().1 / p.first().unwrap().1.max(1.0)
}

fn load(fx: &Fx, out: &RunOutput, i: usize) -> SeriesFile {
    let s = SeriesFile::load(&fx.ctx.run_dir, &out.series[i]).unwrap();
    // DLA_TEST_KEEP=<dir> keeps a copy of every series read, for debugging.
    if let Ok(dir) = std::env::var("DLA_TEST_KEEP") {
        let n = std::fs::read_dir(&dir).map_or(0, Iterator::count);
        let path = Path::new(&dir).join(format!("{n}-{:?}.json", s.source.runtime));
        let _ = fs::write(path, serde_json::to_string_pretty(&s).unwrap());
    }
    s
}

/// Compiles the JVM agent of `fx` into `agent/dla-agent.jar`.
fn build_jvm_agent(fx: &Fx) -> PathBuf {
    let classes = fx.agent.join("classes");
    fs::create_dir_all(&classes).unwrap();
    assert!(
        Command::new("javac")
            .arg("-d")
            .arg(&classes)
            .arg(fx.agent.join("DlaAgent.java"))
            .arg(fx.agent.join("DlaDump.java"))
            .arg(fx.agent.join("DlaCapture.java"))
            .env_remove("JAVA_TOOL_OPTIONS")
            .status()
            .unwrap()
            .success()
    );
    let jar = fx.agent.join("dla-agent.jar");
    assert!(
        Command::new("jar")
            .args(["--create", "--file"])
            .arg(&jar)
            .arg("--manifest")
            .arg(fx.agent.join("MANIFEST.MF"))
            .arg("-C")
            .arg(&classes)
            .arg(".")
            .env_remove("JAVA_TOOL_OPTIONS")
            .status()
            .unwrap()
            .success()
    );
    jar
}

#[test]
fn python_report_memo_leaks_in_its_probe_and_the_bounded_control_does_not() {
    if !have(&["python3"]) {
        return;
    }
    let mut results = Vec::new();
    for fixture_name in ["python-report-memo", "python-report-memo-bounded"] {
        let fx = fixture(fixture_name, &["python"], &[1]);
        let mut m = manifest(
            Runtime::Python,
            &["python3", "-m", "reports.load", "--iterations", "{n}"],
            vec![(s("PYTHONPATH"), fx.agent.to_string_lossy().into_owned())],
            250,
        );
        m.agent = AgentKind::PySitecustomize;
        m.probes = vec![ProbeSpec {
            id: s("P1"),
            finding: Some(FindingId::new(1)),
            target: ProbeTarget::PyAttr {
                module: s("reports.builder"),
                qualname: s("ReportBuilder.category_totals"),
            },
            site: Some(s("reports/builder.py:18")),
        }];
        write_manifest(&fx, &m);
        let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
        assert_eq!(out.series.len(), 1);
        assert_eq!(out.points, 9);
        let series = load(&fx, &out, 0);
        assert_eq!(series.warmup, 1);
        assert_eq!(series.points.len(), 9);
        assert_eq!(series.points[8].x, 2250.0);
        let probe = series
            .columns
            .iter()
            .find(|c| c.name.starts_with("probe:") && c.name.contains("category_totals"))
            .unwrap_or_else(|| {
                panic!(
                    "no probe column in {:?}",
                    series.columns.iter().map(|c| &c.name).collect::<Vec<_>>()
                )
            })
            .clone();
        assert_eq!(probe.site.as_deref(), Some("reports/builder.py:18"));
        assert_eq!(probe.finding, Some(FindingId::new(1)));
        results.push((
            passes(&series, &probe.name),
            ratio(&series, "py.traced"),
            series,
        ));
    }
    let (leak_gate, leak_ratio, leak) = &results[0];
    let (ctl_gate, ctl_ratio, _) = &results[1];
    assert!(leak_gate, "the lru_cache probe must grow every point");
    assert!(
        *leak_ratio > 2.0,
        "py.traced of the leak grows: {leak_ratio}"
    );
    assert!(!ctl_gate, "the bounded cache stays at its maxsize");
    assert!(
        *ctl_ratio < 1.2,
        "py.traced of the control is flat: {ctl_ratio}"
    );
    assert!(leak.column_index("os.vm_hwm").is_some());
    assert!(leak.column_index("py.traced.pre_gc").is_some());
}

#[test]
fn python_run_writes_workload_evidence_coverage_and_process_records() {
    if !have(&["python3"]) {
        return;
    }
    let fx = fixture("python-report-memo", &["python"], &[1]);
    // Entry points as `dla workload discover` lists them.
    dla_core::coverage::CoverageManifest::update(&fx.ctx.run_dir, |c| {
        c.set_entry_points(
            "python",
            dla_core::coverage::EntryPoints {
                discovered: vec![
                    s("reports/builder.py::ReportBuilder.category_totals"),
                    s("reports/store.py::never_called_here"),
                ],
                ..Default::default()
            },
        );
    })
    .unwrap();
    let mut m = manifest(
        Runtime::Python,
        &["python3", "-m", "reports.load", "--iterations", "{n}"],
        vec![(s("PYTHONPATH"), fx.agent.to_string_lossy().into_owned())],
        250,
    );
    m.iterations = 3;
    write_manifest(&fx, &m);
    let o = run(&fx.ctx, "H1", &RunOptions::default()).unwrap();
    assert_eq!(o.summary["harness"], "H1");
    assert_eq!(o.summary["next"], "dla trend S1");
    let ledger = fx.ctx.ledger().unwrap();
    let ev = ledger.evidence().last().unwrap().clone();
    assert_eq!(ev.kind, dla_core::EvidenceKind::Workload);
    assert_eq!(ev.authority, dla_core::Authority::Test);
    assert_eq!(dla_core::harness::harness_id_of(&ev.result), Some("H1"));
    assert!(serde_json::to_vec(&ev.result).unwrap().len() <= 2048);
    assert_eq!(ev.result["series"][0], "S1");
    let cov = dla_core::CoverageManifest::load(&fx.ctx.run_dir)
        .unwrap()
        .unwrap();
    let w = &cov.workers["python"];
    assert_eq!(w.iterations, Some(750));
    assert!(
        w.entry_points
            .exercised
            .contains(&s("reports/builder.py::ReportBuilder.category_totals")),
        "exercised: {:?}",
        w.entry_points.exercised
    );
    assert!(
        !w.entry_points
            .exercised
            .iter()
            .any(|e| e.contains("never_called"))
    );
    let state = RunState::load(&fx.ctx.run_dir).unwrap();
    assert_eq!(state.processes.len(), 4);
    assert!(state.processes.iter().all(|p| p.stopped_at.is_some()));
}

#[test]
fn node_timers_are_counted_by_site_and_the_cleared_control_has_none() {
    if !have(&["node"]) {
        return;
    }
    let mut results = Vec::new();
    for name in ["node-socket-heartbeat", "node-socket-heartbeat-cleared"] {
        let fx = fixture(name, &["node"], &[1]);
        let preload = fx.agent.join("dla-preload.cjs");
        let mut m = manifest(
            Runtime::Node,
            &["node", "load.js", "--iterations", "{n}"],
            vec![
                (
                    s("NODE_OPTIONS"),
                    format!("--require {}", preload.display()),
                ),
                (s("NODE_V8_COVERAGE"), s("{cov}")),
            ],
            500,
        );
        m.agent = AgentKind::NodePreload;
        write_manifest(&fx, &m);
        dla_core::coverage::CoverageManifest::update(&fx.ctx.run_dir, |c| {
            c.set_entry_points(
                "node",
                dla_core::coverage::EntryPoints {
                    discovered: vec![
                        s("src/heartbeat.js::startHeartbeat"),
                        s("src/metrics.js::neverRun"),
                    ],
                    ..Default::default()
                },
            );
        })
        .unwrap();
        let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
        if name == "node-socket-heartbeat" {
            let cov = dla_core::CoverageManifest::load(&fx.ctx.run_dir)
                .unwrap()
                .unwrap();
            assert_eq!(
                cov.workers["node"].entry_points.exercised,
                vec![s("src/heartbeat.js::startHeartbeat")],
                "{:?}",
                out.limitations
            );
        }
        results.push(load(&fx, &out, 0));
    }
    let leak = &results[0];
    let name = "node.timers@src/heartbeat.js:15";
    assert!(
        passes(leak, name),
        "timers at the setInterval site grow by n each point"
    );
    let i = leak.column_index(name).unwrap();
    assert_eq!(leak.columns[i].site.as_deref(), Some("src/heartbeat.js:15"));
    assert_eq!(leak.points[8].values[i], Some(4500.0));
    assert!(ratio(leak, "node.heap_used") > 2.0);
    let ctl = &results[1];
    assert!(ctl.column_index(name).is_none() || !passes(ctl, name));
    assert!(ratio(ctl, "node.heap_used") < 1.3);
}

/// A probe whose root the walk cannot enter writes no column and says so: before, a controller whose
/// state sits in `#private` fields (own keys: none), a function and a leaf each read a constant 1, and a
/// flat line like that refuted a true finding. Roots that can be measured keep their column.
#[test]
fn node_probe_of_an_unenterable_root_writes_no_column_and_a_limitation() {
    if !have(&["node"]) {
        return;
    }
    let fx = fixture("", &["node"], &[1]);
    fs::write(
        fx.work.join("state.js"),
        "'use strict';\n\
         const stop = new AbortController();\n\
         class Vault { #m = new Map(); put(k) { this.#m.set(k, k); } }\n\
         const vault = new Vault();\n\
         class Box { constructor() { this.items = []; } }\n\
         const box = new Box();\n\
         const plain = {};\n\
         const bare = Object.create(null);\n\
         const registry = new Map();\n\
         const list = [];\n\
         const handler = () => registry.size;\n\
         const pending = new Promise(() => {});\n\
         class Cache extends Map {}\n\
         const cache = new Cache();\n\
         function grow(i) { vault.put(i); box.items.push(i); plain['k' + i] = i; bare['k' + i] = i; registry.set(i, i); list.push(i); cache.set(i, i); }\n\
         module.exports = { grow };\n",
    )
    .unwrap();
    fs::write(
        fx.work.join("run.js"),
        "'use strict';\nconst { grow } = require('./state');\n\
         const n = Number.parseInt(process.argv[2], 10);\n\
         for (let i = 0; i < n; i++) grow(i);\n",
    )
    .unwrap();
    let preload = fx.agent.join("dla-preload.cjs");
    let mut m = manifest(
        Runtime::Node,
        &["node", "run.js", "{n}"],
        vec![(
            s("NODE_OPTIONS"),
            format!("--require {}", preload.display()),
        )],
        500,
    );
    m.agent = AgentKind::NodePreload;
    m.probes = [
        "stop", "vault", "box", "plain", "bare", "registry", "list", "handler", "pending", "cache",
    ]
    .iter()
    .enumerate()
    .map(|(i, name)| ProbeSpec {
        id: format!("P{}", i + 1),
        finding: None,
        target: ProbeTarget::NodeBinding {
            file: s("state.js"),
            name: (*name).to_owned(),
        },
        site: None,
    })
    .collect();
    write_manifest(&fx, &m);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let series = load(&fx, &out, 0);
    let cols: Vec<&str> = series.columns.iter().map(|c| c.name.as_str()).collect();
    for name in ["stop", "vault", "handler", "pending"] {
        let col = format!("probe:state.js:{name}");
        assert!(
            !cols.iter().any(|c| c.starts_with(&col)),
            "{name} must have no column: {cols:?}"
        );
        assert!(
            out.limitations
                .iter()
                .any(|l| l.contains(&format!("probe state.js:{name}:"))
                    && l.contains("cannot measure")),
            "{name}: {:?}",
            out.limitations
        );
    }
    for name in ["box", "plain", "bare", "registry", "list", "cache"] {
        let col = format!("probe:state.js:{name}");
        assert!(
            cols.iter().any(|c| c.starts_with(&col)),
            "{name} keeps its column: {cols:?}"
        );
    }
    assert!(passes(&series, "probe:state.js:registry.size"), "{cols:?}");
}

/// The purge record's `before` is the reading the column's series holds at the last point
/// (after that point's forced collections), so per-step garbage collected by the purge is
/// not counted as released memory: a small retained growth plus large per-step garbage is
/// a `retained` purge.
/// With the pre-collection `before` the garbage looked like most of the growth (ratio 0.6).
#[test]
fn node_gc_purge_of_retained_growth_with_garbage_is_retained() {
    if !have(&["node"]) {
        return;
    }
    let fx = fixture("", &["node"], &[1]);
    fs::write(
        fx.work.join("grow.js"),
        "'use strict';\n\
         const n = Number.parseInt(process.argv[2], 10);\n\
         globalThis.KEEP = [];\n\
         let garbage = null;\n\
         for (let i = 0; i < n; i++) {\n\
           if (i % 10 === 0) KEEP.push({ i, s: 'k' + i });\n\
           garbage = new Array(2000).fill(i);\n\
         }\n",
    )
    .unwrap();
    let preload = fx.agent.join("dla-preload.cjs");
    let mut m = manifest(
        Runtime::Node,
        &["node", "grow.js", "{n}"],
        vec![(
            s("NODE_OPTIONS"),
            format!("--require {}", preload.display()),
        )],
        20000,
    );
    m.agent = AgentKind::NodePreload;
    write_manifest(&fx, &m);
    let opts = RunOptions {
        purge: Some(s("gc")),
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    let series = load(&fx, &out, 0);
    let ev = series
        .events
        .iter()
        .find(|e| e.kind == "purge:gc")
        .unwrap_or_else(|| panic!("no purge event: {:?}", out.limitations));
    let detail: serde_json::Value = serde_json::from_str(ev.detail.as_deref().unwrap()).unwrap();
    let num = |side: &str, key: &str| detail[side][key].as_f64().unwrap();
    let i = series.column_index("node.heap_used").unwrap();
    let last = series.points.last().unwrap().values[i].unwrap();
    // `before` is the series' own last reading, not a pre-collection one.
    assert_eq!(num("before", "node.heap_used"), last, "{detail}");
    let warm = series.points[series.warmup as usize - 1].values[i].unwrap();
    let growth = num("before", "node.heap_used") - warm;
    let drop = num("before", "node.heap_used") - num("after", "node.heap_used");
    assert!(growth > 0.0, "{detail}");
    assert!(
        drop <= 0.2 * growth,
        "retained growth looks released: {detail}"
    );
    for key in [
        "node.heap_total",
        "node.external",
        "node.array_buffers",
        "os.rss",
    ] {
        assert!(
            detail["before"].get(key).is_some() && detail["after"].get(key).is_some(),
            "{key}: {detail}"
        );
    }
}

#[test]
fn go_goroutines_are_counted_by_creation_site() {
    if !have(&["go"]) {
        return;
    }
    let mut results = Vec::new();
    for (name, cmd) in [
        ("go-subscription-workers", "./cmd/notifyd"),
        ("go-subscription-workers-closed", "./cmd/notifyd"),
    ] {
        let fx = fixture(name, &["go"], &[1]);
        let tmpl = fs::read_to_string(fx.agent.join("zz_dla_harness_test.go.tmpl")).unwrap();
        fs::write(
            fx.work.join("cmd/notifyd/zz_dla_harness_test.go"),
            tmpl.replace("@@DLA_PACKAGE@@", "main"),
        )
        .unwrap();
        let mut m = manifest(
            Runtime::Go,
            &[
                "go",
                "test",
                "-vet=off",
                "-count=1",
                "-run",
                "^TestDLAHarness$",
                "-coverprofile",
                "{cov}/{label}.out",
                "-coverpkg=./...",
                cmd,
            ],
            vec![
                (s("DLA_ARGS"), s(r#"["-n","{n}"]"#)),
                (s("GOFLAGS"), s("-mod=mod")),
                (s("GOPROXY"), s("off")),
            ],
            500,
        );
        m.agent = AgentKind::GoTestWrapper;
        write_manifest(&fx, &m);
        dla_core::coverage::CoverageManifest::update(&fx.ctx.run_dir, |c| {
            c.set_entry_points(
                "go",
                dla_core::coverage::EntryPoints {
                    discovered: vec![s("internal/notify/hub.go::Hub.Open")],
                    ..Default::default()
                },
            );
        })
        .unwrap();
        let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
        let cov = dla_core::CoverageManifest::load(&fx.ctx.run_dir)
            .unwrap()
            .unwrap();
        if name == "go-subscription-workers" {
            assert!(
                cov.workers["go"]
                    .entry_points
                    .exercised
                    .contains(&s("internal/notify/hub.go::Hub.Open")),
                "go coverage: {:?} / {:?}",
                cov.workers["go"].entry_points,
                out.limitations
            );
        }
        results.push(load(&fx, &out, 0));
    }
    let leak = &results[0];
    let name = "go.goroutines@internal/notify/subscription.go:33";
    assert!(passes(leak, name));
    let i = leak.column_index(name).unwrap();
    assert_eq!(leak.points[8].values[i], Some(4500.0));
    assert!(ratio(leak, "go.heap_live") > 2.0);
    let ctl = &results[1];
    assert!(ctl.column_index(name).is_none());
    assert!(ratio(ctl, "go.heap_live") < 1.5);
}

/// A Go program whose state lives in locals of the workload: `fill` allocates `-n` buffers of
/// 8 KB, `main` keeps them while it sleeps 250 ms and returns, so they are dead at exit.
const GO_LOCALS_MAIN: &str = r#"package main

import (
	"flag"
	"runtime"
	"time"
)

//go:noinline
func fill(n int) [][]byte {
	held := make([][]byte, 0, 16)
	for i := 0; i < n; i++ {
		b := make([]byte, 8192)
		b[0] = byte(i)
		held = append(held, b)
	}
	return held
}

func main() {
	n := flag.Int("n", 0, "buffers to allocate")
	flag.Parse()
	held := fill(*n)
	time.Sleep(250 * time.Millisecond)
	runtime.KeepAlive(held)
}
"#;

/// A Go program that returns at once.
const GO_NOTHING_MAIN: &str = r#"package main

import "flag"

func main() {
	flag.Int("n", 0, "ignored")
	flag.Parse()
}
"#;

/// Runs a command-mode Go harness over an inline project (`main_src` in the root package),
/// five points at step 1000, with `env` added and the captures of `capture`.
fn go_inline(
    main_src: &str,
    env: &[(&str, &str)],
    capture: dla_workload::harness::capture::CaptureSet,
) -> (Fx, RunOutput, SeriesFile) {
    let fx = fixture("", &["go"], &[1]);
    fs::write(
        fx.work.join("go.mod"),
        "module example.com/inrun\n\ngo 1.21\n",
    )
    .unwrap();
    fs::write(fx.work.join("main.go"), main_src).unwrap();
    let tmpl = fs::read_to_string(fx.agent.join("zz_dla_harness_test.go.tmpl")).unwrap();
    fs::write(
        fx.work.join("zz_dla_harness_test.go"),
        tmpl.replace("@@DLA_PACKAGE@@", "main"),
    )
    .unwrap();
    let mut vars = vec![
        (s("DLA_ARGS"), s(r#"["-n","{n}"]"#)),
        (s("GOFLAGS"), s("-mod=mod")),
        (s("GOPROXY"), s("off")),
    ];
    vars.extend(env.iter().map(|(k, v)| (s(k), s(v))));
    let mut m = manifest(
        Runtime::Go,
        &[
            "go",
            "test",
            "-vet=off",
            "-count=1",
            "-run",
            "^TestDLAHarness$",
            "-coverprofile",
            "{cov}/{label}.out",
            "-coverpkg=./...",
            ".",
        ],
        vars,
        1000,
    );
    m.agent = AgentKind::GoTestWrapper;
    m.iterations = 4;
    write_manifest(&fx, &m);
    let opts = RunOptions {
        capture,
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    let series = load(&fx, &out, 0);
    (fx, out, series)
}

#[test]
fn go_command_mode_reads_state_owned_by_locals_while_the_workload_runs() {
    if !have(&["go"]) {
        return;
    }
    let (_fx, _out, series) = go_inline(GO_LOCALS_MAIN, &[], Default::default());
    // The exit reading is of a finished program: the buffers are dead, whatever n was.
    let base = series.column_index("go.heap_live").unwrap();
    for p in &series.points {
        assert!(
            p.values[base].unwrap() < 1e6,
            "exit go.heap_live at n={}: {:?}",
            p.x,
            p.values[base]
        );
    }
    // The reading taken in the run holds the buffers: above half of what was allocated at the
    // last point, and rising over the points.
    let col = post(&series, "go.heap_live.in_run");
    let (last_x, last) = *col.last().unwrap();
    assert!(
        last > 0.5 * last_x * 8192.0,
        "in-run reading {last} at n={last_x}: {col:?}"
    );
    assert!(last > col.first().unwrap().1 * 1.5, "{col:?}");
    assert!(series.column_index("go.heap_objects.in_run").is_some());
    let i = series.column_index("go.heap_live.in_run").unwrap();
    let m = &series.columns[i];
    assert_eq!(
        (m.region, m.after_gc, m.baseline),
        (SeriesRegion::Heap, true, false)
    );
    assert!(
        series
            .limitations
            .iter()
            .any(|l| l.contains("go.*.in_run: the floor")),
        "{:?}",
        series.limitations
    );
}

#[test]
fn go_command_mode_writes_the_heap_profile_taken_in_the_run_with_the_allocating_stack() {
    if !have(&["go"]) {
        return;
    }
    let capture = dla_workload::harness::capture::CaptureSet {
        alloc: true,
        ..Default::default()
    };
    let (fx, out, _series) = go_inline(GO_LOCALS_MAIN, &[], capture);
    let heaps: Vec<_> = out
        .captures
        .iter()
        .filter(|c| c.path.ends_with(".heap.pb.gz"))
        .collect();
    // Points that take heavy captures (the default is four of the five) get one heap profile
    // each, and none of them is the exit-time profile.
    assert!(heaps.len() >= 3, "{:?}", out.captures);
    let mut labels: Vec<_> = heaps.iter().map(|c| c.label.as_str()).collect();
    labels.dedup();
    assert_eq!(labels.len(), heaps.len(), "one heap profile per point");
    for c in &heaps {
        let role = c.role.as_deref().unwrap_or_default();
        assert!(role.contains("taken in the run"), "{role}");
    }
    let last = heaps.last().unwrap();
    let bytes = fs::read(fx.ctx.run_dir.join(&last.path)).unwrap();
    let profile =
        dla_parsers::go::heap::to_alloc_profile(&dla_parsers::go::pprof::read(&bytes).unwrap())
            .unwrap();
    let held: u64 = profile
        .groups
        .iter()
        .filter(|g| g.frames.iter().any(|f| f.function.ends_with("inrun.fill")))
        .map(|g| g.live_bytes)
        .sum();
    // How much of it the last sample saw depends on how many collections the time budget
    // allowed on a loaded machine; the exit-time profile has no stack through `fill` at all.
    assert!(
        held > 1_000_000,
        "inrun.fill holds {held} B at n={:?}: {:?}",
        last.x,
        profile
            .groups
            .iter()
            .map(|g| &g.frames[0].function)
            .collect::<Vec<_>>()
    );
}

#[test]
fn go_command_mode_says_when_no_sample_ended_and_keeps_the_base_columns() {
    if !have(&["go"]) {
        return;
    }
    for (env, line) in [
        (
            vec![],
            "the workload ended before the first sample finished",
        ),
        (
            vec![("DLA_INRUN", "off")],
            "the sampler was switched off with DLA_INRUN=off",
        ),
    ] {
        let (_fx, _out, series) = go_inline(GO_NOTHING_MAIN, &env, Default::default());
        assert!(
            series.column_index("go.heap_live.in_run").is_none(),
            "{:?}",
            series.columns.iter().map(|c| &c.name).collect::<Vec<_>>()
        );
        assert!(series.column_index("go.heap_live").is_some());
        assert!(series.column_index("go.heap_live.pre_gc").is_none());
        assert!(
            series.limitations.iter().any(|l| l.contains(line)),
            "{line}: {:?}",
            series.limitations
        );
    }
}

#[test]
fn go_command_mode_without_an_in_run_heap_profile_keeps_the_exit_profile_and_says_so() {
    if !have(&["go"]) {
        return;
    }
    let capture = dla_workload::harness::capture::CaptureSet {
        alloc: true,
        ..Default::default()
    };
    let (_fx, out, series) = go_inline(GO_LOCALS_MAIN, &[("DLA_INRUN", "off")], capture);
    let heaps: Vec<_> = out
        .captures
        .iter()
        .filter(|c| c.path.ends_with(".heap.pb.gz"))
        .collect();
    assert!(!heaps.is_empty(), "{:?}", out.captures);
    for c in &heaps {
        let role = c.role.as_deref().unwrap_or_default();
        assert!(!role.contains("taken in the run"), "{role}");
    }
    assert!(
        series
            .limitations
            .iter()
            .any(|l| l.contains("no heap profile was taken in the run")),
        "{:?}",
        series.limitations
    );
}

#[test]
fn go_driver_mode_records_carry_no_in_run_readings() {
    if !have(&["go"]) {
        return;
    }
    let fx = fixture("", &["go"], &[1]);
    fs::write(
        fx.work.join("go.mod"),
        "module example.com/drv\n\ngo 1.21\n",
    )
    .unwrap();
    fs::write(fx.work.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
    let tmpl = fs::read_to_string(fx.agent.join("zz_dla_driver_test.go.tmpl")).unwrap();
    let filled = tmpl
        .replace("@@DLA_PACKAGE@@", "main")
        .replace("@@DLA_STEP@@", "10")
        .replace("@@DLA_WARMUP@@", "1")
        .replace("@@DLA_ROUNDS@@", "2")
        .replace("@@DLA_REPEAT@@", "5")
        .replace(r#"panic("DLA-HOOK setup has not been filled in")"#, "_ = 0")
        .replace(
            r#"panic("DLA-HOOK unit has not been filled in")"#,
            "_ = make([]byte, 1024)",
        );
    fs::write(fx.work.join("zz_dla_driver_test.go"), filled).unwrap();
    let out_file = fx.work.join("driver.jsonl");
    let status = Command::new("go")
        .args([
            "test",
            "-vet=off",
            "-count=1",
            "-run",
            "^TestDLADriver$",
            ".",
        ])
        .current_dir(&fx.work)
        .env("DLA_HARNESS_OUT", &out_file)
        .env("GOFLAGS", "-mod=mod")
        .env("GOPROXY", "off")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    let text = fs::read_to_string(&out_file).unwrap();
    let records: Vec<serde_json::Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(records.len() >= 3, "{text}");
    for r in &records {
        assert!(
            r.get("values_in_run").is_none() && r.get("in_run").is_none(),
            "{r}"
        );
        assert!(r["values"]["go.heap_live"].is_number(), "{r}");
    }
}

// The shim is preloaded with `LD_PRELOAD` and symbolized with GNU `addr2line`: Linux only.
#[cfg(target_os = "linux")]
#[test]
fn native_shim_sites_are_symbolized_to_the_leaking_line() {
    if !have(&["cc", "make", "addr2line"]) {
        return;
    }
    let fx = fixture("native-frame-decoder", &["native"], &[1]);
    let lib = fx.agent.join("libdlashim.so");
    let st = Command::new("cc")
        .args([
            "-std=gnu11",
            "-O2",
            "-g",
            "-fPIC",
            "-shared",
            "-fno-optimize-sibling-calls",
            "-o",
        ])
        .arg(&lib)
        .arg(fx.agent.join("dla_alloc_shim.c"))
        .args(["-ldl", "-lpthread"])
        .status()
        .unwrap();
    assert!(st.success());
    let mut m = manifest(
        Runtime::Native,
        &["./framedec", "--iterations", "{n}"],
        vec![
            (s("LD_PRELOAD"), lib.to_string_lossy().into_owned()),
            (s("DLA_SHIM_ONLY"), s("framedec")),
        ],
        1000,
    );
    m.build = Some(spec(&["make", "-s"]));
    m.agent = AgentKind::AllocShim;
    write_manifest(&fx, &m);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let series = load(&fx, &out, 0);
    let live = "native.live_bytes@src/decoder.c:29";
    let blocks = "native.live_blocks@src/decoder.c:29";
    assert!(passes(&series, live), "{:?}", series.limitations);
    assert!(passes(&series, blocks));
    let i = series.column_index(live).unwrap();
    assert_eq!(series.columns[i].site.as_deref(), Some("src/decoder.c:29"));
    // 62 rejected frames at n=1000, 125 at 2000: one block per 16th frame.
    let b = series.column_index(blocks).unwrap();
    assert_eq!(series.points[0].values[b], Some(62.0));
    assert_eq!(series.points[1].values[b], Some(125.0));
    assert!(series.column_index("native.peak_bytes").is_some());
    assert!(series.column_index("os.vm_hwm").is_some());
    // A purge is asked for at the last point and recorded as a series event.
    let purged = run_points(
        &fx.ctx,
        &m,
        &RunOptions {
            iterations: Some(2),
            purge: Some(s("trim")),
            ..RunOptions::default()
        },
    )
    .unwrap();
    let ps = load(&fx, &purged, 0);
    assert_eq!(ps.events.len(), 1, "{:?}", ps.limitations);
    assert_eq!(ps.events[0].kind, "purge:trim");
    assert_eq!(ps.events[0].after_point, 2);
    // A second run does not rebuild.
    let before = fs::metadata(fx.work.join("framedec"))
        .unwrap()
        .modified()
        .unwrap();
    run_points(
        &fx.ctx,
        &m,
        &RunOptions {
            iterations: Some(2),
            ..RunOptions::default()
        },
    )
    .unwrap();
    assert_eq!(
        fs::metadata(fx.work.join("framedec"))
            .unwrap()
            .modified()
            .unwrap(),
        before
    );
}

/// What the build step of [`run_wrapped`] leaves at `./framedec`.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
enum Built {
    /// The binary itself.
    Plain,
    /// A libtool-style wrapper script that execs the real binary under another name.
    Wrapper,
    /// A symbolic link to the real binary under another name.
    Link,
}

/// Builds the shim, makes a manifest for `argv` with `DLA_SHIM_ONLY=shim_only` whose build step
/// leaves `built` at `./framedec`, and runs it. None when the host lacks a tool.
#[cfg(target_os = "linux")]
fn run_wrapped(argv: &[&str], shim_only: &str, built: Built) -> Option<(Fx, RunOutput)> {
    if !have(&["cc", "make", "addr2line", "sh"]) {
        return None;
    }
    let fx = fixture("native-frame-decoder", &["native"], &[1]);
    let lib = fx.agent.join("libdlashim.so");
    let st = Command::new("cc")
        .args([
            "-std=gnu11",
            "-O2",
            "-g",
            "-fPIC",
            "-shared",
            "-fno-optimize-sibling-calls",
            "-o",
        ])
        .arg(&lib)
        .arg(fx.agent.join("dla_alloc_shim.c"))
        .args(["-ldl", "-lpthread"])
        .status()
        .unwrap();
    assert!(st.success());
    let env = vec![
        (s("LD_PRELOAD"), lib.to_string_lossy().into_owned()),
        (s("DLA_SHIM_ONLY"), s(shim_only)),
    ];
    let mut m = manifest(Runtime::Native, argv, env, 1000);
    m.build = Some(spec(&match built {
        Built::Wrapper => vec![
            "sh",
            "-c",
            "make -s && mkdir -p .libs && mv framedec .libs/framedec-real && printf '#!/bin/sh\\nexec \"$(dirname \"$0\")/.libs/framedec-real\" \"$@\"\\n' > framedec && chmod +x framedec",
        ],
        Built::Link => vec![
            "sh",
            "-c",
            "make -s && mkdir -p .libs && mv framedec .libs/framedec-real && ln -s .libs/framedec-real framedec",
        ],
        Built::Plain => vec!["make", "-s"],
    }));
    m.agent = AgentKind::AllocShim;
    write_manifest(&fx, &m);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    Some((fx, out))
}

// The build step turns `./framedec` into a libtool-style wrapper script that execs the real
// binary under another name. `gen` narrowed the shim to `framedec`, a name no process
// carries once the build has run, so the run must drop `DLA_SHIM_ONLY` and still measure
// the site columns.
// The shim is preloaded with `LD_PRELOAD` and symbolized with GNU `addr2line`: Linux only.
#[cfg(target_os = "linux")]
#[test]
fn a_build_that_makes_the_program_a_wrapper_script_is_measured_without_the_narrowing() {
    let live = "native.live_bytes@src/decoder.c:29";
    let Some((fx, out)) = run_wrapped(
        &["./framedec", "--iterations", "{n}"],
        "framedec",
        Built::Wrapper,
    ) else {
        return;
    };
    let series = load(&fx, &out, 0);
    assert!(
        passes(&series, live),
        "no site column: {:?} {:?}",
        series.limitations,
        series.columns.iter().map(|c| &c.name).collect::<Vec<_>>()
    );
    assert!(
        out.limitations
            .iter()
            .any(|l| l.contains("not a native executable")),
        "{:?}",
        out.limitations
    );
    // A plain binary keeps the narrowing and says nothing about it.
    let (fx2, out2) = run_wrapped(
        &["./framedec", "--iterations", "{n}"],
        "framedec",
        Built::Plain,
    )
    .unwrap();
    assert!(
        !out2
            .limitations
            .iter()
            .any(|l| l.contains("not a native executable")),
        "{:?}",
        out2.limitations
    );
    assert!(passes(&load(&fx2, &out2, 0), live));
}

// The build step makes `./framedec` a symbolic link to the real binary under another name.
// The shim compares the executable's resolved name (`/proc/self/exe`), so the run narrows to
// `framedec-real` instead of the link's name and the site columns are measured.
#[cfg(target_os = "linux")]
#[test]
fn a_build_that_makes_the_program_a_link_narrows_to_the_resolved_name() {
    let Some((fx, out)) = run_wrapped(
        &["./framedec", "--iterations", "{n}"],
        "framedec",
        Built::Link,
    ) else {
        return;
    };
    assert!(
        passes(&load(&fx, &out, 0), "native.live_bytes@src/decoder.c:29"),
        "{:?}",
        out.limitations
    );
    assert!(
        out.limitations
            .iter()
            .any(|l| l.contains("narrowed to framedec-real")),
        "{:?}",
        out.limitations
    );
}

// A run piece `gen` could not split into words becomes `sh -c "<piece>"`; `gen` still
// narrowed to the first word of the piece, so the check reads that word, not `sh`.
#[cfg(target_os = "linux")]
#[test]
fn a_wrapper_started_through_sh_c_is_measured_without_the_narrowing() {
    let Some((fx, out)) = run_wrapped(
        &["sh", "-c", "./framedec --iterations {n}"],
        "framedec",
        Built::Wrapper,
    ) else {
        return;
    };
    assert!(
        passes(&load(&fx, &out, 0), "native.live_bytes@src/decoder.c:29"),
        "{:?}",
        out.limitations
    );
    assert!(
        out.limitations
            .iter()
            .any(|l| l.contains("not a native executable")),
        "{:?}",
        out.limitations
    );
}

// `DLA_SHIM_ONLY=java` (the JNI harnesses) is not a name taken from the program, so a
// script as the program must not drop it, nor claim it was not narrowed to that name.
#[cfg(target_os = "linux")]
#[test]
fn a_narrowing_to_another_name_is_kept_when_the_program_is_a_script() {
    let Some((_fx, out)) = run_wrapped(
        &["./framedec", "--iterations", "{n}"],
        "java",
        Built::Wrapper,
    ) else {
        return;
    };
    assert!(
        !out.limitations
            .iter()
            .any(|l| l.contains("not a native executable")),
        "{:?}",
        out.limitations
    );
    // The narrowing stayed: `java` matches no process here, so nothing is measured.
    assert!(
        load(&_fx, &out, 0)
            .column_index("native.live_bytes@src/decoder.c:29")
            .is_none(),
        "the narrowing to `java` was dropped"
    );
}

// The shape `gen` writes for a piece with a redirect: an assignment whose value holds a
// '/' comes before the program and is skipped, as `gen` skips it.
#[cfg(target_os = "linux")]
#[test]
fn an_env_word_with_a_slash_in_a_sh_c_body_does_not_hide_the_wrapper() {
    let Some((fx, out)) = run_wrapped(
        &[
            "sh",
            "-c",
            "LD_LIBRARY_PATH=/usr/lib ./framedec --iterations {n} 2>/dev/null",
        ],
        "framedec",
        Built::Wrapper,
    ) else {
        return;
    };
    assert!(
        passes(&load(&fx, &out, 0), "native.live_bytes@src/decoder.c:29"),
        "{:?}",
        out.limitations
    );
    assert!(
        out.limitations
            .iter()
            .any(|l| l.contains("not a native executable")),
        "{:?}",
        out.limitations
    );
}

// The shim is preloaded with `LD_PRELOAD` and symbolized with GNU `addr2line`: Linux only.
#[cfg(target_os = "linux")]
#[test]
fn native_peak_columns_carry_a_pool_plateau_that_live_bytes_hide() {
    if !have(&["cc", "make", "addr2line"]) {
        return;
    }
    let fx = fixture("native-glyph-cache", &["native"], &[1]);
    let lib = fx.agent.join("libdlashim.so");
    assert!(
        Command::new("cc")
            .args([
                "-std=gnu11",
                "-O2",
                "-g",
                "-fPIC",
                "-shared",
                "-fno-optimize-sibling-calls",
                "-o"
            ])
            .arg(&lib)
            .arg(fx.agent.join("dla_alloc_shim.c"))
            .args(["-ldl", "-lpthread"])
            .status()
            .unwrap()
            .success()
    );
    let mut m = manifest(
        Runtime::Native,
        &["./textrun", "--iterations", "{n}"],
        vec![(s("LD_PRELOAD"), lib.to_string_lossy().into_owned())],
        2000,
    );
    m.build = Some(spec(&["make", "-s"]));
    write_manifest(&fx, &m);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let series = load(&fx, &out, 0);
    // The cache is gone at exit: live bytes are flat, the high-water mark is in the peak.
    assert!(ratio(&series, "native.live_bytes") < 1.1);
    assert!(!passes(&series, "native.live_bytes"));
    assert!(series.column_index("native.peak_bytes").is_some());
}

#[test]
fn jvm_agent_heap_and_probe_show_the_order_cache_leak() {
    if !have(&["java", "javac", "jar"]) {
        return;
    }
    let mut results = Vec::new();
    for name in ["jvm-order-cache", "jvm-order-cache-bounded"] {
        let fx = fixture(name, &["jvm"], &[1]);
        let jar = build_jvm_agent(&fx);
        let mut m = manifest(
            Runtime::Jvm,
            &["java", "-cp", "out", "shop.Main", "{n}"],
            vec![(
                s("JAVA_TOOL_OPTIONS"),
                format!(
                    "-javaagent:{} -XX:NativeMemoryTracking=summary",
                    jar.display()
                ),
            )],
            1000,
        );
        m.build = Some(spec(&[
            "sh",
            "-c",
            "rm -rf out && mkdir out && javac -d out src/shop/*.java",
        ]));
        m.agent = AgentKind::JvmAgent;
        m.probes = vec![ProbeSpec {
            id: s("P1"),
            finding: None,
            target: ProbeTarget::JvmStatic {
                class: s("shop.OrderCache"),
                field: s("ORDERS_BY_ID"),
            },
            site: Some(s("src/shop/OrderCache.java:8")),
        }];
        write_manifest(&fx, &m);
        dla_core::coverage::CoverageManifest::update(&fx.ctx.run_dir, |c| {
            c.set_entry_points(
                "jvm",
                dla_core::coverage::EntryPoints {
                    discovered: vec![
                        s("src/shop/OrderCache.java::OrderCache.store"),
                        s("src/shop/NotLoaded.java::NotLoaded.f"),
                    ],
                    ..Default::default()
                },
            );
        })
        .unwrap();
        let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
        let cov = dla_core::CoverageManifest::load(&fx.ctx.run_dir)
            .unwrap()
            .unwrap();
        assert_eq!(
            cov.workers["jvm"].entry_points.exercised,
            vec![s("src/shop/OrderCache.java::OrderCache.store")],
            "{:?}",
            out.limitations
        );
        results.push(load(&fx, &out, 0));
    }
    let probe = "probe:shop.OrderCache.ORDERS_BY_ID";
    let leak = &results[0];
    assert!(passes(leak, probe));
    let i = leak.column_index(probe).unwrap();
    assert_eq!(
        leak.columns[i].site.as_deref(),
        Some("src/shop/OrderCache.java:8")
    );
    // Absolute rises, not ratios: the base heap depends on the JDK and on how loaded the
    // machine is, the per-request growth does not.
    let rise = |s: &SeriesFile| {
        let h = post(s, "jvm.heap_used");
        h.last().unwrap().1 - h.first().unwrap().1
    };
    let leak_rise = rise(leak);
    assert!(leak_rise > 400_000.0, "leak heap rise {leak_rise}");
    assert!(leak.column_index("jvm.nmt_committed").is_some());
    // The non-heap columns the alloc-test judges a warm-up by: the NMT categories (committed
    // bytes, from the summary the agent already reads), the unloads and the compile time.
    for c in [
        "jvm.nmt.metaspace",
        "jvm.nmt.code",
        "jvm.nmt.symbol",
        "jvm.classes_unloaded",
        "jvm.jit_seconds",
    ] {
        let i = leak
            .column_index(c)
            .unwrap_or_else(|| panic!("no column {c}"));
        assert_eq!(
            leak.columns[i].region,
            SeriesRegion::NonHeap,
            "{c} is a non-heap column"
        );
    }
    let code = post(leak, "jvm.nmt.code");
    assert!(
        code.iter().all(|p| p.1 > 100_000.0),
        "code cache bytes {code:?}"
    );
    assert!(
        leak.column_index("jvm.metaspace_used").is_none(),
        "the pool readings stand in only without NMT"
    );
    let ctl = &results[1];
    assert!(!passes(ctl, probe));
    let ctl_rise = rise(ctl);
    assert!(
        ctl_rise < leak_rise / 3.0,
        "bounded heap rise {ctl_rise} against the leak's {leak_rise}"
    );
}

/// Without native memory tracking the agent keeps the pool readings (Metaspace and the code
/// cache) in place of the NMT categories, and says why.
#[test]
fn jvm_agent_without_nmt_reads_the_pools_instead_of_the_categories() {
    if !have(&["java", "javac", "jar"]) {
        return;
    }
    let fx = fixture("jvm-order-cache", &["jvm"], &[1]);
    let jar = build_jvm_agent(&fx);
    let mut m = manifest(
        Runtime::Jvm,
        &["java", "-cp", "out", "shop.Main", "{n}"],
        vec![(
            s("JAVA_TOOL_OPTIONS"),
            format!("-javaagent:{}", jar.display()),
        )],
        1000,
    );
    m.build = Some(spec(&[
        "sh",
        "-c",
        "rm -rf out && mkdir out && javac -d out src/shop/*.java",
    ]));
    m.agent = AgentKind::JvmAgent;
    write_manifest(&fx, &m);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let series = load(&fx, &out, 0);
    for c in [
        "jvm.metaspace_used",
        "jvm.codecache_used",
        "jvm.nonheap_used",
    ] {
        let i = series
            .column_index(c)
            .unwrap_or_else(|| panic!("no column {c}"));
        assert_eq!(series.columns[i].region, SeriesRegion::NonHeap, "{c}");
    }
    assert!(
        series
            .columns
            .iter()
            .all(|c| !c.name.starts_with("jvm.nmt")),
        "{:?}",
        series.columns.iter().map(|c| &c.name).collect::<Vec<_>>()
    );
    assert!(
        series
            .limitations
            .iter()
            .any(|l| l.contains("NMT off") && l.contains("jvm.nmt.<category>")),
        "{:?}",
        series.limitations
    );
}

/// A static `ThreadLocal` field is measured through the values it has on the live threads:
/// the pooled workers of `jvm-invoice-render` keep every segment they rendered, the trimmed
/// control cuts its lists back, and the ThreadLocal object itself is flat in both.
#[test]
fn jvm_agent_probe_measures_threadlocal_values_on_pooled_threads() {
    if !have(&["java", "javac", "jar"]) {
        return;
    }
    let mut results = Vec::new();
    for name in ["jvm-invoice-render", "jvm-invoice-render-trimmed"] {
        let fx = fixture(name, &["jvm"], &[1]);
        let jar = build_jvm_agent(&fx);
        let mut m = manifest(
            Runtime::Jvm,
            &["java", "-cp", "out", "billing.Main", "{n}"],
            vec![(
                s("JAVA_TOOL_OPTIONS"),
                format!(
                    "-javaagent:{} -XX:NativeMemoryTracking=summary",
                    jar.display()
                ),
            )],
            1000,
        );
        m.build = Some(spec(&[
            "sh",
            "-c",
            "rm -rf out && mkdir out && javac -d out src/billing/*.java",
        ]));
        m.agent = AgentKind::JvmAgent;
        m.probes = vec![ProbeSpec {
            id: s("P1"),
            finding: None,
            target: ProbeTarget::JvmStatic {
                class: s("billing.RenderContext"),
                field: s("SEGMENTS"),
            },
            site: Some(s("src/billing/RenderContext.java:8")),
        }];
        write_manifest(&fx, &m);
        let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
        results.push(load(&fx, &out, 0));
    }
    let probe = "probe:billing.RenderContext.SEGMENTS";
    let leak = &results[0];
    assert!(passes(leak, probe), "the pooled workers' lists grow");
    assert!(passes(leak, &format!("{probe}.bytes")));
    // Every invoice adds about a dozen segments to the list of the worker that rendered it.
    let sizes = post(leak, &format!("{probe}.size"));
    let (first, last) = (sizes.first().unwrap(), sizes.last().unwrap());
    assert!(
        (last.1 - first.1) / (last.0 - first.0) > 5.0,
        "segments per invoice in {sizes:?}"
    );
    let ctl = &results[1];
    assert!(!passes(ctl, probe), "the trimmed lists stay short");
}

/// A program whose static `ClassLoader` defines `n` classes (`flat`: always 3). Each class is
/// a tiny class file written by hand, so the loader's own fields never change.
const LOADER_PROGRAM: &str = r#"import java.io.*;
public class Gen {
    static final class Defs extends ClassLoader {
        Defs() { super(Gen.class.getClassLoader()); }
        Class<?> define(String name, byte[] b) { return defineClass(name, b, 0, b.length); }
    }
    static final Defs LOADER = new Defs();
    static byte[] classFile(String name) throws IOException {
        ByteArrayOutputStream bo = new ByteArrayOutputStream();
        DataOutputStream o = new DataOutputStream(bo);
        o.writeInt(0xCAFEBABE); o.writeShort(0); o.writeShort(52);
        o.writeShort(5);
        o.writeByte(1); o.writeUTF(name);
        o.writeByte(7); o.writeShort(1);
        o.writeByte(1); o.writeUTF("java/lang/Object");
        o.writeByte(7); o.writeShort(3);
        o.writeShort(0x20); o.writeShort(2); o.writeShort(4);
        o.writeShort(0); o.writeShort(0); o.writeShort(0); o.writeShort(0);
        return bo.toByteArray();
    }
    public static void main(String[] a) throws Exception {
        int n = Integer.parseInt(a[0]);
        int defined = a[1].equals("flat") ? Math.min(n, 3) : n;
        for (int i = 0; i < defined; i++) {
            String name = "gen.G" + i;
            LOADER.define(name, classFile(name.replace('.', '/')));
        }
    }
}
"#;

/// The probe of a static `ClassLoader` counts the classes it defined: its own fields are
/// flat however many classes it holds, so a shallow walk would read as a plateau and clear
/// the loader. A loader that defines a fixed few classes stays flat.
#[test]
fn jvm_agent_probe_counts_the_classes_a_static_class_loader_defined() {
    if !have(&["java", "javac", "jar"]) {
        return;
    }
    let mut results = Vec::new();
    for mode in ["grow", "flat"] {
        let fx = fixture("", &["jvm"], &[1]);
        fs::write(fx.work.join("Gen.java"), LOADER_PROGRAM).unwrap();
        let jar = build_jvm_agent(&fx);
        let mut m = manifest(
            Runtime::Jvm,
            &["java", "-cp", "out", "Gen", "{n}", mode],
            vec![(
                s("JAVA_TOOL_OPTIONS"),
                format!("-javaagent:{}", jar.display()),
            )],
            200,
        );
        m.build = Some(spec(&[
            "sh",
            "-c",
            "rm -rf out && mkdir out && javac -d out Gen.java",
        ]));
        m.agent = AgentKind::JvmAgent;
        m.probes = vec![ProbeSpec {
            id: s("P1"),
            finding: None,
            target: ProbeTarget::JvmStatic {
                class: s("Gen"),
                field: s("LOADER"),
            },
            site: Some(s("Gen.java:8")),
        }];
        write_manifest(&fx, &m);
        let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
        results.push(load(&fx, &out, 0));
    }
    let probe = "probe:Gen.LOADER";
    let grow = &results[0];
    assert!(passes(grow, probe), "the classes the loader defined grow");
    assert!(passes(grow, &format!("{probe}.classes")));
    let counts = post(grow, &format!("{probe}.classes"));
    let (first, last) = (counts.first().unwrap(), counts.last().unwrap());
    assert!(
        ((last.1 - first.1) / (last.0 - first.0) - 1.0).abs() < 0.05,
        "one class per unit in {counts:?}"
    );
    assert!(
        !passes(grow, &format!("{probe}.bytes")),
        "a loader with no field of its own has a flat byte figure"
    );
    let flat = &results[1];
    assert!(!passes(flat, &format!("{probe}.classes")));
}

/// A project subclass of `ClassLoader` that keeps a list of byte arrays (`cache`), defining
/// no class (`flat`: the list stays at 3 entries).
const CACHE_LOADER_PROGRAM: &str = r#"import java.util.*;
public class Gen {
    static final class Defs extends ClassLoader {
        final List<byte[]> cache = new ArrayList<>();
        Defs() { super(Gen.class.getClassLoader()); }
    }
    static final Defs LOADER = new Defs();
    public static void main(String[] a) throws Exception {
        int n = Integer.parseInt(a[0]);
        int kept = a[1].equals("flat") ? Math.min(n, 3) : n;
        for (int i = 0; i < kept; i++) {
            LOADER.cache.add(new byte[2048]);
        }
    }
}
"#;

/// The probe of a static `ClassLoader` also walks the loader's own fields (those below
/// `java.lang.ClassLoader`): a cache that grows inside a project loader grows the byte
/// column, while the classes it defined stay at zero.
#[test]
fn jvm_agent_probe_walks_the_own_fields_of_a_static_class_loader() {
    if !have(&["java", "javac", "jar"]) {
        return;
    }
    let mut results = Vec::new();
    for mode in ["grow", "flat"] {
        let fx = fixture("", &["jvm"], &[1]);
        fs::write(fx.work.join("Gen.java"), CACHE_LOADER_PROGRAM).unwrap();
        let jar = build_jvm_agent(&fx);
        let mut m = manifest(
            Runtime::Jvm,
            &["java", "-cp", "out", "Gen", "{n}", mode],
            vec![(
                s("JAVA_TOOL_OPTIONS"),
                format!("-javaagent:{}", jar.display()),
            )],
            200,
        );
        m.build = Some(spec(&[
            "sh",
            "-c",
            "rm -rf out && mkdir out && javac -d out Gen.java",
        ]));
        m.agent = AgentKind::JvmAgent;
        m.probes = vec![ProbeSpec {
            id: s("P1"),
            finding: None,
            target: ProbeTarget::JvmStatic {
                class: s("Gen"),
                field: s("LOADER"),
            },
            site: Some(s("Gen.java:7")),
        }];
        write_manifest(&fx, &m);
        let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
        results.push(load(&fx, &out, 0));
    }
    let probe = "probe:Gen.LOADER";
    let grow = &results[0];
    assert!(passes(grow, &format!("{probe}.bytes")), "the cache grows");
    assert!(passes(grow, probe), "its objects grow");
    assert!(
        !passes(grow, &format!("{probe}.classes")),
        "no class is defined"
    );
    let bytes = post(grow, &format!("{probe}.bytes"));
    let (first, last) = (bytes.first().unwrap(), bytes.last().unwrap());
    assert!(
        (last.1 - first.1) / (last.0 - first.0) > 2000.0,
        "a 2 KiB array per unit in {bytes:?}"
    );
    let flat = &results[1];
    assert!(!passes(flat, &format!("{probe}.bytes")));
}

/// A `ThreadLocal` that no live thread holds a value of is not a measurement of zero: the
/// values may sit in virtual threads, a finished thread or nowhere yet, and a column of
/// zeros would read as a flat series. The probe abstains: no column, the reason in the
/// limitations, and no stale `--add-opens` hint.
#[test]
fn jvm_agent_probe_abstains_when_no_live_thread_holds_a_threadlocal_value() {
    if !have(&["java", "javac", "jar"]) {
        return;
    }
    let fx = fixture("", &["jvm"], &[1]);
    fs::write(
        fx.work.join("Idle.java"),
        "import java.util.*;\npublic class Idle {\n  static final ThreadLocal<List<String>> TL = ThreadLocal.withInitial(ArrayList::new);\n  public static void main(String[] a) throws Exception { Thread.sleep(200); }\n}\n",
    )
    .unwrap();
    let jar = build_jvm_agent(&fx);
    let mut m = manifest(
        Runtime::Jvm,
        &["java", "-cp", "out", "Idle", "{n}"],
        vec![(
            s("JAVA_TOOL_OPTIONS"),
            format!("-javaagent:{}", jar.display()),
        )],
        1000,
    );
    m.build = Some(spec(&[
        "sh",
        "-c",
        "rm -rf out && mkdir out && javac -d out Idle.java",
    ]));
    m.agent = AgentKind::JvmAgent;
    m.probes = vec![ProbeSpec {
        id: s("P1"),
        finding: None,
        target: ProbeTarget::JvmStatic {
            class: s("Idle"),
            field: s("TL"),
        },
        site: None,
    }];
    write_manifest(&fx, &m);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let series = load(&fx, &out, 0);
    assert!(
        series
            .columns
            .iter()
            .all(|c| !c.name.starts_with("probe:Idle.TL")),
        "an empty measurement is no column: {:?}",
        series.columns.iter().map(|c| &c.name).collect::<Vec<_>>()
    );
    let said: Vec<&String> = out
        .limitations
        .iter()
        .filter(|l| l.contains("Idle.TL"))
        .collect();
    assert!(
        said.iter()
            .any(|l| l.contains("no live platform thread holds a value")),
        "{:?}",
        out.limitations
    );
    assert!(
        said.iter()
            .all(|l| !l.contains("--add-opens needed") && !l.contains("(needs --add-opens"))
    );
}

#[test]
fn a_hung_point_is_killed_at_the_timeout_and_the_run_is_refused_with_the_log() {
    if !have(&["sh"]) {
        return;
    }
    let fx = fixture("", &[], &[1]);
    let mut m = manifest(
        Runtime::Native,
        &["sh", "-c", "sleep 60 & sleep 60"],
        vec![],
        10,
    );
    m.timeout_secs = 1;
    m.iterations = 2;
    write_manifest(&fx, &m);
    let started = std::time::Instant::now();
    let err = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap_err();
    assert!(started.elapsed().as_secs() < 20);
    assert_eq!(err.code, "harness-failed");
    assert!(err.missing.contains("logs/p1-native.log"), "{err:?}");
    assert!(err.message.contains("did not finish"), "{err:?}");
    let state = RunState::load(&fx.ctx.run_dir).unwrap();
    assert_eq!(
        state.processes.len(),
        1,
        "later points are not run after a timeout"
    );
    assert!(state.processes[0].stopped_at.is_some());
    assert!(!dla_sample::os::is_alive(state.processes[0].pid));
}

#[test]
fn a_failing_build_is_refused_and_marks_the_runtime_build_fails() {
    if !have(&["sh"]) {
        return;
    }
    let fx = fixture("", &[], &[1]);
    dla_core::coverage::CoverageManifest::update(&fx.ctx.run_dir, |c| {
        c.set_entry_points(
            "native",
            dla_core::coverage::EntryPoints {
                discovered: vec![s("src/a.c::f")],
                ..Default::default()
            },
        );
    })
    .unwrap();
    let mut m = manifest(Runtime::Native, &["true"], vec![], 10);
    m.build = Some(spec(&["sh", "-c", "echo boom >&2; exit 3"]));
    write_manifest(&fx, &m);
    let err = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap_err();
    assert_eq!(err.code, "harness-failed");
    assert!(err.missing.contains("build.log"));
    assert!(
        fs::read_to_string(fx.hdir.join("logs/build.log"))
            .unwrap()
            .contains("boom")
    );
    let cov = dla_core::CoverageManifest::load(&fx.ctx.run_dir)
        .unwrap()
        .unwrap();
    assert_eq!(
        cov.workers["native"].entry_points.not_exercisable[0].reason,
        "build_fails"
    );
}

#[test]
fn consent_tier_one_is_required() {
    let fx = fixture("", &[], &[]);
    let m = manifest(Runtime::Native, &["true"], vec![], 10);
    write_manifest(&fx, &m);
    let err = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap_err();
    assert_eq!(err.code, "consent-required");
    assert!(err.fix.contains("dla consent"));
}

#[test]
fn points_without_an_agent_still_give_os_columns_and_a_limitation() {
    if !have(&["sh"]) {
        return;
    }
    let fx = fixture("", &[], &[1]);
    let mut m = manifest(
        Runtime::Native,
        &["sh", "-c", "sleep 0.3; echo {n}"],
        vec![],
        10,
    );
    m.iterations = 2;
    write_manifest(&fx, &m);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let series = load(&fx, &out, 0);
    assert_eq!(series.points.len(), 3);
    assert!(series.column_index("os.rss").is_some());
    assert!(series.column_index("os.vm_hwm").is_some());
    assert!(
        series
            .limitations
            .iter()
            .any(|l| l.contains("no dump record"))
    );
    let log = fs::read_to_string(fx.hdir.join("logs/p2-native.log")).unwrap();
    assert_eq!(log.trim(), "20");
}

#[test]
fn python_driver_mode_gives_a_series_per_key_mode_with_a_purge_event() {
    if !have(&["python3"]) {
        return;
    }
    let fx = fixture("", &["python"], &[1]);
    fs::write(fx.work.join("app_cache.py"), "CACHE = {}\n").unwrap();
    let tmpl = fs::read_to_string(fx.agent.join("dla_harness.py")).unwrap();
    let driver = tmpl
        .replace("@@DLA_STEP@@", "200")
        .replace("@@DLA_WARMUP@@", "1")
        .replace("@@DLA_ROUNDS@@", "8")
        .replace("@@DLA_REPEAT@@", "50")
        .replace(
            "raise NotImplementedError(\"DLA-HOOK setup has not been filled in\")",
            "import app_cache",
        )
        .replace(
            "raise NotImplementedError(\"DLA-HOOK unit has not been filled in\")",
            "import app_cache\n    app_cache.CACHE[key] = bytearray(2000)",
        );
    fs::create_dir_all(fx.hdir.join("driver")).unwrap();
    fs::write(fx.hdir.join("driver/dla_harness.py"), driver).unwrap();
    let sep = if cfg!(windows) { ";" } else { ":" };
    let mut m = manifest(
        Runtime::Python,
        &[
            "python3",
            &fx.hdir.join("driver/dla_harness.py").to_string_lossy(),
        ],
        vec![(
            s("PYTHONPATH"),
            format!("{}{sep}{}", fx.agent.display(), fx.work.display()),
        )],
        200,
    );
    m.mode = HarnessMode::Driver;
    m.key_modes = vec![KeyMode::Fresh, KeyMode::Repeated];
    m.agent = AgentKind::DriverPython;
    write_manifest(&fx, &m);
    let opts = RunOptions {
        purge: Some(s("gc")),
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    assert_eq!(out.series, ["S1", "S2"]);
    assert_eq!(out.processes, 2);
    let fresh = load(&fx, &out, 0);
    let repeated = load(&fx, &out, 1);
    assert_eq!(fresh.source.mode, Some(KeyMode::Fresh));
    assert_eq!(repeated.source.mode, Some(KeyMode::Repeated));
    assert_eq!(fresh.axis, dla_core::series::Axis::Iteration);
    assert_eq!(fresh.points.len(), 9);
    assert_eq!(fresh.warmup, 1);
    assert_eq!(fresh.points[8].x, 1800.0);
    assert!(
        ratio(&fresh, "py.traced") > 2.0,
        "fresh keys grow the cache"
    );
    assert!(
        ratio(&repeated, "py.traced") < 1.15,
        "repeated keys plateau"
    );
    assert_eq!(fresh.events.len(), 1);
    assert_eq!(fresh.events[0].after_point, 8);
    assert_eq!(fresh.events[0].kind, "purge:gc");
    assert!(
        fresh.events[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("before")
    );
}

#[test]
fn a_wrapper_script_that_runs_javac_and_tests_still_yields_the_main_jvm_record() {
    if !have(&["java", "javac", "jar", "sh"]) {
        return;
    }
    let fx = fixture("jvm-order-cache", &["jvm"], &[1]);
    let jar = build_jvm_agent(&fx);
    // build.sh compiles, runs the unit tests (a second JVM with the agent) and then Main.
    let mut m = manifest(
        Runtime::Jvm,
        &["sh", "./build.sh", "run", "{n}"],
        vec![(
            s("JAVA_TOOL_OPTIONS"),
            format!(
                "-javaagent:{} -XX:NativeMemoryTracking=summary",
                jar.display()
            ),
        )],
        1000,
    );
    m.iterations = 3;
    m.agent = AgentKind::JvmAgent;
    write_manifest(&fx, &m);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let series = load(&fx, &out, 0);
    assert_eq!(series.points.len(), 4);
    // Main leaks about 0.45 KB per request, so 2000 more requests add close to 1 MB;
    // the test JVM's heap does not depend on n. An absolute rise is robust to the JDK's
    // base heap size, which a ratio is not. The bound leaves room for the after-GC reading
    // (398 KB on a macOS runner) and stays far above the test JVM's flat heap.
    let heap = post(&series, "jvm.heap_used");
    let rise = heap.last().unwrap().1 - heap.first().unwrap().1;
    assert!(
        rise > 200_000.0,
        "heap of Main, not of the test JVM: rise {rise} bytes over {heap:?}"
    );
    let dumps = fs::read_to_string(fx.hdir.join("out/p4-native/dump.jsonl")).unwrap();
    assert!(
        dumps.lines().count() >= 2,
        "the test JVM wrote a record too"
    );
    assert!(
        series
            .limitations
            .iter()
            .all(|l| !l.contains("no process had")),
        "{:?}",
        series.limitations
    );
    // Own-process figures: the sh wrapper and javac are not summed into os.rss.
    assert!(ratio(&series, "os.rss") < 4.0);
}

// ---------------------------------------------------------------------------------------
// Review fixes

fn run_failure_series(fx: &Fx) -> usize {
    fs::read_dir(fx.ctx.run_dir.join("series")).map_or(0, |d| d.flatten().count())
}

#[test]
fn an_edited_driver_is_copied_again_and_a_changed_driver_rebuilds() {
    if !have(&["sh"]) {
        return;
    }
    let fx = fixture("", &[], &[1]);
    let driver_dir = fx.hdir.join("driver");
    fs::create_dir_all(&driver_dir).unwrap();
    let src = driver_dir.join("d.sh");
    fs::write(&src, "#!/bin/sh\necho first >&2\nexit 3\n").unwrap();
    // The way `dla harness gen` writes the build of a driver-mode harness: a copy of the
    // driver into the scratch project.
    let mut m = manifest(Runtime::Native, &["sh", "./d.sh"], vec![], 10);
    m.mode = HarnessMode::Driver;
    m.key_modes = vec![KeyMode::Fresh];
    m.build = Some(spec(&[
        "sh",
        "-c",
        &format!(
            "cp -f '{}' '{}'",
            src.display(),
            fx.work.join("d.sh").display()
        ),
    ]));
    write_manifest(&fx, &m);
    let err = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap_err();
    assert_eq!(err.code, "harness-failed", "{err:?}");
    assert!(
        fs::read_to_string(fx.work.join("d.sh"))
            .unwrap()
            .contains("first")
    );
    // The model fixes the driver; the second run must use it.
    fs::write(&src, "#!/bin/sh\necho second >&2\nexit 0\n").unwrap();
    let _ = run_points(&fx.ctx, &m, &RunOptions::default());
    assert!(
        fs::read_to_string(fx.work.join("d.sh"))
            .unwrap()
            .contains("second"),
        "the edited driver was not picked up"
    );
    let log = fs::read_to_string(fx.hdir.join("logs/p1-fresh.log")).unwrap();
    assert!(log.contains("second"), "{log}");
}

#[test]
fn a_run_where_every_process_crashed_is_refused_and_writes_no_series() {
    if !have(&["python3"]) {
        return;
    }
    // The Python agent's exit hook writes a record even when the program crashes.
    let fx = fixture("python-report-memo", &["python"], &[1]);
    let mut m = manifest(
        Runtime::Python,
        &["python3", "-c", "import no_such_module_dla"],
        vec![(s("PYTHONPATH"), fx.agent.to_string_lossy().into_owned())],
        250,
    );
    m.iterations = 3;
    write_manifest(&fx, &m);
    let err = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap_err();
    assert_eq!(err.code, "harness-failed", "{err:?}");
    assert!(err.message.contains("non-zero"), "{err:?}");
    assert!(err.missing.contains("logs/p1-native.log"), "{err:?}");
    assert_eq!(run_failure_series(&fx), 0);
}

#[test]
fn a_mix_of_failed_and_successful_points_keeps_the_successful_ones() {
    if !have(&["sh"]) {
        return;
    }
    let fx = fixture("", &[], &[1]);
    let mut m = manifest(
        Runtime::Native,
        &["sh", "-c", "sleep 0.2; test {n} -ne 30"],
        vec![],
        10,
    );
    m.iterations = 3;
    write_manifest(&fx, &m);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let series = load(&fx, &out, 0);
    let xs: Vec<f64> = series.points.iter().map(|p| p.x).collect();
    assert_eq!(xs, [10.0, 20.0, 40.0]);
    assert!(
        series
            .limitations
            .iter()
            .any(|l| l.contains("p3-native") && l.contains("dropped")),
        "{:?}",
        series.limitations
    );
}

/// The points of a Python series start with address-space randomization off, so the resident
/// file-backed pages of one point do not differ from another's by library placement alone.
#[cfg(target_os = "linux")]
#[test]
fn a_python_point_starts_with_address_randomization_off() {
    if !have(&["sh", "cat"]) {
        return;
    }
    let fx = fixture("", &[], &[1]);
    let mut m = manifest(
        Runtime::Python,
        &["sh", "-c", "cat /proc/self/personality; echo {n}"],
        vec![],
        10,
    );
    m.iterations = 1;
    write_manifest(&fx, &m);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    assert!(
        out.exits.iter().all(|(_, c)| *c == Some(0)),
        "{:?}",
        out.exits
    );
    let log = fs::read_to_string(fx.hdir.join("logs/p1-native.log")).unwrap();
    let persona = u32::from_str_radix(log.lines().next().unwrap().trim(), 16).unwrap();
    assert_eq!(persona & 0x0004_0000, 0x0004_0000, "{log}");
}

#[test]
fn inline_pythonpath_in_the_command_survives_the_agent_injection() {
    if !have(&["python3"]) {
        return;
    }
    use dla_core::workload::{Workload, WorkloadKind};
    use dla_workload::harness::commands::{Layout, Switches, plan};
    let fx = fixture("", &["python"], &[1]);
    fs::create_dir_all(fx.work.join("src/pkg")).unwrap();
    fs::write(fx.work.join("src/pkg/__init__.py"), "").unwrap();
    fs::write(
        fx.work.join("src/helper.py"),
        "def size(n):\n    return n\n",
    )
    .unwrap();
    fs::write(
        fx.work.join("src/pkg/main.py"),
        "import sys\nimport helper\nprint(helper.size(int(sys.argv[1])))\n",
    )
    .unwrap();
    let w = Workload {
        id: "x".into(),
        kind: WorkloadKind::Main,
        runtime: Runtime::Python,
        command: "PYTHONPATH=src python3 -m pkg.main".into(),
        cwd: ".".into(),
        file: "src/pkg/main.py".into(),
        entry_points: Vec::new(),
        not_exercisable: None,
        rank: 0,
        iteration_arg: None,
        iteration_default: None,
    };
    let layout = Layout {
        work: fx.work.clone(),
        agent: fx.agent.clone(),
        driver: fx.hdir.join("driver"),
    };
    let p = plan(&w, Some("{n}"), &layout, &Switches::default(), None).unwrap();
    let mut m = manifest(Runtime::Python, &[], vec![], 250);
    m.run = p.run;
    m.iterations = 2;
    write_manifest(&fx, &m);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    assert!(
        out.exits.iter().all(|(_, c)| *c == Some(0)),
        "{:?}",
        out.exits
    );
    let log = fs::read_to_string(fx.hdir.join("logs/p1-native.log")).unwrap();
    assert_eq!(log.trim(), "250");
}

// The shim is preloaded with `LD_PRELOAD` and symbolized with GNU `addr2line`: Linux only.
#[cfg(target_os = "linux")]
#[test]
fn a_native_command_through_a_shell_script_still_gives_shim_dumps() {
    if !have(&["cc", "make", "addr2line", "sh"]) {
        return;
    }
    use dla_core::workload::{Workload, WorkloadKind};
    use dla_workload::harness::commands::{Layout, Switches, plan};
    let fx = fixture("native-frame-decoder", &["native"], &[1]);
    let lib = fx.agent.join("libdlashim.so");
    assert!(
        Command::new("cc")
            .args(["-std=gnu11", "-O2", "-g", "-fPIC", "-shared", "-o"])
            .arg(&lib)
            .arg(fx.agent.join("dla_alloc_shim.c"))
            .args(["-ldl", "-lpthread"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(
        fx.work.join("run.sh"),
        "#!/bin/sh\nexec ./framedec --iterations \"$1\"\n",
    )
    .unwrap();
    let w = Workload {
        id: "x".into(),
        kind: WorkloadKind::Script,
        runtime: Runtime::Native,
        command: "make && sh ./run.sh".into(),
        cwd: ".".into(),
        file: "run.sh".into(),
        entry_points: Vec::new(),
        not_exercisable: None,
        rank: 0,
        iteration_arg: None,
        iteration_default: None,
    };
    let layout = Layout {
        work: fx.work.clone(),
        agent: fx.agent.clone(),
        driver: fx.hdir.join("driver"),
    };
    let p = plan(&w, Some("{n}"), &layout, &Switches::default(), None).unwrap();
    assert!(p.run.env.iter().all(|(k, _)| k != "DLA_SHIM_ONLY"));
    let mut m = manifest(Runtime::Native, &[], vec![], 1000);
    m.run = p.run;
    // The test points the preload at the library it just built.
    m.run.env.retain(|(k, _)| k != "LD_PRELOAD");
    m.run
        .env
        .push((s("LD_PRELOAD"), lib.to_string_lossy().into_owned()));
    m.build = p.build;
    m.agent = AgentKind::AllocShim;
    m.iterations = 2;
    write_manifest(&fx, &m);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let series = load(&fx, &out, 0);
    assert!(
        series.column_index("native.peak_bytes").is_some(),
        "no shim figures: {:?}",
        series.limitations
    );
}

/// Child half of [`sigterm_kills_the_workload_and_marks_the_record_stopped`]: runs a long
/// harness in this very process, which the parent test signals.
#[test]
fn sigterm_child_runs_a_long_harness() {
    let Ok(dir) = std::env::var("DLA_TEST_SIGTERM_RUN") else {
        return;
    };
    let run_dir = PathBuf::from(dir);
    let project = run_dir.parent().unwrap().parent().unwrap().to_path_buf();
    let ctx = ToolCtx {
        project,
        run_dir,
        run_id: "r1".into(),
        source_commit: "abc".into(),
        data_flag: None,
        worker: None,
    };
    let m = ctx.harness("H1").unwrap();
    let _ = run_points(&ctx, &m, &RunOptions::default());
}

#[cfg(unix)]
#[test]
fn sigterm_kills_the_workload_and_marks_the_record_stopped() {
    if !have(&["sh"]) {
        return;
    }
    let fx = fixture("", &[], &[1]);
    let mut m = manifest(Runtime::Native, &["sh", "-c", "sleep 300"], vec![], 10);
    m.timeout_secs = 600;
    write_manifest(&fx, &m);
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "sigterm_child_runs_a_long_harness",
            "--nocapture",
        ])
        .env("DLA_TEST_SIGTERM_RUN", &fx.ctx.run_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Wait for the workload to be registered.
    let started = std::time::Instant::now();
    let pid = loop {
        let st = RunState::load(&fx.ctx.run_dir).unwrap();
        if let Some(p) = st.processes.first() {
            break p.pid;
        }
        assert!(started.elapsed().as_secs() < 60, "workload never started");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    // Let the handler thread be installed long before (it is, at the start of the run).
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let o = child.wait_with_output().unwrap();
    let status = o.status;
    eprintln!("child: {status:?} {}", String::from_utf8_lossy(&o.stderr));
    assert!(!status.success(), "dla must exit non-zero when signalled");
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!dla_sample::os::is_alive(pid), "the workload survived");
    let st = RunState::load(&fx.ctx.run_dir).unwrap();
    assert!(
        st.processes.iter().all(|p| p.stopped_at.is_some()),
        "{:?}",
        st.processes
    );
}

// The shim is preloaded with `LD_PRELOAD`: Linux only.
#[cfg(target_os = "linux")]
#[test]
fn shim_reports_descriptors_by_kind_and_serves_small_alignments() {
    if !have(&["cc"]) {
        return;
    }
    let fx = fixture("", &["native"], &[1]);
    let lib = fx.agent.join("libdlashim.so");
    let st = Command::new("cc")
        .args([
            "-std=gnu11",
            "-O2",
            "-g",
            "-fPIC",
            "-shared",
            "-fno-optimize-sibling-calls",
            "-o",
        ])
        .arg(&lib)
        .arg(fx.agent.join("dla_alloc_shim.c"))
        .args(["-ldl", "-lpthread"])
        .status()
        .unwrap();
    assert!(st.success());
    // A program with one descriptor of each kind, and an aligned_alloc below the pointer size
    // (the C++ runtime does this; posix_memalign alone rejects it).
    let src = fx.work.join("fds.c");
    fs::write(
        &src,
        r#"#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <fcntl.h>
#include <sys/socket.h>
#include <sys/eventfd.h>
#include <sys/epoll.h>
int main(void) {
    int p[2], s[2];
    if (pipe(p) || socketpair(AF_UNIX, SOCK_STREAM, 0, s)) return 2;
    eventfd(0, 0);
    epoll_create1(0);
    open("/etc/hostname", O_RDONLY);
    open("/dev/null", O_RDONLY);
    char t[] = "/tmp/dlafdXXXXXX";
    int u = mkstemp(t);
    if (u < 0) return 3;
    unlink(t);
    void *a = aligned_alloc(4, 64);
    if (a == NULL) return 4;
    free(a);
    return 0;
}
"#,
    )
    .unwrap();
    let exe = fx.work.join("fds");
    assert!(
        Command::new("cc")
            .arg("-o")
            .arg(&exe)
            .arg(&src)
            .status()
            .unwrap()
            .success()
    );
    let out = fx.work.join("dump.jsonl");
    let st = Command::new(&exe)
        .env("LD_PRELOAD", &lib)
        .env("DLA_HARNESS_OUT", &out)
        .status()
        .unwrap();
    assert_eq!(
        st.code(),
        Some(0),
        "aligned_alloc(4, 64) must succeed under the shim"
    );
    let line = fs::read_to_string(&out).unwrap();
    let rec: serde_json::Value = serde_json::from_str(line.lines().last().unwrap()).unwrap();
    let v = &rec["values"];
    for (kind, min) in [
        ("fd.socket", 2.0),
        ("fd.pipe", 2.0),
        ("fd.file", 1.0),
        ("fd.deleted", 1.0),
        ("fd.dev", 1.0),
        ("fd.eventfd", 1.0),
        ("fd.eventpoll", 1.0),
        ("fd.timerfd", 0.0),
    ] {
        let got = v[kind]
            .as_f64()
            .unwrap_or_else(|| panic!("no {kind} in {v}"));
        assert!(got >= min, "{kind} = {got}, want at least {min}: {v}");
    }
    // The kinds add up to os.fds.
    let sum: f64 = v
        .as_object()
        .unwrap()
        .iter()
        .filter(|(k, _)| k.starts_with("fd."))
        .map(|(_, x)| x.as_f64().unwrap())
        .sum();
    assert_eq!(sum, v["os.fds"].as_f64().unwrap(), "{v}");
}

#[test]
fn jvm_agent_writes_the_requested_captures_and_lists_them() {
    if !have(&["java", "javac", "jar"]) {
        return;
    }
    let fx = fixture("", &["jvm"], &[1]);
    let jar = build_jvm_agent(&fx);
    fs::create_dir_all(fx.work.join("app")).unwrap();
    fs::write(
        fx.work.join("app/Leak.java"),
        "import java.util.*;\npublic class Leak {\n    static final Map<String, byte[]> CACHE = new HashMap<>();\n    public static void main(String[] a) throws Exception {\n        int n = Integer.parseInt(a[0]);\n        for (int i = 0; i < n; i++) CACHE.put(\"k\" + i, new byte[1024]);\n        System.out.println(CACHE.size());\n    }\n}\n",
    )
    .unwrap();
    assert!(
        Command::new("javac")
            .args(["-d", "out", "app/Leak.java"])
            .current_dir(&fx.work)
            .env_remove("JAVA_TOOL_OPTIONS")
            .status()
            .unwrap()
            .success()
    );
    let mut m = manifest(
        Runtime::Jvm,
        &["java", "-cp", "out", "Leak", "{n}"],
        vec![(
            s("JAVA_TOOL_OPTIONS"),
            format!(
                "-javaagent:{} -XX:NativeMemoryTracking=summary",
                jar.display()
            ),
        )],
        3000,
    );
    m.agent = AgentKind::JvmAgent;
    write_manifest(&fx, &m);
    let opts = RunOptions {
        iterations: Some(3),
        capture: "heap,histogram,jfr,nonheap".parse().unwrap(),
        capture_dumps: Some(2),
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    use dla_core::harness::CaptureKind::{Heap, Histogram, Jfr, NonHeap};
    let count = |k| out.captures.iter().filter(|c| c.kind == k).count();
    // Four points: histograms at each, the heavy kinds at two (the end of the warm-up and
    // the last).
    assert_eq!(count(Histogram), 4, "{:?}", out.limitations);
    assert_eq!(count(Heap), 2);
    assert_eq!(count(Jfr), 2);
    // threads.json needs Thread.dump_to_file (JDK 19 or later; verified on 21); older JDKs
    // write the other three.
    if java_major() >= 19 {
        assert_eq!(count(NonHeap), 8, "{:?}", out.limitations);
    } else {
        assert_eq!(count(NonHeap), 6, "{:?}", out.limitations);
        assert!(
            out.limitations
                .iter()
                .any(|l| l.contains("Thread.dump_to_file") && l.contains("JDK 21")),
            "{:?}",
            out.limitations
        );
    }
    for c in &out.captures {
        let abs = fx.ctx.run_dir.join(&c.path);
        assert_eq!(fs::metadata(&abs).unwrap().len(), c.bytes, "{}", c.path);
        assert!(c.bytes > 0 && c.captured_at.ends_with('Z'));
    }
    // The recording's chunks live inside the capture directory, not in the temp directory.
    let jfr = out.captures.iter().find(|c| c.kind == Jfr).unwrap();
    let jdir = fx.ctx.run_dir.join(&jfr.path);
    assert!(jdir.parent().unwrap().join("jfr-repo").is_dir());
    let heap = out.captures.iter().find(|c| c.kind == Heap).unwrap();
    assert!(heap.ms.is_some(), "the agent reports what the dump cost");
    assert!(heap.bytes > 1_000_000);
    // The text histogram is what jcmd prints.
    let hist = out.captures.iter().find(|c| c.kind == Histogram).unwrap();
    let text = fs::read_to_string(fx.ctx.run_dir.join(&hist.path)).unwrap();
    assert!(
        text.contains("#instances") && text.contains("java.lang.String"),
        "{}",
        &text[..text.len().min(300)]
    );
    // Without the option nothing is written.
    let plain = run_points(
        &fx.ctx,
        &m,
        &RunOptions {
            iterations: Some(1),
            ..RunOptions::default()
        },
    )
    .unwrap();
    assert!(plain.captures.is_empty());
}

// A selected `java` executable that runs a build tool (compiler, Gradle) stays untouched by the
// shim, so a detached Gradle daemon is not left with the shim loaded.
#[cfg(target_os = "linux")]
#[test]
fn shim_skips_tool_jvms_but_not_the_measured_one() {
    if !have(&["cc"]) {
        return;
    }
    let Some(truth) = ["/bin/true", "/usr/bin/true"]
        .iter()
        .map(Path::new)
        .find(|p| p.is_file())
    else {
        eprintln!("skipped: no true binary");
        return;
    };
    let fx = fixture("", &["native"], &[1]);
    let lib = fx.agent.join("libdlashim.so");
    let st = Command::new("cc")
        .args(["-std=gnu11", "-O2", "-g", "-fPIC", "-shared", "-o"])
        .arg(&lib)
        .arg(fx.agent.join("dla_alloc_shim.c"))
        .args(["-ldl", "-lpthread"])
        .status()
        .unwrap();
    assert!(st.success());
    let java = fx.work.join("java");
    fs::copy(truth, &java).unwrap();
    let wrote = |args: &[&str], tag: &str| {
        let out = fx.work.join(format!("dump-{tag}.jsonl"));
        let st = Command::new(&java)
            .args(args)
            .env("LD_PRELOAD", &lib)
            .env("DLA_SHIM_ONLY", "java")
            .env("DLA_HARNESS_OUT", &out)
            .status()
            .unwrap();
        assert!(st.success());
        out.is_file() && fs::metadata(&out).unwrap().len() > 0
    };
    assert!(wrote(&["-cp", "a:b", "app.Main"], "app"), "measured JVM");
    assert!(!wrote(
        &[
            "-cp",
            "a:b",
            "org.gradle.launcher.daemon.bootstrap.GradleDaemon",
            "8"
        ],
        "gd"
    ));
    assert!(!wrote(
        &["-Xmx1g", "-m", "jdk.compiler/com.sun.tools.javac.Main"],
        "jc"
    ));
    assert!(!wrote(&["-jar", "/x/sbt-launch.jar"], "sbt"));
    // A tool name only on the class path does not hide the program.
    assert!(wrote(&["-cp", "/x/org.gradle.jar:b", "app.Main"], "cp"));
}

// Notes the agent makes before the workload starts (a flight recording that could not start)
// must reach the exit record, which the harness reads, not only a tick record.
#[test]
fn premain_capture_notes_reach_the_exit_record() {
    if !have(&["java", "javac", "jar"]) {
        return;
    }
    let fx = fixture("", &["jvm"], &[1]);
    let jar = build_jvm_agent(&fx);
    fs::create_dir_all(fx.work.join("app")).unwrap();
    fs::write(
        fx.work.join("app/Nap.java"),
        "public class Nap { public static void main(String[] a) throws Exception { Thread.sleep(600); } }\n",
    )
    .unwrap();
    assert!(
        Command::new("javac")
            .args(["-d", "out", "app/Nap.java"])
            .current_dir(&fx.work)
            .env_remove("JAVA_TOOL_OPTIONS")
            .status()
            .unwrap()
            .success()
    );
    // The capture directory sits under a regular file, so the recording cannot start.
    let blocker = fx.work.join("blocker");
    fs::write(&blocker, "x").unwrap();
    let dump = fx.work.join("dump.jsonl");
    let st = Command::new("java")
        .args(["-cp", "out", "Nap"])
        .current_dir(&fx.work)
        .env("JAVA_TOOL_OPTIONS", format!("-javaagent:{}", jar.display()))
        .env("DLA_HARNESS_OUT", &dump)
        .env("DLA_TICK_MS", "100")
        .env("DLA_CAPTURE", "jfr")
        .env("DLA_CAPTURE_DIR", blocker.join("sub"))
        .status()
        .unwrap();
    assert!(st.success());
    let text = fs::read_to_string(&dump).unwrap();
    let recs: Vec<serde_json::Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    assert!(recs.iter().any(|r| r["phase"] == "tick"), "{text}");
    let exit = recs.iter().find(|r| r["phase"] == "exit").expect("exit");
    let lims = exit["limitations"].to_string();
    assert!(
        lims.contains("flight recording could not be started"),
        "{lims}"
    );
}

// The exit record's post-GC heap must not depend on whether a tick record was written first:
// the tick's one-time state would otherwise show as a step between points that ticked and
// points that did not.
#[test]
fn exit_heap_does_not_depend_on_an_earlier_tick() {
    if !have(&["java", "javac", "jar"]) {
        return;
    }
    let fx = fixture("", &["jvm"], &[1]);
    let jar = build_jvm_agent(&fx);
    fs::create_dir_all(fx.work.join("app")).unwrap();
    fs::write(
        fx.work.join("app/Nap.java"),
        "public class Nap { public static void main(String[] a) throws Exception { Thread.sleep(Long.parseLong(a[0])); } }\n",
    )
    .unwrap();
    assert!(
        Command::new("javac")
            .args(["-d", "out", "app/Nap.java"])
            .current_dir(&fx.work)
            .env_remove("JAVA_TOOL_OPTIONS")
            .status()
            .unwrap()
            .success()
    );
    let exit_heap = |tick_ms: &str, nap_ms: &str, expect_tick: bool| -> i64 {
        let dump = fx.work.join(format!("dump-{tick_ms}.jsonl"));
        let _ = fs::remove_file(&dump);
        let st = Command::new("java")
            .args(["-cp", "out", "Nap", nap_ms])
            .current_dir(&fx.work)
            .env("JAVA_TOOL_OPTIONS", format!("-javaagent:{}", jar.display()))
            .env("DLA_HARNESS_OUT", &dump)
            .env("DLA_TICK_MS", tick_ms)
            .status()
            .unwrap();
        assert!(st.success());
        let text = fs::read_to_string(&dump).unwrap();
        let recs: Vec<serde_json::Value> = text
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        assert_eq!(
            recs.iter().any(|r| r["phase"] == "tick"),
            expect_tick,
            "{text}"
        );
        let exit = recs.iter().find(|r| r["phase"] == "exit").expect("exit");
        exit["values"]["jvm.heap_used"].as_i64().expect("heap")
    };
    let quiet = exit_heap("100000", "300", false);
    let ticked = exit_heap("20", "300", true);
    assert!(
        (quiet - ticked).abs() < 200 * 1024,
        "exit heap without a tick {quiet}, after a tick {ticked}"
    );
}

/// A native program behind a wrapper script, built in the fixture's work directory.
#[cfg(target_os = "linux")]
fn wrapped_leak_fixture() -> Fx {
    let fx = fixture("", &["native"], &[1]);
    fs::write(
        fx.work.join("leak.c"),
        "#include <stdlib.h>\n#include <string.h>\nvoid *leaky_alloc(size_t n) { void *p = malloc(n); memset(p, 1, n); return p; }\nint main(int c, char **v) { int n = c > 1 ? atoi(v[1]) : 1; for (int i = 0; i < n; i++) leaky_alloc(1024); return 0; }\n",
    )
    .unwrap();
    assert!(
        Command::new("cc")
            .args(["-g", "-O0", "-o", "leak", "leak.c"])
            .current_dir(&fx.work)
            .status()
            .unwrap()
            .success()
    );
    fs::write(fx.work.join("run.sh"), "#!/bin/sh\n./leak \"$@\"\n").unwrap();
    fx
}

// valgrind follows a wrapper's children into one XML file per process; the report kept is the
// program's, not the shell's.
#[cfg(target_os = "linux")]
#[test]
fn valgrind_under_a_wrapper_reports_the_program_not_the_shell() {
    if !have(&["cc", "valgrind", "sh"]) {
        return;
    }
    let fx = wrapped_leak_fixture();
    for argv in [
        &["sh", "./run.sh", "{n}"][..],
        &["sh", "-c", "./leak 2>/dev/null {n}"][..],
        &["./leak", "{n}"][..],
    ] {
        let mut m = manifest(Runtime::Native, argv, vec![], 100);
        m.warmup = 1;
        m.iterations = 2;
        write_manifest(&fx, &m);
        let out = run_points(
            &fx.ctx,
            &m,
            &RunOptions {
                tool: Some(dla_workload::harness::capture::NativeTool::Valgrind),
                ..RunOptions::default()
            },
        )
        .unwrap();
        let f = out
            .captures
            .iter()
            .find(|c| c.path.ends_with("valgrind.xml"))
            .unwrap_or_else(|| panic!("{argv:?}: {:?}", out.limitations));
        let xml = fs::read_to_string(fx.ctx.run_dir.join(&f.path)).unwrap();
        assert!(xml.contains("leaky_alloc"), "{argv:?}: no program frames");
        assert!(xml.trim_end().ends_with("</valgrindoutput>"), "{argv:?}");
    }
}

// heaptrack cannot follow children: a wrapper run command is refused, not reported as `ran`.
#[cfg(target_os = "linux")]
#[test]
fn heaptrack_refuses_a_wrapper_run_command() {
    if !have(&["cc", "heaptrack", "sh"]) {
        return;
    }
    let fx = wrapped_leak_fixture();
    for argv in [&["sh", "./run.sh", "{n}"][..], &["./run.sh", "{n}"][..]] {
        let mut m = manifest(Runtime::Native, argv, vec![], 100);
        m.iterations = 2;
        write_manifest(&fx, &m);
        let err = run_points(
            &fx.ctx,
            &m,
            &RunOptions {
                tool: Some(dla_workload::harness::capture::NativeTool::Heaptrack),
                ..RunOptions::default()
            },
        )
        .unwrap_err();
        assert!(err.message.contains("wrapper"), "{argv:?}: {}", err.message);
    }
}

// ---------------------------------------------------------------------------------------
// The run's time budget

/// Sets the run deadline `secs` seconds from now.
fn deadline_in(fx: &Fx, secs: i64) {
    RunState::update(&fx.ctx.run_dir, |s| {
        s.budget.deadline = now_utc() + std::time::Duration::from_secs(secs as u64);
        Ok(())
    })
    .unwrap();
}

fn series_written(fx: &Fx) -> usize {
    fs::read_dir(fx.ctx.run_dir.join("series"))
        .map(|d| d.count())
        .unwrap_or(0)
}

#[test]
fn a_run_that_cannot_fit_the_deadline_is_refused_before_its_last_points() {
    if !have(&["sh", "awk"]) {
        return;
    }
    let fx = fixture("", &[], &[1]);
    // The point of size n sleeps n/250 s: 0.4 s, 0.8 s, ... 3.2 s, 14.4 s in all, against a
    // 6 s budget. After the first two points (1.2 s) the rest needs about three times the
    // time left, however small a machine's start-up cost is.
    let mut m = manifest(
        Runtime::Native,
        &["sh", "-c", "sleep $(awk 'BEGIN{print {n}/250}')"],
        vec![],
        100,
    );
    m.iterations = 8;
    write_manifest(&fx, &m);
    deadline_in(&fx, 6);
    let started = std::time::Instant::now();
    let err = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap_err();
    assert_eq!(err.code, "time-budget", "{err:?}");
    assert!(
        err.message.contains("estimated at")
            && err.message.contains("remain before the run deadline"),
        "{err:?}"
    );
    // The fix names a smaller plan that fits.
    assert!(err.fix.contains("--iterations"), "{err:?}");
    let fewer: u32 = err
        .fix
        .split("--iterations ")
        .nth(1)
        .and_then(|t| t.split_whitespace().next())
        .and_then(|t| t.parse().ok())
        .expect("a number after --iterations");
    assert!((1..8).contains(&fewer), "{err:?}");
    assert!(err.fix.contains("--step"), "{err:?}");
    // Only the first points ran, and no series was written.
    assert!(
        started.elapsed().as_secs_f64() < 3.0,
        "{:?}",
        started.elapsed()
    );
    assert_eq!(RunState::load(&fx.ctx.run_dir).unwrap().processes.len(), 2);
    assert_eq!(series_written(&fx), 0);
}

#[test]
fn a_point_that_outlasts_the_deadline_is_cut_and_the_partial_series_says_so() {
    if !have(&["sh"]) {
        return;
    }
    let argv = [
        "sh",
        "-c",
        "if [ {n} -ge 400 ]; then sleep 60; else sleep 0.05; fi",
    ];
    // What a point costs on this machine, measured by a dry run of the same command on a fixture
    // of its own (a series of this harness would give the run a known pace): the dry run is the
    // warm-up point and one more, so its time is divided by two. A deadline in constant seconds is
    // over before the fast points have run on a slow runner, or refuses the run for its estimate.
    let dry = fixture("", &[], &[1]);
    let mut dm = manifest(Runtime::Native, &argv, vec![], 100);
    dm.iterations = 1;
    write_manifest(&dry, &dm);
    let t = std::time::Instant::now();
    run_points(&dry.ctx, &dm, &RunOptions::default()).unwrap();
    let cost = t.elapsed().as_secs_f64() / 2.0;
    // Three fast points and a fourth that starts. After the second point the run estimates the two
    // that remain from those two measurements, and a second point that took several times the
    // first stretches that estimate (the slope is extrapolated): twelve point costs and a margin
    // cover it. The deadline stays short enough that the slow point cannot end by itself.
    let deadline = ((12.0 * cost).ceil() as i64 + 3).clamp(8, 30);
    let fx = fixture("", &[], &[1]);
    // Fast points until n = 400, then a point that would take 60 s.
    let mut m = manifest(Runtime::Native, &argv, vec![], 100);
    m.iterations = 3;
    m.timeout_secs = 120;
    write_manifest(&fx, &m);
    deadline_in(&fx, deadline);
    let started = std::time::Instant::now();
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap_or_else(|e| {
        panic!("a point took {cost:.2} s, the deadline was set {deadline} s ahead: {e:?}")
    });
    assert!(
        started.elapsed().as_secs_f64() < deadline as f64 + 8.0,
        "{:?} against a deadline {deadline} s ahead (a point took {cost:.2} s)",
        started.elapsed()
    );
    assert!(
        !out.partial.is_empty(),
        "{:?} (a point took {cost:.2} s, the deadline {deadline} s)",
        out.limitations
    );
    assert!(out.partial[0].contains("run deadline"), "{:?}", out.partial);
    let series = load(&fx, &out, 0);
    let xs: Vec<f64> = series.points.iter().map(|p| p.x).collect();
    assert_eq!(xs, [100.0, 200.0, 300.0]);
    assert!(
        series
            .limitations
            .iter()
            .any(|l| l.starts_with("partial run:")),
        "{:?}",
        series.limitations
    );
    let state = RunState::load(&fx.ctx.run_dir).unwrap();
    assert!(
        state
            .processes
            .iter()
            .all(|p| !dla_sample::os::is_alive(p.pid))
    );
}

#[test]
fn a_known_pace_refuses_before_the_first_point() {
    if !have(&["sh", "awk"]) {
        return;
    }
    let fx = fixture("", &[], &[1]);
    let mut m = manifest(
        Runtime::Native,
        &["sh", "-c", "sleep $(awk 'BEGIN{print {n}/1000}')"],
        vec![],
        100,
    );
    m.iterations = 3;
    write_manifest(&fx, &m);
    // A first run with time to spare gives the pace (0.1 s per 100 units).
    run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let before = RunState::load(&fx.ctx.run_dir).unwrap().processes.len();
    // The same plan with 40 more points and 3 s left: refused without starting one.
    deadline_in(&fx, 3);
    let opts = RunOptions {
        iterations: Some(40),
        ..RunOptions::default()
    };
    let err = run_points(&fx.ctx, &m, &opts).unwrap_err();
    assert_eq!(err.code, "time-budget", "{err:?}");
    assert_eq!(
        RunState::load(&fx.ctx.run_dir).unwrap().processes.len(),
        before,
        "no point was started"
    );
}

/// A project whose module `blocker` never returns from its import (it stands for an example
/// script that starts a server at import) and whose module `loaded` is imported by `app.py`.
fn write_blocking_project(fx: &Fx, app: &str) {
    fs::write(fx.work.join("blocker.py"), "import time\ntime.sleep(300)\n").unwrap();
    fs::write(fx.work.join("loaded.py"), "CACHE = []\n").unwrap();
    fs::write(fx.work.join("app.py"), app).unwrap();
}

fn py_manifest(fx: &Fx, probes: Vec<ProbeSpec>, timeout: u64) -> HarnessManifest {
    let mut m = manifest(
        Runtime::Python,
        &["python3", "app.py", "{n}"],
        vec![(s("PYTHONPATH"), fx.agent.to_string_lossy().into_owned())],
        50,
    );
    m.agent = AgentKind::PySitecustomize;
    m.iterations = 3;
    m.timeout_secs = timeout;
    m.probes = probes;
    m
}

fn module_probe(id: &str, module: &str) -> ProbeSpec {
    ProbeSpec {
        id: s(id),
        finding: None,
        target: ProbeTarget::PyModule { module: s(module) },
        site: None,
    }
}

#[test]
fn a_python_module_probe_never_imports_a_module_the_workload_did_not_load() {
    if !have(&["python3"]) {
        return;
    }
    let fx = fixture("", &["python"], &[1]);
    write_blocking_project(
        &fx,
        "import sys\nimport loaded\nloaded.CACHE.extend(range(int(sys.argv[1])))\n",
    );
    let m = py_manifest(
        &fx,
        vec![module_probe("P1", "blocker"), module_probe("P2", "loaded")],
        40,
    );
    write_manifest(&fx, &m);
    let started = std::time::Instant::now();
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    assert!(
        started.elapsed().as_secs() < 30,
        "the run finished without waiting for the blocking module ({:?})",
        started.elapsed()
    );
    let series = load(&fx, &out, 0);
    assert_eq!(series.points.len(), 4, "every point was measured");
    let names: Vec<&str> = series.columns.iter().map(|c| c.name.as_str()).collect();
    assert!(names.contains(&"probe:loaded.CACHE"), "{names:?}");
    assert!(
        names.iter().all(|n| !n.contains("blocker")),
        "a module that was not loaded has no column: {names:?}"
    );
    let said = out
        .limitations
        .iter()
        .any(|l| l.contains("blocker") && l.contains("not loaded"));
    assert!(
        said,
        "the limitation names the module: {:?}",
        out.limitations
    );
}

fn attr_probe(id: &str, module: &str, qualname: &str) -> ProbeSpec {
    ProbeSpec {
        id: s(id),
        finding: None,
        target: ProbeTarget::PyAttr {
            module: s(module),
            qualname: s(qualname),
        },
        site: None,
    }
}

/// A `src/` layout package (no `src/__init__.py`): the project puts `src` on the path, so the
/// module is `pkg.store`, never `src.pkg.store`.
fn write_src_layout_project(fx: &Fx) {
    let pkg = fx.work.join("src/pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(pkg.join("__init__.py"), "").unwrap();
    fs::write(
        pkg.join("store.py"),
        "class Cache:\n    items = {}\n\n\nCONFIG = 1\n",
    )
    .unwrap();
    fs::write(pkg.join("bare.py"), "X = 1\n").unwrap();
    fs::write(
        fx.work.join("app.py"),
        "import sys\nsys.path.insert(0, 'src')\nimport pkg.store\nimport pkg.bare\npkg.store.Cache.items.update({i: i for i in range(int(sys.argv[1]))})\n",
    )
    .unwrap();
}

#[test]
fn a_python_probe_says_what_it_saw_for_each_probe_in_a_src_layout() {
    if !have(&["python3"]) {
        return;
    }
    let fx = fixture("", &["python"], &[1]);
    write_src_layout_project(&fx);
    let m = py_manifest(
        &fx,
        vec![
            // The import path of the holder: read.
            attr_probe("P1", "pkg.store", "Cache.items"),
            // The qualname the census owner gave before the layout was stripped: its first part fails.
            attr_probe("P2", "pkg.store", "src.pkg.store.Cache.items"),
            // A module that loaded and holds no container.
            module_probe("P3", "pkg.bare"),
            // A module nobody imported.
            module_probe("P4", "pkg.never"),
        ],
        40,
    );
    write_manifest(&fx, &m);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let series = load(&fx, &out, 0);
    let names: Vec<&str> = series.columns.iter().map(|c| c.name.as_str()).collect();
    assert!(names.contains(&"probe:pkg.store.Cache.items"), "{names:?}");
    let said = |l: &str| series.limitations.iter().any(|x| x == l);
    let all = series.limitations.join("\n");
    assert!(said("probe pkg.store.Cache.items: ok"), "{all}");
    assert!(
        series.limitations.iter().any(|l| l
            .starts_with("probe pkg.store.src.pkg.store.Cache.items: attribute path failed at 'src': AttributeError")),
        "{all}"
    );
    assert!(
        series
            .limitations
            .iter()
            .any(|l| l.starts_with("probe pkg.bare: loaded, no container")),
        "{all}"
    );
    assert!(
        series
            .limitations
            .iter()
            .any(|l| l.starts_with("probe pkg.never: module not loaded")),
        "{all}"
    );
}

#[test]
fn a_python_point_killed_at_its_timeout_says_what_it_was_doing() {
    if !have(&["python3"]) {
        return;
    }
    let fx = fixture("", &["python"], &[1]);
    // The workload itself never returns from its imports: the agent's last record is its start.
    write_blocking_project(&fx, "import blocker\n");
    let m = py_manifest(&fx, vec![], 3);
    write_manifest(&fx, &m);
    let said = match run_points(&fx.ctx, &m, &RunOptions::default()) {
        Ok(out) => out.limitations.join("\n"),
        Err(e) => format!("{} {} {}", e.message, e.missing, e.fix),
    };
    assert!(said.contains("did not finish in 3 s"), "{said}");
    assert!(
        said.contains(
            "it was killed in: start-up: the program's own code before its first hook or checkpoint"
        ),
        "{said}"
    );
}

#[test]
fn a_point_of_another_runtime_that_times_out_says_it_knows_no_phase() {
    if !have(&["sh"]) {
        return;
    }
    let fx = fixture("", &[], &[1]);
    let mut m = manifest(Runtime::Native, &["sh", "-c", "sleep 30"], vec![], 50);
    m.iterations = 2;
    m.timeout_secs = 2;
    write_manifest(&fx, &m);
    let said = match run_points(&fx.ctx, &m, &RunOptions::default()) {
        Ok(out) => out.limitations.join("\n"),
        Err(e) => format!("{} {} {}", e.message, e.missing, e.fix),
    };
    assert!(said.contains("did not finish in 2 s"), "{said}");
    assert!(
        said.contains("the agent recorded no phase, so where it was stuck is not known"),
        "{said}"
    );
}

/// A Go driver run: the driver package is not the package of the targets, so what the hooks
/// reach is read from a coverage point over the whole module (or every module of a
/// workspace), written to `cov/` and listed in `executed-<S>.json`.
fn go_driver_cover_fixture(workspace: bool) -> (Fx, HarnessManifest, &'static str) {
    let fx = fixture("", &["go"], &[1]);
    let (target_dir, drv_dir, drv_pkg, cwd) = if workspace {
        fs::write(
            fx.work.join("go.work"),
            "go 1.21\n\nuse (\n\t./a\n\t./b\n)\n",
        )
        .unwrap();
        for (d, m) in [("a", "example.com/a"), ("b", "example.com/b")] {
            fs::create_dir_all(fx.work.join(d)).unwrap();
            fs::write(
                fx.work.join(d).join("go.mod"),
                format!("module {m}\n\ngo 1.21\n"),
            )
            .unwrap();
        }
        (fx.work.join("b"), fx.work.join("a/drv"), "./a/drv", ".")
    } else {
        fs::write(fx.work.join("go.mod"), "module example.com/a\n\ngo 1.21\n").unwrap();
        (fx.work.join("target"), fx.work.join("drv"), "./drv", ".")
    };
    fs::create_dir_all(&target_dir).unwrap();
    fs::create_dir_all(&drv_dir).unwrap();
    fs::write(
        target_dir.join("target.go"),
        "package target\n\nvar Kept [][]byte\n\nfunc Hit(n int) {\n\tKept = append(Kept, make([]byte, 64))\n}\n\nfunc Miss(n int) {\n\tKept = nil\n}\n",
    )
    .unwrap();
    let import = if workspace {
        "example.com/b"
    } else {
        "example.com/a/target"
    };
    let tmpl = fs::read_to_string(fx.agent.join("zz_dla_driver_test.go.tmpl")).unwrap();
    let filled = tmpl
        .replace("@@DLA_PACKAGE@@", "drv")
        .replace("@@DLA_STEP@@", "10")
        .replace("@@DLA_WARMUP@@", "1")
        .replace("@@DLA_ROUNDS@@", "3")
        .replace("@@DLA_REPEAT@@", "5")
        .replace(r#"panic("DLA-HOOK setup has not been filled in")"#, "_ = 0")
        .replace(
            r#"panic("DLA-HOOK unit has not been filled in")"#,
            "target.Hit(key)",
        )
        .replacen("import (", &format!("import (\n\t\"{import}\""), 1);
    fs::write(drv_dir.join("zz_dla_driver_test.go"), filled).unwrap();
    let mut m = manifest(
        Runtime::Go,
        &[
            "go",
            "test",
            "-vet=off",
            "-count=1",
            "-timeout",
            "0",
            "-run",
            "^TestDLADriver$",
            drv_pkg,
        ],
        // `-mod=mod` is refused in workspace mode.
        if workspace {
            vec![(s("GOPROXY"), s("off"))]
        } else {
            vec![(s("GOFLAGS"), s("-mod=mod")), (s("GOPROXY"), s("off"))]
        },
        10,
    );
    m.run.cwd = cwd.into();
    m.mode = HarnessMode::Driver;
    m.key_modes = vec![KeyMode::Fresh];
    m.agent = AgentKind::DriverGo;
    m.iterations = 3;
    m.warmup = 1;
    write_manifest(&fx, &m);
    let entry_file = if workspace {
        "b/target.go"
    } else {
        "target/target.go"
    };
    dla_core::coverage::CoverageManifest::update(&fx.ctx.run_dir, |c| {
        c.set_entry_points(
            "go",
            dla_core::coverage::EntryPoints {
                discovered: vec![format!("{entry_file}::Hit"), format!("{entry_file}::Miss")],
                ..Default::default()
            },
        );
    })
    .unwrap();
    (fx, m, entry_file)
}

fn check_go_driver_cover(workspace: bool) {
    if !have(&["go"]) {
        return;
    }
    let (fx, m, entry_file) = go_driver_cover_fixture(workspace);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    assert_eq!(out.series, ["S1"], "{:?}", out.limitations);
    let series = load(&fx, &out, 0);
    // The measured points are the uninstrumented run's: 1 warm-up + 3 rounds.
    assert_eq!(series.points.len(), 4);
    let executed: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(fx.hdir.join("executed.json")).unwrap()).unwrap();
    assert_eq!(
        executed["kind"], "functions",
        "{executed} {:?}",
        out.limitations
    );
    let names: Vec<&str> = executed["functions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["name"].as_str())
        .collect();
    assert!(names.contains(&"Hit"), "{names:?}");
    assert!(!names.contains(&"Miss"), "{names:?}");
    let cov = dla_core::CoverageManifest::load(&fx.ctx.run_dir)
        .unwrap()
        .unwrap();
    assert_eq!(
        cov.workers["go"].entry_points.exercised,
        [format!("{entry_file}::Hit")],
        "{:?}",
        out.limitations
    );
}

#[test]
fn a_go_driver_run_records_the_functions_its_hooks_reach() {
    check_go_driver_cover(false);
}

#[test]
fn a_go_driver_run_in_a_workspace_covers_every_module() {
    check_go_driver_cover(true);
}

/// The in-run reading of Go command mode stands at one share of the run, whatever share of it
/// the sampler's last sample fell at (the geometric schedule puts it at 63 to 96 % in measured
/// runs, and at 40 % of a run under load), so a series over n is linear for a linear leak.
#[test]
fn the_go_in_run_reading_stands_at_one_share_of_the_run() {
    if !have(&["go"]) {
        return;
    }
    let fx = fixture("", &["go"], &[1]);
    fs::write(
        fx.work.join("go.mod"),
        "module example.com/pick\n\ngo 1.21\n",
    )
    .unwrap();
    fs::write(fx.work.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
    let tmpl = fs::read_to_string(fx.agent.join("zz_dla_harness_test.go.tmpl")).unwrap();
    fs::write(
        fx.work.join("zz_dla_harness_test.go"),
        tmpl.replace("@@DLA_PACKAGE@@", "main"),
    )
    .unwrap();
    fs::write(
        fx.work.join("zz_pick_test.go"),
        r#"package main

import (
	"math"
	"strings"
	"testing"
)

// run sets the samples of one run: geometric (15 %) back from a last sample at lastShare of the run.
func run(end, lastShare float64, live func(t float64) float64) float64 {
	dlaSamples = nil
	var ts []float64
	for t := lastShare * end; t >= 2; t /= 1.15 {
		ts = append([]float64{t}, ts...)
	}
	for _, t := range ts {
		dlaSamples = append(dlaSamples, dlaSample{endMs: t, live: live(t), objects: live(t) / 100})
	}
	dlaSampleEndMs = end
	return read()
}

func read() float64 {
	var notes []string
	v, _ := dlaInRunReading(&notes)
	return v["go.heap_live"]
}

func TestLeakIsLinearInTheRunWhateverTheShareOfTheLastSample(t *testing.T) {
	// A leak of 50 kB per ms, runs of 1, 4, 6 and 9 units of 400 ms, last samples at 67, 87, 100
	// and 82 % of their runs.
	for i, u := range []float64{1, 4, 6, 9} {
		share := []float64{0.67, 0.87, 1.0, 0.82}[i]
		got := run(400*u, share, func(t float64) float64 { return 50000 * t })
		want := 50000 * 0.75 * 400 * u
		if math.Abs(got-want) > 0.015*want {
			t.Errorf("units %v: reading %.0f, want %.0f (within 1.5 %%)", u, got, want)
		}
	}
}

func TestFlatHeapStaysFlatAndATransientIsIgnored(t *testing.T) {
	flat := func(t float64) float64 { return 20e6 }
	for _, u := range []float64{1, 4, 9} {
		if got := run(400*u, 0.9, flat); math.Abs(got-20e6) > 1 {
			t.Errorf("flat heap read %.0f", got)
		}
	}
	// A batch in flight in one sample of the last third: 60 MB on a 20 MB floor.
	got := run(3600, 0.95, func(t float64) float64 {
		if t > 2700 && t < 3000 {
			return 60e6
		}
		return 20e6
	})
	if got > 20e6+1 {
		t.Errorf("a transient moved the floor to %.0f", got)
	}
}

func TestARunWhoseLastSampleCameEarlyContinuesTheFloor(t *testing.T) {
	// The failing run of go-header-index under load: 4 samples, the last at 919 ms of a 2317 ms run.
	got := run(2317, 919.0/2317, func(t float64) float64 { return 50000 * t })
	want := 50000 * 0.75 * 2317
	if math.Abs(got-want) > 0.02*want {
		t.Errorf("reading %.0f, want about %.0f", got, want)
	}
	var notes []string
	dlaInRunReading(&notes)
	if !strings.Contains(strings.Join(notes, "|"), "continues the floor") {
		t.Errorf("no note: %v", notes)
	}
	// A heap that is flat there does not grow by being continued.
	if got := run(2317, 919.0/2317, func(t float64) float64 { return 20e6 }); math.Abs(got-20e6) > 1 {
		t.Errorf("flat heap continued to %.0f", got)
	}
}

func TestASawToothIsNotContinuedAtTheSlopeOfOneTooth(t *testing.T) {
	// A heap that rises from 20 to 60 MB every second and falls back, read in runs whose last sample
	// came at 40 % of the run and high on a tooth. The reading stays within two tooth heights of the
	// base however long the run is; continued at the slope of the last tooth it would grow with the run.
	tooth := func(t float64) float64 { return 20e6 + 40e6*(t/1000-math.Floor(t/1000)) }
	for _, end := range []float64{10000, 20000, 40000, 80000} {
		last := math.Floor(0.4*end/1000)*1000 - 100
		if got := run(end, last/end, tooth); got > 100e6 {
			t.Errorf("run of %.0f ms: a saw-tooth of 60 MB at most read %.0f", end, got)
		}
	}
}
"#,
    )
    .unwrap();
    let out = Command::new("go")
        .args([
            "test",
            "-vet=off",
            "-count=1",
            "-run",
            "^Test(Leak|Flat|ARun|ASaw)",
        ])
        .current_dir(&fx.work)
        .env("GOFLAGS", "-mod=mod")
        .env("GOPROXY", "off")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------------------
// The cache of the coverage processes of a Go driver

/// The Go driver fixture with a finding whose writer line (`target/target.go:10`, in a function
/// the driver never calls) counts 0, so a longer coverage process is planned. The driver is also
/// kept under `driver/` (its digest is the cache key) and copied into the scratch copy by the
/// build step, which `cp -p` keeps from touching the files again. `go` is a wrapper that counts
/// the coverage processes (the calls with `-coverprofile`) in `counter` and, with `behave` text,
/// changes what they do: see [`cover_wrapper`].
fn cover_cache_fixture() -> (Fx, HarnessManifest, PathBuf, PathBuf) {
    let (fx, mut m, _) = go_driver_cover_fixture(false);
    let driver_dir = fx.hdir.join("driver");
    fs::create_dir_all(&driver_dir).unwrap();
    let src = driver_dir.join("zz_dla_driver_test.go");
    fs::copy(fx.work.join("drv/zz_dla_driver_test.go"), &src).unwrap();
    m.build = Some(spec(&[
        "sh",
        "-c",
        &format!(
            "cp -p '{}' '{}'",
            src.display(),
            fx.work.join("drv/zz_dla_driver_test.go").display()
        ),
    ]));
    let counter = fx.hdir.join("go-calls.txt");
    let wrapper = fx.hdir.join("go-wrapper.sh");
    m.run.argv[0] = wrapper.to_string_lossy().into_owned();
    m.targets = vec![FindingId::new(1)];
    write_manifest(&fx, &m);
    let mut l = Ledger::load(&fx.ctx.run_dir).unwrap();
    l.add_evidence(dla_core::NewEvidence {
        source: dla_core::evidence::Source::Repo {
            commit: "abc".into(),
            path: None,
        },
        tool: dla_core::evidence::Tool {
            name: "test".into(),
            version: "0".into(),
        },
        authority: dla_core::Authority::Static,
        kind: dla_core::EvidenceKind::StaticHit,
        result: serde_json::json!({"n": 1}),
        raw: None,
        coverage: Default::default(),
        limitations: vec![],
        unknowns: vec![],
    })
    .unwrap();
    l.add_finding(dla_core::NewFinding::new(
        dla_core::Origin::parse("census").unwrap(),
        vec![dla_core::ids::EvidenceId::new(1)],
    ))
    .unwrap();
    l.annotate(
        &FindingId::new(1),
        vec!["target/target.go:10".into()],
        vec![],
        None,
    )
    .unwrap();
    (fx, m, wrapper, counter)
}

/// Writes the `go` stand-in. Every call with `-coverprofile` adds a line to `counter`. `extra` is
/// shell text run for those calls before the real `go`; it may `exit`. The real `go` does the
/// rest, unless `extra` ended the call.
fn cover_wrapper(wrapper: &Path, counter: &Path, extra: &str) {
    use std::os::unix::fs::PermissionsExt;
    let real = Command::new("sh")
        .args(["-c", "command -v go"])
        .output()
        .unwrap();
    let real = String::from_utf8_lossy(&real.stdout).trim().to_owned();
    let text = format!(
        "#!/bin/sh\ncase \"$*\" in\n*-coverprofile*)\n  echo \"$*\" >> '{}'\n  prof=\"\"; prev=\"\"\n  for a in \"$@\"; do [ \"$prev\" = \"-coverprofile\" ] && prof=\"$a\"; prev=\"$a\"; done\n  real='{real}'\n  {extra}\n  ;;\nesac\nexec '{real}' \"$@\"\n",
        counter.display()
    );
    fs::write(wrapper, text).unwrap();
    fs::set_permissions(wrapper, fs::Permissions::from_mode(0o755)).unwrap();
}

fn processes(counter: &Path) -> usize {
    fs::read_to_string(counter).map_or(0, |t| t.lines().count())
}

fn has_note(out: &RunOutput, text: &str) -> bool {
    out.limitations.iter().any(|l| l.contains(text))
}

fn sidecar(fx: &Fx) -> serde_json::Value {
    let text = fs::read_to_string(fx.hdir.join("cov/p1-fresh-cover.key.json")).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)
}

#[test]
fn a_cover_process_starts_without_the_rows_of_an_earlier_dump() {
    if !have(&["go", "sh"]) {
        return;
    }
    let (fx, m, wrapper, counter) = cover_cache_fixture();
    let seen = fx.hdir.join("stale-seen.txt");
    let dump = fx.hdir.join("out/p1-fresh-cover/dump.jsonl");
    fs::create_dir_all(dump.parent().unwrap()).unwrap();
    fs::write(&dump, "{\"stale\":1}\n").unwrap();
    cover_wrapper(
        &wrapper,
        &counter,
        &format!(
            "[ -e '{}' ] && echo present >> '{}'",
            dump.display(),
            seen.display()
        ),
    );
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    assert!(processes(&counter) >= 1, "{:?}", out.limitations);
    assert!(!seen.exists(), "a cover process saw the earlier dump");
}

#[test]
fn a_second_run_of_the_same_go_driver_reuses_the_coverage_and_a_changed_driver_does_not() {
    if !have(&["go", "sh"]) {
        return;
    }
    let (fx, m, wrapper, counter) = cover_cache_fixture();
    cover_wrapper(&wrapper, &counter, "");
    let profile = fx.hdir.join("cov/p1-fresh-cover.out");
    let opts = RunOptions::default();
    // Run 1: the first process, then the longer one (the writer line did not run in a step).
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    assert_eq!(processes(&counter), 2, "{:?}", out.limitations);
    assert!(
        has_note(&out, "was taken again at"),
        "{:?}",
        out.limitations
    );
    let key = sidecar(&fx);
    assert!(key["longer_asked"].as_u64().unwrap() > 0, "{key}");
    let bytes = fs::read(&profile).unwrap();
    // Run 2: same driver, nothing is taken again; the record says so and keeps the earlier note.
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    assert_eq!(processes(&counter), 2, "{:?}", out.limitations);
    assert!(
        has_note(&out, "was reused from an earlier run of this driver"),
        "{:?}",
        out.limitations
    );
    assert!(
        has_note(
            &out,
            "from an earlier run: the coverage of p1-fresh-cover was taken again"
        ),
        "{:?}",
        out.limitations
    );
    assert!(
        has_note(&out, "still counted 0 in the cached coverage"),
        "{:?}",
        out.limitations
    );
    assert_eq!(fs::read(&profile).unwrap(), bytes);
    // Run 3: an edited driver is a new key.
    let src = fx.hdir.join("driver/zz_dla_driver_test.go");
    let mut text = fs::read_to_string(&src).unwrap();
    text.push_str("\n// edited\n");
    fs::write(&src, text).unwrap();
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    assert_eq!(processes(&counter), 4, "{:?}", out.limitations);
    assert!(
        has_note(
            &out,
            "the cached coverage of p1-fresh-cover was not used: the driver changed"
        ),
        "{:?}",
        out.limitations
    );
    // Run 4: more rounds ask for more units than the longer run took: only that one is taken
    // again, the first process is not.
    let more = RunOptions {
        iterations: Some(5),
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &more).unwrap();
    assert_eq!(processes(&counter), 5, "{:?}", out.limitations);
    // Run 5: the flag takes both again.
    let fresh = RunOptions {
        no_cover_cache: true,
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &fresh).unwrap();
    assert_eq!(processes(&counter), 7, "{:?}", out.limitations);
    assert!(!has_note(&out, "was reused"), "{:?}", out.limitations);
}

#[test]
fn a_run_with_the_flag_leaves_no_sidecar_for_a_later_run_to_trust() {
    if !have(&["go", "sh"]) {
        return;
    }
    let (fx, m, wrapper, counter) = cover_cache_fixture();
    cover_wrapper(&wrapper, &counter, "");
    let opts = RunOptions::default();
    // Run 1 writes the sidecar.
    run_points(&fx.ctx, &m, &opts).unwrap();
    assert_eq!(processes(&counter), 2);
    assert!(fx.hdir.join("cov/p1-fresh-cover.key.json").exists());
    // Run 2 has the flag and every process fails: the profile on disk is not a clean one.
    cover_wrapper(
        &wrapper,
        &counter,
        "\"$real\" \"$@\" >/dev/null 2>&1; exit 1",
    );
    let flag = RunOptions {
        no_cover_cache: true,
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &flag).unwrap();
    assert_eq!(processes(&counter), 4, "{:?}", out.limitations);
    assert!(
        !fx.hdir.join("cov/p1-fresh-cover.key.json").exists(),
        "{:?}",
        out.limitations
    );
    // Run 3 is a normal run: it must take the coverage again, not reuse that profile.
    cover_wrapper(&wrapper, &counter, "");
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    assert!(processes(&counter) > 4, "{:?}", out.limitations);
    assert!(!has_note(&out, "was reused"), "{:?}", out.limitations);
}

#[test]
fn a_first_run_that_exited_nonzero_or_a_longer_run_that_failed_is_not_cached_as_done() {
    if !have(&["go", "sh"]) {
        return;
    }
    let (fx, m, wrapper, counter) = cover_cache_fixture();
    let opts = RunOptions::default();
    // Every coverage process exits 1 after the real go ran: nothing is kept.
    cover_wrapper(
        &wrapper,
        &counter,
        "\"$real\" \"$@\" >/dev/null 2>&1; exit 1",
    );
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    assert_eq!(processes(&counter), 2, "{:?}", out.limitations);
    assert!(
        !fx.hdir.join("cov/p1-fresh-cover.key.json").exists(),
        "{:?}",
        out.limitations
    );
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    assert_eq!(processes(&counter), 4, "{:?}", out.limitations);
    // The first process is clean and the longer one fails: the first profile is kept, and the
    // failed attempt is remembered, so it is not tried again.
    cover_wrapper(
        &wrapper,
        &counter,
        "case \"$prof\" in *-long.out.tmp) exit 1;; esac",
    );
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    assert_eq!(processes(&counter), 6, "{:?}", out.limitations);
    assert_eq!(sidecar(&fx)["longer_asked"], 0, "{:?}", out.limitations);
    assert_eq!(sidecar(&fx)["failed"].as_array().unwrap().len(), 1);
    // The long call would fail again: it is not made.
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    assert_eq!(processes(&counter), 6, "{:?}", out.limitations);
    assert!(
        has_note(&out, "that run failed in an earlier run of this driver"),
        "{:?}",
        out.limitations
    );
    // Not even when it would work now.
    cover_wrapper(&wrapper, &counter, "");
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    assert_eq!(processes(&counter), 6, "{:?}", out.limitations);
    assert!(
        has_note(&out, "was reused from an earlier run of this driver"),
        "{:?}",
        out.limitations
    );
    assert_eq!(sidecar(&fx)["longer_asked"], 0);
    // The flag takes both again.
    let flag = RunOptions {
        no_cover_cache: true,
        ..RunOptions::default()
    };
    run_points(&fx.ctx, &m, &flag).unwrap();
    assert_eq!(processes(&counter), 8);
}

#[test]
fn a_driver_stopped_at_the_finish_line_is_not_credited_with_an_earlier_drivers_coverage() {
    if !have(&["go", "sh"]) {
        return;
    }
    let (fx, mut m, wrapper, counter) = cover_cache_fixture();
    cover_wrapper(&wrapper, &counter, "");
    let profile = fx.hdir.join("cov/p1-fresh-cover.out");
    let opts = RunOptions::default();
    m.run.env.push((s("DLA_EXIT_GRACE_SECS"), s("1")));
    write_manifest(&fx, &m);
    run_points(&fx.ctx, &m, &opts).unwrap();
    assert!(profile.is_file());
    assert!(fx.hdir.join("cov/p1-fresh-cover.key.json").exists());
    // The same driver stopped at the finish line: its cached profile is a clean one, kept.
    let hang = "#!/bin/sh\nfor i in 1 2 3 4; do printf '{\"dla_harness\":1,\"runtime\":\"go\",\"phase\":\"checkpoint\",\"pid\":%s,\"x\":%s,\"t_ms\":%s}\\n' $$ $((i*10)) $((i*5)) >> \"$DLA_HARNESS_OUT\"; done\nsleep 300\n";
    fs::write(&wrapper, hang).unwrap();
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    assert!(
        has_note(&out, "the coverage process was not run"),
        "{:?}",
        out.limitations
    );
    assert!(profile.is_file(), "{:?}", out.limitations);
    // An edited driver is another driver: the earlier profile is not its coverage.
    let src = fx.hdir.join("driver/zz_dla_driver_test.go");
    let mut text = fs::read_to_string(&src).unwrap();
    text.push_str("\n// edited\n");
    fs::write(&src, text).unwrap();
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    assert!(
        has_note(&out, "the coverage process was not run"),
        "{:?}",
        out.limitations
    );
    assert!(!profile.exists(), "{:?}", out.limitations);
    assert!(!fx.hdir.join("cov/p1-fresh-cover.key.json").exists());
}

#[test]
fn a_longer_run_the_driver_cut_short_is_taken_again_for_the_units_it_did_not_do() {
    if !have(&["go", "sh"]) {
        return;
    }
    let (fx, m, wrapper, counter) = cover_cache_fixture();
    // The longer process does 12 units of the 30 asked (a driver lowers its step to fit the time
    // limit) and exits 0 with a profile in which the writer line still counts 0.
    cover_wrapper(
        &wrapper,
        &counter,
        "case \"$prof\" in *-long.out.tmp)\n    printf 'mode: set\\nexample.com/a/target/target.go:10.2,10.10 1 0\\n' > \"$prof\"\n    printf '{\"dla_harness\":1,\"runtime\":\"go\",\"phase\":\"checkpoint\",\"x\":12}\\n' > \"$DLA_HARNESS_OUT\"\n    exit 0;;\nesac",
    );
    let opts = RunOptions::default();
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    assert_eq!(processes(&counter), 2, "{:?}", out.limitations);
    assert!(
        has_note(&out, "the driver did 12 units"),
        "{:?}",
        out.limitations
    );
    assert_eq!(sidecar(&fx)["longer_asked"], 12);
    // The same request asks for more than was done: the longer process runs again.
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    assert_eq!(processes(&counter), 3, "{:?}", out.limitations);
    assert!(!has_note(&out, "not taken again"), "{:?}", out.limitations);
}

// ---------------------------------------------------------------------------------------------
// The finish line of a driver, and the stack asked before a stop

/// Four planned checkpoint rows (one warm-up and three rounds) written by a shell script, then
/// `tail` (what the process does next).
fn hang_script(rows: u32, tail: &str) -> String {
    format!(
        "echo LINE-1\nfor i in $(seq 1 {rows}); do printf '{{\"dla_harness\":1,\"runtime\":\"RT\",\"phase\":\"checkpoint\",\"pid\":%s,\"x\":%s,\"t_ms\":%s}}\\n' $$ $((i*10)) $((i*5)) >> \"$DLA_HARNESS_OUT\"; done\necho LINE-2\n{tail}"
    )
}

/// A driver-mode harness whose driver is `script` under `sh`; the exit grace is 1 s.
fn hang_fixture(runtime: Runtime, script: &str, timeout: u64) -> (Fx, HarnessManifest) {
    let fx = fixture("", &[], &[1]);
    let body = script.replace("RT", runtime.as_str());
    let mut m = manifest(
        runtime,
        &["sh", "-c", &body],
        vec![(s("DLA_EXIT_GRACE_SECS"), s("1"))],
        10,
    );
    m.mode = HarnessMode::Driver;
    m.warmup = 1;
    m.iterations = 3;
    m.timeout_secs = timeout;
    write_manifest(&fx, &m);
    (fx, m)
}

fn said(out: &RunOutput) -> String {
    out.limitations.join("\n")
}

fn log_text(fx: &Fx, out: &RunOutput) -> String {
    let rel = out.logs.first().expect("a log");
    fs::read_to_string(fx.ctx.run_dir.join(rel)).unwrap_or_default()
}

#[test]
fn a_driver_that_wrote_all_rounds_but_never_exits_is_stopped_after_the_grace_and_the_series_is_complete()
 {
    if !have(&["sh"]) {
        return;
    }
    let (fx, m) = hang_fixture(Runtime::Native, &hang_script(4, "sleep 300"), 40);
    let t = std::time::Instant::now();
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    assert!(
        t.elapsed().as_secs() < 20,
        "stopped by the grace, not the timeout: {:?}",
        t.elapsed()
    );
    let said = said(&out);
    assert!(
        said.contains("all 4 rounds were written; the process did not exit after 1 s"),
        "{said}"
    );
    assert!(said.contains("the series is complete"), "{said}");
    assert!(!said.contains("did not finish"), "{said}");
    assert_eq!(out.hung_at_exit, ["p1-native"]);
    assert_eq!(out.exits, [(s("p1-native"), None)]);
    assert_eq!(load(&fx, &out, 0).points.len(), 4);
}

#[test]
fn the_run_record_names_the_drivers_that_hung_at_exit() {
    if !have(&["sh"]) {
        return;
    }
    let (fx, m) = hang_fixture(Runtime::Native, &hang_script(4, "sleep 300"), 40);
    let _ = m;
    let o = run(&fx.ctx, "H1", &RunOptions::default()).unwrap();
    assert_eq!(
        o.summary["hung_at_exit"],
        serde_json::json!(["p1-native"]),
        "{}",
        o.summary
    );
    let raw = fs::read_to_string(fx.hdir.join("run-S1.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["hung_at_exit"], serde_json::json!(["p1-native"]), "{v}");
    // The limit and the modes of the run: a parked capture reads them.
    assert_eq!(v["timeout_secs"], 40, "{v}");
    assert_eq!(v["timeout_override"], false, "{v}");
    assert!(v["modes"].is_array() && v["partial"].is_array(), "{v}");
    // A run with another limit says so: a parked capture never counts it.
    let o2 = run(
        &fx.ctx,
        "H1",
        &RunOptions {
            timeout_secs: Some(30),
            ..RunOptions::default()
        },
    )
    .unwrap();
    let first = o2.summary["series"][0].as_str().unwrap().to_owned();
    let raw = fs::read_to_string(fx.hdir.join(format!("run-{first}.json"))).unwrap();
    let v2: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v2["timeout_secs"], 30, "{v2}");
    assert_eq!(v2["timeout_override"], true, "{v2}");
    // A driver stopped at the finish line is not a failed process: the runtime still counts
    // as run.
    let ev = fx.ctx.ledger().unwrap().evidence().last().unwrap().clone();
    assert_eq!(ev.result["failed_processes"], 0, "{}", ev.result);
}

#[test]
fn a_stale_node_report_is_removed_before_the_run() {
    if !have(&["sh"]) {
        return;
    }
    let (fx, m) = hang_fixture(Runtime::Node, &hang_script(4, ""), 40);
    let stale = fx.hdir.join("logs/p1-native.node-report.json");
    fs::create_dir_all(stale.parent().unwrap()).unwrap();
    fs::write(&stale, "STALE-REPORT").unwrap();
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let _ = out;
    assert!(!stale.exists(), "the old report was left in place");
}

#[test]
fn a_driver_cut_before_its_last_checkpoint_keeps_the_did_not_finish_wording() {
    if !have(&["sh"]) {
        return;
    }
    let (fx, m) = hang_fixture(Runtime::Native, &hang_script(2, "sleep 300"), 3);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let said = said(&out);
    assert!(said.contains("did not finish in 3 s"), "{said}");
    assert!(!said.contains("rounds were written"), "{said}");
    assert!(said.contains("wrote 2 of 4 rounds"), "{said}");
    assert!(out.hung_at_exit.is_empty());
}

#[test]
fn the_grace_does_not_cut_a_capture_that_is_still_being_written() {
    if !have(&["sh"]) {
        return;
    }
    let tail = "d=$(dirname \"$DLA_HARNESS_OUT\")/capture; mkdir -p \"$d\"\nfor i in 1 2 3 4 5 6 7 8 9 10; do echo more >> \"$d/heap.bin\"; sleep 0.3; done";
    let (fx, m) = hang_fixture(Runtime::Native, &hang_script(4, tail), 40);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    assert_eq!(
        out.exits,
        [(s("p1-native"), Some(0))],
        "{:?}",
        out.limitations
    );
    assert!(!said(&out).contains("did not exit"), "{}", said(&out));
    assert!(out.hung_at_exit.is_empty());
}

#[test]
fn a_hung_driver_is_asked_for_a_stack_before_the_kill() {
    if !have(&["sh"]) {
        return;
    }
    // The shell runs its trap when the group's SIGQUIT has ended the foreground sleep.
    let tail = "trap 'echo STACK-MARK' QUIT\nwhile :; do sleep 1; done";
    let (fx, m) = hang_fixture(Runtime::Go, &hang_script(4, tail), 40);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let said = said(&out);
    assert!(said.contains("its stack is in"), "{said}");
    assert!(
        said.contains("the coverage process was not run"),
        "a hung driver costs no second grace: {said}"
    );
    let log = log_text(&fx, &out);
    // The workload's own lines and the runner's marker lines stay in order.
    let at = |needle: &str| {
        log.find(needle)
            .unwrap_or_else(|| panic!("{needle} in {log}"))
    };
    assert!(at("LINE-1") < at("LINE-2"), "{log}");
    assert!(
        at("LINE-2") < at("asking for a stack with SIGQUIT"),
        "{log}"
    );
    assert!(
        at("asking for a stack with SIGQUIT") < at("STACK-MARK"),
        "{log}"
    );
    assert!(
        at("STACK-MARK") < at("dla: stopped the process group"),
        "{log}"
    );
}

#[test]
fn a_native_runtime_is_not_signalled_and_the_limitation_says_why() {
    if !have(&["sh"]) {
        return;
    }
    let tail = "trap 'echo STACK-MARK' QUIT\nwhile :; do sleep 1; done";
    let (fx, m) = hang_fixture(Runtime::Native, &hang_script(4, tail), 40);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    assert!(
        said(&out).contains("no stack was asked: this runtime has no stack on signal"),
        "{}",
        said(&out)
    );
    assert!(!log_text(&fx, &out).contains("STACK-MARK"));
}

#[test]
fn a_process_that_exits_by_itself_after_the_signal_does_not_report_an_exit_code() {
    if !have(&["sh"]) {
        return;
    }
    let tail = "trap 'exit 2' QUIT\nwhile :; do sleep 1; done";
    let (fx, m) = hang_fixture(Runtime::Go, &hang_script(4, tail), 40);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    assert_eq!(out.exits, [(s("p1-native"), None)], "{:?}", out.limitations);
    assert!(!said(&out).contains("exited with code 2"), "{}", said(&out));
}

#[test]
fn a_point_that_times_out_says_whether_a_stack_was_asked() {
    if !have(&["sh"]) {
        return;
    }
    let fx = fixture("", &[], &[1]);
    let mut m = manifest(Runtime::Native, &["sh", "-c", "sleep 30"], vec![], 50);
    m.iterations = 2;
    m.timeout_secs = 2;
    write_manifest(&fx, &m);
    let said = match run_points(&fx.ctx, &m, &RunOptions::default()) {
        Ok(out) => out.limitations.join("\n"),
        Err(e) => format!("{} {} {}", e.message, e.missing, e.fix),
    };
    assert!(
        said.contains("no stack was asked: this runtime has no stack on signal"),
        "{said}"
    );
}

#[test]
fn the_python_agent_dumps_its_threads_on_sigquit_and_keeps_running() {
    if !have(&["python3"]) {
        return;
    }
    let fx = fixture("", &["python"], &[1]);
    let err = fx.hdir.join("stderr.txt");
    let mut child = Command::new("python3")
        .args(["-c", "import time\nwhile True: time.sleep(0.2)"])
        .env("PYTHONPATH", &fx.agent)
        .env("DLA_HARNESS_OUT", fx.hdir.join("dump.jsonl"))
        .env("DLA_PROJECT", &fx.work)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(&err).unwrap())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let _ = Command::new("kill")
        .args(["-s", "QUIT", &child.id().to_string()])
        .status();
    std::thread::sleep(std::time::Duration::from_millis(1000));
    let alive = child.try_wait().unwrap().is_none();
    let _ = child.kill();
    let _ = child.wait();
    let text = fs::read_to_string(&err).unwrap_or_default();
    assert!(alive, "the process went on after the dump: {text}");
    assert!(
        text.contains("Current thread") || text.contains("Thread 0x"),
        "{text}"
    );
}

#[test]
fn the_node_agent_writes_a_report_on_sigusr2_when_asked_for_a_file() {
    if !have(&["node"]) {
        return;
    }
    let fx = fixture("", &["node"], &[1]);
    let report = fx.hdir.join("report.json");
    let preload = fx.agent.join("dla-preload.cjs");
    let mut child = Command::new("node")
        .args(["-e", "setInterval(() => {}, 100)"])
        .env("NODE_OPTIONS", format!("--require {}", preload.display()))
        .env("DLA_HARNESS_OUT", fx.hdir.join("dump.jsonl"))
        .env("DLA_PROJECT", &fx.work)
        .env("DLA_STACK_FILE", &report)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let _ = Command::new("kill")
        .args(["-s", "USR2", &child.id().to_string()])
        .status();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let _ = child.kill();
    let _ = child.wait();
    let text = fs::read_to_string(&report).unwrap_or_default();
    assert!(
        text.contains("javascriptStack") || text.contains("libuv"),
        "{text}"
    );
}

// ---------------------------------------------------------------------------------------
// Python instance probes (`py-instance`): read from the live instances, nothing wired

/// A driver-mode Python harness over a `lib.py` made of `lib_src`, whose setup and unit bodies
/// are given, with one `py-instance` probe per `(class, attr)` of module `lib`. `env` is added to
/// the run environment. Returns the fixture, the run output and the series.
fn py_instance_run(
    lib_src: &str,
    setup: &str,
    unit: &str,
    probes: &[(&str, &str)],
    env: &[(&str, &str)],
) -> (Fx, RunOutput, SeriesFile) {
    let fx = fixture("", &["python"], &[1]);
    fs::write(fx.work.join("lib.py"), lib_src).unwrap();
    let tmpl = fs::read_to_string(fx.agent.join("dla_harness.py")).unwrap();
    let indent = |t: &str| t.replace('\n', "\n    ");
    let driver = tmpl
        .replace("@@DLA_STEP@@", "40")
        .replace("@@DLA_WARMUP@@", "1")
        .replace("@@DLA_ROUNDS@@", "8")
        .replace("@@DLA_REPEAT@@", "50")
        .replace(
            "raise NotImplementedError(\"DLA-HOOK setup has not been filled in\")",
            &indent(setup),
        )
        .replace(
            "raise NotImplementedError(\"DLA-HOOK unit has not been filled in\")",
            &indent(unit),
        );
    fs::create_dir_all(fx.hdir.join("driver")).unwrap();
    fs::write(fx.hdir.join("driver/dla_harness.py"), driver).unwrap();
    let sep = if cfg!(windows) { ";" } else { ":" };
    let mut envs = vec![(
        s("PYTHONPATH"),
        format!("{}{sep}{}", fx.agent.display(), fx.work.display()),
    )];
    envs.extend(env.iter().map(|(k, v)| (s(k), s(v))));
    let mut m = manifest(
        Runtime::Python,
        &[
            "python3",
            &fx.hdir.join("driver/dla_harness.py").to_string_lossy(),
        ],
        envs,
        40,
    );
    m.mode = HarnessMode::Driver;
    m.key_modes = vec![KeyMode::Fresh];
    m.agent = AgentKind::DriverPython;
    m.probes = probes
        .iter()
        .enumerate()
        .map(|(i, (class, attr))| ProbeSpec {
            id: format!("P{}", i + 1),
            finding: Some(FindingId::new(i as u32 + 1)),
            target: ProbeTarget::PyInstance {
                module: s("lib"),
                qualname: (*class).to_owned(),
                attr: (*attr).to_owned(),
            },
            site: Some(s("lib.py:3")),
        })
        .collect();
    write_manifest(&fx, &m);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let series = load(&fx, &out, 0);
    (fx, out, series)
}

/// The values of a column, one per point (`None` where the point has no value).
fn col_values(series: &SeriesFile, name: &str) -> Vec<Option<f64>> {
    let i = series.column_index(name).unwrap_or_else(|| {
        panic!(
            "no column {name}; have {:?}",
            series.columns.iter().map(|c| &c.name).collect::<Vec<_>>()
        )
    });
    series.values(i).to_vec()
}

/// A registry the library builds itself inside its entry path: the driver never holds it.
const REGISTRY_LIB: &str = r#"
class Registry:
    def __init__(self):
        self._items = {}
_STATE = {}
def add(key, bounded=False):
    reg = _STATE.get("r")
    if reg is None:
        reg = _STATE["r"] = Registry()
    reg._items[key] = key
    if bounded and len(reg._items) > 5:
        reg._items.pop(next(iter(reg._items)))
"#;

#[test]
fn python_instance_probe_grows_with_one_long_lived_instance_and_a_bounded_one_is_flat() {
    if !have(&["python3"]) {
        return;
    }
    let (_fx, _out, grow) = py_instance_run(
        REGISTRY_LIB,
        "import lib",
        "import lib\nlib.add(key)",
        &[("Registry", "_items")],
        &[],
    );
    let probe = "probe:lib.Registry._items";
    assert!(passes(&grow, probe), "{:?}", col_values(&grow, probe));
    // One instance, made by library code the driver never held; the largest equals the sum.
    assert!(
        col_values(&grow, &format!("{probe}.instances"))
            .iter()
            .flatten()
            .all(|v| *v == 1.0)
    );
    assert_eq!(
        col_values(&grow, probe),
        col_values(&grow, &format!("{probe}.max"))
    );
    assert!(grow.column_index(&format!("{probe}.size")).is_none());
    // The bounded control reads a column that stays flat.
    let (_fx2, _out2, flat) = py_instance_run(
        REGISTRY_LIB,
        "import lib",
        "import lib\nlib.add(key, True)",
        &[("Registry", "_items")],
        &[],
    );
    let v: Vec<f64> = col_values(&flat, probe).into_iter().flatten().collect();
    assert_eq!(v.len(), 9, "{v:?}");
    assert!(v.iter().all(|x| *x == 5.0), "{v:?}");
    assert!(!passes(&flat, probe));
}

#[test]
fn python_instance_probe_counts_live_instances_only_and_names_the_growth_by_instance_count() {
    if !have(&["python3"]) {
        return;
    }
    // Each unit builds and drops a Server (it refers to itself, so only a collection frees it);
    // the library keeps exactly one.
    let lib = r#"
class Server:
    def __init__(self):
        self._conns = []
        self.me = self
_KEPT = []
_ALL = []
def churn(key):
    if not _KEPT:
        _KEPT.append(Server())
    s = Server()
    s._conns.append(key)
def grow(key):
    s = Server()
    s._conns.extend([1, 2, 3])
    _ALL.append(s)
"#;
    let (_fx, _out, series) = py_instance_run(
        lib,
        "import lib",
        "import lib\nlib.churn(key)",
        &[("Server", "_conns")],
        &[],
    );
    let inst = col_values(&series, "probe:lib.Server._conns.instances");
    assert!(
        inst.iter().flatten().all(|v| *v == 1.0),
        "dead instances were counted: {inst:?}"
    );
    // The instance count itself is the growth: the sum and `.instances` grow, the largest is flat.
    let (_fx2, _out2, g) = py_instance_run(
        lib,
        "import lib",
        "import lib\nlib.grow(key)",
        &[("Server", "_conns")],
        &[],
    );
    let base = "probe:lib.Server._conns";
    assert!(passes(&g, base) && passes(&g, &format!("{base}.instances")));
    let max: Vec<f64> = col_values(&g, &format!("{base}.max"))
        .into_iter()
        .flatten()
        .collect();
    assert!(max.iter().all(|v| *v == 3.0), "{max:?}");
}

#[test]
fn python_instance_probe_never_runs_project_code_and_reads_slots_subclasses_and_mangled_names() {
    if !have(&["python3"]) {
        return;
    }
    let lib = r#"
import os
class Registry:
    def __init__(self):
        self._items = {}
        self.__hidden = []
class Sub(Registry):
    pass
class Slotted:
    __slots__ = ("bag",)
    def __init__(self):
        self.bag = []
class Prop:
    calls = 0
    def __init__(self):
        self._v = {}
    @property
    def items(self):
        Prop.calls += 1
        return self._v
    def __getattr__(self, name):
        Prop.calls += 100
        raise AttributeError(name)
_KEEP = [Registry(), Sub(), Slotted(), Prop()]
def step(key):
    _KEEP[0]._items[key] = 1
    _KEEP[1]._items[key] = 1
    _KEEP[1]._Registry__hidden.append(key)
    _KEEP[2].bag.append(key)
    with open("calls.txt", "w") as fh:
        fh.write(str(Prop.calls))
"#;
    let (fx, _out, series) = py_instance_run(
        lib,
        "import lib",
        "import lib\nlib.step(key)",
        &[
            ("Registry", "_items"),
            ("Registry", "__hidden"),
            ("Slotted", "bag"),
            ("Prop", "items"),
        ],
        &[],
    );
    assert_eq!(
        fs::read_to_string(fx.work.join("calls.txt")).unwrap(),
        "0",
        "a probe ran a property or __getattr__"
    );
    let last = |n: &str| col_values(&series, n).into_iter().flatten().last().unwrap();
    // The class and its subclass are both read: two instances, one key each per unit.
    assert_eq!(last("probe:lib.Registry._items.instances"), 2.0);
    assert_eq!(last("probe:lib.Registry.__hidden.instances"), 2.0);
    assert!(last("probe:lib.Registry.__hidden") > 0.0);
    assert!(last("probe:lib.Slotted.bag") > 0.0);
    // A property is said, not read.
    assert!(series.column_index("probe:lib.Prop.items").is_none());
    assert!(
        series.limitations.iter().any(|l| l
            .starts_with("probe lib.Prop.items: could not read the field: the name is a property")),
        "{:?}",
        series.limitations
    );
}

#[test]
fn python_instance_probe_writes_no_value_for_a_read_cut_short() {
    if !have(&["python3"]) {
        return;
    }
    let lib = r#"
class Item:
    def __init__(self):
        self._v = []
_ALL = [Item() for _ in range(60000)]
def touch(key):
    _ALL[0]._v.append(key)
"#;
    let (_fx, _out, series) = py_instance_run(
        lib,
        "import lib",
        "import lib\nlib.touch(key)",
        &[("Item", "_v")],
        &[("DLA_INSTANCE_SECS", "0.0001")],
    );
    // A partial sum is the oldest instances and would read flat: no value at any point.
    assert!(
        series.column_index("probe:lib.Item._v").is_none(),
        "a partial sum was written"
    );
    assert!(
        series
            .limitations
            .iter()
            .any(|l| l.contains("instance read stopped") && l.contains("no sum is written")),
        "{:?}",
        series.limitations
    );
}

#[test]
fn python_instance_probe_says_when_an_instance_holds_a_value_it_cannot_size() {
    if !have(&["python3"]) {
        return;
    }
    let lib = r#"
class Bag:
    def __len__(self):
        return 7
class Holder:
    def __init__(self, v):
        self._items = v
_KEEP = [Holder({}), Holder(Bag())]
def step(key):
    _KEEP[0]._items[key] = 1
"#;
    let (_fx, _out, series) = py_instance_run(
        lib,
        "import lib",
        "import lib\nlib.step(key)",
        &[("Holder", "_items")],
        &[],
    );
    assert!(series.column_index("probe:lib.Holder._items").is_some());
    assert!(
        series.limitations.iter().any(|l| l.starts_with(
            "probe lib.Holder._items: partial read: some instances hold a value that is not a built-in container"
        )),
        "{:?}",
        series.limitations
    );
}

#[test]
fn python_instance_probe_says_frozen_instances_and_writes_no_short_sum() {
    if !have(&["python3"]) {
        return;
    }
    let lib = r#"
import gc
class Reg:
    def __init__(self):
        self._v = []
_ALL = []
_N = [0]
def unit(key):
    _N[0] += 1
    r = Reg()
    r._v.append(key)
    _ALL.append(r)
    if _N[0] == 45:
        gc.freeze()
"#;
    let (_fx, _out, series) = py_instance_run(
        lib,
        "import lib",
        "import lib\nlib.unit(key)",
        &[("Reg", "_v")],
        &[],
    );
    assert!(
        series
            .limitations
            .iter()
            .any(|l| l.contains("objects are frozen (gc.freeze)")),
        "{:?}",
        series.limitations
    );
    // Before the freeze the sum is read; after it instances are hidden, so no sum is written.
    let v = col_values(&series, "probe:lib.Reg._v");
    assert!(
        v[0].is_some() && v.iter().skip(2).all(Option::is_none),
        "{v:?}"
    );
    assert!(
        series
            .limitations
            .iter()
            .any(|l| l.contains("probe lib.Reg._v:") && l.contains("no sum is written")),
        "{:?}",
        series.limitations
    );
}

/// A driver-mode Python harness like `py_instance_run`, with one `py-attr` probe per dotted
/// `qualname` of module `lib`.
fn py_attr_run(lib_src: &str, unit: &str, qualnames: &[&str]) -> (Fx, RunOutput, SeriesFile) {
    let fx = fixture("", &["python"], &[1]);
    fs::write(fx.work.join("lib.py"), lib_src).unwrap();
    let tmpl = fs::read_to_string(fx.agent.join("dla_harness.py")).unwrap();
    let indent = |t: &str| t.replace('\n', "\n    ");
    let driver = tmpl
        .replace("@@DLA_STEP@@", "40")
        .replace("@@DLA_WARMUP@@", "1")
        .replace("@@DLA_ROUNDS@@", "8")
        .replace("@@DLA_REPEAT@@", "50")
        .replace(
            "raise NotImplementedError(\"DLA-HOOK setup has not been filled in\")",
            "import lib",
        )
        .replace(
            "raise NotImplementedError(\"DLA-HOOK unit has not been filled in\")",
            &indent(unit),
        );
    fs::create_dir_all(fx.hdir.join("driver")).unwrap();
    fs::write(fx.hdir.join("driver/dla_harness.py"), driver).unwrap();
    let sep = if cfg!(windows) { ";" } else { ":" };
    let envs = vec![(
        s("PYTHONPATH"),
        format!("{}{sep}{}", fx.agent.display(), fx.work.display()),
    )];
    let mut m = manifest(
        Runtime::Python,
        &[
            "python3",
            &fx.hdir.join("driver/dla_harness.py").to_string_lossy(),
        ],
        envs,
        40,
    );
    m.mode = HarnessMode::Driver;
    m.key_modes = vec![KeyMode::Fresh];
    m.agent = AgentKind::DriverPython;
    m.probes = qualnames
        .iter()
        .enumerate()
        .map(|(i, q)| attr_probe(&format!("P{}", i + 1), "lib", q))
        .collect();
    write_manifest(&fx, &m);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let series = load(&fx, &out, 0);
    (fx, out, series)
}

#[test]
fn python_attr_probe_reads_a_field_a_base_class_moved_to_the_instances() {
    if !have(&["python3"]) {
        return;
    }
    // `Item.rows` is annotated in the class body, but the base class removes it from the class
    // dictionary and every instance holds its own: a class read finds nothing, the instances do.
    // `Shared.table` is a class value and is read through the class. The base class asks the class
    // for its own annotations (`cls.__annotations__`): from Python 3.14 the class dictionary holds
    // only a function that makes them, so a dictionary lookup finds none and would remove nothing.
    let lib = r#"
class Model:
    def __init_subclass__(cls):
        for name in list(cls.__annotations__):
            if name in cls.__dict__:
                delattr(cls, name)
    def __init__(self):
        self.rows = {}
class Item(Model):
    rows: dict = {}
class Shared:
    table = {}
_KEPT = []
def unit(key):
    if not _KEPT:
        _KEPT.append(Item())
    _KEPT[0].rows[key] = key
    Shared.table[key] = key
"#;
    let (_fx, _out, series) = py_attr_run(
        lib,
        "import lib\nlib.unit(key)",
        &["Item.rows", "Shared.table"],
    );
    let rows = "probe:lib.Item.rows";
    let v: Vec<f64> = col_values(&series, rows).into_iter().flatten().collect();
    assert_eq!(v.len(), 9, "every point reads the instance: {v:?}");
    assert!(v.windows(2).all(|w| w[1] > w[0]), "{v:?}");
    assert!(
        col_values(&series, &format!("{rows}.instances"))
            .iter()
            .flatten()
            .all(|n| *n == 1.0)
    );
    assert!(
        !series
            .limitations
            .iter()
            .any(|l| l.contains("attribute path failed")),
        "{:?}",
        series.limitations
    );
    // The class value is read through the class: no instance column, and it grows too.
    assert!(
        series
            .column_index("probe:lib.Shared.table.instances")
            .is_none()
    );
    assert!(passes(&series, "probe:lib.Shared.table"));
}

#[test]
fn python_freeze_before_any_instance_existed_hides_nothing() {
    if !have(&["python3"]) {
        return;
    }
    // The driver freezes everything in its setup, before the library has made any instance. The
    // instances the units make afterwards are not among the frozen objects: every point reads a sum.
    let lib = r#"
class Reg:
    def __init__(self):
        self._v = []
_ALL = []
def unit(key):
    if not _ALL:
        _ALL.append(Reg())
    _ALL[0]._v.append(key)
"#;
    let (_fx, _out, series) = py_instance_run(
        lib,
        "import gc, lib\ngc.freeze()",
        "import lib\nlib.unit(key)",
        &[("Reg", "_v")],
        &[],
    );
    let v = col_values(&series, "probe:lib.Reg._v");
    assert_eq!(v.len(), 9, "{v:?}");
    assert!(v.iter().all(Option::is_some), "{v:?}");
    assert!(
        !series
            .limitations
            .iter()
            .any(|l| l.contains("objects are frozen (gc.freeze)") || l.contains("partial read")),
        "{:?}",
        series.limitations
    );
    assert!(passes(&series, "probe:lib.Reg._v"), "{v:?}");
}

#[test]
fn python_instance_probe_of_a_late_instance_is_not_listed_as_unwired() {
    if !have(&["python3"]) {
        return;
    }
    let lib = r#"
class Reg:
    def __init__(self):
        self._v = []
_ALL = []
_N = [0]
def unit(key):
    _N[0] += 1
    if _N[0] == 50:
        _ALL.append(Reg())
    if _ALL:
        _ALL[0]._v.append(key)
"#;
    let (_fx, out, series) = py_instance_run(
        lib,
        "import lib",
        "import lib\nlib.unit(key)",
        &[("Reg", "_v")],
        &[],
    );
    // The first checkpoint found no instance, later ones read one.
    let v = col_values(&series, "probe:lib.Reg._v");
    assert!(v[0].is_none() && v.last().unwrap().is_some(), "{v:?}");
    assert!(
        series
            .limitations
            .iter()
            .any(|l| l.starts_with("probe lib.Reg._v: no live instance of lib.Reg")),
        "{:?}",
        series.limitations
    );
    let cols: Vec<String> = series.columns.iter().map(|c| c.name.clone()).collect();
    assert!(dla_workload::harness::run::unwired_probes(&series.limitations, &cols).is_empty());
    let _ = out;
    // An instance that never exists is listed, with the python remedy.
    let (_fx2, _out2, never) = py_instance_run(
        "class Reg:\n    def __init__(self):\n        self._v = []\ndef unit(key):\n    pass\n",
        "import lib",
        "import lib\nlib.unit(key)",
        &[("Reg", "_v")],
        &[],
    );
    let cols: Vec<String> = never.columns.iter().map(|c| c.name.clone()).collect();
    let listed = dla_workload::harness::run::unwired_probes(&never.limitations, &cols);
    assert_eq!(
        listed,
        [("lib.Reg._v".to_owned(), "Reg".to_owned(), true)],
        "{:?}",
        never.limitations
    );
}

#[test]
fn python_agent_says_a_probe_kind_it_does_not_know_instead_of_skipping_it_silently() {
    if !have(&["python3"]) {
        return;
    }
    let fx = fixture("", &["python"], &[1]);
    let probes = fx.hdir.join("probes.json");
    fs::write(
        &probes,
        r#"{"probes":[{"id":"P1","target":{"kind":"py-future-kind","module":"lib"}}]}"#,
    )
    .unwrap();
    let out = fx.hdir.join("agent-out.jsonl");
    let status = Command::new("python3")
        .args([
            "-c",
            "import sitecustomize as dla; dla.checkpoint(1, last=True)",
        ])
        .env("PYTHONPATH", &fx.agent)
        .env("DLA_HARNESS_OUT", &out)
        .env("DLA_HARNESS_PROBES", &probes)
        .status()
        .unwrap();
    assert!(status.success());
    let text = fs::read_to_string(&out).unwrap();
    let rec: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    let said = rec["limitations"].to_string();
    assert!(
        said.contains("unknown probe kind") && said.contains("py-future-kind"),
        "{said}"
    );
}

// A series the agent ends on purpose, and the time limit of a capture run

/// `normal` ordinary checkpoint rows, then one row that carries `series_end` (round `normal + 1`
/// of 4 planned), then `tail`.
fn stop_script(normal: u32, tail: &str) -> String {
    format!(
        "echo LINE-1\nfor i in $(seq 1 {normal}); do printf '{{\"dla_harness\":1,\"runtime\":\"RT\",\"phase\":\"checkpoint\",\"pid\":%s,\"x\":%s,\"t_ms\":%s}}\\n' $$ $((i*10)) $((i*5)) >> \"$DLA_HARNESS_OUT\"; done\nprintf '{{\"dla_harness\":1,\"runtime\":\"RT\",\"phase\":\"checkpoint\",\"pid\":%s,\"x\":%s,\"t_ms\":%s,\"last\":true,\"series_end\":{{\"why\":\"deadline\",\"round\":{},\"planned\":4,\"left_secs\":20.0,\"need_secs\":45.0}}}}\\n' $$ {} 99 >> \"$DLA_HARNESS_OUT\"\necho LINE-2\n{tail}",
        normal + 1,
        (normal + 1) * 10
    )
}

#[test]
fn a_series_stopped_on_purpose_is_not_worded_as_a_cut() {
    if !have(&["sh"]) {
        return;
    }
    let (fx, m) = hang_fixture(Runtime::Native, &stop_script(2, ""), 40);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let said = said(&out);
    assert!(
        said.contains("stopped its series at round 3 of 4 on purpose"),
        "{said}"
    );
    assert!(said.contains("The record was taken at round 3"), "{said}");
    assert!(!said.contains("wrote 3 of 4"), "{said}");
    assert!(!said.contains("did not finish"), "{said}");
    assert_eq!(out.stopped_early, ["p1-native"]);
    assert_eq!(out.points, 3);
    // The summary says it in its own line and never calls the series cut.
    let o = run(&fx.ctx, "H1", &RunOptions::default()).unwrap();
    let attention = o.summary["_attention"].to_string();
    assert!(attention.contains("SERIES STOPPED EARLY"), "{attention}");
    assert!(!attention.contains("PROCESS CUT"), "{attention}");
    assert!(!attention.contains("the process was cut"), "{attention}");
    assert_eq!(o.summary["stopped_early"], serde_json::json!(["p1-native"]));
}

#[test]
fn a_deadline_stop_composes_with_the_finish_line() {
    if !have(&["sh"]) {
        return;
    }
    // Three rows of four planned, the last with the stop; the process then hangs. The finish line
    // counts the stop row as the last planned one: the grace of 1 s ends it, not the timeout.
    let (fx, m) = hang_fixture(Runtime::Native, &stop_script(2, "sleep 300"), 60);
    let t = std::time::Instant::now();
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    assert!(
        t.elapsed().as_secs() < 25,
        "stopped by the grace, not the timeout: {:?}",
        t.elapsed()
    );
    let said = said(&out);
    assert!(
        said.contains(
            "stopped its series at round 3 of 4 on purpose and the process did not exit after 1 s"
        ),
        "{said}"
    );
    assert!(!said.contains("all 4 rounds"), "{said}");
    assert_eq!(out.stopped_early, ["p1-native"]);
}

fn python_capture_fixture(script: &str, timeout: u64) -> (Fx, HarnessManifest) {
    let (fx, mut m) = hang_fixture(Runtime::Python, script, timeout);
    m.timeout_secs = timeout;
    write_manifest(&fx, &m);
    (fx, m)
}

#[test]
fn a_whole_retention_file_of_a_killed_process_is_listed_and_a_torn_one_is_not() {
    if !have(&["sh"]) {
        return;
    }
    let tail = "d=\"$DLA_CAPTURE_DIR/$$\"; mkdir -p \"$d\"\nprintf '{\"dla_pyretain\":1,\"sites\":[],\"walk\":{\"kept\":0},\"limitations\":[]}\\n' > \"$d/py-1.retain.json\"\nprintf '{\"dla_pyretain\":1,\"sites\":[{\"si' > \"$d/py-2.retain.json\"\nsleep 300";
    let (fx, m) = python_capture_fixture(&hang_script(2, tail), 3);
    let opts = RunOptions {
        capture: "heap".parse().unwrap(),
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    let said = said(&out);
    let listed: Vec<&str> = out.captures.iter().map(|c| c.path.as_str()).collect();
    assert!(
        listed.iter().any(|p| p.ends_with("py-1.retain.json")),
        "{listed:?} {said}"
    );
    assert!(
        !listed.iter().any(|p| p.ends_with("py-2.retain.json")),
        "a torn file is not listed: {listed:?}"
    );
    let first = out
        .captures
        .iter()
        .find(|c| c.path.ends_with("py-1.retain.json"))
        .unwrap();
    assert!(
        first
            .role
            .as_deref()
            .is_some_and(|r| r.contains("its round record was lost to the kill")),
        "{first:?}"
    );
    assert!(
        said.contains(
            "py-1.retain.json was written whole before the kill; its round record was lost"
        ),
        "{said}"
    );
    assert!(
        said.contains("not listed because the agent did not confirm them")
            && said.contains("py-2.retain.json"),
        "{said}"
    );
    assert!(
        !said.contains("--capture heap: no file was written"),
        "{said}"
    );
}

#[test]
fn kill_time_and_time_limit_follow_the_final_timeout() {
    if !have(&["sh"]) {
        return;
    }
    // The fake agent prints what the runner told it.
    let tail = "echo \"SEEN kill=$DLA_KILL_AT limit=$DLA_TIME_LIMIT_SECS rounds=$DLA_ROUNDS\"";
    let (fx, m) = python_capture_fixture(&hang_script(4, tail), 300);
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let opts = RunOptions {
        capture: "heap,alloc".parse().unwrap(),
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    let seen = log_text(&fx, &out);
    let line = seen.lines().find(|l| l.contains("SEEN kill=")).unwrap();
    let kill: f64 = line
        .split("kill=")
        .nth(1)
        .and_then(|r| r.split(' ').next())
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("{line}"));
    assert!(
        kill >= before + 299.0 && kill <= before + 310.0,
        "the kill time is spawn plus the timeout: {kill} vs {before}"
    );
    // heap 60 + two profiles 24 + 15 = 99 kept back.
    assert!(line.contains("limit=201 "), "{line}");
    // The tool never cuts the rounds: the manifest's three stay.
    assert!(line.contains("rounds=3"), "{line}");
    assert!(
        said(&out).contains("capture reserve: this capture run has 300 s; 99 s are kept back"),
        "{}",
        said(&out)
    );
    // A run without a capture gets no kill time and the whole timeout.
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let line = log_text(&fx, &out);
    let line = line.lines().find(|l| l.contains("SEEN kill=")).unwrap();
    assert!(line.contains("kill= limit=300 rounds=3"), "{line}");
}

/// A .NET command-mode workload that is a shell script: it logs what it was told (the capture
/// kinds and `DLA_CAPTURE_AT_MS`) and writes an exit record whose in-run end time is 400 + n ms
/// in a calibration run and 900 ms in the others.
fn dotnet_calibration_fixture(fail_calibration: bool) -> (Fx, HarnessManifest, PathBuf) {
    let fx = fixture("", &[], &[1]);
    let log = fx.hdir.join("seen.txt");
    let script = format!(
        r#"n=$1
case "$2" in
  *-cal)
    echo "cal n=$n label=$2" >> "{log}"
    if [ -n "$FAIL_CAL" ]; then exit 3; fi
    end=$((400 + n)) ;;
  *)
    echo "run n=$n label=$2 capture=${{DLA_CAPTURE:-none}} at=${{DLA_CAPTURE_AT_MS:-none}}" >> "{log}"
    end=900 ;;
esac
printf '{{"dla_harness":1,"phase":"exit","pid":%s,"runtime":"dotnet","x":%s,"t_ms":%s,"argv":["p.sh","%s"],"values":{{"dotnet.heap_used":1000}},"in_run":{{"end_ms":%s,"samples":3}}}}\n' $$ "$n" "$end" "$n" "$end" >> "$DLA_HARNESS_OUT"
"#,
        log = log.display()
    );
    fs::write(fx.work.join("p.sh"), script).unwrap();
    let env = if fail_calibration {
        vec![(s("FAIL_CAL"), s("1"))]
    } else {
        vec![]
    };
    let mut m = manifest(Runtime::Dotnet, &["sh", "p.sh", "{n}", "{label}"], env, 10);
    m.iterations = 8;
    write_manifest(&fx, &m);
    (fx, m, log)
}

fn heap_only() -> dla_workload::harness::capture::CaptureSet {
    dla_workload::harness::capture::CaptureSet {
        heap: true,
        ..Default::default()
    }
}

#[test]
fn a_dotnet_heap_point_runs_a_calibration_and_takes_its_dump_at_half_of_that_run() {
    if !have(&["sh"]) {
        return;
    }
    let (fx, m, log) = dotnet_calibration_fixture(false);
    let opts = RunOptions {
        capture: heap_only(),
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    let seen = fs::read_to_string(&log).unwrap();
    // Nine points; the heavy ones (1, 4, 6, 9) have a calibration run before their capture run.
    for k in [1u64, 4, 6, 9] {
        let n = k * 10;
        let cal = seen
            .find(&format!("cal n={n} label=p{k}-native-cal"))
            .unwrap_or_else(|| {
                panic!("no calibration of point {k}: {seen}");
            });
        let at = (400 + n) / 2;
        let run = seen
            .find(&format!(
                "run n={n} label=p{k}-native capture=heap at={at}\n"
            ))
            .unwrap_or_else(|| panic!("no capture run of point {k} at {at}: {seen}"));
        assert!(cal < run, "the calibration comes first: {seen}");
    }
    // The other points run once, with no capture and no time.
    assert_eq!(seen.matches("cal n=").count(), 4, "{seen}");
    assert_eq!(seen.matches("run n=").count(), 9, "{seen}");
    assert!(
        seen.contains("run n=20 label=p2-native capture=none at=none\n"),
        "{seen}"
    );
    // The calibration is never a point of the series.
    let series = load(&fx, &out, 0);
    let xs: Vec<f64> = series.points.iter().map(|p| p.x).collect();
    assert_eq!(xs, (1..=9).map(|k| k as f64 * 10.0).collect::<Vec<_>>());
    assert!(
        said(&out).contains("the in-run heap dump was set for 205 ms, 50% of the 410 ms"),
        "{}",
        said(&out)
    );
}

#[test]
fn a_failed_calibration_leaves_the_schedule_to_the_agent_and_says_so() {
    if !have(&["sh"]) {
        return;
    }
    let (fx, m, log) = dotnet_calibration_fixture(true);
    let opts = RunOptions {
        capture: heap_only(),
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    let seen = fs::read_to_string(&log).unwrap();
    assert!(
        seen.contains("run n=10 label=p1-native capture=heap at=none\n"),
        "{seen}"
    );
    assert!(!seen.contains("at=1"), "no time was set: {seen}");
    let series = load(&fx, &out, 0);
    assert_eq!(series.points.len(), 9);
    let said = said(&out);
    assert!(
        said.contains("p1-native: the calibration run failed (p1-native-cal exited with code 3"),
        "{said}"
    );
}

#[test]
fn a_dotnet_series_without_a_heap_capture_runs_no_calibration() {
    if !have(&["sh"]) {
        return;
    }
    let (fx, m, log) = dotnet_calibration_fixture(false);
    let out = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let seen = fs::read_to_string(&log).unwrap();
    assert_eq!(seen.lines().count(), 9, "{seen}");
    assert!(!seen.contains("cal n="), "{seen}");
    assert!(!said(&out).contains("calibration"), "{}", said(&out));
}

/// A .NET command-mode workload that is a shell script, for the series whose first heavy point is
/// too short for a dump while `Main` runs. `Main` starts at 10 ms with 300000 bytes allocated and
/// allocates 50000 + 1000 * n bytes in `MAINSPAN` ms; the exit-time allocation after `Main` adds 20000.
/// A process with `DLA_CAPTURE_STOP_AFTER_DUMP` (a dump-only process) writes a heap note: its dump
/// froze while `Main` ran when `n >= LAND_N` (a request time in the note), else after `Main`
/// returned (`after_main`). A measured run with the heap capture (`DLA_CAPTURE` names heap) writes
/// the same note, landed unless its bytes target is over `LATE_ALLOC`. `FAIL_DUMP_N` makes the dump
/// process at that n exit with code 3. Every run logs what it was told.
fn dotnet_short_fixture(extra_env: Vec<(String, String)>) -> (Fx, HarnessManifest, PathBuf) {
    let fx = fixture("", &[], &[1]);
    let log = fx.hdir.join("seen.txt");
    let script = r#"n=$1
label=$2
case "$label" in
  *-cal) kind=cal ;;
  *-dump-native) kind=dump ;;
  *) kind=run ;;
esac
main_start=300000
main_bytes=$((50000 + 1000 * n))
total=$((main_start + main_bytes + 20000))
end=$((10 + MAINSPAN))
echo "$kind n=$n label=$label capture=${DLA_CAPTURE:-none} at_ms=${DLA_CAPTURE_MAIN_MS:-none} main_alloc=${DLA_CAPTURE_MAIN_ALLOC:-none} cal_main=${DLA_CAPTURE_CAL_MAIN_ALLOC:-none} scale=${DLA_CAPTURE_DUMP_SCALE:-none} stop=${DLA_CAPTURE_STOP_AFTER_DUMP:-none}" >> "$LOG"
notes=""
heap=0
case ",${DLA_CAPTURE:-}," in *,heap,*) heap=1 ;; esac
if [ "$heap" = 1 ]; then
  mkdir -p "$DLA_CAPTURE_DIR/$$"
  echo '{}' > "$DLA_CAPTURE_DIR/$$/dotnet-1.heap.json"
  frozen=$((main_start + ${DLA_CAPTURE_MAIN_ALLOC:-0} + 5000))
  landed=1
  if [ "$kind" = dump ] && [ "$n" -lt "$LAND_N" ]; then landed=0; fi
  if [ "$kind" = run ] && [ "${DLA_CAPTURE_MAIN_ALLOC:-0}" -gt "${LATE_ALLOC:-999999999}" ]; then landed=0; fi
  if [ "$kind" = dump ] && [ "${DLA_CAPTURE_MAIN_ALLOC:-0}" -gt "${LATE_DUMP_ALLOC:-999999999}" ]; then landed=0; fi
  if [ "$kind" = dump ] && [ "$n" = "${FAIL_DUMP_N:-0}" ]; then exit 3; fi
  if [ "$kind" = dump ] && [ -n "$SLOW_DUMP" ] && [ "$n" -lt "$LAND_N" ]; then sleep "$SLOW_DUMP"; fi
  if [ "$kind" = dump ] && [ "$n" = "${NODUMP_N:-0}" ]; then
    notes=',"captures":[{"kind":"heap","error":"the dump could not be written"}]'
  elif [ "$landed" = 1 ]; then
    notes=',"captures":[{"kind":"heap","file":"dotnet-1.heap.json","role":"heap graph, taken in the run at 30 ms","bytes":2,"ms":5,"alloc_frozen":'$frozen',"main_start_bytes":'$main_start',"cal_main_bytes":'${DLA_CAPTURE_CAL_MAIN_ALLOC:-0}',"requested_ms":30.0,"froze_at_ms":36.0,"dump_scale":'${DLA_CAPTURE_DUMP_SCALE:-0}',"dump_only":'$([ -n "$DLA_CAPTURE_STOP_AFTER_DUMP" ] && echo true || echo false)'}]'
  else
    notes=',"captures":[{"kind":"heap","file":"dotnet-1.heap.json","role":"heap graph, requested in the run at 31 ms but frozen after Main returned (an exit dump)","bytes":2,"ms":5,"after_main":true,"alloc_frozen":'$total',"main_start_bytes":'$main_start',"cal_main_bytes":'${DLA_CAPTURE_CAL_MAIN_ALLOC:-0}'}]'
  fi
fi
if [ -n "$DLA_CAPTURE_STOP_AFTER_DUMP" ]; then end=40; fi
printf '{"dla_harness":1,"phase":"exit","pid":%s,"runtime":"dotnet","x":%s,"t_ms":%s,"argv":["p.sh","%s"],"values":{"dotnet.heap_used":1000,"dotnet.allocated_bytes":%s},"main_start_ms":10,"main_start_bytes":%s,"in_run":{"end_ms":%s,"samples":3}%s}\n' $$ "$n" "$end" "$n" "$total" "$main_start" "$end" "$notes" >> "$DLA_HARNESS_OUT"
"#;
    fs::write(fx.work.join("p.sh"), script).unwrap();
    let mut env = vec![
        (s("LOG"), log.display().to_string()),
        (s("LAND_N"), s("30")),
        (s("MAINSPAN"), s("40")),
    ];
    env.extend(extra_env);
    let mut m = manifest(Runtime::Dotnet, &["sh", "p.sh", "{n}", "{label}"], env, 10);
    m.iterations = 8;
    write_manifest(&fx, &m);
    (fx, m, log)
}

fn heap_files(out: &RunOutput) -> Vec<&dla_core::harness::CaptureFile> {
    let mut v: Vec<_> = out
        .captures
        .iter()
        .filter(|c| c.kind == dla_core::harness::CaptureKind::Heap)
        .collect();
    v.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap());
    v
}

#[test]
fn a_series_whose_first_heavy_point_is_too_short_takes_its_dumps_in_dump_only_processes_at_m_times_n()
 {
    if !have(&["sh"]) {
        return;
    }
    let (fx, m, log) = dotnet_short_fixture(vec![]);
    // The plain series first: the measured series of the capture run must be the same one.
    let plain = run_points(&fx.ctx, &m, &RunOptions::default()).unwrap();
    let plain_x: Vec<f64> = load(&fx, &plain, 0).points.iter().map(|p| p.x).collect();
    fs::remove_file(&log).unwrap();
    let opts = RunOptions {
        capture: heap_only(),
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    let seen = fs::read_to_string(&log).unwrap();
    // The measured series: nine points at n = step * k, one process each, no heap dump asked of them.
    let series = load(&fx, &out, 0);
    let xs: Vec<f64> = series.points.iter().map(|p| p.x).collect();
    assert_eq!(xs, plain_x);
    // The same series in everything but the measured values: warm-up, point count and the
    // runtime's own columns (the `os.*` columns depend on what the sampler caught).
    let (plain_series, capture_series) = (load(&fx, &plain, 0), series);
    assert_eq!(plain_series.points.len(), capture_series.points.len());
    assert_eq!(plain_series.warmup, capture_series.warmup);
    let dotnet_columns = |s: &dla_core::series::SeriesFile| -> Vec<String> {
        s.columns
            .iter()
            .filter(|c| c.name.starts_with("dotnet."))
            .map(|c| c.name.clone())
            .collect()
    };
    assert_eq!(
        dotnet_columns(&plain_series),
        dotnet_columns(&capture_series)
    );
    assert_eq!(xs, (1..=9).map(|k| k as f64 * 10.0).collect::<Vec<_>>());
    assert_eq!(
        out.processes, 9,
        "dump-only processes are not measured processes: {seen}"
    );
    assert_eq!(out.exits.len(), 9, "{:?}", out.exits);
    assert!(
        out.exits.iter().all(|(l, _)| !l.contains("dump")),
        "{:?}",
        out.exits
    );
    for k in [1u64, 4, 6, 9] {
        let n = k * 10;
        // Main ran 40 ms: half of its bytes is half of 50000 + 1000 n, and the time is 20 ms.
        let want = format!(
            "run n={n} label=p{k}-native capture=none at_ms=20 main_alloc={} cal_main={} scale=none stop=none\n",
            (70_000 + 1000 * n) / 2,
            70_000 + 1000 * n
        );
        assert!(seen.contains(&want), "p{k}: {seen}");
    }
    // The first heavy point: m = 2 (n = 20) froze after Main, m = 3 (n = 30) landed; the same m after it.
    // The bytes target is an affine fit of Main's bytes against n (50000 + 1000 n exactly).
    for (label, n, m) in [
        ("p1", 20u64, 2),
        ("p1", 30, 3),
        ("p4", 120, 3),
        ("p6", 180, 3),
        ("p9", 270, 3),
    ] {
        let want = format!(
            "dump n={n} label={label}-dump-native capture=heap at_ms=1 main_alloc={} cal_main={} scale={m} stop=1\n",
            (70_000 + 1000 * n) / 2,
            70_000 + 1000 * n
        );
        let want = want.replace(
            "at_ms=1 ",
            &format!("at_ms={} ", seen_at_ms(&seen, &label.replace('p', ""), n)),
        );
        assert!(seen.contains(&want), "{label} n={n}: {seen}");
    }
    // Every dump process comes after the last measured point.
    let last_run = seen.rfind("run n=90 ").unwrap();
    assert!(seen.find("dump n=20").unwrap() > last_run, "{seen}");
    // The captures: heap files at the dump n, labelled so, with the factor, and nothing at the points.
    let heap = heap_files(&out);
    assert_eq!(
        heap.iter()
            .map(|c| (c.label.as_str(), c.x))
            .collect::<Vec<_>>(),
        vec![
            ("p1-dump-native", Some(30.0)),
            ("p4-dump-native", Some(120.0)),
            ("p6-dump-native", Some(180.0)),
            ("p9-dump-native", Some(270.0)),
        ]
    );
    assert!(heap.iter().all(|c| c.dump_scale == Some(3) && c.dump_only));
    // x_work: n_dump times the share of Main's work at the freeze, (95000 + 5000) / 190000 at p4.
    assert_eq!(heap[1].x_work, Some(63.2), "{:?}", heap[1]);
    assert_eq!(out.dump_scale, Some(3));
    // Only the landed attempt of the first heavy point is left on disk.
    let cap1 = fx.hdir.join("out/p1-dump-native/capture");
    assert_eq!(
        fs::read_dir(&cap1).unwrap().count(),
        1,
        "one attempt's files"
    );
    let said = said(&out);
    assert!(
        said.contains("p1-native: Main ran 40 ms, under the 300 ms a dump needs"),
        "{said}"
    );
    assert!(
        said.contains("m=2 (n=20): the dump froze after Main returned"),
        "{said}"
    );
    assert!(
        said.contains("at m=3 times n of each heavy point"),
        "{said}"
    );
    // The summarize command reads the four dump files in x order, once.
    let cmds =
        dla_workload::harness::capture::summarize_commands(&out.captures, &|p| p.to_owned(), false);
    let heap_cmds: Vec<&String> = cmds
        .iter()
        .filter(|c| c.starts_with("dla summarize heap-graph"))
        .collect();
    assert_eq!(heap_cmds.len(), 1, "{cmds:?}");
    let at = |l: &str| heap_cmds[0].find(&format!("{l}/capture")).unwrap();
    assert!(
        at("p1-dump-native") < at("p4-dump-native") && at("p6-dump-native") < at("p9-dump-native")
    );
}

#[test]
fn a_dump_process_that_wrote_no_heap_dump_is_no_taken_dump() {
    if !have(&["sh"]) {
        return;
    }
    let (fx, m, _log) = dotnet_short_fixture(vec![(s("NODUMP_N"), s("120"))]);
    let opts = RunOptions {
        capture: heap_only(),
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    let labels: Vec<&str> = heap_files(&out)
        .iter()
        .map(|c| c.label.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        labels,
        vec!["p1-dump-native", "p6-dump-native", "p9-dump-native"]
    );
    let said = said(&out);
    assert!(
        said.contains("p4-dump-native (n=120): no heap dump was written"),
        "{said}"
    );
    // The taken list names the three dumps that exist and not the one that was not written.
    let taken = said
        .split("the heap dumps of this series were taken")
        .nth(1)
        .unwrap()
        .split("; each ran only")
        .next()
        .unwrap();
    assert!(!taken.contains("p4-dump-native"), "{taken}");
    assert!(taken.contains("p6-dump-native"), "{taken}");
}

#[test]
fn a_retried_dump_keeps_the_dumps_in_the_order_of_their_work() {
    if !have(&["sh"]) {
        return;
    }
    // Dumps asking for more than 120000 bytes freeze after Main: p6 (125000 at 50%) and p9 do, and are
    // asked again. At the plain 30% p6 would freeze at about 57.6 of work against p4's 56.8, with the
    // allocation before Main it would sort before p4 on a real app; the retry share is raised.
    let (fx, m, log) = dotnet_short_fixture(vec![(s("LATE_DUMP_ALLOC"), s("120000"))]);
    let opts = RunOptions {
        capture: heap_only(),
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    let seen = fs::read_to_string(&log).unwrap();
    // p6 (n_dump 180, cal Main bytes 250000): the 30% of its work would be 75000 bytes; it is asked for more.
    let line = seen
        .lines()
        .filter(|l| l.starts_with("dump n=180 label=p6-dump-native"))
        .nth(1)
        .unwrap_or_else(|| panic!("no p6 retry: {seen}"));
    let at: u64 = line
        .split("main_alloc=")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(at > 75_000, "{line}");
    let heap = heap_files(&out);
    let xw: Vec<f64> = heap.iter().map(|c| c.x_work.unwrap()).collect();
    assert!(xw.windows(2).all(|w| w[0] < w[1]), "{xw:?}");
}

#[test]
fn a_first_heavy_point_attempt_that_froze_after_main_is_removed_when_the_time_runs_out() {
    if !have(&["sh"]) {
        return;
    }
    // The first attempt (m = 2) froze after Main returned and takes 6 s; the next rung then cannot
    // finish before the deadline, so the point has no dump and its attempt's files are removed.
    let (fx, m, _log) = dotnet_short_fixture(vec![(s("SLOW_DUMP"), s("6"))]);
    deadline_in(&fx, 13);
    let opts = RunOptions {
        capture: heap_only(),
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    let said = said(&out);
    assert!(said.contains("m=3 (n=30) was not run"), "{said}");
    assert!(!fx.hdir.join("out/p1-dump-native").exists(), "{said}");
    assert!(
        heap_files(&out).iter().all(|c| c.label != "p1-dump-native"),
        "{said}"
    );
}

/// The `DLA_CAPTURE_MAIN_MS` the log shows for the dump-only process `p<k>` at `n`.
fn seen_at_ms(seen: &str, k: &str, n: u64) -> String {
    let line = seen
        .lines()
        .find(|l| l.starts_with(&format!("dump n={n} label=p{k}-dump-native")))
        .unwrap_or_else(|| panic!("no dump line for p{k} at {n}: {seen}"));
    line.split("at_ms=")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .to_owned()
}

#[test]
fn a_dump_process_that_exits_with_a_code_is_dropped_and_is_no_failed_point() {
    if !have(&["sh"]) {
        return;
    }
    let (fx, m, log) = dotnet_short_fixture(vec![(s("FAIL_DUMP_N"), s("120"))]);
    let opts = RunOptions {
        capture: heap_only(),
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    let seen = fs::read_to_string(&log).unwrap();
    // The p4 dump process ran once at m = 3 and exited with 3: no retry at another m, no failed point.
    assert_eq!(seen.matches("label=p4-dump-native").count(), 1, "{seen}");
    assert_eq!(out.processes, 9);
    assert!(
        out.exits.iter().all(|(_, c)| *c == Some(0)),
        "{:?}",
        out.exits
    );
    assert_eq!(load(&fx, &out, 0).points.len(), 9);
    let labels: Vec<&str> = heap_files(&out)
        .iter()
        .map(|c| c.label.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        labels,
        vec!["p1-dump-native", "p6-dump-native", "p9-dump-native"]
    );
    assert!(
        said(&out)
            .contains("dump-only processes dropped: p4-dump-native (n=120): it exited with code 3"),
        "{}",
        said(&out)
    );
}

#[test]
fn a_long_main_keeps_its_dump_in_the_measured_run_and_retries_at_30_percent_of_main() {
    if !have(&["sh"]) {
        return;
    }
    // Main runs 400 ms: long enough. The 50% share (over LATE_ALLOC) freezes after Main; the 30% one lands.
    let (fx, m, log) = dotnet_short_fixture(vec![
        (s("MAINSPAN"), s("400")),
        (s("LATE_ALLOC"), s("35000")),
    ]);
    let opts = RunOptions {
        capture: heap_only(),
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    let seen = fs::read_to_string(&log).unwrap();
    assert!(!seen.contains("dump n="), "no dump-only process: {seen}");
    assert_eq!(out.dump_scale, None);
    // p1: n = 10, Main bytes 80000: the first run asks for 40000 bytes (50%) and 200 ms, the rerun for
    // 24000 (30%) and 120 ms; both counted from Main's own start.
    let first = "run n=10 label=p1-native capture=heap at_ms=200 main_alloc=40000 cal_main=80000";
    let again = "run n=10 label=p1-native capture=heap at_ms=120 main_alloc=24000 cal_main=80000";
    let (a, b) = (
        seen.find(first).expect(first),
        seen.find(again).expect(again),
    );
    assert!(a < b, "{seen}");
    assert!(
        said(&out).contains("the in-run heap dump froze after Main returned (requested at 31 ms); the point ran again with the dump requested at 30% of its work"),
        "{}",
        said(&out)
    );
    let heap = heap_files(&out);
    assert_eq!(heap.len(), 4);
    assert!(
        heap.iter()
            .all(|c| c.label.ends_with("-native") && !c.label.contains("dump") && !c.dump_only)
    );
    assert!(
        said(&out).contains("taken in the measured runs"),
        "{}",
        said(&out)
    );
}

#[test]
fn a_histogram_capture_next_to_a_dump_only_heap_keeps_its_round_at_the_share_and_takes_no_heap() {
    if !have(&["sh"]) {
        return;
    }
    let (fx, m, log) = dotnet_short_fixture(vec![]);
    let opts = RunOptions {
        capture: "heap,histogram".parse().unwrap(),
        ..RunOptions::default()
    };
    let out = run_points(&fx.ctx, &m, &opts).unwrap();
    let seen = fs::read_to_string(&log).unwrap();
    // Calibration does not depend on the heap kind being in the measured run's capture set: the
    // heavy points calibrated, the measured run keeps the histogram and its share targets, no heap.
    assert_eq!(seen.matches("cal n=").count(), 4, "{seen}");
    assert!(
        seen.contains(
            "run n=40 label=p4-native capture=histogram at_ms=20 main_alloc=55000 cal_main=110000"
        ),
        "{seen}"
    );
    assert!(
        !seen.contains("run n=40 label=p4-native capture=heap"),
        "{seen}"
    );
    assert_eq!(heap_files(&out).len(), 4);
}
