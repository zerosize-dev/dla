//! The lines above a line of a function that decide whether the line runs.
//!
//! A plain rule over the text of formatted code, the same in every language: walking up from the
//! line to the start of its function, keep (a) each line with smaller indentation than what has
//! been kept so far that opens a condition or a loop, and (b) each `if` at the same or smaller
//! indentation whose block leaves early before the line. Nearest first, at most [`MAX_GUARDS`]
//! lines.

use std::{fs, path::Path};

use crate::parse::{Lang, parse, tree_sitter::Point};

/// The most guard lines given.
pub const MAX_GUARDS: usize = 6;
/// Characters kept of a line of source.
pub const CUT: usize = 140;
/// Lines walked up at most when the start of the function is not known.
const WALK: usize = 400;

/// Words that open a condition or a loop.
const OPENERS: &[&str] = &[
    "if", "else", "match", "switch", "case", "while", "for", "loop", "when", "try", "catch",
    "except", "select",
];
/// Words that leave a block early.
const LEAVES: &[&str] = &[
    "return",
    "break",
    "continue",
    "throw",
    "raise",
    "panic",
    "panic!",
    "unreachable!",
];
/// Words that start a function.
const FUNCTION_WORDS: &[&str] = &["fn", "func", "function", "def", "fun"];

/// Node kinds that are a function or method.
const FUNCTIONS: &[&str] = &[
    "function_declaration",
    "method_declaration",
    "function_definition",
    "function_item",
    "method_definition",
    "constructor_declaration",
    "function_expression",
    "generator_function_declaration",
];

/// One line of source: its 1-based number and its text, trimmed and cut.
pub type Shown = (u32, String);

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

fn is_blank_or_comment(t: &str) -> bool {
    t.is_empty()
        || t.starts_with("//")
        || t.starts_with('#')
        || t.starts_with("/*")
        || t.starts_with('*')
}

/// The words of a line: runs of letters, digits, `_` and `!`.
fn words(t: &str) -> impl Iterator<Item = &str> {
    t.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '!'))
        .filter(|w| !w.is_empty())
}

/// The first word of a line once leading closing braces and spaces are dropped.
fn first_word(t: &str) -> &str {
    let t = t.trim_start_matches(|c: char| c == '}' || c == ')' || c.is_whitespace());
    words(t).next().unwrap_or("")
}

fn opens_condition(t: &str) -> bool {
    OPENERS.contains(&first_word(t))
}

fn is_if(t: &str) -> bool {
    let t = t.trim_start_matches(|c: char| c == '}' || c.is_whitespace());
    let t = t.strip_prefix("else").map_or(t, str::trim_start);
    t.strip_prefix("if")
        .or_else(|| t.strip_prefix("elif"))
        .is_some_and(|rest| rest.starts_with([' ', '(', '\t']))
}

fn starts_function(t: &str) -> bool {
    words(t)
        .take(6)
        .any(|w| FUNCTION_WORDS.contains(&w) || w == "constructor")
        && !opens_condition(t)
}

/// The index of the line that leaves early in the block that starts at `lines[at]` (an `if`):
/// its own line after the condition, or a deeper line before the next line at its own
/// indentation, holds a leaving word. `before` is the index the writer is at; a block that
/// reaches it does not count.
fn leave_line(lines: &[&str], at: usize, before: usize) -> Option<usize> {
    let base = indent(lines[at]);
    let mut i = at;
    let leaves = |t: &str| words(live(t)).any(|w| LEAVES.contains(&w));
    // The rest of the `if` line: `if x { return; }`.
    if let Some((_, tail)) = lines[at]
        .split_once('{')
        .or_else(|| lines[at].split_once(':'))
        && leaves(tail)
    {
        return Some(at);
    }
    // A braceless `if (c) return;`: the text after the paren that closes the condition.
    if !lines[at].contains('{')
        && !lines[at].trim_end().ends_with(':')
        && let Some(tail) = after_condition(lines[at])
        && !tail.is_empty()
        && !tail.starts_with('{')
        && leaves(tail)
    {
        return Some(at);
    }
    i += 1;
    while i < before {
        let t = lines[i].trim();
        if t.is_empty() {
            i += 1;
            continue;
        }
        if indent(lines[i]) <= base {
            return None;
        }
        if leaves(t) {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// The part of a tail that runs: cut at the first `//` comment, at a `#` comment (`# ` or a `#`
/// at the end, not a private name such as `this.#done`) and at the first `else` word.
fn live(t: &str) -> &str {
    let hash = t
        .match_indices('#')
        .map(|(i, _)| i)
        .find(|&i| t[i + 1..].chars().next().is_none_or(char::is_whitespace));
    let end = t
        .find("//")
        .into_iter()
        .chain(hash)
        .min()
        .unwrap_or(t.len());
    let t = &t[..end];
    let mut at = t.len();
    for (i, _) in t.match_indices("else") {
        let before = t[..i].chars().next_back();
        let after = t[i + 4..].chars().next();
        let edge = |c: Option<char>| c.is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        if edge(before) && edge(after) {
            at = i;
            break;
        }
    }
    &t[..at]
}

/// The text after the `)` that closes the first `(` of an `if` line, trimmed.
fn after_condition(line: &str) -> Option<&str> {
    let mut depth = 0i32;
    for (i, c) in line.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(line[i + 1..].trim());
                }
            }
            _ => {}
        }
    }
    None
}

