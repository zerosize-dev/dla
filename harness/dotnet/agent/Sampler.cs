using System;
using System.Collections.Generic;
using System.Globalization;
using System.Linq;
using System.Threading;

namespace DlaAgent
{
    /// <summary>What the exit record says about the in-run readings of a command-mode process.</summary>
    internal sealed class InRunReading
    {
        internal SortedDictionary<string, double> Values = new SortedDictionary<string, double>(StringComparer.Ordinal);
        internal int Samples;
        internal int WindowSamples;
        internal double ReadingMs;
        internal double EndMs;
        /// <summary>The time when Main had allocated half of its bytes (main start to the end), -1 when it cannot be derived.</summary>
        internal double HalfMs = -1;
        internal double SpentMs;
        internal string How = "interpolated";
        internal double LastSampleMs;
        internal double[] SampleMs = Array.Empty<double>();
        internal double[] SampleLive = Array.Empty<double>();
    }

    /// <summary>
    /// The in-run sampler of command mode. The exit record is written after Main returned, so
    /// whatever the workload keeps in locals of Main is dead when the base columns are read: a
    /// program that fills a local list per request reads flat there although its heap grew while
    /// it ran. A background thread therefore forces one collection per sample on a geometric
    /// schedule and reads the heap; the exit record then also carries values_in_run (the floor
    /// envelope of the samples, read at three quarters of the run) and in_run (how it was read).
    ///
    /// The constants are those of the Go harness, which has the same problem:
    ///  - first sample 2 ms after the agent started; the next one at 1.15 times the end of the last,
    ///    so a short run still gets samples and their number grows with the logarithm of the run;
    ///  - a sample starts only when the time spent inside samples is at most a quarter of the
    ///    elapsed time, so the sampler costs a bounded share of the run;
    ///  - the reading is the floor envelope (the lowest reading at or after each sample), read at
    ///    three quarters of the run time: flat on a flat workload, rising with a leak, and every
    ///    point of a series over n is read at the same share of its work.
    /// A sample that ends after the exit path started is dropped (it would read a dead heap).
    /// DLA_INRUN=off switches the sampler off. Nothing a sample does reaches the workload.
    /// </summary>
    internal static class Sampler
    {
        internal const double FirstMs = 2.0;
        internal const double Ratio = 1.15;
        internal const double Budget = 0.25;
        internal const double Window = 2.0 / 3.0;
        internal const double At = 0.75;

        private struct Sample
        {
            internal double EndMs;
            internal double Live;
            internal double Heap;
            internal double Gen2;
            internal double Loh;
            /// <summary>Bytes allocated when the sample ended (GC.GetTotalAllocatedBytes, the imprecise count the targets use).</summary>
            internal long Alloc;
        }

        /// <summary>Held by a sample around each of its collections, and by an in-run heap dump request while the heap is frozen.</summary>
        internal static readonly object GcGate = new object();

        private static readonly object Mu = new object();
        private static readonly List<Sample> Samples = new List<Sample>();
        private static readonly List<string> Notes = new List<string>();
        private static readonly ManualResetEventSlim Done = new ManualResetEventSlim(false);
        private static Thread? thread;
        private static double spent;
        private static double endMs;
        private static long endAlloc = -1;
        private static bool stopped;
        private static bool started;
        private static bool off;

        /// <summary>True when DLA_INRUN switches the in-run readings and captures off.</summary>
        internal static bool Disabled
        {
            get { return string.Equals(Env.Get("DLA_INRUN"), "off", StringComparison.OrdinalIgnoreCase); }
        }

        /// <summary>Starts the sampler thread (command mode only).</summary>
        internal static void Start()
        {
            if (Disabled)
            {
                lock (Mu)
                {
                    off = true;
                }
                return;
            }
            lock (Mu)
            {
                if (started)
                {
                    return;
                }
                started = true;
            }
            var t = new Thread(Loop)
            {
                IsBackground = true,
                Name = "dla-sampler",
            };
            thread = t;
            t.Start();
        }

        /// <summary>
        /// Ends the sampler: a sample that ends later is dropped. Does not wait for the thread: the exit
        /// handlers run on the finalizer thread, and a sample that waits for the finalizers would wait
        /// for the handler that waits for it (a stall of the whole wait, seen as 15 s).
        /// </summary>
        internal static void Stop()
        {
            lock (Mu)
            {
                if (stopped)
                {
                    return;
                }
                stopped = true;
                endMs = Dump.ElapsedMs;
                endAlloc = GC.GetTotalAllocatedBytes(false);
            }
            Done.Set();
        }

