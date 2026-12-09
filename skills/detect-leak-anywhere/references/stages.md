# Stages

The detail behind the nine stages in `SKILL.md`. Read the stage you are on. After each stage run
`dla gate check --stage <s>` (names below) and work through the `missing` list it prints before
moving on; `dla run status` shows the same open items as a progress view. In a worker, every command
is `dla --run <id> --worker <name> ...` (see `agents/worker.md`).

Contents: Entry paths (repository, local process, artifact, symptom only) · Gates · 1. Intake
checklist (Time budget) · 2. Probe · 3. Static sweep and holder census · 4. Classify growth (the
harness) · 5. Confirm (Label) · 6. Attribute and explain (Explain, Strong, Verify every confirmed
finding) · 7. Rule out non-leaks · 8. Final gate (the closing reasons, the final items) · 9. Report
and revisit.

## Entry paths

### Repository
Stages 1 to 9. `dla run init --entry repository` with optional `--scope module|service
--scope-path <dir> --exclude <path>` (repeatable). Scope limits the census, the workload scan, the
sweep and the harness copy; skipped files are counted per runtime and the report prints a Scope
line. Gradle build logic (`*.gradle.kts`, `*.gradle`, `buildSrc/**`) is never a candidate or an entry
point, wherever the scope lies: it runs in the build tool, not in the measured process, and the Scope
line counts it as `build logic not read`. Ask for the scope once (`intake.scope`); the default is the
whole repository.

### Local process
`dla run init --entry process`. The consent question must include tier 2 (and 3 or 4 when you
intend to use those operations). Stages 1, 2, then:

- `dla sample --pid <P> [--duration 60s] [--counters auto|none|<list>] [--tree]`: tier 1 for a
  process DLA started, tier 2 for any other. Sampled runtime heap columns are not read after a
  collection: a lead, not proof.
- `dla attach <backend> --pid <P> --op <op> [--duration 30s]`: preflight first (target, expected
  signal, stopping condition, effects, cleanup, free disk, available memory), then the capture.
  Tier per operation:

  | Tier | Operations |
  |---|---|
  | 2 | `jcmd` histogram, thread-dump, nmt, jfr; `node-inspector` memory |
  | 3 | `memray` record, `heaptrack` record, `goref` heap-profile (unverified here) |
  | 4 | `jcmd` heap-dump, `node-inspector` heap-snapshot (memory contents; may hold secrets) |

  A process DLA started is tier 1. Read the preflight before relying on the result. If it refuses
  with `insufficient-resources` (dump size or peak extra memory does not fit), do not retry the
  same operation: see `references/recovery.md`.
- Captured artifacts land under `attach/P<n>/`. Read each with the `dla summarize` operation for
  its format (stage 6, `references/backends.md`); a format no adapter reads is refused with the
  supported list.
- With the source tree available (ask once), continue as the repository path with the sample as
  live evidence. Without source no finding can carry a `file:line`, so a growing process ends with
  growth evidence and an `unresolved` item whose remedy is the source or a dump series run through
  the artifact path.
- A command that was cut or timed out (a `harness run` over its timeout): `dla run stop` stops the processes DLA started and undoes attaches (it never kills the target) and the run goes on; or run the command again,
  which stops what the earlier one left.
- Interrupted or finished early for good: `dla run abort --reason "<why>"` does the same and ends the run: it is marked aborted, the gate and the queue count it as over and nothing more can be recorded in it that counts, except a verifier's record (`dla bundle F`, `dla ledger verify F`), which is still taken: the abort lists the confirmed findings still unverified and the Stop hook holds the stop for them. While budget is over the floor and a queue, an undecided growth or another measurement is open, the abort is refused (`budget-left`) unless `--blocker user|tool|build|environment|privilege|refusal` (a reason that names what blocks the run; `--code` for a refusal; `--evidence <H<n>|checklist item>` for tool, build, environment and privilege, naming a failure the run recorded: refused `blocker-not-recorded` without it, and a long queue is the work of the run, not a blocker) is given. `dla run init` starts the next one.

### Artifact
`dla run init --entry artifact --artifact <path>...` (paths relative to the project root, one flag
per file or directory). No source, so no site is ever added or annotated on an artifact run.

1. Intake (target = the dump files, symptom, consent: summarizing reads files and needs no tier;
   the dumps may hold secrets, keep them in place).
2. `dla summarize heap-graph <dump1> <dump2> <dump3> ...` once, with ALL dumps of the one process:
   the series is built from the files named in one call, ordered by header timestamp. It writes a
   retention-path evidence per dump, a dump series, a growth evidence and a `dump-plateau`
   discriminator per holder of interest. Add `--finding F` to bind the plateau test to an existing
   finding.
3. At least three dumps are needed. With three or more, a holder whose retained size and count
   grow strictly across every interval (the last interval at least half the first) passes the gate
   and is added as a candidate with an owner (`class.field`) and no site. For dumps placed by the
   iterations done when each froze (.NET command mode), the last and first intervals are compared
   as growth per iteration, not as raw bytes, because such dumps freeze at uneven fractions of
   their runs.
4. For that candidate `F`: add an `N-WARM` (or `N-HWM`) sibling whose hypothesis starts with the
   `N-*` id and states what would refute it (`dla ledger add --sibling-of F --origin hypothesis
   --hypothesis "N-WARM: ..." --refute-if "..." --evidence <growth>`); refute it with the
   dump-plateau discriminator that favors leak (`dla ledger refute F.n1 --evidence <E>`);
   `dla ledger test F --evidence <growth>`; `dla ledger confirm F --evidence <growth>`. The holder
   is required; the owner replaces the site.
5. One or two dumps: the gate fails with "dumps < 3" and says how many more are needed. Resolve the
   candidate `suspected_static_only` with reason `not_exercised` and the remedy "provide N more
   heap dumps of the same process taken after more traffic" (a warm-up fill and a leak look alike
   over one interval).
6. Dumps from different processes, different HPROF versions or id sizes are refused; two runs of
   the same program are not told apart, so ask the user which process produced them.
7. Stages 8 and 9. The report must make no source-mapping claim.

### Symptom only
Only when the request names no target and the working directory holds no source code (a request
that describes a service while you sit in its repository is the repository path). Ask once for
the target. No answer or an unattended run: `intake.target` unresolved as in
`SKILL.md`, `dla report`, stop. With an answer, re-route to the path it picks (the run is already
`--entry symptom`; start a new run with the right `--entry` if the target is a process or dumps).

## Gates

`dla gate check --stage intake|probe|sweep|classify|confirm|attribute|rule_out` checks the
requirements of that stage and everything before it, prints up to five missing items with the command
that fixes each (the full list is in `gate/<stage>.json` under the run), and exits non-zero while
something is missing. A passing check records the stage in the run state. `--final` checks everything
the report needs. In a worker, `dla --run <id> --worker <name> gate check ...` checks the worker's
slice. A passing stage check of a worker is recorded under the worker's name, not for the run; the read hook
uses it to open the archetype tables to that worker's subagent after `--stage classify`.

| Stage | Passes when |
|---|---|
| intake | the eight `intake.*` items are answered with evidence, or unresolved with a reason and a remedy; consent is recorded |
| probe | probe evidence exists; each runtime has a coverage row; every backend row says ran, blocked or missing with a reason |
| sweep | a sweep and a census ran for each runtime the probe found in the project's sources (a capture tool such as valgrind or heaptrack adds the `native` coverage row, which needs neither unless the probe found native sources; `dla probe` alone is not a sweep); every hit has a candidate or a recorded duplicate |
| classify | every series has a trend analysis; every non-flat trend column is tied to a finding or covered by a resolved open item (see below). **Passing it unlocks `references/<lang>-archetypes.md` and `known-leaks.md`**: until then the read hook denies them, so the first hypotheses come from the evidence and not from a list |
| confirm | no finding is left under test without a result, and none tied to growth that passed is left untested |
| attribute | every confirmed or strong finding has a holder and a site (an owner on an artifact run) |
| rule_out | every leak-side finding has a non-leak sibling, and no sibling is left without a disposition |

Several findings of one leak (a detector hit, the census finding, growth-series findings of one harness) are merged with `dla ledger duplicate F --of G`: the same worker and runtime, and the same canonical owner or the same `file:line` site. The merged finding is no longer counted by the gates or the report.

A merge keeps the leak verdict: `dla ledger duplicate D --of C` is refused (`leak-favored`) while D has a route to confirm (an alloc-test on a driver made for it favors leak and is the newest) and C has none, and its fix is the merge the other way, `dla ledger duplicate C --of D`, so the canonical is the finding that verdict is about.

Which trend columns the classify gate holds: the newest trend of each series. A non-flat column of an older
trend of the same series is replaced when a later trend of that series analysed a column of the same name
and that column is itself non-flat, so `dla trend S3` after `dla alloc-test` moves the gate to the new
trend; the new trend's columns need the `dla ledger add --origin growth-series --evidence E..` finding the
gate prints. A later trend in which the column is flat (a shorter window or other options) does not retire
the older growth: tie it to a finding, or cover it with a resolved open item. `dla alloc-test` writes a trend
for its plateau and purge test and a `discriminator` that names the trend and the columns it tested: a finding
that cites that discriminator (`--evidence`) ties those columns, and the final gate wants it dispositioned. A
column the discriminator did not test is not covered by it.

