//! The request pipeline. Every request gets an id and an in-flight entry. Upgrades go to the tunnel.
//! Passthrough requests stream both ways unread and are recorded as metadata when the response ends.
//! Inference requests are buffered (capped), scanned, optionally rewritten and forwarded; a 4xx/5xx answer
//! is forwarded unchanged and recorded as failed (or rejected, for LM Studio's context overflow); a 2xx
//! answer is teed through the format's parser and captured while it streams to the client. The driver task
//! that owns the upstream stream is what makes client aborts propagate (dropping the stream cancels the
//! generation) and what keeps draining for the usage trailer when a client hangs up right after the
//! finish frame, which agent clients routinely do.
//!
//! Before the head of an answer there is no driver yet. A client that hangs up then makes hyper drop the
//! handler, and the call upstream with it, which is how the backend learns to stop; `Waiting` records
//! the request in the handler's place, so that it too ends in a record and leaves nothing in flight.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use axum::body::{Body, HttpBody};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::{Stream, StreamExt, stream};
use gateway_core::events::{GatewayEvent, publish};
use gateway_core::routing::RoutedBy;
use gateway_core::types::{
    ApiFormat, Backend, Body as StoredBody, Direction, FailureSource, Finding, InflightRequest,
    ModelInfo, Outcome, RequestKind, RequestRecord,
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::capture::{BodyCapture, Timeline};
use crate::error::ProxyError;
use crate::higgsfield;
use crate::http;
use crate::listener::{BackendUpstream, ListenerMode, ProxyState, TargetFlags};
use crate::parsers::{self, StreamParser, WallClock};
use crate::rejection;
use crate::route;
use crate::router;
use crate::scan::{Decision, ScanContext, ScanOutcome};

/// How long to keep draining upstream for the trailing usage frame after the client hangs up on a stream
/// that has already finished. The `:cloud` relay delivers it within ~100 ms of the finish frame.
pub const USAGE_TRAILER_GRACE: Duration = Duration::from_secs(3);
/// An error body is read up to this before being forwarded.
const ERROR_BODY_CAP: usize = 64 * 1024;
/// The channel between the driver task and the client body: its bound is the backpressure.
const CLIENT_CHANNEL: usize = 64;

/// Everything known about a request before its response, including the target it goes to.
#[derive(Debug, Clone)]
pub struct RequestMeta {
    pub id: Uuid,
    pub backend: Backend,
    /// The target's base URL, `http://host:port` or `https://host`, no trailing slash.
    pub upstream: String,
    pub flags: TargetFlags,
    pub routed_by: RoutedBy,
    /// Whether `backend` is final. A fixed listener decides at once; the unified listener may need the
    /// body (the model) or the headers first.
    pub decided: bool,
    pub listener: String,
    pub client_ip: String,
    pub user_agent: Option<String>,
    pub client_request_id: Option<String>,
    pub method: String,
    /// The path the client sent, as recorded.
    pub path: String,
    /// The path sent upstream.
    pub forward_path: String,
    /// The query as the client sent it: used for the upstream URL only.
    pub query: Option<String>,
    /// The query as stored, shown and logged: credential parameters redacted.
    pub stored_query: Option<String>,
    pub api_format: ApiFormat,
    pub started: Instant,
    pub started_at: DateTime<Utc>,
    pub request_headers: Vec<(String, String)>,
    pub request_content_type: Option<String>,
    pub request_bytes: u64,
    pub model_requested: Option<String>,
    pub is_cloud: bool,
    pub streamed: bool,
    /// The address the client reached this listener at, with the provider prefix it used
    /// (`https://gateway.lan:4000/higgsfield`); `None` when the request named no usable host. It is what
    /// a URL in an answer is moved to when the gateway keeps a client's follow-up calls on itself.
    pub client_base: Option<String>,
    /// The job this request asks about, when its path names one (a Higgsfield status read or cancel);
    /// the record carries it.
    pub job_id: Option<String>,
}

impl RequestMeta {
    fn new(st: &ProxyState, addr: SocketAddr, req: &Request) -> Self {
        let headers = req.headers();
        let header_str = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        // Read as it will be sent: the prefix, the format and the scan are decided from this form.
        let path = http::sent_path(req.uri().path());
        let query = req.uri().query().map(str::to_string);
        // A fixed listener's choice is final. The unified listener settles what the path alone decides (an
        // explicit prefix, a provider-specific family) and otherwise starts from the default backend until
        // the body or the headers have been seen.
        let (backend, forward_path, routed_by, decided) = match &st.listener.mode {
            ListenerMode::Fixed(target) => (target.backend, path.clone(), RoutedBy::Listener, true),
            ListenerMode::Unified { .. } => match route::strip_provider_prefix(&path) {
                Some((backend, rest)) => (backend, rest, RoutedBy::Prefix, true),
                None => match route::path_family(&path) {
                    Some(backend) => (backend, path.clone(), RoutedBy::Path, true),
                    None => (
                        st.ctx.routing().default_backend,
                        path.clone(),
                        RoutedBy::Default,
                        false,
                    ),
                },
            },
        };
        // The prefix as the client spelled it (`/Higgsfield/…` is taken too), for URLs handed back to it.
        let client_prefix = (routed_by == RoutedBy::Prefix)
            .then(|| path.trim_start_matches('/').split('/').next())
            .flatten();
        let client_base = http::client_base(st.listener.tls, req.uri(), headers, client_prefix);
        // A backend this listener cannot reach leaves placeholders; `handle` refuses the request.
        let (upstream, flags) = match st.listener.target(backend) {
            Some(target) => (target.upstream.clone(), target.flags),
            None => (
                String::new(),
                TargetFlags {
                    capture_bodies: true,
                    record_passthrough: true,
                    rewrite_include_usage: false,
                    rewrite_job_urls: false,
                    estimate_cost: false,
                },
            ),
        };
        Self {
            id: Uuid::now_v7(),
            backend,
            upstream,
            flags,
            routed_by,
            decided,
            listener: st.listener.listen.to_string(),
            client_ip: addr.ip().to_string(),
            user_agent: header_str("user-agent"),
            client_request_id: header_str("x-request-id"),
            method: req.method().to_string(),
            api_format: router::classify(backend, req.method(), &forward_path),
            forward_path,
            path,
            stored_query: query.as_deref().map(http::redact_query),
            query,
            started: Instant::now(),
            started_at: Utc::now(),
            request_headers: http::redact_headers(headers),
            request_content_type: header_str("content-type"),
            request_bytes: 0,
            model_requested: None,
            // A cloud provider's traffic leaves the machine whatever the model; Ollama's `:cloud` models are
            // recognised once the body names one.
            is_cloud: decided && backend.is_cloud_provider(),
            streamed: false,
            client_base,
            job_id: None,
        }
    }

    /// The unified listener's final choice: the target's upstream and flags, and whether the prompt
    /// leaves the machine.
    fn settle(&mut self, target: &BackendUpstream, routed_by: RoutedBy) {
        self.backend = target.backend;
        self.upstream = target.upstream.clone();
        self.flags = target.flags;
        self.routed_by = routed_by;
        self.decided = true;
        self.is_cloud = target.backend.is_cloud_provider();
    }

    /// The path and raw query sent upstream.
    pub fn path_and_query(&self) -> String {
        match &self.query {
            Some(q) => format!("{}?{q}", self.forward_path),
            None => self.forward_path.clone(),
        }
    }

    pub fn upstream_url(&self) -> String {
        format!("{}{}", self.upstream, self.path_and_query())
    }

    pub(crate) fn inflight(&self, kind: RequestKind) -> InflightRequest {
        InflightRequest {
            id: self.id,
            backend: self.backend,
            api_format: self.api_format,
            kind,
            method: self.method.clone(),
            path: self.path.clone(),
            model_requested: self.model_requested.clone(),
            is_cloud: self.is_cloud,
            client_ip: self.client_ip.clone(),
            user_agent: self.user_agent.clone(),
            started_at: self.started_at,
        }
    }
}

pub async fn handle(
    State(st): State<ProxyState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    req: Request,
) -> Response {
    let mut meta = RequestMeta::new(&st, addr, &req);
    debug!(request = %meta.id, backend = %meta.backend, method = %meta.method, path = %meta.path, format = %meta.api_format, decided = meta.decided, "request received");
    if meta.decided && st.listener.target(meta.backend).is_none() {
        let err = ProxyError::BackendDisabled {
            backend: meta.backend,
        };
        return fail_gateway(&st, meta, err, None, Vec::new()).await;
    }
    let has_body = !req.body().is_end_stream();
    if !meta.decided && !has_body {
        // Nothing but the path and the headers to go on.
        match model_less_target(&st, &meta, req.headers()).await {
            ModelLess::Backend(backend, routed_by) => {
                if let Err(err) = settle(&st, &mut meta, backend, routed_by) {
                    return fail_gateway(&st, meta, err, None, Vec::new()).await;
                }
            }
            ModelLess::ModelPath(backend, routed_by, forward_path) => {
                if let Err(err) = settle(&st, &mut meta, backend, routed_by) {
                    return fail_gateway(&st, meta, err, None, Vec::new()).await;
                }
                meta.forward_path = forward_path;
            }
            ModelLess::MergedModels => return merged_models_response(&st, &meta).await,
        }
    }
    if router::is_upgrade(req.headers()) {
        let provisional = meta.backend;
        if !meta.decided
            && let Err(err) = settle(&st, &mut meta, provisional, RoutedBy::Default)
        {
            return fail_gateway(&st, meta, err, None, Vec::new()).await;
        }
        if meta.backend.is_cloud_provider() {
            // The tunnel copies bytes without scanning them, which is the one thing cloud egress may not do.
            let err = ProxyError::UpgradeToCloud {
                backend: meta.backend,
            };
            return fail_gateway(&st, meta, err, None, Vec::new()).await;
        }
        st.ctx.inflight_insert(meta.inflight(RequestKind::Upgrade));
        publish(
            &st.ctx.events,
            GatewayEvent::RequestStarted {
                request: meta.inflight(RequestKind::Upgrade),
            },
        );
        return crate::tunnel::handle(st, meta, req).await;
    }
    if meta.decided && meta.backend.is_cloud_provider() {
        if let Some(header) = route::credential_conflict(req.headers(), meta.backend) {
            warn!(request = %meta.id, header, backend = %meta.backend, "request carries another provider's credential; refused");
            let err = ProxyError::CredentialMismatch {
                header,
                backend: meta.backend,
            };
            return fail_gateway(&st, meta, err, None, Vec::new()).await;
        }
        // Any body bound for a cloud provider leaves the machine, whatever the path: scan and keep it.
        if !meta.api_format.is_inference() && has_body {
            meta.api_format = ApiFormat::CloudPassthrough;
        }
        // A read of a Higgsfield request's status, or its cancel: the answer says how a job that an
        // earlier request submitted is going, so it is read. Only without a body; one that carries a
        // body is scanned like any other bound for a provider, and tells the job's row nothing.
        if meta.backend == Backend::Higgsfield
            && !has_body
            && let Some(call) = higgsfield::job_call(req.method(), &meta.forward_path)
        {
            return higgsfield::job_exchange(st, meta, req, call).await;
        }
    }
    // An undecided request with a body is read first: the model decides where it goes.
    if meta.api_format.is_inference()
        || meta.api_format == ApiFormat::CloudPassthrough
        || (!meta.decided && has_body)
    {
        inference(st, meta, req).await
    } else {
        passthrough(st, meta, req).await
    }
}

/// Settles the unified listener's choice, or refuses a backend this listener cannot reach.
fn settle(
    st: &ProxyState,
    meta: &mut RequestMeta,
    backend: Backend,
    routed_by: RoutedBy,
) -> Result<(), ProxyError> {
    match st.listener.target(backend) {
        Some(target) => {
            meta.settle(target, routed_by);
            Ok(())
        }
        None => Err(ProxyError::BackendDisabled { backend }),
    }
}

/// Where a request without a body goes on the unified listener.
enum ModelLess {
    Backend(Backend, RoutedBy),
    /// `GET /v1/models/{id}`: the id resolved like a model, and the path to forward (an alias or a
    /// `provider/` spelling rewritten).
    ModelPath(Backend, RoutedBy, String),
    /// `GET /v1/models` with nothing naming a provider: the gateway answers with the merged list.
    MergedModels,
}

async fn model_less_target(st: &ProxyState, meta: &RequestMeta, headers: &HeaderMap) -> ModelLess {
    if let Some(backend) = route::header_hint(headers) {
        return ModelLess::Backend(backend, RoutedBy::Header);
    }
    let routing = st.ctx.routing();
    if meta.method == Method::GET.as_str() {
        if meta.forward_path.trim_end_matches('/') == "/v1/models" {
            return ModelLess::MergedModels;
        }
        if let Some(id) = meta.forward_path.strip_prefix("/v1/models/")
            && !id.is_empty()
        {
            let local = route::LocalModels::fetch(&st.ctx.backends).await;
            if let Some(resolved) = route::resolve_model(&routing, &local, id) {
                let forward_path = match resolved.rewrite {
                    Some(model) => format!("/v1/models/{model}"),
                    None => meta.forward_path.clone(),
                };
                return ModelLess::ModelPath(resolved.backend, resolved.routed_by, forward_path);
            }
        }
    }
    ModelLess::Backend(routing.default_backend, RoutedBy::Default)
}

/// The unified listener's own answer to `GET /v1/models`: every model the local servers list plus the
/// aliases. Gateway-generated, so it is not recorded.
async fn merged_models_response(st: &ProxyState, meta: &RequestMeta) -> Response {
    let local = route::LocalModels::fetch(&st.ctx.backends).await;
    let list = route::merged_models_json(&local, &st.ctx.routing());
    debug!(request = %meta.id, "answered the merged model list");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-request-id", meta.id.to_string())
        .body(Body::from(list.to_string()))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

/// Stands in for a handler that is dropped while it waits for the backend.
///
/// hyper drops the handler of a client that has gone, and whatever the handler was waiting for goes with
/// it. The call upstream is dropped, which is how a backend learns to stop working for nobody. But so was
/// everything that would have recorded the request: it left no record, and its in-flight entry stayed
/// until the gateway was restarted. A handler therefore keeps one of these from the moment it calls the
/// backend until it has an answer to act on (`answered`). Dropped before that, it records the request as
/// the client's abort and clears the entry, from a task of its own, since nothing can be awaited in a
/// drop.
///
/// It does not keep the call alive. A request whose client has gone is not carried to its end here: the
/// backend may or may not have acted on it, and the record says only that the client left.
pub(crate) struct Waiting {
    st: ProxyState,
    /// The request, until the handler has its answer.
    meta: Option<RequestMeta>,
    kind: RequestKind,
    kept: Kept,
}

/// What a request that was abandoned is recorded with.
enum Kept {
    /// A buffered, scanned request: the copy of its body (and whether that copy was redacted) and what
    /// the scan found, which its record has either way.
    Scanned {
        stored_request: Option<(Vec<u8>, bool)>,
        findings: Vec<Finding>,
    },
    /// A passthrough exchange or an upgrade: metadata, and only when such an exchange is recorded.
    Metadata { recorded: bool },
}

/// What an abandoned request's record says of how it ended.
const LEFT_BEFORE_THE_ANSWER: &str = "the client left before the backend answered";

impl Waiting {
    /// For a request that was buffered and scanned. The body's copy and the findings are handed back by
    /// `answered` when the backend does answer.
    fn scanned(
        st: &ProxyState,
        meta: &RequestMeta,
        stored_request: Option<(Vec<u8>, bool)>,
        findings: Vec<Finding>,
    ) -> Self {
        Self {
            st: st.clone(),
            meta: Some(meta.clone()),
            kind: RequestKind::Http,
            kept: Kept::Scanned {
                stored_request,
                findings,
            },
        }
    }

    /// For a passthrough exchange or an upgrade; `recorded` is whether its end is recorded at all.
    pub(crate) fn metadata(
        st: &ProxyState,
        meta: &RequestMeta,
        kind: RequestKind,
        recorded: bool,
    ) -> Self {
        Self {
            st: st.clone(),
            meta: Some(meta.clone()),
            kind,
            kept: Kept::Metadata { recorded },
        }
    }

    /// The backend answered, or the call to it failed: the handler ends the request itself from here.
    /// Gives back what a scanned request was keeping.
    pub(crate) fn answered(mut self) -> (Option<(Vec<u8>, bool)>, Vec<Finding>) {
        self.meta = None;
        match &mut self.kept {
            Kept::Scanned {
                stored_request,
                findings,
            } => (stored_request.take(), std::mem::take(findings)),
            Kept::Metadata { .. } => (None, Vec::new()),
        }
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let Some(meta) = self.meta.take() else {
            return;
        };
        let st = self.st.clone();
        let kind = self.kind;
        let kept = std::mem::replace(&mut self.kept, Kept::Metadata { recorded: false });
        // Without a runtime the process is on its way down, and there is nothing to record into.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            st.ctx.inflight_remove(meta.id);
            return;
        };
        runtime.spawn(async move {
            debug!(request = %meta.id, backend = %meta.backend, "the client left before the backend answered");
            let left = Some(LEFT_BEFORE_THE_ANSWER.to_string());
            match kept {
                Kept::Scanned {
                    stored_request,
                    findings,
                } => {
                    let failure = Failure {
                        status: None,
                        outcome: Outcome::ClientAborted,
                        error_summary: left,
                    };
                    finish_failed(&st, meta, failure, stored_request, None, findings).await;
                }
                Kept::Metadata { recorded: true } => {
                    finish_simple(&st, meta, kind, None, Outcome::ClientAborted, left, 0).await;
                }
                Kept::Metadata { recorded: false } => st.ctx.inflight_remove(meta.id),
            }
        });
    }
}

// ---------------------------------------------------------------------------------------------------------
// passthrough
// ---------------------------------------------------------------------------------------------------------

async fn passthrough(st: ProxyState, meta: RequestMeta, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let streamed = !body.is_end_stream();
    let upstream_body = if streamed {
        reqwest::Body::wrap_stream(body.into_data_stream())
    } else {
        reqwest::Body::from(Bytes::new())
    };
    // A streamed body is forwarded unchanged, so its declared length still holds.
    passthrough_send(st, meta, parts, upstream_body, !streamed).await
}

/// Forwards a request unread (or one already buffered) and records it as metadata when the response ends.
async fn passthrough_send(
    st: ProxyState,
    meta: RequestMeta,
    parts: Parts,
    upstream_body: reqwest::Body,
    strip_length: bool,
) -> Response {
    st.ctx.inflight_insert(meta.inflight(RequestKind::Http));
    announce(&st, &meta);
    let url = meta.upstream_url();
    let mut headers = http::forwardable(&parts.headers, strip_length);
    headers.insert("x-request-id", request_id_value(meta.id));
    let waiting = Waiting::metadata(&st, &meta, RequestKind::Http, meta.flags.record_passthrough);
    let sent = st
        .ctx
        .client_for(meta.backend)
        .request(parts.method.clone(), &url)
        .headers(headers)
        .body(upstream_body)
        .send()
        .await;
    waiting.answered();
    let upstream = match sent {
        Ok(resp) => resp,
        Err(err) => {
            warn!(request = %meta.id, url = %http::redact_url(&url), error = %err.without_url(), "upstream request failed");
            let err = ProxyError::UpstreamUnreachable;
            if meta.flags.record_passthrough {
                finish_simple(
                    &st,
                    meta.clone(),
                    RequestKind::Http,
                    Some(502),
                    Outcome::Failed {
                        status: 502,
                        source: FailureSource::Gateway,
                    },
                    Some(err.to_string()),
                    0,
                )
                .await;
            } else {
                st.ctx.inflight_remove(meta.id);
            }
            return gateway_error_response(&meta, &err);
        }
    };
    let status = upstream.status();
    let resp_headers = upstream.headers().clone();
    relay_recorded(
        &st,
        &meta,
        status,
        &resp_headers,
        Box::pin(upstream.bytes_stream()),
    )
}

/// Tells the dashboards that a passthrough exchange has started, when its end will be told too. A
/// dashboard drops an in-flight entry on the record that completes it, and an exchange that is not
/// recorded (`record_passthrough = false`) sends none: announced, its entry would stay in every open
/// dashboard until the page was reloaded, one for each poll.
pub(crate) fn announce(st: &ProxyState, meta: &RequestMeta) {
    if meta.flags.record_passthrough {
        publish(
            &st.ctx.events,
            GatewayEvent::RequestStarted {
                request: meta.inflight(RequestKind::Http),
            },
        );
    }
}

/// Relays an upstream body unread and records the exchange as metadata when the body ends: the bytes
/// that went by, and whether the upstream finished it or the client left first.
pub(crate) fn relay_recorded(
    st: &ProxyState,
    meta: &RequestMeta,
    status: StatusCode,
    resp_headers: &HeaderMap,
    body: Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>,
) -> Response {
    let record = meta.flags.record_passthrough;
    let st2 = st.clone();
    let meta2 = meta.clone();
    let tracked = Tracked::new(
        body,
        Box::new(move |bytes, complete| {
            tokio::spawn(async move {
                if !record {
                    st2.ctx.inflight_remove(meta2.id);
                    return;
                }
                let outcome = if status.is_client_error() || status.is_server_error() {
                    Outcome::Failed {
                        status: status.as_u16(),
                        source: FailureSource::Upstream,
                    }
                } else if complete {
                    Outcome::Completed
                } else {
                    Outcome::ClientAborted
                };
                finish_simple(
                    &st2,
                    meta2,
                    RequestKind::Http,
                    Some(status.as_u16()),
                    outcome,
                    None,
                    bytes,
                )
                .await;
            });
        }),
    );
    build_response(meta, status, resp_headers, Body::from_stream(tracked))
}

/// A byte-counting wrapper that reports how a response body ended: `complete` when upstream finished,
/// otherwise (an upstream error or the client dropping the body) not.
struct Tracked {
    inner: Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>,
    bytes: u64,
    on_end: Option<Box<dyn FnOnce(u64, bool) + Send>>,
}

impl Tracked {
    fn new(
        inner: Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>,
        on_end: Box<dyn FnOnce(u64, bool) + Send>,
    ) -> Self {
        Self {
            inner,
            bytes: 0,
            on_end: Some(on_end),
        }
    }

    fn end(&mut self, complete: bool) {
        if let Some(on_end) = self.on_end.take() {
            on_end(self.bytes, complete);
        }
    }
}

impl Stream for Tracked {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        match self.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(bytes))) => {
                self.bytes += bytes.len() as u64;
                Poll::Ready(Some(Ok(bytes)))
            }
            Poll::Ready(Some(Err(err))) => {
                warn!(error = %err.without_url(), "upstream stream error mid-response (passthrough)");
                self.end(false);
                Poll::Ready(None)
            }
            Poll::Ready(None) => {
                self.end(true);
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.end(false);
    }
}

