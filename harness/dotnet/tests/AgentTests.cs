using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Runtime.CompilerServices;
using System.Text.Json;
using DlaAgent;
using Xunit;

namespace DlaDotnet.Tests
{
    /// <summary>A holder the probe tests read by its source name.</summary>
    public static class ProbeHolder
    {
        public static readonly List<int> Items = new List<int> { 1, 2, 3 };

        public static class Inner
        {
            public static readonly HashSet<string> Names = new HashSet<string> { "a", "b" };
        }
    }

    public class ValuesTests
    {
        [MethodImpl(MethodImplOptions.NoInlining)]
        private static WeakReference Allocate()
        {
            return new WeakReference(new byte[40 * 1024 * 1024]);
        }

        [Fact]
        public void A_forced_collection_frees_what_nothing_holds()
        {
            WeakReference weak = Allocate();
            long before = Values.HeapUsed();
            Values.ForcedGc();
            Assert.False(weak.IsAlive);
            Assert.True(Values.HeapUsed() < before - 30 * 1024 * 1024);
        }

        [Fact]
        public void Every_series_of_the_contract_is_read()
        {
            var limits = new List<string>();
            Values.ForcedGc();
            SortedDictionary<string, long> v = Values.Read(limits);
            string[] names =
            {
                "dotnet.heap_used", "dotnet.heap_size", "dotnet.heap_committed", "dotnet.heap_fragmented",
                "dotnet.gen0_size", "dotnet.gen1_size", "dotnet.gen2_size", "dotnet.loh_size", "dotnet.poh_size",
                "dotnet.gc_count", "dotnet.gc_gen2_count", "dotnet.threads", "dotnet.threadpool_threads",
                "dotnet.timers", "dotnet.assemblies", "dotnet.alc_count", "dotnet.finalizer_pending",
                "dotnet.allocated_bytes", "dotnet.jit_methods",
            };
            foreach (string n in names)
            {
                Assert.True(v.ContainsKey(n), n);
            }
            Assert.Empty(limits);
            Assert.True(v["dotnet.heap_used"] > 0);
            Assert.Equal(OperatingSystem.IsLinux(), v.ContainsKey("os.rss"));
            Assert.Equal(OperatingSystem.IsLinux(), Values.ReadPre().ContainsKey("os.rss"));
        }

        [Fact]
        public void A_live_timer_shows_in_the_timer_count()
        {
            var limits = new List<string>();
            long before = Values.Read(limits)["dotnet.timers"];
            using (var t = new System.Threading.Timer(_ => { }, null, 600000, 600000))
            {
                Assert.Equal(before + 1, Values.Read(limits)["dotnet.timers"]);
            }
        }

        [Fact]
        public void Purge_names_are_handled_or_named_in_a_limitation()
        {
            var limits = new List<string>();
            Assert.Null(Values.RunPurge(null, limits));
            Assert.Null(Values.RunPurge("none", limits));
            Assert.Empty(limits);

            Purge? gc = Values.RunPurge("gc", limits);
            Assert.NotNull(gc);
            Assert.Equal("gc", gc!.Kind);
            Assert.True(gc.Before.ContainsKey("dotnet.heap_used"));

            Assert.Null(Values.RunPurge("jemalloc", limits));
            Assert.Contains("purge jemalloc not supported for dotnet", limits);

            Purge? trim = Values.RunPurge("trim-native-heap", limits);
            if (OperatingSystem.IsLinux())
            {
                Assert.NotNull(trim);
            }
            else
            {
                Assert.Null(trim);
                Assert.Contains("purge trim-native-heap not supported for dotnet on " + Values.OsName(), limits);
            }
        }
    }

