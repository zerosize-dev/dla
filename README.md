![DLA, Detect Leak Anywhere: a Claude Code plugin for evidence-gated memory leak diagnosis. A growth series shows a leak that keeps rising, confirmed, beside a warm-up that levels off on a plateau.](.github/social-card.png)

# DLA: Detect Leak Anywhere

DLA is a Claude Code plugin that diagnoses memory leaks in JVM, Go, Rust, Node.js/TypeScript, Python,
C#/.NET and native code. It shows its work: every finding rests on recorded evidence, and what
the evidence does not support is reported as unresolved, with what would resolve it.

- **Diagnosis with explanation.** A finding cites the measurements behind it, names the holder that
  keeps the memory alive, and says whether each claim was observed or inferred.
- **Never edits project source.** DLA reads your code and writes only under `.dla/` in the project.
  It can describe the kind of repair a leak needs. It does not apply one.
- **Local only.** DLA works with code, builds and artifacts on your machine. It never connects to
  deployed environments, and the `dla` binary contains no network code.

## Install and use

From the Claude Code prompt:

```
/plugin marketplace add zerosize-dev/dla
/plugin install dla@zerosize
```

Or from a shell:

```
claude plugin marketplace add zerosize-dev/dla
claude plugin install dla@zerosize
```

Then start a session and run `/dla:detect`, or describe the memory problem and let the skill
trigger. DLA asks once for the permissions the run may use (see below), then works within its time
budget: 60 minutes to start with, sized to the project up to 3 hours. The report ends up in
`.dla/<run>/report.md` in your project.

## What a run does

You can start from a repository, a running local process, captured heap dumps, or only a symptom.
By default the repository you are in is the target.

A static sweep and a census of long-lived holders produce a ranked list of candidates. DLA then
copies the project to a scratch directory, builds a loop harness and measures how memory grows.
Statistics and an allocation test separate a leak from warm-up and caches. A finding is confirmed
only from a growth series that passed the gate and a refuted non-leak explanation. A second agent
that sees only the evidence, not the first agent's conclusions, then re-derives each confirmed
finding. If the project has several runtimes, each gets its own worker.

A small Rust binary, `dla`, keeps the evidence ledger and refuses conclusions the evidence does not
support. The skill drives the investigation. The binary decides what may be recorded.

## Reading the report

