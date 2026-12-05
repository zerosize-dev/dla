namespace Shop;

/// Places orders: prices the basket and answers repeats from the cache.
public sealed class OrderService
{
    private readonly PricingService _pricing;

    public OrderService(PricingService pricing) => _pricing = pricing;

    public int Placed { get; private set; }

    public int Replayed { get; private set; }

    public Order Place(OrderRequest request)
    {
        string id = request.OrderId;
        Order? known = OrderCache.Find(id);
        if (known is not null)
        {
            Replayed++;
            return known;
        }
        Order order = _pricing.Price(id, request.Customer, Basket(request.BasketSeed), request.Notes);
        OrderCache.Store(order);
        Placed++;
        return order;
    }

    private static List<OrderLine> Basket(int seed)
    {
        var lines = new List<OrderLine>();
        int distinct = 2 + ((seed % 4) + 4) % 4;
        for (int i = 0; i < distinct; i++)
        {
            Catalog.Product product = Catalog.At(seed * 7 + i * 3);
            int quantity = 1 + ((seed + i) % 5 + 5) % 5;
            lines.Add(new OrderLine(product.Sku, product.Title, quantity, product.PriceCents));
        }
        return lines;
    }
}
