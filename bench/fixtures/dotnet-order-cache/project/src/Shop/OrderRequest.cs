namespace Shop;

/// What a client sends: who is buying, which request this is, and a free-text note.
public sealed record OrderRequest(string Customer, string RequestId, int BasketSeed, string Notes)
{
    /// The identifier the order gets; a retry of a request produces the same one.
    public string OrderId => $"ord-{Customer}-{RequestId}";
}
