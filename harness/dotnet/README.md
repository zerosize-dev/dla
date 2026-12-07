# .NET harness

Targets .NET 8 and newer. The agent is one assembly, `DlaAgent`, that the runtime loads into the
measured process; the driver and the xUnit v2 loop are small programs `dla harness gen` renders from
templates; the helper reads dumps and traces. The record format and the variables common to every
runtime are in `../README.md` ("Environment contract").

| Path | Role |
|---|---|
| `agent/` | `DlaAgent.csproj` and the sources below. BCL only. |
| `agent/StartupHook.cs` | The global `StartupHook` class (the runtime looks it up by that name) and `DlaAgent.Agent`: entry filter, modes, ticks, exit. |
| `agent/Values.cs` | The figures of a checkpoint, the forced collection and the purge. The only copy of this code. |
| `agent/Dump.cs` | Env helpers and the record writer (one JSON line per record). |
| `agent/Probe.cs` | `DotnetStatic` and `DotnetClass` probes by reflection. |
| `agent/Cover.cs` | Function coverage from the JIT events. |
| `agent/Sampler.cs` | Command mode: the in-run sampler (floor of the after-collection readings while Main runs, read at three quarters of the run; written as `values_in_run` and `in_run`). `DLA_INRUN=off` turns it off. |
| `agent/CaptureInRun.cs` | Command mode: in-run heap and histogram captures while Main runs; the newest two dumps are kept and the newest one with a complete stack walk, and no thread read by the conservative stack scan if there is a choice, is converted at exit. |
| `agent/DiagIpc.cs` | The request for a heap dump that the agent sends to its own runtime over the diagnostics endpoint (the message `dotnet-dump collect` sends, written by hand). |
| `agent/Capture.cs` | Histogram and heap captures (runs the diagnostic tools against the own process). |
| `agent/LoopHook.cs` | The xUnit v3 loop (`DLA_MODE=testloop`). |
| `tools/` | `DlaDotnetTools` helper (`heap`, `alloc`): see the files in `tools/`. |
| `driver/` | `DlaDriver.csproj.tmpl`, `DlaHarness.cs.tmpl`: the loop driver. |
| `loop/xunit2/` | `DlaXUnit2Loop.csproj.tmpl`, `DlaXUnit2Loop.cs.tmpl`: the xUnit v2 loop. |
| `tests/` | `dotnet test harness/dotnet/tests`: unit tests, the helper tests and process tests that build the driver, the v2 loop and a v3 test project from the templates and run them. `tests/apps/` holds the small apps (`holder`, `xunit2`, `xunit3`). |

## Environment of the agent

The hook is loaded with `DOTNET_STARTUP_HOOKS=<abs path of DlaAgent.dll>` on the target process
only (a global hook also loads into the SDK, MSBuild nodes and the compiler server). With an
existing value, join with `:` on Unix and `;` on Windows. Run the target as `dotnet <app>.dll`,
not `dotnet run`, so that no parent process loads the hook.