        private static void Loop()
        {
            try
            {
                double next = FirstMs;
                while (true)
                {
                    double wait = next - Dump.ElapsedMs;
                    if (wait > 0 && Done.Wait((int)Math.Min(int.MaxValue, Math.Ceiling(wait))))
                    {
                        return;
                    }
                    if (Done.IsSet)
                    {
                        return;
                    }
                    double began;
                    var notes = new List<string>();
                    Sample s;
                    double end;
                    // A heap dump request holds the gate: no collection of ours runs while the runtime
                    // freezes the heap for the dump (a dump taken during a collection cannot be read). The
                    // sample holds it only around each collection, not while it waits for the finalizers.
                    if (Done.IsSet)
                    {
                        return;
                    }
                    began = Dump.ElapsedMs;
                    Values.ForcedGc(() => Done.IsSet, GcGate);
                    s = Read(notes);
                    end = Dump.ElapsedMs;
                    s.EndMs = end;
                    s.Alloc = GC.GetTotalAllocatedBytes(false);
                    double total;
                    lock (Mu)
                    {
                        if (stopped)
                        {
                            return;
                        }
                        spent += end - began;
                        total = spent;
                        Notes.AddRange(notes);
                        Samples.Add(s);
                    }
                    next = end * Ratio;
                    double floor = total / Budget;
                    if (floor > next)
                    {
                        next = floor;
                    }
                }
            }
            catch (Exception)
            {
                // The sampler never throws into the workload; the samples taken so far stand.
            }
        }

        private static Sample Read(ICollection<string> notes)
        {
            var s = new Sample { Live = GC.GetTotalMemory(false) };
            try
            {
                GCMemoryInfo info = GC.GetGCMemoryInfo(GCKind.Any);
                s.Heap = info.HeapSizeBytes;
                GCGenerationInfo[] gens = info.GenerationInfo.ToArray();
                if (gens.Length > 2)
                {
                    s.Gen2 = gens[2].SizeAfterBytes;
                }
                if (gens.Length > 3)
                {
                    s.Loh = gens[3].SizeAfterBytes;
                }
            }
            catch (Exception e)
            {
                notes.Add("dotnet in-run sample: could not read GC memory info: " + e.GetType().Name + ": " + e.Message);
            }
            return s;
        }

        /// <summary>
        /// The floor envelope of one metric at time <paramref name="t"/>: each reading is replaced by
        /// the lowest reading at or after it (a transient high is ignored and the curve never falls),
        /// and the envelope is read at t by linear interpolation between the samples around it.
        /// Before the first sample it is the first reading. After the last sample it continues the
        /// slope of the envelope over its last four points, or the slope of the whole envelope when
        /// that is lower (never below zero), when t is at most four times the last sample's time;
        /// otherwise it stays at the last reading. <paramref name="how"/> says which:
        /// interpolated, extrapolated or last.
        /// </summary>
        internal static double EnvelopeAt(IReadOnlyList<double> ts, IReadOnlyList<double> ys, double t, out string how)
        {
            int n = ts.Count;
            var env = new double[n];
            double low = ys[n - 1];
            for (int i = n - 1; i >= 0; i--)
            {
                if (ys[i] < low)
                {
                    low = ys[i];
                }
                env[i] = low;
            }
            how = "interpolated";
            if (t <= ts[0])
            {
                return env[0];
            }
            for (int i = 1; i < n; i++)
            {
                if (t <= ts[i])
                {
                    double f = (t - ts[i - 1]) / (ts[i] - ts[i - 1]);
                    return env[i - 1] + f * (env[i] - env[i - 1]);
                }
            }
            int from = Math.Max(0, n - 4);
            how = "last";
            if (n - 1 == from || ts[n - 1] <= 0 || t > 4 * ts[n - 1] || ts[n - 1] == ts[from])
            {
                return env[n - 1];
            }
            double slope = (env[n - 1] - env[from]) / (ts[n - 1] - ts[from]);
            if (ts[n - 1] > ts[0])
            {
                // The last envelope point is a raw reading, so the slope of the last points alone follows one
                // tooth of a heap that rises and falls; the slope of the whole envelope is the limit.
                double whole = (env[n - 1] - env[0]) / (ts[n - 1] - ts[0]);
                if (whole < slope)
                {
                    slope = whole;
                }
            }
            if (slope < 0)
            {
                slope = 0;
            }
            how = "extrapolated";
            return env[n - 1] + slope * (t - ts[n - 1]);
        }


