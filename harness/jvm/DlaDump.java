package dla.harness;

import java.io.IOException;
import java.lang.instrument.Instrumentation;
import java.lang.management.ClassLoadingMXBean;
import java.lang.management.CompilationMXBean;
import java.lang.management.ManagementFactory;
import java.lang.management.MemoryMXBean;
import java.lang.management.MemoryPoolMXBean;
import java.lang.ref.Reference;
import java.lang.reflect.AccessibleObject;
import java.lang.reflect.Field;
import java.lang.reflect.Modifier;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Comparator;
import java.util.HashMap;
import java.util.IdentityHashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.concurrent.atomic.AtomicReference;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import javax.management.MBeanServer;
import javax.management.ObjectName;

/**
 * Dump and probe code shared by the premain agent (DlaAgent) and the driver template. It writes
 * one JSON record per call to the file named by DLA_HARNESS_OUT. No dependencies; every public
 * entry point catches Throwable.
 *
 * <p>Environment: DLA_HARNESS_OUT, DLA_HARNESS_PROBES (probes.json), DLA_PURGE, DLA_PROJECT,
 * DLA_PROJECT_PACKAGES (comma separated packages of the project's own sources), DLA_TICK_MS, DLA_ITER.
 */
public final class DlaDump {
    /** Upper bound of objects visited by one reachable-object walk. */
    public static final int MAX_OBJECTS = 2_000_000;
    private static final int TYPES_TOP = 20;
    /** Upper bound of the classes listed in the coverage section after the project's own. */
    private static final int COVERAGE_CAP = 4000;
    /** Upper bound of the project's own classes listed in the coverage section. */
    private static final int PROJECT_CAP = 20000;
    private static final Object PRESENT = new Object();

    private static volatile Instrumentation inst;
    private static volatile boolean checkpointWritten;
    /** How many checkpoint records this JVM has written (the coverage section follows a schedule). */
    private static volatile int checkpointCount;

    private DlaDump() {}

    // ------------------------------------------------------------------ environment

    /** Returns the environment variable or null when unset or empty. */
    public static String env(String name) {
        String v = System.getenv(name);
        return v == null || v.isEmpty() ? null : v;
    }

    /** Returns the environment variable parsed as a long, or null. */
    public static Long envLong(String name) {
        try {
            String v = env(name);
            return v == null ? null : Long.valueOf(v.trim());
        } catch (NumberFormatException e) {
            return null;
        }
    }

    private static final List<String> EARLY = new ArrayList<>();

    /** Notes made before the first record (premain); they join the first record's limitations. */
    public static synchronized void addLimitations(List<String> notes) {
        EARLY.addAll(notes);
    }

    /** Remembers the instrumentation handle (used for loaded-class coverage and class lookup). */
    public static void setInstrumentation(Instrumentation i) {
        inst = i;
    }

    /** True once a checkpoint record was written in this JVM (a driver is running). */
    public static boolean checkpointWritten() {
        return checkpointWritten;
    }

    /** True for build tool JVMs (javac, jar, maven, gradle, ...), which are never measured. */
    public static boolean isToolJvm() {
        try {
            String cmd = System.getProperty("sun.java.command", "");
            String head = cmd.split("\\s+", 2)[0];
            if (cmd.startsWith("-m ") || cmd.startsWith("--module ")) {
                head = cmd;
            }
            String[] tools = {"com.sun.tools.", "sun.tools.", "jdk.compiler", "jdk.jartool", "jdk.jshell",
                "jdk.jdeps", "jdk.javadoc", "jdk.jcmd", "jdk.jlink", "org.apache.maven", "org.codehaus.plexus",
                "plexus-classworlds", "org.gradle", "GradleWrapperMain", "gradle-launcher", "gradle-wrapper",
                "org.jetbrains.kotlin", "org.apache.tools.ant", "sbt-launch", "net.bytebuddy.agent.Attacher"};
            for (String t : tools) {
                if (head.contains(t)) {
                    return true;
                }
            }
            return head.endsWith("/javac") || head.endsWith("/jar") || head.equals("javac") || head.equals("jar");
        } catch (Throwable t) {
            return false;
        }
    }

    // ------------------------------------------------------------------ public dump API

    /**
     * Writes a checkpoint record for the driver: x is the number of units completed; last marks
     * the final round, which also applies DLA_PURGE.
     */
    public static void checkpoint(long x, boolean last) {
        checkpointWritten = true;
        checkpointCount++;
        dump("checkpoint", x, last);
    }

    /** Writes one record. "tick" records are light (no forced GC, no probes). Never throws. */
    public static synchronized void dump(String phase, Long x, boolean last) {
        String out = env("DLA_HARNESS_OUT");
        if (out == null) {
            return;
        }
        List<String> limitations = new ArrayList<>(EARLY);
        // Premain notes (a failed flight recording) must reach a record the harness reads:
        // ticks are not read, so only a checkpoint or exit record takes them over.
        if (!phase.equals("tick")) {
            EARLY.clear();
        }
        Map<String, Object> rec = new LinkedHashMap<>();
        try {
            build(rec, limitations, phase, x, last);
        } catch (Throwable t) {
            limitations.add("dump failed: " + t);
        }
        try {
            rec.putIfAbsent("dla_harness", 1);
            rec.putIfAbsent("phase", phase);
            rec.put("limitations", limitations);
            Path p = Path.of(out);
            if (p.getParent() != null) {
                Files.createDirectories(p.getParent());
            }
            Files.writeString(p, Json.write(rec) + "\n", StandardCharsets.UTF_8, StandardOpenOption.CREATE,
                StandardOpenOption.APPEND);
        } catch (Throwable ignored) {
            // nothing more can be done
        }
    }

    private static boolean warmed;
    /** Rounds of the checkpoint path run once before the first checkpoint reads its values. */
    private static final int WARM_ROUNDS = envLong("DLA_WARM_ROUNDS") == null ? 30 : envLong("DLA_WARM_ROUNDS").intValue();

    /**
     * Runs the checkpoint's own readings (heap and pool values, the NMT summary, the class histogram,
     * a few probe walks) a number of times before the first one is taken. Their code is compiled and
     * their metadata loaded only after dozens of calls, which would otherwise show up as non-heap
     * growth over the first checkpoints of a small JVM: a rise the alloc-test's main and extra windows
     * would share out between them. Bounded in time, so a large heap pays at most a few seconds once, at the first checkpoint of a driver.
     */
    private static void warmUp() {
        if (warmed) {
            return;
        }
        warmed = true;
        long end = System.nanoTime() + 3_000_000_000L;
        for (int i = 0; i < WARM_ROUNDS && System.nanoTime() < end; i++) {
            List<String> sink = new ArrayList<>();
            try {
                jvmHeap();
                jvmOther(sink);
                osValues();
                types(sink);
                if (i < 3) {
                    probes(sink);
                }
            } catch (Throwable ignored) {
                return;
            }
        }
    }

    private static void build(Map<String, Object> rec, List<String> lim, String phase, Long x, boolean last) {
        boolean tick = phase.equals("tick");
        rec.put("dla_harness", 1);
        rec.put("phase", phase);
        rec.put("pid", ProcessHandle.current().pid());
        String cmd = System.getProperty("sun.java.command", "");
        rec.put("argv", new ArrayList<>(List.of(cmd.isEmpty() ? new String[0] : cmd.split("\\s+"))));
        rec.put("exe", ProcessHandle.current().info().command().orElse(null));
        rec.put("runtime", "jvm");
        rec.put("x", x);
        rec.put("t_ms", ManagementFactory.getRuntimeMXBean().getUptime());
        rec.put("gc_forced", !tick);

        String purge = env("DLA_PURGE");
        boolean wantPurge = last && !tick && purge != null && !purge.equals("none");
        Map<String, Object> preGc = new LinkedHashMap<>();
        Map<String, Object> osBeforeGc = null;
        if (!tick) {
            // A record that is not a tick and not a checkpoint (a command-mode exit) would read a
            // heap without the state a tick's own readings leave behind, so a JVM that ticked
            // before exit reads about 660 KB higher than one that did not. One throwaway pass of
            // those readings first, into a local sink, makes the two agree. It does not set
            // `warmed`.
            if (!phase.equals("checkpoint") && !warmed) {
                jvmOther(new ArrayList<>());
                osValues();
                jvmHeap();
            }
            preGc.putAll(jvmHeap());
            preGc.put("os.rss", osValues().get("os.rss"));
            if (wantPurge && purge.equals("gc")) {
                osBeforeGc = new LinkedHashMap<>(osValues());
                osBeforeGc.put("jvm.heap_used", preGc.get("jvm.heap_used"));
            }
            // After the pre-GC readings: the warm-up's class histograms force full GCs, which would
            // turn those readings into post-GC ones. Only a checkpoint warms up: a command-mode exit
            // record is a fresh JVM's first record, where the warm-up would cost time for no gain.
            if (phase.equals("checkpoint")) {
                warmUp();
            }
            System.gc();
            System.gc();
        }
        Map<String, Object> values = new LinkedHashMap<>();
        values.putAll(jvmHeap());
        values.putAll(jvmOther(lim));
        values.putAll(osValues());
        rec.put("values", values);
        if (!tick) {
            rec.put("values_pre_gc", preGc);
        }
        if (wantPurge) {
            rec.put("purge", purge(purge, osBeforeGc, values, lim));
        }
        if (tick) {
            return;
        }
        rec.put("probes", probes(lim));
        rec.put("types", types(lim));
        // A driver's last checkpoint is its final record (the exit hook stays quiet after checkpoints),
        // but a driver cut off by its timeout never writes it (and is killed before any exit hook):
        // the first, second, fourth, eighth... checkpoint carry the section too, so a run that ends
        // early still says which classes it loaded. The harness takes the union of all of them.
        if (phase.equals("exit")
            || (phase.equals("checkpoint") && (last || Integer.bitCount(checkpointCount) == 1))) {
            Map<String, Object> cov = coverage(lim);
            if (cov != null) {
                rec.put("coverage", cov);
            }
        }
        lim.add("jvm probe bytes are a shallow estimate assuming compressed oops");
        if (DlaCapture.enabled()) {
            List<Object> caps = DlaCapture.capture(phase, last, lim);
            if (!caps.isEmpty()) {
                rec.put("captures", caps);
            }
        }
    }

