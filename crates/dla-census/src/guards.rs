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

/// How a file writes comments, chosen from its language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// Python: `#` starts a comment, `//` is floor division.
    Python,
    /// Java, Kotlin, Go, Rust, JavaScript, TypeScript, C and C++: `//` and `/* */` are comments,
    /// `#` is text.
    CLike,
    /// No known language: `//` and `#` (unless after a `.`) start a comment.
    Unknown,
}

impl Style {
    /// The style of a language, `Unknown` when there is none.
    pub fn of(lang: Option<Lang>) -> Style {
        match lang {
            Some(Lang::Python) => Style::Python,
            Some(_) => Style::CLike,
            None => Style::Unknown,
        }
    }

    /// The style of a file by its path.
    pub fn of_path(path: &Path) -> Style {
        Style::of(Lang::from_path(path))
    }

    /// True when `c`, with `rest` after it and `prev` before it, starts a comment to the line end.
    fn line_comment(self, c: char, rest: &str, prev: Option<char>) -> bool {
        match self {
            Style::Python => c == '#',
            Style::CLike => c == '/' && rest.starts_with('/'),
            Style::Unknown => {
                (c == '/' && rest.starts_with('/')) || (c == '#' && prev != Some('.'))
            }
        }
    }
}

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
/// the rest of its condition lines after the condition, or a deeper line before the next line at
/// its own indentation, holds a leaving word. `before` is the index the writer is at; a block
/// that reaches it does not count.
fn leave_line(lines: &[&str], at: usize, before: usize, style: Style) -> Option<usize> {
    let base = indent(lines[at]);
    let cond = condition_end(lines, at, style);
    let leaves = |t: &str| words(&live(t, style)).any(|w| LEAVES.contains(&w));
    if cond.last >= before {
        return None;
    }
    // The rest of the `if` line: `if x { return; }`, `if x: return`, `if (c) return;`.
    if leaves(&split_if(&cond.text, style).tail) {
        return Some(cond.last);
    }
    let mut i = cond.last + 1;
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

/// Reads a text from left to right and knows quotes (`'`, `"` and a backtick, with a backslash
/// escape). Gives the text up to the first comment outside quotes (by [`Style`]) with the inside
/// of each quote and each `/* */` on the line blanked: the same byte length per character, so an
/// index of the result is an index of the text. A `'` or `"` that does not close on the line
/// (a regular expression `/"/`, a lifetime `'a`) is read as a plain character; a backtick may
/// stay open. A Python triple quote across lines is not known.
fn scan(t: &str, style: Style) -> String {
    let mut out = String::with_capacity(t.len());
    let mut from = 0;
    loop {
        let (piece, open) = scan_pass(&t[from..], style);
        match open {
            Some((at, q)) if q != '`' => {
                out.push_str(&piece[..at]);
                out.push(q);
                from += at + 1;
            }
            _ => {
                out.push_str(&piece);
                return out;
            }
        }
    }
}

/// One pass of [`scan`]: the masked text, and the byte index and character of a quote that is
/// still open at the end of the text.
fn scan_pass(t: &str, style: Style) -> (String, Option<(usize, char)>) {
    let mut out = String::with_capacity(t.len());
    let mut quote: Option<(usize, char)> = None;
    let mut escaped = false;
    let mut prev: Option<char> = None;
    let mut i = 0;
    while i < t.len() {
        let Some(c) = t[i..].chars().next() else {
            break;
        };
        let n = c.len_utf8();
        let rest = &t[i + n..];
        if let Some((_, q)) = quote {
            if escaped {
                escaped = false;
                out.extend(std::iter::repeat_n(' ', n));
            } else if c == '\\' {
                escaped = true;
                out.extend(std::iter::repeat_n(' ', n));
            } else if c == q {
                quote = None;
                out.push(c);
            } else {
                out.extend(std::iter::repeat_n(' ', n));
            }
        } else if style.line_comment(c, rest, prev) {
            break;
        } else if style == Style::CLike && c == '/' && rest.starts_with('*') {
            // A block comment that closes on the line is blanked; one that does not cuts it.
            let Some(end) = rest[1..].find("*/") else {
                break;
            };
            let total = n + 1 + end + 2;
            out.extend(std::iter::repeat_n(' ', total));
            i += total;
            prev = None;
            continue;
        } else {
            if matches!(c, '\'' | '"' | '`') {
                quote = Some((i, c));
            }
            out.push(c);
        }
        prev = Some(c);
        i += n;
    }
    (out, quote)
}

/// The part of a text that runs: without the comment, with the inside of quotes left out of the
/// words, and cut at the first `else` word.
fn live(t: &str, style: Style) -> String {
    let mut m = scan(t, style);
    for (i, _) in m.match_indices("else") {
        let before = m[..i].chars().next_back();
        let after = m[i + 4..].chars().next();
        let edge = |c: Option<char>| c.is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        if edge(before) && edge(after) {
            m.truncate(i);
            break;
        }
    }
    m
}

/// The index of the `)` that closes the `(` at the start of a (masked) text.
fn closing_paren(m: &str) -> Option<usize> {
    let mut depth = 0i32;
    for (i, c) in m.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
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

/// The most lines joined to an `if` line whose condition spans lines.
const JOIN: usize = 8;

/// The condition of an `if` line, as far as it runs over lines.
struct Cond {
    /// The `if` line and the joined lines, comments cut, trimmed, one space between.
    text: String,
    /// Index of the last line joined (the `if` line itself when none was).
    last: usize,
}

/// True when a text (comment cut) has balanced parentheses and its condition ends: it ends with
/// `{` or `:`, or a statement follows the condition on the same text.
fn condition_complete(text: &str, style: Style) -> bool {
    let m = scan(text, style);
    let depth = m.chars().fold(0i32, |d, c| match c {
        '(' => d + 1,
        ')' => d - 1,
        _ => d,
    });
    depth <= 0 && (m.trim_end().ends_with(['{', ':']) || !split_if(text, style).tail.is_empty())
}

/// Finds where the condition of the `if` line `lines[at]` ends. While it is not complete, the
/// next line is joined when it is indented deeper than the `if` or starts with `)`, `{` or `]`,
/// at most [`JOIN`] more lines.
fn condition_end(lines: &[&str], at: usize, style: Style) -> Cond {
    let code = |l: &str| l[..scan(l, style).len()].trim().to_owned();
    let mut text = code(lines[at]);
    let mut last = at;
    let base = indent(lines[at]);
    while last - at < JOIN && !condition_complete(&text, style) {
        let Some(next) = lines.get(last + 1) else {
            break;
        };
        let t = next.trim();
        if t.is_empty() || !(indent(next) > base || t.starts_with([')', '{', ']'])) {
            break;
        }
        let c = code(next);
        if !c.is_empty() {
            text.push(' ');
            text.push_str(&c);
        }
        last += 1;
    }
    Cond { text, last }
}

/// The walk of [`guard_lines`]; with `only_early` only the `if` blocks that leave early are kept.
fn walk_up(src: &str, line: u32, start: Option<u32>, only_early: bool, style: Style) -> Vec<Found> {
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
            && let Some(at) = leave_line(&lines, i, row, style)
        {
            out.push(Found {
                line: line_no(i),
                text: cut(&condition_end(&lines, i, style).text),
                leaves: Some(line_no(at)),
            });
        }
    }
    out
}

/// The guard lines of `line` (1-based) in `src`, nearest first. `start` is the 1-based line of
/// the start of the function around it when known; the walk stops there.
pub fn guard_lines(src: &str, line: u32, start: Option<u32>, style: Style) -> Vec<Shown> {
    walk_up(src, line, start, false, style)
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

/// Where the condition of a one-line `if` ends in a masked text: the first `: ` at bracket
/// depth 0, or for Python any `:` not followed by `=` (`if c: stmt`, `if c:stmt`), else the first `{` at paren depth 0 (`if (c) { stmt }`).
fn one_line_cut(m: &str, style: Style) -> Option<usize> {
    let mut depth = 0i32;
    let mut colon = None;
    let mut brace = None;
    let mut paren = 0i32;
    let b: Vec<(usize, char)> = m.char_indices().collect();
    for (k, &(i, c)) in b.iter().enumerate() {
        match c {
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
            ':' if depth == 0
                && colon.is_none()
                && b.get(k + 1).is_some_and(|n| {
                    if style == Style::Python {
                        n.1 != '='
                    } else {
                        n.1 == ' '
                    }
                }) =>
            {
                colon = Some(i);
            }
            _ => {}
        }
    }
    colon.or(brace)
}

/// Python words that follow a parenthesised start of a condition: not a braceless statement.
const OPERATOR_WORDS: &[&str] = &["and", "or", "not", "in", "is", "if", "else"];

/// An `if` line split into its condition and the rest of the line after it.
struct Split {
    /// The condition, with its outer parentheses when it has them.
    condition: String,
    /// The statement after the condition on the same line; empty when there is none.
    tail: String,
}

/// Splits an `if` line (after the comment is cut off and quotes are masked) by the first rule
/// that holds: (1) the line ends with `{` or `:`: the condition is the text before it; (2) the
/// condition starts with `(` and a statement follows the `)` that closes it
/// (`if (c) return x;`); (3) a one-line `if c: stmt`, `if c { stmt }` or `if (c) { stmt }`;
/// (4) the whole text is the condition.
fn split_if(text: &str, style: Style) -> Split {
    let t = text.trim().trim_start_matches('}').trim_start();
    let t = t.strip_prefix("else").map_or(t, str::trim_start);
    let t = t
        .strip_prefix("elif")
        .or_else(|| t.strip_prefix("if"))
        .unwrap_or(t)
        .trim();
    let m = scan(t, style);
    let t = t[..m.len()].trim_end();
    let m = &m[..t.len()];
    let whole = |condition: &str| Split {
        condition: condition.trim().to_owned(),
        tail: String::new(),
    };
    if m.ends_with(['{', ':']) {
        return whole(&t[..t.len() - 1]);
    }
    if m.starts_with('(')
        && let Some(close) = closing_paren(m)
    {
        let skip = m[close + 1..].len() - m[close + 1..].trim_start().len();
        let rest = &t[close + 1 + skip..];
        let word = m[close + 1 + skip..]
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .next()
            .unwrap_or("");
        if m[close + 1 + skip..].starts_with(char::is_alphabetic) && !OPERATOR_WORDS.contains(&word)
        {
            return Split {
                condition: t[..=close].to_owned(),
                tail: rest.to_owned(),
            };
        }
    }
    if let Some(i) = one_line_cut(m, style) {
        return Split {
            condition: t[..i].trim().to_owned(),
            tail: t[i + 1..].to_owned(),
        };
    }
    whole(t)
}

/// The condition of an `if` line: `if (a && b) {` and `if a && b:` give `a && b`.
fn condition_of(text: &str, style: Style) -> String {
    let t = split_if(text, style).condition;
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
    inner.unwrap_or(&t).trim().to_owned()
}

/// The `if` blocks before `line` (1-based) in `src` that leave early (the `leaves_early` case of
/// [`guard_lines`]), nearest first, at most [`MAX_GUARDS`]. `start` is as for [`guard_lines`].
pub fn early_exit_blocks(src: &str, line: u32, start: Option<u32>, style: Style) -> Vec<EarlyExit> {
    walk_up(src, line, start, true, style)
        .into_iter()
        .filter_map(|f| {
            Some(EarlyExit {
                line: f.line,
                condition: condition_of(&f.text, style),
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
    early_exit_blocks(&src, line, start, Style::of_path(Path::new(file)))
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
    guard_lines(&src, line, start, Style::of_path(Path::new(file)))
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
        let g = guard_lines(RUST, 8, Some(2), Style::Unknown);
        assert_eq!(g.len(), 2, "{g:?}");
        assert_eq!(g[0].0, 6);
        assert!(g[0].1.starts_with("if let Err(Refused::Full"));
        // The early return before the block is the second.
        assert_eq!(g[1], (3, "if self.draining {".to_owned()));
    }

    const GO: &str = "func (m *meter) Counter(name string) (int, error) {\n\tif del, ok := m.delegate.Load().(Meter); ok {\n\t\treturn del.Counter(name)\n\t}\n\tm.mtx.Lock()\n\tdefer m.mtx.Unlock()\n\tm.instruments = append(m.instruments, name)\n\treturn 1, nil\n}\n";

    #[test]
    fn an_if_that_returns_early_above_the_line_is_a_guard_and_a_closed_block_below_is_not() {
        let g = guard_lines(GO, 7, Some(1), Style::Unknown);
        assert_eq!(g.len(), 1, "{g:?}");
        assert_eq!(g[0].0, 2);
        assert!(g[0].1.contains("m.delegate.Load()"));
    }

    #[test]
    fn a_walk_with_no_known_function_start_stops_at_a_function_header() {
        let src = "def before():\n    if x:\n        return 1\n\ndef put(self, v):\n    if self.ready:\n        return\n    for a in b:\n        self.items.append(v)\n";
        let g = guard_lines(src, 9, None, Style::Unknown);
        let lines: Vec<u32> = g.iter().map(|(l, _)| *l).collect();
        // The `for` above the line, the early return before it; nothing from `before`.
        assert_eq!(lines, [8, 6], "{g:?}");
    }

    #[test]
    fn a_block_that_is_not_a_condition_and_a_closed_loop_beside_the_line_are_not_guards() {
        // `with` encloses the line but decides nothing.
        let py = "def put(self, v):\n    with self.lock:\n        self.items.append(v)\n";
        assert!(guard_lines(py, 3, Some(1), Style::Unknown).is_empty());
        // The loop above is closed before the `if` that encloses the line.
        let rs = "fn f() {\n    for x in y {\n        g(x);\n    }\n    if a {\n        w.push(1);\n    }\n}\n";
        let g = guard_lines(rs, 6, Some(1), Style::Unknown);
        assert_eq!(g, [(5, "if a {".to_owned())], "{g:?}");
    }

    #[test]
    fn at_most_six_lines_and_each_is_cut() {
        let mut s = String::from("fn f() {\n");
        for d in 0..8 {
            s.push_str(&format!("{}if c{d} {{\n", "    ".repeat(d + 1)));
        }
        s.push_str(&format!("{}x.push(1);\n", "    ".repeat(9)));
        let g = guard_lines(&s, 10, Some(1), Style::Unknown);
        assert_eq!(g.len(), MAX_GUARDS, "{g:?}");
        assert_eq!(g[0].0, 9);
        let long = format!(
            "fn f() {{\n    if {} {{\n        x.push(1);\n    }}\n}}\n",
            "a".repeat(300)
        );
        let g = guard_lines(&long, 3, Some(1), Style::Unknown);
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
        let e = early_exit_blocks(py, 5, Some(1), Style::Unknown);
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
        let e = early_exit_blocks(rs, 4, Some(1), Style::Unknown);
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(
            (e[0].line, e[0].condition.as_str(), e[0].leaves),
            (2, "a > 1", 2)
        );
        // An `if` that does not leave, and a remover with no `if`, give none.
        let none = "def r(self, k):\n    if self.x:\n        log()\n    del self._rows[k]\n";
        assert!(early_exit_blocks(none, 4, Some(1), Style::Unknown).is_empty());
        assert!(
            early_exit_blocks("def r(k):\n    del d[k]\n", 2, Some(1), Style::Unknown).is_empty()
        );
    }

    #[test]
    fn a_condition_is_read_out_of_an_if_line_of_every_style() {
        assert_eq!(
            condition_of("if self.closing:", Style::Unknown),
            "self.closing"
        );
        assert_eq!(
            condition_of("if (x == null) {", Style::Unknown),
            "x == null"
        );
        assert_eq!(condition_of("} else if a && b {", Style::Unknown), "a && b");
        assert_eq!(condition_of("if x: return", Style::Unknown), "x");
        assert_eq!(
            condition_of("if (a) && (b) {", Style::Unknown),
            "(a) && (b)"
        );
    }

    #[test]
    fn a_condition_with_a_literal_or_a_one_line_body_is_read_whole() {
        assert_eq!(
            condition_of(r#"if self.state in {"closed", "closing"}:"#, Style::Unknown),
            r#"self.state in {"closed", "closing"}"#
        );
        assert_eq!(
            condition_of(r#"if k in {"a": 1}:"#, Style::Unknown),
            r#"k in {"a": 1}"#
        );
        assert_eq!(
            condition_of("if self.closing: return", Style::Unknown),
            "self.closing"
        );
        assert_eq!(
            condition_of(r#"if d["a: b"] == 1: return"#, Style::Unknown),
            r#"d["a: b"] == 1"#
        );
        assert_eq!(
            condition_of("if len(s.q) > 0 {", Style::Unknown),
            "len(s.q) > 0"
        );
        assert_eq!(condition_of("if (a) { return; }", Style::Unknown), "a");
        assert_eq!(condition_of("if a { return }", Style::Unknown), "a");
        assert_eq!(
            condition_of("elif self.closing:", Style::Unknown),
            "self.closing"
        );
    }

    #[test]
    fn a_braceless_if_that_leaves_and_an_elif_that_leaves_are_early_exits() {
        let js = "function f(k) {\n  if (this.closing) return;\n  this.m.delete(k);\n}\n";
        let e = early_exit_blocks(js, 3, Some(1), Style::Unknown);
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(
            (e[0].line, e[0].condition.as_str(), e[0].leaves),
            (2, "this.closing", 2)
        );
        // A braceless `if` that does not leave, and one whose body is a block, are not.
        let js = "function f(k) {\n  if (this.closing) log();\n  this.m.delete(k);\n}\n";
        assert!(early_exit_blocks(js, 3, Some(1), Style::Unknown).is_empty());
        let py = "def r(self, k):\n    if self.a:\n        log()\n    elif self.closing:\n        return\n    del self._rows[k]\n";
        let e = early_exit_blocks(py, 6, Some(1), Style::Unknown);
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(
            (e[0].line, e[0].condition.as_str(), e[0].leaves),
            (4, "self.closing", 5)
        );
        assert!(e[0].chained);
        // A plain `if` is not chained; `else if` after a closing brace is.
        let js = "function f(k) {\n  if (a) {\n    log();\n  } else if (b) {\n    return;\n  }\n  g(k);\n}\n";
        let e = early_exit_blocks(js, 7, Some(1), Style::Unknown);
        assert_eq!(e.len(), 1, "{e:?}");
        assert!(e[0].chained);
        let e = early_exit_blocks(
            "def r(k):\n    if k:\n        return\n    del d[k]\n",
            4,
            Some(1),
            Style::Unknown,
        );
        assert!(!e[0].chained);
    }

    #[test]
    fn a_braceless_if_line_is_read_with_its_comment_and_else_cut_off() {
        // A ternary colon in the tail does not hide the leave.
        let js = "function f(k) {\n  if (!ok) return a ? b : c;\n  g(k);\n}\n";
        assert_eq!(early_exit_blocks(js, 3, Some(1), Style::Unknown).len(), 1);
        // An `else` branch or a comment holds the word, not the `if` body.
        let js = "function f(k) {\n  if (x) log(); else return;\n  g(k);\n}\n";
        assert!(early_exit_blocks(js, 3, Some(1), Style::Unknown).is_empty());
        let js = "function f(k) {\n  if (x) // return later\n  g(k);\n}\n";
        assert!(early_exit_blocks(js, 3, Some(1), Style::Unknown).is_empty());
        // A private name is not a comment: the `return` after it still leaves.
        let js = "function f(k) {\n  if (x) { this.#done = true; return; }\n  g(k);\n}\n";
        assert_eq!(early_exit_blocks(js, 3, Some(1), Style::Unknown).len(), 1);
        let py = "def r(self, k):\n    if self.closing:  # return later\n        log()\n    del self._rows[k]\n";
        assert!(early_exit_blocks(py, 4, Some(1), Style::Unknown).is_empty());
    }

    #[test]
    fn the_cap_of_early_exits_counts_only_early_exits() {
        // Six conditions enclose the line; the early return is above them all.
        let src = "def f(self):\n    if self.closing:\n        return\n    if a:\n        if b:\n            if c:\n                if d:\n                    if e:\n                        if g:\n                            del x\n";
        let e = early_exit_blocks(src, 10, Some(1), Style::Unknown);
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!((e[0].line, e[0].condition.as_str()), (2, "self.closing"));
        // The guard lines stop at the cap of six before the early return.
        assert_eq!(
            guard_lines(src, 10, Some(1), Style::Unknown).len(),
            MAX_GUARDS
        );
    }

    fn one(src: &str, line: u32) -> Vec<EarlyExit> {
        early_exit_blocks(src, line, Some(1), Style::Unknown)
    }

    #[test]
    fn a_comment_marker_or_a_leaving_word_inside_quotes_is_text() {
        let py = "def r(self, k):\n    if url == \"http://x\": return\n    del self._rows[k]\n";
        let e = one(py, 3);
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(e[0].condition, "url == \"http://x\"");
        // A `#` that starts a comment hides a leaving word after it.
        let py = "def r(self, k):\n    if self.busy:  #return early here\n        log()\n    del self._rows[k]\n";
        assert!(one(py, 4).is_empty());
        // A body line with `//` in a string still leaves; a leaving word in a string does not.
        let py = "def r(self, k):\n    if self.busy:\n        log(\"http://x\"); return\n    del self._rows[k]\n";
        assert_eq!(one(py, 4).len(), 1);
        let py = "def r(self, k):\n    if self.busy:\n        print(\"return now\")\n    del self._rows[k]\n";
        assert!(one(py, 4).is_empty());
        // A private name is not a comment; a note after the statement is cut off.
        let js = "function f(k) {\n  if (this.#done) return;\n  g(k);\n}\n";
        let e = one(js, 3);
        assert_eq!((e.len(), e[0].condition.as_str()), (1, "this.#done"));
        let js = "function f(k) {\n  if (a) return; // note: x\n  g(k);\n}\n";
        let e = one(js, 3);
        assert_eq!((e.len(), e[0].condition.as_str()), (1, "a"));
    }

    #[test]
    fn the_condition_of_a_braceless_if_ends_at_the_paren_that_closes_it() {
        assert_eq!(
            condition_of("if (!ok) return a ? b : c;", Style::Unknown),
            "!ok"
        );
        assert_eq!(condition_of("if (x) return {};", Style::Unknown), "x");
        assert_eq!(
            condition_of("if (a) return; // note: x", Style::Unknown),
            "a"
        );
        assert_eq!(
            condition_of("if (a) and b: return", Style::Unknown),
            "(a) and b"
        );
        assert_eq!(
            condition_of("if x := f(); x > 0 { return }", Style::Unknown),
            "x := f(); x > 0"
        );
        assert_eq!(
            condition_of("if (a) in b: return", Style::Unknown),
            "(a) in b"
        );
        // The line that is shown for an early exit carries the same condition.
        let js = "function f(k) {\n  if (!ok) return a ? b : c;\n  g(k);\n}\n";
        assert_eq!(one(js, 3)[0].condition, "!ok");
    }

    #[test]
    fn a_condition_that_spans_lines_is_joined() {
        let js = "function f(k) {\n  if (a &&\n      b) {\n    return;\n  }\n  g(k);\n}\n";
        let e = one(js, 6);
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(
            (e[0].line, e[0].condition.as_str(), e[0].leaves),
            (2, "a && b", 4)
        );
        let py = "def r(self, k):\n    if (a and\n            b):\n        return\n    del self._rows[k]\n";
        let e = one(py, 5);
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(e[0].condition, "a and b");
    }
    fn exits(style: Style, src: &str, line: u32) -> Vec<EarlyExit> {
        early_exit_blocks(src, line, Some(1), style)
    }

    fn cond_and_leave(e: &[EarlyExit]) -> Vec<(u32, &str, u32)> {
        e.iter()
            .map(|x| (x.line, x.condition.as_str(), x.leaves))
            .collect()
    }

    #[test]
    fn python_reads_a_double_slash_as_text_and_a_hash_as_a_comment() {
        let py =
            "def r(self, k):\n    if len(buf) // 2 > cap:\n        return\n    del self._rows[k]\n";
        let e = exits(Style::Python, py, 4);
        assert_eq!(cond_and_leave(&e), [(2, "len(buf) // 2 > cap", 3)], "{e:?}");
        let py = "def r(self, k):\n    if n // 2: return\n    del self._rows[k]\n";
        let e = exits(Style::Python, py, 3);
        assert_eq!(cond_and_leave(&e), [(2, "n // 2", 2)], "{e:?}");
        let py = "def r(self, k):\n    if self.busy:  #return early here\n        log()\n    del self._rows[k]\n";
        assert!(exits(Style::Python, py, 4).is_empty());
    }

    #[test]
    fn c_like_languages_read_a_hash_as_text_and_cut_at_comments() {
        let rs = "fn f(s: &str) {\n    if s == r#\"a b\"# {\n        return;\n    }\n    w.remove(1);\n}\n";
        let e = exits(Style::CLike, rs, 5);
        assert_eq!(cond_and_leave(&e), [(2, "s == r#\"a b\"#", 3)], "{e:?}");
        let rs = "fn f() {\n    if r#type == 1 {\n        return;\n    }\n    w.remove(1);\n}\n";
        let e = exits(Style::CLike, rs, 5);
        assert_eq!(cond_and_leave(&e), [(2, "r#type == 1", 3)], "{e:?}");
        let js = "function f(o) {\n  if (#x in o) return;\n  g(o);\n}\n";
        let e = exits(Style::CLike, js, 3);
        assert_eq!(cond_and_leave(&e), [(2, "#x in o", 2)], "{e:?}");
        let js = "function f(x) {\n  if (x) /* fallthrough */ return;\n  g(x);\n}\n";
        let e = exits(Style::CLike, js, 3);
        assert_eq!(cond_and_leave(&e), [(2, "x", 2)], "{e:?}");
        // An open block comment cuts the rest of the line; a note after `//` is cut.
        let js = "function f(x) {\n  if (x) log(); /* return\n  g(x);\n}\n";
        assert!(exits(Style::CLike, js, 3).is_empty());
        let js = "function f(k) {\n  if (this.#done) return;\n  g(k);\n}\n";
        let e = exits(Style::CLike, js, 3);
        assert_eq!(cond_and_leave(&e), [(2, "this.#done", 2)], "{e:?}");
        let js = "function f(k) {\n  if (a) return; // note: x\n  g(k);\n}\n";
        let e = exits(Style::CLike, js, 3);
        assert_eq!(cond_and_leave(&e), [(2, "a", 2)], "{e:?}");
        // With no known language `#` still starts a comment unless a `.` comes before it.
        let js = "function f(k) {\n  if (x) log(); # return\n  g(k);\n}\n";
        assert!(exits(Style::Unknown, js, 3).is_empty());
        assert_eq!(exits(Style::CLike, js, 3).len(), 1);
    }

    #[test]
    fn a_quote_that_does_not_close_on_the_line_is_a_plain_character() {
        let js = "function f(s) {\n  if (/\"/.test(s)) return;\n  g(s);\n}\n";
        let e = exits(Style::CLike, js, 3);
        assert_eq!(cond_and_leave(&e), [(2, "/\"/.test(s)", 2)], "{e:?}");
        let js = "function f(s) {\n  if (/\"/.test(s)) {\n    return;\n  }\n  g(s);\n}\n";
        let e = exits(Style::CLike, js, 5);
        assert_eq!(cond_and_leave(&e), [(2, "/\"/.test(s)", 3)], "{e:?}");
        let rs = "fn f() {\n    if f(&'a x) {\n        return;\n    }\n    w.remove(1);\n}\n";
        let e = exits(Style::CLike, rs, 5);
        assert_eq!(cond_and_leave(&e), [(2, "f(&'a x)", 3)], "{e:?}");
        // A quote that closes still hides its inside.
        let js = "function f(s) {\n  if (s == \"return\") log();\n  g(s);\n}\n";
        assert!(exits(Style::CLike, js, 3).is_empty());
    }

    #[test]
    fn a_condition_that_closes_at_the_indentation_of_its_if_finds_its_exit() {
        let py = "def r(self, k):\n    if (\n        a\n        and b\n    ):\n        return\n    del self._rows[k]\n";
        let e = exits(Style::Python, py, 7);
        assert_eq!(cond_and_leave(&e), [(2, "a and b", 6)], "{e:?}");
        let js = "function f(k) {\n  if (\n    a &&\n    b\n  ) {\n    return;\n  }\n  g(k);\n}\n";
        let e = exits(Style::CLike, js, 8);
        assert_eq!(cond_and_leave(&e), [(2, "a && b", 6)], "{e:?}");
        let rs = "fn f() {\n    if a\n        && b\n    {\n        return;\n    }\n    w.remove(1);\n}\n";
        let e = exits(Style::CLike, rs, 7);
        assert_eq!(cond_and_leave(&e), [(2, "a && b", 5)], "{e:?}");
        // A braceless body on the next line is the body; a line at the `if`'s indentation is not.
        let js = "function f(k) {\n  if (a)\n    return;\n  g(k);\n}\n";
        let e = exits(Style::CLike, js, 4);
        assert_eq!(cond_and_leave(&e), [(2, "a", 3)], "{e:?}");
        let js = "function f(k) {\n  if (a)\n    log();\n  return;\n  g(k);\n}\n";
        assert!(exits(Style::CLike, js, 5).is_empty());
        // The shown guard line is the joined condition.
        let g = guard_lines(py, 7, Some(1), Style::Python);
        assert_eq!(g, [(2, "if ( a and b ):".to_owned())], "{g:?}");
    }

    #[test]
    fn a_python_colon_with_no_space_ends_the_condition() {
        let py = "def r(self, k):\n    if x:return\n    del self._rows[k]\n";
        let e = exits(Style::Python, py, 3);
        assert_eq!(cond_and_leave(&e), [(2, "x", 2)], "{e:?}");
        let py = "def r(k):\n    for a in b:\n        if not a:break\n        del d[k]\n";
        let e = early_exit_blocks(py, 4, Some(1), Style::Python);
        assert_eq!(cond_and_leave(&e), [(3, "not a", 3)], "{e:?}");
        let py = "def r(self, k):\n    if (y := f()):\n        return\n    del self._rows[k]\n";
        let e = exits(Style::Python, py, 4);
        assert_eq!(cond_and_leave(&e), [(2, "y := f()", 3)], "{e:?}");
        let py = "def r(self, k):\n    if d[a:b]:return\n    del self._rows[k]\n";
        let e = exits(Style::Python, py, 3);
        assert_eq!(cond_and_leave(&e), [(2, "d[a:b]", 2)], "{e:?}");
    }
    #[test]
    fn the_style_follows_the_language_of_the_file() {
        assert_eq!(Style::of_path(Path::new("a/q.py")), Style::Python);
        assert_eq!(Style::of_path(Path::new("a/q.rs")), Style::CLike);
        assert_eq!(Style::of_path(Path::new("a/q.js")), Style::CLike);
        assert_eq!(Style::of_path(Path::new("a/q.txt")), Style::Unknown);
        let dir = tempfile::tempdir().unwrap();
        let py =
            "def r(self, k):\n    if len(buf) // 2 > cap:\n        return\n    del self._rows[k]\n";
        std::fs::write(dir.path().join("q.py"), py).unwrap();
        let e = early_exits_of(dir.path(), "q.py", 4);
        assert_eq!(cond_and_leave(&e), [(2, "len(buf) // 2 > cap", 3)], "{e:?}");
        let rs = "fn f(s: &str) {\n    if s == r#\"a b\"# {\n        return;\n    }\n    w.remove(1);\n}\n";
        std::fs::write(dir.path().join("q.rs"), rs).unwrap();
        let e = early_exits_of(dir.path(), "q.rs", 5);
        assert_eq!(cond_and_leave(&e), [(2, "s == r#\"a b\"#", 3)], "{e:?}");
        let g = guards_of(dir.path(), "q.rs", 3);
        assert_eq!(g, [(2, "if s == r#\"a b\"# {".to_owned())], "{g:?}");
    }
}
