package @@DLA_PACKAGE@@;

import dla.harness.DlaDump;

/**
 * DLA loop driver. One process, one checkpoint record per round (x = units completed).
 * Fill the two DLA-HOOK bodies below and nothing else; keep the loop as it is.
 *
 * <p>Keys: DLA_KEY_MODE=fresh uses key = i (every unit sees a new key); DLA_KEY_MODE=repeated
 * uses key = i % repeat (the key space is bounded). Rounds: DLA_WARMUP warm-up rounds, then
 * DLA_ROUNDS measured rounds of DLA_STEP units each (the defaults are baked in at generation).
 */
public final class @@DLA_CLASS@@ {
    private @@DLA_CLASS@@() {}

    /** Builds the object graph under test once, before the first round. */
    static void setup() throws Exception {
        // DLA-HOOK setup: construct the services/caches/pools the workload needs (use package-private API if useful); keep references in static fields of this class if the unit needs them
        throw new UnsupportedOperationException("DLA-HOOK setup has not been filled in");
    }

    // DLA-CHOICE-BEGIN
    private static final int[] CHOICE_N = new int[8]; // the n of each slot seen so far

    /**
     * Choice number {@code slot} of {@code n} options, from the digits of {@code key} in mixed radix.
     * Deterministic, no allocation and no state beyond the n of each slot (8 slots): the
     * combinations of the slots used in order 0, 1, 2, ... all occur within n0*n1*... keys.
     */
    static int choice(int key, int slot, int n) {
        long div = 1;
        for (int j = 0; j < slot && j < 8; j++) {
            div *= Math.max(CHOICE_N[j], 1);
        }
        if (slot < 8) {
            CHOICE_N[slot] = n;
        }
        return (int) ((key / div) % n);
    }

    private static String choicesNote(int done) {
        int slots = 0;
        long product = 1;
        for (int n : CHOICE_N) {
            if (n > 0) {
                slots++;
                product *= n;
            }
        }
        if (slots == 0) {
            return null;
        }
        long took = Math.min(product, done);
        return "the units took " + took + " combinations of " + slots + " choices"
            + (product > took ? " (of " + product + " possible)" : "");
    }
    private static final int ON_POOL_SIZE = 4;
    private static final java.util.Set<Long> ON_SEEN = new java.util.HashSet<>(); // ids of the threads that ran a task
    private static int onTasks;
    private static int onReused;
    private static java.util.concurrent.ExecutorService[] onPool;
    private static int onNext;

    private static synchronized void onRecord() {
        onTasks++;
        if (!ON_SEEN.add(Thread.currentThread().getId())) {
            onReused++;
        }
    }

    private static synchronized java.util.concurrent.ExecutorService onPoolNext() {
        if (onPool == null) {
            onPool = new java.util.concurrent.ExecutorService[ON_POOL_SIZE];
            for (int i = 0; i < ON_POOL_SIZE; i++) {
                onPool[i] = java.util.concurrent.Executors.newSingleThreadExecutor(r -> {
                    Thread t = new Thread(r, "dla-on-pool");
                    t.setDaemon(true);
                    return t;
                });
            }
        }
        return onPool[onNext++ % ON_POOL_SIZE];
    }

    /**
     * Runs {@code task} on the threads {@code where} names, waits for it (a unit stays one unit),
     * re-throws its error, and counts the tasks and the threads they ran on. {@code where}:
     * "caller" (this thread), "pool" (a fixed pool of 4 threads kept across units, used in turn),
     * "shared" (the runtime's common fork-join pool; when that pool has a parallelism of 1 or
     * less, as on a one-CPU machine, a task can run on the caller, so "shared" then runs on the
     * kept pool, the same as "pool"), "fresh" (a new thread that ends, joined).
     */
    static void on(String where, Runnable task) {
        java.util.concurrent.atomic.AtomicReference<Throwable> failed = new java.util.concurrent.atomic.AtomicReference<>();
        Runnable run = () -> {
            onRecord();
            try {
                task.run();
            } catch (Throwable t) {
                failed.set(t);
            }
        };
        try {
            switch (where) {
                case "caller":
                    run.run();
                    break;
                case "pool":
                    onPoolNext().submit(run).get();
                    break;
                case "shared":
                    if (java.util.concurrent.ForkJoinPool.getCommonPoolParallelism() <= -1) {
                        onPoolNext().submit(run).get();
                    } else {
                        java.util.concurrent.ForkJoinPool.commonPool().submit(run).get();
                    }
                    break;
                case "fresh":
                    Thread t = new Thread(run, "dla-on-fresh");
                    t.setDaemon(true);
                    t.start();
                    t.join();
                    break;
                default:
                    throw new IllegalArgumentException("on: where is caller, pool, shared or fresh, not " + where);
            }
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new IllegalStateException(e);
        } catch (java.util.concurrent.ExecutionException e) {
            throw new IllegalStateException(e.getCause());
        }
        Throwable err = failed.get();
        if (err instanceof RuntimeException) {
            throw (RuntimeException) err;
        }
        if (err instanceof Error) {
            throw (Error) err;
        }
        if (err != null) {
            throw new RuntimeException(err);
        }
    }

    private static synchronized String threadsNote() {
        if (onTasks == 0) {
            return null;
        }
        return "the units ran " + onTasks + " tasks on " + ON_SEEN.size() + " threads, " + onReused + " on a reused thread";
    }
    // DLA-CHOICE-END

