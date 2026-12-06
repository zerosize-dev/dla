//! The agent and driver sources embedded from the repository's `harness/` directory
//! (spec 4.4), and the placeholder substitution applied when they are written.
//!
//! A placeholder is `@@DLA_NAME@@`. [`fill`] replaces the given ones and fails on any
//! `@@DLA_` left over: an unreplaced placeholder is a generation bug.

/// JVM premain agent.
pub const JVM_AGENT: &str = include_str!("../../../../harness/jvm/DlaAgent.java");
/// JVM dump and probe code shared by the agent and the driver.
pub const JVM_DUMP: &str = include_str!("../../../../harness/jvm/DlaDump.java");
/// JVM raw captures (`--capture`): heap dumps, histograms, flight recording, non-heap reports.
pub const JVM_CAPTURE: &str = include_str!("../../../../harness/jvm/DlaCapture.java");
/// JVM driver template.
pub const JVM_DRIVER: &str = include_str!("../../../../harness/jvm/DlaHarness.java");
/// JVM JUnit repeat driver template: runs the project's own JUnit 5 tests in a loop, no hooks.
pub const JVM_JUNIT_DRIVER: &str = include_str!("../../../../harness/jvm/DlaJUnitHarness.java");
/// Gradle init script of the JUnit repeat build step: prints the test runtime class path.
pub const JVM_JUNIT_INIT: &str = include_str!("../../../../harness/jvm/dla-junit.init.gradle");
/// Build step script of the JUnit repeat harness (class path, driver compile, argument file).
pub const JVM_JUNIT_BUILD: &str = include_str!("../../../../harness/jvm/dla-junit-build.sh");
/// JVM agent jar manifest.
pub const JVM_MANIFEST: &str = include_str!("../../../../harness/jvm/MANIFEST.MF");
/// Python agent (`sitecustomize`).
pub const PY_AGENT: &str = include_str!("../../../../harness/python/sitecustomize.py");
/// Python memray report helper, run with the target's interpreter (`--capture alloc`).
pub const PY_MEMRAY: &str = include_str!("../../../../harness/python/dla_memray_leaks.py");
/// Python driver template.
pub const PY_DRIVER: &str = include_str!("../../../../harness/python/dla_harness.py");
/// Python pytest loop: the project's own tests in a loop, no hooks.
pub const PY_PYTEST_LOOP: &str = include_str!("../../../../harness/python/dla_pytest_loop.py");
/// pytest-memray variant of the Python driver.
pub const PY_PYTEST: &str = include_str!("../../../../harness/python/test_dla_harness.py");
/// Node preload agent.
pub const NODE_AGENT: &str = include_str!("../../../../harness/node/dla-preload.cjs");
/// Node driver template.
pub const NODE_DRIVER: &str = include_str!("../../../../harness/node/dla-harness.cjs");
/// Go command-mode wrapper test.
pub const GO_WRAPPER: &str = include_str!("../../../../harness/go/zz_dla_harness_test.go.tmpl");
/// Go driver test.
pub const GO_DRIVER: &str = include_str!("../../../../harness/go/zz_dla_driver_test.go.tmpl");
/// Go goleak check (build tag `dlagoleak`).
pub const GO_GOLEAK: &str = include_str!("../../../../harness/go/zz_dla_goleak_test.go.tmpl");
/// Allocator shim.
pub const NATIVE_SHIM: &str = include_str!("../../../../harness/native/dla_alloc_shim.c");
/// C driver template.
pub const NATIVE_DRIVER: &str = include_str!("../../../../harness/native/dla_harness.c");
/// Rust driver template.
pub const RUST_DRIVER: &str = include_str!("../../../../harness/rust/dla_harness.rs");

/// .NET driver project template (`DlaDriver.csproj`).
pub const DOTNET_DRIVER_PROJECT: &str =
    include_str!("../../../../harness/dotnet/driver/DlaDriver.csproj.tmpl");
/// .NET driver source template (hooks to fill).
pub const DOTNET_DRIVER: &str =
    include_str!("../../../../harness/dotnet/driver/DlaHarness.cs.tmpl");
/// .NET xUnit v2 loop project template.
pub const DOTNET_XUNIT2_PROJECT: &str =
    include_str!("../../../../harness/dotnet/loop/xunit2/DlaXUnit2Loop.csproj.tmpl");
