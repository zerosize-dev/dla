//! What the syntax-tree pass records for each holder and each writer and remover site, over
//! small synthetic projects.

use dla_core::{
    census::{Bound, CensusEntry, ContainerClass, Lifetime, OwnerCreation, Receiver, SiteKind},
    runtime::Runtime,
};

use super::{census, tests::project};

/// The entries the census of `rt` wrote for the project `files`.
fn entries(files: &[(&str, &str)], rt: Runtime) -> Vec<CensusEntry> {
    let (_d, ctx) = project(files);
    census(&ctx, rt).unwrap();
    let raw: serde_json::Value = serde_json::from_slice(
        &std::fs::read(ctx.run_dir.join(format!("census/{}.json", rt.as_str()))).unwrap(),
    )
    .unwrap();
    serde_json::from_value(raw["entries"].clone()).unwrap()
}

fn entry<'e>(es: &'e [CensusEntry], owner_end: &str) -> &'e CensusEntry {
    es.iter()
        .find(|e| e.owner.ends_with(owner_end))
        .unwrap_or_else(|| {
            panic!(
                "no entry {owner_end}: {:?}",
                es.iter().map(|e| &e.owner).collect::<Vec<_>>()
            )
        })
}

const GO_SERVER: &str = "package health\n\ntype Server struct {\n\tstatusMap map[string]int\n\tupdates   map[string]map[int]chan int\n}\n\nfunc NewServer() *Server {\n\treturn &Server{statusMap: map[string]int{}}\n}\n\nfunc (s *Server) Set(service string, st int) {\n\ts.statusMap[service] = st\n\ts.updates[service][st] = nil\n}\n\nfunc (s *Server) Watch(service string, c chan int) {\n\ts.updates[service] = make(map[int]chan int)\n\ts.updates[service][1] = c\n}\n\nfunc (s *Server) Done(service string, st int) {\n\tdelete(s.updates[service], st)\n}\n";

#[test]
fn go_element_writes_and_deletes_carry_their_depth() {
    let es = entries(&[("health/s.go", GO_SERVER)], Runtime::Go);
    let u = entry(&es, "Server.updates");
    let by = |line: &str| {
        u.facts
            .writer_sites
            .iter()
            .chain(&u.facts.remover_sites)
            .find(|s| s.site.ends_with(line))
            .unwrap_or_else(|| panic!("{line}: {u:?}"))
    };
    // `s.updates[service][st] = nil` writes an element of an element: depth 1.
    assert_eq!((by(":14").kind, by(":14").depth), (SiteKind::Insert, 1));
    // `s.updates[service] = make(..)` stores a value under a key of the holder: an insert at
    // depth 0, and not a reset of the holder.
    assert_eq!((by(":18").kind, by(":18").depth), (SiteKind::Insert, 0));
    assert!(!u.removers.iter().any(|r| r.ends_with(":18")), "{u:?}");
    // `delete(s.updates[service], st)` deletes from an element: depth 1.
    assert_eq!((by(":23").kind, by(":23").depth), (SiteKind::Delete, 1));
    assert_eq!(u.removers, ["health/s.go:23"]);
    assert_eq!(u.facts.container, Some(ContainerClass::Container));
    assert_eq!(u.facts.lifetime, Some(Lifetime::Object));
}

#[test]
fn go_a_site_knows_its_function_its_initialiser_and_its_parameters() {
    let src = "package reg\n\nvar registry = map[string]int{}\nvar byName = map[string]int{}\n\nfunc init() {\n\tregistry[\"a\"] = 1\n}\n\nfunc Register(name string, v int) {\n\tbyName[name] = v\n}\n\nfunc helper() {\n\tregistry[\"b\"] = 2\n}\n\nfunc start() {\n\thelper()\n}\n\nfunc init2() {\n\tstart()\n}\n\nfunc init() {\n\tinit2()\n}\n";
    let es = entries(&[("reg/r.go", src)], Runtime::Go);
    let r = entry(&es, "registry");
    let w = &r.facts.writer_sites;
    let a = w.iter().find(|s| s.site.ends_with(":7")).unwrap();
    assert!(a.init && a.startup && a.constant && !a.param, "{a:?}");
    assert_eq!(a.function.as_deref(), Some("init"));
    // `helper` is called only from `start`, which only `init2` calls: start-up only, three
    // calls up, though none of them is an initialiser itself.
    let b = w.iter().find(|s| s.site.ends_with(":15")).unwrap();
    assert!(!b.init && b.startup, "{b:?}");
    let n = entry(&es, "byName");
    let s = &n.facts.writer_sites[0];
    assert_eq!(s.function.as_deref(), Some("Register"));
    assert!(
        s.param && s.exported && !s.init && !s.startup && !s.constant,
        "{s:?}"
    );
    assert_eq!(n.facts.lifetime, Some(Lifetime::Process));
}

#[test]
fn go_an_unexported_holder_is_not_written_from_another_package_by_name() {
    let es = entries(
        &[
            (
                "a/a.go",
                "package a\n\nvar items = map[string]int{}\n\nfunc Add(k string) {\n\titems[k] = 1\n}\n",
            ),
            (
                "b/b.go",
                "package b\n\nvar items = map[string]int{}\n\nfunc Add(k string) {\n\titems[k] = 2\n}\n",
            ),
        ],
        Runtime::Go,
    );
    let a = entry(&es, "a.a.items");
    assert_eq!(a.writers, ["a/a.go:6"]);
    assert_eq!(a.facts.private, Some(true));
    let b = entry(&es, "b.b.items");
    assert_eq!(b.writers, ["b/b.go:6"]);
}

#[test]
fn go_another_struct_s_field_of_the_same_name_is_not_a_writer() {
    let src = "package p\n\ntype Hub struct {\n\tsubs []int\n}\n\ntype Other struct {\n\tsubs []int\n}\n\nfunc (h *Hub) Add(x int) {\n\th.subs = append(h.subs, x)\n}\n\nfunc (o *Other) Add(x int) {\n\to.subs = append(o.subs, x)\n}\n";
    let es = entries(&[("p/p.go", src)], Runtime::Go);
    let hub = entry(&es, "Hub.subs");
    assert_eq!(hub.writers, ["p/p.go:12"], "{hub:?}");
}

