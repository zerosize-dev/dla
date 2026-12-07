using System.Collections.Generic;

namespace Steady
{
    /// <summary>One cached request.</summary>
    public sealed class Slot
    {
        public readonly int Key;
        public readonly byte[] Payload = new byte[2048];

        public Slot(int key)
        {
            Key = key;
        }
    }

    /// <summary>A cache that keeps the last 64 entries: lots of garbage, a flat heap.</summary>
    public static class Window
    {
        private const int Capacity = 64;
        private static readonly Queue<Slot> Recent = new Queue<Slot>();

        public static void Touch(int key)
        {
            Recent.Enqueue(new Slot(key));
            if (Recent.Count > Capacity)
            {
                Recent.Dequeue();
            }
            // Short-lived garbage on every call.
            var scratch = new List<byte[]>();
            for (int i = 0; i < 8; i++)
            {
                scratch.Add(new byte[1024]);
            }
        }

        public static int Count
        {
            get { return Recent.Count; }
        }
    }
}