fn cut(text: &str) -> String {
    let t = text.trim();
    if t.chars().count() > CUT {
        let mut s: String = t.chars().take(CUT - 3).collect();
        s.push_str("...");
        s
    } else {
        t.to_owned()
    }
}

/// One line found by the walk up from a line: its 1-based number, its text and, for an `if` that
/// leaves early, the 1-based line that leaves.
struct Found {
    line: u32,
    text: String,
    leaves: Option<u32>,
}

fn line_no(i: usize) -> u32 {
    u32::try_from(i + 1).unwrap_or(u32::MAX)
}

/// The walk of [`guard_lines`]; with `only_early` only the `if` blocks that leave early are kept.
fn walk_up(src: &str, line: u32, start: Option<u32>, only_early: bool) -> Vec<Found> {
    let lines: Vec<&str> = src.lines().collect();
    let Some(row) = (line as usize).checked_sub(1).filter(|r| *r < lines.len()) else {
        return Vec::new();
    };
    let floor = match start {
        // The function's own line is not a guard.
        Some(s) => (s as usize).min(row + 1),
        None => row.saturating_sub(WALK),
    };
    let mut out: Vec<Found> = Vec::new();
    let mut cur = indent(lines[row]);
    let mut i = row;
    while i > floor && out.len() < MAX_GUARDS {
        i -= 1;
        let l = lines[i];
        let t = l.trim();
        if is_blank_or_comment(t) {
            continue;
        }
        let ind = indent(l);
        if ind < cur {
            if start.is_none() && starts_function(t) {
                break;
            }
            if opens_condition(t) && !only_early {
                out.push(Found {
                    line: line_no(i),
                    text: cut(t),
                    leaves: None,
                });
            }
            cur = ind;
        } else if ind == cur
            && is_if(t)
            && let Some(at) = leave_line(&lines, i, row)
        {
            out.push(Found {
                line: line_no(i),
                text: cut(t),
                leaves: Some(line_no(at)),
            });
        }
    }
    out
}

/// The guard lines of `line` (1-based) in `src`, nearest first. `start` is the 1-based line of
/// the start of the function around it when known; the walk stops there.
pub fn guard_lines(src: &str, line: u32, start: Option<u32>) -> Vec<Shown> {
    walk_up(src, line, start, false)
        .into_iter()
        .map(|f| (f.line, f.text))
        .collect()
}

/// An `if` block above a line of a function that leaves the function (or the loop) before the
/// line, so the line is not reached when its condition holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlyExit {
    /// 1-based line of the `if`.
    pub line: u32,
    /// The condition, without `if`, braces, colon and outer parentheses.
    pub condition: String,
    /// 1-based line of the word that leaves.
    pub leaves: u32,
    /// The line starts with `elif` or `else if`: the condition is read only when the branches
    /// above it did not run.
    pub chained: bool,
}