#[test]
fn go_a_pointer_that_is_only_assigned_as_a_whole_is_not_a_container_and_has_no_writers() {
    let src = "package p\n\ntype Config struct{ n int }\n\nvar current *Config\nvar mu sync.Mutex\nvar items = map[string]int{}\n\nfunc Set(c *Config) {\n\tcurrent = c\n}\n\nfunc Add(k string) {\n\titems[k] = 1\n}\n";
    let es = entries(&[("p/p.go", src)], Runtime::Go);
    // The pointer is only reassigned and the mutex is no container: still holders (a heap
    // graph ties to them), but with no writers, so no tier of the queue takes them.
    let cur = entry(&es, "p.current");
    assert_eq!(cur.facts.container, Some(ContainerClass::NotContainer));
    assert!(
        cur.writers.is_empty() && cur.facts.writer_sites.is_empty(),
        "{cur:?}"
    );
    let mu = entry(&es, "p.mu");
    assert_eq!(mu.facts.container, Some(ContainerClass::NotContainer));
    // A real container keeps its writer.
    let items = entry(&es, "p.items");
    assert_eq!(items.facts.container, Some(ContainerClass::Container));
    assert_eq!(items.writers, ["p/p.go:14"]);
    // A field wrapped around its own value is a chain that grows: its writer stays.
    let chain = "package p\n\ntype Poller struct {\n\tctx context.Context\n}\n\nfunc (p *Poller) Lookup(s string) {\n\tp.ctx = trace.Start(p.ctx, s)\n}\n";
    let es = entries(&[("p/c.go", chain)], Runtime::Go);
    let e = entry(&es, "Poller.ctx");
    assert_eq!(e.writers, ["p/c.go:8"], "{e:?}");
    assert_eq!(e.facts.writer_sites[0].kind, SiteKind::Insert);
    assert_eq!(e.facts.container, Some(ContainerClass::NotContainer));
}

#[test]
fn go_bounds_literal_tables_pools_and_owner_creation() {
    let src = "package p\n\nvar bufs = sync.Pool{}\nvar table = map[string]int{\"a\": 1, \"b\": 2}\nvar ring = make(chan int, 16)\nvar free = make(chan int)\n";
    let files = [("p/p.go", src)];
    let es = entries(&files, Runtime::Go);
    assert!(entry(&es, "p.bufs").facts.pool);
    assert_eq!(
        entry(&es, "p.bufs").facts.container,
        Some(ContainerClass::NotContainer)
    );
    assert!(entry(&es, "p.table").facts.literal);
    assert_eq!(entry(&es, "p.ring").facts.bound, Some(Bound::Bounded));
    assert_eq!(entry(&es, "p.free").facts.bound, Some(Bound::None));
    // A literal table that something inserts into is not only read.
    let written = "package p\n\nvar table = map[string]int{\"a\": 1}\n\nfunc Add(k string) {\n\ttable[k] = 1\n}\n";
    let es = entries(&[("p/w.go", written)], Runtime::Go);
    assert!(!entry(&es, "w.table").facts.literal);
}

#[test]
fn go_the_owner_type_is_made_per_call_or_only_at_start_up() {
    let per_call = "package p\n\ntype Registry struct {\n\tsubs []int\n}\n\nfunc Handle() {\n\tr := &Registry{}\n\t_ = r\n}\n";
    let es = entries(&[("p/q.go", per_call)], Runtime::Go);
    assert_eq!(
        entry(&es, "Registry.subs").facts.owner_creation,
        Some(OwnerCreation::PerCall)
    );
    let start_up = "package p\n\ntype Registry struct {\n\tsubs []int\n}\n\nfunc New() *Registry { return &Registry{} }\n\nfunc main() {\n\tr := New()\n\t_ = r\n}\n";
    let es = entries(&[("p/s.go", start_up)], Runtime::Go);
    assert_eq!(
        entry(&es, "Registry.subs").facts.owner_creation,
        Some(OwnerCreation::StartUp)
    );
}

const JAVA_A: &str = "package a;\n\nimport java.util.*;\n\npublic class A {\n  private final Map<String, String> resolved = new HashMap<>();\n  private static final Map<String, String> CACHE = new WeakHashMap<>();\n  private final List<String> items;\n\n  public A() {\n    this.items = new ArrayList<>();\n    items.add(\"first\");\n  }\n\n  public void put(String k, String v) {\n    resolved.put(k, v);\n    CACHE.put(k, v);\n    items.add(k);\n  }\n\n  void evict(String k) {\n    resolved.remove(k);\n    items.clear();\n  }\n\n  private static final Map<String, String> SHARED = new HashMap<>();\n\n  void share(String k) {\n    SHARED.put(k, k);\n  }\n}\n";
const JAVA_B: &str = "package a;\n\nimport java.util.*;\n\nclass B {\n  private final Map<String, String> resolved = new HashMap<>();\n\n  void put(String k, String v) {\n    resolved.put(k, v);\n  }\n\n  private static final Map<String, String> SHARED = new HashMap<>();\n\n  void share(String k) {\n    SHARED.put(k, k);\n  }\n}\n";

#[test]
fn java_private_holders_ignore_a_same_named_variable_in_another_file() {
    let es = entries(
        &[("src/a/A.java", JAVA_A), ("src/a/B.java", JAVA_B)],
        Runtime::Jvm,
    );
    let a = entry(&es, "A.resolved");
    assert_eq!(a.writers, ["src/a/A.java:16"], "{a:?}");
    assert_eq!(a.facts.private, Some(true));
    assert_eq!(a.removers, ["src/a/A.java:22"]);
    let b = entry(&es, "B.resolved");
    assert_eq!(b.writers, ["src/a/B.java:9"]);
    // A private static field is found by name across the project: the same name in another
    // file's own private field is not a writer of it.
    let line = |text: &str| text.lines().position(|l| l.contains("SHARED.put")).unwrap() + 1;
    let (sa, sb) = (entry(&es, "A.SHARED"), entry(&es, "B.SHARED"));
    assert_eq!(
        sa.writers,
        [format!("src/a/A.java:{}", line(JAVA_A))],
        "{sa:?}"
    );
    assert_eq!(
        sb.writers,
        [format!("src/a/B.java:{}", line(JAVA_B))],
        "{sb:?}"
    );
}

#[test]
fn java_a_constructor_assignment_is_initialisation_not_removal() {
    let es = entries(&[("src/a/A.java", JAVA_A)], Runtime::Jvm);
    let items = entry(&es, "A.items");
    // `this.items = new ArrayList<>()` in the constructor is not a remover; `items.clear()`
    // in `evict` is the only one.
    assert_eq!(items.removers, ["src/a/A.java:23"], "{items:?}");
    let ctor = items
        .facts
        .writer_sites
        .iter()
        .find(|s| s.site.ends_with(":12"))
        .unwrap();
    assert!(ctor.init && ctor.startup, "{ctor:?}");
    let put = items
        .facts
        .writer_sites
        .iter()
        .find(|s| s.site.ends_with(":18"))
        .unwrap();
    assert!(!put.init && put.param && put.exported, "{put:?}");
    assert_eq!(put.function.as_deref(), Some("put"));
}

