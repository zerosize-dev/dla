//! Which evidence records show a holder, and which interventions removed growth.
//!
//! [`names_holder`] decides whether a retention-class record names the holder of a
//! finding. It is stricter than the evidence class: `histogram-diff` is retention class
//! (it lists types that grow) and never names a holder. `dla ledger strong` and
//! `dla ledger label` use it as the tie of a retention record to a finding.
//!
//! Layouts read (the `result` of each producer):
//!
//! * `dla-hprof` `retention-path`: `holders[].key` and `via[].key`
//!   (`static:<Class>.<field>`, `field:<Decl>.<field>`, `thread-local:<Class>.<field>`).
//! * `dla-v8-snapshot` `retention-path`: `holders[].key` (`static:<module>.<name>`,
//!   `closure:<module>.<var>`, `field:<module>.<Class>.<field>`).
//! * `valgrind-vgdb` `retention-path`: `alloc` (`function (file:line)`), `root` and `path[]`.
//! * `dla-py-retain` `retention-path`: `holders[].key` (`static:<module>.<name>`,
//!   `stack:<function>@<file:line>`, or the site for a holder in native code) and
//!   `holders[].sites[].site`, the lines whose objects the holder keeps.
//! * `alloc-stack`: `top[].root` (the root holder of a sampled path, JFR OldObjectSample).
//!
//! The layout decides, never the tool name, so a record of a new tool with one of these
//! layouts is read the same way.

use serde_json::Value;

use crate::{
    attribution::{canonical, is_shorter_form, owners_match},
    evidence::{Authority, EvidenceKind, EvidenceRecord},
    finding::{Finding, Holder},
    ids::FindingId,
    trend::GrowthSummary,
    verify::SITE_TOLERANCE,
};

/// The canonical owner (`pkg.Class.field`) a holder key names, or `None` for a key that
/// names no field (`thread:main`, `jni-global:...`).
fn key_owner(key: &str) -> Option<String> {
    let k = key.trim();
    // `field:<Decl>.<f>` is an instance field; `thread-local:<Class>.<f>` is the static
    // field whose `ThreadLocal` the values hang from (dla-hprof writes it for the values
    // held by live threads). Both name the field, as `static:` does. `closure:<module>.<var>`
    // (dla-v8-snapshot) names the context variable a closure captured, written with the
    // owner the backend gives that variable. `registry:`, `instance:` and `thread:` keys
    // name no variable or field.
    let k = k
        .strip_prefix("field:")
        .or_else(|| k.strip_prefix("thread-local:"))
        .or_else(|| k.strip_prefix("closure:"))
        .unwrap_or(k);
    canonical(k)
}

/// The canonical owner a passing `holder:<key>` or `probe:<owner>` growth column measures;
/// `None` for another column and for a key that names no variable or field. `columns` are
/// the columns of the same record: a `.count` (holder), `.size`, `.bytes`, `.classes`, `.instances`, `.max` or `.reachable` (probe;
/// `.classes` is the classes a probed JVM class loader defined) suffix
/// is a measure suffix only when the record also has the column without it; otherwise the
/// name is read as it is (a holder named `count` is the holder `count`).
pub fn column_owner(column: &str, columns: &[&str]) -> Option<String> {
    let (prefix, suffixes): (&str, &[&str]) = if column.starts_with("holder:") {
        ("holder:", &[".count"])
    } else if column.starts_with("probe:") {
        (
            "probe:",
            &[
                ".size",
                ".bytes",
                ".classes",
                ".instances",
                ".max",
                ".reachable",
            ],
        )
    } else {
        return None;
    };
    let n = &column[prefix.len()..];
    for suf in suffixes {
        if let Some(base) = n.strip_suffix(suf)
            && !base.is_empty()
            && columns.iter().any(|c| *c == format!("{prefix}{base}"))
        {
            return key_owner(base);
        }
    }
    key_owner(n)
}

