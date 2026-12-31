//! Public gateway types and the base Gateway impl (constructor, headers, attempt logging).

use super::*;

/// Shared, admin-mutable price table.
pub type SharedCostEngine = Arc<RwLock<CostEngine>>;

/// Connection-pool limits mirroring Python's `httpx.Limits` configuration.
///
/// `reqwest` exposes no total `max_connections` cap; `max_connections` is kept
/// for parity with Python's `HttpPoolLimits` and `max_keepalive_connections`
/// caps idle keep-alive sockets per host via `pool_max_idle_per_host`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HttpPoolLimits {
    pub max_connections: usize,
    pub max_keepalive_connections: usize,
    pub keepalive_expiry_s: f64,
}

impl Default for HttpPoolLimits {
    fn default() -> Self {
        Self {
            max_connections: 200,
            max_keepalive_connections: 40,
            keepalive_expiry_s: 30.0,
        }
    }
}

/// A streaming item: a decoded IR delta, or a pre-encoded frame (SSE
/// keep-alive `ping`).
#[derive(Debug, Clone)]
pub enum StreamItem {
    Delta(dl::IRStreamDelta),
    Frame(Vec<u8>),
}

/// The consumer side of [`Gateway::stream`].
pub struct StreamOutput {
    pub rx: mpsc::Receiver<StreamItem>,
    /// Joins to the finished context (usage, cost, attempts, metadata).
    pub handle: JoinHandle<RequestContext>,
    /// Advisory metadata written by the pump before its first body line, so
    /// callers building SSE response headers see translation warnings without
    /// waiting for the whole pump to finish (`StreamOutput` runs on forked
    /// contexts whose metadata merges at stream end).
    pub live_metadata: Arc<StdMutex<Map<String, Value>>>,
}

/// On-demand 401 token refresh hook: `(provider, key label) -> rotated?`.
pub type RefreshHook =
    Arc<dyn Fn(String, String) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

/// A running stream pump (resolves to the pump's final context).
pub(crate) struct PumpHandle {
    pub(crate) task: JoinHandle<RequestContext>,
}

/// Port of `Gateway`.
pub struct Gateway {
    pub router: Arc<Router>,
    pub cost: SharedCostEngine,
    pub drop_params: bool,
    pub(crate) client: reqwest::Client,
    pub(crate) refresh_hooks: StdMutex<HashMap<String, RefreshHook>>,
}

impl Gateway {
    pub fn new(router: Arc<Router>, cost: SharedCostEngine, drop_params: bool) -> Arc<Gateway> {
        Self::with_http_limits(router, cost, drop_params, HttpPoolLimits::default())
    }

    pub fn with_http_limits(
        router: Arc<Router>,
        cost: SharedCostEngine,
        drop_params: bool,
        limits: HttpPoolLimits,
    ) -> Arc<Gateway> {
        let expiry = limits.keepalive_expiry_s.max(1.0);
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(limits.max_keepalive_connections)
            .pool_idle_timeout(Duration::from_secs_f64(expiry))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Arc::new(Gateway {
            router,
            cost,
            drop_params,
            client,
            refresh_hooks: StdMutex::new(HashMap::new()),
        })
    }

    /// Install a provider-type-keyed on-demand refresh hook (e.g. "hermes").
    pub fn set_refresh_hook(&self, provider_type: &str, hook: RefreshHook) {
        self.refresh_hooks
            .lock()
            .insert(provider_type.to_string(), hook);
    }

    pub(crate) fn resolve_refresh_hook(&self, dep: &Deployment) -> Option<RefreshHook> {
        self.refresh_hooks
            .lock()
            .get(&dep.provider.provider_type)
            .cloned()
    }

