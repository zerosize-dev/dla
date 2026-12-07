namespace Market;

/// One price update for one instrument.
public sealed record Quote(string Symbol, decimal Price, long Sequence);