/// The canonical owners of the holders a growth-series or retention-path record names:
/// the keys of `holders` and `via` entries and the `holder:`/`probe:` columns of `passed`.
/// Empty for every other kind and for a record read from source text. `dla ledger add` and
/// `dla ledger annotate` use it to say which owner form ties.
pub fn record_holder_owners(record: &EvidenceRecord) -> Vec<String> {
    if record.authority == Authority::Static
        || !matches!(
            record.kind,
            EvidenceKind::RetentionPath | EvidenceKind::GrowthSeries
        )
    {
        return Vec::new();
    }
    let r = &record.result;
    let from_keys = ["holders", "via"]
        .iter()
        .flat_map(|l| list_keys(r, l))
        .filter_map(|e| e.get("key").and_then(Value::as_str))
        .filter_map(key_owner);
    // Every column of the record, to tell a measure suffix from a name that ends like one.
    let columns: Vec<&str> = r
        .as_object()
        .into_iter()
        .flat_map(|o| o.values())
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|c| c.get("column").and_then(Value::as_str))
        .collect();
    let from_columns = list_keys(r, "passed")
        .filter_map(|c| c.get("column").and_then(Value::as_str))
        .filter_map(|c| column_owner(c, &columns));
    let mut out: Vec<String> = Vec::new();
    for o in from_keys.chain(from_columns) {
        if !out.contains(&o) {
            out.push(o);
        }
    }
    out
}

/// How an owner relates to the holders a record names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerNaming {
    /// A holder's owner equals the owner (after canonical form).
    Exact,
    /// The owner is a shorter form of exactly one named holder's owner.
    Short,
    /// The owner is a shorter form of several named holders' owners; it ties none.
    Ambiguous(Vec<String>),
    /// No named holder has this owner or a longer form of it (an invented longer form
    /// included).
    None,
}

/// Compares `owner` with [`record_holder_owners`] of `record`: exact canonical equality, or a
/// shorter form of exactly one holder's owner. A longer owner than any holder's, and a short
/// form of several holders, name none.
pub fn owner_naming(record: &EvidenceRecord, owner: &str) -> OwnerNaming {
    let Some(want) = canonical(owner) else {
        return OwnerNaming::None;
    };
    let owners = record_holder_owners(record);
    if owners.contains(&want) {
        return OwnerNaming::Exact;
    }
    let longer: Vec<String> = owners
        .into_iter()
        .filter(|o| is_shorter_form(o, &want))
        .collect();
    match longer.len() {
        0 => OwnerNaming::None,
        1 => OwnerNaming::Short,
        _ => OwnerNaming::Ambiguous(longer),
    }
}

/// True when [`owner_naming`] ties `owner` to a holder of `record`: exact, or a shorter form
/// of exactly one holder.
pub fn record_names_owner(record: &EvidenceRecord, owner: &str) -> bool {
    matches!(
        owner_naming(record, owner),
        OwnerNaming::Exact | OwnerNaming::Short
    )
}

fn strings<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a str> {
    v.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

/// The `key` of each object in `result[list]`.
fn list_keys<'a>(result: &'a Value, list: &str) -> impl Iterator<Item = &'a Value> {
    result
        .get(list)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The `file:line` sites a `holders` entry of a retention record holds (`sites[].site`): the
/// lines whose live objects the holder keeps alive. Only the Python holder chains
/// (`py-retain`) write them.
pub fn entry_sites(entry: &Value) -> Vec<&str> {
    entry
        .get("sites")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|s| s.get("site").and_then(Value::as_str))
        .map(str::trim)
        .collect()
}

/// The `holders` entries of a retention record that hold `site`. Empty for a record of
/// authority `static`, for another kind and for a record whose entries list no sites.
pub fn entries_holding<'a>(record: &'a EvidenceRecord, site: &str) -> Vec<&'a Value> {
    if record.authority == Authority::Static || record.kind != EvidenceKind::RetentionPath {
        return Vec::new();
    }
    let site = site.trim();
    list_keys(&record.result, "holders")
        .filter(|e| entry_sites(e).contains(&site))
        .collect()
}

/// The types of the objects a `holders` entry keeps (`types`, the type of each kept object and of
/// each step that repeats): the `py.type:<T>.count` columns it accounts for.
pub fn entry_types(entry: &Value) -> Vec<&str> {
    entry
        .get("types")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// The `holders` entries of a retention record that list the type `ty` among the objects they
/// keep. Empty for a record of authority `static` and for another kind.
pub fn entries_with_type<'a>(record: &'a EvidenceRecord, ty: &str) -> Vec<&'a Value> {
    if record.authority == Authority::Static || record.kind != EvidenceKind::RetentionPath {
        return Vec::new();
    }
    list_keys(&record.result, "holders")
        .filter(|e| entry_types(e).contains(&ty))
        .collect()
}

