//! Best-effort healing of malformed JSON shapes.

use super::scan::{is_bare_break, MAX_HEALED_CHARS, QUOTE};
use super::stats::record_heal;
use super::trim::control_escape;
use super::*;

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
pub(super) fn heal_json_text(text: &str, cats: &mut BTreeSet<String>) -> String {
    heal_json_text_with_limit(text, cats, MAX_HEALED_CHARS)
}

pub(super) fn heal_json_text_with_limit(
    text: &str,
    cats: &mut BTreeSet<String>,
    max_healed: usize,
) -> String {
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