    /**
     * One unit of work for the given key: the same call a request/job/event would make.
     * i is the 1-based unit number; key is already mapped for the key mode.
     */
    static void unit(int i, int key) throws Exception {
        // Choices: choice(key, slot, n) is choice number slot of n options, taken from the digits of key in mixed radix (all combinations of the slots occur within n1*n2*... keys).
        // Write the unit as choices (depth, which object gets the ending call, when intermediates are released, the order of releases, success or failure), not as one fixed sequence.
        // Targets kept per thread: run the unit's work through on("caller" | "pool" | "shared" | "fresh", task); the tool counts the tasks, the threads and the tasks on a reused thread.
        // DLA-HOOK unit: perform exactly one unit of the workload for this key (derive request ids/names/payloads from key so a repeated key reproduces an earlier request)
        throw new UnsupportedOperationException("DLA-HOOK unit has not been filled in");
    }

    /**
     * Time limit of this process in seconds (`dla harness run` sets DLA_TIME_LIMIT_SECS from the
     * harness timeout; 0 or unset = no fitting). Once MIN_STEP units of a round have run (inside
     * the first round, so one slow round cannot outlast the limit before the first look) and after
     * every round, the loop lowers the step of the round in progress and of the rounds left when
     * the units left would not fit (margin: 15 percent and 5 seconds), never below MIN_STEP. 10
     * units: with fewer, the per-round costs (the forced collection and the checkpoint) and the
     * heap noise swamp a leak of one entry per unit. The x axis stays the cumulative unit count.
     */
    private static final double LIMIT_SECS = doubleEnv("DLA_TIME_LIMIT_SECS");
    private static final int MIN_STEP = 10;
    private static int step;
    private static int done;
    private static boolean warned;
    private static long loopStart;

    /** Lowers {@code step} when the units left would not fit; inRound units of the round have run. */
    private static void fit(int round, int total, int inRound) {
        if (!(LIMIT_SECS > 0) || done == 0) {
            return;
        }
        int left = total - round;
        double perUnit = (System.nanoTime() - loopStart) / 1e9 / done;
        double uptime = java.lang.management.ManagementFactory.getRuntimeMXBean().getUptime() / 1000.0;
        double budget = LIMIT_SECS * 0.85 - 5 - uptime;
        double need = perUnit * ((double) step - inRound + (double) step * left);
        if (need <= budget) {
            return;
        }
        int units = (int) (budget / perUnit);
        int lowered = Math.max(Math.min(MIN_STEP, step), Math.min(step, (units + inRound) / (left + 1)));
        if (lowered < step) {
            DlaDump.addLimitations(java.util.List.of(String.format(java.util.Locale.ROOT,
                "the driver lowered its step from %d to %d units per round in round %d (after %d units of it): one unit takes %.1f ms and the %s s time limit would cut the process (the x axis is still the cumulative unit count)",
                step, lowered, round, inRound, perUnit * 1000, Double.toString(LIMIT_SECS))));
            step = lowered;
        }
        need = perUnit * ((double) step - inRound + (double) step * left);
        if (!warned && need > budget) {
            warned = true;
            DlaDump.addLimitations(java.util.List.of(String.format(java.util.Locale.ROOT,
                "the unit is too slow for a series: even %d units per round (the floor) needs %.0f s for the units left and %.0f s remain; make the unit cheaper (one call, no sleeps, smaller payloads) or raise timeout_secs in harness.json",
                step, need, Math.max(0.0, budget))));
        }
    }

    /** Runs the rounds. */
    public static void main(String[] args) throws Exception {
        int code = 0;
        try {
            run();
        } catch (Throwable t) {
            t.printStackTrace();
            code = 1;
        }
        // The JVM ends when the loop is done and the last checkpoint is written: non-daemon threads
        // and servers of the units must not hold it until the kill (shutdown hooks still run).
        System.out.flush();
        System.err.flush();
        System.exit(code);
    }

    private static void run() throws Exception {
        int stepDefault = intEnv("DLA_STEP", @@DLA_STEP@@);
        int warmup = intEnv("DLA_WARMUP", @@DLA_WARMUP@@);
        int rounds = intEnv("DLA_ROUNDS", @@DLA_ROUNDS@@);
        int repeat = intEnv("DLA_REPEAT", @@DLA_REPEAT@@);
        boolean repeated = "repeated".equals(System.getenv("DLA_KEY_MODE"));

        setup();
        int total = warmup + rounds;
        step = stepDefault;
        done = 0;
        loopStart = System.nanoTime();
        for (int round = 1; round <= total; round++) {
            for (int k = 0; k < step; k++) {
                int i = ++done;
                unit(i, repeated ? i % repeat : i);
                if (k + 1 == Math.min(MIN_STEP, stepDefault)) {
                    fit(round, total, k + 1);
                }
            }
            if (round == total) {
                String line = choicesNote(done);
                if (line != null) {
                    DlaDump.addLimitations(java.util.List.of(line));
                }
                String threads = threadsNote();
                if (threads != null) {
                    DlaDump.addLimitations(java.util.List.of(threads));
                }
            }
            DlaDump.checkpoint(done, round == total);
            if (round < total) {
                fit(round + 1, total, 0);
            }
        }
    }

    private static double doubleEnv(String name) {
        String v = System.getenv(name);
        try {
            return v == null || v.isEmpty() ? 0 : Double.parseDouble(v.trim());
        } catch (NumberFormatException e) {
            return 0;
        }
    }

    private static int intEnv(String name, int fallback) {
        String v = System.getenv(name);
        try {
            return v == null || v.isEmpty() ? fallback : Integer.parseInt(v.trim());
        } catch (NumberFormatException e) {
            return fallback;
        }
    }
}
