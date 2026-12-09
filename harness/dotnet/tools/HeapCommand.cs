using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using Microsoft.Diagnostics.Runtime;
using Microsoft.Diagnostics.Runtime.DataReaders.Implementation;

namespace DlaDotnetTools
{
    /// <summary>`heap`: reads a dump with ClrMD and writes a HeapSummary: the roots that retain memory,
    /// with real static field names and a path of field names below each.</summary>
    public static class HeapCommand
    {
        public const int TopClasses = 25;
        public const int TopHolders = 20;
        public const int MaxVia = 5;
        public const long ViaMinBytes = 64 << 10;
        public const int MaxPath = 12;
        public const int FanOut = 16;
        public const int DefaultMaxObjects = 5_000_000;
        public const int FanOutWalkLimit = 100_000;
        public const int FanOutOutsideLimit = 10_000;

        // A synthetic node above the objects: one per static field, thread static field, thread or
        // group of handle roots.
        private sealed class Syn
        {
            public string Key = "";
            public string Kind = "";
            public string Owner = "";
            public string? Raw;
            public string? Field;
            public List<ulong> Targets = new();
        }

        private static bool Within(string owner, string module) =>
            owner.StartsWith(module, StringComparison.Ordinal) && (owner.Length == module.Length || owner[module.Length] == '.');

        /// <summary>A type of the measurement itself (the agent, the driver, the xUnit loop).</summary>
        private static bool IsOwnType(string owner) => Within(owner, "DlaAgent") || Within(owner, "DlaHarness") || Within(owner, "Xunit");

        /// <summary>A type of the runtime's own libraries.</summary>
        private static bool IsRuntimeType(string owner) => Within(owner, "System") || Within(owner, "Microsoft") || Within(owner, "Internal") || Within(owner, "Interop");

        /// <summary>Checks the value of --taken: "exit", "attach" or "in-run:" and the request time in whole ms.</summary>
        public static string? ParseTaken(string? taken)
        {
            if (taken == null || taken == "exit" || taken == "attach")
            {
                return taken;
            }
            const string prefix = "in-run:";
            if (taken.StartsWith(prefix, StringComparison.Ordinal)
                && long.TryParse(taken.AsSpan(prefix.Length), System.Globalization.NumberStyles.None, System.Globalization.CultureInfo.InvariantCulture, out _))
            {
                return taken;
            }
            throw new UsageException("--taken needs exit, attach or in-run:<ms>");
        }

