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
    /// <summary>Takes real heap dumps of two apps and reads them with `heap --main`: one dump is taken while Main runs, the other
    /// after Main returned (a foreground thread keeps the process alive). The helper must keep the way the first was asked
    /// for and record the second as an exit dump with a note.</summary>
    public class MainFrameTests
    {
        private const string DumpToolVersion = "10.0.750501";

        private static (string Taken, string[] Notes) Heap(string dump, string taken, string? main)
        {
            var args = new List<string> { "heap", dump, "--taken", taken };
            if (main != null)
            {
                args.Add("--main");
                args.Add(main);
            }
            var stdout = new MemoryStream();
            var stderr = new StringWriter();
            int code = Program.Run(args.ToArray(), stdout, stderr);
            Assert.True(code == 0, "heap failed: " + stderr);
            using var doc = JsonDocument.Parse(Encoding.UTF8.GetString(stdout.ToArray()));
            string result = doc.RootElement.GetProperty("header").GetProperty("taken").GetString()!;
            string[] notes = doc.RootElement.GetProperty("notes").EnumerateArray().Select(n => n.GetString()!).ToArray();
            return (result, notes);
        }

        private static string DumpOf(string root, string tools, string shortTmp, string appName, string dll, string name)
        {
            string src = Path.Combine(root, "src-" + appName);
            Proc.CopyTree(Path.Combine(Proc.HarnessRoot(), "tests", "apps", appName), src);
            string appOut = Path.Combine(root, "app-" + appName);
            Proc.Build(src, appOut);
            string stopFile = Path.Combine(root, "stop-" + appName);
            var psi = new ProcessStartInfo("dotnet")
            {
                RedirectStandardOutput = true,
                UseShellExecute = false,
                CreateNoWindow = true,
            };
            psi.ArgumentList.Add(Path.Combine(appOut, dll));
            psi.ArgumentList.Add(stopFile);
            psi.ArgumentList.Add("120");
            psi.Environment["TMPDIR"] = shortTmp;
            psi.Environment["DOTNET_ROLL_FORWARD"] = "LatestMajor";
            psi.Environment["DOTNET_CLI_TELEMETRY_OPTOUT"] = "1";
            psi.Environment["DOTNET_NOLOGO"] = "1";
            using Process app = Process.Start(psi)!;
            try
            {
                var firstLine = app.StandardOutput.ReadLineAsync();
                Assert.True(firstLine.Wait(TimeSpan.FromSeconds(60)), "the app printed no PID within 60 s");
                string line = firstLine.Result ?? "";
                Assert.StartsWith("PID=", line);
                string pid = line.Substring(4).Trim();
                Thread.Sleep(500);
                string dump = Path.Combine(root, name + ".dmp");
                var collect = Proc.Run(Path.Combine(tools, "dotnet-dump"),
                    new[] { "collect", "-p", pid, "--type", "Heap", "-o", dump },
                    env: new Dictionary<string, string?> { ["TMPDIR"] = shortTmp, ["DOTNET_ROLL_FORWARD"] = "LatestMajor" });
                Assert.True(collect.Code == 0, "dump collect failed:\n" + collect.Out + collect.Err);
                return dump;
            }
            finally
            {
                try
                {
                    File.WriteAllText(stopFile, "stop");
                    if (!app.WaitForExit(30000))
                    {
                        app.Kill(true);
                    }
                }
                catch (Exception)
                {
                }
            }
        }

        [Fact]
        public void A_dump_without_a_frame_of_Main_is_an_exit_dump_and_one_with_it_keeps_its_taken_record()
        {
            string root = Path.Combine(Path.GetTempPath(), "dla-main-" + Guid.NewGuid().ToString("N"));
            Directory.CreateDirectory(root);
            try
            {
                var rollForward = new Dictionary<string, string?> { ["DOTNET_ROLL_FORWARD"] = "LatestMajor" };
                string tools = Path.Combine(root, "tools");
                var install = Proc.Run("dotnet", new[] { "tool", "install", "--tool-path", tools, "dotnet-dump", "--version", DumpToolVersion }, env: rollForward);
                Assert.True(install.Code == 0, "tool install failed:\n" + install.Out + install.Err);
                string shortTmp = Directory.CreateTempSubdirectory("d").FullName;

                // Main runs (viaholder loops in Main).
                string running = DumpOf(root, tools, shortTmp, "viaholder", "viaholder.dll", "running");
                var kept = Heap(running, "in-run:85", "Program.Main");
                Assert.Equal("in-run:85", kept.Taken);
                Assert.DoesNotContain(kept.Notes, n => n.Contains("Main had returned"));
                // No --main: the record is the one given, whatever the dump holds.
                Assert.Equal("in-run:85", Heap(running, "in-run:85", null).Taken);
                File.Delete(running);

                // Main returned (mainexit returns at once).
                string returned = DumpOf(root, tools, shortTmp, "mainexit", "mainexit.dll", "returned");
                var exit = Heap(returned, "in-run:85", "Program.Main");
                Assert.Equal("exit", exit.Taken);
                Assert.Contains("requested in the run at 85 ms, but Main had returned when the heap was frozen", exit.Notes);
                // The same dump without --main keeps the record it was given.
                Assert.Equal("in-run:85", Heap(returned, "in-run:85", null).Taken);
                // A method that no thread ever ran is no evidence: the record is kept.
                Assert.Equal("in-run:85", Heap(returned, "in-run:85", "Program.NoSuchMethod").Taken);
                // A record that is not in-run is left as given.
                Assert.Equal("attach", Heap(returned, "attach", "Program.Main").Taken);
            }
            finally
            {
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