/// The `holders` entries of a retention record that are the holder of `owner` and list lines
/// (`sites`): the Python holder chains. Empty for a record of authority `static` and for another
/// kind.
pub fn entries_owned_by<'a>(record: &'a EvidenceRecord, owner: &str) -> Vec<&'a Value> {
    if record.authority == Authority::Static || record.kind != EvidenceKind::RetentionPath {
        return Vec::new();
    }
    list_keys(&record.result, "holders")
        .filter(|e| !entry_sites(e).is_empty() && entry_names_owner(e, owner))
        .collect()
}

/// True when the `holders` entry `entry` is the holder of `owner` (its key names the owner,
/// exactly or as a shorter form).
pub fn entry_is_owner(entry: &Value, owner: &str) -> bool {
    entry_names_owner(entry, owner)
}

fn entry_names_owner(entry: &Value, owner: &str) -> bool {
    entry
        .get("key")
        .and_then(Value::as_str)
        .and_then(key_owner)
        .is_some_and(|k| owners_match(&k, owner))
}

/// True when `needle` occurs in `hay` between non-identifier characters.
fn contains_word(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut from = 0;
    while let Some(i) = hay[from..].find(needle) {
        let start = from + i;
        let end = start + needle.len();
        let before = hay[..start].chars().next_back();
        let after = hay[end..].chars().next();
        if !before.is_some_and(ident) && !after.is_some_and(ident) {
            return true;
        }
        from = end;
    }
    false
}

/// The last dotted component of an owner (`frame_table` of `decoder.frame_table`).
fn owner_tail(owner: &str) -> &str {
    owner.rsplit(['.', ':', '/']).next().unwrap_or(owner)
}

fn norm_path(p: &str) -> String {
    p.replace('\\', "/")
}

/// True when two source paths name one file: equal, or one is a trailing run of path
/// components of the other (valgrind reports a basename, the finding a project path).
fn same_file(a: &str, b: &str) -> bool {
    let (a, b) = (norm_path(a), norm_path(b));
    a == b
        || a.strip_suffix(&b).is_some_and(|r| r.ends_with('/'))
        || b.strip_suffix(&a).is_some_and(|r| r.ends_with('/'))
}

fn split_site(site: &str) -> Option<(&str, u32)> {
    let (file, line) = site.rsplit_once(':')?;
    Some((file, line.parse().ok()?))
}

/// The `file:line` in `function (file:line)`.
fn alloc_site(alloc: &str) -> Option<(String, u32)> {
    let inner = alloc.rsplit_once('(')?.1.strip_suffix(')')?;
    let (file, line) = split_site(inner)?;
    Some((file.to_owned(), line))
}

fn vgdb_names(result: &Value, finding: &Finding) -> bool {
    if let (Some(alloc), Some(site)) = (
        result.get("alloc").and_then(Value::as_str),
        finding.site.as_deref(),
    ) && let (Some((af, al)), Some((sf, sl))) = (alloc_site(alloc), split_site(site))
        && same_file(&af, sf)
        && al.abs_diff(sl) <= SITE_TOLERANCE
    {
        return true;
    }
    let Some(owner) = finding.owner.as_deref() else {
        return false;
    };
    let tail = owner_tail(owner);
    if tail.len() < 3 {
        return false;
    }
    result
        .get("root")
        .and_then(Value::as_str)
        .into_iter()
        .chain(strings(result, "path"))
        .any(|s| contains_word(s, tail))
}