        public static byte[] Run(Options o)
        {
            string? taken = ParseTaken(o.Get("--taken"));
            int topClasses = o.GetInt("--top", TopClasses, 1);
            int maxObjects = o.GetInt("--max-objects", DefaultMaxObjects, 1);
            string dump = o.File;
            if (!File.Exists(dump))
            {
                throw new FileNotFoundException("dump not found: " + dump);
            }
            var total = Stopwatch.StartNew();
            var summary = new HeapSummary();
            summary.Header.TimestampMs = new DateTimeOffset(File.GetLastWriteTimeUtc(dump)).ToUnixTimeMilliseconds();
            summary.Header.Taken = taken;
            summary.Stats.FileBytes = new FileInfo(dump).Length;

            using DataTarget target = DataTarget.LoadDump(dump);
            if (target.ClrVersions.Length == 0)
            {
                throw new InvalidOperationException("the dump has no .NET runtime in it: " + dump);
            }
            ClrInfo info = target.ClrVersions[0];
            string dac = ResolveDac(info, o.Get("--dac"));
            using ClrRuntime rt = info.CreateRuntime(dac, true);
            ClrHeap heap = rt.Heap;
            if (!heap.CanWalkHeap)
            {
                throw new InvalidOperationException("the heap of the dump cannot be walked (the dump has no heap, or it was taken during a GC)");
            }

            // Pass 1: every object, its type, its size and the addresses it refers to.
            var sw = Stopwatch.StartNew();
            var addrs = new List<ulong>();
            var sizes = new List<uint>();
            var typeOf = new List<int>();
            var edgeStart = new List<int> { 0 };
            var edgeAddr = new List<ulong>();
            var typeIndex = new Dictionary<ulong, int>();
            var typeNames = new List<string>();
            var typeKind = new List<byte>(); // 0 instance, 1 array that holds references (also structs with references), 2 plain value array
            long strings = 0;
            bool truncated = false;
            foreach (ClrObject obj in heap.EnumerateObjects())
            {
                ClrType? t = obj.Type;
                if (!obj.IsValid || t == null || t == heap.FreeType)
                {
                    continue;
                }
                if (addrs.Count >= maxObjects)
                {
                    truncated = true;
                    break;
                }
                if (!typeIndex.TryGetValue(t.MethodTable, out int ti))
                {
                    ti = typeNames.Count;
                    typeIndex[t.MethodTable] = ti;
                    typeNames.Add(TypeNames.Normalize(t.Name));
                    typeKind.Add((byte)(t.IsArray ? (t.ComponentType != null && (t.ComponentType.IsObjectReference || t.ComponentType.ContainsPointers) ? 1 : 2) : 0));
                }
                addrs.Add(obj.Address);
                sizes.Add((uint)Math.Min(obj.Size, uint.MaxValue));
                typeOf.Add(ti);
                if (t.IsString)
                {
                    strings++;
                }
                if (typeKind[ti] != 2)
                {
                    foreach (ulong r in obj.EnumerateReferenceAddresses(false, true))
                    {
                        if (r != 0)
                        {
                            edgeAddr.Add(r);
                        }
                    }
                }
                edgeStart.Add(edgeAddr.Count);
            }
            int n = addrs.Count;
            // Heap enumeration is in address order inside a segment; sort when segments are not.
            int[]? perm = null;
            ulong[] addrArr = addrs.ToArray();
            bool sorted = true;
            for (int i = 1; i < n; i++)
            {
                if (addrArr[i] <= addrArr[i - 1])
                {
                    sorted = false;
                    break;
                }
            }
            if (!sorted)
            {
                perm = new int[n];
                for (int i = 0; i < n; i++)
                {
                    perm[i] = i;
                }
                var keys = (ulong[])addrArr.Clone();
                Array.Sort(keys, perm);
                addrArr = keys;
            }
            int Orig(int i) => perm == null ? i : perm[i];
            int Find(ulong a)
            {
                int idx = Array.BinarySearch(addrArr, a);
                return idx >= 0 ? idx : -1;
            }
            summary.Stats.Pass1Ms = sw.ElapsedMilliseconds;

            // Pass 2: roots and statics.
            sw.Restart();
            var syns = new List<Syn>();
            var synByKey = new Dictionary<string, Syn>();
            Syn GetSyn(string key, string kind, string owner, string? raw, string? field)
            {
                if (!synByKey.TryGetValue(key, out Syn? s))
                {
                    s = new Syn { Key = key, Kind = kind, Owner = owner, Raw = raw, Field = field };
                    synByKey[key] = s;
                    syns.Add(s);
                }
                return s;
            }

            var staticTargets = new HashSet<ulong>();
            long staticFieldsSeen = 0;
            foreach (ClrAppDomain domain in rt.AppDomains)
            {
                foreach (ClrModule module in rt.EnumerateModules())
                {
                    foreach ((ulong mt, int _) in module.EnumerateTypeDefToMethodTableMap())
                    {
                        ClrType? t = rt.GetTypeByMethodTable(mt);
                        if (t == null)
                        {
                            continue;
                        }
                        string raw = t.Name ?? "<unknown>";
                        string owner = TypeNames.Normalize(raw);
                        string? rawOwner = owner != raw ? raw : null;
                        foreach (ClrStaticField sf in t.StaticFields)
                        {
                            if (!sf.IsObjectReference)
                            {
                                continue;
                            }
                            staticFieldsSeen++;
                            ClrObject v = sf.ReadObject(domain);
                            if (v.IsNull || !v.IsValid)
                            {
                                continue;
                            }
                            Syn s = GetSyn("static:" + owner + "." + sf.Name, "static", owner, rawOwner, sf.Name);
                            if (!s.Targets.Contains(v.Address))
                            {
                                s.Targets.Add(v.Address);
                            }
                            staticTargets.Add(v.Address);
                        }
                        foreach (ClrThreadStaticField tf in t.ThreadStaticFields)
                        {
                            if (!tf.IsObjectReference)
                            {
                                continue;
                            }
                            foreach (ClrThread th in rt.Threads)
                            {
                                ClrObject v;
                                try
                                {
                                    v = tf.ReadObject(th);
                                }
                                catch (Exception)
                                {
                                    continue;
                                }
                                if (v.IsNull || !v.IsValid)
                                {
                                    continue;
                                }
                                Syn s = GetSyn("thread-local:" + owner + "." + tf.Name, "thread-local", owner, rawOwner, tf.Name);
                                if (!s.Targets.Contains(v.Address))
                                {
                                    s.Targets.Add(v.Address);
                                }
                                staticTargets.Add(v.Address);
                            }
                        }
                    }
                }
            }
            int staticSynCount = syns.Count;

            var conservative = new List<(string Thread, ulong Address)>();
            summary.StackWalk = CheckStackWalk(rt, target, a => Find(a) >= 0, conservative);
            string? mainSpec = o.Get("--main");
            if (mainSpec != null && taken != null && taken.StartsWith("in-run:", StringComparison.Ordinal) && MainHasReturned(rt, target, mainSpec))
            {
                // The agent asked for the dump while Main ran, but the heap was frozen after Main returned: the locals of
                // Main are gone, so this is an exit dump whatever was asked for.
                summary.Notes.Add("requested in the run at " + taken.Substring("in-run:".Length) + " ms, but Main had returned when the heap was frozen");
                summary.Header.Taken = "exit";
            }
            foreach (ScannedThread st in summary.StackWalk.Scanned)
            {
                summary.Notes.Add("conservative stack scan of " + st.Thread + " (" + st.Reason + "), leaf " + st.Leaf + ": " + st.RootsAdded + " root(s) added"
                    + (st.Note != null ? "; " + st.Note : ""));
            }
            var rootsByKind = new SortedDictionary<string, long>(StringComparer.Ordinal);
            var otherRoots = new List<(string Key, string Kind, string Owner, ulong Target, bool Thread)>();
            long gcRoots = 0;
            foreach (ClrRoot root in heap.EnumerateRoots())
            {
                gcRoots++;
                string kind = root.RootKind.ToString();
                rootsByKind[kind] = rootsByKind.GetValueOrDefault(kind) + 1;
                ulong a = root.Object.Address;
                if (a == 0)
                {
                    continue;
                }
                if (root is ClrStackRoot sr && sr.StackFrame?.Thread != null)
                {
                    string name = "managed-" + sr.StackFrame.Thread.ManagedThreadId;
                    otherRoots.Add(("thread:" + name, "thread", name, a, true));
                }
                else
                {
                    string cls = TypeNames.Normalize(root.Object.Type?.Name);
                    otherRoots.Add(("instance:" + kind + ">" + cls, "instance", cls, a, false));
                }
            }
            foreach (var c in conservative)
            {
                gcRoots++;
                rootsByKind["ConservativeStack"] = rootsByKind.GetValueOrDefault("ConservativeStack") + 1;
                otherRoots.Add(("thread:" + c.Thread, "thread", c.Thread, c.Address, true));
            }
            summary.Stats.Pass2Ms = sw.ElapsedMilliseconds;

            // Edges as rows: objects first, then the synthetic nodes, then the super root.
            sw.Restart();
            int sprep = n; // first synthetic node is n
            // Statics first, so a root that a static already reaches can be dropped.
            var rowsSyn = new List<List<int>>();
            var synIds = new Dictionary<string, int>();
            foreach (Syn s in syns)
            {
                synIds[s.Key] = n + rowsSyn.Count;
                var row = new List<int>();
                foreach (ulong a in s.Targets)
                {
                    int idx = Find(a);
                    if (idx >= 0)
                    {
                        row.Add(idx);
                    }
                }
                rowsSyn.Add(row);
            }

            // Object edges as sorted indexes; storage arrays of statics lose the edges that the static nodes carry.
            int edgeCount = 0;
            var rowStart = new int[n + 1];
            var targetList = new List<int>(edgeAddr.Count);
            var staticIdx = new HashSet<int>();
            foreach (ulong a in staticTargets)
            {
                int idx = Find(a);
                if (idx >= 0)
                {
                    staticIdx.Add(idx);
                }
            }
            var rootObjectIdx = new HashSet<int>();
            foreach (var r in otherRoots)
            {
                int idx = Find(r.Target);
                if (idx >= 0)
                {
                    rootObjectIdx.Add(idx);
                }
            }
            // Rows must follow the sorted order: object i of the sorted order is object Orig(i) of the walk.
            for (int i = 0; i < n; i++)
            {
                int w = Orig(i);
                bool storage = rootObjectIdx.Contains(i) && typeKind[typeOf[w]] == 1 && typeNames[typeOf[w]] == "System.Object[]";
                for (int e = edgeStart[w]; e < edgeStart[w + 1]; e++)
                {
                    int idx = Find(edgeAddr[e]);
                    if (idx < 0)
                    {
                        continue;
                    }
                    if (storage && staticIdx.Contains(idx))
                    {
                        continue;
                    }
                    targetList.Add(idx);
                    edgeCount++;
                }
                rowStart[i + 1] = targetList.Count;
            }
            edgeAddr = new List<ulong>();

            // Which objects the project's statics reach, so stack and handle roots that add nothing are dropped. The
            // statics of the runtime and of the measurement do not count: a stack local that only the runtime's
            // own table also reaches (a scheduler that every pending timer's callback names) is still a root.
            var seen = new bool[n];
            var queue = new Stack<int>();
            for (int si = 0; si < rowsSyn.Count && si < syns.Count; si++)
            {
                if (IsOwnType(syns[si].Owner) || IsRuntimeType(syns[si].Owner))
                {
                    continue;
                }
                List<int> row = rowsSyn[si];
                foreach (int t in row)
                {
                    if (!seen[t])
                    {
                        seen[t] = true;
                        queue.Push(t);
                    }
                }
            }
            while (queue.Count > 0)
            {
                int v = queue.Pop();
                for (int e = rowStart[v]; e < rowStart[v + 1]; e++)
                {
                    int w = targetList[e];
                    if (!seen[w])
                    {
                        seen[w] = true;
                        queue.Push(w);
                    }
                }
            }
            foreach (var r in otherRoots)
            {
                int idx = Find(r.Target);
                if (idx < 0 || seen[idx])
                {
                    continue;
                }
                Syn s = GetSyn(r.Key, r.Kind, r.Owner, null, null);
                if (!synIds.TryGetValue(s.Key, out int sid))
                {
                    sid = n + rowsSyn.Count;
                    synIds[s.Key] = sid;
                    rowsSyn.Add(new List<int>());
                }
                List<int> row = rowsSyn[sid - n];
                if (!row.Contains(idx))
                {
                    row.Add(idx);
                }
            }

            int m = rowsSyn.Count;
            int total2 = n + m + 1;
            int superRoot = n + m;
            var start = new int[total2 + 1];
            var targets = new int[targetList.Count + rowsSyn.Sum(r => r.Count) + m];
            Array.Copy(rowStart, start, n + 1);
            targetList.CopyTo(targets);
            int pos = targetList.Count;
            for (int s = 0; s < m; s++)
            {
                foreach (int t in rowsSyn[s])
                {
                    targets[pos++] = t;
                }
                start[n + s + 1] = pos;
            }
            for (int s = 0; s < m; s++)
            {
                targets[pos++] = n + s;
            }
            start[total2] = pos;
            targetList = new List<int>();

            int[] idom = Dominators.Compute(total2, start, targets, superRoot, out int[] order);
            summary.Stats.DominatorsMs = sw.ElapsedMilliseconds;

            // Retained size and dominator-tree shape.
            var retained = new long[total2];
            var count = new long[total2];
            var kids = new int[total2];
            var heavy = new int[total2];
            Array.Fill(heavy, -1);
            for (int i = 0; i < n; i++)
            {
                retained[i] = sizes[Orig(i)];
                count[i] = 1;
            }
            for (int i = order.Length - 1; i > 0; i--)
            {
                int v = order[i];
                int d = idom[v];
                retained[d] += retained[v];
                count[d] += count[v];
                kids[d]++;
                if (heavy[d] < 0 || retained[v] > retained[heavy[d]])
                {
                    heavy[d] = v;
                }
            }
            long reachable = 0;
            foreach (int v in order)
            {
                if (v < n)
                {
                    reachable++;
                }
            }

            // Classes.
            var classCount = new long[typeNames.Count];
            var classBytes = new long[typeNames.Count];
            long instances = 0, objArrays = 0, primArrays = 0;
            for (int i = 0; i < n; i++)
            {
                int ti = typeOf[i];
                classCount[ti]++;
                classBytes[ti] += sizes[i];
                switch (typeKind[ti])
                {
                    case 1: objArrays++; break;
                    case 2: primArrays++; break;
                    default: instances++; break;
                }
            }
            summary.TopClasses = Enumerable.Range(0, typeNames.Count)
                .OrderByDescending(i => classBytes[i]).ThenBy(i => typeNames[i], StringComparer.Ordinal)
                .Take(topClasses)
                .Select(i => new ClassStat { Class = typeNames[i], Count = classCount[i], Shallow = classBytes[i] })
                .ToList();

            // Holders.
            string NodeClass(int v) => v < n ? typeNames[typeOf[Orig(v)]] : syns[v - n].Key;
            string Label(int parent, int child)
            {
                if (parent >= n)
                {
                    Syn s = syns[parent - n];
                    return s.Kind == "thread" ? "stack local" : "root";
                }
                bool direct = false;
                for (int e = start[parent]; e < start[parent + 1]; e++)
                {
                    if (targets[e] == child)
                    {
                        direct = true;
                        break;
                    }
                }
                if (!direct)
                {
                    return "~";
                }
                ClrObject po = heap.GetObject(addrArr[parent]);
                ulong ca = addrArr[child];
                try
                {
                    foreach (ClrReference r in po.EnumerateReferencesWithFields(false, true))
                    {
                        if (r.Object.Address != ca)
                        {
                            continue;
                        }
                        if (r.IsArrayElement)
                        {
                            return "[]";
                        }
                        if (r.Field != null)
                        {
                            string decl = TypeNames.Short(TypeNames.Normalize(r.Field.ContainingType?.Name));
                            return decl + "." + r.Field.Name;
                        }
                        break;
                    }
                }
                catch (Exception)
                {
                    // a field that cannot be read keeps the generic label
                }
                return "field";
            }

            var holderIds = Enumerable.Range(n, m)
                .Where(v => retained[v] > 0 && idom[v] == superRoot)
                .OrderByDescending(v => retained[v]).ThenBy(v => syns[v - n].Key, StringComparer.Ordinal)
                .Take(TopHolders).ToList();
            foreach (int hv in holderIds)
            {
                Syn s = syns[hv - n];
                var h = new Holder
                {
                    Key = s.Key,
                    Kind = s.Kind,
                    OwnerClass = s.Owner,
                    Field = s.Field,
                    RawOwnerClass = s.Raw,
                    Retained = retained[hv],
                    DominatedCount = count[hv],
                };
                int cur = hv;
                var path = h.Path;
                if ((s.Kind == "static" || s.Kind == "thread-local") && kids[hv] == 1)
                {
                    int child = heavy[hv];
                    if (s.Kind == "static")
                    {
                        path.Add("root class " + s.Owner);
                        path.Add("static " + s.Owner + "." + s.Field + " -> " + NodeClass(child));
                    }
                    else
                    {
                        path.Add("root thread-local " + s.Owner + "." + s.Field);
                        path.Add("thread-local value -> " + NodeClass(child));
                    }
                    cur = child;
                }
                else if (s.Kind == "thread")
                {
                    path.Add("root thread " + s.Owner);
                }
                else
                {
                    path.Add("root " + s.Key);
                }
                while (true)
                {
                    int k = kids[cur];
                    if (k == 0 || k >= FanOut || path.Count >= MaxPath)
                    {
                        break;
                    }
                    int hc = heavy[cur];
                    if (hc < 0 || retained[hc] * 2 < retained[cur])
                    {
                        break;
                    }
                    path.Add(Label(cur, hc) + " -> " + NodeClass(hc));
                    cur = hc;
                }
                if (cur < n || kids[cur] > 0)
                {
                    h.Accumulation = new Accumulation { Class = NodeClass(cur), Children = kids[cur] };
                }
                summary.Holders.Add(h);
            }

            // Via holders: sets that no project static dominates (they hang from a thread or stack root, a handle or
            // finalizer root, a runtime static, a static of the measurement itself, or from several roots at once).
            // Each member is attributed to the first field edge on its shortest path from a root, taken from project
            // statics first, then runtime statics, then thread and handle roots. The edge is `static:<T>.<f>` or
            // `field:<Declaring T>.<f>`; fields of the measurement's own types are skipped, so an object held by a
            // driver static ties to the first field below it.
            summary.ViaHolders = ViaHolders();
            List<ViaHolder>? ViaHolders()
            {
                const int Unset = -3;
                const int NoVia = -2;
                bool IsOwn(string owner) => IsOwnType(owner);
                bool IsRuntime(string owner) => IsRuntimeType(owner);
                // The dominator-tree ancestor that is not an object: the super root or a synthetic node.
                var anc = new int[n];
                Array.Fill(anc, -1);
                foreach (int v in order)
                {
                    if (v < n)
                    {
                        int d = idom[v];
                        anc[v] = d < n ? anc[d] : d;
                    }
                }
                bool NonProject(int a)
                {
                    if (a == superRoot)
                    {
                        return true;
                    }
                    Syn s = syns[a - n];
                    if (s.Kind == "static" || s.Kind == "thread-local")
                    {
                        return IsOwn(s.Owner) || IsRuntime(s.Owner);
                    }
                    return true;
                }
                var memberOf = new Dictionary<int, bool>();
                bool IsMember(int v)
                {
                    int a = anc[v];
                    if (a < 0)
                    {
                        return false;
                    }
                    if (!memberOf.TryGetValue(a, out bool r))
                    {
                        r = NonProject(a);
                        memberOf[a] = r;
                    }
                    return r;
                }
                bool any = false;
                for (int v = 0; v < n && !any; v++)
                {
                    any = IsMember(v);
                }
                if (!any)
                {
                    return null;
                }

                // Shortest paths from the roots, project statics first, then thread and handle roots, then runtime
                // statics, then the statics of the measurement. A node keeps the first parent that reaches it. The
                // stack comes before the runtime's statics because a set both reach (timers a local's list holds
                // and the runtime's timer queue holds while they wait) names the project's field, not the runtime's
                // own table: the table is the runtime's, the list is the program's to answer for.
                int Prio(Syn s) => s.Kind == "static" || s.Kind == "thread-local"
                    ? (IsOwn(s.Owner) ? 3 : IsRuntime(s.Owner) ? 2 : 0)
                    : 1;
                var par = new int[n];
                Array.Fill(par, -2);
                var queue2 = new List<int>();
                void Spread(int from)
                {
                    for (int q = from; q < queue2.Count; q++)
                    {
                        int v = queue2[q];
                        for (int e = start[v]; e < start[v + 1]; e++)
                        {
                            int w = targets[e];
                            if (w < n && par[w] == -2)
                            {
                                par[w] = v;
                                queue2.Add(w);
                            }
                        }
                    }
                }
                for (int phase = 0; phase < 4; phase++)
                {
                    var seeds = new List<(int Syn, int Target)>();
                    for (int si = 0; si < rowsSyn.Count; si++)
                    {
                        if (Prio(syns[si]) == phase)
                        {
                            foreach (int t in rowsSyn[si])
                            {
                                seeds.Add((n + si, t));
                            }
                        }
                    }
                    if (phase == 0 || phase == 2)
                    {
                        queue2.Clear();
                        foreach (var (sy, t) in seeds)
                        {
                            if (par[t] == -2)
                            {
                                par[t] = sy;
                                queue2.Add(t);
                            }
                        }
                        Spread(0);
                        continue;
                    }
                    // Stack and handle roots often name an object and the objects below it side by side (a local and a
                    // list in one of its fields). The seed that reaches the others goes first: reverse post-order.
                    // Inside a cycle every seed reaches every other, so the order decided the name, and it was the
                    // order the runtime listed its roots in. The seed that retains the most is the one that holds the
                    // set; a member of the set (a session that the feed's event holds) must not name it. The sort is
                    // stable: seeds that retain the same keep the order they had.
                    seeds = seeds.Select((x, i) => (x, i)).OrderByDescending(p => retained[p.x.Target]).ThenBy(p => p.i)
                        .Select(p => p.x).ToList();
                    var done = new bool[n];
                    var post = new List<int>();
                    var dfs = new Stack<(int Node, int Next)>();
                    foreach (var (_, t0) in seeds)
                    {
                        if (done[t0])
                        {
                            continue;
                        }
                        done[t0] = true;
                        dfs.Push((t0, start[t0]));
                        while (dfs.Count > 0)
                        {
                            var (v, e) = dfs.Pop();
                            if (e < start[v + 1])
                            {
                                dfs.Push((v, e + 1));
                                int w = targets[e];
                                if (w < n && !done[w])
                                {
                                    done[w] = true;
                                    dfs.Push((w, start[w]));
                                }
                            }
                            else
                            {
                                post.Add(v);
                            }
                        }
                    }
                    var seedSyn = new Dictionary<int, int>();
                    foreach (var (sy, t) in seeds)
                    {
                        seedSyn.TryAdd(t, sy);
                    }
                    // Seeds of the program's own types go before seeds of the runtime's types: what both reach is
                    // then named by the program's field, not by a field of the runtime's own structure.
                    for (int pass = 0; pass < 2; pass++)
                    {
                        for (int i = post.Count - 1; i >= 0; i--)
                        {
                            int t = post[i];
                            bool runtimeSeed = IsRuntimeType(TypeNames.Normalize(typeNames[typeOf[Orig(t)]]));
                            if ((pass == 0) == runtimeSeed)
                            {
                                continue;
                            }
                            if (seedSyn.TryGetValue(t, out int sy) && par[t] == -2)
                            {
                                par[t] = sy;
                                queue2.Clear();
                                queue2.Add(t);
                                Spread(0);
                            }
                        }
                    }
                }

                string CleanField(string name)
                {
                    int close = name.IndexOf(">k__BackingField", StringComparison.Ordinal);
                    return name.Length > 0 && name[0] == '<' && close > 1 ? name.Substring(1, close - 1) : name;
                }
                (string Decl, string Raw, string Name)? FieldOf(int parent, int child)
                {
                    if (typeKind[typeOf[Orig(parent)]] != 0)
                    {
                        return null;
                    }
                    ulong ca = addrArr[child];
                    try
                    {
                        ClrObject po = heap.GetObject(addrArr[parent]);
                        foreach (ClrReference r in po.EnumerateReferencesWithFields(false, true))
                        {
                            if (r.Object.Address == ca && !r.IsArrayElement && r.Field != null)
                            {
                                string raw = r.Field.ContainingType?.Name ?? "<unknown>";
                                return (TypeNames.Normalize(raw), raw, CleanField(r.Field.Name ?? ""));
                            }
                        }
                    }
                    catch (Exception)
                    {
                        // a parent that cannot be read has no field to name
                    }
                    return null;
                }

                var viaKeys = new List<(string Key, string Kind, string Owner, string? Raw, string Field)>();
                var viaIdx = new Dictionary<string, int>(StringComparer.Ordinal);
                int Intern(string prefix, string kind, string owner, string? raw, string field)
                {
                    string key = prefix + owner + "." + field;
                    if (!viaIdx.TryGetValue(key, out int id))
                    {
                        id = viaKeys.Count;
                        viaIdx[key] = id;
                        viaKeys.Add((key, kind, owner, raw, field));
                    }
                    return id;
                }
                var memo = new int[n];
                Array.Fill(memo, Unset);
                var stack = new List<int>();
                int ViaOf(int x)
                {
                    stack.Clear();
                    int cur = x;
                    int state;
                    while (true)
                    {
                        if (memo[cur] != Unset)
                        {
                            state = memo[cur];
                            break;
                        }
                        int p = par[cur];
                        if (p == -2)
                        {
                            memo[cur] = NoVia;
                            state = NoVia;
                            break;
                        }
                        if (p >= n)
                        {
                            Syn s = syns[p - n];
                            state = s.Kind == "static" && !IsOwn(s.Owner) && s.Field != null
                                ? Intern("static:", "static", s.Owner, s.Raw, s.Field)
                                : NoVia;
                            memo[cur] = state;
                            break;
                        }
                        stack.Add(cur);
                        cur = p;
                    }
                    for (int i = stack.Count - 1; i >= 0; i--)
                    {
                        int y = stack[i];
                        if (state == NoVia)
                        {
                            var f = FieldOf(par[y], y);
                            if (f != null && !IsOwn(f.Value.Decl))
                            {
                                state = Intern("field:", "instance", f.Value.Decl, f.Value.Decl != f.Value.Raw ? f.Value.Raw : null, f.Value.Name);
                            }
                        }
                        memo[y] = state;
                    }
                    return memo[x];
                }

                // Sum the top member of each attributed subtree: a member whose dominator has the same via is inside it.
                var sumRet = new Dictionary<int, long>();
                var sumCnt = new Dictionary<int, long>();
                var tops = new Dictionary<int, int>();
                var rep = new Dictionary<int, int>();
                var domOf = new Dictionary<int, int>();
                for (int v = 0; v < n; v++)
                {
                    if (!IsMember(v) || par[v] == -2)
                    {
                        continue;
                    }
                    int via = ViaOf(v);
                    if (via == NoVia)
                    {
                        continue;
                    }
                    int d = idom[v];
                    if (d < n && IsMember(d) && par[d] != -2 && ViaOf(d) == via)
                    {
                        continue;
                    }
                    sumRet[via] = sumRet.GetValueOrDefault(via) + retained[v];
                    sumCnt[via] = sumCnt.GetValueOrDefault(via) + count[v];
                    tops[via] = tops.GetValueOrDefault(via) + 1;
                    if (!rep.TryGetValue(via, out int r0) || retained[v] > retained[r0])
                    {
                        rep[via] = v;
                        domOf[via] = anc[v];
                    }
                }
                long min = Math.Max(retained[superRoot] / 100, ViaMinBytes);

                // The accumulation point below a top member: where the heavy path of the dominator tree fans out.
                int AccumulationPoint(int top)
                {
                    int at = top;
                    int steps = 0;
                    while (kids[at] > 0 && kids[at] < FanOut && steps++ < MaxPath)
                    {
                        int hc = heavy[at];
                        if (hc < 0 || retained[hc] * 2 < retained[at])
                        {
                            break;
                        }
                        at = hc;
                    }
                    return at;
                }

                // A set is named by the field nearest above the point where it fans out. In a cycle every root reaches
                // every member, so neither the order of the roots nor the first field below a root says who holds the
                // set. The container where the set fans out does not move, and the program's field nearest above it
                // is the one the program adds to. The walk goes backwards from that point, shortest first. It never
                // enters the objects below the point (members that point back up), and it only passes through the
                // dominator subtree of the top member: an object outside it can only hold the top member itself. When the
                // top member hangs directly under a thread or root, because a conservative word or a local holds it, its
                // dominator subtree stops at the container and the runtime objects that hold it (the delegate of an event)
                // are outside it; the walk then also passes those runtime objects, so the name does not depend on the root.
                int[]? revStart = null;
                int[]? revSrc = null;
                void BuildReverse()
                {
                    revStart = new int[n + 2];
                    for (int v = 0; v < n; v++)
                    {
                        for (int e = start[v]; e < start[v + 1]; e++)
                        {
                            int w = targets[e];
                            if (w < n)
                            {
                                revStart[w + 1]++;
                            }
                        }
                    }
                    for (int v = 0; v < n; v++)
                    {
                        revStart[v + 1] += revStart[v];
                    }
                    revSrc = new int[revStart[n]];
                    var fill = new int[n];
                    for (int v = 0; v < n; v++)
                    {
                        for (int e = start[v]; e < start[v + 1]; e++)
                        {
                            int w = targets[e];
                            if (w < n)
                            {
                                revSrc[revStart[w] + fill[w]++] = v;
                            }
                        }
                    }
                }
                bool[] SubtreeOf(int rootNode)
                {
                    var inside = new bool[n];
                    foreach (int v in order)
                    {
                        if (v < n)
                        {
                            int d = idom[v];
                            inside[v] = v == rootNode || (d >= 0 && d < n && inside[d]);
                        }
                    }
                    return inside;
                }
                (string Key, int Holder, int Held, (string Decl, string Raw, string Name) Field)? FanOutName(int top)
                {
                    int at = AccumulationPoint(top);
                    if (revStart == null)
                    {
                        BuildReverse();
                    }
                    bool[] inTop = SubtreeOf(top);
                    bool underSynthetic = idom[top] >= n;
                    bool[] belowAt = SubtreeOf(at);
                    var live = new bool[n];
                    foreach (int v in order)
                    {
                        if (v < n)
                        {
                            live[v] = true;
                        }
                    }
                    var visited = new HashSet<int> { at };
                    var frontier = new List<int> { at };
                    // Runtime objects outside the top's subtree (reached only when the top hangs under a
                    // synthetic node) are bounded separately, so they cannot use up the in-top budget.
                    // If two program fields hold the same such runtime object at the same depth, the
                    // ordinal-smaller key wins, exactly as for any other tie; that is accepted.
                    int outsideSeen = 0;
                    while (frontier.Count > 0)
                    {
                        (string Key, int Holder, int Held, (string Decl, string Raw, string Name) Field)? best = null;
                        var next = new List<int>();
                        foreach (int x in frontier.OrderBy(v => v))
                        {
                            for (int e = revStart![x]; e < revStart[x + 1]; e++)
                            {
                                int r = revSrc![e];
                                if (r == x || !live[r] || belowAt[r] || (!inTop[r] && x != top && !(underSynthetic && !inTop[x])))
                                {
                                    continue;
                                }
                                string holderType = typeNames[typeOf[Orig(r)]];
                                var f = IsOwnType(holderType) || IsRuntimeType(holderType) ? null : FieldOf(r, x);
                                if (f != null && !IsOwn(f.Value.Decl) && !IsRuntime(f.Value.Decl))
                                {
                                    string key = "field:" + f.Value.Decl + "." + f.Value.Name;
                                    if (best == null || string.CompareOrdinal(key, best.Value.Key) < 0)
                                    {
                                        best = (key, r, x, f.Value);
                                    }
                                }
                                else if ((inTop[r] || (underSynthetic && IsRuntimeType(holderType) && outsideSeen < FanOutOutsideLimit)) && visited.Add(r))
                                {
                                    next.Add(r);
                                    if (!inTop[r])
                                    {
                                        outsideSeen++;
                                    }
                                    if (visited.Count - outsideSeen > FanOutWalkLimit)
                                    {
                                        summary.Notes.Add("the walk that names a set by its fan-out stopped after " + FanOutWalkLimit + " objects; the set keeps the name of the first field below its root");
                                        return null;
                                    }
                                }
                            }
                        }
                        if (best != null)
                        {
                            return best;
                        }
                        frontier = next;
                    }
                    return null;
                }
                var namingEdge = new Dictionary<int, string>();
                {
                    var renames = new List<(int From, int To, string Edge)>();
                    foreach (int via in sumRet.Keys.OrderBy(k => viaKeys[k].Key, StringComparer.Ordinal).ToList())
                    {
                        if (sumRet[via] < min)
                        {
                            continue;
                        }
                        var name = FanOutName(rep[via]);
                        if (name == null)
                        {
                            continue;
                        }
                        var fo = name.Value;
                        int to = Intern("field:", "instance", fo.Field.Decl, fo.Field.Decl != fo.Field.Raw ? fo.Field.Raw : null, fo.Field.Name);
                        if (to != via)
                        {
                            renames.Add((via, to, NodeClass(fo.Holder) + " -> " + fo.Field.Decl + "." + fo.Field.Name + " -> " + NodeClass(fo.Held)));
                        }
                    }
                    foreach (var (from, to, edge) in renames)
                    {
                        bool larger = !rep.TryGetValue(to, out int toRep) || retained[rep[from]] > retained[toRep];
                        sumRet[to] = sumRet.GetValueOrDefault(to) + sumRet[from];
                        sumCnt[to] = sumCnt.GetValueOrDefault(to) + sumCnt[from];
                        tops[to] = tops.GetValueOrDefault(to) + tops[from];
                        if (larger)
                        {
                            rep[to] = rep[from];
                            domOf[to] = domOf[from];
                            namingEdge[to] = edge;
                        }
                        sumRet.Remove(from);
                        sumCnt.Remove(from);
                        tops.Remove(from);
                        rep.Remove(from);
                        domOf.Remove(from);
                        namingEdge.Remove(from);
                    }
                }
                var chosen = sumRet.Where(kv => kv.Value >= min)
                    .OrderByDescending(kv => kv.Value).ThenBy(kv => viaKeys[kv.Key].Key, StringComparer.Ordinal)
                    .Take(MaxVia).Select(kv => kv.Key).ToList();
                if (chosen.Count == 0)
                {
                    return null;
                }

                string EdgeLabel(int parent, int child)
                {
                    if (parent >= n && syns[parent - n].Kind == "static")
                    {
                        Syn s = syns[parent - n];
                        return "static " + s.Owner + "." + s.Field;
                    }
                    return Label(parent, child);
                }
                var result = new List<ViaHolder>();
                foreach (int via in chosen)
                {
                    var k = viaKeys[via];
                    int top = rep[via];
                    var chain = new List<int> { top };
                    for (int c = top; par[c] < n && chain.Count < 1000;)
                    {
                        c = par[c];
                        chain.Add(c);
                    }
                    int seedSyn = par[chain[chain.Count - 1]];
                    chain.Add(seedSyn);
                    chain.Reverse();
                    var path = new List<string> { chain[0] < n ? "root instance " + NodeClass(chain[0]) : "root " + syns[chain[0] - n].Key };
                    int edges = chain.Count - 1;
                    string Edge(int i) => EdgeLabel(chain[i], chain[i + 1]) + " -> " + NodeClass(chain[i + 1]);
                    if (edges + 1 > MaxPath)
                    {
                        int keepHead = MaxPath / 2 - 1;
                        int keepTail = MaxPath - 2 - keepHead;
                        for (int i = 0; i < keepHead; i++)
                        {
                            path.Add(Edge(i));
                        }
                        path.Add("... " + (edges - keepHead - keepTail) + " more");
                        for (int i = edges - keepTail; i < edges; i++)
                        {
                            path.Add(Edge(i));
                        }
                    }
                    else
                    {
                        for (int i = 0; i < edges; i++)
                        {
                            path.Add(Edge(i));
                        }
                    }
                    int at = AccumulationPoint(top);
                    if (namingEdge.TryGetValue(via, out string? edgeText))
                    {
                        path.Add(edgeText);
                    }
                    int dom = domOf[via];
                    result.Add(new ViaHolder
                    {
                        Key = k.Key,
                        Kind = k.Kind,
                        OwnerClass = k.Owner,
                        RawOwnerClass = k.Raw,
                        Field = k.Field,
                        Dominator = dom == superRoot ? "root" : syns[dom - n].Key,
                        Retained = sumRet[via],
                        DominatedCount = sumCnt[via],
                        Accumulation = new Accumulation { Class = NodeClass(at), Children = at == top && kids[at] == 0 ? tops[via] : kids[at] },
                        Path = path,
                    });
                }
                return result;
            }

            summary.Counts = new Counts
            {
                Objects = n,
                Classes = typeNames.Count,
                Instances = instances,
                ObjectArrays = objArrays,
                PrimitiveArrays = primArrays,
                Strings = strings,
                Frames = 0,
                Edges = edgeCount,
                GcRoots = gcRoots + staticSynCount,
                Reachable = reachable,
                Unreachable = n - reachable,
            };
            summary.GcRootsByKind = rootsByKind;
            if (staticSynCount > 0)
            {
                summary.GcRootsByKind["Static"] = staticSynCount;
            }
            summary.Truncated = truncated;
            summary.Notes.Add("statics read by DAC");
            summary.Notes.Add("runtime " + info.Version + " dac " + Path.GetFileName(dac));
            if (truncated)
            {
                summary.Warnings.Add("the heap has more than " + maxObjects + " objects: only the first " + maxObjects + " were read, so retained sizes are lower bounds");
            }
            if (staticFieldsSeen > 0 && staticSynCount == 0)
            {
                summary.Warnings.Add("no static field held an object: statics may not be readable in this dump");
            }
            summary.Stats.PeakRssKib = Process.GetCurrentProcess().PeakWorkingSet64 / 1024;
            return Json.Write(summary);
        }

