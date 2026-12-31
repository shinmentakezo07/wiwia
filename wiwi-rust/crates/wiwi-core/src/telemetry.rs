//! Port of `wiwi/core/telemetry.py` with a native OTLP/HTTP protobuf exporter.
//!
//! No OpenTelemetry SDK dependency is needed: tracing degrades to a no-op unless
//! configured with `enabled = true` and a non-empty OTLP endpoint. Exports run on
//! a dedicated background worker thread with its own current-thread tokio runtime
//! so serving requests never block on a slow or unreachable collector.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, LazyLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex, RwLock};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE};
use serde_json::Value;
use tokio::sync::oneshot;
use uuid::Uuid;

use wiwi_config::TelemetrySettings;

pub const STATUS_UNSET: u8 = 0;
pub const STATUS_OK: u8 = 1;
pub const STATUS_ERROR: u8 = 2;

const MAX_QUEUE_SIZE: usize = 2048;
const MAX_BATCH_SIZE: usize = 512;
const BATCH_TRIGGER_SIZE: usize = 32;
const TWO_POW_64: f64 = 18446744073709551616.0;

#[derive(Clone, Debug)]
pub struct TraceContext {
    trace_id: [u8; 16],
    span_id: [u8; 8],
    flags: u8,
    is_remote: bool,
    trace_state: Option<String>,
}

impl TraceContext {
    pub fn trace_id_hex(&self) -> String {
        hex_encode(&self.trace_id)
    }

    pub fn span_id_hex(&self) -> String {
        hex_encode(&self.span_id)
    }

    pub fn is_valid(&self) -> bool {
        is_nonzero(&self.trace_id) && is_nonzero(&self.span_id)
    }

    pub fn is_remote(&self) -> bool {
        self.is_remote
    }

    fn invalid() -> Self {
        Self {
            trace_id: [0; 16],
            span_id: [0; 8],
            flags: 0,
            is_remote: false,
            trace_state: None,
        }
    }
}

struct CompletedSpan {
    context: TraceContext,
    parent_span_id: Option<[u8; 8]>,
    name: String,
    kind: u8,
    start_nanos: u64,
    end_nanos: u64,
    attributes: Vec<(String, Value)>,
    status: Option<(u8, String)>,
}

#[derive(Debug)]
struct SpanInner {
    context: TraceContext,
    parent_span_id: Option<[u8; 8]>,
    name: String,
    kind: u8,
    start_nanos: u64,
    sampled: bool,
    recording: AtomicBool,
    ended: AtomicBool,
    attributes: Mutex<Vec<(String, Value)>>,
    status: Mutex<Option<(u8, String)>>,
    provider: Option<Weak<ProviderInner>>,
}

impl SpanInner {
    #[allow(clippy::too_many_arguments)]
    fn new(
        context: TraceContext,
        parent_span_id: Option<[u8; 8]>,
        name: &str,
        kind: u8,
        start_nanos: u64,
        sampled: bool,
        provider: Option<Weak<ProviderInner>>,
    ) -> Self {
        Self {
            context,
            parent_span_id,
            name: name.to_string(),
            kind,
            start_nanos,
            sampled,
            recording: AtomicBool::new(sampled),
            ended: AtomicBool::new(false),
            attributes: Mutex::new(Vec::new()),
            status: Mutex::new(None),
            provider,
        }
    }

    fn set_attribute(&self, key: &str, value: Value) {
        if value.is_null() || !self.recording.load(Ordering::Acquire) {
            return;
        }
        let mut attrs = self.attributes.lock();
        if let Some(entry) = attrs.iter_mut().find(|(k, _)| k == key) {
            entry.1 = value;
        } else {
            attrs.push((key.to_string(), value));
        }
    }

    fn finalize(&self) {
        if self.ended.swap(true, Ordering::AcqRel) {
            return;
        }
        let was_recording = self.recording.swap(false, Ordering::AcqRel);
        if !self.sampled || !was_recording || !self.context.is_valid() {
            return;
        }
        let Some(provider) = self.provider.as_ref().and_then(Weak::upgrade) else {
            return;
        };
        if provider.shutdown.load(Ordering::Acquire) {
            return;
        }
        let span = CompletedSpan {
            context: self.context.clone(),
            parent_span_id: self.parent_span_id,
            name: self.name.clone(),
            kind: self.kind,
            start_nanos: self.start_nanos,
            end_nanos: unix_nanos_now(),
            attributes: self.attributes.lock().clone(),
            status: self.status.lock().clone(),
        };
        provider.enqueue(span);
    }
}

impl Drop for SpanInner {
    fn drop(&mut self) {
        self.finalize();
    }
}

#[derive(Clone, Debug)]
pub struct Span {
    inner: Arc<SpanInner>,
}