// ---------------------------------------------------------------------------------------------------------
// inference
// ---------------------------------------------------------------------------------------------------------

async fn inference(st: ProxyState, mut meta: RequestMeta, req: Request) -> Response {
    let policy = st.ctx.capture();
    let (parts, body) = req.into_parts();
    let mut body = match http::read_capped(body, policy.max_buffered_request_bytes).await {
        Ok(body) => body,
        Err(err) => {
            warn!(request = %meta.id, error = %err, "request body refused");
            st.ctx.inflight_insert(meta.inflight(RequestKind::Http));
            return fail_gateway(&st, meta, err, None, Vec::new()).await;
        }
    };
    meta.request_bytes = body.len() as u64;
    let fields = http::request_fields_for(meta.api_format, &meta.forward_path, &body);
    meta.model_requested = fields.model.clone();
    meta.streamed = fields.streamed;
    let mut ollama_cloud = false;
    if !meta.decided {
        // The unified listener's body stage: the model (alias, live lists, `provider/` spelling, routes,
        // patterns), else a provider header, else the default backend.
        let routing = st.ctx.routing();
        let local = route::LocalModels::fetch(&st.ctx.backends).await;
        let resolved = fields
            .model
            .as_deref()
            .and_then(|model| route::resolve_model(&routing, &local, model));
        let (backend, rewrite, routed_by, cloud) = match resolved {
            Some(r) => (r.backend, r.rewrite, r.routed_by, r.ollama_cloud),
            None => match route::header_hint(&parts.headers) {
                Some(backend) => (backend, None, RoutedBy::Header, false),
                None => (routing.default_backend, None, RoutedBy::Default, false),
            },
        };
        ollama_cloud = cloud;
        if let Err(err) = settle(&st, &mut meta, backend, routed_by) {
            st.ctx.inflight_insert(meta.inflight(RequestKind::Http));
            return fail_gateway(&st, meta, err, None, Vec::new()).await;
        }
        if let Some(model) = rewrite {
            body = http::rewrite_model(body, &model);
        }
        meta.forward_path = route::forward_path(meta.api_format, backend, &meta.forward_path);
        if backend.is_cloud_provider() {
            if let Some(header) = route::credential_conflict(&parts.headers, backend) {
                warn!(request = %meta.id, header, backend = %backend, "request carries another provider's credential; refused");
                st.ctx.inflight_insert(meta.inflight(RequestKind::Http));
                let err = ProxyError::CredentialMismatch { header, backend };
                return fail_gateway(&st, meta, err, None, Vec::new()).await;
            }
            if !meta.api_format.is_inference() {
                meta.api_format = ApiFormat::CloudPassthrough;
            }
        } else if !meta.api_format.is_inference() {
            // A local target outside the inference formats: the buffered body goes through as passthrough.
            return passthrough_send(st, meta, parts, reqwest::Body::from(body), true).await;
        }
    }
    meta.is_cloud = meta.backend.is_cloud_provider()
        || ollama_cloud
        || match (&meta.model_requested, meta.backend) {
            (Some(model), Backend::Ollama) => {
                gateway_backends::ollama::is_cloud_name(model)
                    || st.ctx.backends.is_cloud_model(Backend::Ollama, model).await
            }
            _ => false,
        };
    st.ctx.inflight_insert(meta.inflight(RequestKind::Http));
    if meta.backend.is_cloud_provider() && !route::compatible(meta.api_format, meta.backend) {
        // Refused here rather than by the provider: nothing leaves, and the client learns why.
        let err = ProxyError::FormatMismatch {
            format: meta.api_format,
            backend: meta.backend,
        };
        return fail_gateway(&st, meta, err, None, Vec::new()).await;
    }
    publish(
        &st.ctx.events,
        GatewayEvent::RequestStarted {
            request: meta.inflight(RequestKind::Http),
        },
    );

    let scan_ctx = ScanContext {
        request_id: meta.id,
        backend: meta.backend,
        api_format: meta.api_format,
        model: meta.model_requested.clone(),
        is_cloud: meta.is_cloud,
        direction: Direction::Request,
    };
    let scan = st.ctx.scanner().scan_request(&scan_ctx, &body);
    let stored_request = meta
        .flags
        .capture_bodies
        .then(|| match scan.redacted.clone() {
            Some(redacted) => (redacted, true),
            None => (body.to_vec(), false),
        });
    if let Decision::Block { rule_id } = &scan.decision {
        info!(request = %meta.id, rule = %rule_id, backend = %meta.backend, cloud = meta.is_cloud, "request blocked by DLP policy");
        let err = ProxyError::Blocked {
            rule_id: rule_id.clone(),
        };
        let response = gateway_error_response(&meta, &err);
        finish_failed(
            &st,
            meta,
            Failure {
                status: Some(err.status().as_u16()),
                outcome: Outcome::Blocked {
                    rule_id: rule_id.clone(),
                },
                error_summary: Some(err.to_string()),
            },
            stored_request,
            None,
            scan.findings,
        )
        .await;
        return response;
    }

    let forward_body = if meta.flags.rewrite_include_usage
        && matches!(
            meta.api_format,
            ApiFormat::OpenAiChat | ApiFormat::OpenAiCompletions | ApiFormat::LmStudioNative
        )
        && fields.streamed
    {
        http::ensure_include_usage(body.clone())
    } else {
        body.clone()
    };
    let url = meta.upstream_url();
    let mut headers = http::forwardable(&parts.headers, true);
    if meta.backend.is_cloud_provider() {
        // The parsers and the DLP scan need plaintext and the gateway decompresses nothing; a provider
        // answers uncompressed when nothing is accepted.
        headers.remove(header::ACCEPT_ENCODING);
    }
    headers.insert("x-request-id", request_id_value(meta.id));
    // From here the handler waits for the backend, which can be long. If the client goes meanwhile the
    // handler is dropped, and `waiting` records the request in its place.
    let waiting = Waiting::scanned(&st, &meta, stored_request, scan.findings);
    let sent = st
        .ctx
        .client_for(meta.backend)
        .request(parts.method.clone(), &url)
        .headers(headers)
        .body(forward_body)
        .send()
        .await;
    let upstream = match sent {
        Ok(resp) => resp,
        Err(err) => {
            let (stored_request, findings) = waiting.answered();
            warn!(request = %meta.id, url = %http::redact_url(&url), error = %err.without_url(), "upstream request failed");
            return fail_gateway(
                &st,
                meta,
                ProxyError::UpstreamUnreachable,
                stored_request,
                findings,
            )
            .await;
        }
    };
    let status = upstream.status();
    let resp_headers = upstream.headers().clone();
    let content_type = resp_headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    // A redirect only reaches here from a cloud provider (the local client follows them); it is passed
    // through like an error, Location header and all, so the client decides whether to follow it.
    if !status.is_success() {
        // Still waited for under `waiting`: the rest of an error answer is read here, in the handler.
        let error_body = collect_capped(upstream.bytes_stream(), ERROR_BODY_CAP).await;
        let (stored_request, mut findings) = waiting.answered();
        // An error answer can say back what it was sent: a server that refuses a value often names it.
        // It is scanned like a reply before it is kept, so that the answer does not put back in the
        // store, or in the summary that is logged, what was taken out of the request's own copy. The
        // client is sent the answer as it came. This holds for Higgsfield too: it is its answers to
        // requests it accepted that are left out of the scan, and a refusal is not one of those.
        let error_scan = scan_error_answer(&st, &meta, &error_body);
        findings.extend(error_scan.findings);
        let kept = error_scan.redacted.as_deref().unwrap_or(&error_body);
        let summary = rejection::error_summary(kept);
        // LM Studio refuses an oversized prompt with 400 on its chat and completion routes and 500 on
        // /v1/messages and /v1/responses; the message decides, not the status.
        let overflow = (meta.backend == Backend::LmStudio)
            .then(|| summary.as_deref().and_then(rejection::parse_overflow))
            .flatten();
        let outcome = match overflow {
            Some((input_tokens, context_length)) => {
                let models = st.ctx.backends.models(meta.backend).await;
                Outcome::Rejected {
                    input_tokens,
                    context_length: context_length.or_else(|| {
                        loaded_context_length(&models, meta.model_requested.as_deref())
                    }),
                }
            }
            None => Outcome::Failed {
                status: status.as_u16(),
                source: FailureSource::Upstream,
            },
        };
        let stored_response = meta.flags.capture_bodies.then(|| StoredBody {
            request_id: meta.id,
            direction: Direction::Response,
            content_type: content_type.clone(),
            original_bytes: error_body.len() as u64,
            stored_bytes: kept.len() as u64,
            truncated: false,
            redacted: error_scan.redacted.is_some(),
            is_text: std::str::from_utf8(kept).is_ok(),
            text: String::from_utf8_lossy(kept).into_owned(),
        });
        let response = build_response(&meta, status, &resp_headers, Body::from(error_body));
        finish_failed(
            &st,
            meta,
            Failure {
                status: Some(status.as_u16()),
                outcome,
                error_summary: summary,
            },
            stored_request,
            stored_response,
            findings,
        )
        .await;
        return response;
    }

    // The head of an answer has come: from here the driver's task ends the request, client or no client.
    let (stored_request, findings) = waiting.answered();
    // Higgsfield has accepted a generation: what it costs is asked once the record is written. The
    // probe is made here, where the client's own headers and the scanned body still are.
    let cost_probe = (meta.api_format == ApiFormat::HiggsfieldGenerate)
        .then(|| higgsfield::CostProbe::for_submission(&meta, &parts.headers, &body))
        .flatten();
    let parser = parsers::select(meta.api_format, content_type.as_deref(), fields.streamed);
    let body = match parser {
        Some(parser) => {
            let capture_bodies = meta.flags.capture_bodies;
            let finisher = Finisher {
                cost_probe,
                st: st.clone(),
                meta: meta.clone(),
                status: status.as_u16(),
                response_headers: http::redact_headers(&resp_headers),
                response_content_type: content_type,
                stored_request,
                request_findings: findings,
                parser,
                // A zero cap keeps nothing but still counts every byte for `response_bytes`.
                capture: BodyCapture::new(if capture_bodies {
                    policy.max_body_bytes
                } else {
                    0
                }),
                timeline: Timeline::new(meta.started),
                capture_bodies,
            };
            // Higgsfield names a request's status and cancel URLs on its own origin. Its answer is read
            // whole (a few hundred bytes) and the two URLs are moved to the address the client used
            // before it goes on, so the parser and the capture see what the client receives. The reading
            // is the stream's own first step, so it happens in the driver's task and not in this
            // handler: a client that hangs up drops the handler, and an accepted generation whose
            // receipt was being read here would have left no record.
            match higgsfield::rewrite_target(&meta, &resp_headers) {
                Some(client_base) => {
                    let (upstream_base, client_base) =
                        (meta.upstream.clone(), client_base.to_string());
                    let answer = stream::once(async move {
                        match higgsfield::read_answer(upstream).await {
                            Ok(whole) => {
                                let moved = higgsfield::rewrite_job_urls(
                                    &whole,
                                    &upstream_base,
                                    &client_base,
                                );
                                higgsfield::one_chunk(moved.map(Bytes::from).unwrap_or(whole))
                            }
                            Err(as_sent) => as_sent,
                        }
                    })
                    .flatten();
                    drive(answer, finisher)
                }
                None => drive(upstream.bytes_stream(), finisher),
            }
        }
        None => Body::from_stream(
            upstream
                .bytes_stream()
                .map(|chunk| chunk.map_err(|e| e.to_string()))
                .map(|r| r.map_err(axum::Error::new)),
        ),
    };
    build_response(&meta, status, &resp_headers, body)
}