    // ------------------------------------------------------------------ values

    private static Map<String, Object> jvmHeap() {
        Map<String, Object> v = new LinkedHashMap<>();
        MemoryMXBean mem = ManagementFactory.getMemoryMXBean();
        v.put("jvm.heap_used", mem.getHeapMemoryUsage().getUsed());
        v.put("jvm.heap_committed", mem.getHeapMemoryUsage().getCommitted());
        return v;
    }

    private static Map<String, Object> jvmOther(List<String> lim) {
        Map<String, Object> v = new LinkedHashMap<>();
        MemoryMXBean mem = ManagementFactory.getMemoryMXBean();
        v.put("jvm.nonheap_used", mem.getNonHeapMemoryUsage().getUsed());
        v.put("jvm.nonheap_committed", mem.getNonHeapMemoryUsage().getCommitted());
        v.put("jvm.threads", ManagementFactory.getThreadMXBean().getThreadCount());
        ClassLoadingMXBean cl = ManagementFactory.getClassLoadingMXBean();
        v.put("jvm.classes_loaded", cl.getLoadedClassCount());
        v.put("jvm.classes_unloaded", cl.getUnloadedClassCount());
        jit(v, lim);
        boolean nmtOn = false;
        try {
            String nmt = diag("vmNativeMemory", "summary");
            Matcher m = Pattern.compile("Total:\\s+reserved=(\\d+)(\\w+),\\s+committed=(\\d+)(\\w+)").matcher(nmt);
            if (m.find()) {
                nmtOn = true;
                v.put("jvm.nmt_committed", Long.parseLong(m.group(3)) * unit(m.group(4)));
                nmtCategories(nmt, v);
            } else {
                lim.add("NMT off: jvm.nmt_committed and the jvm.nmt.<category> columns unavailable (run with -XX:NativeMemoryTracking=summary)");
            }
        } catch (Throwable t) {
            lim.add("NMT unavailable: " + t);
        }
        if (!nmtOn) {
            pools(v);
        }
        return v;
    }

    /** The NMT categories that explain non-heap growth; each becomes the column {@code jvm.nmt.<slug>}. */
    private static final Set<String> NMT_CATEGORIES =
        Set.of("metaspace", "class", "code", "compiler", "symbol", "arena_chunk", "thread");

    private static final Pattern NMT_CATEGORY =
        Pattern.compile("(?m)^-\\s+(.+?)\\s+\\(reserved=\\d+\\w+,\\s+committed=(\\d+)(\\w+)");

    /** Committed bytes of each allow-listed category of a {@code VM.native_memory summary}. */
    static void nmtCategories(String nmt, Map<String, Object> v) {
        Matcher m = NMT_CATEGORY.matcher(nmt);
        while (m.find()) {
            String slug = m.group(1).trim().toLowerCase().replace(' ', '_');
            if (NMT_CATEGORIES.contains(slug)) {
                v.put("jvm.nmt." + slug, Long.parseLong(m.group(2)) * unit(m.group(3)));
            }
        }
    }

    /** Total compilation time in seconds, when the JVM reports it (otherwise a limitation). */
    private static void jit(Map<String, Object> v, List<String> lim) {
        try {
            CompilationMXBean c = ManagementFactory.getCompilationMXBean();
            if (c != null && c.isCompilationTimeMonitoringSupported()) {
                v.put("jvm.jit_seconds", c.getTotalCompilationTime() / 1000.0);
                return;
            }
        } catch (Throwable ignored) {
            // fall through to the limitation
        }
        lim.add("compilation time monitoring is not supported by this JVM: jvm.jit_seconds unavailable");
    }

    /** Metaspace and code-cache pool readings, for a JVM whose native memory tracking is off. */
    private static void pools(Map<String, Object> v) {
        try {
            long meta = 0;
            long code = 0;
            boolean haveMeta = false;
            boolean haveCode = false;
            for (MemoryPoolMXBean p : ManagementFactory.getMemoryPoolMXBeans()) {
                String n = p.getName();
                if (n.equals("Metaspace")) {
                    meta += p.getUsage().getUsed();
                    haveMeta = true;
                } else if (n.startsWith("CodeHeap") || n.equals("CodeCache")) {
                    code += p.getUsage().getUsed();
                    haveCode = true;
                }
            }
            if (haveMeta) {
                v.put("jvm.metaspace_used", meta);
            }
            if (haveCode) {
                v.put("jvm.codecache_used", code);
            }
        } catch (Throwable ignored) {
            // the pool columns are optional
        }
    }

    private static long unit(String u) {
        return switch (u.toUpperCase()) {
            case "KB" -> 1024L;
            case "MB" -> 1024L * 1024;
            case "GB" -> 1024L * 1024 * 1024;
            default -> 1L;
        };
    }

    private static String diag(String op, String... args) throws Exception {
        MBeanServer s = ManagementFactory.getPlatformMBeanServer();
        ObjectName n = new ObjectName("com.sun.management:type=DiagnosticCommand");
        return (String) s.invoke(n, op, new Object[] {args}, new String[] {String[].class.getName()});
    }

    /** Reads os.* values from /proc/self/status (empty on other platforms). */
    public static Map<String, Object> osValues() {
        Map<String, Object> v = new LinkedHashMap<>();
        try {
            Map<String, String> keys = Map.of("VmRSS", "os.rss", "RssAnon", "os.rss_anon", "RssFile", "os.rss_file",
                "RssShmem", "os.rss_shmem", "VmSwap", "os.swap", "VmData", "os.vm_data", "VmHWM", "os.vm_hwm");
            for (String line : Files.readAllLines(Path.of("/proc/self/status"))) {
                int c = line.indexOf(':');
                if (c < 0) {
                    continue;
                }
                String k = line.substring(0, c);
                String rest = line.substring(c + 1).trim();
                if (keys.containsKey(k)) {
                    v.put(keys.get(k), Long.parseLong(rest.split("\\s+")[0]) * 1024);
                } else if (k.equals("Threads")) {
                    v.put("os.threads", Long.parseLong(rest));
                }
            }
        } catch (Throwable ignored) {
            // not Linux or unreadable
        }
        return v;
    }

    private static Map<String, Object> purge(String kind, Map<String, Object> osBeforeGc, Map<String, Object> afterGc,
            List<String> lim) {
        Map<String, Object> p = new LinkedHashMap<>();
        p.put("kind", kind);
        switch (kind) {
            case "gc" -> {
                p.put("before", osBeforeGc == null ? new LinkedHashMap<>() : osBeforeGc);
                Map<String, Object> after = new LinkedHashMap<>(osValues());
                after.put("jvm.heap_used", afterGc.get("jvm.heap_used"));
                p.put("after", after);
            }
            case "trim-native-heap", "trim" -> {
                Map<String, Object> before = new LinkedHashMap<>(osValues());
                p.put("before", before);
                try {
                    p.put("detail", diag("systemTrimNativeHeap").trim());
                } catch (Throwable t) {
                    lim.add("systemTrimNativeHeap failed: " + t);
                }
                p.put("after", new LinkedHashMap<>(osValues()));
            }
            default -> lim.add("purge '" + kind + "' is not supported by the jvm agent");
        }
        return p;
    }

    // ------------------------------------------------------------------ class histogram and coverage

