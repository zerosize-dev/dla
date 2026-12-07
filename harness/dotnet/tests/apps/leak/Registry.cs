using System.Collections.Generic;

namespace Leaky
{
    /// <summary>One remembered request.</summary>
    public sealed class Entry
    {
        public readonly int Key;
        public readonly byte[] Payload = new byte[2048];

        public Entry(int key)
        {
            Key = key;
        }
    }

    /// <summary>A registry that never forgets: every call keeps one more entry.</summary>
    public static class Registry
    {
        private static readonly List<Entry> Kept = new List<Entry>();

        public static void Remember(int key)
        {
            Kept.Add(new Entry(key));
        }

        public static int Count
        {
            get { return Kept.Count; }
        }
    }
}
