using System;
using System.Buffers;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Encodings.Web;
using System.Text.Json;
using System.Threading;

namespace DlaAgent
{
    /// <summary>Reads the environment the way every agent of the harness does.</summary>
    internal static class Env
    {
        internal static string? Get(string name)
        {
            string? v = Environment.GetEnvironmentVariable(name);
            return string.IsNullOrWhiteSpace(v) ? null : v.Trim();
        }

        internal static long Long(string name, long fallback)
        {
            string? v = Get(name);
            return v != null && long.TryParse(v, out long n) ? n : fallback;
        }
    }

    /// <summary>One file a capture wrote, or why it did not.</summary>
    internal sealed class CaptureNote
    {
        internal string Kind = "";
        internal string? File;
        internal string? Role;
        internal long? Bytes;
        internal long? DumpBytes;
        internal long Ms;
        internal string? Error;
        /// <summary>Heap capture: bytes allocated when the dump froze the process.</summary>
        internal long? AllocFrozen;
        /// <summary>Heap capture: bytes allocated before Main started.</summary>
        internal long? AllocStart;
        /// <summary>Heap capture: bytes the calibration run allocated (DLA_CAPTURE_CAL_ALLOC).</summary>
        internal long? AllocCal;
        /// <summary>Heap capture: the in-run dump was requested while Main ran but frozen after Main returned (an exit dump).</summary>
        internal bool AfterMain;
        /// <summary>Heap capture: when the in-run dump froze the process (ms on the agent's clock, the start of the pause the freeze witness saw).</summary>
        internal double? FrozeAtMs;
        /// <summary>Heap capture: when the dump was requested (ms on the agent's clock), stamped before any DLA_TEST_FREEZE_DELAY_MS.</summary>
        internal double? RequestedMs;
        /// <summary>Heap capture: bytes allocated when Main started, the start-up hook's last statement (the base of the share targets).</summary>
        internal long? MainStartBytes;
        /// <summary>Heap capture: ms when Main started (the same stamp).</summary>
        internal double? MainStartMs;
        /// <summary>Heap capture: DLA_CAPTURE_DUMP_SCALE, the factor m of a dump-only process (n = m * n of the point).</summary>
        internal long? DumpScale;
        /// <summary>Heap capture: the process was run only for this dump (DLA_CAPTURE_STOP_AFTER_DUMP).</summary>
        internal bool DumpOnly;
        /// <summary>Heap capture: the bytes of Main the dump's share is taken of (DLA_CAPTURE_CAL_MAIN_ALLOC).</summary>
        internal long? CalMainBytes;
    }

    /// <summary>One probe reading.</summary>
    internal sealed class ProbeResult
    {
        internal string Id = "";
        internal string? Name;
        internal string? Path;
        internal long? Size;
        internal string? Error;
    }

    /// <summary>
    /// The record writer: one JSON line per record, appended to DLA_HARNESS_OUT. A write never
    /// throws into the measured program.
    /// </summary>
    internal static class Dump
    {
        private static readonly object Gate = new object();
        private static readonly Stopwatch Clock = Stopwatch.StartNew();
        private static readonly List<string> Pending = new List<string>();
        private static readonly HashSet<string> Said = new HashSet<string>();
        private static string? path;
        private static int checkpoints;
        private static bool exitWritten;
        private static bool runtimeNoted;

        /// <summary>Milliseconds since the agent started (the clock of t_ms).</summary>
        internal static double ElapsedMs
        {
            get { return Clock.Elapsed.TotalMilliseconds; }
        }

        /// <summary>The number of checkpoint records written so far.</summary>
        internal static int Checkpoints
        {
            get { lock (Gate) { return checkpoints; } }
        }

