# Evidence and report

How the measurements are named, how `dla trend` judges them, what a discriminator is, and which
ledger rules turn that evidence into a confirmed or refuted finding. All numeric thresholds below
are provisional: they are uncalibrated until benchmark milestone M7, and every trend, alloc-test
and residual result says so (`calibrated: false`, or a limitation "thresholds are provisional").
Do not present a gate verdict as more precise than that.

Contents: Series (Column names) · Trend (The slope gate) · Discriminators · Ledger rules for dynamic
findings · Residual · How the report shows it (the lines, the coverage warning, the explained section,
the closing message) · Integrity.

## Series

A series is one table of measurements: `.dla/<run>/series/S<n>.json`. Rows are points ordered by
`x`; columns are named values. `axis` says what `x` means: `n` (units of work, command mode),
`iteration` (units completed, driver mode) or `seconds` (`dla sample`). The first `warmup` points
are warm-up and are left out of every test. `source.kind` is `harness`, `sample`, `alloc-test` or
`gap`; `source.mode` is `fresh`, `repeated` or `native` (command mode: keys as the workload makes
them). `events` holds things done between points, such as a purge (`purge:trim`). `limitations`
lists what the series could not measure. Only `dla` writes series.

Every column has a unit (`bytes`, `count`, `ratio`, `seconds`), a kind, a region and flags:

- **kind**: `gauge` (a level in bytes) or `counter` (an integer count of units: goroutines, fds,
  entries). Gauges are judged by the statistical gate, counters by the every-delta rule.
- **region**: `heap` (managed heap, allocator live bytes and holder probes), `off-heap` (native
  allocator, direct buffers, `gap.unexplained`), `non-heap` (threads, goroutines, stacks, fds,
  timers, listeners, metaspace) or `process` (whole-process totals such as `os.rss`).
- **after_gc**: the value was read after a forced collection. A column ending `.pre_gc` is the
  same value read just before it. Sampled runtime heap columns (`dla sample`) are never after GC.
- **scope**: `process`, or `container` for `cgroup.*` figures (container-wide; on cgroup v1,
  `cgroup.current` includes page cache and is not comparable with `cgroup.anon`).
- **site**: the `file:line` the column is tied to (probe definition, creation site, allocation
  site); **finding**: the finding it was probed for.
- A series has at most 64 columns. Grouped and per-type columns beyond that are dropped, lowest
  growth first, and the drop is written to `limitations`.
- A per-site count column counts what is alive now that one line made, not how often the line ran:
  `node.listeners@<file:line>` the listeners registered at that line that are still attached to objects that are
  still alive, read after a forced collection (a rising value means those objects are kept);
  `node.timers@<file:line>` the timers set at that line that have neither fired nor been cleared;
  `go.goroutines@<file:line>` the goroutines alive now that a `go` statement at that line started; the Python
  `py.blocks@<file:line>` of driver runs the traced blocks allocated at that line that are still alive. Such a
  column ties only to a finding whose own site is that line.

### Column names

| Group | Names |
|---|---|
| OS, every run (Linux) | `os.rss`, `os.rss_anon`, `os.rss_file`, `os.rss_shmem`, `os.swap`, `os.vm_data`, `os.vm_hwm`, `os.pss`, `os.pss_anon`, `os.private_dirty`, `os.fds`, `os.threads` |
| OS, macOS / Windows | macOS `os.rss`, `os.phys_footprint`, `os.threads`, `os.fds`; Windows `os.rss` (working set), `os.private`, `os.pagefile`, `os.handles`, `os.threads` |
| Container | `cgroup.current`, `cgroup.anon`, `cgroup.file` |
| JVM | `jvm.heap_used`, `jvm.heap_committed`, `jvm.nonheap_used`, `jvm.nmt_committed`, `jvm.nmt.<category>`, `jvm.threads`, `jvm.classes_loaded`, `jvm.classes_unloaded`, `jvm.jit_seconds` |
| Go | `go.heap_live`, `go.heap_objects`, `go.total`, `go.released`, `go.stacks`, `go.goroutines` |
| Node | `node.heap_used`, `node.heap_total`, `node.external`, `node.array_buffers` |
| Python | `py.traced`, `py.gc_objects`; driver runs: `py.blocks@<file:line>` (live traced blocks allocated at one project line, only the sites that grew) |
| .NET | `dotnet.heap_used`, `dotnet.heap_size`, `dotnet.heap_committed`, `dotnet.gen2_size`, `dotnet.loh_size`, `dotnet.threads`, `dotnet.threadpool_threads`, `dotnet.timers`, `dotnet.alc_count`, `dotnet.allocated_bytes`; command mode adds `dotnet.<name>.in_run` |
| Rust, native | `native.live_bytes`, `native.live_blocks`, `native.peak_bytes` |
| Grouped counters | `<base>@<file:line>`, for example `go.goroutines@internal/notify/subscription.go:33`, `node.timers@src/heartbeat.js:15`, `py.blocks@src/render/font.py:580`, `native.live_bytes@src/decoder.c:29` |
| Holder probes | `probe:<target>` (entry or reachable-object count, a counter), `probe:<target>.bytes` (a gauge, when the runtime can estimate bytes) and, for a JVM class loader, `probe:<target>.classes` (the classes it defined) |
| Type counts | `jvm.class:<name>.count`, `py.type:<name>.count`, `dotnet.type:<T>.count` (top types by growth; the .NET counts come from the histogram capture and are read by `dotnet-gcdump-types`; heap summaries come from `dla-clrmd`; allocation stacks from `dla-alloc-json`) |
| Gap | `gap.accounted`, `gap.unexplained` |

