//! Public parse surface and the stateful streaming parser.

use super::repair::repair_truncated_json_with_cats;
use super::scan::{from_json_str, scan_into, scan_json, ScanState, Scanned, MAX_BUFFER_BYTES};
use super::*;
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