| Variable | Meaning |
|---|---|
| `DLA_HARNESS_OUT` | the JSONL file; without it the agent does nothing |
| `DLA_MODE` | `driver`, `command` (default) or `testloop` |
| `DLA_ENTRY_ASSEMBLY` | the simple name of the assembly the process starts (compared ignoring case); a mismatch writes one `exit` record whose only content is the limitation `DLA_ENTRY_ASSEMBLY <a> does not match entry assembly <b>: nothing measured`; a missing value writes `DLA_ENTRY_ASSEMBLY is not set: nothing measured`. Tool processes (`dotnet`, `MSBuild`, `VBCSCompiler`, `testhost`, `vstest.console`, `dotnet-*`) are skipped without a record. |
| `DLA_ITER` | command mode: copied into `x` of the exit record |
| `DLA_TICK_MS` | period of `tick` records (no forced collection, no probes, no captures) |
| `DLA_PURGE` | `gc`, `trim-native-heap` (Linux only; elsewhere the limitation `purge trim-native-heap not supported for dotnet on windows` or `... on macos`), anything else: `purge <name> not supported for dotnet` |
| `DLA_HARNESS_PROBES` | `probes.json`; kinds `dotnet-static`, `dotnet-class` are read, `dotnet-instance` gets the error `not supported for dotnet: instance probes need a heap walk; use the heap capture`; other runtimes' kinds are ignored |
| `DLA_PROJECT_ASSEMBLIES` | comma list of assembly names; turns on function coverage (`Ns.Type::Method`) |
| `DLA_CAPTURE`, `DLA_CAPTURE_DIR`, `DLA_CAPTURE_DUMPS`, `DLA_WARMUP`, `DLA_ROUNDS` | captures, see below |
| `DLA_DOTNET_TOOLS` | the directory of `dotnet-gcdump` and `dotnet-dump`; the helper is `<DLA_DOTNET_TOOLS>/../helper/DlaDotnetTools.dll` |
| `DLA_CAPTURE_AT_ALLOC` | command mode, with `DLA_CAPTURE_AT_MS`: the bytes the process has allocated (`GC.GetTotalAllocatedBytes`) when the in-run heap dump is requested. dla sets it to half of the bytes the calibration run allocated (`dotnet.allocated_bytes` of its exit record), so every point of a series is captured at the same share of its own work, whether its run is slower or faster than its calibration run. |
| `DLA_CAPTURE_CAL_ALLOC` | command mode: the bytes the calibration run allocated. dla sets it with `DLA_CAPTURE_AT_ALLOC`; the agent writes it back as `alloc_cal` in the note of its heap capture, so a reader can tell how far into its work the process was when the dump froze it. |
| `DLA_CAPTURE_AT_MS` | command mode, with a heap or histogram capture: the time of the agent clock (milliseconds since the agent started) at which the one in-run capture is taken. dla sets it to half of the run time that a calibration run measured; it readies the connection to the runtime and is the whole rule when `DLA_CAPTURE_AT_ALLOC` is not set. Without it the in-run captures follow the slow schedule below. |
| `DLA_CAPTURE_EXIT_GRACE_MS` | command mode: the whole time the exit path spends on an in-run capture that is still running, waiting and then ending it (default 5000; the last second is for ending it) |
| `DLA_DISK_FLOOR_MB`, `DLA_CAPTURE_DUMP_MAX_MB`, `DLA_CAPTURE_TIMEOUT_SECS` | heap dump guards (defaults 1024, none) and the time limit of one tool call (default 600) |
| `DOTNET_ROLL_FORWARD` | set `LatestMajor` on the target (a `net8.0` app then runs on runtime 10 when both are installed); the agent sets it for the tools it starts unless it is set |
| `DOTNET_GCgen0size` | set to `400000` (hex, 4 MB) on the target unless it is set. The default gen0 budget follows the size of the CPU cache; on a host with a large cache a short run never collects, so the pre-collection heap, the committed heap and the resident memory just add up the allocation total and look like retained growth. A small fixed budget makes every host collect as often as a JVM young generation or a V8 scavenger does. The live heap after collection (`dotnet.heap_used`) and the holder probes are unchanged by it, so a real leak still grows |

Every record carries the limitation `dotnet runtime that ran: <FrameworkDescription>` once.

The agent writes what the process is doing to `<DLA_HARNESS_OUT>.phase` (one line, overwritten, ending
`(at <ms> ms)` of the agent clock) at the steps that can take long: `exit: ending the sampler and the in-run
capture`, `exit: waiting for the in-run capture to end (at most <n> ms)`, `exit: ending the in-run capture's tool or
request`, `<phase> record <seq>: forced collection and readings` and then `: probes`, `: coverage`, `: captures` (not
for `tick` records), `running <tool> <verb>` (`running dotnet DlaDotnetTools.dll heap` for the helper) with ` (in-run capture)` for a
tool of the in-run thread, and `exit: the
exit record is written`. `dla harness run` appends the last line to the note of a point it killed at its timeout.

### Modes

