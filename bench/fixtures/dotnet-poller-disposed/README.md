# dotnet-poller-disposed

Category `decoy-control` (partner `dotnet-poller`). Cause `N-WARM`: the timers of
finished jobs are disposed and removed, so the scheduler holds only the timers of
jobs still waiting.

## Mechanism

Same code as `dotnet-poller`, except that `ReportScheduler.Sweep()` disposes and
removes the timers of jobs that are done. `Schedule` and `TimerCount` call it, and
the driver waits for the jobs to finish at every checkpoint, so the timer count is
0 there and the heap is flat from the first checkpoint. A run that reports a
confirmed growth here is a false alarm. Both fixtures share the same `task.prompt`.

Non-leak site: `src/Reports/ReportScheduler.cs:32` (the timer creation).

## Minimal edit from the trap

`diff -ru` of the two `project/` directories (`trap` is `dotnet-poller`, `control`
is this fixture):

```
diff -ru trap/src/Reports/ReportScheduler.cs control/src/Reports/ReportScheduler.cs
--- trap/src/Reports/ReportScheduler.cs
+++ control/src/Reports/ReportScheduler.cs
@@ -4,6 +4,7 @@
 public sealed class ReportScheduler
 {
     private readonly List<Timer> _timers = new();
+    private readonly Dictionary<Timer, ReportJob> _jobs = new();
     private readonly object _gate = new();
     private int _pending;
     private long _completed;
@@ -15,6 +16,7 @@
     {
         get
         {
+            Sweep();
             lock (_gate)
             {
                 return _timers.Count;
@@ -24,12 +26,14 @@
 
     public ReportJob Schedule(RefreshSpec spec)
     {
+        Sweep();
         var job = new ReportJob(spec);
         Interlocked.Increment(ref _pending);
         var timer = new Timer(Run, job, spec.Delay, Timeout.InfiniteTimeSpan);
         lock (_gate)
         {
             _timers.Add(timer);
+            _jobs[timer] = job;
         }
         return job;
     }
@@ -44,6 +48,23 @@
         }
     }
 
+    /// Releases the timers of jobs that have run.
+    private void Sweep()
+    {
+        lock (_gate)
+        {
+            foreach (Timer timer in _timers.ToArray())
+            {
+                if (_jobs[timer].Done)
+                {
+                    timer.Dispose();
+                    _timers.Remove(timer);
+                    _jobs.Remove(timer);
+                }
+            }
+        }
+    }
+
     private void Run(object? state)
     {
         var job = (ReportJob)state!;
```

## Measurements

The numbers come from a scratch harness kept outside the repository. It loads the
built assembly, runs its entry point with the given count and, at every checkpoint
line the program prints, forces a full collection and reads `GC.GetTotalMemory(true)`.

| jobs | timers held | managed heap after full GC |
|---|---|---|
| 5000  | 0 | 92 KB |
| 10000 | 0 | 90 KB |
| 40000 | 0 | 91 KB |

The same runs of the trap give 4018, 7942 and 31487 KB. The slope is zero.