    private static List<Object> types(List<String> lim) {
        List<Object> out = new ArrayList<>();
        try {
            String text = diag("gcClassHistogram");
            Pattern row = Pattern.compile("^\\s*\\d+:\\s+(\\d+)\\s+(\\d+)\\s+(\\S+)");
            List<long[]> rows = new ArrayList<>();
            List<String> names = new ArrayList<>();
            for (String line : text.split("\\R")) {
                Matcher m = row.matcher(line);
                if (m.find()) {
                    rows.add(new long[] {Long.parseLong(m.group(1)), Long.parseLong(m.group(2)), names.size()});
                    names.add(m.group(3));
                }
            }
            rows.sort(Comparator.<long[]>comparingLong(r -> -r[0]).thenComparingLong(r -> -r[1]));
            for (int i = 0; i < Math.min(TYPES_TOP, rows.size()); i++) {
                long[] r = rows.get(i);
                Map<String, Object> t = new LinkedHashMap<>();
                t.put("name", typeName(names.get((int) r[2])));
                t.put("count", r[0]);
                t.put("bytes", r[1]);
                out.add(t);
            }
        } catch (Throwable t) {
            lim.add("class histogram unavailable: " + t);
        }
        return out;
    }

    private static String typeName(String raw) {
        int dims = 0;
        while (dims < raw.length() && raw.charAt(dims) == '[') {
            dims++;
        }
        if (dims == 0) {
            return raw;
        }
        String base = raw.substring(dims);
        String name = switch (base) {
            case "B" -> "byte";
            case "C" -> "char";
            case "D" -> "double";
            case "F" -> "float";
            case "I" -> "int";
            case "J" -> "long";
            case "S" -> "short";
            case "Z" -> "boolean";
            default -> base.startsWith("L") && base.endsWith(";") ? base.substring(1, base.length() - 1) : base;
        };
        return name + "[]".repeat(dims);
    }

    private static Map<String, Object> coverage(List<String> lim) {
        Instrumentation in = inst;
        if (in == null) {
            lim.add("coverage unavailable: no instrumentation handle");
            return null;
        }
        Path project = projectRoot();
        List<String> packages = projectPackages();
        Map<String, Class<?>> own = new java.util.TreeMap<>();
        List<String> other = new ArrayList<>();
        for (Class<?> c : in.getAllLoadedClasses()) {
            try {
                String n = c.getName();
                if (c.isArray() || c.isHidden() || n.startsWith("dla.harness.") || n.contains("$$Lambda")) {
                    continue;
                }
                ClassLoader l = c.getClassLoader();
                if (l == null || l == ClassLoader.getPlatformClassLoader()) {
                    continue;
                }
                if (n.startsWith("java.") || n.startsWith("jdk.") || n.startsWith("sun.")) {
                    continue;
                }
                if (isProjectClass(c, project, packages)) {
                    own.put(n, c);
                } else {
                    other.add(n);
                }
            } catch (Throwable ignored) {
                // skip this class
            }
        }
        other.sort(null);
        // The project's classes are never cut by the cap: it only limits the others.
        List<Object> items = new ArrayList<>();
        for (String n : own.keySet()) {
            if (items.size() >= PROJECT_CAP) {
                lim.add("coverage capped at " + PROJECT_CAP + " project classes");
                break;
            }
            items.add(n);
        }
        int budget = items.size() + COVERAGE_CAP;
        for (String n : other) {
            if (items.size() >= budget) {
                lim.add("coverage lists the first " + COVERAGE_CAP + " classes that are not the project's of "
                    + other.size());
                break;
            }
            items.add(n);
        }
        Map<String, Object> cov = new LinkedHashMap<>();
        cov.put("kind", "classes");
        cov.put("items", items);
        // How many project classes ran, and which source files they came from.
        java.util.Set<String> tops = new java.util.TreeSet<>();
        java.util.Set<String> sources = new java.util.TreeSet<>();
        for (Map.Entry<String, Class<?>> e : own.entrySet()) {
            String n = e.getKey();
            int dollar = n.indexOf('$');
            String top = dollar > 0 ? n.substring(0, dollar) : n;
            tops.add(top);
            if (dollar > 0 && own.containsKey(top)) {
                continue;
            }
            String file = sourceFile(e.getValue());
            if (file != null) {
                int dot = n.lastIndexOf('.');
                sources.add((dot < 0 ? "" : n.substring(0, dot).replace('.', '/') + "/") + file);
            }
        }
        cov.put("project", tops.size());
        cov.put("sources", new ArrayList<Object>(sources));
        return cov;
    }

    private static Path projectRoot() {
        String p = env("DLA_PROJECT");
        return p == null ? null : Path.of(p).toAbsolutePath().normalize();
    }

    /** Results of {@link #real} for paths that exist in full; a class's location is asked for again and again. */
    private static final java.util.concurrent.ConcurrentHashMap<Path, Path> REAL = new java.util.concurrent.ConcurrentHashMap<>();

    /**
     * The path with every symlink resolved, so two names of one directory compare equal (macOS keeps
     * its temp dir under `/var`, a link to `/private/var`, and a JVM may report either). A part that
     * does not exist is kept as written below the longest part that does.
     */
    static Path real(Path p) {
        Path abs = p.toAbsolutePath().normalize();
        Path known = REAL.get(abs);
        if (known != null) {
            return known;
        }
        Path rest = null;
        for (Path cur = abs; cur != null; cur = cur.getParent()) {
            try {
                Path r = cur.toRealPath();
                if (rest == null) {
                    REAL.put(abs, r);
                    return r;
                }
                return r.resolve(rest).normalize();
            } catch (Exception e) {
                Path name = cur.getFileName();
                rest = rest == null ? name : (name == null ? rest : name.resolve(rest));
            }
        }
        return abs;
    }

    /**
     * The path below the project, if it lies under it: judged by the names as written first (a
     * project may keep a link such as `build` or `out/test` inside it), then with every link resolved
     * (the project is given by one name of a directory and the JVM reports another). Null when it lies
     * under the project by neither.
     */
    private static Path below(Path file, Path project) {
        Path abs = file.toAbsolutePath().normalize();
        Path root = project.toAbsolutePath().normalize();
        if (abs.startsWith(root)) {
            return root.relativize(abs);
        }
        Path r = real(abs);
        Path rr = real(root);
        return r.startsWith(rr) ? rr.relativize(r) : null;
    }

    /** The packages the project's own sources declare (DLA_PROJECT_PACKAGES, comma separated). */
    private static List<String> projectPackages() {
        List<String> out = new ArrayList<>();
        String v = env("DLA_PROJECT_PACKAGES");
        if (v != null) {
            for (String p : v.split(",")) {
                if (!p.isBlank()) {
                    out.add(p.trim());
                }
            }
        }
        return out;
    }

    /**
     * True for a class of the project: in a package the project's sources declare, or loaded from a
     * file, directory or jar under DLA_PROJECT (a Spring Boot jar's own classes included, its
     * loader and nested libraries not).
     */
    static boolean isProjectClass(Class<?> c, Path project, List<String> packages) throws Exception {
        String n = c.getName();
        String top = n.contains("$") ? n.substring(0, n.indexOf('$')) : n;
        String simple = top.substring(top.lastIndexOf('.') + 1);
        // DLA's own drivers are compiled next to the project's classes but are not its code.
        if (simple.equals("DlaLoop") || simple.equals("DlaJUnitLoop")) {
            return false;
        }
        var source = c.getProtectionDomain().getCodeSource();
        if (source != null && source.getLocation() != null && isTestLocation(source.getLocation().toExternalForm(), project)) {
            return false;
        }
        for (String p : packages) {
            if (n.startsWith(p + ".")) {
                return true;
            }
        }
        // The loader that starts a Spring Boot jar sits at the jar's root, next to BOOT-INF.
        if (n.startsWith("org.springframework.boot.loader.")) {
            return false;
        }
        var cs = c.getProtectionDomain().getCodeSource();
        if (project == null || cs == null || cs.getLocation() == null) {
            return false;
        }
        String location = cs.getLocation().toExternalForm();
        // With the project's packages known, the root of a jar is not the project's unless the
        // class is in one of them (a shaded jar holds its dependencies there).
        return locationUnder(location, project) && !(!packages.isEmpty() && isJarRoot(location));
    }

    /** True for the output directory of a build's tests (`build/classes/kotlin/test`, `target/test-classes`). */
    static boolean isTestLocation(String location, Path project) {
        // Only the part below the project counts: a project may itself live in a directory named `test`.
        // The location and the project each have two spellings, as written and with every link resolved;
        // the part below the project is taken for each pair of spellings that nests, and the location is
        // a test location when any of them is. A location under the project by one pair is never judged
        // by its whole path, so a directory above a project given through a link does not matter.
        List<String> spellings = new ArrayList<>();
        try {
            Path file = locationFile(location);
            if (file != null && project != null) {
                int bang = location.indexOf('!');
                String tail = bang < 0 ? "" : location.substring(bang);
                Path abs = file.toAbsolutePath().normalize();
                Path root = project.toAbsolutePath().normalize();
                Path r = real(abs);
                Path rr = real(root);
                for (Path l : List.of(abs, r)) {
                    for (Path p : List.of(root, rr)) {
                        if (l.startsWith(p)) {
                            spellings.add(p.relativize(l) + tail);
                        }
                    }
                }
            }
        } catch (Throwable ignored) {
            // the whole location is checked
        }
        if (spellings.isEmpty()) {
            // Not under the project by any spelling (or not a path): the whole location, as before.
            spellings.add(location);
        }
        for (String below : spellings) {
            if (hasTestPart(below)) {
                return true;
            }
        }
        return false;
    }

