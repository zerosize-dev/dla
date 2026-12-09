using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Text;
using System.Text.Json;
using System.Text.RegularExpressions;
using System.Threading;
using System.Threading.Tasks;
using DlaAgent;
using Xunit;

namespace DlaDotnet.Tests
{
    /// <summary>Runs programs and finds the harness sources; used by the tests that start real processes.</summary>
    internal static class Proc
    {
        /// <summary>harness/dotnet: the nearest parent of the test binaries that holds the agent project.</summary>
        internal static string HarnessRoot()
        {
            string? dir = AppContext.BaseDirectory;
            while (dir != null)
            {
                if (File.Exists(Path.Combine(dir, "agent", "DlaAgent.csproj")) && File.Exists(Path.Combine(dir, "driver", "DlaHarness.cs.tmpl")))
                {
                    return dir;
                }
                dir = Path.GetDirectoryName(dir);
            }
            throw new InvalidOperationException("harness/dotnet not found above " + AppContext.BaseDirectory);
        }

        internal static string AgentDll()
        {
            return typeof(Values).Assembly.Location;
        }

        internal static (int Code, string Out, string Err) Run(string file, IEnumerable<string> args, string? workDir = null, IDictionary<string, string?>? env = null, int seconds = 600)
        {
            var psi = new ProcessStartInfo(file)
            {
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                UseShellExecute = false,
                CreateNoWindow = true,
            };
            if (workDir != null)
            {
                psi.WorkingDirectory = workDir;
            }
            foreach (string a in args)
            {
                psi.ArgumentList.Add(a);
            }
            // The test process may carry DLA variables of its own: the child gets only what the test names.
            foreach (string key in psi.Environment.Keys.Where(k => k.StartsWith("DLA_", StringComparison.Ordinal) || k == "DOTNET_STARTUP_HOOKS" || k == "DOTNET_ROLL_FORWARD").ToList())
            {
                psi.Environment.Remove(key);
            }
            psi.Environment["DOTNET_CLI_TELEMETRY_OPTOUT"] = "1";
            psi.Environment["DOTNET_NOLOGO"] = "1";
            psi.Environment["DOTNET_SKIP_FIRST_TIME_EXPERIENCE"] = "1";
            psi.Environment["MSBUILDDISABLENODEREUSE"] = "1";
            psi.Environment["DOTNET_CLI_USE_MSBUILD_SERVER"] = "0";
            if (env != null)
            {
                foreach (KeyValuePair<string, string?> kv in env)
                {
                    if (kv.Value == null)
                    {
                        psi.Environment.Remove(kv.Key);
                    }
                    else
                    {
                        psi.Environment[kv.Key] = kv.Value;
                    }
                }
            }
            var so = new StringBuilder();
            var se = new StringBuilder();
            using var p = new Process { StartInfo = psi };
            p.OutputDataReceived += (s, e) => { if (e.Data != null) { lock (so) { so.AppendLine(e.Data); } } };
            p.ErrorDataReceived += (s, e) => { if (e.Data != null) { lock (se) { se.AppendLine(e.Data); } } };
            p.Start();
            p.BeginOutputReadLine();
            p.BeginErrorReadLine();
            if (!p.WaitForExit(seconds * 1000))
            {
                p.Kill(true);
                throw new TimeoutException(file + " " + string.Join(" ", args) + " ran over " + seconds + " s");
            }
            p.WaitForExit();
            return (p.ExitCode, so.ToString(), se.ToString());
        }

        internal static void Build(string project, string outDir, params string[] more)
        {
            var args = new List<string> { "build", project, "-c", "Release", "-o", outDir, "-nologo", "-v", "q" };
            args.AddRange(more);
            var r = Run("dotnet", args);
            Assert.True(r.Code == 0, "dotnet build " + project + " failed:\n" + r.Out + r.Err);
        }

        /// <summary>Copies a directory without bin and obj.</summary>
        internal static void CopyTree(string from, string to)
        {
            Directory.CreateDirectory(to);
            foreach (string f in Directory.GetFiles(from))
            {
                File.Copy(f, Path.Combine(to, Path.GetFileName(f)), true);
            }
            foreach (string d in Directory.GetDirectories(from))
            {
                string name = Path.GetFileName(d);
                if (name == "bin" || name == "obj")
                {
                    continue;
                }
                CopyTree(d, Path.Combine(to, name));
            }
        }

        /// <summary>Fills the @@DLA_NAME@@ placeholders of a template.</summary>
        internal static string Render(string templatePath, params (string Name, string Value)[] vars)
        {
            string text = File.ReadAllText(templatePath);
            foreach (var (name, value) in vars)
            {
                text = text.Replace("@@DLA_" + name + "@@", value);
            }
            Assert.DoesNotContain("@@DLA_", text);
            return text;
        }

        internal static List<JsonElement> Records(string file)
        {
            var list = new List<JsonElement>();
            foreach (string line in File.ReadAllLines(file).Where(l => l.Trim().Length > 0))
            {
                list.Add(JsonDocument.Parse(line).RootElement.Clone());
            }
            return list;
        }

        internal static Dictionary<string, string?> HookEnv(string mode, string entry, string outFile, params (string Key, string Value)[] more)
        {
            var env = new Dictionary<string, string?>
            {
                ["DOTNET_STARTUP_HOOKS"] = AgentDll(),
                ["DLA_MODE"] = mode,
                ["DLA_ENTRY_ASSEMBLY"] = entry,
                ["DLA_HARNESS_OUT"] = outFile,
                ["DOTNET_ROLL_FORWARD"] = "LatestMajor",
            };
            foreach (var (k, v) in more)
            {
                env[k] = v;
            }
            return env;
        }
    }

    /// <summary>Builds the small apps once for all the process tests.</summary>
    public sealed class BuiltApps : IDisposable
    {
        internal string Root { get; }
        internal string Driver => Path.Combine(Root, "out", "driver", "DlaDriver.dll");
        internal string Loop2 => Path.Combine(Root, "out", "loop2", "DlaDriver.dll");
        internal string Loop2Tests => Path.Combine(Root, "out", "loop2", "Xunit2App.dll");
        internal string V3 => Path.Combine(Root, "out", "v3", "Xunit3App.dll");
        internal string InRun => Path.Combine(Root, "out", "inrun", "inrun.dll");
        internal string Ticker => Path.Combine(Root, "out", "ticker", "ticker.dll");
        internal string MainExit => Path.Combine(Root, "out", "mainexit", "mainexit.dll");
        internal string Stall => Path.Combine(Root, "out", "stall", "stall.dll");
        internal string Scanner => Path.Combine(Root, "out", "scanner", "scanner.dll");
        /// <summary>A tools directory whose dotnet-dump and dotnet-gcdump only record that they started, sleep and fail; the helper is the real one.</summary>
        internal string FakeTools => Path.Combine(Root, "fake", "dotnet", "tools");
        private readonly Lazy<string> tools;

        /// <summary>The tools directory of a dla install: dotnet/tools with dotnet-dump and dotnet-gcdump, dotnet/helper with the helper.</summary>
        internal string Tools => tools.Value;

        public BuiltApps()
        {
            Root = Path.Combine(Path.GetTempPath(), "dla-dotnet-it-" + Guid.NewGuid().ToString("N"));
            Directory.CreateDirectory(Root);
            string harness = Proc.HarnessRoot();

            // A library with a leaking static, and the driver template filled with a trivial body.
            string lib = Path.Combine(Root, "src", "leaklib");
            Directory.CreateDirectory(lib);
            File.WriteAllText(Path.Combine(lib, "LeakLib.csproj"),
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework><Nullable>disable</Nullable></PropertyGroup></Project>");
            File.WriteAllText(Path.Combine(lib, "Cache.cs"),
                "using System.Collections.Generic;\nnamespace Leak { public static class Cache { public static readonly List<byte[]> Items = new List<byte[]>(); public static int Add(int key) { Items.Add(new byte[4096]); return Items.Count; } } }\n");
            string driverDir = Path.Combine(Root, "src", "driver");
            Directory.CreateDirectory(driverDir);
            File.WriteAllText(Path.Combine(driverDir, "DlaDriver.csproj"),
                Proc.Render(Path.Combine(harness, "driver", "DlaDriver.csproj.tmpl"),
                    ("TFM", "net8.0"), ("NAME", "DlaHarness"), ("PROJECT_REF", "../leaklib/LeakLib.csproj")));
            string source = Proc.Render(Path.Combine(harness, "driver", "DlaHarness.cs.tmpl"),
                ("NAME", "DlaHarness"), ("STEP", "50"), ("WARMUP", "1"), ("ROUNDS", "6"), ("REPEAT", "8"));
            source = source
                .Replace("throw new NotImplementedException(\"DLA-HOOK setup not filled\");", "System.Console.Error.WriteLine(\"setup\");")
                .Replace("throw new NotImplementedException(\"DLA-HOOK unit not filled\");", "Leak.Cache.Add(key);");
            Assert.DoesNotContain("not filled", source);
            File.WriteAllText(Path.Combine(driverDir, "DlaHarness.cs"), source);
            Proc.Build(Path.Combine(driverDir, "DlaDriver.csproj"), Path.Combine(Root, "out", "driver"));

            // The xUnit v2 loop over a copy of the xUnit v2 test project.
            string x2 = Path.Combine(Root, "src", "xunit2");
            Proc.CopyTree(Path.Combine(harness, "tests", "apps", "xunit2"), x2);
            string loopDir = Path.Combine(Root, "src", "loop2");
            Directory.CreateDirectory(loopDir);
            string xp = Path.Combine(harness, "loop", "xunit2");
            File.WriteAllText(Path.Combine(loopDir, "DlaDriver.csproj"),
                Proc.Render(Path.Combine(xp, "DlaXUnit2Loop.csproj.tmpl"),
                    ("TFM", "net8.0"), ("NAME", "DlaDriver"), ("PROJECT_REF", Path.Combine(x2, "Xunit2App.csproj"))));
            File.WriteAllText(Path.Combine(loopDir, "DlaDriver.cs"),
                Proc.Render(Path.Combine(xp, "DlaXUnit2Loop.cs.tmpl"),
                    ("NAME", "DlaDriver"), ("STEP", "1"), ("WARMUP", "1"), ("ROUNDS", "3")));
            Proc.Build(Path.Combine(loopDir, "DlaDriver.csproj"), Path.Combine(Root, "out", "loop2"));

            // The xUnit v3 test project, which is its own executable.
            string x3 = Path.Combine(Root, "src", "xunit3");
            Proc.CopyTree(Path.Combine(harness, "tests", "apps", "xunit3"), x3);
            Proc.Build(Path.Combine(x3, "Xunit3App.csproj"), Path.Combine(Root, "out", "v3"));

            // A command-mode app whose Main holds a growing list in a local.
            string inrun = Path.Combine(Root, "src", "inrun");
            Proc.CopyTree(Path.Combine(harness, "tests", "apps", "inrun"), inrun);
            Proc.Build(Path.Combine(inrun, "InRun.csproj"), Path.Combine(Root, "out", "inrun"));

            // A command-mode app that adds an array per millisecond, and one whose finalizers are slow.
            foreach (var (name, proj) in new[] { ("ticker", "Ticker.csproj"), ("mainexit", "MainExit.csproj"), ("stall", "Stall.csproj"), ("scanner", "Scanner.csproj") })
            {
                string src = Path.Combine(Root, "src", name);
                Proc.CopyTree(Path.Combine(harness, "tests", "apps", name), src);
                Proc.Build(Path.Combine(src, proj), Path.Combine(Root, "out", name));
            }

            // Stand-ins for the diagnostic tools: they record that they started and fail after SLEEPER_MS.
            Directory.CreateDirectory(FakeTools);
            foreach (string tool in new[] { "dotnet-dump", "dotnet-gcdump" })
            {
                // One source copy and one output per tool: a second build into the same folders would clean the first.
                string sleeper = Path.Combine(Root, "src", "sleeper-" + tool);
                Proc.CopyTree(Path.Combine(harness, "tests", "apps", "sleeper"), sleeper);
                string built = Path.Combine(Root, "out", "sleeper-" + tool);
                Proc.Build(Path.Combine(sleeper, "Sleeper.csproj"), built, "-p:AssemblyName=" + tool);
                foreach (string f in Directory.GetFiles(built))
                {
                    File.Copy(f, Path.Combine(FakeTools, Path.GetFileName(f)), true);
                }
            }
            string fakeHelper = Path.Combine(Root, "fake", "dotnet", "helper");
            Directory.CreateDirectory(fakeHelper);
            CopyHelper(fakeHelper);

            tools = new Lazy<string>(InstallTools);
        }

        private static void CopyHelper(string to)
        {
            string helperDir = Path.GetDirectoryName(typeof(DlaDotnetTools.Program).Assembly.Location)!;
            foreach (string f in Directory.GetFiles(helperDir))
            {
                File.Copy(f, Path.Combine(to, Path.GetFileName(f)), true);
            }
        }

        private string InstallTools()
        {
            string dir = Path.Combine(Root, "dla-tools", "dotnet");
            string bin = Path.Combine(dir, "tools");
            string helper = Path.Combine(dir, "helper");
            Directory.CreateDirectory(bin);
            Directory.CreateDirectory(helper);
            var rollForward = new Dictionary<string, string?> { ["DOTNET_ROLL_FORWARD"] = "LatestMajor" };
            foreach (string tool in new[] { "dotnet-dump", "dotnet-gcdump" })
            {
                var install = Proc.Run("dotnet", new[] { "tool", "install", "--tool-path", bin, tool, "--version", "10.0.750501" }, env: rollForward);
                Assert.True(install.Code == 0, "tool install " + tool + " failed:\n" + install.Out + install.Err);
            }
            string helperDir = Path.GetDirectoryName(typeof(DlaDotnetTools.Program).Assembly.Location)!;
            foreach (string f in Directory.GetFiles(helperDir))
            {
                File.Copy(f, Path.Combine(helper, Path.GetFileName(f)), true);
            }
            return bin;
        }

        public void Dispose()
        {
            try
            {
                Directory.Delete(Root, true);
            }
            catch (IOException)
            {
                // A temporary directory left behind is harmless.
            }
        }
    }