        /// <summary>
        /// True when <paramref name="spec"/> (<c>Type.Method</c>, the entry point of the program) is on no thread's stack: no
        /// frame of the method on a stack that can be walked, and no word that points into the method's code on the stack
        /// of a thread that cannot be walked (a thread frozen in runtime code, or one that runs an exit handler, shows no
        /// usable frames, but the return address into Main stays on its stack while Main runs). A method that never ran
        /// (no code) or a spec that names no method gives false: the dump keeps the way it was asked for.
        /// </summary>
        internal static bool MainHasReturned(ClrRuntime rt, DataTarget target, string spec)
        {
            int dot = spec.LastIndexOf('.');
            if (dot <= 0 || dot == spec.Length - 1)
            {
                throw new UsageException("--main needs <Type>.<Method>");
            }
            string type = spec.Substring(0, dot);
            string method = spec.Substring(dot + 1);
            var ranges = new List<(ulong Lo, ulong Hi)>();
            foreach (ClrModule module in rt.EnumerateModules())
            {
                foreach ((ulong mt, int _) in module.EnumerateTypeDefToMethodTableMap())
                {
                    ClrType? t = rt.GetTypeByMethodTable(mt);
                    if (t == null || TypeNames.Normalize(t.Name) != type)
                    {
                        continue;
                    }
                    foreach (ClrMethod m in t.Methods)
                    {
                        if (m.Name != method)
                        {
                            continue;
                        }
                        HotColdRegions regions = m.HotColdInfo;
                        if (regions.HotStart != 0 && regions.HotSize > 0)
                        {
                            ranges.Add((regions.HotStart, regions.HotStart + regions.HotSize));
                        }
                        if (regions.ColdStart != 0 && regions.ColdSize > 0)
                        {
                            ranges.Add((regions.ColdStart, regions.ColdStart + regions.ColdSize));
                        }
                    }
                }
            }
            if (ranges.Count == 0)
            {
                return false;
            }
            bool InMain(ulong a)
            {
                foreach (var (lo, hi) in ranges)
                {
                    if (a >= lo && a < hi)
                    {
                        return true;
                    }
                }
                return false;
            }
            List<MemoryRegion>? memory = null;
            foreach (ClrThread th in rt.Threads)
            {
                if (!th.IsAlive)
                {
                    continue;
                }
                bool usable = true;
                ulong lowestSp = 0;
                try
                {
                    int frames = 0;
                    foreach (ClrStackFrame f in th.EnumerateStackTrace())
                    {
                        frames++;
                        if (f.Kind == ClrStackFrameKind.ManagedMethod && f.Method == null)
                        {
                            usable = false;
                        }
                        if (InMain(f.InstructionPointer) || (f.Method != null && f.Method.Name == method && TypeNames.Normalize(f.Method.Type?.Name) == type))
                        {
                            return false;
                        }
                        if (f.StackPointer != 0 && (lowestSp == 0 || f.StackPointer < lowestSp))
                        {
                            lowestSp = f.StackPointer;
                        }
                    }
                    usable &= frames > 0;
                }
                catch (Exception)
                {
                    usable = false;
                }
                if (!usable && StackScan.HoldsWordIn(target, th, lowestSp, InMain, ref memory))
                {
                    return false;
                }
            }
            return true;
        }