/// True for a line that starts with `elif` or `else if` (after a leading `}`).
fn is_chained(text: &str) -> bool {
    let t = text.trim().trim_start_matches('}').trim_start();
    t.strip_prefix("elif")
        .is_some_and(|r| r.starts_with([' ', '(', '\t']))
        || t.strip_prefix("else")
            .map(str::trim_start)
            .is_some_and(|r| r.starts_with("if") && r[2..].starts_with([' ', '(', '\t']))
}

/// Where the condition of a one-line `if` ends: the first `: ` at bracket depth 0 and outside
/// quotes (Python `if c: stmt`), else the first `{` at paren depth 0 (`if (c) { stmt }`).
fn one_line_cut(t: &str) -> Option<usize> {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut colon = None;
    let mut brace = None;
    let mut paren = 0i32;
    let b: Vec<(usize, char)> = t.char_indices().collect();
    for (k, &(i, c)) in b.iter().enumerate() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '(' | '[' => {
                depth += 1;
                paren += 1;
            }
            ')' | ']' => {
                depth -= 1;
                paren -= 1;
            }
            '{' => {
                if paren == 0 && brace.is_none() {
                    brace = Some(i);
                }
                depth += 1;
            }
            '}' => depth -= 1,
            ':' if depth == 0 && colon.is_none() && b.get(k + 1).is_some_and(|n| n.1 == ' ') => {
                colon = Some(i);
            }
            _ => {}
        }
    }
    colon.or(brace)
}

/// The condition of an `if` line: `if (a && b) {` and `if a && b:` give `a && b`.
fn condition_of(text: &str) -> String {
    let t = text.trim().trim_start_matches('}').trim_start();
    let t = t.strip_prefix("else").map_or(t, str::trim_start);
    let t = t
        .strip_prefix("elif")
        .or_else(|| t.strip_prefix("if"))
        .unwrap_or(t)
        .trim();
    let t = if let Some(head) = t.strip_suffix('{') {
        head
    } else if let Some(head) = t.strip_suffix(':') {
        head
    } else if let Some(i) = one_line_cut(t) {
        &t[..i]
    } else if let Some(tail) =
        after_condition(t).filter(|r| t.starts_with('(') && r.starts_with(char::is_alphabetic))
    {
        &t[..t.len() - tail.len()]
    } else {
        t
    }
    .trim();
    let inner = t
        .strip_prefix('(')
        .and_then(|r| r.strip_suffix(')'))
        .filter(|r| {
            let mut depth = 0i32;
            r.chars().all(|c| {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                depth >= 0
            }) && depth == 0
        });
    inner.unwrap_or(t).trim().to_owned()
}

/// The `if` blocks before `line` (1-based) in `src` that leave early (the `leaves_early` case of
/// [`guard_lines`]), nearest first, at most [`MAX_GUARDS`]. `start` is as for [`guard_lines`].
pub fn early_exit_blocks(src: &str, line: u32, start: Option<u32>) -> Vec<EarlyExit> {
    walk_up(src, line, start, true)
        .into_iter()
        .filter_map(|f| {
            Some(EarlyExit {
                line: f.line,
                condition: condition_of(&f.text),
                leaves: f.leaves?,
                chained: is_chained(&f.text),
            })
        })
        .collect()
}

/// [`early_exit_blocks`] of `file:line` of the project, with the start of the function read from
/// the syntax tree. Empty when the file cannot be read.
pub fn early_exits_of(project: &Path, file: &str, line: u32) -> Vec<EarlyExit> {
    let Ok(src) = fs::read_to_string(project.join(file)) else {
        return Vec::new();
    };
    let start = function_start(&src, Path::new(file), line);
    early_exit_blocks(&src, line, start)
}

/// The 1-based first line of the innermost function that holds `line` of the file, read with
/// the syntax tree; `None` for a file of no known language or that does not parse.
pub fn function_start(src: &str, path: &Path, line: u32) -> Option<u32> {
    let lang = Lang::from_path(path)?;
    let tree = parse(lang, src).ok()?;
    let row = (line as usize).checked_sub(1)?;
    let column = src.lines().nth(row).map_or(0, indent);
    let at = Point { row, column };
    let mut node = tree.root_node().descendant_for_point_range(at, at);
    while let Some(n) = node {
        if FUNCTIONS.contains(&n.kind()) {
            return u32::try_from(n.start_position().row + 1).ok();
        }
        node = n.parent();
    }
    None
}

