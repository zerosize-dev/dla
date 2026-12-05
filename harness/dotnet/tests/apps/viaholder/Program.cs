using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Threading;

// A tiny app whose Main holds a local object that keeps adding to a list in an instance field.
// Nothing static refers to it, so only the stack of the main thread holds the list.
// Usage: viaholder [stop-file] [seconds]. It prints its PID, then adds a block every 10 ms until the
// stop-file appears or the run time (default 120 s) is over.
public sealed class Bag
{
    public List<byte[]> Items = new List<byte[]>();
}

public static class Program
{
    public static int Main(string[] args)
    {
        string? stopFile = args.Length > 0 ? args[0] : null;
        int seconds = args.Length > 1 ? int.Parse(args[1]) : 120;
        var bag = new Bag();
        for (int i = 0; i < 2000; i++)
        {
            bag.Items.Add(new byte[512]);
        }
        Console.WriteLine("PID=" + Process.GetCurrentProcess().Id);
        Console.Out.Flush();
        var end = DateTime.UtcNow.AddSeconds(seconds);
        while (DateTime.UtcNow < end && !(stopFile != null && File.Exists(stopFile)))
        {
            for (int i = 0; i < 50; i++)
            {
                bag.Items.Add(new byte[512]);
            }
            Thread.Sleep(10);
        }
        GC.KeepAlive(bag);
        return 0;
    }
}
