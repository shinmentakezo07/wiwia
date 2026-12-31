//! Port of `wiwi/cache/hit_rebase.py` — rebase a cached response body onto
//! the request that is being served.
//!
//! A cache hit replays the stored bytes, which were encoded for the request
//! that *produced* the entry. Its envelope identity — the response `id` and
//! the creation timestamp — therefore belongs to that earlier request, while
//! the caller is a different one (its own `x-wiwi-request-id` is in the
//! headers and in its log row). On the OpenAI Chat and Anthropic Messages
//! surfaces the `id` is an opaque handle, so the mismatch is cosmetic. On the
//! Responses surface it is not: `resp_<request_id>` is dereferenced by
//! `GET /v1/responses/{id}` and by `previous_response_id`, so a hit handed
//! the caller an id naming *someone else's* stored object (AUDIT #524).
//!
//! The body is already dialect-shaped at this point and this module has no
//! business branching on dialects, so the rebase is mechanical: keep
//! everything except the envelope identity, and regenerate that from the
//! current request id using the prefix the cached body itself carries.

use serde_json::Value;

/// `chatcmpl-<old>` -> `chatcmpl-<req_id>`.
///
/// The separator is whatever the cached id used (`-` or `_`), so this does
/// not need a per-dialect prefix table and cannot drift when a new surface
/// picks a new one. An id with no separator is left alone: guessing would be
/// worse than the stale value.
fn rebased_id(stored: &str, req_id: &str) -> String {
    if req_id.is_empty() {
        return stored.to_string();
    }
    for sep in ["-", "_"] {
        // `split(sep, 1)[0]`: the prefix up to the FIRST separator.
        if let Some(i) = stored.find(sep) {
            return format!("{}{}{}", &stored[..i], sep, req_id);
        }
    }
    stored.to_string()
}

/// Port of `rebase_cached_body`. Mutates in place: the caller owns the
/// freshly-deserialized cache payload, which is not shared with the cache
/// entry (that is stored as bytes), so no copy is allocated on this path.
///
/// Each field is rewritten only when present and shaped as expected — a
/// backend that stored something unexpected yields the original value rather
/// than a mangled one.
pub fn rebase_cached_body(body: &mut Value, req_id: &str) {
    let now = crate::now_epoch_s() as i64;
    let Value::Object(map) = body else {
        return;
    };
    if let Some(id) = map.get("id").and_then(|v| v.as_str()) {
        let new_id = rebased_id(id, req_id);
        if new_id != id {
            map.insert("id".to_string(), Value::String(new_id));
        }
    }
    // Chat uses `created` (epoch seconds), Responses `created_at`; both
    // describe when the answered response was produced, which is now.
    if let Some(created) = map.get_mut("created") {
        *created = Value::from(now);
    }
    if let Some(created_at) = map.get_mut("created_at") {
        *created_at = Value::from(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rebases_dash_ids_and_refreshes_created() {
        let mut body = json!({"id": "chatcmpl-abc", "created": 1});
        rebase_cached_body(&mut body, "req1");
        assert_eq!(body["id"], json!("chatcmpl-req1"));
        assert_ne!(body["created"], json!(1));
    }

    #[test]
    fn rebases_underscore_ids_and_created_at() {
        let mut body = json!({"id": "resp_old", "created_at": 5, "output": []});
        rebase_cached_body(&mut body, "req2");
        assert_eq!(body["id"], json!("resp_req2"));
        assert_ne!(body["created_at"], json!(5));
        // everything else is preserved
        assert_eq!(body["output"], json!([]));
    }

    #[test]
    fn dash_wins_over_underscore() {
        let mut body = json!({"id": "resp_x-y"});
        rebase_cached_body(&mut body, "r");
        assert_eq!(body["id"], json!("resp_x-r"));
    }

    #[test]
    fn no_separator_or_empty_req_id_leaves_id_alone() {
        let mut body = json!({"id": "plainid"});
        rebase_cached_body(&mut body, "req3");
        assert_eq!(body["id"], json!("plainid"));

        let mut body = json!({"id": "chatcmpl-old"});
        rebase_cached_body(&mut body, "");
        assert_eq!(body["id"], json!("chatcmpl-old"));
    }

    #[test]
    fn missing_id_is_not_added() {
        let mut body = json!({"created": 1});
        rebase_cached_body(&mut body, "r");
        assert_eq!(body.get("id"), None);
    }

    #[test]
    fn non_object_body_is_untouched() {
        let mut body = json!([1, 2, 3]);
        rebase_cached_body(&mut body, "r");
        assert_eq!(body, json!([1, 2, 3]));
    }
}
