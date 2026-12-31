//! Incremental scanner for JSON nesting, strings and malformation hints.

use super::*;

/// Pairs that need closing when truncated.
fn closer_for(open: char) -> Option<char> {
    match open {
        '{' => Some('}'),
        '[' => Some(']'),
        '(' => Some(')'),
        _ => None,
    }
}

pub(super) const QUOTE: char = '"';

/// Buffer cap (1 MiB) and repair-stack cap (4k) to bound memory and CPU on
/// pathological inputs. The cap is enforced in **characters** (a count
/// bound, not a strict byte limit).
pub const MAX_BUFFER_BYTES: usize = 1024 * 1024;
pub const MAX_REPAIR_DEPTH: usize = 4096;

pub(super) const MAX_HEALED_CHARS: usize = MAX_BUFFER_BYTES * 2;

/// Maximum JSON container nesting accepted before we return a parse error.
/// Measured on this host's CPython 3.12.11: `json.loads` (C scanner) accepts up
/// to 9997 nested containers (`sys.getrecursionlimit()` is 1000). We disable
/// serde's 128 limit but still bound depth at 512 so serde's recursive
/// `Value` deserialization AND drop never overflow a 2 MiB tokio worker stack
/// (measured: 512 passes for nested arrays and objects on a 2 MiB debug thread,
/// while 768 nested objects / 1024 arrays overflow it).
pub(super) const MAX_JSON_DEPTH: usize = 512;

/// `json.loads` equivalent over serde: no 128-container recursion cap, and
/// trailing non-whitespace data rejected (`de.end()`).
pub(super) fn from_json_str<T: serde::de::DeserializeOwned>(s: &str) -> serde_json::Result<T> {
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

pub(super) fn is_bare_break(ch: char) -> bool {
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
pub(super) fn scan_into(st: &mut ScanState, text: &str) {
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
