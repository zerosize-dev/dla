using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Text;

namespace DlaAgent
{
    /// <summary>
    /// Raw captures (DLA_CAPTURE: histogram, heap, alloc) written next to the records, in
    /// DLA_CAPTURE_DIR/&lt;pid&gt;/. The agent runs the diagnostic tools of DLA_DOTNET_TOOLS against
    /// its own process. Nothing here throws into the program: a capture that fails becomes a note
    /// with an error, and a dump is deleted on every path.
    /// </summary>
    internal static partial class Capture
    {
        private const int DefaultDumps = 4;
        private static readonly HashSet<string> Kinds = ReadKinds();
        private static bool allocNoted;

        private static HashSet<string> ReadKinds()
        {
            var set = new HashSet<string>();
            string? v = Env.Get("DLA_CAPTURE");
            if (v != null)
            {
                foreach (string k in v.Split(','))
                {
                    string t = k.Trim().ToLowerInvariant();
                    if (t.Length > 0)
                    {
                        set.Add(t);
                    }
                }
            }
            return set;
        }

        /// <summary>True when DLA_CAPTURE names a kind and DLA_CAPTURE_DIR is set.</summary>
        internal static bool Enabled
        {
            get { return Kinds.Count > 0 && Env.Get("DLA_CAPTURE_DIR") != null; }
        }

        /// <summary>Whether the checkpoint with this 1-based number gets a heap dump (the JVM agent's rule).</summary>
        internal static bool DumpHere(int seq, int warmup, int rounds, int dumps)
        {
            int total = warmup + rounds;
            if (total <= 0 || total <= dumps)
            {
                return true;
            }
            int first = Math.Max(warmup, 1);
            if (seq == first || seq == total)
            {
                return true;
            }
            int interior = dumps - 2;
            if (interior <= 0 || seq < first || seq > total)
            {
                return false;
            }
            for (int j = 1; j <= interior; j++)
            {
                int at = first + (int)Math.Round((float)(total - first) * j / (interior + 1), MidpointRounding.AwayFromZero);
                if (seq == at)
                {
                    return true;
                }
            }
            return false;
        }

        /// <summary>
        /// The captures due at this record. <paramref name="seq"/> is the 1-based checkpoint
        /// number (1 for a command-mode exit record).
        /// </summary>
        internal static List<CaptureNote> Take(int seq, bool checkpoint, bool last, ICollection<string> limitations)
        {
            var notes = new List<CaptureNote>();
            if (!Enabled)
            {
                return notes;
            }
            foreach (string k in Kinds)
            {
                if (k != "histogram" && k != "heap" && k != "alloc")
                {
                    limitations.Add("capture " + k + " not supported for dotnet");
                }
            }
            string d;
            try
            {
                d = Directory.CreateDirectory(Path.Combine(Env.Get("DLA_CAPTURE_DIR")!, Environment.ProcessId.ToString())).FullName;
            }
            catch (Exception e)
            {
                limitations.Add("capture directory unusable: " + e.Message);
                return notes;
            }
            if (Kinds.Contains("histogram"))
            {
                notes.Add(checkpoint ? Histogram(d, seq) : HistogramAtExit(d, seq, limitations));
            }
            if (Kinds.Contains("heap"))
            {
                int dumps = (int)Math.Max(0, Env.Long("DLA_CAPTURE_DUMPS", DefaultDumps));
                int warmup = (int)Math.Max(0, Env.Long("DLA_WARMUP", 0));
                int rounds = (int)Math.Max(0, Env.Long("DLA_ROUNDS", 0));
                if (!checkpoint)
                {
                    notes.Add(HeapAtExit(d, seq, limitations));
                }
                else if (DumpHere(seq, warmup, rounds, dumps))
                {
                    notes.Add(Heap(d, seq, checkpoint));
                }
            }
            if (Kinds.Contains("alloc") && (last || !checkpoint) && !allocNoted)
            {
                allocNoted = true;
                // The runtime writes the trace itself (DOTNET_EventPipeOutputPath) and finishes it
                // only when the process ends. dla runs the helper on it afterwards and writes this file.
                notes.Add(new CaptureNote
                {
                    Kind = "alloc",
                    File = "dotnet-" + seq + ".alloc.json",
                    Role = "allocation stacks (EventPipe trace, converted by dla after the process ends)",
                    Ms = 0,
                });
            }
            if (!checkpoint)
            {
                foreach (CaptureNote n in notes)
                {
                    // Only a capture that was first tried here, at exit, can have failed for the closed port;
                    // one that failed while Main ran failed for another reason, named in its own note.
                    bool triedInRun = (n.Kind == "heap" && heapTried) || (n.Kind == "histogram" && histogramTried);
                    if (!triedInRun && n.Error != null && n.Error.Contains(" collect "))
                    {
                        n.Error += " (the runtime closes its diagnostics port before the exit handlers run, so a command-mode process cannot be captured at its end; use a driver, the test loop or an attach window)";
                    }
                }
            }
            return notes;
        }

