using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Runtime;
using System.Runtime.InteropServices;
using System.Runtime.Loader;
using System.Threading;

namespace DlaAgent
{
    /// <summary>
    /// The figures the agent writes at a checkpoint. This is the only copy of the measurement
    /// code: the start-up hook (driver, command and test-loop modes) uses it, and so do the tests.
    /// </summary>
    internal static class Values
    {
        /// <summary>The bytes the managed heap holds right now (no collection is forced).</summary>
        internal static long HeapUsed()
        {
            return GC.GetTotalMemory(false);
        }

        /// <summary>
        /// The forced collection of a checkpoint: compact the large object heap once, collect
        /// generation 2 (blocking, compacting), let the finalizers run, collect again.
        /// </summary>
        internal static void ForcedGc(Func<bool>? stopping = null, object? gate = null)
        {
            GCSettings.LargeObjectHeapCompactionMode = GCLargeObjectHeapCompactionMode.CompactOnce;
            CollectUnder(gate);
            // The exit handlers run on the finalizer thread, so a thread that waits for the finalizers
            // after the exit began waits for a thread that waits for it: the sampler does not wait then.
            if (stopping != null && stopping())
            {
                return;
            }
            // The gate is not held while waiting: the finalizers can take seconds, and a request that needs
            // the gate (an in-run heap dump) would wait for them.
            GC.WaitForPendingFinalizers();
            if (stopping != null && stopping())
            {
                return;
            }
            CollectUnder(gate);
        }

        private static void CollectUnder(object? gate)
        {
            if (gate == null)
            {
                GC.Collect(2, GCCollectionMode.Forced, true, true);
                return;
            }
            lock (gate)
            {
                double t0 = Dump.ElapsedMs;
                GC.Collect(2, GCCollectionMode.Forced, true, true);
                if (Dump.ElapsedMs - t0 > 2)
                {
                    AgentTrace.Mark("sampler-gc-slow began=" + t0.ToString("F2", System.Globalization.CultureInfo.InvariantCulture));
                }
            }
        }

        /// <summary>
        /// Every series of the agent. Call it after <see cref="ForcedGc"/> for a checkpoint. A
        /// reading that fails is left out and named in <paramref name="limitations"/>.
        /// </summary>
        internal static SortedDictionary<string, long> Read(ICollection<string> limitations)
        {
            var v = new SortedDictionary<string, long>(StringComparer.Ordinal);
            v["dotnet.heap_used"] = GC.GetTotalMemory(false);
            Try(limitations, "GC memory info", () =>
            {
                GCMemoryInfo info = GC.GetGCMemoryInfo(GCKind.Any);
                v["dotnet.heap_size"] = info.HeapSizeBytes;
                v["dotnet.heap_committed"] = info.TotalCommittedBytes;
                v["dotnet.heap_fragmented"] = info.FragmentedBytes;
                v["dotnet.finalizer_pending"] = info.FinalizationPendingCount;
                string[] names = { "gen0_size", "gen1_size", "gen2_size", "loh_size", "poh_size" };
                var gens = info.GenerationInfo;
                for (int i = 0; i < names.Length && i < gens.Length; i++)
                {
                    v["dotnet." + names[i]] = gens[i].SizeAfterBytes;
                }
            });
            v["dotnet.gc_count"] = GC.CollectionCount(0);
            v["dotnet.gc_gen2_count"] = GC.CollectionCount(2);
            Try(limitations, "thread count", () =>
            {
                using (Process p = Process.GetCurrentProcess())
                {
                    v["dotnet.threads"] = p.Threads.Count;
                }
            });
            v["dotnet.threadpool_threads"] = ThreadPool.ThreadCount;
            v["dotnet.timers"] = Timer.ActiveCount;
            v["dotnet.assemblies"] = AppDomain.CurrentDomain.GetAssemblies().Length;
            Try(limitations, "assembly load contexts", () => v["dotnet.alc_count"] = AssemblyLoadContext.All.Count());
            v["dotnet.allocated_bytes"] = GC.GetTotalAllocatedBytes(false);
            v["dotnet.jit_methods"] = JitInfo.GetCompiledMethodCount();
            foreach (KeyValuePair<string, long> kv in Os())
            {
                v[kv.Key] = kv.Value;
            }
            return v;
        }

        /// <summary>The readings taken just before the forced collection.</summary>
        internal static SortedDictionary<string, long> ReadPre()
        {
            var v = new SortedDictionary<string, long>(StringComparer.Ordinal);
            v["dotnet.heap_used"] = GC.GetTotalMemory(false);
            if (Os().TryGetValue("os.rss", out long rss))
            {
                v["os.rss"] = rss;
            }
            return v;
        }