#[test]
fn java_weak_and_bounded_types_and_owner_creation() {
    let es = entries(&[("src/a/A.java", JAVA_A)], Runtime::Jvm);
    assert_eq!(entry(&es, "A.CACHE").facts.bound, Some(Bound::WeakKeys));
    assert_eq!(
        entry(&es, "A.CACHE").facts.lifetime,
        Some(Lifetime::Process)
    );
    assert_eq!(entry(&es, "A.resolved").facts.bound, Some(Bound::None));
    let lru = "package a;\n\nimport java.util.*;\n\nclass L {\n  static final Map<String, String> M = new LinkedHashMap<>(16, 0.75f, true) {\n    protected boolean removeEldestEntry(Map.Entry e) { return size() > 10; }\n  };\n}\n";
    let es = entries(&[("src/a/L.java", lru)], Runtime::Jvm);
    assert_eq!(entry(&es, "L.M").facts.bound, Some(Bound::Bounded));
    let owner = "package a;\n\nimport java.util.*;\n\nclass Reg {\n  private final List<String> subs = new ArrayList<>();\n  void add(String s) { subs.add(s); }\n}\n\nclass Use {\n  static void each(String s) {\n    new Reg().add(s);\n  }\n}\n";
    let es = entries(&[("src/a/Reg.java", owner)], Runtime::Jvm);
    let r = entry(&es, "Reg.subs");
    assert_eq!(
        r.facts.owner_creation,
        Some(OwnerCreation::PerCall),
        "{r:?}"
    );
}

const PY: &str = "import functools\nfrom weakref import WeakValueDictionary\n\n_CACHE = {}\n_LOG = None\ntable = {\"a\": 1, \"b\": 2}\nREFS = WeakValueDictionary()\n\n\ndef remember(key, value):\n    _CACHE[key] = value\n\n\ndef forget(key):\n    del _CACHE[key]\n\n\n@functools.lru_cache(maxsize=None)\ndef parse(x):\n    return x\n\n\n@functools.lru_cache(maxsize=64)\ndef small(x):\n    return x\n\n\n@functools.cache\ndef big(x):\n    return x\n\n\nclass Hub:\n    def __init__(self):\n        self.subs = []\n        self.subs.append(1)\n\n    def add(self, fn):\n        self.subs.append(fn)\n";

#[test]
fn python_module_container_sites_and_bounds() {
    let es = entries(&[("app/m.py", PY)], Runtime::Python);
    let c = entry(&es, "m._CACHE");
    assert_eq!(c.facts.container, Some(ContainerClass::Container));
    assert_eq!(c.facts.lifetime, Some(Lifetime::Process));
    assert_eq!(c.facts.private, Some(true));
    let w = &c.facts.writer_sites[0];
    assert_eq!(
        (w.kind, w.depth, w.function.as_deref()),
        (SiteKind::Insert, 0, Some("remember"))
    );
    assert!(w.param && w.exported && !w.init, "{w:?}");
    // `del _CACHE[key]` deletes a key of the holder itself.
    let d = &c.facts.remover_sites[0];
    assert_eq!((d.kind, d.depth), (SiteKind::Delete, 0), "{d:?}");
    assert_eq!(entry(&es, "m.REFS").facts.bound, Some(Bound::WeakValues));
    assert!(entry(&es, "m.table").facts.literal);
    assert_eq!(
        entry(&es, "m.parse").facts.bound,
        Some(Bound::UnboundedCache)
    );
    assert_eq!(entry(&es, "m.small").facts.bound, Some(Bound::Bounded));
    assert_eq!(entry(&es, "m.big").facts.bound, Some(Bound::UnboundedCache));
    // A cache decorator is a container whose key is the call's arguments.
    assert_eq!(
        entry(&es, "m.parse").facts.container,
        Some(ContainerClass::Container)
    );
}

#[test]
fn python_init_writers_and_a_private_name_in_another_module() {
    let es = entries(
        &[
            ("app/m.py", PY),
            (
                "app/n.py",
                "_CACHE = {}\n\n\ndef other(k):\n    _CACHE[k] = 1\n",
            ),
        ],
        Runtime::Python,
    );
    let subs = entry(&es, "Hub.subs");
    let init = subs
        .facts
        .writer_sites
        .iter()
        .find(|s| s.site.ends_with(":36"))
        .unwrap();
    assert!(init.init && init.startup, "{init:?}");
    let add = subs
        .facts
        .writer_sites
        .iter()
        .find(|s| s.site.ends_with(":39"))
        .unwrap();
    assert!(!add.init && add.param, "{add:?}");
    assert_eq!(subs.facts.lifetime, Some(Lifetime::Object));
    let m = entry(&es, "m._CACHE");
    assert!(m.writers.iter().all(|w| w.starts_with("app/m.py")), "{m:?}");
    let n = entry(&es, "n._CACHE");
    assert_eq!(n.writers, ["app/n.py:5"], "{n:?}");
}

#[test]
fn python_a_name_in_a_string_or_a_comment_is_not_a_site() {
    let src = "_L = []\n\n\ndef f(x):\n    # _L.append(x)\n    return \"_L.append(x)\"\n";
    let es = entries(&[("a.py", src)], Runtime::Python);
    let e = entry(&es, "a._L");
    assert!(e.writers.is_empty() && e.removers.is_empty(), "{e:?}");
}

const JS: &str = "'use strict';\nconst cache = new Map();\nconst _hidden = new Map();\nexport const open = new Set();\n\nfunction put(key, value) {\n  cache.set(key, value);\n  _hidden.set(key, 1);\n  open.add('x');\n}\n\nclass Hub {\n  constructor() {\n    this.subs = [];\n    this.subs.push(1);\n  }\n  add(fn) {\n    this.subs.push(fn);\n  }\n}\n\ncache.set('boot', 1);\nmodule.exports = { put };\n";

#[test]
fn javascript_sites_params_constants_and_module_level() {
    let es = entries(
        &[
            ("src/a.js", JS),
            ("src/b.js", "const cache = new Map();\ncache.set('x', 2);\n"),
        ],
        Runtime::Node,
    );
    let c = entries_by(&es, "a.cache");
    let put = c
        .facts
        .writer_sites
        .iter()
        .find(|s| s.site.ends_with(":7"))
        .unwrap();
    assert!(put.param && !put.init && put.exported, "{put:?}");
    let top = c
        .facts
        .writer_sites
        .iter()
        .find(|s| s.site.ends_with(":22"))
        .unwrap();
    assert!(top.init && top.startup && top.constant, "{top:?}");
    assert_eq!(c.facts.private, Some(true));
    assert!(c.writers.iter().all(|w| w.starts_with("src/a.js")), "{c:?}");
    assert_eq!(entries_by(&es, "a.open").facts.private, Some(false));
    let subs = entries_by(&es, "Hub.subs");
    let add = subs
        .facts
        .writer_sites
        .iter()
        .find(|s| s.site.ends_with(":18"))
        .unwrap();
    assert!(add.param && !add.init, "{add:?}");
    let ctor = subs
        .facts
        .writer_sites
        .iter()
        .find(|s| s.site.ends_with(":15"))
        .unwrap();
    assert!(ctor.init, "{ctor:?}");
}

fn entries_by<'e>(es: &'e [CensusEntry], owner_end: &str) -> &'e CensusEntry {
    entry(es, owner_end)
}

