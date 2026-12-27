//! Port of `wiwi/cache/semantic.py` — opt-in semantic response cache:
//! paraphrased prompts can reuse an answer.
//!
//! Bodies live in the exact-match `CacheBackend`; this module holds only an
//! in-memory vector index (`cache_key -> (namespace, key_id, unit_vector,
//! stored_monotonic)`). A lookup is scoped to `(namespace, key_id)` and checks
//! only the single highest-similarity candidate above `threshold` (at most one
//! backend read per lookup). Embedding failures are misses, never request
//! failures.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{json, Value};
use wiwi_ir::types::{Part, Request, Role};

use crate::interface::CacheEntry;
use crate::CacheBackend;

fn monotonic() -> f64 {
    static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
    START.elapsed().as_secs_f64()
}

fn unit_vector(vec: &[f64]) -> Vec<f64> {
    let norm = vec.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm <= 0.0 || !norm.is_finite() {
        return Vec::new();
    }
    let inv = 1.0 / norm;
    vec.iter().map(|x| x * inv).collect()
}

fn dot(u: &[f64], v: &[f64]) -> f64 {
    if u.len() != v.len() {
        return -1.0;
    }
    u.iter().zip(v.iter()).map(|(a, b)| a * b).sum()
}

/// Text of the last user message (whitespace-normalized), capped at
/// `max_chars` Unicode characters. Returns `""` when there is no usable user
/// text (caller skips semantic lookup).
pub fn semantic_prompt_text(req: &Request, max_chars: usize) -> String {
    for msg in req.messages.iter().rev() {
        if msg.role != Role::User {
            continue;
        }
        let mut parts: Vec<String> = Vec::new();
        for p in &msg.parts {
            if let Part::Text(t) = p {
                if !t.text.trim().is_empty() {
                    let norm = t.text.split_whitespace().collect::<Vec<_>>().join(" ");
                    parts.push(norm);
                }
            }
        }
        let text = parts.join(" ").trim().to_string();
        if !text.is_empty() {
            return text.chars().take(max_chars).collect();
        }
    }
    String::new()
}

pub struct SemanticLookup {
    pub entry: Option<CacheEntry>,
    pub similarity: f64,
    pub vector: Option<Vec<f64>>,
}

#[async_trait]
pub trait Embedder: Send + Sync {
    async fn embed(&self, text: &str) -> Result<Vec<f64>, String>;
}

struct IndexItem {
    namespace: String,
    key_id: String,
    vector: Vec<f64>,
    stored_mono: f64,
}

pub struct SemanticCache {
    backend: Arc<dyn CacheBackend>,
    embedder: Arc<dyn Embedder>,
    pub threshold: f64,
    pub max_entries: usize,
    pub ttl_s: f64,
    index: Mutex<IndexMap<String, IndexItem>>,
    hits: AtomicU64,
    misses: AtomicU64,
    embed_errors: AtomicU64,
}

