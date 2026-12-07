//! Name and type vocabularies that classify declarations. Plain regex tables,
//! language-general.

use std::sync::OnceLock;

use regex::Regex;

macro_rules! re {
    ($name:ident, $pat:expr) => {
        pub fn $name() -> &'static Regex {
            static R: OnceLock<Regex> = OnceLock::new();
            R.get_or_init(|| Regex::new($pat).expect("static pattern"))
        }
    };
}

re!(
    registration_name,
    r"(?i)(listener|handler|callback|subscriber|subscription|observer|hook|watcher|registry|registration|emitter|dispatcher|interceptor)"
);
re!(
    jvm_container,
    r"\b(List|ArrayList|LinkedList|Map|HashMap|LinkedHashMap|TreeMap|SortedMap|NavigableMap|ConcurrentHashMap|ConcurrentMap|ConcurrentSkipListMap|WeakHashMap|IdentityHashMap|EnumMap|Set|HashSet|LinkedHashSet|TreeSet|SortedSet|ConcurrentSkipListSet|Queue|Deque|ArrayDeque|PriorityQueue|BlockingQueue|BlockingDeque|LinkedBlockingQueue|LinkedBlockingDeque|ArrayBlockingQueue|ConcurrentLinkedQueue|ConcurrentLinkedDeque|CopyOnWriteArrayList|CopyOnWriteArraySet|Collection|Vector|Stack|Hashtable|Cache|LoadingCache|AsyncCache|Multimap|ListMultimap|SetMultimap|Table|BitSet|MutableList|MutableMap|MutableSet|MutableCollection|ArrayList|Array|IntArray|LongArray|ByteArray|Iterable|Properties|StringBuffer|StringBuilder)\b|\[\]|\w*(Cache|Registry|Pool|Queue|Store|Chain|Buffer|Holder|Table|Index|Memo|Bus)$"
);
re!(
    jvm_scalar,
    r"^(?:final\s+)?(byte|short|int|long|float|double|boolean|char|Byte|Short|Integer|Long|Float|Double|Boolean|Character|String|CharSequence|Logger|Log|Class|Pattern|Duration|Instant|LocalDate|LocalDateTime|UUID|BigDecimal|BigInteger|Charset|Random|Object|Void|Number|AtomicInteger|AtomicLong|AtomicBoolean|Lock|ReentrantLock|Level|TimeUnit|Locale|Clock|SecureRandom|Gson|ObjectMapper)(<.*>)?$"
);
re!(
    jvm_functional,
    r"\b(Runnable|Callable|Supplier|Consumer|BiConsumer|Function|BiFunction|Predicate|BiPredicate|Comparator|Executor)\b"
);
re!(
    jvm_thread_local,
    r"\b(ThreadLocal|InheritableThreadLocal|FastThreadLocal)\b"
);
re!(
    jvm_threadish,
    r"\b(Thread|Timer|ExecutorService|ScheduledExecutorService|ThreadPoolExecutor|ScheduledThreadPoolExecutor|ForkJoinPool|CompletableFuture|Future|ScheduledFuture|CoroutineScope|Job)\b"
);
re!(
    jvm_lockish_name,
    r"(?i)^(lock|mutex|monitor|log|logger|serialversionuid|random|rng|gson|mapper)$"
);
// C#. Types are matched on the unqualified name, with or without type arguments.
re!(
    cs_container,
    r"\b(?:List|LinkedList|HashSet|SortedSet|SortedList|SortedDictionary|Dictionary|Queue|Stack|PriorityQueue|ConcurrentDictionary|ConcurrentBag|ConcurrentQueue|ConcurrentStack|BlockingCollection|Collection|ObservableCollection|KeyedCollection|IList|ICollection|IDictionary|ISet|IProducerConsumerCollection|ConditionalWeakTable|MemoryCache|Hashtable|ArrayList|StringBuilder|Channel)\b|\[\]|\w*(?:Cache|Registry|Pool|Queue|Store|Chain|Buffer|Holder|Table|Index|Memo|Bus)$"
);
re!(
    cs_scalar,
    r"^(?:bool|byte|sbyte|short|ushort|int|uint|long|ulong|nint|nuint|float|double|decimal|char|string|object|Boolean|Byte|Int16|Int32|Int64|UInt16|UInt32|UInt64|Single|Double|Decimal|Char|String|Object|Guid|DateTime|DateTimeOffset|TimeSpan|TimeZoneInfo|Uri|Type|Random|Regex|Stopwatch|CancellationToken|Lock|SemaphoreSlim|Semaphore|Mutex|ReaderWriterLockSlim|ManualResetEvent|ManualResetEventSlim|AutoResetEvent|ILogger|Logger|ILogger<[^>]*>|ActivitySource|Meter|JsonSerializerOptions|Encoding|CultureInfo|Version|Enum|Lazy<[^>]*>)\??$"
);
re!(
    cs_functional,
    r"\b(?:Action|Func|Predicate|Comparison|Converter|EventHandler|Delegate|MulticastDelegate)\b"
);
re!(
    cs_timer,
    r"^(?:(?:System\.)?(?:Threading|Timers)\.)?(?:Timer|PeriodicTimer)$"
);
re!(cs_thread, r"^(?:System\.Threading\.)?Thread$");
re!(cs_thread_local, r"\b(?:ThreadLocal|AsyncLocal)\b");
re!(
    longlived_type_name,
    r"(?:Registry|Cache|Pool|Manager|Service|Server|Store|Bus|Hub|Broker|Scheduler|Engine|Dispatcher|Tracker|Interner|Arena|Supervisor|Controller|Repository|Gateway|Router|Ledger|Runtime|Reactor|Loop|Daemon|Singleton|Global|Shared|Executor|Selector|Allocator|Registrar)s?$"
);
re!(
    dataclass_decorator,
    r"^(?:dataclass|define|frozen|mutable)$"
);
re!(
    non_field_base,
    r"^(?:TypedDict|NamedTuple|Protocol|Enum|IntEnum|StrEnum|Flag|IntFlag|ReprEnum)$"
);

