# dotnet-poller

Category `archetype-leak` (trap half of a pair, partner `dotnet-poller-disposed`).
Cause `L-WORKER`, holder `registration-table`, region `heap`.

## Mechanism

`ReportScheduler.Schedule` creates one `System.Threading.Timer` per refresh request
(`src/Reports/ReportScheduler.cs:29`) and keeps it in the `_timers` list
(`ReportScheduler.cs:32`). The timer fires once, the job renders its report body
into `job.Snapshot`, and the job is marked done. Nothing disposes the timer or
removes it from the list, so the scheduler keeps one timer, its callback and its
job (with a rendered report of about 0.7 KB) per request ever made.

Expected site: `src/Reports/ReportScheduler.cs:29`; alternatives: the list
declaration (line 6) and the `Add` call (line 35).

## Distinguishing edit (trap vs control)

The control adds a `Sweep()` that disposes and removes the timers of finished jobs,
called from `Schedule` and from `TimerCount` (diff below, 20 added or removed
lines).

## Measurements

Toolchain: .NET SDK 8.0.134 building `net8.0` (runtime 8.0.34), workstation GC
(`DOTNET_gcServer=0`), no packages beyond the framework for the program itself.

Build and run:

```
cd project && dotnet build Reports.csproj && dotnet run --project Reports.csproj -- 4000
```

There is no test project in this fixture.

The numbers come from a scratch harness kept outside the repository. It loads the
built assembly, runs its entry point with the given count and, at every checkpoint
line the program prints, forces a full collection and reads `GC.GetTotalMemory(true)`.

| jobs | timers held | managed heap after full GC |
|---|---|---|
| 5000  | 5000  | 4018 KB |
| 10000 | 10000 | 7942 KB |
| 40000 | 40000 | 31487 KB |

Slope about 0.79 KB per job, linear with no plateau. The refresh count equals the
timer count at every checkpoint (the driver waits for the jobs to finish first).
