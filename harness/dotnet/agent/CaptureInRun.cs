using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Text.Json;
using System.Threading;

namespace DlaAgent
{
    /// <summary>
    /// In-run captures of command mode. A process that ends is captured after Main returned, and
    /// then the objects that locals of Main held are garbage (the runtime also closes its diagnostics
    /// port before the exit handlers run). So a background thread takes the heap dump and the gcdump
    /// while Main runs, and the exit record turns the newest files into the usual outputs.
    ///
    /// With DLA_CAPTURE_AT_MS (dla sets it to half of the run time that a calibration run measured)
    /// the thread takes ONE heap dump at that time of the agent clock, so every point of a series is
    /// frozen at the same share of its own run. With DLA_CAPTURE_AT_ALLOC as well (half of the bytes the
    /// calibration run allocated) the time only readies the connection to the runtime, and the dump is
    /// requested when the process has allocated that many bytes: a run that is slower or faster than its
    /// calibration run is then frozen at the same share of its work. The dump is requested from the runtime itself over
    /// its diagnostics endpoint (DiagIpc), which needs no tool process and starts no start-up of a
    /// .NET tool (0.2 to 0.5 s with dotnet-dump); only when that fails, dotnet-dump collect is used.
    /// A histogram, if asked for, is taken right after the dump.
    ///
    /// Without DLA_CAPTURE_AT_MS (the schedule of the Go sampler for slow work): the first capture at
    /// 100 ms; after a round that ended at t with total capture time spent, the next one at
    /// max(2 * t, spent / 0.25), with dotnet-dump and dotnet-gcdump as a driver run does. A capture
    /// takes about one to two seconds for a small heap (dotnet-dump collect, measured on runtime 10:
    /// 0.9 s for a 20 MB heap), so a run of a few seconds gets one or two.
    ///
    /// Kept: the newest two heap dumps (the stack walk of the newest may be incomplete, then the one
    /// before it is read) and the newest gcdump. The exit path waits for a capture in progress for a
    /// bounded time (ExitGraceMs in all, kill included), then drops it and ends its tool.
    /// </summary>
    internal static partial class Capture
    {
        internal const double FirstCaptureMs = 100.0;
        internal const double CaptureGrowth = 2.0;
        internal const double CaptureBudget = 0.25;
        /// <summary>How long before the asked time the agent opens its connection to the runtime.</summary>
        internal const double PreconnectLeadMs = 150.0;

        /// <summary>The whole time the exit path spends on a capture already running: waiting, then ending it.</summary>
        internal const long ExitGraceMs = 5000;

        /// <summary>The share of the exit time that is spent ending a capture that did not finish (the rest is waiting).</summary>
        internal const long ExitKillMs = 1000;

        private static bool inDraining;
        private const int KeepDumps = 2;

        private sealed class HeldDump
        {
            internal string Path = "";
            internal double Ms;
            /// <summary>When the freeze began (the start of the pause the witness saw), -1 when it was not seen.</summary>
            internal double FrozeAtMs = -1;
            internal long Bytes;
            internal string Via = "";
            internal double WrittenMs;
            /// <summary>Bytes the process had allocated when the request went out.</summary>
            internal long AllocAtRequest;
            /// <summary>Bytes the process had allocated when the dump froze it (-1 when the freeze was not seen).</summary>
            internal long AllocFrozen = -1;
            /// <summary>How long the agent's clock stood still for the freeze, and when it began (ms into the run).</summary>
            internal double GapMs;
            internal double GapAt;
            /// <summary>True when bytes were allocated across the pause; Across is how many.</summary>
            internal bool Moved;
            internal long Across;
            /// <summary>Why the freeze was not seen (empty when it was).</summary>
            internal string FreezeWhy = "";
        }

        /// <summary>What a freeze witness saw: the pause of the agent's clock and the bytes allocated before it.</summary>
        private sealed class Freeze
        {
            internal double GapMs;
            internal double GapAt;
            /// <summary>True when bytes were allocated across the pause (it may have been a stall of the agent's thread).</summary>
            internal bool Moved;
            /// <summary>Bytes allocated across the pause.</summary>
            internal long Across;
            /// <summary>Bytes allocated just before the pause; -1 when the freeze was not seen.</summary>
            internal long Bytes = -1;
            /// <summary>Why the freeze was not seen (empty when it was).</summary>
            internal string Why = "";

            internal static Freeze NotSeen(string why)
            {
                return new Freeze { Why = why };
            }
        }

        /// <summary>One pause between two readings of the freeze witness: how long, when it began, the bytes read before and after it.</summary>
        internal readonly struct Gap
        {
            internal readonly double Ms;
            internal readonly double At;
            internal readonly long Before;
            internal readonly long After;

            internal Gap(double ms, double at, long before, long after)
            {
                Ms = ms;
                At = at;
                Before = before;
                After = after;
            }
        }

        /// <summary>The shortest pause taken for a freeze, in ms.</summary>
        internal const double MinFreezeGapMs = 30;

        /// <summary>The bytes that may be allocated across a freeze, besides a share of the rate outside it (a thread's allocation context counts when it is handed out).</summary>
        internal const long FreezeSlackBytes = 16384;

        /// <summary>
        /// Picks the freeze among the pauses a witness saw. It prefers the longest pause of at least 30 ms with no
        /// allocation progress across it: a real freeze stops every thread, so the bytes do not move across it (at most
        /// 16 KB and a quarter of what the rate outside it would add). When none is like that it takes the longest pause
        /// of at least 30 ms anyway and sets <paramref name="moved"/>: when the process resumes, the other threads can
        /// run before the witness reads again, so a real freeze can show bytes across it. The pause lies inside the dump
        /// request, so a wrong pick is off by at most the bytes allocated during the request. Returns the index in
        /// <paramref name="gaps"/>, or -1 (only when no pause reaches 30 ms) and the reason in <paramref name="why"/>.
        /// </summary>
        internal static int PickFreeze(ReadOnlySpan<Gap> gaps, double windowMs, long windowBytes, out bool moved, out string why)
        {
            int best = -1;
            int longestAny = -1;
            double largest = 0;
            for (int i = 0; i < gaps.Length; i++)
            {
                Gap g = gaps[i];
                if (g.Ms > largest)
                {
                    largest = g.Ms;
                }
                if (g.Ms < MinFreezeGapMs || g.Before < 0 || g.After < 0)
                {
                    continue;
                }
                long across = g.After - g.Before;
                double outside = windowMs - g.Ms;
                double rateOut = outside > 0 ? Math.Max(0, windowBytes - across) / outside : 0;
                double expected = rateOut * g.Ms;
                if (across <= FreezeSlackBytes + 0.25 * expected)
                {
                    if (best < 0 || g.Ms > gaps[best].Ms)
                    {
                        best = i;
                    }
                }
                if (longestAny < 0 || g.Ms > gaps[longestAny].Ms)
                {
                    longestAny = i;
                }
            }
            why = "";
            if (best >= 0)
            {
                moved = false;
                return best;
            }
            if (longestAny >= 0)
            {
                moved = true;
                return longestAny;
            }
            moved = false;
            why = "no pause of the agent's clock of " + Ms0(MinFreezeGapMs) + " ms or more while it was written (the largest was " + Ms0(largest) + " ms)";
            return -1;
        }

