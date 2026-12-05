using System;
using System.Threading;

// A command-mode app with a slow finalizer queue: garbage objects whose finalizer sleeps.
// A forced collection followed by WaitForPendingFinalizers (the agent's sampler does this) then waits on
// the finalizer thread for seconds, and when Main returns the finalizer thread is the one that runs the
// ProcessExit handlers. A handler that waits for the sampler would wait for a thread that waits for it.
// Usage: stall [milliseconds] (default 600).
public sealed class Slow
{
    ~Slow()
    {
        Thread.Sleep(1);
    }
}

public static class Program
{
    public static int Main(string[] args)
    {
        int ms = args.Length > 0 ? int.Parse(args[0]) : 600;
        // New finalizer work every 50 ms, so that any collection the sampler forces after the first batch
        // leaves a queue to wait for (20 batches of 1000 objects take about 20 s of finalizer time).
        DateTime end = DateTime.UtcNow.AddMilliseconds(ms);
        while (DateTime.UtcNow < end)
        {
            Thread.Sleep(50);
            for (int i = 0; i < 1000; i++)
            {
                _ = new Slow();
            }
            GC.Collect();
        }
        return 0;
    }
}