        /// <summary>
        /// The os.* readings. Only Linux has them here (/proc/self/status); on macOS and
        /// Windows the external sampler fills them, so the result is empty.
        /// </summary>
        internal static Dictionary<string, long> Os()
        {
            var v = new Dictionary<string, long>();
            if (!OperatingSystem.IsLinux())
            {
                return v;
            }
            try
            {
                var map = new Dictionary<string, string>
                {
                    ["VmRSS"] = "os.rss",
                    ["RssAnon"] = "os.rss_anon",
                    ["RssFile"] = "os.rss_file",
                    ["RssShmem"] = "os.rss_shmem",
                    ["VmSwap"] = "os.swap",
                    ["VmData"] = "os.vm_data",
                    ["VmHWM"] = "os.vm_hwm",
                    ["Threads"] = "os.threads",
                };
                foreach (string line in File.ReadLines("/proc/self/status"))
                {
                    int colon = line.IndexOf(':');
                    if (colon <= 0 || !map.TryGetValue(line.Substring(0, colon), out string? key))
                    {
                        continue;
                    }
                    string[] parts = line.Substring(colon + 1).Trim().Split(' ', StringSplitOptions.RemoveEmptyEntries);
                    if (parts.Length == 0 || !long.TryParse(parts[0], out long n))
                    {
                        continue;
                    }
                    bool kb = parts.Length > 1 && parts[1] == "kB";
                    v[key] = kb ? n * 1024 : n;
                }
            }
            catch (Exception)
            {
                // No /proc: the sampler outside the process reads these.
            }
            return v;
        }

        /// <summary>The name of the OS in the words of a limitation text.</summary>
        internal static string OsName()
        {
            if (OperatingSystem.IsWindows())
            {
                return "windows";
            }
            if (OperatingSystem.IsMacOS())
            {
                return "macos";
            }
            if (OperatingSystem.IsLinux())
            {
                return "linux";
            }
            return RuntimeInformation.OSDescription;
        }

        [DllImport("libc", EntryPoint = "malloc_trim")]
        private static extern int MallocTrim(IntPtr pad);

        /// <summary>
        /// The purge named by DLA_PURGE, run after the last forced collection. Returns the
        /// purge record (kind, before, after) or null; an unsupported name goes to the limitations.
        /// </summary>
        internal static Purge? RunPurge(string? name, ICollection<string> limitations)
        {
            if (name == null || name == "none")
            {
                return null;
            }
            if (name != "gc" && name != "trim-native-heap")
            {
                limitations.Add("purge " + name + " not supported for dotnet");
                return null;
            }
            if (name == "trim-native-heap" && !OperatingSystem.IsLinux())
            {
                limitations.Add("purge trim-native-heap not supported for dotnet on " + OsName());
                return null;
            }
            var purge = new Purge { Kind = name, Before = PurgeReadings() };
            try
            {
                if (name == "gc")
                {
                    ForcedGc();
                }
                else
                {
                    MallocTrim(IntPtr.Zero);
                }
            }
            catch (Exception e)
            {
                limitations.Add("purge " + name + " failed: " + e.GetType().Name + ": " + e.Message);
                return null;
            }
            purge.After = PurgeReadings();
            return purge;
        }

        private static SortedDictionary<string, long> PurgeReadings()
        {
            var v = new SortedDictionary<string, long>(StringComparer.Ordinal);
            v["dotnet.heap_used"] = GC.GetTotalMemory(false);
            foreach (KeyValuePair<string, long> kv in Os())
            {
                if (kv.Key == "os.rss" || kv.Key == "os.rss_anon")
                {
                    v[kv.Key] = kv.Value;
                }
            }
            return v;
        }

        private static void Try(ICollection<string> limitations, string what, Action read)
        {
            try
            {
                read();
            }
            catch (Exception e)
            {
                limitations.Add("could not read " + what + ": " + e.GetType().Name + ": " + e.Message);
            }
        }
    }

    /// <summary>A purge record: what ran and the readings around it.</summary>
    internal sealed class Purge
    {
        internal string Kind = "";
        internal SortedDictionary<string, long> Before = new SortedDictionary<string, long>(StringComparer.Ordinal);
        internal SortedDictionary<string, long> After = new SortedDictionary<string, long>(StringComparer.Ordinal);
    }
}
