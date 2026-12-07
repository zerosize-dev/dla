using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Threading;

// A tiny app that keeps its data in a static Dictionary. It prints its PID after filling the
// dictionary, then waits. Usage: dictholder [stop-file] [seconds]. It exits when the stop-file
// appears, or after the given run time (default 120).
public static class DictHolder
{
    public static readonly Dictionary<string, byte[]> ById = new Dictionary<string, byte[]>();
}

public static class Program
{
    public static int Main(string[] args)
    {
        string? stopFile = args.Length > 0 ? args[0] : null;
        int seconds = args.Length > 1 ? int.Parse(args[1]) : 120;
        for (int i = 0; i < 20000; i++)
        {
            DictHolder.ById["id-" + i] = new byte[256];
        }
        Console.WriteLine("PID=" + Process.GetCurrentProcess().Id);
        Console.Out.Flush();
        var end = DateTime.UtcNow.AddSeconds(seconds);
        while (DateTime.UtcNow < end && !(stopFile != null && File.Exists(stopFile)))
        {
            Thread.Sleep(20);
        }
        return 0;
    }
}
