using System;
using System.Globalization;
using System.IO;
using System.Text;
using System.Threading;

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
                byte[] line = Encoding.UTF8.GetBytes(text + " (at " + ((long)Dump.ElapsedMs).ToString(CultureInfo.InvariantCulture) + " ms)\n");
                lock (Mu)
                {
                    // A reader that holds the file open (on Windows a read that shares only reading, or a virus scanner)
                    // makes the open fail with a sharing violation for a moment: a few short tries, so that the last
                    // step before a kill is not lost to one unlucky read.
                    for (int attempt = 0; ; attempt++)
                    {
                        try
                        {
                            using var f = new FileStream(PhaseFile, FileMode.Create, FileAccess.Write, FileShare.ReadWrite | FileShare.Delete);
                            f.Write(line, 0, line.Length);
                            return;
                        }
                        catch (IOException e) when (attempt < 4 && e is not DirectoryNotFoundException)
                        {
                            Thread.Sleep(5);
                        }
                    }
                }
            }
            catch (Exception)
            {
                // A phase that cannot be written is left out.
            }
        }
    }
}