/// Words in the name of a function that say it ends the life of something another way than a
/// normal remove: an error, a refusal, a timeout, a cancel, a stop. Fixed list.
const ENDING_WORDS: &[&str] = &[
    "close",
    "cancel",
    "abort",
    "reject",
    "refuse",
    "deny",
    "fail",
    "error",
    "stop",
    "shutdown",
    "timeout",
    "expire",
    "drop",
    "discard",
    "dispose",
    "release",
    "disconnect",
    "unsubscribe",
    "terminate",
    "finish",
];

/// The lower-case words of a name written in snake_case, camelCase or PascalCase; a run of
/// capitals is one word (`HTTPError` gives `http`, `error`).
pub fn name_words(name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in name.split(|c: char| !c.is_alphanumeric()) {
        let chars: Vec<char> = part.chars().collect();
        let mut word = String::new();
        for (i, c) in chars.iter().enumerate() {
            let boundary = i > 0
                && c.is_uppercase()
                && (chars[i - 1].is_lowercase()
                    || chars[i - 1].is_ascii_digit()
                    || chars.get(i + 1).is_some_and(|n| n.is_lowercase())
                        && chars[i - 1].is_uppercase());
            if boundary && !word.is_empty() {
                out.push(std::mem::take(&mut word));
            }
            word.extend(c.to_lowercase());
        }
        if !word.is_empty() {
            out.push(word);
        }
    }
    out
}

/// True when a word of the name of a function is one of the fixed ending words (`close`,
/// `cancel`, `refuse`, `onError`, `handle_timeout`, ...).
pub fn ending_word(name: &str) -> bool {
    name_words(name)
        .iter()
        .any(|w| ENDING_WORDS.contains(&w.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_split_into_words_in_every_case_style() {
        assert_eq!(name_words("close_all"), ["close", "all"]);
        assert_eq!(name_words("onError"), ["on", "error"]);
        assert_eq!(name_words("HTTPError"), ["http", "error"]);
        assert_eq!(name_words("Refuse"), ["refuse"]);
        assert_eq!(name_words("_drop2"), ["drop2"]);
    }

    #[test]
    fn an_ending_word_is_a_whole_word_of_the_list() {
        for yes in [
            "close",
            "refuse",
            "handleTimeout",
            "on_fail",
            "Cancel",
            "releaseAll",
        ] {
            assert!(ending_word(yes), "{yes}");
        }
        // A word that only contains one, or is not on the list.
        for no in [
            "add",
            "closure",
            "failover_x",
            "enclose",
            "put",
            "__init__",
            "dropbox",
        ] {
            assert!(!ending_word(no), "{no}");
        }
    }
}
