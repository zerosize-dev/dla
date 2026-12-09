using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Text;
using System.Text.Json;
using System.Threading;
using DlaDotnetTools;
using Xunit;

namespace DlaDotnet.Tests
{
    /// <summary>Takes two real heap dumps of an app whose Main holds a growing list in an instance field of a local, and reads
    /// them with the helper. No static refers to the list, so the helper must name the field in a via holder.</summary>
    public class ViaHolderTests
    {
        private const string DumpToolVersion = "10.0.750501";

        [Fact]
        public void A_list_held_by_a_local_of_Main_is_a_via_holder_that_grows()
        {
            string root = Path.Combine(Path.GetTempPath(), "dla-via-" + Guid.NewGuid().ToString("N"));
            Directory.CreateDirectory(root);
            Process? app = null;
            try
            {
                string harness = Proc.HarnessRoot();
                var rollForward = new Dictionary<string, string?> { ["DOTNET_ROLL_FORWARD"] = "LatestMajor" };

                string tools = Path.Combine(root, "tools");
                var install = Proc.Run("dotnet", new[] { "tool", "install", "--tool-path", tools, "dotnet-dump", "--version", DumpToolVersion }, env: rollForward);
                Assert.True(install.Code == 0, "tool install failed:\n" + install.Out + install.Err);

                string src = Path.Combine(root, "src");
                Proc.CopyTree(Path.Combine(harness, "tests", "apps", "viaholder"), src);
                string appOut = Path.Combine(root, "app");
                Proc.Build(src, appOut);

                string shortTmp = Directory.CreateTempSubdirectory("d").FullName;
                string stopFile = Path.Combine(root, "stop");
                var psi = new ProcessStartInfo("dotnet")
                {
                    RedirectStandardOutput = true,
                    UseShellExecute = false,
                    CreateNoWindow = true,
                };
                psi.ArgumentList.Add(Path.Combine(appOut, "viaholder.dll"));
                psi.ArgumentList.Add(stopFile);
                psi.ArgumentList.Add("120");
                psi.Environment["TMPDIR"] = shortTmp;
                psi.Environment["DOTNET_ROLL_FORWARD"] = "LatestMajor";
                psi.Environment["DOTNET_CLI_TELEMETRY_OPTOUT"] = "1";
                psi.Environment["DOTNET_NOLOGO"] = "1";
                app = Process.Start(psi)!;
                var firstLine = app.StandardOutput.ReadLineAsync();
                Assert.True(firstLine.Wait(TimeSpan.FromSeconds(60)), "the app printed no PID within 60 s");
                string line = firstLine.Result ?? "";
                Assert.StartsWith("PID=", line);
                string pid = line.Substring(4).Trim();

                var retained = new List<long>();
                var paths = new List<string>();
                for (int round = 0; round < 2; round++)
                {
                    if (round > 0)
                    {
                        Thread.Sleep(1500);
                    }
                    string dump = Path.Combine(root, "via" + round + ".dmp");
                    var collect = Proc.Run(Path.Combine(tools, "dotnet-dump"),
                        new[] { "collect", "-p", pid, "--type", "Heap", "-o", dump },
                        env: new Dictionary<string, string?> { ["TMPDIR"] = shortTmp, ["DOTNET_ROLL_FORWARD"] = "LatestMajor" });
                    Assert.True(collect.Code == 0, "dump collect failed:\n" + collect.Out + collect.Err);
                    var stdout = new MemoryStream();
                    var stderr = new StringWriter();
                    int code = Program.Run(new[] { "heap", dump }, stdout, stderr);
                    Assert.True(code == 0, "heap failed: " + stderr);
                    File.Delete(dump);

                    using var doc = JsonDocument.Parse(Encoding.UTF8.GetString(stdout.ToArray()));
                    var via = doc.RootElement.TryGetProperty("via_holders", out var arr) ? arr.EnumerateArray().ToList() : new List<JsonElement>();
                    var v = via.FirstOrDefault(x => x.GetProperty("key").GetString() == "field:Bag.Items");
                    Assert.True(v.ValueKind == JsonValueKind.Object, "no field:Bag.Items among " + string.Join(", ", via.Select(x => x.GetProperty("key").GetString())));
                    Assert.Equal("instance", v.GetProperty("kind").GetString());
                    Assert.Equal("Bag", v.GetProperty("owner_class").GetString());
                    Assert.Equal("Items", v.GetProperty("field").GetString());
                    retained.Add(v.GetProperty("retained").GetInt64());
                    paths.Add(string.Join(" | ", v.GetProperty("path").EnumerateArray().Select(x => x.GetString())));
                }
                File.WriteAllText(stopFile, "stop");

                Assert.True(retained[0] >= 2000L * 512, "retained " + retained[0]);
                Assert.True(retained[1] > retained[0] + 1000L * 512, "retained did not grow: " + retained[0] + " then " + retained[1]);
                Assert.Contains("Bag.Items", paths[1]);
            }
            finally
            {
                if (app != null)
                {
                    try
                    {
                        File.WriteAllText(Path.Combine(root, "stop"), "stop");
                        if (!app.WaitForExit(30000))
                        {
                            app.Kill(true);
                        }
                    }
                    catch (Exception)
                    {
                    }
                    app.Dispose();
                }
                try
                {
                    Directory.Delete(root, true);
                }
                catch (Exception)
                {
                }
            }
        }