        /// <summary>
        /// Sees when the runtime froze the process for a dump. While a dump is written every thread of the
        /// process is suspended, this one too, so a long gap between two readings of the agent's clock across which
        /// no bytes were allocated is the freeze, and the bytes read just before the gap are the work done when
        /// the process froze (see PickFreeze). It spins (never sleeps or yields) so that a gap is only a suspension,
        /// not its own wait. It keeps the 8 longest gaps in a fixed array: no allocation in the loop.
        /// </summary>
        private sealed class FreezeWitness
        {
            private const double LimitMs = 10000;
            private const int StartWaitMs = 100;
            private const int JoinWaitMs = 2000;
            private const int Keep = 8;
            private readonly ManualResetEventSlim spinning = new ManualResetEventSlim(false);
            private readonly Gap[] gaps = new Gap[Keep];
            private int kept;
            private int smallest;
            private double firstMs;
            private long firstBytes;
            private double lastMs;
            private long lastBytes;
            private Thread? thread;
            private volatile bool stop;
            private bool limited;
            private string? failed;

            /// <summary>Starts the witness and waits (about 100 ms at most) until it spins. Never throws.</summary>
            internal static FreezeWitness? Begin()
            {
                try
                {
                    var w = new FreezeWitness();
                    var t = new Thread(w.Spin) { IsBackground = true, Name = "dla-freeze-witness" };
                    w.thread = t;
                    t.Start();
                    w.spinning.Wait(StartWaitMs);
                    return w;
                }
                catch (Exception)
                {
                    return null;
                }
            }

            private void Keeps(double ms, double at, long before, long after)
            {
                if (kept < Keep)
                {
                    gaps[kept++] = new Gap(ms, at, before, after);
                    if (kept == Keep)
                    {
                        FindSmallest();
                    }
                    return;
                }
                if (ms > gaps[smallest].Ms)
                {
                    gaps[smallest] = new Gap(ms, at, before, after);
                    FindSmallest();
                }
            }

            private void FindSmallest()
            {
                int s = 0;
                for (int i = 1; i < Keep; i++)
                {
                    if (gaps[i].Ms < gaps[s].Ms)
                    {
                        s = i;
                    }
                }
                smallest = s;
            }

            private void Spin()
            {
                try
                {
                    double prev = Dump.ElapsedMs;
                    long prevBytes = Allocated();
                    firstMs = prev;
                    firstBytes = prevBytes;
                    lastMs = prev;
                    lastBytes = prevBytes;
                    spinning.Set();
                    while (!stop)
                    {
                        Thread.SpinWait(50);
                        double now = Dump.ElapsedMs;
                        long bytes = Allocated();
                        if (kept < Keep || now - prev > gaps[smallest].Ms)
                        {
                            Keeps(now - prev, prev, prevBytes, bytes);
                        }
                        prev = now;
                        prevBytes = bytes;
                        lastMs = now;
                        lastBytes = bytes;
                        if (now - firstMs > LimitMs)
                        {
                            limited = true;
                            break;
                        }
                    }
                }
                catch (Exception e)
                {
                    // A witness that fails sees nothing; End says so.
                    failed = e.GetType().Name;
                }
            }

            /// <summary>
            /// Ends the witness: the freeze it picked (see PickFreeze) and the bytes before it, or why no freeze was seen (the
            /// witness did not stop, failed, gave up at its time limit, or no pause qualified). Never throws.
            /// </summary>
            internal Freeze End()
            {
                try
                {
                    stop = true;
                    if (thread != null && !thread.Join(JoinWaitMs))
                    {
                        return Freeze.NotSeen("the freeze witness did not stop within " + JoinWaitMs + " ms");
                    }
                    if (failed != null)
                    {
                        return Freeze.NotSeen("the freeze witness failed: " + failed);
                    }
                    double largest = 0;
                    for (int i = 0; i < kept; i++)
                    {
                        largest = Math.Max(largest, gaps[i].Ms);
                    }
                    if (limited)
                    {
                        // The request ran past the limit, so the freeze may have come after the witness
                        // stopped; a pause seen before is not taken for it.
                        return Freeze.NotSeen("the freeze witness stopped at its " + Ms0(LimitMs / 1000) + " s limit before the dump request returned, so the freeze may have come later; the largest pause of the agent's clock until then, " + Ms0(largest) + " ms, is not used");
                    }
                    int pick = PickFreeze(new ReadOnlySpan<Gap>(gaps, 0, kept), lastMs - firstMs, lastBytes - firstBytes, out bool moved, out string why);
                    if (pick < 0)
                    {
                        return Freeze.NotSeen(why);
                    }
                    Gap g = gaps[pick];
                    return new Freeze { GapMs = g.Ms, GapAt = g.At, Bytes = g.Before, Moved = moved, Across = g.After - g.Before };
                }
                catch (Exception e)
                {
                    return Freeze.NotSeen("the freeze witness failed: " + e.GetType().Name);
                }
            }
        }

        private static readonly object InMu = new object();
        private static readonly List<HeldDump> HeldDumps = new List<HeldDump>();
        private static readonly List<string> InRunNotes = new List<string>();
        private static readonly ManualResetEventSlim InDone = new ManualResetEventSlim(false);
        private static Thread? inThread;
        private static bool inStopped;
        private static string? heldGcdump;
        /// <summary>Why the newest in-run histogram round failed, for the exit record's histogram note.</summary>
        private static string? lastHistogramWhy;
        private static double heldGcdumpMs;
        private static int heapRounds;
        private static int histogramRounds;
        private static int heapFailures;
        private static int histogramFailures;
        private static double captureSpent;
        private static bool heapTried;
        private static bool histogramTried;

        /// <summary>The tool process of the capture in progress, so the exit path can end it.</summary>
        internal static volatile Process? Inflight;

        /// <summary>Milliseconds on the agent's clock when Main started (the start-up hook's last statement); -1 before the stamp.</summary>
        internal static double MainStartMs = -1;

        /// <summary>Bytes allocated when Main started (see <see cref="MainStartMs"/>); -1 before the stamp.</summary>
        internal static long MainStartBytes = -1;

        private static readonly ManualResetEventSlim MainStamped = new ManualResetEventSlim(false);

        /// <summary>
        /// Stamps the start of Main: the last statement of the start-up hook, run in every command-mode process (a calibration
        /// run, which captures nothing, too). The share targets of a capture run (DLA_CAPTURE_MAIN_ALLOC, DLA_CAPTURE_MAIN_MS) and
        /// the shares a dump is placed by are counted from it, so a run's own start-up (the ready wait, the warm-up of the
        /// request path) is not counted as Main's work.
        /// </summary>
        internal static void StampMain()
        {
            MainStartBytes = Allocated();
            MainStartMs = Dump.ElapsedMs;
            MainStamped.Set();
        }

