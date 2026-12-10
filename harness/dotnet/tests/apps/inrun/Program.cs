using System;
using System.Collections.Generic;
using System.Linq;
using System.Reflection;
using System.Threading;

// A command-mode app whose Main holds a local object that keeps adding to a list in an instance field.
// Nothing static refers to the object, and it is garbage once Main returned, so only a reading or a
// capture taken while Main runs can see the list. Each pass adds about 200 KB, so a dump taken
// a few hundred milliseconds into the run (the dump tool needs time to start) holds more than 1 MB.
// Usage: inrun [milliseconds] (default 3000).
// INRUN_PASSES=<n> makes Main do n passes instead of running until a wall-clock end, so the bytes it holds when it ends
// depend on the count and not on how fast the machine runs its timed waits (a starved machine makes a pass take longer, not
// hold less); the milliseconds argument is then ignored. A test of the in-run reading that compares two runs sets it.
// INRUN_STALL=<from>,<for> (milliseconds) makes Main sleep once for <for> ms when <from> ms of the loop have passed, as a
// machine that does not run the process for a while does; only a test of the in-run reading under starvation sets it.
// INRUN_HOLD_GATE=<from>,<to> (milliseconds into the run) makes the app take the agent's collection gate for that
// window, as a collection of the sampler does; only a test of the gate wait sets it.
// INRUN_FINE=<kb> makes each pass add one array of that many KB and sleep 1 ms, so the bytes allocated grow in
// small steps; only a test of the request time for a small target sets it.
// INRUN_FILL=<kb> makes Main add that many KB in arrays of 4 KB to the list at once, before the first pass and without a
// sleep, so the list already holds that much when the agent's first capture (100 ms after the agent clock started) is
// requested, and what a dump that freezes early or late sees depends on the count and not on how many passes a slow
// machine got through; only the test of the in-run capture on the default schedule sets it.
// INRUN_QUAD=<n> makes Main do n passes instead: pass i spins for i units and adds one array of 1 KB, so its bytes grow
// linearly and its time quadratically with n, as the price-feed fixture's does; only the tests of the dump-only process
// (it ends when its heap dump is taken) and of the share targets set it.
public sealed class Bag
{
    public List<byte[]> Items = new List<byte[]>();
}

public static class Program
{
    public static int Main(string[] args)
    {
        int ms = args.Length > 0 ? int.Parse(args[0]) : 3000;
        HoldGate();
        var bag = new Bag();
        if (int.TryParse(Environment.GetEnvironmentVariable("INRUN_QUAD"), out int quad) && quad > 0)
        {
            for (int i = 0; i < quad; i++)
            {
                Thread.SpinWait(i * 8);
                bag.Items.Add(new byte[1024]);
            }
            GC.KeepAlive(bag);
            return 0;
        }
        if (int.TryParse(Environment.GetEnvironmentVariable("INRUN_FILL"), out int fillKb) && fillKb > 0)
        {
            for (int i = 0; i < fillKb / 4; i++)
            {
                bag.Items.Add(new byte[4096]);
            }
        }
        DateTime end = DateTime.UtcNow.AddMilliseconds(ms);
        int passes = int.TryParse(Environment.GetEnvironmentVariable("INRUN_PASSES"), out int np) && np > 0 ? np : 0;
        int done = 0;
        var stall = Stall();
        var clock = System.Diagnostics.Stopwatch.StartNew();
        int fineKb = int.TryParse(Environment.GetEnvironmentVariable("INRUN_FINE"), out int kb) ? kb : 0;
        while (passes > 0 ? done < passes : DateTime.UtcNow < end)
        {
            done++;
            if (stall.For > 0 && clock.ElapsedMilliseconds >= stall.From)
            {
                int wait = stall.For;
                stall = (0, 0);
                Thread.Sleep(wait);
            }
            if (fineKb > 0)
            {
                bag.Items.Add(new byte[fineKb * 1024]);
                Thread.Sleep(1);
                continue;
            }
            for (int i = 0; i < 50; i++)
            {
                bag.Items.Add(new byte[4096]);
            }
            Thread.Sleep(10);
        }
        GC.KeepAlive(bag);
        return 0;
    }

    private static (int From, int For) Stall()
    {
        string? spec = Environment.GetEnvironmentVariable("INRUN_STALL");
        if (string.IsNullOrEmpty(spec))
        {
            return (0, 0);
        }
        string[] parts = spec.Split(',');
        return (int.Parse(parts[0]), int.Parse(parts[1]));
    }

    private static void HoldGate()
    {
        string? spec = Environment.GetEnvironmentVariable("INRUN_HOLD_GATE");
        if (string.IsNullOrEmpty(spec))
        {
            return;
        }
        string[] parts = spec.Split(',');
        int from = int.Parse(parts[0]);
        int to = int.Parse(parts[1]);
        var t = new Thread(() =>
        {
            Thread.Sleep(from);
            Type? sampler = AppDomain.CurrentDomain.GetAssemblies()
                .SelectMany(a => { try { return a.GetTypes(); } catch (ReflectionTypeLoadException) { return Type.EmptyTypes; } })
                .FirstOrDefault(x => x.FullName == "DlaAgent.Sampler");
            object? gate = sampler?.GetField("GcGate", BindingFlags.Static | BindingFlags.NonPublic | BindingFlags.Public)?.GetValue(null);
            if (gate == null)
            {
                return;
            }
            Monitor.Enter(gate);
            try
            {
                Thread.Sleep(Math.Max(0, to - from));
            }
            finally
            {
                Monitor.Exit(gate);
            }
        });
        t.IsBackground = true;
        t.Start();
    }
}