        /// <summary>
        /// Walks the stack of every managed thread on its own and reports whether each walk reached the bottom of its
        /// stack. A complete walk ends at the entry of the thread: a managed method (Main for the main thread) or the
        /// runtime's catch-handler frame that sits under every other managed thread (measured on runtime 8 and 10). A
        /// walk that fails, finds no frame, holds a managed frame without a method or stops on any other frame leaves
        /// the locals of that thread out of the roots, so a holder that only a local holds would be missing. A dump
        /// where no thread has a stack root counts as incomplete too: that is what an unwalkable main thread looked
        /// like on runtime 10.
        ///
        /// A dump that the runtime writes while Main runs freezes a thread that is inside runtime code at any
        /// instruction, and the walk of that thread then ends on an empty frame (measured: 11 of 18 dumps of a program
        /// that adds to a list from Main; the address of the object held by a local of Main was in the stack memory
        /// in every one of them and in no register). When <paramref name="target"/> is given, such a thread is read by
        /// <see cref="StackScan"/>: its walk is unusable, or it runs in cooperative mode with its leaf instruction outside
        /// managed code. Threads in preemptive mode with a usable walk keep their precise roots: they wait in native
        /// code behind a transition frame, and a scan of their stale stack words would only keep dead objects alive.
        /// The roots found are added to <paramref name="conservative"/>, the thread counts as walked, and the
        /// summary lists it.
        /// </summary>
        internal static StackWalkInfo CheckStackWalk(ClrRuntime rt, DataTarget? target = null, Func<ulong, bool>? isObject = null, List<(string Thread, ulong Address)>? conservative = null)
        {
            var info = new StackWalkInfo();
            List<MemoryRegion>? regions = null;
            foreach (ClrThread th in rt.Threads)
            {
                if (!th.IsAlive)
                {
                    continue;
                }
                info.Threads++;
                string name = "managed-" + th.ManagedThreadId;
                string? problem = null;
                var precise = new HashSet<ulong>();
                ulong lowestSp = 0;
                try
                {
                    ClrStackFrame? last = null;
                    bool emptyFrame = false;
                    var tail = new List<string>();
                    foreach (ClrStackFrame f in th.EnumerateStackTrace())
                    {
                        last = f;
                        if (f.Kind == ClrStackFrameKind.ManagedMethod && f.Method == null)
                        {
                            emptyFrame = true;
                        }
                        if (f.StackPointer != 0 && (lowestSp == 0 || f.StackPointer < lowestSp))
                        {
                            lowestSp = f.StackPointer;
                        }
                        tail.Add(f.Kind + ":" + f);
                        if (tail.Count > 4)
                        {
                            tail.RemoveAt(0);
                        }
                    }
                    foreach (ClrStackRoot r in th.EnumerateStackRoots())
                    {
                        info.StackRoots++;
                        precise.Add(r.Object.Address);
                    }
                    if (last == null)
                    {
                        problem = "no frames";
                    }
                    else if (emptyFrame)
                    {
                        problem = "the walk holds a managed frame without a method [" + string.Join(" < ", tail) + "]";
                    }
                    else if (last.Kind != ClrStackFrameKind.ManagedMethod && !(last.ToString() ?? "").Contains("DebuggerU2MCatchHandlerFrame", StringComparison.Ordinal))
                    {
                        problem = "the walk stopped at " + last + " [" + string.Join(" < ", tail) + "]";
                    }
                }
                catch (Exception e)
                {
                    problem = e.GetType().Name + ": " + e.Message;
                }

                string? reason = problem != null ? "walk unusable" : null;
                if (reason == null && target != null && th.GCMode == GCMode.Cooperative)
                {
                    // A cooperative thread with its leaf outside managed code has no transition frame to unwind from.
                    StackScan.Context? ctx = StackScan.ReadContext(target, th.OSThreadId, out string why);
                    if (ctx == null)
                    {
                        reason = "cooperative, register context unreadable";
                    }
                    else if (rt.GetMethodByInstructionPointer(ctx.Ip) == null)
                    {
                        reason = "cooperative, leaf outside managed code";
                    }
                }
                bool recovered = false;
                if (reason != null && target != null && isObject != null && conservative != null)
                {
                    var found = new List<ulong>();
                    try
                    {
                        (ScannedThread st, bool scanned) = StackScan.Scan(rt, target, th, reason, lowestSp, isObject, precise, found, ref regions);
                        if (problem != null)
                        {
                            st.Reason += ": " + problem;
                        }
                        info.Scanned.Add(st);
                        recovered = scanned;
                        if (scanned)
                        {
                            info.ConservativeRoots += found.Count;
                            foreach (ulong a in found)
                            {
                                conservative.Add((name, a));
                            }
                        }
                    }
                    catch (Exception e)
                    {
                        problem = (problem == null ? "" : problem + "; ") + "the conservative scan failed: " + e.GetType().Name + ": " + e.Message;
                    }
                }
                if (problem != null && !recovered)
                {
                    info.Incomplete.Add(name + ": " + problem);
                }
            }
            if (info.Threads > 0 && info.StackRoots == 0 && info.ConservativeRoots == 0)
            {
                info.Incomplete.Add("no thread reported a stack root");
            }
            info.Complete = info.Incomplete.Count == 0;
            return info;
        }

