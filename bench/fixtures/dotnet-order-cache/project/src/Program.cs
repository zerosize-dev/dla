using Shop;

/// Load driver: replays a stream of order requests against the service.
internal static class Program
{
    private static readonly string[] Customers =
        { "acme", "gold-harbor", "initech", "gold-vega", "umbrella", "globex" };

    public static int Main(string[] args)
    {
        int total = args.Length > 0 ? int.Parse(args[0]) : 5000;
        int checkpoint = Math.Max(1, total / 4);
        var service = new OrderService(new PricingService());

        long revenue = 0;
        var clock = System.Diagnostics.Stopwatch.StartNew();
        for (int i = 1; i <= total; i++)
        {
            // Every eighth request is a client retrying one it sent a moment ago.
            int source = i % 8 == 0 ? i - 3 : i;
            var request = new OrderRequest(
                Customers[source % Customers.Length],
                (source * 0x9E3779B1u).ToString("x"),
                source,
                DescribeDelivery(source));
            revenue += service.Place(request).TotalCents;
            if (i % checkpoint == 0)
            {
                Console.WriteLine($"after {i,6} requests: cached {OrderCache.Count,6} orders");
            }
        }
        Console.WriteLine(
            $"done: {total} requests, {service.Placed} placed, {service.Replayed} replayed, " +
            $"revenue {revenue} cents, {clock.ElapsedMilliseconds} ms");
        return 0;
    }

    private static string DescribeDelivery(int seed)
    {
        var text = new System.Text.StringBuilder("Deliver to dock ").Append(seed % 40).Append(", ring twice;");
        for (int i = 0; i < 6; i++)
        {
            text.Append(" leave with reception desk ").Append((seed + i) % 17).Append(',');
        }
        return text.ToString();
    }
}
