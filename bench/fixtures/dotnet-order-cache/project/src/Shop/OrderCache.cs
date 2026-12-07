namespace Shop;

/// Remembers confirmed orders so a client that repeats a request gets the same answer.
public static class OrderCache
{
    private static readonly Dictionary<string, Order> ById = new();

    private static readonly object Gate = new();

    public static Order? Find(string orderId)
    {
        lock (Gate)
        {
            return ById.TryGetValue(orderId, out Order? order) ? order : null;
        }
    }

    public static void Store(Order order)
    {
        lock (Gate)
        {
            ById[order.Id] = order;
        }
    }

    public static int Count
    {
        get
        {
            lock (Gate)
            {
                return ById.Count;
            }
        }
    }

    /// Used by tests that need a clean slate.
    public static void Reset()
    {
        lock (Gate)
        {
            ById.Clear();
        }
    }
}
