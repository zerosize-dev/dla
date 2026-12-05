//! `dla probe` on a C# project: the coverage row of the .NET diagnostic tools names the
//! install command while they are missing and turns to `ran` once they are installed.

use std::{fs, path::Path};

use assert_cmd::Command;
use serde_json::Value;

fn call(project: &Path, data: &Path, args: &[&str]) -> (i32, Value) {
    let mut c = Command::cargo_bin("dla").unwrap();
    c.arg("--project").arg(project);
    for var in [
        "DLA_RUN",
        "DLA_WORKER",
        "DLA_DEFAULT_BUDGET",
        "DLA_DOTNET_TOOLS",
    ] {
        c.env_remove(var);
    }
    c.env("DLA_DATA_DIR", data)
        .env("DLA_CONSENT_TIERS", "1-4")
        .env("DLA_CONSENT_RAW_VALUES", "1");
    let out = c.args(args).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    (out.status.code().unwrap(), v)
}

fn row(project: &Path) -> Value {
    let run = fs::read_dir(project.join(".dla"))
        .unwrap()
        .flatten()
        .find(|e| e.path().join("coverage.json").is_file())
        .expect("a run with a coverage manifest");
    let cov: Value =
        serde_json::from_str(&fs::read_to_string(run.path().join("coverage.json")).unwrap())
            .unwrap();
    cov["workers"]["dotnet"]["backends"]["dotnet-diagnostics"].clone()
}

#[test]
fn the_probe_names_the_dotnet_install_and_sees_it_done() {
    let dir = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let p = dir.path();
    fs::write(
        p.join("App.csproj"),
        "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><OutputType>Exe</OutputType><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>\n",
    )
    .unwrap();
    fs::write(p.join("Program.cs"), "System.Console.WriteLine(1);\n").unwrap();
    let (code, v) = call(p, data.path(), &["run", "init", "--session-id", "t"]);
    assert_eq!(code, 0, "{v}");
    let (code, v) = call(p, data.path(), &["probe"]);
    assert_eq!(code, 0, "{v}");
    let r = row(p);
    assert_eq!(r["status"], "missing", "{r}");
    assert_eq!(r["install_hint"], "dla install dotnet-diagnostics", "{r}");
    assert!(
        r["reason"].as_str().unwrap().contains("dotnet-gcdump"),
        "{r}"
    );

    // What `dla install dotnet-diagnostics` leaves behind.
    let tools = data.path().join("tools/dotnet");
    fs::create_dir_all(tools.join("tools")).unwrap();
    fs::create_dir_all(tools.join("helper")).unwrap();
    for t in [
        "dotnet-gcdump",
        "dotnet-counters",
        "dotnet-dump",
        "dotnet-trace",
    ] {
        fs::write(tools.join("tools").join(t), "").unwrap();
    }
    fs::write(tools.join("helper/DlaDotnetTools.dll"), "").unwrap();
    let (code, v) = call(p, data.path(), &["probe"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(row(p)["status"], "ran", "{}", row(p));
}