A column's meaning depends on the mode. In command mode the process exits at each point and the
agent reads its figures at exit, after a forced collection where the runtime has one;
`os.vm_hwm` and the other peaks come from sampling the process while it runs, so a high-water
mark that was freed before exit shows only in the peak columns (`os.vm_hwm`, `native.peak_bytes`)
and not in the live ones. A Rust or native program that drops its memory before exit shows
almost nothing in `native.live_bytes`; use driver mode for per-round live bytes.

## Trend

`dla trend S1` analyses every column over its post-warm-up points and writes `trend/T<n>.json`.
Per column:

| Field | Meaning |
|---|---|
| `n` | post-warm-up points with a value |
| `mk` | Mann-Kendall test: `s`, `var_s`, `z`, `p_increasing` (one-sided), `tau`. Exact p for n up to 10 without ties |
| `sen` | Theil-Sen `slope` and `intercept`, with a 95% confidence interval `lo`, `hi` |
| `halves` | slope of the first and of the second half and their `ratio` (second over first) |
| `every_delta` | counters only: the number of consecutive deltas, whether all were at least 1, their `min` and `max`. The delta from the last warm-up point to the first measured point counts |
| `noise` | robust residual scale around the Sen line (1.4826 times the median absolute deviation) |
| `rise` | `slope` times the x-span of the post-warm-up points |
| `shape` | `flat`, `declining`, `steady`, `stair`, `spike`, `plateau` or `insufficient` |
| `gate`, `gate_failed` | `pass` or `fail`, and the reasons ("n < 8", "p >= 0.05", "decaying half-split", "delta < 1") |
| `candidates` | findings tied to the column: those whose site equals the column's site, else those in the same file within the same enclosing function or class |

Shape is the first of these that applies: `insufficient` (fewer than 3 points), `spike` (a
transient excursion that returns), `flat` (no significant rise and `|rise|` within 3 noise
units), `declining`, `stair` for a gauge the slope gate would fail that grew in at least two
separate steps that do not shrink and has not been flat longer than the next step is expected
(see below), `plateau` (rises in the first half, then levels off), `stair` (80% of the
rise in the largest third of the deltas), `steady`.

### The slope gate

A gauge column passes when all of these hold (current provisional thresholds):

- at least 8 post-warm-up points;
- Mann-Kendall `p_increasing` below 0.05;
- the lower end of the Sen interval above 0;
- the second half is not decaying: `halves.ratio` at least 0.5 (when the first half does not rise
  the ratio is undefined and the half passes if the second half rises);
- `rise` above 3 noise units.

A gauge that fails only the lower end of the Sen interval and the half split still passes, as shape
`stair` with a `gate_note`, when it grew in at least two separate steps (new maxima of more than
two scatters of the changes between points and of at least 1% of the column's top; two or more
point spacings between two of them) whose rises do not shrink (within one scatter), over more than
3 noise units, and its flat end is no longer than the next step is expected after the last one (a
doubling container steps ever further apart: twice the last gap plus a point spacing, else the
longest gap). A `Vec`, hash map, slice or list that doubles its capacity always ends a finite window
flat for about as long as all the growth before it, so a slope gate alone fails it. A flat end
longer than that, a ramp then flat, and steps that shrink keep the verdict above. `dla alloc-test`
reads the same steps over its extra window and decides whether the container stopped. A whole-process
total (`native.live_bytes`, `os.rss`) that passes this way still ties to no finding; it leads to the
residual rows and the allocation stacks.

A counter column passes under the every-delta rule, taken from CPython's refleak check: at least 8
points and every consecutive delta at least 1, so a single flat step fails it. The counter rule
needs no statistics, but it is strict: one point where the count does not grow, including after a
collection, fails the column.