impl Span {
    pub fn is_recording(&self) -> bool {
        self.inner.recording.load(Ordering::Acquire)
    }

    pub fn set_attribute(&self, key: &str, value: serde_json::Value) {
        self.inner.set_attribute(key, value);
    }

    pub fn context(&self) -> TraceContext {
        self.inner.context.clone()
    }

    fn dummy() -> Self {
        Self {
            inner: Arc::new(SpanInner::new(
                TraceContext::invalid(),
                None,
                "",
                1,
                0,
                false,
                None,
            )),
        }
    }

    fn end_once(&self) {
        self.inner.finalize();
    }
}

pub fn context_of(
    span: &Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
) -> Option<TraceContext> {
    span_from_opt(span)
        .map(|s| s.context())
        .filter(TraceContext::is_valid)
}

fn span_from_opt(span: &Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>) -> Option<Span> {
    span.as_ref().and_then(span_from_any)
}

pub fn span_to_any(span: &Span) -> std::sync::Arc<dyn std::any::Any + Send + Sync> {
    std::sync::Arc::new(span.clone())
}

pub fn span_from_any(v: &std::sync::Arc<dyn std::any::Any + Send + Sync>) -> Option<Span> {
    v.downcast_ref::<Span>().cloned()
}

struct OtlpExporter {
    client: reqwest::Client,
    endpoint: String,
    headers: HeaderMap,
    timeout: Duration,
    service_name: String,
}

enum WorkerMsg {
    Wake,
    Flush(oneshot::Sender<bool>),
    Shutdown,
}

struct ProviderInner {
    ratio: f64,
    queue: Arc<Mutex<VecDeque<CompletedSpan>>>,
    shutdown: AtomicBool,
    worker_tx: mpsc::Sender<WorkerMsg>,
    worker_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl ProviderInner {
    fn start(exporter: OtlpExporter, ratio: f64) -> std::io::Result<Arc<Self>> {
        let exporter = Arc::new(exporter);
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let (tx, rx) = mpsc::channel::<WorkerMsg>();

        let worker_exporter = Arc::clone(&exporter);
        let worker_queue = Arc::clone(&queue);
        let handle = std::thread::Builder::new()
            .name("wiwi-telemetry-exporter".to_string())
            .spawn(move || run_worker(rx, worker_exporter, worker_queue))?;

        Ok(Arc::new(Self {
            ratio,
            queue,
            shutdown: AtomicBool::new(false),
            worker_tx: tx,
            worker_handle: Mutex::new(Some(handle)),
        }))
    }

    fn enqueue(&self, span: CompletedSpan) {
        let was_empty = {
            let mut q = self.queue.lock();
            if self.shutdown.load(Ordering::Acquire) {
                return;
            }
            if q.len() >= MAX_QUEUE_SIZE {
                return;
            }
            let was_empty = q.is_empty();
            q.push_back(span);
            was_empty
        };
        if was_empty {
            let _ = self.worker_tx.send(WorkerMsg::Wake);
        }
    }

    fn shutdown_bounded(self: &Arc<Self>, timeout_s: f64) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.worker_tx.send(WorkerMsg::Shutdown);
        let provider = Arc::clone(self);
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let spawned = std::thread::Builder::new()
            .name("wiwi-telemetry-shutdown".to_string())
            .spawn(move || {
                if let Some(handle) = provider.worker_handle.lock().take() {
                    let _ = handle.join();
                }
                let _ = done_tx.send(());
            });
        if spawned.is_err() {
            return;
        }
        let budget = if timeout_s.is_finite() && timeout_s > 0.0 {
            Duration::from_secs_f64(timeout_s)
        } else {
            Duration::from_millis(0)
        };
        if done_rx.recv_timeout(budget).is_err() {
            tracing::warn!(timeout_s = timeout_s, "telemetry_shutdown_timeout");
        }
    }
}

fn take_batch(queue: &Mutex<VecDeque<CompletedSpan>>, max: usize) -> Vec<CompletedSpan> {
    let mut q = queue.lock();
    let n = q.len().min(max);
    q.drain(..n).collect()
}

