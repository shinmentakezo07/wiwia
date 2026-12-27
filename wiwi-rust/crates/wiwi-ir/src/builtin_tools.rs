//! Port of `wiwi/ir/builtin_tools.py` — registry of provider-hosted builtin
//! tools (docs/CORE.md §4).
//!
//! A builtin tool is executed by the provider itself (Anthropic
//! `web_search_*`, OpenAI Responses `web_search`, Gemini `google_search`); the
//! model never sees a function schema. The canonical name is what rides the
//! IR — per-surface wire types are rendered at the codec/adapter boundaries
//! via this registry.

use indexmap::IndexMap;
use std::collections::HashMap;
use std::sync::LazyLock;

/// canonical name → per-surface wire tool "type" string. `None` means the
/// surface has no representation for that builtin (decoders never produce
/// it, encoders drop it with a warning).
///
/// IndexMap (not HashMap): declaration order is semantically meaningful —
/// the reverse map lets the FIRST canonical claim an ambiguous spelling, so
/// bm25 (natural language, the closer analogue) owns Responses'
/// `tool_search`. Python dicts are insertion-ordered; a plain HashMap would
/// lose that.
pub fn builtin_tool_types(
) -> &'static IndexMap<&'static str, HashMap<&'static str, Option<&'static str>>> {
    static MAP: LazyLock<IndexMap<&'static str, HashMap<&'static str, Option<&'static str>>>> =
        LazyLock::new(|| {
            let mut m: IndexMap<&'static str, HashMap<&'static str, Option<&'static str>>> =
                IndexMap::new();
            let mut insert =
                |canonical: &'static str, rows: &[(&'static str, Option<&'static str>)]| {
                    m.insert(canonical, rows.iter().copied().collect());
                };
            insert(
                "web_search",
                &[
                    ("anthropic", Some("web_search_20250305")),
                    ("openai_responses", Some("web_search")),
                    ("openai_chat", None),
                    ("openrouter", Some("openrouter:web_search")),
                    ("gemini", Some("google_search")),
                ],
            );
            // Anthropic tool search: two variants with different query
            // grammars — regex patterns vs natural language — so they are
            // separate canonicals. Declaration order matters for the shared
            // Responses wire type: the reverse map lets the FIRST canonical
            // claim an ambiguous spelling, so bm25 owns `tool_search`.
            insert(
                "tool_search_bm25",
                &[
                    ("anthropic", Some("tool_search_tool_bm25_20251119")),
                    ("openai_responses", Some("tool_search")),
                    ("openai_chat", None),
                    ("openrouter", None),
                    ("gemini", None),
                ],
            );
            insert(
                "tool_search_regex",
                &[
                    ("anthropic", Some("tool_search_tool_regex_20251119")),
                    ("openai_responses", Some("tool_search")),
                    ("openai_chat", None),
                    ("openrouter", None),
                    ("gemini", None),
                ],
            );
            m
        });
    &MAP
}

/// Provider-common config subset carried in `Tool.builtin_config`. Surfaces
/// render the keys they understand and drop the rest.
pub const BUILTIN_CONFIG_KEYS: &[&str] = &[
    "max_uses",
    "allowed_domains",
    "blocked_domains",
    "user_location",
    "search_context_size",
];

/// Raw wire type kept on decode for builtins this registry cannot map (e.g.
/// Anthropic code_execution_20250522).
pub const WIRE_TYPE_KEY: &str = "_wire_type";

/// The surface that DECLARED that raw wire type, recorded beside it. A wire
/// spelling is only meaningful to the surface that owns it.
pub const WIRE_SURFACE_KEY: &str = "_wire_surface";

/// Surfaces that can carry a builtin tool definition.
pub const SURFACES: &[&str] = &[
    "anthropic",
    "openai_responses",
    "openai_chat",
    "openrouter",
    "gemini",
];

/// Reverse maps per surface, built once (port of `_build_reverse` +
/// `_REVERSE`). First canonical to claim a wire type keeps it.
fn reverse_map() -> &'static HashMap<&'static str, HashMap<&'static str, &'static str>> {
    static REVERSE: LazyLock<HashMap<&'static str, HashMap<&'static str, &'static str>>> =
        LazyLock::new(|| {
            let mut out = HashMap::new();
            for surface in SURFACES.iter().copied() {
                let mut per: HashMap<&'static str, &'static str> = HashMap::new();
                for (canonical, row) in builtin_tool_types() {
                    if let Some(Some(wt)) = row.get(surface) {
                        per.entry(wt).or_insert(canonical);
                    }
                }
                out.insert(surface, per);
            }
            out
        });
    &REVERSE
}

/// Decode-only aliases: legacy/versioned wire types that map onto a canonical
/// builtin. Encode always emits the current `wire_type_for` spelling.
fn aliases() -> &'static HashMap<&'static str, HashMap<&'static str, &'static str>> {
    static ALIASES: LazyLock<HashMap<&'static str, HashMap<&'static str, &'static str>>> =
        LazyLock::new(|| {
            let mut m = HashMap::new();
            m.insert(
                "openai_responses",
                HashMap::from([
                    ("web_search_preview", "web_search"),    // legacy spelling
                    ("web_search_2025_08_26", "web_search"), // versioned spelling
                ]),
            );
            m
        });
    &ALIASES
}

