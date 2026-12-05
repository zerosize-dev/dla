using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Threading;

// A tiny app with a named static holder. It prints its PID, fills the holder, then waits.
// Usage: holder [stop-file]. With a stop-file argument it exits when that file appears;
// without it, it waits until the process is killed. A second argument is the run time in
// seconds before it stops on its own (default 120).
public static class Holder
{
    public static readonly List<byte[]> Items = new List<byte[]>();

    // A bounded decoy: it never grows past 16 items.
    public static readonly Queue<byte[]> Window = new Queue<byte[]>();

    public static void Add(int i)
    {
        Items.Add(new byte[4096]);
        Window.Enqueue(new byte[256]);
        if (Window.Count > 16)
        {
            Window.Dequeue();
        }
    }
}

public static class Program
{
    public static int Main(string[] args)
    {
        string? stopFile = args.Length > 0 ? args[0] : null;
        int seconds = args.Length > 1 ? int.Parse(args[1]) : 120;
        for (int i = 0; i < 2000; i++)
        {
            Holder.Add(i);
        }
        Console.WriteLine("PID=" + Process.GetCurrentProcess().Id);
        Console.Out.Flush();
        var end = DateTime.UtcNow.AddSeconds(seconds);
        while (DateTime.UtcNow < end && !(stopFile != null && File.Exists(stopFile)))
        {
            Holder.Add(0);
            Thread.Sleep(20);
        }
        return 0;
    }
}