fn run_worker(
    rx: mpsc::Receiver<WorkerMsg>,
    exporter: Arc<OtlpExporter>,
    queue: Arc<Mutex<VecDeque<CompletedSpan>>>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::warn!(error = %e, "telemetry_configure_failed");
            return;
        }
    };

    let mut last_periodic = Instant::now();
    loop {
        let mut shutdown_now = false;
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(WorkerMsg::Wake) => {}
            Ok(WorkerMsg::Flush(reply)) => {
                let budget = Duration::from_secs(30).min(
                    exporter
                        .timeout
                        .saturating_mul(4)
                        .max(Duration::from_secs(2)),
                );
                let deadline = Instant::now() + budget;
                let ok = runtime.block_on(drain_queue(&exporter, &queue, deadline));
                let _ = reply.send(ok);
            }
            Ok(WorkerMsg::Shutdown) => shutdown_now = true,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => shutdown_now = true,
        }

        if shutdown_now {
            let budget = exporter
                .timeout
                .max(Duration::from_millis(100))
                .min(Duration::from_secs(3));
            let deadline = Instant::now() + budget;
            let _ = runtime.block_on(drain_queue(&exporter, &queue, deadline));
            break;
        }

        let len = queue.lock().len();
        if len >= BATCH_TRIGGER_SIZE
            || (len > 0 && last_periodic.elapsed() >= Duration::from_millis(500))
        {
            last_periodic = Instant::now();
            let batch = take_batch(&queue, MAX_BATCH_SIZE);
            runtime.block_on(export_batch(&exporter, &batch));
        }
    }
}

async fn drain_queue(
    exporter: &OtlpExporter,
    queue: &Mutex<VecDeque<CompletedSpan>>,
    deadline: Instant,
) -> bool {
    while Instant::now() < deadline {
        let batch = take_batch(queue, MAX_BATCH_SIZE);
        if batch.is_empty() {
            return true;
        }
        export_batch(exporter, &batch).await;
    }
    queue.lock().is_empty()
}

async fn export_batch(exporter: &OtlpExporter, spans: &[CompletedSpan]) {
    if spans.is_empty() {
        return;
    }
    let body = encode_export_request(&exporter.service_name, spans);
    let send = exporter
        .client
        .post(&exporter.endpoint)
        .headers(exporter.headers.clone())
        .body(body)
        .send();
    match tokio::time::timeout(exporter.timeout, send).await {
        Ok(Ok(resp)) => {
            if !resp.status().is_success() {
                tracing::debug!(status = %resp.status(), "telemetry_export_http_error");
            }
        }
        _ => {
            tracing::debug!("telemetry_export_failed");
        }
    }
}

struct TracerState {
    active: bool,
    settings: TelemetrySettings,
    provider: Option<Arc<ProviderInner>>,
}

pub struct Tracer {
    state: RwLock<TracerState>,
    active: AtomicBool,
}

impl Default for Tracer {
    fn default() -> Self {
        Self::new()
    }
}

impl Tracer {
    pub fn new() -> Self {
        Self {
            state: RwLock::new(TracerState {
                active: false,
                settings: TelemetrySettings::default(),
                provider: None,
            }),
            active: AtomicBool::new(false),
        }
    }