    public class CoverTests
    {
        [Theory]
        [InlineData("Shop.OrderCache", "Add", "Shop.OrderCache", "Add")]
        [InlineData("Shop.Worker+<RunAsync>d__2", "MoveNext", "Shop.Worker", "RunAsync")]
        [InlineData("Shop.Worker+<>c", "<RunAsync>b__0_0", "Shop.Worker", "RunAsync")]
        [InlineData("Shop.Worker+<>c__DisplayClass1_0", "<Run>b__0", "Shop.Worker", "Run")]
        [InlineData("Shop.Worker", "<Run>g__Local|3_0", "Shop.Worker", "Run")]
        [InlineData("Shop.Outer+Inner", "Go", "Shop.Outer.Inner", "Go")]
        [InlineData("Shop.Outer/Inner", "Go", "Shop.Outer.Inner", "Go")]
        [InlineData("Shop.Repo`1", "Get", "Shop.Repo", "Get")]
        [InlineData("Shop.Program", "<Main>$", "Shop.Program", "Main")]
        public void Jit_names_map_back_to_the_source_method(string rawType, string rawMethod, string type, string method)
        {
            Assert.True(Cover.Normalise(rawType, rawMethod, out string t, out string m));
            Assert.Equal(type, t);
            Assert.Equal(method, m);
        }

        [Fact]
        public void An_empty_type_name_is_dropped()
        {
            Assert.False(Cover.Normalise("", "Main", out _, out _));
        }
    }

    public class EntryFilterTests
    {
        [Theory]
        [InlineData("dotnet")]
        [InlineData("MSBuild")]
        [InlineData("VBCSCompiler")]
        [InlineData("testhost")]
        [InlineData("vstest.console")]
        [InlineData("dotnet-gcdump")]
        public void Tool_processes_are_skipped_without_a_record(string entry)
        {
            Assert.Equal("", Agent.Filter(entry, "Shop"));
        }

        [Fact]
        public void The_entry_assembly_must_match_the_wanted_name_ignoring_case()
        {
            Assert.Null(Agent.Filter("DlaDriver", "dladriver"));
            Assert.Equal(
                "DLA_ENTRY_ASSEMBLY Shop does not match entry assembly DlaDriver: nothing measured",
                Agent.Filter("DlaDriver", "Shop"));
            Assert.Contains("is not set", Agent.Filter("DlaDriver", null));
            Assert.Equal("", Agent.Filter(null, "Shop"));
        }
    }

    public static class ProbeCfg
    {
        public static string Name = "hello world";
        public static int N = 3;
        public static List<int> L = new List<int> { 1, 2 };
        public static object Bad = new Thrower();
        public static HashSet<int> H = new HashSet<int> { 1, 2, 3 };
    }

    public class Thrower
    {
        public int Count => throw new InvalidOperationException("boom");
    }

    public class FixPassTests
    {
        [Fact]
        public void Tool_processes_get_no_event_pipe_settings()
        {
            var psi = new System.Diagnostics.ProcessStartInfo("dotnet");
            psi.Environment["DOTNET_EnableEventPipe"] = "1";
            psi.Environment["DOTNET_EventPipeOutputPath"] = "/x/dotnet-{pid}.nettrace";
            psi.Environment["DOTNET_EventPipeConfig"] = "a:1:5";
            psi.Environment["DOTNET_EventPipeOutputStreaming"] = "1";
            psi.Environment["DOTNET_STARTUP_HOOKS"] = "/x/DlaAgent.dll";
            Capture.ToolEnvironment(psi);
            Assert.DoesNotContain(psi.Environment.Keys, k => k.StartsWith("DOTNET_EventPipe", StringComparison.OrdinalIgnoreCase));
            Assert.DoesNotContain("DOTNET_EnableEventPipe", psi.Environment.Keys);
            Assert.DoesNotContain("DOTNET_STARTUP_HOOKS", psi.Environment.Keys);
        }

        [Fact]
        public void A_small_heap_still_has_a_dump_estimate_with_a_fixed_base()
        {
            Assert.True(Capture.DumpEstimate(2L * 1024 * 1024) >= 200L * 1024 * 1024);
            Assert.True(Capture.DumpEstimate(1L << 30) >= (long)(4.0 * (1L << 30) * 1.2));
        }