Top-level `gate` of a `dla trend` evidence record is `pass` when at least one column of that
kind passed. Two evidence records are written, `growth-series` for gauge columns and
`unit-count-series` for counter columns; the authority is `test` for a harness or alloc-test
series and `live` for `dla sample`. The record's `passed` list holds, per column, `column`,
`region`, `site`, `finding`, `candidates`, `slope`, `lo`, `p`, `ratio`, `shape`, `unit`; it is cut
to the most important columns (those bound to a finding or site first) with a `truncated` count.
`dla sample` writes its own `growth-series` evidence without a gate; only `dla trend` sets one.

`dla trend S1 --against S2 --finding F3` compares a fresh-keys series with a repeated-keys series
and writes one `keys` discriminator. Growth in both modes favors `leak` (independent of keys).
Growth only with fresh keys that does not level off also favors `leak` (an unbounded key space).
Growth in neither favors `non-leak` (N-WARM). A plateau-shaped fresh column that is quiet under
repeated keys supports N-WARM and N-SCALE.

## Discriminators

A `discriminator` evidence record is the only kind that can move a finding to `refuted` or
confirm a non-leak. Only DLA tools write them (`dla alloc-test`, `dla trend --against`); there is
no command to add one by hand. Its `result` carries:

| Field | Meaning |
|---|---|
| `test` | `plateau`, `purge`, `gc`, `keys`, or a combination such as `plateau+purge` |
| `favors` | `leak`, `non-leak` or `inconclusive`. This is what the ledger reads |
| `supports` | for `non-leak`, the N-* ids the result supports (`N-WARM`, `N-HWM`, `N-ALLOC`, `N-HEADROOM`, `N-SCALE`); for `leak`, `["leak"]` |
| `finding` | the finding it is bound to, or null |
| `column`, `columns` | the tested columns, each with its own verdict and numbers |

After an alloc-test that favors leak on a driver made for the finding (a hook driver that targets it), run the commands of its `next` in order (the refute of each open non-leak sibling, then the confirm with the growth evidence); a finding with such an alloc-test is confirmed or refuted, never closed unresolved (`leak-favored`). An alloc-test of the project's whole workload or of a test loop that favors leak does not isolate the finding: its next step is a narrower driver, and closing it unresolved stays possible.

`dla alloc-test H1 [--finding F3]` re-runs the harness with `iterations + extra` points (extra
defaults to the iteration count) and a purge applied at the last point, then tests each chosen
column. The column is `--column`, else the one tied to `--finding`, else (a finding with a region
and no tied column) the region's primary column, else every column that passed the gate in the
latest trend of the harness plus `os.rss`; a peak or a size no purge can give back (`os.vm_hwm`,
`native.peak_bytes`, `os.vm_data`) is tested and reported, and votes only when nothing else
can. The file-backed pages `os.rss_file` vote on their plateau test alone: no purge gives
file-backed pages back, so its purge reading (kept in the result, marked `applies: false`) is not
weighed at all, and a plateau that cannot decide leaves the column inconclusive; the same
holds for those peaks and sizes and for `go.total` (everything the Go runtime has mapped: it only
steps up, and a purge moves bytes inside it). When only the length of the extra window holds a
plateau back against a purge that kept the growth, `dla alloc-test` runs the command again
with the extra window that expects three rises (up to eight times the first and at most twice,
as far as the time left allows) and says so in the limitations. `go.released` (heap the Go runtime handed back to
the system) is recorded and shown but never passes the gate: a rise of it is memory given back,
not memory held. For a JVM
non-heap finding the primary is `jvm.nonheap_used`, which must plateau together with every
`jvm.nmt.*` category that passed the gate in the latest trend and with `jvm.threads` and
`os.threads` (when those passed the gate, or when the harness has no trend yet);
`jvm.classes_loaded`, `jvm.classes_unloaded` and `jvm.jit_seconds` are reported and never decide.

- **Plateau test.** Main window = the first `iterations` post-warm-up points, extra window = the
  rest. If the extra slope is at least half the main slope and the extra rise exceeds 3 noise
  units (counters: every-delta over the extra window), the growth continues and the test favors
  `leak`. If the extra rise is within 3 noise units (counters: no net increase) the growth
  stopped: favors `non-leak`, supports N-WARM and N-HWM. A cache that fills and stops, and a pool
  that reaches its high-water mark, end up here. A column that grows in steps (a `Vec` that doubles
  its capacity) is read by its steps instead of its slope: a new maximum that holds at the end of the
  extra window is growth that continues, and a flat window shorter than the next step is expected to
  come (the gaps grow) is inconclusive, with the `--extra` that covers it. Anything else is
  inconclusive.
