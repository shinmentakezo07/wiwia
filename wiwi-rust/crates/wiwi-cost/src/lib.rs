//! Port of `wiwi/cost/pricing.py` — cost engine: pricing table + token
//! accounting.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use serde_json::{Map, Value};

/// Port of `CostState` — result of a pricing lookup. `unpriced` is true when
/// the model is missing from the pricing table, so callers can log/flag it
/// instead of silently treating usage as $0.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CostState {
    pub cost: f64,
    pub unpriced: bool,
}

/// Port of `CostEngine`. Costs are USD per token, 8-decimal rounded.
/// Unpriced models cost 0.
///
/// No built-in prices ship — every entry must be added via the admin API
/// (`/admin/pricing`) or passed as `overrides`.
///
/// A model's entry may carry a `providers` sub-map of scoped overrides, so
/// the same model id can cost different amounts on different upstreams:
///
/// ```text
/// "gpt-4o": {
///     "input_cost_per_token": 3e-6,     // base = all providers
///     "output_cost_per_token": 15e-6,
///     "providers": {
///         "openai":      {"input_cost_per_token": 2.5e-6},  // provider type
///         "openai-main": {"input_cost_per_token": 2e-6},    // account
///     },
/// }
/// ```
///
/// Account and type share one namespace, so an account named exactly like its
/// type (the shipped example config has `name: openrouter` /
/// `provider: openrouter`) resolves to the account — deterministic, with
/// account precedence, rather than an ambiguous key.
#[derive(Debug, Default)]
pub struct CostEngine {
    prices: HashMap<String, Map<String, Value>>,
}

impl CostEngine {
    pub fn new(overrides: Option<HashMap<String, Map<String, Value>>>) -> Self {
        CostEngine {
            prices: overrides.unwrap_or_default(),
        }
    }

    pub fn prices(&self) -> &HashMap<String, Map<String, Value>> {
        &self.prices
    }

    /// Seed a model's base rates, preserving any scoped overrides.
    ///
    /// The scopes are kept deliberately: `register()` is the documented way
    /// to seed a price, and re-registering a model must not silently drop the
    /// per-provider prices configured for it.
    /// Drop a model's pricing row (the admin DELETE path).
    pub fn remove(&mut self, model_id: &str) {
        self.prices.remove(model_id);
    }

    /// Replace (or insert) a model's full pricing entry verbatim (base fields
    /// plus optional `providers` scope map). Used by startup load, backup
    /// import and admin upserts that merge full entries.
    pub fn insert_entry(&mut self, model_id: &str, entry: Map<String, Value>) {
        self.prices.insert(model_id.to_string(), entry);
    }

    /// Remove one provider scope override from a model, leaving base rates
    /// and other scopes intact. Removing the last scope removes an otherwise
    /// rateless scope-only entry (matching `CostEngine.merge_scoped`).
    pub fn remove_scope(&mut self, model_id: &str, scope: &str) {
        if let Some(entry) = self.prices.get_mut(model_id) {
            if let Some(scopes) = entry.get_mut("providers").and_then(Value::as_object_mut) {
                scopes.remove(scope);
            }
        }
    }

    pub fn register(&mut self, model_id: &str, input_per_token: f64, output_per_token: f64) {
        let mut entry = Map::new();
        entry.insert(
            "input_cost_per_token".to_string(),
            Value::from(input_per_token),
        );
        entry.insert(
            "output_cost_per_token".to_string(),
            Value::from(output_per_token),
        );
        if let Some(providers) = self.prices.get(model_id).and_then(|e| e.get("providers")) {
            if providers.as_object().is_some_and(|m| !m.is_empty()) {
                entry.insert("providers".to_string(), providers.clone());
            }
        }
        self.prices.insert(model_id.to_string(), entry);
    }

    /// Cost of a request, without the status flag (back-compat wrapper).
    #[allow(clippy::too_many_arguments)]
    pub fn cost(
        &self,
        model_id: &str,
        prompt_tokens: i64,
        completion_tokens: i64,
        cached_tokens: i64,
        cache_creation_tokens: i64,
        prompt_includes_cached: bool,
        provider_type: Option<&str>,
        provider_name: Option<&str>,
    ) -> f64 {
        self.cost_with_status(
            model_id,
            prompt_tokens,
            completion_tokens,
            cached_tokens,
            cache_creation_tokens,
            prompt_includes_cached,
            provider_type,
            provider_name,
        )
        .cost
    }

