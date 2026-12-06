using System;
using System.Collections.Generic;

// A command-mode app whose Main holds a local object that keeps adding to a list in an instance field, and
// that spends most of its time inside runtime code: it copies arrays of references (the runtime's bulk move
// with a write barrier) and allocates. A dump that the runtime writes while it runs freezes Main in the middle
// of such a helper, where a stack walk finds no frame of the program.
// Nothing static refers to the object, and it is garbage once Main returned.
// Usage: scanner [milliseconds] (default 1500).
public sealed class Bag
{
    public List<byte[]> Items = new List<byte[]>();
}

public static class Program
{
    public static int Main(string[] args)
    {
        int ms = args.Length > 0 ? int.Parse(args[0]) : 1500;
        var bag = new Bag();
        var from = new object[20000];
        var to = new object[20000];
        for (int i = 0; i < from.Length; i++)
        {
            from[i] = from;
        }
        long end = Environment.TickCount64 + ms;
        long n = 0;
        while (Environment.TickCount64 < end)
        {
            for (int k = 0; k < 8; k++)
            {
                Array.Copy(from, to, from.Length);
                Array.Copy(to, from, from.Length);
            }
            for (int k = 0; k < 4; k++)
            {
                bag.Items.Add(new byte[1024]);
            }
            n++;
        }
        GC.KeepAlive(bag);
        return 0;
    }
}