#[test]
fn registrations_say_where_their_receiver_comes_from() {
    let src = "import signal\n\n\ndef install(bus):\n    bus.subscribe(handler)\n\n\ndef scoped():\n    local = Bus()\n    local.subscribe(handler)\n";
    let es = entries(&[("a/r.py", src)], Runtime::Python);
    let by = |line: &str| {
        es.iter()
            .find(|e| e.site.ends_with(line) && e.kind == "registration")
            .unwrap_or_else(|| panic!("{line}: {es:?}"))
    };
    assert_eq!(by(":5").facts.receiver, Some(Receiver::Outer));
    assert_eq!(by(":10").facts.receiver, Some(Receiver::Local));
}

#[test]
fn java_a_head_assigned_a_local_built_from_the_old_head_is_a_chain_that_grows() {
    let src = "package a;\n\nfinal class Chain {\n  private static Chain latest;\n  private final Chain previous;\n\n  private Chain(Chain previous) {\n    this.previous = previous;\n  }\n\n  static Chain open() {\n    Chain context = new Chain(latest);\n    latest = context;\n    return context;\n  }\n}\n";
    let es = entries(&[("src/a/Chain.java", src)], Runtime::Jvm);
    let e = entry(&es, "Chain.latest");
    // Written by `latest = context`, where `context` was built from `latest`: a writer that
    // adds, not an assignment of the variable as a whole.
    assert_eq!(e.writers, ["src/a/Chain.java:13"], "{e:?}");
    assert_eq!(e.facts.writer_sites[0].kind, SiteKind::Insert);
    // A head that is only replaced by an unrelated value is not.
    let plain = "package a;\n\nfinal class Settings {\n  private static Settings current;\n\n  static void set(Settings h) {\n    Settings next = h;\n    current = next;\n  }\n}\n";
    let es = entries(&[("src/a/Settings.java", plain)], Runtime::Jvm);
    let e = entry(&es, "Settings.current");
    assert!(e.writers.is_empty(), "{e:?}");
    assert_eq!(e.facts.container, Some(ContainerClass::NotContainer));
}

#[test]
fn python_and_go_a_head_that_a_node_was_linked_to_is_a_chain_that_grows() {
    let py = "_newest = None\n\n\ndef parse(line):\n    global _newest\n    record = Record(line)\n    if _newest is not None:\n        record.previous = _newest\n    _newest = record\n    return record\n";
    let es = entries(&[("a/p.py", py)], Runtime::Python);
    let e = entry(&es, "p._newest");
    assert_eq!(e.writers, ["a/p.py:9"], "{e:?}");
    assert_eq!(e.facts.writer_sites[0].kind, SiteKind::Insert);
    let go = "package p\n\ntype Node struct {\n\tnext *Node\n\tv    int\n}\n\ntype Registry struct {\n\thead *Node\n}\n\nfunc (s *Registry) Push(v int) {\n\tn := &Node{v: v}\n\tn.next = s.head\n\ts.head = n\n}\n";
    let es = entries(&[("p/s.go", go)], Runtime::Go);
    let e = entry(&es, "Registry.head");
    assert_eq!(e.writers, ["p/s.go:15"], "{e:?}");
    assert_eq!(e.facts.writer_sites[0].kind, SiteKind::Insert);
    // A local that is not linked to the old head makes no chain.
    let flat = "_current = None\n\n\ndef set_it(v):\n    global _current\n    item = Item(v)\n    item.name = v\n    _current = item\n";
    let es = entries(&[("a/q.py", flat)], Runtime::Python);
    let e = entry(&es, "q._current");
    assert!(e.writers.is_empty(), "{e:?}");
}

const CODEC_CORE: &str = "CODECS = {}\n\n\ndef register_codec(id, ext):\n    CODECS[ext.lower()] = id\n\n\ndef register_codecs(id, exts):\n    for ext in exts:\n        register_codec(id, ext)\n";
const CODEC_PLUGIN_A: &str =
    "from . import core\n\ncore.register_codecs(\"A\", [\".a\", \".aa\"])\n";
const CODEC_PLUGIN_B: &str = "from pkg import core as c\n\nc.register_codecs(\"B\", [\".b\"])\n";

/// The writer site of `CODECS` (`core.py:5`) over the codec fixture plus `more` files.
fn codec_writer(more: &[(&str, &str)]) -> dla_core::census::SiteFact {
    let mut files = vec![
        ("pkg/__init__.py", ""),
        ("pkg/core.py", CODEC_CORE),
        ("pkg/plugin_a.py", CODEC_PLUGIN_A),
        ("pkg/plugin_b.py", CODEC_PLUGIN_B),
    ];
    files.extend_from_slice(more);
    let es = entries(&files, Runtime::Python);
    let e = entry(&es, "core.CODECS");
    assert_eq!(e.facts.writer_sites.len(), 1, "{e:?}");
    e.facts.writer_sites[0].clone()
}

#[test]
fn python_a_writer_called_only_by_a_wrapper_that_modules_call_at_the_top_level_is_start_up() {
    // The plugins call the wrapper at module top level, one through `from . import core`, the
    // other through `from pkg import core as c`; the wrapper calls the writer.
    let w = codec_writer(&[]);
    assert_eq!(w.function.as_deref(), Some("register_codec"));
    assert!(w.startup && !w.init && w.param && w.exported, "{w:?}");
    assert_eq!(w.startup_via, ["register_codecs"], "{w:?}");
}

#[test]
fn python_a_run_time_caller_of_the_writer_is_not_start_up() {
    let handler =
        "from . import core\n\n\ndef handle(name):\n    core.register_codec(\"x\", name)\n";
    let w = codec_writer(&[("pkg/serve.py", handler)]);
    assert!(!w.startup, "{w:?}");
    assert!(w.startup_via.is_empty(), "{w:?}");
}

#[test]
fn python_a_function_nothing_in_the_project_calls_is_not_start_up() {
    let src = "CODECS = {}\n\n\ndef register_codec(id, ext):\n    CODECS[ext.lower()] = id\n";
    let es = entries(&[("pkg/core.py", src)], Runtime::Python);
    let w = &entry(&es, "core.CODECS").facts.writer_sites[0];
    assert!(!w.startup && w.startup_via.is_empty(), "{w:?}");
}

#[test]
fn python_a_same_named_function_of_an_unrelated_module_is_not_a_caller() {
    // `other.py` defines its own `register_codecs` and calls it at run time; it does not
    // import `core`. Its call is no call of the wrapper in `core.py`.
    let other = "REG = []\n\n\ndef register_codecs(id, exts):\n    REG.append(id)\n\n\ndef handle(i):\n    register_codecs(i, [])\n";
    let w = codec_writer(&[("pkg/other.py", other)]);
    assert!(w.startup, "{w:?}");
    assert_eq!(w.startup_via, ["register_codecs"], "{w:?}");
    // Nor is a qualified call through a module that is not `core`.
    let user = "import util\n\n\ndef handle(i):\n    util.register_codecs(i, [])\n";
    let w = codec_writer(&[("pkg/util.py", other), ("pkg/user.py", user)]);
    assert!(w.startup, "{w:?}");
    // The same module imported by the calling file is a caller: at run time it is not start-up.
    let user = "from . import core\n\n\ndef handle(i):\n    core.register_codecs(i, [])\n";
    let w = codec_writer(&[("pkg/user.py", user)]);
    assert!(!w.startup, "{w:?}");
    // Calls through an object stay as they were: it may be anything.
    let user = "def handle(self, i):\n    self.table.register_codecs(i, [])\n";
    let w = codec_writer(&[("pkg/user.py", user)]);
    assert!(!w.startup, "{w:?}");
}

