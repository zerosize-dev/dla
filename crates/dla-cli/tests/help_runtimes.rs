//! The `--lang` help of every command that takes a runtime names every runtime the command
//! accepts, dotnet included.

use assert_cmd::Command;

fn help(args: &[&str]) -> String {
    let out = Command::cargo_bin("dla")
        .unwrap()
        .args(args)
        .arg("--help")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn the_runtime_help_lists_dotnet() {
    for args in [
        &["harness", "gen"][..],
        &["sweep"],
        &["census"],
        &["workload", "discover"],
    ] {
        let text = help(args);
        let line = text
            .lines()
            .find(|l| l.contains("jvm | go | rust | node | python"))
            .unwrap_or_else(|| panic!("{args:?}: no runtime list in\n{text}"));
        assert!(line.contains("dotnet"), "{args:?}: {line}");
    }
}
