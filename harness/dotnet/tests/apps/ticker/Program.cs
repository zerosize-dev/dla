using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Linq;
using System.Reflection;
using System.Threading;

// A command-mode app that adds one 1000-byte array to a list for every millisecond of its run. The list
// is held by a local of Main only. When the agent is loaded, the app prints the agent's clock at the
// moment its own clock started ("T0=<ms>"), so a test can tell from the number of items in a heap dump
// which agent time the heap was frozen at: frozen_ms = T0 + items.
// Usage: ticker [milliseconds] [extra megabytes held by Main] (defaults 3000 and 0).
public sealed class Bag
{
    public List<byte[]> Items = new List<byte[]>();
    public List<byte[]> Pad = new List<byte[]>();
}

public static class Program
{
    private static double AgentMs()
    {
        Assembly? asm = AppDomain.CurrentDomain.GetAssemblies().FirstOrDefault(a => a.GetName().Name == "DlaAgent");
        PropertyInfo? p = asm?.GetType("DlaAgent.Dump")?.GetProperty("ElapsedMs", BindingFlags.NonPublic | BindingFlags.Static);
        return p == null ? -1 : (double)p.GetValue(null)!;
    }

    public static int Main(string[] args)
    {
        int ms = args.Length > 0 ? int.Parse(args[0]) : 3000;
        int padMb = args.Length > 1 ? int.Parse(args[1]) : 0;
        var bag = new Bag();
        for (int i = 0; i < padMb; i++)
        {
            bag.Pad.Add(new byte[1024 * 1024]);
        }
        var sw = Stopwatch.StartNew();
        Console.WriteLine("T0=" + AgentMs().ToString("F1", System.Globalization.CultureInfo.InvariantCulture));
        Console.Out.Flush();
        int n = 0;
        while (sw.ElapsedMilliseconds < ms)
        {
            long e = sw.ElapsedMilliseconds;
            while (n < e)
            {
                bag.Items.Add(new byte[1000]);
                n++;
            }
            Thread.Sleep(1);
        }
        GC.KeepAlive(bag);
        return 0;
    }
}