#[test]
fn python_a_function_whose_only_callers_are_other_modules_own_functions_is_not_start_up() {
    // Nothing in the project calls `core.register_codec` or its wrapper: the only calls of
    // the name are the unrelated module's own.
    let src = "CODECS = {}\n\n\ndef register_codec(id, ext):\n    CODECS[ext.lower()] = id\n\n\ndef register_codecs(id, exts):\n    for ext in exts:\n        register_codec(id, ext)\n";
    let other = "def register_codecs(id, exts):\n    pass\n\n\nregister_codecs(\"A\", [])\n";
    let es = entries(
        &[("pkg/core.py", src), ("pkg/other.py", other)],
        Runtime::Python,
    );
    let w = &entry(&es, "core.CODECS").facts.writer_sites[0];
    assert!(!w.startup, "{w:?}");
}

#[test]
fn python_a_call_in_a_test_file_is_no_run_time_caller() {
    // A test method that registers a codec runs in a test, not in the product: the file is
    // a test file by its name (`test_*.py`) in a directory that is not named like a test
    // directory, and the census reads no caller there.
    let t = "from pkg import core\n\n\nclass TestCodecs:\n    def test_register(self):\n        core.register_codec(\"x\", \".x\")\n        core.register_codecs(\"x\", [\".y\"])\n";
    let w = codec_writer(&[("tests_like/test_codecs.py", t)]);
    assert!(w.startup, "{w:?}");
    assert_eq!(w.startup_via, ["register_codecs"], "{w:?}");
    // The same call in a file that is not a test file is a run-time caller.
    let w = codec_writer(&[("tests_like/codecs_check.py", t)]);
    assert!(!w.startup, "{w:?}");
}

#[test]
fn go_an_exported_method_of_an_unexported_type_counts_as_exported() {
    let src = "package p\n\ntype eventHub struct {\n\titems []int\n}\n\nfunc (s *eventHub) Add(x int) {\n\ts.items = append(s.items, x)\n}\n\nfunc (s *eventHub) add(x int) {\n\ts.items = append(s.items, x)\n}\n";
    let es = entries(&[("p/p.go", src)], Runtime::Go);
    let e = entry(&es, "eventHub.items");
    let upper = e
        .facts
        .writer_sites
        .iter()
        .find(|s| s.site.ends_with(":8"))
        .unwrap();
    let lower = e
        .facts
        .writer_sites
        .iter()
        .find(|s| s.site.ends_with(":12"))
        .unwrap();
    assert!(upper.exported, "{upper:?}");
    assert!(!lower.exported, "{lower:?}");
}

const REPLACE_PY: &str = "class Session:\n    def __init__(self):\n        self.tokens = {}\n        self.a = {}\n        self.b = {}\n        self.c = {}\n\n    def refresh(self, t):\n        new = {t: 1}\n        self.tokens = new\n\n    def mixed(self, t):\n        self.a = self._fresh()\n\n    def cow(self, t):\n        size = len(self.b)\n        self.b = {1: size}\n\n    def adopt(self, v):\n        self.c = v\n\nsession = Session()\n";

/// The writer sites of a holder (all of them) and the ones that replace its whole value.
fn replacing(es: &[CensusEntry], owner_end: &str) -> (Vec<String>, Vec<String>) {
    let f = &entry(es, owner_end).facts;
    (
        f.writer_sites.iter().map(|s| s.site.clone()).collect(),
        f.replacing_sites.clone(),
    )
}

#[test]
fn a_write_replaces_the_whole_value_only_when_nothing_else_in_the_function_names_the_holder() {
    let es = entries(&[("pkg/s.py", REPLACE_PY)], Runtime::Python);
    // `self.tokens = new`: a value built apart and bound once.
    assert_eq!(
        replacing(&es, "Session.tokens"),
        (vec!["pkg/s.py:10".into()], vec!["pkg/s.py:10".into()])
    );
    // The right-hand side names `self`: it may read the old value.
    assert_eq!(
        replacing(&es, "Session.a"),
        (vec!["pkg/s.py:13".into()], vec![])
    );
    // The function reads the holder elsewhere (`len(self.b)`): it does not build the value apart.
    assert_eq!(
        replacing(&es, "Session.b"),
        (vec!["pkg/s.py:17".into()], vec![])
    );
    // A parameter: the caller keeps the object it passed.
    assert_eq!(
        replacing(&es, "Session.c"),
        (vec!["pkg/s.py:20".into()], vec![])
    );
}

#[test]
fn a_holder_is_aliased_when_another_name_can_reach_its_value() {
    let plain = "class Session:\n    def __init__(self):\n        self.tokens = {}\n\n    def refresh(self):\n        new = {1: 2}\n        self.tokens = new\n\n    def size(self):\n        return len(self.tokens)\n\nsession = Session()\n";
    let es = entries(&[("pkg/s.py", plain)], Runtime::Python);
    assert!(!entry(&es, "Session.tokens").facts.aliased);
    for (what, extra) in [
        (
            "a bare right-hand side",
            "    def grab(self):\n        t = self.tokens\n        t[1] = 2\n",
        ),
        (
            "a call argument",
            "    def hand(self):\n        fill(self.tokens)\n",
        ),
        (
            "a return value",
            "    def view(self):\n        return self.tokens\n",
        ),
        (
            "a dict value",
            "    def snap(self):\n        return {\"k\": self.tokens}\n",
        ),
        (
            "a spread",
            "    def spread(self):\n        return [*self.tokens, 1]\n",
        ),
        (
            "an operand of or",
            "    def pick(self, o):\n        t = o or self.tokens\n        t[1] = 2\n",
        ),
        (
            "a conditional branch",
            "    def pick(self, o):\n        t = o if o else self.tokens\n        t[1] = 2\n",
        ),
        (
            "a lambda body",
            "    def later(self):\n        return lambda: self.tokens\n",
        ),
    ] {
        let src = plain.replace(
            "\nsession = Session()\n",
            &format!("\n{extra}\nsession = Session()\n"),
        );
        let es = entries(&[("pkg/s.py", &src)], Runtime::Python);
        assert!(entry(&es, "Session.tokens").facts.aliased, "{what}");
    }
    // Another file counts too.
    let other = "from pkg.s import session\nt = session.tokens\n";
    let es = entries(&[("pkg/s.py", plain), ("pkg/u.py", other)], Runtime::Python);
    assert!(entry(&es, "Session.tokens").facts.aliased);
}

fn scoped_sites(src: &str, rt: Runtime, file: &str, owner_end: &str) -> Vec<String> {
    let es = entries(&[(file, src)], rt);
    entry(&es, owner_end).facts.scoped_sites.clone()
}

