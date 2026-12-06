using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;

namespace DlaAgent
{
    /// <summary>
    /// Phase stamps of the in-run dump request, for finding where the time goes on a system that cannot be run by
    /// hand. Off unless DLA_AGENT_TRACE names a directory; the stamps are kept in memory and written to
    /// <c>&lt;dir&gt;/&lt;pid&gt;.txt</c> after the request and at exit, so writing them does not delay the request.
    /// </summary>
    internal static class AgentTrace
    {
        private static readonly string? Dir = Env.Get("DLA_AGENT_TRACE");
        private static readonly object Mu = new object();
        private static readonly List<string> Lines = new List<string>();

        internal static bool On
        {
            get { return Dir != null; }
        }

        internal static void Mark(string what)
        {
            if (Dir == null)
            {
                return;
            }
            string line = Dump.ElapsedMs.ToString("F2", CultureInfo.InvariantCulture) + " " + GC.GetTotalAllocatedBytes(false) + " " + Environment.CurrentManagedThreadId + " " + what;
            lock (Mu)
            {
                if (Lines.Count < 4000)
                {
                    Lines.Add(line);
                }
            }
        }

        internal static void Flush()
        {
            if (Dir == null)
            {
                return;
            }
            try
            {
                string[] lines;
                lock (Mu)
                {
                    lines = Lines.ToArray();
                    Lines.Clear();
                }
                Directory.CreateDirectory(Dir);
                string head = File.Exists(Path.Combine(Dir, Environment.ProcessId + ".txt")) ? "" : "# " + Environment.CommandLine + " at_ms=" + Env.Get("DLA_CAPTURE_AT_MS") + " at_alloc=" + Env.Get("DLA_CAPTURE_AT_ALLOC") + " mode=" + Env.Get("DLA_MODE") + "\n";
                File.AppendAllText(Path.Combine(Dir, Environment.ProcessId + ".txt"), head + string.Join("\n", lines) + (lines.Length > 0 ? "\n" : ""));
            }
            catch (Exception)
            {
                // A trace that cannot be written is left out.
            }
        }
    }
}