Read a report as a ranked list of where memory is kept, not as a single verdict. Some places were
measured and some are only listed. The open items at the top say what would resolve them, and
findings closed for lack of time say how many more minutes they would need, so a longer budget is
often the next step. A report marked `INCOMPLETE` is explained in
[docs/reference.md](docs/reference.md#gates-hooks-and-integrity).

## Found with DLA

Memory leaks in open-source projects that were found with DLA, with their upstream fixes.

- [Spring Boot Admin](https://github.com/codecentric/spring-boot-admin) server: the client that
  talks to registered instances kept a connection pool for every instance address it had reached,
  so each instance that went away (a restarted or rescaled pod, for example) left its pool and
  idle connections behind. Fixed in
  [codecentric/spring-boot-admin#5949](https://github.com/codecentric/spring-boot-admin/pull/5949),
  merged November 2026.
- [axios](https://github.com/axios/axios) HTTP adapter: HTTPS requests sent through a proxy kept
  one tunneling agent for each proxy address and set of credentials and never dropped any, so
  per-user or rotating proxy credentials grew memory for the life of the process and kept old
  credentials in memory. Fix proposed in
  [axios/axios#11513](https://github.com/axios/axios/pull/11513) (the caches keep the 100 most
  recently used agents), under review.

## Results on unseen projects

We ran DLA unattended on five open-source projects (Python, Go and TypeScript) it had never been
run on or tuned for, each at the last release before the upstream fix of one reported leak. The
answer keys were written before the runs and not read until all five had ended. A run counts as a hit when a finding names the
documented leak, ends confirmed and is among the first three in the report. One run of five was a
hit, and four of five found the leak in some state. A separate run on a C# library for ASP.NET
Core was a hit. The blind verifier agreed with both hits.

These runs used builds from before 1.0, and five runs are a small sample, so read them as a sign
of what a run can do rather than as a find rate. The runs and their grading are in
[docs/VERIFY.md](docs/VERIFY.md#held-out-find-rate), and the C# run is
[there too](docs/VERIFY.md#c-on-a-real-project).

## Permissions and privacy

DLA asks for one consent per run. It covers privilege tiers 1 to 4:

1. Build and run project code in a scratch copy.
2. Observe a running local process DLA did not start.
3. Debugger or kernel level access.
4. Capture memory contents (heap dumps, heap snapshots). The output may hold secrets.

Seeing raw values is a separate consent. By default values are shown as shapes: length, character
pattern and a salted hash. See
[safety-and-effects.md](skills/detect/references/safety-and-effects.md) for the details. An
unattended runner can give the consent through the environment (`DLA_CONSENT_TIERS`); see
[docs/reference.md](docs/reference.md#static-analyzers).

## Settings

The plugin has three optional settings, asked for at install time or changed later with
`/plugin configure`:

- value redaction (`shapes` by default);
- the highest privilege tier DLA may offer (default 4);
- the time budget for a run: `auto` by default, which starts at 60 minutes and is sized to the
  project, up to 3 hours. A fixed value such as `45m` or `2h` is never resized.

## Requirements

- Claude Code 2.1.94 or later. From 2.1.295 on, a gate hook that fails blocks the call instead of
  letting it through.
- One of the supported platforms:

| Platform | Target |
|---|---|
| macOS, Apple silicon | `aarch64-apple-darwin` |
| macOS, Intel | `x86_64-apple-darwin` |
| Linux x86-64 | `x86_64-unknown-linux-musl` |
| Linux ARM64 | `aarch64-unknown-linux-musl` |
| Windows | `x86_64-pc-windows-msvc` |

- On Windows, Git for Windows: the plugin's hooks and the `bin/dla` shim run in Git Bash.
- DLA installs the analysis tools a run needs once you consent, and reports any it cannot install
  as missing, with the command to install it. Node.js is needed only for memlab, and JDK 21 only
  for Eclipse MAT.
- Claude Code's sandbox works with two caveats: tools are installed into `<project>/.dla/tools`, and
  a .NET heap capture needs Unix sockets allowed. Both are covered in
  [docs/reference.md](docs/reference.md#dynamic-measurement).

## The `dla` binary

On session start the plugin fetches the `dla` binary from the GitHub release that matches the
plugin version, checks its SHA-256 checksum and installs it. This happens once per version. If the
download fails, the session keeps running and the hook prints where the binary belongs. Offline or
on an unsupported platform, put a binary at that path or set `DLA_BIN` to its full path.
[docs/reference.md](docs/reference.md#how-the-binary-is-fetched) has the details.

## Run data

Each run lives in `.dla/<run-id>/` in your project. DLA adds `.dla/` to `.gitignore` the first time.
Run data can hold paths and excerpts of your code, and scratch copies can be large. Delete the run
directory when you are done.

## Limits

DLA cannot see everything. [What DLA cannot see](docs/what-dla-cannot-see.md) lists the blind
spots. Open questions and unverified details are tracked in [docs/VERIFY.md](docs/VERIFY.md).

## Development

Building needs Rust 1.89 or later.

```
cargo build --release -p dla-cli          # produces target/release/dla
cargo test --workspace
cargo run -p dla-cli -- schema --check    # JSON Schemas under schemas/ are up to date
claude --plugin-dir .                     # try the plugin from this checkout
claude plugin validate . --strict         # manifests, skill, agents and hooks
```

With `--plugin-dir`, the `bin/dla` shim falls back to `target/release/dla` and then
`target/debug/dla`, so a local build is picked up with no further setup.

```
.claude-plugin/   plugin and marketplace manifests
skills/           the detect skill (/dla:detect) and its references
agents/           worker and verifier subagents
hooks/            SessionStart hook and downloader, SubagentStop and PreToolUse gates
bin/dla           shim that locates and runs the binary
crates/           Rust workspace
schemas/          generated JSON Schemas
docs/             blind spots, verification backlog, reference
harness/          templates for the per-runtime agents, shims and loop drivers
bench/            benchmark fixtures, runner and graders
tests/shim/       tests for the shim and downloader
```

The benchmark is described in [bench/README.md](bench/README.md) and the harness templates in
[harness/README.md](harness/README.md). To release, tag `v<version>`; the version must agree in
`Cargo.toml`, `plugin.json` and `marketplace.json`. Every `dla` command, the hooks, the integrity
seals and the release details are in [docs/reference.md](docs/reference.md).

## License

Dual-licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option
(`MIT OR Apache-2.0`).
