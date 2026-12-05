namespace Shop;

public sealed record OrderLine(string Sku, string Title, int Quantity, long UnitCents)
{
    public long TotalCents => Quantity * UnitCents;
}

/// A priced order as it was confirmed to the client.
public sealed record Order(
    string Id,
    string Customer,
    IReadOnlyList<OrderLine> Lines,
    long SubtotalCents,
    long DiscountCents,
    string Notes)
{
    public long TotalCents => SubtotalCents - DiscountCents;

    public int ItemCount => Lines.Sum(l => l.Quantity);
}
