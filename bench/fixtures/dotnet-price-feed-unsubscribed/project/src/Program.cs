using Market;

/// Load driver: clients open a price view, watch it for a moment and close it.
internal static class Program
{
    public static int Main(string[] args)
    {
        int total = args.Length > 0 ? int.Parse(args[0]) : 4000;
        int checkpoint = Math.Max(1, total / 4);
        var feed = new PriceFeed();
        var generator = new QuoteGenerator();

        long seen = 0;
        int fired = 0;
        var clock = System.Diagnostics.Stopwatch.StartNew();
        for (int i = 1; i <= total; i++)
        {
            var session = new WatchSession(feed, $"client-{i}", AlertsFor(i));
            // The market moves while a client is connected.
            feed.Publish(generator.Next());
            string symbol = QuoteGenerator.Symbols[i % QuoteGenerator.Symbols.Length];
            if (session.LastPrice(symbol) is not null)
            {
                seen++;
            }
            fired += session.AlertsFired;
            session.Close();
            if (i % checkpoint == 0)
            {
                Console.WriteLine($"after {i,6} clients: {feed.ListenerCount,6} connected views");
            }
        }
        Console.WriteLine(
            $"done: {total} clients, {feed.Published} quotes, {seen} lookups hit, " +
            $"{fired} alerts, {clock.ElapsedMilliseconds} ms");
        return 0;
    }

    private static IEnumerable<AlertRule> AlertsFor(int seed)
    {
        string symbol = QuoteGenerator.Symbols[seed % QuoteGenerator.Symbols.Length];
        yield return new AlertRule(symbol, 25m + seed % 30, above: true);
        yield return new AlertRule(symbol, 15m + seed % 20, above: false);
    }
}