        /// <summary>
        /// When the in-run heap dump is requested at the earliest, ms on the agent's clock: DLA_CAPTURE_AT_MS (an absolute time of
        /// the calibration run's clock; older harnesses), else DLA_CAPTURE_MAIN_MS after the start of Main. 0 when neither is set.
        /// </summary>
        private static long TargetMs()
        {
            long main = Env.Long("DLA_CAPTURE_MAIN_MS", 0);
            if (main > 0)
            {
                return MainStartMs >= 0 ? (long)Math.Ceiling(MainStartMs) + main : main;
            }
            return Env.Long("DLA_CAPTURE_AT_MS", 0);
        }

        /// <summary>The bytes the in-run heap dump waits for: DLA_CAPTURE_AT_ALLOC (absolute), else DLA_CAPTURE_MAIN_ALLOC on top of the bytes allocated when Main started. 0 when neither is set.</summary>
        private static long TargetBytes()
        {
            long main = Env.Long("DLA_CAPTURE_MAIN_ALLOC", 0);
            if (main > 0)
            {
                return MainStartBytes >= 0 ? MainStartBytes + main : main;
            }
            return Env.Long("DLA_CAPTURE_AT_ALLOC", 0);
        }

        private static bool HasTargetMs()
        {
            return Env.Long("DLA_CAPTURE_MAIN_MS", 0) > 0 || Env.Long("DLA_CAPTURE_AT_MS", 0) > 0;
        }

        /// <summary>Starts the capture thread when DLA_CAPTURE names heap or histogram (command mode).</summary>
        internal static void StartInRun()
        {
            if (!Enabled || Sampler.Disabled || (!Kinds.Contains("heap") && !Kinds.Contains("histogram")))
            {
                return;
            }
            ReadyRequest();
            var t = new Thread(InRunLoop)
            {
                IsBackground = true,
                Name = "dla-capture",
            };
            inThread = t;
            t.Start();
        }

        /// <summary>The entry point of the program as <c>Type.Method</c>, or null: the helper looks for its frame in a dump.</summary>
        internal static string? MainSpec;

        /// <summary>
        /// Compiles the methods of the request ahead. Measured on runtime 8: the first request goes out 2 to 3.5 ms after the
        /// bytes were reached when they are compiled on the first call (the big method of the request is the cost), and 0.2
        /// to 0.3 ms when they are compiled here.
        /// </summary>
        private static void PrepareRequestPath()
        {
            const System.Reflection.BindingFlags all = System.Reflection.BindingFlags.Static | System.Reflection.BindingFlags.NonPublic | System.Reflection.BindingFlags.Public;
            foreach (string name in new[] { "InRunHeap", "EnterGate", "QuietGc", "EndQuietGc" })
            {
                System.Runtime.CompilerServices.RuntimeHelpers.PrepareMethod(typeof(Capture).GetMethod(name, all)!.MethodHandle);
            }
            System.Runtime.CompilerServices.RuntimeHelpers.PrepareMethod(typeof(DiagIpc).GetMethod("WriteHeapDump", all)!.MethodHandle);
        }

        /// <summary>
        /// Does the first-time work of the dump request (compiling it, finding the socket, the disk check) before Main starts,
        /// on a thread of its own that the start-up hook waits for. A short run reaches the half-way point of its work
        /// within a few tens of milliseconds, before a request that is made ready in parallel with Main can go out; the
        /// dump is then frozen later than the work it was set for, and two points of a series can hold the same work.
        /// The wait is bounded: a request that cannot be made ready does not hold the program back.
        /// </summary>
        private static void ReadyRequest()
        {
            if (!HasTargetMs() || !Kinds.Contains("heap"))
            {
                return;
            }
            startBytes = Allocated();
            try
            {
                string d = Directory.CreateDirectory(Path.Combine(Env.Get("DLA_CAPTURE_DIR")!, Environment.ProcessId.ToString())).FullName;
                var ready = new Thread(() =>
                {
                    // An exception here would end the program on this thread before Main runs: whatever fails, the
                    // request makes itself ready later, as it did before.
                    try
                    {
                        DiagIpc.Warm();
                        DiskSkip(d, 0);
                        PrepareRequestPath();
                    }
                    catch (Exception)
                    {
                    }
                })
                {
                    IsBackground = true,
                    Name = "dla-capture-ready",
                };
                ready.Start();
                ready.Join(5000);
            }
            catch (Exception)
            {
                // The request makes itself ready later, as it did before.
            }
        }

        /// <summary>True from the moment the exit path began: no new capture round or step starts.</summary>
        internal static bool Draining
        {
            get { return InDone.IsSet; }
        }

        /// <summary>
        /// Ends the capture thread. A capture in progress may finish; the exit path spends at most
        /// DLA_CAPTURE_EXIT_GRACE_MS (default 5000) in all on it, waiting and then ending its tool
        /// or its request, and then goes on whether the thread has ended or not (it is a background thread).
        /// </summary>
        internal static void StopInRun()
        {
            lock (InMu)
            {
                if (inDraining)
                {
                    return;
                }
                inDraining = true;
            }
            // No new round starts.
            InDone.Set();
            Thread? t = inThread;
            if (t == null)
            {
                lock (InMu)
                {
                    inStopped = true;
                }
                return;
            }
            long total = Math.Max(0, Env.Long("DLA_CAPTURE_EXIT_GRACE_MS", ExitGraceMs));
            long kill = Math.Min(ExitKillMs, total / 2);
            Phase.Mark("exit: waiting for the in-run capture to end (at most " + total + " ms)");
            bool cancelled = false;
            bool ended = JoinBounded(t, total, kill, () =>
            {
                cancelled = true;
                Phase.Mark("exit: ending the in-run capture's tool or request");
                lock (InMu)
                {
                    inStopped = true;
                }
                try
                {
                    Process? p = Inflight;
                    if (p != null)
                    {
                        p.Kill(true);
                    }
                }
                catch (Exception)
                {
                    // The tool ended by itself.
                }
                DiagIpc.Abort();
            });
            lock (InMu)
            {
                inStopped = true;
                if (cancelled)
                {
                    InRunNotes.Add("dotnet in-run capture: still running " + (total - kill) + " ms after the exit began, " + (ended ? "its tool or request was ended" : "dropped without waiting longer"));
                }
            }
        }

        /// <summary>
        /// Waits for <paramref name="t"/> for <paramref name="totalMs"/> in all. The first
        /// <c>totalMs - killMs</c> is plain waiting; then <paramref name="cancel"/> is called every 100 ms
        /// until the time is used up. Returns whether the thread ended. Never takes longer than
        /// the total (plus the time of one call of <paramref name="cancel"/>).
        /// </summary>
        internal static bool JoinBounded(Thread t, long totalMs, long killMs, Action cancel)
        {
            var clock = Stopwatch.StartNew();
            long grace = Math.Max(0, totalMs - killMs);
            if (t.Join((int)Math.Min(int.MaxValue, grace)))
            {
                return true;
            }
            while (clock.ElapsedMilliseconds < totalMs)
            {
                try
                {
                    cancel();
                }
                catch (Exception)
                {
                    // A cancel that fails is tried again.
                }
                long left = totalMs - clock.ElapsedMilliseconds;
                if (left <= 0)
                {
                    break;
                }
                if (t.Join((int)Math.Min(100, left)))
                {
                    return true;
                }
            }
            return !t.IsAlive;
        }

