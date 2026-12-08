# Brief: say when a .NET capture failed because Unix sockets are blocked

Repo: /home/user/dla (branch main, uncommitted work in progress: leave it, add to it; do NOT commit, stash or reset).

## Established facts (do not re-investigate)
In Claude Code's sandbox on Linux (default settings), creating a Unix socket fails with EPERM
("Operation not permitted"). The .NET runtime's diagnostics server needs one, so
`dla harness run H1 --capture heap` on a .NET harness writes no file. The run record's
limitations then read, e.g.:

    p1-native: heap capture failed: createdump exited 255: [createdump] Invalid process id: open(/proc/439/mem) FAILED ...
    dotnet in-run heap capture failed: dotnet-dump collect exited 255: Unable to connect to Process 439. Please verify that <TMPDIR>/ is writable by the current user. ...
    --capture heap: no file was written

The "verify that TMPDIR is writable" text misleads: TMPDIR is writable. With the Claude Code setting
`sandbox.network.allowAllUnixSockets: true` the same capture writes its files and
`dla summarize heap-graph` works (checked).

## The change
In `crates/dla-workload/src/harness/run.rs`, `record_capture_coverage` already adds, for a .NET
capture kind that wrote no file while the tools cannot be found, the line from
`dla_core::tool_failed::capture_tools_missing_line`. Add a sibling case: when a .NET capture kind
(same test: `capture_backends(manifest.runtime, &blocked)` contains `DOTNET_DIAGNOSTICS`) wrote no
file, the tools ARE found, and a Unix socket cannot be created here, push one more limitation:

    --capture: this environment blocks Unix sockets, which the .NET diagnostic tools need (in a sandboxed Claude Code session, set sandbox.network.allowAllUnixSockets to true, or run the capture outside the sandbox)

- Put the text in a function next to `capture_tools_missing_line` in
  `crates/dla-core/src/tool_failed.rs` (e.g. `capture_sockets_blocked_line()`), with a short doc comment.
  Do NOT make the two-run parking rule skip these runs: the capture really fails here, and parking
  after two runs is right.
- The socket check: a small function (dla-workload or dla-sample, wherever a helper like this fits)
  that, on unix, binds a `std::os::unix::net::UnixListener` at
  `std::env::temp_dir()/dla-socket-probe-<pid>-<counter>`, removes the file, and returns true only
  when the bind fails with `ErrorKind::PermissionDenied` (EPERM and EACCES both map there). Any other
  error or success → false. On non-unix → false. Make the decision testable without a sandbox:
  inject the check (e.g. a bool or closure parameter on an inner function) so a unit test can
  drive both answers.
- Tests:
  1. The socket check returns false here (sockets work in the test environment) and leaves no file.
  2. The decision: with the check answering "blocked", a .NET heap capture that wrote no file with
     tools found gets the new line; with "not blocked" it does not; with tools missing the existing
     tools-missing line is written and the socket line is not (the tools line already explains it).
     Follow the style of the existing tests around `record_capture_coverage` /
     `capture_tools_missing_line` (grep for them, including in `crates/dla-cli/tests/`).
- `skills/detect-leak-anywhere/references/dotnet.md`, section "## Install" or the capture section,
  one or two short plain sentences: in a sandboxed Claude Code session on Linux a .NET capture
  writes no file because the sandbox blocks the Unix sockets the tools use; the run record then says
  so; tell the user the setting (`sandbox.network.allowAllUnixSockets`) — it lets sandboxed commands
  use any Unix socket, so it is the user's choice — and go on: after two capture runs that write no
  file the capture is parked as `tool_failed`. Match the file's style.

## Rules
- No attribution of any kind anywhere (no AI/model names, no Co-Authored-By). Never name any
  third-party project. Do not commit.
- Don't touch bench fixtures, README.md or docs/VERIFY.md (I do those).
- Shared `target/` only. Never kill processes by name.
- Run `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test -p dla-core -p dla-workload` and the dla-cli tests that touch capture limitations
  (grep `crates/dla-cli/tests` for `no file was written` and `tools it needs`), with
  `env -u _JAVA_OPTIONS` (a known container issue otherwise breaks one JVM test).
- Report: files and functions changed (file:line), tests added (names), the dotnet.md text and
  where, and the test/clippy results with counts.
