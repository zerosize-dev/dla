using System;
using System.Globalization;
using System.IO;

namespace DlaAgent
{
    /// <summary>
    /// What the process is doing, in <c>&lt;DLA_HARNESS_OUT&gt;.phase</c> (one line, overwritten), so that a run killed at
    /// its time limit can say where it was stuck: the harness reads the line when it kills the process. Written only at
    /// steps that can take long (the exit path, the parts of a record, a tool the agent starts). Never throws.
    /// </summary>
    internal static class Phase
    {
        private static readonly string? PhaseFile = Env.Get("DLA_HARNESS_OUT") is string o ? o + ".phase" : null;
        private static readonly object Mu = new object();

        internal static void Mark(string text)
        {
            if (PhaseFile == null)
            {
                return;
            }
            try
            {
                string line = text + " (at " + ((long)Dump.ElapsedMs).ToString(CultureInfo.InvariantCulture) + " ms)\n";
                lock (Mu)
                {
                    File.WriteAllText(PhaseFile, line);
                }
            }
            catch (Exception)
            {
                // A phase that cannot be written is left out.
            }
        }
    }
}
