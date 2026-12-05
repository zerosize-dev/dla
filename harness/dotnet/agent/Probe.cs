using System;
using System.Collections;
using System.Collections.Generic;
using System.IO;
using System.Reflection;
using System.Text.Json;

namespace DlaAgent
{
    /// <summary>
    /// Probes: DLA_HARNESS_PROBES names a probes.json; every DotnetStatic and DotnetClass entry
    /// is read by reflection at each checkpoint. DotnetInstance needs a heap walk and is refused.
    /// </summary>
    internal static class Probe
    {
        private const BindingFlags StaticFlags =
            BindingFlags.Static | BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.FlattenHierarchy;

        private static List<Spec>? specs;
        private static bool noted;

        /// <summary>The kind spelling compared ignoring case, '-' and '_'.</summary>
        internal static string NormalKind(string kind)
        {
            return kind.Replace("-", "").Replace("_", "").ToLowerInvariant();
        }

        /// <summary>Parses a probes.json text (an array, or an object with a probes array).</summary>
        internal static List<Spec> Parse(string json)
        {
            var list = new List<Spec>();
            using (JsonDocument doc = JsonDocument.Parse(json))
            {
                JsonElement root = doc.RootElement;
                if (root.ValueKind == JsonValueKind.Object && root.TryGetProperty("probes", out JsonElement inner))
                {
                    root = inner;
                }
                if (root.ValueKind != JsonValueKind.Array)
                {
                    return list;
                }
                foreach (JsonElement e in root.EnumerateArray())
                {
                    if (e.ValueKind != JsonValueKind.Object)
                    {
                        continue;
                    }
                    JsonElement t = e.TryGetProperty("target", out JsonElement tt) && tt.ValueKind == JsonValueKind.Object ? tt : e;
                    string kind = Str(t, "kind");
                    if (!NormalKind(kind).StartsWith("dotnet", StringComparison.Ordinal))
                    {
                        continue; // another runtime's probe
                    }
                    list.Add(new Spec
                    {
                        Id = Str(e, "id"),
                        Kind = NormalKind(kind),
                        TypeName = Str(t, "type_name"),
                        Field = t.TryGetProperty("field", out _) ? Str(t, "field") : null,
                    });
                }
            }
            return list;
        }

        /// <summary>A parsed probe entry.</summary>
        internal sealed class Spec
        {
            internal string Id = "";
            internal string Kind = "";
            internal string TypeName = "";
            internal string? Field;
        }

        private static string Str(JsonElement e, string name)
        {
            return e.TryGetProperty(name, out JsonElement v) && v.ValueKind == JsonValueKind.String ? v.GetString() ?? "" : "";
        }

        /// <summary>Reads every probe; never throws.</summary>
        internal static List<ProbeResult> ReadAll(ICollection<string> limitations)
        {
            var results = new List<ProbeResult>();
            if (specs == null)
            {
                specs = new List<Spec>();
                string? file = Env.Get("DLA_HARNESS_PROBES");
                if (file != null)
                {
                    try
                    {
                        specs.AddRange(Parse(File.ReadAllText(file)));
                    }
                    catch (Exception e)
                    {
                        limitations.Add("probes.json unreadable: " + e.GetType().Name + ": " + e.Message);
                    }
                }
            }
            foreach (Spec s in specs)
            {
                try
                {
                    ReadOne(s, results);
                }
                catch (Exception e)
                {
                    results.Add(new ProbeResult { Id = s.Id, Path = s.TypeName, Error = e.GetType().Name + ": " + e.Message });
                }
            }
            if (results.Count > 0 && !noted)
            {
                noted = true;
                limitations.Add("a probe read can run the static constructor of the probed type");
            }
            return results;
        }