    /// Price the usage; unpriced models report `cost = 0.0` and
    /// `unpriced = true` so callers can log/flag the missing entry rather
    /// than silently treating usage as free.
    ///
    /// `prompt_includes_cached`: true for providers whose `prompt_tokens` is
    /// the TOTAL prompt (OpenAI, Gemini, NIM, OpenRouter); false for
    /// Anthropic, whose `input_tokens` already excludes cached tokens.
    ///
    /// Every token count is clamped at zero first. A provider (or a broken
    /// upstream count) can report a negative `completion_tokens` or a
    /// negative cache count, and an unclamped term turns that into a
    /// *negative* charge — a credit. `record_spend` then drops it on the
    /// floor (`add_cost <= 0` is an early return in `auth/service.py`), so
    /// the row logs a negative cost while `spend_to_date` never moves: the
    /// budget silently over-serves (AUDIT #203).
    /// Port of `Gateway._cache_savings` — dollars saved by provider-side
    /// prompt caching at this model's scoped rates (0.0 when uncached or
    /// unpriced).
    pub fn cache_savings(
        &self,
        model_id: &str,
        prompt_provider_type: Option<&str>,
        prompt_provider_name: Option<&str>,
        cached_tokens: i64,
    ) -> f64 {
        if cached_tokens <= 0 {
            return 0.0;
        }
        let Some(p) = self.lookup(model_id, prompt_provider_type, prompt_provider_name) else {
            return 0.0;
        };
        let input_rate = rate_of(&p, "input_cost_per_token").unwrap_or(0.0);
        let cache_rate = rate_of(&p, "cache_read_input_cost_per_token").unwrap_or(input_rate);
        let v = cached_tokens as f64 * (input_rate - cache_rate).max(0.0);
        py_round(v, 8)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn cost_with_status(
        &self,
        model_id: &str,
        prompt_tokens: i64,
        completion_tokens: i64,
        cached_tokens: i64,
        cache_creation_tokens: i64,
        prompt_includes_cached: bool,
        provider_type: Option<&str>,
        provider_name: Option<&str>,
    ) -> CostState {
        let Some(p) = self.lookup(model_id, provider_type, provider_name) else {
            return CostState {
                cost: 0.0,
                unpriced: true,
            };
        };
        let prompt_tokens = prompt_tokens.max(0);
        let completion_tokens = completion_tokens.max(0);
        let cached_tokens = cached_tokens.max(0);
        let cache_creation_tokens = cache_creation_tokens.max(0);
        let uncached_prompt = if prompt_includes_cached {
            (prompt_tokens - cached_tokens).max(0)
        } else {
            prompt_tokens
        };
        let input_rate = rate_of(&p, "input_cost_per_token").unwrap_or(0.0);
        let output_rate = rate_of(&p, "output_cost_per_token").unwrap_or(0.0);
        let cached_rate = rate_of(&p, "cache_read_input_cost_per_token").unwrap_or(input_rate);
        let cache_creation_rate =
            rate_of(&p, "cache_creation_input_cost_per_token").unwrap_or(input_rate);
        let total = (uncached_prompt as f64) * input_rate
            + (cached_tokens as f64) * cached_rate
            + (cache_creation_tokens as f64) * cache_creation_rate
            + (completion_tokens as f64) * output_rate;
        CostState {
            cost: py_round(total, 8),
            unpriced: false,
        }
    }

    /// The effective rate dict for *model_id* on this provider, or None.
    ///
    /// Precedence is most-specific-first: provider account, then provider
    /// type, then the model's base (all-providers) rates. A scoped override
    /// may set only some rates — the rest inherit from the base.
    pub fn resolve(
        &self,
        model_id: &str,
        provider_type: Option<&str>,
        provider_name: Option<&str>,
    ) -> Option<Map<String, Value>> {
        self.lookup(model_id, provider_type, provider_name)
    }

    /// Try multiple lookup strategies for a model's pricing entry.
    ///
    /// The gateway calls cost() with `f"{provider_type}/{model_id}"` (e.g.
    /// `"openrouter/anthropic/claude-sonnet-4-20250514"`). The pricing table
    /// keys on the bare model id. Try in order: the full key, then each
    /// successive slash-trimmed tail.
    fn lookup(
        &self,
        model_id: &str,
        provider_type: Option<&str>,
        provider_name: Option<&str>,
    ) -> Option<Map<String, Value>> {
        let mut candidates = vec![model_id.to_string()];
        // For "openrouter/anthropic/claude-sonnet-4-20250514" this tries
        // "anthropic/claude-sonnet-4-20250514", then
        // "claude-sonnet-4-20250514".
        let parts: Vec<&str> = model_id.split('/').collect();
        for i in 1..parts.len() {
            candidates.push(parts[i..].join("/"));
        }
        for key in candidates {
            let Some(entry) = self.prices.get(&key) else {
                continue;
            };
            let merged = Self::merge_scoped(entry, provider_type, provider_name);
            // An entry with no usable rates (a scope-only entry whose scope
            // did not match) is not a price — keep walking rather than
            // returning a truthy dict that the caller would treat as priced.
            if merged.is_some() {
                return merged;
            }
        }
        None
    }

    /// Overlay the winning scope onto an entry's base rates.
    ///
    /// Returns None when the result carries no rates at all, so callers can
    /// treat it as unpriced instead of raising on a missing key.
    fn merge_scoped(
        entry: &Map<String, Value>,
        provider_type: Option<&str>,
        provider_name: Option<&str>,
    ) -> Option<Map<String, Value>> {
        let scopes = entry.get("providers").and_then(Value::as_object);
        // Python: `if provider_name and provider_name in scopes: ... elif
        // provider_type in scopes: ...` — presence of the account key (even
        // with an empty override) suppresses the provider-type fallback, and
        // `if scoped:` only overlays a non-empty override dict.
        let mut scoped: Option<&Map<String, Value>> = None;
        let mut account_key_present = false;
        if let (Some(name), Some(scopes)) = (provider_name.filter(|s| !s.is_empty()), scopes) {
            if let Some(raw) = scopes.get(name) {
                account_key_present = true;
                scoped = raw.as_object().filter(|m| !m.is_empty());
            }
        }
        if !account_key_present {
            if let (Some(t), Some(scopes)) = (provider_type.filter(|s| !s.is_empty()), scopes) {
                if let Some(raw) = scopes.get(t) {
                    scoped = raw.as_object().filter(|m| !m.is_empty());
                }
            }
        }
        let mut base = Map::new();
        for (k, v) in entry {
            if k != "providers" {
                base.insert(k.clone(), v.clone());
            }
        }
        if let Some(scoped) = scoped {
            for (k, v) in scoped {
                base.insert(k.clone(), v.clone());
            }
        }
        if !base.contains_key("input_cost_per_token") || !base.contains_key("output_cost_per_token")
        {
            return None;
        }
        Some(base)
    }
}

/// Python `round(x, n)` — exact round-half-to-even on the binary float's
/// shortest decimal value (Rust's fixed-precision formatter is exact decimal
/// with half-even rounding, unlike `(x * 10^n).round()` which is half-away
/// and multiplies rounding error).
pub fn py_round(x: f64, ndigits: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.prec$}", prec = ndigits)
        .parse::<f64>()
        .unwrap_or(x)
}