/// .NET xUnit v2 loop driver source template (no hooks).
pub const DOTNET_XUNIT2_LOOP: &str =
    include_str!("../../../../harness/dotnet/loop/xunit2/DlaXUnit2Loop.cs.tmpl");
/// .NET agent start-up hook.
pub const DOTNET_AGENT_HOOK: &str = include_str!("../../../../harness/dotnet/agent/StartupHook.cs");
/// .NET agent measurement code (compiled into the agent only; the driver reads it through
/// the agent's published delegates).
pub const DOTNET_AGENT_VALUES: &str = include_str!("../../../../harness/dotnet/agent/Values.cs");
/// .NET agent heap and stack dump code.
pub const DOTNET_AGENT_DUMP: &str = include_str!("../../../../harness/dotnet/agent/Dump.cs");
/// .NET agent probe code.
pub const DOTNET_AGENT_PROBE: &str = include_str!("../../../../harness/dotnet/agent/Probe.cs");
/// .NET agent coverage code.
pub const DOTNET_AGENT_COVER: &str = include_str!("../../../../harness/dotnet/agent/Cover.cs");
/// .NET agent in-process capture code.
pub const DOTNET_AGENT_CAPTURE: &str = include_str!("../../../../harness/dotnet/agent/Capture.cs");
/// .NET agent in-run sampler of command mode.
pub const DOTNET_AGENT_SAMPLER: &str = include_str!("../../../../harness/dotnet/agent/Sampler.cs");
/// .NET agent in-run captures of command mode.
pub const DOTNET_AGENT_CAPTURE_IN_RUN: &str =
    include_str!("../../../../harness/dotnet/agent/CaptureInRun.cs");
/// .NET agent request for a heap dump to the runtime's own diagnostics endpoint.
pub const DOTNET_AGENT_DIAG_IPC: &str = include_str!("../../../../harness/dotnet/agent/DiagIpc.cs");
/// .NET agent phase file: the step the process is in, for the note of a point killed at its timeout.
pub const DOTNET_AGENT_PHASE: &str = include_str!("../../../../harness/dotnet/agent/Phase.cs");
/// .NET agent phase stamps of the in-run dump request (off unless DLA_AGENT_TRACE is set).
pub const DOTNET_AGENT_TRACE: &str = include_str!("../../../../harness/dotnet/agent/AgentTrace.cs");
/// .NET agent test-loop code (xUnit v3).
pub const DOTNET_AGENT_LOOP: &str = include_str!("../../../../harness/dotnet/agent/LoopHook.cs");
/// .NET agent project file.
pub const DOTNET_AGENT_PROJECT: &str =
    include_str!("../../../../harness/dotnet/agent/DlaAgent.csproj");
/// Every .NET agent source file, by file name; the project file is [`DOTNET_AGENT_PROJECT`].
pub const DOTNET_AGENT_FILES: &[(&str, &str)] = &[
    ("StartupHook.cs", DOTNET_AGENT_HOOK),
    ("Values.cs", DOTNET_AGENT_VALUES),
    ("Dump.cs", DOTNET_AGENT_DUMP),
    ("Probe.cs", DOTNET_AGENT_PROBE),
    ("Cover.cs", DOTNET_AGENT_COVER),
    ("Capture.cs", DOTNET_AGENT_CAPTURE),
    ("CaptureInRun.cs", DOTNET_AGENT_CAPTURE_IN_RUN),
    ("Sampler.cs", DOTNET_AGENT_SAMPLER),
    ("DiagIpc.cs", DOTNET_AGENT_DIAG_IPC),
    ("Phase.cs", DOTNET_AGENT_PHASE),
    ("AgentTrace.cs", DOTNET_AGENT_TRACE),
    ("LoopHook.cs", DOTNET_AGENT_LOOP),
];
/// .NET helper project file (reads dumps and traces).
pub const DOTNET_TOOLS_PROJECT: &str =
    include_str!("../../../../harness/dotnet/tools/DlaDotnetTools.csproj");
/// .NET helper program.
pub const DOTNET_TOOLS_PROGRAM: &str = include_str!("../../../../harness/dotnet/tools/Program.cs");

