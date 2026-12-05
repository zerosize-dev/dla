//! The type table of `dotnet-gcdump report <file>.gcdump`.
//!
//! ```text
//!       9,878,084  GC Heap bytes
//!          41,224  GC Heap objects
//!
//!    Object Bytes     Count  Type
//!          202,080         1  Entry<System.Int32,Order>[] (Bytes > 100K)  [System.Private.CoreLib.dll]
//!              40     6,260  Order  [toy.dll]
//! ```
//!
//! The first column is the size of one object, so a row's bytes are size times count. A type
//! can have several rows (one per size bucket); they are summed.

use std::collections::BTreeMap;

use crate::model::{Histogram, HistogramRow};

use super::normalize_type_name;

/// Parses a report. `None` when the `Object Bytes  Count  Type` header is missing or the
/// table has no rows. Lines that do not start with two numbers (warnings, blank lines) are
/// skipped.
pub fn parse_gcdump_report(text: &str) -> Option<Histogram> {
    let mut in_table = false;
    let mut by_type: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for line in text.lines() {
        let t = line.trim();
        if !in_table {
            in_table = is_header(t);
            continue;
        }
        let Some((size, rest)) = number(t) else {
            continue;
        };
        let Some((count, name)) = number(rest.trim_start()) else {
            continue;
        };
        let name = normalize_type_name(name);
        if name.is_empty() {
            continue;
        }
        let e = by_type.entry(name).or_default();
        e.0 += count;
        e.1 += size.saturating_mul(count);
    }
    if !in_table || by_type.is_empty() {
        return None;
    }
    let mut rows: Vec<HistogramRow> = by_type
        .into_iter()
        .map(|(name, (count, bytes))| HistogramRow { name, count, bytes })
        .collect();
    rows.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));
    Some(Histogram {
        source: "dotnet-gcdump-types".to_owned(),
        timestamp_ms: None,
        rows,
    })
}

/// True when `text` holds the `Object Bytes  Count  Type` header of a report.
pub fn has_gcdump_header(text: &str) -> bool {
    text.lines().any(|l| is_header(l.trim()))
}

/// True for the table's header line.
fn is_header(line: &str) -> bool {
    let mut w = line.split_whitespace();
    w.next() == Some("Object")
        && w.next() == Some("Bytes")
        && w.next() == Some("Count")
        && w.next() == Some("Type")
}

/// A leading number with thousands commas, and the text after it.
fn number(s: &str) -> Option<(u64, &str)> {
    let end = s
        .find(|c: char| !(c.is_ascii_digit() || c == ','))
        .unwrap_or(s.len());
    if end == 0 {
        return None;
    }
    let digits: String = s[..end].chars().filter(char::is_ascii_digit).collect();
    let rest = &s[end..];
    // A number must end at whitespace: `3abc` is a name, not a count.
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some((digits.parse().ok()?, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPORT: &str = "\
Warning: the target runtime does not support non-lossy (Block) buffering.

      9,878,084  GC Heap bytes
         41,224  GC Heap objects

   Object Bytes     Count  Type
        202,080         1  Entry<System.Int32,Order>[] (Bytes > 100K)  [System.Private.CoreLib.dll]
          4,752         1  Entry<System.Int32,Order>[] (Bytes > 1K)  [System.Private.CoreLib.dll]
          1,048     6,160  System.Byte[] (Bytes > 1K)  [System.Private.CoreLib.dll]
             40     6,260  Order  [toy.dll]
             24     6,160  Subscriber  [toy.dll]
";

    #[test]
    fn rows_are_size_times_count_and_buckets_merge() {
        let h = parse_gcdump_report(REPORT).unwrap();
        let get = |n: &str| h.rows.iter().find(|r| r.name == n).unwrap();
        assert_eq!(get("Order").count, 6260);
        assert_eq!(get("Order").bytes, 40 * 6260);
        assert_eq!(get("System.Byte[]").bytes, 1048 * 6160);
        let e = get("Entry<System.Int32,Order>[]");
        assert_eq!((e.count, e.bytes), (2, 202_080 + 4_752));
        assert_eq!(h.rows[0].name, "System.Byte[]");
    }

    #[test]
    fn no_header_or_no_rows_is_none() {
        assert!(parse_gcdump_report("hello\n1 2 x\n").is_none());
        assert!(parse_gcdump_report("   Object Bytes     Count  Type\n").is_none());
    }
}