    public class ProcessTests : IClassFixture<BuiltApps>
    {
        private readonly BuiltApps apps;

        public ProcessTests(BuiltApps apps)
        {
            this.apps = apps;
        }

        private string Temp(string name)
        {
            return Path.Combine(apps.Root, name);
        }

        [Fact]
        public void The_driver_writes_forced_checkpoints_with_a_rising_heap_probes_and_coverage()
        {
            string outFile = Temp("driver.jsonl");
            string probes = Temp("probes.json");
            File.WriteAllText(probes, "[{\"id\":\"P1\",\"target\":{\"kind\":\"dotnet-static\",\"type_name\":\"Leak.Cache\",\"field\":\"Items\"}}]");
            var r = Proc.Run("dotnet", new[] { apps.Driver },
                env: Proc.HookEnv("driver", "DlaDriver", outFile, ("DLA_HARNESS_PROBES", probes), ("DLA_PROJECT_ASSEMBLIES", "LeakLib"), ("DLA_PURGE", "gc")));
            Assert.True(r.Code == 0, r.Err);
            List<JsonElement> recs = Proc.Records(outFile);
            Assert.Equal(7, recs.Count);
            Assert.All(recs, x =>
            {
                Assert.Equal("checkpoint", x.GetProperty("phase").GetString());
                Assert.True(x.GetProperty("gc_forced").GetBoolean());
            });
            Assert.Equal(Enumerable.Range(1, 7).Select(i => (long)i * 50), recs.Select(x => x.GetProperty("x").GetInt64()));
            long[] heap = recs.Select(x => x.GetProperty("values").GetProperty("dotnet.heap_used").GetInt64()).ToArray();
            for (int i = 2; i < heap.Length; i++)
            {
                Assert.True(heap[i] > heap[i - 1], "heap_used " + string.Join(",", heap));
            }
            Assert.True(heap[^1] - heap[0] > 5 * 50 * 4096 / 2);
            JsonElement last = recs[^1];
            Assert.Equal(350, last.GetProperty("probes")[0].GetProperty("size").GetInt64());
            Assert.Contains("Leak.Cache::Add", last.GetProperty("coverage").GetProperty("items").EnumerateArray().Select(e => e.GetString()));
            Assert.Equal("gc", last.GetProperty("purge").GetProperty("kind").GetString());
            Assert.True(recs[0].GetProperty("values_pre_gc").TryGetProperty("dotnet.heap_used", out _));
        }

        [Fact]
        public void An_entry_assembly_mismatch_writes_exactly_one_refusal_record()
        {
            string outFile = Temp("mismatch.jsonl");
            var r = Proc.Run("dotnet", new[] { apps.Driver }, env: Proc.HookEnv("driver", "Shop", outFile));
            Assert.True(r.Code == 0, r.Err);
            List<JsonElement> recs = Proc.Records(outFile);
            Assert.Single(recs);
            Assert.Equal("exit", recs[0].GetProperty("phase").GetString());
            Assert.Equal(
                "DLA_ENTRY_ASSEMBLY Shop does not match entry assembly DlaDriver: nothing measured",
                recs[0].GetProperty("limitations")[0].GetString());
            Assert.False(recs[0].TryGetProperty("values", out _));
        }

        [Fact]
        public void Command_mode_writes_one_exit_record_with_x_from_DLA_ITER()
        {
            string outFile = Temp("command.jsonl");
            var r = Proc.Run("dotnet", new[] { apps.Driver }, env: Proc.HookEnv("command", "DlaDriver", outFile, ("DLA_ITER", "9")));
            Assert.True(r.Code == 0, r.Err);
            List<JsonElement> recs = Proc.Records(outFile);
            Assert.Single(recs);
            Assert.Equal("exit", recs[0].GetProperty("phase").GetString());
            Assert.Equal(9, recs[0].GetProperty("x").GetInt64());
            Assert.True(recs[0].GetProperty("gc_forced").GetBoolean());
            Assert.True(recs[0].GetProperty("values").GetProperty("dotnet.heap_used").GetInt64() > 0);
        }

        [Fact]
        public void Command_mode_takes_its_heap_capture_at_exit_without_the_diagnostics_port()
        {
            string outFile = Temp("command-heap.jsonl");
            string capDir = Temp("captures-exit");
            // A tools directory with no dotnet-dump: the exit capture must not need it. The
            // helper is the one this test project references, copied with its files.
            string tools = Temp("tools-exit");
            string helper = Path.Combine(tools, "dotnet", "helper");
            Directory.CreateDirectory(Path.Combine(tools, "dotnet", "tools"));
            Directory.CreateDirectory(helper);
            string helperDir = Path.GetDirectoryName(typeof(DlaDotnetTools.Program).Assembly.Location)!;
            foreach (string f in Directory.GetFiles(helperDir))
            {
                File.Copy(f, Path.Combine(helper, Path.GetFileName(f)), true);
            }
            var r = Proc.Run("dotnet", new[] { apps.Driver },
                env: Proc.HookEnv("command", "DlaDriver", outFile, ("DLA_ITER", "9"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir),
                    ("DLA_DOTNET_TOOLS", Path.Combine(tools, "dotnet", "tools"))));
            Assert.True(r.Code == 0, r.Err);
            List<JsonElement> recs = Proc.Records(outFile);
            Assert.Single(recs);
            var notes = recs[0].GetProperty("captures").EnumerateArray().ToList();
            JsonElement heap = Assert.Single(notes, n => n.GetProperty("kind").GetString() == "heap");
            Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
            string file = Directory.GetFiles(capDir, "dotnet-1.heap.json", SearchOption.AllDirectories).Single();
            Assert.Contains("\"holders\"", File.ReadAllText(file));
            Assert.Contains("\"taken\":\"exit\"", File.ReadAllText(file));
            Assert.Empty(Directory.GetFiles(capDir, "*.tmp", SearchOption.AllDirectories));
        }

        // What the sampler recorded about one run's in-run reading: the statistic and how it was read, the sample count,
        // the run's end and the reading time, the time the samples spent, and the last samples' times and values.
        private static string InRunDetail(JsonElement rec)
        {
            if (!rec.TryGetProperty("in_run", out JsonElement r))
            {
                return "no in_run record";
            }
            return "statistic=" + r.GetProperty("statistic").GetString() + " how=" + r.GetProperty("how").GetString()
                + " samples=" + r.GetProperty("samples").GetInt32() + " window_samples=" + r.GetProperty("window_samples").GetInt32()
                + " end_ms=" + r.GetProperty("end_ms").GetDouble().ToString("F0") + " reading_ms=" + r.GetProperty("reading_ms").GetDouble().ToString("F0")
                + " spent_ms=" + r.GetProperty("spent_ms").GetDouble().ToString("F0") + " last_sample_ms=" + r.GetProperty("last_sample_ms").GetDouble().ToString("F0")
                + " sample_ms=[" + string.Join(",", r.GetProperty("sample_ms").EnumerateArray().Select(x => x.GetDouble().ToString("F0"))) + "]"
                + " sample_live=[" + string.Join(",", r.GetProperty("sample_live").EnumerateArray().Select(x => x.GetDouble().ToString("F0"))) + "]";
        }

        private static long Heap(JsonElement section, string name)
        {
            return (long)Math.Round(section.GetProperty(name).GetDouble());
        }

        [Fact]
        public void Command_mode_reads_the_heap_while_Main_runs_and_the_exit_reading_stays_flat()
        {
            InRunReadingRisesWithTheRun("flat", null);
        }

        [Fact]
        public void The_in_run_reading_still_rises_with_the_run_when_the_machine_does_not_run_the_app_for_a_while()
        {
            // The long run's Main is not run for 2.5 s, 0.5 s into it, as on a machine that is starved or paused for a while.
            InRunReadingRisesWithTheRun("stalled", "500,2500");
        }

