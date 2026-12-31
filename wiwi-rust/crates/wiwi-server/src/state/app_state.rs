//! The port of `AppState` — the shared server state every handler reads.

use super::*;

/// Port of `AppState`.
pub struct AppState {
    pub config: RwLock<WiwiConfig>,
    pub router: Arc<Router>,
    pub cost: SharedCostEngine,
    pub gateway: RwLock<Arc<Gateway>>,
    pub logs: Arc<LoggingSubsystem>,
    pub db: RwLock<Option<Db>>,
    pub auth: RwLock<Option<Arc<AuthService>>>,
    pub users: RwLock<Option<Arc<UserService>>>,
    pub config_store: RwLock<Option<Arc<ConfigStore>>>,
    pub response_store: RwLock<Option<Arc<ResponseStore>>>,
    pub limiter: Limiter,
    pub journals: Arc<wiwi_streaming::tape_store::JournalStore>,
    /// Exact-match response cache (docs/CORE.md §6), built when
    /// `cache_settings.enabled`; backend is Redis when `redis_url` is set,
    /// memory otherwise. `None` = caching off.
    pub response_cache: Option<Arc<dyn wiwi_cache::CacheBackend>>,
    /// Concurrent identical-request dedupe (`wiwi_settings.singleflight_enabled`).
    /// Off by default: it changes billing (one charge for N served requests).
    pub singleflight: Option<Arc<wiwi_cache::SingleFlight<wiwi_providers::base::WiwiError>>>,
    /// Opt-in semantic cache (in-memory vector index over the exact-match
    /// backend); `None` unless enabled and fully configured.
    pub semantic_cache: Option<Arc<wiwi_cache::SemanticCache>>,
    pub semantic_embedder: Option<Arc<wiwi_cache::OpenAIEmbedder>>,
    /// Background TTL sweeper for stored responses (aborted in shutdown).
    pub response_sweep_task: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Periodic request-log/audit rollup+prune sweeper (started in `init_db`,
    /// stopped in `shutdown`, matching Python `state.log_retention`).
    pub log_retention: parking_lot::Mutex<Option<Arc<wiwi_logging::retention::LogRetention>>>,
    pub opencode_version_refresh:
        parking_lot::Mutex<Option<wiwi_providers::opencode_version::OpencodeVersionRefresh>>,
    /// Opt-in `HealthHealer` background worker (`healer.enabled`, off by default).
    pub health_healer: parking_lot::Mutex<Option<Arc<crate::healer::HealthHealer>>>,
    /// Cache keys with a stale-while-revalidate refresh in flight, so a hot
    /// stale key schedules one background recompute, not one per request.
    pub cache_refreshing: parking_lot::Mutex<HashSet<String>>,
    pub alert_rules: RwLock<Vec<Value>>,
    pub oauth_pending: RwLock<HashMap<String, Value>>,
    pub pg_bearers: PgBearerCache,
    /// Per-actor weak mutex registry serializing cold-cache playground mints.
    pub pg_locks: parking_lot::Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    /// Serializes user patch last-admin guard with the write.
    pub user_mutation_lock: tokio::sync::Mutex<()>,
    /// Serializes provider create/rename (`provider_create_lock`).
    pub provider_create_lock: tokio::sync::Mutex<()>,
    /// YAML model_group_alias map captured before DB overlay.
    pub alias_yaml_base: RwLock<indexmap::IndexMap<String, wiwi_config::models::AliasValue>>,
    pub login_throttle: AttemptThrottle,
    pub signup_throttle: AttemptThrottle,
    pub spend_charge_failures: AtomicI64,
    /// Batched spend buffer (`wiwi_settings.spend_batching_enabled`).
    pub spend: RwLock<Option<Arc<wiwi_auth::SpendBuffer>>>,
    /// Configured Prometheus route path (`router_settings.prometheus_path`).
    pub metrics_path: String,
    pub shutdown: AtomicBool,
    pub started: Instant,
    /// Background Hermes (Nous Portal) OAuth token auto-refresh. `None` until
    /// `start_oauth_refreshers` is called from startup (mirrors Python's
    /// `state.hermes_refresh`).
    pub hermes_refresh: RwLock<Option<Arc<wiwi_providers::hermes_auto_refresh::HermesAutoRefresh>>>,
    /// Lazily-built worker for pre-lifespan callers (tests, minimal
    /// states) — Python's `_worker_for` fallback, cached on the state so
    /// it dies with it. Never started: only its lock/circuit/ownership
    /// logic is used, and a second sweeper would double-rotate
    /// single-use grants.
    hermes_refresh_fallback:
        RwLock<Option<Arc<wiwi_providers::hermes_auto_refresh::HermesAutoRefresh>>>,
}

impl AppState {
    pub fn new(config: WiwiConfig) -> Result<Arc<AppState>, String> {
        // Python `create_app` (`app.py:1703`): fail closed on a config that would
        // allow forged admin sessions (checked here and in `init_db`).
        if config.general_settings.master_key.is_empty()
            && std::env::var("WIWI_SESSION_SECRET")
                .ok()
                .filter(|s| !s.is_empty())
                .is_none()
        {
            return Err(
                "no session secret configured: set WIWI_MASTER_KEY (or WIWI_SESSION_SECRET). Refusing to start with a default secret, which would allow forged admin sessions."
                    .to_string(),
            );
        }
        let router = Arc::new(Router::new(&config)?);
        // Python `CostEngine()` starts empty and loads only DB prices — seeding
        // fake $0 rows here both mispriced usage and listed phantom /admin/pricing rows.
        let cost = Arc::new(parking_lot::RwLock::new(wiwi_cost::CostEngine::new(None)));
        let ws_cfg = &config.wiwi_settings;
        let gateway = Gateway::with_http_limits(
            router.clone(),
            cost.clone(),
            ws_cfg.drop_params,
            HttpPoolLimits {
                max_connections: ws_cfg.http_max_connections.max(1) as usize,
                max_keepalive_connections: ws_cfg.http_max_keepalive_connections.max(0) as usize,
                keepalive_expiry_s: ws_cfg.http_keepalive_expiry_s.max(1.0),
            },
        );
        let logs = Arc::new(LoggingSubsystem::new());
        {
            let logs2 = logs.clone();
            router.set_log_proxy(Arc::new(move |level, message, request_id| {
                let lvl = match level {
                    "debug" => wiwi_logging::events::ProxyLevel::Debug,
                    "warn" => wiwi_logging::events::ProxyLevel::Warn,
                    "error" => wiwi_logging::events::ProxyLevel::Error,
                    _ => wiwi_logging::events::ProxyLevel::Info,
                };
                logs2.log_proxy(lvl, message.to_string(), request_id.to_string());
            }));
        }
        let rs = &config.router_settings;
        // Redis-backed limiting when a URL is configured (REDIS_URL env
        // overrides config, mirroring DATABASE_URL): the in-memory limiter
        // is per-process, so N workers multiply every rpm/tpm cap by N.
        // RedisRateLimiter falls back to memory on a connection failure, so
        // a configured-but-unavailable Redis degrades rather than refusing
        // traffic.
        let limiter_redis = std::env::var("REDIS_URL")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let url = config.general_settings.redis_url.trim();
                if url.is_empty() {
                    None
                } else {
                    Some(url.to_string())
                }
            });
        let limiter = match limiter_redis.as_deref() {
            Some(url) => Limiter::Redis(Box::new(wiwi_ratelimit::RedisRateLimiter::new(
                url,
                rs.global_rpm,
                rs.global_tpm,
            ))),
            None => Limiter::Memory(wiwi_ratelimit::RateLimiter::new(
                rs.global_rpm,
                rs.global_tpm,
            )),
        };
        // Response cache (off by default). Redis backend when redis_url is
        // set (same env-overrides-config resolution as the limiter above);
        // memory otherwise. Opt-in semantic cache reuses its bodies.
        let cs = &config.cache_settings;
        let response_cache = if cs.enabled {
            Some(wiwi_cache::build_response_cache(
                cs,
                limiter_redis.as_deref().unwrap_or(""),
            ))
        } else {
            None
        };
        let ws = &config.wiwi_settings;
        let (semantic_cache, semantic_embedder) =
            match wiwi_cache::build_semantic_cache(cs, response_cache.clone()) {
                Some((sc, emb)) => (Some(sc), Some(emb)),
                None => (None, None),
            };
        let singleflight = if ws.singleflight_enabled {
            Some(Arc::new(wiwi_cache::SingleFlight::<
                wiwi_providers::base::WiwiError,
            >::new(
                ws.singleflight_max_flights.max(1) as usize,
                ws.singleflight_max_waiters.max(0) as usize,
            )))
        } else {
            None
        };
        let journal_dir = std::env::var("WIWI_STREAM_JOURNAL_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| rs.stream_journal_dir.clone());
        let journals = Arc::new(wiwi_streaming::tape_store::JournalStore::new(
            journal_dir,
            rs.stream_journal_ttl_s,
            rs.stream_journal_max_bytes,
        ));
        let metrics_path_init = config.router_settings.prometheus_path.clone();
        Ok(Arc::new(AppState {
            config: RwLock::new(config),
            router,
            cost,
            gateway: RwLock::new(gateway),
            logs,
            db: RwLock::new(None),
            auth: RwLock::new(None),
            users: RwLock::new(None),
            config_store: RwLock::new(None),
            response_store: RwLock::new(None),
            limiter,
            journals,
            response_cache,
            singleflight,
            semantic_cache,
            semantic_embedder,
            response_sweep_task: parking_lot::Mutex::new(None),
            log_retention: parking_lot::Mutex::new(None),
            opencode_version_refresh: parking_lot::Mutex::new(None),
            health_healer: parking_lot::Mutex::new(None),
            cache_refreshing: parking_lot::Mutex::new(HashSet::new()),
            alert_rules: RwLock::new(Vec::new()),
            oauth_pending: RwLock::new(HashMap::new()),
            pg_bearers: PgBearerCache::default(),
            pg_locks: parking_lot::Mutex::new(HashMap::new()),
            user_mutation_lock: tokio::sync::Mutex::new(()),
            provider_create_lock: tokio::sync::Mutex::new(()),
            alias_yaml_base: RwLock::new(indexmap::IndexMap::new()),
            login_throttle: AttemptThrottle::new(10, 300.0),
            signup_throttle: AttemptThrottle::new(5, 3600.0),
            spend_charge_failures: AtomicI64::new(0),
            spend: RwLock::new(None),
            metrics_path: metrics_path_init,
            shutdown: AtomicBool::new(false),
            started: Instant::now(),
            hermes_refresh: RwLock::new(None),
            hermes_refresh_fallback: RwLock::new(None),
        }))
    }