    pub fn global() -> &'static Tracer {
        static GLOBAL: LazyLock<Tracer> = LazyLock::new(Tracer::new);
        &GLOBAL
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn configure(&self, settings: &TelemetrySettings) {
        let previous = self.deactivate_and_take_provider(Some(settings));
        if let Some(prev) = previous {
            prev.shutdown.store(true, Ordering::Release);
            prev.shutdown_bounded(5.0);
        }

        if !settings.enabled {
            return;
        }
        if settings.endpoint.is_empty() {
            tracing::warn!("telemetry_enabled_without_endpoint");
            return;
        }

        let exporter = match build_exporter(settings) {
            Ok(exporter) => exporter,
            Err(detail) => {
                tracing::warn!(detail = %detail, "telemetry_configure_failed");
                return;
            }
        };
        let ratio = settings.sample_ratio.clamp(0.0, 1.0);
        let provider = match ProviderInner::start(exporter, ratio) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(error = %e, "telemetry_configure_failed");
                return;
            }
        };

        let mut st = self.state.write();
        st.provider = Some(provider);
        st.active = true;
        self.active.store(true, Ordering::Release);
        tracing::info!(endpoint = %settings.endpoint, sample_ratio = ratio, "telemetry_enabled");
    }

    pub fn open(
        &self,
        name: &str,
        kind: Option<&str>,
        parent: Option<&TraceContext>,
        attrs: &[(&str, serde_json::Value)],
    ) -> Span {
        let provider = {
            let st = self.state.read();
            if !st.active || !self.is_active() {
                return Span::dummy();
            }
            st.provider.clone()
        };
        let Some(provider) = provider else {
            return Span::dummy();
        };

        let parent_valid = parent.filter(|p| p.is_valid());
        let trace_id = parent_valid
            .map(|p| p.trace_id)
            .unwrap_or_else(new_trace_id);
        let span_id = new_span_id();
        let parent_span_id = parent_valid.map(|p| p.span_id);
        let trace_state = parent_valid.and_then(|p| p.trace_state.clone());

        let sampled = match parent_valid {
            Some(p) => p.flags & 1 != 0,
            None => {
                let ratio = provider.ratio;
                if ratio <= 0.0 {
                    false
                } else if ratio >= 1.0 {
                    true
                } else {
                    let r = u64::from_be_bytes([
                        trace_id[8],
                        trace_id[9],
                        trace_id[10],
                        trace_id[11],
                        trace_id[12],
                        trace_id[13],
                        trace_id[14],
                        trace_id[15],
                    ]);
                    (r as f64) < ratio * TWO_POW_64
                }
            }
        };

        let context = TraceContext {
            trace_id,
            span_id,
            flags: if sampled { 1 } else { 0 },
            is_remote: false,
            trace_state,
        };
        let span = Span {
            inner: Arc::new(SpanInner::new(
                context,
                parent_span_id,
                name,
                map_kind(kind),
                unix_nanos_now(),
                sampled,
                Some(Arc::downgrade(&provider)),
            )),
        };
        for (key, value) in attrs {
            span.set_attribute(key, value.clone());
        }
        span
    }

    pub fn close(&self, span: &Span, status: Option<u16>, attrs: &[(&str, serde_json::Value)]) {
        if !self.is_active() || !span.is_recording() {
            return;
        }
        for (key, value) in attrs {
            span.set_attribute(key, value.clone());
        }
        if let Some(s) = status {
            let code = if s >= 400 { STATUS_ERROR } else { STATUS_UNSET };
            *span.inner.status.lock() = Some((code, format!("http_{s}")));
        }
        span.end_once();
    }

    pub fn span(
        &self,
        name: &str,
        kind: Option<&str>,
        parent: Option<&TraceContext>,
        attrs: &[(&str, serde_json::Value)],
    ) -> Span {
        self.open(name, kind, parent, attrs)
    }

    pub fn extract<'a, I>(&self, headers: I) -> Option<TraceContext>
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
    {
        if !self.is_active() {
            return None;
        }
        let mut traceparent: Option<&str> = None;
        let mut tracestate: Option<String> = None;
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("traceparent") && traceparent.is_none() {
                traceparent = Some(v);
            } else if k.eq_ignore_ascii_case("tracestate") && tracestate.is_none() {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    tracestate = Some(trimmed.to_string());
                }
            }
        }
        parse_traceparent(traceparent?, tracestate)
    }

    pub fn propagation_headers(
        &self,
        span: &Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Vec<(String, String)> {
        if !self.is_active() {
            return Vec::new();
        }
        match span_from_opt(span) {
            Some(s) => self.propagation_headers_for(&s),
            None => Vec::new(),
        }
    }

    pub fn propagation_headers_for(&self, span: &Span) -> Vec<(String, String)> {
        if !self.is_active() {
            return Vec::new();
        }
        let ctx = span.context();
        if !ctx.is_valid() {
            return Vec::new();
        }
        let mut out = vec![(
            "traceparent".to_string(),
            format!(
                "00-{}-{}-{:02x}",
                ctx.trace_id_hex(),
                ctx.span_id_hex(),
                ctx.flags
            ),
        )];
        if let Some(state) = ctx.trace_state.as_deref().filter(|s| !s.is_empty()) {
            out.push(("tracestate".to_string(), state.to_string()));
        }
        out
    }

    pub fn trace_id_of(
        &self,
        span: &Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Option<String> {
        if !self.is_active() {
            return None;
        }
        let s = span_from_opt(span)?;
        self.trace_id_of_span(&s)
    }

    pub fn trace_id_of_span(&self, span: &Span) -> Option<String> {
        if !self.is_active() {
            return None;
        }
        let ctx = span.context();
        if ctx.is_valid() {
            Some(ctx.trace_id_hex())
        } else {
            None
        }
    }

    pub async fn force_flush(&self, timeout_millis: u64) -> bool {
        let provider = self.state.read().provider.clone();
        let Some(p) = provider else {
            return true;
        };
        if p.shutdown.load(Ordering::Acquire) {
            return p.queue.lock().is_empty();
        }
        let (tx, rx) = oneshot::channel();
        if p.worker_tx.send(WorkerMsg::Flush(tx)).is_err() {
            return p.queue.lock().is_empty();
        }
        match tokio::time::timeout(Duration::from_millis(timeout_millis), rx).await {
            Ok(Ok(ok)) => ok,
            _ => false,
        }
    }

    pub fn shutdown(&self, timeout_s: f64) {
        let previous = self.deactivate_and_take_provider(None);
        if let Some(prev) = previous {
            prev.shutdown_bounded(timeout_s);
        }
    }

    fn deactivate_and_take_provider(
        &self,
        settings: Option<&TelemetrySettings>,
    ) -> Option<Arc<ProviderInner>> {
        let mut st = self.state.write();
        self.active.store(false, Ordering::Release);
        st.active = false;
        if let Some(settings) = settings {
            st.settings = settings.clone();
        }
        st.provider.take()
    }
}

fn build_exporter(settings: &TelemetrySettings) -> Result<OtlpExporter, String> {
    let url = reqwest::Url::parse(&settings.endpoint).map_err(|e| e.to_string())?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(format!("unsupported endpoint scheme: {}", url.scheme()));
    }

    let mut headers = HeaderMap::new();
    let mut has_content_type = false;
    for (k, v) in &settings.headers {
        let name = HeaderName::from_bytes(k.as_bytes()).map_err(|e| e.to_string())?;
        if name == CONTENT_TYPE {
            has_content_type = true;
        }
        let value = HeaderValue::from_str(v).map_err(|e| e.to_string())?;
        headers.insert(name, value);
    }
    if !has_content_type {
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/x-protobuf"),
        );
    }

    let timeout_s = settings.export_timeout_s.max(0.01);
    let timeout = Duration::from_secs_f64(timeout_s.min(3600.0));
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())?;

    Ok(OtlpExporter {
        client,
        endpoint: settings.endpoint.clone(),
        headers,
        timeout,
        service_name: settings.service_name.clone(),
    })
}