        internal static void ReadOne(Spec s, List<ProbeResult> results)
        {
            if (s.Kind == "dotnetinstance")
            {
                results.Add(new ProbeResult
                {
                    Id = s.Id,
                    Name = s.TypeName,
                    Path = s.TypeName,
                    Error = "not supported for dotnet: instance probes need a heap walk; use the heap capture",
                });
                return;
            }
            Type? type = FindType(s.TypeName);
            if (type == null)
            {
                results.Add(new ProbeResult { Id = s.Id, Name = s.TypeName, Path = s.TypeName, Error = "type not loaded: " + s.TypeName });
                return;
            }
            if (s.Kind == "dotnetclass")
            {
                foreach (FieldInfo f in type.GetFields(StaticFlags))
                {
                    if (f.IsLiteral || f.DeclaringType != type)
                    {
                        continue;
                    }
                    try
                    {
                        object? value = f.GetValue(null);
                        long? size = value == null || value is string ? null : SizeOf(value);
                        if (size == null)
                        {
                            continue; // not a holder: a number, a string, an unset field
                        }
                        results.Add(new ProbeResult { Id = s.Id, Name = f.Name, Path = s.TypeName + "." + f.Name, Size = size });
                    }
                    catch (Exception e)
                    {
                        Exception inner = e is TargetInvocationException && e.InnerException != null ? e.InnerException : e;
                        results.Add(new ProbeResult
                        {
                            Id = s.Id,
                            Name = f.Name,
                            Path = s.TypeName + "." + f.Name,
                            Error = inner.GetType().Name + ": " + inner.Message,
                        });
                    }
                }
                return;
            }
            string field = s.Field ?? "";
            string path = s.TypeName + "." + field;
            FieldInfo? fi = type.GetField(field, StaticFlags);
            object? v;
            if (fi != null)
            {
                v = fi.GetValue(null);
            }
            else
            {
                PropertyInfo? pi = type.GetProperty(field, StaticFlags);
                if (pi == null || pi.GetIndexParameters().Length != 0 || !pi.CanRead)
                {
                    results.Add(new ProbeResult { Id = s.Id, Name = field, Path = path, Error = "no such static field" });
                    return;
                }
                v = pi.GetValue(null);
            }
            if (v == null)
            {
                results.Add(new ProbeResult { Id = s.Id, Name = field, Path = path, Error = "the value is null" });
                return;
            }
            long? n = SizeOf(v);
            if (n == null)
            {
                results.Add(new ProbeResult { Id = s.Id, Name = field, Path = path, Error = "no size: " + v.GetType().FullName + " has no Count or Length" });
                return;
            }
            results.Add(new ProbeResult { Id = s.Id, Name = field, Path = path, Size = n });
        }

        /// <summary>
        /// The entries of a holder: an array's length, ICollection.Count, a delegate's invocation
        /// list, or a public Count or Length property. Null when the object has none.
        /// </summary>
        internal static long? SizeOf(object value)
        {
            if (value is Array a)
            {
                return a.LongLength;
            }
            if (value is ICollection c)
            {
                return c.Count;
            }
            if (value is Delegate d)
            {
                return d.GetInvocationList().Length;
            }
            foreach (string name in new[] { "Count", "Length" })
            {
                PropertyInfo? p = value.GetType().GetProperty(name, BindingFlags.Public | BindingFlags.Instance);
                if (p != null && p.GetIndexParameters().Length == 0 && p.CanRead)
                {
                    object? n = p.GetValue(value);
                    if (n is int i)
                    {
                        return i;
                    }
                    if (n is long l)
                    {
                        return l;
                    }
                }
            }
            return null;
        }

        /// <summary>
        /// Finds a loaded type by its source name. A nested type is written with dots
        /// (<c>Ns.Outer.Inner</c>) and named with '+' by the runtime: the dots are turned into '+'
        /// from the right, one more each time.
        /// </summary>
        internal static Type? FindType(string name)
        {
            string n = name;
            while (true)
            {
                foreach (System.Reflection.Assembly asm in AppDomain.CurrentDomain.GetAssemblies())
                {
                    Type? t;
                    try
                    {
                        t = asm.GetType(n, false);
                    }
                    catch (Exception)
                    {
                        continue;
                    }
                    if (t != null)
                    {
                        return t;
                    }
                }
                int dot = n.LastIndexOf('.');
                if (dot < 0)
                {
                    return null;
                }
                n = n.Substring(0, dot) + "+" + n.Substring(dot + 1);
            }
        }
    }
}