#[test]
fn a_context_variable_set_with_a_token_that_a_finally_resets_is_scoped() {
    let head = "from contextvars import ContextVar\ncurrent = ContextVar('current')\n";
    let case = |body: &str| {
        scoped_sites(
            &format!("{head}{body}"),
            Runtime::Python,
            "pkg/c.py",
            "current",
        )
    };
    // The set before the try, and inside it.
    assert_eq!(
        case(
            "def handle(req):\n    tok = current.set(req)\n    try:\n        work()\n    finally:\n        current.reset(tok)\n"
        ),
        ["pkg/c.py:4"]
    );
    assert_eq!(
        case(
            "def handle(req):\n    try:\n        tok = current.set(req)\n        work()\n    finally:\n        current.reset(tok)\n"
        ),
        ["pkg/c.py:5"]
    );
    // A reset after the call, not in a finally: an error leaves the value set.
    let no: [&str; 5] = [
        "def handle(req):\n    tok = current.set(req)\n    work()\n    current.reset(tok)\n",
        // A `return` between the set and the try.
        "def handle(req):\n    tok = current.set(req)\n    if not req:\n        return\n    try:\n        work()\n    finally:\n        current.reset(tok)\n",
        // No token bound.
        "def handle(req):\n    current.set(req)\n    try:\n        work()\n    finally:\n        current.reset(tok)\n",
        // The finally resets with another token.
        "def handle(req):\n    tok = current.set(req)\n    try:\n        work()\n    finally:\n        current.reset(other)\n",
        // The value is grown through `get()`, not set.
        "def handle(req):\n    current.get().append(req)\n",
    ];
    for body in no {
        assert!(case(body).is_empty(), "{body}");
    }
}

#[test]
fn a_thread_local_set_that_a_finally_removes_is_scoped() {
    let head = "package pkg;\npublic class Ctx {\n    static final ThreadLocal<Object> CTX = new ThreadLocal<>();\n";
    let case = |body: &str| {
        scoped_sites(
            &format!("{head}{body}}}\n"),
            Runtime::Jvm,
            "pkg/Ctx.java",
            "CTX",
        )
    };
    assert_eq!(
        case(
            "    void run(Object c) {\n        CTX.set(c);\n        try {\n            work();\n        } finally {\n            CTX.remove();\n        }\n    }\n"
        ),
        ["pkg/Ctx.java:5"]
    );
    for body in [
        "    void run(Object c) {\n        CTX.set(c);\n        work();\n        CTX.remove();\n    }\n",
        "    void run(Object c) {\n        CTX.set(c);\n        if (c == null) {\n            return;\n        }\n        try {\n            work();\n        } finally {\n            CTX.remove();\n        }\n    }\n",
    ] {
        assert!(case(body).is_empty(), "{body}");
    }
}

#[test]
fn a_right_hand_side_that_names_the_owner_object_is_not_a_replacement() {
    // `this` is no parameter: only the name tells that `this.fresh()` may read the holder.
    let src = "package pkg;\nimport java.util.*;\npublic class Registry {\n    private List<String> items = new ArrayList<>();\n    private List<String> other = new ArrayList<>();\n    void reload() {\n        this.items = this.fresh();\n    }\n    void swap() {\n        List<String> v = build();\n        this.other = v;\n    }\n}\n";
    let es = entries(&[("pkg/Registry.java", src)], Runtime::Jvm);
    assert_eq!(
        replacing(&es, "Registry.items"),
        (vec!["pkg/Registry.java:7".into()], vec![])
    );
    assert_eq!(
        replacing(&es, "Registry.other"),
        (
            vec!["pkg/Registry.java:11".into()],
            vec!["pkg/Registry.java:11".into()]
        )
    );
}

#[test]
fn a_compound_assignment_that_reads_the_old_value_is_not_a_replacement() {
    let src = "class Buf:\n    def __init__(self):\n        self.data = []\n\n    def swap(self):\n        self.fresh = []\n\n    def twice(self):\n        self.data *= 2\n\nbuf = Buf()\n";
    let es = entries(&[("pkg/b.py", src)], Runtime::Python);
    let (writers, replaced) = replacing(&es, "Buf.data");
    assert_eq!(writers, ["pkg/b.py:9"]);
    assert!(replaced.is_empty(), "{replaced:?}");
    // A plain assignment of a value built apart still replaces the whole value.
    let plain = src.replace("self.data *= 2", "self.data = list(range(3))");
    let es = entries(&[("pkg/b.py", &plain)], Runtime::Python);
    assert_eq!(replacing(&es, "Buf.data").1, ["pkg/b.py:9"]);
}

#[test]
fn a_site_the_credibility_rule_drops_keeps_a_replaced_holder_ranked() {
    // `reset` replaces the list; the append in the other file reaches it through a name the
    // census cannot tie to the holder, so it is dropped from the writers.
    let a = "class Log:\n    def __init__(self):\n        self.items = []\n\n    def reset(self):\n        fresh = [0]\n        self.items = fresh\n\nlog = Log()\n";
    let b = "from a import log\n\n\ndef handle(e):\n    log.items.append(e)\n";
    let es = entries(&[("pkg/a.py", a), ("pkg/b.py", b)], Runtime::Python);
    let e = entry(&es, "Log.items");
    assert_eq!(e.facts.replacing_sites, ["pkg/a.py:7"], "{:?}", e.facts);
    assert!(e.facts.aliased, "{:?}", e.facts);
    // Without the other file the replacement stands and nothing is aliased.
    let es = entries(&[("pkg/a.py", a)], Runtime::Python);
    assert!(!entry(&es, "Log.items").facts.aliased);
}

/// Entries of a census whose findings and annotations are read back from the ledger: the
/// tier and the eligibility the queue reads.
fn ranked_rows(files: &[(&str, &str)], rt: Runtime) -> Vec<(String, bool, u8)> {
    let (_d, ctx) = project(files);
    census(&ctx, rt).unwrap();
    let ledger = ctx.ledger().unwrap();
    ledger
        .findings()
        .map(|f| {
            let a = ledger.annotation(&f.id);
            let tier = dla_core::rank::tier(f, a);
            assert!(dla_core::rank::eligible_tier(tier) || tier > 4, "{tier}");
            (
                f.owner.clone().unwrap_or_default(),
                a.is_some_and(|a| a.facts.owner_ordinary),
                tier,
            )
        })
        .collect()
}

const SINK: &str = "class Sink:\n    def __init__(self):\n        self._rows = []\n\n    def put(self, x):\n        self._rows.append(x)\n";

#[test]
fn a_private_class_is_a_name_and_its_grown_field_is_listed() {
    // `_Impl` does not end in a long-lived word; the module-level `_G = _Impl()` names it.
    let src = "class _Impl:\n    def __init__(self):\n        self._items = []\n\n    def grow(self, x):\n        self._items.append(x)\n\n_G = _Impl()\n";
    let es = entries(&[("pkg/i.py", src)], Runtime::Python);
    let e = entry(&es, "_Impl._items");
    // The class is long-lived through the module-level instance: not an ordinary row.
    assert!(!e.facts.owner_ordinary, "{e:?}");
}