/// The response scan of an error answer: its text as it came, and the copy to keep when something was
/// found in it. An empty answer has nothing to scan.
fn scan_error_answer(st: &ProxyState, meta: &RequestMeta, body: &[u8]) -> ScanOutcome {
    if body.is_empty() {
        return ScanOutcome::clean();
    }
    let ctx = ScanContext {
        request_id: meta.id,
        backend: meta.backend,
        api_format: meta.api_format,
        model: meta.model_requested.clone(),
        is_cloud: meta.is_cloud,
        direction: Direction::Response,
    };
    st.ctx
        .scanner()
        .scan_response(&ctx, &String::from_utf8_lossy(body), body)
}

/// Reads at most `cap` bytes of a body and drops the rest.
async fn collect_capped<S>(mut stream: S, cap: usize) -> Vec<u8>
where
    S: Stream<Item = reqwest::Result<Bytes>> + Unpin,
{
    let mut out = Vec::new();
    while let Some(Ok(chunk)) = stream.next().await {
        if out.len() + chunk.len() > cap {
            out.extend_from_slice(&chunk[..cap - out.len()]);
            break;
        }
        out.extend_from_slice(&chunk);
    }
    out
}

/// What the driver task needs to finish a 2xx inference response.
struct Finisher {
    st: ProxyState,
    meta: RequestMeta,
    status: u16,
    response_headers: Vec<(String, String)>,
    response_content_type: Option<String>,
    stored_request: Option<(Vec<u8>, bool)>,
    request_findings: Vec<Finding>,
    parser: Box<dyn StreamParser>,
    capture: BodyCapture,
    timeline: Timeline,
    capture_bodies: bool,
    /// The question to put to Higgsfield once this submission is recorded: what it costs.
    cost_probe: Option<higgsfield::CostProbe>,
}