        [Fact]
        public void A_cycle_of_locals_is_named_from_the_event_that_holds_the_set()
        {
            string root = Path.Combine(Path.GetTempPath(), "dla-via-" + Guid.NewGuid().ToString("N"));
            Directory.CreateDirectory(root);
            Process? app = null;
            try
            {
                string harness = Proc.HarnessRoot();
                var rollForward = new Dictionary<string, string?> { ["DOTNET_ROLL_FORWARD"] = "LatestMajor" };

                string tools = Path.Combine(root, "tools");
                var install = Proc.Run("dotnet", new[] { "tool", "install", "--tool-path", tools, "dotnet-dump", "--version", DumpToolVersion }, env: rollForward);
                Assert.True(install.Code == 0, "tool install failed:\n" + install.Out + install.Err);

                string src = Path.Combine(root, "src");
                Proc.CopyTree(Path.Combine(harness, "tests", "apps", "viacycle"), src);
                string appOut = Path.Combine(root, "app");
                Proc.Build(src, appOut);

                string shortTmp = Directory.CreateTempSubdirectory("d").FullName;
                string stopFile = Path.Combine(root, "stop");
                var psi = new ProcessStartInfo("dotnet")
                {
                    RedirectStandardOutput = true,
                    UseShellExecute = false,
                    CreateNoWindow = true,
                };
                psi.ArgumentList.Add(Path.Combine(appOut, "viacycle.dll"));
                psi.ArgumentList.Add(stopFile);
                psi.ArgumentList.Add("120");
                psi.Environment["TMPDIR"] = shortTmp;
                psi.Environment["DOTNET_ROLL_FORWARD"] = "LatestMajor";
                psi.Environment["DOTNET_CLI_TELEMETRY_OPTOUT"] = "1";
                psi.Environment["DOTNET_NOLOGO"] = "1";
                app = Process.Start(psi)!;
                var firstLine = app.StandardOutput.ReadLineAsync();
                Assert.True(firstLine.Wait(TimeSpan.FromSeconds(60)), "the app printed no PID within 60 s");
                string line = firstLine.Result ?? "";
                Assert.StartsWith("PID=", line);
                string pid = line.Substring(4).Trim();

                var retained = new List<long>();
                var paths = new List<string>();
                for (int round = 0; round < 2; round++)
                {
                    if (round > 0)
                    {
                        Thread.Sleep(1500);
                    }
                    string dump = Path.Combine(root, "via" + round + ".dmp");
                    var collect = Proc.Run(Path.Combine(tools, "dotnet-dump"),
                        new[] { "collect", "-p", pid, "--type", "Heap", "-o", dump },
                        env: new Dictionary<string, string?> { ["TMPDIR"] = shortTmp, ["DOTNET_ROLL_FORWARD"] = "LatestMajor" });
                    Assert.True(collect.Code == 0, "dump collect failed:\n" + collect.Out + collect.Err);
                    var stdout = new MemoryStream();
                    var stderr = new StringWriter();
                    int code = Program.Run(new[] { "heap", dump }, stdout, stderr);
                    Assert.True(code == 0, "heap failed: " + stderr);
                    File.Delete(dump);

                    using var doc = JsonDocument.Parse(Encoding.UTF8.GetString(stdout.ToArray()));
                    var via = doc.RootElement.TryGetProperty("via_holders", out var arr) ? arr.EnumerateArray().ToList() : new List<JsonElement>();
                    var v = via.FirstOrDefault(x => x.GetProperty("key").GetString() == "field:Feed.Tick");
                    Assert.True(v.ValueKind == JsonValueKind.Object, "no field:Feed.Tick among " + string.Join(", ", via.Select(x => x.GetProperty("key").GetString())));
                    Assert.Equal("instance", v.GetProperty("kind").GetString());
                    Assert.Equal("Feed", v.GetProperty("owner_class").GetString());
                    Assert.Equal("Tick", v.GetProperty("field").GetString());
                    retained.Add(v.GetProperty("retained").GetInt64());
                    paths.Add(string.Join(" | ", v.GetProperty("path").EnumerateArray().Select(x => x.GetString())));
                }
                File.WriteAllText(stopFile, "stop");

                Assert.True(retained[0] >= 2000L * 512, "retained " + retained[0]);
                Assert.True(retained[1] > retained[0] + 1000L * 512, "retained did not grow: " + retained[0] + " then " + retained[1]);
                Assert.Contains("Feed.Tick", paths[1]);
            }
            finally
            {
                if (app != null)
                {
                    try
                    {
                        File.WriteAllText(Path.Combine(root, "stop"), "stop");
                        if (!app.WaitForExit(30000))
                        {
                            app.Kill(true);
                        }
                    }
                    catch (Exception)
                    {
                    }
                    app.Dispose();
                }
                try
                {
                    Directory.Delete(root, true);
                }
                catch (Exception)
                {
                }
            }
        }