        /// <summary>Opens the output named by DLA_HARNESS_OUT; false when it is not set.</summary>
        internal static bool Init()
        {
            string? p = Env.Get("DLA_HARNESS_OUT");
            if (p == null)
            {
                return false;
            }
            try
            {
                string? dir = System.IO.Path.GetDirectoryName(System.IO.Path.GetFullPath(p));
                if (!string.IsNullOrEmpty(dir))
                {
                    Directory.CreateDirectory(dir);
                }
            }
            catch (Exception)
            {
                // The append below reports the failure to stderr.
            }
            path = p;
            return true;
        }

        /// <summary>Adds a limitation text; it goes into the next record, once.</summary>
        internal static void Limit(string text)
        {
            lock (Gate)
            {
                if (Said.Add(text))
                {
                    Pending.Add(text);
                }
            }
        }

        /// <summary>The refusal record of an entry-assembly mismatch: one exit record, nothing else.</summary>
        internal static void Refuse(string text)
        {
            lock (Gate)
            {
                if (exitWritten || path == null)
                {
                    return;
                }
                exitWritten = true;
                var buf = new ArrayBufferWriter<byte>();
                using (var w = Writer(buf))
                {
                    w.WriteStartObject();
                    Head(w, "exit", null);
                    w.WriteStartArray("limitations");
                    w.WriteStringValue(text);
                    w.WriteEndArray();
                    w.WriteEndObject();
                }
                Append(buf);
            }
        }

        /// <summary>A checkpoint record: forced collection, all readings, probes, captures.</summary>
        internal static void Checkpoint(long x, bool last)
        {
            lock (Gate)
            {
                if (path == null || exitWritten)
                {
                    return;
                }
                checkpoints++;
                WriteLocked("checkpoint", x, true, last, checkpoints);
            }
        }

        /// <summary>
        /// The exit record. A driver that wrote checkpoints needs none, so nothing is written
        /// then. <paramref name="x"/> is DLA_ITER in command mode.
        /// </summary>
        internal static void Exit(long? x, bool forceGc)
        {
            lock (Gate)
            {
                if (path == null || exitWritten || checkpoints > 0)
                {
                    return;
                }
                exitWritten = true;
                WriteLocked("exit", x, forceGc, true, 1);
            }
        }

        /// <summary>A light record: no forced collection, no probes, no captures.</summary>
        internal static void Tick()
        {
            if (!Monitor.TryEnter(Gate))
            {
                return;
            }
            try
            {
                if (path == null || exitWritten)
                {
                    return;
                }
                WriteLocked("tick", null, false, false, 0);
            }
            finally
            {
                Monitor.Exit(Gate);
            }
        }