        private static bool InStopped()
        {
            lock (InMu)
            {
                return inStopped;
            }
        }

        private static void InRunLoop()
        {
            try
            {
                string d = Directory.CreateDirectory(Path.Combine(Env.Get("DLA_CAPTURE_DIR")!, Environment.ProcessId.ToString())).FullName;
                // The targets count from the start of Main, which the start-up hook stamps as its last statement.
                MainStamped.Wait(10000);
                long at = TargetMs();
                long alloc = TargetBytes();
                if (at > 0)
                {
                    InRunAt(d, at, alloc);
                    return;
                }
                double next = FirstCaptureMs;
                while (true)
                {
                    double wait = next - Dump.ElapsedMs;
                    if (wait > 0 && InDone.Wait((int)Math.Min(int.MaxValue, Math.Ceiling(wait))))
                    {
                        return;
                    }
                    if (InDone.IsSet)
                    {
                        return;
                    }
                    double began = Dump.ElapsedMs;
                    if (Kinds.Contains("heap") && heapFailures < 2)
                    {
                        InRunHeap(d, false, 0, false);
                    }
                    // A round that ended after the exit path began starts nothing new.
                    if (Kinds.Contains("histogram") && histogramFailures < 2 && !Draining && !InStopped())
                    {
                        InRunHistogram(d);
                    }
                    double end = Dump.ElapsedMs;
                    captureSpent += end - began;
                    bool heapLive = Kinds.Contains("heap") && heapFailures < 2;
                    bool histogramLive = Kinds.Contains("histogram") && histogramFailures < 2;
                    if (Draining || InStopped() || (!heapLive && !histogramLive))
                    {
                        return;
                    }
                    next = Math.Max(CaptureGrowth * end, captureSpent / CaptureBudget);
                }
            }
            catch (Exception e)
            {
                lock (InMu)
                {
                    InRunNotes.Add("dotnet in-run capture stopped: " + e.GetType().Name + ": " + e.Message);
                }
            }
        }

        /// <summary>The one round at DLA_CAPTURE_AT_MS: the heap dump, then the histogram.</summary>
        private static void InRunAt(string d, long at, long alloc)
        {
            bool heapRound = Kinds.Contains("heap");
            if (heapRound)
            {
                // The runtime serves one diagnostics connection at a time, so the connection is opened
                // only in the last PreconnectLeadMs before the request: a tool of the user is held up
                // for no longer than that, not for the whole wait.
                double lead = at - PreconnectLeadMs - Dump.ElapsedMs;
                bool reached = false;
                if (alloc > 0)
                {
                    // The lead wait also watches the counter: a run that is faster than its calibration run
                    // may reach the bytes before the clock reaches the lead, and then it must not wait.
                    long seen = 0;
                    while (lead > 0 && !(reached = (seen = Allocated()) >= alloc))
                    {
                        if (Pause(BytesDueMs(seen, alloc), lead, MaxProjectedWaitMs))
                        {
                            return;
                        }
                        lead = at - PreconnectLeadMs - Dump.ElapsedMs;
                    }
                }
                else
                {
                    while ((lead = at - PreconnectLeadMs - Dump.ElapsedMs) > 0)
                    {
                        if (Pause(double.PositiveInfinity, lead))
                        {
                            return;
                        }
                    }
                }
                if (Draining)
                {
                    return;
                }
                if (!reached)
                {
                    DiagIpc.Preconnect(at - 2, () => InDone.IsSet || Draining);
                }
            }
            if (heapRound && !Draining)
            {
                // The disk check reads the heap size and the free space and takes a few milliseconds: it is made while the
                // run is still short of the bytes, not after they were reached. Nothing is held yet in the first round, so
                // it is the check the request itself would make.
                string? diskSkip = DiskSkip(d, 0);
                if (diskSkip != null)
                {
                    heapFailures++;
                    NoteInRun("heap", diskSkip);
                    heapRound = false;
                    DiagIpc.Abort();
                }
            }
            double askedAt = at;
            if (alloc > 0)
            {
                // The dump is timed by work done: it is requested as soon as the process has allocated the bytes a
                // calibration run of the same point allocated at the same share of its run, whatever the clock says.
                // A run that is slower than its calibration run holds the connection opened above longer than
                // PreconnectLeadMs; one that is faster may reach the bytes during the lead wait, and then no
                // connection is held ahead and the request connects by itself. The poll waits on a flag and reads
                // a counter: it allocates nothing, so it does not move the number it watches.
                long now;
                while ((now = Allocated()) < alloc)
                {
                    if (Pause(BytesDueMs(now, alloc), double.PositiveInfinity, MaxProjectedWaitMs) || Draining)
                    {
                        return;
                    }
                }
                // The collection gate is waited for from the time the bytes were reached, not from the clock time.
                bytesReachedMs = Dump.ElapsedMs;
                askedAt = Math.Max(at, bytesReachedMs);
            }
            else
            {
                // A timed wait can end a few milliseconds early (it is measured on the runtime's coarse tick count, 4 ms
                // steps on Linux) or well past the time asked for (see Pause); the request is made ready before Main and
                // goes out at once, so the time is waited for in steps and the last stretch is spun.
                while (Dump.ElapsedMs < at)
                {
                    if (Pause(at - Dump.ElapsedMs))
                    {
                        return;
                    }
                }
            }
            if (Draining)
            {
                return;
            }
            if (heapRound)
            {
                bool taken = InRunHeap(d, true, (long)Math.Ceiling(askedAt), true);
                if (StopAfterDump && taken)
                {
                    // A dump-only process: the dump is what it was started for. The exit goes through the normal path (the
                    // exit record, with the capture note of the dump, is still written) on a thread of its own, so this
                    // thread, which the exit path waits for, has ended by then.
                    var exit = new Thread(() => Environment.Exit(0)) { IsBackground = true, Name = "dla-capture-exit" };
                    exit.Start();
                    return;
                }
            }
            if (Kinds.Contains("histogram") && !Draining && !InStopped())
            {
                InRunHistogram(d);
            }
        }

        /// <summary>
        /// The bytes the process has allocated, as the runtime counts them without stopping anything: a thread's whole
        /// allocation context counts when the thread gets it, so the count runs ahead of the work by tens of KB. It is
        /// the count the target was taken from (dotnet.allocated_bytes of the calibration run). The exact count stops
        /// every managed thread to read their allocation contexts, so it is not read in a poll.
        /// </summary>
        private static long Allocated()
        {
            return GC.GetTotalAllocatedBytes(false);
        }

        // The poll's last reading, when it was taken, and the highest bytes per ms of its recent readings (see BytesDueMs).
        private static long pollBytes;
        private static double pollAt = -1;
        private static double pollPeak;
        private static double pollSpinUntil;

