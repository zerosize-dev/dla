using System;
using System.Diagnostics;
using System.IO;
using System.Threading;

// A stand-in for a diagnostic tool (built once as dotnet-dump and once as dotnet-gcdump). It records that it
// started (a line "<name> <pid>" appended to the file in SLEEPER_MARK), sleeps SLEEPER_MS milliseconds, then
// exits with code 1 without writing a dump. With SLEEPER_COPY set (the path of a dump file) a stand-in for
// dotnet-dump that is asked "collect ... -o <file>" copies that dump to <file> and exits with 0 instead: the
// process it was asked about is not frozen.
public static class Program
{
    public static int Main(string[] args)
    {
        string? mark = Environment.GetEnvironmentVariable("SLEEPER_MARK");
        if (!string.IsNullOrEmpty(mark))
        {
            File.AppendAllText(mark, Process.GetCurrentProcess().ProcessName + " " + Environment.ProcessId + "\n");
        }
        int ms = int.TryParse(Environment.GetEnvironmentVariable("SLEEPER_MS"), out int v) ? v : 60000;
        Thread.Sleep(ms);
        string? copy = Environment.GetEnvironmentVariable("SLEEPER_COPY");
        int o = Array.IndexOf(args, "-o");
        if (!string.IsNullOrEmpty(copy) && o >= 0 && o + 1 < args.Length)
        {
            File.Copy(copy, args[o + 1], true);
            return 0;
        }
        return 1;
    }
}