#[test]
fn a_class_that_callers_build_lists_its_field_a_public_method_grows() {
    let es = entries(&[("pkg/s.py", SINK)], Runtime::Python);
    assert_eq!(es.len(), 1, "{es:?}");
    let e = &es[0];
    assert_eq!(e.owner, "pkg.s.Sink._rows");
    assert!(e.facts.owner_ordinary);
    assert_eq!(e.writers, ["pkg/s.py:6"]);
    let rows = ranked_rows(&[("pkg/s.py", SINK)], Runtime::Python);
    assert_eq!(rows, [("pkg.s.Sink._rows".to_owned(), true, 2)]);
}

#[test]
fn a_field_that_a_method_empties_is_not_listed() {
    let src = format!("{SINK}\n    def clear(self):\n        self._rows.clear()\n");
    assert!(entries(&[("pkg/s.py", &src)], Runtime::Python).is_empty());
    // A reset by assignment outside the constructor is a remover too.
    let src = format!("{SINK}\n    def reset(self):\n        self._rows = []\n");
    assert!(entries(&[("pkg/s.py", &src)], Runtime::Python).is_empty());
}

#[test]
fn a_field_grown_only_in_the_constructor_is_not_listed() {
    let src = "class Sink:\n    def __init__(self):\n        self._rows = []\n        self._rows.append(0)\n        self._rows[1] = 2\n\n    def size(self):\n        return len(self._rows)\n";
    assert!(entries(&[("pkg/s.py", src)], Runtime::Python).is_empty());
}

#[test]
fn a_keyed_write_in_a_method_grows_the_field() {
    let src = "class Sink:\n    def __init__(self):\n        self._rows = {}\n\n    def put(self, k, v):\n        self._rows[k] = v\n";
    let es = entries(&[("pkg/s.py", src)], Runtime::Python);
    assert_eq!(es.len(), 1, "{es:?}");
    assert!(es[0].facts.owner_ordinary);
}

#[test]
fn a_dataclass_field_a_method_grows_is_listed() {
    let src = "from dataclasses import dataclass, field\n\n@dataclass\nclass Sink:\n    rows: list = field(default_factory=list)\n\n    def put(self, x):\n        self.rows.append(x)\n";
    let es = entries(&[("pkg/s.py", src)], Runtime::Python);
    assert_eq!(es.len(), 1, "{es:?}");
    assert!(es[0].facts.owner_ordinary);
}

/// A `Sink` class number `i` with its own field name (one file's names are matched together),
/// followed by `extra` methods.
fn sink(i: usize, extra: &str) -> String {
    format!(
        "{}{extra}",
        SINK.replace("Sink", &format!("Sink{i}"))
            .replace("_rows", &format!("_rows{i}"))
    )
}

#[test]
fn at_most_forty_fields_of_ordinary_classes_are_kept() {
    let mut src = String::new();
    for i in 0..60 {
        src.push_str(&sink(i, ""));
        src.push('\n');
    }
    let es = entries(&[("pkg/s.py", &src)], Runtime::Python);
    assert_eq!(es.len(), 40);
    assert!(es.iter().all(|e| e.facts.owner_ordinary));
}

#[test]
fn the_forty_kept_are_the_ones_with_most_adding_functions_then_site_order() {
    let mut src = String::new();
    for i in 0..45 {
        // The last class has three adding methods: it is kept though it comes last.
        let extra = if i == 44 {
            "\n    def put2(self, x):\n        self._rows44.append(x)\n\n    def put3(self, x):\n        self._rows44.append(x)\n"
        } else {
            ""
        };
        src.push_str(&sink(i, extra));
        src.push('\n');
    }
    let es = entries(&[("pkg/s.py", &src)], Runtime::Python);
    assert_eq!(es.len(), 40);
    assert!(
        es.iter().any(|e| e.owner.ends_with("Sink44._rows44")),
        "{:?}",
        es.iter()
            .map(|e| (&e.owner, &e.writers))
            .collect::<Vec<_>>()
    );
    // The others are the first in site order.
    assert!(es.iter().any(|e| e.owner.ends_with("Sink38._rows38")));
    assert!(!es.iter().any(|e| e.owner.ends_with("Sink39._rows39")));
}

#[test]
fn at_most_a_hundred_and_twenty_ordinary_fields_are_read_before_their_sites_are_searched() {
    let mut src = String::new();
    for i in 0..130 {
        // The last class has the most adding methods: it would lead the kept ones if it were read.
        let extra = if i == 129 {
            "\n    def put2(self, x):\n        self._rows129.append(x)\n\n    def put3(self, x):\n        self._rows129.append(x)\n"
        } else {
            ""
        };
        src.push_str(&sink(i, extra));
        src.push('\n');
    }
    let es = entries(&[("pkg/s.py", &src)], Runtime::Python);
    assert_eq!(es.len(), 40);
    assert!(!es.iter().any(|e| e.owner.ends_with("Sink129._rows129")));
}

const GO_FEED: &str = "package feed\n\ntype Feed struct {\n\tsubs []int\n}\n\nfunc (h *Feed) Add(x int) {\n\th.subs = append(h.subs, x)\n}\n";

#[test]
fn go_a_field_a_method_grows_is_listed_and_a_reset_removes_it() {
    let es = entries(&[("feed/f.go", GO_FEED)], Runtime::Go);
    assert_eq!(es.len(), 1, "{es:?}");
    assert!(es[0].owner.ends_with("Feed.subs"), "{es:?}");
    assert!(es[0].facts.owner_ordinary);
    let src = format!("{GO_FEED}\nfunc (h *Feed) Reset() {{\n\th.subs = nil\n}}\n");
    assert!(entries(&[("feed/f.go", &src)], Runtime::Go).is_empty());
    // A field no method grows is not listed.
    let src = "package feed\n\ntype Feed struct {\n\tsubs []int\n}\n\nfunc (h *Feed) Len() int {\n\treturn len(h.subs)\n}\n";
    assert!(entries(&[("feed/f.go", src)], Runtime::Go).is_empty());
}

#[test]
fn go_a_keyed_write_in_a_method_in_another_file_grows_the_field() {
    let a = "package feed\n\ntype Feed struct {\n\tby map[string]int\n}\n";
    let b = "package feed\n\nfunc (h *Feed) Put(k string) {\n\th.by[k] = 1\n}\n";
    let es = entries(&[("feed/a.go", a), ("feed/b.go", b)], Runtime::Go);
    assert_eq!(es.len(), 1, "{es:?}");
    assert!(es[0].facts.owner_ordinary);
}

const RUST_SINK: &str = "pub struct Sink {\n    rows: Vec<u8>,\n}\n\nimpl Sink {\n    pub fn new() -> Self {\n        Sink { rows: Vec::new() }\n    }\n\n    pub fn put(&mut self, x: u8) {\n        self.rows.push(x);\n    }\n}\n";

