//! Request-extras carrying and merging.

use serde_json::{Map, Value};

/// Port of `carry_extras` — return the sub-dict of `source` whose keys are
/// NOT in `known`. The denylist shape `wire/openai_chat.py` uses: every key
/// the codec did not model is carried through to the provider untouched.
pub fn carry_extras(source: &Map<String, Value>, known: &[&str]) -> Map<String, Value> {
    let mut extras = Map::new();
    for (k, v) in source {
        if !known.contains(&k.as_str()) {
            extras.insert(k.clone(), v.clone());
        }
    }
    if !extras.is_empty() {
        tracing::debug!(
            carried = ?extras.keys().collect::<Vec<_>>(),
            known_count = known.len(),
            "extras_carried"
        );
    }
    extras
}

/// Port of `merge_extras` — merge extras layers left-to-right; later layers
/// win. Skips non-dict layers so a None (the common case: an optional
/// upstream field that was absent) cannot poison the outgoing body.
pub fn merge_extras(layers: &[Option<&Map<String, Value>>]) -> Map<String, Value> {
    let mut merged = Map::new();
    for layer in layers.iter().flatten() {
        for (k, v) in *layer {
            merged.insert(k.clone(), v.clone());
        }
    }
    merged
}