        /// <summary>The DAC to use: the explicit path, else the one next to the dump's runtime module.</summary>
        public static string ResolveDac(ClrInfo info, string? explicitPath)
        {
            if (explicitPath != null)
            {
                if (!File.Exists(explicitPath))
                {
                    throw new FileNotFoundException("the --dac file does not exist: " + explicitPath);
                }
                return explicitPath;
            }
            string? derived = DacPath.Derive(info.ModuleInfo?.FileName);
            if (derived != null && File.Exists(derived))
            {
                return derived;
            }
            foreach (DebugLibraryInfo lib in info.DebuggingLibraries)
            {
                if (lib.Kind == DebugLibraryKind.Dac && lib.FileName != null)
                {
                    string? dir = Path.GetDirectoryName(info.ModuleInfo?.FileName ?? "");
                    if (!string.IsNullOrEmpty(dir))
                    {
                        string p = Path.Combine(dir, lib.FileName);
                        if (File.Exists(p))
                        {
                            return p;
                        }
                    }
                }
            }
            throw new FileNotFoundException(
                "Could not find matching DAC for " + info.Version + ": install the same runtime the target ran on, or pass --dac"
                + (derived != null ? " (looked for " + derived + ")" : ""));
        }
    }

    /// <summary>What the scan of one thread found: the thread, where it stood, why it was scanned and how many roots it added.</summary>
    public sealed class ScannedThread
    {
        public string Thread { get; set; } = "";
        public string Leaf { get; set; } = "";
        public string Reason { get; set; } = "";
        public int RootsAdded { get; set; }
        public long StackBytes { get; set; }
        public bool Registers { get; set; }
        public string? Note { get; set; }
    }