fn rate_of(p: &Map<String, Value>, key: &str) -> Option<f64> {
    p.get(key).and_then(Value::as_f64)
}

/// Estimate token count for *text*.
///
/// Uses tiktoken when available (accurate for OpenAI models); falls back to
/// the chars/4 heuristic for unknown models.
pub fn estimate_tokens(text: &str, model: Option<&str>) -> i64 {
    if text.is_empty() {
        return 0;
    }
    // Try tiktoken for OpenAI-family models.
    if let Some(model) = model {
        if let Some(enc) = get_tiktoken_encoding(model) {
            // `encode_ordinary`: a client can trivially echo a special-token
            // string (e.g. in a tool result), and the special-token path
            // raises — a client-triggerable 500 on the request path
            // (AUDIT #330).
            return enc.encode_ordinary(text).len() as i64;
        }
    }
    std::cmp::max(1, (text.chars().count() / 4) as i64)
}

/// Async wrapper around [`estimate_tokens`]: offloads the (potentially
/// blocking) BPE load to a worker thread so the event loop is not blocked in
/// async stream-pump coroutines.
pub async fn estimate_tokens_async(text: String, model: Option<String>) -> i64 {
    let fallback = std::cmp::max(1, (text.chars().count() / 4) as i64);
    tokio::task::spawn_blocking(move || estimate_tokens(&text, model.as_deref()))
        .await
        .unwrap_or(fallback)
}