        private static void WriteLocked(string phase, long? x, bool forceGc, bool last, int seq)
        {
            var limits = new List<string>();
            if (!runtimeNoted)
            {
                runtimeNoted = true;
                limits.Add("dotnet runtime that ran: " + RuntimeInformation.FrameworkDescription);
            }
            SortedDictionary<string, long>? pre = null;
            string step = phase + " record " + seq;
            if (phase != "tick")
            {
                Phase.Mark(step + ": forced collection and readings");
            }
            if (forceGc)
            {
                pre = Values.ReadPre();
                try
                {
                    Values.ForcedGc();
                }
                catch (Exception e)
                {
                    limits.Add("forced collection failed: " + e.GetType().Name + ": " + e.Message);
                    forceGc = false;
                }
            }
            SortedDictionary<string, long> values = Values.Read(limits);
            Purge? purge = null;
            List<ProbeResult>? probes = null;
            CoverageSnapshot? cover = null;
            List<CaptureNote>? captures = null;
            InRunReading? inRun = phase == "exit" ? Sampler.Reading(limits) : null;
            if (phase != "tick")
            {
                if (last)
                {
                    purge = Values.RunPurge(Env.Get("DLA_PURGE"), limits);
                }
                Phase.Mark(step + ": probes");
                probes = Probe.ReadAll(limits);
                Phase.Mark(step + ": coverage");
                cover = Cover.Snapshot(seq, last, limits);
                Phase.Mark(step + ": captures");
                captures = Capture.Take(seq, phase == "checkpoint", last, limits);
            }
            limits.InsertRange(0, DrainPending());

            var buf = new ArrayBufferWriter<byte>();
            using (var w = Writer(buf))
            {
                w.WriteStartObject();
                Head(w, phase, x);
                w.WriteBoolean("gc_forced", forceGc);
                if (phase == "exit" && Capture.MainStartMs >= 0)
                {
                    // The start-up hook's last statement, stamped in every command-mode run (a calibration run too):
                    // the base the share targets of a capture run and the shares of a dump are counted from.
                    w.WriteNumber("main_start_ms", Math.Round(Capture.MainStartMs, 1));
                    w.WriteNumber("main_start_bytes", Capture.MainStartBytes);
                }
                WriteMap(w, "values", values);
                if (pre != null)
                {
                    WriteMap(w, "values_pre_gc", pre);
                }
                if (inRun != null)
                {
                    w.WriteStartObject("values_in_run");
                    foreach (KeyValuePair<string, double> kv in inRun.Values)
                    {
                        w.WriteNumber(kv.Key, kv.Value);
                    }
                    w.WriteEndObject();
                    w.WriteStartObject("in_run");
                    w.WriteNumber("samples", inRun.Samples);
                    w.WriteNumber("window_samples", inRun.WindowSamples);
                    w.WriteNumber("reading_ms", inRun.ReadingMs);
                    w.WriteNumber("end_ms", inRun.EndMs);
                    if (inRun.HalfMs >= 0) { w.WriteNumber("half_ms", Math.Round(inRun.HalfMs, 1)); }
                    w.WriteNumber("spent_ms", inRun.SpentMs);
                    w.WriteString("statistic", "floor-at-three-quarters");
                    w.WriteString("how", inRun.How);
                    w.WriteNumber("last_sample_ms", inRun.LastSampleMs);
                    w.WriteStartArray("sample_ms");
                    foreach (double d in inRun.SampleMs)
                    {
                        w.WriteNumberValue(d);
                    }
                    w.WriteEndArray();
                    w.WriteStartArray("sample_live");
                    foreach (double d in inRun.SampleLive)
                    {
                        w.WriteNumberValue(d);
                    }
                    w.WriteEndArray();
                    w.WriteEndObject();
                }
                if (purge != null)
                {
                    w.WriteStartObject("purge");
                    w.WriteString("kind", purge.Kind);
                    WriteMap(w, "before", purge.Before);
                    WriteMap(w, "after", purge.After);
                    w.WriteEndObject();
                }
                if (probes != null && probes.Count > 0)
                {
                    w.WriteStartArray("probes");
                    foreach (ProbeResult p in probes)
                    {
                        w.WriteStartObject();
                        w.WriteString("id", p.Id);
                        if (p.Name != null) { w.WriteString("name", p.Name); }
                        if (p.Path != null) { w.WriteString("path", p.Path); }
                        if (p.Size != null) { w.WriteNumber("size", p.Size.Value); }
                        if (p.Error != null) { w.WriteString("error", p.Error); }
                        w.WriteEndObject();
                    }
                    w.WriteEndArray();
                }
                if (cover != null)
                {
                    w.WriteStartObject("coverage");
                    w.WriteString("kind", "functions");
                    w.WriteStartArray("items");
                    foreach (string item in cover.Items)
                    {
                        w.WriteStringValue(item);
                    }
                    w.WriteEndArray();
                    w.WriteNumber("project", cover.Types);
                    w.WriteEndObject();
                }
                if (captures != null && captures.Count > 0)
                {
                    w.WriteStartArray("captures");
                    foreach (CaptureNote c in captures)
                    {
                        w.WriteStartObject();
                        w.WriteString("kind", c.Kind);
                        if (c.File != null) { w.WriteString("file", c.File); }
                        if (c.Role != null) { w.WriteString("role", c.Role); }
                        if (c.Bytes != null) { w.WriteNumber("bytes", c.Bytes.Value); }
                        if (c.DumpBytes != null) { w.WriteNumber("dump_bytes", c.DumpBytes.Value); }
                        w.WriteNumber("ms", c.Ms);
                        if (c.AllocFrozen != null) { w.WriteNumber("alloc_frozen", c.AllocFrozen.Value); }
                        if (c.AllocStart != null) { w.WriteNumber("alloc_start", c.AllocStart.Value); }
                        if (c.AllocCal != null) { w.WriteNumber("alloc_cal", c.AllocCal.Value); }
                        if (c.AfterMain) { w.WriteBoolean("after_main", true); }
                        if (c.FrozeAtMs != null) { w.WriteNumber("froze_at_ms", Math.Round(c.FrozeAtMs.Value, 1)); }
                        if (c.RequestedMs != null) { w.WriteNumber("requested_ms", Math.Round(c.RequestedMs.Value, 1)); }
                        if (c.MainStartBytes != null) { w.WriteNumber("main_start_bytes", c.MainStartBytes.Value); }
                        if (c.MainStartMs != null) { w.WriteNumber("main_start_ms", Math.Round(c.MainStartMs.Value, 1)); }
                        if (c.CalMainBytes != null) { w.WriteNumber("cal_main_bytes", c.CalMainBytes.Value); }
                        if (c.DumpScale != null) { w.WriteNumber("dump_scale", c.DumpScale.Value); }
                        if (c.DumpOnly) { w.WriteBoolean("dump_only", true); }
                        if (c.Error != null) { w.WriteString("error", c.Error); }
                        w.WriteEndObject();
                    }
                    w.WriteEndArray();
                }
                if (limits.Count > 0)
                {
                    w.WriteStartArray("limitations");
                    foreach (string l in limits)
                    {
                        w.WriteStringValue(l);
                    }
                    w.WriteEndArray();
                }
                w.WriteEndObject();
            }
            Append(buf);
        }

