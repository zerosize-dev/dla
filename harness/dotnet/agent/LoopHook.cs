using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Reflection;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;
using System.Threading.Tasks;

namespace DlaAgent
{
    /// <summary>
    /// The xUnit v3 loop (DLA_MODE=testloop). A v3 test project is its own executable, and the
    /// framework tests the entry assembly, so a separate driver cannot run it. The hook runs
    /// instead of Main: it calls the entry point of the test executable again and again, writes a
    /// checkpoint after each round, prints one DLA-DOTNET summary line to stderr and ends the
    /// process.
    ///
    /// Environment: DLA_ROUNDS (measured rounds, required), DLA_WARMUP (default 0), DLA_STEP
    /// (runs of the whole suite per round, default 1). Exit code: 0 the series was written, 2 no
    /// test passed in any unit, 3 the loop cannot run.
    /// </summary>
    internal static class LoopHook
    {
        /// <summary>The totals of one run of the suite, as far as its output tells them.</summary>
        internal sealed class UnitResult
        {
            internal int ExitCode;
            internal bool Threw;
            internal int Total = -1;
            internal int Failed;
            internal int Skipped;
            internal int NotRun;
            internal string? FirstFailure;
        }

        // v3 prints "Total: 5, Errors: 0, Failed: 0, Skipped: 0, Not Run: 0, Time: 0.0s" at the end of a run.
        private static readonly Regex Totals = new Regex(
            @"Total:\s*(?<total>\d+),\s*Errors:\s*(?<errors>\d+),\s*Failed:\s*(?<failed>\d+),\s*Skipped:\s*(?<skipped>\d+)(?:,\s*Not Run:\s*(?<notrun>\d+))?",
            RegexOptions.Compiled);
        private static readonly Regex Ansi = new Regex("\u001b\\[[0-9;]*[A-Za-z]", RegexOptions.Compiled);
        private static readonly Regex FailLine = new Regex(@"^[ \t]*(?<name>\S.*?)[ \t]+\[FAIL\][ \t]*\r?\n(?:[ \t]*(?<msg>\S[^\r\n]*))?", RegexOptions.Compiled | RegexOptions.Multiline);

        internal static void Run(Assembly entry)
        {
            int code = AsBackground(() => Loop(entry));
            Console.Out.Flush();
            Console.Error.Flush();
            Environment.Exit(code);
        }

        /// <summary>
        /// Runs <paramref name="body"/> with the calling thread marked as a background thread. The
        /// loop runs on the process's main thread, a foreground thread. The xUnit v3 runner waits
        /// for foreground threads at the end of each run and forces the process to exit with code 1
        /// when one is still running after 10 seconds: that is this thread, busy with the capture
        /// of the checkpoint. A background thread is not waited for. The mark is put back after.
        /// </summary>
        internal static int AsBackground(Func<int> body)
        {
            Thread self = Thread.CurrentThread;
            bool was = self.IsBackground;
            try
            {
                self.IsBackground = true;
                return body();
            }
            finally
            {
                self.IsBackground = was;
            }
        }

        private static int Say(int code, string text)
        {
            Console.Error.WriteLine("DLA-DOTNET " + text);
            return code;
        }

        private static int Loop(Assembly entry)
        {
            long rounds = Env.Long("DLA_ROUNDS", -1);
            long warmup = Math.Max(0, Env.Long("DLA_WARMUP", 0));
            long step = Math.Max(1, Env.Long("DLA_STEP", 1));
            if (rounds < 1)
            {
                return Say(3, "cannot run: DLA_ROUNDS is not set");
            }
            MethodInfo? ep = entry.EntryPoint;
            if (ep == null)
            {
                return Say(3, "cannot run: the entry assembly " + entry.GetName().Name + " has no entry point");
            }
            string[] args = Environment.GetCommandLineArgs();
            string[] mainArgs = args.Length > 1 ? args[1..] : Array.Empty<string>();

            TextWriter original = Console.Out;
            var tee = new Tee(original);
            Console.SetOut(tee);
            long total = warmup + rounds;
            long units = 0;
            long testsRun = 0;
            long failedUnits = 0;
            long passedTests = 0;
            long skipped = 0;
            long aborted = 0;
            string? firstFailure = null;
            try
            {
                for (long round = 1; round <= total; round++)
                {
                    for (long k = 0; k < step; k++)
                    {
                        tee.Reset();
                        UnitResult r = Invoke(ep, mainArgs);
                        Parse(tee.Text(), r);
                        units++;
                        if (r.Total >= 0)
                        {
                            testsRun += Math.Max(0, r.Total - r.NotRun);
                        }
                        skipped += Math.Max(0, r.Skipped);
                        bool failed = r.Threw || r.ExitCode != 0 || r.Failed > 0;
                        if (r.Threw)
                        {
                            aborted++;
                        }
                        if (failed)
                        {
                            failedUnits++;
                            firstFailure ??= r.FirstFailure ?? (r.Threw ? "the entry point threw" : "exit code " + r.ExitCode);
                        }
                        if (r.Total >= 0)
                        {
                            passedTests += Math.Max(0, r.Total - r.Failed - r.Skipped - r.NotRun);
                        }
                        else if (!failed)
                        {
                            passedTests++; // the output gave no counts: a clean exit means the suite passed
                        }
                    }
                    Dump.Checkpoint(units, round == total);
                }
            }
            finally
            {
                Console.SetOut(original);
            }
            Console.Error.WriteLine(
                "DLA-DOTNET summary: units=" + units + " tests_run=" + testsRun + " aborted=" + aborted +
                " skipped=" + skipped + " failed_units=" + failedUnits + " first_failure=" + (firstFailure ?? "none"));
            return passedTests == 0 ? 2 : 0;
        }

