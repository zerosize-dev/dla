//! One spelling for CLR type names.
//!
//! The tools write the same type in different ways: `dotnet-gcdump` prints
//! `Dictionary<System.String,Order> [mod.dll]`, SOS prints `Dictionary<System.String, Order>`,
//! reflection prints `Outer+Inner` and `List`1`. [`normalize_type_name`] maps all of them to
//! `Outer.Inner`, `List` and `Dictionary<System.String,Order>`.

/// The spelling DLA compares: nested types joined with `.`, generic arity dropped, generic
/// arguments joined with `,` and no space, a trailing `[module.dll]` and a trailing
/// `(Bytes > 1K)` size bucket removed. Array brackets are kept.
pub fn normalize_type_name(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(at) = module_suffix_at(s) {
        s = s[..at].trim_end();
    }
    if let Some(at) = s.find(" (Bytes >") {
        s = s[..at].trim_end();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '+' | '/' => out.push('.'),
            '`' => {
                while chars.peek().is_some_and(char::is_ascii_digit) {
                    chars.next();
                }
            }
            ' ' if out.ends_with(',') => {}
            c => out.push(c),
        }
    }
    out
}

/// Where a trailing ` [module.dll]` starts: after whitespace, a bracket group with no
/// bracket or comma inside (so `String[,]` and `Byte[]` are not modules).
fn module_suffix_at(s: &str) -> Option<usize> {
    let t = s.trim_end();
    if !t.ends_with(']') {
        return None;
    }
    let open = t.rfind('[')?;
    let inner = &t[open + 1..t.len() - 1];
    let spaced = t[..open].ends_with(char::is_whitespace);
    (spaced && !inner.is_empty() && !inner.contains([',', '[', ']'])).then_some(open)
}

#[cfg(test)]
mod tests {
    use super::normalize_type_name as n;

    #[test]
    fn nested_types_and_arity() {
        assert_eq!(n("Outer+Inner"), "Outer.Inner");
        assert_eq!(
            n("System.Collections.Generic.List`1"),
            "System.Collections.Generic.List"
        );
        assert_eq!(
            n("System.Collections.Generic.Dictionary`2+Entry[]"),
            "System.Collections.Generic.Dictionary.Entry[]"
        );
    }

    #[test]
    fn gcdump_and_sos_spellings_agree() {
        let gc = n(
            "System.Collections.Generic.Dictionary<System.String,Order>  [System.Private.CoreLib.dll]",
        );
        let sos = n("System.Collections.Generic.Dictionary<System.String, Order>");
        assert_eq!(gc, sos);
        assert_eq!(
            gc,
            "System.Collections.Generic.Dictionary<System.String,Order>"
        );
        let nested = n("Entry<System.Int32, Shop.Order+Line>[]");
        assert_eq!(nested, "Entry<System.Int32,Shop.Order.Line>[]");
    }

    #[test]
    fn arrays_keep_brackets_and_buckets_go() {
        assert_eq!(
            n("System.Byte[] (Bytes > 1K)  [System.Private.CoreLib.dll]"),
            "System.Byte[]"
        );
        assert_eq!(n("System.String[,]"), "System.String[,]");
        assert_eq!(n("Order[]"), "Order[]");
        assert_eq!(n("  Tick  [toy.dll]"), "Tick");
        assert_eq!(n("System.Object"), "System.Object");
    }
}
