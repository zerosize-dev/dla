using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.Diagnostics.Tracing;
using System.Linq;
using System.Reflection;
using System.Text.RegularExpressions;

namespace DlaAgent
{
    /// <summary>The coverage section of a record: the project methods the JIT compiled.</summary>
    internal sealed class CoverageSnapshot
    {
        internal List<string> Items = new List<string>();
        internal int Types;
    }

    /// <summary>
    /// Function coverage. An EventListener on the runtime's JIT events only queues the raw
    /// names; a checkpoint resolves them against the types of the project assemblies
    /// (DLA_PROJECT_ASSEMBLIES, a comma list of assembly names).
    /// </summary>
    internal static class Cover
    {
        private static readonly ConcurrentQueue<KeyValuePair<string, string>> Raw =
            new ConcurrentQueue<KeyValuePair<string, string>>();
        private static readonly HashSet<string> Items = new HashSet<string>(StringComparer.Ordinal);
        private static readonly HashSet<string> TypeNames = new HashSet<string>(StringComparer.Ordinal);
        private static HashSet<string>? projectAssemblies;
        private static JitListener? listener;
        private static bool suspended;
        private static int seenAssemblies = -1;
        private static bool noted;
        private static bool jitNoted;

        private static readonly Regex StateMachine = new Regex(@"^<(?<name>.+)>d__\d+$", RegexOptions.Compiled);
        private static readonly Regex Compiler = new Regex(@"^<(?<name>[^>]*)>", RegexOptions.Compiled);

        /// <summary>Starts the listener when DLA_PROJECT_ASSEMBLIES names assemblies.</summary>
        internal static void Start()
        {
            string? names = Env.Get("DLA_PROJECT_ASSEMBLIES");
            if (names == null || listener != null)
            {
                return;
            }
            projectAssemblies = new HashSet<string>(
                names.Split(new[] { ',' }, StringSplitOptions.RemoveEmptyEntries).Select(n => n.Trim()),
                StringComparer.OrdinalIgnoreCase);
            try
            {
                listener = new JitListener();
            }
            catch (Exception)
            {
                projectAssemblies = null;
            }
        }

        /// <summary>
        /// Ends the listener while a heap dump is taken. With a listener on the runtime provider alive,
        /// every dotnet-gcdump after the first prints its types as UNKNOWN addresses (measured on
        /// runtime 8 and 10), so the type histogram needs the listener gone. Methods compiled during
        /// the dump are not listed.
        /// </summary>
        internal static void Suspend()
        {
            JitListener? l = listener;
            if (l == null)
            {
                return;
            }
            listener = null;
            suspended = true;
            try
            {
                l.Dispose();
            }
            catch (Exception)
            {
            }
        }

        /// <summary>Starts the listener again after <see cref="Suspend"/>.</summary>
        internal static void Resume()
        {
            if (!suspended)
            {
                return;
            }
            suspended = false;
            try
            {
                listener = new JitListener();
            }
            catch (Exception)
            {
            }
        }

        /// <summary>The coverage of this record, or null when none is due. Due: the first, second, fourth, eighth ... and the last.</summary>
        internal static CoverageSnapshot? Snapshot(int seq, bool last, ICollection<string> limitations)
        {
            if (projectAssemblies == null)
            {
                if (!noted)
                {
                    noted = true;
                    limitations.Add("no function coverage: DLA_PROJECT_ASSEMBLIES is not set");
                }
                return null;
            }
            bool power = seq > 0 && (seq & (seq - 1)) == 0;
            if (!power && !last)
            {
                return null;
            }
            Resolve();
            var snap = new CoverageSnapshot();
            var types = new HashSet<string>(StringComparer.Ordinal);
            foreach (string item in Items)
            {
                snap.Items.Add(item);
                types.Add(item.Substring(0, item.IndexOf("::", StringComparison.Ordinal)));
            }
            snap.Items.Sort(StringComparer.Ordinal);
            snap.Types = types.Count;
            if (!jitNoted)
            {
                jitNoted = true;
                limitations.Add("coverage lists only the methods the JIT compiled; ReadyToRun framework code is not listed, and a method inlined into an AggressiveOptimization caller is not listed");
            }
            return snap;
        }

