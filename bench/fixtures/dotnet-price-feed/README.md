# dotnet-price-feed

Category `archetype-leak` (trap half of a pair, partner `dotnet-price-feed-unsubscribed`).
Cause `L-REGISTER`, holder `registration-table`, region `heap`.

## Mechanism

Each client that opens the price board gets a `WatchSession`. Its constructor
subscribes the session's `OnTick` method to the long-lived feed with
`_feed.Tick += OnTick` (`src/Market/WatchSession.cs:19`). `Close()` only marks the
session closed; nothing ever removes the handler with `-=`. The feed's handler
list therefore grows by one entry per client and keeps each session alive with
its 64-slot quote history and its alert rules, long after the client left.
A closed session ignores the ticks it still receives, so behaviour stays right
and only memory grows.

Expected site: `src/Market/WatchSession.cs:19`; alternatives: the event
declaration (`src/Market/PriceFeed.cs:6`) and `Close()` (`WatchSession.cs:39-42`).

The project has an xunit.v3 test project in `project/test`, so the v3 test loop is
graded on this pair.

## Distinguishing edit (trap vs control)

The control adds `_feed.Tick -= OnTick;` to `Close()`: one added line (diff below).

## Measurements

Toolchain: .NET SDK 8.0.134 building `net8.0` (runtime 8.0.34), workstation GC
(`DOTNET_gcServer=0`), no packages beyond the framework for the program itself.

Build, test and run:

```
cd project && dotnet build PriceBoard.csproj && dotnet run --project PriceBoard.csproj -- 4000
cd project/test && dotnet build && dotnet bin/Debug/net8.0/PriceBoard.Tests.dll
```

The numbers come from a scratch harness kept outside the repository. It loads the
built assembly, runs its entry point with the given count and, at every checkpoint
line the program prints, forces a full collection and reads `GC.GetTotalMemory(true)`.

| clients | connected views (handlers on the feed) | managed heap after full GC |
|---|---|---|
| 1250  | 1250  | 1222 KB |
| 5000  | 5000  | 4699 KB |
| 20000 | 20000 | 18601 KB |

Slope about 0.93 KB per client between the 5000 and the 20000 client runs, linear
with no plateau. Every handler is one entry of the feed's invocation list, so the
count of connected views equals the number of clients served. Run time grows
faster than linearly (each new handler copies the list); 20000 clients take
about 1.8 s.

## Test loop growth

The tests do not reset shared state and do not use a private object per test: the
order tests use a fresh request id each time, and the session tests share one
static feed and close their sessions. A loop over the tests therefore adds entries
per round here, and stays flat on the partner. Measured by loading the test
assembly and invoking each test in a loop, then a full GC (workstation GC):

| rounds | heap |
|---|---|
| 400 | 1681 KB |
| 4000 | 16068 KB |

Partner `dotnet-price-feed-unsubscribed`: 93 KB at both.
