using System.Text;

namespace DlaDotnetTools
{
    /// <summary>Type names in the one spelling dla compares: `Outer+Inner` becomes `Outer.Inner`, the
    /// generic arity (`List`1`) is dropped, generic arguments are joined with a comma and no space,
    /// arrays keep `[]`, and a trailing `[module.dll]` is cut.</summary>
    public static class TypeNames
    {
        public static string Normalize(string? name)
        {
            if (string.IsNullOrEmpty(name))
            {
                return "<unknown>";
            }
            string s = name!;
            int mod = s.LastIndexOf(" [", System.StringComparison.Ordinal);
            if (mod > 0 && s.EndsWith("]", System.StringComparison.Ordinal) && s.IndexOf(".dll", mod, System.StringComparison.OrdinalIgnoreCase) > 0)
            {
                s = s.Substring(0, mod);
            }
            var sb = new StringBuilder(s.Length);
            for (int i = 0; i < s.Length; i++)
            {
                char c = s[i];
                if (c == '+')
                {
                    sb.Append('.');
                }
                else if (c == '`')
                {
                    while (i + 1 < s.Length && char.IsDigit(s[i + 1]))
                    {
                        i++;
                    }
                }
                else if (c == ' ' && sb.Length > 0 && sb[sb.Length - 1] == ',')
                {
                    // "A, B" becomes "A,B"
                }
                else
                {
                    sb.Append(c);
                }
            }
            return sb.ToString();
        }

        /// <summary>The type name without generic arguments and namespace: `Ns.List&lt;T&gt;` gives `List`.</summary>
        public static string Short(string normalized)
        {
            int lt = normalized.IndexOf('<');
            string head = lt >= 0 ? normalized.Substring(0, lt) : normalized;
            int dot = head.LastIndexOf('.');
            return dot >= 0 ? head.Substring(dot + 1) : head;
        }
    }

    /// <summary>Where the runtime's debugging library (the DAC) is, derived from the dump's runtime module.</summary>
    public static class DacPath
    {
        /// <summary>The DAC file next to the runtime module the dump recorded. The module name decides the
        /// flavour, so a Windows or macOS dump gives the right name on any host.</summary>
        public static string? Derive(string? coreclrModulePath)
        {
            if (string.IsNullOrEmpty(coreclrModulePath))
            {
                return null;
            }
            string p = coreclrModulePath!;
            int cut = System.Math.Max(p.LastIndexOf('/'), p.LastIndexOf('\\'));
            string dir = cut >= 0 ? p.Substring(0, cut) : "";
            char sep = p.IndexOf('\\') >= 0 && p.IndexOf('/') < 0 ? '\\' : '/';
            string file = p.Substring(cut + 1).ToLowerInvariant();
            string dac = file.EndsWith(".dll", System.StringComparison.Ordinal) ? "mscordaccore.dll"
                : file.EndsWith(".dylib", System.StringComparison.Ordinal) ? "libmscordaccore.dylib"
                : "libmscordaccore.so";
            return dir.Length == 0 ? dac : dir + sep + dac;
        }
    }
}
