namespace Reports;

/// Runs report refreshes on the thread pool, each one a short while after it was asked for.
public sealed class ReportScheduler
{
    private readonly List<Timer> _timers = new();
    private readonly Dictionary<Timer, ReportJob> _jobs = new();
    private readonly object _gate = new();
    private int _pending;
    private long _completed;

    public long Completed => Interlocked.Read(ref _completed);

    /// How many timers the scheduler holds.
    public int TimerCount
    {
        get
        {
            Sweep();
            lock (_gate)
            {
                return _timers.Count;
            }
        }
    }

    public ReportJob Schedule(RefreshSpec spec)
    {
        Sweep();
        var job = new ReportJob(spec);
        Interlocked.Increment(ref _pending);
        var timer = new Timer(Run, job, spec.Delay, Timeout.InfiniteTimeSpan);
        lock (_gate)
        {
            _timers.Add(timer);
            _jobs[timer] = job;
        }
        return job;
    }

    /// Blocks until every job asked for so far has run.
    public void WaitIdle()
    {
        var spin = new SpinWait();
        while (Volatile.Read(ref _pending) > 0)
        {
            spin.SpinOnce(sleep1Threshold: 20);
        }
    }

    /// Releases the timers of jobs that have run.
    private void Sweep()
    {
        lock (_gate)
        {
            foreach (Timer timer in _timers.ToArray())
            {
                if (_jobs[timer].Done)
                {
                    timer.Dispose();
                    _timers.Remove(timer);
                    _jobs.Remove(timer);
                }
            }
        }
    }

    private void Run(object? state)
    {
        var job = (ReportJob)state!;
        job.MarkRunning();
        job.Snapshot = SnapshotBuilder.Render(job.Spec);
        job.Checksum = SnapshotBuilder.Checksum(job.Snapshot);
        job.MarkDone();
        Interlocked.Increment(ref _completed);
        Interlocked.Decrement(ref _pending);
    }
}
