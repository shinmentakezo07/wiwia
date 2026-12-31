//! Truncated-JSON repairing: trim the tail, close containers, heal if needed.

use super::heal::heal_json_text;
use super::scan::{scan_json, Scanned, QUOTE};
use super::stats::record_heal;
use super::trim::{has_bad_unicode_escape, needs_heal_hint, tail_u_escape, trim_incomplete_value};
use super::*;

/// Port of `_repair_truncated_json` — append missing closing characters for
/// truncated JSON. Tracks nesting depth and string state, then appends
/// whatever closers are needed to produce valid JSON. The tail is also
/// trimmed of a half-written token first (AUDIT #482), and a cut inside a
/// *key* drops the pair rather than closing a key that can never be given a
/// value.
pub fn repair_truncated_json(text: &str, scanned: Option<Scanned>) -> String {
    repair_truncated_json_with_cats(text, scanned, &mut BTreeSet::new())
}

pub(super) fn repair_truncated_json_with_cats(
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
