using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Text;
using System.Text.Json;
using DlaDotnetTools;
using Xunit;

namespace DlaDotnet.Tests
{
    /// <summary>Takes a real heap dump of an app that keeps its data in a static Dictionary and reads it with the helper.
    /// The entries of a Dictionary are structs that hold references, so the helper must follow them.</summary>
    public class DictDumpTests
    {
        private const string DumpToolVersion = "10.0.750501";

        [Fact]
        public void A_static_dictionary_keeps_its_entries_reachable()
        {
            string root = Path.Combine(Path.GetTempPath(), "dla-dict-" + Guid.NewGuid().ToString("N"));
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
                Proc.CopyTree(Path.Combine(harness, "tests", "apps", "dictholder"), src);
                string appOut = Path.Combine(root, "app");
                Proc.Build(src, appOut);

                // A short TMPDIR keeps the runtime's diagnostic socket path under the OS limit.
                string shortTmp = Directory.CreateTempSubdirectory("d").FullName;
                string stopFile = Path.Combine(root, "stop");
                var psi = new ProcessStartInfo("dotnet")
                {
                    RedirectStandardOutput = true,
                    UseShellExecute = false,
                    CreateNoWindow = true,
                };
                psi.ArgumentList.Add(Path.Combine(appOut, "dictholder.dll"));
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

                string dump = Path.Combine(root, "dict.dmp");
                var collect = Proc.Run(Path.Combine(tools, "dotnet-dump"),
                    new[] { "collect", "-p", pid, "--type", "Heap", "-o", dump },
                    env: new Dictionary<string, string?> { ["TMPDIR"] = shortTmp, ["DOTNET_ROLL_FORWARD"] = "LatestMajor" });
                Assert.True(collect.Code == 0, "dump collect failed:\n" + collect.Out + collect.Err);

                var stdout = new MemoryStream();
                var stderr = new StringWriter();
                int code = Program.Run(new[] { "heap", dump, "--taken", "in-run:42" }, stdout, stderr);
                Assert.True(code == 0, "heap failed: " + stderr);
                File.Delete(dump);
                File.WriteAllText(stopFile, "stop");

                using var doc = JsonDocument.Parse(Encoding.UTF8.GetString(stdout.ToArray()));
                Assert.Equal("in-run:42", doc.RootElement.GetProperty("header").GetProperty("taken").GetString());
                var counts = doc.RootElement.GetProperty("counts");
                long reachable = counts.GetProperty("reachable").GetInt64();
                // 20000 keys and 20000 values hang off the dictionary, so at least 40000 objects.
                Assert.True(reachable >= 40000, "reachable " + reachable + " of " + counts.GetProperty("objects").GetInt64());

                var holders = doc.RootElement.GetProperty("holders").EnumerateArray().ToList();
                var h = holders.FirstOrDefault(x => x.GetProperty("key").GetString() == "static:DictHolder.ById");
                Assert.True(h.ValueKind == JsonValueKind.Object, "no static:DictHolder.ById among " + string.Join(", ", holders.Select(x => x.GetProperty("key").GetString())));
                long retained = h.GetProperty("retained").GetInt64();
                Assert.True(retained >= 20000L * 256, "retained " + retained);
                string path = string.Join(" | ", h.GetProperty("path").EnumerateArray().Select(x => x.GetString()));
                Assert.Contains("Dictionary._entries", path);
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