enum StreamEnd {
    UpstreamDone,
    UpstreamError(String),
    ClientGone,
}

/// Owns the upstream stream, tees every chunk into the parser, the capture and the timeline, and forwards
/// it to the client through a bounded channel so a slow client backpressures upstream reads.
fn drive<S>(stream: S, mut finisher: Finisher) -> Body
where
    S: Stream<Item = reqwest::Result<Bytes>> + Send + 'static,
{
    let (client_tx, client_rx) = mpsc::channel::<Bytes>(CLIENT_CHANNEL);
    tokio::spawn(async move {
        let mut stream = std::pin::pin!(stream);
        let mut first_byte: Option<Instant> = None;
        let end = loop {
            tokio::select! {
                _ = client_tx.closed() => break StreamEnd::ClientGone,
                chunk = stream.next() => match chunk {
                    Some(Ok(bytes)) => {
                        let now = Instant::now();
                        if first_byte.is_none() && !bytes.is_empty() {
                            first_byte = Some(now);
                            let ttft_ms = now.saturating_duration_since(finisher.meta.started).as_secs_f64() * 1000.0;
                            publish(&finisher.st.ctx.events, GatewayEvent::RequestFirstByte { id: finisher.meta.id, ttft_ms });
                        }
                        finisher.push(&bytes, now);
                        if client_tx.send(bytes).await.is_err() {
                            break StreamEnd::ClientGone;
                        }
                    }
                    Some(Err(err)) => break StreamEnd::UpstreamError(err.without_url().to_string()),
                    None => break StreamEnd::UpstreamDone,
                },
            }
        };
        // The client hung up. If only the usage trailer is outstanding, drain a little longer so the record
        // keeps real token counts. A mid-generation abort skips this on purpose: dropping the upstream
        // stream is what propagates cancellation to the backend.
        if matches!(end, StreamEnd::ClientGone) && finisher.parser.awaiting_trailer() {
            let drained = tokio::time::timeout(USAGE_TRAILER_GRACE, async {
                while finisher.parser.awaiting_trailer() {
                    match stream.next().await {
                        Some(Ok(bytes)) => finisher.push(&bytes, Instant::now()),
                        Some(Err(_)) | None => break,
                    }
                }
            })
            .await;
            debug!(request = %finisher.meta.id, drained = drained.is_ok() && !finisher.parser.awaiting_trailer(), "client left before the usage frame; drained upstream");
        }
        // `client_tx` lives until this block ends, so the client's body does not end before the record
        // is handed to the store. A request that follows this answer (a status read about the job a
        // Higgsfield submission was given) therefore finds the row its update is meant for: the store
        // applies its commands in the order they were sent.
        finisher.finish(end, first_byte).await;
        drop(client_tx);
    });
    Body::from_stream(
        tokio_stream::wrappers::ReceiverStream::new(client_rx).map(Ok::<Bytes, Infallible>),
    )
}