        private static List<string> DrainPending()
        {
            var copy = new List<string>(Pending);
            Pending.Clear();
            return copy;
        }

        private static Utf8JsonWriter Writer(IBufferWriter<byte> buf)
        {
            return new Utf8JsonWriter(buf, new JsonWriterOptions
            {
                Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
                SkipValidation = true,
            });
        }

        private static void Head(Utf8JsonWriter w, string phase, long? x)
        {
            w.WriteNumber("dla_harness", 1);
            w.WriteString("phase", phase);
            w.WriteNumber("pid", Environment.ProcessId);
            w.WriteStartArray("argv");
            foreach (string a in Environment.GetCommandLineArgs())
            {
                w.WriteStringValue(a);
            }
            w.WriteEndArray();
            w.WriteString("exe", Environment.ProcessPath ?? "");
            w.WriteString("runtime", "dotnet");
            if (x != null)
            {
                w.WriteNumber("x", x.Value);
            }
            w.WriteNumber("t_ms", Clock.ElapsedMilliseconds);
        }

        private static void WriteMap(Utf8JsonWriter w, string name, SortedDictionary<string, long> map)
        {
            w.WriteStartObject(name);
            foreach (KeyValuePair<string, long> kv in map)
            {
                w.WriteNumber(kv.Key, kv.Value);
            }
            w.WriteEndObject();
        }

        private static void Append(ArrayBufferWriter<byte> buf)
        {
            try
            {
                byte[] line = new byte[buf.WrittenCount + 1];
                buf.WrittenSpan.CopyTo(line);
                line[line.Length - 1] = (byte)'\n';
                using (var fs = new FileStream(path!, FileMode.Append, FileAccess.Write, FileShare.ReadWrite | FileShare.Delete))
                {
                    fs.Write(line, 0, line.Length);
                }
            }
            catch (Exception e)
            {
                Console.Error.WriteLine("DLA agent: could not write " + path + ": " + e.Message);
            }
        }
    }
}
