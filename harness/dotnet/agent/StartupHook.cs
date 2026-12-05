// The start-up hook of the DLA agent. The runtime loads this assembly in the measured
// process (DOTNET_STARTUP_HOOKS) and calls Initialize once, before Main.
// The class has to be internal and in the global namespace: the runtime looks it up by
// that exact name.

internal class StartupHook
{
    public static void Initialize()
    {
        // The skeleton measures nothing yet.
    }
}
