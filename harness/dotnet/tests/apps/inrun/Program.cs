using System;
using System.Collections.Generic;
using System.Threading;

// A command-mode app whose Main holds a local object that keeps adding to a list in an instance field.
// Nothing static refers to the object, and it is garbage once Main returned, so only a reading or a
// capture taken while Main runs can see the list. Each pass adds about 200 KB, so a dump taken
// a few hundred milliseconds into the run (the dump tool needs time to start) holds more than 1 MB.
// Usage: inrun [milliseconds] (default 3000).
public sealed class Bag
{
    public List<byte[]> Items = new List<byte[]>();
}

public static class Program
{
    public static int Main(string[] args)
    {
        int ms = args.Length > 0 ? int.Parse(args[0]) : 3000;
        var bag = new Bag();
        DateTime end = DateTime.UtcNow.AddMilliseconds(ms);
        while (DateTime.UtcNow < end)
        {
            for (int i = 0; i < 50; i++)
            {
                bag.Items.Add(new byte[4096]);
            }
            Thread.Sleep(10);
        }
        GC.KeepAlive(bag);
        return 0;
    }
}