    private static boolean hasTestPart(String below) {
        // A relativized path has backslashes on Windows.
        String[] parts = below.replace('\\', '/').split("[/!]");
        for (int i = 0; i < parts.length; i++) {
            if (parts[i].equals("test-classes")) {
                return true;
            }
            if (parts[i].equals("test") && i > 0
                && (parts[i - 1].equals("kotlin") || parts[i - 1].equals("java") || parts[i - 1].equals("scala")
                    || parts[i - 1].equals("groovy") || parts[i - 1].equals("classes") || parts[i - 1].equals("out"))) {
                return true;
            }
        }
        return false;
    }

    /** True for the whole of a jar file: `file:/x.jar` or `jar:file:/x.jar!/` (not a directory inside one). */
    static boolean isJarRoot(String location) {
        if (location.startsWith("jar:")) {
            return location.endsWith("!/") && location.indexOf('!') == location.length() - 2;
        }
        return location.startsWith("file:") && location.endsWith(".jar");
    }

    /** True when the code source location names a file or directory under project. */
    static boolean locationUnder(String location, Path project) {
        try {
            Path p = locationFile(location);
            return p != null && below(p, project) != null;
        } catch (Throwable t) {
            return false;
        }
    }

    /**
     * The file or directory a code source location names: the path of a `file:` URL, or the outer
     * jar of `jar:file:/x.jar!/...` and of a Spring Boot `jar:nested:/x.jar/!BOOT-INF/classes/!/`.
     * Null for anything else, and for a library jar nested in another jar (`!BOOT-INF/lib/x.jar!/`).
     */
    static Path locationFile(String location) {
        if (location.startsWith("file:")) {
            return Path.of(java.net.URI.create(location));
        }
        if (!location.startsWith("jar:")) {
            return null;
        }
        String rest = location.substring(4);
        if (rest.startsWith("nested:")) {
            rest = rest.substring("nested:".length());
        } else if (rest.startsWith("file:")) {
            rest = rest.substring("file:".length());
        } else {
            return null;
        }
        int bang = rest.indexOf('!');
        if (bang < 0 || rest.substring(bang).contains(".jar")) {
            return null;
        }
        String outer = rest.substring(0, bang);
        if (outer.length() > 1 && outer.endsWith("/")) {
            outer = outer.substring(0, outer.length() - 1);
        }
        return Path.of(java.net.URI.create("file:" + outer));
    }

    /** The SourceFile attribute of a loaded class (`Routes.kt`), read from its class file; null when unavailable. */
    private static String sourceFile(Class<?> c) {
        try {
            ClassLoader l = c.getClassLoader();
            if (l == null) {
                return null;
            }
            try (java.io.InputStream in = l.getResourceAsStream(c.getName().replace('.', '/') + ".class")) {
                return in == null ? null : sourceFileOf(new java.io.DataInputStream(
                    new java.io.BufferedInputStream(in)));
            }
        } catch (Throwable t) {
            return null;
        }
    }

    /** Reads the SourceFile attribute of a class file; null when there is none or the file is not understood. */
    static String sourceFileOf(java.io.DataInputStream in) throws IOException {
        if (in.readInt() != 0xCAFEBABE) {
            return null;
        }
        in.readUnsignedShort();
        in.readUnsignedShort();
        int n = in.readUnsignedShort();
        String[] utf = new String[n];
        for (int i = 1; i < n; i++) {
            switch (in.readUnsignedByte()) {
                case 1 -> utf[i] = in.readUTF();
                case 3, 4, 9, 10, 11, 12, 17, 18 -> skip(in, 4);
                case 5, 6 -> {
                    skip(in, 8);
                    i++;
                }
                case 7, 8, 16, 19, 20 -> skip(in, 2);
                case 15 -> skip(in, 3);
                default -> {
                    return null;
                }
            }
        }
        skip(in, 6);
        skip(in, 2L * in.readUnsignedShort());
        for (int member = 0; member < 2; member++) {
            int members = in.readUnsignedShort();
            for (int m = 0; m < members; m++) {
                skip(in, 6);
                skipAttributes(in);
            }
        }
        int attrs = in.readUnsignedShort();
        for (int a = 0; a < attrs; a++) {
            int name = in.readUnsignedShort();
            long len = in.readInt() & 0xFFFFFFFFL;
            if (name < n && "SourceFile".equals(utf[name]) && len == 2) {
                int idx = in.readUnsignedShort();
                return idx < n ? utf[idx] : null;
            }
            skip(in, len);
        }
        return null;
    }

    private static void skipAttributes(java.io.DataInputStream in) throws IOException {
        int attrs = in.readUnsignedShort();
        for (int a = 0; a < attrs; a++) {
            skip(in, 2);
            skip(in, in.readInt() & 0xFFFFFFFFL);
        }
    }

    private static void skip(java.io.DataInputStream in, long n) throws IOException {
        long left = n;
        while (left > 0) {
            long got = in.skip(left);
            if (got <= 0) {
                in.readByte();
                got = 1;
            }
            left -= got;
        }
    }

    // ------------------------------------------------------------------ probes

    private static List<Object> probes(List<String> lim) {
        List<Object> out = new ArrayList<>();
        String file = env("DLA_HARNESS_PROBES");
        if (file == null) {
            return out;
        }
        Object parsed;
        try {
            parsed = Json.read(Files.readString(Path.of(file), StandardCharsets.UTF_8));
        } catch (Throwable t) {
            lim.add("probes.json unreadable: " + t);
            return out;
        }
        List<?> specs = parsed instanceof Map<?, ?> m && m.get("probes") instanceof List<?> l ? l
            : parsed instanceof List<?> l2 ? l2 : List.of();
        Map<String, Class<?>> loaded = null;
        List<InstanceTarget> instanceTargets = new ArrayList<>();
        for (Object o : specs) {
            if (!(o instanceof Map<?, ?> spec)) {
                continue;
            }
            String id = str(spec.get("id"));
            try {
                Object tgt = spec.get("target") instanceof Map<?, ?> t ? t : spec;
                Map<?, ?> target = (Map<?, ?>) tgt;
                String kind = str(target.get("kind")).replaceAll("[_\\-]", "").toLowerCase();
                if (!kind.startsWith("jvm")) {
                    continue; // another runtime's probe
                }
                if (loaded == null) {
                    loaded = loadedClasses();
                }
                String cname = str(target.get("class"));
                Class<?> c = findClass(cname, loaded);
                if (c == null) {
                    out.add(probeRecord(id, cname, cname, null, 0, 0, null, "class not loaded: " + cname));
                } else if (kind.equals("jvmclass")) {
                    for (Field f : c.getDeclaredFields()) {
                        if (probeField(f)) {
                            out.add(probeOne(id, cname, f, lim));
                        }
                    }
                } else if (kind.equals("jvminstance")) {
                    String fname = str(target.get("field"));
                    Field f = null;
                    for (Class<?> k = c; k != null && f == null; k = k.getSuperclass()) {
                        try {
                            f = k.getDeclaredField(fname);
                        } catch (NoSuchFieldException e) {
                            // the next superclass
                        }
                    }
                    if (f == null) {
                        out.add(instanceRecord(id, fname, cname + "." + fname, null, 0, 0, 0, "no such field"));
                    } else if (Modifier.isStatic(f.getModifiers())) {
                        out.add(instanceRecord(id, fname, cname + "." + fname, null, 0, 0, 0,
                            "the field is static: a jvm-static probe reads it"));
                    } else {
                        instanceTargets.add(new InstanceTarget(id, cname, f, c));
                    }
                } else if (kind.equals("jvmstatic")) {
                    String fname = str(target.get("field"));
                    Field f = null;
                    try {
                        f = c.getDeclaredField(fname);
                    } catch (NoSuchFieldException e) {
                        out.add(probeRecord(id, fname, cname + "." + fname, null, 0, 0, null, "no such field"));
                    }
                    if (f != null) {
                        out.add(probeOne(id, cname, f, lim));
                    }
                }
            } catch (Throwable t) {
                out.add(probeRecord(id, null, null, null, 0, 0, null, t.toString()));
            }
        }
        if (!instanceTargets.isEmpty()) {
            try {
                instanceProbes(instanceTargets, lim, out);
            } catch (Throwable t) {
                for (InstanceTarget it : instanceTargets) {
                    out.add(instanceRecord(it.id, it.field.getName(), it.path, null, 0, 0, 0, t.toString()));
                }
            }
        }
        return out;
    }

    private static String str(Object o) {
        return o == null ? "" : o.toString();
    }

    private static Map<String, Class<?>> loadedClasses() {
        Map<String, Class<?>> m = new HashMap<>();
        Instrumentation in = inst;
        if (in != null) {
            for (Class<?> c : in.getAllLoadedClasses()) {
                if (c.getClassLoader() != null) {
                    m.putIfAbsent(c.getName(), c);
                }
            }
        }
        return m;
    }

