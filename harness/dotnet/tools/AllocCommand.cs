using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using Microsoft.Diagnostics.Symbols;
using Microsoft.Diagnostics.Tracing;
using Microsoft.Diagnostics.Tracing.Etlx;
using Microsoft.Diagnostics.Tracing.Parsers.Clr;

namespace DlaDotnetTools
{
    /// <summary>`alloc`: reads an EventPipe trace and writes allocation sites as an AllocProfile
    /// (bytes allocated per stack, never bytes still live).</summary>
    public static class AllocCommand
    {
        public const int DefaultTop = 50;
        public const int MaxSkippedSystemFrames = 12;
        public const int MaxFrames = 24;

        private sealed class Acc
        {
            public string Kind = "";
            public List<Frame> Frames = new();
            public long Bytes;
        }

        public static byte[] Run(Options o)
        {
            int top = o.GetInt("--top", DefaultTop, 1);
            string path = o.File;
            if (!File.Exists(path))
            {
                throw new FileNotFoundException("trace not found: " + path);
            }
            string? pdbDir = o.Get("--pdb-dir");
            if (pdbDir != null && !Directory.Exists(pdbDir))
            {
                throw new DirectoryNotFoundException("the --pdb-dir directory does not exist: " + pdbDir);
            }

            string etlx = Path.Combine(Path.GetTempPath(), "dla-" + Guid.NewGuid().ToString("N") + ".etlx");
            try
            {
                TraceLog.CreateFromEventPipeDataFile(path, etlx);
                using var log = new TraceLog(etlx);
                SymbolReader? reader = null;
                if (pdbDir != null)
                {
                    reader = new SymbolReader(TextWriter.Null, pdbDir) { Options = SymbolReaderOptions.CacheOnly };
                }

                var ticks = new List<(string Type, long Bytes, TraceCallStack? Stack)>();
                var samples = new List<(string Type, long Bytes, TraceCallStack? Stack)>();
                foreach (TraceEvent ev in log.Events)
                {
                    if (ev is GCAllocationTickTraceData t)
                    {
                        ticks.Add((t.TypeName, t.AllocationAmount64, ev.CallStack()));
                    }
                    else if (ev.EventName == "AllocationSampling")
                    {
                        string tn = Convert.ToString(ev.PayloadByName("TypeName"), System.Globalization.CultureInfo.InvariantCulture) ?? "";
                        long size = Convert.ToInt64(ev.PayloadByName("ObjectSize") ?? 0L, System.Globalization.CultureInfo.InvariantCulture);
                        samples.Add((tn, size, ev.CallStack()));
                    }
                }
                bool usedSamples = samples.Count > 0;
                var events = usedSamples ? samples : ticks;

                var groups = new Dictionary<string, Acc>(StringComparer.Ordinal);
                foreach (var e in events)
                {
                    string kind = TypeNames.Normalize(string.IsNullOrEmpty(e.Type) ? "<unknown>" : e.Type);
                    List<Frame> frames = FramesOf(e.Stack, log, reader);
                    string key = kind + "|" + string.Join(">", frames.Select(f => f.Function + ":" + f.Line));
                    if (!groups.TryGetValue(key, out Acc? a))
                    {
                        a = new Acc { Kind = kind, Frames = frames };
                        groups[key] = a;
                    }
                    a.Bytes += e.Bytes;
                }

                var profile = new AllocProfile
                {
                    TimestampMs = new DateTimeOffset(File.GetLastWriteTimeUtc(path)).ToUnixTimeMilliseconds(),
                    Groups = groups.Values
                        .OrderByDescending(a => a.Bytes)
                        .ThenBy(a => a.Kind, StringComparer.Ordinal)
                        .ThenBy(a => a.Frames.Count > 0 ? a.Frames[0].Function : "", StringComparer.Ordinal)
                        .Take(top)
                        .Select(a => new AllocGroup { Frames = a.Frames, TotalBytes = a.Bytes, Kind = a.Kind })
                        .ToList(),
                };
                if (usedSamples)
                {
                    profile.Limitations.Add("allocation sampling events (.NET 10 and newer): sampled objects with their size; most small allocations are not sampled");
                }
                else
                {
                    profile.Limitations.Add("allocation tick events only (about one per 100 KB allocated): bytes are the tick amounts, and small allocation sites may be absent");
                }
                profile.Limitations.Add("inlined methods do not appear as frames; at most " + MaxSkippedSystemFrames + " leading System.* frames are skipped");
                profile.Limitations.Add(reader == null
                    ? "no --pdb-dir: frames carry the function name only, without file and line"
                    : "file and line come from portable PDBs found in --pdb-dir; frames without a PDB carry the function only");
                profile.Limitations.Add("the profile records bytes allocated, not bytes still live");
                return Json.Write(profile);
            }
            finally
            {
                try
                {
                    File.Delete(etlx);
                }
                catch (IOException)
                {
                    // a leftover temp file is harmless
                }
            }
        }

        private static List<Frame> FramesOf(TraceCallStack? stack, TraceLog log, SymbolReader? reader)
        {
            var frames = new List<Frame>();
            int skipped = 0;
            bool leading = true;
            for (TraceCallStack? f = stack; f != null && frames.Count < MaxFrames; f = f.Caller)
            {
                TraceCodeAddress ca = f.CodeAddress;
                string method = ca.FullMethodName;
                if (string.IsNullOrEmpty(method))
                {
                    continue;
                }
                string function = FunctionOf(method);
                if (leading && function.StartsWith("System.", StringComparison.Ordinal) && skipped < MaxSkippedSystemFrames)
                {
                    skipped++;
                    continue;
                }
                leading = false;
                var fr = new Frame { Function = function, Module = ca.ModuleFile?.Name };
                if (reader != null)
                {
                    try
                    {
                        SourceLocation? sl = log.CodeAddresses.GetSourceLine(reader, ca.CodeAddressIndex);
                        if (sl != null)
                        {
                            fr.File = sl.SourceFile.BuildTimeFilePath;
                            fr.Line = sl.LineNumber;
                        }
                    }
                    catch (Exception)
                    {
                        // no symbol for this frame
                    }
                }
                frames.Add(fr);
            }
            return frames;
        }

        /// <summary>`Ns.Type.Method(class System.String[])` gives `Ns.Type.Method`; generic arity is dropped.</summary>
        public static string FunctionOf(string fullMethodName)
        {
            string s = fullMethodName;
            int paren = s.IndexOf('(');
            if (paren > 0)
            {
                s = s.Substring(0, paren);
            }
            return TypeNames.Normalize(s.Trim());
        }
    }
}
