using System;
using System.Diagnostics;
using System.IO;
using System.Threading;

// A tiny app whose Main holds two locals that reach each other: a feed with an event, and the
// newest session, which points back at the feed and is subscribed to its event. The event holds
// every session. Nothing static refers to them, so only the stack of the main thread holds the set.
// Usage: viacycle [stop-file] [seconds]. It prints its PID, then adds a session every 10 ms until
// the stop-file appears or the run time (default 120 s) is over.
public sealed class Feed
{
    public event Action<int>? Tick;

    public void Fire(int v) => Tick?.Invoke(v);
}

public sealed class Session
{
    private readonly Feed _feed;
    private readonly byte[] _buffer = new byte[512];

    public Session(Feed feed)
    {
        _feed = feed;
        _feed.Tick += OnTick;
    }

    private void OnTick(int v)
    {
        _buffer[0] = (byte)v;
    }
}

public static class Program
{
    public static int Main(string[] args)
    {
        string? stopFile = args.Length > 0 ? args[0] : null;
        int seconds = args.Length > 1 ? int.Parse(args[1]) : 120;
        var feed = new Feed();
        var session = new Session(feed);
        for (int i = 0; i < 2000; i++)
        {
            session = new Session(feed);
        }
        Console.WriteLine("PID=" + Process.GetCurrentProcess().Id);
        Console.Out.Flush();
        var end = DateTime.UtcNow.AddSeconds(seconds);
        while (DateTime.UtcNow < end && !(stopFile != null && File.Exists(stopFile)))
        {
            for (int i = 0; i < 50; i++)
            {
                session = new Session(feed);
            }
            Thread.Sleep(10);
        }
        GC.KeepAlive(session);
        GC.KeepAlive(feed);
        return 0;
    }
}