- **Purge test** (process and off-heap columns, and gauges). `drop` is the value before the purge
  minus the value after; `growth` is the value before the purge minus the value at the end of
  warm-up. A growth that is no more than the column's smallest rise (32 KiB for a byte column,
  the same minimum the plateau test uses; none for other columns) is `no-growth`: a few KB of
  live objects are not retained memory a purge could have returned. A larger growth is judged
  as below even when it lies inside the scatter of a noisy column.
  A drop of at least half the growth favors `non-leak` and supports N-ALLOC for a trim,
  free-os-memory, trim-native-heap or jemalloc purge, or N-HEADROOM for a gc purge. A drop of
  at most a fifth of the growth favors `leak`. In between is inconclusive. `--purge auto` picks the
  runtime's own purge (JVM `trim-native-heap`, Go `free-os-memory`, Python `trim` and `gc`, Node
  `gc`, Rust and native `trim`).
  A purge that kept the growth says the growth is held memory, not allocator or collector
  headroom; it does not say the growth goes on. A plateau with such a purge stands (favors
  `non-leak`, N-WARM and N-HWM, and the result's `note` says the growth is held) when the main
  window rose often enough that the extra window would have shown at least 3 more rises had the
  growth gone on (rises = points that set a new maximum by more than the noise unit, counted
  from the end of the warm-up; expected = rises x extra span / main span). Below 3 the plateau
  window may be too short for a slow stair and the result is `inconclusive`; the `next` line
  names how many extra points would reach 3, and the doubled `--extra` it prints converges.
  Growth that continues still favors `leak` and a purge that released it `non-leak`.
- **GC test**, when `.pre_gc` twins exist. A pre-GC series that passes the gate or shows a
  sawtooth while the post-GC series is flat favors `non-leak` and supports N-HEADROOM.
- **Overall verdict.** Bound to a finding it is that finding's column verdict. Unbound, it is
  `non-leak` only when every tested column favors non-leak, `leak` when any favors leak and none
  favors non-leak, else `inconclusive`. The same run also writes a new series (source
  `alloc-test`) and its trend.

An `inconclusive` discriminator moves nothing. Run again with a larger `--extra` or more
iterations (`dla harness run H1 --iterations N`), or record the item `unresolved` with reason
`inconclusive` (the discriminator is the measurement tied to the finding that the ledger asks for).

## Ledger rules for dynamic findings

A finding is leak-side when it is top-level or a sibling whose hypothesis is not an N-* id. It is
non-leak when it is a sibling whose hypothesis begins with `N-ALLOC`, `N-HEADROOM`, `N-WARM`,
`N-HWM`, `N-SCALE`, `N-INTENT`, `N-OBSERVER` or `N-RELEASE`. The family of a finding is its root plus all
siblings of the root.

| Move | What the ledger requires | Refusal code |
|---|---|---|
| `ledger test F3 --evidence E` | a `workload` evidence from `harness gen` or `harness run` among the cited or supporting evidence | `harness-required` |
| `ledger test F3` (leak-side) | at least one non-leak sibling in the family | `sibling-required` |
| `ledger resolve F3 --as unresolved` (any reason; `time_budget` while the budget is over the floor), `ledger close-rest` | the newest alloc-test bound to the finding, on a harness about it, does not favor leak, or favors it on something other than a hook driver made for the finding (a leak-favoring one on a driver made for the finding is confirmed or refuted: the fix is the refute of each open sibling, the test when it is a candidate and the confirm, with real ids; `close-rest` leaves the finding with them) | `leak-favored` |
| `ledger confirm F3` (leak-side) | a `growth-series` or `unit-count-series` evidence of authority test, live or dump whose result has `gate: pass` | `growth-gate-failed` (a cited discriminator is said to be no growth evidence, and the fix is the confirm with the growth evidence that passed) |
| | a cited passing growth column tied to the finding (probe, site, owner or `candidates`) | `growth-not-tied` |
| | the finding has a `site` and a `holder` | `site-required`, `holder-required` |
| | some non-leak member of the family is `refuted` | `nonleak-refutation-required` (when an alloc-test bound to the finding favors leak, the fix is the refute of each open sibling with it, then the confirm) |
| | no two drivers made for the finding have newest alloc-tests that disagree (one favors leak, one non-leak) unless a non-leak sibling added after the older of the two was refuted by an alloc-test newer than both, on a driver made for it other than the one that favors leak | `drivers-disagree` |
| | its explanation does not say `removal: on-release` with a remover while no `N-RELEASE` sibling of its root has decided it: a confirmed one, whatever remover it names (the finding is then counted apart, "grows only while callers skip the release", and is no leak to ask about), or a refuted one that names that same remover line (a refuted sibling that names another release says nothing about this one) | `release-untested` |
| | the growth is not only the unit's own calls of the registration function of a start-up registration (trigger `direct`; the fix gives one route, an entry-path harness whose unit does not call it, then `dla alloc-test`) | `registration-only` |
| `bundle F3` (confirmed or strong, leak-side) | the bundle holds an allocation or retention record when the growth is a count of blocks allocated at one line (`py.blocks@<file:line>`) and the runtime captures allocation stacks: run `dla harness run <H> --mode <m> --capture alloc` and the `dla summarize alloc-stack-diff` command it prints, then bundle again; a capture that was made and never summarized is refused too, and the fix is its summarize command | `stacks-not-captured` |
| `alloc-test H --finding F3`, `ledger refute F3` or `ledger confirm F3.n1` citing the alloc-test evidence of `H` | `H` targets the finding, runs the project's own workload (a command-mode harness with a workload, or a test loop), or measured something tied to it (a column of a trend of its series tied to the finding, growth evidence the finding cites, or an allocation-stack or retention-path summary of its captures that names the finding); the fix names the harness that does, and the driver of its own (`dla harness gen --lang <rt> --driver --probe F3`) | `harness-not-about` |
| `harness gen --next` (any language, any mode) | no holder of the project (a module global or a class attribute of a project source file that is not test code) that a capture showed keeps a growing line has no finding with its owner; the fix is the `dla ledger add ... --owner <owner> --site <line> --holder static/global --region heap` it names | `measured-holder-first` |
| `ledger confirm F3.n2` or `ledger refute F3.n2` (`N-RELEASE`, added with `--remover <file:line>`) | a cited alloc-test on a driver made for the finding in which the remover line ran (count above 0 where the runtime counts lines: Rust, Go and Node from the coverage record `dla alloc-test` writes, Python from the line counts of the series; a missing record or one from before the sibling named the line is refused, and the fix is `dla alloc-test <H> --finding F3`; the JVM, native code and a record that says the tool could not count the line are accepted with the note `remover run not shown`), favoring non-leak to confirm and leak to refute | `release-not-run` |
| `ledger confirm F3.n1` (non-leak) | a `discriminator` with `favors: non-leak`, and the leak-side root is `refuted` | `discriminator-required`, `discriminator-direction`, `leak-refutation-required` |
| `ledger refute F3` (leak-side) | a discriminator with `favors: non-leak` | `discriminator-direction` (none at all: `discriminator-required`) |
| `ledger refute F3.n1` (non-leak) | a discriminator with `favors: leak` | the same |
| `ledger annotate F3 --holder H` | sets holder, owner, region or site only when the finding has none; a different value is refused | `annotation-conflict` |
| `ledger annotate F3 --holder H --evidence E` (holder already set) | `E` is a heap-graph `growth-series` (dump or live) from `dla-hprof` or `dla-v8-snapshot`; one of its passing columns is tied to `F3` and has `holder_kind` equal to `H`. The record keeps `evidence` and `replaced_holder` | `annotation-conflict` (the message names the failed condition) |
| `ledger resolve intake.workload --status unresolved --reason <a blocker reason>` | no test-loop harness of the runtime (the JUnit loop, the pytest loop) that was generated and has neither a series nor a recorded finished attempt: run it with `dla harness run <H>` as a plain foreground command first | `loop-not-finished` |

A discriminator that names a finding counts only for findings in that finding's family. Refusals
name the missing item and the command that fixes it. A leak-side confirm needs a cited passing
growth column tied to the finding (its probe, a column at its site, a column naming its owner, or
one listing it under `candidates`); otherwise it is refused with `growth-not-tied`. On confirm the ledger fills `shape` and `region` from
the first passing column cited when the finding has none (a `process` region leaves `region`
unset).

From ledger schema 6 a confirmed finding can also carry a label, a stored explanation and a strong
mark. Each is a record of its own that replays from the ledger alone (a record carries its proof, so
old ledgers replay unchanged):

| Move | What the ledger requires | Refusal code |
|---|---|---|
| `ledger label F3 --as L-X` | F3 confirmed or strong; `L-*` on a leak-side finding, `N-*` on a non-leak sibling whose hypothesis names it; one `requires` alternative of the archetype met by evidence tied to F3; F3's holder among the archetype's holders; each look-alike the archetype disconfirms that exists as a sibling is refuted; an `L-*` ID has a row in the runtime's archetype reference (the runtime is the language of the finding's site, else its worker), or a shipped `known-leaks.toml` row names that archetype for the runtime (the Go ticker is L-REGISTER), unless `--note` says why none of the rows fits | `label-evidence-missing`, `label-polarity`, `label-hypothesis-mismatch`, `label-state`, `label-holder`, `label-disconfirm-open`, `label-runtime-row`, `unknown-archetype`, `archetypes-off` |
| `ledger label F3 --as UNCLASSIFIED --note ".."` | F3 confirmed or strong; a note; always allowed (also with archetypes off) | `empty-field` |
| `ledger duplicate F4 --of F1` | F4 and F1 are distinct leak-side top-level findings (no hypothesis), neither refuted, F4 not merged yet and F1 not a duplicate itself; both in one scope (the same worker or both core, and the same runtime by the language of the site when both sites have a known language) with the same canonical owner (qualified: a bare name matches nothing) or the same `file:line` site. F4's supports then count for F1 | `duplicate-state`, `duplicate-not-same` |
| `ledger strong F3 --evidence E` | F3 confirmed and leak-side; a passing growth record tied to F3; a second record that names F3's holder (retention) or removed the growth (intervention); the two records independent (tool, tool class and source differ); a holder kind the second record names equals F3's holder. A `histogram-diff` never counts | `strong-leak-only`, `strong-second-class-missing`, `strong-growth-unsigned`, `strong-not-independent`, `strong-holder-mismatch` |
| `ledger explain F3 ...` | the text names the site or owner, the holder, an adding site and how removal fails; `--adds` are recorded writers or the site; `--removal` agrees with the recorded removers; 40 to 600 characters | `explain-no-writer`, `explain-remover-recorded` and the other `explain-*` codes. On an artifact run (no source, so no writer can be known) the owner stands in for the site, `--adds` may be left out, `--removal` must be `not-found` and `--tag` stays `inferred` unless a retention path is cited |