impl Finisher {
    fn push(&mut self, bytes: &Bytes, at: Instant) {
        self.parser.push(bytes);
        // Incremental response scanning arrives with the DLP engine; the deltas are drained so they do not pile up.
        let _ = self.parser.take_text_deltas();
        self.capture.push(bytes);
        self.timeline.push(at, bytes.len());
    }

    async fn finish(self, end: StreamEnd, first_byte: Option<Instant>) {
        let Finisher {
            st,
            meta,
            status,
            response_headers,
            response_content_type,
            stored_request,
            request_findings,
            parser,
            capture,
            timeline,
            capture_bodies,
            cost_probe,
        } = self;
        let ended = Instant::now();
        let wall = WallClock {
            started: meta.started,
            first_byte,
            ended,
        };
        let parsed = parser.finalize(&wall);
        let (raw, response_bytes, truncated) = capture.into_bytes();
        let parsed = parsed.unwrap_or_default();
        let unfinished = parsed.stop_reason.as_deref().is_none_or(|s| s == "unknown");
        let models = st.ctx.backends.models(meta.backend).await;
        let outcome = match (&parsed.in_stream_error, &end) {
            (Some(message), _) => match (meta.backend, rejection::parse_overflow(message)) {
                (Backend::LmStudio, Some((input_tokens, context_length))) => Outcome::Rejected {
                    input_tokens,
                    context_length: context_length.or_else(|| {
                        loaded_context_length(
                            &models,
                            parsed.model.as_deref().or(meta.model_requested.as_deref()),
                        )
                    }),
                },
                _ => Outcome::Failed {
                    status,
                    source: FailureSource::Upstream,
                },
            },
            (None, StreamEnd::ClientGone) if unfinished => Outcome::ClientAborted,
            (None, StreamEnd::UpstreamError(_)) if unfinished => Outcome::Failed {
                status,
                source: FailureSource::Upstream,
            },
            _ => Outcome::Completed,
        };
        let error_summary = parsed.in_stream_error.clone().or_else(|| match &end {
            StreamEnd::UpstreamError(err) => {
                Some(rejection::truncate(err, rejection::ERROR_MESSAGE_MAX).to_string())
            }
            _ => None,
        });
        let kind = if parsed.is_load_or_unload {
            RequestKind::Load
        } else {
            RequestKind::Http
        };

        // Response-side scan on the reassembled text; the raw copy is what gets stored (redacted). An
        // answer of Higgsfield's API is not a model's reply and is stored as it came.
        let scan_ctx = ScanContext {
            request_id: meta.id,
            backend: meta.backend,
            api_format: meta.api_format,
            model: parsed
                .model
                .clone()
                .or_else(|| meta.model_requested.clone()),
            is_cloud: meta.is_cloud,
            direction: Direction::Response,
        };
        let response_scan =
            if parsed.text.is_empty() || !higgsfield::answers_are_scanned(meta.backend) {
                ScanOutcome::clean()
            } else {
                st.ctx
                    .scanner()
                    .scan_response(&scan_ctx, &parsed.text, &raw)
            };
        let mut findings = request_findings;
        findings.extend(response_scan.findings.clone());

        let model_resolved = gateway_backends::ollama::resolve_model_id(
            &models,
            parsed.model.as_deref().or(meta.model_requested.as_deref()),
        )
        .map(str::to_string)
        .or_else(|| parsed.model.clone())
        .or_else(|| meta.model_requested.clone());
        let counted = match (parsed.prompt_tokens, parsed.gen_tokens) {
            (Some(prompt), Some(generated)) if outcome.is_completed() => Some((prompt, generated)),
            _ => None,
        };
        // Local traffic gets the hypothetical frontier columns, flat even where the local server says what
        // it had cached; a cloud provider's request cost real money at that provider's own list price, its
        // cached tokens at the cache's rates, when its model is in the table.
        let (hypothetical_cost, actual_cost_usd) = if meta.backend.is_cloud_provider() {
            let actual = counted.and_then(|(prompt, generated)| {
                let model = model_resolved
                    .as_deref()
                    .or(meta.model_requested.as_deref())?;
                let (_, price) = st.ctx.pricing().price_for_model(model)?;
                Some(gateway_core::pricing::actual_cost(
                    prompt,
                    generated,
                    parsed.cache,
                    &price,
                ))
            });
            (Default::default(), actual)
        } else {
            (
                counted
                    .map(|(prompt, generated)| st.ctx.pricing().totals(prompt, generated))
                    .unwrap_or_default(),
                None,
            )
        };
        let total_ms =
            if outcome.is_completed() && !parsed.timings_estimated && parsed.total_ms > 0.0 {
                parsed.total_ms
            } else {
                wall.total_ms()
            };

        let mut bodies = Vec::new();
        if let Some((stored, redacted)) = stored_request {
            bodies.push(stored_body(
                &st,
                &meta,
                Direction::Request,
                meta.request_content_type.clone(),
                meta.request_bytes,
                stored,
                redacted,
            ));
        }
        if capture_bodies && !raw.is_empty() {
            let (bytes, redacted) = match response_scan.redacted {
                Some(redacted) => (redacted, true),
                None => (raw, false),
            };
            let mut body = stored_body(
                &st,
                &meta,
                Direction::Response,
                response_content_type,
                response_bytes,
                bytes,
                redacted,
            );
            body.truncated |= truncated;
            bodies.push(body);
        }

        let record = RequestRecord {
            model_resolved,
            first_byte_at: first_byte.map(|t| {
                meta.started_at
                    + chrono::Duration::from_std(t.saturating_duration_since(meta.started))
                        .unwrap_or_default()
            }),
            status: Some(status),
            outcome,
            error_summary,
            prompt_tokens: parsed.prompt_tokens,
            cache: parsed.cache,
            gen_tokens: parsed.gen_tokens,
            tokens_estimated: parsed.tokens_estimated,
            ttft_ms: parsed.ttft_ms,
            total_ms,
            tokens_per_sec: parsed.tokens_per_sec,
            timings_estimated: parsed.timings_estimated,
            stop_reason: parsed.stop_reason,
            response_bytes,
            response_headers,
            chunk_timeline: timeline.into_entries(),
            finding_count: findings.len() as u32,
            max_severity: findings.iter().map(|f| f.severity).max(),
            hypothetical_cost,
            actual_cost_usd,
            // A receipt for a job (Higgsfield): the result arrives on a later request.
            job_id: parsed.job_id,
            job_pending: parsed.job_pending,
            ..base_record(&st, &meta, kind)
        };
        // The price is asked only of a submission that named a job, and not of one that has already
        // ended without a result; and only after the record is with the store, so the cost finds its row.
        let priced = cost_probe.filter(|_| {
            record.job_id.is_some() && higgsfield::is_priced(record.stop_reason.as_deref())
        });
        let id = record.id;
        complete(&st, record, bodies, findings).await;
        if let Some(probe) = priced {
            tokio::spawn(higgsfield::estimate(st, id, probe));
        }
    }
}