/// True when `record` shows a holder of `finding`: a retention record whose holder key
/// (or via key, or sampled root) is the finding's owner, or whose allocation site is the
/// finding's site. False for every other kind, for a record read from source text
/// (authority `static`) and for `histogram-diff`.
pub fn names_holder(record: &EvidenceRecord, finding: &Finding) -> bool {
    if record.authority == Authority::Static {
        return false;
    }
    let r = &record.result;
    match record.kind {
        EvidenceKind::RetentionPath => {
            if let Some(owner) = finding.owner.as_deref()
                && ["holders", "via"]
                    .iter()
                    .any(|l| list_keys(r, l).any(|e| entry_names_owner(e, owner)))
            {
                return true;
            }
            // A holder that keeps the objects of a line (the Python holder chains) is the
            // holder of a finding at that line.
            if finding
                .site
                .as_deref()
                .is_some_and(|s| !entries_holding(record, s).is_empty())
            {
                return true;
            }
            vgdb_names(r, finding)
        }
        EvidenceKind::AllocStack => finding.owner.as_deref().is_some_and(|owner| {
            list_keys(r, "top").any(|row| {
                row.get("root")
                    .and_then(Value::as_str)
                    .and_then(key_owner)
                    .is_some_and(|k| owners_match(&k, owner))
            })
        }),
        _ => false,
    }
}

/// The holder kind a retention record states for the holder it names, when it states one
/// (a `holder_kind` member of the matching `holders` or `via` entry). `dla-hprof` and
/// `dla-v8-snapshot` write it on every holder entry, the same value their growth columns
/// carry; a record of another tool states none and gives `None`. A record that states
/// one must agree with the finding's holder before the finding becomes strong.
pub fn named_holder_kind(record: &EvidenceRecord, finding: &Finding) -> Option<Holder> {
    let owner = finding.owner.as_deref()?;
    ["holders", "via"].iter().find_map(|l| {
        list_keys(&record.result, l)
            .filter(|e| entry_names_owner(e, owner))
            .find_map(|e| e.get("holder_kind")?.as_str()?.parse().ok())
    })
}

/// What an `intervention` record says, read leniently.
#[derive(Debug, Clone, PartialEq)]
pub struct InterventionResult {
    /// The finding the edit tested.
    pub finding: Option<String>,
    /// `growth-removed`, `growth-remains`, `inconclusive` or `invalid`.
    pub effect: Option<String>,
    /// Names of guards that are false.
    pub failed_guards: Vec<String>,
    /// Number of guards present.
    pub guards: usize,
    /// The control trend evidence was written by (`T3`).
    pub control_trend: Option<String>,
    /// The control column.
    pub control_column: Option<String>,
}

impl InterventionResult {
    /// Reads an `intervention` record's `result`; `None` for another kind.
    pub fn of(record: &EvidenceRecord) -> Option<Self> {
        if record.kind != EvidenceKind::Intervention {
            return None;
        }
        let r = &record.result;
        let text = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_owned);
        let guards = r.get("guards").and_then(Value::as_object);
        Some(Self {
            finding: text(r.get("finding")),
            effect: text(r.get("effect")),
            failed_guards: guards
                .into_iter()
                .flatten()
                .filter(|(_, v)| v.as_bool() == Some(false))
                .map(|(k, _)| k.clone())
                .collect(),
            guards: guards.map_or(0, |g| g.len()),
            control_trend: text(r.pointer("/control/trend")),
            control_column: text(r.pointer("/control/column")),
        })
    }

    /// Why this record cannot stand as evidence that the edit removed the growth of
    /// `finding`; `None` when it can. A guard that is `null` is ignored.
    pub fn why_not_removal_of(&self, finding: &FindingId) -> Option<String> {
        if self.finding.as_deref() != Some(finding.to_string().as_str()) {
            return Some(format!(
                "it tested {}, not {finding}",
                self.finding.as_deref().unwrap_or("no finding")
            ));
        }
        match self.effect.as_deref() {
            Some("growth-removed") => {}
            Some("growth-remains") => {
                return Some(
                    "the stub did not remove the growth: another writer, or this site is not the cause (annotate the missing writer and intervene again)"
                        .to_owned(),
                );
            }
            Some(other) => return Some(format!("its effect is {other}, not growth-removed")),
            None => return Some("it has no effect".to_owned()),
        }
        if self.guards == 0 {
            return Some("it records no guards".to_owned());
        }
        if !self.failed_guards.is_empty() {
            return Some(format!("guard(s) false: {}", self.failed_guards.join(", ")));
        }
        None
    }
}

