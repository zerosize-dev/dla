namespace Reports;

/// What a user asked for: refresh one named report once, after a short delay.
public sealed record RefreshSpec(string Id, string Report, string Owner, TimeSpan Delay)
{
    public string Title => $"{Report} for {Owner}";
}