    /**
     * The names a probe's class can have in the JVM. A probe spells a nested class as the source
     * does ({@code pkg.Outer.Inner}); the JVM names it {@code pkg.Outer$Inner}. The name as given
     * comes first, then the name with its dots turned into '$' from the right, one more each time.
     */
    static List<String> binaryNames(String name) {
        List<String> names = new ArrayList<>();
        String n = name;
        while (true) {
            names.add(n);
            int dot = n.lastIndexOf('.');
            if (dot < 0) {
                return names;
            }
            n = n.substring(0, dot) + '$' + n.substring(dot + 1);
        }
    }

    private static Class<?> findClass(String name, Map<String, Class<?>> loaded) {
        List<String> names = binaryNames(name);
        for (String n : names) {
            Class<?> c = loaded.get(n);
            if (c != null) {
                return c;
            }
        }
        if (inst != null) {
            // A class that is not loaded holds nothing, and loading it here would make the probe
            // itself put the class into the coverage section as if the workload had reached it.
            return null;
        }
        ClassLoader[] loaders = {Thread.currentThread().getContextClassLoader(), ClassLoader.getSystemClassLoader()};
        for (String n : names) {
            for (ClassLoader l : loaders) {
                try {
                    return Class.forName(n, false, l);
                } catch (Throwable ignored) {
                    // try the next loader
                }
            }
        }
        return null;
    }

    private static final Map<String, Field> ATTRIBUTION_FIELDS = new java.util.concurrent.ConcurrentHashMap<>();

    /**
     * The number of objects reachable from one static field: the figure the field's probe record
     * reports as {@code reachable}. The class and the field are spelled as a probe spells them
     * ({@code pkg.Outer.Inner} for a nested class). A negative value: the class is not loaded, the
     * field does not exist, or the field could not be read. The class is never loaded here: a class
     * that is not loaded holds nothing.
     */
    public static long reachableFromStatic(String className, String fieldName) {
        try {
            String key = className + "#" + fieldName;
            Field f = ATTRIBUTION_FIELDS.get(key);
            if (f == null) {
                if (inst == null) {
                    return -1;
                }
                Class<?> c = findClass(className, loadedClasses());
                if (c == null) {
                    return -1;
                }
                try {
                    f = c.getDeclaredField(fieldName);
                } catch (NoSuchFieldException e) {
                    return -1;
                }
                ATTRIBUTION_FIELDS.put(key, f);
            }
            Object r = probeOne("", className, f, new ArrayList<>()).get("reachable");
            return r instanceof Number n ? n.longValue() : -1;
        } catch (Throwable t) {
            return -1;
        }
    }

    private static boolean probeField(Field f) {
        if (!Modifier.isStatic(f.getModifiers()) || f.isSynthetic()) {
            return false;
        }
        Class<?> t = f.getType();
        return !(t.isPrimitive() || t == String.class || t == Class.class || t.isEnum()
            || Number.class.isAssignableFrom(t) || t == Boolean.class || t == Character.class);
    }

    /** {@code cname} is the class as the probe spells it: the record and its column keep that name. */
    private static Map<String, Object> probeOne(String id, String cname, Field f, List<String> lim) {
        String path = cname + "." + f.getName();
        try {
            f.setAccessible(true);
            Object v = f.get(null);
            if (v instanceof ThreadLocal<?> tl) {
                return threadLocalProbe(id, f, path, tl, lim);
            }
            if (v instanceof ClassLoader cl) {
                return loaderProbe(id, f, path, cl, lim);
            }
            Long size = sizeOf(v);
            long[] w = walk(v);
            if (w[2] != 0) {
                lim.add("probe " + path + " walk truncated at " + MAX_OBJECTS + " objects");
            }
            return probeRecord(id, f.getName(), path, size, w[0], w[1], null, null);
        } catch (Throwable t) {
            return probeRecord(id, f.getName(), path, null, 0, 0, null, t.toString());
        }
    }

    /**
     * A ClassLoader field is measured through the classes it defines and through its own fields.
     * The loader's fields declared by the JDK are flat however many classes it has defined, so a
     * shallow walk alone would read as a plateau and clear a loader that holds every class it ever
     * defined. The `classes` figure is the number of loaded classes whose defining loader is this
     * one (Instrumentation.getAllLoadedClasses). The fields below java.lang.ClassLoader (those of
     * the project's subclass) are walked like any other holder and add their objects and bytes, so
     * a cache kept in the loader grows the byte column. `reachable` is the classes plus the
     * objects reached from those fields; `bytes` is the shallow estimate of those objects (the
     * metaspace of the classes is not measurable here). The probe abstains when the agent has no
     * Instrumentation, so that a missing measurement never reads as zero.
     */
    private static Map<String, Object> loaderProbe(String id, Field f, String path, ClassLoader cl,
            List<String> lim) {
        Instrumentation in = inst;
        if (in == null) {
            String why = "no Instrumentation: the classes of this ClassLoader cannot be counted";
            lim.add("probe " + path + ": " + why);
            return probeRecord(id, f.getName(), path, null, 0, 0, null, why);
        }
        long n = 0;
        for (Class<?> c : in.getAllLoadedClasses()) {
            if (c.getClassLoader() == cl) {
                n++;
            }
        }
        Walker w = new Walker();
        for (Field lf : fieldsOf(cl.getClass())) {
            try {
                w.add(lf.get(cl));
            } catch (Throwable ignored) {
                // inaccessible: leaf
            }
        }
        w.run();
        if (w.truncated) {
            lim.add("probe " + path + " walk of the loader's own fields truncated at " + MAX_OBJECTS + " objects");
        }
        Map<String, Object> r = probeRecord(id, f.getName(), path, null, n + w.count, w.bytes, null, null);
        r.put("classes", n);
        lim.add("probe " + path + " is a ClassLoader: the classes it defined, plus the objects its own fields reach");
        return r;
    }

    /**
     * A ThreadLocal field is measured through its per-thread values: the sum over all live threads
     * of the value this ThreadLocal holds in the thread's threadLocals and inheritableThreadLocals
     * maps (size: collection, map or array length; reachable and bytes: one bounded walk from all
     * the values). The probe abstains (an error, no figures, a limitation) in two cases, so that an
     * empty measurement never refutes: when the thread maps cannot be read, and when they can be
     * read but no live platform thread holds a value of this ThreadLocal. The second is not a
     * measurement of zero: the values may sit in virtual threads (not listed by
     * Thread.getAllStackTraces), may be held by a thread that has ended, or may not have been
     * created yet, and a column of zeros would read as a flat series that clears the field.
     */
    private static Map<String, Object> threadLocalProbe(String id, Field f, String path, ThreadLocal<?> tl,
            List<String> lim) {
        try {
            List<Object> values = new ArrayList<>();
            for (Thread t : Thread.getAllStackTraces().keySet()) {
                for (String mapField : new String[] {"threadLocals", "inheritableThreadLocals"}) {
                    Object v = threadLocalValue(t, mapField, tl);
                    if (v != null) {
                        values.add(v);
                    }
                }
            }
            if (values.isEmpty()) {
                String why = "no live platform thread holds a value of this ThreadLocal: nothing measured";
                lim.add("probe " + path + ": " + why
                    + " (virtual threads are not listed; a removed value or an ended thread leaves none)");
                return probeRecord(id, f.getName(), path, null, 0, 0, null, why);
            }
            long sum = 0;
            boolean sized = false;
            Walker w = new Walker();
            for (Object v : values) {
                Long s = sizeOf(v);
                if (s != null) {
                    sum += s;
                    sized = true;
                }
                w.add(v);
            }
            w.run();
            if (w.truncated) {
                lim.add("probe " + path + " walk truncated at " + MAX_OBJECTS + " objects");
            }
            return probeRecord(id, f.getName(), path, sized ? Long.valueOf(sum) : null, w.count, w.bytes, null, null);
        } catch (Throwable t) {
            String why = "thread-local values unreadable: " + t;
            lim.add("probe " + path + ": " + why
                + " (the agent opens java.base/java.lang itself with Instrumentation.redefineModule;"
                + " it failed here, or this JDK keeps the thread maps elsewhere)");
            return probeRecord(id, f.getName(), path, null, 0, 0, null, why);
        }
    }

    // ------------------------------------------------------------------ instance probes

    /**
     * Upper bound of the objects one instance walk visits (every checkpoint walks once, for all the
     * jvm-instance probes together). A walk of the static fields of a small service reaches a few
     * thousand objects; a million keeps the walk under a second on a library with a large object
     * graph and well above what a leak a few hundred units old needs.
     */
    private static final long INSTANCE_WALK_OBJECTS =
        envLong("DLA_INSTANCE_WALK_OBJECTS") == null ? 1_000_000L : envLong("DLA_INSTANCE_WALK_OBJECTS");
    /** Upper bound of the time of one instance walk, in milliseconds. */
    private static final long INSTANCE_WALK_MILLIS =
        envLong("DLA_INSTANCE_WALK_MS") == null ? 5_000L : envLong("DLA_INSTANCE_WALK_MS");

    /** One jvm-instance probe: the field of the live instances of a class. */
    private static final class InstanceTarget {
        final String id;
        final String cname;
        final String path;
        final Field field;
        final Class<?> cls;
        final List<Object> found = new ArrayList<>();

