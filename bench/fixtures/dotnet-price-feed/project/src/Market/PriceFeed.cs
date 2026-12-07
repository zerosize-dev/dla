namespace Market;

/// The market data source. Every connected view hears every quote.
public sealed class PriceFeed
{
    public event Action<Quote>? Tick;

    public long Published { get; private set; }

    public void Publish(Quote quote)
    {
        Published++;
        Tick?.Invoke(quote);
    }

    /// How many handlers are connected right now.
    public int ListenerCount => Tick?.GetInvocationList().Length ?? 0;
}