        // The half-life of the peak rate in ms. An app that allocates in steps (an array, then a sleep of 1 ms) shows 0, one
        // or two steps in a reading of 1 to 2 ms; a projection on the last reading alone once waited 6 ms for a target due
        // in 2, and the request went out 28% past a target of 300 KB on a Linux CI machine.
        private const double PeakHalfLifeMs = 10;

        // The most a timed wait of this process has run past the time it asked for, in ms (at most MaxOverrunMs). A wait
        // of 1 ms lasts up to 15 ms on Windows and 5 to 20 ms on the macOS CI machines, so that is where it starts there.
        private static double waitOverrun = OperatingSystem.IsWindows() ? 16 : OperatingSystem.IsMacOS() ? 20 : 1;
        private const double MaxOverrunMs = 250;

        // The longest timed wait asked for on a projection of the bytes. A projection is a guess: the rate of the first
        // ms of a run is often a small part of its rate later, and a wait of half the projected time once lasted past
        // the end of a 3 s run, so no dump was taken in the run.
        private const double MaxProjectedWaitMs = 10;

        // The last stretch before something due is spun at least this long, whatever the overruns seen: a busy machine
        // makes a timed wait of 3 ms last 5, and an app that allocates 16 KB per ms is then 10% past a target of 300 KB.
        private const double SpinWithinMs = 8;

        // The ms into the run when the process had allocated the DLA_CAPTURE_AT_ALLOC bytes (-1 when it did not).
        private static double bytesReachedMs = -1;
        // The bytes the process had allocated when the start-up hook made the request ready (-1 when it did not): the
        // runtime's own start-up allocates them, 55 KB on Linux and 650 KB on Windows (measured), and a target below
        // them is reached before Main starts.
        private static long startBytes = -1;

        /// <summary>
        /// Writes the bytes the process had allocated when its heap dump froze it (when known), the bytes at the
        /// start of the run (when known) and the bytes of the calibration run (DLA_CAPTURE_CAL_ALLOC, when set)
        /// into the note of a heap capture. A reader places the dump by them.
        /// </summary>
        private static void Stamp(CaptureNote note, long frozen)
        {
            if (frozen >= 0)
            {
                note.AllocFrozen = frozen;
            }
            if (startBytes >= 0)
            {
                note.AllocStart = startBytes;
            }
            long cal = Env.Long("DLA_CAPTURE_CAL_ALLOC", 0);
            if (cal > 0)
            {
                note.AllocCal = cal;
            }
            if (MainStartBytes >= 0)
            {
                note.MainStartBytes = MainStartBytes;
                note.MainStartMs = MainStartMs;
            }
            long calMain = Env.Long("DLA_CAPTURE_CAL_MAIN_ALLOC", 0);
            if (calMain > 0)
            {
                note.CalMainBytes = calMain;
            }
            long scale = Env.Long("DLA_CAPTURE_DUMP_SCALE", 0);
            if (scale > 0)
            {
                note.DumpScale = scale;
            }
            note.DumpOnly = StopAfterDump;
        }

        /// <summary>DLA_CAPTURE_STOP_AFTER_DUMP: the process was started only for its in-run heap dump and ends once it is taken. Never set on a measured process.</summary>
        internal static bool StopAfterDump
        {
            get { return Env.Long("DLA_CAPTURE_STOP_AFTER_DUMP", 0) > 0; }
        }

        /// <summary>
        /// The ms until the process reaches <paramref name="target"/> bytes at the peak rate of its recent readings: the
        /// highest rate of a reading, halved every PeakHalfLifeMs (infinity while it allocates nothing). A rate too high
        /// only makes the poll wake more often; one too low makes it wait past the target. The first 2 ms of a poll are
        /// spun to measure the rate: a fast run can be a few ms from the target when the request is ready.
        /// </summary>
        private static double BytesDueMs(long seen, long target)
        {
            double now = Dump.ElapsedMs;
            if (pollAt < 0)
            {
                pollAt = now;
                pollBytes = seen;
                pollSpinUntil = now + 2;
            }
            else if (now - pollAt >= 1)
            {
                double span = now - pollAt;
                pollPeak = Math.Max((seen - pollBytes) / span, pollPeak * Math.Pow(0.5, span / PeakHalfLifeMs));
                pollAt = now;
                pollBytes = seen;
            }
            if (now < pollSpinUntil)
            {
                return 0;
            }
            return pollPeak > 0 ? (target - seen) / pollPeak : double.PositiveInfinity;
        }

        /// <summary>
        /// One pause of a wait for something due in <paramref name="dueMs"/> (infinity when not known), that is to end no
        /// later than <paramref name="limitMs"/> from now. Within SpinWithinMs or two overruns of a timed wait of the due
        /// time, whichever is longer, it spins: it neither waits nor yields, because a yield can give the processor away
        /// for a whole time slice. Before that
        /// it is a timed wait of at most half the time left, because a timed wait can run well past the time it asked for:
        /// on macOS one of 1 ms lasted 5 to 20 ms and one of 450 ms ended 130 ms late, and the request went out with the
        /// work done 60 to 100% past the point it was set for. No timed wait is longer than <paramref name="maxAskMs"/>.
        /// Returns true when the exit began.
        /// </summary>
        private static bool Pause(double dueMs, double limitMs = double.PositiveInfinity, double maxAskMs = double.PositiveInfinity)
        {
            if (dueMs <= Math.Max(SpinWithinMs, 2 * waitOverrun + 1))
            {
                Thread.SpinWait(32);
                return InDone.IsSet;
            }
            double left = Math.Min(dueMs, limitMs);
            int ask = double.IsInfinity(left) ? 1 : (int)Math.Max(1, Math.Min(Math.Min(left / 2, maxAskMs), int.MaxValue));
            double start = Dump.ElapsedMs;
            if (InDone.Wait(ask))
            {
                return true;
            }
            double over = Dump.ElapsedMs - start - ask;
            if (over > waitOverrun)
            {
                waitOverrun = Math.Min(over, MaxOverrunMs);
            }
            return false;
        }