    /// <summary>
    /// A conservative scan of one thread, for a thread whose precise walk cannot be trusted. A dump that the
    /// runtime writes while Main runs freezes a thread that executes runtime code (an allocation helper, an
    /// array copy, a delegate combine) at any instruction, and the unwinder of the reader then finds no frame
    /// or no frame of the program, so the locals of Main would be missing from the roots. SOS's
    /// DumpStackObjects does the same thing for the same reason: it reads every pointer-aligned word of the
    /// stack and keeps those that are the address of an object. Here the words from the stack pointer to the
    /// stack base, and the integer registers, are read; a value that is the address of a valid heap object
    /// and is not already a precise root of the thread becomes a root of the thread.
    ///
    /// Read through ClrMD 4.2 (its XML docs and the shipped assembly): IDataReader.GetThreadContext fills the
    /// native context record of the target (the Windows record layout, which ClrMD also uses for Linux and
    /// macOS dumps), IDataReader.Architecture names the layout, IThreadInfoReader gives the stack range when
    /// the dump has it, and IMemoryRegionReader gives the mapped regions, one of which holds the stack.
    /// </summary>
    internal static class StackScan
    {
        /// <summary>The most stack the scan reads for one thread (the default stacks are 1.5 to 8 MB).</summary>
        internal const long MaxStackBytes = 16L << 20;