        private static string? ToolsDir()
        {
            return Env.Get("DLA_DOTNET_TOOLS");
        }

        private static string ToolPath(string tool)
        {
            string name = OperatingSystem.IsWindows() ? tool + ".exe" : tool;
            return Path.Combine(ToolsDir() ?? "", name);
        }

        private static string HelperDll()
        {
            return Path.GetFullPath(Path.Combine(ToolsDir() ?? "", "..", "helper", "DlaDotnetTools.dll"));
        }

        private const string MissingHint = "dotnet diagnostic tools missing: run `dla install dotnet-diagnostics`";

        private static CaptureNote Histogram(string d, int seq)
        {
            string file = "dotnet-" + seq + ".types.txt";
            var sw = Stopwatch.StartNew();
            // dotnet-gcdump adds ".gcdump" to a name that does not end with it.
            string gcdump = Path.Combine(d, "dotnet-" + seq + ".tmp.gcdump");
            string outTmp = Path.Combine(d, file + ".tmp");
            try
            {
                string tool = ToolPath("dotnet-gcdump");
                if (ToolsDir() == null || !File.Exists(tool))
                {
                    return Failed("histogram", file, sw, MissingHint + " (dotnet-gcdump not found in " + (ToolsDir() ?? "DLA_DOTNET_TOOLS unset") + ")");
                }
                // A live listener on the runtime provider makes later dumps print UNKNOWN type names.
                Cover.Suspend();
                Exec r;
                try
                {
                    r = Run(tool, new[] { "collect", "-p", Environment.ProcessId.ToString(), "-o", gcdump }, null);
                }
                finally
                {
                    Cover.Resume();
                }
                if (r.Code != 0 || !File.Exists(gcdump))
                {
                    return Failed("histogram", file, sw, "dotnet-gcdump collect " + Describe(r));
                }
                Exec rep = Run(tool, new[] { "report", gcdump }, outTmp);
                if (rep.Code != 0 || !File.Exists(outTmp) || new FileInfo(outTmp).Length == 0)
                {
                    return Failed("histogram", file, sw, "dotnet-gcdump report " + Describe(rep));
                }
                string final = Path.Combine(d, file);
                File.Move(outTmp, final, true);
                return new CaptureNote
                {
                    Kind = "histogram",
                    File = file,
                    Role = "type histogram (dotnet-gcdump report)",
                    Bytes = new FileInfo(final).Length,
                    Ms = sw.ElapsedMilliseconds,
                };
            }
            catch (Exception e)
            {
                return Failed("histogram", file, sw, e.GetType().Name + ": " + e.Message);
            }
            finally
            {
                TryDelete(gcdump);
                TryDelete(outTmp);
            }
        }