        private static bool InRunHeap(string d, bool viaRuntime, long askedAtMs, bool diskChecked)
        {
            string dump = Path.Combine(d, "dotnet-1.inrun" + heapRounds + ".dmp.tmp");
            heapTried = true;
            try
            {
                long held = 0;
                lock (InMu)
                {
                    foreach (HeldDump h in HeldDumps)
                    {
                        held += h.Bytes;
                    }
                }
                string? skip = diskChecked ? null : DiskSkip(d, held);
                if (skip != null)
                {
                    heapFailures++;
                    NoteInRun("heap", skip);
                    return false;
                }
                // The time of the request is the time the heap is frozen at (the runtime freezes it a few
                // milliseconds after it got the request; a tool needs 0.2 to 0.5 s of its own start-up first).
                double requested = Dump.ElapsedMs;
                long allocAtRequest = Allocated();
                string via = "";
                bool written = false;
                Freeze? froze = null;
                if (viaRuntime)
                {
                    string? why;
                    // No collection of ours runs during the request, and the runtime is asked not to start
                    // one: a dump frozen in the middle of a collection cannot be walked. A sample holds the
                    // gate only around a collection, so the wait is short; it is bounded all the same: when
                    // the gate is not free by GateWaitMs after the asked time, or the exit began, the request
                    // is sent without it (a request that is late costs more than a dump that may be unreadable).
                    bool gate = EnterGate(askedAtMs + GateWaitMs);
                    if (!gate && (Draining || InStopped()))
                    {
                        return false;
                    }
                    if (!gate)
                    {
                        lock (InMu)
                        {
                            InRunNotes.Add("dotnet in-run heap capture: the collection gate was still held " + GateWaitMs + " ms after the asked time, so the dump request was sent without it; a sample's collection may have run during the dump");
                        }
                    }
                    try
                    {
                        bool region = gate && QuietGc();
                        try
                        {
                            // The bytes are read when the request goes out, after the wait for the gate.
                            allocAtRequest = Allocated();
                            FreezeWitness? witness = FreezeWitness.Begin();
                            try
                            {
                                why = DiagIpc.WriteHeapDump(dump, out _, out requested);
                            }
                            finally
                            {
                                froze = witness != null ? witness.End() : Freeze.NotSeen("the freeze witness did not start");
                            }
                        }
                        finally
                        {
                            if (region)
                            {
                                EndQuietGc();
                            }
                        }
                    }
                    finally
                    {
                        if (gate)
                        {
                            Monitor.Exit(Sampler.GcGate);
                        }
                    }
                    if (InStopped())
                    {
                        TryDelete(dump);
                        return false;
                    }
                    if (why == null && File.Exists(dump))
                    {
                        written = true;
                        via = "the runtime's own diagnostics endpoint";
                    }
                    else
                    {
                        lock (InMu)
                        {
                            InRunNotes.Add("dotnet in-run heap capture: the runtime's own diagnostics endpoint did not write the dump (" + (why ?? "no file was written") + "); dotnet-dump collect is used instead");
                        }
                        TryDelete(dump);
                    }
                }
                if (!written)
                {
                    string tool = ToolPath("dotnet-dump");
                    if (ToolsDir() == null || !File.Exists(tool))
                    {
                        heapFailures = 2;
                        NoteInRun("heap", MissingHint + " (dotnet-dump not found in " + (ToolsDir() ?? "DLA_DOTNET_TOOLS unset") + ")");
                        return false;
                    }
                    requested = Dump.ElapsedMs;
                    froze = null;
                    FreezeWitness? tw = FreezeWitness.Begin();
                    Exec c;
                    try
                    {
                        c = Run(tool, new[] { "collect", "-p", Environment.ProcessId.ToString(), "--type", "Heap", "-o", dump }, null, true);
                    }
                    finally
                    {
                        froze = tw != null ? tw.End() : Freeze.NotSeen("the freeze witness did not start");
                    }
                    if (InStopped())
                    {
                        TryDelete(dump);
                        return false;
                    }
                    if (c.Code != 0 || !File.Exists(dump))
                    {
                        heapFailures++;
                        NoteInRun("heap", "dotnet-dump collect " + Describe(c));
                        TryDelete(dump);
                        return false;
                    }
                    via = "dotnet-dump collect (its start-up comes before the request: the heap is frozen later than the time stamped)";
                }
                heapFailures = 0;
                heapRounds++;
                var h2 = new HeldDump { Path = dump + ".keep", Ms = requested, WrittenMs = Dump.ElapsedMs, AllocAtRequest = allocAtRequest, Bytes = new FileInfo(dump).Length, Via = via };
                if (froze != null && froze.Bytes >= 0)
                {
                    h2.AllocFrozen = froze.Bytes;
                    h2.GapMs = froze.GapMs;
                    h2.GapAt = froze.GapAt;
                    h2.FrozeAtMs = froze.GapAt;
                    h2.Moved = froze.Moved;
                    h2.Across = froze.Across;
                }
                else
                {
                    h2.FreezeWhy = froze?.Why ?? "no freeze witness ran";
                }
                // The ".tmp" name marks a half file for dla; a finished dump is renamed.
                File.Move(dump, h2.Path, true);
                string? drop = null;
                lock (InMu)
                {
                    if (inStopped)
                    {
                        drop = h2.Path;
                    }
                    else
                    {
                        HeldDumps.Add(h2);
                        if (HeldDumps.Count > KeepDumps)
                        {
                            drop = HeldDumps[0].Path;
                            HeldDumps.RemoveAt(0);
                        }
                    }
                }
                if (drop != null)
                {
                    TryDelete(drop, true);
                }
                return true;
            }
            catch (Exception e)
            {
                heapFailures++;
                NoteInRun("heap", e.GetType().Name + ": " + e.Message);
                TryDelete(dump);
                return false;
            }
        }

        /// <summary>How long after the asked time the capture thread waits for the collection gate before it sends the request without it.</summary>
        internal const long GateWaitMs = 50;

        /// <summary>
        /// Takes the collection gate, waiting in short steps; gives up when the exit began or the agent clock
        /// passes <paramref name="giveUpAtMs"/>. Returns whether the gate is held.
        /// </summary>
        private static bool EnterGate(double giveUpAtMs)
        {
            while (true)
            {
                if (Monitor.TryEnter(Sampler.GcGate, 5))
                {
                    return true;
                }
                if (Draining || InStopped() || Dump.ElapsedMs >= giveUpAtMs)
                {
                    return false;
                }
            }
        }

        /// <summary>Bytes the workload may allocate during a dump request without a collection starting.</summary>
        private const long QuietBytes = 4L * 1024 * 1024;

        /// <summary>Asks the runtime not to start a collection until <see cref="EndQuietGc"/>; false when it cannot.</summary>
        private static bool QuietGc()
        {
            try
            {
                return GC.TryStartNoGCRegion(QuietBytes, true);
            }
            catch (Exception)
            {
                return false;
            }
        }

        private static void EndQuietGc()
        {
            try
            {
                if (System.Runtime.GCSettings.LatencyMode == System.Runtime.GCLatencyMode.NoGCRegion)
                {
                    GC.EndNoGCRegion();
                }
            }
            catch (Exception)
            {
                // The region ended by itself (the workload allocated more than the budget).
            }
        }

