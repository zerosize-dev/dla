# Go agent and drivers

| File | Role |
|---|---|
| `zz_dla_harness_test.go.tmpl` | command mode: written next to a `package main` as `zz_dla_harness_test.go` |
| `zz_dla_driver_test.go.tmpl` | driver mode: written into the package under test as `zz_dla_driver_test.go` |
| `zz_dla_goleak_test.go.tmpl` | optional goleak check, build tag `dlagoleak` (driver mode only) |

Standard library only (the goleak file excepted). Every identifier and every import alias starts with
`dla`/`DLA`, so the files cannot clash with the package they are dropped into. Both main templates
carry the same dump engine between `DLA-ENGINE-BEGIN` and `DLA-ENGINE-END`; check that they agree with

```
diff <(sed -n '/DLA-ENGINE-BEGIN/,/DLA-ENGINE-END/p' zz_dla_harness_test.go.tmpl) \
     <(sed -n '/DLA-ENGINE-BEGIN/,/DLA-ENGINE-END/p' zz_dla_driver_test.go.tmpl)
```

## Command mode

```
cd <scratch project root>
DLA_ARGS='["-n","2000"]' DLA_HARNESS_OUT=... DLA_PROJECT=<scratch project root> \
go test -vet=off -count=1 -run '^TestDLAHarness$' \
  -coverprofile <harness dir>/cov/<n>.out -coverpkg=./... ./cmd/x
```

