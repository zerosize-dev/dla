//! A capture whose tools `dla install` could not install must not stop the run. The failed
//! install is recorded in the coverage manifest (`install failed: ...`), the heap residual that
//! waited for the capture is parked as a `tool_failed` item with that cause, and `dla harness gen
//! --next` goes on instead of being refused with `capture-first`. A later successful install
//! asks for the capture again. Before any install was tried, the refusal names the install first.
//!
//! The tools directory is made unusable with `DLA_TOOLS_DIR` below a regular file, which fails
//! for root too, so no .NET SDK or network is needed.

#![cfg(unix)]

use std::{
    fs,
    path::{Path, PathBuf},
};

use assert_cmd::Command;
use dla_core::{
    CoverageManifest, Ledger, coverage::BackendCoverage, coverage::ResidualRow, finding::Region,
};
use serde_json::{Value, json};

struct Fx {
    dir: tempfile::TempDir,
    project: PathBuf,
    /// A tools directory that cannot be created.
    blocked_tools: PathBuf,
    run_id: String,
}

fn command(project: &Path) -> Command {
    let mut c = Command::cargo_bin("dla").unwrap();
    c.arg("--project").arg(project);
    for var in [
        "DLA_RUN",
        "DLA_WORKER",
        "DLA_DEFAULT_BUDGET",
        "DLA_CONSENT_RAW_VALUES",
        "DLA_TOOLS_DIR",
        "DLA_DATA_DIR",
        "DLA_DOTNET_TOOLS",
        "CLAUDE_SESSION_ID",
        "CLAUDE_CODE_SESSION_ID",
    ] {
        c.env_remove(var);
    }
    c.env("DLA_CONSENT_TIERS", "1,2,3");
    c
}

/// A C# project with a run, a heap residual over its threshold of the harness series `S1` (the
/// open item `O1`), and the coverage row of the diagnostic tools the probe wrote.
fn fixture() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("proj");
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join("App.csproj"),
        "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><OutputType>Exe</OutputType><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>\n",
    )
    .unwrap();
    fs::write(project.join("Program.cs"), "System.Console.WriteLine(1);\n").unwrap();
    let blocker = dir.path().join("blocker");
    fs::write(&blocker, "a regular file").unwrap();
    let data = dir.path().join("data");
    let o = command(&project)
        .env("DLA_DATA_DIR", &data)
        .args(["run", "init", "--session-id", "t"])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    let fx = Fx {
        run_id: v["run_id"].as_str().unwrap().to_owned(),
        blocked_tools: blocker.join("tools"),
        project,
        dir,
    };
    // The probe finds the C# project and records the tools as not installed.
    let o = fx.dla(&["probe"]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
    assert_eq!(fx.row()["status"], "missing", "{}", fx.row());
    assert!(
        fx.row()["reason"]
            .as_str()
            .unwrap()
            .starts_with("not installed: "),
        "{}",
        fx.row()
    );
    fs::create_dir_all(fx.run_dir().join("series")).unwrap();
    fs::write(
        fx.run_dir().join("series/S1.json"),
        json!({"schema_version": 1, "id": "S1",
               "source": {"kind": "harness", "harness": "H1", "mode": "fresh", "runtime": "dotnet"},
               "axis": "n", "warmup": 0, "columns": [],
               "points": (0..10)
                   .map(|i| json!({"x": 10_000.0 * f64::from(i) / 9.0, "t_ms": 100 * i, "values": []}))
                   .collect::<Vec<_>>()})
        .to_string(),
    )
    .unwrap();
    let mut l = Ledger::load(&fx.run_dir()).unwrap();
    l.open_item_add(
        "residual growth in heap (9.000 bytes/iteration, threshold 1.000) is not explained by findings",
        None,
        "dla gap",
    )
    .unwrap();
    CoverageManifest::update(&fx.run_dir(), |m| {
        m.set_residual(vec![ResidualRow {
            series: Some("S1".into()),
            region: Region::Heap,
            total_slope: 9.0,
            attributed_slope: 0.0,
            residual: 9.0,
            unit: "bytes/n".into(),
            threshold: 2.25,
            open_item: Some("O1".parse().unwrap()),
            listed: None,
        }]);
    })
    .unwrap();
    fx
}