        [Fact]
        public void A_class_probe_skips_strings_and_keeps_going_after_a_field_that_throws()
        {
            var spec = Probe.Parse("[{\"id\":\"P1\",\"kind\":\"dotnet-class\",\"type_name\":\"DlaDotnet.Tests.ProbeCfg\"}]");
            var rows = new List<ProbeResult>();
            Probe.ReadOne(spec[0], rows);
            Assert.DoesNotContain(rows, r => r.Name == "Name");
            Assert.Contains(rows, r => r.Name == "L" && r.Size == 2);
            Assert.Contains(rows, r => r.Name == "H" && r.Size == 3);
            Assert.Contains(rows, r => r.Name == "Bad" && r.Error != null);
        }

        [Fact]
        public void A_tool_looking_name_is_measured_when_it_is_the_wanted_entry()
        {
            Assert.Null(Agent.Filter("dotnet-drv", "dotnet-drv"));
            Assert.Null(Agent.Filter("dotnet-drv", "DOTNET-DRV"));
            Assert.Equal("", Agent.Filter("dotnet-drv", "Shop"));
            Assert.Equal("", Agent.Filter("testhost", "Shop"));
        }
    }

    public class CaptureScheduleTests
    {
        [Theory]
        [InlineData(1, 1, 8, 4, true)]
        [InlineData(2, 1, 8, 4, false)]
        [InlineData(9, 1, 8, 4, true)]
        [InlineData(4, 1, 8, 4, true)]
        [InlineData(5, 1, 8, 4, false)]
        [InlineData(6, 1, 8, 4, true)]
        [InlineData(3, 2, 2, 4, true)]
        [InlineData(10, 1, 8, 4, false)]
        public void Heap_dumps_follow_the_end_of_warm_up_the_last_round_and_even_steps(int seq, int warmup, int rounds, int dumps, bool expected)
        {
            Assert.Equal(expected, Capture.DumpHere(seq, warmup, rounds, dumps));
        }

        [Fact]
        public void Exactly_the_wanted_number_of_checkpoints_get_a_dump()
        {
            int n = Enumerable.Range(1, 12).Count(s => Capture.DumpHere(s, 2, 10, 4));
            Assert.Equal(4, n);
        }
    }

    public class ProbeTests
    {
        [Fact]
        public void A_probes_file_is_an_array_or_an_object_and_kinds_ignore_case_dash_and_underscore()
        {
            string array = "[{\"id\":\"P1\",\"target\":{\"kind\":\"dotnet-static\",\"type_name\":\"Shop.Cache\",\"field\":\"Items\"}}," +
                "{\"id\":\"P2\",\"target\":{\"kind\":\"DotnetClass\",\"type_name\":\"Shop.Cache\"}}," +
                "{\"id\":\"P3\",\"target\":{\"kind\":\"jvm-class\",\"class\":\"x.Y\"}}]";
            List<Probe.Spec> specs = Probe.Parse(array);
            Assert.Equal(new[] { "P1", "P2" }, specs.Select(s => s.Id).ToArray());
            Assert.Equal("dotnetstatic", specs[0].Kind);
            Assert.Equal("Items", specs[0].Field);
            Assert.Equal("dotnetclass", specs[1].Kind);

            List<Probe.Spec> obj = Probe.Parse("{\"probes\":" + array + "}");
            Assert.Equal(2, obj.Count);
            Assert.Empty(Probe.Parse("{\"other\":1}"));
        }

        [Fact]
        public void Types_are_found_by_their_source_name_and_nested_types_by_dots()
        {
            Assert.Same(typeof(ProbeHolder), Probe.FindType("DlaDotnet.Tests.ProbeHolder"));
            Assert.Same(typeof(ProbeHolder.Inner), Probe.FindType("DlaDotnet.Tests.ProbeHolder.Inner"));
            Assert.Null(Probe.FindType("No.Such.Type"));
        }

