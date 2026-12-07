namespace Market;

/// Fires when an instrument crosses a price the user chose.
public sealed class AlertRule
{
    public AlertRule(string symbol, decimal threshold, bool above)
    {
        Symbol = symbol;
        Threshold = threshold;
        Above = above;
    }

    public string Symbol { get; }

    public decimal Threshold { get; }

    public bool Above { get; }

    public int Fired { get; private set; }

    public bool Check(Quote quote)
    {
        if (quote.Symbol != Symbol)
        {
            return false;
        }
        bool crossed = Above ? quote.Price >= Threshold : quote.Price <= Threshold;
        if (crossed)
        {
            Fired++;
        }
        return crossed;
    }
}
