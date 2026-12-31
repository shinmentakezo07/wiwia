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

/// A per-canonical row of `(surface, wire tool type)` entries. Declaration
/// order of the entries is not significant; declaration order of
/// [`BUILTIN_TOOL_ROWS`] is (the first canonical to claim a spelling wins).
type SurfaceRow = &'static [(&'static str, Option<&'static str>)];

/// Canonical name → per-surface wire tool "type" string, in declaration
/// order. `None` means the surface has no representation for that builtin
/// (decoders never produce it, encoders drop it with a warning).
///
/// Declaration order is semantically meaningful: the reverse lookup lets the
/// FIRST canonical claim an ambiguous spelling, so bm25 (natural language,
/// the closer analogue) owns Responses' `tool_search`.
const BUILTIN_TOOL_ROWS: &[(&str, SurfaceRow)] = &[
    (
        "web_search",
        &[
            ("anthropic", Some("web_search_20250305")),
            ("openai_responses", Some("web_search")),
            ("openai_chat", None),
            ("openrouter", Some("openrouter:web_search")),
            ("gemini", Some("google_search")),
        ],
    ),
    // Anthropic tool search: two variants with different query grammars —
    // regex patterns vs natural language — so they are separate canonicals.
    // Both map onto the Responses surface's generic `tool_search`, whose
    // query grammar the model picks for itself; bm25 is declared first so it
    // claims that shared spelling.
    (
        "tool_search_bm25",
        &[
            ("anthropic", Some("tool_search_tool_bm25_20251119")),
            ("openai_responses", Some("tool_search")),
            ("openai_chat", None),
            ("openrouter", None),
            ("gemini", None),
        ],
    ),
    (
        "tool_search_regex",
        &[
            ("anthropic", Some("tool_search_tool_regex_20251119")),
            ("openai_responses", Some("tool_search")),
            ("openai_chat", None),
            ("openrouter", None),
            ("gemini", None),
        ],
    ),
];

/// Decode-only aliases: legacy/versioned wire types that map onto a canonical
/// builtin. Encode always emits the current `wire_type_for` spelling.
const ALIASES: &[(&str, &str, &str)] = &[
    ("openai_responses", "web_search_preview", "web_search"), // legacy spelling
    ("openai_responses", "web_search_2025_08_26", "web_search"), // versioned spelling
];

/// Canonical → per-surface wire type map, built once for callers that need
/// to iterate the whole registry. `IndexMap` (not `HashMap`) preserves
/// declaration order; the plain lookups below scan [`BUILTIN_TOOL_ROWS`]
/// directly instead of hashing.
pub fn builtin_tool_types(
) -> &'static IndexMap<&'static str, HashMap<&'static str, Option<&'static str>>> {
    static MAP: LazyLock<IndexMap<&'static str, HashMap<&'static str, Option<&'static str>>>> =
        LazyLock::new(|| {
            BUILTIN_TOOL_ROWS
                .iter()
                .map(|&(canonical, row)| (canonical, row.iter().copied().collect()))
                .collect()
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

/// Look a canonical builtin's surface row up by name.
fn row_for(canonical: &str) -> Option<SurfaceRow> {
    BUILTIN_TOOL_ROWS
        .iter()
        .find_map(|&(name, row)| (name == canonical).then_some(row))
}

/// The Anthropic wire type a canonical row owns, for family-stem matching.
fn anthropic_family(row: SurfaceRow) -> Option<&'static str> {
    row.iter()
        .find_map(|&(surface, wt)| (surface == "anthropic").then_some(wt))
        .flatten()
}

/// Port of `canonical_for` — map a surface's wire tool type to the canonical
/// builtin name. Accepts the Anthropic versioned family (any `web_search_*`
/// string) so future tool versions decode without a registry change. None
/// for wire types that are not a known builtin on that surface.
pub fn canonical_for(surface: &str, wire_type: &str) -> Option<&'static str> {
    if surface.is_empty() || wire_type.is_empty() {
        return None;
    }
    // Exact reverse map: first canonical to claim a spelling keeps it.
    for &(canonical, row) in BUILTIN_TOOL_ROWS {
        if row
            .iter()
            .any(|&(s, wt)| s == surface && wt == Some(wire_type))
        {
            return Some(canonical);
        }
    }
    if let Some(canonical) = ALIASES
        .iter()
        .find_map(|&(s, wt, canonical)| (s == surface && wt == wire_type).then_some(canonical))
    {
        return Some(canonical);
    }
    if surface == "anthropic" {
        for &(canonical, row) in BUILTIN_TOOL_ROWS {
            let Some(family) = anthropic_family(row) else {
                continue;
            };
            // Python: `stem = family.rsplit("_", 1)[0]`; matches
            // `wire_type == stem or wire_type.startswith(stem + "_")`
            // without the per-candidate `format!` allocation.
            let stem = family.rsplit_once('_').map_or(family, |(stem, _)| stem);
            if let Some(rest) = wire_type.strip_prefix(stem) {
                if rest.is_empty() || rest.starts_with('_') {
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
    row_for(canonical)?
        .iter()
        .find_map(|&(s, wt)| (s == surface).then_some(wt))
        .flatten()
}

/// Port of `is_builtin_name` — True when a tool-call name names a canonical
/// builtin.
pub fn is_builtin_name(name: &str) -> bool {
    row_for(name).is_some()
}

/// Port of `passthrough_wire_type` — raw wire type to re-emit for `tool` on
/// `surface`, or None. A builtin the registry does not know is kept on the IR
/// with its original spelling; dropping it is right when the target surface
/// never declared it, but wrong when the target IS the surface that produced
/// it (round 178).
///
/// `tool` is the `Tool`'s (`builtin_config`, `builtin`) pair in Rust; callers
/// pass `tool.builtin_config.as_ref()`. The result borrows from
/// `builtin_config`.
pub fn passthrough_wire_type<'a>(
    surface: &str,
    builtin_config: Option<&'a serde_json::Map<String, serde_json::Value>>,
) -> Option<&'a str> {
    let cfg = builtin_config?;
    if cfg.get(WIRE_SURFACE_KEY).and_then(|v| v.as_str()) != Some(surface) {
        return None;
    }
    let raw = cfg.get(WIRE_TYPE_KEY).and_then(|v| v.as_str());
    match raw {
        Some(r) if !r.is_empty() => Some(r),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
