using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using Microsoft.Diagnostics.Runtime;

namespace DlaDotnetTools
{
    /// <summary>`heap`: reads a dump with ClrMD and writes a HeapSummary: the roots that retain memory,
    /// with real static field names and a path of field names below each.</summary>
    public static class HeapCommand
    {
        public const int TopClasses = 25;
        public const int TopHolders = 20;
        public const int MaxPath = 12;
        public const int FanOut = 16;
        public const int DefaultMaxObjects = 5_000_000;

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

        public static byte[] Run(Options o)
        {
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

            // Which objects the statics reach, so stack and handle roots that add nothing are dropped.
            var seen = new bool[n];
            var queue = new Stack<int>();
            foreach (List<int> row in rowsSyn)
            {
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
}