        InstanceTarget(String id, String cname, Field field, Class<?> cls) {
            this.id = id;
            this.cname = cname;
            this.field = field;
            this.cls = cls;
            this.path = cname + "." + field.getName();
        }
    }

    private static Map<String, Object> instanceRecord(String id, String name, String path, Long size, long reachable,
            long bytes, long instances, String error) {
        Map<String, Object> r = probeRecord(id, name, path, size, reachable, bytes, null, error);
        r.put("instances", instances);
        return r;
    }

    /**
     * The jvm-instance probes of one checkpoint: one breadth-first walk from the roots finds the
     * live instances of every probed class (a subclass counts), then each probe reads its field of
     * the instances it found. The roots, nearest first: the static fields of the driver's own
     * class, the values of the thread-locals of every live platform thread, and the static fields
     * of the project's loaded classes. The walk never loads a class, never initialises one (a static
     * field of a class that is not initialised yet is not read: reading it would run the class's
     * initialiser) and calls no method of a project class: a collection or map of the JDK is
     * iterated, an object of any other class is read field by field. It stops at
     * {@link #INSTANCE_WALK_OBJECTS} objects or {@link #INSTANCE_WALK_MILLIS} milliseconds and says so
     * in the limitations, with the instances it had found by then.
     */
    private static void instanceProbes(List<InstanceTarget> targets, List<String> lim, List<Object> out) {
        Instrumentation in = inst;
        if (in == null) {
            for (InstanceTarget t : targets) {
                String why = "no Instrumentation: the loaded classes cannot be listed, so the live instances cannot be found";
                lim.add("probe " + t.path + ": " + why);
                out.add(instanceRecord(t.id, t.field.getName(), t.path, null, 0, 0, 0, why));
            }
            return;
        }
        long start = System.nanoTime();
        long deadline = start + INSTANCE_WALK_MILLIS * 1_000_000L;
        InstanceWalk walk = new InstanceWalk(targets, INSTANCE_WALK_OBJECTS);
        List<String> notes = new ArrayList<>();
        // The driver's own static fields first: the state the units work on.
        List<Class<?>> loadedRoots = rootClasses(in, notes);
        for (Class<?> c : loadedRoots) {
            if (isDriverClass(c)) {
                walk.addStaticRoots(c, true);
            }
        }
        // Then the values the live platform threads keep in thread-locals.
        try {
            for (Thread t : Thread.getAllStackTraces().keySet()) {
                for (String mapField : new String[] {"threadLocals", "inheritableThreadLocals"}) {
                    for (Object v : threadLocalValues(t, mapField)) {
                        walk.offer(v);
                    }
                }
            }
        } catch (Throwable t) {
            notes.add("thread-local values unreadable (" + t + "): thread-locals are not roots of the walk");
        }
        // Then the static fields of the other classes of the project.
        for (Class<?> c : loadedRoots) {
            if (!isDriverClass(c)) {
                walk.addStaticRoots(c, false);
            }
        }
        walk.run(deadline);
        if (walk.stopped != null) {
            notes.add("the instance walk stopped at " + walk.stopped
                + ": the instances found by then are counted, one not reached yet is missing");
        }
        if (walk.uninitialised > 0 && walk.initCheck == null) {
            notes.add("cannot tell whether a class is initialised on this JDK: only the static fields of the driver's class are roots");
        }
        for (String n : notes) {
            lim.add("jvm-instance walk: " + n);
        }
        for (InstanceTarget t : targets) {
            out.add(instanceFigures(t, walk, lim));
        }
    }

    private static Map<String, Object> instanceFigures(InstanceTarget t, InstanceWalk walk, List<String> lim) {
        String name = t.field.getName();
        if (t.found.isEmpty()) {
            String why = "no live instance of " + t.cname + " found from the static fields of the project's classes, the thread-locals of the live threads and the driver's fields ("
                + walk.count + " objects walked" + (walk.stopped == null ? "" : ", walk stopped at " + walk.stopped) + "): nothing measured";
            lim.add("probe " + t.path + ": " + why);
            return instanceRecord(t.id, name, t.path, null, 0, 0, 0, why);
        }
        try {
            t.field.setAccessible(true);
            long sum = 0;
            boolean sized = false;
            Walker w = new Walker();
            int read = 0;
            for (Object o : t.found) {
                Object v;
                try {
                    v = t.field.get(o);
                } catch (Throwable ignored) {
                    continue;
                }
                read++;
                Long s = sizeOf(v);
                if (s != null) {
                    sum += s;
                    sized = true;
                }
                w.add(v);
            }
            w.run();
            if (read == 0) {
                String why = "the field of the " + t.found.size() + " instance(s) found could not be read";
                lim.add("probe " + t.path + ": " + why);
                return instanceRecord(t.id, name, t.path, null, 0, 0, t.found.size(), why);
            }
            if (w.truncated) {
                lim.add("probe " + t.path + " walk truncated at " + MAX_OBJECTS + " objects");
            }
            return instanceRecord(t.id, name, t.path, sized ? Long.valueOf(sum) : null, w.count, w.bytes,
                t.found.size(), null);
        } catch (Throwable e) {
            return instanceRecord(t.id, name, t.path, null, 0, 0, t.found.size(), e.toString());
        }
    }

    private static boolean isDriverClass(Class<?> c) {
        String n = c.getName();
        String simple = n.substring(n.lastIndexOf('.') + 1);
        return simple.equals("DlaLoop") || simple.equals("DlaJUnitLoop");
    }

    /** Loaded classes whose static fields are roots, by name: the driver's and the project's own. */
    private static List<Class<?>> rootClasses(Instrumentation in, List<String> notes) {
        Path project = projectRoot();
        List<String> packages = projectPackages();
        java.util.TreeMap<String, Class<?>> own = new java.util.TreeMap<>();
        for (Class<?> c : in.getAllLoadedClasses()) {
            try {
                Boolean known;
                synchronized (ROOT_CLASS) {
                    known = ROOT_CLASS.get(c);
                }
                if (known == null) {
                    known = rootClass(c, project, packages);
                    synchronized (ROOT_CLASS) {
                        ROOT_CLASS.put(c, known);
                    }
                }
                if (known) {
                    own.put(c.getName() + "@" + System.identityHashCode(c), c);
                }
            } catch (Throwable ignored) {
                // skip this class
            }
        }
        return new ArrayList<>(own.values());
    }

    private static final Map<Class<?>, Boolean> ROOT_CLASS = new java.util.WeakHashMap<>();
    private static final Map<Class<?>, Field[]> ROOT_STATICS = new java.util.WeakHashMap<>();

    private static boolean rootClass(Class<?> c, Path project, List<String> packages) throws Exception {
        String n = c.getName();
        ClassLoader l = c.getClassLoader();
        if (c.isArray() || c.isHidden() || c.isPrimitive() || n.contains("$$Lambda") || n.startsWith("dla.harness.")
            || l == null || l == ClassLoader.getPlatformClassLoader()
            || n.startsWith("java.") || n.startsWith("jdk.") || n.startsWith("sun.")) {
            return false;
        }
        if (isDriverClass(c) || isProjectClass(c, project, packages)) {
            return true;
        }
        // The project's own tests (a JUnit driver's test classes) lie under the project too.
        var source = c.getProtectionDomain().getCodeSource();
        return source != null && source.getLocation() != null && project != null
            && locationUnder(source.getLocation().toExternalForm(), project)
            && !n.startsWith("org.springframework.boot.loader.");
    }

    private static Field[] staticRootFields(Class<?> c) {
        synchronized (ROOT_STATICS) {
            Field[] known = ROOT_STATICS.get(c);
            if (known != null) {
                return known;
            }
        }
        List<Field> out = new ArrayList<>();
        try {
            for (Field f : c.getDeclaredFields()) {
                if (probeField(f)) {
                    try {
                        f.setAccessible(true);
                        out.add(f);
                    } catch (Throwable ignored) {
                        // not accessible: not a root
                    }
                }
            }
        } catch (Throwable ignored) {
            // a class whose field types cannot be resolved has no roots
        }
        Field[] arr = out.toArray(new Field[0]);
        synchronized (ROOT_STATICS) {
            ROOT_STATICS.put(c, arr);
        }
        return arr;
    }

    private static volatile Object unsafeInternal;
    private static volatile java.lang.reflect.Method shouldBeInitialized;
    private static volatile boolean initCheckTried;

    /**
     * True when the class is initialised, false when it is not, null when this JDK does not tell
     * (jdk.internal.misc.Unsafe is exported to the agent's module by DlaAgent; without it the answer
     * is unknown). Reading a static field of a class that is not initialised would run its
     * initialiser, which is project code.
     */
    private static Boolean initialised(Class<?> c) {
        if (!initCheckTried) {
            initCheckTried = true;
            try {
                Class<?> u = Class.forName("jdk.internal.misc.Unsafe");
                Object unsafe = u.getMethod("getUnsafe").invoke(null);
                java.lang.reflect.Method m = u.getMethod("shouldBeInitialized", Class.class);
                unsafeInternal = unsafe;
                shouldBeInitialized = m;
            } catch (Throwable ignored) {
                // unknown
            }
        }
        java.lang.reflect.Method m = shouldBeInitialized;
        if (m == null) {
            return null;
        }
        try {
            return !(Boolean) m.invoke(unsafeInternal, c);
        } catch (Throwable t) {
            return null;
        }
    }

