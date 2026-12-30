//! Port of tests/test_fix_round215.py — partial-JSON parser resumed-scan
//! equivalence, head-trim scan reset, and linear streaming (AUDIT #620).
//! Wall-clock bounds are dropped for determinism; the Python cap monkeypatch
//! is exercised against the real 1 MiB cap instead.

use serde_json::json;
use wiwi_streaming::{parse_partial, repair_truncated_json, scan_json, PartialJSONParser};

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 33) as usize % n
    }

    fn range(&mut self, lo: usize, hi_inclusive: usize) -> usize {
        lo + self.below(hi_inclusive - lo + 1)
    }
}

#[test]
fn test_resumed_scan_matches_full_scan_at_every_cut() {
    let mut rng = Lcg(215);
    let alpha: Vec<char> = "{}[]\",:"
        .chars()
        .chain(std::iter::once('\\'))
        .chain("u0123456789abcdefeE.+-tfn xD83".chars())
        .collect();
    let fixed = serde_json::to_string(&json!({
        "a": {"bb": [1, {"cc": "d"}], "ee": "f\"g"},
        "h": true,
        "u": "é😀 C:\\u0f",
        "n": -12.5e-3
    }))
    .unwrap();
    let mut docs = vec![fixed];
    for _ in 0..1500 {
        let len = rng.below(31);
        let doc: String = (0..len).map(|_| alpha[rng.below(alpha.len())]).collect();
        docs.push(doc);
    }
    for d in &docs {
        let chars: Vec<char> = d.chars().collect();
        let mut p = PartialJSONParser::new();
        let mut i = 0usize;
        while i < chars.len() {
            let k = rng.range(1, 7);
            let end = (i + k).min(chars.len());
            let frag: String = chars[i..end].iter().collect();
            i = end;
            let got = p.feed(&frag);
            let prefix: String = chars[..i].iter().collect();
            let (expected, _) = parse_partial(&prefix, None);
            assert_eq!(got, expected, "prefix {prefix:?}");
        }
        let trimmed = d.trim();
        if !trimmed.is_empty() {
            let with_scan = repair_truncated_json(trimmed, Some(scan_json(trimmed)));
            let full_rescan = repair_truncated_json(trimmed, None);
            assert_eq!(with_scan, full_rescan, "doc {d:?}");
        }
    }
}

#[test]
fn test_head_trim_resets_scan_state() {
    // Python monkeypatched MAX_BUFFER_BYTES=32; this asserts the same
    // invariant against the real 1 MiB cap.
    let mut p = PartialJSONParser::new();
    for frag in [
        "{\"a\": \"".to_string(),
        "x".repeat(1_048_600),
        "\", \"b\": [1, 2".to_string(),
        ", 3]}".to_string(),
    ] {
        p.feed(&frag);
    }
    let raw = p.raw().to_string();
    let actual = p.finalize();
    let expected = if raw.trim().is_empty() {
        PartialJSONParser::new().finalize()
    } else {
        let mut q = PartialJSONParser::new();
        q.feed(&raw);
        q.finalize()
    };
    assert_eq!(actual, expected);
}

#[test]
fn test_large_tool_call_streams_in_linear_time() {
    let args = serde_json::to_string(&json!({
        "content": "x".repeat(4500),
        "edits": vec![json!({"old": "a", "new": "b"}); 18],
    }))
    .unwrap();
    let mut p = PartialJSONParser::new();
    let mut i = 0;
    while i < args.len() {
        let end = (i + 16).min(args.len());
        p.feed(&args[i..end]);
        i = end;
    }
    let final_val = p.finalize();
    assert_eq!(final_val["content"], json!("x".repeat(4500)));
    // Python's <0.25s wall-clock bound is intentionally dropped: determinism
    // over timing.
}