impl Fx {
    fn run_dir(&self) -> PathBuf {
        self.project.join(".dla").join(&self.run_id)
    }

    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn dla(&self, args: &[&str]) -> Command {
        let mut c = command(&self.project);
        c.env("DLA_DATA_DIR", self.data()).args(args);
        c
    }

    fn call(&self, args: &[&str]) -> (i32, Value) {
        let o = self.dla(args).output().unwrap();
        let v = serde_json::from_slice(&o.stdout).unwrap_or(Value::Null);
        (o.status.code().unwrap(), v)
    }

    /// `dla install dotnet-diagnostics` into the tools directory that cannot be created.
    fn failing_install(&self) -> (i32, Value) {
        let o = self
            .dla(&["install", "dotnet-diagnostics"])
            .env("DLA_TOOLS_DIR", &self.blocked_tools)
            .output()
            .unwrap();
        let v = serde_json::from_slice(&o.stdout).unwrap_or(Value::Null);
        (o.status.code().unwrap(), v)
    }

    fn row(&self) -> Value {
        let cov: Value = serde_json::from_str(
            &fs::read_to_string(self.run_dir().join("coverage.json")).unwrap(),
        )
        .unwrap();
        cov["workers"]["dotnet"]["backends"]["dotnet-diagnostics"].clone()
    }

    /// The items the final gate lists, from the full file.
    fn items(&self) -> Vec<Value> {
        let (_, v) = self.call(&["gate", "check", "--final"]);
        let name = v["stage"].as_str().unwrap().to_owned();
        let full: Value = serde_json::from_str(
            &fs::read_to_string(self.run_dir().join("gate").join(format!("{name}.json"))).unwrap(),
        )
        .unwrap();
        full["missing"].as_array().unwrap().clone()
    }

    fn of_kind(&self, kind: &str) -> Vec<Value> {
        self.items()
            .into_iter()
            .filter(|m| m["kind"] == kind)
            .collect()
    }

    fn next(&self) -> (i32, Value) {
        self.call(&["harness", "gen", "--lang", "dotnet", "--driver", "--next"])
    }
}

#[test]
fn a_tools_directory_that_cannot_be_locked_is_recorded_as_a_failed_install() {
    let fx = fixture();
    let (code, v) = fx.failing_install();
    assert_ne!(code, 0, "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("cannot lock the tools directory"),
        "{v}"
    );
    let row = fx.row();
    assert_eq!(row["status"], "missing", "{row}");
    assert!(
        row["reason"]
            .as_str()
            .unwrap()
            .starts_with("install failed: cannot lock the tools directory"),
        "{row}"
    );
    assert!(
        row["install_hint"]
            .as_str()
            .unwrap()
            .starts_with("dla install dotnet-diagnostics"),
        "{row}"
    );
    // The probe cannot say more than "not installed": it keeps the failure.
    let o = fx.dla(&["probe"]).output().unwrap();
    assert!(o.status.success());
    assert_eq!(fx.row(), row);
}

#[test]
fn a_missing_data_directory_is_recorded_as_a_failed_install() {
    let fx = fixture();
    let o = command(&fx.project)
        .args(["install", "dotnet-diagnostics"])
        .output()
        .unwrap();
    assert!(!o.status.success());
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["error"]["code"], "no-data-dir", "{v}");
    assert_eq!(
        fx.row()["reason"],
        "install failed: DLA_DATA_DIR is not set, so there is no tools directory to install into",
        "{}",
        fx.row()
    );
}