        [Fact]
        public void Sizes_come_from_collections_arrays_delegates_and_count_properties()
        {
            Assert.Equal(3, Probe.SizeOf(ProbeHolder.Items));
            Assert.Equal(2, Probe.SizeOf(ProbeHolder.Inner.Names));
            Assert.Equal(4, Probe.SizeOf(new int[4]));
            Action both = () => { };
            both += () => { };
            Assert.Equal(2, Probe.SizeOf(both));
            Assert.Equal(5, Probe.SizeOf("hello"));
            Assert.Null(Probe.SizeOf(new object()));
        }
    }

    public class LoopHookThreadTests
    {
        [Fact]
        public void The_loop_thread_is_a_background_thread_while_it_runs_and_is_restored_after()
        {
            bool? during = null;
            bool? after = null;
            int? code = null;
            var t = new System.Threading.Thread(() =>
            {
                code = LoopHook.AsBackground(() =>
                {
                    during = System.Threading.Thread.CurrentThread.IsBackground;
                    return 7;
                });
                after = System.Threading.Thread.CurrentThread.IsBackground;
            })
            {
                IsBackground = false,
            };
            t.Start();
            t.Join();
            Assert.True(during);
            Assert.False(after);
            Assert.Equal(7, code);
        }

        [Fact]
        public void The_mark_is_restored_when_the_body_throws()
        {
            bool? after = null;
            var t = new System.Threading.Thread(() =>
            {
                try
                {
                    LoopHook.AsBackground(() => throw new InvalidOperationException("x"));
                }
                catch (InvalidOperationException)
                {
                }
                after = System.Threading.Thread.CurrentThread.IsBackground;
            })
            {
                IsBackground = false,
            };
            t.Start();
            t.Join();
            Assert.False(after);
        }
    }

    public class LoopHookParseTests
    {
        private const string Pass =
            "\u001b[37m  Starting:    App\n\u001b[0m\u001b[37m=== TEST EXECUTION SUMMARY ===\n" +
            "\u001b[0m\u001b[37m   App  Total: 5, Errors: 0, Failed: 0, Skipped: 1, Not Run: 0, Time: 0.182s\n\u001b[0m";

        private const string Fail =
            "\u001b[91m    LeakTests.Fifth [FAIL]\n\u001b[0m\u001b[37m      Assert.Equal() Failure: Values differ\n" +
            "\u001b[0m\u001b[37m   App  Total: 5, Errors: 0, Failed: 1, Skipped: 0, Not Run: 0, Time: 0.192s\n\u001b[0m";

        [Fact]
        public void The_summary_line_of_a_passing_run_gives_the_counts()
        {
            var r = new LoopHook.UnitResult();
            LoopHook.Parse(Pass, r);
            Assert.Equal(5, r.Total);
            Assert.Equal(0, r.Failed);
            Assert.Equal(1, r.Skipped);
            Assert.Null(r.FirstFailure);
        }

        [Fact]
        public void A_failed_test_is_named_with_its_first_message_line()
        {
            var r = new LoopHook.UnitResult();
            LoopHook.Parse(Fail, r);
            Assert.Equal(1, r.Failed);
            Assert.Equal("LeakTests.Fifth: Assert.Equal() Failure: Values differ", r.FirstFailure);
        }

        [Fact]
        public void Output_without_a_summary_leaves_the_counts_unknown()
        {
            var r = new LoopHook.UnitResult();
            LoopHook.Parse("nothing useful", r);
            Assert.Equal(-1, r.Total);
        }
    }

