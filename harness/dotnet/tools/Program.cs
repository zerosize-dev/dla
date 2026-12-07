using System;
using System.IO;
using System.Text;

namespace DlaDotnetTools
{
    /// <summary>The helper that reads dumps and traces for dla: `heap` and `alloc`.</summary>
    public static class Program
    {
        public const string Usage =
            "usage: DlaDotnetTools heap <dump> [--dac <path>] [--top N] [--max-objects M] [--taken exit|attach|in-run:<ms>] [--main <Type>.<Method>]\n"
            + "       DlaDotnetTools alloc <nettrace> [--pdb-dir <dir>] [--top N]";

        public static int Main(string[] args)
        {
            var stdout = new MemoryStream();
            int code = Run(args, stdout, Console.Error);
            if (code == 0)
            {
                using var o = Console.OpenStandardOutput();
                stdout.Position = 0;
                stdout.CopyTo(o);
                o.Flush();
            }
            return code;
        }

        /// <summary>Runs one command. On success the JSON is written to <paramref name="stdout"/> and the
        /// result is 0. On failure nothing is written to it, the reason goes to <paramref name="stderr"/>
        /// and the result is 2.</summary>
        public static int Run(string[] args, Stream stdout, TextWriter stderr)
        {
            try
            {
                if (args.Length == 0)
                {
                    throw new UsageException("no command given");
                }
                byte[] json;
                switch (args[0])
                {
                    case "heap":
                        json = HeapCommand.Run(Options.Parse(args, "--dac", "--top", "--max-objects", "--taken", "--main"));
                        break;
                    case "alloc":
                        json = AllocCommand.Run(Options.Parse(args, "--pdb-dir", "--top"));
                        break;
                    default:
                        throw new UsageException("unknown command '" + args[0] + "'");
                }
                stdout.Write(json, 0, json.Length);
                return 0;
            }
            catch (UsageException e)
            {
                stderr.WriteLine(e.Message);
                stderr.WriteLine(Usage);
                return 2;
            }
            catch (Exception e)
            {
                stderr.WriteLine(e.Message);
                return 2;
            }
        }
    }

    /// <summary>A bad command line.</summary>
    public sealed class UsageException : Exception
    {
        public UsageException(string message) : base(message) { }
    }

    /// <summary>The parsed arguments of one command: the file and the `--name value` options.</summary>
    public sealed class Options
    {
        public string File { get; private set; } = "";
        private readonly System.Collections.Generic.Dictionary<string, string> values = new();

        public static Options Parse(string[] args, params string[] known)
        {
            var o = new Options();
            bool haveFile = false;
            for (int i = 1; i < args.Length; i++)
            {
                string a = args[i];
                if (a.StartsWith("--", StringComparison.Ordinal))
                {
                    if (Array.IndexOf(known, a) < 0)
                    {
                        throw new UsageException("unknown option " + a);
                    }
                    if (i + 1 >= args.Length)
                    {
                        throw new UsageException("option " + a + " needs a value");
                    }
                    o.values[a] = args[++i];
                }
                else if (!haveFile)
                {
                    o.File = a;
                    haveFile = true;
                }
                else
                {
                    throw new UsageException("unexpected argument '" + a + "'");
                }
            }
            if (!haveFile)
            {
                throw new UsageException("the " + args[0] + " command needs a file");
            }
            return o;
        }

        public string? Get(string name) => values.TryGetValue(name, out var v) ? v : null;

        public int GetInt(string name, int fallback, int min)
        {
            string? v = Get(name);
            if (v == null)
            {
                return fallback;
            }
            if (!int.TryParse(v, System.Globalization.NumberStyles.None, System.Globalization.CultureInfo.InvariantCulture, out int n) || n < min)
            {
                throw new UsageException("option " + name + " needs a whole number of at least " + min + ", got '" + v + "'");
            }
            return n;
        }
    }
}