        /// <summary>Calls the entry point once: void, int, Task and Task&lt;int&gt; are handled.</summary>
        internal static UnitResult Invoke(MethodInfo ep, string[] mainArgs)
        {
            var r = new UnitResult();
            try
            {
                object? ret = ep.Invoke(null, ep.GetParameters().Length == 0 ? null : new object[] { mainArgs });
                if (ret is Task<int> ti)
                {
                    r.ExitCode = ti.GetAwaiter().GetResult();
                }
                else if (ret is Task t)
                {
                    t.GetAwaiter().GetResult();
                }
                else if (ret is int i)
                {
                    r.ExitCode = i;
                }
            }
            catch (TargetInvocationException e)
            {
                r.Threw = true;
                r.FirstFailure = One("the entry point threw " + e.InnerException?.GetType().Name + ": " + e.InnerException?.Message);
            }
            catch (Exception e)
            {
                r.Threw = true;
                r.FirstFailure = One("the entry point could not be called: " + e.GetType().Name + ": " + e.Message);
            }
            return r;
        }

        /// <summary>Reads the counts and the first failed test from the output of one run.</summary>
        internal static void Parse(string output, UnitResult r)
        {
            output = Ansi.Replace(output, "");
            Match m = Totals.Match(output);
            if (m.Success)
            {
                r.Total = int.Parse(m.Groups["total"].Value);
                r.Failed = int.Parse(m.Groups["failed"].Value) + int.Parse(m.Groups["errors"].Value);
                r.Skipped = int.Parse(m.Groups["skipped"].Value);
                r.NotRun = m.Groups["notrun"].Success ? int.Parse(m.Groups["notrun"].Value) : 0;
            }
            if (r.FirstFailure == null)
            {
                Match f = FailLine.Match(output);
                if (f.Success)
                {
                    r.FirstFailure = One(f.Groups["name"].Value + (f.Groups["msg"].Success ? ": " + f.Groups["msg"].Value : ""));
                }
            }
        }

        private static string One(string text)
        {
            string t = string.Join(" ", text.Split(new[] { '\r', '\n', '\t', ' ' }, StringSplitOptions.RemoveEmptyEntries));
            return t.Length <= 200 ? t : t.Substring(0, 197) + "...";
        }

        /// <summary>Writes through to the real output and keeps the text of the current run.</summary>
        private sealed class Tee : TextWriter
        {
            private readonly TextWriter inner;
            private readonly StringBuilder sb = new StringBuilder();
            private readonly object gate = new object();

            internal Tee(TextWriter inner)
            {
                this.inner = inner;
            }

            public override Encoding Encoding => inner.Encoding;

            internal void Reset()
            {
                lock (gate) { sb.Clear(); }
            }

            internal string Text()
            {
                lock (gate) { return sb.ToString(); }
            }

            private void Keep(string? s)
            {
                if (s == null) { return; }
                lock (gate)
                {
                    if (sb.Length < 1_000_000) { sb.Append(s); }
                }
            }

            public override void Write(char value) { Keep(value.ToString()); inner.Write(value); }
            public override void Write(string? value) { Keep(value); inner.Write(value); }
            public override void Write(char[] buffer, int index, int count) { Keep(new string(buffer, index, count)); inner.Write(buffer, index, count); }
            public override void WriteLine(string? value) { Keep(value + Environment.NewLine); inner.WriteLine(value); }
            public override void Flush() { inner.Flush(); }
        }
    }
}