    [Collection("dump")]
    public class DumpTests
    {
        [Fact]
        public void A_checkpoint_record_has_the_contract_fields_and_a_driver_writes_no_exit_record()
        {
            string file = Path.Combine(Path.GetTempPath(), "dla-dump-" + Guid.NewGuid().ToString("N") + ".jsonl");
            Environment.SetEnvironmentVariable("DLA_HARNESS_OUT", file);
            try
            {
                Assert.True(Dump.Init());
            }
            finally
            {
                Environment.SetEnvironmentVariable("DLA_HARNESS_OUT", null);
            }
            try
            {
                Dump.Limit("a note");
                Dump.Checkpoint(7, true);
                Dump.Exit(3, true);
                string[] lines = File.ReadAllLines(file);
                Assert.Single(lines);
                using JsonDocument doc = JsonDocument.Parse(lines[0]);
                JsonElement r = doc.RootElement;
                Assert.Equal(1, r.GetProperty("dla_harness").GetInt32());
                Assert.Equal("checkpoint", r.GetProperty("phase").GetString());
                Assert.Equal("dotnet", r.GetProperty("runtime").GetString());
                Assert.Equal(Environment.ProcessId, r.GetProperty("pid").GetInt32());
                Assert.Equal(7, r.GetProperty("x").GetInt64());
                Assert.True(r.GetProperty("gc_forced").GetBoolean());
                Assert.True(r.GetProperty("values").GetProperty("dotnet.heap_used").GetInt64() > 0);
                Assert.True(r.GetProperty("values_pre_gc").TryGetProperty("dotnet.heap_used", out _));
                string[] limits = r.GetProperty("limitations").EnumerateArray().Select(e => e.GetString()!).ToArray();
                Assert.Contains("a note", limits);
                Assert.Contains(limits, l => l.StartsWith("dotnet runtime that ran: "));
                Assert.False(r.TryGetProperty("groups", out _));
                Assert.False(r.TryGetProperty("types", out _));
            }
            finally
            {
                File.Delete(file);
            }
        }
    }
}

namespace DlaDotnet.Tests
{
    public class SamplerTests
    {
        [Fact]
        public void The_floor_envelope_ignores_a_transient_high_and_interpolates_at_the_reading_time()
        {
            double[] ts = { 10, 20, 30, 40 };
            double[] ys = { 100, 900, 120, 140 };
            double v = DlaAgent.Sampler.EnvelopeAt(ts, ys, 25, out string how);
            // The envelope is 100, 120, 120, 140: halfway between the second and third points.
            Assert.Equal(120, v);
            Assert.Equal("interpolated", how);
            Assert.Equal(100, DlaAgent.Sampler.EnvelopeAt(ts, ys, 5, out _));
        }

        [Fact]
        public void After_the_last_sample_the_envelope_continues_the_floor_or_stays_at_the_last_reading()
        {
            double[] ts = { 10, 20, 30, 40 };
            double[] ys = { 100, 200, 300, 400 };
            double v = DlaAgent.Sampler.EnvelopeAt(ts, ys, 50, out string how);
            Assert.Equal("extrapolated", how);
            Assert.Equal(500, v, 6);
            // Past four times the last sample there is no continuation.
            double last = DlaAgent.Sampler.EnvelopeAt(ts, ys, 500, out string how2);
            Assert.Equal("last", how2);
            Assert.Equal(400, last);
            // A falling floor is never continued downward.
            double[] flat = { 400, 400, 400, 400 };
            Assert.Equal(400, DlaAgent.Sampler.EnvelopeAt(ts, flat, 50, out _));
        }

        [Fact]
        public void The_capture_thread_is_waited_for_at_most_the_total_time_and_then_cancelled()
        {
            var block = new System.Threading.ManualResetEventSlim(false);
            var t = new System.Threading.Thread(() => block.Wait()) { IsBackground = true };
            t.Start();
            int cancels = 0;
            var clock = System.Diagnostics.Stopwatch.StartNew();
            bool ended = DlaAgent.Capture.JoinBounded(t, 700, 300, () => cancels++);
            long ms = clock.ElapsedMilliseconds;
            Assert.False(ended);
            Assert.True(cancels >= 1, "cancel was not called");
            // 400 ms of waiting, 300 ms of cancelling: never the 5 s of the grace plus the kill loop that came before.
            Assert.InRange(ms, 650, 1200);
            block.Set();
            Assert.True(t.Join(5000));
            // A thread that ends by itself ends the wait early.
            var quick = new System.Threading.Thread(() => System.Threading.Thread.Sleep(100)) { IsBackground = true };
            quick.Start();
            Assert.True(DlaAgent.Capture.JoinBounded(quick, 5000, 1000, () => { }));
        }

