using System.Text;

namespace Reports;

/// Renders the body of a report: a header and a table of figures derived from the request.
public static class SnapshotBuilder
{
    private static readonly string[] Columns = { "region", "orders", "returns", "net", "margin" };

    public static byte[] Render(RefreshSpec spec)
    {
        var text = new StringBuilder();
        text.Append("# ").Append(spec.Title).Append('\n');
        text.Append(string.Join(" | ", Columns)).Append('\n');
        int seed = 0;
        foreach (char c in spec.Id)
        {
            seed = seed * 31 + c;
        }
        seed &= 0xFFFF;
        for (int row = 0; row < 12; row++)
        {
            int orders = Math.Abs(seed * (row + 3)) % 900 + 100;
            int returns = orders / (row + 7);
            text.Append("zone-").Append(row).Append(" | ")
                .Append(orders).Append(" | ")
                .Append(returns).Append(" | ")
                .Append(orders - returns).Append(" | ")
                .Append((orders - returns) * 100 / orders).Append("%\n");
        }
        return Encoding.UTF8.GetBytes(text.ToString());
    }

    public static int Checksum(byte[] body)
    {
        int sum = 17;
        foreach (byte b in body)
        {
            sum = unchecked(sum * 31 + b);
        }
        return sum;
    }
}