/// A record carrying the request's metadata and neutral defaults; each finisher overrides what it knows.
fn base_record(st: &ProxyState, meta: &RequestMeta, kind: RequestKind) -> RequestRecord {
    RequestRecord {
        id: meta.id,
        session_id: st.ctx.session_id,
        backend: meta.backend,
        listener: meta.listener.clone(),
        kind,
        client_ip: meta.client_ip.clone(),
        user_agent: meta.user_agent.clone(),
        client_request_id: meta.client_request_id.clone(),
        method: meta.method.clone(),
        path: meta.path.clone(),
        query: meta.stored_query.clone(),
        api_format: meta.api_format,
        streamed: meta.streamed,
        model_requested: meta.model_requested.clone(),
        model_resolved: meta.model_requested.clone(),
        is_cloud: meta.is_cloud,
        started_at: meta.started_at,
        first_byte_at: None,
        ended_at: Utc::now(),
        status: None,
        outcome: Outcome::Completed,
        error_summary: None,
        prompt_tokens: None,
        cache: Default::default(),
        gen_tokens: None,
        tokens_estimated: false,
        ttft_ms: None,
        total_ms: meta.started.elapsed().as_secs_f64() * 1000.0,
        tokens_per_sec: None,
        timings_estimated: true,
        stop_reason: None,
        request_bytes: meta.request_bytes,
        response_bytes: 0,
        request_headers: meta.request_headers.clone(),
        response_headers: Vec::new(),
        chunk_timeline: Vec::new(),
        finding_count: 0,
        max_severity: None,
        hypothetical_cost: Default::default(),
        actual_cost_usd: None,
        routed_by: Some(meta.routed_by.as_str().to_string()),
        job_id: meta.job_id.clone(),
        job_pending: false,
    }
}

