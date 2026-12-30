//! Port of tests/test_fix_round79.py — journal path injectivity (AUDIT #191),
//! malformed nested schema coercion in validate_tool_args (#192), and
//! backslash-parity handling before \uXXXX-shaped tails in repair (#193).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Map, Value};
use wiwi_streaming::{parse_partial, repair_truncated_json, validate_tool_args, JournalStore};

const VICTIM: &str = "0d76f7149cb048dc";

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("wiwi-streaming-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    fn join(&self, seg: &str) -> PathBuf {
        self.0.join(seg)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn store(tag: &str) -> (TempDir, JournalStore) {
    let tmp = TempDir::new(tag);
    let s = JournalStore::new(tmp.join("js"), 600.0, 1 << 20);
    (tmp, s)
}

// ---------------------------------------------------------------------------
// #191 — the journal path mapping must be injective
// ---------------------------------------------------------------------------

#[test]
fn test_path_for_is_injective_over_the_collision_set() {
    let (_tmp, store) = store("r79-collide");
    let ids = ["a/b", "a.b", "a b", "a!b", "ab"];
    let paths: Vec<PathBuf> = ids.iter().map(|i| store.path_for(i)).collect();
    let unique: HashSet<PathBuf> = paths.iter().cloned().collect();
    assert_eq!(
        unique.len(),
        paths.len(),
        "journal paths collide: {paths:?}"
    );
}

#[test]
fn test_crafted_id_does_not_alias_the_victims_journal() {
    let (_tmp, store) = store("r79-alias");
    for suffix in [".", "!", " "] {
        let crafted = format!("{VICTIM}{suffix}");
        assert_ne!(
            store.path_for(&crafted),
            store.path_for(VICTIM),
            "crafted id {crafted:?} aliases the victim"
        );
    }
    let expected = format!("{VICTIM}.jsonl");
    assert_eq!(
        store.path_for(VICTIM).file_name().and_then(|s| s.to_str()),
        Some(expected.as_str()),
        "the conforming id keeps its historical file name"
    );
}

#[test]
fn test_path_for_still_rejects_traversal() {
    let (_tmp, store) = store("r79-traversal");
    for evil in ["../evil/../id", "..", "/etc/passwd", "../../x"] {
        let p = store.path_for(evil);
        assert_eq!(p.parent(), Some(store.dir()), "id {evil:?} escaped the dir");
        let name = p.file_name().unwrap().to_string_lossy();
        assert!(
            !name.contains('/') && !name.contains(".."),
            "id {evil:?} produced unsafe name {name:?}"
        );
    }
}

#[tokio::test]
async fn test_crafted_id_reads_no_owner_and_no_chunks() {
    let (_tmp, store) = store("r79-read");
    let j = store.open(VICTIM, Some("kid-A")).await;
    j.append(1, b"data: secret\n\n", false, None).await.unwrap();
    j.finish(1).await.unwrap();

    let crafted = format!("{VICTIM}.");
    assert_eq!(store.owner_of(VICTIM).as_deref(), Some("kid-A"));
    assert!(
        store.owner_of(&crafted).is_none(),
        "crafted id read the victim's owner"
    );
    assert!(
        store.read_after(&crafted, 0).is_empty(),
        "crafted id read the victim's chunks"
    );
    assert!(!store.is_complete(&crafted));
}

#[tokio::test]
async fn test_consumers_behave_for_a_valid_id() {
    let (_tmp, store) = store("r79-valid");
    let j = store.open(VICTIM, Some("kid-A")).await;
    assert!(store.is_active(VICTIM));
    assert_eq!(store.owner_of(VICTIM).as_deref(), Some("kid-A"));
    j.append(1, b"data: a\n\n", false, None).await.unwrap();
    j.append(2, b"data: b\n\n", false, None).await.unwrap();
    assert_eq!(
        store
            .read_after(VICTIM, 0)
            .into_iter()
            .map(|(s, _)| s)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(
        store
            .read_after(VICTIM, 1)
            .into_iter()
            .map(|(s, _)| s)
            .collect::<Vec<_>>(),
        vec![2]
    );
    assert!(!store.is_complete(VICTIM));
    j.finish(2).await.unwrap();
    assert!(store.is_complete(VICTIM));
    store.release(VICTIM);
    assert!(!store.is_active(VICTIM));
    // Ownership survives the release — it lives in the file, not memory.
    assert_eq!(store.owner_of(VICTIM).as_deref(), Some("kid-A"));
}

#[tokio::test]
async fn test_crafted_id_cannot_append_into_the_victims_journal() {
    let (_tmp, store) = store("r79-append");
    let j = store.open(VICTIM, Some("kid-A")).await;
    j.append(1, b"data: victim\n\n", false, None).await.unwrap();
    j.aclose().await.unwrap();
    let victim_file = store.path_for(VICTIM);
    let before = std::fs::read(&victim_file).unwrap();

    let crafted = format!("{VICTIM}.");
    let cj = store.open(&crafted, Some("kid-B")).await;
    cj.append(1, b"data: attacker\n\n", false, None)
        .await
        .unwrap();
    cj.aclose().await.unwrap();

    assert_ne!(store.path_for(&crafted), victim_file);
    assert_eq!(
        std::fs::read(&victim_file).unwrap(),
        before,
        "a crafted id appended into the victim's journal"
    );
    assert_eq!(
        store
            .read_after(VICTIM, 0)
            .into_iter()
            .map(|(_, c)| c)
            .collect::<Vec<_>>(),
        vec![b"data: victim\n\n".to_vec()]
    );
}

// ---------------------------------------------------------------------------
// #192 — a malformed nested schema is skipped, never raised on
// ---------------------------------------------------------------------------

#[test]
fn test_malformed_nested_schema_is_skipped_not_raised() {
    let schemas = [
        json!({"type": "object", "properties": ["a"]}),
        json!({"type": "object", "properties": "nope"}),
        json!({"type": "object", "properties": 7}),
        json!({"type": "object", "required": null}),
        json!({"type": "object", "required": 3}),
        json!({"type": "object", "required": [{"a": 1}]}),
        json!({"type": "object", "required": [["a"]]}),
    ];
    for schema in schemas {
        let m: &Map<String, Value> = schema.as_object().unwrap();
        assert_eq!(
            validate_tool_args("t", r#"{"x": 1}"#, Some(m)),
            (true, String::new()),
            "schema {schema}"
        );
    }
}

#[test]
fn test_malformed_nested_schema_never_raises() {
    let schemas = [
        json!({"type": "object", "required": [null], "properties": ["a"]}),
        json!({"type": "object", "required": [null, {"a": 1}], "properties": ["a"]}),
        json!({"type": "object", "required": [{"a": 1}, "y"]}),
        json!({"type": "object", "required": 3.5, "properties": "x"}),
        json!({"type": "object", "required": {"a": 1}}),
    ];
    for schema in schemas {
        let m: &Map<String, Value> = schema.as_object().unwrap();
        let (ok, msg) = validate_tool_args("t", r#"{"x": 1}"#, Some(m));
        assert_eq!(
            ok,
            msg.is_empty(),
            "a rejection must carry a message (schema {schema})"
        );
    }
}

#[test]
fn test_malformed_nested_schema_does_not_suppress_real_violations() {
    let schema = json!({
        "type": "object",
        "required": ["y"],
        "properties": {"y": {"type": "string"}},
    });
    let m = schema.as_object().unwrap();

    let (ok, msg) = validate_tool_args("t", r#"{"x": 1}"#, Some(m));
    assert!(!ok && msg.contains('y'), "msg: {msg}");

    let (ok, _) = validate_tool_args("t", r#"{"y": 1}"#, Some(m));
    assert!(!ok, "property type still enforced");

    assert_eq!(
        validate_tool_args("t", r#"{"y": "s"}"#, Some(m)),
        (true, String::new())
    );
}

// ---------------------------------------------------------------------------
// #193 — repair must stay parseable for every trailing backslash-run parity
// ---------------------------------------------------------------------------

fn parse_value(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|e| panic!("invalid JSON {s:?}: {e}"))
}

#[test]
fn test_repair_of_backslash_run_before_a_surrogate_shaped_tail() {
    for n in 1..=6usize {
        let raw = format!("{{\"a\": \"{}uD83D", "\\".repeat(n));
        let repaired = repair_truncated_json(&raw, None);
        let parsed = parse_value(&repaired);
        let pairs = "\\".repeat(n / 2);
        let expected = if n % 2 == 1 {
            pairs
        } else {
            format!("{pairs}uD83D")
        };
        assert_eq!(
            parsed,
            json!({"a": expected}),
            "n={n}: repaired {repaired:?}"
        );
    }
}

#[test]
fn test_repair_of_backslash_run_before_a_low_surrogate_tail() {
    for n in 1..=6usize {
        let raw = format!("{{\"a\": \"{}uDE00", "\\".repeat(n));
        let repaired = repair_truncated_json(&raw, None);
        let parsed = parse_value(&repaired);
        let pairs = "\\".repeat(n / 2);
        let expected = if n % 2 == 1 {
            pairs
        } else {
            format!("{pairs}uDE00")
        };
        assert_eq!(
            parsed,
            json!({"a": expected}),
            "n={n}: repaired {repaired:?}"
        );
    }
}

#[test]
fn test_parse_partial_keeps_the_object_for_an_even_run() {
    let raw = format!("{{\"a\": \"{}uD83D", "\\".repeat(2));
    let (value, complete) = parse_partial(&raw, None);
    assert_eq!(value, json!({"a": "\\uD83D"}));
    assert!(!complete);
}

#[test]
fn test_real_surrogate_escape_is_still_stripped() {
    assert_eq!(
        parse_value(&repair_truncated_json(r#"{"a": "\uD83D"#, None)),
        json!({"a": ""})
    );
    assert_eq!(
        parse_value(&repair_truncated_json(r#"{"a": "\uDE00"#, None)),
        json!({"a": ""})
    );
    assert_eq!(
        parse_value(&repair_truncated_json(r#"{"a": "\uD83D\uDE00"#, None)),
        json!({"a": "\u{1F600}"})
    );
}

#[test]
fn test_literal_surrogate_text_is_not_stripped_when_escaped() {
    let raw = format!("{{\"a\": \"{}uD83D\\uDE00", "\\".repeat(4));
    let repaired = repair_truncated_json(&raw, None);
    let parsed = parse_value(&repaired);
    for value in parsed.as_object().unwrap().values() {
        for ch in value.as_str().unwrap().chars() {
            assert!(
                !(0xD800..=0xDFFF).contains(&(ch as u32)),
                "surrogate U+{:04X} survived the repair",
                ch as u32
            );
        }
    }
    serde_json::to_string(&parsed).unwrap();
}