        private static bool InRunHistogram(string d)
        {
            string gcdump = Path.Combine(d, "dotnet-1.inrun" + histogramRounds + ".tmp.gcdump");
            histogramTried = true;
            try
            {
                string tool = ToolPath("dotnet-gcdump");
                if (ToolsDir() == null || !File.Exists(tool))
                {
                    histogramFailures = 2;
                    NoteInRun("histogram", MissingHint + " (dotnet-gcdump not found in " + (ToolsDir() ?? "DLA_DOTNET_TOOLS unset") + ")");
                    return false;
                }
                // A live listener on the runtime provider makes the dump print UNKNOWN type names.
                Cover.Suspend();
                Exec r;
                try
                {
                    r = Run(tool, new[] { "collect", "-p", Environment.ProcessId.ToString(), "-o", gcdump }, null, true);
                }
                finally
                {
                    Cover.Resume();
                }
                if (InStopped())
                {
                    TryDelete(gcdump);
                    return false;
                }
                if (r.Code != 0 || !File.Exists(gcdump))
                {
                    histogramFailures++;
                    NoteInRun("histogram", "dotnet-gcdump collect " + Describe(r));
                    TryDelete(gcdump);
                    return false;
                }
                histogramFailures = 0;
                histogramRounds++;
                string? old;
                lock (InMu)
                {
                    if (inStopped)
                    {
                        old = gcdump;
                    }
                    else
                    {
                        old = heldGcdump;
                        heldGcdump = gcdump;
                        heldGcdumpMs = Dump.ElapsedMs;
                    }
                }
                if (old != null)
                {
                    TryDelete(old);
                }
                return true;
            }
            catch (Exception e)
            {
                histogramFailures++;
                NoteInRun("histogram", e.GetType().Name + ": " + e.Message);
                TryDelete(gcdump);
                return false;
            }
        }

        private static void NoteInRun(string kind, string why)
        {
            lock (InMu)
            {
                InRunNotes.Add("dotnet in-run " + kind + " capture failed: " + why);
                if (kind == "histogram")
                {
                    lastHistogramWhy = why;
                }
            }
        }

        private static string Ms0(double ms)
        {
            return ms.ToString("F0", CultureInfo.InvariantCulture);
        }

        /// <summary>The heap capture of a command-mode exit record: the newest in-run dump, else the exit dump.</summary>
        private static CaptureNote HeapAtExit(string d, int seq, ICollection<string> limitations)
        {
            List<HeldDump> held;
            lock (InMu)
            {
                foreach (string n in InRunNotes)
                {
                    limitations.Add(n);
                }
                InRunNotes.Clear();
                held = new List<HeldDump>(HeldDumps);
                HeldDumps.Clear();
            }
            if (held.Count == 0)
            {
                limitations.Add("dotnet command mode: no in-run heap capture was taken (the process ended before the first one finished, or the capture failed); the heap capture is an exit capture and cannot see objects held by locals of Main");
                return Heap(d, seq, false);
            }
            limitations.Add("dotnet command mode: " + heapRounds + " in-run heap capture(s) taken, the newest " + held.Count + " kept");
            long atMs = TargetMs();
            HeldDump newest = held[held.Count - 1];
            limitations.Add("dotnet command mode: in-run heap dump requested at " + Ms0(newest.Ms) + " ms" + (atMs > 0 ? " (" + (Env.Long("DLA_CAPTURE_MAIN_MS", 0) > 0 ? "DLA_CAPTURE_MAIN_MS " + Env.Long("DLA_CAPTURE_MAIN_MS", 0) + " after Main started at " + Ms0(MainStartMs) + " ms" : "DLA_CAPTURE_AT_MS " + atMs) + ")" : "") + " through " + newest.Via + ", written by " + Ms0(newest.WrittenMs) + " ms");
            foreach (HeldDump k in held)
            {
                limitations.Add(k.AllocFrozen >= 0
                    ? "dotnet command mode: the in-run heap dump froze when the run had allocated " + k.AllocFrozen + " bytes (the agent's clock stood still for " + Ms0(k.GapMs) + " ms from " + Ms0(k.GapAt) + " ms" + (k.Moved ? "; " + k.Across + " bytes were allocated across that pause, so it may have been a stall of the agent's thread and not the freeze, which came in the same request" : "") + ")"
                    : "dotnet command mode: the freeze of the in-run heap dump was not seen (" + k.FreezeWhy + "); the dump series it belongs to is ordered by the points' n");
            }
            long atAlloc = TargetBytes();
            if (atAlloc > 0)
            {
                limitations.Add("dotnet command mode: the in-run heap dump was set for when the run had allocated " + atAlloc + " bytes (" + (Env.Long("DLA_CAPTURE_MAIN_ALLOC", 0) > 0 ? "DLA_CAPTURE_MAIN_ALLOC " + Env.Long("DLA_CAPTURE_MAIN_ALLOC", 0) + " on top of the " + MainStartBytes + " bytes allocated when Main started" : "DLA_CAPTURE_AT_ALLOC") + "); " + newest.AllocAtRequest +  " bytes allocated when it was requested" + (bytesReachedMs >= 0 ? ", the bytes reached at " + Ms0(bytesReachedMs) + " ms" : "") + (startBytes >= 0 ? ", " + startBytes + " bytes allocated before Main started" + (startBytes >= atAlloc ? " (the target was reached then)" : "") : ""));
            }
            string file = "dotnet-" + seq + ".heap.json";
            string helper = HelperDll();
            var sw = Stopwatch.StartNew();
            CaptureNote? chosen = null;
            string? chosenWhy = null;
            List<string> chosenScanned = new List<string>();
            try
            {
                if (!File.Exists(helper))
                {
                    return Failed("heap", file, sw, MissingHint + " (helper not found: " + helper + ")");
                }
                // Newest first. A dump whose stack walk completed with no thread read by the conservative scan is
                // used at once (rank 0); else the newest dump whose walk completed with the help of the scan
                // (rank 1); else the newest (rank 2). An older dump replaces the chosen one only for a lower rank.
                int chosenRank = int.MaxValue;
                for (int i = held.Count - 1; i >= 0 && chosenRank > 0; i--)
                {
                    HeldDump h = held[i];
                    string outTmp = Path.Combine(d, file + ".tmp" + i);
                    var helperArgs = new List<string> { helper, "heap", h.Path, "--taken", "in-run:" + Ms0(h.Ms) };
                    if (MainSpec != null)
                    {
                        helperArgs.Add("--main");
                        helperArgs.Add(MainSpec);
                    }
                    Exec r = Run("dotnet", helperArgs.ToArray(), outTmp);
                    if (r.Code != 0 || !File.Exists(outTmp) || new FileInfo(outTmp).Length == 0)
                    {
                        chosenWhy ??= "helper heap " + Describe(r);
                        TryDelete(outTmp);
                        continue;
                    }
                    bool complete = StackWalk(outTmp, out long roots, out string detail, out List<string> scanned);
                    int rank = !complete ? 2 : scanned.Count > 0 ? 1 : 0;
                    bool afterMain = TakenOf(outTmp) == "exit";
                    string note = "heap dump " + (afterMain ? "requested in the run at " + Ms0(h.Ms) + " ms but frozen after Main returned (an exit dump)" : "taken in the run at " + Ms0(h.Ms) + " ms") + ": stack walk " + (complete ? "complete" : "incomplete (" + detail + ")") + ", " + roots + " stack roots";
                    if (chosen != null && rank >= chosenRank)
                    {
                        TryDelete(outTmp);
                        continue;
                    }
                    string final = Path.Combine(d, file);
                    File.Move(outTmp, final, true);
                    chosen = new CaptureNote
                    {
                        Kind = "heap",
                        File = file,
                        Role = "heap graph with holders and retention paths (ClrMD), " + (afterMain ? "requested in the run at " + Ms0(h.Ms) + " ms but frozen after Main returned (an exit dump)" : "taken in the run at " + Ms0(h.Ms) + " ms"),
                        Bytes = new FileInfo(final).Length,
                        DumpBytes = h.Bytes,
                        Ms = sw.ElapsedMilliseconds,
                        RequestedMs = h.Ms,
                        FrozeAtMs = h.FrozeAtMs >= 0 ? h.FrozeAtMs : null,
                    };
                    Stamp(chosen, h.AllocFrozen);
                    chosen.AfterMain = afterMain;
                    chosenWhy = note;
                    chosenRank = rank;
                    chosenScanned = scanned;
                    if (rank == 2)
                    {
                        limitations.Add("dotnet command mode: the stack walk of the in-run dump at " + Ms0(h.Ms) + " ms was incomplete (" + detail + "); " + (i > 0 ? "the one before it is read too" : "no older dump is held") + ": the stack roots of Main may be missing from it");
                    }
                }
            }
            catch (Exception e)
            {
                chosen ??= Failed("heap", file, sw, e.GetType().Name + ": " + e.Message);
            }
            finally
            {
                foreach (HeldDump h in held)
                {
                    TryDelete(h.Path);
                }
            }
            if (chosen == null)
            {
                limitations.Add("dotnet command mode: the in-run heap dumps could not be read (" + chosenWhy + "); the heap capture is an exit capture and cannot see objects held by locals of Main");
                return Heap(d, seq, false);
            }
            if (chosenWhy != null && chosen.Error == null)
            {
                limitations.Add("dotnet command mode: " + chosenWhy);
            }
            foreach (string line in chosenScanned)
            {
                limitations.Add("dotnet command mode: " + line);
            }
            return chosen;
        }

