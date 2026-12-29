//! Port of `wiwi/streaming/partial_json.py` — incremental JSON parser for
//! streaming tool-call arguments.
//!
//! Parses **incomplete** JSON streams so clients can render tool arguments
//! as they arrive, and **auto-repairs truncated JSON** at close time
//! (append missing `"`, `]`, `}`) instead of dropping args to `{}`. Never
//! raises on malformed or truncated input; returns the best-effort value
//! (`{}` as ultimate fallback).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::Value;

use crate::sse::py_isspace;

static HEAL_COUNTS: LazyLock<Mutex<BTreeMap<String, i64>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn heal_counts() -> &'static Mutex<BTreeMap<String, i64>> {
    &HEAL_COUNTS
}

// Test-build opt-in for the process-wide heal counters. Cargo's parallel
// harness runs sibling repair tests on other threads of this same process,
// and their `record_heal` writes leak into the reset-then-assert windows
// of the two heal-stats tests below (AUDIT #802). In test builds recording
// is per-thread opt-in (default off); production builds record
// unconditionally - everything in this block is `#[cfg(test)]`.
#[cfg(test)]
thread_local! {
    static RECORD_HEAL_STATS: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// RAII opt-in guard for `RECORD_HEAL_STATS`: the heal-stats tests hold
/// this alongside `HEAL_TEST_LOCK` so only their own repairs reach the
/// counters.
#[cfg(test)]
struct HealStatsRecorder;

#[cfg(test)]
impl HealStatsRecorder {
    fn enable() -> Self {
        RECORD_HEAL_STATS.with(|f| f.set(true));
        HealStatsRecorder
    }
}

#[cfg(test)]
impl Drop for HealStatsRecorder {
    fn drop(&mut self) {
        RECORD_HEAL_STATS.with(|f| f.set(false));
    }
}

/// Port of `_record_heal` — increment each distinct category by 1 per repair
/// attempt (never per occurrence).
fn record_heal(categories: &BTreeSet<String>) {
    if categories.is_empty() {
        return;
    }
    // AUDIT #802: in test builds only threads holding HealStatsRecorder
    // record (see RECORD_HEAL_STATS above), so parallel repair tests cannot
    // pollute the heal-stats assertions; production builds record
    // unconditionally.
    #[cfg(test)]
    if !RECORD_HEAL_STATS.with(|f| f.get()) {
        return;
    }
    let mut counts = heal_counts().lock();
    for cat in categories {
        *counts.entry(cat.clone()).or_insert(0) += 1;
    }
}

/// Port of `heal_stats` — snapshot of the process-wide repair counters.
pub fn heal_stats() -> BTreeMap<String, i64> {
    heal_counts().lock().clone()
}

/// Port of `reset_heal_stats` — clear the repair counters.
pub fn reset_heal_stats() {
    heal_counts().lock().clear();
}

/// Pairs that need closing when truncated.
fn closer_for(open: char) -> Option<char> {
    match open {
        '{' => Some('}'),
        '[' => Some(']'),
        '(' => Some(')'),
        _ => None,
    }
}

const QUOTE: char = '"';

/// Buffer cap (1 MiB) and repair-stack cap (4k) to bound memory and CPU on
/// pathological inputs. The cap is enforced in **characters** (a count
/// bound, not a strict byte limit).
pub const MAX_BUFFER_BYTES: usize = 1024 * 1024;
pub const MAX_REPAIR_DEPTH: usize = 4096;

const MAX_HEALED_CHARS: usize = MAX_BUFFER_BYTES * 2;

/// Maximum JSON container nesting accepted before we return a parse error.
/// Measured on this host's CPython 3.12.11: `json.loads` (C scanner) accepts up
/// to 9997 nested containers (`sys.getrecursionlimit()` is 1000). We disable
/// serde's 128 limit but still bound depth at 512 so serde's recursive
/// `Value` deserialization AND drop never overflow a 2 MiB tokio worker stack
/// (measured: 512 passes for nested arrays and objects on a 2 MiB debug thread,
/// while 768 nested objects / 1024 arrays overflow it).
const MAX_JSON_DEPTH: usize = 512;

/// `json.loads` equivalent over serde: no 128-container recursion cap, and
/// trailing non-whitespace data rejected (`de.end()`).
fn from_json_str<T: serde::de::DeserializeOwned>(s: &str) -> serde_json::Result<T> {
    let (mut depth, mut in_str, mut escaped) = (0usize, false, false);
    for b in s.bytes() {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' | b'[' => {
                depth += 1;
                if depth > MAX_JSON_DEPTH {
                    return Err(serde::de::Error::custom(
                        "JSON nesting exceeds Python limit",
                    ));
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    let mut de = serde_json::Deserializer::from_str(s);
    de.disable_recursion_limit();
    let v = T::deserialize(&mut de)?;
    de.end()?;
    Ok(v)
}

/// Scanner state — lets the parser resume the scan where the previous `feed`
/// stopped instead of rescanning the whole buffer (quadratic otherwise;
/// AUDIT #620).
#[derive(Debug, Clone)]
pub struct ScanState {
    pub stack: Vec<char>,
    pub in_string: bool,
    pub escaped: bool,
    pub prev_sig: char,
    pub open_idx: isize,
    pub open_is_key: bool,
    pub pos: usize,
    pub malformed: bool,
    pub root_done: bool,
    pub in_bare: bool,
    pub value_end: bool,
}

impl Default for ScanState {
    fn default() -> Self {
        Self {
            stack: Vec::new(),
            in_string: false,
            escaped: false,
            prev_sig: '\0',
            open_idx: -1,
            open_is_key: false,
            pos: 0,
            malformed: false,
            root_done: false,
            in_bare: false,
            value_end: false,
        }
    }
}

fn is_bare_break(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '\t'
            | '\n'
            | '\r'
            | '{'
            | '}'
            | '['
            | ']'
            | '"'
            | ','
            | ':'
            | ';'
            | '\''
            | '/'
            | '\\'
    )
}

/// Port of `_scan_into` — advance `st` over `text[st.pos..]`.
///
/// Starts at the byte offset already scanned instead of walking the buffer
/// from zero (`char_indices().skip_while` was O(buffer) on every feed).
fn scan_into(st: &mut ScanState, text: &str) {
    let start = st.pos.min(text.len());
    for (off, ch) in text[start..].char_indices() {
        let idx = (start + off) as isize;
        if st.in_string {
            if st.escaped {
                st.escaped = false;
                // Simple invalid escapes are healed by the repair pass; \u
                // validity is checked lazily only when a \u is present.
                if ch == '\''
                    || (ch != 'u' && !matches!(ch, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't'))
                {
                    st.malformed = true;
                }
            } else if ch == '\\' {
                st.escaped = true;
            } else if ch == QUOTE {
                st.in_string = false;
                st.prev_sig = ch;
                st.value_end = true;
                if st.stack.is_empty() {
                    st.root_done = true;
                }
            }
            if ch < ' ' {
                st.malformed = true;
            }
            continue;
        }
        if st.root_done {
            if !py_isspace(ch) {
                st.malformed = true;
            }
            continue;
        }
        if st.in_bare {
            if !py_isspace(ch) && ch >= ' ' && !is_bare_break(ch) {
                st.prev_sig = ch;
                continue;
            }
            st.in_bare = false;
            st.value_end = true;
            if st.stack.is_empty() {
                st.root_done = true;
                if !py_isspace(ch) {
                    st.malformed = true;
                }
                continue;
            }
        }
        // A completed value immediately followed by a new value/key with no
        // comma is the common missing-comma malformation.
        if st.value_end && !st.stack.is_empty() && !py_isspace(ch) {
            let top = *st.stack.last().expect("non-empty: guarded above");
            if top == ']' {
                if matches!(ch, '"' | '\'' | '{' | '[' | '-')
                    || ch.is_alphabetic()
                    || ch.is_ascii_digit()
                {
                    st.malformed = true;
                }
            } else if top == '}' && matches!(ch, '"' | '\'') {
                st.malformed = true;
            }
        }
        if ch == QUOTE {
            st.in_string = true;
            st.open_idx = idx;
            st.open_is_key =
                (st.prev_sig == '{' || st.prev_sig == ',') && st.stack.last() == Some(&'}');
            st.value_end = false;
        } else if closer_for(ch).is_some() {
            if st.stack.len() < MAX_REPAIR_DEPTH {
                if let Some(cl) = closer_for(ch) {
                    st.stack.push(cl);
                }
            }
            st.prev_sig = ch;
            st.value_end = false;
        } else if st.stack.last() == Some(&ch) {
            if st.prev_sig == ',' {
                st.malformed = true;
            }
            st.stack.pop();
            st.prev_sig = ch;
            if st.stack.is_empty() {
                st.root_done = true;
            } else {
                st.value_end = true;
            }
        } else if matches!(ch, '}' | ']' | ')') {
            st.malformed = true;
            st.prev_sig = ch;
        } else if ch == ',' {
            // In Python `prev_sig` starts as `""` and `"" in "{[,:"` is True,
            // so a leading comma before any token is also a leading comma.
            if st.prev_sig == '\0' || matches!(st.prev_sig, '{' | '[' | ',' | ':') {
                st.malformed = true; // duplicate / leading / post-colon comma
            }
            st.prev_sig = ch;
            st.value_end = false;
        } else if ch == ':' {
            st.prev_sig = ch;
            st.value_end = false;
        } else if ch == '\\' {
            st.malformed = true;
            st.prev_sig = ch;
            st.value_end = false;
        } else if ch == '/' {
            // A slash outside a string is only a comment (which still needs
            // healing) or stray garbage; flag it so the heal pass runs.
            st.malformed = true;
            st.prev_sig = ch;
            st.value_end = false;
        } else if ch < ' ' && !matches!(ch, ' ' | '\t' | '\n' | '\r') {
            st.malformed = true;
        } else if !py_isspace(ch) {
            st.in_bare = true;
            st.prev_sig = ch;
            st.value_end = false;
        } else if !matches!(ch, ' ' | '\t' | '\n' | '\r') {
            st.malformed = true;
        }
    }
    st.pos = text.len();
}

/// The `(stack, in_string, open_idx, open_is_key, malformed)` tuple the
/// repair reads.
pub type Scanned = (Vec<char>, bool, isize, bool, bool);

/// Port of `_scan_json` — track JSON nesting and string state in one pass.
pub fn scan_json(text: &str) -> Scanned {
    let mut st = ScanState::default();
    scan_into(&mut st, text);
    (
        st.stack,
        st.in_string,
        st.open_idx,
        st.open_is_key,
        st.malformed,
    )
}

/// JSON's only bare literals. A truncated one is unambiguous, so a
/// half-written `tru` can be *completed* instead of dropped.
fn partial_literal(tail: &str) -> Option<&'static str> {
    match tail {
        "t" | "tr" | "tru" => Some("true"),
        "f" | "fa" | "fal" | "fals" => Some("false"),
        "n" | "nu" | "nul" => Some("null"),
        _ => None,
    }
}

/// Port of `_tail_run` — byte start index of the maximal run of `chars`
/// ending at the tail. Linear, not a regex (which would be quadratic on long
/// runs) and allocation-free.
fn tail_run(text: &str, is_in: fn(char) -> bool) -> usize {
    let mut start = text.len();
    for (idx, ch) in text.char_indices().rev() {
        if is_in(ch) {
            start = idx;
        } else {
            break;
        }
    }
    start
}

/// Port of `_tail_u_escape` — linear `(\\+)u([0-9a-fA-F]{lo,hi})$` matcher.
/// Returns `(byte_start, backslash_count, hex_digits)`.
fn tail_u_escape(text: &str, lo: usize, hi: usize) -> Option<(usize, usize, String)> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut h = n;
    while h > 0 && n - h < hi && (bytes[h - 1] as char).is_ascii_hexdigit() {
        h -= 1;
    }
    if n - h < lo || h == 0 || bytes[h - 1] != b'u' {
        return None;
    }
    let u = h - 1;
    let mut s = u;
    while s > 0 && bytes[s - 1] == b'\\' {
        s -= 1;
    }
    if s == u {
        return None;
    }
    Some((s, u - s, text[h..].to_string()))
}

/// Port of `_trailing_string_start` — byte index of the opening quote of a
/// string that ends the text (the final quote must not be escaped by an odd
/// backslash run).
fn trailing_string_start(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.len() < 2 || bytes[bytes.len() - 1] != b'"' {
        return None;
    }
    let mut n_bs = 0;
    let mut i = bytes.len() as isize - 2;
    while i >= 0 && bytes[i as usize] == b'\\' {
        n_bs += 1;
        i -= 1;
    }
    if n_bs % 2 == 1 {
        return None; // the final quote is itself escaped
    }
    while i >= 0 {
        if bytes[i as usize] == b'"' {
            let mut j = i - 1;
            while j >= 0 && bytes[j as usize] == b'\\' {
                j -= 1;
            }
            if ((i - 1) - j) % 2 == 0 {
                return Some(i as usize);
            }
        }
        i -= 1;
    }
    None
}

fn is_letter(c: char) -> bool {
    c.is_ascii_alphabetic()
}

fn is_num_tail(c: char) -> bool {
    c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-')
}

/// Port of `_dangling_number_start` — byte start index of a number token that
/// cannot terminate: a trailing `.`, a bare exponent, or an exponent whose
/// sign arrived without its digits.
fn dangling_number_start(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || !matches!(bytes[bytes.len() - 1], b'.' | b'e' | b'E' | b'+' | b'-') {
        return None;
    }
    let mut i = tail_run(text, is_num_tail);
    // The token must start with a digit: skip leading non-digits of the run.
    while i < bytes.len() && !(bytes[i] as char).is_ascii_digit() {
        i += 1;
    }
    if i >= bytes.len() - 1 {
        return None;
    }
    Some(i)
}

/// Port of `_trim_incomplete_value` — cut a truncated JSON text back to its
/// last complete element. A half-written literal is *completed*; a trailing
/// comma, a lone sign, a dangling colon, a dangling key, and a number tail
/// that cannot terminate are *dropped* (AUDIT #482).
fn trim_incomplete_value(mut text: String, stack: &[char]) -> String {
    loop {
        // Drop trailing whitespace and separator/sign characters in one scan.
        let mut end = text.len();
        while let Some(ch) = text[..end].chars().next_back() {
            if py_isspace(ch) || matches!(ch, ',' | ':' | '+' | '-') {
                end -= ch.len_utf8();
            } else {
                break;
            }
        }
        if end != text.len() {
            text.truncate(end);
        }
        if text.is_empty() {
            return text;
        }
        // A number tail that cannot terminate must be tested BEFORE the
        // literal branch: an exponent's `e` is a letter, so a text ending
        // `1e` would otherwise look like a half-written literal.
        if let Some(start) = dangling_number_start(&text) {
            text.truncate(start);
            continue;
        }
        let start = tail_run(&text, is_letter);
        if start < text.len() {
            match partial_literal(&text[start..]) {
                Some(completion) => {
                    return format!("{}{}", &text[..start], completion);
                }
                None => return text, // true/false/null are already complete
            }
        }
        if text.ends_with(QUOTE) {
            if let Some(ts) = trailing_string_start(&text) {
                let before = text[..ts].trim_end_matches(py_isspace);
                // A complete string with nothing after it and no colon in
                // front is a KEY whose value never arrived. Only inside an
                // object: the same string inside an array is a finished value.
                if let Some(last) = before.chars().next_back() {
                    if (last == '{' || last == ',') && stack.last() == Some(&'}') {
                        text = before.to_string();
                        continue;
                    }
                }
            }
            return text;
        }
        return text;
    }
}

fn control_escape(ch: char) -> String {
    match ch {
        '\u{8}' => "\\b".to_string(),
        '\u{c}' => "\\f".to_string(),
        '\n' => "\\n".to_string(),
        '\r' => "\\r".to_string(),
        '\t' => "\\t".to_string(),
        _ => format!("\\u{:04x}", ch as u32),
    }
}

/// True when a `\uXXXX` escape is malformed or a lone surrogate. Simple
/// invalid escapes are already flagged by the scanner, so this only walks
/// backslash-u positions.
fn has_bad_unicode_escape(text: &str) -> bool {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    while i < n {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        if i + 1 < n && bytes[i + 1] == b'\\' {
            i += 2;
            continue;
        }
        if i + 1 < n && bytes[i + 1] == b'u' {
            if i + 6 > n || !bytes[i + 2..i + 6].iter().all(|c| c.is_ascii_hexdigit()) {
                return true;
            }
            let code = u32::from_str_radix(&text[i + 2..i + 6], 16).unwrap_or(0);
            if (0xD800..=0xDBFF).contains(&code) {
                if i + 12 > n
                    || bytes[i + 6] != b'\\'
                    || bytes[i + 7] != b'u'
                    || !bytes[i + 8..i + 12].iter().all(|c| c.is_ascii_hexdigit())
                {
                    return true;
                }
                let low = u32::from_str_radix(&text[i + 8..i + 12], 16).unwrap_or(0);
                if !(0xDC00..=0xDFFF).contains(&low) {
                    return true;
                }
                i += 12;
                continue;
            }
            if (0xDC00..=0xDFFF).contains(&code) {
                return true;
            }
            i += 6;
            continue;
        }
        i += 2;
    }
    false
}

fn needs_heal_hint(text: &str) -> bool {
    text.contains("NaN")
        || text.contains("Infinity")
        || text.contains('\'')
        || text.contains("//")
        || text.contains("/*")
        || text.contains(';')
        || text.contains("True")
        || text.contains("False")
        || text.contains("None")
        || text.contains("undefined")
}

/// Heal a single-quoted string starting at *start* into a JSON string.
fn consume_single_quoted(text: &str, start: usize, cats: &mut BTreeSet<String>) -> (String, usize) {
    let n = text.len();
    let mut out = String::new();
    out.push('"');
    let mut j = start + 1;
    while j < n {
        let ch = text[j..].chars().next().expect("j < n");
        if ch == '\'' {
            out.push('"');
            return (out, j + 1);
        }
        if ch == '"' {
            out.push_str("\\\"");
            j += 1;
        } else if ch == '\\' {
            if j + 1 >= n {
                j += 1;
                continue;
            }
            let nxt = text[j + 1..].chars().next().expect("j + 1 < n");
            if nxt == '\'' {
                out.push('\'');
                j += 2;
            } else if nxt == '"' {
                out.push_str("\\\"");
                j += 2;
            } else if nxt == '\\' {
                out.push_str("\\\\");
                j += 2;
            } else if matches!(nxt, 'b' | 'f' | 'n' | 'r' | 't') {
                out.push('\\');
                out.push(nxt);
                j += 2;
            } else if nxt == 'u'
                && j + 6 <= n
                && text.as_bytes()[j + 2..j + 6]
                    .iter()
                    .all(|c| c.is_ascii_hexdigit())
            {
                let code = u32::from_str_radix(&text[j + 2..j + 6], 16).unwrap_or(0);
                if (0xD800..=0xDBFF).contains(&code) {
                    if j + 12 <= n
                        && &text.as_bytes()[j + 6..j + 8] == b"\\u"
                        && text.as_bytes()[j + 8..j + 12]
                            .iter()
                            .all(|c| c.is_ascii_hexdigit())
                    {
                        let low = u32::from_str_radix(&text[j + 8..j + 12], 16).unwrap_or(0);
                        if (0xDC00..=0xDFFF).contains(&low) {
                            out.push_str(&text[j..j + 12]);
                            j += 12;
                        } else {
                            cats.insert("lone_surrogate".to_string());
                            j += 6;
                        }
                    } else {
                        cats.insert("lone_surrogate".to_string());
                        j += 6;
                    }
                } else if (0xDC00..=0xDFFF).contains(&code) {
                    cats.insert("lone_surrogate".to_string());
                    j += 6;
                } else {
                    out.push_str(&text[j..j + 6]);
                    j += 6;
                }
            } else {
                cats.insert("invalid_escape".to_string());
                out.push_str("\\\\");
                if nxt < ' ' {
                    out.push_str(&control_escape(nxt));
                } else {
                    out.push(nxt);
                }
                j += 1 + nxt.len_utf8();
            }
        } else if ch < ' ' {
            cats.insert("control_char".to_string());
            out.push_str(&control_escape(ch));
            j += 1;
        } else {
            out.push(ch);
            j += ch.len_utf8();
        }
    }
    out.push('"');
    (out, n)
}

/// Port of `_heal_json_text` — best-effort repair of malformed shapes real
/// model output produces: raw control chars in strings, invalid escapes,
/// lone surrogates, trailing/missing/duplicate commas, mismatched/extra
/// closers, trailing garbage, non-JSON control whitespace, Python literals,
/// comments, semicolons and single-quoted strings.
fn heal_json_text(text: &str, cats: &mut BTreeSet<String>) -> String {
    heal_json_text_with_limit(text, cats, MAX_HEALED_CHARS)
}

fn heal_json_text_with_limit(text: &str, cats: &mut BTreeSet<String>, max_healed: usize) -> String {
    let n = text.len();
    let mut out = String::with_capacity(text.len() + 8);
    // Python's budget counts Unicode characters (`len(piece)`), not UTF-8 bytes.
    let mut out_chars = 0usize;
    let mut counted_bytes = 0usize;
    let mut stack: Vec<char> = Vec::new();
    let mut in_string = false;
    let mut root_done = false;
    let mut last_value_end = false;
    let mut prev_sig: Option<char> = None;
    let mut i = 0usize;
    while i < n && !root_done {
        let ch = text[i..].chars().next().expect("i < n");
        if in_string {
            if ch == QUOTE {
                in_string = false;
                out.push('"');
                prev_sig = Some('"');
                last_value_end = true;
                if stack.is_empty() {
                    root_done = true;
                }
                i += 1;
            } else if ch == '\\' {
                if i + 1 >= n {
                    i += 1; // dangling backslash: drop it
                    continue;
                }
                let nxt = text[i + 1..].chars().next().expect("i + 1 < n");
                if nxt == 'u' {
                    if i + 6 <= n
                        && text.as_bytes()[i + 2..i + 6]
                            .iter()
                            .all(|c| c.is_ascii_hexdigit())
                    {
                        let code = u32::from_str_radix(&text[i + 2..i + 6], 16).unwrap_or(0);
                        if (0xD800..=0xDBFF).contains(&code) {
                            if i + 12 <= n
                                && &text.as_bytes()[i + 6..i + 8] == b"\\u"
                                && text.as_bytes()[i + 8..i + 12]
                                    .iter()
                                    .all(|c| c.is_ascii_hexdigit())
                            {
                                let low =
                                    u32::from_str_radix(&text[i + 8..i + 12], 16).unwrap_or(0);
                                if (0xDC00..=0xDFFF).contains(&low) {
                                    out.push_str(&text[i..i + 12]);
                                    i += 12;
                                } else {
                                    cats.insert("lone_surrogate".to_string());
                                    i += 6;
                                }
                            } else {
                                cats.insert("lone_surrogate".to_string());
                                i += 6; // lone high surrogate: drop
                            }
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            cats.insert("lone_surrogate".to_string());
                            i += 6; // lone low surrogate: drop
                        } else {
                            out.push_str(&text[i..i + 6]);
                            i += 6;
                        }
                    } else {
                        cats.insert("invalid_escape".to_string());
                        out.push_str("\\\\u"); // literal backslash + "u..."
                        i += 2;
                    }
                } else if matches!(nxt, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') {
                    out.push('\\');
                    out.push(nxt);
                    i += 2;
                } else if nxt == '\'' {
                    cats.insert("invalid_escape".to_string());
                    out.push('\''); // \' inside a double-quoted string
                    i += 2;
                } else {
                    cats.insert("invalid_escape".to_string());
                    out.push_str("\\\\"); // keep the backslash literally
                    if nxt < ' ' {
                        cats.insert("control_char".to_string());
                        out.push_str(&control_escape(nxt));
                    } else {
                        out.push(nxt);
                    }
                    i += 1 + nxt.len_utf8();
                }
            } else if ch < ' ' {
                cats.insert("control_char".to_string());
                out.push_str(&control_escape(ch));
                i += 1;
            } else {
                out.push(ch);
                i += ch.len_utf8();
            }
            out_chars += out[counted_bytes..].chars().count();
            counted_bytes = out.len();
            if out_chars > max_healed {
                record_heal(cats);
                return text.to_string();
            }
            continue;
        }
        if ch < ' ' {
            cats.insert("whitespace".to_string());
            out.push(' ');
            i += 1;
            out_chars += out[counted_bytes..].chars().count();
            counted_bytes = out.len();
            if out_chars > max_healed {
                record_heal(cats);
                return text.to_string();
            }
            continue;
        }
        if py_isspace(ch) {
            if matches!(ch, ' ' | '\t' | '\n' | '\r') {
                out.push(ch);
            } else {
                cats.insert("whitespace".to_string());
                out.push(' ');
            }
            i += ch.len_utf8();
            out_chars += out[counted_bytes..].chars().count();
            counted_bytes = out.len();
            if out_chars > max_healed {
                record_heal(cats);
                return text.to_string();
            }
            continue;
        }
        // Missing comma between two values/keys inside a container.
        if last_value_end && !stack.is_empty() {
            let top = *stack.last().expect("non-empty: guarded above");
            let starts_value = matches!(ch, '"' | '\'' | '{' | '[' | '-')
                || ch.is_alphabetic()
                || ch.is_ascii_digit();
            if (top == ']' && starts_value) || (top == '}' && matches!(ch, '"' | '\'')) {
                cats.insert("missing_comma".to_string());
                out.push(',');
                last_value_end = false;
            }
        }
        if ch == '"' {
            in_string = true;
            last_value_end = false;
            out.push('"');
            i += 1;
        } else if ch == '\'' {
            cats.insert("single_quote".to_string());
            let (sq, next_i) = consume_single_quoted(text, i, cats);
            out.push_str(&sq);
            i = next_i;
            prev_sig = Some('"');
            last_value_end = true;
            if stack.is_empty() {
                root_done = true;
            }
        } else if ch == '{' || ch == '[' {
            stack.push(if ch == '{' { '}' } else { ']' });
            out.push(ch);
            prev_sig = Some(ch);
            last_value_end = false;
            i += 1;
        } else if ch == '}' || ch == ']' {
            if stack.last() == Some(&ch) {
                stack.pop();
                out.push(ch);
            } else if stack.contains(&ch) {
                cats.insert("mismatched_closer".to_string());
                while stack.last() != Some(&ch) {
                    if let Some(c) = stack.pop() {
                        out.push(c);
                    }
                }
                stack.pop();
                out.push(ch);
            } else {
                cats.insert("mismatched_closer".to_string()); // unmatched extra closer
            }
            prev_sig = Some(ch);
            if stack.is_empty() {
                root_done = true;
            } else {
                last_value_end = true;
            }
            i += 1;
        } else if ch == ',' {
            let mut j = i + 1;
            while j < n {
                let c = text[j..].chars().next().expect("j < n");
                if py_isspace(c) {
                    j += c.len_utf8();
                } else if text[j..].starts_with("//") {
                    if let Some(pos) = text[j + 2..].find('\n') {
                        j = j + 2 + pos;
                    } else {
                        j = n;
                    }
                } else if text[j..].starts_with("/*") {
                    if let Some(pos) = text[j + 2..].find("*/") {
                        j = j + 2 + pos + 2;
                    } else {
                        j = n;
                    }
                } else {
                    break;
                }
            }
            let next_ch = if j < n {
                text[j..].chars().next()
            } else {
                None
            };
            let trailing = match next_ch {
                Some(c) => c == '}' || c == ']',
                None => true,
            };
            // Python `prev_sig` starts as `""`, and `"" in "{[,:"` is True.
            let prev_bad = prev_sig.is_none()
                || matches!(prev_sig, Some('{') | Some('[') | Some(',') | Some(':'));
            if trailing || prev_bad {
                cats.insert("comma".to_string());
                i += 1; // trailing / duplicate / leading comma
            } else {
                out.push(',');
                prev_sig = Some(',');
                last_value_end = false;
                i += 1;
            }
        } else if ch == ':' {
            out.push(':');
            prev_sig = Some(':');
            last_value_end = false;
            i += 1;
        } else if ch == ';' {
            cats.insert("semicolon".to_string());
            i += 1;
        } else if ch == '/' {
            if i + 1 < n && matches!(text.as_bytes()[i + 1], b'/' | b'*') {
                cats.insert("comment".to_string());
                if text.as_bytes()[i + 1] == b'/' {
                    if let Some(pos) = text[i + 2..].find('\n') {
                        i = i + 2 + pos;
                    } else {
                        i = n;
                    }
                } else if let Some(pos) = text[i + 2..].find("*/") {
                    i = i + 2 + pos + 2;
                } else {
                    i = n;
                }
            } else {
                cats.insert("stray_slash".to_string());
                i += 1; // stray slash outside a string
            }
        } else if ch == '\\' {
            cats.insert("stray_backslash".to_string());
            i += 1; // stray backslash outside a string
        } else {
            let mut j = i;
            while j < n {
                let c = text[j..].chars().next().expect("j < n");
                if py_isspace(c) || c < ' ' || is_bare_break(c) {
                    break;
                }
                j += c.len_utf8();
            }
            let token = &text[i..j];
            match token {
                "NaN" | "Infinity" | "-Infinity" => {
                    cats.insert("non_finite".to_string());
                    out.push_str("null");
                }
                "None" | "undefined" => {
                    cats.insert("python_literal".to_string());
                    out.push_str("null");
                }
                "True" => {
                    cats.insert("python_literal".to_string());
                    out.push_str("true");
                }
                "False" => {
                    cats.insert("python_literal".to_string());
                    out.push_str("false");
                }
                _ => out.push_str(token),
            }
            prev_sig = token.chars().next_back().or(Some(ch));
            last_value_end = true;
            i = j;
            if stack.is_empty() {
                root_done = true;
            }
        }
        out_chars += out[counted_bytes..].chars().count();
        counted_bytes = out.len();
        if out_chars > max_healed {
            record_heal(cats);
            return text.to_string();
        }
    }
    if in_string {
        out.push('"');
    }
    if i < n && text[i..].chars().any(|c| !py_isspace(c)) {
        cats.insert("trailing_garbage".to_string());
    }
    record_heal(cats);
    out
}

/// Port of `_repair_truncated_json` — append missing closing characters for
/// truncated JSON. Tracks nesting depth and string state, then appends
/// whatever closers are needed to produce valid JSON. The tail is also
/// trimmed of a half-written token first (AUDIT #482), and a cut inside a
/// *key* drops the pair rather than closing a key that can never be given a
/// value.
pub fn repair_truncated_json(text: &str, scanned: Option<Scanned>) -> String {
    repair_truncated_json_with_cats(text, scanned, &mut BTreeSet::new())
}

fn repair_truncated_json_with_cats(
    text: &str,
    scanned: Option<Scanned>,
    cats: &mut BTreeSet<String>,
) -> String {
    let (base, scanned_val) = match scanned {
        Some(s) => (text, s),
        None => {
            let t = match text.strip_prefix('\u{feff}') {
                Some(rest) => {
                    cats.insert("bom".to_string());
                    rest.trim_start_matches(py_isspace)
                }
                None => text,
            };
            (t, scan_json(t))
        }
    };
    let (stack, mut in_string, open_idx, mut open_is_key, malformed) = scanned_val;
    let mut text = base.to_string();
    // A stream cut mid-key (`{"qu`) has no value to keep: closing the key's
    // quote yields `{"qu"}`, which is not JSON either, so drop the pair and
    // re-scan. Each pass strictly shortens the text, so this terminates.
    while in_string && open_is_key {
        let cut = (open_idx.max(0) as usize).min(text.len());
        text.truncate(cut);
        let trimmed = text.trim_end_matches(py_isspace).len();
        text.truncate(trimmed);
        // No rescan needed: the text before the key's opening quote ends
        // outside a string, and string contents never touch the stack
        // (AUDIT #620).
        in_string = false;
        open_is_key = false;
        let _ = open_idx;
    }
    let mut suffix = String::new();
    if in_string {
        // Unterminated string. An ODD trailing backslash run means the last
        // backslash is a dangling escape, so strip that final backslash
        // first. An even run is escaped backslashes and is safe to leave.
        let n_bs = text
            .as_bytes()
            .iter()
            .rev()
            .take_while(|&&b| b == b'\\')
            .count();
        if n_bs % 2 == 1 {
            text.pop();
        }
        // An incomplete `\uXXXX` unicode escape likewise cannot be closed
        // cleanly. Escape-aware: only an ODD backslash run before the `u`
        // means the final backslash opens a real `\u` escape.
        if let Some((start, bs_len, _hex)) = tail_u_escape(&text, 0, 3) {
            if bs_len % 2 == 1 {
                let keep = start + bs_len - 1;
                text.truncate(keep);
            }
        }
        // A *complete* \uXXXX escape at the tail may still be half of a
        // surrogate pair whose low half never arrived (AUDIT #139). Strip
        // the dangling escape instead — a partial pair is unusable either
        // way, and dropping it leaves valid, encodable JSON.
        if let Some((start, bs_len, hex)) = tail_u_escape(&text, 4, 4) {
            if bs_len % 2 == 1 {
                // Drop only the one fresh backslash that opens the escape.
                let keep = "\\".repeat(bs_len - 1);
                if let Ok(code) = u32::from_str_radix(&hex, 16) {
                    if (0xD800..=0xDBFF).contains(&code) {
                        // High surrogate: its low half would follow it, so a
                        // high surrogate at the tail is always dangling.
                        let prefix = text[..start].to_string();
                        text = format!("{}{}", prefix, keep);
                    } else if (0xDC00..=0xDFFF).contains(&code) {
                        // Low surrogate: only valid when a high surrogate
                        // escape immediately precedes it, and the predecessor
                        // must be a *real* escape too (AUDIT #193).
                        let prefix = text[..start].to_string();
                        let prev = tail_u_escape(&prefix, 4, 4);
                        let valid = prev
                            .and_then(|(_ps, pbs_len, phex)| {
                                let code = u32::from_str_radix(&phex, 16).ok()?;
                                if pbs_len % 2 == 1 && (0xD800..=0xDBFF).contains(&code) {
                                    Some(true)
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(false);
                        if !valid {
                            text = format!("{}{}", prefix, keep);
                        }
                    }
                }
            }
        }
        suffix.push(QUOTE);
    } else {
        text = trim_incomplete_value(text, &stack);
    }
    // Close open containers in reverse order.
    for c in stack.iter().rev() {
        suffix.push(*c);
    }
    let result = text + &suffix;
    if malformed
        || (result.contains("\\u") && has_bad_unicode_escape(&result))
        || needs_heal_hint(&result)
    {
        heal_json_text(&result, cats)
    } else {
        record_heal(cats);
        result
    }
}

/// Port of `parse_repaired_json` — repair/heal *text* and parse it into any
/// JSON value. Returns `None` when even the healed text is unparseable.
pub fn parse_repaired_json(text: &str) -> Option<Value> {
    if text.trim_matches(py_isspace).is_empty() {
        return None;
    }
    let repaired = repair_truncated_json(text, None);
    from_json_str::<Value>(&repaired).ok()
}

/// Port of `repair_to_object` — repair/heal *text* and return it as a JSON
/// object, or `None` when it cannot be parsed into one. Logs repair category
/// names and character count (never the payload) at debug level when healed.
pub fn repair_to_object(text: &str) -> Option<serde_json::Map<String, Value>> {
    if text.trim_matches(py_isspace).is_empty() {
        return None;
    }
    let mut cats = BTreeSet::new();
    let repaired = repair_truncated_json_with_cats(text, None, &mut cats);
    match from_json_str::<Value>(&repaired) {
        Ok(Value::Object(map)) => {
            if !cats.is_empty() {
                let categories: Vec<&String> = cats.iter().collect();
                tracing::debug!(
                    categories = ?categories,
                    chars = text.chars().count(),
                    "tool_args_repaired"
                );
            }
            Some(map)
        }
        _ => None,
    }
}

/// Port of `parse_partial` — parse potentially-incomplete JSON. Returns
/// `(value, complete)`. Never raises on truncated or malformed input;
/// returns `({}, false)` as the ultimate fallback.
pub fn parse_partial(text: &str, scanned: Option<Scanned>) -> (Value, bool) {
    let empty = serde_json::Map::new();
    if text.trim_matches(py_isspace).is_empty() {
        return (Value::Object(empty), false);
    }
    // Strip LEADING whitespace only: trailing whitespace inside an
    // unterminated string is content, and stripping it lost those spaces from
    // the streamed partial view and `finalize()`.
    let mut text = text.trim_start_matches(py_isspace);
    let scanned_val = match scanned {
        Some(s) => s,
        None => {
            if let Some(rest) = text.strip_prefix('\u{feff}') {
                text = rest.trim_start_matches(py_isspace);
                if text.is_empty() {
                    return (Value::Object(serde_json::Map::new()), false);
                }
            }
            scan_json(text)
        }
    };
    let (stack, in_string, _, _, malformed) = &scanned_val;
    // An unbalanced container, an open string, or a shape the scanner already
    // flagged cannot be strict JSON, so skip the doomed whole-buffer parse on
    // the streaming hot path.
    if stack.is_empty() && !*in_string && !*malformed {
        if let Ok(v) = from_json_str::<Value>(text) {
            return (v, true);
        }
    }
    let repaired = repair_truncated_json(text, Some(scanned_val));
    match from_json_str::<Value>(&repaired) {
        Ok(v) => (v, false),
        Err(_) => (Value::Object(serde_json::Map::new()), false),
    }
}

/// Port of `PartialJSONParser` — stateful accumulator for streaming JSON
/// tool-call arguments. Call `feed` with each fragment as it arrives; call
/// `finalize` when the tool call closes to get the repaired final value. The
/// internal buffer is bounded by `MAX_BUFFER_BYTES`.
#[derive(Debug)]
pub struct PartialJSONParser {
    buf: String,
    buf_chars: usize,
    scan: ScanState,
    last_value: Value,
    last_parse: Option<Instant>,
    min_interval: Option<Duration>,
}

impl Default for PartialJSONParser {
    fn default() -> Self {
        Self::new()
    }
}

impl PartialJSONParser {
    pub fn new() -> Self {
        Self {
            buf: String::new(),
            buf_chars: 0,
            scan: ScanState::default(),
            last_value: Value::Object(serde_json::Map::new()),
            last_parse: None,
            min_interval: None,
        }
    }

    /// Like [`Self::new`], but skips whole-buffer reparses closer together
    /// than `ms` milliseconds. The scanner still advances, so `finalize` is
    /// unaffected; default is no throttle (exact partial value per feed).
    pub fn with_min_interval_ms(ms: f64) -> Self {
        let mut p = Self::new();
        p.min_interval = Some(Duration::from_secs_f64(ms.max(0.0) / 1000.0));
        p
    }

    /// The scan of `buf.strip()`, resumed from the last feed. Leading
    /// whitespace is never inside a string, so stripping it only shifts
    /// `open_idx`. Advances the stored scan state in place (the old
    /// clone-then-scan left `self.scan.pos` at 0 and rescanned the whole
    /// buffer on every feed — quadratic in the argument size).
    fn scanned(&mut self) -> Scanned {
        scan_into(&mut self.scan, &self.buf);
        let lead = self.buf.len() - self.buf.trim_start_matches(py_isspace).len();
        let idx = if self.scan.open_idx >= 0 {
            self.scan.open_idx - lead as isize
        } else {
            -1
        };
        (
            self.scan.stack.clone(),
            self.scan.in_string,
            idx,
            self.scan.open_is_key,
            self.scan.malformed,
        )
    }

    fn parse(&mut self) -> Value {
        let scanned = self.scanned();
        if let Some(interval) = self.min_interval {
            if let Some(last) = self.last_parse {
                if last.elapsed() < interval {
                    return self.last_value.clone();
                }
            }
            self.last_parse = Some(Instant::now());
        }
        let value = parse_partial(&self.buf, Some(scanned)).0;
        self.last_value = value.clone();
        value
    }

    /// Accumulate `fragment` and return the best-effort parsed value. Once
    /// the buffer reaches the cap, further fragments replace the tail of
    /// the buffer rather than appending.
    pub fn feed(&mut self, fragment: &str) -> Value {
        let mut frag = fragment;
        if frag.starts_with('\u{feff}') && self.buf.trim_matches(py_isspace).is_empty() {
            frag = frag.trim_start_matches('\u{feff}');
        }
        if frag.is_empty() {
            return self.last_value.clone();
        }
        let frag_chars = frag.chars().count();
        if frag_chars >= MAX_BUFFER_BYTES {
            let tail: String = frag
                .chars()
                .rev()
                .take(MAX_BUFFER_BYTES)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            self.buf = tail;
            self.buf_chars = MAX_BUFFER_BYTES;
            self.scan = ScanState::default();
        } else {
            self.buf.push_str(frag);
            self.buf_chars += frag_chars;
            if self.buf_chars > MAX_BUFFER_BYTES {
                let overflow = self.buf_chars - MAX_BUFFER_BYTES;
                let byte_idx = self
                    .buf
                    .char_indices()
                    .nth(overflow)
                    .map(|(i, _)| i)
                    .unwrap_or(self.buf.len());
                self.buf.drain(..byte_idx);
                self.buf_chars = MAX_BUFFER_BYTES;
                self.scan = ScanState::default(); // head moved: indices stale
            }
        }
        self.parse()
    }

    /// Repair and parse the accumulated buffer. Always returns an object.
    pub fn finalize(&mut self) -> Value {
        if self.buf.trim_matches(py_isspace).is_empty() {
            return Value::Object(serde_json::Map::new());
        }
        let scanned = self.scanned();
        let repaired =
            repair_truncated_json(self.buf.trim_start_matches(py_isspace), Some(scanned));
        match from_json_str::<Value>(&repaired) {
            Ok(v) if v.is_object() => v,
            Ok(v) => serde_json::json!({"value": v}),
            Err(_) => Value::Object(serde_json::Map::new()),
        }
    }

    /// The accumulated raw string so far.
    pub fn raw(&self) -> &str {
        &self.buf
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.buf_chars = 0;
        self.scan = ScanState::default();
        self.last_value = Value::Object(serde_json::Map::new());
        self.last_parse = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_closes_containers() {
        assert_eq!(
            repair_truncated_json(r#"{"a": [1, 2"#, None),
            r#"{"a": [1, 2]}"#
        );
        assert_eq!(repair_truncated_json(r#"{"a": "b"#, None), r#"{"a": "b"}"#);
    }

    #[test]
    fn repair_trims_half_written_tokens() {
        // Mid-separator (AUDIT #482 cases).
        assert_eq!(repair_truncated_json(r#"{"a": 1,"#, None), r#"{"a": 1}"#);
        // Mid-key.
        assert_eq!(repair_truncated_json(r#"{"b":"#, None), r#"{}"#);
        // Mid-literal completes (only outside a string).
        assert_eq!(
            repair_truncated_json(r#"{"a": tru"#, None),
            r#"{"a": true}"#
        );
        // Mid-number drops the dangling token, and the passes above then
        // drop the key that owned it — the honest answer (no invented value).
        assert_eq!(repair_truncated_json(r#"{"n": 1."#, None), r#"{}"#);
    }

    #[test]
    fn repair_handles_escape_runs_and_surrogates() {
        // Odd trailing backslash run is a dangling escape.
        assert_eq!(repair_truncated_json(r#"{"a": "x\"#, None), r#"{"a": "x"}"#);
        // Partial \u escape: strip the fresh backslash + hex tail, then close.
        assert_eq!(
            repair_truncated_json(r#"{"a": "\u00e"#, None),
            r#"{"a": ""}"#
        );
        // Dangling high surrogate escape is stripped (AUDIT #139).
        let r = repair_truncated_json(r#"{"a": "x\uD83D"#, None);
        assert!(!r.contains("\\uD83D"), "surrogate must be stripped: {r}");
        let v: Value = serde_json::from_str(&r).unwrap();
        assert_eq!(v["a"], "x");
    }

    #[test]
    fn parse_partial_never_raises() {
        let (v, complete) = parse_partial("", None);
        assert!(!complete);
        assert!(v.is_object());
        let (v, complete) = parse_partial(r#"{"a": 1}"#, None);
        assert!(complete);
        assert_eq!(v["a"], 1);
        let (v, complete) = parse_partial(r#"{"a": 1, "b": "tru"#, None);
        assert!(!complete);
        assert_eq!(v["a"], 1);
        // The trailing tru is inside an OPEN string, so repair closes the
        // quote: it becomes the string value "tru" (literal completion only
        // applies outside strings).
        assert_eq!(v["b"], "tru");
        // A mid-literal OUTSIDE a string is completed.
        let (v, complete) = parse_partial(r#"{"a": 1, "b": tru"#, None);
        assert!(!complete);
        assert_eq!(v["b"], true);
    }

    #[test]
    fn parser_feed_and_finalize() {
        let mut p = PartialJSONParser::new();
        p.feed(r#"{"city": "San"#);
        p.feed(r#" Francisco", "temp": 21"#);
        let v = p.finalize();
        assert_eq!(v["city"], "San Francisco");
        assert_eq!(v["temp"], 21);
        // finalize always returns an object.
        let mut p2 = PartialJSONParser::new();
        p2.feed("[1, 2");
        let v2 = p2.finalize();
        assert_eq!(v2["value"][0], 1);
        assert_eq!(v2["value"][1], 2);
        p2.reset();
        assert_eq!(p2.raw(), "");
    }

    #[test]
    fn buffer_cap_bounded() {
        let mut p = PartialJSONParser::new();
        let huge = "x".repeat(MAX_BUFFER_BYTES + 100);
        p.feed(&huge);
        assert!(p.buf.chars().count() <= MAX_BUFFER_BYTES);
    }

    #[test]
    fn repair_heals_malformed_shapes() {
        let parse = |src: &str| -> Value {
            let r = repair_truncated_json(src, None);
            serde_json::from_str(&r).unwrap_or_else(|e| panic!("unparseable {src:?} -> {r:?}: {e}"))
        };
        assert_eq!(parse(r#"{"a": 1,}"#)["a"], 1);
        assert_eq!(parse(r#"{"a": [1, 2,]}"#)["a"][1], 2);
        assert_eq!(parse(r#"{"a": [1,, 2]}"#)["a"][1], 2);
        assert_eq!(parse("{\"a\": \"line1\nline2\"}")["a"], "line1\nline2");
        assert_eq!(parse("{\"a\": \"tab\there\"}")["a"], "tab\there");
        let v = parse(r#"{"a": "it\'s", "re": "\d+"}"#);
        assert_eq!(v["a"], "it's");
        assert_eq!(v["re"], r"\d+");
        assert_eq!(parse(r#"{"a": "\uZZZZ"}"#)["a"], r"\uZZZZ");
        assert_eq!(parse(r#"{"a": [1, 2}"#)["a"][1], 2);
        assert_eq!(parse(r#"{"a": 1}} extra"#)["a"], 1);
        assert_eq!(parse("\u{feff}{\"a\": 1}")["a"], 1);
        assert_eq!(parse(r#"{"a": [1, 2,}"#)["a"][1], 2);
    }

    #[test]
    fn parser_heals_malformed_input() {
        let mut p = PartialJSONParser::new();
        p.feed(r#"{"a": [1, 2"#);
        p.feed(",]}");
        assert_eq!(p.finalize()["a"][1], 2);

        let mut bom = PartialJSONParser::new();
        bom.feed("\u{feff}{\"a\": 1}");
        assert_eq!(bom.finalize()["a"], 1);
    }

    #[test]
    fn golden_corpus_matches_parse_partial() {
        let raw = include_str!("../../../../tests/fixtures/partial_json_corpus.json");
        let cases: Vec<Value> = serde_json::from_str(raw).unwrap();
        for case in cases {
            let input = case["input"].as_str().unwrap();
            let expected = &case["expected"];
            let complete = case
                .get("complete")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (value, got_complete) = parse_partial(input, None);
            assert_eq!(&value, expected, "input={input:?}");
            assert_eq!(got_complete, complete, "input={input:?}");
        }
    }

    #[test]
    fn repair_to_object_and_parse_repaired_json() {
        assert_eq!(repair_to_object(r#"{"a": 1 "b": 2}"#).unwrap()["b"], 2);
        assert!(repair_to_object("not json").is_none());
        assert_eq!(
            parse_repaired_json("123 abc").unwrap(),
            serde_json::json!(123)
        );
        assert!(parse_repaired_json("").is_none());
    }

    #[test]
    fn parse_partial_preserves_trailing_spaces_in_open_string() {
        let (v, complete) = parse_partial(r#"{"a": "hello  "#, None);
        assert!(!complete);
        assert_eq!(v["a"], "hello  ");
        let mut p = PartialJSONParser::new();
        p.feed(r#"{"a": "hello  "#);
        p.feed(r#"world"}"#);
        assert_eq!(p.finalize()["a"], "hello  world");
        let (v, complete) = parse_partial("{\"a\": 1}   \n", None);
        assert!(complete);
        assert_eq!(v["a"], 1);
    }

    #[test]
    fn parser_throttle_caches_between_feeds() {
        let mut p = PartialJSONParser::with_min_interval_ms(10_000.0);
        assert_eq!(p.feed(r#"{"a": 1"#)["a"], 1);
        // Second feed inside the interval returns the cached value.
        assert!(p.feed(r#", "b": 2"#).get("b").is_none());
        assert_eq!(p.finalize()["b"], 2);
    }

    #[test]
    fn repair_drops_lone_surrogate_and_keeps_pair() {
        assert_eq!(parse_repaired_json(r#"{"a": "\ud800"}"#).unwrap()["a"], "");
        assert_eq!(
            parse_repaired_json(r#"{"a": "\ud83d\ude00"}"#).unwrap()["a"],
            "\u{1F600}"
        );
    }

    #[test]
    fn py_isspace_info_separators_match_python_scan_and_heal() {
        // Python `str.isspace()` includes U+001C..U+001F; before the fix they
        // entered `in_bare` and corrupted key detection or comma lookahead.
        assert_eq!(
            parse_repaired_json("{\"name\": \"test\", \"args\": {\u{1c}\"x\": 1.25e-"),
            Some(serde_json::json!({"name": "test", "args": {}}))
        );
        assert_eq!(
            parse_repaired_json("{\"a\": [1,; 2,\u{1c} ], \"b\": {\"c\": true, \"d\": null"),
            Some(serde_json::json!({"a": [1, 2], "b": {"c": true, "d": null}}))
        );
        assert_eq!(
            parse_repaired_json("'667E1:\u{1c}\r\n"),
            Some(serde_json::json!("667E1"))
        );
        assert_eq!(
            parse_repaired_json("{\"name\": \"test\", \u{1c}}}\"args\": {\"x\": 1.25e-3, \"y\": [false, tru, nul]}}"),
            Some(serde_json::json!({"name": "test"}))
        );
    }

    #[test]
    fn leading_comma_matches_python_empty_prev_sig_membership() {
        // In Python `prev_sig` starts as `""`, and `"" in "{[,:"` is True:
        // a leading comma at offset 0 sets `malformed` and is dropped by heal.
        assert!(scan_json(",1").4);
        assert_eq!(parse_repaired_json(",0'7"), Some(serde_json::json!(0)));
        assert_eq!(parse_partial(",0'7", None), (serde_json::json!(0), false));
        assert_eq!(
            parse_repaired_json(",\"a\": [.,' 2, 3]"),
            Some(serde_json::json!("a"))
        );
    }

    static HEAL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn heal_stats_match_python_differential_table() {
        let _guard = HEAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _rec = HealStatsRecorder::enable();
        // Differential expectations from Python `repair_to_object` +
        // `heal_stats()` (one fresh reset per input).
        let cases: &[(&str, &[(&str, i64)])] = &[
            (r#"{"a": 1}"#, &[]),
            (r#"{"a": [1, 2"#, &[]),
            (r#"{'a': 'b', 'c': 'd'}"#, &[("single_quote", 1)]),
            (r#"{"a": 1,, "b": 2,}"#, &[("comma", 1)]),
            (r#"{"a": NaN, "b": NaN}"#, &[("non_finite", 1)]),
            (r#"{"a": True, "b": None}"#, &[("python_literal", 1)]),
            (r#"{"a": "x\dy", "b": "it's"}"#, &[("invalid_escape", 1)]),
            ("{\"a\": \"line1\nline2\ttab\"}", &[("control_char", 1)]),
            (
                "// comment\n{\"a\": 1 /* c */};",
                &[("comment", 1), ("trailing_garbage", 1), ("whitespace", 1)],
            ),
            ("\u{feff}{\"a\": 1}", &[("bom", 1)]),
            ("\u{feff}{\"a\": 1,}", &[("bom", 1), ("comma", 1)]),
            (r#"{"a": "\ud800"}"#, &[("lone_surrogate", 1)]),
            (r#"{"a": 1} trailing"#, &[("trailing_garbage", 1)]),
            (r#"[1 2]"#, &[("missing_comma", 1)]),
        ];
        for (input, expected) in cases {
            reset_heal_stats();
            repair_to_object(input);
            let expected_map: BTreeMap<String, i64> = expected
                .iter()
                .map(|(k, v)| ((*k).to_string(), *v))
                .collect();
            assert_eq!(heal_stats(), expected_map, "input={input:?}");
        }
        reset_heal_stats();
    }

    #[test]
    fn heal_budget_counts_characters_not_utf8_bytes() {
        let _guard = HEAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Healed output `"éé"` is 4 Unicode characters but 8 UTF-8 bytes.
        let mut cats = BTreeSet::new();
        assert_eq!(heal_json_text_with_limit("'éé'", &mut cats, 4), "\"éé\"");
        let mut cats = BTreeSet::new();
        assert_eq!(heal_json_text_with_limit("'éé'", &mut cats, 3), "'éé'");
    }

    #[test]
    fn deep_json_parses_up_to_bounded_limit_and_rejects_deeper() {
        // Default tokio worker stack (2 MiB): both parse and Value drop must
        // stay safe at MAX_JSON_DEPTH for arrays and objects alike.
        let worker = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let at_limit = format!(
                    "{}1{}",
                    "[".repeat(MAX_JSON_DEPTH),
                    "]".repeat(MAX_JSON_DEPTH)
                );
                assert!(parse_repaired_json(&at_limit).is_some());
                assert!(parse_partial(&at_limit, None).1);

                let obj_limit = format!(
                    "{}1{}",
                    "{\"a\":".repeat(MAX_JSON_DEPTH),
                    "}".repeat(MAX_JSON_DEPTH)
                );
                assert!(parse_repaired_json(&obj_limit).is_some());
                assert!(repair_to_object(&obj_limit).is_some());

                let over = format!(
                    "{}1{}",
                    "[".repeat(MAX_JSON_DEPTH + 1),
                    "]".repeat(MAX_JSON_DEPTH + 1)
                );
                assert!(parse_repaired_json(&over).is_none());
                assert!(!parse_partial(&over, None).1);
            })
            .unwrap();
        worker.join().unwrap();

        // Brackets inside strings must not count toward nesting depth.
        let brackets = "{\"s\":\"".to_string() + &"[".repeat(500) + "\"}";
        assert!(parse_repaired_json(&brackets).is_some());
        // Trailing non-whitespace data is rejected like json.loads.
        assert!(from_json_str::<Value>("{\"a\":1} {\"b\":2}").is_err());
    }

    #[test]
    fn repair_to_object_emits_tool_args_repaired_debug_event() {
        use std::sync::{Arc, Mutex};
        use tracing::field::{Field, Visit};
        use tracing::subscriber::set_default;

        #[derive(Default)]
        struct Capture(Arc<Mutex<Vec<String>>>);
        struct Visitor(Vec<String>);
        impl Visit for Visitor {
            fn record_str(&mut self, field: &Field, value: &str) {
                self.0.push(format!("{}={value}", field.name()));
            }
            fn record_u64(&mut self, field: &Field, value: u64) {
                self.0.push(format!("{}={value}", field.name()));
            }
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.0.push(format!("{}={value:?}", field.name()));
            }
        }
        impl tracing::Subscriber for Capture {
            fn register_callsite(
                &self,
                _metadata: &'static tracing::Metadata<'static>,
            ) -> tracing::subscriber::Interest {
                tracing::subscriber::Interest::always()
            }

            fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
                metadata.level() <= &tracing::Level::DEBUG
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                let mut v = Visitor(Vec::new());
                event.record(&mut v);
                self.0.lock().unwrap().push(format!(
                    "{} {}",
                    event.metadata().name(),
                    v.0.join(" ")
                ));
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }

        let events = Arc::new(Mutex::new(Vec::new()));
        {
            let _guard = set_default(Capture(Arc::clone(&events)));
            // AUDIT #803: a callsite's interest is cached at its first
            // fire, and with a single registered dispatcher the evaluation
            // runs against the firing thread's default (tracing-core
            // Rebuilder::JustOne). A parallel test firing this callsite for
            // the first time inside the window after set_default therefore
            // caches Interest::never against its own thread's NoSubscriber.
            // Re-evaluate here, where Capture is the default.
            tracing::callsite::rebuild_interest_cache();
            assert!(repair_to_object("{'é': 1}").is_some());
            assert!(repair_to_object("{\"a\": 1}").is_some());
        }
        let got = events.lock().unwrap();
        assert_eq!(got.len(), 1, "only the healed parse logs: {got:?}");
        assert!(
            got[0].contains("message=tool_args_repaired"),
            "{:?}",
            got[0]
        );
        assert!(got[0].contains("single_quote"), "{:?}", got[0]);
        assert!(
            got[0].contains("chars=8"),
            "8 chars not 9 bytes: {:?}",
            got[0]
        );
    }

    #[test]
    fn heal_stats_overflow_records_once() {
        let _guard = HEAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _rec = HealStatsRecorder::enable();
        reset_heal_stats();
        // Exceed a tiny injected heal budget while accumulating categories.
        let src = r#"{'a': 1, 'b': 2, 'c': 3, 'd': 4}"#;
        let out = heal_json_text_with_limit(src, &mut BTreeSet::new(), 4);
        assert_eq!(out, src, "overflow returns original unhealed text");
        let once = heal_stats();
        assert!(once.contains_key("single_quote"));
        assert!(once.values().all(|&v| v == 1), "recorded once: {once:?}");

        // Non-overflow path with same categories increments each key once more.
        let mut cats = BTreeSet::new();
        heal_json_text(src, &mut cats);
        let twice: BTreeMap<String, i64> = once.keys().map(|k| (k.clone(), 2)).collect();
        assert_eq!(heal_stats(), twice);
        reset_heal_stats();
    }
}