        [Fact]
        public void The_dump_request_to_the_runtime_has_the_bytes_of_the_diagnostics_protocol()
        {
            byte[] m = DlaAgent.DiagIpc.Message(3, "/tmp/d.dmp");
            // header: magic, size, command set 1 (dump), command id 3, reserved
            Assert.Equal("DOTNET_IPC_V1\0", System.Text.Encoding.ASCII.GetString(m, 0, 14));
            Assert.Equal(m.Length, BitConverter.ToUInt16(m, 14));
            Assert.Equal(1, m[16]);
            Assert.Equal(3, m[17]);
            Assert.Equal(0, BitConverter.ToUInt16(m, 18));
            // payload: string (count with the final zero, UTF-16), dump type 2 (with heap), flags 0
            Assert.Equal(11, BitConverter.ToInt32(m, 20));
            Assert.Equal("/tmp/d.dmp", System.Text.Encoding.Unicode.GetString(m, 24, 20));
            Assert.Equal(0, BitConverter.ToUInt16(m, 44));
            Assert.Equal(2u, BitConverter.ToUInt32(m, 46));
            Assert.Equal(0u, BitConverter.ToUInt32(m, 50));
            Assert.Equal(54, m.Length);
        }

        [Fact]
        public void A_missing_endpoint_names_the_diagnostics_switch_only_when_the_environment_sets_it()
        {
            string plain = DlaAgent.DiagIpc.MissingEndpoint("/tmp", 42, false);
            Assert.Contains("no diagnostics endpoint in /tmp for process 42", plain);
            Assert.DoesNotContain("EnableDiagnostics", plain);
            Assert.Contains("may not have opened it yet", plain);
            string off = DlaAgent.DiagIpc.MissingEndpoint("/tmp", 42, true);
            Assert.Contains("DOTNET_EnableDiagnostics or DOTNET_EnableDiagnostics_IPC is set to 0", off);

            string? keep = Environment.GetEnvironmentVariable("DOTNET_EnableDiagnostics");
            string? keepIpc = Environment.GetEnvironmentVariable("DOTNET_EnableDiagnostics_IPC");
            try
            {
                Environment.SetEnvironmentVariable("DOTNET_EnableDiagnostics", null);
                Environment.SetEnvironmentVariable("DOTNET_EnableDiagnostics_IPC", null);
                Assert.False(DlaAgent.DiagIpc.DiagnosticsSwitchedOff());
                Environment.SetEnvironmentVariable("DOTNET_EnableDiagnostics_IPC", "0");
                Assert.True(DlaAgent.DiagIpc.DiagnosticsSwitchedOff());
                Environment.SetEnvironmentVariable("DOTNET_EnableDiagnostics_IPC", null);
                Environment.SetEnvironmentVariable("DOTNET_EnableDiagnostics", "0");
                Assert.True(DlaAgent.DiagIpc.DiagnosticsSwitchedOff());
                Environment.SetEnvironmentVariable("DOTNET_EnableDiagnostics", "1");
                Assert.False(DlaAgent.DiagIpc.DiagnosticsSwitchedOff());
            }
            finally
            {
                Environment.SetEnvironmentVariable("DOTNET_EnableDiagnostics", keep);
                Environment.SetEnvironmentVariable("DOTNET_EnableDiagnostics_IPC", keepIpc);
            }
        }
    }
}