        private static void Resolve()
        {
            RefreshTypes();
            while (Raw.TryDequeue(out KeyValuePair<string, string> r))
            {
                if (Normalise(r.Key, r.Value, out string type, out string method) && TypeNames.Contains(type))
                {
                    Items.Add(type + "::" + method);
                }
            }
        }

        private static void RefreshTypes()
        {
            Assembly[] all = AppDomain.CurrentDomain.GetAssemblies();
            if (all.Length == seenAssemblies)
            {
                return;
            }
            seenAssemblies = all.Length;
            foreach (Assembly a in all)
            {
                string? name = a.GetName().Name;
                if (name == null || projectAssemblies == null || !projectAssemblies.Contains(name) || a.IsDynamic)
                {
                    continue;
                }
                Type[] types;
                try
                {
                    types = a.GetTypes();
                }
                catch (ReflectionTypeLoadException e)
                {
                    types = e.Types.Where(t => t != null).Select(t => t!).ToArray();
                }
                catch (Exception)
                {
                    continue;
                }
                foreach (Type t in types)
                {
                    string? full = t.FullName;
                    if (full == null || full.IndexOf('<') >= 0)
                    {
                        continue;
                    }
                    TypeNames.Add(StripArity(full.Replace('+', '.')));
                }
            }
        }

        /// <summary>Removes generic arity backticks (<c>List`1</c>) and any bracketed argument list.</summary>
        internal static string StripArity(string name)
        {
            int br = name.IndexOf('[');
            if (br >= 0)
            {
                name = name.Substring(0, br);
            }
            return Regex.Replace(name, "`\\d+", "");
        }

        /// <summary>
        /// Turns a JIT event's type and method into <c>Ns.Type</c> and <c>Method</c>. '+' and '/'
        /// become '.', arity is dropped, and the compiler's names map back to the method that
        /// holds the code: the async state machine <c>&lt;X&gt;d__N.MoveNext</c>, the lambda
        /// <c>&lt;&gt;c.&lt;X&gt;b__a_b</c> and the local function <c>&lt;X&gt;g__Y|a_b</c> all become X.
        /// </summary>
        internal static bool Normalise(string rawType, string rawMethod, out string type, out string method)
        {
            type = "";
            method = rawMethod;
            if (rawType.Length == 0)
            {
                return false;
            }
            string[] parts = rawType.Replace('/', '+').Split('+');
            for (int i = 0; i < parts.Length; i++)
            {
                parts[i] = StripArity(parts[i]);
            }
            int gen = -1;
            for (int i = 1; i < parts.Length; i++)
            {
                if (parts[i].StartsWith("<", StringComparison.Ordinal))
                {
                    gen = i;
                    break;
                }
            }
            int keep = gen < 0 ? parts.Length : gen;
            if (gen >= 0)
            {
                Match sm = StateMachine.Match(parts[gen]);
                if (sm.Success)
                {
                    method = sm.Groups["name"].Value;
                }
            }
            if (method.StartsWith("<", StringComparison.Ordinal))
            {
                Match m = Compiler.Match(method);
                if (m.Success && m.Groups["name"].Value.Length > 0)
                {
                    method = m.Groups["name"].Value;
                }
            }
            type = string.Join(".", parts, 0, keep);
            return true;
        }

        private sealed class JitListener : EventListener
        {
            protected override void OnEventSourceCreated(EventSource source)
            {
                if (source.Name == "Microsoft-Windows-DotNETRuntime")
                {
                    // 0x10 is the JIT keyword; verbose gives the MethodLoadVerbose events.
                    EnableEvents(source, EventLevel.Verbose, (EventKeywords)0x10);
                }
            }

            protected override void OnEventWritten(EventWrittenEventArgs e)
            {
                string? name = e.EventName;
                if (name == null || !name.StartsWith("MethodLoadVerbose", StringComparison.Ordinal) || e.Payload == null || e.PayloadNames == null)
                {
                    return;
                }
                int ns = e.PayloadNames.IndexOf("MethodNamespace");
                int mn = e.PayloadNames.IndexOf("MethodName");
                if (ns < 0 || mn < 0)
                {
                    return;
                }
                Raw.Enqueue(new KeyValuePair<string, string>(e.Payload[ns]?.ToString() ?? "", e.Payload[mn]?.ToString() ?? ""));
            }
        }
    }
}
