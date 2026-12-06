# .NET (C#)

Worker name and runtime id: `dotnet`. Facts come from `harness/dotnet/README.md` and `docs/VERIFY.md`.
Covers C# projects on .NET 8 and newer.

Archetype rows (what to look for, how to confirm, how to rule out): read `references/dotnet-archetypes.md` only after `dla gate check --stage classify` passes.

## Rules
Three static rules ship, each with a pair of fixtures (a leak and a fixed copy):
- `dla/dotnet-unbounded-collection` (L-COLLECT): a static or long-lived `Dictionary`, `List`, `Queue` or similar that code adds to and nothing removes from, clears or size-checks.
- `dla/dotnet-event-no-unsubscribe` (L-REGISTER): a handler added with `+=` to an event of a publisher that is not a local object, with no `-=` on that event anywhere in the project.
- `dla/dotnet-timer-no-dispose` (L-WORKER): a `Timer` or `PeriodicTimer` created into a field (or a field collection) with no `Dispose` or `Close` on it in the project.

The census treats a field that holds timers (`List<Timer>`, `Timer[]`, `Dictionary<K, Timer>`, and the like) as a registration table: each timer in it is registered with the runtime's timer queue and keeps its callback target alive until it is disposed.

A rule hit is a candidate. It is confirmed only by the ledger rules, like any other.

## Harness
- Build and run: the harness builds the project with `dotnet build -c Release` and runs `dotnet <out>/<Assembly>.dll`, never `dotnet run` (the SDK would load the agent too). The agent is a startup hook (`DOTNET_STARTUP_HOOKS`) on the target process only.
- Command mode (default): the program's own `Main` runs once per point and the agent writes one exit record after a forced collection. Driver mode (`dla harness gen --lang dotnet --driver`): a loop program with `setup` and `unit` hooks to fill; one process, a `checkpoint` per round. `--mode both` gives a fresh and a repeated-keys series.
- Test loop (`dla harness gen --lang dotnet --dotnet-test`): the project's own xUnit tests run again and again in one process. xUnit v2 (a generated loop program that runs the test dll with `xunit.runner.utility`) and xUnit v3 (the agent re-invokes the test executable's entry point) are supported. Both run as the test dll, not through `dotnet test`: `dotnet test` starts a new process per round (a flat heap) and loads the hook into the SDK and MSBuild nodes. NUnit and MSTest are refused (`not supported for dotnet: <framework> loop (after 1.0)`).
- SDK and runtime: a `net8.0` project runs on the newest installed runtime because dla sets `DOTNET_ROLL_FORWARD=LatestMajor` on the target and the helper (a value you set yourself is kept). The record names the runtime that ran. `RollForward=Major` in the project file does not do this while runtime 8 is installed. A `.slnx` solution needs SDK 9 or newer. The first build of a project may need network for NuGet.
- What a point measures (after a forced collection): `dotnet.heap_used`, `heap_size`, `heap_committed`, `gen0_size` to `poh_size`, `gc_count`, `threads`, `threadpool_threads`, `timers`, `assemblies`, `alc_count`, `finalizer_pending`, `allocated_bytes`, `jit_methods`, and on Linux the `os.*` set. Per-type counts come from the histogram capture (`dotnet.type:<T>.count`). Probes: `dotnet-static` and `dotnet-class` read by reflection; an instance probe is refused (`not supported for dotnet: instance probes need a heap walk; use the heap capture`).
- Command mode and the heap dump (what to read in a dump): in command mode the objects that only `Main`'s locals hold are garbage after `Main` returns, so the agent takes the heap dump while `Main` runs, when it has allocated half of the bytes that a calibration run of the same point allocated (work done, not the clock). The runtime itself writes the dump (requested over its own diagnostics endpoint; `dotnet-dump` is the fallback). A thread that is frozen inside the runtime's native code gets a conservative scan of its stack, so its locals are still seen as roots. The agent makes the dump request ready before `Main` starts, so the request goes out within a few milliseconds of the asked bytes being reached (the lightest points of a short run can still overshoot their target by a fifth or more). A dump that was frozen after `Main` returned (a very short run) is recorded as an exit dump, which cannot see objects held only by `Main`'s locals; the record says so in its limitations, and the capture note has `after_main`. `dla harness run` then runs that point once more with the dump requested at 10% of its work, and a limitation says so. A set that no static field dominates is named after the program's field nearest above the point where the set fans out (`field:<Type>.<field>`, for example the event field that holds the delegate that grows), not after the first field below a root. A thread holder that holds the same set is tied to that field's finding. A dump series with at least three dumps taken while `Main` ran leaves its exit dumps out (the summary names each one): an exit dump cannot see what `Main`'s locals held, so comparing it with the others would test the capture method, not the program. A command-mode dump series is ordered by the work done when each dump froze, measured by the agent (it watches its own clock stand still for 30 ms or more with no allocation across the pause while the runtime writes the dump, and reads the allocated bytes just before), not by the point's `n`; the summary says so and lists both numbers. When the freeze of a dump was not seen, the series falls back to the point's `n`. `dotnet.*.in_run` columns are the live-heap floor read while `Main` ran; the base columns are read after it returned.
- The test host (`testhost`) is skipped by the agent: dla never runs `dotnet test`.
- Captures: `--capture histogram,heap,alloc` (any of them). Files are `dotnet-<n>.types.txt` (`dotnet-gcdump`), `dotnet-<n>.heap.json` (a heap dump read by the DLA helper, then deleted), `dotnet-<n>.alloc.json` (written after the process ends from the runtime's allocation events). The summarize commands are printed by `harness run`; adapters are in `backends.md`.
- Thread-static fields: a `[ThreadStatic]` holder is reported with kind `thread-local` and the key `thread-local:<Ns.Type>.<field>`. When the helper cannot read the value for the dump's thread, it keeps the key and adds a warning.
- Allocation limit: the allocation capture is the runtime's sampled allocation events, not the live set. It says where objects are allocated, never that they stay alive. It ranks sites; the retention path and the series decide a leak.

## Install
`dla install dotnet-diagnostics` installs `dotnet-counters`, `dotnet-gcdump`, `dotnet-dump` and `dotnet-trace` and builds the DLA helper. Data layout: `<DLA_DATA_DIR>/tools/dotnet/tools` (the four tools) and `<DLA_DATA_DIR>/tools/dotnet/helper` (`DlaDotnetTools.dll`). Without them a capture records an `error` that names this command, and the coverage row is `missing`, never evidence.

## Attach
`dla attach dotnet --pid <P> --op histogram|heap-dump|memory|record`: type histogram (`dotnet-gcdump`, tier 2), heap dump read by the helper (tier 4), runtime counters (`memory`), and an allocation recording (`record`, written as `dotnet-<n>.alloc.json`). The pid is the app's, not the SDK's: for `dotnet run` or `dotnet watch`, attach to the child.

## Not covered in 1.0
- `dla correlate` is refused for dotnet (`not supported for dotnet: correlate`).
- No entries in `data/known-leaks.toml` for dotnet: no page of public leak reports is cited yet.
- After 1.0: Roslyn and CodeQL static backends, NUnit and MSTest loops, .NET Framework, F# and VB.
