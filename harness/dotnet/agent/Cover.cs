using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.Diagnostics.Tracing;
using System.Linq;
using System.Reflection;
using System.Reflection.Emit;
using System.Text.RegularExpressions;
using System.Threading;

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

        // The runtime hands JIT events to a listener on a thread of its own, and late on a busy
        // machine: a macOS runner listed none of a short driver's methods at its last record. Before
        // a snapshot the agent compiles a method of its own and waits for its event, which comes
        // after the events of the methods compiled before it.
        private const int SettleMs = 2000;
        private static readonly ManualResetEventSlim Settled = new ManualResetEventSlim(false);
        private static string? settleName;
        private static int settleSeq;
        private static bool settleLate;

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
            Settle(limitations);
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

        /// <summary>
        /// Waits (at most <see cref="SettleMs"/>) until the listener has the event of a method compiled
        /// now. After one wait in vain the agent stops waiting and says so.
        /// </summary>
        private static void Settle(ICollection<string> limitations)
        {
            JitListener? waitingOn = Volatile.Read(ref listener);
            if (waitingOn == null || settleLate)
            {
                return;
            }
            string name = "DlaCoverSettle" + Interlocked.Increment(ref settleSeq).ToString(System.Globalization.CultureInfo.InvariantCulture);
            Settled.Reset();
            Volatile.Write(ref settleName, name);
            try
            {
                var m = new DynamicMethod(name, typeof(int), Type.EmptyTypes, typeof(Cover).Module, true);
                ILGenerator il = m.GetILGenerator();
                il.Emit(OpCodes.Ldc_I4, settleSeq);
                il.Emit(OpCodes.Ret);
                ((Func<int>)m.CreateDelegate(typeof(Func<int>)))();
            }
            catch (Exception)
            {
                return;
            }
            AgentTrace.Mark("settle-begin " + name);
            bool got = Settled.Wait(SettleMs);
            AgentTrace.Mark("settle-end got=" + got);
            // A heap dump of the in-run thread ends the listener (Suspend) without the gate this record holds: a
            // listener ended or replaced during the wait drops the marker's event, and that says nothing about how
            // late the runtime hands events over.
            if (!got && ReferenceEquals(Volatile.Read(ref listener), waitingOn))
            {
                settleLate = true;
                limitations.Add("coverage: the runtime did not hand the JIT event of a method compiled at a checkpoint to the listener within " + SettleMs + " ms; the coverage of this record and later ones may miss the methods compiled last");
            }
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
                string method = e.Payload[mn]?.ToString() ?? "";
                string? settle = Volatile.Read(ref settleName);
                if (settle != null && method == settle)
                {
                    Settled.Set();
                    return;
                }
                Raw.Enqueue(new KeyValuePair<string, string>(e.Payload[ns]?.ToString() ?? "", method));
            }
        }
    }
}