        /// <summary>The <c>header.taken</c> record of a helper summary, or null.</summary>
        private static string? TakenOf(string summaryFile)
        {
            try
            {
                using (var fs = File.OpenRead(summaryFile))
                using (JsonDocument doc = JsonDocument.Parse(fs))
                {
                    if (doc.RootElement.TryGetProperty("header", out JsonElement h) && h.TryGetProperty("taken", out JsonElement t))
                    {
                        return t.GetString();
                    }
                }
            }
            catch (Exception)
            {
                // No record: nothing to say.
            }
            return null;
        }

        /// <summary>
        /// Whether the helper's summary says the stack walk of every managed thread completed, and the threads it read by a
        /// conservative scan of their stack, one line each (thread, leaf, roots added).
        /// </summary>
        internal static bool StackWalk(string summaryFile, out long stackRoots, out string detail, out List<string> scanned)
        {
            stackRoots = 0;
            detail = "";
            scanned = new List<string>();
            try
            {
                using (var fs = File.OpenRead(summaryFile))
                using (JsonDocument doc = JsonDocument.Parse(fs))
                {
                    if (!doc.RootElement.TryGetProperty("stack_walk", out JsonElement sw))
                    {
                        return true;
                    }
                    if (sw.TryGetProperty("stack_roots", out JsonElement r) && r.TryGetInt64(out long n))
                    {
                        stackRoots = n;
                    }
                    if (sw.TryGetProperty("scanned", out JsonElement sc) && sc.ValueKind == JsonValueKind.Array)
                    {
                        foreach (JsonElement t in sc.EnumerateArray())
                        {
                            string thread = t.TryGetProperty("thread", out JsonElement th) ? th.GetString() ?? "?" : "?";
                            string leaf = t.TryGetProperty("leaf", out JsonElement lf) ? lf.GetString() ?? "?" : "?";
                            long added = t.TryGetProperty("roots_added", out JsonElement ra) && ra.TryGetInt64(out long a) ? a : 0;
                            scanned.Add(thread + " was frozen in runtime code and read by a scan of its stack (leaf " + leaf + "): " + added + " root(s) added");
                        }
                    }
                    bool complete = !sw.TryGetProperty("complete", out JsonElement c) || c.ValueKind != JsonValueKind.False;
                    if (!complete && sw.TryGetProperty("incomplete", out JsonElement inc) && inc.ValueKind == JsonValueKind.Array)
                    {
                        var parts = new List<string>();
                        foreach (JsonElement e in inc.EnumerateArray())
                        {
                            parts.Add(e.GetString() ?? "");
                        }
                        detail = string.Join("; ", parts);
                    }
                    return complete;
                }
            }
            catch (Exception)
            {
                return true;
            }
        }

        /// <summary>The histogram of a command-mode exit record: the newest in-run gcdump, else the exit attempt.</summary>
        private static CaptureNote HistogramAtExit(string d, int seq, ICollection<string> limitations)
        {
            string? gcdump;
            double ms;
            lock (InMu)
            {
                foreach (string n in InRunNotes)
                {
                    if (!limitations.Contains(n))
                    {
                        limitations.Add(n);
                    }
                }
                InRunNotes.Clear();
                gcdump = heldGcdump;
                ms = heldGcdumpMs;
                heldGcdump = null;
            }
            if (gcdump == null)
            {
                // No exit attempt: dotnet-gcdump needs the runtime's diagnostics port, which the runtime closes
                // before the exit handlers run. On Linux the attempt failed within 150 ms (exit 255); on the
                // Windows CI machines it never wrote a file and once did not return, so the harness killed the
                // point at its 300 s limit with the exit record unwritten.
                string? why;
                lock (InMu)
                {
                    why = lastHistogramWhy;
                }
                string noFile = "dotnet-" + seq + ".types.txt";
                var none = Stopwatch.StartNew();
                limitations.Add("dotnet command mode: no in-run histogram capture was taken (" + (why != null ? "the capture failed" : "the process ended before the first one finished") + "), and none is taken at exit: the runtime has closed its diagnostics port by then");
                if (why != null)
                {
                    return Failed("histogram", noFile, none, "in the run: " + why);
                }
                if (ToolsDir() == null || !File.Exists(ToolPath("dotnet-gcdump")))
                {
                    return Failed("histogram", noFile, none, MissingHint + " (dotnet-gcdump not found in " + (ToolsDir() ?? "DLA_DOTNET_TOOLS unset") + ")");
                }
                return Failed("histogram", noFile, none, "no in-run histogram capture finished before the process ended, and the runtime closes its diagnostics port before the exit handlers run, so a command-mode process cannot be captured at its end; use a driver, the test loop or an attach window");
            }
            limitations.Add("dotnet command mode: " + histogramRounds + " in-run histogram capture(s) taken, the newest kept");
            string file = "dotnet-" + seq + ".types.txt";
            var sw = Stopwatch.StartNew();
            string outTmp = Path.Combine(d, file + ".tmp");
            try
            {
                string tool = ToolPath("dotnet-gcdump");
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
                    Role = "type histogram (dotnet-gcdump report), taken in the run at " + Ms0(ms) + " ms",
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
    }
}