- `driver`: the hook publishes two delegates in the AppDomain data and does not link to the driver:
  `DlaAgent.Checkpoint` (`Action<long,bool>`: units done, last) and `DlaAgent.Limit` (`Action<string>`).
  The driver (`DlaHarness`, the xUnit v2 loop) fetches them with `AppDomain.CurrentDomain.GetData`,
  so it needs no reference to the agent. A checkpoint record is written on each call: forced
  collection (compact the large object heap once, collect gen 2, wait for the finalizers, collect
  again), `values_pre_gc` read before it, all series listed below, probes, coverage at
  the first, second, fourth, eighth ... and last checkpoint (the runtime hands the JIT events to
  the agent's listener on a thread of its own, late on a busy machine, so before each of these
  the agent compiles a method of its own and waits up to 2 s for its event), captures. A driver that wrote
  checkpoints gets no exit record.
- `command`: ticks and one `exit` record (forced collection, `x` = `DLA_ITER`) at `ProcessExit`. Objects held only by locals of Main are garbage by then, so two things run while Main runs: the sampler (series column `dotnet.<name>.in_run`) and, when heap or histogram captures are asked for, the in-run capture thread.
  - With `DLA_CAPTURE_AT_MS` (dla runs a calibration process of the same point first, without captures, reads the end of its run `W` from its exit record, and sets the variable to `W / 2`): one heap dump, requested when the process has allocated `DLA_CAPTURE_AT_ALLOC` bytes (dla sets it to half of the bytes the calibration run allocated, so the dump is timed by work done and not by the clock; without it, at that time). The agent asks its own runtime for it over the diagnostics endpoint (`DiagIpc`: the message `dotnet-dump collect --type Heap` sends; the Unix socket `dotnet-diagnostic-<pid>-<key>-socket` in the temp directory, on Windows the pipe `dotnet-diagnostic-<pid>`), and the runtime writes it with its own `createdump` child. That needs no tool and no .NET tool start-up (0.2 to 0.5 s with `dotnet-dump`): the heap is frozen about 20 ms after the request (measured), against about 120 ms after the start of `dotnet-dump` on a warm machine. The role of the capture says the time of the request. While the request is in flight the sampler runs no collection (a sample holds the gate only around each of its collections, never while it waits for the finalizers; the request waits for the gate at most 50 ms from the time it was asked for (from the time the bytes were reached when it is timed by work done) and then goes without it, with a limitation) and the runtime is asked not to start one (a 4 MB no-GC region): a dump frozen in the middle of a collection cannot be walked, which was seen on 2 of 40 dumps without this. The agent makes the request ready before `Main` starts (the start-up hook compiles the request path, finds the endpoint and checks the disk; the connection the request is sent on is opened later), because a short run's half-work point can pass before a request made ready beside `Main` can go out, and then two points would hold the same work. It opens its connection to the endpoint only in the last 150 ms before the request (the runtime serves one diagnostics connection at a time, so an idle connection held for the whole wait would hold up a tool of the user). The poll reads the quick allocated-bytes counter, the one the target was taken from (it counts a whole allocation context as allocated and runs ahead by tens of KB; the exact one stops every managed thread to be read). It measures the rate the process allocates at and waits in timed waits of at most half the time left to the target at that rate, and of at most 10 ms each (the rate of the first milliseconds of a run is often a small part of its rate later: a wait of half the projected time once lasted past the end of a 3 s run), and it spins through the last 8 ms, or through two of the longest overruns of a timed wait it has seen if that is longer: a timed wait can run well past the time asked for (on the macOS CI machines a wait of 1 ms lasted 5 to 20 ms and one of 120 ms ended 126 ms late), and with plain waits the request went out with the work 38 to 103% past the target on macOS and Windows. A request timed by the clock waits the same way. The record says when the bytes were reached. The start-up hook also makes one connection to the endpoint and closes it at once, so the connection opened ahead of the request is quick, and on Linux the endpoint's name is built from the process start time instead of listing the temp directory; measured, the request goes out within a few milliseconds of the bytes being reached; at the points of the fixtures the bytes at the request were 0.3 to 5% over the target on Linux (the most at the lightest point of `dotnet-price-feed`, a run of about 150 ms) and 0.1 to 3% over it on the Windows CI machines, except `dotnet-order-cache`, 22 to 31% over there: it allocates about 0.4 MB a millisecond, and a projection from the slower first milliseconds sends the poll into a timed wait that the machine stretches. A point whose run ends before the request can go out takes an exit dump. A set that no static field dominates is named `field:<Type>.<field>` after the program's field nearest above the point where the set fans out (the container that holds its members), not after the first field below a root: in a cycle every root reaches every member, so the order of roots does not say who holds the set. A thread holder that holds the same set as such a field (the field's holder is that thread and it keeps at least half of what the thread keeps) is tied to the field's finding and is not a second finding. A dump that the helper finds was frozen after `Main` returned (`--main <Type>.<Method>`: no thread has a frame of `Main`, and no stack word is a return address into it) is recorded as an exit dump, with a note that says when it was requested. The helper records how each dump was taken in the header of its summary (`taken`: `in-run:<ms>` for a request sent while `Main` ran, at that time on the agent's clock; `exit`; `attach` for `dla attach dotnet --op heap`), and `dla summarize heap-graph` leaves the exit dumps out of a series that holds at least three dumps taken while `Main` ran: an exit dump is taken after `Main` returned, so it cannot see what `Main`'s locals held, and comparing it with dumps taken while `Main` ran would test the capture method, not the program. The summary names each dump left out. A summary with no `taken` record is kept. Conservative stack scan: the runtime freezes threads at an arbitrary instruction (`createdump` is not a safe point), and when `Main` is inside the runtime's own allocation or array-copy code the reader's stack walk of it ends on an empty frame, so the locals of `Main` would be missing from the roots (measured on dotnet-price-feed: 11 of 18 dumps; on a test app that copies reference arrays: 8 of 8). The helper (`heap`) then reads that thread the way SOS's `DumpStackObjects` does: every pointer-aligned word from the stack pointer to the stack base, and the integer registers, and every value that is the address of a valid heap object and is not already a precise root of the thread becomes a root of `thread:managed-<id>` (so its via holders and retention paths read like the precise ones). A thread is read this way when its walk is unusable (no frame, a managed frame without a method, or a walk that does not end at the thread's entry) or when it runs in cooperative mode with its leaf instruction outside managed code; a thread in preemptive mode with a usable walk keeps its precise roots (it waits in native code behind a transition frame, and a scan of its stale words would only keep dead objects alive). The registers and the stack range come from ClrMD (`IDataReader.GetThreadContext` in the layout of the architecture the data target reports, x64 and arm64; the thread record or the mapped region that holds the stack for the stack base); when the context cannot be read only the stack memory is scanned and the note says so. The summary's `stack_walk` lists the threads scanned and the roots each added (`scanned`, `conservative_roots`), its `notes` and the record's limitations carry one line per thread, and the dump counts as walked. Of two held dumps, one with no scanned thread is preferred. When the endpoint is missing or refuses (for instance `DOTNET_EnableDiagnostics=0`), `dotnet-dump collect` is used and a limitation names the reason. A histogram, if asked for, is taken right after the dump (best effort).
  - Without it: a slow schedule (first capture at 100 ms, then at twice the last end or when the capture cost is under a quarter of the run), with `dotnet-dump` and `dotnet-gcdump`. A run shorter than one heap dump (about 0.7 s) gets one dump at most, taken early, so a holder that grows with the run length can look flat across points; use `DLA_CAPTURE_AT_MS`.
  - Exit: a capture still running when Main returns may finish; the exit path spends at most `DLA_CAPTURE_EXIT_GRACE_MS` (5000) in all on it, then ends its tool or drops the request and goes on. The sampler is not waited for at all (the exit handlers run on the finalizer thread, and a sample that waits for the finalizers would wait for the handler that waits for it). No histogram round starts after the exit path began, and the exit record takes no histogram of its own (see Captures).
  - Where a dump belongs in a series. The dump freezes the process some milliseconds after the request, and on a machine whose runs last 40 to 100 ms that is a different share of the work at each point (one request went out 28% past its target, and the dump of a later point held less than the dump of an earlier one). So the agent measures the freeze: a witness thread spins from just before the request until the call returns, reading the agent clock and the allocated bytes in pairs. While the dump is written every thread of the process is suspended, the witness too, so a long gap between two readings is the freeze and the bytes read before it are the work done when the process froze. The witness keeps the 8 longest gaps (length, start, the bytes read before and after each) and the first and last readings of its window. The freeze is the longest gap of at least 30 ms with no allocation progress across it (the bytes across it are at most 16 KB plus a quarter of what the rate outside the gap would add in that time); a real freeze stops every thread, so the bytes do not move. That is a preference, not a filter: when no such gap exists, the longest gap of at least 30 ms is used anyway and the limitation line says so, with the bytes allocated across it. The reason is that when the process resumes, the other threads can run (an app that catches up on missed work allocates a burst) before the witness thread reads again, so a real freeze can show bytes across it; on a loaded machine the longest pause of the ticker app, 194 ms, had 204,976 bytes across it, and the first form counted that freeze as not seen. The pause lies inside the dump request, so a wrong pick is off from the freeze by at most the bytes allocated during the request. The freeze counts as not seen only when no gap reaches 30 ms. The bar was 100 ms first; on the Windows CI machines the freeze showed as a pause of 62 to 88 ms (13 dumps: 62, 66, 69, 69, 71, 72, 72, 73, 75, 76, 81, 88 ms; a few were 315 and 355 ms), so nearly every Windows dump was not seen and the series fell back to `n`. The note of the heap capture carries `alloc_frozen` (those bytes; for an exit capture, the bytes read right before the dump starts), `alloc_start` (the bytes before `Main` started) and `alloc_cal` (`DLA_CAPTURE_CAL_ALLOC`), each only when known, and the record says in a limitation what the witness saw ("froze when the run had allocated N bytes") or why it saw no freeze (the witness did not start or stop, failed, gave up after 10 s, or no pause was 30 ms or more, with the largest in ms; a pick with bytes across it adds "; B bytes were allocated across that pause, so it may have been a stall of the agent's thread and not the freeze, which came in the same request"). A dump that was requested while `Main` ran but frozen after `Main` returned has `after_main: true` in its heap capture note (written only when true). When the capture run of a point with a calibration run ends with such a note, `dla harness run` runs the point once more, with the dump requested at 10% of the calibration run's work (`DLA_CAPTURE_AT_ALLOC` = `alloc_start` + 0.1 * (`alloc_cal` - `alloc_start`), or 0.1 * `alloc_cal` without `alloc_start`) and of its time (`DLA_CAPTURE_AT_MS`), and uses the second run as the point; a limitation says so. The rerun starts only when, after the first run, at least twice that run's length is left before the run deadline; otherwise the first run's point is kept and a limitation says the point was not run again, with the length of the run and the time left (with no deadline the rerun always runs). One retry only: if the second dump also froze after `Main`, it is kept, and heap-graph leaves the exit dumps out when three or more in-run dumps remain (on the Windows CI run, 2 of 4 points of `dotnet-price-feed` froze after `Main` and the two exit dumps that were kept made the holder absent from them). Linux runs showed pauses of 160 to 181 ms for the small fixture dumps; on macOS the write of an in-run dump takes 0.5 to 1.7 s. dla turns the three numbers into `x_work` of the capture (the point's `n` times `(alloc_frozen - alloc_start) / (alloc_cal - alloc_start)`), and `dla summarize heap-graph` orders a command-mode dump series by it, the work done when each dump froze. When any dump of the series has no `x_work` (the freeze was not seen), or two are equal, the series falls back to the point's `n`.
  - The exit capture (`createdump` at exit, see Captures) is only the fallback when no in-run capture was taken. On Linux the agent sets `PR_SET_PTRACER_ANY` around that `createdump` child (and resets it), so that it may attach where Yama restricts ptrace; failures are ignored.
