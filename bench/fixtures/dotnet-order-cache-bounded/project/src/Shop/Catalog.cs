namespace Shop;

/// The fixed product list the shop sells.
public static class Catalog
{
    public sealed record Product(string Sku, string Title, long PriceCents);

    private static readonly Product[] Products =
    {
        new("SKU-101", "Desk lamp", 2450),
        new("SKU-102", "Monitor arm", 6900),
        new("SKU-103", "Keyboard", 4590),
        new("SKU-104", "Headset", 7990),
        new("SKU-105", "Whiteboard", 8990),
        new("SKU-106", "Cable tray", 1290),
        new("SKU-107", "Footrest", 3150),
        new("SKU-108", "Sticky notes", 380),
        new("SKU-109", "Desk mat", 2200),
        new("SKU-110", "Webcam", 5400),
    };

    public static Product At(int index) => Products[((index % Products.Length) + Products.Length) % Products.Length];
}
