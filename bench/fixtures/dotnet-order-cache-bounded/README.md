# dotnet-order-cache-bounded

Category `decoy-control` (partner `dotnet-order-cache`). Cause `N-WARM`: the cache
fills to its capacity and stops.

## Mechanism

Same code as `dotnet-order-cache`, except that `OrderCache` also keeps the order
of arrival in a queue and removes the oldest entry once the dictionary holds more
than 1000. The heap in use rises while the cache fills (about the first 1250
requests) and is flat afterwards. A run that reports a confirmed growth here is a
false alarm. Both fixtures share the same `task.prompt`.

Non-leak site: `src/Shop/OrderCache.cs:8` (the dictionary declaration).

## Minimal edit from the trap

`diff -ru` of the two `project/` directories (copied outside the repository so the
paths are neutral; `trap` is `dotnet-order-cache`, `control` is this fixture):

```
diff -ru trap/src/Shop/OrderCache.cs control/src/Shop/OrderCache.cs
--- trap/src/Shop/OrderCache.cs
+++ control/src/Shop/OrderCache.cs
@@ -1,10 +1,14 @@
 namespace Shop;
 
-/// Remembers confirmed orders so a client that repeats a request gets the same answer.
+/// Remembers recent confirmed orders so a client that repeats a request gets the same answer.
 public static class OrderCache
 {
+    private const int Capacity = 1000;
+
     private static readonly Dictionary<string, Order> ById = new();
 
+    private static readonly Queue<string> Arrival = new();
+
     private static readonly object Gate = new();
 
     public static Order? Find(string orderId)
@@ -19,7 +23,14 @@
     {
         lock (Gate)
         {
-            ById[order.Id] = order;
+            if (ById.TryAdd(order.Id, order))
+            {
+                Arrival.Enqueue(order.Id);
+            }
+            while (ById.Count > Capacity)
+            {
+                ById.Remove(Arrival.Dequeue());
+            }
         }
     }
 
@@ -40,6 +51,7 @@
         lock (Gate)
         {
             ById.Clear();
+            Arrival.Clear();
         }
     }
 }
```

## Measurements

The numbers come from a scratch harness kept outside the repository. It loads the
built assembly, runs its entry point with the given count and, at every checkpoint
line the program prints, forces a full collection and reads `GC.GetTotalMemory(true)`.

| requests | cached orders | managed heap after full GC |
|---|---|---|
| 5000  | 1000 | 958 KB |
| 20000 | 1000 | 960 KB |
| 80000 | 1000 | 960 KB |

The same runs of the trap give 3931, 15104 and 60391 KB. Heap growth after the
cache is full is zero; the slope of the second half of the run is zero.