/// Among `cited` records (the evidence a finding cites), the passing growth record whose
/// trend is `trend` and which has a passing column named `column` tied to `finding`.
pub fn control_record<'a>(
    cited: impl IntoIterator<Item = &'a EvidenceRecord>,
    finding: &Finding,
    trend: &str,
    column: &str,
) -> Option<&'a EvidenceRecord> {
    cited.into_iter().find(|e| {
        crate::machine::is_passing_growth(e)
            && GrowthSummary::from_result(&e.result).is_some_and(|s| {
                s.trend.as_deref() == Some(trend)
                    && s.passed.iter().any(|c| {
                        c.column == column
                            && c.tied_to_owner(
                                &finding.id,
                                finding.site.as_deref(),
                                finding.owner.as_deref(),
                            )
                    })
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        evidence::{EvidenceCoverage, Source, Tool},
        finding::Origin,
        ids::EvidenceId,
    };
    use serde_json::json;

    fn rec(kind: EvidenceKind, authority: Authority, tool: &str, result: Value) -> EvidenceRecord {
        EvidenceRecord {
            evidence_id: EvidenceId::new(1),
            source: Source::Repo {
                commit: "c".into(),
                path: None,
            },
            tool: Tool {
                name: tool.into(),
                version: "1".into(),
            },
            authority,
            kind,
            result,
            raw: None,
            coverage: EvidenceCoverage::default(),
            limitations: vec![],
            unknowns: vec![],
        }
    }

    fn finding(owner: Option<&str>, site: Option<&str>) -> Finding {
        let mut f = Finding::candidate(
            FindingId::new(1),
            Origin::parse("growth-series").unwrap(),
            vec![EvidenceId::new(1)],
        );
        f.owner = owner.map(str::to_owned);
        f.site = site.map(str::to_owned);
        f
    }

    #[test]
    fn hprof_holders_and_via_name_the_owner() {
        let r = rec(
            EvidenceKind::RetentionPath,
            Authority::Dump,
            "dla-hprof",
            json!({"file": "a.hprof", "holders": [
                {"key": "thread:main", "retained": 9, "dominated": 1},
                {"key": "static:shop.codec.Audit.trail", "retained": 5, "dominated": 2}],
                "via": [{"key": "field:shop.cache.Registry.entries", "retained": 3}]}),
        );
        assert!(names_holder(&r, &finding(Some("Audit.trail"), None)));
        assert!(names_holder(
            &r,
            &finding(Some("shop.codec.Audit.trail"), None)
        ));
        assert!(names_holder(&r, &finding(Some("Registry.entries"), None)));
        assert!(!names_holder(&r, &finding(Some("Other.trail"), None)));
        assert!(!names_holder(&r, &finding(None, Some("src/A.java:4"))));
    }

    #[test]
    fn a_dla_clrmd_summary_is_read_by_its_layout() {
        // The layout decides, never the tool name: a ClrMD record with the same members
        // as an HPROF one is read the same way. Keys follow the CLR: `Ns.Type.field`,
        // nested types joined with `.`, a type without a namespace is the bare name.
        let r = rec(
            EvidenceKind::RetentionPath,
            Authority::Dump,
            "dla-clrmd",
            json!({"file": "dotnet-3.heap.json", "holders": [
                {"key": "static:Shop.OrderCache.ById", "retained": 9, "dominated": 4,
                 "holder_kind": "static/global"},
                {"key": "static:Holder.Items", "retained": 8, "dominated": 3},
                {"key": "thread-local:Shop.Ctx.Current", "retained": 2},
                {"key": "instance:StrongHandle>System.Object[]", "retained": 1}]}),
        );
        assert!(names_holder(
            &r,
            &finding(Some("Shop.OrderCache.ById"), None)
        ));
        assert!(names_holder(&r, &finding(Some("OrderCache.ById"), None)));
        assert!(names_holder(&r, &finding(Some("Holder.Items"), None)));
        assert!(names_holder(&r, &finding(Some("Shop.Ctx.Current"), None)));
        assert!(!names_holder(&r, &finding(Some("Shop.Other.ById"), None)));
        assert!(!names_holder(&r, &finding(Some("System.Object"), None)));
        assert_eq!(
            named_holder_kind(&r, &finding(Some("Shop.OrderCache.ById"), None)),
            Some(Holder::StaticGlobal)
        );
    }

    #[test]
    fn a_python_holder_names_the_finding_at_a_line_it_keeps_and_the_one_that_owns_it() {
        let r = rec(
            EvidenceKind::RetentionPath,
            Authority::Live,
            "dla-py-retain",
            json!({"holders": [
                {"key": "static:shop.registry._deferred", "holder_kind": "static/global",
                 "sites": [{"site": "shop/a.py:13"}, {"site": "shop/a.py:15"}]},
                {"key": "shop/font.py:580", "holder_kind": "native-handle/global-ref",
                 "sites": [{"site": "shop/font.py:580"}]}]}),
        );
        // By owner, and by a line the holder keeps.
        assert!(names_holder(
            &r,
            &finding(Some("shop.registry._deferred"), Some("shop/a.py:90"))
        ));
        assert!(names_holder(&r, &finding(None, Some("shop/a.py:15"))));
        assert!(names_holder(&r, &finding(None, Some(" shop/font.py:580 "))));
        // Not by a line that no holder keeps, nor by a record read from source text.
        assert!(!names_holder(&r, &finding(None, Some("shop/a.py:14"))));
        assert!(!names_holder(
            &r,
            &finding(Some("shop.other._x"), Some("shop/a.py:1"))
        ));
        let s = rec(
            EvidenceKind::RetentionPath,
            Authority::Static,
            "dla-py-retain",
            json!({"holders": [{"key": "x.y", "sites": [{"site": "a.py:1"}]}]}),
        );
        assert!(!names_holder(&s, &finding(None, Some("a.py:1"))));
        // The entries a line is held by.
        assert_eq!(entries_holding(&r, "shop/a.py:13").len(), 1);
        assert!(entries_holding(&r, "shop/a.py:14").is_empty());
        assert!(entries_holding(&s, "a.py:1").is_empty());
    }

    #[test]
    fn a_thread_local_holder_key_names_its_static_field() {
        let r = rec(
            EvidenceKind::RetentionPath,
            Authority::Dump,
            "dla-hprof",
            json!({"holders": [
                {"key": "thread-local:billing.RenderContext.SEGMENTS", "holder_kind": "thread-local"},
                {"key": "thread:pool-1-thread-3"}]}),
        );
        assert!(names_holder(
            &r,
            &finding(Some("billing.RenderContext.SEGMENTS"), None)
        ));
        assert!(names_holder(
            &r,
            &finding(Some("RenderContext.SEGMENTS"), None)
        ));
        assert!(!names_holder(
            &r,
            &finding(Some("billing.RenderContext.OTHER"), None)
        ));
        // A thread holder names no field.
        let t = rec(
            EvidenceKind::RetentionPath,
            Authority::Dump,
            "dla-hprof",
            json!({"holders": [{"key": "thread:RenderContext.SEGMENTS"}]}),
        );
        assert!(!names_holder(
            &t,
            &finding(Some("billing.RenderContext.SEGMENTS"), None)
        ));
        assert_eq!(
            named_holder_kind(&r, &finding(Some("RenderContext.SEGMENTS"), None)),
            Some(Holder::ThreadLocal)
        );
    }

    #[test]
    fn a_same_named_holder_of_another_package_is_not_the_owner() {
        let r = rec(
            EvidenceKind::RetentionPath,
            Authority::Dump,
            "dla-hprof",
            json!({"holders": [{"key": "static:shop.codec.Audit.trail"}]}),
        );
        // Both are canonical dotted names; a bare field name names nothing.
        assert!(!names_holder(&r, &finding(Some("trail"), None)));
    }

    #[test]
    fn v8_snapshot_holders_name_the_owner() {
        let r = rec(
            EvidenceKind::RetentionPath,
            Authority::Dump,
            "dla-v8-snapshot",
            json!({"file": "a.heapsnapshot", "holders": [
                {"key": "static:src.scheduler.shared", "retained": 7, "dominated": 4}]}),
        );
        assert!(names_holder(&r, &finding(Some("scheduler.shared"), None)));
        assert!(!names_holder(&r, &finding(Some("scheduler.other"), None)));
    }

    #[test]
    fn a_closure_key_names_the_captured_variable() {
        let r = rec(
            EvidenceKind::RetentionPath,
            Authority::Dump,
            "dla-v8-snapshot",
            json!({"file": "a.heapsnapshot", "holders": [
                {"key": "closure:src.board.previous", "holder_kind": "closure/continuation"},
                {"key": "registry:events:src.board.Board.listeners"},
                {"key": "instance:root>src.board.Board"}]}),
        );
        assert!(names_holder(&r, &finding(Some("src.board.previous"), None)));
        assert!(names_holder(&r, &finding(Some("board.previous"), None)));
        assert_eq!(
            named_holder_kind(&r, &finding(Some("src.board.previous"), None)),
            Some(Holder::ClosureContinuation)
        );
        // Another variable of the same module, and keys that name no variable, tie nothing.
        assert!(!names_holder(&r, &finding(Some("src.board.other"), None)));
        assert!(!names_holder(
            &r,
            &finding(Some("src.board.Board.listeners"), None)
        ));
        assert!(!names_holder(&r, &finding(Some("src.board.Board"), None)));
    }

    #[test]
    fn a_measure_suffix_is_stripped_only_when_the_record_has_the_bare_column() {
        let owners = |cols: &[&str]| {
            let passed: Vec<Value> = cols.iter().map(|c| json!({"column": c})).collect();
            let r = rec(
                EvidenceKind::GrowthSeries,
                Authority::Dump,
                "dla-hprof",
                json!({"passed": passed}),
            );
            let mut o = record_holder_owners(&r);
            o.sort();
            o
        };
        // A holder named `count` of class `app.Cache`: no bare `holder:field:app.Cache` column.
        assert_eq!(
            owners(&["holder:field:app.Cache.count"]),
            ["app.Cache.count"]
        );
        // The measure column of a holder that also has its own column.
        assert_eq!(
            owners(&[
                "holder:field:app.Cache.map",
                "holder:field:app.Cache.map.count"
            ]),
            ["app.Cache.map"]
        );
        // Probe suffixes follow the same rule.
        assert_eq!(owners(&["probe:app.Cache.size"]), ["app.Cache.size"]);
        assert_eq!(
            owners(&["probe:app.Cache", "probe:app.Cache.size"]),
            ["app.Cache"]
        );
        assert_eq!(
            owners(&["probe:app.Rules.LOADER", "probe:app.Rules.LOADER.classes"]),
            ["app.Rules.LOADER"]
        );
        // The siblings of a Python instance probe are measures of the same owner.
        assert_eq!(
            owners(&[
                "probe:pkg.Reg._items",
                "probe:pkg.Reg._items.instances",
                "probe:pkg.Reg._items.max",
                "probe:pkg.Reg._items.reachable"
            ]),
            ["pkg.Reg._items"]
        );
    }

    #[test]
    fn vgdb_names_the_holder_by_allocation_site_or_root() {
        let r = rec(
            EvidenceKind::RetentionPath,
            Authority::Live,
            "valgrind-vgdb",
            json!({"point": "p3", "root": "static frame_table", "complete": true, "walked": 3,
                "path": ["static frame_table", "block 0x1"],
                "alloc": "decode_frame (decoder.c:41)"}),
        );
        assert!(names_holder(&r, &finding(None, Some("src/decoder.c:42"))));
        assert!(names_holder(&r, &finding(None, Some("decoder.c:44"))));
        assert!(!names_holder(&r, &finding(None, Some("src/decoder.c:50"))));
        assert!(!names_holder(&r, &finding(None, Some("src/other.c:41"))));
        assert!(names_holder(
            &r,
            &finding(Some("decoder.frame_table"), Some("src/x.c:1"))
        ));
        assert!(!names_holder(&r, &finding(Some("decoder.frames"), None)));
    }

    #[test]
    fn alloc_stack_names_a_holder_by_its_root_only() {
        let with_root = rec(
            EvidenceKind::AllocStack,
            Authority::Live,
            "jfr",
            json!({"mode": "diff", "top": [{"at": "A.put", "site": "src/A.java:9", "root": "static:shop.Cache.entries"}]}),
        );
        assert!(names_holder(
            &with_root,
            &finding(Some("shop.Cache.entries"), None)
        ));
        assert!(!names_holder(
            &with_root,
            &finding(Some("shop.Other.entries"), None)
        ));
        let bare = rec(
            EvidenceKind::AllocStack,
            Authority::Live,
            "jfr",
            json!({"mode": "diff", "top": [{"at": "A.put", "site": "src/A.java:9"}]}),
        );
        assert!(!names_holder(
            &bare,
            &finding(Some("shop.Cache.entries"), Some("src/A.java:9"))
        ));
        // A bare stack at the finding's line is not retention: it names no holder, for a finding
        // with an owner or without one, whatever the tool.
        assert!(!names_holder(&bare, &finding(None, Some(" src/A.java:9 "))));
        let py = rec(
            EvidenceKind::AllocStack,
            Authority::Live,
            "py-tracemalloc",
            json!({"mode": "single", "top": [{"at": "a", "site": "a.py:9"}]}),
        );
        assert!(!names_holder(&py, &finding(Some("m.g"), Some("a.py:9"))));
        assert!(!names_holder(&py, &finding(None, Some("a.py:9"))));
    }

    #[test]
    fn a_histogram_never_names_a_holder_and_nor_does_static_text() {
        let h = rec(
            EvidenceKind::HistogramDiff,
            Authority::Dump,
            "dla-hprof-histogram",
            json!({"holders": [{"key": "static:shop.codec.Audit.trail"}]}),
        );
        assert!(!names_holder(&h, &finding(Some("Audit.trail"), None)));
        let s = rec(
            EvidenceKind::RetentionPath,
            Authority::Static,
            "x",
            json!({"holders": [{"key": "static:shop.codec.Audit.trail"}]}),
        );
        assert!(!names_holder(&s, &finding(Some("Audit.trail"), None)));
    }

    #[test]
    fn a_stated_holder_kind_is_read_from_the_matching_entry() {
        let r = rec(
            EvidenceKind::RetentionPath,
            Authority::Dump,
            "dla-hprof",
            json!({"holders": [
                {"key": "static:a.B.c", "holder_kind": "registration-table"},
                {"key": "static:shop.codec.Audit.trail", "holder_kind": "static/global"}]}),
        );
        assert_eq!(
            named_holder_kind(&r, &finding(Some("Audit.trail"), None)),
            Some(Holder::StaticGlobal)
        );
        let none = rec(
            EvidenceKind::RetentionPath,
            Authority::Dump,
            "dla-hprof",
            json!({"holders": [{"key": "static:shop.codec.Audit.trail"}]}),
        );
        assert_eq!(
            named_holder_kind(&none, &finding(Some("Audit.trail"), None)),
            None
        );
    }

    #[test]
    fn intervention_results_are_read_with_their_guards() {
        let ok = rec(
            EvidenceKind::Intervention,
            Authority::Test,
            "dla-intervene",
            json!({"finding": "F1", "effect": "growth-removed",
                "guards": {"build_ok": true, "run_ok": true, "exercised": null},
                "control": {"trend": "T3", "column": "probe:A.b"}}),
        );
        let r = InterventionResult::of(&ok).unwrap();
        assert_eq!(r.why_not_removal_of(&FindingId::new(1)), None);
        assert!(r.why_not_removal_of(&FindingId::new(2)).is_some());
        let bad = rec(
            EvidenceKind::Intervention,
            Authority::Test,
            "dla-intervene",
            json!({"finding": "F1", "effect": "growth-removed", "guards": {"build_ok": false}}),
        );
        let why = InterventionResult::of(&bad)
            .unwrap()
            .why_not_removal_of(&FindingId::new(1))
            .unwrap();
        assert!(why.contains("build_ok"));
        let remains = rec(
            EvidenceKind::Intervention,
            Authority::Test,
            "dla-intervene",
            json!({"finding": "F1", "effect": "growth-remains", "guards": {"build_ok": true}}),
        );
        assert!(
            InterventionResult::of(&remains)
                .unwrap()
                .why_not_removal_of(&FindingId::new(1))
                .unwrap()
                .contains("did not remove")
        );
    }
}