pub(crate) fn stored_body(
    st: &ProxyState,
    meta: &RequestMeta,
    direction: Direction,
    content_type: Option<String>,
    original_bytes: u64,
    bytes: Vec<u8>,
    redacted: bool,
) -> StoredBody {
    let cap = st.ctx.capture().max_body_bytes;
    let truncated = bytes.len() > cap;
    let kept = if truncated { &bytes[..cap] } else { &bytes[..] };
    let is_text = std::str::from_utf8(kept).is_ok();
    StoredBody {
        request_id: meta.id,
        direction,
        content_type,
        original_bytes,
        stored_bytes: kept.len() as u64,
        truncated,
        redacted,
        is_text,
        text: String::from_utf8_lossy(kept).into_owned(),
    }
}

/// Persists the record, publishes it, and drops the in-flight entry.
async fn complete(
    st: &ProxyState,
    record: RequestRecord,
    bodies: Vec<StoredBody>,
    findings: Vec<Finding>,
) {
    st.ctx.inflight_remove(record.id);
    debug!(
        request = %record.id,
        backend = %record.backend,
        format = %record.api_format,
        outcome = record.outcome.as_str(),
        model = record.model_resolved.as_deref().unwrap_or("?"),
        prompt = ?record.prompt_tokens,
        generated = ?record.gen_tokens,
        tps = ?record.tokens_per_sec,
        "request recorded"
    );
    if let Some(store) = &st.ctx.store
        && let Err(err) = store
            .persist_request(record.clone(), bodies, findings.clone())
            .await
    {
        warn!(request = %record.id, error = %format!("{err:#}"), "could not persist request");
    }
    for finding in findings {
        publish(&st.ctx.events, GatewayEvent::Finding { finding });
    }
    publish(
        &st.ctx.events,
        GatewayEvent::RequestCompleted {
            record: Box::new(record),
        },
    );
}