        private static CaptureNote Heap(string d, int seq, bool checkpoint)
        {
            string file = "dotnet-" + seq + ".heap.json";
            var sw = Stopwatch.StartNew();
            string dump = Path.Combine(d, "dotnet-" + seq + ".dmp.tmp");
            string outTmp = Path.Combine(d, file + ".tmp");
            long? dumpBytes = null;
            try
            {
                string tool = ToolPath("dotnet-dump");
                string helper = HelperDll();
                // At the end of a command-mode process the runtime has closed its diagnostics
                // port, so dotnet-dump cannot connect. The runtime's own dump writer does not
                // need the port: this process starts it as a child and it reads this process.
                string? direct = checkpoint ? null : DumpWriter();
                if (direct == null && (ToolsDir() == null || !File.Exists(tool)))
                {
                    return Failed("heap", file, sw, MissingHint + " (dotnet-dump not found in " + (ToolsDir() ?? "DLA_DOTNET_TOOLS unset") + ")");
                }
                if (!File.Exists(helper))
                {
                    return Failed("heap", file, sw, MissingHint + " (helper not found: " + helper + ")");
                }
                string? skip = DiskSkip(d);
                if (skip != null)
                {
                    return Failed("heap", file, sw, skip);
                }
                // An exit dump freezes a process that has ended its work: the bytes allocated now are the bytes at the freeze.
                long frozen = checkpoint ? -1 : Allocated();
                Exec c;
                if (direct != null)
                {
                    // The dump writer is this process's child and reads this process: where the kernel
                    // restricts ptrace to descendants' ancestors (Yama), the child needs the permission.
                    bool allowed = AllowPtrace(true);
                    try
                    {
                        // On Windows the dump writer refuses a pid (since runtime 7) and dumps the process that started
                        // it: this one, as it is started directly and not through a shell.
                        c = Run(direct, OperatingSystem.IsWindows()
                            ? new[] { "--withheap", "-f", dump }
                            : new[] { "--withheap", "-f", dump, Environment.ProcessId.ToString() }, null);
                    }
                    finally
                    {
                        if (allowed)
                        {
                            AllowPtrace(false);
                        }
                    }
                }
                else
                {
                    c = Run(tool, new[] { "collect", "-p", Environment.ProcessId.ToString(), "--type", "Heap", "-o", dump }, null);
                }
                if (File.Exists(dump))
                {
                    dumpBytes = new FileInfo(dump).Length;
                }
                if (c.Code != 0 || dumpBytes == null)
                {
                    return Failed("heap", file, sw, (direct != null ? "createdump " : "dotnet-dump collect ") + Describe(c), dumpBytes);
                }
                // A checkpoint dump is taken of the running process; the exit capture after Main returned.
                string taken = checkpoint ? "in-run:" + Math.Round(Dump.ElapsedMs).ToString(CultureInfo.InvariantCulture) : "exit";
                Exec h = Run("dotnet", new[] { helper, "heap", dump, "--taken", taken }, outTmp);
                if (h.Code != 0 || !File.Exists(outTmp) || new FileInfo(outTmp).Length == 0)
                {
                    return Failed("heap", file, sw, "helper heap " + Describe(h), dumpBytes);
                }
                string final = Path.Combine(d, file);
                File.Move(outTmp, final, true);
                var note = new CaptureNote
                {
                    Kind = "heap",
                    File = file,
                    Role = "heap graph with holders and retention paths (ClrMD)",
                    Bytes = new FileInfo(final).Length,
                    DumpBytes = dumpBytes,
                    Ms = sw.ElapsedMilliseconds,
                };
                Stamp(note, frozen);
                return note;
            }
            catch (Exception e)
            {
                return Failed("heap", file, sw, e.GetType().Name + ": " + e.Message, dumpBytes);
            }
            finally
            {
                TryDelete(dump);
                TryDelete(outTmp);
            }
        }

        private const int PrSetPtracer = 0x59616d61;

        [System.Runtime.InteropServices.DllImport("libc", EntryPoint = "prctl")]
        private static extern int PrCtl(int option, ulong arg2, ulong arg3, ulong arg4, ulong arg5);

        /// <summary>
        /// Linux: lets any process trace this one (PR_SET_PTRACER_ANY) or takes that back (0), for the
        /// time the exit capture runs createdump. Failures are ignored (no Yama, no libc). Returns whether
        /// the call worked. Nothing on other systems.
        /// </summary>
        private static bool AllowPtrace(bool allow)
        {
            if (!OperatingSystem.IsLinux())
            {
                return false;
            }
            try
            {
                return PrCtl(PrSetPtracer, allow ? ulong.MaxValue : 0UL, 0, 0, 0) == 0;
            }
            catch (Exception)
            {
                return false;
            }
        }

        /// <summary>The runtime's dump writer next to the runtime, or null when the runtime has none.</summary>
        private static string? DumpWriter()
        {
            try
            {
                string p = Path.Combine(
                    System.Runtime.InteropServices.RuntimeEnvironment.GetRuntimeDirectory(),
                    OperatingSystem.IsWindows() ? "createdump.exe" : "createdump");
                return File.Exists(p) ? p : null;
            }
            catch (Exception)
            {
                return null;
            }
        }

        /// <summary>The size a heap dump may take for a heap of this size.</summary>
        internal static long DumpEstimate(long heap)
        {
            // A dump has a fixed base of about 100 to 200 MB, whatever the heap size.
            return (long)(4.0 * heap * 1.2) + 200L * 1024 * 1024;
        }

        /// <summary>The reason to skip a heap dump, or null: 4 x heap x 1.2 + 200 MB against free disk and the limits.</summary>
        private static string? DiskSkip(string d, long held = 0)
        {
            long heap;
            try
            {
                heap = GC.GetGCMemoryInfo(GCKind.Any).HeapSizeBytes;
            }
            catch (Exception)
            {
                return null;
            }
            long estimate = DumpEstimate(heap);
            long maxMb = Env.Long("DLA_CAPTURE_DUMP_MAX_MB", 0);
            if (maxMb > 0 && estimate > maxMb * 1024 * 1024)
            {
                return "heap dump skipped: estimated " + estimate / (1024 * 1024) + " MB is over DLA_CAPTURE_DUMP_MAX_MB " + maxMb;
            }
            long floorMb = Env.Long("DLA_DISK_FLOOR_MB", 1024);
            try
            {
                long free = new DriveInfo(d).AvailableFreeSpace;
                if (estimate + held > free - floorMb * 1024 * 1024)
                {
                    return "heap dump skipped: estimated " + estimate / (1024 * 1024) + " MB, free disk " + free / (1024 * 1024) + " MB, floor " + floorMb + " MB";
                }
            }
            catch (Exception)
            {
                // Free space unknown: go on.
            }
            return null;
        }