The label of a finding is the latest `finding_labeled` record. `dla ledger confirm` also prints a
`warning` (not a refusal) when the passing column tied to the finding carries a `holder_kind` other
than the finding's holder; it names the observed holder and the `ledger annotate F --holder H
--evidence E` command that corrects it.

An `intervention` record (`dla intervene`) holds the control and treated series, the guards and an
`effect`: `growth-removed`, `growth-remains`, `inconclusive` or `invalid`. `growth-remains` and
`inconclusive` never refute a leak. `dla trend` writes a `signal` (tool, tool class, source hash) into
its growth evidence, which is how independence is judged.

## Residual

`dla gap S1 --residual` asks what growth nothing accounts for. Per region (`heap`, `off-heap`,
`non-heap`; whole-process growth has no region of its own and is not a residual row):

- `total` is the Theil-Sen slope of the region's primary column: the runtime heap after GC
  (`jvm.heap_used`, `go.heap_live`, `node.heap_used`, `py.traced`, `native.live_bytes`) for heap,
  `gap.unexplained` for off-heap (run `dla gap S1` first), `jvm.nonheap_used` (Metaspace, class space
  and code cache) for a JVM and `go.stacks` for Go for non-heap.
- `attributed` is the sum, over confirmed findings, of the slope of the passing column their
  growth evidence cites in that region (a column counted once), capped at `total`. A finding whose
  growth was measured as a count contributes no bytes and the limitation says so.
- `residual = max(0, total - attributed)`, against the provisional threshold
  `max(0.25 * total, 3 * noise / x-span)`.

Rows are written to `coverage.json` under `residual` (region, total, attributed, residual,
threshold, unit such as `bytes/n`, open item). A region above the threshold opens an open item
("unexplained growth: 2360 bytes/n in heap (S1)"); resolve it by adding a hypothesis
(`dla ledger add --origin residual --evidence E14 ...`) or by recording it unresolved. A later
`--residual` run that is below the threshold resolves the item it opened; the resolution is
attached to a finding (the residual-origin finding first, else the newest), not to the residual
evidence. `dla gap S1` (without `--residual`) splits process memory into `gap.accounted` (the
runtime's own accounting: NMT or committed memory for the JVM, `node.heap_total + node.external`,
`py.traced`, `go.total - go.released`, `native.live_bytes`) and `gap.unexplained`; when the
unexplained part passes the gate it names the `native` route and `dla alloc-test --purge trim` as
the next steps. Accounting of the runtime is partial: `py.traced` sees only Python allocations
made after tracemalloc started.

## How the report shows it

`dla report` is the only report writer. Under `Status:` and `Measured:` it prints a `Time:` line:
`Time: budget 3h (auto: 1 runtime, 362 candidates; extended by 30m), 2h58m used.` (a fixed
budget reads `Time: budget 45m, 12m used.`; the time used runs to the newest ledger line). When any
finding was closed `time_budget` the line ends with `<n> findings were closed for lack of time;
measuring them needs about <m> more minutes (a new run with --budget <total>m).` Pass that sentence
on to the user. The `Findings:` line counts the leak hypotheses and the non-leak explanations (the
`N-*` siblings) apart: `Findings: 37 enumerated, 37 dispositioned; leak hypotheses: confirmed 0,
strong 0, refuted 13, suspected 9, unresolved 2; non-leak explanations: confirmed 13, refuted 0,
suspected 0, unresolved 0; no leak confirmed`. A non-leak explanation that held is `confirmed` on its
side and its leak-side root is `refuted`, so one test is not two leaks; the closing `no leak
confirmed` appears when something was measured and no leak is confirmed or strong. A leak finding the
blind verifier reads as an `N-*` label is counted `confirmed but disputed by the verifier (reads N-INTENT) D`
and listed after the others: say it as "disputed", not as a confirmed leak. Read the leak side for the
verdict. For dynamic findings it prints:

- confirmed: `Growth: <column> <slope> <unit>/<axis> (<shape>, gate pass, E12)`, for example
  `Growth: probe:reports.builder.ReportBuilder.category_totals 36.73 count/n (steady, gate pass, E12)`;
- refuted: `Ruled out by: <test> (<favors>) E13`, from the discriminator, for example
  `Ruled out by: plateau+purge (leak) E13` for a non-leak sibling refuted because the growth went
  on;
- a `Coverage:` line with iterations and exercised entry points per runtime
  (`Coverage: python 7040 iterations, 10 of 10 entry points exercised`), or "not measured" for
  runtimes whose entry points cannot be measured (Rust, native); when a JVM run loaded project
  classes but matched no entry point it adds the count (`..., 0 of 225 entry points exercised,
  37 project classes loaded`): project code ran, the listed entry points were not the ones driven;
- confirmed or strong leaks: a `Trigger:` line, and the `Findings:` line ends with the counts by trigger
  (`confirmed and strong by trigger: reproduced through the public API 1, no trigger found 1, trigger not
  checked 0`); the findings section lists the reproduced ones first. `Trigger: grown only by calling the
  registration function itself (<writer>) ...` (counted `grown only by calling the registration function
  itself`) is a holder the unit fed by calling its writer: a leak only if run-time input reaches that call;
  say it so, never "reproduced". `Trigger: reproduced through the
  public API in H5 (varies: <text>)` is a leak that real use can make grow. `Trigger: not found: it grows
  when the harness passes new keys to <writer function>; two workloads through the public API did not
  grow it (H5: <varies>; H6: <varies>)` is an unbounded holder with no trigger found (both runs measured the holder flat). `Trigger: not
  checked: the entry-path harnesses H7 and H9 ran, but nothing measured the holder there (verdicts: ...)`
  is no evidence either way. `Trigger: not checked (<why>)` says why: queue off, the time at the floor, a blocker, or no entry-path harness yet;
- a `Queue:` line after `Coverage:`: how many of the ranked candidates were targeted by a workload and
  how they came out (`Queue: 24 of 121 ranked candidates targeted in 3 harnesses: grew 1, changed 3,
  executed 14, not reached 6; 97 not targeted`). "Not reached" is a candidate whose unit never reached
  it (`constant`, `not_loaded`, `not_executed`): fix the unit and run it again while time is left, it is
  not a result;
- each `suspected_static_only` or `unresolved` finding (section or table row) says how it was targeted:
  `Targeted: H2 constant, H3 not executed` (the harness and the verdict of its last run) or
  `Not targeted (rank 143)`. Read it before you quote the finding's remedy: `Not targeted` means no
  workload reached it yet, and the remedy names the command (`dla harness gen --lang <rt> --driver
  --probe F143`);
- a `Coverage warning:` line after `Measured:` (before `Time:`) when a runtime has discovered entry points and
  exercised none of them or fewer than half: it says that findings outside the exercised ones rest on
  reading the code and are hypotheses, not measured leaks, names the cause (no iteration recorded; or
  iterations ran and none called an entry point, so the driver did not reach the code under test; or
  most entry points were never called) and the step that would measure the rest: run the harness that
  was never run; fix the build of one that did not build (only when no hook driver of the runtime
  has built; when no iteration was recorded, the build failure is said once: in the step when that is the build step, else in the cause, unless a newer harness was tried and failed another way); fill the DLA-HOOK
  bodies of the newest hook driver that built; make a hook driver with `dla harness gen --lang <rt> --driver`
  when every harness that ran is a JUnit repeat (it has no hooks: the step says how many entry points the
  project's tests reach), when only a command harness ran, or when `dla harness gen` would refuse for lack of a workload with an
  iteration argument. When `intake.workload` records a blocker, the line ends `Blocked: ...` with its
  reason (and the runtime, when the answer names one) and remedy instead of a step. The warning is skipped only after iterations, when the exercised
  entry points of the runtime cannot be measured (Rust and native, or a Python without
  `sys.monitoring`); with no iteration recorded it stands for those too;
- a `## Explained, not leaks` section after `## Findings`: the confirmed `N-*` explanations (warm-up,
  bounded cache, load that scales, a high-water mark) with the discriminator that decided each. They are
  explanations, not leaks and not defects, and are never in the leak findings list;
