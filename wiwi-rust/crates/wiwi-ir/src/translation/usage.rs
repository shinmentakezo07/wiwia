//! Output-token cap range checks and prompt-count re-basing.

use serde_json::Value;

use crate::types::coerce_int;

/// The largest output-token cap any wire can carry. The JSON type is only
/// "integer", but the lowest common denominator across providers is a 32-bit
/// one, and no model's context comes within three orders of magnitude.
pub const MAX_OUTPUT_TOKENS: i64 = (i32::MAX) as i64;

/// Port of `check_output_cap` — range-check an already-resolved output-token
/// cap.
///
/// `None` (unset) passes unchanged. An integer out of range returns an error
/// message — the surfaces turn it into a dialect-correct 400 — rather than
/// being None-dropped: dropping a cap silently uncaps the completion, and
/// forwarding one no backend can represent only moved the rejection upstream
/// (AUDIT #629). `0` is in range on purpose: an explicit zero cap must
/// survive provider encoding (UPDATE.md Round 198, AUDIT #584).
pub fn check_output_cap(cap: Option<i64>, field: &str) -> Result<Option<i64>, String> {
    let Some(cap) = cap else { return Ok(None) };
    if cap < 0 {
        return Err(format!("'{field}' must not be negative (got {cap})"));
    }
    if cap > MAX_OUTPUT_TOKENS {
        return Err(format!(
            "'{field}' must be no greater than {MAX_OUTPUT_TOKENS} (got {cap})"
        ));
    }
    Ok(Some(cap))
}

/// Port of `wire_output_cap` — the output-token cap: `ir::coerce_int`
/// (None-drop when malformed), then [`check_output_cap`].
pub fn wire_output_cap(value: &Value, field: &str) -> Result<Option<i64>, String> {
    check_output_cap(coerce_int(value), field)
}

/// Port of `inclusive_prompt` — prompt count in the OpenAI convention: cache
/// reads INCLUDED in the total. `cached_in_prompt=false` (an Anthropic-shaped
/// upstream) means prompt excludes them, so the cached count is added. None —
/// emit verbatim rather than shift the total on a guess.
pub fn inclusive_prompt(prompt: i64, cached: i64, cached_in_prompt: Option<bool>) -> i64 {
    match cached_in_prompt {
        None => prompt,
        Some(true) => prompt,
        // Saturating, not `+`: Python's ints are arbitrary-precision so the
        // twin cannot overflow, but `i64` does — and a debug build PANICS
        // ("attempt to add with overflow") instead of returning. That
        // contradicts the totality contract AUDIT #682 established for this
        // helper ("junk degrades ... rather than raising mid-encode"), so the
        // arithmetic is made total here. Saturation is unreachable with real
        // token counts (they are bounded by a context window) and only
        // triggers on a synthetic `i64::MIN/MAX` pair, where clamping is a
        // strictly better outcome than aborting the request.
        Some(false) => prompt.saturating_add(cached),
    }
}

/// Port of `exclusive_prompt` — prompt count in the Anthropic convention:
/// cache reads EXCLUDED. `cached_in_prompt=true` (an OpenAI-shaped upstream)
/// means prompt includes them, so the cached count is subtracted. None —
/// verbatim, for the same reason as `inclusive_prompt`.
pub fn exclusive_prompt(prompt: i64, cached: i64, cached_in_prompt: Option<bool>) -> i64 {
    match cached_in_prompt {
        None => prompt,
        // Saturating for the same reason as `inclusive_prompt` above.
        Some(true) => prompt.saturating_sub(cached),
        Some(false) => prompt,
    }
}
