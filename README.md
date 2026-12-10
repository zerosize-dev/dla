![DLA, Detect Leak Anywhere: a Claude Code plugin for evidence-gated memory leak diagnosis. A growth series shows a leak that keeps rising, confirmed, beside a warm-up that levels off on a plateau.](.github/social-card.png)

# DLA: Detect Leak Anywhere

DLA is a Claude Code plugin that diagnoses memory leaks in JVM, Go, Rust, Node.js/TypeScript,
Python, C#/.NET and native code. It is built around one idea: a diagnosis must come with an explanation
that rests on recorded evidence, and a diagnosis the evidence does not support must say so.

- **Diagnosis with explanation.** Every finding cites the measurements that support it, names the
  holder that keeps the memory alive, and states whether each claim was observed or inferred.
  Anything DLA could not establish is reported as unresolved, with the reason and the step that
  would resolve it. It is never silently dropped.
- **Never edits project source.** DLA reads your code and writes only under `.dla/` in the project.
  It can describe the repair class a leak needs; it does not apply one.
- **Local only.** DLA works with code, builds and artifacts on your machine. It never connects to
  deployed environments, and the `dla` binary contains no network code.

A small Rust binary, `dla`, holds the rules: the append-only evidence ledger, the finding state
machine, the report renderer and the checks that refuse an unsupported conclusion. The plugin's
skill and agents drive the investigation; the binary decides what may be recorded.

For the limits of what a run can establish, read [What DLA cannot see](docs/what-dla-cannot-see.md).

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

## Find rate on held-out projects

How often one unattended run finds a real, documented leak, measured with 0.9.0-preview.24,
before C# support was added (the C# run is in the next section). The test used five
open-source projects that DLA had never been run on or tuned for: three in Python, one in Go and
one in TypeScript on Node.js. Each was checked out at the last release before an upstream fix of
one reported memory leak. The answer key for each leak
(what keeps the memory, the line that adds to it, the operation that triggers it) was prepared
beforehand and kept sealed: nobody working on DLA read it until all five runs had ended.

Each run invoked the plugin's skill by name in a headless Claude Code session with the task "Find
memory leaks in this project." and a note that the run is unattended and consent for privilege
tiers 1-4 and raw values is given; the repository entry path, a 95-minute time budget and a 2-hour wall limit.
The grading rules were written down before any key was read. A run is a **hit** when one finding
names the documented leak, ends confirmed, and is one of the first three findings in the report.

| Measure | Result |
|---|---|
| Hit: the documented leak found, confirmed and among the report's first three findings | **1 of 5** |
| Found: a finding names the documented leak, in any state | 4 of 5 |
| Found and confirmed | 1 of 5 |
| Hit that the blind verifier also agrees with | 1 of 5 |

- Python library: hit. The first finding in the report is the documented holder (a module-level
  cache keyed by parsed nodes that only an explicit clear empties), confirmed from a measured
  growth series about 30 minutes in; the verifier agrees.
- Python client library: found by the holder census only (the exact holder and the line that
  adds to it), ranked 45th in its queue and never measured before the budget ran out.
- Go library: the static goroutine check named the documented goroutine (one per upload, blocked
  forever), ranked 84th of 350 candidates. The run stopped itself after 29 of its 95 minutes
  on a ledger dead end, before measuring it.
- A second Python client library: the documented holder's probe grew 4,160 bytes per iteration
  and passed the growth gate in a loop over the project's own test suite, about an hour in.
  The finding was never targeted (ranked 43rd of 99 candidates) and was closed unresolved when
  the budget ran out.
- TypeScript library: not found. The drivers made only single request/response calls, never the
  long streaming call that triggers the leak. The census listed the function the leak is in, but
  at a different holder and with no mechanism; the two graders counted that row as found, the
  final check did not (counting it gives 5 of 5 found).

The target set before these runs was 2 hits of 5. It was not met. Five runs are a small sample:
1 of 5 fits a true hit rate anywhere from about 0.5% to 72% (95% interval). An earlier blind round
on five other projects, with 0.9.0-preview.7, had 0 hits.