A whole-process column (`os.*`, `cgroup.*`, `fd.*`, `jvm.*`, `go.*`, `node.*`, `py.*` and `native.*` totals,
`metric:*/total`) is never tied to a finding, whatever evidence a finding cites: no one holder explains it.
A JVM type-count column (`jvm.class:<type>.count`) that ties to no finding (a generic type such as `byte[]`
never ties) is accounted for the same way. `dla trend` and the gate print `dla gap S<n> --residual` for it
until the series has a gap row; after that they point to its open item instead. When more than three
series have no row the gate prints `dla gap --residual --all` instead: it writes the row of every series that has
none, as the single command does, and prints the series above their threshold with their open items. A type count tied only to undispositioned findings still needs their disposition.
The classify gate does not ask for it. The final gate accounts for it through the residual rows: run `dla gap
S<n> --residual`; the column is covered when the rows of its region are under their threshold, or over it with
a resolved open item. A resolved open item that names the column and its trend also covers it.
`dla trend S<n>` writes the residual rows of its series itself (as `dla gap S<n> --residual` does; a series with no byte column gets none). While a heap row is over its threshold and its harness has no summarized capture, the first `next` entry of `dla trend` is the capture command (once the capture was taken, the `dla summarize` command of it that clears the item: `alloc-stack-diff`, or `heap-graph`), and `dla harness gen --next` is refused with `capture-first` (its fix is `dla harness run <H> --mode <mode> --capture alloc,heap` (`--capture alloc` for a Rust harness) and the `dla summarize` commands it prints, after `dla install dotnet-diagnostics, then` for a C# harness whose tools are not installed; a C# capture whose install failed is parked instead (`recovery.md`); a harness made with `--probe` or `--entry` for a named finding is not refused). The capture is per harness. In a Node heap summary the edge `weak_refs_keep_during_job` (the objects a `WeakRef` was read from in the current job, which the tool's own agent causes) is not a retaining edge, and the statics and symbol fields of the agent are no holders, so a path names who really keeps the objects.
The total of a summarize series (`metric:<category>/total`, for example `metric:goroutine/total`) has no byte
column to total, so the residual cannot cover it: it is the sum of its group columns, and the final gate accounts
for it when at least one group column of the trend is not flat and every such group column is tied to a
dispositioned finding. Tie the groups (`dla ledger add --origin growth-series`, then resolve the finding).

## 1. Intake checklist

Ask the user only for what the repository cannot tell you. Create the run (flags per path above,
plus `--budget ${user_config.time_budget} --session-id ${CLAUDE_SESSION_ID}`; the budget is `auto` or a fixed `90s`, `45m`, `2h`; answer `intake.budget` with the init evidence). Ask the consent
question once, as a single question covering tiers 1 to 4 up to the privilege ceiling. If `dla run
init` reports a `consent` object, an unattended runner already answered: ask nothing, cite its
evidence for `intake.consent`. Otherwise `dla consent --tiers <list> --ceiling
${user_config.privilege_ceiling}`, adding `--raw-values` only if the user explicitly agrees to see
raw values. A second consent is refused; never ask twice.

### Time budget

`auto` (the default) starts at 60 minutes and is sized to the project: the first passing
`dla gate check` at `sweep` or any later stage (not `--final`, which passes only when nothing is left open) counts R, the
runtimes with at least one candidate, and C, the candidates, and sets the budget to
`clamp(20 + 15*R + 3*C, 60, 180)` minutes from the start of the run. A candidate is a top-level,
non-duplicate finding of any state (sibling hypotheses are not counted), and candidates at one site
count once (duplicates are merged only later, so a census candidate and a sweep candidate at the same
holder are one). The deadline never moves earlier (an extension made before sizing stays on top of the
sized total), the same delta moves every unfinished worker's deadline, and the gate prints one line,
for example `budget (auto): 3h for 1 runtime and 362 candidates (20 + 15x1 + 3x362 = 1121 min, capped
at 3h)`. In a run without workers the core's first such check, or its first command after sweep and census, sizes the budget for good. In a dispatched run the core never sizes it (its own ledger holds none of the workers' candidates): each
worker's first command after its own sweep and census (a gate check whether it passes or not, `dla ledger list`, `dla run status`, any command) sizes it from every registered worker's slice plus the
main ledger (R is at least the number of workers), and may only raise it; the run state records
which workers have (`budget.settled_workers`), and once every registered worker has, the budget is
final. The Time line and the gate line show the estimate the budget was sized to (the largest). A stalled worker never sizes it, so
the last raise stays. A worker cannot ask for more time (the core waits on its Agent
calls and runs no commands): it closes what it cannot measure `time_budget`, and the core extends
after the merge when the run is interactive and the user agrees. Findings a worker closed `time_budget` at its own deadline are listed by `gate check --final` while the run has time left: re-test them in the core. A fixed budget (`--budget 90m`, or
`DLA_DEFAULT_BUDGET`) is never resized. `dla run extend <dur>` (`30m`, `2h`; core only; a run that is
not active refuses) adds time to either kind: the new deadline is the later of the current one and
now, plus `<dur>`, for the run and for every unfinished worker; it writes a static `run-config`
evidence record, so it is never a measurement. `dla run status` has a `budget` object (`seconds`,
`remaining_seconds`, `deadline`, `auto`, `settled`, `settled_workers`, `estimate`, `extensions`,
`to_finish_findings` (the findings counted, your <n>) and `to_finish_minutes`): `budget.to_finish_*`
is 3 minutes per non-duplicate finding that
is open or was closed `time_budget`, plus 15 per runtime of those findings with no successful
harness run. While more than the floor, `max(10 min, 20% of the budget)`, is left, never ask whether
to continue and never close a finding `time_budget`. At or under the floor, or when a command is refused with nothing smaller that fits, the core of an
interactive run asks the user once: "extend by <to_finish> minutes to measure the next <n> candidates?"; on yes
run `dla run extend <dur>`, and it closes `time_budget` only if the user declines or does not answer.
A worker, or a run whose `dla run init` reported a `consent` object (unattended), never extends: it
closes `time_budget` with its remedy. The report
has a `Time:` line in the header after `Measured:` (and after the `Coverage warning:`, when there is one).

## 2. Probe

