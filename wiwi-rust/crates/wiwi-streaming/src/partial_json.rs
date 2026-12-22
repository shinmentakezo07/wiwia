//! Port of `wiwi/streaming/partial_json.py` — incremental JSON parser for
//! streaming tool-call arguments.
//!
//! Parses **incomplete** JSON streams so clients can render tool arguments
//! as they arrive, and **auto-repairs truncated JSON** at close time
//! (append missing `"`, `]`, `}`) instead of dropping args to `{}`. Never
//! raises on malformed or truncated input; returns the best-effort value
//! (`{}` as ultimate fallback).

use serde_json::Value;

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

/// Scanner state — lets the parser resume the scan where the previous `feed`
/// stopped instead of rescanning the whole buffer (quadratic otherwise;
/// AUDIT #620).
#[derive(Debug, Default, Clone)]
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
}

/// Port of `_scan_into` — advance `st` over `text[st.pos..]`.
fn scan_into(st: &mut ScanState, text: &str) {
    for (idx, ch) in text.char_indices().skip_while(|(i, _)| *i < st.pos) {
        let idx = idx as isize;
        if st.in_string {
            if st.escaped {
                st.escaped = false;
            } else if ch == '\\' {
                st.escaped = true;
            } else if ch == QUOTE {
                st.in_string = false;
                st.prev_sig = ch;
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
            if !ch.is_whitespace() {
                st.malformed = true;
            }
            continue;
        }
        if ch == QUOTE {
            st.in_string = true;
            st.open_idx = idx;
            st.open_is_key =
                (st.prev_sig == '{' || st.prev_sig == ',') && st.stack.last() == Some(&'}');
        } else if closer_for(ch).is_some() {
            if st.stack.len() < MAX_REPAIR_DEPTH {
                if let Some(cl) = closer_for(ch) {
                    st.stack.push(cl);
                }
            }
            st.prev_sig = ch;
        } else if st.stack.last() == Some(&ch) {
            if st.prev_sig == ',' {
                st.malformed = true;
            }
            st.stack.pop();
            st.prev_sig = ch;
            if st.stack.is_empty() {
                st.root_done = true;
            }
        } else if matches!(ch, '}' | ']' | ')') {
            st.malformed = true;
            st.prev_sig = ch;
        } else if ch == ',' {
            if matches!(st.prev_sig, '{' | '[' | ',' | ':') {
                st.malformed = true; // duplicate / leading / post-colon comma
            }
            st.prev_sig = ch;
        } else if ch < ' ' && !matches!(ch, ' ' | '\t' | '\n' | '\r') {
            st.malformed = true;
        } else if !ch.is_whitespace() {
            st.prev_sig = ch;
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

/// Port of `_tail_run` — start index of the maximal run of `chars` ending at
/// the tail. Linear, not a regex (which would be quadratic on long runs).
fn tail_run(text: &str, is_in: fn(char) -> bool) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let mut i = chars.len();
    while i > 0 && is_in(chars[i - 1]) {
        i -= 1;
    }
    i
}

fn is_hex(c: char) -> bool {
    c.is_ascii_hexdigit()
}

/// Port of `_tail_u_escape` — linear `(\\+)u([0-9a-fA-F]{lo,hi})$` matcher.
/// Returns (start, backslash_run, hex_digits).
fn tail_u_escape(text: &str, lo: usize, hi: usize) -> Option<(usize, String, String)> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut h = n;
    while h > 0 && n - h < hi && is_hex(chars[h - 1]) {
        h -= 1;
    }
    if n - h < lo || h == 0 || chars[h - 1] != 'u' {
        return None;
    }
    let u = h - 1;
    let mut s = u;
    while s > 0 && chars[s - 1] == '\\' {
        s -= 1;
    }
    if s == u {
        return None;
    }
    let byte_len_prefix = text.chars().take(s).map(char::len_utf8).sum::<usize>();
    let _ = byte_len_prefix;
    Some((s, chars[s..u].iter().collect(), chars[h..].iter().collect()))
}

/// Port of `_trailing_string_start` — the opening quote of a string that
/// ends the text (the final quote must not be escaped by an odd backslash
/// run).
fn trailing_string_start(text: &str) -> Option<usize> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < 2 || chars[chars.len() - 1] != QUOTE {
        return None;
    }
    let mut n_bs = 0;
    let mut i = chars.len() as isize - 2;
    while i >= 0 && chars[i as usize] == '\\' {
        n_bs += 1;
        i -= 1;
    }
    if n_bs % 2 == 1 {
        return None; // the final quote is itself escaped
    }
    while i >= 0 {
        if chars[i as usize] == QUOTE {
            let mut j = i - 1;
            while j >= 0 && chars[j as usize] == '\\' {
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

/// Port of `_dangling_number_start` — a number token that cannot terminate:
/// a trailing `.`, a bare exponent, or an exponent whose sign arrived
/// without its digits.
fn dangling_number_start(text: &str) -> Option<usize> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() || !matches!(chars[chars.len() - 1], '.' | 'e' | 'E' | '+' | '-') {
        return None;
    }
    let mut i = tail_run(text, is_num_tail);
    // The token must start with a digit: skip leading non-digits of the run.
    while i < chars.len() && !chars[i].is_ascii_digit() {
        i += 1;
    }
    if i >= chars.len() - 1 {
        return None;
    }
    Some(i)
}

/// Port of `_trim_incomplete_value` — cut a truncated JSON text back to its
/// last complete element. A half-written literal is *completed*; a trailing
/// comma, a lone sign, a dangling colon, a dangling key, and a number tail
/// that cannot terminate are *dropped* (AUDIT #482).
fn trim_incomplete_value(text: String, stack: &[char]) -> String {
    let mut text = text;
    loop {
        // Drop trailing whitespace and separator/sign characters in one scan
        // (trim_end().to_string() + pop per char was quadratic on a long run).
        let chars: Vec<char> = text.chars().collect();
        let mut end = chars.len();
        loop {
            while end > 0 && chars[end - 1].is_whitespace() {
                end -= 1;
            }
            if end > 0 && matches!(chars[end - 1], ',' | ':' | '+' | '-') {
                end -= 1;
                continue;
            }
            break;
        }
        if end == 0 {
            return String::new();
        }
        if end != chars.len() {
            text = chars[..end].iter().collect();
        }
        let chars: Vec<char> = text.chars().collect();
        let last = chars[chars.len() - 1];
        // A number tail that cannot terminate must be tested BEFORE the
        // literal branch: an exponent's `e` is a letter, so a text ending
        // `1e` would otherwise look like a half-written literal.
        if let Some(start) = dangling_number_start(&text) {
            text = chars.iter().take(start).collect();
            continue;
        }
        let start = tail_run(&text, is_letter);
        if start < chars.len() {
            let tail: String = chars[start..].iter().collect();
            match partial_literal(&tail) {
                Some(completion) => {
                    return format!(
                        "{}{}",
                        chars[..start].iter().collect::<String>(),
                        completion
                    )
                }
                None => return text, // true/false/null are already complete
            }
        }
        if last == QUOTE {
            if let Some(ts) = trailing_string_start(&text) {
                let before: String = chars.iter().take(ts).collect();
                let before = before.trim_end().to_string();
                // A complete string with nothing after it and no colon in
                // front is a KEY whose value never arrived. Only inside an
                // object: the same string inside an array is a finished value.
                let bchars: Vec<char> = before.chars().collect();
                if !bchars.is_empty()
                    && (bchars[bchars.len() - 1] == '{' || bchars[bchars.len() - 1] == ',')
                    && stack.last() == Some(&'}')
                {
                    text = before;
                    continue;
                }
            }
            return text;
        }
        return text;
    }
}

/// Port of `_has_invalid_escape` — True when `text` carries a backslash
/// escape JSON cannot parse (escaped backslash pairs are skipped).
fn has_invalid_escape(text: &str) -> bool {
    if !text.contains('\\') {
        return false;
    }
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    while i < n {
        if chars[i] != '\\' {
            i += 1;
            continue;
        }
        if i + 1 >= n {
            return true;
        }
        let nxt = chars[i + 1];
        if nxt == '\\' {
            i += 2;
            continue;
        }
        if nxt == 'u' {
            if i + 6 <= n && chars[i + 2..i + 6].iter().all(|c| is_hex(*c)) {
                i += 6;
                continue;
            }
            return true;
        }
        if !matches!(nxt, '"' | '/' | 'b' | 'f' | 'n' | 'r' | 't') {
            return true;
        }
        i += 2;
    }
    false
}

/// Port of `_heal_json_text` — best-effort repair of malformed shapes real
/// model output produces: raw control chars in strings, invalid escapes,
/// trailing/duplicate commas, mismatched/extra closers, trailing garbage and
/// non-JSON control whitespace.
fn heal_json_text(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(text.len() + 8);
    let mut stack: Vec<char> = Vec::new();
    let mut in_string = false;
    let mut root_done = false;
    let mut i = 0usize;
    while i < n && !root_done {
        let ch = chars[i];
        if in_string {
            if ch == QUOTE {
                in_string = false;
                out.push(ch);
                if stack.is_empty() {
                    root_done = true;
                }
                i += 1;
            } else if ch == '\\' {
                if i + 1 >= n {
                    i += 1; // dangling backslash: drop it
                    continue;
                }
                let nxt = chars[i + 1];
                if nxt == 'u' {
                    if i + 6 <= n && chars[i + 2..i + 6].iter().all(|c| is_hex(*c)) {
                        for c in &chars[i..i + 6] {
                            out.push(*c);
                        }
                        i += 6;
                    } else {
                        out.push_str("\\\\u"); // literal backslash + "u..."
                        i += 2;
                    }
                    continue;
                }
                if matches!(nxt, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') {
                    out.push('\\');
                    out.push(nxt);
                    i += 2;
                    continue;
                }
                if nxt == '\'' {
                    out.push('\''); // \' inside a double-quoted string
                    i += 2;
                    continue;
                }
                out.push_str("\\\\"); // keep the backslash literally (\d -> \\d)
                out.push(nxt);
                i += 2;
            } else if ch < ' ' {
                match ch {
                    '\u{8}' => out.push_str("\\b"),
                    '\u{c}' => out.push_str("\\f"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    _ => out.push_str(&format!("\\u{:04x}", ch as u32)),
                }
                i += 1;
            } else {
                out.push(ch);
                i += 1;
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                out.push(ch);
                i += 1;
            }
            '{' | '[' => {
                stack.push(if ch == '{' { '}' } else { ']' });
                out.push(ch);
                i += 1;
            }
            '}' | ']' => {
                if stack.last() == Some(&ch) {
                    stack.pop();
                    out.push(ch);
                } else if stack.contains(&ch) {
                    while stack.last() != Some(&ch) {
                        if let Some(c) = stack.pop() {
                            out.push(c);
                        }
                    }
                    stack.pop();
                    out.push(ch);
                }
                // else: unmatched extra closer — drop it
                if stack.is_empty() {
                    root_done = true;
                }
                i += 1;
            }
            ',' => {
                let mut j = i + 1;
                while j < n && chars[j].is_whitespace() {
                    j += 1;
                }
                let prev = out.chars().rev().find(|c| !c.is_whitespace());
                if j >= n
                    || matches!(chars[j], '}' | ']')
                    || matches!(prev, Some('{') | Some('[') | Some(',') | Some(':'))
                {
                    i += 1; // trailing / duplicate / leading comma
                } else {
                    out.push(ch);
                    i += 1;
                }
            }
            '\\' => {
                i += 1; // stray backslash outside a string has no JSON meaning
            }
            c if !matches!(c, ' ' | '\t' | '\n' | '\r') && (c < ' ' || c.is_whitespace()) => {
                out.push(' ');
                i += 1;
            }
            _ => {
                out.push(ch);
                i += 1;
            }
        }
    }
    if in_string {
        out.push('"');
    }
    out
}

/// Port of `_repair_truncated_json` — append missing closing characters for
/// truncated JSON. Tracks nesting depth and string state, then appends
/// whatever closers are needed to produce valid JSON. The tail is also
/// trimmed of a half-written token first (AUDIT #482), and a cut inside a
/// *key* drops the pair rather than closing a key that can never be given a
/// value.
pub fn repair_truncated_json(text: &str, scanned: Option<Scanned>) -> String {
    let (base, scanned_val) = match scanned {
        Some(s) => (text, s),
        None => {
            let t = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();
            (t, scan_json(t))
        }
    };
    let (stack, mut in_string, open_idx, mut open_is_key, malformed) = scanned_val;
    let mut text = base.to_string();
    // A stream cut mid-key (`{"qu`) has no value to keep: closing the key's
    // quote yields `{"qu"}`, which is not JSON either, so drop the pair and
    // re-scan. Each pass strictly shortens the text, so this terminates.
    while in_string && open_is_key {
        text = text
            .chars()
            .take(open_idx.max(0) as usize)
            .collect::<String>()
            .trim_end()
            .to_string();
        // No rescan needed: the text before the key's opening quote ends
        // outside a string, and string contents never touch the stack
        // (AUDIT #620).
        in_string = false;
        open_is_key = false;
        let _ = open_idx;
    }
    let mut suffix = String::new();
    if in_string {
        let chars: Vec<char> = text.chars().collect();
        // Unterminated string. An ODD trailing backslash run means the last
        // backslash is a dangling escape, so strip that final backslash
        // first. An even run is escaped backslashes and is safe to leave.
        let n_bs = chars.iter().rev().take_while(|&&c| c == '\\').count();
        if n_bs % 2 == 1 {
            text.pop();
        }
        // An incomplete `\uXXXX` unicode escape likewise cannot be closed
        // cleanly. Escape-aware: only an ODD backslash run before the `u`
        // means the final backslash opens a real `\u` escape.
        if let Some((start, bs, _hex)) = tail_u_escape(&text, 0, 3) {
            if bs.len() % 2 == 1 {
                let keep = start + bs.len() - 1;
                text = text.chars().take(keep).collect();
            }
        }
        // A *complete* \uXXXX escape at the tail may still be half of a
        // surrogate pair whose low half never arrived (AUDIT #139). Strip
        // the dangling escape instead — a partial pair is unusable either
        // way, and dropping it leaves valid, encodable JSON.
        if let Some((start, bs, hex)) = tail_u_escape(&text, 4, 4) {
            if bs.len() % 2 == 1 {
                // Drop only the one fresh backslash that opens the escape.
                let keep: String = bs[..bs.len() - 1].to_string();
                if let Ok(code) = u32::from_str_radix(&hex, 16) {
                    if (0xD800..=0xDBFF).contains(&code) {
                        // High surrogate: its low half would follow it, so a
                        // high surrogate at the tail is always dangling.
                        let prefix: String = text.chars().take(start).collect();
                        text = format!("{}{}", prefix, keep);
                    } else if (0xDC00..=0xDFFF).contains(&code) {
                        // Low surrogate: only valid when a high surrogate
                        // escape immediately precedes it, and the predecessor
                        // must be a *real* escape too (AUDIT #193).
                        let prefix: String = text.chars().take(start).collect();
                        let prev = tail_u_escape(&prefix, 4, 4);
                        let valid = prev
                            .and_then(|(_ps, pbs, phex)| {
                                let code = u32::from_str_radix(&phex, 16).ok()?;
                                if pbs.len() % 2 == 1 && (0xD800..=0xDBFF).contains(&code) {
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
    if malformed || (result.contains('\\') && has_invalid_escape(&result)) {
        heal_json_text(&result)
    } else {
        result
    }
}

/// Port of `parse_partial` — parse potentially-incomplete JSON. Returns
/// `(value, complete)`. Never raises on truncated or malformed input;
/// returns `({}, false)` as the ultimate fallback.
pub fn parse_partial(text: &str, scanned: Option<Scanned>) -> (Value, bool) {
    let empty = serde_json::Map::new();
    if text.trim().is_empty() {
        return (Value::Object(empty), false);
    }
    let mut text = text.trim();
    let scanned_val = match scanned {
        Some(s) => s,
        None => {
            if let Some(rest) = text.strip_prefix('\u{feff}') {
                text = rest.trim_start();
                if text.is_empty() {
                    return (Value::Object(serde_json::Map::new()), false);
                }
            }
            scan_json(text)
        }
    };
    let (stack, in_string, _, _, _) = &scanned_val;
    // An unbalanced container or an open string cannot be complete JSON, so
    // skip the doomed whole-buffer parse on the streaming hot path.
    if stack.is_empty() && !*in_string {
        if let Ok(v) = serde_json::from_str::<Value>(text) {
            return (v, true);
        }
    }
    let repaired = repair_truncated_json(text, Some(scanned_val));
    match serde_json::from_str::<Value>(&repaired) {
        Ok(v) => (v, false),
        Err(_) => (Value::Object(serde_json::Map::new()), false),
    }
}

/// Port of `PartialJSONParser` — stateful accumulator for streaming JSON
/// tool-call arguments. Call `feed` with each fragment as it arrives; call
/// `finalize` when the tool call closes to get the repaired final value. The
/// internal buffer is bounded by `MAX_BUFFER_BYTES`.
#[derive(Debug, Default)]
pub struct PartialJSONParser {
    buf: String,
    scan: ScanState,
}

impl PartialJSONParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// The scan of `buf.strip()`, resumed from the last feed. Leading
    /// whitespace is never inside a string, so stripping it only shifts
    /// `open_idx`. Advances the stored scan state in place (the old
    /// clone-then-scan left `self.scan.pos` at 0 and rescanned the whole
    /// buffer on every feed — quadratic in the argument size).
    fn scanned(&mut self) -> Scanned {
        scan_into(&mut self.scan, &self.buf);
        let lead = self.buf.chars().count() - self.buf.trim_start().chars().count();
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

    /// Accumulate `fragment` and return the best-effort parsed value. Once
    /// the buffer reaches the cap, further fragments replace the tail of
    /// the buffer rather than appending.
    pub fn feed(&mut self, fragment: &str) -> Value {
        let mut frag = fragment;
        if frag.starts_with('\u{feff}') && self.buf.trim().is_empty() {
            frag = frag.trim_start_matches('\u{feff}');
        }
        if frag.is_empty() {
            let scanned = self.scanned();
            return parse_partial(&self.buf, Some(scanned)).0;
        }
        if frag.chars().count() >= MAX_BUFFER_BYTES {
            let tail: String = frag
                .chars()
                .rev()
                .take(MAX_BUFFER_BYTES)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            self.buf = tail;
            self.scan = ScanState::default();
        } else {
            self.buf.push_str(frag);
            let overflow = self.buf.chars().count().saturating_sub(MAX_BUFFER_BYTES);
            if overflow > 0 {
                self.buf = self.buf.chars().skip(overflow).collect();
                self.scan = ScanState::default(); // head moved: indices stale
            }
        }
        let scanned = self.scanned();
        parse_partial(&self.buf, Some(scanned)).0
    }

    /// Repair and parse the accumulated buffer. Always returns an object.
    pub fn finalize(&mut self) -> Value {
        if self.buf.trim().is_empty() {
            return Value::Object(serde_json::Map::new());
        }
        let scanned = self.scanned();
        let repaired = repair_truncated_json(self.buf.trim(), Some(scanned));
        match serde_json::from_str::<Value>(&repaired) {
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
        self.scan = ScanState::default();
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
}