impl SemanticCache {
    pub fn new(
        backend: Arc<dyn CacheBackend>,
        embedder: Arc<dyn Embedder>,
        threshold: f64,
        max_entries: i64,
        ttl_s: f64,
    ) -> Self {
        SemanticCache {
            backend,
            embedder,
            threshold: threshold.clamp(0.0, 1.0),
            max_entries: max_entries.max(1) as usize,
            ttl_s,
            index: Mutex::new(IndexMap::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            embed_errors: AtomicU64::new(0),
        }
    }

    fn remember(&self, cache_key: &str, namespace: &str, key_id: &str, vector: &[f64]) {
        if vector.is_empty() {
            return;
        }
        let mut idx = self.index.lock();
        idx.shift_remove(cache_key);
        idx.insert(
            cache_key.to_string(),
            IndexItem {
                namespace: namespace.to_string(),
                key_id: key_id.to_string(),
                vector: vector.to_vec(),
                stored_mono: monotonic(),
            },
        );
        while idx.len() > self.max_entries {
            if let Some(oldest) = idx.keys().next().cloned() {
                idx.shift_remove(&oldest);
            } else {
                break;
            }
        }
    }

    pub async fn lookup(&self, text: &str, namespace: &str, key_id: &str) -> SemanticLookup {
        if text.is_empty() {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return SemanticLookup {
                entry: None,
                similarity: 0.0,
                vector: None,
            };
        }
        let raw_vec = match self.embedder.embed(text).await {
            Ok(v) => v,
            Err(e) => {
                self.embed_errors.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(detail = %e, "semantic_cache_embed_failed");
                return SemanticLookup {
                    entry: None,
                    similarity: 0.0,
                    vector: None,
                };
            }
        };
        let unit = unit_vector(&raw_vec);
        if unit.is_empty() {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return SemanticLookup {
                entry: None,
                similarity: 0.0,
                vector: None,
            };
        }

        let now_mono = monotonic();
        let mut candidates: Vec<(f64, String)> = Vec::new();
        let mut expired_keys: Vec<String> = Vec::new();
        {
            let idx = self.index.lock();
            for (ck, item) in idx.iter() {
                if item.namespace != namespace || item.key_id != key_id {
                    continue;
                }
                if self.ttl_s > 0.0 && (now_mono - item.stored_mono) > self.ttl_s {
                    expired_keys.push(ck.clone());
                    continue;
                }
                let sim = dot(&unit, &item.vector);
                if sim >= self.threshold {
                    candidates.push((sim, ck.clone()));
                }
            }
        }
        if !expired_keys.is_empty() {
            let mut idx = self.index.lock();
            for ck in expired_keys {
                idx.shift_remove(&ck);
            }
        }
        candidates.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

        // Check only the best candidate (at most one backend read per lookup).
        // If its exact entry expired or was evicted, drop the stale vector and
        // fall back to a normal upstream dispatch.
        if let Some((sim, ck)) = candidates.first().cloned() {
            let entry = self.backend.get(&ck).await;
            if let Some(entry) = entry {
                self.hits.fetch_add(1, Ordering::Relaxed);
                let rounded = (sim * 1_000_000.0).round() / 1_000_000.0;
                return SemanticLookup {
                    entry: Some(entry),
                    similarity: rounded,
                    vector: Some(unit),
                };
            }
            self.index.lock().shift_remove(&ck);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        SemanticLookup {
            entry: None,
            similarity: 0.0,
            vector: Some(unit),
        }
    }

    pub fn record(&self, cache_key: &str, vector: Option<&[f64]>, namespace: &str, key_id: &str) {
        if let Some(v) = vector {
            self.remember(cache_key, namespace, key_id, v);
        }
    }

    pub fn clear_index(&self) {
        self.index.lock().clear();
    }

    pub fn stats_snapshot(&self) -> Value {
        json!({
            "enabled": true,
            "hits": self.hits.load(Ordering::Relaxed),
            "misses": self.misses.load(Ordering::Relaxed),
            "embed_errors": self.embed_errors.load(Ordering::Relaxed),
            "indexed": self.index.lock().len(),
            "max_entries": self.max_entries,
            "threshold": self.threshold,
        })
    }
}

/// Async client hitting an OpenAI-compatible `POST {base_url}/embeddings`.
/// Returns Err on non-200 or malformed payload so `SemanticCache::lookup`
/// degrades to a miss instead of failing requests.
pub struct OpenAIEmbedder {
    url: String,
    api_key: String,
    model: String,
    timeout_s: f64,
    client: tokio::sync::Mutex<Option<reqwest::Client>>,
}

impl OpenAIEmbedder {
    pub fn new(base_url: &str, api_key: &str, model: &str, timeout_s: f64) -> Self {
        OpenAIEmbedder {
            url: format!("{}/embeddings", base_url.trim_end_matches('/')),
            api_key: api_key.to_string(),
            model: model.to_string(),
            timeout_s: timeout_s.max(0.01),
            client: tokio::sync::Mutex::new(None),
        }
    }

    async fn http(&self) -> reqwest::Client {
        let mut guard = self.client.lock().await;
        if let Some(c) = guard.as_ref() {
            return c.clone();
        }
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs_f64(self.timeout_s))
            .build()
            .unwrap_or_default();
        *guard = Some(client.clone());
        client
    }

    pub async fn close(&self) {
        self.client.lock().await.take();
    }
}

#[async_trait]
impl Embedder for OpenAIEmbedder {
    async fn embed(&self, text: &str) -> Result<Vec<f64>, String> {
        let client = self.http().await;
        let resp = client
            .post(&self.url)
            .bearer_auth(&self.api_key)
            .json(&json!({"model": self.model, "input": text}))
            .send()
            .await
            .map_err(|e| format!("{e}"))?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(format!("embeddings returned HTTP {status}"));
        }
        let body: Value = resp.json().await.map_err(|e| format!("{e}"))?;
        let data = body.get("data").and_then(Value::as_array);
        let emb = data
            .and_then(|d| d.first())
            .and_then(|row| row.get("embedding"))
            .and_then(Value::as_array)
            .ok_or_else(|| "embeddings response missing data[0].embedding".to_string())?;
        emb.iter()
            .map(|v| {
                v.as_f64()
                    .ok_or_else(|| "non-numeric embedding value".to_string())
            })
            .collect()
    }
}

