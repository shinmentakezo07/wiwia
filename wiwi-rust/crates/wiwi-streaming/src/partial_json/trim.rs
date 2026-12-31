//! Tail inspection helpers and incomplete-value trimming.

use super::scan::QUOTE;
use super::*;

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
pub(super) fn tail_u_escape(text: &str, lo: usize, hi: usize) -> Option<(usize, usize, String)> {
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
pub(super) fn trim_incomplete_value(mut text: String, stack: &[char]) -> String {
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

pub(super) fn control_escape(ch: char) -> String {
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
pub(super) fn has_bad_unicode_escape(text: &str) -> bool {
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

pub(super) fn needs_heal_hint(text: &str) -> bool {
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