/// The context the backend has loaded for the model a request named, for a rejection whose message
/// carries no number: LM Studio 0.4.25 only says the prompt is longer than the context.
fn loaded_context_length(models: &[ModelInfo], model: Option<&str>) -> Option<u64> {
    let id = gateway_backends::ollama::resolve_model_id(models, model)?;
    models
        .iter()
        .find(|m| m.id == id)
        .and_then(|m| m.loaded_context_length)
}

/// How a request ended without a parsed response, and what the client received.
struct Failure {
    /// The status the client received; none when it left before there was one.
    status: Option<u16>,
    outcome: Outcome,
    error_summary: Option<String>,
}

/// Records a request that ended without a parsed response: a gateway failure, a block, or an upstream
/// error.
async fn finish_failed(
    st: &ProxyState,
    meta: RequestMeta,
    failure: Failure,
    stored_request: Option<(Vec<u8>, bool)>,
    stored_response: Option<StoredBody>,
    findings: Vec<Finding>,
) {
    let Failure {
        status,
        outcome,
        error_summary,
    } = failure;
    let mut bodies = Vec::new();
    if let Some((stored, redacted)) = stored_request {
        bodies.push(stored_body(
            st,
            &meta,
            Direction::Request,
            meta.request_content_type.clone(),
            meta.request_bytes,
            stored,
            redacted,
        ));
    }
    let response_bytes = stored_response
        .as_ref()
        .map(|b| b.original_bytes)
        .unwrap_or(0);
    bodies.extend(stored_response);
    let record = RequestRecord {
        status,
        outcome,
        error_summary,
        response_bytes,
        finding_count: findings.len() as u32,
        max_severity: findings.iter().map(|f| f.severity).max(),
        ..base_record(st, &meta, RequestKind::Http)
    };
    complete(st, record, bodies, findings).await;
}

/// Records a passthrough or tunnel exchange: metadata only.
pub async fn finish_simple(
    st: &ProxyState,
    meta: RequestMeta,
    kind: RequestKind,
    status: Option<u16>,
    outcome: Outcome,
    error_summary: Option<String>,
    response_bytes: u64,
) {
    let record = RequestRecord {
        api_format: ApiFormat::Passthrough,
        streamed: false,
        model_requested: None,
        model_resolved: None,
        status,
        outcome,
        error_summary,
        response_bytes,
        ..base_record(st, &meta, kind)
    };
    complete(st, record, Vec::new(), Vec::new()).await;
}

async fn fail_gateway(
    st: &ProxyState,
    meta: RequestMeta,
    err: ProxyError,
    stored_request: Option<(Vec<u8>, bool)>,
    findings: Vec<Finding>,
) -> Response {
    let response = gateway_error_response(&meta, &err);
    finish_failed(
        st,
        meta,
        Failure {
            status: Some(err.status().as_u16()),
            outcome: Outcome::Failed {
                status: err.status().as_u16(),
                source: FailureSource::Gateway,
            },
            error_summary: Some(err.to_string()),
        },
        stored_request,
        None,
        findings,
    )
    .await;
    response
}

/// The API family an error answer takes: the request's own, or the provider's native shape for a request to
/// a cloud provider outside the inference formats (its client speaks that provider's dialect).
fn error_format(meta: &RequestMeta) -> ApiFormat {
    match meta.api_format {
        ApiFormat::Passthrough | ApiFormat::CloudPassthrough
            if meta.backend.is_cloud_provider() =>
        {
            match meta.backend {
                Backend::Anthropic => ApiFormat::AnthropicMessages,
                Backend::Gemini => ApiFormat::GeminiGenerate,
                Backend::Higgsfield => ApiFormat::HiggsfieldGenerate,
                _ => ApiFormat::OpenAiChat,
            }
        }
        other => other,
    }
}

/// The gateway's own error, shaped for the request's API family.
pub fn gateway_error_response(meta: &RequestMeta, err: &ProxyError) -> Response {
    let status = err.status();
    let (content_type, body) =
        http::error_body(error_format(meta), status, &err.to_string(), err.code());
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header("x-request-id", meta.id.to_string());
    if matches!(err, ProxyError::Blocked { .. }) {
        builder = builder.header("x-gateway-blocked", "dlp");
    }
    builder
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

/// The client's response: the upstream status and headers minus hop-by-hop ones and `content-length`
/// (everything streams as chunked), plus the request id. An upstream `x-request-id` (Anthropic's
/// OpenAI-compatible endpoint sends one) is left out of the client's copy so the header names the gateway
/// record alone; it stays in the record's stored response headers.
pub fn build_response(
    meta: &RequestMeta,
    status: StatusCode,
    upstream_headers: &HeaderMap,
    body: Body,
) -> Response {
    let mut builder = Response::builder().status(status);
    let tokens = http::connection_tokens(upstream_headers);
    for (name, value) in upstream_headers {
        let lower = name.as_str().to_ascii_lowercase();
        if http::is_hop_by_hop(&lower)
            || lower == "content-length"
            || lower == "x-request-id"
            || tokens.contains(&lower)
        {
            continue;
        }
        builder = builder.header(name.clone(), value.clone());
    }
    builder = builder.header("x-request-id", meta.id.to_string());
    builder.body(body).unwrap_or_else(|_| {
        Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from(ProxyError::ResponseBuild.to_string()))
            .unwrap_or_else(|_| Response::new(Body::empty()))
    })
}

fn request_id_value(id: Uuid) -> HeaderValue {
    HeaderValue::from_str(&id.to_string()).expect("a uuid is a valid header value")
}

#[allow(
    dead_code,
    reason = "kept for the tests module that ports the monitor's method mapping"
)]
fn reqwest_method(m: &Method) -> Result<reqwest::Method, ProxyError> {
    reqwest::Method::from_bytes(m.as_str().as_bytes()).map_err(|_| ProxyError::UnsupportedMethod)
}