- open items, including residual items, with the command that closes each. Two final items guard an
  early stop: `coverage_contradiction` (a runtime ran iterations, has entry points and exercised none)
  and `budget_left_unrevisited` (more than the floor of the budget is left while findings closed
  `time_budget`, or closed without exercise in a runtime with entry points and no harness). Each has a
  fix and an escape recorded on `intake.workload` (stages.md, section 8): any reason with a remedy for
  the first (`time_budget` only once the time left is at or under the floor), a blocker reason for the second;

For labelled, explained and verified findings it also prints, per finding:

- `Label: L-COLLECT (evidence: E11 unit-count-series, E14 retention-path)`; a finding with no label shows
  its ID line as UNCLASSIFIED and, when a note was recorded, `Label: UNCLASSIFIED (<note>)`. UNCLASSIFIED has the
  same weight as any ID;
- `Explanation (inferred|observed): <text>` and an `Explanation structure:` line with the adding sites,
  the removal and the remover;
- `Strong: second class E20 retention-path that names the holder, independent of the growth record E11
  (dla-trend)` (or `intervention that removed the growth`);
- `Verified: agrees (verifier site .., holder .., label ..; bundle ..)`, or `Verified: DISAGREES` with
  what differs and both mechanisms, or `Verified: no` for a confirmed leak nobody verified.

