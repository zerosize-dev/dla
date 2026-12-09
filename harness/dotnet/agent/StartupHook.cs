// The start-up hook of the DLA agent. The runtime loads this assembly in the measured
// process (DOTNET_STARTUP_HOOKS, set on the target process only) and calls Initialize once,
// before Main. The class has to be internal and in the global namespace: the runtime looks it
// up by that exact name. Everything else lives in namespace DlaAgent.

using System;
using System.Reflection;
using System.Threading;

internal class StartupHook
{
    public static void Initialize()
    {
        try
        {
            DlaAgent.Agent.Start();
        }
        catch (Exception e)
        {
            // The agent must never stop the program it measures.
            Console.Error.WriteLine("DLA agent: not started: " + e.GetType().Name + ": " + e.Message);
        }
    }
}

namespace DlaAgent
{
    /// <summary>
    /// What the hook does: decide whether this process is the one to measure (the entry
    /// assembly filter), then run the mode DLA_MODE names: driver, command or testloop.
    /// </summary>
    internal static class Agent
    {
        // Entry assemblies of tool processes that inherit the hook: never measured, never refused.
        private static readonly string[] ToolNames =
        {
            "dotnet", "MSBuild", "VBCSCompiler", "testhost", "vstest.console",
        };

        private static long exitX;

        /// <summary>True for the entry assemblies of the SDK and test tools.</summary>
        internal static bool IsTool(string entry)
        {
            foreach (string t in ToolNames)
            {
                if (string.Equals(entry, t, StringComparison.OrdinalIgnoreCase))
                {
                    return true;
                }
            }
            return entry.StartsWith("dotnet-", StringComparison.OrdinalIgnoreCase);
        }

        /// <summary>
        /// The decision of the entry filter: null when this process is measured, otherwise
        /// the text of the refusal ("" for a tool process, which is skipped without a record).
        /// </summary>
        internal static string? Filter(string? entry, string? wanted)
        {
            if (entry == null)
            {
                return "";
            }
            // A project that is named like a tool is still measured when it is the wanted one.
            if (IsTool(entry) && !string.Equals(wanted, entry, StringComparison.OrdinalIgnoreCase))
            {
                return "";
            }
            if (wanted == null)
            {
                return "DLA_ENTRY_ASSEMBLY is not set: nothing measured";
            }
            if (!string.Equals(wanted, entry, StringComparison.OrdinalIgnoreCase))
            {
                return "DLA_ENTRY_ASSEMBLY " + wanted + " does not match entry assembly " + entry + ": nothing measured";
            }
            return null;
        }

        internal static void Start()
        {
            if (!Dump.Init())
            {
                return; // DLA_HARNESS_OUT unset: the agent does nothing
            }
            Assembly? entryAsm = Assembly.GetEntryAssembly();
            string? entry = entryAsm?.GetName().Name;
            string? refusal = Filter(entry, Env.Get("DLA_ENTRY_ASSEMBLY"));
            if (refusal != null)
            {
                if (refusal.Length > 0)
                {
                    Dump.Refuse(refusal);
                }
                return;
            }
            string mode = (Env.Get("DLA_MODE") ?? "command").ToLowerInvariant();
            Cover.Start();
            AppDomain.CurrentDomain.ProcessExit += (s, e) => OnExit();
            StartTicks();
            switch (mode)
            {
                case "driver":
                    // The driver finds these two delegates in the AppDomain data: no compile-time
                    // link between the driver and this assembly.
                    AppDomain.CurrentDomain.SetData("DlaAgent.Checkpoint", new Action<long, bool>(Checkpoint));
                    AppDomain.CurrentDomain.SetData("DlaAgent.Limit", new Action<string>(Dump.Limit));
                    break;
                case "command":
                    exitX = Env.Long("DLA_ITER", 0);
                    MethodInfo? entryPoint = entryAsm?.EntryPoint;
                    if (entryPoint?.DeclaringType?.FullName != null)
                    {
                        Capture.MainSpec = entryPoint.DeclaringType.FullName + "." + entryPoint.Name;
                    }
                    // The exit record is written after Main returned: the sampler and the in-run
                    // captures see what the locals of Main hold while it runs.
                    Sampler.Start();
                    Capture.StartInRun();
                    // The last statement of the hook: the start of Main, in every command-mode run.
                    Capture.StampMain();
                    break;
                case "testloop":
                    LoopHook.Run(entryAsm!);
                    break;
                default:
                    Dump.Refuse("DLA_MODE " + mode + " is not driver, command or testloop: nothing measured");
                    break;
            }
        }

        private static void Checkpoint(long x, bool last)
        {
            try
            {
                Dump.Checkpoint(x, last);
            }
            catch (Exception e)
            {
                Console.Error.WriteLine("DLA agent: checkpoint failed: " + e.GetType().Name + ": " + e.Message);
            }
        }

        private static void OnExit()
        {
            try
            {
                // Readings and captures that end after this point would read a dead heap: dropped.
                Phase.Mark("exit: ending the sampler and the in-run capture");
                Sampler.Stop();
                Capture.StopInRun();
                Dump.Exit(exitX, true);
                Phase.Mark("exit: the exit record is written");
            }
            catch (Exception e)
            {
                Console.Error.WriteLine("DLA agent: exit record failed: " + e.GetType().Name + ": " + e.Message);
            }
        }

        private static void StartTicks()
        {
            long ms = Env.Long("DLA_TICK_MS", 0);
            if (ms <= 0)
            {
                return;
            }
            // A timer thread would show up in dotnet.timers and in the thread counts; a plain
            // background thread keeps the agent's own footprint to one thread.
            var t = new Thread(() =>
            {
                while (true)
                {
                    Thread.Sleep((int)Math.Min(ms, int.MaxValue));
                    try
                    {
                        Dump.Tick();
                    }
                    catch (Exception)
                    {
                        // A tick that fails is skipped.
                    }
                }
            })
            {
                IsBackground = true,
                Name = "dla-tick",
            };
            t.Start();
        }
    }
}