`dla probe` records runtimes, versions, tools, privileges, test runners and library flags. A
backend the runtimes could use but the machine lacks is recorded in coverage as `missing`, with an
install hint (Go: `go/goroutineleak` reads `missing` with the hint `dla install go-toolchain-1.27` when no
Go 1.27 toolchain is cached). The probe also writes `known_leaks` verdicts (documented library or runtime
behavior checked against the project, `true`, `false` or `maybe`); they are context for stage 4, never
findings, and a tier-3 tool DLA does not drive is a `blocked` coverage row. Code the project did not write
is out of scope by default for the probe and every static stage after it: vendored directories (`vendor`, `third_party`,
`external`, `node_modules`, `site-packages`, a virtual environment, a git submodule, ...) and generated files (`Code generated ... DO NOT EDIT`,
`Generated by Cython`, `*_pb2.py`, `*.pb.go`, ...) are not counted when the probe decides which runtimes the project has,
and are not swept, not in the census and not in workload discovery. The probe lists what it left out, one line per directory with
its file count and one line for the generated files (`summary.left_out`, the report's `Scope:` line), and names a runtime whose
whole code base lies there. Never dispatch a worker for such a runtime. When the user asks for that code, or the leak is
in it, run `dla run init --include <path>` (repeatable) before the probe: the path comes back for every static stage. A leak in
such code that the workload triggers still shows as measured growth. After tier-1 consent run `dla probe --build` (`--build-timeout <secs>`, default 300);
a failed build is a coverage gap (`build_fails`), not a reason to stop. For each missing backend,
`dla install <backend>` once, in the core and before `dla run dispatch` (installs write to a shared
directory without a lock). In a sandboxed session the plugin data directory is read-only, so the
install goes to `<project>/.dla/tools` and `summary.tools_dir_note` says so; that is not an install
into project source. A failed install stays a recorded gap; never retry in a loop and never
install into project source.

## 3. Static sweep and holder census

For every runtime probe found (`jvm`, `go`, `rust`, `node`, `python`, `native`), in this order:
`dla sweep --lang <l>` runs the available static backends and adds one candidate per rule hit
(origin `detector:<backend>/<rule>`); an absent or failing backend shows as `missing` or `blocked`,
never hand-run it. `dla census --lang <l>` adds one candidate per process-lifetime holder (origin
`census`). One site is one finding: a rule or analyzer hit and a census entry at the same line (or a
decorator line and its `def`) share the finding that was raised first, which then lists both origins
(`Also raised by` in the report; `joined_sites` in the stage output) and holds the census holder, owner,
writers and removers and the rule's message in its notes; two rules at one site stay two findings.
`dla workload discover` lists tests, entry points and dev servers a loop could run.
Census writers and removers are leads found by name, then read in the syntax tree (Go, Java, Python,
JavaScript, TypeScript; Rust, C and Kotlin keep the name matches): a site in another file that only
matches the name of a holder private to its file, class or package is dropped, and each remaining site
says what it does (insert, reassign, reset or delete, on the holder or on an element of it), in which
function, whether that is an initialiser or runs only at start-up, whether the key or value comes from
a parameter, and whether the function is public. The entry also says whether the holder is a real
container, registry-like or not a container, bounded, weak or an unbounded cache decorator, and
whether it lives for the process, the object or the unit. For each holder open the source, find the
code that adds to it and the code that removes from it, and record `dla ledger annotate F<n> --writer
file:line --remover file:line --note "<text>"` (both flags repeat). Annotating changes no state. A
holder with writers and no remover is the lead for stage 4.

End of the stage: `dla ledger list` prints one JSON line per finding in rank order: `id`, `state`,
`tier`, `rank` among the eligible, `score`, `why` (the three signals with the largest part in the
score, as `name +points`), origin(s), `site`, `holder`, `owner`, the counts of writers and
removers, and the queue status (`pending`, `settled` with its verdicts per harness, `not-eligible`),
then totals. `--state candidate` narrows it, `--limit N` (default 40) and `--all` widen it; it only
reads. Never read `ledger.jsonl` by hand. Tiers 1 to 4 are eligible for the measurement queue and
5 and 6 are not: 1 a `known-leak:*` or `detector:dla/*` origin; 2 a census holder with writers, no
remover and holder `registration-table`, `container-field` or `static/global`; 3 any other
`detector:*` origin; 4 a census holder with writers; 5 the rest; 6 a site in test, example,
benchmark, example, mock, fake, stub, sample or demo code (whatever else holds). Inside the eligible
tiers the order is the `score`, highest first: a sum of named weights (`rule_dla` 15 and `rule_strong`
45 more when the holder lives for the process or the rule is about a timer, task, listener or cache,
`known_leak` 60; `life_process` 20, `container` 20, `noncontainer` -80, `bounded` -14; `w_grow` 25 for
an insert at depth 0 or 1, `w_runtime` 20 for an insert in a function that can run many times,
`w_startup_all` -30 when every writer runs only at start-up, `w_param_flow` 15 for a key from a
parameter; `growth_unmatched` 25 when an insert has no delete or reset at its depth or above, as when
only inner entries are deleted; `w_many` 8 (`w_many_lots` 16) when three or four (five or more) distinct functions add to the holder at run time, `r_reset_only` 15 when every removal is a whole-container reset and something adds at run time, and, for a Go file in a directory whose name ends in `test` and is longer than `test` (`spantest`, `httptest`), `go_support_dir` -25, a penalty and not a demotion; and the rest of the table in `crates/dla-core/src/rank.rs`). Ties keep
the tier, then a finding with more than one origin first, then ledger order. A holder the census could
not read (Rust, C, Kotlin, an older ledger) has no facts and scores only from what is known.
Siblings (`N-*`) and duplicates are not ranked.

## 4. Classify growth

Measure first and explain afterwards. These commands build and run project code in a scratch copy
under the run directory and need tier 1.

- `dla harness gen --lang <l> [--workload <id>]` copies the project into
  `.dla/<run>/harness/H1/work/`, finds the iteration-count argument, derives probes from census
  candidates and writes the manifest. It runs nothing. On `iteration-arg-unknown` pass `--iter-arg
  "--iterations {n}"`. For a library with no main, or to compare fresh with repeated keys, add
  `--driver [--package <dir>]`: it prints the file to edit; replace the body of each `DLA-HOOK`
  and derive ids from `key` so a repeated key reproduces an earlier request. Go probes of package
  variables work only in driver mode. A module probe reads only a module the workload has already
  imported (Python: it is in `sys.modules` when the checkpoint runs) and never imports one itself, so
  an example script that starts a server at import cannot hang the run; a module the workload never
  loaded has no column and a limitation line names it. `--probe F<n>` is never dropped silently: a
  finding merged into another is refused with the finding to use, a finding no probe of that runtime
  can read is refused with the reason (Go command mode: use `--driver`), and a finding with no probe of
  its own is probed through its module and the output says so. A point killed at its timeout says
  which phase the Python agent was in (the program's own code before its first hook, a named hook, a named probe).
  Older harnesses keep only the files of their copy that differ from the project (`work-thinned.json` lists the others), and a harness that is used again gets its files back first. `work-copy-stale` means the project changed after a harness was thinned: `dla harness gen` writes a harness on the project as it is now.
- The measurement queue. The candidates of tiers 1 to 4 that no harness run has settled are PENDING;
  `dla run status` prints a `queue` object per runtime (eligible, settled, pending, the ids of the
  next batch, the `command`, and `open` or the reason it is not open: floor reached, workload
  blocked, empty). While a queue is open, work it in batches of 8 targets by rank, plus the siblings of their owners (16 at most):
  1. `dla harness gen --lang <rt> --driver --next` (the command in `queue`, the one `dla run status` prints for the queue; `--next N` takes fewer; a Python hook driver generated before the test loop ran carries `pytest_hint`, which names the loop command).
     It declares the next pending candidates as targets of the harness, same as `--probe F<n>` for each
     (at most 8 targets by rank per harness, more is refused `too-many-targets`), then also every
     other pending candidate of the same owner (fields of one struct or class, same file; module-level
     holders only when they share a writer function), up to 16 targets in all: a driver that exercises an
     owner reaches all of its state. The added ones carry `sibling_of` (the target they came with) in
     `summary.targets`, `harness.json` and the driver's block, and `dla run status` lists them in its
     next batch. `--probe` keeps its limit of 8. A Go batch is one package: the best-ranked candidate and
     the pending candidates of its package directory, the driver written into that package
     (`--next --package <dir>` picks the package; `references/go.md`). It prints the targets in
     `summary.targets` and writes them as a comment block at the top of the driver file above the first
     `DLA-HOOK`. A JVM project with JUnit 5 tests starts with the
     test loop: `dla harness gen --lang jvm --junit --next` takes the next ranked candidates that have a
     test class (up to 16 targets, 10 classes, 1000 tests, one module), chooses the classes and prints them
     with why, and needs nothing filled; the queue says "N candidates in M test-loop batches, nothing to
     write; then K candidates need a driver" everywhere it names the next step. A growing target goes the
     usual way; a flat reading (`executed`, `constant`) is one reading, and the best-ranked of them (at
     most 9 for a runtime) get the second look by a hand-written harness once the first pass is done;
     `not_loaded` and `not_executed` are a miss and get a focus harness; a batch that cannot build or
     in which no test passes prints the driver command for its targets. `dla census --lang jvm` writes
     the workload discovery result when the run has none, so the test loop needs no step of its own.
     `dla census --lang python` writes it too when the run has none and the project has Python test files
     (a project without test files gets no discovery result from the census). A Python project with test
     files starts the same way, with one loop over all of them:
     `dla harness gen --lang python --pytest` (`--tests a,b` for files or directories; no candidate, no
     target, nothing to fill) runs the project's own tests with pytest again and again in one process; a
     line of the project that grows there (`py.blocks@<file:line>`) gets a finding with the command `dla trend`
     prints. It needs pytest in the harness interpreter (`python3` on PATH) and the project importable in place;
     `references/python.md` says how. The queue names it first and goes on with the driver batches once it wrote a
     series or an attempt failed; a loop narrowed with `--tests` does not count for that, only the loop over all test files does.
  2. Read the target block of the driver. Per target it gives the finding, site, holder, owner, the rule's
     message, up to 3 writers and 3 removers (`file:line` with the enclosing function), what its probe
     reads (or "no probe: tied by allocation stacks or type counts"), a `key:` line when the census says the key of the holder comes from the caller (the holder grows only when each unit passes a key it has not seen: a key compared by value is built from the unit's key, a key compared by identity must be a fresh object per unit; the line says what makes a fresh one in the driver's language and that a method reference, a lambda that captures nothing or a module-level function is one object for the whole run), and one instruction by holder:
     a cached function: call the owner with arguments that differ for every unit (derive them from `key`);
     `static/global` or `container-field`: make every unit reach a writer so that it adds an entry whose
     key derives from `key`; `registration-table`: register through the public API once per unit and
     release only what a normal caller of that API releases; any other holder: make every unit run the
     code at the site. Read the writers' code and call them through the project's public API the way a
     caller would. In fresh mode a unit never reuses an earlier unit's key. The `Ways out` line says some units must end an object's life another way; the `skipped`, `ends without a remover` and `adder runs when` lines under a target name where (by key).
  3. Replace the body of `setup` (import the project, build what the units need) and of `unit` (one
     unit for this `key`, reaching every target in the block) in the driver file. Keep the comments.
  4. `dla harness run H<n> --mode both`, then `dla trend S<n>`. The output lists `targets` (the first 8
     declared targets, with `finding`, `verdict`, `column`, `detail`; the verdicts of every declared target, siblings
     included, are in the stored trend report and in `dla ledger list`) and counts the other verdicts.
     Verdicts: `grew` (a column tied to the finding passed the gate): go on with stage 5 for it (sibling,
     `dla ledger test`). `changed` (its probe moved but did not pass): counts as measured; `dla alloc-test`
     may decide it. On the JVM a holder that is not a static field (an instance field, a class initialiser)
     has no size to read: its verdict comes from coverage and its detail says so. `constant` (its probe stayed flat), `not_loaded` (the module of its probe was never
     imported) and `not_executed` (its function or a writer never ran) mean the unit did not reach the
     target or reused a key: read `detail`, fix the unit, `dla harness run H<n> --mode both` once more
     (the same harness, or a new one with `dla harness gen ... --driver --probe F<n>` when the driver
     must change shape). `executed` (no probe, its code ran) settles the candidate after a driver run. `writer_not_executed` (its function ran and every line that adds to its holder has a count of 0 in the coverage run: Rust, Go and Node count lines) is a miss, not a reading: a flat series says something about a holder only when the lines that add to it ran in that series, so the unit must put the object in the state in which those lines run, and a state that normal set-up removes (a full buffer, a missing configuration, an error path, a second thread) needs a unit or a set-up that does not remove it; for a guard that fills when nothing drains it (a full buffer, a backlog), run the set-up with the consumer absent: a slowed consumer is a different state, not a substitute; `detail` names the lines with their counts, `remedy` shows each line with the lines above it that decide whether it runs, and the focus harness repeats both in its block. A writer line the run could not count (no region, block or range covers it) leaves the verdict as it was and the detail says why. The JVM agent reports classes and methods only, so a function that ran is not told from a writer line that ran; the Python agent counts each target's site, adding lines and up to 3 remover lines. `detail` carries `adders ran A times, removers R times` where counted, and adds `every add was undone` when removers ran as often as adders: a miss for a hook driver, not a flat reading. `unknown`
     (no probe and no coverage data: native, Python before 3.12, a Rust or Go run whose coverage
     process failed) does not: the run has no coverage data, so whether its code ran is not known: run a
     second, different driver, or one with a size reading. A Go or Rust driver run does not belong to that
     list: after its measured process `dla` runs the driver once more for one round in a short coverage
     process (Go: `-coverprofile` over the whole module or every module of the workspace; Rust: the driver
     built again with `-C instrument-coverage` into `cov-build/`, read with the `llvm-profdata` and `llvm-cov`
     of the toolchain), so a Go or Rust target without a probe reads `executed` or `not_executed`, and
     `not_executed` keeps it open. A candidate settles when a verdict is `grew`
     or `changed`, or after one driver run with `executed`. A target that a driver run MISSED (`constant`,
     `not_loaded`, `not_executed`, `writer_not_executed` or `unknown`) stays pending and comes back in a FOCUS harness: when the
     best-ranked pending candidate was missed, `--next` gives it and up to two more missed ones a harness
     of their own (up to 3 targets of one owner, or of one file or directory and kind of lifetime, no siblings, no fresh candidates; the block names each target's
     earlier harness and reason and the writer functions to call), and `dla trend` names the missed
     targets first in `next`. A missed target is settled as not reached only when two different drivers
     missed it and one of them was a focus harness (a target read `writer_not_executed` also needs two drivers whose `setup()` bodies differ: a unit that only changes while the set-up stays the same cannot open a guard whose state the set-up fixes, so the target stays pending, with a sentence that says to change `setup()` and leave out what consumes or resets the state: for a guard that fills when nothing drains it (a full buffer, a backlog), run the set-up with the consumer absent; a slowed consumer is a different state, not a substitute); build both ends of a connection in the driver the way the project's own tests do (python.md, Connected pairs, for a holder on a session or connection object). `dla ledger resolve F --as unresolved --reason env_unavailable --remedy "<what it needs>"` is accepted only after a run of a harness that declared F failed (setup, or every unit, raised): a driver that cannot be made to run is told by that run, and the ledger refuses it with `env-not-shown` otherwise; a target whose unit ran and whose code did not run is settled as not reached after a focus harness, never by closing it `not_exercised`. A candidate that one flat run of one driver settled (`executed`, nothing grew) is not done while budget is left: once no first-pass candidate is pending, `--next` gives the best-ranked of them a SECOND LOOK, a focus harness (3 targets, at most 3 such harnesses per runtime, one look per candidate) whose block lists what the first driver did not vary (other call orders, objects derived from derived objects three deep, cancelling or failing the parent first, overlapping lifetimes, a long-lived object reused next to a fresh one) and names the earlier harness. Write the unit as CHOICES taken from the key with the driver's helper (`dla_choice(key, slot, n)` in Python and C, `dlaChoice` in Node and Go, `choice` in Java and Rust): depth of derivation, which object gets the ending call, when the intermediates are released, the order of releases, success or failure; a fixed sequence runs one case for every unit, and a leak that needs another order never shows. The unit hook of a second look is generated as a skeleton of five slot variables (`depth`, `ending`, `when` the intermediates are released, `order` of the releases, `outcome` success or failure), each with its options in a comment: use every one in the unit (an unused slot is a dimension never tried); a slot that truly does not apply to the API is given up by replacing its line with a comment `slot <name>: not applicable: <reason>` (two at most), and the run output and `dla trend` list those next to the combination line. Write one `VARIES.txt` line per target; `dla harness run` refuses hooks equal to the earlier harness's, a unit with fewer than two helper calls and an unused slot, and prints how many combinations the units took (`summary.choices`, also in `dla trend`). The helper is in every first-pass driver too: let order and depth come from the key. Two different drivers reading it flat settle it. A fixed command (command mode, JUnit) settles only by `grew` or `changed`. A holder kept per thread (a thread-local, a container of a class that owns one, a container that a thread-local's initializer fills) is not settled by a flat run whose units came from one thread, and the tool counts every run that is not a second look as one thread: it waits for its second look at once, with the reason `kept per thread; the units came from one thread`, even while first-pass candidates are pending, and `dla ledger close-rest` leaves it. Only a second look settles it: another driver on the same one thread does not. Its unit skeleton has a sixth slot, `threads`, run through the helper `on(...)` (Python `dla_on(...)`) with `caller`, `pool` (4 threads kept), `shared` or `fresh`; it cannot be given up, and a second look ends the wait only with 2 threads and a tenth of the tasks on a reused thread (else `no thread was reused`).
  5. `dla run status` again. The queue still open: the next batch (step 1). The queue empty or closed:
     `dla ledger close-rest` (stage 7).
- The trigger of a leak: who feeds the keys? A holder GROWS when new keys reach it (what the drivers
  above show); a caller can MAKE new keys reach it (the trigger). A hook driver feeds keys straight
  into the writer, so its growth shows an unbounded holder, not that real use grows it. After a target
  grew and was confirmed (stage 5), find the trigger: `dla harness gen --lang <rt> --driver --entry
  F3,F4` (at most 8 findings, each a leak-side finding that grew in some harness; `--entry` excludes
  `--probe` and `--next`). It writes a hook driver marked `purpose: entry-path`. Its target block gives
  per finding the writer functions, their callers up to three hops (public ones marked, "matched by
  name": no type is resolved), the parameter of the writer the key is built from and the expression each
  first-hop call site passes for it, and the rules of an entry-path unit: call only the project's public
  entry points (the functions, endpoints, commands or messages a user of the project calls), the objects
  under test built once in `setup`; per unit vary only what a caller or a remote peer controls (ids,
  names, paths, methods, headers, bodies, file names, message contents), including input the project
  rejects (unknown paths, unsupported methods, malformed input: error paths often build objects per
  call); never create functions, classes, handlers, loggers or configuration per unit unless a real
  program does so per request, and if you do, say so. Fill `setup` and `unit`, write one line in
  `driver/VARIES.txt` (what a caller varies per unit; `dla harness run` refuses `varies-missing` until it
  is written), `dla harness run H<n> --mode both`, `dla trend S<n>`. The trend output of an entry-path
  series prints `trigger` per target and the command that comes next.
  - `reproduced`: the finding has `grew` in the trend of an entry-path harness, or in a harness that runs
    the project's own workload (a fixed command or a JUnit repeat). The trigger text is the VARIES line.
  - `not_found`: two entry-path harnesses with different drivers targeted it, ran, were read with `dla
    trend`, and measured the holder flat in both (verdict `constant`). After the first without growth
    write a second, different one (other entry points, other inputs, the rejected-input paths); the same
    driver twice does not count.
  - `unmeasured`: two such runs, but at least one verdict is not `constant` (nothing read the holder's
    size there: `executed`, `unknown`...). That is no evidence either way: the report says "not checked".
    After one such run the item's fix asks for a size reading (a probe of the holder) and a rerun first.
  - `unchecked`: it grew only in drivers that are not entry-path. A capture series that `dla summarize`
    wrote from the captures of a harness counts as growth in that harness when a passed column of it is
    tied to the finding (the trend gives the target `grew`); it says nothing for a target no passed
    column is tied to.
  While the queue was on and more than the floor of the budget is left, a confirmed or strong leak-side
  finding that is `unchecked` gives an item of kind `trigger` in `dla run status`, the final gate and the
  stop hook, right after the queue items; its fix is the `--entry` command with every unchecked finding
  of the runtime. `dla ledger confirm` is not blocked by it (confirmation says the holder grows). At or
  under the floor the item is not raised and the report says the trigger was not checked for lack of time.
  A candidate that no probe can read is still a target: use the writer lines to make its units reach
  it; `executed` then tells you its code ran.
- `dla harness run H1` builds once and measures every point (`--mode both` in driver mode). It records the
  dependency-path variables it ran with (`PYTHONPATH`, `NODE_PATH`, `CLASSPATH`, `GOFLAGS`, `GOWORK`,
  `LD_LIBRARY_PATH`, `DYLD_LIBRARY_PATH`, `VIRTUAL_ENV`), and a rerun of the harness (`dla harness run`,
  `dla alloc-test`, `dla intervene`) sets the unset ones from the last run and prints `env_reused`; a variable you set wins. Give a
  harness run or alloc-test Bash call a timeout of 600000 ms. `dla alloc-test` lengthens its extra window only while the whole command stays inside `DLA_COMMAND_SECS` (default 420 s), and a longer window is left to `--extra`, run as a command of its own. The Python test loop (and the JUnit repeat harness) with `--capture` ends by itself within `DLA_COMMAND_SECS` (default 420 s, seven minutes), and `_attention` says what it shortened; a plain loop runs up to its limit per key mode (1800 s for the pytest loop), or `DLA_COMMAND_SECS` when that is set, and the tool may move it to the background: wait for it. Run `dla harness run <H>` for it as a plain foreground command with the tool's longest timeout. When the tool moves the command to the background because it runs long, wait for the notice that it ended and do other read-only work meanwhile. Never start it with the shell's `&` or `nohup` and never put it under `timeout`: a shell background job is killed when the command returns, and a cut run writes no series. A command that was cut anyway leaves its process running: `dla run stop` stops it and the run goes on (the next `dla harness run` of the same harness stops it at its start too, and says so in `_attention`); `dla run abort` ends the run for good, so it is never the answer to a cut command. A run made with `--capture` after a full series exists is for the capture: it does not print `SERIES TOO SHORT`, and its `_attention` names the two `dla summarize` commands that read it. A harness that `gen` wrote must be run, or the
  blocker recorded on `intake.workload` (`--status unresolved --reason env_unavailable|tool_missing|build_fails|privilege_declined
  --remedy "<what blocks it>" --runtime <rt>`; it closes the queue of that runtime only, and is refused for a runtime whose harness wrote a series), before any finding of its runtime is closed `no_harness`, `not_exercised` or `time_budget`; `dla ledger resolve` refuses with
  `harness-not-run` while budget remains, and with `target-pending` while a pending candidate of an open queue is closed that way. Once its manifest loads, `harness run` leaves `harness/H<n>/attempt.json`.
  A runtime whose entry points were discovered (`dla workload discover`) needs a harness before
  those closes too: with none generated and budget left, `dla ledger resolve` refuses
  `harness-not-generated` and prints `dla harness gen --lang <rt>`. The blocker reasons and a blocker
  recorded on `intake.workload` stay accepted, so an unattended run can always finish.
- Raw captures for stage 6 come from flags of the same command; each is a separate, costlier run, so
  add one only for a harness that grew (a passing column), not for every harness. The run keeps its heap
  dumps under `DLA_CAPTURE_KEEP_MB` (default 2048) by deleting whole sets of other harnesses that a summary already read, oldest first
  (the entries stay in `captures.json` as `pruned`, and `dla summarize` of such a file prints the `dla harness run` that takes it again), and refuses
  (`insufficient-resources`) a capture that would leave less than `DLA_DISK_FLOOR_MB` (default 1024) free, with the `dla summarize` of the oldest unread set and a smaller `--dumps`:
  - JVM: `--capture heap,histogram,jfr,nonheap` or `--capture all` (`--dumps <N>` heap dumps,
    default 4). Command-mode heap dumps are separate processes, so `heap-graph` cannot compare them;
    a driver (`--driver`) takes all dumps in one process.
  - Node: `--capture heap,alloc,nonheap` (sampling heap profiles, resources by creation site, V8
    snapshots). Command-mode snapshots are separate processes (histograms only); a snapshot series for
    `heap-graph` needs a driver. Snapshots need about 12x the heap in free memory and hold memory contents.
  - Go: `--capture alloc,nonheap` (heap profiles, goroutine dumps and the goroutine leak profile; an older
    project toolchain gets one extra pass with a cached Go 1.27, else a `missing` row).
  - Python: `--capture histogram,alloc,nonheap,heap` (type counts, tracemalloc stacks and memray when the
    program's interpreter has it, threads, tasks, ResourceWarning sites, and with `heap` the holder chains
    of the objects made at the lines that grew, read by `heap-graph`). `alloc` and `heap` slow the points
    that take them; a growing `py.blocks@` line is explained by `--capture alloc,heap` (one run, two summarize commands).
    A holder of the project (a module global or a class attribute of a project source file that is not test code) that
    keeps a growing line and that no finding has the owner of is the first thing to act on, before the next driver and
    before any alloc-test: `dla summarize heap-graph` prints it first (`_attention`), the gate and `dla run status` list it before
    everything else, and `dla harness gen --next` is refused with `measured-holder-first` until the `dla ledger add ... --owner
    <owner> --site <line> --holder static/global --region heap` it prints is run. A holder of the tests (the driver, a file of test code, the test runner)
    is no finding: the gate and `dla trend` say how many lines the test code holds. A line the unit does not execute proves
    nothing (a branch it does not take allocates nothing): an alloc-test that says `inconclusive` because the line did not run is not evidence against the leak.
  - Rust and native, program started directly: `--tool valgrind` (memcheck XML plus the vgdb chain
    files) or `--tool heaptrack` (`heaptrack_print` report and a first-to-last diff) instead of a
    measured series. A wrapper (make, sh) gets no vgdb chain. A missing tool refuses with
    `tool-missing` and leaves a `missing` coverage row.
  - The output lists the files under `captures` and prints the `dla summarize` commands to run
    next (the full list is in `harness/H<n>/captures.json` when the output was cut).
- `dla trend S1` gives the shape and slope gate per column; read the `passed` columns and their
  `candidates`, and the `targets` of the harness (verdict per declared target, see the queue above).
  A passed column with no candidate is growth nothing explains yet.
  `dla trend S1 --against S2 --finding F3` compares fresh with repeated keys.
- `dla sample --pid <P>` samples a running process (see Local process). `dla gap S1` splits
  process memory into accounted and unexplained; `dla gap S1 --residual` totals growth, subtracts
  what confirmed findings explain and opens an open item for the rest.
- Column names, the gate and the residual rule: `references/evidence-and-report.md`.
- End of the stage: `dla gate check --stage classify`. A pass unlocks the archetype tables
  (`references/<lang>-archetypes.md`, `references/known-leaks.md`); read the one for your runtime now.
  They are lists of mechanisms to compare with what you measured. A row never opens a finding by
  itself, and a hit in the list is only a hypothesis until `dla ledger test` and `confirm` make it one.

## 5. Confirm

For each passed column tied to a candidate `F3`:

- Sibling first: `dla ledger add --sibling-of F3 --origin hypothesis --hypothesis N-WARM --refute-if
  "<result that would refute it>" --evidence E7`. The hypothesis starts with one of `N-ALLOC`,
  `N-HEADROOM`, `N-WARM`, `N-HWM`, `N-SCALE`, `N-INTENT`, `N-OBSERVER`, `N-RELEASE`.
- `N-RELEASE` is growth only while the caller skips a release the API requires (`stop`, `close`,
  `dispose`, `unsubscribe`, `cancel`); with the release called on every unit the series is flat. Its sibling
  names the line that releases the holder: `dla ledger add --sibling-of F3 --origin hypothesis --hypothesis
  N-RELEASE --remover <file:line> --refute-if "<result>" --evidence E7`. Only an alloc-test on a driver made for the finding in which that
  line ran decides it (confirm when it favors non-leak, refute when it favors leak: the holder grows with the
  release called, a leak of the project); a runtime that cannot count lines (the JVM, native code, or a coverage
  record that says the tool could not count the line) is accepted and the decision carries the note `remover run
  not shown`. Where the runtime counts lines (Rust, Go, Node, Python) an alloc-test with no coverage record, or
  one made before the sibling named the line, is refused (`release-not-run`): `dla alloc-test <H> --finding F3`
  after the sibling is added writes the record.
- Two drivers made for the finding whose newest alloc-tests disagree (one favors leak, one non-leak) hold the
  confirm of the leak (`drivers-disagree`): the refusal asks what the flat driver does that the other does not,
  and the way out is the `N-RELEASE` sibling above, or another non-leak sibling that names the difference,
  refuted by a new alloc-test on a driver made for the finding.
- An explanation that says `removal: on-release` with a remover (`dla ledger explain F3 --removal on-release
  --remover <file:line>`, accepted for a finding under test as well as a confirmed one) asks for the same run
  with the release called: until an `N-RELEASE` sibling of the root has decided it, `dla ledger confirm` is
  refused (`release-untested`) and a confirmed finding is listed by the final gate under that name. A
  confirmed sibling decides it whatever remover it names (the growth was measured flat with a release called,
  so the report counts the finding apart, "grows only while callers skip the release", never as a confirmed
  leak); a refuted sibling decides it only when it names that same remover line (a release that did not stop
  the growth says nothing about another one).
- `dla ledger test F3 --evidence E9`, citing the harness `workload` evidence.
- `dla alloc-test H1 --finding F3` re-runs the harness with extra points and a purge and records a
  discriminator whose `favors` is `leak`, `non-leak` or `inconclusive`. The alloc-test runs on a harness that
  targets the finding, runs the project's own workload, or measured it (a column of its series tied to the finding, growth evidence the finding cites, or a capture summary that names it), never on another one: the other is refused with `harness-not-about` before it runs. After an alloc-test that favors leak on a driver made for the finding (a hook driver that targets it), run the commands of its `next` in order (the refute of each open non-leak sibling, then the confirm with the growth evidence); a finding with such an alloc-test is confirmed or refuted, never closed unresolved (`leak-favored`). An alloc-test of the project's whole workload or of a test loop that favors leak does not isolate the finding: its next step is a narrower driver, and closing it unresolved stays possible.
- A series of another driver that never showed the growth is not evidence against it: when the deciding column of a finding is flat from its first measured point of the alloc-test's series, the result is `inconclusive` ("this series does not show the growth of F3 ... so the unit of H does not feed it") and `next` names the harness that measured the growth; run the alloc-test there. Only a column that grew in the main window and then stopped is a plateau (`N-WARM`). The harness the finding was raised on and an entry-path harness of the finding are the exceptions: a harness the finding cites evidence from (the `dla harness run` record of a harness that runs the project's own workload, a growth record of one of its series or a capture summary of it; the run record of a hand-written hook driver does not count) reads a flat series as before and says that no growth showed there, or that the growth did not come back there, because a leak grows with every unit; an entry-path harness asks whether a caller can feed the holder, so a flat reading there keeps its meaning. A harness that only declares the finding a target or has a probe for it, and that the finding cites nothing from, is another driver.
- A column that grows in steps (a `Vec` that doubles its capacity, a pool that adds a block) scatters around a straight fit by the size of its steps, and its robust slope over an extra window with one late step is zero, so neither a rise "within three noise units" nor a flat slope says anything about it: the column reads growth that continues when the extra window ENDS above the main window's maximum by more than the noise, the column's minimum rise and the drift floor (a spike that came back down is not one). Without a step in the extra window it reads `inconclusive`, with the `--extra` that runs past the next step, until the flat stretch since the last step is longer than the next gap is expected to be: the gaps of a doubling container grow (each about twice the one before), so that is twice the last gap plus a point spacing, else the longest gap; only then is it a plateau. An `inconclusive` alloc-test on a driver made for the finding that names a longer window leaves the finding undecided (`ledger resolve` refuses the close, the gate lists it) while the budget is over its floor: run the `dla alloc-test <H> --finding <F> --extra <n>` it prints.
- Refute the loser: `dla ledger refute F3.n1 --evidence E13` when it favors leak,
  `dla ledger refute F3 --evidence E13` when it favors non-leak.
- `dla ledger annotate F3 --holder <holder>` when the finding has no holder (`--owner`, `--region`,
  `--site` fill other gaps; a holder already set changes only with `--evidence`, see the heap-graph
  note below), then `dla ledger confirm F3 --evidence E11`, citing the passing
  `dla trend` evidence. A refusal names what is missing.
- An owner is set once. When it is wrong, add a finding with the owner in the form the evidence names,
  at the old finding's site (`dla ledger add --origin growth-series --evidence E --site <F3's file:line>
  --owner X`; the heap-graph output lists the owners), and merge the old one into it with
  `dla ledger duplicate F3 --of F7` (a duplicate needs the same owner or the same site), or resolve the old one.
- The passing column must be tied to `F3`: its probe (`probe:<owner>`), a group column at its site,
  or a column that lists it under `candidates`. A per-site count column (`node.listeners@`, `node.timers@`,
  `go.goroutines@`, the Python `py.blocks@<file:line>`) counts what is alive now that one line made (for `node.listeners@` the listeners at that line still attached to live objects after a forced collection, so a rising value means those objects are kept, not that the line was called often; evidence-and-report.md says what each counts) and ties only to the finding whose own site is that line;
  when none is there, `dla trend` prints the `dla ledger add ... --site <file:line>` that makes it (for
  `py.blocks@`; the final gate prints it too, and both name the lines largest growth first, so the first commands are for the lines that grow most). A refusal `growth-not-tied` means the growth you cite
  belongs to another holder or to the whole process (`os.rss`, heap totals). Then add a probe for
  `F3`'s holder and rerun the harness, or resolve `F3` `suspected_static_only` with a remedy; never
  confirm one holder from another holder's growth. If `confirm` succeeds with a `warning` that the tied
  column observed another holder, run the `dla ledger annotate F3 --holder H --evidence E` command the
  warning prints (the heap-graph evidence decides the holder, not the census name).

### Label

After a leak-side finding is confirmed, `dla ledger label F3 --suggest` (read only) shows, per
archetype, the alternative of required evidence kinds that is met, or the kinds still missing and the
command that produces each. To record a label: `dla ledger label F3 --as L-COLLECT --evidence E11,E14`
(`--evidence` defaults to the evidence the finding cites). The ledger accepts it only when:

- the finding is confirmed or strong, and the ID is an `L-*` for a leak-side finding (an `N-*` goes on
  a non-leak sibling whose hypothesis names it);
- one `requires` alternative of the archetype is met by evidence tied to this finding;
- the finding's holder is one of the archetype's holders (a refusal `label-holder` prints the
  `ledger annotate --holder --evidence` fix when growth evidence observed another holder);
- every look-alike the archetype disconfirms (`N-*`) that exists as a sibling is refuted.

A region that differs from the archetype's is recorded as a warning in the label, not a refusal. The
latest label wins. DLA never picks one: when nothing fits, or the evidence is missing, record
`dla ledger label F3 --as UNCLASSIFIED --note "<holder and mechanism in your own words>"`. That is a
correct result, and the finding is reported with the same weight. With `DLA_ARCHETYPES=off` (or no
`data/archetypes.toml`) only UNCLASSIFIED is accepted.

## 6. Attribute and explain

Turn the captures into bounded evidence with `dla summarize <op> <files...>`. Run the commands
`dla harness run` printed, one per op and file format (the op x runtime x backend table, tools and
coverage rows are in `references/backends.md`; `dla summarize --list` prints backend names by op and runtime and a `missing` list of tools absent here; `--list --op <op>` or `--list --runtime <runtime>` prints one row per adapter).

| Op | Use it for | Gives |
|---|---|---|
| `heap-graph` | HPROF dumps or V8 snapshots of one process (3 or more), 3 or more command-mode heap captures of one harness (a per-point series over n), the native vgdb chain, or the one Python holder-chains file (`py-1.retain.json`: who keeps the objects of the growing lines) | retention path per dump, a `holder:` growth column, `via_holders` |
| `type-histogram-diff` | class histograms, shim stack groups | growth by type or by allocation stack |
| `alloc-stack-diff` | JFR old objects, valgrind, heaptrack, dhat, LeakSanitizer, Go heap profiles, Node sampling profiles, Python tracemalloc and memray | growth by allocation stack, site is the first project frame |
| `non-heap` | thread dumps, class loaders, NMT, descriptors; Go goroutine dumps and leak profile; Node resources; Python threads, tasks, ResourceWarnings | counts by group; ties to a finding only by creation site (Go goroutines, Node `Type@file:line`, Python threads and tasks); a JVM class loader group ties by exact loader class to the finding whose holder is declared with that class; JVM thread dumps and the other counts never tie |

Reading the result:

- `gate` pass or fail says whether a column grows strictly enough. `passed` lists the columns that
  did, each with a `tie` (rule `holder`, `site` or `type`, and the key). `needed` says what is
  missing; `candidates` lists every finding tied by exact identity (holder, site or recorded writer) at one place; `ambiguous` lists only type matches that hit several findings (they tie none).
- Growth confirms only the holder it measures. A tie exists only when the column measures the same
  holder as the finding, carries the finding's site (or a writer the census or you recorded), or the
  growing type is the finding's recorded accumulation class, its declared element type, or its own plain declared type when that is a project class (not a generic, JDK or Kotlin type; an instance field of its own class type is a chain link, not a holder). `--finding F`
  narrows to such columns; it never forces a tie. Whole-process and total columns (`os.*`,
  `jvm.*`, thread totals) never tie.
- A Node or JVM heap-graph result names the holder it observed (`observed_holder`). `dla ledger annotate F
  --holder H` fills a holder when the finding has none. The holder kind is the kind of the retention root.
  For a finding with no holder, `needed` prints the annotate command; run it and summarize again. When
  the finding already has a different holder, `needed` prints
  `dla ledger annotate F --holder H --evidence <growth evidence id>`; run it as printed. The ledger
  accepts a change of a set holder only with heap-graph growth evidence whose passing column is tied to F
  and observed H (`holder_kind`); otherwise it refuses.
- Per-point series: `heap-graph` forms a series over n when 3 or more inputs are all command-mode heap
  captures of one harness listed in `.dla/<run>/harness/H<n>/captures.json` (kind heap, distinct x, one
  label). It orders them by n, skips the one-process checks, keeps the format checks, uses the same
  strict-growth dump-series gate and `dump-plateau` discriminator, and says `series_kind: per-point` with
  the n values. Other dumps keep the one-process rule. `dla harness run` prints the command for
  command-mode heap captures with 3 or more files of one format.
- A JNI harness (`dla probe` lists the boundary): after the harness run, `dla correlate H1` in the managed
  worker ties native growth to a managed finding (`references/backends.md`, Correlate). The managed
  footprint bounds the native slope even when its column misses the trend gate.
- A `go-goroutineleak` result is a second signal; it never refutes and never confirms alone.
- An empty, flat or failed-gate result never refutes a leak: the capture may have missed it (a
  sample, a short run, a retention the tool cannot see). Only `dla alloc-test` or the
  `dump-plateau` discriminator can favor non-leak.
- A missing tool is a coverage row (auto) or a `tool-missing` refusal (explicit `--backend`): record
  the candidate `unresolved` with reason `tool_missing` and the install remedy; do not hand-run the tool.
- Data values (thread names, labels, paths outside the project) are shaped as `<len:pattern:hash>`
  unless the run has the raw-values consent. Read `raw` (path and sha256) only when the bounded
  result is not enough.

Cite it. The `growth-series` evidence id of a tied, passing column goes into `dla ledger confirm F3
--evidence E11,E14` together with the passing `dla trend` evidence; the retention-path or
allocation-stack evidence ids of the same call are the attribution. If the ledger answers
`growth-not-tied`, the cited column does not measure F3's holder: pick another capture or resolve
`suspected_static_only`, never loosen the tie.

Name the missing pairing: what should have released, removed or stopped, not a weak-reference
workaround. Record the writers and removers with `dla ledger annotate F3 --writer file:line --remover
file:line` and the mechanism in your own words with `--note "<text>"`.

### Explain

Every confirmed or strong leak-side finding needs a stored explanation before the run can finish
(`gate check --final` lists the ones without):

```
dla ledger explain F3 --tag inferred --adds src/Cache.java:88 --removal never --text "<one line>"
```

- `--tag observed` needs `--evidence` (a retention, intervention or tied growth record that shows the
  pairing); `inferred` is a reading of the code.
- `--adds` names the sites that add to the holder; they must be recorded writers (annotate them
  first) or the finding's site. `--removal` is `never`, `not-found`, `conditional`, `wrong-key`, `on-release` or
  `unreachable`; the last four need `--remover file:line`, which must match a recorded remover. `on-release`: removed only when the caller calls the API's release; a confirm then needs N-RELEASE refuted on a driver that calls it.
- `--text` is 40 to 600 characters on one line. It must name the site or the owner, the holder kind or
  the owner's last name, an adding site and how removal fails. DLA checks that these are stated and
  consistent with the record; it cannot check that they are true, so read the code first.
- The latest explanation wins. `dla ledger add --explanation` is refused from ledger schema 6.

### Strong, last and only when time allows

`dla ledger strong F3 --evidence E20[,E21]` marks a confirmed leak-side finding strong on a second
class of evidence that is independent of the growth record that confirmed it (different tool, tool
class and source):

- retention: a retention-path or allocation-stack record that names the finding's holder (from a heap
  dump through `dla summarize heap-graph`, or the vgdb chain); a histogram diff never counts, it shows
  what grows and not who holds it;
- intervention: `dla intervene H1 --finding F3 --stub-writer src/Cache.java:88` (or `--patch fix.diff`)
  runs a scratch copy with the writer removed and records whether the growth went away; an effect of
  `growth-removed` is the record to cite. `growth-remains` and `inconclusive` are kept and never
  refute (`references/backends.md`, Intervene).

If the growth record has no signal (an older `dla trend` record), run `dla trend` again and cite the
new record too. A refusal names both sides and the command that produces the missing kind. Do this
after explaining, never instead of it.

### Verify every confirmed finding

Verification is not limited to runs with workers. Once the leak-side findings are confirmed (after
`dla ledger merge` when there are workers), for each confirmed finding `F3`: `dla bundle F3`, then one
`dla:verifier` subagent given only the bundle directory, the run id, `F3` and the manifest sha256. The
bundle holds raw evidence and up to four code excerpts around frames that the evidence names; it does not
hold the site, the hypothesis, the label or the explanation. The bundle of a finding that grew in the test loop
also carries `test-loop/<H>/tests.json`: the test classes that fed the holder in the loop, with the entries each
added per run, and the classes that ran and added nothing (measured by `dla alloc-test <H> --finding F3`; without
that run it lists the classes that ran and says which of them feeds the holder was not measured; a Python test loop lists the
test files that ran and measures nothing per file). For each harness behind the evidence (at most four) the bundle also holds
`harnesses/<H>/`: its driver without the generated target block and `ran.txt`, the project functions that ran in its measured
program (`ran-classes.txt`, the classes loaded, for a JVM harness; the header says when the coverage length is not recorded or the list was cut, and then an unlisted function may still have run), so the verifier can tell whether a consumer or a drain it assumes ran at all. The verifier states a site, holder and
mechanism in words, decides from them whether the owner would call this a defect, picks an ID or
UNCLASSIFIED and runs `dla ledger verify`. A verifier that reads the finding as bounded, intended or
proportional to load records the matching `N-*` ID; the ledger accepts it, the label disagrees and the open
item carries its mechanism, which starts `reads as non-leak:`. `N-WARM` and `N-HWM` say the level stops: when
an alloc-test on the finding measured a live heap column that favors leak and kept growing over its extra window,
`dla ledger verify` refuses them (`verify-contradicts-measurement`) unless the mechanism names that evidence id
and the line that bounds or empties the holder. A different site, holder or
ID opens an open item that shows both mechanisms; resolve it by reading the code. A run that is not
verified prints `Verified: no` for each confirmed finding and still reports.

## 7. Rule out non-leaks

Test the sibling explanations: allocator retention (`N-ALLOC`, `dla alloc-test` trims or purges and
looks for a plateau), deferred collection (`N-HEADROOM`), warm-up caches (`N-WARM`), pool
high-water marks (`N-HWM`), workload scaling (`N-SCALE`), intended retention (`N-INTENT`), the
instrument itself (`N-OBSERVER`). Growth a discriminator shows to be non-leak ends refuted:
`dla alloc-test H1 --finding F3`, then `dla ledger refute F3 --evidence E12`. A non-heap residual
finding is tested like any other (`dla alloc-test H1 --finding F`); its `N-WARM` sibling covers JIT
and class-metadata warm-up (references/jvm.md). A candidate the
harness exercised whose column did not grow gets the same test and is refuted when the plateau
verdict favors non-leak. When no column tied to any candidate grew, one unbound `dla alloc-test
H1` judges the whole workload; if it favors non-leak, refute each exercised candidate with that
evidence. A candidate that no harness reached is neither confirmed nor refuted, and is not closed while
`dla run status` shows an open `queue` for its runtime: run the next batch (stage 4). Once the queue is
empty or closed, `dla ledger close-rest [--remedy "<text>"]` dispositions every open candidate that is
not pending in an open queue, through the rules of `dla ledger resolve`: `suspected_static_only` when
the finding has static evidence, else `unresolved`, with reason `not_exercised` (`time_budget` when the
queue closed at the floor), except a finding a harness that declared it measured (verdict `constant`,
`changed` or `executed`): that one is `unresolved` with `inconclusive`, at the floor too, and the counts
it prints list `inconclusive` beside the other two; and a remedy built from the finding's history ("targeted in H2 and H3, its
holder did not change: write a unit that adds a new key to <owner>"; "ranked 143 (tier 4), not
targeted: dla harness gen --driver --probe F143") unless you give one. It prints counts by
disposition and the ids it left open, with the batch command; it never touches findings under test. Code that exists only for another operating system (an unguarded top-level import of a module that one system's library has, a branch on the platform, a Go file named for another system) is not ranked, and `close-rest` closes it `suspected_static_only` with `env_unavailable` and a remedy that names the system it needs and the one this run is on: measure it by running the project's tests or a driver on that system. A finding a passed growth column points at (or a trend gave `grew`) is never closed unmeasured: `close-rest` leaves it and prints, in order, the sibling, `dla ledger test <F> --evidence <workload evidence>` and `dla alloc-test <H> --finding <F>`; `ledger resolve` of it is refused (`growth-not-measured`) until an alloc-test decides it, and the final gate lists it with those commands (a `finding` item, or a `growth` item for one already closed). Growth a dump series measured (a summarizer's growth record with a passed column that names the finding, or a dump discriminator that favors leak) is the same lead, with the dump route (`refute`, `test`, `confirm` of the summarizer's own `needed` line) until a newer dump discriminator that does not favor leak, an alloc-test that favors non-leak, or a leak confirmed on dumps of the same capture decides it, even when `close-rest` or `resolve` closed the finding earlier. A holder that belongs to the measurement and not to the project (a class of the harness's own driver sources, the DLA agent, the profiler the capture starts) is left out of the holder table, the findings, the dump leads and the gate's capture items, and `dla summarize heap-graph` names it on one line (`the measurement's own holders, left out: ...`); a JDK cache, a `thread:<name>` holder and a project class stay leads. A dump lead is also decided by a confirmed non-leak explanation of its holder: the route offers `dla ledger add --sibling-of <F> --origin hypothesis --hypothesis N-OBSERVER|N-INTENT ...`, `dla ledger test`, `dla ledger confirm <F>.n<k> --evidence <the retention-path record of the holder>` (a record of a dump that names the holder and what keeps it; any other evidence is refused) and `dla ledger resolve <F> --as unresolved --reason inconclusive --remedy "explained by <F>.n<k>: ..."` (the explanation lifts the lead; it does not refute the root, which still needs a discriminator that favors non-leak), the newest record decides, and a route that would need a site or a holder nobody can fill in starts with `dla alloc-test <H> --finding <F>` on the harness the dumps came from. Growth measured on a test loop or on the project's own workload is decided by an alloc-test on a driver made for the finding (`dla harness gen --lang <rt> --driver --probe <F>`), or by one that favors non-leak: a leak or inconclusive result on the loop does not let it close, because many objects of the program are alive there together and another holder may keep what grew. A runtime detector hit with a site and no measurement verdict is listed the same way. `intake.workload` cannot be recorded as a blocker (`tool_missing`, `env_unavailable`, `build_fails`, `privilege_declined`) while a harness ran and wrote a series for every runtime with candidates (`workload-ran`); a flat probe is a verdict about one target.
`dla ledger resolve F6 --as suspected_static_only --reason not_exercised --remedy "<text>" --evidence E4`
(or `--as unresolved` when no static evidence exists) stays the way to close one finding by hand once its
queue is empty or closed. A `target-pending` refusal says F6 is pending: run the batch command it
prints; never close it with another reason. A failed build or a run without usable points (`harness-failed`)
confirms nothing. Closing with `no_harness`, `not_exercised` or `time_budget` while a generated harness of the runtime was never run, or never built with nothing else of the runtime run and no blocker recorded (`harness-not-run`; the build is then the step), or while the runtime has discovered entry points and no harness (`harness-not-generated`), is refused when more than 10 minutes and more than 20% of the budget remains; if only the user can unblock the harness (services, credentials, data), ask the user once, naming the finding ids and the exact input, before closing.

## 8. Final gate

`dla gate check --final` is the gate before the report. It needs everything the stage gates need, plus:
every confirmed or strong leak-side finding has an explanation and a checked trigger (an item of kind
`trigger` while it is unchecked and the queue is on with time left: stage 4, the trigger of a leak); every enumerated candidate of every
backend is dispositioned (while a runtime's queue is open, one `queue` item leads the list with the
batch command as its fix, and each pending candidate carries that command; every other open
candidate carries `dla ledger close-rest`); every non-flat trend column is tied to a dispositioned finding (a whole-process column and a JVM type-count column that ties to no finding are accounted for by the residual rows instead); checklist
answers cite evidence that exists; no worker slice is unmerged; the integrity seals match (see
`references/safety-and-effects.md`); the run is not aborted. Work through the `missing` list. What cannot be
done is recorded: `dla ledger close-rest` for the candidates the queue has finished with, else
`dla ledger resolve F3 --as unresolved --reason <r> --remedy "<what to do next>"`. Pick the reason that says what happened: `not_exercised` (nothing reached it);
`inconclusive` (it was measured and the measurement cannot decide: too few points, no plateau yet,
a single snapshot, an inconclusive discriminator; `unresolved` only, and the ledger needs a
measurement tied to the finding: a discriminator or intervention for it, a growth column tied to it, or a residual,
non-heap or capture record it already cites, else it refuses with `measurement-required`; a
harness run alone does not count); `no_harness`, `env_unavailable` (after a run of a harness that declared the finding failed; or on `intake.workload`), `build_fails`,
`privilege_declined`, `tool_missing` (what stopped the run); `time_budget` only when the deadline
is near or a command was refused for time with nothing smaller that fits (`dla ledger resolve`
refuses it with `time-left` while more than the larger of 10 minutes and 20% of the budget remains,
unless a command of the core was refused with nothing smaller that fits after the finding was added;
a worker's refusal counts only for that worker). A non-heap residual is decided before any close: add a
finding for it (`--origin residual --region non-heap`), an `N-WARM` sibling, then
`dla alloc-test H --finding F`; the plateau of the extra window tells warm-up from a leak. With workers: `dla ledger merge` first, then
verification, then this stage. A harness that was generated, never run (a run you stopped, a `dla harness run` refused for time, or one that failed on unfilled DLA-HOOK bodies, does not count; a harness whose build failed, with nothing else of the runtime run, is listed too, with the build step) and has findings closed without exercise is a missing item of kind `harness_not_run` while budget remains. After `dla ledger merge` the core judges every worker's harness against the run's deadline only, so a worker that stopped at its own, nearer deadline can leave its harness listed: run it from the core or record its blocker on `intake.workload`. `dla run status` shows the same open items in short.

Two more final items keep a run from ending with the budget unspent. Each has a fix and an escape
recorded on `intake.workload` (`dla ledger resolve intake.workload --status unresolved --reason <r>
--remedy "<text>" --runtime <rt>`), so an unattended run always has a way out. The escapes differ in the reason:
`coverage_contradiction` accepts any reason with a remedy (`time_budget` only once the time left is
at or under the floor), `budget_left_unrevisited` only a blocker reason (`env_unavailable`, `tool_missing`, `build_fails`, `privilege_declined`; on a ranked finding `env_unavailable` also needs a failed run of a harness that declared it).

- `coverage_contradiction` (id: the runtime): a runtime ran iterations, has discovered entry points
  and exercised none of them. It is not judged for Rust and native, whose exercised entry points are
  never recorded, nor for Python without `sys.monitoring`. The text carries the iteration count and,
  for the JVM, how many project classes loaded (a driver that ran project code but called no listed
  entry point). "0 of N exercised" after
  a run is not a result. Fix: fill the DLA-HOOK bodies of the runtime's driver harness so it calls an entry
  point and run it, or make one with `dla harness gen --lang <rt> --driver` and fill and run the harness
  that prints (never the command harness that produced the zero); or record why it cannot (reason `not_exercised`).
  A JUnit repeat (`dla harness gen --lang jvm --junit`) has no hooks to fill: when every harness
  of the runtime that ran is one, the fix says the project's tests reach N of M entry points and names the hook driver to make.
  A harness whose build failed (its attempt record says `build_fails`) is told to fix the build, not to
  make another driver, only when no hook driver of the runtime has built: it is newer than every
  harness that ran, or it is a hook driver that never built. Once a hook driver has built (it ran, or
  its last attempt is not a build failure), the step names the newest such driver and its DLA-HOOK bodies,
  whatever failed to build around it, older or newer, driver or command harness; the `build_fails`
  blocker is not offered beside it. The edited clone `dla intervene` makes is never that driver: it is marked when it is made, even if the intervention stops before it records anything.
- `budget_left_unrevisited` (id: a finding, or the runtime): more than the larger of 10 minutes and
  20% of the budget is left and either findings are closed `time_budget` with no command of the core
  refused with nothing smaller that fits since they were added (put one back under test with `dla ledger test F --evidence E`), or findings
  are closed without exercise in a runtime with discovered entry points and no harness
  (`dla harness gen --lang <rt>`, or its `--driver` step when gen would refuse for lack of a workload; entry points that discovery marked `no_harness` count, since a
  harness is what reaches them). A blocker reason on `intake.workload` for the runtime clears both for that runtime.

## 9. Report and revisit

`dla report` writes `report.md` from the ledger and prints it; show it exactly as printed. Then
revisit, as a loop with an exit:

1. `dla run status`: `queue` per runtime (`open`, `pending`, the next batch and its `command`),
   `budget.remaining_seconds` is the time left, `next_command` the next step (the batch command while a
   queue is open), `revisit` lists up to 10 findings that are `unresolved` or `suspected_static_only`
   (`revisit_total` gives the count), each with `id`, `state`, `reason` and `remedy`;
   `harnesses_generated`, `harnesses_run` and `closed_static_only` show whether anything was measured.
2. A queue is open: run its batch (stage 4, steps 1 to 5), then `dla ledger close-rest` once it is
   empty or closed. Otherwise take the first `revisit` item, preferring one whose runtime has a harness
   that can run, and run what its `remedy` or `next_command` names. A result that settles it moves it
   out of `revisit`. A remedy that names a targeted workload ("write a unit that adds a new key to
   <owner>") is run as one: `dla harness gen --lang <rt> --driver --probe F<n>`, fill the hooks,
   `dla harness run H<n> --mode both`, `dla trend S<n>`.
3. `dla report` again, then repeat from 1. The report's `Queue:` line says how many ranked candidates
   were targeted, in how many harnesses, with which verdicts, and how many were not targeted. Each
   confirmed or strong finding has a `Trigger:` line; one that is `not checked` while time is left is
   an open `trigger` item: run its `--entry` command first.

Stop when every remaining item has a reason and a remedy that a command cannot clear now (a blocker,
or something only the user can supply) or the deadline has passed, then judge the newest report. There
is no fixed number of rounds: ending with most of the budget unspent and entry points unexercised
measured nothing. Never ask the user whether to continue while time is left. To stop early,
`dla run abort --reason "<why>"` closes the run (with budget left and work open it needs `--blocker <kind>`, and for tool, build, environment and privilege `--evidence <H<n>|checklist item>` naming a failure the run recorded, and the confirmed findings still go to the verifier).

The final gate, `dla gate check` and `dla run status` count actions, not dependents: `N item(s) missing (and D more that wait on them)`. A line that stands for others says `(+K waiting on it: A, B, C, ...)`: the whole-process columns and residual rows that wait for one open item are that open item's line, the queue candidates are the queue's line. Work the list from the top: queue, findings whose column grew, triggers, open items, findings, the rest. The stored gate file keeps every item.

A finding a passed growth column points at is not closed without an alloc-test (`growth-not-measured`). The column points at the finding the trend lists and, for a finding added after the trend ran (from this very column), at the finding with the column's own `file:line`. When another finding of the same harness has an alloc-test that favored leak and is confirmed, strong or under test, and the two are duplicates by `dla ledger duplicate`'s own rule (the same owner or the same site), the fix line, `close-rest` and the final gate offer `dla ledger duplicate F --of G` first: the growth is then part of the measured finding, and the alloc-test route follows as the alternative for a leak of its own. Another site of the same leak with a different owner and file is not a duplicate by that rule, and needs its own alloc-test.

The growing columns of one capture summary (`dla summarize alloc-stack-diff`, type and histogram diffs, heap graphs: series of source kind `dump`) that passed the capture rule and tie to no finding are one action per trend, not one each: `N growing column(s) of the capture summary T (shape) passed its gate and are tied to no finding; the largest: a, b, c`, with one `dla ledger add --origin growth-series --evidence E`. `dla trend` judges such a series by the capture rule `dla summarize` used (three captures are enough; a count column of one block whose bytes grew reads `resized`), so E is a record whose gate passed; the finding takes the site of its largest passing column, stands for the evidence (both its byte and its count columns) and the report lists the other columns under it (`Also growing in the same capture`). The series names the harness every capture lay under, so `dla alloc-test <that harness> --finding <the finding>` is accepted; when that harness is a hook driver and the finding was made from the series (or the driver was made for it), the finding is a lead, and closing it `unresolved` by text (`inconclusive`, `not_exercised`) is refused with `growth-not-measured` while the budget is above its floor. When a finding the evidence ties to was decided by an alloc-test, the other stacks of that evidence are its context and need nothing. Columns of measured series keep one item each.

A unit that calls the holder's own writer is read as `grown only by calling the registration function itself` only when the census says every writer site runs at start-up or in an initialiser. A writer the census does not read so (a handler, a function a run-time caller reaches with a key from a parameter) is a public entry: its growth through the driver is `reproduced through the public API`. With no census facts on the writer sites the trigger is `not checked`.

### A probe that read nothing of its holder (`not_wired`)

`not_wired` is a reading of its own: the probe read nothing, or only part, of the holder. It is not a
miss and not "not reached": the target was NOT MEASURED. It does not feed the two-driver rule. `dla trend` and the
queue never rescue it to `executed`; only an alloc-test of an absent site asks coverage. The
detail says the cause, and each cause has its own fix (the same text as `references/recovery.md`):

- Untracked (Go, `no tracked object of type`): call `dlaTrack(<your T>)` in setup of the same driver and
  run the harness again; `dla harness run` prints `PROBE NOT WIRED` first for the probes that have no column.
- No size (`could not read the field`): the probe cannot read a size of that field kind; the target
  needs another reading (a site or a count column), not `dlaTrack` and not another driver.
- No reason recorded: the probe read nothing and nothing said why; read the limitations of the run, and
  give no `dlaTrack` advice.
- Path failed (Python or Node, `attribute path failed`): the module loaded and the tool could not
  resolve the holder's path. A run whose coverage shows a line that adds to the holder ran settles it
  after one run (a class that cannot be found at module level needs it too); otherwise a changed driver
  that calls the holder's writers is tried once.
- No instance (Python instance probe): no live instance of the class existed at any checkpoint; keep one
  alive until the last checkpoint.
- Partial read (`partial read`): the probe read part of the holder (frozen objects, also when no instance
  was found among the rest, a value with no length, a walk the object cap or the deadline cut). Growth of the
  part counts; a flat part is not a reading. A cheaper driver may read all of it when the time limit cut the
  read, never when the object cap cut the walk; in Python, objects that were frozen while an instance of the class was alive are read only by a driver that does not call `gc.freeze` after it builds instances (a freeze before any instance existed hides nothing).

A pending not-wired target goes to a focus batch. Two runs of different drivers that both read it
`not_wired` settle it as unresolved, not measured, with its cause (one run for the path cases above).