        /// <summary>
        /// The time when Main had allocated half of the bytes it allocated in all (from the start-up hook's stamp to the stop of
        /// the sampler), found on the samples' (time, bytes) pairs by linear interpolation; -1 when the stamp, the end bytes or a
        /// rising pair is missing. Caller holds Mu.
        /// </summary>
        private static double HalfOfMain(double end)
        {
            if (Capture.MainStartMs < 0 || Capture.MainStartBytes < 0 || !stopped || endAlloc <= Capture.MainStartBytes)
            {
                return -1;
            }
            double target = Capture.MainStartBytes + 0.5 * (endAlloc - Capture.MainStartBytes);
            double pt = Capture.MainStartMs;
            double pb = Capture.MainStartBytes;
            var pts = new List<(double T, double B)>();
            foreach (Sample s in Samples)
            {
                pts.Add((s.EndMs, s.Alloc));
            }
            pts.Add((end, endAlloc));
            foreach ((double t, double b) in pts)
            {
                if (t <= pt || b < pb)
                {
                    continue;
                }
                if (b >= target)
                {
                    return b > pb ? pt + (t - pt) * (target - pb) / (b - pb) : t;
                }
                pt = t;
                pb = b;
            }
            return -1;
        }

        /// <summary>
        /// The reading of the exit record, or null when no sample ended before the exit path started
        /// (the reason goes to <paramref name="limitations"/>).
        /// </summary>
        internal static InRunReading? Reading(ICollection<string> limitations)
        {
            lock (Mu)
            {
                foreach (string n in Notes)
                {
                    limitations.Add(n);
                }
                Notes.Clear();
                if (Samples.Count == 0)
                {
                    if (off)
                    {
                        limitations.Add("dotnet command mode: no in-run reading (the sampler was switched off with DLA_INRUN=off); the in-run columns have no value at this point");
                    }
                    else if (started)
                    {
                        limitations.Add("dotnet command mode: no in-run reading (the workload ended before the first sample finished, 2 ms); the in-run columns have no value at this point");
                    }
                    return null;
                }
                double end = stopped ? endMs : Dump.ElapsedMs;
                double at = At * end;
                int n2 = Samples.Count;
                var ts = new double[n2];
                var live = new double[n2];
                var heap = new double[n2];
                var gen2 = new double[n2];
                var loh = new double[n2];
                for (int i = 0; i < n2; i++)
                {
                    Sample s = Samples[i];
                    ts[i] = s.EndMs;
                    live[i] = s.Live;
                    heap[i] = s.Heap;
                    gen2[i] = s.Gen2;
                    loh[i] = s.Loh;
                }
                var r = new InRunReading { EndMs = end, ReadingMs = at, SpentMs = spent, Samples = n2 };
                r.HalfMs = HalfOfMain(end);
                r.Values["dotnet.heap_used"] = EnvelopeAt(ts, live, at, out string how);
                r.Values["dotnet.heap_size"] = EnvelopeAt(ts, heap, at, out _);
                r.Values["dotnet.gen2_size"] = EnvelopeAt(ts, gen2, at, out _);
                r.Values["dotnet.loh_size"] = EnvelopeAt(ts, loh, at, out _);
                r.How = how;
                foreach (double t in ts)
                {
                    if (t >= Window * end)
                    {
                        r.WindowSamples++;
                    }
                }
                int keep = Math.Min(n2, 48);
                r.SampleMs = new double[keep];
                r.SampleLive = new double[keep];
                Array.Copy(ts, n2 - keep, r.SampleMs, 0, keep);
                Array.Copy(live, n2 - keep, r.SampleLive, 0, keep);
                r.LastSampleMs = ts[n2 - 1];
                string atText = at.ToString("F0", CultureInfo.InvariantCulture);
                string endText = end.ToString("F0", CultureInfo.InvariantCulture);
                string lastText = ts[n2 - 1].ToString("F0", CultureInfo.InvariantCulture);
                if (how == "extrapolated")
                {
                    limitations.Add("dotnet command mode: no sample ended after " + atText + " ms of a " + endText + " ms run (the last ended at " + lastText + " ms, " + n2 + " samples; the time budget of the sampler allows few collections of a heap this size): the in-run reading continues the floor of the last samples to that time");
                }
                else if (how == "last")
                {
                    limitations.Add("dotnet command mode: no sample ended near " + atText + " ms of a " + endText + " ms run (the last ended at " + lastText + " ms, " + n2 + " samples): the in-run reading is the last one and understates the state at that time");
                }
                limitations.Add("dotnet.*.in_run: the floor (the lowest reading at or after each sample) of the after-collection readings taken while the workload ran, read at three quarters of the run time, a lower bound of the live heap while it ran; the base dotnet.* columns are read after Main returned");
                return r;
            }
        }
    }
}
