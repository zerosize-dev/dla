using System;
using System.IO;
using System.Linq;
using System.Text;
using System.Text.Json;
using DlaDotnetTools;
using Xunit;

namespace DlaDotnet.Tests
{
    public class HelperTests
    {
        private static (int Code, string Out, string Err) Run(params string[] args)
        {
            var stdout = new MemoryStream();
            var stderr = new StringWriter();
            int code = Program.Run(args, stdout, stderr);
            return (code, Encoding.UTF8.GetString(stdout.ToArray()), stderr.ToString());
        }

        [Theory]
        [InlineData(new string[0], "no command")]
        [InlineData(new[] { "frobnicate" }, "unknown command 'frobnicate'")]
        [InlineData(new[] { "heap" }, "needs a file")]
        [InlineData(new[] { "alloc" }, "needs a file")]
        [InlineData(new[] { "heap", "a.dmp", "b.dmp" }, "unexpected argument 'b.dmp'")]
        [InlineData(new[] { "heap", "a.dmp", "--bogus", "1" }, "unknown option --bogus")]
        [InlineData(new[] { "heap", "a.dmp", "--top" }, "option --top needs a value")]
        [InlineData(new[] { "heap", "a.dmp", "--main" }, "option --main needs a value")]
        [InlineData(new[] { "heap", "a.dmp", "--top", "x" }, "--top needs a whole number")]
        [InlineData(new[] { "heap", "a.dmp", "--max-objects", "0" }, "--max-objects needs a whole number of at least 1")]
        [InlineData(new[] { "alloc", "a.nettrace", "--dac", "x" }, "unknown option --dac")]
        public void Argument_errors_exit_2_with_empty_stdout(string[] args, string message)
        {
            var r = Run(args);
            Assert.Equal(2, r.Code);
            Assert.Equal("", r.Out);
            Assert.Contains(message, r.Err);
        }

        [Fact]
        public void Missing_files_exit_2_with_empty_stdout()
        {
            string missing = Path.Combine(Path.GetTempPath(), "dla-no-such-" + Guid.NewGuid().ToString("N"));
            var heap = Run("heap", missing);
            Assert.Equal(2, heap.Code);
            Assert.Equal("", heap.Out);
            Assert.Contains("dump not found", heap.Err);
            var alloc = Run("alloc", missing);
            Assert.Equal(2, alloc.Code);
            Assert.Equal("", alloc.Out);
            Assert.Contains("trace not found", alloc.Err);
        }

        [Fact]
        public void A_file_that_is_not_a_dump_exits_2_with_empty_stdout()
        {
            string junk = Path.Combine(Path.GetTempPath(), "dla-junk-" + Guid.NewGuid().ToString("N"));
            File.WriteAllText(junk, "this is not a dump");
            try
            {
                var heap = Run("heap", junk);
                Assert.Equal(2, heap.Code);
                Assert.Equal("", heap.Out);
                Assert.NotEqual("", heap.Err);
                var alloc = Run("alloc", junk);
                Assert.Equal(2, alloc.Code);
                Assert.Equal("", alloc.Out);
            }
            finally
            {
                File.Delete(junk);
            }
        }

        [Theory]
        [InlineData("/usr/lib/dotnet/shared/Microsoft.NETCore.App/8.0.34/libcoreclr.so", "/usr/lib/dotnet/shared/Microsoft.NETCore.App/8.0.34/libmscordaccore.so")]
        [InlineData("/usr/local/share/dotnet/shared/Microsoft.NETCore.App/10.0.1/libcoreclr.dylib", "/usr/local/share/dotnet/shared/Microsoft.NETCore.App/10.0.1/libmscordaccore.dylib")]
        [InlineData("C:\\Program Files\\dotnet\\shared\\Microsoft.NETCore.App\\8.0.34\\coreclr.dll", "C:\\Program Files\\dotnet\\shared\\Microsoft.NETCore.App\\8.0.34\\mscordaccore.dll")]
        [InlineData("C:/hostedtoolcache/dotnet/shared/Microsoft.NETCore.App/8.0.1/CORECLR.DLL", "C:/hostedtoolcache/dotnet/shared/Microsoft.NETCore.App/8.0.1/mscordaccore.dll")]
        [InlineData("libcoreclr.so", "libmscordaccore.so")]
        public void The_dac_path_is_next_to_the_runtime_module_of_the_dump(string module, string expected)
        {
            Assert.Equal(expected, DacPath.Derive(module));
        }

