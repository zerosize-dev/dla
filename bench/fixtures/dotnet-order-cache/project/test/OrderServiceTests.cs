using Shop;
using Xunit;

namespace Shop.Tests;

public class OrderServiceTests
{
    private static int _run;

    private static OrderRequest Request(string customer, string id, int seed) =>
        new(customer, id, seed, "leave at door");

    /// A request id that no earlier test or round has used.
    private static string Fresh(string tag) =>
        tag + "-" + Interlocked.Increment(ref _run);

    [Fact]
    public void DiscountsApplyAtThreshold()
    {
        var pricing = new PricingService();
        var big = new OrderLine("SKU-105", "Whiteboard", 2, 8990);
        var small = new OrderLine("SKU-108", "Sticky notes", 1, 380);
        Order large = pricing.Price("a", "acme", new[] { big }, "");
        Order tiny = pricing.Price("b", "acme", new[] { small }, "");
        Order loyal = pricing.Price("c", "gold-vega", new[] { big }, "");
        Assert.Equal(17980 * 5 / 100, large.DiscountCents);
        Assert.Equal(0, tiny.DiscountCents);
        Assert.Equal(17980 * 8 / 100, loyal.DiscountCents);
        Assert.Equal(17980 - 899, large.TotalCents);
    }

    [Fact]
    public void RepeatedRequestReturnsSameOrder()
    {
        var service = new OrderService(new PricingService());
        string id = Fresh("same");
        Order first = service.Place(Request("acme", id, 3));
        Order again = service.Place(Request("acme", id, 3));
        Assert.Same(first, again);
        Assert.Equal(1, service.Placed);
        Assert.Equal(1, service.Replayed);
    }

    [Fact]
    public void DistinctRequestsGetDistinctOrders()
    {
        var service = new OrderService(new PricingService());
        Order a = service.Place(Request("acme", Fresh("a"), 3));
        Order b = service.Place(Request("acme", Fresh("b"), 4));
        Assert.NotEqual(a.Id, b.Id);
        Assert.NotNull(OrderCache.Find(a.Id));
        Assert.NotNull(OrderCache.Find(b.Id));
        Assert.True(a.ItemCount > 0);
    }
}
