using System.Collections.Generic;
using System.Text;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace DlaDotnetTools
{
    /// <summary>The JSON writer: snake_case names, no nulls, UTF-8 without a byte order mark.</summary>
    public static class Json
    {
        private static readonly JsonSerializerOptions Opts = new JsonSerializerOptions
        {
            PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
            DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
            WriteIndented = false,
        };

        public static byte[] Write<T>(T value)
        {
            byte[] body = JsonSerializer.SerializeToUtf8Bytes(value, Opts);
            var all = new byte[body.Length + 1];
            body.CopyTo(all, 0);
            all[body.Length] = (byte)'\n';
            return all;
        }
    }

    // Output of `heap`: the shape of dla_parsers::hprof::summary::HeapSummary.

    public sealed class HeaderInfo
    {
        public string Version { get; set; } = "dotnet-clrmd";
        public int IdSize { get; set; } = 8;
        public long TimestampMs { get; set; }
        /// <summary>How the dump was taken: "in-run:&lt;ms&gt;" (requested while Main ran, at that time on the agent's
        /// clock), "exit" (the agent's exit capture) or "attach" (a running process). Absent when the caller said
        /// nothing.</summary>
        public string? Taken { get; set; }
    }

    public sealed class Counts
    {
        public long Objects { get; set; }
        public long Classes { get; set; }
        public long Instances { get; set; }
        public long ObjectArrays { get; set; }
        public long PrimitiveArrays { get; set; }
        public long Strings { get; set; }
        public long Frames { get; set; }
        public long Edges { get; set; }
        public long GcRoots { get; set; }
        public long Reachable { get; set; }
        public long Unreachable { get; set; }
    }

    public sealed class ClassStat
    {
        public string Class { get; set; } = "";
        public long Count { get; set; }
        public long Shallow { get; set; }
    }

    public sealed class Accumulation
    {
        public string Class { get; set; } = "";
        public long Children { get; set; }
    }

    public sealed class Holder
    {
        public string Key { get; set; } = "";
        public string Kind { get; set; } = "";
        public string OwnerClass { get; set; } = "";
        public string? Field { get; set; }
        public string? RawOwnerClass { get; set; }
        public long Retained { get; set; }
        public long DominatedCount { get; set; }
        public List<string> Path { get; set; } = new();
        public Accumulation? Accumulation { get; set; }
        public List<string>? Context { get; set; }
    }

    /// <summary>A field that keeps a set of objects alive although no project static dominates them (the shape of
    /// dla_parsers::hprof::summary::ViaHolder).</summary>
    public sealed class ViaHolder
    {
        public string Key { get; set; } = "";
        public string Kind { get; set; } = "";
        public string OwnerClass { get; set; } = "";
        public string? RawOwnerClass { get; set; }
        public string Field { get; set; } = "";
        public string Dominator { get; set; } = "";
        public long Retained { get; set; }
        public long DominatedCount { get; set; }
        public Accumulation Accumulation { get; set; } = new();
        public List<string> Path { get; set; } = new();
    }

    /// <summary>Whether the stack of every managed thread could be walked in the dump. A walk that fails leaves the
    /// locals of that thread out of the roots, so a holder that only a local holds would be missing.</summary>
    public sealed class StackWalkInfo
    {
        public bool Complete { get; set; } = true;
        public int Threads { get; set; }
        public long StackRoots { get; set; }
        public List<string> Incomplete { get; set; } = new();
        /// <summary>Roots that the conservative scan of threads added (see <see cref="Scanned"/>).</summary>
        public long ConservativeRoots { get; set; }
        /// <summary>The threads whose precise walk could not be trusted and whose stack was scanned conservatively.</summary>
        public List<ScannedThread> Scanned { get; set; } = new();
    }

    public sealed class Stats
    {
        public long FileBytes { get; set; }
        public bool Gzip { get; set; }
        public int DominatorPasses { get; set; } = 1;
        public bool CompressedOops { get; set; }
        public long InflateMs { get; set; }
        public long Pass1Ms { get; set; }
        public long Pass2Ms { get; set; }
        public long DominatorsMs { get; set; }
        public long? PeakRssKib { get; set; }
    }

    public sealed class HeapSummary
    {
        public HeaderInfo Header { get; set; } = new();
        public Counts Counts { get; set; } = new();
        public SortedDictionary<string, long> GcRootsByKind { get; set; } = new(System.StringComparer.Ordinal);
        public List<ClassStat> TopClasses { get; set; } = new();
        public List<Holder> Holders { get; set; } = new();
        public List<ViaHolder>? ViaHolders { get; set; }
        public StackWalkInfo? StackWalk { get; set; }
        public List<string> Notes { get; set; } = new();
        public bool Truncated { get; set; }
        public List<string> Warnings { get; set; } = new();
        public Stats Stats { get; set; } = new();
    }

    // Output of `alloc`: the shape of dla_parsers::model::AllocProfile.

    public sealed class Frame
    {
        public string Function { get; set; } = "";
        public string? File { get; set; }
        public int? Line { get; set; }
        public string? Module { get; set; }
    }

    public sealed class AllocGroup
    {
        public List<Frame> Frames { get; set; } = new();
        public long LiveBytes { get; set; }
        public long LiveBlocks { get; set; }
        public long? TotalBytes { get; set; }
        public List<string> RootPath { get; set; } = new();
        public string? Kind { get; set; }
    }

    public sealed class AllocProfile
    {
        public string Source { get; set; } = "dotnet-eventpipe";
        public long? TimestampMs { get; set; }
        public bool Sampled { get; set; } = true;
        public List<AllocGroup> Groups { get; set; } = new();
        public List<string> Limitations { get; set; } = new();
    }
}
