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
        public void A_clean_70_ms_pause_is_chosen_over_a_moved_120_ms_pause()
        {
            // 1000 ms window at 1000 bytes per ms: the 120 ms pause let 120 KB through.
            Capture.Gap[] gaps =
            {
                G(120, 100, 100_000, 120_000),
                G(70, 500, 500_000, 0),
            };
            int pick = Capture.PickFreeze(gaps, 1000, 1_000_000, out bool moved, out string why);
            Assert.Equal(1, pick);
            Assert.False(moved);
            Assert.Equal("", why);
        }

        [Fact]
        public void A_clean_35_ms_pause_is_chosen_over_a_moved_200_ms_pause()
        {
            Capture.Gap[] gaps =
            {
                G(200, 100, 100_000, 200_000),
                G(35, 500, 500_000, 0),
            };
            int pick = Capture.PickFreeze(gaps, 1000, 1_000_000, out bool moved, out string why);
            Assert.Equal(1, pick);
            Assert.False(moved);
            Assert.Equal("", why);
        }

        [Fact]
        public void A_stall_with_allocation_across_it_is_chosen_and_marked_moved()
        {
            // 100 ms pause, 100 KB across it: the same rate as outside, but no other pause exists.
            Capture.Gap[] gaps = { G(100, 100, 100_000, 100_000), G(2, 300, 300_000, 2000) };
            int pick = Capture.PickFreeze(gaps, 1000, 1_000_000, out bool moved, out string why);
            Assert.Equal(0, pick);
            Assert.True(moved);
            Assert.Equal("", why);
        }

        [Fact]
        public void Of_two_moved_pauses_the_longer_is_chosen()
        {
            Capture.Gap[] gaps =
            {
                G(80, 100, 100_000, 80_000),
                G(150, 500, 500_000, 150_000),
                G(40, 800, 800_000, 40_000),
            };
            int pick = Capture.PickFreeze(gaps, 1000, 1_000_000, out bool moved, out string why);
            Assert.Equal(1, pick);
            Assert.True(moved);
            Assert.Equal("", why);
        }

        [Fact]
        public void A_pause_with_a_missing_reading_is_never_chosen()
        {
            Capture.Gap[] gaps =
            {
                new Capture.Gap(300, 100, -1, 5000),
                new Capture.Gap(250, 500, 5000, -1),
                G(40, 800, 5000, 20_000),
            };
            int pick = Capture.PickFreeze(gaps, 1000, 25_000, out bool moved, out _);
            Assert.Equal(2, pick);
            Assert.True(moved);
            Capture.Gap[] only = { new Capture.Gap(300, 100, -1, 5000), new Capture.Gap(250, 500, 5000, -1) };
            Assert.Equal(-1, Capture.PickFreeze(only, 1000, 25_000, out _, out string why));
            Assert.Contains("no pause of the agent's clock of 30 ms or more", why);
        }

        [Fact]
        public void A_25_ms_pause_is_not_chosen_and_the_reason_names_30_ms_and_the_largest_pause()
        {
            Capture.Gap[] gaps = { G(25, 100, 1000, 0), G(3, 200, 2000, 10) };
            int pick = Capture.PickFreeze(gaps, 400, 50_000, out bool moved, out string why);
            Assert.Equal(-1, pick);
            Assert.False(moved);
            Assert.Contains("no pause of the agent's clock of 30 ms or more", why);
            Assert.Contains("the largest was 25 ms", why);
        }

        [Fact]
        public void An_idle_window_accepts_a_40_ms_pause()
        {
            Capture.Gap[] gaps = { G(40, 100, 5000, 0), G(1, 200, 5000, 0) };
            int pick = Capture.PickFreeze(gaps, 500, 0, out bool moved, out string why);
            Assert.Equal(0, pick);
            Assert.False(moved);
            Assert.Equal("", why);
        }

        [Fact]
        public void A_pause_with_a_little_allocation_across_it_still_counts_as_clean_within_the_slack()
        {
            // Within the 16 KB of slack.
            Capture.Gap[] gaps = { G(60, 100, 5000, 8000) };
            Assert.Equal(0, Capture.PickFreeze(gaps, 300, 8000, out bool moved, out _));
            Assert.False(moved);
        }

        [Fact]
        public void No_pauses_at_all_is_not_a_freeze()
        {
            Assert.Equal(-1, Capture.PickFreeze(ReadOnlySpan<Capture.Gap>.Empty, 0, 0, out _, out string why));
            Assert.Contains("no pause", why);
        }
    }
}