/// Map common model prefixes to tiktoken encoding names.
///
/// Claude models are listed deliberately: tiktoken is not Anthropic's
/// tokenizer, but it is a far closer proxy than chars/4 for the same text.
const MODEL_ENCODING: &[(&str, &str)] = &[
    ("gpt-4o", "o200k_base"),
    ("gpt-4-turbo", "cl100k_base"),
    ("gpt-4", "cl100k_base"),
    ("gpt-3.5", "cl100k_base"),
    ("text-embedding", "cl100k_base"),
    ("claude", "cl100k_base"),
];

/// Approximate the prompt tokens an image or document payload costs.
///
/// Neither provider bills base64 media by its encoded length, and the
/// gateway has no decoder for every format, so this works from the byte size
/// with per-format density factors: PNG is lossless (large for a given area,
/// ~0.35 bytes/px), JPEG/WebP are ~0.10; PDFs are billed per rendered page.
/// It exists so a screenshot is not billed as zero.
pub fn estimate_media_tokens(payload_bytes: i64, mime: &str) -> i64 {
    if payload_bytes <= 0 {
        return 0;
    }
    let mime = mime.to_lowercase();
    // base64 inflates by 4/3; recover the raw byte count.
    let raw = std::cmp::max(1, (payload_bytes * 3) / 4);
    if mime.contains("pdf") {
        let pages = std::cmp::max(1, raw / 3500);
        return pages * 1500;
    }
    if mime.contains("png") {
        return std::cmp::max(1, raw / 260);
    }
    if mime.contains("jpeg") || mime.contains("jpg") || mime.contains("webp") {
        return std::cmp::max(1, raw / 750);
    }
    if mime.contains("gif") {
        return std::cmp::max(1, raw / 500);
    }
    // Unknown image/document format: assume the JPEG-ish density.
    std::cmp::max(1, raw / 750)
}

/// Return the tiktoken encoding name for *model*, or None if unknown.
fn model_to_encoding(model: &str) -> Option<&'static str> {
    let lower = model.to_lowercase();
    MODEL_ENCODING
        .iter()
        .find(|(prefix, _)| lower.starts_with(prefix))
        .map(|(_, enc)| *enc)
}

/// Cache of tiktoken encoding instances, keyed by encoding name. The
/// get_encoding call is expensive (BPE merge-table load); caching avoids
/// repeating it on every `estimate_tokens` call.
///
/// `None` caches a model with no known encoding.
type EncodingCache = HashMap<&'static str, Option<Arc<tiktoken_rs::CoreBPE>>>;