        private void InRunReadingRisesWithTheRun(string tag, string? stallLongRun)
        {
            // The runs do a fixed number of passes (not a fixed time), so what they hold does not depend on the speed of the machine.
            var shortRun = Proc.Run("dotnet", new[] { apps.InRun, "1500" },
                env: Proc.HookEnv("command", "inrun", Temp("inrun-" + tag + "-short.jsonl"), ("DLA_ITER", "1"), ("INRUN_PASSES", "150")));
            var longEnv = new List<(string, string)> { ("DLA_ITER", "2"), ("INRUN_PASSES", "400") };
            if (stallLongRun != null)
            {
                longEnv.Add(("INRUN_STALL", stallLongRun));
            }
            var longRun = Proc.Run("dotnet", new[] { apps.InRun, "4000" },
                env: Proc.HookEnv("command", "inrun", Temp("inrun-" + tag + "-long.jsonl"), longEnv.ToArray()));
            Assert.True(shortRun.Code == 0 && longRun.Code == 0, shortRun.Err + longRun.Err);
            JsonElement a = Assert.Single(Proc.Records(Temp("inrun-" + tag + "-short.jsonl")));
            JsonElement b = Assert.Single(Proc.Records(Temp("inrun-" + tag + "-long.jsonl")));
            Assert.Equal("exit", b.GetProperty("phase").GetString());
            JsonElement inRun = b.GetProperty("in_run");
            Assert.True(inRun.GetProperty("samples").GetInt32() >= 5, inRun.ToString());
            Assert.Equal("floor-at-three-quarters", inRun.GetProperty("statistic").GetString());
            Assert.True(Math.Abs(inRun.GetProperty("reading_ms").GetDouble() - 0.75 * inRun.GetProperty("end_ms").GetDouble()) < 1);
            // The reading rises with the run: the short run holds about 30 MB when it ends, the long run about 80 MB.
            long inShort = Heap(a.GetProperty("values_in_run"), "dotnet.heap_used");
            long inLong = Heap(b.GetProperty("values_in_run"), "dotnet.heap_used");
            Assert.True(inLong > inShort + 2_000_000,
                "in-run " + inShort + " then " + inLong + "; short run: " + InRunDetail(a) + "; long run: " + InRunDetail(b));
            // The exit reading is taken after Main returned: the list is gone and the two runs read alike.
            long exitShort = a.GetProperty("values").GetProperty("dotnet.heap_used").GetInt64();
            long exitLong = b.GetProperty("values").GetProperty("dotnet.heap_used").GetInt64();
            Assert.True(Math.Abs(exitLong - exitShort) < 400_000, "exit " + exitShort + " then " + exitLong);
            Assert.True(inLong > exitLong + 4_000_000, "in-run " + inLong + " exit " + exitLong);
            Assert.Contains(b.GetProperty("limitations").EnumerateArray(), l => l.GetString()!.Contains("dotnet.*.in_run: the floor"));
        }

        [Fact]
        public void DLA_INRUN_off_gives_no_in_run_reading_and_the_driver_mode_has_none()
        {
            string off = Temp("inrun-off.jsonl");
            var r = Proc.Run("dotnet", new[] { apps.InRun, "800" },
                env: Proc.HookEnv("command", "inrun", off, ("DLA_ITER", "1"), ("DLA_INRUN", "off")));
            Assert.True(r.Code == 0, r.Err);
            JsonElement rec = Assert.Single(Proc.Records(off));
            Assert.False(rec.TryGetProperty("values_in_run", out _));
            Assert.False(rec.TryGetProperty("in_run", out _));
            Assert.Contains(rec.GetProperty("limitations").EnumerateArray(), l => l.GetString()!.Contains("DLA_INRUN=off"));

            string driver = Temp("inrun-driver.jsonl");
            var d = Proc.Run("dotnet", new[] { apps.Driver }, env: Proc.HookEnv("driver", "DlaDriver", driver));
            Assert.True(d.Code == 0, d.Err);
            Assert.All(Proc.Records(driver), x =>
            {
                Assert.False(x.TryGetProperty("values_in_run", out _));
                Assert.False(x.TryGetProperty("in_run", out _));
            });
        }

        [Fact]
        public void Command_mode_takes_the_heap_and_histogram_captures_while_Main_runs()
        {
            string outFile = Temp("inrun-capture.jsonl");
            string capDir = Temp("captures-inrun");
            var r = Proc.Run("dotnet", new[] { apps.InRun, "6000" },
                env: Proc.HookEnv("command", "inrun", outFile, ("DLA_ITER", "1"),
                    ("DLA_CAPTURE", "heap,histogram"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.Tools)));
            Assert.True(r.Code == 0, r.Err);
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            var notes = rec.GetProperty("captures").EnumerateArray().ToList();
            JsonElement heap = Assert.Single(notes, n => n.GetProperty("kind").GetString() == "heap");
            Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
            Assert.Matches(new Regex(@"^heap graph .* taken in the run at \d+ ms$"), heap.GetProperty("role").GetString()!);
            JsonElement hist = Assert.Single(notes, n => n.GetProperty("kind").GetString() == "histogram");
            Assert.False(hist.TryGetProperty("error", out JsonElement herr), herr.ToString());
            Assert.Matches(new Regex(@"taken in the run at \d+ ms$"), hist.GetProperty("role").GetString()!);

            // The list is held by a local of Main: only the via holder of the in-run dump names its field.
            string file = Directory.GetFiles(capDir, "dotnet-1.heap.json", SearchOption.AllDirectories).Single();
            using JsonDocument doc = JsonDocument.Parse(File.ReadAllText(file));
            Assert.Matches(new Regex(@"^in-run:\d+$"), doc.RootElement.GetProperty("header").GetProperty("taken").GetString()!);
            JsonElement via = doc.RootElement.GetProperty("via_holders").EnumerateArray().Single(v => v.GetProperty("key").GetString() == "field:Bag.Items");
            Assert.True(via.GetProperty("retained").GetInt64() > 1_000_000, via.ToString());
            Assert.Contains("Bag.Items", string.Join(" | ", via.GetProperty("path").EnumerateArray().Select(x => x.GetString())));
            JsonElement walk = doc.RootElement.GetProperty("stack_walk");
            Assert.True(walk.GetProperty("stack_roots").GetInt64() > 0);
            string types = File.ReadAllText(Directory.GetFiles(capDir, "dotnet-1.types.txt", SearchOption.AllDirectories).Single());
            Assert.Matches(new Regex(@"System\.Byte\[\]"), types);
            // No half file and no dump is left behind.
            Assert.All(Directory.GetFiles(capDir, "*", SearchOption.AllDirectories), f => Assert.True(f.EndsWith("dotnet-1.heap.json") || f.EndsWith("dotnet-1.types.txt"), "left behind: " + f));
            Assert.Contains(rec.GetProperty("limitations").EnumerateArray(), l => l.GetString()!.Contains("in-run heap capture(s) taken"));
        }

        [Fact]
        public void Without_an_in_run_capture_the_exit_capture_stays_and_says_what_it_cannot_see()
        {
            string outFile = Temp("inrun-late.jsonl");
            string capDir = Temp("captures-late");
            var r = Proc.Run("dotnet", new[] { apps.InRun, "10" },
                env: Proc.HookEnv("command", "inrun", outFile, ("DLA_ITER", "1"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.Tools), ("DLA_INRUN", "off")));
            Assert.True(r.Code == 0, r.Err);
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            JsonElement heap = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "heap");
            Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
            Assert.DoesNotContain("in the run", heap.GetProperty("role").GetString()!);
            Assert.Contains(rec.GetProperty("limitations").EnumerateArray(), l => l.GetString()!.Contains("exit capture and cannot see objects held by locals of Main"));
        }

        private static double T0(string stdout)
        {
            Match m = Regex.Match(stdout, @"T0=(-?[0-9.]+)");
            Assert.True(m.Success, "the ticker printed no T0: " + stdout);
            return double.Parse(m.Groups[1].Value, System.Globalization.CultureInfo.InvariantCulture);
        }

        private static List<string> Lines(string file)
        {
            return File.Exists(file) ? File.ReadAllLines(file).Where(l => l.Trim().Length > 0).ToList() : new List<string>();
        }