        /// <summary>Main is caught inside the feed's publish method, which holds a local copy of the event delegate. Main also
        /// holds the feed and the newest session as locals, and the session points back at the feed. In that cycle every
        /// root reaches every member, so the name of the set must not follow the order of the roots: it is the event field
        /// nearest above the point where the set fans out, whichever local Main declares first.</summary>
        [Theory]
        [InlineData("session-first")]
        [InlineData("feed-first")]
        public void A_set_caught_in_publish_is_named_by_the_event_field_in_either_order_of_locals(string order)
        {
            RunViaFanout(order, "");
        }

        /// <summary>Main also holds the event's live invocation-list array in a local, so the array is a root of its own and
        /// retains more than anything else. The name of the set must not depend on which root reaches it first: it stays the
        /// event field, in either order of locals and with an older session held in a local as well.</summary>
        [Theory]
        [InlineData("session-first", "list")]
        [InlineData("feed-first", "list")]
        [InlineData("session-first", "list-stale")]
        [InlineData("feed-first", "list-stale")]
        public void A_set_is_named_by_the_event_field_when_a_local_holds_the_invocation_list(string order, string extra)
        {
            RunViaFanout(order, extra);
        }

        private static void RunViaFanout(string order, string extra)
        {
            string root = Path.Combine(Path.GetTempPath(), "dla-via-" + Guid.NewGuid().ToString("N"));
            Directory.CreateDirectory(root);
            Process? app = null;
            try
            {
                string harness = Proc.HarnessRoot();
                var rollForward = new Dictionary<string, string?> { ["DOTNET_ROLL_FORWARD"] = "LatestMajor" };

                string tools = Path.Combine(root, "tools");
                var install = Proc.Run("dotnet", new[] { "tool", "install", "--tool-path", tools, "dotnet-dump", "--version", DumpToolVersion }, env: rollForward);
                Assert.True(install.Code == 0, "tool install failed:\n" + install.Out + install.Err);

                string src = Path.Combine(root, "src");
                Proc.CopyTree(Path.Combine(harness, "tests", "apps", "viafanout"), src);
                string appOut = Path.Combine(root, "app");
                Proc.Build(src, appOut);

                string shortTmp = Directory.CreateTempSubdirectory("d").FullName;
                string stopFile = Path.Combine(root, "stop");
                var psi = new ProcessStartInfo("dotnet")
                {
                    RedirectStandardOutput = true,
                    UseShellExecute = false,
                    CreateNoWindow = true,
                };
                psi.ArgumentList.Add(Path.Combine(appOut, "viafanout.dll"));
                psi.ArgumentList.Add(stopFile);
                psi.ArgumentList.Add("120");
                psi.ArgumentList.Add(order);
                if (extra.Length > 0)
                {
                    psi.ArgumentList.Add(extra);
                }
                psi.Environment["TMPDIR"] = shortTmp;
                psi.Environment["DOTNET_ROLL_FORWARD"] = "LatestMajor";
                psi.Environment["DOTNET_CLI_TELEMETRY_OPTOUT"] = "1";
                psi.Environment["DOTNET_NOLOGO"] = "1";
                app = Process.Start(psi)!;
                var firstLine = app.StandardOutput.ReadLineAsync();
                Assert.True(firstLine.Wait(TimeSpan.FromSeconds(60)), "the app printed no PID within 60 s");
                string line = firstLine.Result ?? "";
                Assert.StartsWith("PID=", line);
                string pid = line.Substring(4).Trim();

                var retained = new List<long>();
                string lastPath = "";
                for (int round = 0; round < 2; round++)
                {
                    if (round > 0)
                    {
                        Thread.Sleep(1500);
                    }
                    string dump = Path.Combine(root, "via" + round + ".dmp");
                    var collect = Proc.Run(Path.Combine(tools, "dotnet-dump"),
                        new[] { "collect", "-p", pid, "--type", "Heap", "-o", dump },
                        env: new Dictionary<string, string?> { ["TMPDIR"] = shortTmp, ["DOTNET_ROLL_FORWARD"] = "LatestMajor" });
                    Assert.True(collect.Code == 0, "dump collect failed:\n" + collect.Out + collect.Err);
                    var stdout = new MemoryStream();
                    var stderr = new StringWriter();
                    int code = Program.Run(new[] { "heap", dump }, stdout, stderr);
                    Assert.True(code == 0, "heap failed: " + stderr);
                    File.Delete(dump);

                    using var doc = JsonDocument.Parse(Encoding.UTF8.GetString(stdout.ToArray()));
                    var via = doc.RootElement.TryGetProperty("via_holders", out var arr) ? arr.EnumerateArray().ToList() : new List<JsonElement>();
                    var v = via.FirstOrDefault(x => x.GetProperty("key").GetString() == "field:Feed.Tick");
                    Assert.True(v.ValueKind == JsonValueKind.Object, "no field:Feed.Tick among " + string.Join(", ", via.Select(x => x.GetProperty("key").GetString())));
                    Assert.Equal("Feed", v.GetProperty("owner_class").GetString());
                    Assert.Equal("Tick", v.GetProperty("field").GetString());
                    retained.Add(v.GetProperty("retained").GetInt64());
                    lastPath = string.Join(" | ", v.GetProperty("path").EnumerateArray().Select(x => x.GetString()));
                }
                File.WriteAllText(stopFile, "stop");

                Assert.True(retained[0] >= 2000L * 512, "retained " + retained[0]);
                Assert.True(retained[1] > retained[0] + 1000L * 512, "retained did not grow: " + retained[0] + " then " + retained[1]);
                // The path ends with the edge that names the set.
                Assert.EndsWith("Feed -> Feed.Tick -> System.Action<System.Int32>", lastPath);
            }
            finally
            {
                if (app != null)
                {
                    try
                    {
                        File.WriteAllText(Path.Combine(root, "stop"), "stop");
                        if (!app.WaitForExit(30000))
                        {
                            app.Kill(true);
                        }
                    }
                    catch (Exception)
                    {
                    }
                    app.Dispose();
                }
                try
                {
                    Directory.Delete(root, true);
                }
                catch (Exception)
                {
                }
            }
        }
    }
}
