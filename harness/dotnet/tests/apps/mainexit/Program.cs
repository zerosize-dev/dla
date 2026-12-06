using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Threading;

// A tiny app whose Main returns at once while a foreground thread keeps the process alive, so a dump taken
// meanwhile is taken after Main returned (as an exit dump is). The thread prints the PID and waits for the
// stop-file (or the run time).
// Usage: mainexit [stop-file] [seconds].
public static class Program
{
    private static readonly List<byte[]> Kept = new List<byte[]>();

    public static int Main(string[] args)
    {
        string? stopFile = args.Length > 0 ? args[0] : null;
        int seconds = args.Length > 1 ? int.Parse(args[1]) : 120;
        for (int i = 0; i < 100; i++)
        {
            Kept.Add(new byte[512]);
        }
        var t = new Thread(() =>
        {
            Console.WriteLine("PID=" + Process.GetCurrentProcess().Id);
            Console.Out.Flush();
            var end = DateTime.UtcNow.AddSeconds(seconds);
            while (DateTime.UtcNow < end && !(stopFile != null && File.Exists(stopFile)))
            {
                Thread.Sleep(10);
            }
        })
        {
            IsBackground = false,
            Name = "after-main",
        };
        t.Start();
        return 0;
    }
}