fn get_tiktoken_encoding(model: &str) -> Option<Arc<tiktoken_rs::CoreBPE>> {
    let name = model_to_encoding(model)?;
    static CACHE: OnceLock<Mutex<EncodingCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock();
    if let Some(cached) = guard.get(name) {
        return cached.clone();
    }
    let built = match name {
        "o200k_base" => tiktoken_rs::o200k_base().ok().map(Arc::new),
        "cl100k_base" => tiktoken_rs::cl100k_base().ok().map(Arc::new),
        _ => None,
    };
    guard.insert(name, built.clone());
    built
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: serde_json::Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn engine() -> CostEngine {
        let mut overrides = HashMap::new();
        overrides.insert(
            "gpt-4o".to_string(),
            obj(serde_json::json!({
                "input_cost_per_token": 3e-6,
                "output_cost_per_token": 15e-6,
                "cache_read_input_cost_per_token": 1.5e-6,
                "cache_creation_input_cost_per_token": 3.75e-6,
            })),
        );
        let mut e = CostEngine::new(Some(overrides));
        e.register("plain", 1e-6, 2e-6);
        e
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-12
    }

    #[test]
    fn prices_usage_and_rounds_to_8_decimals() {
        let e = engine();
        let st = e.cost_with_status("gpt-4o", 1000, 500, 200, 100, true, None, None);
        assert!(!st.unpriced);
        // uncached 800*3e-6 + 200*1.5e-6 + 100*3.75e-6 + 500*15e-6
        let want: f64 = 800.0 * 3e-6 + 200.0 * 1.5e-6 + 100.0 * 3.75e-6 + 500.0 * 15e-6;
        assert!(close(st.cost, py_round(want, 8)));
    }

    #[test]
    fn prompt_includes_cached_changes_the_base_branch() {
        let e = engine();
        let a = e.cost("plain", 1000, 100, 400, 0, true, None, None);
        let b = e.cost("plain", 1000, 100, 400, 0, false, None, None);
        assert!(b > a);
        // includes: uncached 600 → 600*1e-6 + 400*1e-6 + 100*2e-6
        assert!(close(a, 0.0012), "got {a}");
        // excludes: 1000*1e-6 + 400*1e-6 + 100*2e-6
        assert!(close(b, 0.0016), "got {b}");
    }

    #[test]
    fn negatives_are_clamped_not_credited() {
        let e = engine();
        let st = e.cost_with_status("plain", -100, -50, -10, -5, true, None, None);
        assert!(!st.unpriced);
        assert_eq!(st.cost, 0.0);
    }

    #[test]
    fn unpriced_model_costs_zero_and_flags() {
        let e = engine();
        let st = e.cost_with_status("unknown-model", 10, 10, 0, 0, true, None, None);
        assert_eq!(st.cost, 0.0);
        assert!(st.unpriced);
    }

    #[test]
    fn slash_trimmed_tails_resolve() {
        let e = engine();
        let st = e.cost_with_status("openrouter/gpt-4o", 1000, 0, 0, 0, true, None, None);
        assert!(!st.unpriced);
        assert!(close(st.cost, 0.003), "got {}", st.cost);
        let st = e.cost_with_status("a/b/plain", 1000, 0, 0, 0, true, None, None);
        assert!(close(st.cost, 0.001));
    }

    #[test]
    fn scoped_overrides_account_beats_type() {
        let mut overrides = HashMap::new();
        overrides.insert(
            "m".to_string(),
            obj(serde_json::json!({
                "input_cost_per_token": 1e-6,
                "output_cost_per_token": 1e-6,
                "providers": {
                    "acme": {"input_cost_per_token": 2e-6},
                    "acme-main": {"input_cost_per_token": 3e-6},
                },
            })),
        );
        let e = CostEngine::new(Some(overrides));
        assert!(close(
            e.cost("m", 1000, 0, 0, 0, true, Some("acme"), None),
            0.002
        ));
        assert!(close(
            e.cost("m", 1000, 0, 0, 0, true, Some("acme"), Some("acme-main")),
            0.003
        ));
        // unknown scope → base rate
        assert!(close(
            e.cost("m", 1000, 0, 0, 0, true, Some("other"), None),
            0.001
        ));
    }

    #[test]
    fn scope_only_entries_are_unpriced() {
        let mut overrides = HashMap::new();
        overrides.insert(
            "s".to_string(),
            obj(serde_json::json!({
                "providers": {"x": {"input_cost_per_token": 1e-6}},
            })),
        );
        let e = CostEngine::new(Some(overrides));
        assert!(
            e.cost_with_status("s", 1, 1, 0, 0, true, Some("x"), None)
                .unpriced
        );
        assert!(
            e.cost_with_status("s", 1, 1, 0, 0, true, None, None)
                .unpriced
        );
    }

    #[test]
    fn register_preserves_existing_scopes() {
        let mut overrides = HashMap::new();
        overrides.insert(
            "m".to_string(),
            obj(serde_json::json!({
                "input_cost_per_token": 1e-6,
                "output_cost_per_token": 1e-6,
                "providers": {"x": {"input_cost_per_token": 5e-6}},
            })),
        );
        let mut e = CostEngine::new(Some(overrides));
        e.register("m", 9e-6, 9e-6);
        assert!(close(
            e.cost("m", 1000, 0, 0, 0, true, Some("x"), None),
            0.005
        ));
        assert!(close(e.cost("m", 1000, 0, 0, 0, true, None, None), 0.009));
    }

    #[test]
    fn token_estimates() {
        assert_eq!(estimate_tokens("", None), 0);
        assert_eq!(estimate_tokens("hello world", Some("mystery-model")), 2);
        // 4 chars // 4 == 1, and the heuristic floors at one
        assert_eq!(estimate_tokens("abcd", Some("mystery-model")), 1);
        assert_eq!(estimate_tokens("x", Some("mystery-model")), 1);
        // tiktoken path: "hello world" is two tokens on both encodings
        assert_eq!(estimate_tokens("hello world", Some("gpt-4o")), 2);
        assert_eq!(estimate_tokens("hello world", Some("claude-3-opus")), 2);
    }

    #[tokio::test]
    async fn token_estimates_async() {
        assert_eq!(
            estimate_tokens_async("hello world".to_string(), Some("gpt-4o".to_string())).await,
            2
        );
        assert_eq!(estimate_tokens_async("".to_string(), None).await, 0);
    }

    #[test]
    fn media_token_estimates() {
        assert_eq!(estimate_media_tokens(0, "image/png"), 0);
        assert_eq!(estimate_media_tokens(-5, "image/png"), 0);
        // 1000 bytes → raw 750 → 750/260 = 2
        assert_eq!(estimate_media_tokens(1000, "image/png"), 2);
        assert_eq!(estimate_media_tokens(1000, "image/jpeg"), 1);
        assert_eq!(estimate_media_tokens(1000, "image/webp"), 1);
        assert_eq!(estimate_media_tokens(1000, "image/gif"), 1);
        assert_eq!(estimate_media_tokens(1000, ""), 1);
        // 1_000_000 bytes → raw 750_000 → 214 pages * 1500
        assert_eq!(
            estimate_media_tokens(1_000_000, "application/pdf"),
            (750_000 / 3500) * 1500
        );
    }

    #[test]
    fn model_prefix_map() {
        assert_eq!(model_to_encoding("gpt-4o-mini"), Some("o200k_base"));
        assert_eq!(model_to_encoding("GPT-4-turbo"), Some("cl100k_base"));
        assert_eq!(model_to_encoding("gpt-4"), Some("cl100k_base"));
        assert_eq!(model_to_encoding("gpt-3.5-turbo"), Some("cl100k_base"));
        assert_eq!(
            model_to_encoding("text-embedding-3-small"),
            Some("cl100k_base")
        );
        assert_eq!(model_to_encoding("claude-sonnet-4"), Some("cl100k_base"));
        assert_eq!(model_to_encoding("llama-3"), None);
    }

    #[test]
    fn py_round_is_half_even_not_half_away() {
        assert_eq!(py_round(0.125, 2), 0.12);
        assert_eq!(py_round(0.375, 2), 0.38);
        assert_eq!(py_round(2.675, 2), 2.67);
        assert_eq!(py_round(0.5 * 1e-8, 8), py_round(5e-9, 8));
    }

    #[test]
    fn empty_account_scope_suppresses_type_fallback() {
        let mut overrides = HashMap::new();
        overrides.insert(
            "m".to_string(),
            obj(serde_json::json!({
                "input_cost_per_token": 1e-6,
                "output_cost_per_token": 1e-6,
                "providers": {
                    "acct": {},
                    "acme": {"input_cost_per_token": 7e-6},
                },
            })),
        );
        let e = CostEngine::new(Some(overrides));
        // Python `scoped = {}` -> falsy -> base rate 1e-6, NOT type's 7e-6.
        assert!(close(
            e.cost("m", 1000, 0, 0, 0, true, Some("acme"), Some("acct")),
            0.001
        ));
        // Missing account key still resolves provider type scope.
        assert!(close(
            e.cost("m", 1000, 0, 0, 0, true, Some("acme"), Some("other-acct")),
            0.007
        ));
    }
}