`TestDLAHarness` sets `os.Args` to the program name plus `DLA_ARGS` (a JSON array of strings; the
workload's own flags), calls `main()`, and writes one `exit` record from a deferred function, so the
record is written even when `main` panics. `main` calling `os.Exit(0)` is a panic under `go test`;
the harness recovers it, notes it in `limitations`, and counts it as a normal end. `os.Exit(n)` with
`n != 0` ends the process at once: only `tick` records exist then (`DLA_TICK_MS`, a limitation to
record). The default `go test` timeout is 10 minutes; pass `-timeout` for long runs. The test binary
prints the workload's stdout; keep it in the harness log.

## What the dump records

- `values` after `runtime.GC()` twice: from `runtime/metrics`, `go.heap_live` (`/gc/heap/live:bytes`),
  `go.heap_objects` (`/memory/classes/heap/objects:bytes`), `go.total` (`/memory/classes/total:bytes`),
  `go.released` (`/memory/classes/heap/released:bytes`), `go.stacks`
  (`/memory/classes/heap/stacks:bytes`), `go.goroutines` (`/sched/goroutines:goroutines`; includes the
  test runner and the workload's main goroutine); and the `os.*` figures from `/proc/self/status`.
  `values_pre_gc`: `go.heap_objects`, `go.total`, `go.goroutines`, `os.rss` before the collections.
- `values_in_run` and `in_run` (command mode only, on the `exit` record): the reading taken while
  `main` ran, see "The in-run sampler" below. Absent in driver mode and when no sample ended.
- `groups["go.goroutines"]`: the goroutine profile (`pprof.Lookup("goroutine").WriteTo(w, 2)`)
  parsed in-process and counted by the `created by` file:line, relative to `DLA_PROJECT`
  (standard-library sites as `$GOROOT/src/...`, other paths unchanged; a path with spaces is kept whole, the site being the line up to the last ` +0x<pc>`). Goroutines created by
  `testing.*`, `runtime.*` and the harness ticker are left out; goroutines without a creator (main)
  are not grouped.
- `purge`: `DLA_PURGE=free-os-memory` records `go.released`, `go.total`, `go.heap_objects`, `os.rss`,
  `os.rss_anon` right after the collections and again after `debug.FreeOSMemory()`; `gc` records the
  pre- and post-collection figures; other kinds are a limitation.
- `tick` records every `DLA_TICK_MS` (when set): no forced collection, the metrics, OS values and
  the goroutine groups. The profile stops the world for a moment, so keep the interval above ~100 ms.
- `detectors`: goleak output (driver mode, tag `dlagoleak`).
- Coverage comes from `go test -coverprofile`; the dump carries none. Command mode runs every point with `-coverprofile <cov>/<label>.out -coverpkg=./...`. A driver run keeps its measured process uninstrumented and runs the driver once more afterwards, one round of `DLA_STEP` units with `DLA_WARMUP=0`, no captures and no sampler, with `-coverprofile <cov>/p1-<mode>-cover.out` and `-coverpkg` naming every module of `go list -m` (`<module>/...`, one per workspace module, `./...` when the go command cannot say), so the driver package need not be the package of the target. `go tool cover -func` reads the profiles (without `GOFLAGS=-mod=mod` in a workspace, which Go refuses there).

## The in-run sampler

The `exit` record is written after `main` returned, so state owned by locals of the workload is
dead when the base columns are read: a program that fills a local index per request reads flat and
its heap profile is empty although the heap grew while it ran. In command mode `TestDLAHarness`
therefore starts a sampler goroutine (`dlaStartSampler`) right after the ticker and stops it first in
the deferred function.

- Schedule: the first sample at 2 ms after process start; after a sample that ended at `t` with `spent`
  ms spent inside samples in total, the next starts at `max(1.15 * t, spent / 0.25)`. The ratio keeps a
  short point supplied with samples and makes the number of samples grow with the logarithm of the
  run; the budget keeps the samples to a quarter of the elapsed time at the moment one starts (a sample
  in progress can overshoot once). The constants are named in the template with their measurements.
- A sample: `runtime.GC()` once, `runtime/metrics`, and with alloc capture the heap profile into memory
  (newest kept). A sample that ends after the exit path started is dropped: it would read a dead heap.
  The sampler never panics into the workload.
- The reading: the floor envelope of the samples (each sample's reading replaced by the lowest reading at
  or after it), read at three quarters of the run time by interpolation between the samples around that
  time. Not the maximum (it rises with the number of samples) and not the last sample (it carries the
  transient of batches in flight): the floor is flat on a flat workload and rises with a leak. It is read
  at one share of the run, not at the sample nearest to it: the geometric schedule puts the last
  sample at a different share of each run (63 to 96 % in measured runs of `go-header-index`, 40 % in
  one under load), so the nearest sample put the points of a series over `n` at different shares of
  their work and one point could fall below the one before it. When no sample ended after three
  quarters of the run, the floor of the last four samples is continued to that time (never below
  zero slope, at most four times the last sample's time; otherwise the last reading is kept) and a
  limitation says so.
- Record fields: `values_in_run` (`go.heap_live`, `go.heap_objects` of that sample) and `in_run`
  (`samples`, `window_samples` (samples that ended in the last third), `reading_ms` (the time the reading stands at), `end_ms`, `spent_ms`, `statistic` = `floor-at-three-quarters`, `how` = `interpolated`, `extrapolated` or `last`, `last_sample_ms`, and `sample_ms`/`sample_live` for the last 48 samples). The series gets
  `go.heap_live.in_run` and `go.heap_objects.in_run` (bytes, gauge, heap, after GC, no baseline).
  Existing columns are unchanged.
- `limitations`: no sample ended before exit; no sample ended after three quarters of the run (the floor of the last samples is continued, or the last reading kept); a runtime
  metric is unavailable; alloc capture without an in-run profile (the exit profile is written); and,
  whenever a reading exists, that it is a floor and a lower bound.
- `DLA_INRUN=off` switches the sampler off. Driver mode has no sampler: its checkpoints are taken
  while the loop runs.

## Raw captures (`--capture alloc,nonheap`)

`dla harness run <H> --capture alloc,nonheap` sets `DLA_CAPTURE` and `DLA_CAPTURE_DIR`. The engine
(`dlaCapture`) writes into `DLA_CAPTURE_DIR/<pid>/` after the two forced collections of a record and
lists each file in the record's `captures` array (`kind`, `file`, `role`, `bytes`, `ms`, `error`):

| Kind | File | What |
|---|---|---|
| `alloc` | `go-<n>.heap.pb.gz` | `pprof.Lookup("heap").WriteTo(f, 0)`: in-use bytes and objects by stack, as of the last collection. Command mode writes the profile of the last in-run sample (role "taken in the run at <ms> ms") instead of an exit-time one, so one heap profile per point; with no in-run sample the exit profile is written and a limitation says so |
| `nonheap` | `go-<n>.goroutine.pb.gz` | the goroutine profile, protobuf (stacks the goroutines are blocked in; no creation site) |
| `nonheap` | `go-<n>.goroutine.txt` | the same profile at `debug=2`, with the `created by` frame of every goroutine |
| `nonheap` | `go-<n>.goroutineleak.txt` | `pprof.Lookup("goroutineleak").WriteTo(f, 2)`: goroutines the runtime proved blocked forever |

Driver mode captures at the checkpoints `dumpHere` picks (`DLA_CAPTURE_DUMPS`, default 4: the end of
the warm-up, the last round and evenly spaced rounds between), so a series of 3 or more files comes from
one process. Command mode captures at exit, one process per point (the heap profile is the in-run one, above). The profile of a point is taken at a different share of its run, so `dla summarize alloc-stack-diff` puts the profiles on the axis of the bytes the process had allocated (the sum of `alloc_space` in each profile), not on the capture number, and orders the profiles by it, whatever order the points were taken in. `tick` records capture nothing.

- `alloc` sets `runtime.MemProfileRate` (`DLA_MEMPROFILE_RATE`, default 4096) from a package variable
  initializer, before the test or the workload runs. The profile is a sample: sizes are estimates.
- The goroutine text is skipped above 200000 goroutines (an `error` entry says so).
- `DLA_GO_LEAK_ONLY=1` writes only the goroutineleak file. `dla harness run` sets it for the separate
  leak pass (below); nothing else measured in that process is used.

### The goroutineleak profile

Generally available from Go 1.27; Go 1.26 has it behind `GOEXPERIMENT=goroutineleakprofile`. The
toolchain is decided by `dla probe` (`probe.json` field `go`, coverage row `go/goroutineleak`) and
again by `dla harness run`:

| The project builds with | What `dla harness run` does | Coverage row |
|---|---|---|
| Go 1.27 or newer | the main run writes the profile | `ran` |
| Go 1.26 | the main run gets `GOEXPERIMENT=goroutineleakprofile` | `ran` |
| older, Go 1.27+ in the module cache | one more process runs the same loop with `GOTOOLCHAIN=go1.27.x` and `DLA_GO_LEAK_ONLY=1`; command mode runs the last point only. Its files are listed under the main run's label | `ran` (`blocked` when that pass fails) |
| older, nothing cached | the run goes on without the profile | `missing`, hint `dla install go-toolchain-1.27` |

`dla install go-toolchain-1.27` runs `GOTOOLCHAIN=go1.27.0 go version`, which makes the go command
fetch that toolchain into the Go module cache (outside the project). It needs consent tier 1.

The printed commands: `dla summarize alloc-stack-diff <heap profiles>`, `dla summarize non-heap
<goroutine dumps>` (growth by creation site, tied to the finding at the `go` statement) and
`dla summarize non-heap <goroutineleak files>` (a `should-be-dead` evidence: a second signal that
never confirms alone and never refutes; an empty profile proves nothing, because goroutines held by
a global and runnable goroutines are not reported).

## Driver mode

```
go test -vet=off -count=1 -run '^TestDLADriver$' [-tags dlagoleak] ./<package dir>
```

One process, one `checkpoint` record per round (`x` = units completed), the last one with the purge
and, with the tag, the goleak report (the ticker is stopped first). Because the file lives in the
package under test, the hooks can use unexported identifiers and package variables; `GoVar` probes are
read by the optional `probes` hook (below), which fills the `probes` list of every checkpoint.
A Go `--next` batch is one package (the best-ranked pending candidate and the pending candidates of its
package directory), and the driver is generated in that directory, so a test file of it reads every
unexported name of the targets; `dla harness gen --next --package <dir>` picks the directory. The
header of the target block names the package. The directory is named from the project root, and the
driver is built and run from the module that holds it (the nearest `go.mod` at or above it), whatever
module the workload is in: `build.cwd` and `run.cwd` of the manifest are that module and the package is
`./<dir relative to the module>`. When the work copy holds more than one `go.mod` and the project has no
`go.work`, `dla harness gen` writes one at the root of the copy that lists every module directory, with
the highest `go` directive of the modules, so the modules of the repository resolve from the copy. A
package directory whose only non-test Go files are generated is refused (`--next` skips it and says so in
`_attention`).

### Field probes and `dlaTrack`

A target whose holder is a field of a struct type (`container-field`, `registry-field`; census owner
`<pkg path>.<file>.<Type>.<field>`) gets a probe in `probes.json`:
`{"id":"P1","finding":"F7","target":{"kind":"go-field","package_dir":"health","type_name":"Server","field":"updates"}}`.
The engine (shared by both templates) reads them from the file `DLA_HARNESS_PROBES` names, so the model
writes no probe code: `dlaTrack(v any)` registers an object (a pointer to a struct, or a struct) in
`dlaSetup`, or in `dlaUnit` for an object created later. At every non-tick checkpoint, for each field
probe, the engine sums the size of the named field over the tracked objects whose struct type has that
name (generic instances count by the name before `[`) and writes a probe record
(`id`, `name` = `Type.field`, `path` = `<dir>.<Type>.<field>`, `size`); the series column is
`probe:<dir>.<Type>.<field>`. The size is `Len()` of a map, slice, array, chan or string, found by
reflection (`Len` works on an unexported field; no `unsafe`); a pointer or interface field is followed
one level (nil is 0); a `sync.Map` or any type with no length gives no size and an `error` text. With no
tracked object of the type the record carries `error`: "no tracked object of type T: call dlaTrack(<your
T>) in setup"; `dla trend` then reads the target `not_wired` with that reason (not measured, not a miss); `dla harness run` warns `PROBE NOT WIRED` on its first attention line, and one retry with a changed driver is allowed before the target is settled as not measured. The engine holds the
tracked objects (`dlaTracked`), which keeps them alive for the rest of the process: track only
long-lived objects. A field probe is only in the package the driver is in; the entry-path harness
(`--entry`) uses the same driver and the same probes. The fields are read between rounds, never while a
unit runs.

### Placeholders

| Placeholder | Where | Meaning |
|---|---|---|
| `@@DLA_PACKAGE@@` | all three files | package name (`main` in command mode) |
| `@@DLA_STEP@@` | driver | units per round (default for `DLA_STEP`) |
| `@@DLA_WARMUP@@` | driver | warm-up rounds (default for `DLA_WARMUP`) |
| `@@DLA_ROUNDS@@` | driver | measured rounds (default for `DLA_ROUNDS`) |
| `@@DLA_REPEAT@@` | driver | repeated key space size (default for `DLA_REPEAT`) |

Run-time environment of the driver: `DLA_KEY_MODE` (`fresh` uses `key = i`, `repeated` uses
`key = i % repeat`), `DLA_STEP`, `DLA_WARMUP`, `DLA_ROUNDS`, `DLA_REPEAT`.

### Hooks

| Hook | Signature | Fill with |
|---|---|---|
| `DLA-HOOK setup` | `func dlaSetup()` | construct the services/caches/pools; keep them in package-level variables; `dlaT` is the running `*testing.T` |
| `DLA-HOOK unit` | `func dlaUnit(i, key int)` | one unit of the workload for `key`; derive ids and payloads from `key` so a repeated key reproduces an earlier request |

| `DLA-HOOK probes` (optional) | `func dlaProbes() []map[string]any` | one `dlaProbe(id, name, path, size)` per probed package variable (`GoVar`); `size` is its entry count; leave `return nil` when there are none. Struct-field probes need no code here: `dlaTrack(obj)` in `dlaSetup` |

The hooks are `dlaSetup`/`dlaUnit` (not `setup`/`unit`) so they cannot collide with identifiers of
the package under test.

### goleak

`zz_dla_goleak_test.go.tmpl` (`//go:build dlagoleak`) sets `dlaGoleakCheck` to `goleak.Find()`.
`dla harness gen --driver` writes it and `dla harness run` passes `-tags dlagoleak` only when
`go.uber.org/goleak` resolves offline; otherwise the driver skips the check and the manifest
records the gap.
