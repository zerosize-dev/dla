# dotnet-price-feed-unsubscribed

Category `decoy-control` (partner `dotnet-price-feed`). Cause `N-WARM`: every
session removes its handler when it closes, so the feed never holds more than the
sessions that are open.

## Mechanism

Same code as `dotnet-price-feed`, except that `WatchSession.Close()` also runs
`_feed.Tick -= OnTick`. At every checkpoint the feed has no handler (the driver
closes each session before the next client arrives) and the heap is flat from the
first checkpoint. A run that reports a confirmed growth here is a false alarm.
Both fixtures share the same `task.prompt`.

Non-leak site: `src/Market/WatchSession.cs:19` (the subscription).

## Minimal edit from the trap

`diff -ru` of the two `project/` directories (`trap` is `dotnet-price-feed`,
`control` is this fixture):

```
diff -ru trap/src/Market/WatchSession.cs control/src/Market/WatchSession.cs
--- trap/src/Market/WatchSession.cs
+++ control/src/Market/WatchSession.cs
@@ -39,6 +39,7 @@
     public void Close()
     {
         _open = false;
+        _feed.Tick -= OnTick;
     }
 
     private void OnTick(Quote quote)
```

## Measurements

The numbers come from a scratch harness kept outside the repository. It loads the
built assembly, runs its entry point with the given count and, at every checkpoint
line the program prints, forces a full collection and reads `GC.GetTotalMemory(true)`.

| clients | connected views | managed heap after full GC |
|---|---|---|
| 1250  | 0 | 65 KB |
| 5000  | 0 | 66 KB |
| 20000 | 0 | 65 KB |

The same runs of the trap give 1222, 4699 and 18601 KB. The slope is zero.