    /** Every value of the thread's thread-local maps (the map of the thread and the inheritable one). */
    private static List<Object> threadLocalValues(Thread t, String mapField) throws Exception {
        List<Object> out = new ArrayList<>();
        Field mf = Thread.class.getDeclaredField(mapField);
        mf.setAccessible(true);
        Object map = mf.get(t);
        if (map == null) {
            return out;
        }
        Field tf = map.getClass().getDeclaredField("table");
        tf.setAccessible(true);
        Object[] table = (Object[]) tf.get(map);
        if (table == null) {
            return out;
        }
        Field vf = null;
        for (Object e : table) {
            if (e == null) {
                continue;
            }
            if (vf == null) {
                vf = e.getClass().getDeclaredField("value");
                vf.setAccessible(true);
            }
            Object v = vf.get(e);
            if (v != null) {
                out.add(v);
            }
        }
        return out;
    }

    /** The cached answer: does the class belong to the JDK (its collections may be iterated by API). */
    private static final Map<Class<?>, Boolean> JDK_CLASS = new java.util.WeakHashMap<>();

    private static boolean jdkClass(Class<?> c) {
        synchronized (JDK_CLASS) {
            Boolean b = JDK_CLASS.get(c);
            if (b == null) {
                b = isJdk(c);
                JDK_CLASS.put(c, b);
            }
            return b;
        }
    }

    /** A breadth-first walk of the object graph that collects the instances of the probed classes. */
    private static final class InstanceWalk {
        final List<InstanceTarget> targets;
        final long maxObjects;
        final IdentityHashMap<Object, Object> seen = new IdentityHashMap<>();
        final ArrayDeque<Object> queue = new ArrayDeque<>();
        long count;
        String stopped;
        int uninitialised;
        Boolean initCheck = Boolean.TRUE;

        InstanceWalk(List<InstanceTarget> targets, long maxObjects) {
            this.targets = targets;
            this.maxObjects = maxObjects;
        }

        /** Adds the objects the static fields of c hold; a class that is not initialised is not read. */
        void addStaticRoots(Class<?> c, boolean driver) {
            Field[] fields = staticRootFields(c);
            if (fields.length == 0) {
                return;
            }
            // The driver's class is running its own code: it is initialised.
            if (!driver) {
                Boolean init = initialised(c);
                if (init == null) {
                    initCheck = null;
                    uninitialised++;
                    return;
                }
                if (!init) {
                    return;
                }
            }
            for (Field f : fields) {
                try {
                    offer(f.get(null));
                } catch (Throwable ignored) {
                    // unreadable: not a root
                }
            }
        }

        void offer(Object o) {
            if (o == null || stopped != null || !walkable(o) || skip(o) || seen.put(o, PRESENT) != null) {
                return;
            }
            if (count >= maxObjects) {
                stopped = "the bound of " + maxObjects + " objects";
                return;
            }
            count++;
            for (InstanceTarget t : targets) {
                if (t.cls.isInstance(o)) {
                    t.found.add(o);
                }
            }
            queue.add(o);
        }

        /**
         * Whether the walk looks at the object: what a plain walk descends into, and the instances
         * of a project class that extends a reference type (its own fields count, the referent does not).
         */
        private boolean walkable(Object o) {
            return descend(o) || (o instanceof Reference<?> && !jdkClass(o.getClass()));
        }

        void run(long deadline) {
            long steps = 0;
            while (!queue.isEmpty() && stopped == null) {
                if ((++steps & 1023) == 0 && System.nanoTime() > deadline) {
                    stopped = "the time bound of " + INSTANCE_WALK_MILLIS + " ms";
                    return;
                }
                Object o = queue.poll();
                try {
                    expand(o);
                } catch (Throwable ignored) {
                    // concurrent modification or inaccessible state: keep what was found
                }
            }
        }

        private void expand(Object o) throws Exception {
            if (o instanceof Object[] arr) {
                for (Object e : arr) {
                    offer(e);
                }
                return;
            }
            Class<?> c = o.getClass();
            if (jdkClass(c)) {
                if (o instanceof Map<?, ?> m) {
                    for (Map.Entry<?, ?> e : m.entrySet()) {
                        offer(e.getKey());
                        offer(e.getValue());
                    }
                } else if (o instanceof Collection<?> col) {
                    for (Object e : col) {
                        offer(e);
                    }
                } else if (o instanceof Optional<?> opt) {
                    offer(opt.orElse(null));
                } else if (o instanceof AtomicReference<?> ref) {
                    offer(ref.get());
                } else if (o instanceof Map.Entry<?, ?> e) {
                    offer(e.getKey());
                    offer(e.getValue());
                }
                return;
            }
            for (Field f : fieldsOf(c)) {
                offer(f.get(o));
            }
        }
    }

    /** The value of tl in thread t's map (null when absent); throws when the JDK internals are closed. */
    private static Object threadLocalValue(Thread t, String mapField, ThreadLocal<?> tl) throws Exception {
        Field mf = Thread.class.getDeclaredField(mapField);
        mf.setAccessible(true);
        Object map = mf.get(t);
        if (map == null) {
            return null;
        }
        Field tf = map.getClass().getDeclaredField("table");
        tf.setAccessible(true);
        Object[] table = (Object[]) tf.get(map);
        if (table == null) {
            return null;
        }
        Field vf = null;
        for (Object e : table) {
            if (e == null) {
                continue;
            }
            if (vf == null) {
                vf = e.getClass().getDeclaredField("value");
                vf.setAccessible(true);
            }
            if (((java.lang.ref.Reference<?>) e).get() == tl) {
                return vf.get(e);
            }
        }
        return null;
    }

    private static Map<String, Object> probeRecord(String id, String name, String path, Long size, long reachable,
            long bytes, Object unused, String error) {
        Map<String, Object> r = new LinkedHashMap<>();
        r.put("id", id);
        r.put("name", name);
        r.put("path", path);
        r.put("size", size);
        r.put("reachable", error == null ? reachable : null);
        r.put("bytes", error == null ? bytes : null);
        r.put("error", error);
        return r;
    }

    private static Long sizeOf(Object v) {
        if (v == null) {
            return 0L;
        }
        if (v instanceof Collection<?> c) {
            return (long) c.size();
        }
        if (v instanceof Map<?, ?> m) {
            return (long) m.size();
        }
        if (v.getClass().isArray()) {
            return (long) java.lang.reflect.Array.getLength(v);
        }
        return null;
    }

    // ------------------------------------------------------------------ bounded reachable walk

    private static final Map<Class<?>, Field[]> FIELDS = new HashMap<>();
    private static final Map<Class<?>, Long> SHALLOW = new HashMap<>();

    /** Returns {objects, shallow bytes, truncated(0|1)} reachable from root. Iterative, bounded. */
    static long[] walk(Object root) {
        Walker w = new Walker();
        w.add(root);
        w.run();
        return new long[] {w.count, w.bytes, w.truncated ? 1 : 0};
    }

    private static final class Walker {
        final IdentityHashMap<Object, Object> seen = new IdentityHashMap<>();
        final ArrayDeque<Object> stack = new ArrayDeque<>();
        long count;
        long bytes;
        boolean truncated;

        void add(Object o) {
            if (o == null || skip(o) || seen.put(o, PRESENT) != null) {
                return;
            }
            if (count >= MAX_OBJECTS) {
                truncated = true;
                return;
            }
            count++;
            bytes += shallow(o);
            if (descend(o)) {
                stack.push(o);
            }
        }

        void run() {
            while (!stack.isEmpty() && !truncated) {
                Object o = stack.pop();
                try {
                    expand(o);
                } catch (Throwable ignored) {
                    // concurrent modification or inaccessible state: keep what was counted
                }
            }
        }

        void expand(Object o) throws Exception {
            if (o instanceof Object[] arr) {
                for (Object e : arr) {
                    add(e);
                }
                return;
            }
            if (o instanceof Map<?, ?> m) {
                for (Map.Entry<?, ?> e : m.entrySet()) {
                    add(e.getKey());
                    add(e.getValue());
                }
            } else if (o instanceof Collection<?> c) {
                for (Object e : c) {
                    add(e);
                }
            } else if (o instanceof Optional<?> opt) {
                add(opt.orElse(null));
            } else if (o instanceof AtomicReference<?> ref) {
                add(ref.get());
            } else if (o instanceof Map.Entry<?, ?> e) {
                add(e.getKey());
                add(e.getValue());
            }
            for (Field f : fieldsOf(o.getClass())) {
                add(f.get(o));
            }
        }
    }

    private static boolean skip(Object o) {
        return o instanceof Class<?> || o instanceof ClassLoader || o instanceof Thread || o instanceof ThreadGroup
            || o instanceof AccessibleObject || o instanceof Module || o instanceof java.security.ProtectionDomain
            || o.getClass().getName().startsWith("java.lang.invoke.");
    }