#[test]
fn the_next_batch_goes_on_after_the_install_failed_and_stops_again_once_it_succeeded() {
    let fx = fixture();
    // The install was never tried: the refusal asks for it first.
    let (code, v) = fx.next();
    assert_ne!(code, 0, "{v}");
    assert_eq!(v["error"]["code"], "capture-first", "{v}");
    let fix = v["error"]["fix"].as_str().unwrap();
    assert!(
        fix.starts_with(
            "dla install dotnet-diagnostics, then dla harness run H1 --mode fresh --capture alloc,heap"
        ),
        "{fix}"
    );
    assert_eq!(fx.of_kind("residual_capture").len(), 1);
    assert!(fx.of_kind("tool_failed").is_empty());
    assert_eq!(
        fx.call(&[
            "ledger",
            "resolve",
            "O1",
            "--as",
            "unresolved",
            "--reason",
            "not_exercised",
            "--remedy",
            "not measured further",
        ])
        .1["error"]["code"],
        "capture-not-summarized"
    );

    // The install fails: the capture can never be made, and the run goes on.
    let (code, v) = fx.failing_install();
    assert_ne!(code, 0, "{v}");
    let (_, v) = fx.next();
    assert_ne!(v["error"]["code"], "capture-first", "{v}");
    assert!(fx.of_kind("residual_capture").is_empty());
    let parked = fx.of_kind("tool_failed");
    assert_eq!(parked.len(), 1, "{parked:?}");
    assert_eq!(parked[0]["id"], "H1:residual-capture");
    let said = parked[0]["description"].as_str().unwrap();
    assert!(
        said.starts_with("the capture of alloc,heap needs dotnet-diagnostics, and `dla install dotnet-diagnostics` failed in this run: cannot lock the tools directory"),
        "{said}"
    );
    assert!(
        said.ends_with(
            "It is not asked for again until `dla install dotnet-diagnostics` succeeds."
        ),
        "{said}"
    );
    assert!(
        parked[0]["fix"]
            .as_str()
            .unwrap()
            .starts_with("dla install dotnet-diagnostics;"),
        "{}",
        parked[0]["fix"]
    );
    // It stays in the run status and the report, with the cause named.
    let (_, st) = fx.call(&["run", "status"]);
    assert_eq!(st["complete"], false, "{st}");
    let md = String::from_utf8(fx.dla(&["report"]).output().unwrap().stdout).unwrap();
    assert!(
        md.contains("### Not measured: the tools a capture needs could not be installed"),
        "{md}"
    );
    assert!(
        !md.contains("a capture wrote no usable file in two runs"),
        "{md}"
    );
    assert!(md.contains("- H1: H1:residual-capture: "), "{md}");
    // The row a successful `dla install dotnet-diagnostics` leaves, written by hand: no .NET SDK
    // or network is assumed here, and the replacement itself is covered by
    // `install::tests::a_later_successful_install_replaces_the_failed_row_and_a_ran_row_is_never_downgraded`.
    // The capture is live again.
    CoverageManifest::update(&fx.run_dir(), |m| {
        m.set_backend(
            "dotnet",
            "dotnet-diagnostics",
            BackendCoverage::ran(Some("10.0.750501".into()), 0),
        );
    })
    .unwrap();
    assert!(fx.of_kind("tool_failed").is_empty());
    assert_eq!(fx.of_kind("residual_capture").len(), 1);
    let (_, v) = fx.next();
    assert_eq!(v["error"]["code"], "capture-first", "{v}");
    let fix = v["error"]["fix"].as_str().unwrap_or_default();
    assert!(
        fix.starts_with("dla harness run H1") && !fix.contains("dla install"),
        "{v}"
    );
    // Back to the failed row, by hand (`dla install` never downgrades a `ran` row): parked again.
    CoverageManifest::update(&fx.run_dir(), |m| {
        m.set_backend(
            "dotnet",
            "dotnet-diagnostics",
            BackendCoverage::install_failed(
                "cannot lock the tools directory",
                "dla install dotnet-diagnostics",
            ),
        );
    })
    .unwrap();
    assert_eq!(fx.of_kind("tool_failed").len(), 1);

    // The open item can be left unresolved: the capture is not asked for.
    let (code, v) = fx.call(&[
        "ledger",
        "resolve",
        "O1",
        "--as",
        "unresolved",
        "--reason",
        "not_exercised",
        "--remedy",
        "not measured further",
    ]);
    assert_eq!(code, 0, "{v}");
}