/// Port of `canonical_for` — map a surface's wire tool type to the canonical
/// builtin name. Accepts the Anthropic versioned family (any `web_search_*`
/// string) so future tool versions decode without a registry change. None
/// for wire types that are not a known builtin on that surface.
pub fn canonical_for(surface: &str, wire_type: &str) -> Option<&'static str> {
    if surface.is_empty() || wire_type.is_empty() {
        return None;
    }
    let hit = reverse_map()
        .get(surface)
        .and_then(|m| m.get(wire_type))
        .copied();
    if let Some(hit) = hit {
        return Some(hit);
    }
    if let Some(hit) = aliases()
        .get(surface)
        .and_then(|m| m.get(wire_type))
        .copied()
    {
        return Some(hit);
    }
    if surface == "anthropic" {
        for (canonical, row) in builtin_tool_types() {
            if let Some(family) = row.get("anthropic").and_then(|v| *v) {
                // Python: `stem = family.rsplit("_", 1)[0]`; matches
                // `wire_type == stem or wire_type.startswith(stem + "_")`.
                let stem = match family.rfind('_') {
                    Some(idx) => &family[..idx],
                    None => family,
                };
                if wire_type == stem || wire_type.starts_with(&format!("{stem}_")) {
                    return Some(canonical);
                }
            }
        }
    }
    None
}

/// Port of `wire_type_for` — map a canonical builtin name to the surface's
/// wire tool type (or None).
pub fn wire_type_for(surface: &str, canonical: &str) -> Option<&'static str> {
    let row = builtin_tool_types().get(canonical)?;
    row.get(surface).and_then(|v| *v)
}

/// Port of `is_builtin_name` — True when a tool-call name names a canonical
/// builtin.
pub fn is_builtin_name(name: &str) -> bool {
    builtin_tool_types().contains_key(name)
}

/// Port of `passthrough_wire_type` — raw wire type to re-emit for `tool` on
/// `surface`, or None. A builtin the registry does not know is kept on the IR
/// with its original spelling; dropping it is right when the target surface
/// never declared it, but wrong when the target IS the surface that produced
/// it (round 178).
///
/// `tool` is the `Tool`'s (`builtin_config`, `builtin`) pair in Rust; callers
/// pass `tool.builtin_config.as_ref()`.
pub fn passthrough_wire_type(
    surface: &str,
    builtin_config: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    let cfg = builtin_config?;
    if cfg.get(WIRE_SURFACE_KEY).and_then(|v| v.as_str()) != Some(surface) {
        return None;
    }
    let raw = cfg.get(WIRE_TYPE_KEY).and_then(|v| v.as_str());
    match raw {
        Some(r) if !r.is_empty() => Some(r.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_roundtrip() {
        assert_eq!(
            canonical_for("anthropic", "web_search_20250305"),
            Some("web_search")
        );
        // Versioned family decodes without a registry change.
        assert_eq!(
            canonical_for("anthropic", "web_search_20299999"),
            Some("web_search")
        );
        assert_eq!(
            canonical_for("openai_responses", "web_search"),
            Some("web_search")
        );
        // bm25 claims the ambiguous Responses spelling first.
        assert_eq!(
            canonical_for("openai_responses", "tool_search"),
            Some("tool_search_bm25")
        );
        assert_eq!(
            canonical_for("anthropic", "tool_search_tool_regex_20251119"),
            Some("tool_search_regex")
        );
        assert_eq!(
            canonical_for("anthropic", "tool_search_tool_bm25"),
            Some("tool_search_bm25")
        );
        assert_eq!(
            canonical_for("anthropic", "tool_search_tool_regex"),
            Some("tool_search_regex")
        );
        // Legacy alias decodes.
        assert_eq!(
            canonical_for("openai_responses", "web_search_preview"),
            Some("web_search")
        );
        assert_eq!(canonical_for("openai_chat", "web_search"), None);
        assert_eq!(canonical_for("gemini", "google_search"), Some("web_search"));
    }

    #[test]
    fn wire_type_roundtrip() {
        assert_eq!(
            wire_type_for("anthropic", "web_search"),
            Some("web_search_20250305")
        );
        assert_eq!(wire_type_for("openai_chat", "web_search"), None);
        assert_eq!(wire_type_for("nope", "web_search"), None);
    }

    #[test]
    fn builtin_names() {
        assert!(is_builtin_name("web_search"));
        assert!(is_builtin_name("tool_search_bm25"));
        assert!(!is_builtin_name("not_a_builtin"));
    }

    #[test]
    fn passthrough_guards() {
        use serde_json::json;
        let mut cfg = serde_json::Map::new();
        cfg.insert(WIRE_TYPE_KEY.to_string(), json!("code_execution_20250522"));
        cfg.insert(WIRE_SURFACE_KEY.to_string(), json!("anthropic"));
        assert_eq!(
            passthrough_wire_type("anthropic", Some(&cfg)),
            Some("code_execution_20250522".to_string())
        );
        assert_eq!(passthrough_wire_type("gemini", Some(&cfg)), None);
        assert_eq!(passthrough_wire_type("anthropic", None), None);
    }
}