    private static boolean descend(Object o) {
        Class<?> c = o.getClass();
        if (c.isArray()) {
            return !c.getComponentType().isPrimitive();
        }
        return !(o instanceof Enum<?> || o instanceof Reference<?> || o instanceof CharSequence
            || o instanceof Number || o instanceof Boolean || o instanceof Character);
    }

    private static boolean isJdk(Class<?> c) {
        Module m = c.getModule();
        if (!m.isNamed()) {
            return false;
        }
        String n = m.getName();
        return n.startsWith("java.") || n.startsWith("jdk.");
    }

    /** Accessible reference instance fields of user classes in the hierarchy (JDK classes are walked by API). */
    private static Field[] fieldsOf(Class<?> c) {
        Field[] cached = FIELDS.get(c);
        if (cached != null) {
            return cached;
        }
        List<Field> out = new ArrayList<>();
        for (Class<?> k = c; k != null && k != Object.class; k = k.getSuperclass()) {
            if (isJdk(k)) {
                continue;
            }
            for (Field f : k.getDeclaredFields()) {
                if (Modifier.isStatic(f.getModifiers()) || f.getType().isPrimitive()) {
                    continue;
                }
                try {
                    f.setAccessible(true);
                    out.add(f);
                } catch (Throwable ignored) {
                    // not accessible: leaf
                }
            }
        }
        Field[] arr = out.toArray(new Field[0]);
        FIELDS.put(c, arr);
        return arr;
    }

    private static long align(long n) {
        return (n + 7) & ~7L;
    }

    private static long instanceSize(Class<?> c) {
        Long cached = SHALLOW.get(c);
        if (cached != null) {
            return cached;
        }
        long size = 12;
        for (Class<?> k = c; k != null; k = k.getSuperclass()) {
            for (Field f : k.getDeclaredFields()) {
                if (Modifier.isStatic(f.getModifiers())) {
                    continue;
                }
                Class<?> t = f.getType();
                size += t == long.class || t == double.class ? 8
                    : t == int.class || t == float.class ? 4
                    : t == short.class || t == char.class ? 2
                    : t == byte.class || t == boolean.class ? 1 : 4;
            }
        }
        size = align(size);
        SHALLOW.put(c, size);
        return size;
    }

    /** Cheap shallow size estimate (compressed oops): instance layout plus array, string and container payload. */
    private static long shallow(Object o) {
        Class<?> c = o.getClass();
        if (c.isArray()) {
            Class<?> t = c.getComponentType();
            long len = java.lang.reflect.Array.getLength(o);
            long el = t == long.class || t == double.class ? 8
                : t == int.class || t == float.class ? 4
                : t == short.class || t == char.class ? 2
                : t == byte.class || t == boolean.class ? 1 : 4;
            return align(16 + len * el);
        }
        long size = instanceSize(c);
        if (o instanceof String s) {
            size += align(16 + s.length());
        } else if (o instanceof Map<?, ?> m) {
            size += 40L * m.size();
        } else if (o instanceof Collection<?> col) {
            size += (o instanceof java.util.Set<?> ? 40L : o instanceof List<?> ? 4L : 16L) * col.size();
        }
        return size;
    }

    // ------------------------------------------------------------------ tiny JSON

    /** Minimal JSON writer and reader: Map, List, String, Number, Boolean, null. */
    public static final class Json {
        private Json() {}

        /** Serializes a tree of Map, Iterable, array, String, Number, Boolean and null. */
        public static String write(Object o) {
            StringBuilder sb = new StringBuilder();
            write(sb, o);
            return sb.toString();
        }

        private static void write(StringBuilder sb, Object o) {
            if (o == null) {
                sb.append("null");
            } else if (o instanceof String s) {
                quote(sb, s);
            } else if (o instanceof Double || o instanceof Float) {
                double d = ((Number) o).doubleValue();
                sb.append(Double.isNaN(d) || Double.isInfinite(d) ? "null" : o.toString());
            } else if (o instanceof Number || o instanceof Boolean) {
                sb.append(o);
            } else if (o instanceof Map<?, ?> m) {
                sb.append('{');
                boolean first = true;
                for (Map.Entry<?, ?> e : m.entrySet()) {
                    if (!first) {
                        sb.append(',');
                    }
                    first = false;
                    quote(sb, String.valueOf(e.getKey()));
                    sb.append(':');
                    write(sb, e.getValue());
                }
                sb.append('}');
            } else if (o instanceof Iterable<?> it) {
                sb.append('[');
                boolean first = true;
                for (Object e : it) {
                    if (!first) {
                        sb.append(',');
                    }
                    first = false;
                    write(sb, e);
                }
                sb.append(']');
            } else {
                quote(sb, o.toString());
            }
        }

        private static void quote(StringBuilder sb, String s) {
            sb.append('"');
            for (int i = 0; i < s.length(); i++) {
                char c = s.charAt(i);
                switch (c) {
                    case '"' -> sb.append("\\\"");
                    case '\\' -> sb.append("\\\\");
                    case '\n' -> sb.append("\\n");
                    case '\r' -> sb.append("\\r");
                    case '\t' -> sb.append("\\t");
                    default -> {
                        if (c < 0x20) {
                            sb.append(String.format("\\u%04x", (int) c));
                        } else {
                            sb.append(c);
                        }
                    }
                }
            }
            sb.append('"');
        }

        /** Parses JSON text into Map, List, String, Long or Double, Boolean, null. */
        public static Object read(String text) throws IOException {
            int[] pos = {0};
            Object v = value(text, pos);
            skipWs(text, pos);
            if (pos[0] != text.length()) {
                throw new IOException("trailing JSON at " + pos[0]);
            }
            return v;
        }

        private static void skipWs(String s, int[] p) {
            while (p[0] < s.length() && Character.isWhitespace(s.charAt(p[0]))) {
                p[0]++;
            }
        }

        private static Object value(String s, int[] p) throws IOException {
            skipWs(s, p);
            if (p[0] >= s.length()) {
                throw new IOException("unexpected end of JSON");
            }
            char c = s.charAt(p[0]);
            if (c == '{') {
                p[0]++;
                Map<String, Object> m = new LinkedHashMap<>();
                skipWs(s, p);
                if (s.charAt(p[0]) == '}') {
                    p[0]++;
                    return m;
                }
                while (true) {
                    skipWs(s, p);
                    String k = string(s, p);
                    skipWs(s, p);
                    expect(s, p, ':');
                    m.put(k, value(s, p));
                    skipWs(s, p);
                    if (s.charAt(p[0]) == ',') {
                        p[0]++;
                    } else {
                        expect(s, p, '}');
                        return m;
                    }
                }
            }
            if (c == '[') {
                p[0]++;
                List<Object> l = new ArrayList<>();
                skipWs(s, p);
                if (s.charAt(p[0]) == ']') {
                    p[0]++;
                    return l;
                }
                while (true) {
                    l.add(value(s, p));
                    skipWs(s, p);
                    if (s.charAt(p[0]) == ',') {
                        p[0]++;
                    } else {
                        expect(s, p, ']');
                        return l;
                    }
                }
            }
            if (c == '"') {
                return string(s, p);
            }
            if (s.startsWith("true", p[0])) {
                p[0] += 4;
                return Boolean.TRUE;
            }
            if (s.startsWith("false", p[0])) {
                p[0] += 5;
                return Boolean.FALSE;
            }
            if (s.startsWith("null", p[0])) {
                p[0] += 4;
                return null;
            }
            int start = p[0];
            while (p[0] < s.length() && "+-0123456789.eE".indexOf(s.charAt(p[0])) >= 0) {
                p[0]++;
            }
            String num = s.substring(start, p[0]);
            if (num.isEmpty()) {
                throw new IOException("bad JSON at " + start);
            }
            return num.matches("-?\\d+") ? (Object) Long.valueOf(num) : (Object) Double.valueOf(num);
        }

        private static void expect(String s, int[] p, char c) throws IOException {
            if (p[0] >= s.length() || s.charAt(p[0]) != c) {
                throw new IOException("expected '" + c + "' at " + p[0]);
            }
            p[0]++;
        }

        private static String string(String s, int[] p) throws IOException {
            expect(s, p, '"');
            StringBuilder sb = new StringBuilder();
            while (p[0] < s.length()) {
                char c = s.charAt(p[0]++);
                if (c == '"') {
                    return sb.toString();
                }
                if (c == '\\') {
                    char e = s.charAt(p[0]++);
                    switch (e) {
                        case 'n' -> sb.append('\n');
                        case 'r' -> sb.append('\r');
                        case 't' -> sb.append('\t');
                        case 'b' -> sb.append('\b');
                        case 'f' -> sb.append('\f');
                        case 'u' -> {
                            sb.append((char) Integer.parseInt(s.substring(p[0], p[0] + 4), 16));
                            p[0] += 4;
                        }
                        default -> sb.append(e);
                    }
                } else {
                    sb.append(c);
                }
            }
            throw new IOException("unterminated string");
        }
    }
}
