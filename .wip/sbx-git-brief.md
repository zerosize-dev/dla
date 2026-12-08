# Brief: DLA's `dotnet build` commands must not query git

Repo: /home/user/dla (branch main, uncommitted work in progress: leave it, add to it; do NOT commit, stash or reset).

## The defect (established, do not re-investigate)
Inside Claude Code's sandbox, every `dotnet build` of a project inside a git repository fails:

    Microsoft.Build.Tasks.Git.targets(25,5): error : Error reading git repository information:
    Access to the path '<project>/.gitmodules' is denied.

The sandbox puts an unreadable placeholder at `<project>/.gitmodules`; the .NET SDK's SourceLink
git tasks read it. Building with the MSBuild global property
`-p:EnableSourceControlManagerQueries=false` fixes it (checked in the sandbox for the
dotnet-diagnostics helper and for a user project), and the same switch is harmless outside a
sandbox and on a project that sets `ContinuousIntegrationBuild=true` (checked). Only that
property is needed; do not add `EnableSourceLink=false` or others.

## The change
1. One shared constant in dla-core, e.g. in `crates/dla-core/src/runtime.rs` (or another module
   that fits better), with a doc comment saying why (the sandbox placeholder; the SDK's git
   queries only add source-control metadata DLA never uses):
   `pub const DOTNET_NO_GIT_QUERIES: &str = "-p:EnableSourceControlManagerQueries=false";`
2. Add it to EVERY `dotnet build` (and any `dotnet test`/`publish`/`msbuild`/`restore` that builds)
   that DLA's product code launches. Known sites — confirm there are no others by searching
   product code (not tests) in crates/ and bin/:
   - `crates/dla-backends/src/install.rs` ~line 434: the dotnet-diagnostics helper build.
   - `crates/dla-probe/src/build.rs` `dotnet_plan` (~line 94): the probe's build of the user's project.
     Its `line()` text is asserted in tests (~lines 550, 584, 589, 601): update those expectations
     to the new command; do not delete or weaken them.
   - `crates/dla-workload/src/harness/commands.rs` `dotnet_build` (~line 1045).
   - `crates/dla-workload/src/harness/gen.rs` `run_dotnet_build` (~line 1391), the agent build.
3. Tests: at each site, a unit test (or an added assertion in an existing test) that the built
   command carries `DOTNET_NO_GIT_QUERIES`. Keep tests small; follow the style of neighbours.
4. `skills/detect-leak-anywhere/references/dotnet.md`: where it tells the model how to build or
   run .NET code itself (if anywhere), add one short sentence: in a sandboxed session a
   `dotnet build`/`dotnet test` of a project in a git repository fails with "Error reading git
   repository information ... .gitmodules is denied"; add `-p:EnableSourceControlManagerQueries=false`.
   Plain, short sentences like the rest of the file. If there is no fitting place, add it at the
   most relevant spot and say where.

## Rules
- No attribution of any kind anywhere (no AI/model names, no Co-Authored-By). Never name any
  third-party project. Do not commit.
- Don't touch bench fixtures' answer keys, READMEs or projects; don't touch README.md or docs/VERIFY.md
  (I do those).
- Shared `target/` only (default cargo target dir). Never kill processes by name.
- Run: `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, and
  `cargo test -p dla-core -p dla-probe -p dla-backends -p dla-workload`. If a test in
  dla-cli's harness_jvm_coverage fails, that is a known container issue (`_JAVA_OPTIONS`); run it
  with `env -u _JAVA_OPTIONS` to confirm. Also run `cargo test -p dla-cli --test harness_gen` and
  any dla-cli test that asserts a .NET build argv (grep dla-cli/tests for `EnableSource`,
  `"build"`, `dotnet build`).
- Report: every site changed (file:line), every test added or changed, the exact dotnet.md
  sentence and where, and the test/clippy results with counts.
