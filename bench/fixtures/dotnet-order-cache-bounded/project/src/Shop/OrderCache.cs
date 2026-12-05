namespace Shop;

/// Remembers recent confirmed orders so a client that repeats a request gets the same answer.
public static class OrderCache
{
    private const int Capacity = 1000;

    private static readonly Dictionary<string, Order> ById = new();

    private static readonly Queue<string> Arrival = new();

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
            if (ById.TryAdd(order.Id, order))
            {
                Arrival.Enqueue(order.Id);
            }
            while (ById.Count > Capacity)
            {
                ById.Remove(Arrival.Dequeue());
            }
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
            Arrival.Clear();
        }
    }
}