/// File name of the Go wrapper test written next to a `package main`.
pub const GO_WRAPPER_FILE: &str = "zz_dla_harness_test.go";
/// File name of the Go driver test written into the package under test.
pub const GO_DRIVER_FILE: &str = "zz_dla_driver_test.go";
/// File name of the Go goleak check.
pub const GO_GOLEAK_FILE: &str = "zz_dla_goleak_test.go";

/// Replaces every `@@DLA_<NAME>@@` of `vars` (given as `("NAME", value)`) in `template`.
/// An empty `PACKAGE` removes the whole `package ...;` line (default Java package).
/// Errors with the first placeholder left over.
pub fn fill(template: &str, vars: &[(&str, &str)]) -> Result<String, String> {
    let mut out = template.to_owned();
    for (name, value) in vars {
        let token = format!("@@DLA_{name}@@");
        if *name == "PACKAGE" && value.is_empty() {
            out = out
                .lines()
                .filter(|l| !(l.contains(&token) && l.trim_start().starts_with("package ")))
                .collect::<Vec<_>>()
                .join("\n");
            out.push('\n');
        }
        out = out.replace(&token, value);
    }
    if let Some(i) = out.find("@@DLA_") {
        let rest = &out[i..];
        let end = rest[2..].find("@@").map_or(rest.len(), |e| e + 4);
        return Err(format!(
            "unreplaced placeholder {}",
            &rest[..end.min(rest.len())]
        ));
    }
    Ok(out)
}