        [Fact]
        public void With_DLA_CAPTURE_AT_ALLOC_the_dump_is_requested_after_that_many_bytes_were_allocated_and_not_before()
        {
            // The app allocates about 200 KB every 10 ms. The clock time (100 ms) is far before the 4 MB asked for, so
            // a dump that followed the clock would be requested with about 1 MB allocated.
            const long target = 4_000_000;
            string outFile = Temp("at-alloc.jsonl");
            string capDir = Temp("captures-at-alloc");
            var r = Proc.Run("dotnet", new[] { apps.InRun, "3000" },
                env: Proc.HookEnv("command", "inrun", outFile, ("DLA_ITER", "1"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_CAPTURE_AT_MS", "100"), ("DLA_CAPTURE_AT_ALLOC", target.ToString())), seconds: 120);
            Assert.True(r.Code == 0, r.Err);
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            JsonElement heap = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "heap");
            Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
            Match role = Regex.Match(heap.GetProperty("role").GetString()!, @"^heap graph .* taken in the run at (\d+) ms$");
            Assert.True(role.Success, heap.GetProperty("role").GetString());
            string[] lines = rec.GetProperty("limitations").EnumerateArray().Select(l => l.GetString()!).ToArray();
            string line = Assert.Single(lines, l => l.Contains("bytes allocated when it was requested"));
            Match m = Regex.Match(line, @"set for when the run had allocated (\d+) bytes.* (\d+) bytes allocated when it was requested");
            Assert.True(m.Success, line);
            Assert.Equal(target, long.Parse(m.Groups[1].Value));
            long at = long.Parse(m.Groups[2].Value);
            Assert.True(at >= target, "requested after " + at + " bytes, asked for " + target);
            // Polled every millisecond, so the request is not far past the target (a pass adds 200 KB).
            Assert.True(at < target + 3_000_000, "requested after " + at + " bytes, asked for " + target);
            Assert.True(double.Parse(role.Groups[1].Value) > 100, "requested at " + role.Groups[1].Value + " ms, the clock time was 100 ms");
        }

        private static double Num(JsonElement e, string name)
        {
            Assert.True(e.TryGetProperty(name, out JsonElement v), name + " is missing in " + e);
            return v.GetDouble();
        }

        [Fact]
        public void A_calibration_like_run_stamps_the_start_of_Main_and_the_time_it_had_allocated_half_of_its_bytes()
        {
            // No capture at all: the stamp is made in every command-mode run, so a calibration run carries it.
            string outFile = Temp("main-start.jsonl");
            var r = Proc.Run("dotnet", new[] { apps.InRun, "800" },
                env: Proc.HookEnv("command", "inrun", outFile, ("DLA_ITER", "1"), ("INRUN_FINE", "4")), seconds: 120);
            Assert.True(r.Code == 0, r.Err);
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            double startMs = Num(rec, "main_start_ms");
            double startBytes = Num(rec, "main_start_bytes");
            double total = Num(rec.GetProperty("values"), "dotnet.allocated_bytes");
            JsonElement inRun = rec.GetProperty("in_run");
            double end = Num(inRun, "end_ms");
            // The sampler records the bytes with the times of its samples, so the half time is derived.
            double half = Num(inRun, "half_ms");
            Assert.True(startBytes > 0 && startBytes < total, startBytes + " of " + total);
            Assert.InRange(startMs, 0, end);
            Assert.InRange(half, startMs, end);
            // The app allocates at a steady rate, so half of its bytes come at about half of its time.
            double share = (half - startMs) / (end - startMs);
            Assert.InRange(share, 0.35, 0.65);
        }

        static string TMPALLOC(long calMain) { var d = Environment.GetEnvironmentVariable("TMPPROBE"); return d == "8" ? (calMain / 8).ToString() : d == "78" ? (calMain * 7 / 8).ToString() : (calMain / 2).ToString(); }
        void TMPLOG(JsonElement rec, long start, long frozen, double ownMain, long calMain)
        {
            string line = Limit(rec, "bytes allocated when it was requested");
            Match m = Regex.Match(line, @"; (\d+) bytes allocated when it was requested");
            long rq = m.Success ? long.Parse(m.Groups[1].Value) : -1;
            System.IO.File.AppendAllText("/tmp/claude-0/s/534427872574/scratchpad/meas.log", string.Format("{0} req/own={1:F3} req/cal={2:F3} fro/own={3:F3} fro/cal={4:F3} own={5} cal={6} req-start={7} fro-req={8}\n", Environment.GetEnvironmentVariable("TMPTAG"), (rq - start) / ownMain, (rq - start) / (double)calMain, (frozen - start) / ownMain, (frozen - start) / (double)calMain, (long)ownMain, calMain, rq - start, frozen - rq));
        }

        [Fact]
        public void A_share_target_is_requested_at_that_share_of_the_work_of_Main_counted_from_its_own_start()
        {
            // The calibration-like run gives Main's bytes; the capture run is asked for half of them on top of its own start.
            // Both runs do the same fixed number of passes (not a fixed time), so Main's work is the same in both whatever the
            // speed of the machine: with a fixed time a slow or loaded machine fits fewer 1 ms sleeps into it (and the capture
            // run also loses time to the dump), so the share of "Main's work" would not be a share of a fixed amount of work.
            // 800 passes of about 4 KB are about 3.3 MB, and take 12-16 s where a 1 ms sleep lasts 15-20 ms.
            var cal = Proc.Run("dotnet", new[] { apps.InRun, "1200" },
                env: Proc.HookEnv("command", "inrun", Temp("share-cal.jsonl"), ("DLA_ITER", "1"), ("INRUN_FINE", "4"), ("INRUN_PASSES", "800")), seconds: 120);
            Assert.True(cal.Code == 0, cal.Err);
            JsonElement calRec = Assert.Single(Proc.Records(Temp("share-cal.jsonl")));
            long calMain = (long)(Num(calRec.GetProperty("values"), "dotnet.allocated_bytes") - Num(calRec, "main_start_bytes"));
            string outFile = Temp("share.jsonl");
            string capDir = Temp("captures-share");
            var r = Proc.Run("dotnet", new[] { apps.InRun, "1200" },
                env: Proc.HookEnv("command", "inrun", outFile, ("DLA_ITER", "1"), ("INRUN_FINE", "4"), ("INRUN_PASSES", "800"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_CAPTURE_MAIN_MS", "50"), ("DLA_CAPTURE_MAIN_ALLOC", TMPALLOC(calMain)),
                    ("DLA_CAPTURE_CAL_MAIN_ALLOC", calMain.ToString()), ("DLA_TEST_FREEZE_DELAY_MS", Environment.GetEnvironmentVariable("TMPDELAY") ?? "0")), seconds: 120);
            Assert.True(r.Code == 0, r.Err);
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            JsonElement heap = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "heap");
            Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
            long start = heap.GetProperty("main_start_bytes").GetInt64();
            Assert.Equal(start, (long)Num(rec, "main_start_bytes"));
            Assert.Equal(calMain, heap.GetProperty("cal_main_bytes").GetInt64());
            long frozen = heap.GetProperty("alloc_frozen").GetInt64();
            double ownMain = Num(rec.GetProperty("values"), "dotnet.allocated_bytes") - start;
            TMPLOG(rec, start, frozen, ownMain, calMain);
            // The target is a REQUEST at that share, so the share is read from the bytes allocated when the dump was
            // requested (the agent's own stamp, in its limitation line), not from the freeze: the freeze comes after
            // the request by the runtime's request-to-freeze latency (up to about 44 ms measured on macOS CI), and
            // the app allocates all that while, so the frozen share is not a function of the request alone.
            string line = Limit(rec, "bytes allocated when it was requested");
            Match req = Regex.Match(line, @"; (\d+) bytes allocated when it was requested");
            Assert.True(req.Success, line);
            long requested = long.Parse(req.Groups[1].Value);
            double share = (requested - start) / ownMain;
            Assert.InRange(share, 0.35, 0.7);
            Assert.Contains("DLA_CAPTURE_MAIN_ALLOC " + (calMain / 2) + " on top of the " + start + " bytes allocated when Main started", line);
            // The same share of the calibration's bytes, so the share counted by the calibration's base is about the same.
            Assert.InRange((requested - start) / (double)calMain, 0.4, 0.75);
            // The freeze comes at or after the request, by the latency, which depends on the machine.
            Assert.True(frozen >= requested, "froze at " + frozen + " bytes, requested at " + requested);
            // The share of the freeze, as the test always asserted it: the latency is small against Main's fixed work.
            Assert.InRange((frozen - start) / ownMain, 0.35, 0.7);
            Assert.InRange((frozen - start) / (double)calMain, 0.4, 0.75);
        }

        [Fact]
        public void The_test_freeze_delay_is_between_the_recorded_request_and_the_freeze_and_the_role_shows_the_request_time()
        {
            string outFile = Temp("delay.jsonl");
            string capDir = Temp("captures-delay");
            var r = Proc.Run("dotnet", new[] { apps.InRun, "3000" },
                env: Proc.HookEnv("command", "inrun", outFile, ("DLA_ITER", "1"), ("INRUN_FINE", "4"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_CAPTURE_AT_MS", "300"), ("DLA_TEST_FREEZE_DELAY_MS", "45")), seconds: 120);
            Assert.True(r.Code == 0, r.Err);
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            JsonElement heap = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "heap");
            Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
            double requested = Num(heap, "requested_ms");
            double froze = Num(heap, "froze_at_ms");
            // The sleep is 45 ms; the stamps are whole milliseconds on two threads and a sleep can end a tick early, so 40 ms.
            double delayedGap = froze - requested;
            Assert.True(delayedGap >= 40, "requested " + requested + " ms, froze " + froze + " ms");
            // The role (and the note's request time, which the harness reads) is the time before the delay.
            Match role = Regex.Match(heap.GetProperty("role").GetString()!, @"taken in the run at (\d+) ms");
            Assert.True(role.Success, heap.GetProperty("role").GetString());
            Assert.Equal(Math.Round(requested), double.Parse(role.Groups[1].Value), 1);
            // Without the variable the two stamps are the request and the freeze a few ms apart (nothing was waited for).
            string plainOut = Temp("no-delay.jsonl");
            var p = Proc.Run("dotnet", new[] { apps.InRun, "3000" },
                env: Proc.HookEnv("command", "inrun", plainOut, ("DLA_ITER", "1"), ("INRUN_FINE", "4"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", Temp("captures-no-delay")), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_CAPTURE_AT_MS", "300")), seconds: 120);
            Assert.True(p.Code == 0, p.Err);
            JsonElement plain = Assert.Single(Assert.Single(Proc.Records(plainOut)).GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "heap");
            // The latency of the runtime's freeze varies with the load of the machine, so no fixed bound: the delayed
            // run's gap is the plain latency plus the delay, and so is larger than the plain one.
            Assert.True(Num(plain, "froze_at_ms") - Num(plain, "requested_ms") < delayedGap, plain + " against a gap of " + delayedGap + " ms");
        }

        [Fact]
        public void A_dump_only_process_ends_when_its_heap_dump_is_taken_and_writes_its_exit_record_and_saves_the_time_of_a_quadratic_app()
        {
            // Main's bytes grow with n and its time with n squared: half of the bytes come at about a quarter of the time.
            const string n = "6000";
            var full = Stopwatch.StartNew();
            var cal = Proc.Run("dotnet", new[] { apps.InRun },
                env: Proc.HookEnv("command", "inrun", Temp("quad-cal.jsonl"), ("DLA_ITER", "1"), ("INRUN_QUAD", n)), seconds: 240);
            full.Stop();
            Assert.True(cal.Code == 0, cal.Err);
            JsonElement calRec = Assert.Single(Proc.Records(Temp("quad-cal.jsonl")));
            long calMain = (long)(Num(calRec.GetProperty("values"), "dotnet.allocated_bytes") - Num(calRec, "main_start_bytes"));
            string outFile = Temp("quad-dump.jsonl");
            var only = Stopwatch.StartNew();
            var r = Proc.Run("dotnet", new[] { apps.InRun },
                env: Proc.HookEnv("command", "inrun", outFile, ("DLA_ITER", "1"), ("INRUN_QUAD", n),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", Temp("captures-quad")), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_CAPTURE_MAIN_MS", "1"), ("DLA_CAPTURE_MAIN_ALLOC", (calMain / 2).ToString()),
                    ("DLA_CAPTURE_CAL_MAIN_ALLOC", calMain.ToString()), ("DLA_CAPTURE_STOP_AFTER_DUMP", "1"), ("DLA_CAPTURE_DUMP_SCALE", "2")), seconds: 240);
            only.Stop();
            // The normal exit path: exit code 0 and the exit record is there, with the note of the heap capture.
            Assert.True(r.Code == 0, r.Err);
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            Assert.Equal("exit", rec.GetProperty("phase").GetString());
            JsonElement heap = Assert.Single(rec.GetProperty("captures").EnumerateArray(), c => c.GetProperty("kind").GetString() == "heap");
            Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
            Assert.True(heap.GetProperty("dump_only").GetBoolean());
            Assert.Equal(2, heap.GetProperty("dump_scale").GetInt64());
            Assert.False(heap.TryGetProperty("after_main", out _), heap.ToString());
            // The agent's clock at the stop: Main's time saved. (The wall time of the process also holds the start of the
            // runtime and the reading of the dump by the helper, which a full run with a heap capture has too.)
            double saved = Num(rec.GetProperty("in_run"), "end_ms");
            double whole = Num(calRec.GetProperty("in_run"), "end_ms");
            Assert.True(saved < whole * 0.5, "dump-only ended at " + saved + " ms, the full run at " + whole + " ms");
            Assert.True(only.Elapsed < full.Elapsed + TimeSpan.FromSeconds(3), "dump-only " + only.Elapsed + ", full run " + full.Elapsed);
        }

        private static string Limit(JsonElement rec, string part)
        {
            return Assert.Single(rec.GetProperty("limitations").EnumerateArray().Select(l => l.GetString()!), l => l.Contains(part));
        }

        [Fact]
        public void An_in_run_dump_through_the_runtime_records_the_bytes_allocated_when_it_froze_the_process()
        {
            // The app adds one array per pass and sleeps 1 ms: it does not catch up with a burst of arrays after the freeze (the
            // ticker does, which can look like allocation across the freeze when the witness is resumed late).
            string outFile = Temp("frozen.jsonl");
            string capDir = Temp("captures-frozen");
            var r = Proc.Run("dotnet", new[] { apps.InRun, "3000" },
                env: Proc.HookEnv("command", "inrun", outFile, ("DLA_ITER", "1"), ("INRUN_FINE", "4"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_CAPTURE_AT_MS", "100"), ("DLA_CAPTURE_AT_ALLOC", "500000"), ("DLA_CAPTURE_CAL_ALLOC", "1500000")), seconds: 120);
            Assert.True(r.Code == 0, r.Err);
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            JsonElement heap = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "heap");
            Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
            Assert.Contains("taken in the run at", heap.GetProperty("role").GetString()!);
            string req = Limit(rec, "bytes allocated when it was requested");
            long atRequest = long.Parse(Regex.Match(req, @"(\d+) bytes allocated when it was requested").Groups[1].Value);
            // When the freeze was not seen, the limitations say why (with the largest pause of the agent's clock).
            Assert.True(heap.TryGetProperty("alloc_frozen", out JsonElement frozenAt), string.Join(" | ", rec.GetProperty("limitations").EnumerateArray().Select(l => l.GetString())));
            long frozen = frozenAt.GetInt64();
            long own = rec.GetProperty("values").GetProperty("dotnet.allocated_bytes").GetInt64();
            Assert.True(atRequest <= frozen && frozen <= own, "at request " + atRequest + ", frozen " + frozen + ", record " + own);
            Assert.False(heap.TryGetProperty("after_main", out _), heap.ToString());
            Assert.Equal(1500000, heap.GetProperty("alloc_cal").GetInt64());
            long start = heap.GetProperty("alloc_start").GetInt64();
            Assert.InRange(start, 1, atRequest);
            string line = Limit(rec, "froze when the run had allocated");
            Assert.Contains(frozen + " bytes (the agent's clock stood still for ", line);
            Assert.DoesNotContain(rec.GetProperty("limitations").EnumerateArray(), l => l.GetString()!.Contains("freeze of the in-run heap dump was not seen"));
        }

        // The stand-in tool does not freeze the process, so whether the witness sees a pause of 30 ms or more
        // while the request is in flight depends on the machine (a loaded one stalls the witness thread). Two outcomes
        // are consistent: a pause was taken (flagged when bytes moved across it), or none reached 30 ms and the
        // freeze is said to be not seen.
        [Fact]
        public void An_in_run_dump_that_does_not_freeze_the_process_says_what_its_witness_saw_and_keeps_the_bytes_inside_the_request()
        {
            // A real dump of another process stands in for the one dotnet-dump would write; the stand-in tool
            // copies it and does not freeze the process it was asked about.
            string real = Temp("stand-in.dmp");
            var psi = new ProcessStartInfo("dotnet") { RedirectStandardOutput = true, RedirectStandardError = true, UseShellExecute = false };
            psi.ArgumentList.Add(apps.Ticker);
            psi.ArgumentList.Add("20000");
            using Process other = Process.Start(psi)!;
            try
            {
                Assert.StartsWith("T0=", other.StandardOutput.ReadLine());
                Thread.Sleep(500);
                var d = Proc.Run(Path.Combine(apps.Tools, "dotnet-dump"), new[] { "collect", "-p", other.Id.ToString(), "--type", "Heap", "-o", real },
                    env: new Dictionary<string, string?> { ["DOTNET_ROLL_FORWARD"] = "LatestMajor" }, seconds: 120);
                Assert.True(d.Code == 0 && File.Exists(real), d.Out + d.Err);
            }
            finally
            {
                if (!other.HasExited)
                {
                    other.Kill(true);
                }
                other.WaitForExit();
            }
            string outFile = Temp("not-frozen.jsonl");
            string capDir = Temp("captures-not-frozen");
            var r = Proc.Run("dotnet", new[] { apps.Ticker, "2000" },
                env: Proc.HookEnv("command", "ticker", outFile, ("DLA_ITER", "1"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_CAPTURE_AT_MS", "300"), ("DLA_CAPTURE_AT_ALLOC", "300000"), ("DLA_CAPTURE_CAL_ALLOC", "900000"),
                    ("DOTNET_EnableDiagnostics", "0"), ("SLEEPER_MS", "20"), ("SLEEPER_COPY", real)), seconds: 120);
            File.Delete(real);
            Assert.True(r.Code == 0, r.Err);
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            JsonElement heap = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "heap");
            Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
            Assert.Contains("taken in the run at", heap.GetProperty("role").GetString()!);
            Assert.Equal(900000, heap.GetProperty("alloc_cal").GetInt64());
            Assert.True(heap.TryGetProperty("alloc_start", out _), heap.ToString());
            string[] lines = rec.GetProperty("limitations").EnumerateArray().Select(l => l.GetString()!).ToArray();
            if (heap.TryGetProperty("alloc_frozen", out JsonElement frozenAt))
            {
                long frozen = frozenAt.GetInt64();
                string line = Assert.Single(lines, l => l.Contains("froze when the run had allocated"));
                Assert.Contains(frozen + " bytes (the agent's clock stood still for ", line);
                Assert.DoesNotContain(lines, l => l.Contains("freeze of the in-run heap dump was not seen"));
                string req = Limit(rec, "bytes allocated when it was requested");
                long atRequest = long.Parse(Regex.Match(req, @"(\d+) bytes allocated when it was requested").Groups[1].Value);
                long own = rec.GetProperty("values").GetProperty("dotnet.allocated_bytes").GetInt64();
                Assert.True(atRequest <= frozen && frozen <= own, "at request " + atRequest + ", frozen " + frozen + ", record " + own);
            }
            else
            {
                string notSeen = Assert.Single(lines, l => l.Contains("the freeze of the in-run heap dump was not seen ("));
                Assert.Matches(@"\((no pause of the agent's clock of 30 ms or more while it was written \(the largest was \d+ ms\)|the freeze witness did not start|the freeze witness did not stop within \d+ ms|the freeze witness failed: .+|the freeze witness stopped at its \d+ s limit .+)\); the dump series it belongs to is ordered by the points' n$", notSeen);
                Assert.DoesNotContain(lines, l => l.Contains("froze when the run had allocated"));
            }
        }

        [Fact]
        public void An_in_run_dump_frozen_after_Main_returned_is_marked_after_main()
        {
            // Main of the app returns at once and a foreground thread keeps the process alive: the dump asked for at 300 ms
            // is frozen after Main returned, so its note says so.
            string outFile = Temp("after-main.jsonl");
            string capDir = Temp("captures-after-main");
            var r = Proc.Run("dotnet", new[] { apps.MainExit, Temp("never-written-stop-file"), "3" },
                env: Proc.HookEnv("command", "mainexit", outFile, ("DLA_ITER", "1"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_CAPTURE_AT_MS", "300")), seconds: 120);
            Assert.True(r.Code == 0, r.Err);
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            JsonElement heap = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "heap");
            Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
            Assert.Contains("frozen after Main returned", heap.GetProperty("role").GetString()!);
            Assert.True(heap.TryGetProperty("after_main", out JsonElement am) && am.GetBoolean(), heap.ToString());
        }

        [Fact]
        public void An_exit_heap_capture_records_the_bytes_allocated_before_the_dump_started_and_echoes_the_calibration_bytes()
        {
            string outFile = Temp("exit-frozen.jsonl");
            string capDir = Temp("captures-exit-frozen");
            var r = Proc.Run("dotnet", new[] { apps.InRun, "10" },
                env: Proc.HookEnv("command", "inrun", outFile, ("DLA_ITER", "1"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.Tools), ("DLA_INRUN", "off"),
                    ("DLA_CAPTURE_CAL_ALLOC", "7654321")));
            Assert.True(r.Code == 0, r.Err);
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            JsonElement heap = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "heap");
            Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
            Assert.Equal(7654321, heap.GetProperty("alloc_cal").GetInt64());
            long frozen = heap.GetProperty("alloc_frozen").GetInt64();
            // The record's readings are taken before the captures start, so the bytes read right before the exit dump are not fewer.
            Assert.True(frozen >= rec.GetProperty("values").GetProperty("dotnet.allocated_bytes").GetInt64(), heap.ToString());
        }

        [Fact]
        public void With_DLA_CAPTURE_AT_ALLOC_a_small_target_is_requested_within_10_percent_of_it()
        {
            // The app adds 16 KB per millisecond, so 300 KB past what the runtime's start-up allocated is reached about
            // 20 ms after Main starts: before a request that is made ready in parallel with Main can go out (it was 435 KB to
            // 625 KB when requested, 45 to 108% over). The start-up hook makes the request ready before Main runs, and the
            // poll yields within 10% of the target. The start-up bytes differ by system (55 KB on Linux, 650 KB on the
            // Windows CI machines), so a first run reads them from the record and the target is 300 KB past them.
            // The fixture has just built a dozen apps: the build servers and their nodes keep the machine busy for a few
            // seconds, and a busy machine delays the poll of the request by several milliseconds (a request that was 2 to 4 ms
            // late was 10 to 25% over the target). The test starts the app on a quiet machine.
            Thread.Sleep(8000);
            long Run(string name, long target, out string line)
            {
                string outFile = Temp(name + ".jsonl");
                string capDir = Temp("captures-" + name);
                var r = Proc.Run("dotnet", new[] { apps.InRun, "3000" },
                    env: Proc.HookEnv("command", "inrun", outFile, ("DLA_ITER", "1"),
                        ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                        ("INRUN_FINE", "16"),
                        ("DLA_CAPTURE_AT_MS", "100"), ("DLA_CAPTURE_AT_ALLOC", target.ToString())), seconds: 120);
                Assert.True(r.Code == 0, r.Err);
                JsonElement rec = Assert.Single(Proc.Records(outFile));
                string[] lines = rec.GetProperty("limitations").EnumerateArray().Select(l => l.GetString()!).ToArray();
                line = Assert.Single(lines, l => l.Contains("bytes allocated when it was requested"));
                Match s = Regex.Match(line, @"set for when the run had allocated (\d+) bytes.* (\d+) bytes allocated before Main started");
                Assert.True(s.Success, line);
                Assert.Equal(target, long.Parse(s.Groups[1].Value));
                return long.Parse(s.Groups[2].Value);
            }
            long start = Run("at-alloc-start", 1, out string first);
            Assert.Contains("(the target was reached then)", first);
            long target = start + 300_000;
            long startAgain = Run("at-alloc-small", target, out string line);
            Assert.DoesNotContain("(the target was reached then)", line);
            Match m = Regex.Match(line, @" (\d+) bytes allocated when it was requested");
            Assert.True(m.Success, line);
            long at = long.Parse(m.Groups[1].Value);
            Assert.True(at >= target, "requested after " + at + " bytes, asked for " + target);
            // Measured from the target, not from this run's start-up bytes: those can differ from the first run's by a few
            // KB, and the target was set from the first run's.
            Assert.True(at - target <= 30_000, "requested after " + at + " bytes, asked for " + target + " (start-up " + startAgain + " bytes in this run, " + start + " in the first): more than 10% of the 300 KB over");
        }

        [Fact]
        public void With_DLA_CAPTURE_AT_ALLOC_a_run_that_reaches_the_bytes_before_the_clock_time_requests_at_once()
        {
            // The clock time is 1500 ms; the 1 MB is reached within about 100 ms. The request must not wait for the clock.
            const long target = 1_000_000;
            string outFile = Temp("at-alloc-early.jsonl");
            string capDir = Temp("captures-at-alloc-early");
            var r = Proc.Run("dotnet", new[] { apps.InRun, "3000" },
                env: Proc.HookEnv("command", "inrun", outFile, ("DLA_ITER", "1"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_CAPTURE_AT_MS", "1500"), ("DLA_CAPTURE_AT_ALLOC", target.ToString())), seconds: 120);
            Assert.True(r.Code == 0, r.Err);
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            JsonElement heap = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "heap");
            Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
            Match role = Regex.Match(heap.GetProperty("role").GetString()!, @"^heap graph .* taken in the run at (\d+) ms$");
            Assert.True(role.Success, heap.GetProperty("role").GetString());
            Assert.True(double.Parse(role.Groups[1].Value) < 1000, "requested at " + role.Groups[1].Value + " ms, the clock time was 1500 ms");
        }

        [Fact]
        public void With_DLA_CAPTURE_AT_ALLOC_the_gate_is_waited_for_from_the_time_the_bytes_were_reached()
        {
            // The clock time (100 ms) is long past when the 4 MB is reached, and the gate is held until 2500 ms (the app
            // reaches the bytes at about 200 ms on Linux and at about 1 s on macOS, where its sleeps of 10 ms last up to
            // 50 ms). The wait for the gate must run 50 ms from the time the bytes were reached, so the request goes out
            // about 50 ms after them, not 5 ms after them.
            const long target = 4_000_000;
            string outFile = Temp("at-alloc-gate.jsonl");
            string capDir = Temp("captures-at-alloc-gate");
            var r = Proc.Run("dotnet", new[] { apps.InRun, "3000" },
                env: Proc.HookEnv("command", "inrun", outFile, ("DLA_ITER", "1"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("INRUN_HOLD_GATE", "20,2500"),
                    ("DLA_CAPTURE_AT_MS", "100"), ("DLA_CAPTURE_AT_ALLOC", target.ToString())), seconds: 120);
            Assert.True(r.Code == 0, r.Err);
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            string[] lines = rec.GetProperty("limitations").EnumerateArray().Select(l => l.GetString()!).ToArray();
            Assert.Contains(lines, l => l.Contains("the collection gate was still held"));
            string line = Assert.Single(lines, l => l.Contains("bytes allocated when it was requested"));
            Match m = Regex.Match(line, @"set for when the run had allocated (\d+) bytes.* (\d+) bytes allocated when it was requested, the bytes reached at (\d+) ms, \d+ bytes allocated before Main started");
            Assert.True(m.Success, line);
            Assert.True(long.Parse(m.Groups[2].Value) >= target, line);
            string when = Assert.Single(lines, l => l.Contains("in-run heap dump requested at"));
            Match r2 = Regex.Match(when, @"requested at (\d+) ms");
            Assert.True(r2.Success, when);
            double waited = double.Parse(r2.Groups[1].Value) - double.Parse(m.Groups[3].Value);
            // A timed wait can end up to 4 ms early on Linux (the runtime's coarse tick), and both times are rounded.
            Assert.True(waited >= 44, "requested " + waited + " ms after the bytes were reached: the gate was not waited for 50 ms from then");
        }

        [Fact]
        public void With_DLA_CAPTURE_AT_MS_the_runtime_writes_the_heap_dump_at_that_time_and_no_tool_runs()
        {
            string outFile = Temp("at-runtime.jsonl");
            string capDir = Temp("captures-at-runtime");
            string mark = Temp("at-runtime.mark");
            var r = Proc.Run("dotnet", new[] { apps.Ticker, "3000" },
                env: Proc.HookEnv("command", "ticker", outFile, ("DLA_ITER", "1"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_CAPTURE_AT_MS", "1500"), ("SLEEPER_MARK", mark), ("SLEEPER_MS", "100")));
            Assert.True(r.Code == 0, r.Err);
            double t0 = T0(r.Out);
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            JsonElement heap = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "heap");
            Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
            Match role = Regex.Match(heap.GetProperty("role").GetString()!, @"^heap graph .* taken in the run at (\d+) ms$");
            Assert.True(role.Success, heap.GetProperty("role").GetString());
            // The role says when the request was sent: at the time asked for, not when the capture finished.
            double requested = double.Parse(role.Groups[1].Value);
            Assert.InRange(requested, 1500, 1500 + 250);
            // The dump is the runtime's own: the stand-in dotnet-dump never started.
            Assert.Empty(Lines(mark));
            Assert.Contains(rec.GetProperty("limitations").EnumerateArray(), l => l.GetString()!.Contains("through the runtime's own diagnostics endpoint"));
            // The list held by a local of Main has one array per ms up to the freeze: its size says when the heap was frozen.
            string file = Directory.GetFiles(capDir, "dotnet-1.heap.json", SearchOption.AllDirectories).Single();
            using JsonDocument doc = JsonDocument.Parse(File.ReadAllText(file));
            JsonElement via = doc.RootElement.GetProperty("via_holders").EnumerateArray().Single(v => v.GetProperty("key").GetString() == "field:Bag.Items");
            double items = via.GetProperty("retained").GetInt64() / 1024.0;
            double frozen = t0 + items;
            Assert.True(frozen >= requested - 30 && frozen <= requested + 400, "request at " + requested + " ms, heap frozen at " + frozen + " ms (T0 " + t0 + ", " + items + " items)");
            Assert.All(Directory.GetFiles(capDir, "*", SearchOption.AllDirectories), f => Assert.True(f.EndsWith("dotnet-1.heap.json"), "left behind: " + f));
        }

        [Fact]
        public void Dumps_taken_while_Main_runs_inside_the_runtime_still_name_the_field_of_the_local()
        {
            // Main copies arrays of references and allocates, so most of its time is spent in runtime helpers. A dump
            // the runtime writes then freezes it inside one, where the stack walk finds no frame of the program, and
            // the list that a local of Main holds is reached only through a scan of the stack memory. Measured before
            // the scan existed: every one of eight such dumps lacked the via holder.
            var retained = new List<long>();
            var scannedRuns = new List<int>();
            int[] at = { 150, 250, 350, 450, 550, 650, 750, 850, 950, 1050, 1150, 1250 };
            for (int i = 0; i < at.Length; i++)
            {
                string outFile = Temp("scan-" + i + ".jsonl");
                string capDir = Temp("captures-scan-" + i);
                var r = Proc.Run("dotnet", new[] { apps.Scanner, "1600" },
                    env: Proc.HookEnv("command", "scanner", outFile, ("DLA_ITER", "1"),
                        ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                        ("DLA_CAPTURE_AT_MS", at[i].ToString())), seconds: 120);
                Assert.True(r.Code == 0, r.Err);
                JsonElement rec = Assert.Single(Proc.Records(outFile));
                JsonElement heap = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "heap");
                Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
                string file = Directory.GetFiles(capDir, "dotnet-1.heap.json", SearchOption.AllDirectories).Single();
                using JsonDocument doc = JsonDocument.Parse(File.ReadAllText(file));
                JsonElement walk = doc.RootElement.GetProperty("stack_walk");
                Assert.True(walk.GetProperty("complete").GetBoolean(), "dump " + i + ": " + walk);
                if (walk.GetProperty("scanned").GetArrayLength() > 0)
                {
                    scannedRuns.Add(i);
                    Assert.Contains(rec.GetProperty("limitations").EnumerateArray(), l => l.GetString()!.Contains("read by a scan of its stack"));
                    Assert.Contains(doc.RootElement.GetProperty("notes").EnumerateArray(), n => n.GetString()!.StartsWith("conservative stack scan of managed-"));
                }
                var vias = doc.RootElement.GetProperty("via_holders").EnumerateArray().ToList();
                JsonElement via = vias.SingleOrDefault(v => v.GetProperty("key").GetString() == "field:Bag.Items");
                Assert.True(via.ValueKind == JsonValueKind.Object, "dump " + i + " (asked at " + at[i] + " ms, scanned " + walk.GetProperty("scanned").GetArrayLength() + " thread(s)) has no field:Bag.Items among " + string.Join(", ", vias.Select(v => v.GetProperty("key").GetString())));
                Assert.Equal("instance", via.GetProperty("kind").GetString());
                retained.Add(via.GetProperty("retained").GetInt64());
                Assert.All(Directory.GetFiles(capDir, "*", SearchOption.AllDirectories), f => Assert.True(f.EndsWith("dotnet-1.heap.json"), "left behind: " + f));
            }
            // Each 1 KB array is kept: the size follows the time the heap was frozen at, so it grows with the time asked for.
            Assert.All(retained, x => Assert.True(x >= 100L * 1024, "retained " + string.Join(", ", retained)));
            long early = retained.Take(4).Sum();
            long late = retained.Skip(8).Sum();
            Assert.True(late > 2 * early, "retained " + string.Join(", ", retained));
            Assert.True(scannedRuns.Count > 0, "no dump was read by the scan: the app did not stay in runtime code, so this test shows nothing");
        }

        /// <summary>The seconds a raw ProcessInfo request to the runtime's diagnostics endpoint of <paramref name="pid"/> takes to be answered.</summary>
        private static double DiagnosticsAnswerSeconds(int pid)
        {
            byte[] msg = new byte[20];
            Encoding.ASCII.GetBytes("DOTNET_IPC_V1\0").CopyTo(msg, 0);
            msg[14] = 20;
            msg[16] = 4; // command set: process
            msg[17] = 0; // command: process info
            var clock = Stopwatch.StartNew();
            System.IO.Stream s;
            if (OperatingSystem.IsWindows())
            {
                var pipe = new System.IO.Pipes.NamedPipeClientStream(".", "dotnet-diagnostic-" + pid, System.IO.Pipes.PipeDirection.InOut);
                pipe.Connect(30000);
                s = pipe;
            }
            else
            {
                // A process that was killed leaves its socket behind, and a later process can get its pid: the newest
                // socket is the live one (the agent picks it the same way).
                string file = Directory.GetFiles(Path.GetTempPath(), "dotnet-diagnostic-" + pid + "-*-socket")
                    .OrderByDescending(File.GetLastWriteTimeUtc).First();
                var sock = new System.Net.Sockets.Socket(System.Net.Sockets.AddressFamily.Unix, System.Net.Sockets.SocketType.Stream, System.Net.Sockets.ProtocolType.Unspecified);
                sock.Connect(new System.Net.Sockets.UnixDomainSocketEndPoint(file));
                s = new System.Net.Sockets.NetworkStream(sock, true);
            }
            using (s)
            {
                s.Write(msg, 0, msg.Length);
                s.Flush();
                byte[] head = new byte[20];
                int got = 0;
                while (got < head.Length)
                {
                    int n = s.Read(head, got, head.Length - got);
                    Assert.True(n > 0, "the runtime closed the connection");
                    got += n;
                }
            }
            return clock.Elapsed.TotalSeconds;
        }

        [Fact]
        public void The_agent_does_not_hold_the_runtime_diagnostics_connection_while_it_waits_for_the_capture_time()
        {
            string outFile = Temp("at-idle.jsonl");
            string capDir = Temp("captures-at-idle");
            var env = Proc.HookEnv("command", "ticker", outFile, ("DLA_ITER", "1"),
                ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                ("DLA_CAPTURE_AT_MS", "6000"), ("DOTNET_CLI_TELEMETRY_OPTOUT", "1"), ("DOTNET_NOLOGO", "1"));
            var psi = new ProcessStartInfo("dotnet") { RedirectStandardOutput = true, RedirectStandardError = true, UseShellExecute = false };
            psi.ArgumentList.Add(apps.Ticker);
            psi.ArgumentList.Add("7000");
            foreach (string key in psi.Environment.Keys.Where(k => k.StartsWith("DLA_", StringComparison.Ordinal)).ToList())
            {
                psi.Environment.Remove(key);
            }
            foreach (var kv in env)
            {
                psi.Environment[kv.Key] = kv.Value;
            }
            using Process p = Process.Start(psi)!;
            try
            {
                Assert.StartsWith("T0=", p.StandardOutput.ReadLine());
                // Another diagnostics tool (a counter or a trace) asks at about 1.5 s: the request waits for the
                // connection the agent holds, if it holds one, until the capture at 6 s.
                Thread.Sleep(1500);
                double seconds = DiagnosticsAnswerSeconds(p.Id);
                Assert.True(seconds < 2, "a second diagnostics client waited " + seconds + " s");
            }
            finally
            {
                if (!p.HasExited)
                {
                    p.Kill(true);
                }
                p.WaitForExit();
            }
        }

        [Fact]
        public void When_the_runtime_endpoint_is_missing_dotnet_dump_is_the_fallback_and_the_notes_say_so()
        {
            string outFile = Temp("at-fallback.jsonl");
            string capDir = Temp("captures-at-fallback");
            string mark = Temp("at-fallback.mark");
            var r = Proc.Run("dotnet", new[] { apps.Ticker, "1200" },
                env: Proc.HookEnv("command", "ticker", outFile, ("DLA_ITER", "1"),
                    ("DLA_CAPTURE", "heap,histogram"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_CAPTURE_AT_MS", "400"), ("DOTNET_EnableDiagnostics", "0"), ("SLEEPER_MARK", mark), ("SLEEPER_MS", "100")));
            Assert.True(r.Code == 0, r.Err);
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            string[] limits = rec.GetProperty("limitations").EnumerateArray().Select(l => l.GetString()!).ToArray();
            Assert.Contains(limits, l => l.Contains("the runtime's own diagnostics endpoint did not write the dump") && l.Contains("dotnet-dump collect is used instead"));
            // The tool was asked once, in the run; its failure is a note, not a lie in a role.
            Assert.Contains(Lines(mark), l => l.StartsWith("dotnet-dump "));
            Assert.Contains(limits, l => l.Contains("dotnet-dump collect exited 1"));
            // The heap capture is the exit capture (createdump needs no port) and says what it cannot see.
            JsonElement heap = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "heap");
            Assert.False(heap.TryGetProperty("error", out JsonElement herr), herr.ToString());
            Assert.DoesNotContain("in the run", heap.GetProperty("role").GetString()!);
            Assert.Contains(limits, l => l.Contains("exit capture and cannot see objects held by locals of Main"));
            // A histogram that failed while Main ran does not get the hint about the closed port.
            JsonElement hist = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "histogram");
            Assert.True(hist.TryGetProperty("error", out JsonElement hist_err));
            Assert.DoesNotContain("closes its diagnostics port", hist_err.GetString()!);
        }

        [Fact]
        public void No_histogram_round_starts_after_the_exit_path_began()
        {
            string outFile = Temp("at-late-round.jsonl");
            string capDir = Temp("captures-at-late-round");
            string mark = Temp("at-late-round.mark");
            // The dump tool fails after 1.5 s; Main ends at 0.5 s. The exit path is waiting by then.
            var r = Proc.Run("dotnet", new[] { apps.Ticker, "500" },
                env: Proc.HookEnv("command", "ticker", outFile, ("DLA_ITER", "1"),
                    ("DLA_CAPTURE", "heap,histogram"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_CAPTURE_AT_MS", "200"), ("DOTNET_EnableDiagnostics", "0"), ("SLEEPER_MARK", mark), ("SLEEPER_MS", "1500")));
            Assert.True(r.Code == 0, r.Err);
            Proc.Records(outFile);
            // No gcdump at all: no round starts after the exit path began, and the exit record does not try one.
            Assert.DoesNotContain(Lines(mark), l => l.StartsWith("dotnet-gcdump "));
        }

        [Fact]
        public void Without_an_in_run_histogram_the_exit_record_starts_no_gcdump_and_says_why()
        {
            string outFile = Temp("hist-exit.jsonl");
            string capDir = Temp("captures-hist-exit");
            string mark = Temp("hist-exit.mark");
            var clock = Stopwatch.StartNew();
            // No in-run capture, and a stand-in tool that would run for two minutes: a gcdump started at exit
            // would hold the exit (on Windows the real one once did not return in 300 s).
            var r = Proc.Run("dotnet", new[] { apps.Ticker, "300" },
                env: Proc.HookEnv("command", "ticker", outFile, ("DLA_ITER", "1"),
                    ("DLA_CAPTURE", "histogram"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_INRUN", "off"), ("SLEEPER_MARK", mark), ("SLEEPER_MS", "120000")));
            double seconds = clock.Elapsed.TotalSeconds;
            Assert.True(r.Code == 0, r.Err);
            Assert.True(seconds < 30, "the run took " + seconds + " s");
            Assert.DoesNotContain(Lines(mark), l => l.StartsWith("dotnet-gcdump "));
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            JsonElement hist = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "histogram");
            Assert.Contains("closes its diagnostics port before the exit handlers run", hist.GetProperty("error").GetString()!);
            Assert.Contains(rec.GetProperty("limitations").EnumerateArray(), l => l.GetString()!.Contains("none is taken at exit"));
        }

        [Fact]
        public void The_phase_file_names_the_exit_step_and_the_tool_that_runs()
        {
            string outFile = Temp("phase.jsonl");
            string capDir = Temp("captures-phase");
            string mark = Temp("phase.mark");
            string phaseFile = outFile + ".phase";
            var seen = new List<string>();
            using var stop = new CancellationTokenSource();
            // The diagnostics endpoint is off, so the in-run heap dump at 200 ms goes through the stand-in dotnet-dump,
            // which takes 1.5 s: it is still running when the 600 ms of Main end. The exit heap capture then starts
            // the runtime's own dump writer.
            Task watch = Task.Run(() =>
            {
                while (!stop.IsCancellationRequested)
                {
                    try
                    {
                        // Read as a harness does: sharing writing, so that a read never makes the agent's write fail.
                        string line;
                        using (var f = new FileStream(phaseFile, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete))
                        using (var reader = new StreamReader(f))
                        {
                            line = reader.ReadToEnd().Trim();
                        }
                        if (line.Length > 0 && (seen.Count == 0 || seen[^1] != line))
                        {
                            seen.Add(line);
                        }
                    }
                    catch (IOException)
                    {
                    }
                    Thread.Sleep(20);
                }
            });
            var r = Proc.Run("dotnet", new[] { apps.Ticker, "600" },
                env: Proc.HookEnv("command", "ticker", outFile, ("DLA_ITER", "1"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_CAPTURE_AT_MS", "200"), ("DOTNET_EnableDiagnostics", "0"), ("SLEEPER_MARK", mark), ("SLEEPER_MS", "1500")));
            stop.Cancel();
            watch.Wait();
            Assert.True(r.Code == 0, r.Err);
            Assert.Single(Proc.Records(outFile));
            string all = string.Join(" | ", seen);
            Assert.Matches(@"^exit: the exit record is written \(at \d+ ms\)$", File.ReadAllText(phaseFile).Trim());
            Assert.Contains(seen, l => l.StartsWith("running dotnet-dump collect (in-run capture) (at "));
            // The steps come in the order they run: the wait for the in-run capture (about a second), the dump writer
            // and the helper that reads its dump (hundreds of ms each).
            int wait = seen.FindIndex(l => l.StartsWith("exit: waiting for the in-run capture to end"));
            int tool = seen.FindIndex(l => l.StartsWith("running createdump --withheap (at ") && l.EndsWith(" ms)"));
            int helper = seen.FindIndex(l => l.StartsWith("running dotnet DlaDotnetTools.dll heap (at "));
            Assert.True(wait >= 0 && wait < tool && tool < helper, "phases seen: " + all);
            // The steps of the record before the tool (readings, probes, coverage) take a few ms and can fall between
            // two reads (on a CI machine all of them did); a step that was read is in its place.
            int record = seen.FindIndex(l => l.StartsWith("exit record 1: "));
            Assert.True(record < 0 || (wait < record && record < tool), "phases seen: " + all);
        }

        [Fact]
        public void The_exit_waits_a_bounded_time_for_a_capture_that_does_not_finish_and_ends_its_tool()
        {
            string outFile = Temp("at-stuck.jsonl");
            string capDir = Temp("captures-at-stuck");
            string mark = Temp("at-stuck.mark");
            var clock = Stopwatch.StartNew();
            var r = Proc.Run("dotnet", new[] { apps.Ticker, "500" },
                env: Proc.HookEnv("command", "ticker", outFile, ("DLA_ITER", "1"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_CAPTURE_AT_MS", "200"), ("DOTNET_EnableDiagnostics", "0"), ("SLEEPER_MARK", mark), ("SLEEPER_MS", "120000"),
                    ("DLA_CAPTURE_EXIT_GRACE_MS", "2000")));
            double seconds = clock.Elapsed.TotalSeconds;
            Assert.True(r.Code == 0, r.Err);
            // Start-up and Main take about a second; the wait for the tool is the 2 s asked for, not more.
            Assert.True(seconds < 6.5, "the run took " + seconds + " s");
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            Assert.Contains(rec.GetProperty("limitations").EnumerateArray(), l => l.GetString()!.Contains("still running 1000 ms after the exit began"));
            // The tool was ended: its process is gone.
            int pid = int.Parse(Lines(mark).Single(l => l.StartsWith("dotnet-dump ")).Split(' ')[1]);
            bool alive;
            try
            {
                using Process p = Process.GetProcessById(pid);
                alive = !p.HasExited;
            }
            catch (ArgumentException)
            {
                alive = false;
            }
            Assert.False(alive, "the stand-in tool " + pid + " is still running");
        }

        [Fact]
        public void Main_ending_while_the_runtime_writes_the_dump_leaves_a_whole_capture_and_no_half_file()
        {
            string outFile = Temp("at-ends.jsonl");
            string capDir = Temp("captures-at-ends");
            var clock = Stopwatch.StartNew();
            // 150 MB held by Main: the dump takes a while, and Main ends 30 ms after the request.
            var r = Proc.Run("dotnet", new[] { apps.Ticker, "1500", "150" },
                env: Proc.HookEnv("command", "ticker", outFile, ("DLA_ITER", "1"),
                    ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                    ("DLA_CAPTURE_AT_MS", "1450")));
            double seconds = clock.Elapsed.TotalSeconds;
            Assert.True(r.Code == 0, r.Err);
            Assert.True(seconds < 20, "the run took " + seconds + " s");
            JsonElement rec = Assert.Single(Proc.Records(outFile));
            JsonElement heap = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "heap");
            Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
            Assert.Contains("heap graph", heap.GetProperty("role").GetString()!);
            Assert.All(Directory.GetFiles(capDir, "*", SearchOption.AllDirectories), f => Assert.True(f.EndsWith("dotnet-1.heap.json"), "left behind: " + f));
        }

        [Fact]
        public void The_exit_does_not_wait_for_the_sampler_when_the_finalizer_queue_is_long()
        {
            // Without the fix the exit handler waited 15 s for a sampler that waited for the finalizers.
            // The stall depends on where the sampler is when Main returns, so the run is repeated.
            for (int i = 0; i < 5; i++)
            {
                string outFile = Temp("stall-" + i + ".jsonl");
                var clock = Stopwatch.StartNew();
                var r = Proc.Run("dotnet", new[] { apps.Stall, "800" },
                    env: Proc.HookEnv("command", "stall", outFile, ("DLA_ITER", "1")), seconds: 60);
                double seconds = clock.Elapsed.TotalSeconds;
                Assert.True(r.Code == 0, r.Err);
                Assert.True(seconds < 5, "run " + i + " took " + seconds + " s for 0.8 s of Main");
                Assert.Single(Proc.Records(outFile));
            }
        }

        [Fact]
        public void A_sample_waiting_for_slow_finalizers_does_not_hold_up_the_dump_request()
        {
            // The sampler waits seconds for the finalizers of this app. It holds the collection gate only around
            // its collections, so the request at 450 ms is sent on time. Before, the capture thread waited for the
            // gate without a bound: none of eight runs had an in-run dump and each took 6.9 s for 0.9 s of Main.
            for (int i = 0; i < 4; i++)
            {
                string outFile = Temp("stall-at-" + i + ".jsonl");
                string capDir = Temp("captures-stall-at-" + i);
                var clock = Stopwatch.StartNew();
                var r = Proc.Run("dotnet", new[] { apps.Stall, "900" },
                    env: Proc.HookEnv("command", "stall", outFile, ("DLA_ITER", "1"),
                        ("DLA_CAPTURE", "heap"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", apps.FakeTools),
                        ("DLA_CAPTURE_AT_MS", "450")), seconds: 60);
                double seconds = clock.Elapsed.TotalSeconds;
                Assert.True(r.Code == 0, r.Err);
                Assert.True(seconds < 3, "run " + i + " took " + seconds + " s for 0.9 s of Main");
                JsonElement rec = Proc.Records(outFile).Last(x => x.TryGetProperty("captures", out _));
                JsonElement heap = Assert.Single(rec.GetProperty("captures").EnumerateArray(), n => n.GetProperty("kind").GetString() == "heap");
                Assert.False(heap.TryGetProperty("error", out JsonElement err), err.ToString());
                Match role = Regex.Match(heap.GetProperty("role").GetString()!, @"taken in the run at (\d+) ms$");
                Assert.True(role.Success, "run " + i + ": " + heap.GetProperty("role").GetString());
                Assert.InRange(double.Parse(role.Groups[1].Value), 450, 450 + 100);
            }
        }

        [Fact]
        public void Missing_diagnostic_tools_are_named_in_the_capture_note_with_the_install_hint()
        {
            string outFile = Temp("capture.jsonl");
            string capDir = Temp("captures");
            string tools = Temp("no-tools");
            Directory.CreateDirectory(tools);
            var r = Proc.Run("dotnet", new[] { apps.Driver },
                env: Proc.HookEnv("driver", "DlaDriver", outFile,
                    ("DLA_ROUNDS", "2"), ("DLA_WARMUP", "0"), ("DLA_STEP", "5"),
                    ("DLA_CAPTURE", "histogram,heap,alloc"), ("DLA_CAPTURE_DIR", capDir), ("DLA_DOTNET_TOOLS", tools)));
            Assert.True(r.Code == 0, r.Err);
            List<JsonElement> recs = Proc.Records(outFile);
            var notes = recs.SelectMany(x => x.TryGetProperty("captures", out JsonElement c) ? c.EnumerateArray() : Enumerable.Empty<JsonElement>()).ToList();
            Assert.Contains(notes, n => n.GetProperty("kind").GetString() == "histogram" && n.GetProperty("error").GetString()!.Contains("dla install dotnet-diagnostics"));
            Assert.Contains(notes, n => n.GetProperty("kind").GetString() == "heap" && n.GetProperty("error").GetString()!.Contains("dla install dotnet-diagnostics"));
            // The allocation note comes once, at the last checkpoint, with no error and no size.
            var alloc = notes.Where(n => n.GetProperty("kind").GetString() == "alloc").ToList();
            Assert.Single(alloc);
            Assert.False(alloc[0].TryGetProperty("error", out _));
        }

        [Fact]
        public void A_v3_test_executable_gives_exit_code_1_with_a_failing_test_and_0_without()
        {
            var pass = Proc.Run("dotnet", new[] { apps.V3 });
            Assert.Equal(0, pass.Code);
            var fail = Proc.Run("dotnet", new[] { apps.V3 }, env: new Dictionary<string, string?> { ["DLA_APP_FAIL"] = "1" });
            Assert.Equal(1, fail.Code);
        }

        [Fact]
        public void The_v3_hook_runs_the_test_executable_again_every_round_and_counts_failed_units()
        {
            string outFile = Temp("v3.jsonl");
            var r = Proc.Run("dotnet", new[] { apps.V3 },
                env: Proc.HookEnv("testloop", "Xunit3App", outFile, ("DLA_ROUNDS", "3"), ("DLA_WARMUP", "1")));
            Assert.Equal(0, r.Code);
            List<JsonElement> recs = Proc.Records(outFile);
            Assert.Equal(4, recs.Count);
            long[] heap = recs.Select(x => x.GetProperty("values").GetProperty("dotnet.heap_used").GetInt64()).ToArray();
            for (int i = 1; i < heap.Length; i++)
            {
                Assert.True(heap[i] > heap[i - 1] + 4 * 1024 * 1024, "heap_used " + string.Join(",", heap));
            }
            Assert.Equal(new long[] { 1, 2, 3, 4 }, recs.Select(x => x.GetProperty("x").GetInt64()).ToArray());
            Assert.Contains("DLA-DOTNET summary: units=4 tests_run=20 aborted=0 skipped=0 failed_units=0 first_failure=none", r.Err);

            string failFile = Temp("v3-fail.jsonl");
            var f = Proc.Run("dotnet", new[] { apps.V3 },
                env: Proc.HookEnv("testloop", "Xunit3App", failFile, ("DLA_ROUNDS", "2"), ("DLA_APP_FAIL", "1")));
            Assert.Equal(0, f.Code);
            Assert.Equal(2, Proc.Records(failFile).Count);
            Assert.Matches(new Regex(@"DLA-DOTNET summary: units=2 tests_run=10 aborted=0 skipped=0 failed_units=2 first_failure=LeakTests\.Fifth"), f.Err);

            var none = Proc.Run("dotnet", new[] { apps.V3 }, env: Proc.HookEnv("testloop", "Xunit3App", Temp("v3-none.jsonl")));
            Assert.Equal(3, none.Code);
            Assert.StartsWith("DLA-DOTNET cannot run", none.Err.TrimStart());
        }

        [Fact]
        public void The_v2_loop_runs_the_suite_every_round_and_prints_the_summary_line()
        {
            string outFile = Temp("v2.jsonl");
            var r = Proc.Run("dotnet", new[] { apps.Loop2 },
                env: Proc.HookEnv("driver", "DlaDriver", outFile, ("DLA_TEST_ASSEMBLY", apps.Loop2Tests), ("DLA_ROUNDS", "3"), ("DLA_WARMUP", "1")));
            Assert.True(r.Code == 0, "exit " + r.Code + ": " + r.Err);
            List<JsonElement> recs = Proc.Records(outFile);
            Assert.Equal(4, recs.Count);
            Assert.All(recs, x => Assert.True(x.GetProperty("gc_forced").GetBoolean()));
            long[] heap = recs.Select(x => x.GetProperty("values").GetProperty("dotnet.heap_used").GetInt64()).ToArray();
            for (int i = 1; i < heap.Length; i++)
            {
                Assert.True(heap[i] > heap[i - 1] + 4 * 1024 * 1024, "heap_used " + string.Join(",", heap));
            }
            Assert.Contains("DLA-DOTNET summary: units=4 tests_run=20 aborted=0 skipped=0 failed_units=0 first_failure=none", r.Err);

            // A failing test makes the unit failed and the series is still written.
            string failFile = Temp("v2-fail.jsonl");
            var f = Proc.Run("dotnet", new[] { apps.Loop2, apps.Loop2Tests },
                env: Proc.HookEnv("driver", "DlaDriver", failFile, ("DLA_ROUNDS", "2"), ("DLA_WARMUP", "0"), ("DLA_APP_FAIL", "1")));
            Assert.Equal(0, f.Code);
            Assert.Equal(2, Proc.Records(failFile).Count);
            Assert.Contains("failed_units=2", f.Err);

            // No test assembly: the loop cannot run.
            var none = Proc.Run("dotnet", new[] { apps.Loop2 }, env: Proc.HookEnv("driver", "DlaDriver", Temp("v2-none.jsonl")));
            Assert.Equal(3, none.Code);
            Assert.Contains("DLA-DOTNET cannot run: no test assembly", none.Err);
        }
    }
}