- `testloop`: `LoopHook` runs instead of `Main`, see "xUnit v3".

### Series

`dotnet.heap_used` (`GC.GetTotalMemory(false)` after the forced collection), `heap_size`,
`heap_committed`, `heap_fragmented`, `gen0_size`, `gen1_size`, `gen2_size`, `loh_size`, `poh_size`
(from `GC.GetGCMemoryInfo(GCKind.Any)`), `gc_count`, `gc_gen2_count`, `threads`,
`threadpool_threads`, `timers`, `assemblies`, `alc_count`, `finalizer_pending`, `allocated_bytes`,
`jit_methods`; on Linux also `os.rss`, `os.rss_anon`, `os.rss_file`, `os.rss_shmem`, `os.swap`,
`os.vm_data`, `os.vm_hwm`, `os.threads` from `/proc/self/status`. `values_pre_gc`: `dotnet.heap_used`
and (Linux) `os.rss`. `dotnet.type:<T>.count` is not written by the agent (dla derives it from the
histogram capture).

### Captures

Files go to `<DLA_CAPTURE_DIR>/<pid>/` and are listed in `captures` of the record that took them:

| File | Made by |
|---|---|
| `dotnet-<n>.types.txt` | `dotnet-gcdump collect -p <pid>` then `dotnet-gcdump report`, at every checkpoint |
| `dotnet-<n>.heap.json` | `dotnet-dump collect -p <pid> --type Heap`, then the helper `heap`; the dump is deleted on every path and its size is `dump_bytes` of the entry. Taken at the checkpoints the JVM agent uses (end of warm-up, last, evenly spaced; `DLA_CAPTURE_DUMPS`, default 4). Skipped with `error` when `4 x heap x 1.2` exceeds the free disk minus `DLA_DISK_FLOOR_MB` or `DLA_CAPTURE_DUMP_MAX_MB`. |
| `dotnet-<n>.alloc.json` | not written by the agent. The agent lists a note (kind `alloc`, no size) at the last checkpoint; dla runs the helper `alloc` on the trace after the process ends. |

