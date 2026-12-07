using Reports;

/// Load driver: users keep asking for report refreshes, a few hundred at a time.
internal static class Program
{
    private static readonly string[] Reports = { "daily-sales", "returns", "stock-levels", "margin" };

    private static readonly string[] Owners = { "acme", "gold-harbor", "initech", "umbrella", "globex" };

    public static int Main(string[] args)
    {
        int total = args.Length > 0 ? int.Parse(args[0]) : 4000;
        int checkpoint = Math.Max(1, total / 4);
        var scheduler = new ReportScheduler();

        int checksum = 0;
        var clock = System.Diagnostics.Stopwatch.StartNew();
        for (int i = 1; i <= total; i++)
        {
            var spec = new RefreshSpec(
                $"job-{i}",
                Reports[i % Reports.Length],
                Owners[i % Owners.Length],
                TimeSpan.FromMilliseconds(1 + i % 3));
            ReportJob job = scheduler.Schedule(spec);
            if (i % 100 == 0)
            {
                scheduler.WaitIdle();
                checksum ^= job.Checksum;
            }
            if (i % checkpoint == 0)
            {
                scheduler.WaitIdle();
                Console.WriteLine($"after {i,6} jobs: {scheduler.Completed,6} refreshed, {scheduler.TimerCount,6} timers held");
            }
        }
        scheduler.WaitIdle();
        Console.WriteLine(
            $"done: {total} jobs, {scheduler.Completed} refreshed, checksum {checksum}, " +
            $"{clock.ElapsedMilliseconds} ms");
        return 0;
    }
}