        [Fact]
        public void No_runtime_module_gives_no_dac_path()
        {
            Assert.Null(DacPath.Derive(null));
            Assert.Null(DacPath.Derive(""));
        }

        [Theory]
        [InlineData("Outer+Inner", "Outer.Inner")]
        [InlineData("System.Collections.Generic.List`1[[System.Int32]]", "System.Collections.Generic.List[[System.Int32]]")]
        [InlineData("System.Collections.Generic.Dictionary<System.Int32, Order>", "System.Collections.Generic.Dictionary<System.Int32,Order>")]
        [InlineData("System.Collections.Generic.Dictionary<System.Int32,Order>", "System.Collections.Generic.Dictionary<System.Int32,Order>")]
        [InlineData("Ns.Order[]", "Ns.Order[]")]
        [InlineData("Ns.Outer+Inner<System.String, Ns.Other+Deep>[]", "Ns.Outer.Inner<System.String,Ns.Other.Deep>[]")]
        [InlineData("Order [toy.dll]", "Order")]
        [InlineData("", "<unknown>")]
        public void Type_names_are_normalised(string raw, string expected)
        {
            Assert.Equal(expected, TypeNames.Normalize(raw));
        }

        [Theory]
        [InlineData("System.Collections.Generic.List<System.Byte[]>", "List")]
        [InlineData("Ns.Outer.Inner", "Inner")]
        [InlineData("Holder", "Holder")]
        public void Short_names_drop_namespace_and_arguments(string normalized, string expected)
        {
            Assert.Equal(expected, TypeNames.Short(normalized));
        }

        [Theory]
        [InlineData("Leaks.LeakOrder(int32)", "Leaks.LeakOrder")]
        [InlineData("Program.Main(class System.String[])", "Program.Main")]
        [InlineData("Ns.Box`1.Get(!0)", "Ns.Box.Get")]
        [InlineData("Leaks.add_OnTick", "Leaks.add_OnTick")]
        public void Allocation_frames_name_the_function_only(string full, string expected)
        {
            Assert.Equal(expected, AllocCommand.FunctionOf(full));
        }

        [Theory]
        [InlineData("exit")]
        [InlineData("attach")]
        [InlineData("in-run:0")]
        [InlineData("in-run:85")]
        public void The_taken_record_is_kept_as_given(string taken)
        {
            Assert.Equal(taken, HeapCommand.ParseTaken(taken));
            var summary = new HeapSummary();
            summary.Header.Taken = HeapCommand.ParseTaken(taken);
            using var doc = JsonDocument.Parse(Json.Write(summary));
            Assert.Equal(taken, doc.RootElement.GetProperty("header").GetProperty("taken").GetString());
        }

        [Theory]
        [InlineData("in-run:")]
        [InlineData("in-run:x")]
        [InlineData("in-run:-5")]
        [InlineData("sometimes")]
        public void A_taken_record_of_another_shape_is_a_usage_error(string taken)
        {
            Assert.Throws<UsageException>(() => HeapCommand.ParseTaken(taken));
        }

        [Fact]
        public void No_taken_record_writes_no_taken_field()
        {
            Assert.Null(HeapCommand.ParseTaken(null));
            using var doc = JsonDocument.Parse(Json.Write(new HeapSummary()));
            Assert.False(doc.RootElement.GetProperty("header").TryGetProperty("taken", out _));
        }