Show the report exactly as printed. If it says INCOMPLETE, say so and list what is open.

### The closing message

After the report, say it in this order, copying every number from `dla report` or `dla run status`:

1. One line from the `Findings:` line: leaks confirmed and verified, non-leak explanations (the `N-*`
   siblings: "explanation, not a leak", never "confirmed"), unresolved. Name each confirmed leak by its
   `Trigger:` line: reproduced is a leak, with what a caller varies; `not found` is "an unbounded holder,
   no trigger found", never "a leak" and never "disputed" for that reason alone; `not checked` says why.
2. The `Coverage:` line. When it shows 0 or a minority of the entry points exercised, say first that this
   run did not test the rest, so it neither shows nor rules out a leak there; name the cause and quote the
   ledger's remedy as printed.
3. One summary line for the `suspected_static_only` findings (count, why untested, remedy); the report
   file holds the list. Quote the `Queue:` line with it, and say how many candidates were not targeted.
4. What is open, from the gate's `missing` list, and what only the user can supply.

## Integrity

`dla` seals each protected file it writes (`ledger*.jsonl`, `state.json`, `coverage.json`, `report.md`)
by storing its length and sha256 in `<run>/integrity/<file>.seal`, under the same lock as the write.
`dla gate check`, `dla report` and `dla run status` verify the seals. A mismatch is a tamper item: the
report still renders, with `Status: INCOMPLETE` and the item named, and `gate check` fails. The hooks
(`references/safety-and-effects.md`) only make an accidental edit less likely; the seals are the
guarantee for those five kinds of file. The seals do not cover the other files `dla` generates for the
gates to read (trend, series, gate, bundle, intervene, harness output, evidence files); only the write hook
refuses edits to them. A `dla` command killed between a write and its seal leaves a `.pending` marker
instead of a tamper: the next `dla` write of that file, or `dla ledger merge`, seals it again when the
difference is the interrupted write itself (the sealed bytes are still the file's start, or the file is
what the writer announced). If a protected file really was changed outside `dla` (a restored backup, a merge conflict you
resolved), disclose it and run `dla run reseal --reason "<what changed and why>"`: it appends an
`integrity_resealed` record to the ledger, seals the files again, and the report lists the reseal under
Integrity. A run created before ledger schema 6 has no `integrity/` directory and is reported as unsealed,
not as tampered. If `report.md` is edited after it was rendered, the next `dla report` replaces it and
says so.

## Reading `not_wired`

A target read `not_wired` was not measured: the probe read nothing, or only part, of its holder. The
cause is in the detail, and the fix follows the cause (references/recovery.md, "A target that read
`not_wired`"): `dlaTrack` for a Go probe that tracked nothing; another reading for a field with no size;
one live instance kept for a Python instance probe; a cheaper driver for a partial read the time limit cut (none for the object cap); nothing for a
path the tool could not resolve once coverage shows the code ran. Report it with the cause's own words
(the detail's "not measured: ..." phrase), never as "not reached" or as clean, and never as "probe never
wired" unless the cause is the untracked one.