    pub(crate) fn deployment_params(
        &self,
        dep: &Deployment,
        ctx: &RequestContext,
    ) -> Map<String, Value> {
        let mut params = Map::new();
        params.insert("max_tokens".to_string(), json!(dep.max_tokens));
        params.insert(
            "extra_body".to_string(),
            Value::Object(dep.extra_body.clone()),
        );
        params.insert("drop_params".to_string(), json!(self.drop_params));
        params.insert("prompt_cache".to_string(), json!(dep.prompt_cache));
        params.insert(
            "prompt_cache_min_tokens".to_string(),
            json!(dep.prompt_cache_min_tokens),
        );
        params.insert(
            "opencode_free_tier_cloak".to_string(),
            json!(dep.opencode_free_tier_cloak),
        );
        params.insert(
            "provider_type".to_string(),
            json!(dep.provider.provider_type),
        );
        params.insert("session_id".to_string(), json!(ctx.session_id));
        params
    }

    /// Port of `Gateway._headers`.
    pub(crate) fn headers(
        &self,
        adapter: &dyn ProviderAdapter,
        key: &ProviderKeyRef,
        dep: &Deployment,
        ctx: Option<&RequestContext>,
    ) -> HashMap<String, String> {
        let mut headers = adapter.headers(key);
        headers.extend(dep.provider.extra_headers.clone());
        headers.extend(dep.extra_headers.clone());
        if let Some(ctx) = ctx {
            if !ctx.forward_headers.is_empty() && speaks_messages(dep) {
                headers.extend(ctx.forward_headers.clone());
            }
            // W3C propagation last (including the 401-refresh header rebuild).
            for (k, v) in Tracer::global().propagation_headers(&ctx.attempt_span) {
                headers.insert(k, v);
            }
        }
        headers
    }

    pub(crate) fn note_attempt(
        ctx: &mut RequestContext,
        dep: &Deployment,
        key: &ProviderKeyRef,
        status: &str,
        latency_ms: i64,
    ) {
        ctx.note_attempt(
            format!("{}/{}", dep.group, dep.model_id),
            dep.provider.name.clone(),
            key.label.clone(),
            status,
            latency_ms,
            "",
            dep.model_id.clone(),
        );
    }

    /// Record an attempt in the context and emit its proxy event.
    pub(crate) fn record_attempt(
        &self,
        ctx: &mut RequestContext,
        dep: &Deployment,
        key: &ProviderKeyRef,
        status: &str,
        latency_ms: i64,
    ) {
        Self::note_attempt(ctx, dep, key, status, latency_ms);
        self.log_attempt(ctx, dep, key, status, latency_ms);
    }

    /// Run the on-demand 401 refresh hook once; returns the rotated key ref.
    pub(crate) async fn refreshed_key(
        &self,
        dep: &Deployment,
        key: &ProviderKeyRef,
    ) -> Option<ProviderKeyRef> {
        let hook = self.resolve_refresh_hook(dep)?;
        if !hook(dep.provider.name.clone(), key.label.clone()).await {
            return None;
        }
        let live = dep.provider.get_key(&key.label);
        Some(
            live.as_ref()
                .map(|k| ProviderKeyRef::new(key.label.clone(), k.secret.clone()))
                .unwrap_or_else(|| key.clone()),
        )
    }

    /// Port of `_log_attempt`.
    pub(crate) fn log_attempt(
        &self,
        ctx: &RequestContext,
        dep: &Deployment,
        key: &ProviderKeyRef,
        status: &str,
        latency_ms: i64,
    ) {
        self.router.log_proxy_event(
            "info",
            &format!(
                "{} on {}/{} [{}/{}] in {}ms",
                if status == "ok" { "ok" } else { status },
                dep.group,
                dep.model_id,
                dep.provider.name,
                key.label,
                latency_ms
            ),
            &ctx.request_id,
        );
    }

    /// Port of `_log_upstream_refusal`.
    pub(crate) fn log_upstream_refusal(err: &WiwiError, dep: &Deployment) {
        tracing::debug!(
            provider = %dep.provider.name,
            model = %dep.model_id,
            status = err.status,
            wiwi_etype = %err.etype,
            upstream_type = err.upstream_type.as_deref().unwrap_or("-"),
            retryable = err.retryable,
            "upstream_refused"
        );
    }
}