fn map_kind(kind: Option<&str>) -> u8 {
    match kind.map(|k| k.trim().to_ascii_uppercase()) {
        Some(k) if k == "SERVER" => 2,
        Some(k) if k == "CLIENT" => 3,
        Some(k) if k == "PRODUCER" => 4,
        Some(k) if k == "CONSUMER" => 5,
        _ => 1,
    }
}

fn parse_traceparent(raw: &str, trace_state: Option<String>) -> Option<TraceContext> {
    if raw.trim() != raw || raw.is_empty() {
        return None;
    }
    let parts: Vec<&str> = raw.split('-').collect();
    if parts.len() < 4 {
        return None;
    }
    if !is_hex_field(parts[0], 2) {
        return None;
    }
    let version = u8::from_str_radix(parts[0], 16).ok()?;
    if version == 0xff {
        return None;
    }
    if version == 0x00 && parts.len() != 4 {
        return None;
    }
    if !is_hex_field(parts[1], 32) || !is_hex_field(parts[2], 16) || !is_hex_field(parts[3], 2) {
        return None;
    }

    let mut trace_id = [0u8; 16];
    decode_hex(parts[1], &mut trace_id)?;
    let mut span_id = [0u8; 8];
    decode_hex(parts[2], &mut span_id)?;
    let flags = u8::from_str_radix(parts[3], 16).ok()?;

    let ctx = TraceContext {
        trace_id,
        span_id,
        flags,
        is_remote: true,
        trace_state,
    };
    if ctx.is_valid() {
        Some(ctx)
    } else {
        None
    }
}