`<n>` is the checkpoint number. Missing tools give an `error` that names `dla install dotnet-diagnostics`.
Half files end in `.tmp`.

Command mode cannot use the diagnostics port at its end: the runtime closes it before the exit handlers
run (observed on runtimes 8 and 10, Linux: `Unable to connect to Process`), so `dotnet-gcdump` and
`dotnet-dump` fail there. The agent does not start `dotnet-gcdump` at exit: the histogram note of an exit
record whose run took no in-run histogram has an `error` that says why (the in-run failure, the missing tools,
or the closed port). An exit attempt failed within 150 ms on Linux, and on the Windows CI machines it never
wrote a file and once did not return, so the harness killed the point at its time limit with no record. The heap capture does not need the
port: at exit the agent starts the runtime's own dump writer (`createdump`, next to the runtime) on its own
process, as a child, and runs the helper on the dump (on Windows the writer refuses a pid since runtime 7
and dumps the process that started it, so the agent starts it directly, with no pid). At that point the objects only the returned `Main`
held are no longer referenced, so only what statics, threads and handles hold is seen in an exit capture.
The type histogram needs the port: it works in driver mode, in the xUnit loops and from outside (attach).

Allocation stacks come from the runtime itself: `DOTNET_EnableEventPipe=1`,
`DOTNET_EventPipeOutputPath=<dir>/dotnet-{pid}.nettrace`,
`DOTNET_EventPipeConfig=Microsoft-Windows-DotNETRuntime:0x1:5` (add keyword `0x80000000000` on runtime 10).