    pub async fn db(&self) -> Option<Db> {
        self.db.read().await.clone()
    }

    pub async fn config_store(&self) -> Option<Arc<ConfigStore>> {
        self.config_store.read().await.clone()
    }

    /// Port of `evict_expired_pending` — drop every expired pending OAuth
    /// session, whatever flow owns it. The browser flows share
    /// `oauth_pending` but not a TTL, so the rule lives on the session
    /// (`ttl_s`, stamped at creation) rather than in the sweep (AUDIT #424).
    pub async fn evict_expired_pending(&self) {
        let now = wiwi_recovery::wall_clock();
        self.oauth_pending.write().await.retain(|_, sess| {
            let created_at = sess
                .get("created_at")
                .and_then(Value::as_f64)
                .unwrap_or(now);
            let ttl_s = sess.get("ttl_s").and_then(Value::as_f64).unwrap_or(600.0);
            now - created_at <= ttl_s
        });
    }

    pub async fn response_store(&self) -> Option<Arc<ResponseStore>> {
        self.response_store.read().await.clone()
    }

    /// Port of `init_db` — open the pool and build the services.
    pub async fn init_db(self: &Arc<Self>) -> Result<(), String> {
        // Python `lifespan` (`app.py:1564`): `tracer.configure(state.config.telemetry)`.
        {
            let telemetry = self.config.read().await.telemetry.clone();
            wiwi_core::telemetry::Tracer::global().configure(&telemetry);
        }
        let gs = self.config.read().await.general_settings.clone();
        let url = std::env::var("DATABASE_URL")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| Some(gs.database_url.clone()).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| "sqlite:wiwi.db".to_string());
        let db = open_db_with_pool(
            &url,
            gs.db_pool_size,
            gs.db_max_overflow,
            gs.db_pool_recycle_s,
        )
        .await?;
        let auth = Arc::new(AuthService::new(
            db.clone(),
            &gs.master_key,
            gs.max_keys_per_user.max(0) as usize,
            gs.shared_database,
            gs.reservation_stale_s,
        ));
        auth.startup().await.map_err(|e| e.to_string())?;
        let session_secret = std::env::var("WIWI_SESSION_SECRET")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| gs.master_key.clone());
        if session_secret.is_empty() {
            return Err(
                "no session secret configured: set WIWI_MASTER_KEY (or WIWI_SESSION_SECRET). Refusing to start with a default secret, which would allow forged admin sessions."
                    .to_string(),
            );
        }
        let users = Arc::new(UserService::new(db.clone(), session_secret));
        users.startup().await.map_err(|e| e.to_string())?;
        let store = Arc::new(ConfigStore::new(db.clone()));
        store.startup().await.map_err(|e| e.to_string())?;
        let ws = self.config.read().await.wiwi_settings.clone();
        wiwi_providers::nim_tool_schema::configure_schema_cache(
            ws.tool_schema_cache_entries.max(0) as usize,
        );
        let response_store = if ws.store_responses {
            Some(Arc::new(ResponseStore::new(
                db.clone(),
                ws.response_store_ttl_s,
            )))
        } else {
            None
        };
        // Background TTL sweeper for stored responses (interval 0 disables it;
        // expiry stays enforced on read). Loop sleeps first, like Python's
        // sweep_forever, and never dies on a transient DB error.
        if ws.response_store_sweep_interval_s > 0.0 {
            if let Some(st) = response_store.as_ref() {
                let st = st.clone();
                let interval = ws.response_store_sweep_interval_s;
                let handle = tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs_f64(interval)).await;
                        match st.sweep().await {
                            Ok(removed) if removed > 0 => {
                                tracing::info!(removed, "stored_responses_swept");
                            }
                            Ok(_) => {}
                            Err(e) => {
                                tracing::warn!(error = %e, "stored_responses_sweep_failed");
                            }
                        }
                    }
                });
                *self.response_sweep_task.lock() = Some(handle);
            }
        }

        // The durable log sink shares the same pool.
        let log_db = match &db {
            Db::Sqlite(pool) => LogDb::sqlite(pool.clone()),
            Db::Postgres(pool) => LogDb::postgres(pool.clone()),
        };
        let sink = Arc::new(DBSink::new(log_db));
        if let Err(e) = sink.startup().await {
            tracing::warn!(error = %e, "log sink startup failed");
        }
        self.logs.set_db_sink(Some(sink));
        self.logs.start();
        // Periodic rollup+prune of `request_logs` / `audit_logs` (Python
        // `app.py` starts `LogRetention(self)` right after `set_db_sink`).
        {
            let weak = Arc::downgrade(self);
            let fallback = wiwi_logging::retention::RetentionSettings {
                log_retention_days: ws.log_retention_days,
                log_max_rows: ws.log_max_rows,
                log_prune_interval_s: ws.log_prune_interval_s,
            };
            let settings: wiwi_logging::retention::SettingsFn = Arc::new(move || {
                if let Some(st) = weak.upgrade() {
                    if let Ok(c) = st.config.try_read() {
                        return wiwi_logging::retention::RetentionSettings {
                            log_retention_days: c.wiwi_settings.log_retention_days,
                            log_max_rows: c.wiwi_settings.log_max_rows,
                            log_prune_interval_s: c.wiwi_settings.log_prune_interval_s,
                        };
                    }
                }
                fallback
            });
            let retention = Arc::new(wiwi_logging::retention::LogRetention::new(
                self.logs.clone(),
                settings,
            ));
            retention.start();
            *self.log_retention.lock() = Some(retention);
        }

        // Lay the DB-managed config over the YAML-built router.
        self.apply_stored_config(&store).await?;
        // Prices: DB entries extend the table, preserving all rate columns and
        // attaching provider-scoped overrides (`providers` sub-map) so scoped
        // prices survive a restart (Python config_store.load_prices + scopes).
        {
            let mut entries: std::collections::HashMap<String, Map<String, Value>> =
                std::collections::HashMap::new();
            if let Ok(prices) = store.load_prices().await {
                for (model, entry) in prices {
                    if let Some(obj) = entry.as_object() {
                        entries.insert(model, obj.clone());
                    }
                }
            }
            // Group scopes and attach to their model entries.
            if let Ok(scopes) = store.load_price_scopes().await {
                let mut grouped: std::collections::HashMap<String, Map<String, Value>> =
                    std::collections::HashMap::new();
                for (model, scope, rates) in scopes {
                    grouped
                        .entry(model)
                        .or_default()
                        .insert(scope, Value::Object(rates));
                }
                for (model, sc_map) in grouped {
                    entries
                        .entry(model.clone())
                        .or_default()
                        .insert("providers".into(), Value::Object(sc_map));
                }
            }
            let mut cost = self.cost.write();
            for (model, entry) in entries {
                cost.insert_entry(&model, entry);
            }
        }
        if let Ok(Some(rules)) = store.get_setting("alert_rules").await {
            if let Some(list) = rules.as_array() {
                *self.alert_rules.write().await = list.clone();
            }
        }
        let spend_buf = {
            let ws = self.config.read().await.wiwi_settings.clone();
            if ws.spend_batching_enabled {
                let buf = Arc::new(wiwi_auth::SpendBuffer::new(
                    auth.clone(),
                    (ws.spend_flush_interval_ms as f64 / 1000.0).max(0.01),
                    ws.spend_flush_max_pending,
                    ws.spend_flush_max_dollars_per_key,
                    true,
                ));
                auth.set_spend_buffer(Some(buf.clone()));
                buf.start();
                Some(buf)
            } else {
                None
            }
        };
        *self.spend.write().await = spend_buf;
        *self.auth.write().await = Some(auth);
        *self.users.write().await = Some(users);
        *self.config_store.write().await = Some(store);
        *self.response_store.write().await = response_store;
        *self.db.write().await = Some(db);
        Ok(())
    }

    async fn apply_stored_config(&self, store: &ConfigStore) -> Result<(), String> {
        // Port of `AppState._load_db_config`: layer DB rows over the YAML-built
        // router directly so tombstones remove YAML entries, existing
        // accounts' deployments see updated fields, and limits/weights apply.
        let rows = store
            .load_providers()
            .await
            .map_err(|e| format!("load providers: {e}"))?;
        let known_types: std::collections::HashSet<&str> = wiwi_config::models::PROVIDER_TYPES
            .iter()
            .copied()
            .collect();
        for p in &rows {
            let name = p["name"].as_str().unwrap_or("");
            if name.is_empty() {
                continue;
            }
            if p["detached"].as_bool().unwrap_or(false) {
                self.router.remove_provider(name);
                continue;
            }
            let ptype = p["provider_type"].as_str().unwrap_or("");
            if !known_types.contains(ptype) {
                tracing::warn!(
                    provider = name,
                    provider_type = ptype,
                    "db_provider_type_unknown"
                );
                continue;
            }
            let base_url = p["base_url"].as_str().unwrap_or("").to_string();
            let timeout_s = p["timeout_s"].as_f64().unwrap_or(120.0);
            let extra_headers: std::collections::HashMap<String, String> = p["extra_headers"]
                .as_str()
                .and_then(|s| serde_json::from_str(s).ok())
                .or_else(|| {
                    p["extra_headers"].as_object().map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                            .collect()
                    })
                })
                .unwrap_or_default();
            let round_robin = p["round_robin"].as_bool().unwrap_or(true);
            let enabled = p["enabled"].as_bool().unwrap_or(true);
            let alias_id = p["alias_id"].as_str().map(str::to_string);
            let keys = self
                .router
                .provider(name)
                .map(|a| a.keys())
                .unwrap_or_default();
            let acct = Arc::new(ProviderAccount::new(
                name,
                ptype,
                base_url,
                timeout_s,
                extra_headers,
                round_robin,
                enabled,
                keys,
                alias_id,
            ));
            self.router.upsert_provider(acct);
        }
        for p in &rows {
            let Some(alias) = p["alias_id"].as_str() else {
                continue;
            };
            let name = p["name"].as_str().unwrap_or("");
            if alias.is_empty() || p["detached"].as_bool().unwrap_or(false) {
                continue;
            }
            if self.router.provider(name).is_some() {
                if let Err(e) = self
                    .router
                    .set_provider_alias(name, Some(alias.to_string()))
                {
                    tracing::warn!(provider = name, error = %e, "alias_assign_skipped");
                }
            }
        }
        if let Ok(keys) = store.load_keys().await {
            for k in keys {
                let provider = k["provider"].as_str().unwrap_or("");
                let label = k["label"].as_str().unwrap_or("");
                if provider.is_empty() || label.is_empty() {
                    continue;
                }
                let Some(acct) = self.router.provider(provider) else {
                    continue;
                };
                let mut cur = acct.keys();
                if k["detached"].as_bool().unwrap_or(false) {
                    cur.retain(|x| x.label != label);
                    acct.set_keys(cur);
                    continue;
                }
                let secret = k["secret"].as_str().unwrap_or("");
                let weight = k["weight"].as_i64().unwrap_or(1);
                let enabled = k["enabled"].as_bool().unwrap_or(true);
                if let Some(existing) = cur.iter_mut().find(|x| x.label == label) {
                    if !secret.is_empty() {
                        existing.secret = secret.to_string();
                    }
                    existing.weight = weight;
                    existing.enabled = enabled;
                } else {
                    cur.push(ProviderKey::new(label, secret, weight, enabled));
                }
                acct.set_keys(cur);
            }
        }
        if let Ok(deps) = store.load_deployments().await {
            for d in deps {
                let group = d["group"].as_str().unwrap_or("").to_string();
                let provider = d["provider"].as_str().unwrap_or("").to_string();
                let model = d["model"].as_str().unwrap_or("").to_string();
                if group.is_empty() || provider.is_empty() || model.is_empty() {
                    continue;
                }
                if d["detached"].as_bool().unwrap_or(false) {
                    self.router.take_deployments_matching(&group, &|dep| {
                        dep.provider.name == provider && dep.model_id == model
                    });
                    continue;
                }
                let Some(acct) = self.router.provider(&provider) else {
                    continue;
                };
                let weight = d["weight"].as_i64().unwrap_or(1);
                let existing = self
                    .router
                    .group(&group)
                    .into_iter()
                    .find(|dep| dep.provider.name == provider && dep.model_id == model);
                if let Some(ex) = existing {
                    let rpm = d["rpm"].as_i64().or(ex.rpm);
                    let tpm = d["tpm"].as_i64().or(ex.tpm);
                    let timeout = d["timeout"].as_f64().or(ex.timeout);
                    let max_tokens = d["max_tokens"].as_i64().or(ex.max_tokens);
                    let prompt_cache = d["prompt_cache"].as_bool().unwrap_or(ex.prompt_cache);
                    self.router.update_deployment_limits(
                        &group,
                        &provider,
                        &model,
                        rpm,
                        tpm,
                        timeout,
                        max_tokens,
                        prompt_cache,
                    );
                    self.router
                        .update_deployment_weight(&group, &provider, &model, weight);
                } else {
                    let extra_headers: indexmap::IndexMap<String, String> = d["extra_headers"]
                        .as_object()
                        .map(|m| {
                            m.iter()
                                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                                .collect()
                        })
                        .unwrap_or_default();
                    let dep = wiwi_router::Deployment::new(
                        &group,
                        acct,
                        &model,
                        weight,
                        d["rpm"].as_i64(),
                        d["tpm"].as_i64(),
                        d["timeout"].as_f64(),
                        d["max_tokens"].as_i64(),
                        extra_headers,
                        Map::new(),
                        d["prompt_cache"].as_bool().unwrap_or(false),
                        None,
                        true,
                        None,
                    );
                    self.router.add_deployment(Arc::new(dep));
                }
            }
        }
        self.router.rebuild_cross_provider_pools();

        if let Ok(Some(v)) = store.get_setting("routing_strategy").await {
            if let Ok(strategy) = serde_json::from_value::<wiwi_config::models::RoutingStrategy>(v)
            {
                self.router.set_strategy(strategy);
            }
        }

        let yaml_base = self.router.settings.model_group_alias.clone();
        *self.alias_yaml_base.write().await = yaml_base.clone();
        if let Ok(Some(Value::Object(overlay))) = store.get_setting("model_group_alias").await {
            let mut merged = yaml_base;
            for (k, v) in overlay {
                if v.is_null() {
                    merged.shift_remove(&k);
                } else if let Some(coerced) = wiwi_config::models::coerce_alias_value(&v) {
                    merged.insert(k, coerced);
                } else {
                    tracing::warn!(key = %k, "alias_overlay_dropped");
                }
            }
            self.router.set_aliases(merged);
        }

        if let Ok(Some(rules)) = store.get_setting("alert_rules").await {
            if let Some(list) = rules.as_array() {
                *self.alert_rules.write().await = list.clone();
            }
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::Release);
        // Python `lifespan` teardown (`app.py:1625`): bounded `tracer.shutdown()`.
        wiwi_core::telemetry::Tracer::global().shutdown(5.0);
        if let Some(buf) = self.spend.write().await.take() {
            buf.stop().await;
        }
        if let Some(w) = self.hermes_refresh.write().await.take() {
            w.stop().await;
        }
        *self.hermes_refresh_fallback.write().await = None;
        if let Some(task) = self.response_sweep_task.lock().take() {
            task.abort();
        }
        let retention = self.log_retention.lock().take();
        if let Some(r) = retention {
            r.stop().await;
        }
        self.journals.stop().await;
        if let wiwi_ratelimit::Limiter::Redis(r) = &self.limiter {
            r.close().await;
        }
        let ov = self.opencode_version_refresh.lock().take();
        if let Some(mut ov) = ov {
            ov.stop().await;
        }
        let healer = self.health_healer.lock().take();
        if let Some(h) = healer {
            h.stop().await;
        }
        if let Some(emb) = &self.semantic_embedder {
            emb.close().await;
        }
        if let Some(cache) = &self.response_cache {
            cache.aclose().await;
        }
        self.logs.stop().await;
    }

    /// Start the Hermes OAuth background auto-refresher and wire its
    /// on-demand 401 hook onto the gateway. Port of the lifespan sequence in
    /// wiwi/server/app.py. Call once, after init_db has attached a config
    /// store.
    pub async fn start_oauth_refreshers(self: &Arc<Self>) {
        self.start_hermes_refresher().await;
    }

    /// Port of `_worker_for` (Hermes) -- the live refresher when startup
    /// has run, else a lazily-built fallback cached on the state. Like the
    /// fallback above it is never started: only its lock/circuit logic is
    /// used, and a second sweeper would double-rotate single-use grants.
    pub async fn hermes_worker(
        self: &Arc<Self>,
    ) -> Arc<wiwi_providers::hermes_auto_refresh::HermesAutoRefresh> {
        if let Some(w) = self.hermes_refresh.read().await.clone() {
            return w;
        }
        let mut slot = self.hermes_refresh_fallback.write().await;
        if let Some(w) = slot.clone() {
            return w;
        }
        let worker =
            wiwi_providers::hermes_auto_refresh::HermesAutoRefresh::new(self.hermes_refresh_deps());
        *slot = Some(worker.clone());
        worker
    }

    /// Hermes has no settings record (each account lives on its pool key as
    /// a `hermes:<json>` credential blob, so the refresh result is written
    /// back to that key).
    fn hermes_refresh_deps(
        self: &Arc<Self>,
    ) -> wiwi_providers::hermes_auto_refresh::HermesRefreshDeps {
        let weak1 = Arc::downgrade(self);
        wiwi_providers::hermes_auto_refresh::HermesRefreshDeps {
            provider_types: {
                let this = Arc::downgrade(self);
                std::sync::Arc::new(move || {
                    let Some(this) = this.upgrade() else {
                        return Vec::new();
                    };
                    futures::executor::block_on(this.provider_types_snapshot())
                })
            },
            provider_keys: {
                let this = Arc::downgrade(self);
                std::sync::Arc::new(move |provider: String| {
                    this.upgrade()
                        .map(|this| this.provider_keys_snapshot(&provider))
                        .unwrap_or_default()
                })
            },
            update_key_credential: std::sync::Arc::new(
                move |provider: String, label: String, credential_value: String| {
                    let this = weak1.clone();
                    Box::pin(async move {
                        let Some(this) = this.upgrade() else {
                            return;
                        };
                        // Only the named account's key is touched — a rotation must
                        // never clobber a sibling account's credential (AUDIT
                        // #427). In-memory pool first; the DB write is the durable
                        // copy. `enabled` is deliberately not forced: a token
                        // rotation is not an operator enable/disable action.
                        if let Some(acct) = this.router.provider(&provider) {
                            acct.update_key(&label, |k| {
                                k.secret = credential_value.clone();
                                k.recover(true);
                            });
                        }
                        if let Some(store) = this.config_store().await {
                            let _ = store
                                .update_key(&provider, &label, Some(&credential_value), None, None)
                                .await;
                        }
                    }) as std::pin::Pin<Box<dyn Future<Output = ()> + Send>>
                },
            ),
        }
    }

    async fn start_hermes_refresher(self: &Arc<Self>) {
        let worker =
            wiwi_providers::hermes_auto_refresh::HermesAutoRefresh::new(self.hermes_refresh_deps());
        worker.start();
        let gw = self.gateway.read().await.clone();
        gw.set_refresh_hook(
            "hermes",
            wiwi_providers::hermes_auto_refresh::refresh_for_provider(worker.clone()),
        );
        *self.hermes_refresh.write().await = Some(worker);
    }
    async fn provider_types_snapshot(&self) -> Vec<(String, String)> {
        self.router
            .provider_names()
            .into_iter()
            .filter_map(|name| {
                self.router
                    .provider(&name)
                    .map(|acct| (name, acct.provider_type.clone()))
            })
            .collect()
    }

    fn provider_keys_snapshot(&self, provider: &str) -> Vec<(String, String)> {
        match self.router.provider(provider) {
            Some(acct) => acct
                .keys()
                .into_iter()
                .map(|k| (k.label, k.secret))
                .collect(),
            None => Vec::new(),
        }
    }
}

#[cfg(test)]
mod session_secret_guard_tests {
    use super::AppState;

    #[test]
    fn refuses_empty_master_key_without_session_secret() {
        let no_env = std::env::var("WIWI_SESSION_SECRET").map_or(true, |s| s.is_empty());
        if no_env {
            let cfg = wiwi_config::WiwiConfig::default();
            assert!(cfg.general_settings.master_key.is_empty());
            let err = AppState::new(cfg)
                .err()
                .expect("empty master_key must fail closed");
            assert!(err.contains("no session secret configured"), "{err}");
        }
    }

    #[test]
    fn master_key_present_builds_state() {
        let mut cfg = wiwi_config::WiwiConfig::default();
        cfg.general_settings.master_key = "sk-test-session-guard".to_string();
        assert!(AppState::new(cfg).is_ok());
    }
}
