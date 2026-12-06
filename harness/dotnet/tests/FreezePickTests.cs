using System;
using DlaAgent;
using Xunit;

namespace DlaDotnet.Tests
{
    /// <summary>Which pause of the freeze witness is taken for the freeze of a dump.</summary>
    public class FreezePickTests
    {
        private static Capture.Gap G(double ms, double at, long before, long across)
        {
            return new Capture.Gap(ms, at, before, before + across);
        }

        [Fact]
        public void A_70_ms_pause_with_no_bytes_across_it_is_chosen_over_a_120_ms_pause_with_the_rate_across_it()
        {
            // 1000 ms window at 1000 bytes per ms: the 120 ms stall of the witness thread let 120 KB through.
            Capture.Gap[] gaps =
            {
                G(120, 100, 100_000, 120_000),
                G(70, 500, 500_000, 0),
            };
            int pick = Capture.PickFreeze(gaps, 1000, 1_000_000, out string why);
            Assert.Equal(1, pick);
            Assert.Equal("", why);
        }

        [Fact]
        public void A_25_ms_pause_is_not_chosen_and_the_reason_names_30_ms_and_the_largest_pause()
        {
            Capture.Gap[] gaps = { G(25, 100, 1000, 0), G(3, 200, 2000, 10) };
            int pick = Capture.PickFreeze(gaps, 400, 50_000, out string why);
            Assert.Equal(-1, pick);
            Assert.Contains("no pause of the agent's clock of 30 ms or more", why);
            Assert.Contains("the largest was 25 ms", why);
        }

        [Fact]
        public void A_stall_with_allocation_across_it_gives_the_had_allocation_reason()
        {
            // 100 ms stall, 100 KB across it: the same rate as outside, so the other threads ran.
            Capture.Gap[] gaps = { G(100, 100, 100_000, 100_000), G(2, 300, 300_000, 2000) };
            int pick = Capture.PickFreeze(gaps, 1000, 1_000_000, out string why);
            Assert.Equal(-1, pick);
            Assert.Contains("had allocation across it", why);
            Assert.Contains("the longest, 100 ms, had 100000 bytes allocated across it", why);
        }

        [Fact]
        public void An_idle_window_accepts_a_40_ms_pause()
        {
            Capture.Gap[] gaps = { G(40, 100, 5000, 0), G(1, 200, 5000, 0) };
            int pick = Capture.PickFreeze(gaps, 500, 0, out string why);
            Assert.Equal(0, pick);
            Assert.Equal("", why);
        }

        [Fact]
        public void A_pause_with_a_little_allocation_across_it_still_counts_when_the_rate_outside_is_zero()
        {
            // Within the 16 KB of slack.
            Capture.Gap[] gaps = { G(60, 100, 5000, 8000) };
            Assert.Equal(0, Capture.PickFreeze(gaps, 300, 8000, out _));
        }

        [Fact]
        public void No_pauses_at_all_is_not_a_freeze()
        {
            Assert.Equal(-1, Capture.PickFreeze(ReadOnlySpan<Capture.Gap>.Empty, 0, 0, out string why));
            Assert.Contains("no pause", why);
        }
    }
}