        [Fact]
        public void Heap_json_has_every_field_of_the_rust_struct()
        {
            var summary = new HeapSummary();
            summary.Holders.Add(new Holder { Key = "static:Holder.Items", Kind = "static", OwnerClass = "Holder", Field = "Items" });
            using var doc = JsonDocument.Parse(Json.Write(summary));
            var root = doc.RootElement;
            string[] top = { "header", "counts", "gc_roots_by_kind", "top_classes", "holders", "notes", "truncated", "warnings", "stats" };
            Assert.Equal(top.OrderBy(x => x), root.EnumerateObject().Select(p => p.Name).OrderBy(x => x));
            Assert.Equal(new[] { "id_size", "timestamp_ms", "version" }, root.GetProperty("header").EnumerateObject().Select(p => p.Name).OrderBy(x => x));
            Assert.Equal(
                new[] { "classes", "edges", "frames", "gc_roots", "instances", "object_arrays", "objects", "primitive_arrays", "reachable", "strings", "unreachable" },
                root.GetProperty("counts").EnumerateObject().Select(p => p.Name).OrderBy(x => x, StringComparer.Ordinal));
            var stats = root.GetProperty("stats").EnumerateObject().Select(p => p.Name).ToHashSet();
            foreach (string f in new[] { "file_bytes", "gzip", "dominator_passes", "compressed_oops", "inflate_ms", "pass1_ms", "pass2_ms", "dominators_ms" })
            {
                Assert.Contains(f, stats);
            }
            Assert.Equal("dotnet-clrmd", root.GetProperty("header").GetProperty("version").GetString());
            Assert.Equal(8, root.GetProperty("header").GetProperty("id_size").GetInt32());
            var holder = root.GetProperty("holders")[0];
            Assert.Equal("static:Holder.Items", holder.GetProperty("key").GetString());
            Assert.Equal("static", holder.GetProperty("kind").GetString());
            Assert.Equal("Items", holder.GetProperty("field").GetString());
            Assert.True(holder.TryGetProperty("path", out _));
            Assert.False(holder.TryGetProperty("raw_owner_class", out _));
        }

        [Fact]
        public void Alloc_json_is_an_alloc_profile_the_sniffer_knows()
        {
            var profile = new AllocProfile { TimestampMs = 5 };
            profile.Groups.Add(new AllocGroup
            {
                Kind = "System.Byte[]",
                TotalBytes = 100,
                Frames = { new Frame { Function = "Holder.Add", File = "Program.cs", Line = 20, Module = "holder" } },
            });
            string text = Encoding.UTF8.GetString(Json.Write(profile));
            Assert.StartsWith("{", text);
            Assert.Contains("\"groups\"", text);
            Assert.Contains("\"sampled\":true", text);
            using var doc = JsonDocument.Parse(text);
            Assert.Equal("dotnet-eventpipe", doc.RootElement.GetProperty("source").GetString());
            var g = doc.RootElement.GetProperty("groups")[0];
            Assert.Equal(0, g.GetProperty("live_bytes").GetInt64());
            Assert.Equal(0, g.GetProperty("live_blocks").GetInt64());
            Assert.Equal(100, g.GetProperty("total_bytes").GetInt64());
            Assert.Equal("System.Byte[]", g.GetProperty("kind").GetString());
            Assert.Equal(JsonValueKind.Array, g.GetProperty("root_path").ValueKind);
            Assert.Equal(20, g.GetProperty("frames")[0].GetProperty("line").GetInt32());
        }

        [Fact]
        public void Output_has_no_byte_order_mark()
        {
            byte[] b = Json.Write(new AllocProfile());
            Assert.Equal((byte)'{', b[0]);
        }

        [Fact]
        public void Dominators_of_a_small_graph()
        {
            // 0 -> 1, 0 -> 2, 1 -> 3, 2 -> 3, 3 -> 4, 5 is not reachable
            int[] start = { 0, 2, 3, 4, 5, 5, 5 };
            int[] targets = { 1, 2, 3, 3, 4 };
            int[] idom = Dominators.Compute(6, start, targets, 0, out int[] order);
            Assert.Equal(-1, idom[0]);
            Assert.Equal(0, idom[1]);
            Assert.Equal(0, idom[2]);
            Assert.Equal(0, idom[3]);
            Assert.Equal(3, idom[4]);
            Assert.Equal(-1, idom[5]);
            Assert.Equal(5, order.Length);
            Assert.Equal(0, order[0]);
        }

        [Fact]
        public void Dominators_with_a_cycle()
        {
            // 0 -> 1 -> 2 -> 1, 2 -> 3
            int[] start = { 0, 1, 2, 4, 4 };
            int[] targets = { 1, 2, 1, 3 };
            int[] idom = Dominators.Compute(4, start, targets, 0, out _);
            Assert.Equal(new[] { -1, 0, 1, 2 }, idom);
        }

        [Fact]
        public void Helper_tests_reference_the_sample_files_when_present()
        {
            string dir = Path.Combine(AppContext.BaseDirectory, "..", "..", "..", "samples");
            string heap = Path.Combine(dir, "heap.json");
            if (!File.Exists(heap))
            {
                return;
            }
            using var doc = JsonDocument.Parse(File.ReadAllText(heap));
            var holders = doc.RootElement.GetProperty("holders").EnumerateArray().Select(h => h.GetProperty("key").GetString()).ToList();
            Assert.Contains("static:Holder.Items", holders);
        }
    }
}