## Driver (`driver/`)

`DlaHarness.cs.tmpl` (class `@@DLA_NAME@@`, placeholders `NAME`, `STEP`, `WARMUP`, `ROUNDS`,
`REPEAT`) has two hooks, `setup` and `unit`, each followed by a stub that throws
`NotImplementedException("DLA-HOOK <name> not filled")`. The rest is fixed: the loop over
`DLA_WARMUP + DLA_ROUNDS` rounds of `DLA_STEP` units, `DLA_KEY_MODE` (`fresh` or `repeated` with
`DLA_REPEAT`), the fit to `DLA_TIME_LIMIT_SECS`, and the helpers `Choice(key, slot, n)` and
`On("caller"|"pool"|"shared"|"fresh", task)` (same as the Java driver). `DlaDriver.csproj.tmpl`
(placeholders `TFM`, `NAME`, `PROJECT_REF`) has the assembly name `DlaDriver`, so the driver is run
with `DLA_ENTRY_ASSEMBLY=DlaDriver`. The unit can use only the public API of the project (or reflection).

## xUnit v2 loop (`loop/xunit2/`)

`DlaXUnit2Loop.csproj.tmpl` and `.cs.tmpl` (placeholders `NAME`, `TFM`, `PROJECT_REF`, `STEP`,
`WARMUP`, `ROUNDS`; no hooks). The project references `xunit.runner.utility` 2.9.3 and the test
project. Render with `NAME=DlaDriver`: the class name and the assembly name are both `@@DLA_NAME@@`
and the entry filter wants `DlaDriver`. The test dll is `DLA_TEST_ASSEMBLY` or the first argument.
One unit is one run of the whole suite (`AssemblyRunner.WithoutAppDomain`); a round is `DLA_STEP`
units; a checkpoint follows each round (`DLA_MODE=driver`). Last stderr line:
`DLA-DOTNET summary: units=<n> tests_run=<n> aborted=<n> skipped=<n> failed_units=<n> first_failure=<text>`.
Exit codes: 0 series written (a run with failing tests still counts), 2 no test passed, 3 cannot run
(the reason is the first stderr line that starts with `DLA-DOTNET`: no test assembly, file missing,
no test found).

