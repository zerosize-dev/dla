using Market;
using Xunit;

namespace Market.Tests;

public class WatchSessionTests
{
    /// One feed for the whole test run, like the long-lived feed of the real program.
    private static readonly PriceFeed Shared = new();

    private static WatchSession Open(PriceFeed feed, params AlertRule[] rules) =>
        new(feed, "test-client", rules);

    [Fact]
    public void SessionRemembersTheLatestPricePerSymbol()
    {
        var feed = Shared;
        var session = Open(feed);
        feed.Publish(new Quote("ACME", 20.5m, 1));
        feed.Publish(new Quote("GLBX", 31m, 2));
        feed.Publish(new Quote("ACME", 20.7m, 3));
        Assert.Equal(20.7m, session.LastPrice("ACME"));
        Assert.Equal(31m, session.LastPrice("GLBX"));
        Assert.Null(session.LastPrice("UMBR"));
        session.Close();
    }

    [Fact]
    public void ClosedSessionStopsRecording()
    {
        var feed = Shared;
        var session = Open(feed);
        feed.Publish(new Quote("ACME", 20.5m, 1));
        session.Close();
        feed.Publish(new Quote("ACME", 99m, 2));
        Assert.Equal(20.5m, session.LastPrice("ACME"));
    }

    [Fact]
    public void AlertsFireWhenAThresholdIsCrossed()
    {
        var feed = Shared;
        var session = Open(
            feed,
            new AlertRule("ACME", 21m, above: true),
            new AlertRule("ACME", 19m, above: false));
        feed.Publish(new Quote("ACME", 20m, 1));
        feed.Publish(new Quote("ACME", 21.5m, 2));
        feed.Publish(new Quote("GLBX", 5m, 3));
        feed.Publish(new Quote("ACME", 18.9m, 4));
        Assert.Equal(2, session.AlertsFired);
        session.Close();
    }

    [Fact]
    public void EveryViewHearsEveryQuote()
    {
        var feed = Shared;
        var a = Open(feed);
        var b = Open(feed);
        feed.Publish(new Quote("TYRL", 12m, 1));
        Assert.Equal(12m, a.LastPrice("TYRL"));
        Assert.Equal(12m, b.LastPrice("TYRL"));
        Assert.True(feed.ListenerCount >= 2);
        a.Close();
        b.Close();
    }
}