/// The hook names (`DLA-HOOK <name>`) a filled-in driver asks the model to replace.
pub fn hooks(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        if let Some(i) = line.find("DLA-HOOK ") {
            let rest = &line[i + "DLA-HOOK ".len()..];
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            let is_hook = rest[name.len()..].starts_with(':');
            if is_hook && !name.is_empty() && !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_replaces_and_flags_leftovers() {
        assert_eq!(fill("a @@DLA_X@@ b", &[("X", "1")]).unwrap(), "a 1 b");
        let err = fill("a @@DLA_Y@@", &[("X", "1")]).unwrap_err();
        assert!(err.contains("@@DLA_Y@@"), "{err}");
    }

    // The Python driver teaches the connected pair in comments. A comment that names `DLA-HOOK x:`
    // or says "has not been filled in" would make a third hook or an unfilled one of it.
    #[test]
    fn the_python_driver_teaches_the_connected_pair_without_adding_a_hook() {
        assert_eq!(hooks(PY_DRIVER), vec!["setup", "unit"]);
        let lines: Vec<&str> = PY_DRIVER
            .lines()
            .filter(|l| l.contains("connected pair") || l.contains("Per-connection"))
            .collect();
        assert!(
            lines.iter().any(|l| l.contains("daemon thread")) && lines.len() >= 2,
            "{lines:?}"
        );
        for l in lines {
            assert!(
                !l.contains("DLA-HOOK") && !l.contains("has not been filled in"),
                "{l}"
            );
        }
    }

    // A source file of the agent that is not embedded builds in the repository and fails in every
    // generated harness ("the name ... does not exist").
    #[test]
    fn every_dotnet_agent_source_is_embedded() {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../harness/dotnet/agent");
        let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".cs"))
            .collect();
        on_disk.sort();
        let mut embedded: Vec<String> = DOTNET_AGENT_FILES
            .iter()
            .map(|(n, _)| (*n).to_owned())
            .collect();
        embedded.sort();
        assert_eq!(embedded, on_disk);
        for (name, text) in DOTNET_AGENT_FILES {
            assert_eq!(
                *text,
                std::fs::read_to_string(dir.join(name)).unwrap(),
                "{name}"
            );
        }
    }

    #[test]
    fn empty_package_drops_the_line() {
        let t = "package @@DLA_PACKAGE@@;\n\nclass A {}\n";
        let out = fill(t, &[("PACKAGE", "")]).unwrap();
        assert!(!out.contains("package"), "{out}");
        assert!(out.contains("class A"));
        assert!(
            fill(t, &[("PACKAGE", "shop")])
                .unwrap()
                .contains("package shop;")
        );
    }

    #[test]
    fn every_template_fills_cleanly() {
        let all = [
            ("PACKAGE", "shop"),
            ("CLASS", "DlaLoop"),
            ("STEP", "1"),
            ("WARMUP", "1"),
            ("ROUNDS", "8"),
            ("REPEAT", "64"),
            ("SRC_DIR", "src"),
            ("CRATE", "demo"),
            ("UNSAFE_EXTERN", ""),
            ("SELECT", "\"shop.CartTest\""),
            ("TESTS", "[\"tests/test_a.py\"]"),
            ("NAME", "DlaHarness"),
            ("TFM", "net8.0"),
            ("PROJECT_REF", "../work/Shop/Shop.csproj"),
        ];
        for t in [
            JVM_DRIVER,
            JVM_JUNIT_DRIVER,
            PY_DRIVER,
            PY_PYTEST_LOOP,
            PY_PYTEST,
            NODE_DRIVER,
            GO_WRAPPER,
            GO_DRIVER,
            NATIVE_DRIVER,
            RUST_DRIVER,
            DOTNET_DRIVER_PROJECT,
            DOTNET_DRIVER,
            DOTNET_XUNIT2_PROJECT,
            DOTNET_XUNIT2_LOOP,
            JVM_AGENT,
            JVM_DUMP,
            PY_AGENT,
            NODE_AGENT,
            NATIVE_SHIM,
            GO_GOLEAK,
        ] {
            fill(t, &all).unwrap();
        }
    }

    #[test]
    fn the_dotnet_templates_render_with_their_placeholders_replaced() {
        let vars = [
            ("NAME", "DlaHarness"),
            ("TFM", "net8.0"),
            ("PROJECT_REF", "../work/Shop/Shop.csproj"),
            ("STEP", "100"),
            ("WARMUP", "2"),
            ("ROUNDS", "8"),
            ("REPEAT", "64"),
        ];
        let project = fill(DOTNET_DRIVER_PROJECT, &vars).unwrap();
        assert!(project.contains("<TargetFramework>net8.0</TargetFramework>"));
        assert!(project.contains("<Compile Include=\"DlaHarness.cs\" />"));
        assert!(project.contains("../work/Shop/Shop.csproj"));
        let driver = fill(DOTNET_DRIVER, &vars).unwrap();
        assert!(driver.contains("public static class DlaHarness"));
        assert!(!driver.contains("@@DLA_"));
        // The two hooks of a driver, each followed by the failing stub.
        assert_eq!(hooks(&driver), vec!["setup", "unit"]);
        for name in ["setup", "unit"] {
            assert!(
                driver.contains(&format!(
                    "throw new NotImplementedException(\"DLA-HOOK {name} not filled\");"
                )),
                "{name}"
            );
        }
        // The xUnit v2 loop has nothing to fill in.
        let loop_src = fill(DOTNET_XUNIT2_LOOP, &vars).unwrap();
        assert!(hooks(&loop_src).is_empty());
        let loop_project = fill(DOTNET_XUNIT2_PROJECT, &vars).unwrap();
        assert!(loop_project.contains("xunit.runner.utility"));
        assert!(loop_project.contains("<AssemblyName>DlaHarness</AssemblyName>"));
        // Without its placeholders the template is refused, never half written.
        assert!(fill(DOTNET_DRIVER, &[]).is_err());
    }

    /// The text between the engine markers of a Go template.
    fn go_engine(t: &str) -> &str {
        let a = t.find("// DLA-ENGINE-BEGIN").unwrap();
        let b = t.find("// DLA-ENGINE-END").unwrap();
        &t[a..b]
    }

    #[test]
    fn the_go_templates_share_one_engine_block_and_only_command_mode_samples() {
        assert_eq!(go_engine(GO_WRAPPER), go_engine(GO_DRIVER));
        // The sampler and its hooks being set belong to the command-mode part alone.
        assert!(GO_WRAPPER.contains("dlaInRunHook, dlaInRunProfile = "));
        assert!(!GO_DRIVER.contains("func dlaStartSampler"));
        assert!(GO_WRAPPER.contains("func dlaStartSampler"));
        assert!(!GO_DRIVER.contains("dlaInRunHook ="));
        assert!(!GO_DRIVER.contains("dlaInRunHook, "));
    }

    #[test]
    fn drivers_carry_their_hooks() {
        assert_eq!(hooks(JVM_DRIVER), ["setup", "unit"]);
        assert!(hooks(JVM_JUNIT_DRIVER).is_empty());
        assert!(hooks(NATIVE_DRIVER).contains(&"state".to_owned()));
    }
    /// The text between `DLA-CHOICE-BEGIN` and `DLA-CHOICE-END` of a template.
    fn choice_block(template: &str) -> &str {
        let a = template.find("DLA-CHOICE-BEGIN").expect("begin marker");
        let a = a + template[a..].find('\n').expect("line end") + 1;
        let b = template.find("DLA-CHOICE-END").expect("end marker");
        let b = template[..b].rfind('\n').expect("line start");
        &template[a..b]
    }

    /// Runs `program` (a file `name` in a temp dir) through `cmd`; `None` when the tool is
    /// missing. The program prints the number of distinct (slot 0, slot 1) pairs over 8 keys
    /// (2 x 4 options) and whether a second pass gave the same answers.
    fn run_choice_program(name: &str, program: &str, steps: &[&[&str]]) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(name), program).unwrap();
        let mut last = String::new();
        for step in steps {
            let out = std::process::Command::new(step[0])
                .args(&step[1..])
                .current_dir(dir.path())
                .output()
                .ok()?;
            assert!(
                out.status.success(),
                "{step:?}: {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            last = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        }
        Some(last)
    }

    const WALKED: &str = "pairs=8 stable=true";

    #[test]
    fn the_python_choice_helper_walks_every_combination_of_two_slots_in_n1_times_n2_keys() {
        let prog = format!(
            "{}\nseen = set()\nfirst = []\nfor rep in range(2):\n    got = []\n    for key in range(8):\n        got.append((dla_choice(key, 0, 2), dla_choice(key, 1, 4)))\n    if rep == 0:\n        first = got\n        seen = set(got)\nprint(f'pairs={{len(seen)}} stable={{str(got == first).lower()}}')\n",
            choice_block(PY_DRIVER)
        );
        if let Some(out) = run_choice_program("c.py", &prog, &[&["python3", "c.py"]]) {
            assert_eq!(out, WALKED);
        }
    }

    #[test]
    fn the_node_choice_helper_walks_every_combination_of_two_slots_in_n1_times_n2_keys() {
        let prog = format!(
            "{}\nlet first = null; let seen = new Set(); let stable = true;\nfor (let rep = 0; rep < 2; rep += 1) {{ const got = []; for (let key = 0; key < 8; key += 1) got.push(dlaChoice(key, 0, 2) + ',' + dlaChoice(key, 1, 4)); if (rep === 0) {{ first = got.join(';'); seen = new Set(got); }} else stable = got.join(';') === first; }}\nconsole.log(`pairs=${{seen.size}} stable=${{stable}}`);\n",
            choice_block(NODE_DRIVER)
        );
        if let Some(out) = run_choice_program("c.cjs", &prog, &[&["node", "c.cjs"]]) {
            assert_eq!(out, WALKED);
        }
    }

    #[test]
    fn the_go_choice_helper_walks_every_combination_of_two_slots_in_n1_times_n2_keys() {
        let prog = format!(
            "package main\n\nimport (\n\t\"fmt\"\n\tdlastrconv \"strconv\"\n)\n\n{}\nfunc main() {{\n\tseen := map[[2]int]bool{{}}\n\tvar first [8][2]int\n\tstable := true\n\tfor rep := 0; rep < 2; rep++ {{\n\t\tfor key := 0; key < 8; key++ {{\n\t\t\tp := [2]int{{dlaChoice(key, 0, 2), dlaChoice(key, 1, 4)}}\n\t\t\tif rep == 0 {{\n\t\t\t\tfirst[key] = p\n\t\t\t\tseen[p] = true\n\t\t\t}} else if first[key] != p {{\n\t\t\t\tstable = false\n\t\t\t}}\n\t\t}}\n\t}}\n\t_ = dlaChoicesNote(1)\n\tfmt.Printf(\"pairs=%d stable=%v\\n\", len(seen), stable)\n}}\n",
            choice_block(GO_DRIVER)
        );
        if let Some(out) = run_choice_program("c.go", &prog, &[&["go", "run", "c.go"]]) {
            assert_eq!(out, WALKED);
        }
    }

    #[test]
    fn the_rust_choice_helper_walks_every_combination_of_two_slots_in_n1_times_n2_keys() {
        let prog = format!(
            "use std::sync::atomic::{{AtomicU64, Ordering::Relaxed}};\n{}\nfn main() {{\n    let mut first = Vec::new();\n    let mut stable = true;\n    let mut seen = std::collections::BTreeSet::new();\n    for rep in 0..2 {{\n        for key in 0..8u64 {{\n            let p = (choice(key, 0, 2), choice(key, 1, 4));\n            if rep == 0 {{ first.push(p); seen.insert(p); }} else if first[key as usize] != p {{ stable = false; }}\n        }}\n    }}\n    let _ = choices_note(1);\n    println!(\"pairs={{}} stable={{stable}}\", seen.len());\n}}\n",
            choice_block(RUST_DRIVER)
        );
        if let Some(out) = run_choice_program(
            "c.rs",
            &prog,
            &[&["rustc", "--edition", "2024", "-o", "c", "c.rs"], &["./c"]],
        ) {
            assert_eq!(out, WALKED);
        }
    }

    #[test]
    fn the_c_choice_helper_walks_every_combination_of_two_slots_in_n1_times_n2_keys() {
        let prog = format!(
            "#include <stdio.h>\n{}\nint main(void) {{\n    int seen[2][4] = {{{{0}}}};\n    unsigned long first[8][2];\n    int stable = 1, pairs = 0;\n    for (int rep = 0; rep < 2; rep++)\n        for (unsigned long key = 0; key < 8; key++) {{\n            unsigned long a = dla_choice(key, 0, 2), b = dla_choice(key, 1, 4);\n            if (rep == 0) {{ first[key][0] = a; first[key][1] = b; if (!seen[a][b]++) pairs++; }}\n            else if (first[key][0] != a || first[key][1] != b) stable = 0;\n        }}\n    choices_report(12);\n    printf(\"pairs=%d stable=%s\\n\", pairs, stable ? \"true\" : \"false\");\n    return 0;\n}}\n",
            choice_block(NATIVE_DRIVER)
        );
        if let Some(out) = run_choice_program("c.c", &prog, &[&["cc", "-o", "c", "c.c"], &["./c"]])
        {
            assert_eq!(out, WALKED);
        }
    }

    #[test]
    fn the_jvm_choice_helper_walks_every_combination_of_two_slots_in_n1_times_n2_keys() {
        let prog = format!(
            "import java.util.*;\npublic class C {{\n{}\n    public static void main(String[] a) {{\n        Set<String> seen = new HashSet<>();\n        String[] first = new String[8];\n        boolean stable = true;\n        for (int rep = 0; rep < 2; rep++)\n            for (int key = 0; key < 8; key++) {{\n                String p = choice(key, 0, 2) + \",\" + choice(key, 1, 4);\n                if (rep == 0) {{ first[key] = p; seen.add(p); }} else if (!first[key].equals(p)) stable = false;\n            }}\n        choicesNote(12);\n        System.out.println(\"pairs=\" + seen.size() + \" stable=\" + stable);\n    }}\n}}\n",
            choice_block(JVM_DRIVER)
        );
        if let Some(out) = run_choice_program("C.java", &prog, &[&["java", "C.java"]]) {
            assert_eq!(out, WALKED);
        }
    }

    #[test]
    fn the_jvm_thread_helper_counts_tasks_threads_and_reuse() {
        // `on(where, task)`: the pool of 4 keeps its threads across units, a fresh thread is new
        // every time, the caller is one thread, and an error of the task comes back to the caller.
        let prog = format!(
            "import java.util.*;\npublic class C {{\n{}\n    static String line(String where, int n) {{\n        onTasks = 0; onReused = 0; ON_SEEN.clear();\n        for (int i = 0; i < n; i++) on(where, () -> {{}});\n        return where + \"=\" + onTasks + \",\" + ON_SEEN.size() + \",\" + onReused;\n    }}\n    public static void main(String[] a) {{\n        String err = \"none\";\n        try {{ on(\"fresh\", () -> {{ throw new IllegalStateException(\"x\"); }}); }} catch (IllegalStateException e) {{ err = e.getMessage(); }}\n        System.out.println(line(\"pool\", 20) + \" \" + line(\"fresh\", 20) + \" \" + line(\"caller\", 5) + \" \" + err + \" \" + threadsNote());\n    }}\n}}\n",
            choice_block(JVM_DRIVER)
        );
        if let Some(out) = run_choice_program("C.java", &prog, &[&["java", "C.java"]]) {
            assert_eq!(
                out,
                "pool=20,4,16 fresh=20,20,0 caller=5,1,4 x the units ran 5 tasks on 1 threads, 4 on a reused thread"
            );
        }
    }

    #[test]
    fn the_jvm_shared_target_uses_the_kept_pool_when_the_common_pool_is_that_small() {
        // A common pool of parallelism 1 (a one-CPU machine) reports one thread for `shared`; it
        // runs on the kept pool then and shows 4 threads. (Parallelism 0 hangs without the fix.)
        let prog = format!(
            "import java.util.*;\npublic class C {{\n{}\n    public static void main(String[] a) {{\n        for (int i = 0; i < 20; i++) on(\"shared\", () -> {{}});\n        System.out.println(onTasks + \",\" + ON_SEEN.size() + \",\" + onReused);\n    }}\n}}\n",
            choice_block(JVM_DRIVER)
        );
        let flag = "-Djava.util.concurrent.ForkJoinPool.common.parallelism=1";
        if let Some(out) = run_choice_program("C.java", &prog, &[&["java", flag, "C.java"]]) {
            assert_eq!(out, "20,4,16");
        }
    }

    #[test]
    fn the_rust_driver_uses_no_let_chain() {
        // The driver builds in the project's own edition: let chains need 2024 (a real run of
        // the choice helper failed to build on a 2021 crate).
        assert!(
            !RUST_DRIVER.contains("&& let "),
            "let chain in the Rust driver"
        );
        // Nothing newer than the minimum Rust version of the driver (1.70): no inline const
        // (1.79), no `is_none_or` (1.82), no `LazyLock` (1.80), no `unsafe extern` literal (1.82).
        for newer in ["[const {", "is_none_or", "LazyLock", "unsafe extern"] {
            assert!(!RUST_DRIVER.contains(newer), "{newer} in the Rust driver");
        }
    }

    #[test]
    fn a_choice_call_is_counted_outside_comments_and_definitions_only() {
        use dla_core::harness::choice_calls_in;
        let text = "def dla_choice(key, slot, n):\n    pass\n# dla_choice(key, 0, 2)\ndef unit(i, key):\n    a = dla_choice(key, 0, 3)\n    b = x.dla_choice(key, 1, 2) + my_dla_choice(key, 2, 2)\n    return dla_choice(key, 1, 2)\n";
        assert_eq!(choice_calls_in(text, "dla_choice"), 3);
        assert_eq!(
            choice_calls_in(
                "fn choice(k: u64) {}\n// choice(1)\nlet a = choice(k, 0, 2);",
                "choice"
            ),
            1
        );
    }
    #[test]
    fn the_unit_skeleton_parses_unfilled_in_python_node_and_rust() {
        use dla_core::{harness::unit_skeleton, runtime::Runtime};
        let py = format!(
            "{}\ndef unit(i, key):\n{}    raise NotImplementedError('x')\n",
            choice_block(PY_DRIVER),
            unit_skeleton(Runtime::Python)
        );
        let _ = run_choice_program("s.py", &py, &[&["python3", "-m", "py_compile", "s.py"]]);
        let node = format!(
            "{}\nfunction unit(i, key) {{\n{}  throw new Error('x');\n}}\n",
            choice_block(NODE_DRIVER),
            unit_skeleton(Runtime::Node)
        );
        run_choice_program("s.cjs", &node, &[&["node", "--check", "s.cjs"]]);
        let rs = format!(
            "use std::sync::atomic::{{AtomicU64, Ordering::Relaxed}};\n{}\nfn unit(i: u64, key: u64) {{\n    let _ = i;\n{}    todo!(\"x\")\n}}\n",
            choice_block(RUST_DRIVER),
            unit_skeleton(Runtime::Rust)
        );
        run_choice_program(
            "s.rs",
            &rs,
            &[&[
                "rustc",
                "--edition",
                "2021",
                "--crate-type",
                "lib",
                "-A",
                "warnings",
                "-o",
                "libs.rlib",
                "s.rs",
            ]],
        );
    }
}