What this means in use: read a report as a ranked list of where memory is kept, some places
measured and some only listed, not as a verdict. In these runs the documented leak was more often
among the listed but unmeasured findings, or among the measured but unresolved ones, than among the
confirmed. A longer budget (each report states how many more minutes the findings it closed for
lack of time would need) and the open items at the top of the report are where to look next. The
runs, the grading and the defects they showed are in
[docs/VERIFY.md](docs/VERIFY.md#held-out-find-rate).

## C# on a real project

C# support was checked once on a real project, in the same way: one unattended run of the code
released as 1.0.0-rc.2 on an open-source C# library for ASP.NET Core that DLA had never been run on
or tuned for, checked out at the last release before the upstream fix of a reported memory leak.
The answer key was written from public sources by a separate agent and nobody working on DLA read
it until the run had ended. The run had the same task, unattended note, entry path and grading rules
as the runs above, the budget DLA sets by itself (3 hours for this project) and a 3.5-hour wall limit.

| Measure | Result |
|---|---|
| Hit: the documented leak found, confirmed and among the report's first three findings | **yes** |
| Found: a finding names the documented leak, in any state | yes |
| Found and confirmed | yes |
| Hit that the blind verifier also agrees with | yes |

- The second finding in the report is the documented holder: a static dictionary that keeps one
  compiled regular expression for every distinct value a request puts into a route placeholder
  and removes none. A driver that called the method holding the adding line directly, with a new
  value each time, made it grow by one entry per call, and it was confirmed 16 minutes into the
  run. A second driver then showed the same growth through the library's public middleware, with
  a new placeholder value per request. The verifier agrees.
- A second place the key lists, a cache of one regular expression per route template, was found
  and grew by one entry per new template in the first driver. It was then refuted by an alloc test
  run in the second driver, which varies placeholder values and not templates, so the cache stayed
  flat there.
- Three other holders were confirmed, one of them disputed by the verifier, which reads it as
  intended. They were not checked against the project's history.
- The run did not finish. It ended after 28 minutes, marked aborted with 102 of 117 ranked
  candidates never targeted. The session ran with Claude Code's sandbox on, and sandboxed commands
  cannot write to the plugin's data directory, where DLA installs its tools: Claude Code keeps its
  configuration directory, which holds it, read-only to them, even when the sandbox settings allow
  writes to a folder inside it. So `dla install dotnet-diagnostics` failed and no heap capture
  could be taken, and DLA then refused new drivers until a capture explained an unattributed heap
  growth. The sandbox also made DLA's own .NET builds fail, because the .NET SDK reads a git file
  that the sandbox blocks; the model found this and turned off the SDK's git queries for the rest of
  the run. All three are defects of DLA, and all three are fixed in 1.0.0-rc.3. In a sandboxed
  session, `dla install` puts its tools in `<project>/.dla/tools`. A capture whose tools could not be
  installed no longer holds the run. DLA's .NET builds no longer query git.

One run is one sample: it shows that the C# path works end to end on a real project, not a find
rate. The details are in [docs/VERIFY.md](docs/VERIFY.md#c-on-a-real-project).

## Status

1.0.1, milestone M6 (archetype labels, strong findings, explanations, gates, hooks and
integrity seals, interventions and the blind verifier bundle, on top of the M5 evidence adapters,
the M4 orchestration and entry paths, the M3 dynamic core, the M2
static sweep, the M1 benchmark and the M0 foundation). What exists today: the data contracts and
JSON Schemas, the ledger and its state machine with the M3 rules (a finding is confirmed only from
a passing growth series and a refuted non-leak explanation, and refuted only by a discriminating
test), the probe, the static sweep, the DLA-owned rules, the holder census, workload discovery,
analyzer installation, the loop harness for JVM, Go, Rust, Node.js, Python, C# and native code,
process sampling, trend statistics, the memory-gap split, the allocator tests, the four entry
paths (repository, running process, heap dumps, symptom only), one worker per runtime with its own
ledger slice and a merge that gates the result, run locking, budgets and abort, attaching to a
running process (jcmd, the Node inspector, memray, heaptrack, the .NET diagnostic tools; goref unverified), the HPROF reader
with dump-series confirmation, the verifier bundle, the plugin skill and agents, the release
pipeline and the benchmark in [bench/](bench/README.md). It also has archetype labels
(`dla ledger label`), strong findings (`dla ledger strong`), checked explanations
(`dla ledger explain`), stage and final gates (`dla gate`), integrity seals on the run files, and
interventions that stub a writer or apply a patch in a scratch copy (`dla intervene`). Expect
breaking changes. The statistical thresholds
are provisional until they are calibrated on new fixtures (M7). Open questions and unverified
details are tracked in [docs/VERIFY.md](docs/VERIFY.md).

Commands:

| Command | What it does |
|---|---|
| `dla run init` | Creates a run under `.dla/` (flags include `--budget`, `--session-id` and `--queue on\|off`: the measurement queue is on by default; off is for fixed policies that cannot write a workload, and the report header says so) |
| `dla run extend <dur>` | Adds time to the run budget (and to every unfinished worker's deadline); records a static run-config evidence record |
| `dla run status` | Shows run id, entry, stage, status, workers, counts, the first blocking items (in worker mode, the worker's own) and a `queue` object per runtime (eligible, settled and pending candidates, the next batch, the batch command, and why the queue is not open when it is not); `next_command` is the batch command while a queue is open |
| `dla run dispatch --workers <rt,...>` | Registers one worker per runtime with an equal share of the remaining budget and prints what each worker needs |
| `dla run abort` | Stops the processes DLA started and runs the cleanup of what it attached to (never kills an attached target) |
| `dla probe [--build]` | Records runtimes, versions, tools on the PATH, privilege facts, test runners and library flags; `--build` also runs each runtime's build and needs tier-1 consent |
| `dla install <backend>` | Installs one static analyzer (see below); on failure prints the exact command and leaves the backend `missing` in coverage |
| `dla sweep --lang <l>` | Runs the available static backends for one runtime and adds each rule hit as a candidate |
| `dla census --lang <l>` | Adds every process-lifetime holder of one runtime as a candidate, with heuristic writers and removers |
| `dla workload discover` | Lists the tests, entry points and dev servers a loop can run, ranked by entry points; unrunnable ones are recorded with a reason |
| `dla harness gen --lang <l>` | Copies the project into a scratch worktree under the run directory and writes a loop harness for a workload (command mode: the workload's own command at growing iteration counts; `--driver`: a loop test with hooks to fill in). `--probe F<n>` (repeatable) and `--next [N]` (the next N pending ranked candidates, at most 8, and then every other pending candidate of the same owner, up to 16 targets in all, marked `sibling_of`) declare targets of the harness, at most 8 asked for per harness (`too-many-targets`); `summary.targets` and a comment block at the top of every driver file list for each target its site, holder, owner, writers, removers, probe and what a unit must do to reach it. Runs nothing and needs no consent |
| `dla harness run <H>` | Builds the harness once, measures every point with a per-runtime agent, shim or driver, and writes one series per key mode (`--mode fresh\|repeated\|both`). `--capture <kinds>\|all` (JVM: heap, histogram, jfr, nonheap; Node: heap, alloc, nonheap; Go: alloc, nonheap; Python: histogram, alloc, nonheap; C#: histogram, heap, alloc) and `--tool valgrind\|heaptrack` (Rust and native) also write raw captures and print the `dla summarize` commands that read them. Tier 1 |
| `dla trend <series>` | Mann-Kendall, Theil-Sen and half-split statistics, the slope gate (counters: every delta at least 1) and a shape for every column; `--against` compares fresh and repeated keys. For every declared target of the harness it also prints a verdict (`grew`, `changed`, `constant`, `not_loaded`, `not_wired`, `executed`, `not_executed`, `unknown`) in `targets` |
| `dla sample --pid <P>` | Samples a running process (memory, threads, descriptors, cgroup figures and runtime counters) into a time series. Tier 1 for a process DLA started, tier 2 for any other |
| `dla gap [<series>]` | Splits process memory into runtime-accounted and unexplained; `--residual --all` writes the residual row of every series that has none (what `--residual` writes for each) and prints one summary; with `--residual`, totals each region's growth, subtracts what confirmed findings explain and opens an item for the rest |
| `dla alloc-test <H>` | Re-runs a harness with extra points and a purge (trim, free-os-memory, gc, ...) and records whether the result favors a leak or a non-leak explanation. Tier 1 |
| `dla ledger add` | Adds a finding, which always starts as `candidate` |
| `dla ledger annotate` | Records the writers and removers the model found for a holder (`--writer file:line`, `--remover file:line`, `--note`) and the holder, owner, region or site when the finding has none; changes no state |
| `dla ledger test\|confirm\|refute` | Moves a finding under test, confirms it, or refutes it, each citing evidence (`--evidence E1,E2`); the ledger refuses the move unless its rules are met |
| `dla ledger resolve` | Dispositions a finding or open item, or answers a checklist item. A candidate that is still pending in an open measurement queue is refused `target-pending` for the reasons `not_exercised`, `no_harness` and `time_budget`; the message names the batch command |
| `dla ledger list [--state <s>] [--limit N] [--all]` | One JSON line per finding in rank order: tier, rank among the eligible candidates, score and the three signals that weigh most in it (`why`), origin, site, holder, owner, writer and remover counts and queue status (`pending`, `settled` with its verdicts, `not-eligible`); read-only |
| `dla ledger close-rest [--remedy <text>]` | Dispositions every open candidate that is not pending in an open queue (`suspected_static_only` with static evidence, else `unresolved`; reason `not_exercised`, or `time_budget` when the queue closed at the floor; `inconclusive` for a candidate a harness that declared it measured, verdict `constant`, `changed` or `executed`), with a remedy built from the finding's history unless given, and prints what it left open and why |
| `dla ledger label <F> --as <ID>` | Labels a confirmed or strong finding with an archetype when the evidence, the holder kind and the refuted look-alikes that archetype requires are recorded; `--suggest` lists what each archetype has and lacks; `--as UNCLASSIFIED --note` is always allowed |
| `dla ledger duplicate <F> --of <G>` | Merges a finding into another finding of the same leak (same worker and runtime, same canonical owner or the same `file:line` site); the duplicate's evidence then counts for the labelled one and the report counts the leak once |
| `dla ledger strong <F> --evidence E..` | Marks a confirmed leak-side finding strong on a second independent class of evidence: a retention record or an intervention that removed the growth |
| `dla ledger explain <F>` | Records a checked explanation (site, holder, who adds, why nothing removes) of a confirmed or strong leak-side finding; the final gate requires one |
| `dla gate check --stage <s>\|--final` | Lists what a stage or the whole run still needs and how to clear each item; a passing stage is recorded. The same list feeds `dla run status`, the report's status line and the stop hooks |
| `dla intervene <H> --finding F (--stub-writer FILE:LINE\|--patch FILE.diff)` | Re-runs a harness in a clone with a writer stubbed out or a patch applied and records whether the growth went away. Tier 1 |
| `dla run reseal --reason "<why>"` | Seals the run files again after a change made outside `dla`; recorded in the ledger and listed in the report (core only) |
| `dla consent` | Records the run's one consent: `--tiers` (privilege tiers 1 to 4), `--raw-values`, `--ceiling`, `--given-by user\|runner`. A second consent in a run is refused |
| `dla ledger done\|merge` | A worker closes its slice; the core merges every slice into the main ledger, dedupes findings, and marks unfinished workers and contradictions as open items |
| `dla bundle <F>` and `dla ledger verify <F>` | Write a finding's evidence without labels or hypotheses for an independent verifier, and record the verifier's site, holder and mechanism against the bundle's hash |
| `dla attach <backend> --pid <P> --op <op>` | Preflight (disk, memory, effects), then a histogram, thread dump, native-memory summary, recording, heap dump or heap snapshot of a process DLA did not start. Tier 2 to 4 by operation |
| `dla correlate <H>` | For a harness with a JNI boundary: compares the slopes of the allocator shim's native site columns with the process footprint and, on a match, adds a cross-boundary candidate to the managed worker. No tier |
| `dla summarize <heap-graph\|type-histogram-diff\|alloc-stack-diff\|non-heap> <files...>` | Reads captured files into bounded evidence: HPROF dumps, class histograms, JFR old-object samples, thread dumps, class loader and native-memory reports, valgrind, heaptrack, dhat and LeakSanitizer output, shim stack groups, descriptor counts, V8 heap snapshots and sampling profiles, Go heap and goroutine profiles and the goroutine leak profile, Python tracemalloc, memray, type counts and resources. A growth column confirms only the finding it is tied to by holder, site or type; `--list` shows the adapters and their tools |
| `dla report` | Renders the report, writes `report.md` and stores its hash in `state.json` |
| `dla schema` | Writes or checks the JSON Schema files |

### Dynamic measurement

The dynamic commands run project code, so they sit behind the privilege tiers. One consent per run
covers a set of tiers, and tiers escalate by intrusiveness:

| Tier | Covers | Used by |
|---|---|---|
| 1 | Build and run project code in a scratch copy under the run directory (builds, tests, harness loops, preload agents, allocator shims, in-process probes), and install analyzers | `dla probe --build`, `dla install`, `dla harness run`, `dla alloc-test`, `dla sample` of a process DLA started |
| 2 | Observe a running local process DLA did not start (`/proc` sampling, jcmd attach, Node inspector, Python remote exec, a Go pprof endpoint, `dotnet-gcdump` and `dotnet-counters` attach) | `dla sample --pid` of another process, `dla attach` histograms, thread dumps, native-memory summaries, JFR and Node memory figures |
| 3 | Debugger or kernel level (ptrace attach, eBPF, perf, valgrind on a foreign pid; `harness run --tool valgrind` is tier 1) | `dla attach` with memray, heaptrack, goref or bpftrace (Linux, root) |
| 4 | Capture memory contents (heap dumps, heap snapshots, core dumps); outputs may hold secrets | `dla attach jcmd --op heap-dump`, `dla attach node-inspector --op heap-snapshot`, `dla attach dotnet --op heap-dump` (`dotnet-dump`, read by the ClrMD helper) |

Seeing raw values in summaries is a separate consent (`--raw-values`). The details, including the
effects statement `dla sample --pid` prints before it starts, are in
[safety-and-effects.md](skills/detect/references/safety-and-effects.md).

In a sandboxed Claude Code session on Linux or WSL2, a .NET capture of a harness writes no file.
The .NET diagnostic tools reach the process over a Unix socket, and the sandbox blocks Unix sockets.
The run record then says so. Setting `sandbox.network.allowAllUnixSockets` to `true` in Claude
Code's settings lets the capture work. It also lets every sandboxed command connect to any Unix
socket, which weakens the sandbox, so the choice is yours. Without it, the capture is parked after
two runs that write no file, and the run goes on. This was checked with a heap capture on Linux;
macOS was not checked.

`dla harness gen` never edits project source: it writes a scratch copy of the project and the
harness (manifest, probes, agent files, generated driver) under `.dla/<run>/harness/H<n>/`, and
`dla harness run` writes the logs, raw agent output and series there and under
`.dla/<run>/series/` and `trend/`. The scratch copy can be large; delete the run directory when you
are done. The harness templates for each runtime are in [harness/](harness/README.md); the columns,
the slope gate and the ledger rules are in
[evidence-and-report.md](skills/detect/references/evidence-and-report.md). A worked
example on a small Python project:

```
dla run init && dla probe && dla sweep --lang python && dla census --lang python
dla workload discover
dla harness gen --lang python            # H1, command mode
dla harness run H1                       # S1
dla trend S1                             # passed columns and their candidates
dla ledger add --sibling-of F4 --origin hypothesis --hypothesis N-WARM \
    --refute-if "growth continues over the extra cycles" --evidence E12
dla ledger list --state candidate        # the candidates in rank order
dla harness gen --lang python --driver --next   # H2: the next ranked candidates as targets
dla harness run H2 --mode both           # after filling setup and unit of the driver
dla trend S2                             # verdict per target: grew, constant, not_executed, ...
dla ledger close-rest                    # when no queue is open
dla ledger test F4 --evidence E10        # the harness run evidence
dla alloc-test H1 --finding F4           # plateau and purge tests: favors leak
dla ledger refute F4.n1 --evidence E13   # the non-leak sibling loses
dla ledger annotate F4 --holder static/global
dla ledger confirm F4 --evidence E12     # the trend evidence that passed the gate
```

### Static analyzers

`dla sweep` drives these backends, listed per runtime in `data/detectors/<lang>.toml`. Each rule is
marked verified or not; unverified ones are tracked in [docs/VERIFY.md](docs/VERIFY.md). The `dla`
backend is built into the binary: Rust rules over tree-sitter syntax trees, with no external tool.

| Runtime | Backends |
|---|---|
| JVM | Error Prone, SpotBugs, detekt, CodeQL, Sonar |
| Go | staticcheck, golangci-lint, go vet |
| Rust | RAPx (`cargo +nightly rapx check -m`) |
| Node.js/TypeScript | ESLint with rxjs-x and typescript-eslint |
| Python | ruff, pylint, CodeQL |

`dla install <backend>` has one recipe per backend. Self-contained analyzers go into the plugin data
directory (`<data>/tools`), language tools go through the project's own package manager, and nothing
is ever written into project source. Run it for the backends `dla probe` reports as missing, after
tier-1 consent. A sandboxed Claude Code session keeps the plugin data directory read-only, so there
`dla install` puts the tools in `<project>/.dla/tools` instead (the summary says so in
`tools_dir_note`); they serve only that project. `DLA_TOOLS_DIR=<dir>` names the install directory
and wins over both (a relative path is taken against the working directory). Every command that
looks for installed tools searches the install directory first and the other one after it when it
exists. GitHub release downloads and Docker are not assumed: a recipe that cannot run in your
environment prints the exact manual command and the backend stays `missing` in `coverage.json`,
with the install hint.

CodeQL and Sonar notes: CodeQL needs its query bundle, a large download that must be extracted
locally; when that is not possible the backend stays a recorded gap. Sonar needs a running server,
so its rules (`S5164`, `S2095`) are listed but unverified, and the backend is `missing` unless you
provide one.

Headless consent: an unattended runner can give consent through the environment instead of a
question to the user. If `DLA_CONSENT_TIERS` is set (`1-4`, or a list such as `1,2,3`) when
`dla run init` runs, the run starts with that consent, recorded as given by the runner;
`DLA_CONSENT_RAW_VALUES` set to a true value also allows raw values. An invalid
`DLA_CONSENT_TIERS` makes `dla run init` fail.

## How a diagnosis runs

The skill first picks an entry path from the request: a repository, a running local process,
captured heap dumps, or only a symptom. The repository it was started in is the target unless the
request names another one; with no source there and nothing named, it asks once and, when nobody
can answer, records the target as unresolved and stops rather than guessing. `dla run init --entry
repository|process|artifact|symptom` starts the run. When the probe finds two or more runtimes,
`dla run dispatch --workers jvm,rust` gives each runtime a share of the time budget and the skill
starts one `dla:worker` subagent per runtime in one turn; each worker writes its own ledger slice
(`dla --worker <name> ...`). The core waits, runs `dla ledger merge` (duplicates, contradictions
and unfinished workers become open items, so a killed worker leaves the run INCOMPLETE), then has a
blind `dla:verifier` subagent re-derive site, holder and mechanism from `dla bundle <finding>` for
each confirmed finding, and renders `dla report`. With one runtime the core does stages 3 to 8
itself (no dispatch); the verifier bundle step still applies to every confirmed finding.
A heap-dump-only run needs a series of at least three dumps of one process to confirm anything,
and never claims a source line. The stage detail, failure recovery and per-runtime notes are in
[skills/detect/references/](skills/detect/references/).

## Install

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

Then start a session and run `/dla:detect`, or describe a memory problem and let
the skill trigger.

The plugin has three optional settings, asked for at install time or set later with
`/plugin configure`: value redaction (`shapes` by default), the highest privilege tier DLA may
offer, and the default time budget for a run (`auto`). Claude Code does not export these to the
Bash tool, so the skill passes them to `dla` as arguments (for example `--budget`). The binary has
a default only for the time budget: `auto`, overridable with `--budget` or the
`DLA_DEFAULT_BUDGET` environment variable. `auto` starts at 60 minutes and is sized to the project
by the first passing gate check at the sweep stage or later (in a dispatched run each worker's
first passing check may raise it until every worker has settled): `20 + 15 x runtimes + 3 x
candidates` minutes, between 60 minutes and 3 hours. A fixed value (`90s`, `45m`, `2h`) is never
resized, and `dla run extend <dur>` adds time to either. The other two settings reach `dla` only through the
skill.

On Windows, install Git for Windows: the plugin's hooks run in Git Bash, and so does the `bin/dla`
shim.

### Local development

```
cargo build -p dla-cli
claude --plugin-dir .
```

With `--plugin-dir`, the `bin/dla` shim falls back to `target/release/dla` and then
`target/debug/dla` when no downloaded binary is present, so a local build is picked up with no
further setup. `claude plugin validate . --strict` checks the manifests, skill, agents and hooks.

## How the binary is fetched

The plugin ships a `SessionStart` hook (`hooks/fetch-dla.sh`). On startup and resume it checks
whether `dla-<version>-<target>` exists in the plugin data directory (`${CLAUDE_PLUGIN_DATA}/bin`).
If it does not, the hook downloads the archive for your platform from the GitHub release for this
plugin version, verifies its SHA-256 against the published checksum, and installs it. This happens
once per plugin version. On any failure the hook leaves the session running and prints the exact
path where the binary belongs.

Supported targets:

| Target | Platform |
|---|---|
| `aarch64-apple-darwin` | macOS on Apple silicon |
| `x86_64-apple-darwin` | macOS on Intel |
| `x86_64-unknown-linux-musl` | Linux x86-64 (static) |
| `aarch64-unknown-linux-musl` | Linux ARM64 (static) |
| `x86_64-pc-windows-msvc` | Windows (hooks run in Git Bash) |

Each release `v<version>` publishes `dla-<target>.tar.gz` (the binary `dla`, or `dla.exe`, at the
archive root), `dla-<target>.tar.gz.sha256` and `SHA256SUMS` at
`https://github.com/zerosize-dev/dla/releases/download/v<version>/`.

### Placing the binary by hand

If you are offline, behind a proxy, or on an unsupported platform:

1. Download or build the binary (see [Building from source](#building-from-source)).
2. Copy it to `<plugin data dir>/bin/dla-<version>-<target>` (add `.exe` on Windows) and make it
   executable. The default data directory is `~/.claude/plugins/data/dla-zerosize/` for the
   marketplace install; the hook's failure message prints the exact path.
3. Alternatively, set `DLA_BIN` to the full path of any `dla` binary. It takes precedence over
   everything else.

The shim (`bin/dla`) looks for the binary in this order: `$DLA_BIN`, the installed binary in the
data directory, then `target/release/dla` and `target/debug/dla` inside the plugin directory. If
none exists it prints where to put one and exits with status 127.

For offline mirrors and tests, `DLA_RELEASE_BASE_URL` replaces the download base. It accepts an
https URL, a `file://` URL or a plain directory path.

## Minimum versions

| Component | Minimum | Why |
|---|---|---|
| Claude Code | 2.1.94 | Plugin `bin/` on the `PATH` (2.1.91), plugin options (2.1.83), `CLAUDE_PLUGIN_DATA` (2.1.78), and skill hooks in plugins actually running (2.1.94). Use 2.1.143 or later for the documented Stop-hook continuation cap. Use 2.1.295 or later so that a failing gate hook blocks the call (`onFailure: block`); on older versions a gate hook that cannot run lets the call through (fail open), and only the integrity seals below still catch an edited run file |
| Node.js | 20 LTS (18 works) | Needed only for memlab-based Node heap analysis. memlab's browser driver requires Node 18; 20 or 22 is recommended |
| JDK | 21 | Needed only for Eclipse MAT heap analysis on JVM targets (MAT 1.17 requires Java 21) |
| Rust | 1.89 stable | Only for building from source (edition 2024) |

Node and a JDK are not needed to install or run the plugin. They are needed when a run uses the
corresponding analysis tool, and DLA reports the tool as missing, with an install hint, when it
cannot find it.

## Gates, hooks and integrity

`dla gate check --stage <s>` and `dla gate check --final` list what a stage or the whole run
still lacks, with the command that fixes each item, and exit non-zero when something is missing.
A passing stage is recorded in `state.json`; the archetype and known-leak tables stay closed to
the model until the `classify` stage has passed.

The plugin enforces three things with hooks. The skill's frontmatter hooks cover the main
session: a write gate (`Write`, `Edit`, `NotebookEdit`) that refuses every file under `.dla/`
except the harness driver files (`.dla/<run>/harness/H<n>/driver/`), a read gate
(`Read`, `Grep`, `Glob`) for the archetype tables before `classify`, a `Bash` gate that applies
both checks to the command text, and a `Stop` hook that blocks the end of the turn while
`dla gate check --final` fails. `hooks/hooks.json` repeats the write and read gates with `if`
filters, so they also reach the worker subagents (plugin agents ignore hooks in their own
frontmatter), and adds a `SubagentStop` hook for `dla:worker`. At the third stop attempt with no change to
the ledger the stop hook lets the session end and stamps the run `INCOMPLETE`.

The skill, the worker and the verifier set `effort: high` in their frontmatter, so the session
runs at high effort from the moment the skill is invoked. Without it a headless session runs at
the client's default; in Claude Code 2.1.336 that is `medium` for the model of the real runs,
and at that effort an unattended run stopped after 11 of its 180 budget minutes, while its
measurement queue was still open. While budget remains and the queue is open, the stop hook does
not count a stop. Claude Code itself ends the turn after a hook has blocked it 9 times in a row
with no tool call in between; `CLAUDE_CODE_STOP_HOOK_BLOCK_CAP` raises that limit.

Hooks are a guard rail. The `Bash` gate is best effort, `Grep` can still reach a directory, and
an `@file` mention inserts a file with no tool call. The seals cover only the run files `dla`
protects; the files it generates for the gates to read (`trend/`, `series/`, `gate/`, `bundle/`,
`intervene/`, harness output and evidence files) are not sealed, and the write gate is what keeps a
model from editing them. The guarantee for the protected files is inside `dla`: every write of
`ledger.jsonl`, the worker slices, `state.json`, `coverage.json` and `report.md` is sealed in
`integrity/`, and `dla gate check`, `dla report` and `dla run status` verify the seals. A file
edited outside `dla` makes the report `INCOMPLETE` with the file named, and
`dla run reseal --reason "<why>"` is the one way to accept the change (it is recorded in the
ledger and listed in the report). A `dla` write killed between the write and its seal is not an
edit: the file keeps a `.pending` marker in `integrity/`, and the next `dla` write of that file, or
`dla ledger merge`, seals it again when the difference is provably the interrupted write. A run
written before the seals existed is reported as unsealed, which is not tampering.

Gate hooks need Claude Code 2.1.295 or later to fail closed (see Minimum versions).

## Runs, `.dla/` and `.gitignore`

Each diagnosis is a run. `dla run init` creates `.dla/<run-id>/` in the project, containing:

- `state.json`: schema version, stage, status, budget, tracked processes, the consent once given and, once a report exists, its hash;
- `ledger.jsonl`: the append-only evidence ledger, one JSON record per line;
- `report.md`: written by `dla report`, which is the only report writer.

It also writes `.dla/current` pointing at the active run. `dla` appends `.dla/` to the project's
`.gitignore` the first time, creating the file if needed and never adding a duplicate (`.dla`,
`.dla/`, `/.dla` and `/.dla/` all count as already ignored). Run data can contain paths and
excerpts from your project, so keep it out of version control unless you mean to share it. The
files carry a `schema_version`; `dla` refuses a run written by a newer schema and says plainly when
it cannot migrate an older one.

## Building from source

```
cargo build --release -p dla-cli      # produces target/release/dla
cargo test --workspace
cargo run -p dla-cli -- schema --check   # JSON Schemas under schemas/ are up to date
```

CI runs `cargo fmt --check`, `cargo clippy -D warnings` and the tests on Linux, macOS and Windows,
validates the plugin with `claude plugin validate . --strict`, exercises the shim and
downloader on all three systems (`tests/shim/run.sh`), and builds and runs the allocator shim on
Linux and macOS (`tests/shim/alloc-shim.sh`).

## Releasing

Tag `v<version>` where the version matches the workspace version in `Cargo.toml`, `plugin.json`
and `marketplace.json`; the release workflow refuses to run if they disagree. It builds the five
targets, packages them with checksums and publishes a GitHub release. A version with a hyphen
(`0.9.0-preview.1`, `1.0.0-rc.1`) is published as a pre-release.

The release workflow can also be started by hand (`workflow_dispatch`). By default that is a dry
run: it builds and verifies the five targets but publishes nothing. With the `publish` input set,
it publishes the release and creates the tag `v<version>` on the commit it ran on; it refuses when
that tag already exists.

## Layout

```
.claude-plugin/   plugin and marketplace manifests
skills/           the detect skill (`/dla:detect`) and its references
agents/           worker and verifier subagents
hooks/            SessionStart hook and downloader, SubagentStop and PreToolUse gates
bin/dla           shim that locates and runs the binary
crates/           Rust workspace (dla-core, dla-report, dla-cli, ...)
schemas/          generated JSON Schemas
docs/             blind spots and verification backlog
harness/          templates for the per-runtime agents, shims and loop drivers
bench/            benchmark: fixtures with answer keys, the dla-bench runner and graders
                  (see bench/README.md)
tests/shim/       tests for the shim and downloader
```

## License

Dual-licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option
(`MIT OR Apache-2.0`).