#[test]
fn rust_a_field_a_method_pushes_to_is_listed() {
    let es = entries(&[("src/s.rs", RUST_SINK)], Runtime::Rust);
    assert_eq!(es.len(), 1, "{es:?}");
    assert!(es[0].facts.owner_ordinary);
    assert_eq!(es[0].writers.len(), 1, "{es:?}");
    // The same push in `new` or `default` is the constructor filling it: not listed.
    for ctor in ["new", "default"] {
        let src = format!(
            "pub struct Sink {{\n    rows: Vec<u8>,\n}}\n\nimpl Sink {{\n    pub fn {ctor}(&mut self) {{\n        self.rows.push(1);\n    }}\n}}\n"
        );
        assert!(
            entries(&[("src/s.rs", &src)], Runtime::Rust).is_empty(),
            "{ctor}"
        );
    }
    // The same body in a method named `add` is listed: the constructor guard separates them.
    let src = "pub struct Sink {\n    rows: Vec<u8>,\n}\n\nimpl Sink {\n    pub fn add(&mut self) {\n        self.rows.push(1);\n    }\n}\n";
    let es = entries(&[("src/s.rs", src)], Runtime::Rust);
    assert_eq!(es.len(), 1, "{es:?}");
}

#[test]
fn rust_a_field_a_method_empties_is_not_listed() {
    let src = RUST_SINK.replace(
        "        self.rows.push(x);\n    }\n",
        "        self.rows.push(x);\n    }\n\n    pub fn clear(&mut self) {\n        self.rows.clear();\n    }\n",
    );
    assert!(entries(&[("src/s.rs", &src)], Runtime::Rust).is_empty());
}

const TWO_CLASSES: &str = "class Feed:\n    def __init__(self):\n        self._items = []\n\n    def add(self, x):\n        self._items.append(x)\n\nclass Cache:\n    def __init__(self):\n        self._items = []\n\n    def close(self):\n        self._items.clear()\n";

#[test]
fn python_another_class_clearing_a_same_named_attribute_does_not_drop_the_field() {
    let es = entries(&[("pkg/t.py", TWO_CLASSES)], Runtime::Python);
    let e = entry(&es, "Feed._items");
    assert!(e.facts.owner_ordinary, "{e:?}");
    assert_eq!(e.writers.len(), 1, "{e:?}");
    // Without `Feed.add` nothing grows `Feed._items`: nothing is listed for it.
    let src = TWO_CLASSES.replace("self._items.append(x)", "return len(self._items)");
    let es = entries(&[("pkg/t.py", &src)], Runtime::Python);
    assert!(!es.iter().any(|e| e.owner.contains("Feed")), "{es:?}");
    // A remover inside `Feed` itself still drops it.
    let src = TWO_CLASSES.replace(
        "class Cache:",
        "    def close(self):\n        self._items.clear()\n\nclass Cache:",
    );
    let es = entries(&[("pkg/t.py", &src)], Runtime::Python);
    assert!(!es.iter().any(|e| e.owner.contains("Feed")), "{es:?}");
}

#[test]
fn go_another_type_resetting_a_same_named_field_does_not_drop_the_field() {
    let src = format!(
        "{GO_FEED}\ntype Cache struct {{\n\tsubs []int\n}}\n\nfunc (c *Cache) Close() {{\n\tc.subs = nil\n}}\n"
    );
    let es = entries(&[("feed/f.go", &src)], Runtime::Go);
    assert!(es.iter().any(|e| e.owner.ends_with("Feed.subs")), "{es:?}");
    // A reset inside `Feed` itself still drops it.
    let src = format!("{GO_FEED}\nfunc (h *Feed) Reset() {{\n\th.subs = nil\n}}\n");
    assert!(entries(&[("feed/f.go", &src)], Runtime::Go).is_empty());
}

const BASE_ONLY: &str = "class Base:\n    def __init__(self):\n        self._items = []\n\n    def add(self, x):\n        self._items.append(x)\n";

#[test]
fn python_a_subclass_method_is_not_another_owner() {
    // A plain base name, a dotted one, and a keyword argument beside it.
    for head in ["Sub(Base)", "Sub(mod.Base)", "Sub(Base, metaclass=Meta)"] {
        let src = format!(
            "{BASE_ONLY}\nclass {head}:\n    def reset(self):\n        self._items.clear()\n"
        );
        let es = entries(&[("pkg/t.py", &src)], Runtime::Python);
        assert!(
            !es.iter().any(|e| e.owner.contains("Base")),
            "{head}: {es:?}"
        );
    }
    // A class that is not a subclass of the owner is still another owner.
    let src = format!(
        "{BASE_ONLY}\nclass Other(Thing):\n    def reset(self):\n        self._items.clear()\n"
    );
    let es = entries(&[("pkg/t.py", &src)], Runtime::Python);
    assert!(es.iter().any(|e| e.owner.contains("Base")), "{es:?}");
}

#[test]
fn python_a_subclass_with_a_generic_base_is_not_another_owner() {
    // The base is written with subscripts: by its name, with a module part, beside another base.
    for head in [
        "Sub(Base[T])",
        "Sub(Generic[T], Base[T])",
        "Sub(mod.Base[T])",
    ] {
        let src = format!(
            "{BASE_ONLY}\nclass {head}:\n    def reset(self):\n        self._items.clear()\n"
        );
        let es = entries(&[("pkg/t.py", &src)], Runtime::Python);
        assert!(
            !es.iter().any(|e| e.owner.contains("Base")),
            "{head}: {es:?}"
        );
    }
}

#[test]
fn python_a_field_only_a_subclass_method_adds_to_has_no_row() {
    // `Base` sets the field and never adds; only `Sub.put` adds. A field of an ordinary class
    // is a holder only when a method of its own class grows it, so nothing is listed.
    let src = "class Base:\n    def __init__(self):\n        self._items = []\n\n\nclass Sub(Base):\n    def put(self, x):\n        self._items.append(x)\n";
    let es = entries(&[("pkg/t.py", src)], Runtime::Python);
    assert!(!es.iter().any(|e| e.owner.ends_with("._items")), "{es:?}");
}

#[test]
fn python_an_adder_in_a_subclass_counts_as_a_writer_of_the_owner_field() {
    // `Base.add` makes the row; `Sub.put` is a second adder of the same field, no remover.
    let src = "class Base:\n    def __init__(self):\n        self._items = []\n\n    def add(self, x):\n        self._items.append(x)\n\n\nclass Sub(Base):\n    def put(self, x):\n        self._items.append(x)\n";
    let es = entries(&[("pkg/t.py", src)], Runtime::Python);
    let e = es
        .iter()
        .find(|e| e.owner.ends_with("._items"))
        .unwrap_or_else(|| panic!("no row for _items: {es:?}"));
    assert_eq!(e.owner, "pkg.t.Base._items", "{es:?}");
    assert_eq!(e.writers, ["pkg/t.py:6", "pkg/t.py:11"], "{es:?}");
    assert!(e.removers.is_empty(), "{es:?}");
}