        private static CaptureNote Failed(string kind, string file, Stopwatch sw, string why, long? dumpBytes = null)
        {
            return new CaptureNote { Kind = kind, File = file, Ms = sw.ElapsedMilliseconds, Error = why, DumpBytes = dumpBytes };
        }

        private sealed class Exec
        {
            internal int Code;
            internal string Err = "";
        }

        private static string Describe(Exec r)
        {
            string e = r.Err.Trim();
            if (e.Length > 300)
            {
                e = e.Substring(0, 300) + "...";
            }
            return "exited " + r.Code + (e.Length > 0 ? ": " + e.Replace('\n', ' ').Replace('\r', ' ') : "");
        }

        /// <summary>The environment of a helper process: no agent, no tracing of its own.</summary>
        internal static void ToolEnvironment(ProcessStartInfo psi)
        {
            if (Environment.GetEnvironmentVariable("DOTNET_ROLL_FORWARD") == null)
            {
                psi.Environment["DOTNET_ROLL_FORWARD"] = "LatestMajor";
            }
            // The tools must not load this agent, and must not measure themselves.
            psi.Environment.Remove("DOTNET_STARTUP_HOOKS");
            var tracing = new List<string>();
            foreach (string key in psi.Environment.Keys)
            {
                if (key.StartsWith("DOTNET_EventPipe", StringComparison.OrdinalIgnoreCase)
                    || string.Equals(key, "DOTNET_EnableEventPipe", StringComparison.OrdinalIgnoreCase))
                {
                    tracing.Add(key);
                }
            }
            foreach (string key in tracing)
            {
                psi.Environment.Remove(key);
            }
            psi.Environment["DOTNET_CLI_TELEMETRY_OPTOUT"] = "1";
            psi.Environment["DOTNET_NOLOGO"] = "1";
        }

        /// <summary>Runs a program, stdout to <paramref name="stdoutFile"/> (or discarded), within the capture time limit.</summary>
        private static Exec Run(string file, string[] args, string? stdoutFile, bool track = false)
        {
            var psi = new ProcessStartInfo(file)
            {
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                UseShellExecute = false,
                CreateNoWindow = true,
            };
            foreach (string a in args)
            {
                psi.ArgumentList.Add(a);
            }
            ToolEnvironment(psi);
            var result = new Exec();
            var err = new StringBuilder();
            using (var p = new Process { StartInfo = psi })
            {
                p.ErrorDataReceived += (s, e) =>
                {
                    if (e.Data != null && err.Length < 4000)
                    {
                        err.AppendLine(e.Data);
                    }
                };
                // The helper runs as `dotnet <path of the helper> <verb>`: its file name and verb, not the path.
                string what = args.Length == 0 ? "" : Path.IsPathRooted(args[0]) ? " " + Path.GetFileName(args[0]) + (args.Length > 1 ? " " + args[1] : "") : " " + args[0];
                Phase.Mark("running " + Path.GetFileNameWithoutExtension(file) + what + (track ? " (in-run capture)" : ""));
                p.Start();
                if (track)
                {
                    Inflight = p;
                }
                p.BeginErrorReadLine();
                Stream? sink = stdoutFile == null ? null : new FileStream(stdoutFile, FileMode.Create, FileAccess.Write, FileShare.Read);
                try
                {
                    var copy = p.StandardOutput.BaseStream.CopyToAsync(sink ?? Stream.Null);
                    int limitMs = (int)Math.Min(int.MaxValue, Env.Long("DLA_CAPTURE_TIMEOUT_SECS", 600) * 1000);
                    if (!p.WaitForExit(limitMs))
                    {
                        try { p.Kill(true); } catch (Exception) { }
                        result.Code = -1;
                        err.AppendLine("timed out after " + limitMs / 1000 + " s");
                    }
                    else
                    {
                        p.WaitForExit();
                        result.Code = p.ExitCode;
                    }
                    copy.Wait(10000);
                }
                finally
                {
                    if (track)
                    {
                        Inflight = null;
                    }
                    sink?.Dispose();
                }
            }
            result.Err = err.ToString();
            return result;
        }

        /// <summary>Deletes a file; with <paramref name="retry"/> a failed delete is tried once more after a short wait.</summary>
        private static void TryDelete(string path, bool retry = false)
        {
            for (int attempt = 0; attempt < (retry ? 2 : 1); attempt++)
            {
                try
                {
                    if (File.Exists(path))
                    {
                        File.Delete(path);
                    }
                    return;
                }
                catch (Exception)
                {
                    // A leftover half file is cleaned by dla.
                }
                if (retry && attempt == 0)
                {
                    System.Threading.Thread.Sleep(200);
                }
            }
        }
    }
}
