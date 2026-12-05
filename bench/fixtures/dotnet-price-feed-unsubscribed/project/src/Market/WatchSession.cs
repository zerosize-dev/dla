namespace Market;

/// A client's open price view: it keeps the recent quotes of the instruments on its watch list.
public sealed class WatchSession
{
    private const int HistorySize = 64;

    private readonly PriceFeed _feed;
    private readonly Quote?[] _recent = new Quote?[HistorySize];
    private readonly List<AlertRule> _alerts = new();
    private int _next;
    private bool _open = true;

    public WatchSession(PriceFeed feed, string client, IEnumerable<AlertRule> alerts)
    {
        _feed = feed;
        Client = client;
        _alerts.AddRange(alerts);
        _feed.Tick += OnTick;
    }

    public string Client { get; }

    public int AlertsFired => _alerts.Sum(a => a.Fired);

    public decimal? LastPrice(string symbol)
    {
        for (int i = 1; i <= HistorySize; i++)
        {
            Quote? q = _recent[(_next - i + 2 * HistorySize) % HistorySize];
            if (q is not null && q.Symbol == symbol)
            {
                return q.Price;
            }
        }
        return null;
    }

    public void Close()
    {
        _open = false;
        _feed.Tick -= OnTick;
    }

    private void OnTick(Quote quote)
    {
        if (!_open)
        {
            return;
        }
        _recent[_next] = quote;
        _next = (_next + 1) % HistorySize;
        foreach (AlertRule rule in _alerts)
        {
            rule.Check(quote);
        }
    }
}
