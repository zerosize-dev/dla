using System;
using System.Collections.Generic;
using Xunit;

// A small xUnit v2 test project for the loop tests. Every test adds 1 MiB to a static list, so
// the heap grows with every run of the suite. DLA_APP_FAIL=1 makes one test fail.
public class LeakTests
{
    private static readonly List<byte[]> Kept = new List<byte[]>();

    private static int Leak()
    {
        Kept.Add(new byte[1024 * 1024]);
        return Kept.Count;
    }

    [Fact] public void First() { Assert.True(Leak() > 0); }
    [Fact] public void Second() { Assert.True(Leak() > 0); }
    [Fact] public void Third() { Assert.True(Leak() > 0); }
    [Fact] public void Fourth() { Assert.True(Leak() > 0); }

    [Fact]
    public void Fifth()
    {
        Assert.True(Leak() > 0);
        if (Environment.GetEnvironmentVariable("DLA_APP_FAIL") == "1")
        {
            Assert.Equal(1, 2);
        }
    }
}
