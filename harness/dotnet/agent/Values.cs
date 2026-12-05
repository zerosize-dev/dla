using System;

namespace DlaAgent
{
    /// <summary>
    /// The figures the agent writes at a checkpoint. One copy of the measurement code: the
    /// start-up hook and the xUnit v2 loop driver both use this file.
    /// </summary>
    internal static class Values
    {
        /// <summary>The bytes the managed heap holds right now (no collection is forced).</summary>
        internal static long HeapUsed()
        {
            return GC.GetTotalMemory(false);
        }
    }
}
