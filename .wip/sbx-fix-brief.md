# Brief: two fixes for 1.0.0-rc.3 (sandboxed tools directory; capture-first with no capture tools)

Repository: /home/user/dla (Rust workspace + plugin). Work in the working tree on branch `main`.
Do NOT commit, push, or create branches. Use the shared `target/` (plain `cargo` in /home/user/dla).

## Background (verified facts)

1. DLA installs analyzers with `dla install <backend>` into `$DLA_DATA_DIR/tools`
   (`crates/dla-core/src/paths.rs` `tools_dir()`, `ToolCtx::tools_dir()` in
   `crates/dla-core/src/toolctx.rs`). `bin/dla` exports `DLA_DATA_DIR` = the plugin's data
   directory, which Claude Code keeps under its configuration directory
   (`~/.claude/plugins/data/dla-*`, or under `$CLAUDE_CONFIG_DIR`).
2. Probed with Claude Code 2.1.339: in a session with the sandbox on, a sandboxed Bash command
   cannot create a file or directory anywhere under `<config dir>/plugins/data`, even with that
   directory listed in `sandbox.filesystem.allowWrite` ("Read-only file system"), both with
   `CLAUDE_CONFIG_DIR` set and at the default `~/.claude`. A directory outside the config dir on
   the same list was writable. The project directory (the session's working directory) is
   writable in a sandboxed session: DLA already writes its runs to `<project>/.dla/<run-id>/`.
3. So in a sandboxed session every `dla install` fails at `lock_tools`
   (`crates/dla-backends/src/install.rs`): "cannot lock the tools directory: ... Read-only file
   system". `lock_tools` fails before `keep_missing` runs, so the coverage manifest does not even
   record that the install failed.
4. A real unattended C# run then stalled: H1's heap residual (open item O1) had no summarized
   capture; `dla harness run H1 --capture alloc,heap` wrote 0 files ("the .NET helper is not
   installed"); `dla harness gen --driver --next` was refused `capture-first`
   (`crates/dla-cli/src/harness_cmd.rs`, from `dla_core::gate::uncaptured_residuals`), and the
   run aborted with 102 of 117 ranked candidates never targeted. An existing rule parks a capture
   item after TWO capture runs with the same driver that wrote no file
   (`crates/dla-core/src/tool_failed.rs` `capture_failure`, `TWICE`), but a capture whose tools
   cannot be installed can never succeed, and nothing parks it on that ground.

## Fix A: a tools directory a sandboxed session can write

Goal: `dla install` works in a sandboxed session, and every reader finds what was installed,
wherever it went.

Design (follow it unless the code shows a concrete reason not to; if you deviate, say why in
your final report):

- In `crates/dla-core/src/paths.rs` add a testable resolver, e.g.
  `resolve_tools_dirs(env, project: Option<&Path>, writable: &dyn Fn(&Path) -> bool) -> ToolsDirs`
  with `ToolsDirs { install: Option<PathBuf>, search: Vec<PathBuf>, note: Option<String> }`:
  - `$DLA_TOOLS_DIR` (new, non-empty) wins: install there; search it first, then
    `$DLA_DATA_DIR/tools` if that exists and differs.
  - Else primary = `$DLA_DATA_DIR/tools`. When `writable(primary)`: install = primary; search =
    primary, then the project fallback if it exists (tools installed earlier in a sandboxed
    session stay visible when the sandbox is off).
  - Else, when the project is known: install = `<project>/.dla/tools` (use the existing
    `DLA_DIR` constant for `.dla`); search = that, then primary if it exists (tools installed
    earlier outside the sandbox, or with the sandbox's permission, stay visible). `note` says in
    one sentence that the plugin data directory is not writable here (a sandboxed Claude Code
    session keeps its configuration directory read-only), so tools go to the project's
    `.dla/tools` and serve only this project.
  - `$DLA_DATA_DIR` unset and no `$DLA_TOOLS_DIR`: unchanged behaviour (no install dir;
    `dla install` refuses as today). Do not change what an unset `DLA_DATA_DIR` means.
  - The real `writable` check: `create_dir_all(dir)` then create and remove a small probe file
    in it (name it so it cannot collide, e.g. with the pid); true only if both succeed. Tests run
    as root, where permission bits do not stop writes, so unit tests must inject `writable`.
- `ToolCtx::tools_dir()` keeps returning the install directory (so `dla install` and its lock
  use it); add `ToolCtx::tools_dirs()` (search list) and a way to get the note. Keep
  `paths::tools_dir()` callers working; a context-free caller may pass `project: None` or the
  project it knows.
- Update EVERY reader of the tools directory to search the list (grep for `tools_dir`,
  `DLA_DATA_DIR`, `TOOLS_SUBDIR`, `resolve_dotnet_tools`, `.join("tools")` across `crates/*/src`).
  Known readers: `crates/dla-backends/src/fsx.rs` `ToolEnv` (`find_program`, `jar_dir`, and
  anything else using `tools_dir`), `crates/dla-backends/src/adapters/jvm.rs`,
  `crates/dla-backends/src/sweep.rs`, `crates/dla-backends/src/install.rs` (the post-install
  re-check must look in the install dir), `crates/dla-workload/src/harness/run.rs` (the .NET
  tools passed to the agent: pick the first search dir where `resolve_dotnet_tools` succeeds),
  `crates/dla-workload/src/harness/run/tool.rs` `find_tool`,
  `crates/dla-workload/src/harness/capture.rs` `dotnet_helper_from_env` (reads `DLA_DATA_DIR`
  directly), `crates/dla-cli/src/summarize/exec.rs`, `crates/dla-cli/src/summarize/mod.rs`
  (`availability`), `crates/dla-cli/src/summarize_cmd.rs`, `crates/dla-cli/src/attach_cmd.rs`,
  and anything in `crates/dla-probe` that looks for installed tools. Do not leave a reader that
  only looks at `$DLA_DATA_DIR/tools`.
- `.dla/tools` must not be mistaken for a run: check every place that lists or cleans entries
  of `<project>/.dla/` (run listing, `current`, thinning/cleanup, gitignore handling) and make
  sure a `tools` directory there is left alone. `.dla` is already skipped by scans and scratch
  copies (`crates/dla-workload/src/model.rs` `SKIP_DIRS`, `harness/scratch.rs`,
  `crates/dla-backends/src/fsx.rs`); confirm, do not assume.
- The `dla install` JSON summary keeps `tools_dir` (the install dir) and adds the note when the
  fallback was used.
- Install hints that say "put it in $DLA_DATA_DIR/tools/bin" may stay; if you touch them, make
  them true for both places.

Tests (they must fail without the fix; say which ones you saw fail first):
- `paths.rs` unit tests for every branch of the resolver with an injected `writable`.
- A test that a tool installed into the fallback is found by `ToolEnv::find_program` (and the
  .NET tools resolution used by the harness) when the primary is not writable, and that a tool
  in the primary is still found when the install dir is the fallback.
- A CLI-level test (pattern: existing tests in `crates/dla-cli/tests/` that set
  `DLA_DATA_DIR`) is welcome if you can make the primary unusable without root tricks (e.g.
  `DLA_DATA_DIR` pointing below a regular FILE, so `create_dir_all` fails even as root). Use
  that trick for any real-filesystem test of the read-only case.

## Fix B: a capture whose tools cannot be installed must not stop the run

Goal: when the capture that `capture-first` asks for cannot be made because its tools are not
installed and their install failed, the residual item is parked (it stays in the final gate as
a `tool_failed`-style item with a clear cause) and `dla harness gen --driver --next` goes on.

Design:
- `dla install`: every failure, including the tools-directory lock failure and the
  "DLA_DATA_DIR is not set" refusal, records the backend as missing in the run's coverage
  manifest with a reason that starts "install failed: " (as `keep_missing` already does for
  other failures). A later successful install of that backend overwrites it (it already sets
  `ran` for `dotnet-diagnostics`; check what other backends record on success).
- Map, from the code, which capture kinds of which runtime need which installable backend
  (at least: dotnet heap and alloc need `dotnet-diagnostics`; check JVM, native, Go, Node,
  Python, Rust and record what you find in your final report).
- In `dla_core::gate::uncaptured_residuals` (or `tool_failed`), park the item when every
  backend its capture needs is recorded with a failed install in this run and no later
  successful install, even if no capture run has been made, or after a single capture run that
  wrote no file because the tools were missing. The parked text names the backend and the first
  line of the install failure, says the capture is not asked for again until
  `dla install <backend>` succeeds, and the item becomes live again once the install succeeds.
  The two-run rule stays as it is for every other cause.
- When a needed backend has never been tried (no record), `capture-first` keeps refusing, but
  its fix text should start with `dla install <backend>` before the capture command, so the
  model installs first. Keep the existing fix text otherwise.
- Look at how the final gate, `dla run status`, the report (`Open items`) and the abort
  refusal show parked items (`parked_items`, `gate.rs` around the `parked` handling) and make
  the new cause read correctly in each. Do not change other gate behaviour.

Tests (must fail without the fix): unit tests next to the existing parked-capture tests in
`crates/dla-core/src/gate.rs` (an install failure parks; a later successful install unparks;
a never-tried backend does not park and the fix names `dla install`); a CLI test (see
`crates/dla-cli/tests/growth_first.rs` and others that assert `capture-first`) where `harness
gen --next` is refused before and goes on after the failed install is recorded; an install test
that a lock failure is recorded in coverage.

## Docs

- `docs/VERIFY.md`, section "C# on a real project": the rows "With Claude Code's sandbox on,
  `dla install` cannot write its tools directory" and "A failed install of the capture tools
  stops the rest of the run" become `corrected`: keep the Evidence, and write the Resolution as
  what DLA does now and the tests that cover it (name them). Leave the third row (alloc test in
  a harness that never drives its writer) open and untouched.
- `README.md`, section "C# on a real project", last bullet: keep the account of what happened in
  the run, and change the final sentence so it says both defects are fixed in 1.0.0-rc.3 (one
  short clause each: where tools go in a sandboxed session; a capture whose tools could not be
  installed no longer holds the run). Keep the bullet short.
- `skills/detect-leak-anywhere/references/dotnet.md` (Data layout line) and any other place in
  `skills/`, `docs/`, `README.md` that says where `dla install` puts tools: say that in a
  sandboxed session they go to `<project>/.dla/tools`, and document `DLA_TOOLS_DIR` where
  environment variables are documented (grep for `DLA_DATA_DIR` in docs/skills/README).
- House style for every text you write (docs, comments, refusal and limitation strings): plain
  declarative sentences, specific facts, no marketing words, no em dashes, no bold, no
  exclamation marks; match the surrounding text. Comments explain why, not what.

## Rules

- Never skip, disable, ignore or weaken a test to make it pass.
- Do not edit answer keys or fixtures' READMEs or projects under `bench/`.
- Never name any real third-party project in the repo. Never mention "REA".
- No attribution of any AI tool or model anywhere in the repo.
- Run before you finish: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test -p dla-core`, `cargo test -p dla-backends`, `cargo test -p dla-workload`, and the
  `dla-cli` tests you touched plus `cargo test -p dla-cli --test skill_text`. If a long run is
  needed, run it in the foreground with a long timeout; do not start background processes you
  do not wait for. Kill only processes you started, by PID.
- Final report: the files changed, the design as built (and any deviation with the reason), the
  capture-kind to backend map you found, every test added and whether you saw it fail without the
  fix, and the exact commands you ran with their results.