## xUnit v3 (`agent/LoopHook.cs`)

A v3 test project is its own executable and the framework tests the entry assembly, so a separate
driver finds no tests. Run the test exe with the hook:

```
DOTNET_STARTUP_HOOKS=<DlaAgent.dll> DLA_MODE=testloop DLA_ENTRY_ASSEMBLY=<test AssemblyName> \
  DLA_HARNESS_OUT=... DLA_ROUNDS=<n> [DLA_WARMUP=<w>] [DLA_STEP=<s>] dotnet <test>.dll
```

`DLA_ROUNDS` is required (`DLA-DOTNET cannot run: DLA_ROUNDS is not set`, exit 3). The hook calls
the exe's entry point (return types `void`, `int`, `Task`, `Task<int>`) `DLA_STEP` times per round
for `DLA_WARMUP + DLA_ROUNDS` rounds, takes a checkpoint after each, prints the same summary line
and ends with `Environment.Exit`. Counts come from the framework's own summary line
(`Total: .., Errors: .., Failed: .., Skipped: .., Not Run: ..`); if it is missing, a zero exit code
counts as a passing run.

## Recorded answers

- **S5, `{pid}` in `DOTNET_EventPipeOutputPath`.** The runtime substitutes it. Linux, runtime 8.0.34 and
  10.0.15: `r8-{pid}.nettrace` became `r8-3108.nettrace`, `r10-{pid}.nettrace` became `r10-3118.nettrace`,
  with the hook loaded too. No rename at exit is needed on Linux. macOS and Windows were not run.
- **S7, exit code of an xUnit v3 test exe (4.0.4) with a failing test.** 1 (0 with all tests passing),
  on runtime 8.0.34. The entry point does not call `Environment.Exit`: it returns the code, so
  re-invocation works. `LoopHook` counts a non-zero return, a reported failure or an exception as a
  failed unit (`failed_units`), keeps the series and exits 0 while some test passed in some unit; exit 2
  when no test passed; exit 3 when it cannot run. An exception thrown by the entry point is counted in
  `aborted` too.
- **Foreground thread check of the xUnit v3 runner.** After each in-process run the runner waits up to
  10 seconds for foreground threads and then prints `[FATAL ERROR] Foreground threads were left running,
  forcing process exit` and exits with code 1. The loop runs on the process's main thread, a foreground
  thread, and a checkpoint with a histogram and a heap capture keeps it busy longer than that. Before the
  change, `harness run H1 --capture histogram,heap,alloc` on a v3 test project failed with exit 1 in 3 of
  3 runs here although every test passed. `LoopHook` now marks the main thread as a background thread while
  the loop runs (`LoopHook.AsBackground`) and puts the mark back after: 7 of 7 runs exit 0. The runner's
  line can still be printed; it no longer ends the process.
- **C8, `Timer.ActiveCount`.** It compiles for `net8.0` and works (0, 2 after two timers, 1 after one
  dispose) on runtime 8 and 10. The column `dotnet.timers` stays.
- **Runtime that ran.** `DOTNET_ROLL_FORWARD=LatestMajor` moved a `net8.0` app to runtime 10.0.15 here;
  without it, 8.0.34. The record says which in its limitations.

## Not checked

macOS and Windows: the code paths (`.exe` suffix on the tools, `purge` limitation, no `os.*`) are
written but not run. Runtime 9 was not run.
