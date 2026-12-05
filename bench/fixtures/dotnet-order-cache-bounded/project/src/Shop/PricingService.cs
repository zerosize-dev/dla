namespace Shop;

/// Prices a basket: loyal customers and large baskets get a discount.
public sealed class PricingService
{
    private const long LargeBasketCents = 10_000;

    public Order Price(string id, string customer, IReadOnlyList<OrderLine> lines, string notes)
    {
        long subtotal = lines.Sum(l => l.TotalCents);
        long discount = 0;
        if (customer.StartsWith("gold-", StringComparison.Ordinal))
        {
            discount = subtotal * 8 / 100;
        }
        else if (subtotal >= LargeBasketCents)
        {
            discount = subtotal * 5 / 100;
        }
        return new Order(id, customer, lines, subtotal, discount, notes);
    }
}