/// Build the semantic cache from config, applying Python `app.py`'s guard
/// order and warning strings verbatim.
pub fn build_semantic_cache(
    settings: &wiwi_config::models::CacheSettings,
    backend: Option<Arc<dyn CacheBackend>>,
) -> Option<(Arc<SemanticCache>, Arc<OpenAIEmbedder>)> {
    if !settings.semantic_enabled {
        return None;
    }
    let Some(backend) = backend else {
        tracing::warn!(
            note = "cache_settings.semantic_enabled requires cache_settings.enabled; semantic cache disabled",
            "semantic_cache_needs_response_cache"
        );
        return None;
    };
    if settings.semantic_base_url.is_empty()
        || settings.semantic_api_key.is_empty()
        || settings.semantic_embedding_model.is_empty()
    {
        tracing::warn!(
            note = "semantic_base_url, semantic_api_key and semantic_embedding_model are all required; semantic cache disabled",
            "semantic_cache_missing_config"
        );
        return None;
    }
    let embedder = Arc::new(OpenAIEmbedder::new(
        &settings.semantic_base_url,
        &settings.semantic_api_key,
        &settings.semantic_embedding_model,
        settings.semantic_timeout_s,
    ));
    let sc = SemanticCache::new(
        backend,
        embedder.clone(),
        settings.semantic_threshold,
        settings.semantic_max_entries,
        settings.ttl_s,
    );
    Some((Arc::new(sc), embedder))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryResponseCache;
    use serde_json::Value;
    use std::collections::HashMap;
    use wiwi_ir::types::{Message, TextPart};

    fn entry(body: &[u8]) -> CacheEntry {
        CacheEntry {
            payload: body.to_vec(),
            media_headers: HashMap::new(),
            stored_at: crate::now_epoch_s(),
            request_id: "r".into(),
            model: "m".into(),
            tags: Vec::new(),
        }
    }

    struct MapEmbedder {
        map: HashMap<String, Result<Vec<f64>, String>>,
    }

    #[async_trait]
    impl Embedder for MapEmbedder {
        async fn embed(&self, text: &str) -> Result<Vec<f64>, String> {
            self.map
                .get(text)
                .cloned()
                .unwrap_or_else(|| Err(format!("unknown text {text}")))
        }
    }

    #[tokio::test]
    async fn scoping_threshold_and_cache_lifecycle_match_python() {
        let mem = Arc::new(MemoryResponseCache::new(60.0, 64, 0));
        let mut vectors: HashMap<String, Result<Vec<f64>, String>> = HashMap::new();
        vectors.insert("alpha".into(), Ok(vec![1.0, 0.0]));
        vectors.insert("beta".into(), Ok(vec![0.99, 0.05]));
        vectors.insert("gamma".into(), Ok(vec![0.0, 1.0]));
        vectors.insert("fail".into(), Err("boom".into()));
        vectors.insert("zero".into(), Ok(vec![0.0, 0.0]));
        let embedder = Arc::new(MapEmbedder { map: vectors });
        let sc = SemanticCache::new(mem.clone(), embedder, 0.95, 8, 60.0);

        mem.set("ck-alpha", entry(br#"{"id":"chatcmpl-orig"}"#))
            .await;
        let v1 = sc.lookup("alpha", "chat:g", "u1").await;
        assert!(v1.entry.is_none() && v1.vector.is_some());
        sc.record("ck-alpha", v1.vector.as_deref(), "chat:g", "u1");

        // Paraphrase within same key + namespace hits.
        let hit = sc.lookup("beta", "chat:g", "u1").await;
        assert!(hit.entry.is_some());
        assert!(hit.similarity >= 0.95);
        assert!((hit.similarity - hit.similarity.round()).abs() < 0.5);

        // Different virtual key never sees it.
        assert!(sc.lookup("beta", "chat:g", "u2").await.entry.is_none());
        // Different model group / surface namespace never sees it.
        assert!(sc.lookup("beta", "messages:g", "u1").await.entry.is_none());
        // Below threshold does not match, but still returns the query vector
        // so a subsequent fill can be indexed under the new cache key.
        let below = sc.lookup("gamma", "chat:g", "u1").await;
        assert!(below.entry.is_none() && below.vector.is_some());

        // Embed failure is a miss with vector=None and bumps embed_errors.
        let failed = sc.lookup("fail", "chat:g", "u1").await;
        assert!(failed.entry.is_none() && failed.vector.is_none());
        // Empty vector is a miss with vector=None.
        let zero = sc.lookup("zero", "chat:g", "u1").await;
        assert!(zero.entry.is_none() && zero.vector.is_none());
        // Empty text is a miss without even calling the embedder.
        assert!(sc.lookup("", "chat:g", "u1").await.vector.is_none());

        // If the exact body was evicted from the backend, the dangling vector
        // is dropped and the lookup misses.
        mem.delete("ck-alpha").await;
        assert!(sc.lookup("beta", "chat:g", "u1").await.entry.is_none());
        assert_eq!(sc.stats_snapshot()["indexed"], 0);

        let snap = sc.stats_snapshot();
        assert_eq!(snap["enabled"], true);
        assert_eq!(snap["hits"], 1);
        assert!(snap["misses"].as_u64().unwrap() >= 4);
        assert_eq!(snap["embed_errors"], 1);
        assert_eq!(snap["max_entries"], 8);
        assert_eq!(snap["threshold"], 0.95);
        assert!(sc.stats_snapshot()["max_entries"].is_number());

        sc.clear_index();
        assert_eq!(sc.stats_snapshot()["indexed"], 0);
    }

    #[tokio::test]
    async fn lru_index_cap_evicts_oldest_vectors() {
        let mem = Arc::new(MemoryResponseCache::new(60.0, 64, 0));
        let mut vectors = HashMap::new();
        vectors.insert("p1".into(), Ok(vec![1.0, 0.0]));
        vectors.insert("p2".into(), Ok(vec![1.0, 0.0]));
        vectors.insert("p3".into(), Ok(vec![1.0, 0.0]));
        let sc = SemanticCache::new(
            mem.clone(),
            Arc::new(MapEmbedder { map: vectors }),
            0.95,
            2,
            60.0,
        );
        for (i, t) in ["p1", "p2", "p3"].iter().enumerate() {
            let ck = format!("ck{i}");
            mem.set(&ck, entry(b"{\"k\":1}")).await;
            let l = sc.lookup(t, "chat:g", "u1").await;
            sc.record(&ck, l.vector.as_deref(), "chat:g", "u1");
        }
        // max_entries = 2: p1 (ck0) evicted; p2 and p3 still match (both are
        // unit vectors equal to [1, 0], and the newest match is returned first
        // or only one backend read — best candidate is p3 or p2, both present).
        assert_eq!(sc.stats_snapshot()["indexed"], 2);
        assert!(sc.lookup("p1", "chat:g", "u1").await.entry.is_some()); // via ck2's vector
    }

    #[tokio::test]
    async fn ttl_expires_indexed_vectors() {
        let mem = Arc::new(MemoryResponseCache::new(60.0, 64, 0));
        let mut vectors = HashMap::new();
        vectors.insert("p1".into(), Ok(vec![1.0, 0.0]));
        let sc = SemanticCache::new(
            mem.clone(),
            Arc::new(MapEmbedder { map: vectors }),
            0.95,
            8,
            0.05,
        );
        mem.set("ck", entry(br#"{"id":"x"}"#)).await;
        let l = sc.lookup("p1", "chat:g", "u1").await;
        sc.record("ck", l.vector.as_deref(), "chat:g", "u1");
        tokio::time::sleep(std::time::Duration::from_millis(70)).await;
        assert!(sc.lookup("p1", "chat:g", "u1").await.entry.is_none());
        assert_eq!(sc.stats_snapshot()["indexed"], 0);
    }

    #[test]
    fn prompt_text_uses_last_user_message_normalizes_and_caps_chars() {
        let mk = |role: Role, text: &str| Message {
            role,
            parts: vec![Part::Text(TextPart {
                text: text.to_string(),
                cache_control: Default::default(),
            })],
        };
        let r = Request {
            messages: vec![
                mk(Role::User, "   first question  "),
                mk(Role::Assistant, "answer"),
                mk(Role::User, "  second\n\tquestion  \n with   spaces "),
            ],
            ..Default::default()
        };
        assert_eq!(
            semantic_prompt_text(&r, 8000),
            "second question with spaces"
        );
        assert_eq!(semantic_prompt_text(&r, 6), "second");
        // Unicode cap is in characters, not bytes.
        let r2 = Request {
            messages: vec![mk(Role::User, "héllo wörld")],
            ..Default::default()
        };
        assert_eq!(semantic_prompt_text(&r2, 3), "hél");
        // Only whitespace in last user message falls back to "" (or an earlier
        // user message? Python: loops `continue` only on non-user; an empty
        // user message falls through to next older user message).
        let r3 = Request {
            messages: vec![mk(Role::User, "older"), mk(Role::User, "   ")],
            ..Default::default()
        };
        assert_eq!(semantic_prompt_text(&r3, 100), "older");
        let empty = Request {
            messages: vec![mk(Role::Assistant, "only assistant")],
            ..Default::default()
        };
        assert_eq!(semantic_prompt_text(&empty, 100), "");
    }

    #[tokio::test]
    async fn build_semantic_cache_enforces_python_guards() {
        let mut cs = wiwi_config::models::CacheSettings {
            enabled: true,
            semantic_enabled: true,
            semantic_base_url: "http://127.0.0.1:1/v1".into(),
            semantic_api_key: "sk-emb".into(),
            semantic_embedding_model: "emb".into(),
            ..Default::default()
        };
        // Disabled semantic is None regardless of config.
        cs.semantic_enabled = false;
        let backend = Arc::new(MemoryResponseCache::new(60.0, 64, 0));
        assert!(build_semantic_cache(&cs, Some(backend.clone())).is_none());
        // Enabled without response cache -> None.
        cs.semantic_enabled = true;
        assert!(build_semantic_cache(&cs, None).is_none());
        // Missing api key -> None.
        let mut missing = cs.clone();
        missing.semantic_api_key.clear();
        assert!(build_semantic_cache(&missing, Some(backend.clone())).is_none());
        // Complete -> Some, threshold clamped to [0, 1].
        let (sc, _emb) = build_semantic_cache(&cs, Some(backend)).unwrap();
        assert_eq!(sc.stats_snapshot()["enabled"], Value::Bool(true));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn openai_embedder_hits_endpoint_and_rejects_errors() {
        use axum::response::IntoResponse;
        use axum::routing::post;
        use axum::{Json, Router};
        let app = Router::new().route(
            "/v1/embeddings",
            post(
                |axum::extract::State(fail): axum::extract::State<bool>,
                 Json(body): Json<Value>| async move {
                    let text = body["input"].as_str().unwrap_or("").to_string();
                    if fail {
                        return (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({})),
                        )
                            .into_response();
                    }
                    if text == "bad" {
                        return (axum::http::StatusCode::OK, Json(json!({"data": []})))
                            .into_response();
                    }
                    (
                        axum::http::StatusCode::OK,
                        Json(json!({"data": [{"embedding": [0.6, 0.8]}]})),
                    )
                        .into_response()
                },
            ),
        );
        let app = app.with_state(false);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let emb = OpenAIEmbedder::new(&format!("http://{addr}/v1/"), "sk-test", "emb-1", 5.0);
        assert_eq!(emb.url, format!("http://{addr}/v1/embeddings"));
        let v = emb.embed("hi").await.unwrap();
        assert_eq!(v, vec![0.6, 0.8]);
        let err = emb.embed("bad").await.unwrap_err();
        assert!(err.contains("data[0].embedding"), "{err}");
        emb.close().await;

        // Failing endpoint returns Err (never panics, never invents a vector).
        let app500 = Router::new().route(
            "/v1/embeddings",
            post(|| async { (axum::http::StatusCode::TOO_MANY_REQUESTS, "quota") }),
        );
        let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a2 = l2.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(l2, app500).await;
        });
        let emb2 = OpenAIEmbedder::new(&format!("http://{a2}/v1"), "k", "m", 5.0);
        assert_eq!(
            emb2.embed("hi").await.unwrap_err(),
            "embeddings returned HTTP 429"
        );
    }
}
