# dotnet-order-cache

Category `archetype-leak` (trap half of a pair, partner `dotnet-order-cache-bounded`).
Cause `L-COLLECT`, holder `static/global`, region `heap`.

## Mechanism

`OrderCache` keeps every confirmed order in a static `Dictionary<string, Order>`
keyed by an ID derived from the request (`ord-<customer>-<requestId>`). `Store`
adds an entry for each new request and nothing in the service removes one; the
only removal is `Reset()`, which no program path calls. About one request in eight is
a client retry that hits the cache, so the cache looks useful. The key space
grows with traffic, so the retained set grows with it.

Expected site: `src/Shop/OrderCache.cs:22` (the write into the dictionary);
alternatives: the field declaration at line 6 and the `Store` call in
`src/Shop/OrderService.cs:24`.

The project has an xunit v2 test project in `project/test` (its own `.csproj`,
referencing the program), so the v2 test loop is graded on this pair.

## Distinguishing edit (trap vs control)

The control keeps the arrival order in a queue and evicts the oldest entry past
1000 entries (see the diff below, 14 added or removed lines).

## Measurements

Toolchain: .NET SDK 8.0.134 building `net8.0` (runtime 8.0.34), workstation GC
(`DOTNET_gcServer=0`), no packages beyond the framework for the program itself.

Build, test and run:

```
cd project && dotnet build Shop.csproj && dotnet run --project Shop.csproj -- 8000
cd project/test && dotnet test
```

The numbers come from a scratch harness kept outside the repository. It loads the
built assembly, runs its entry point with the given count and, at every checkpoint
line the program prints, forces a full collection and reads `GC.GetTotalMemory(true)`.

| requests | cached orders | managed heap after full GC |
|---|---|---|
| 5000  | 4375  | 3931 KB |
| 20000 | 17500 | 15104 KB |
| 80000 | 70000 | 60391 KB |

Between the 20000 and the 80000 request runs the heap goes from 15104 KB to
60391 KB: a slope of about 0.75 KB per request, 0.86 KB per placed order, linear
in the iteration count with no plateau. Cached orders equal placed orders (7/8
of the requests).

## Test loop growth

The tests do not reset shared state and do not use a private object per test: the
order tests use a fresh request id each time, and the session tests share one
static feed and close their sessions. A loop over the tests therefore adds entries
per round here, and stays flat on the partner. Measured by loading the test
assembly and invoking each test in a loop, then a full GC (workstation GC):

| rounds | heap |
|---|---|
| 400 | 646 KB |
| 4000 | 5544 KB |

Partner `dotnet-order-cache-bounded`: 572 KB and 574 KB.