fn is_hex_field(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_nonzero(bytes: &[u8]) -> bool {
    bytes.iter().any(|b| *b != 0)
}

fn decode_hex(s: &str, out: &mut [u8]) -> Option<()> {
    if s.len() != out.len() * 2 {
        return None;
    }
    let bytes = s.as_bytes();
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = hex_val(bytes[i * 2])?;
        let lo = hex_val(bytes[i * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn new_trace_id() -> [u8; 16] {
    loop {
        let b = *Uuid::new_v4().as_bytes();
        if is_nonzero(&b) {
            return b;
        }
    }
}

fn new_span_id() -> [u8; 8] {
    loop {
        let bytes = *Uuid::new_v4().as_bytes();
        let mut out = [0u8; 8];
        out.copy_from_slice(&bytes[..8]);
        if is_nonzero(&out) {
            return out;
        }
    }
}

fn unix_nanos_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

// --- Minimal OTLP/HTTP protobuf wire encoding (trace/v1 + common/v1) ---

fn push_varint(buf: &mut Vec<u8>, mut v: u64) {
    loop {
        if v < 0x80 {
            buf.push(v as u8);
            return;
        }
        buf.push(((v & 0x7f) as u8) | 0x80);
        v >>= 7;
    }
}

fn push_tag(buf: &mut Vec<u8>, field: u32, wire_type: u8) {
    push_varint(buf, ((field as u64) << 3) | u64::from(wire_type));
}

fn push_bytes(buf: &mut Vec<u8>, field: u32, data: &[u8]) {
    push_tag(buf, field, 2);
    push_varint(buf, data.len() as u64);
    buf.extend_from_slice(data);
}

fn push_string(buf: &mut Vec<u8>, field: u32, s: &str) {
    if !s.is_empty() {
        push_bytes(buf, field, s.as_bytes());
    }
}

fn push_varint_field(buf: &mut Vec<u8>, field: u32, v: u64) {
    push_tag(buf, field, 0);
    push_varint(buf, v);
}

fn push_fixed64(buf: &mut Vec<u8>, field: u32, v: u64) {
    push_tag(buf, field, 1);
    buf.extend_from_slice(&v.to_le_bytes());
}

fn encode_key_value(key: &str, value: &Value) -> Option<Vec<u8>> {
    let any = encode_any_value(value)?;
    let mut kv = Vec::new();
    push_string(&mut kv, 1, key);
    push_bytes(&mut kv, 2, &any);
    Some(kv)
}

fn encode_any_value(value: &Value) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    match value {
        Value::Null => return None,
        Value::String(s) => push_string(&mut buf, 1, s),
        Value::Bool(b) => push_varint_field(&mut buf, 2, u64::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                push_varint_field(&mut buf, 3, i as u64);
            } else {
                let f = n.as_f64()?;
                push_fixed64(&mut buf, 4, f.to_bits());
            }
        }
        Value::Array(items) => {
            let mut arr = Vec::new();
            for item in items {
                if let Some(encoded) = encode_any_value(item) {
                    push_bytes(&mut arr, 1, &encoded);
                }
            }
            push_bytes(&mut buf, 5, &arr);
        }
        Value::Object(map) => {
            let mut kvl = Vec::new();
            for (k, v) in map {
                if let Some(kv) = encode_key_value(k, v) {
                    push_bytes(&mut kvl, 1, &kv);
                }
            }
            push_bytes(&mut buf, 6, &kvl);
        }
    }
    Some(buf)
}

fn encode_span(span: &CompletedSpan) -> Vec<u8> {
    let mut buf = Vec::with_capacity(256);
    push_bytes(&mut buf, 1, &span.context.trace_id);
    push_bytes(&mut buf, 2, &span.context.span_id);
    if let Some(state) = span
        .context
        .trace_state
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        push_string(&mut buf, 3, state);
    }
    if let Some(parent_id) = span.parent_span_id {
        push_bytes(&mut buf, 4, &parent_id);
    }
    push_string(&mut buf, 5, &span.name);
    push_varint_field(&mut buf, 6, u64::from(span.kind));
    push_fixed64(&mut buf, 7, span.start_nanos);
    push_fixed64(&mut buf, 8, span.end_nanos);
    for (k, v) in &span.attributes {
        if let Some(kv) = encode_key_value(k, v) {
            push_bytes(&mut buf, 9, &kv);
        }
    }
    if span.context.flags != 0 {
        push_tag(&mut buf, 16, 5);
        buf.extend_from_slice(&u32::from(span.context.flags).to_le_bytes());
    }
    if let Some((code, message)) = &span.status {
        let mut st = Vec::new();
        push_string(&mut st, 2, message);
        push_varint_field(&mut st, 3, u64::from(*code));
        push_bytes(&mut buf, 15, &st);
    }
    buf
}

fn encode_export_request(service_name: &str, spans: &[CompletedSpan]) -> Vec<u8> {
    // Resource { attributes: [service.name] }
    let mut resource = Vec::new();
    if let Some(kv) = encode_key_value("service.name", &Value::String(service_name.to_string())) {
        push_bytes(&mut resource, 1, &kv);
    }

    // InstrumentationScope { name: "wiwi" }
    let mut scope = Vec::new();
    push_string(&mut scope, 1, "wiwi");

    // ScopeSpans { scope, spans }
    let mut scope_spans = Vec::new();
    push_bytes(&mut scope_spans, 1, &scope);
    for span in spans {
        push_bytes(&mut scope_spans, 2, &encode_span(span));
    }

    // ResourceSpans { resource, scope_spans }
    let mut resource_spans = Vec::new();
    push_bytes(&mut resource_spans, 1, &resource);
    push_bytes(&mut resource_spans, 2, &scope_spans);

    // ExportTraceServiceRequest { resource_spans }
    let mut req = Vec::new();
    push_bytes(&mut req, 1, &resource_spans);
    req
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct CapturedRequest {
        content_type: Option<String>,
        body: Vec<u8>,
    }

    struct TestCollector {
        endpoint: String,
        rx: tokio::sync::mpsc::UnboundedReceiver<CapturedRequest>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for TestCollector {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    async fn start_collector() -> TestCollector {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end = loop {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                        let n = stream.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut content_length = 0usize;
                    let mut content_type = None;
                    for line in headers.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_length = v.trim().parse().unwrap_or(0);
                            } else if k.eq_ignore_ascii_case("content-type") {
                                content_type = Some(v.trim().to_string());
                            }
                        }
                    }
                    while buf.len() < header_end + content_length {
                        let n = stream.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let body = buf[header_end..header_end + content_length].to_vec();
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = tx.send(CapturedRequest { content_type, body });
                });
            }
        });
        TestCollector {
            endpoint: format!("http://{addr}/v1/traces"),
            rx,
            handle,
        }
    }

    fn active_settings(endpoint: String) -> TelemetrySettings {
        TelemetrySettings {
            enabled: true,
            endpoint,
            service_name: "telemetry-test-svc".to_string(),
            sample_ratio: 1.0,
            export_timeout_s: 2.0,
            headers: Default::default(),
        }
    }

    #[test]
    fn inactive_tracer_is_noop() {
        let tracer = Tracer::new();
        assert!(!tracer.is_active());
        let span = tracer.open("inactive", Some("SERVER"), None, &[("a", json!(1))]);
        assert!(!span.is_recording());
        assert!(!span.context().is_valid());
        assert!(
            tracer
                .extract([(
                    "traceparent",
                    "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
                )])
                .is_none(),
            "inactive tracer must not extract context"
        );
        let any = span_to_any(&span);
        assert!(tracer.propagation_headers(&Some(any)).is_empty());
        assert!(tracer.propagation_headers_for(&span).is_empty());
        assert!(tracer.trace_id_of_span(&span).is_none());
        tracer.close(&span, Some(503), &[]);
        assert!(!span.is_recording());
    }

    #[test]
    fn w3c_extract_and_propagation() {
        let tracer = Tracer::new();
        tracer.configure(&active_settings("http://127.0.0.1:1/v1/traces".to_string()));
        assert!(tracer.is_active());

        let tp = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let extracted = tracer
            .extract([("TraceParent", tp), ("tracestate", " vendor=abc ")])
            .expect("valid traceparent should extract");
        assert!(extracted.is_remote());
        assert_eq!(extracted.trace_id_hex(), "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(extracted.span_id_hex(), "00f067aa0ba902b7");
        assert_eq!(extracted.trace_state.as_deref(), Some("vendor=abc"));

        assert!(tracer
            .extract([(
                "traceparent",
                "00-00000000000000000000000000000000-00f067aa0ba902b7-01"
            )])
            .is_none());
        assert!(tracer
            .extract([(
                "traceparent",
                "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
            )])
            .is_none());

        let child = tracer.open("child", Some("CLIENT"), Some(&extracted), &[]);
        let headers = tracer.propagation_headers_for(&child);
        let traceparent = headers
            .iter()
            .find(|(k, _)| k == "traceparent")
            .map(|(_, v)| v.clone())
            .expect("traceparent header present");
        assert!(traceparent.starts_with("00-4bf92f3577b34da6a3ce929d0e0e4736-"));
        assert!(traceparent.ends_with("-01"));
        assert!(headers
            .iter()
            .any(|(k, v)| k == "tracestate" && v == "vendor=abc"));

        drop(child);
        tracer.shutdown(1.0);
    }

    #[tokio::test]
    async fn non_sampled_and_idempotent_close() {
        let mut collector = start_collector().await;
        let tracer = Tracer::new();
        let mut settings = active_settings(collector.endpoint.clone());
        settings.sample_ratio = 0.0;
        tracer.configure(&settings);
        let unsampled = tracer.open("unsampled", None, None, &[]);
        assert!(!unsampled.is_recording());
        tracer.close(&unsampled, Some(500), &[]);
        assert!(tracer.force_flush(3000).await);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), collector.rx.recv())
                .await
                .is_err()
        );

        tracer.configure(&active_settings(collector.endpoint.clone()));
        let span = tracer.open("sampled", Some("SERVER"), None, &[]);
        assert!(span.is_recording());
        tracer.close(&span, Some(503), &[("close.first", json!(true))]);
        assert!(!span.is_recording());
        tracer.close(
            &span,
            Some(200),
            &[("close.first", json!(false)), ("second", json!(1))],
        );

        {
            let attrs = span.inner.attributes.lock();
            assert!(attrs
                .iter()
                .any(|(k, v)| k == "close.first" && v == &json!(true)));
            assert!(!attrs.iter().any(|(k, _)| k == "second"));
        }
        assert_eq!(
            span.inner.status.lock().as_ref(),
            Some(&(STATUS_ERROR, "http_503".to_string()))
        );

        let first = tokio::time::timeout(Duration::from_secs(5), collector.rx.recv())
            .await
            .expect("first export timed out")
            .expect("collector closed");
        let spans = spans_from_request(&first.body);
        assert_eq!(spans.len(), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), collector.rx.recv())
                .await
                .is_err()
        );
        tracer.shutdown(2.0);
    }

    struct WireField {
        number: u32,
        wire: u8,
        varint: u64,
        data: Vec<u8>,
    }

    fn read_varint(buf: &[u8], pos: &mut usize) -> u64 {
        let mut value = 0u64;
        let mut shift = 0;
        loop {
            let b = buf[*pos];
            *pos += 1;
            value |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return value;
            }
            shift += 7;
        }
    }

    fn parse_fields(buf: &[u8]) -> Vec<WireField> {
        let mut fields = Vec::new();
        let mut pos = 0;
        while pos < buf.len() {
            let tag = read_varint(buf, &mut pos);
            let number = (tag >> 3) as u32;
            let wire = (tag & 7) as u8;
            let mut field = WireField {
                number,
                wire,
                varint: 0,
                data: Vec::new(),
            };
            match wire {
                0 => field.varint = read_varint(buf, &mut pos),
                1 => {
                    field.data = buf[pos..pos + 8].to_vec();
                    pos += 8;
                }
                2 => {
                    let len = read_varint(buf, &mut pos) as usize;
                    field.data = buf[pos..pos + len].to_vec();
                    pos += len;
                }
                5 => {
                    field.data = buf[pos..pos + 4].to_vec();
                    pos += 4;
                }
                _ => panic!("unsupported wire type {wire}"),
            }
            fields.push(field);
        }
        fields
    }

    fn submessage(fields: &[WireField], number: u32) -> &[u8] {
        fields
            .iter()
            .find(|f| f.number == number && f.wire == 2)
            .map(|f| f.data.as_slice())
            .unwrap_or(&[])
    }

    fn key_value_string(kv: &[u8]) -> (String, String) {
        let kv_fields = parse_fields(kv);
        let key = String::from_utf8(submessage(&kv_fields, 1).to_vec()).unwrap();
        let value = parse_fields(submessage(&kv_fields, 2));
        let val = String::from_utf8(submessage(&value, 1).to_vec()).unwrap();
        (key, val)
    }

    fn spans_from_request(body: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for rs in parse_fields(body)
            .iter()
            .filter(|f| f.number == 1)
            .map(|f| parse_fields(&f.data))
        {
            for ss in rs
                .iter()
                .filter(|f| f.number == 2)
                .map(|f| parse_fields(&f.data))
            {
                for span in ss.iter().filter(|f| f.number == 2) {
                    out.push(span.data.clone());
                }
            }
        }
        out
    }

    #[tokio::test]
    async fn otlp_collector_receives_error_span_and_drop_export() {
        let mut collector = start_collector().await;
        let tracer = Tracer::new();
        tracer.configure(&active_settings(collector.endpoint.clone()));

        let span = tracer.open("http.request", Some("SERVER"), None, &[]);
        tracer.close(&span, Some(503), &[]);
        // Second close must neither re-export nor overwrite status.
        tracer.close(&span, Some(200), &[]);

        let req = tokio::time::timeout(Duration::from_secs(5), collector.rx.recv())
            .await
            .expect("OTLP POST timed out")
            .expect("collector closed");
        assert_eq!(req.content_type.as_deref(), Some("application/x-protobuf"));

        let top = parse_fields(&req.body);
        let resource_spans = parse_fields(submessage(&top, 1));
        let resource = parse_fields(submessage(&resource_spans, 1));
        let kv_fields = resource
            .iter()
            .filter(|f| f.number == 1)
            .map(|f| key_value_string(&f.data))
            .collect::<Vec<_>>();
        assert!(kv_fields
            .iter()
            .any(|(k, v)| k == "service.name" && v == "telemetry-test-svc"));

        let spans = spans_from_request(&req.body);
        assert_eq!(spans.len(), 1);
        let span_fields = parse_fields(&spans[0]);
        let kind = span_fields.iter().find(|f| f.number == 6).unwrap().varint;
        assert_eq!(kind, 2, "SERVER span kind must be 2");
        let status_bytes = submessage(&span_fields, 15);
        let status = parse_fields(status_bytes);
        let message = String::from_utf8(submessage(&status, 2).to_vec()).unwrap();
        assert_eq!(message, "http_503");
        let code = status.iter().find(|f| f.number == 3).unwrap().varint;
        assert_eq!(code, 2, "OTLP status code 2 is ERROR");

        // Dropping a still-recording span finalizes and exports it once.
        let dropped = tracer.open("dropped.span", Some("CLIENT"), None, &[]);
        drop(dropped);
        let drop_req = tokio::time::timeout(Duration::from_secs(5), collector.rx.recv())
            .await
            .expect("drop export POST timed out")
            .expect("collector closed");
        let drop_spans = spans_from_request(&drop_req.body);
        assert_eq!(drop_spans.len(), 1);
        let drop_fields = parse_fields(&drop_spans[0]);
        let drop_name = String::from_utf8(submessage(&drop_fields, 5).to_vec()).unwrap();
        assert_eq!(drop_name, "dropped.span");

        tracer.shutdown(2.0);
    }
}