        /// <summary>Stack read when the dump has no stack range for the thread.</summary>
        internal const long UnknownEndBytes = 1L << 20;

        internal sealed class Context
        {
            internal ulong Ip;
            internal ulong Sp;
            internal List<ulong> Registers = new();
        }

        /// <summary>Reads the register context of a thread, or null with the reason.</summary>
        internal static Context? ReadContext(DataTarget target, uint osThreadId, out string why)
        {
            why = "";
            IDataReader reader = target.DataReader;
            int size;
            int ipAt, spAt, firstReg, lastReg;
            switch (reader.Architecture)
            {
                case Architecture.X64:
                    // CONTEXT of x64: Rax at 0x78 up to R15 at 0xF0 (the stack pointer is the fifth), Rip at 0xF8.
                    size = 0x4D0;
                    ipAt = 0xF8;
                    spAt = 0x98;
                    firstReg = 0x78;
                    lastReg = 0xF0;
                    break;
                case Architecture.Arm64:
                    // ARM64_NT_CONTEXT: X0 at 8 up to X28 at 0xE8, Fp 0xF0, Lr 0xF8, Sp 0x100, Pc 0x108.
                    size = 0x390;
                    ipAt = 0x108;
                    spAt = 0x100;
                    firstReg = 8;
                    lastReg = 0xF8;
                    break;
                default:
                    why = "no register layout for " + reader.Architecture;
                    return null;
            }
            var buf = new byte[size];
            try
            {
                reader.GetThreadContext(osThreadId, 0, buf);
            }
            catch (Exception e)
            {
                why = e.GetType().Name + ": " + e.Message;
                return null;
            }
            var c = new Context
            {
                Ip = BitConverter.ToUInt64(buf, ipAt),
                Sp = BitConverter.ToUInt64(buf, spAt),
            };
            for (int o = firstReg; o <= lastReg; o += 8)
            {
                if (o != spAt)
                {
                    c.Registers.Add(BitConverter.ToUInt64(buf, o));
                }
            }
            // A context that does not read back as a thread's (a layout this code does not know) must not be trusted.
            var probe = new byte[8];
            if (c.Ip == 0 || c.Sp == 0 || reader.Read(c.Sp, probe) != 8)
            {
                why = "the register context does not hold a readable stack pointer";
                return null;
            }
            return c;
        }

