using System;
using System.Diagnostics;
using System.IO;
using System.Threading;

// A tiny app whose Main is caught inside the feed's publish method. Publish holds a local copy of the event
// delegate while it iterates, and Main holds the feed and the newest session as locals; the session points
// back at the feed and is subscribed to its event, so the event holds every session. The subscriptions grow.
// Usage: viafanout [stop-file] [seconds] [order]. order is "session-first" or "feed-first" and changes which of
// the two locals Main declares first. It prints its PID, then adds a session and publishes every 10 ms until
// the stop-file appears or the run time (default 120 s) is over.
public sealed class Feed
{
    public event Action<int>? Tick;

    public void Publish(int v)
    {
        Action<int>? tick = Tick;
        tick?.Invoke(v);
        Thread.Sleep(10);
        GC.KeepAlive(tick);
    }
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

    public Feed Feed => _feed;
}

public static class Program
{
    public static int Main(string[] args)
    {
        string? stopFile = args.Length > 0 ? args[0] : null;
        int seconds = args.Length > 1 ? int.Parse(args[1]) : 120;
        bool sessionFirst = args.Length > 2 && args[2] == "session-first";
        if (sessionFirst)
        {
            Session? session = null;
            Feed feed = new Feed();
            return LoopSessionFirst(stopFile, seconds, session, feed);
        }
        else
        {
            Feed feed = new Feed();
            Session? session = null;
            return Loop(stopFile, seconds, feed, session);
        }
    }

    private static int LoopSessionFirst(string? stopFile, int seconds, Session? session, Feed feed)
    {
        return Loop(stopFile, seconds, feed, session);
    }

    private static int Loop(string? stopFile, int seconds, Feed feed, Session? session)
    {
        for (int i = 0; i < 2000; i++)
        {
            session = new Session(feed);
        }
        Console.WriteLine("PID=" + Process.GetCurrentProcess().Id);
        Console.Out.Flush();
        var end = DateTime.UtcNow.AddSeconds(seconds);
        int n = 0;
        while (DateTime.UtcNow < end && !(stopFile != null && File.Exists(stopFile)))
        {
            for (int i = 0; i < 50; i++)
            {
                session = new Session(feed);
            }
            feed.Publish(n++);
        }
        GC.KeepAlive(session);
        GC.KeepAlive(feed);
        return 0;
    }
}
