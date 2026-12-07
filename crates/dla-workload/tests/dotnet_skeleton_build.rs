//! The buildable .NET skeleton projects (`harness/dotnet/{agent,tools,tests}`) build with
//! `dotnet build`. Without a .NET SDK the test prints why it did nothing; with
//! `DLA_EXPECT_DOTNET=1` a missing SDK fails it.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn dotnet_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../harness/dotnet")
}

fn has_dotnet() -> bool {
    Command::new("dotnet")
        .arg("--version")
        .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
        .env("DOTNET_NOLOGO", "1")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Copies `from` to `to` without build output.
fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap().flatten() {
        let name = e.file_name();
        let name_text = name.to_string_lossy();
        let path = e.path();
        if path.is_dir() {
            if matches!(name_text.as_ref(), "bin" | "obj" | "TestResults") {
                continue;
            }
            copy_tree(&path, &to.join(&name));
        } else {
            fs::copy(&path, to.join(&name)).unwrap();
        }
    }
}

#[test]
fn the_three_skeleton_projects_build() {
    if !has_dotnet() {
        assert!(
            std::env::var("DLA_EXPECT_DOTNET").as_deref() != Ok("1"),
            "DLA_EXPECT_DOTNET=1 but no working `dotnet` was found on PATH"
        );
        eprintln!("skipped: no `dotnet` on PATH (set DLA_EXPECT_DOTNET=1 to make this a failure)");
        return;
    }
    // Build in a copy: the build writes `bin/` and `obj/` next to the project.
    let work = tempfile::tempdir().unwrap();
    copy_tree(&dotnet_dir(), work.path());
    for project in ["agent", "tools", "tests"] {
        let out = Command::new("dotnet")
            .args(["build", "-c", "Release"])
            .arg(work.path().join(project))
            .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
            .env("DOTNET_NOLOGO", "1")
            .env("DOTNET_SKIP_FIRST_TIME_EXPERIENCE", "1")
            .env("MSBUILDDISABLENODEREUSE", "1")
            .env("DOTNET_CLI_USE_MSBUILD_SERVER", "0")
            .output()
            .expect("run dotnet build");
        assert!(
            out.status.success(),
            "dotnet build of {project} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