        /// <summary>The module an address falls in, by file name: the one with the highest base at or below it (module sizes are not always in the dump).</summary>
        internal static string? ModuleOf(DataTarget target, ulong address)
        {
            try
            {
                ModuleInfo? best = null;
                foreach (ModuleInfo m in target.DataReader.EnumerateModules())
                {
                    if (m.ImageBase <= address && (best == null || m.ImageBase > best.ImageBase))
                    {
                        best = m;
                    }
                }
                if (best != null && address - best.ImageBase < (256UL << 20))
                {
                    return System.IO.Path.GetFileName(best.FileName);
                }
            }
            catch (Exception)
            {
                // an unreadable module list leaves the leaf unnamed
            }
            return null;
        }

        /// <summary>Where the stack of a thread ends: the thread's own base, the dump's thread record, or the end of the mapped region that holds the stack pointer.</summary>
        private static ulong StackEnd(DataTarget target, ClrThread th, ulong sp, ref List<MemoryRegion>? regions)
        {
            if (th.StackBase > sp)
            {
                return th.StackBase;
            }
            IDataReader reader = target.DataReader;
            if (reader is IThreadInfoReader threads && threads.TryGetThreadInfo(th.OSThreadId, out ThreadInfo info) && info.StackBase > sp)
            {
                return info.StackBase;
            }
            if (reader is IMemoryRegionReader mem)
            {
                try
                {
                    regions ??= mem.EnumerateMemoryRegions().OrderBy(r => r.BaseAddress).ToList();
                    int i = regions.FindIndex(r => sp >= r.BaseAddress && sp < r.BaseAddress + r.Size);
                    if (i >= 0)
                    {
                        ulong end = regions[i].BaseAddress + regions[i].Size;
                        for (int j = i + 1; j < regions.Count && regions[j].BaseAddress == end; j++)
                        {
                            end = regions[j].BaseAddress + regions[j].Size;
                        }
                        return end;
                    }
                }
                catch (Exception)
                {
                    // no region list: the fixed length below is read
                }
            }
            return 0;
        }

        /// <summary>
        /// True when a word of the stack of <paramref name="th"/> (from its stack pointer to the end of the stack) satisfies
        /// <paramref name="test"/>. False when the stack memory cannot be read.
        /// </summary>
        internal static bool HoldsWordIn(DataTarget target, ClrThread th, ulong fallbackSp, Func<ulong, bool> test, ref List<MemoryRegion>? regions)
        {
            Context? ctx = ReadContext(target, th.OSThreadId, out string _);
            ulong sp = ctx != null ? ctx.Sp : fallbackSp;
            if (sp == 0)
            {
                return false;
            }
            int ptr = Math.Max(4, target.DataReader.PointerSize);
            ulong start = (sp + (ulong)(ptr - 1)) & ~(ulong)(ptr - 1);
            ulong end = StackEnd(target, th, sp, ref regions);
            long want = end > start ? (long)Math.Min(end - start, (ulong)MaxStackBytes) : UnknownEndBytes;
            var buf = new byte[want];
            int got = target.DataReader.Read(start, buf);
            for (int i = 0; i + ptr <= got; i += ptr)
            {
                ulong v = ptr == 8 ? BitConverter.ToUInt64(buf, i) : BitConverter.ToUInt32(buf, i);
                if (v != 0 && test(v))
                {
                    return true;
                }
            }
            return false;
        }

        /// <summary>
        /// Scans one thread. <paramref name="fallbackSp"/> is the lowest stack pointer of the thread's frames, used when
        /// the register context cannot be read. Returns what was found, with the roots added to
        /// <paramref name="roots"/>; <c>Scanned</c> is false when no stack memory could be read at all.
        /// </summary>
        internal static (ScannedThread Info, bool Scanned) Scan(
            ClrRuntime rt, DataTarget target, ClrThread th, string reason, ulong fallbackSp,
            Func<ulong, bool> isObject, HashSet<ulong> precise, List<ulong> roots, ref List<MemoryRegion>? regions)
        {
            var info = new ScannedThread { Thread = "managed-" + th.ManagedThreadId, Reason = reason };
            Context? ctx = ReadContext(target, th.OSThreadId, out string why);
            ulong sp = fallbackSp;
            if (ctx != null)
            {
                sp = ctx.Sp;
                string? method = null;
                try
                {
                    ClrMethod? m = rt.GetMethodByInstructionPointer(ctx.Ip);
                    method = m == null ? null : (m.Type?.Name ?? "?") + "." + m.Name;
                }
                catch (Exception)
                {
                    // an instruction pointer the runtime cannot resolve is not managed code
                }
                info.Leaf = method ?? ("native " + (ModuleOf(target, ctx.Ip) ?? "unknown module") + " 0x" + ctx.Ip.ToString("x"));
            }
            else
            {
                info.Leaf = "unknown";
                info.Note = "the register context could not be read (" + why + "): the stack memory only was scanned";
            }
            if (sp == 0)
            {
                info.Note = (info.Note == null ? "" : info.Note + "; ") + "no stack pointer: nothing was scanned";
                return (info, false);
            }
            int ptr = Math.Max(4, target.DataReader.PointerSize);
            ulong start = (sp + (ulong)(ptr - 1)) & ~(ulong)(ptr - 1);
            ulong end = StackEnd(target, th, sp, ref regions);
            long want;
            if (end > start)
            {
                want = (long)Math.Min(end - start, (ulong)MaxStackBytes);
                if (end - start > (ulong)MaxStackBytes)
                {
                    info.Note = (info.Note == null ? "" : info.Note + "; ") + "the stack is longer than " + (MaxStackBytes >> 20) + " MB: the first " + (MaxStackBytes >> 20) + " MB from the stack pointer were scanned";
                }
            }
            else
            {
                want = UnknownEndBytes;
                info.Note = (info.Note == null ? "" : info.Note + "; ") + "the end of the stack is not in the dump: " + (UnknownEndBytes >> 10) + " KB from the stack pointer were scanned";
            }
            var buf = new byte[want];
            int got = target.DataReader.Read(start, buf);
            info.StackBytes = Math.Max(0, got);
            var seen = new HashSet<ulong>();
            void Take(ulong v)
            {
                if (v != 0 && isObject(v) && !precise.Contains(v) && seen.Add(v))
                {
                    roots.Add(v);
                }
            }
            for (int i = 0; i + ptr <= got; i += ptr)
            {
                Take(ptr == 8 ? BitConverter.ToUInt64(buf, i) : BitConverter.ToUInt32(buf, i));
            }
            if (ctx != null)
            {
                info.Registers = true;
                foreach (ulong r in ctx.Registers)
                {
                    Take(r);
                }
            }
            info.RootsAdded = seen.Count;
            return (info, got > 0);
        }
    }
}
