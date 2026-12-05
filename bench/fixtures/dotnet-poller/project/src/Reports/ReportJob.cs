namespace Reports;

/// One refresh as it moves through the scheduler.
public sealed class ReportJob
{
    private int _state;

    public ReportJob(RefreshSpec spec) => Spec = spec;

    public RefreshSpec Spec { get; }

    /// The rendered report body, filled in when the job runs.
    public byte[] Snapshot { get; set; } = Array.Empty<byte>();

    public int Checksum { get; set; }

    public bool Done => Volatile.Read(ref _state) == 2;

    public void MarkRunning() => Interlocked.Exchange(ref _state, 1);

    public void MarkDone() => Interlocked.Exchange(ref _state, 2);
}