/// The text of a line of a project file: the line trimmed and cut, `None` when it cannot be read.
pub fn line_text(project: &Path, file: &str, line: u32) -> Option<String> {
    let src = fs::read_to_string(project.join(file)).ok()?;
    let text = src.lines().nth((line as usize).checked_sub(1)?)?;
    Some(cut(text))
}

/// The guard lines of `file:line` of the project, `[(line, text)]` nearest first, read with the
/// syntax tree for the start of the function. Empty when the file cannot be read.
pub fn guards_of(project: &Path, file: &str, line: u32) -> Vec<Shown> {
    let Ok(src) = fs::read_to_string(project.join(file)) else {
        return Vec::new();
    };
    let start = function_start(&src, Path::new(file), line);
    guard_lines(&src, line, start)
}

/// The sentence that says what a unit must do for a writer line that did not run.
pub const INTRO: &str = "the unit must put the object in the state in which these lines let the writer run, and a state that normal set-up removes (a full buffer, a missing configuration, an error path, a second thread) needs a unit or a set-up that does not remove it";

/// The lines that describe one writer line that did not run, for a driver block or a remedy: the
/// line with its source text and its count in the last run, then the lines above it that decide
/// whether it runs, nearest first, each with its line number. `count` is how often the line ran
/// in the last run (`None`: not counted).
pub fn writer_lines(project: &Path, file: &str, line: u32, count: Option<u64>) -> Vec<String> {
    let text = line_text(project, file, line).unwrap_or_default();
    let ran = match count {
        Some(1) => "ran 1 time".to_owned(),
        Some(n) => format!("ran {n} times"),
        None => "was not counted".to_owned(),
    };
    let mut out = vec![if text.is_empty() {
        format!("{file}:{line} {ran} in the last run")
    } else {
        format!("{file}:{line} {ran} in the last run: {text}")
    }];
    let guards = guards_of(project, file, line);
    if guards.is_empty() {
        out.push("  no condition above it was found in its function".to_owned());
    }
    for (n, t) in guards {
        out.push(format!("  above it, line {n}: {t}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUST: &str = "impl Q {\n    pub fn offer(&mut self, value: u32) {\n        if self.draining {\n            return;\n        }\n        if let Err(Refused::Full(value)) = self.ring.put(value) {\n            log();\n            self.pending.push(value);\n        }\n    }\n}\n";

    #[test]
    fn a_condition_that_opens_the_block_of_the_line_is_a_guard() {
        let g = guard_lines(RUST, 8, Some(2));
        assert_eq!(g.len(), 2, "{g:?}");
        assert_eq!(g[0].0, 6);
        assert!(g[0].1.starts_with("if let Err(Refused::Full"));
        // The early return before the block is the second.
        assert_eq!(g[1], (3, "if self.draining {".to_owned()));
    }

    const GO: &str = "func (m *meter) Counter(name string) (int, error) {\n\tif del, ok := m.delegate.Load().(Meter); ok {\n\t\treturn del.Counter(name)\n\t}\n\tm.mtx.Lock()\n\tdefer m.mtx.Unlock()\n\tm.instruments = append(m.instruments, name)\n\treturn 1, nil\n}\n";

    #[test]
    fn an_if_that_returns_early_above_the_line_is_a_guard_and_a_closed_block_below_is_not() {
        let g = guard_lines(GO, 7, Some(1));
        assert_eq!(g.len(), 1, "{g:?}");
        assert_eq!(g[0].0, 2);
        assert!(g[0].1.contains("m.delegate.Load()"));
    }

    #[test]
    fn a_walk_with_no_known_function_start_stops_at_a_function_header() {
        let src = "def before():\n    if x:\n        return 1\n\ndef put(self, v):\n    if self.ready:\n        return\n    for a in b:\n        self.items.append(v)\n";
        let g = guard_lines(src, 9, None);
        let lines: Vec<u32> = g.iter().map(|(l, _)| *l).collect();
        // The `for` above the line, the early return before it; nothing from `before`.
        assert_eq!(lines, [8, 6], "{g:?}");
    }

    #[test]
    fn a_block_that_is_not_a_condition_and_a_closed_loop_beside_the_line_are_not_guards() {
        // `with` encloses the line but decides nothing.
        let py = "def put(self, v):\n    with self.lock:\n        self.items.append(v)\n";
        assert!(guard_lines(py, 3, Some(1)).is_empty());
        // The loop above is closed before the `if` that encloses the line.
        let rs = "fn f() {\n    for x in y {\n        g(x);\n    }\n    if a {\n        w.push(1);\n    }\n}\n";
        let g = guard_lines(rs, 6, Some(1));
        assert_eq!(g, [(5, "if a {".to_owned())], "{g:?}");
    }

    #[test]
    fn at_most_six_lines_and_each_is_cut() {
        let mut s = String::from("fn f() {\n");
        for d in 0..8 {
            s.push_str(&format!("{}if c{d} {{\n", "    ".repeat(d + 1)));
        }
        s.push_str(&format!("{}x.push(1);\n", "    ".repeat(9)));
        let g = guard_lines(&s, 10, Some(1));
        assert_eq!(g.len(), MAX_GUARDS, "{g:?}");
        assert_eq!(g[0].0, 9);
        let long = format!(
            "fn f() {{\n    if {} {{\n        x.push(1);\n    }}\n}}\n",
            "a".repeat(300)
        );
        let g = guard_lines(&long, 3, Some(1));
        assert!(g[0].1.chars().count() <= CUT, "{g:?}");
        assert!(g[0].1.ends_with("..."));
    }

    #[test]
    fn a_writer_line_is_described_with_its_text_count_and_guards() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/q.rs"), RUST).unwrap();
        let out = writer_lines(dir.path(), "src/q.rs", 8, Some(0));
        assert_eq!(
            out[0],
            "src/q.rs:8 ran 0 times in the last run: self.pending.push(value);"
        );
        assert_eq!(out.len(), 3, "{out:?}");
        assert!(
            out[1].starts_with("  above it, line 6: if let Err("),
            "{out:?}"
        );
        assert_eq!(out[2], "  above it, line 3: if self.draining {");
        let none = writer_lines(dir.path(), "src/q.rs", 40, None);
        assert!(none[0].contains("was not counted"), "{none:?}");
    }

    #[test]
    fn the_function_start_comes_from_the_syntax_tree() {
        assert_eq!(function_start(RUST, Path::new("src/q.rs"), 8), Some(2));
        assert_eq!(function_start(GO, Path::new("m.go"), 7), Some(1));
        assert_eq!(function_start(RUST, Path::new("README"), 8), None);
    }

    #[test]
    fn an_early_exit_block_names_its_condition_and_the_line_that_leaves() {
        let py = "def release(self, k):\n    if self.closing:\n        log()\n        return\n    del self._rows[k]\n";
        let e = early_exit_blocks(py, 5, Some(1));
        assert_eq!(
            e,
            [EarlyExit {
                line: 2,
                condition: "self.closing".to_owned(),
                leaves: 4,
                chained: false
            }]
        );
        // The conditions of the block the line sits in are not early exits.
        let rs =
            "fn f() {\n    if (a > 1) { return; }\n    if b {\n        w.remove(1);\n    }\n}\n";
        let e = early_exit_blocks(rs, 4, Some(1));
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(
            (e[0].line, e[0].condition.as_str(), e[0].leaves),
            (2, "a > 1", 2)
        );
        // An `if` that does not leave, and a remover with no `if`, give none.
        let none = "def r(self, k):\n    if self.x:\n        log()\n    del self._rows[k]\n";
        assert!(early_exit_blocks(none, 4, Some(1)).is_empty());
        assert!(early_exit_blocks("def r(k):\n    del d[k]\n", 2, Some(1)).is_empty());
    }

    #[test]
    fn a_condition_is_read_out_of_an_if_line_of_every_style() {
        assert_eq!(condition_of("if self.closing:"), "self.closing");
        assert_eq!(condition_of("if (x == null) {"), "x == null");
        assert_eq!(condition_of("} else if a && b {"), "a && b");
        assert_eq!(condition_of("if x: return"), "x");
        assert_eq!(condition_of("if (a) && (b) {"), "(a) && (b)");
    }

    #[test]
    fn a_condition_with_a_literal_or_a_one_line_body_is_read_whole() {
        assert_eq!(
            condition_of(r#"if self.state in {"closed", "closing"}:"#),
            r#"self.state in {"closed", "closing"}"#
        );
        assert_eq!(condition_of(r#"if k in {"a": 1}:"#), r#"k in {"a": 1}"#);
        assert_eq!(condition_of("if self.closing: return"), "self.closing");
        assert_eq!(
            condition_of(r#"if d["a: b"] == 1: return"#),
            r#"d["a: b"] == 1"#
        );
        assert_eq!(condition_of("if len(s.q) > 0 {"), "len(s.q) > 0");
        assert_eq!(condition_of("if (a) { return; }"), "a");
        assert_eq!(condition_of("if a { return }"), "a");
        assert_eq!(condition_of("elif self.closing:"), "self.closing");
    }

    #[test]
    fn a_braceless_if_that_leaves_and_an_elif_that_leaves_are_early_exits() {
        let js = "function f(k) {\n  if (this.closing) return;\n  this.m.delete(k);\n}\n";
        let e = early_exit_blocks(js, 3, Some(1));
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(
            (e[0].line, e[0].condition.as_str(), e[0].leaves),
            (2, "this.closing", 2)
        );
        // A braceless `if` that does not leave, and one whose body is a block, are not.
        let js = "function f(k) {\n  if (this.closing) log();\n  this.m.delete(k);\n}\n";
        assert!(early_exit_blocks(js, 3, Some(1)).is_empty());
        let py = "def r(self, k):\n    if self.a:\n        log()\n    elif self.closing:\n        return\n    del self._rows[k]\n";
        let e = early_exit_blocks(py, 6, Some(1));
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(
            (e[0].line, e[0].condition.as_str(), e[0].leaves),
            (4, "self.closing", 5)
        );
        assert!(e[0].chained);
        // A plain `if` is not chained; `else if` after a closing brace is.
        let js = "function f(k) {\n  if (a) {\n    log();\n  } else if (b) {\n    return;\n  }\n  g(k);\n}\n";
        let e = early_exit_blocks(js, 7, Some(1));
        assert_eq!(e.len(), 1, "{e:?}");
        assert!(e[0].chained);
        let e = early_exit_blocks(
            "def r(k):\n    if k:\n        return\n    del d[k]\n",
            4,
            Some(1),
        );
        assert!(!e[0].chained);
    }

    #[test]
    fn a_braceless_if_line_is_read_with_its_comment_and_else_cut_off() {
        // A ternary colon in the tail does not hide the leave.
        let js = "function f(k) {\n  if (!ok) return a ? b : c;\n  g(k);\n}\n";
        assert_eq!(early_exit_blocks(js, 3, Some(1)).len(), 1);
        // An `else` branch or a comment holds the word, not the `if` body.
        let js = "function f(k) {\n  if (x) log(); else return;\n  g(k);\n}\n";
        assert!(early_exit_blocks(js, 3, Some(1)).is_empty());
        let js = "function f(k) {\n  if (x) // return later\n  g(k);\n}\n";
        assert!(early_exit_blocks(js, 3, Some(1)).is_empty());
        // A private name is not a comment: the `return` after it still leaves.
        let js = "function f(k) {\n  if (x) { this.#done = true; return; }\n  g(k);\n}\n";
        assert_eq!(early_exit_blocks(js, 3, Some(1)).len(), 1);
        let py = "def r(self, k):\n    if self.closing:  # return later\n        log()\n    del self._rows[k]\n";
        assert!(early_exit_blocks(py, 4, Some(1)).is_empty());
    }

    #[test]
    fn the_cap_of_early_exits_counts_only_early_exits() {
        // Six conditions enclose the line; the early return is above them all.
        let src = "def f(self):\n    if self.closing:\n        return\n    if a:\n        if b:\n            if c:\n                if d:\n                    if e:\n                        if g:\n                            del x\n";
        let e = early_exit_blocks(src, 10, Some(1));
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!((e[0].line, e[0].condition.as_str()), (2, "self.closing"));
        // The guard lines stop at the cap of six before the early return.
        assert_eq!(guard_lines(src, 10, Some(1)).len(), MAX_GUARDS);
    }
}
