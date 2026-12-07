namespace Market;

/// A deterministic random walk over a fixed list of instruments.
public sealed class QuoteGenerator
{
    public static readonly string[] Symbols =
        { "ACME", "GLBX", "INIT", "UMBR", "HOOL", "STRK", "WAYN", "TYRL" };

    private readonly decimal[] _prices = new decimal[Symbols.Length];
    private uint _state = 2463534242u;
    private long _sequence;

    public QuoteGenerator()
    {
        for (int i = 0; i < _prices.Length; i++)
        {
            _prices[i] = 20m + i * 7.5m;
        }
    }

    public Quote Next()
    {
        int index = (int)(NextRandom() % (uint)Symbols.Length);
        decimal step = ((int)(NextRandom() % 21u) - 10) / 100m;
        _prices[index] = Math.Max(0.5m, _prices[index] + step);
        return new Quote(Symbols[index], _prices[index], ++_sequence);
    }

    private uint NextRandom()
    {
        _state ^= _state << 13;
        _state ^= _state >> 17;
        _state ^= _state << 5;
        return _state;
    }
}
