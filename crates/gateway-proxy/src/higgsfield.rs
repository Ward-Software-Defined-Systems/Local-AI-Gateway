//! What is Higgsfield's own. Its API (`https://docs.higgsfield.ai/docs/`) is not a language model API:
//!
//! - a generation is submitted to the model's own endpoint, `POST /{endpoint id}`, so the model is the
//!   path (`xai/grok-imagine-image-2.0`, `higgsfield-ai/soul/v2/standard`) and the body carries no `model`;
//! - the answer comes at once and is a receipt, `{"status": "queued", "request_id", "status_url",
//!   "cancel_url"}`; the result is read later from `GET /requests/{id}/status`;
//! - an error is `{"detail": …}`, where the detail is a string, a list of validation items or an object
//!   with a `code` and a `message`.
//!
//! The pipeline asks this module what a path is and what an answer says; the scan, the capture and the
//! forwarding of a Higgsfield request with the client's own key are the pipeline's ordinary work. Three
//! things here are unlike the rest of the gateway, each because the result of a request is not in its
//! answer:
//!
//! - A later request changes an earlier record. A status read or a cancel says how the job a submission
//!   was given is going, and the submission's row follows it to its end (`job_exchange`, through the
//!   store's `update_job`). Nothing is kept in memory between the two: the row is found by its job id.
//! - An answer is changed on its way to the client. The receipt names its `status_url` and `cancel_url` on
//!   the API's own origin, and a client that follows them (the Python SDK does) would ask Higgsfield
//!   directly from then on, so the gateway would never see the result. `rewrite_job_urls` moves those two
//!   URLs to the address the client used and touches nothing else.
//! - The gateway makes a request no client made. No answer carries a cost and there is no price list, so
//!   what an accepted generation costs is asked of the API's own estimate endpoint (`CostProbe`).
//!
//! The last two are switches of the backend (`rewrite_job_urls`, `estimate_cost`).
//!
//! And one thing the pipeline does to every other backend's answers it does not do to this one's: scan
//! them for secrets (`answers_are_scanned`).

use std::pin::Pin;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, header};
use axum::response::Response;
use bytes::{Bytes, BytesMut};
use chrono::Utc;
use futures_util::{Stream, StreamExt, stream};
use gateway_core::events::{GatewayEvent, RecordChange, publish};
use gateway_core::store::JobUpdate;
use gateway_core::types::{Backend, Direction, FailureSource, Outcome, RequestKind};
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::Value;
use serde_json::value::RawValue;
use tracing::warn;
use uuid::Uuid;

use crate::error::ProxyError;
use crate::http::{self, MAX_MODEL_NAME};
use crate::listener::ProxyState;
use crate::pipeline::{
    RequestMeta, announce, build_response, finish_simple, gateway_error_response, relay_recorded,
    stored_body,
};
use crate::rejection;

/// An answer of the API is a few hundred bytes. One longer than this is not read: it goes to the client
/// as it came.
pub const ANSWER_CAP: usize = 256 * 1024;

/// An upstream body as the pipeline's driver takes it.
pub type ByteStream = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>;

/// The first path segments that are the API itself rather than a model's endpoint: a request's status,
/// cancel and deletion (`requests`), upload slots (`files`), cost estimates (`estimate`), usage (`models`)
/// and the older job-set API with the agent calls (`v1`).
const RESERVED: &[&str] = &["requests", "files", "estimate", "models", "v1"];

/// The longest status word kept from an answer.
const STATUS_MAX: usize = 32;

/// The longest request id kept: the API's are UUIDs, 36 bytes.
const JOB_ID_MAX: usize = 128;

/// The statuses that end a request: nothing changes after one of these.
const TERMINAL: &[&str] = &["completed", "failed", "nsfw", "canceled"];

/// Whether `status` ends a request. `queued`, `in_progress` and any word the API adds later do not.
pub fn is_terminal(status: &str) -> bool {
    TERMINAL.contains(&status)
}

/// The endpoint id a submission's path names: `/xai/grok-imagine-image-2.0` is
/// `xai/grok-imagine-image-2.0`. An endpoint has at least two segments (a vendor or a family, then the
/// model), none of them empty, and does not begin with one of the API's own names. The API publishes no
/// list of its endpoints to check against, so the shape is all there is: a path of this shape that turns
/// out not to be a generation is recorded as one whose answer named no job.
///
/// An id holds nothing a URL parser would resolve instead of keeping (a dot segment in any spelling, a
/// backslash). The pipeline reads a path resolved already (`http::sent_path`), so none arrives that way;
/// the id is also put into another URL, the estimate's, and one that resolved there would name another
/// address than this endpoint's.
pub fn endpoint_id(path: &str) -> Option<&str> {
    let id = path.trim_matches('/');
    if id.len() > MAX_MODEL_NAME || id.chars().any(char::is_control) {
        return None;
    }
    if id.contains('\\') || id.split('/').any(is_dot_segment) {
        return None;
    }
    let mut segments = id.split('/');
    let first = segments.next().filter(|s| !s.is_empty())?;
    if RESERVED.iter().any(|name| name.eq_ignore_ascii_case(first)) {
        return None;
    }
    let mut rest = 0;
    for segment in segments {
        if segment.is_empty() {
            return None;
        }
        rest += 1;
    }
    (rest >= 1).then_some(id)
}

/// A path segment that a URL parser resolves instead of keeping: `.`, `..`, and the spellings of either
/// with a percent-encoded dot (`%2e`, `.%2E`, `%2e%2e`).
fn is_dot_segment(segment: &str) -> bool {
    let plain = segment.replace("%2e", ".").replace("%2E", ".");
    plain == "." || plain == ".."
}

/// What an answer of the API says about a request: the submission's receipt and a status read share the
/// shape.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JobAnswer {
    /// `queued`, `in_progress`, `completed`, `failed`, `nsfw`, `canceled`, or a word the API adds later.
    pub status: Option<String>,
    /// The request's id, which its status and cancel paths carry.
    pub request_id: Option<String>,
    /// The API's reason for a request that failed, cut to a line.
    pub error: Option<String>,
}

impl JobAnswer {
    /// Reads a JSON object; `None` for anything else.
    pub fn read(body: &[u8]) -> Option<JobAnswer> {
        let value: Value = serde_json::from_slice(body).ok()?;
        let object = value.as_object()?;
        Some(JobAnswer {
            status: object
                .get("status")
                .and_then(Value::as_str)
                .and_then(|s| word(s, STATUS_MAX)),
            request_id: object
                .get("request_id")
                .and_then(Value::as_str)
                .and_then(job_id),
            error: object
                .get("error")
                .and_then(Value::as_str)
                .and_then(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))
                .map(|line| rejection::truncate(line, rejection::ERROR_MESSAGE_MAX).to_string()),
        })
    }

    /// The answer names a request that has not ended: its result is still to come, on a status read.
    pub fn is_pending(&self) -> bool {
        self.request_id.is_some() && !self.status.as_deref().is_some_and(is_terminal)
    }
}

/// A request id as it is kept and matched against a status path: one plain word.
pub fn job_id(id: &str) -> Option<String> {
    word(id, JOB_ID_MAX)
}

/// A call about one request of the API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobCall {
    /// `GET /requests/{id}/status`: how the request is going, and its result once it has one.
    Status(String),
    /// `POST /requests/{id}/cancel`: answered 202 when the request is canceled, 400 once it has started.
    Cancel(String),
}

impl JobCall {
    pub fn job_id(&self) -> &str {
        match self {
            JobCall::Status(id) | JobCall::Cancel(id) => id,
        }
    }
}

/// The call a method and a path make, when it is one about a request.
pub fn job_call(method: &Method, path: &str) -> Option<JobCall> {
    let mut segments = path.trim_matches('/').split('/');
    if segments.next()? != "requests" {
        return None;
    }
    let id = job_id(segments.next()?)?;
    let what = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    match what {
        "status" if method == Method::GET => Some(JobCall::Status(id)),
        "cancel" if method == Method::POST => Some(JobCall::Cancel(id)),
        _ => None,
    }
}

/// A status read or a cancel: forwarded with the client's own headers, answered with Higgsfield's answer
/// (its job URLs moved, as on the receipt), and recorded as the passthrough row such calls always were.
/// What is new is that the answer is read: it says how a job that an earlier request submitted is going,
/// and the row of that request follows it (`JobUpdate`).
///
/// Nothing is kept between a submission and its status reads but the row itself. A status about a job
/// this gateway did not see submitted, or one that has ended already, changes no row.
///
/// The exchange runs in a task of its own. A client that hangs up drops the handler it was being served
/// by, and an exchange cut off there would leave its in-flight entry behind, its answer unread and the
/// job's row untold. The task goes to its end whoever is still listening: a cancel the client did not
/// wait for is still a cancel.
pub async fn job_exchange(
    st: ProxyState,
    mut meta: RequestMeta,
    req: Request,
    call: JobCall,
) -> Response {
    meta.job_id = Some(call.job_id().to_string());
    let (parts, _body) = req.into_parts();
    let unreached = gateway_error_response(&meta, &ProxyError::UpstreamUnreachable);
    tokio::spawn(exchange(st, meta, parts, call))
        .await
        .unwrap_or(unreached)
}

async fn exchange(st: ProxyState, meta: RequestMeta, parts: Parts, call: JobCall) -> Response {
    st.ctx.inflight_insert(meta.inflight(RequestKind::Http));
    announce(&st, &meta);
    let url = meta.upstream_url();
    let mut headers = http::forwardable(&parts.headers, true);
    // The answer is read, and the gateway decompresses nothing.
    headers.remove(header::ACCEPT_ENCODING);
    if let Ok(id) = HeaderValue::from_str(&meta.id.to_string()) {
        headers.insert("x-request-id", id);
    }
    let upstream = match st
        .ctx
        .client_for(meta.backend)
        .request(parts.method.clone(), &url)
        .headers(headers)
        .send()
        .await
    {
        Ok(upstream) => upstream,
        Err(err) => {
            warn!(request = %meta.id, url = %http::redact_url(&url), error = %err.without_url(), "upstream request failed");
            let err = ProxyError::UpstreamUnreachable;
            let response = gateway_error_response(&meta, &err);
            let outcome = Outcome::Failed {
                status: 502,
                source: FailureSource::Gateway,
            };
            record_exchange(&st, meta, 502, outcome, Some(err.to_string()), 0);
            return response;
        }
    };
    let status = upstream.status();
    let resp_headers = upstream.headers().clone();
    if is_encoded(&resp_headers) {
        let unread = Box::pin(upstream.bytes_stream());
        return relay_recorded(&st, &meta, status, &resp_headers, unread);
    }
    let whole = match read_answer(upstream).await {
        Ok(whole) => whole,
        Err(as_sent) => return relay_recorded(&st, &meta, status, &resp_headers, as_sent),
    };
    let body = rewrite_target(&meta, &resp_headers)
        .and_then(|client_base| rewrite_job_urls(&whole, &meta.upstream, client_base))
        .map(Bytes::from)
        .unwrap_or(whole);
    if status.is_success()
        && let Some(update) = job_update(&st, &meta, &call, &resp_headers, &body)
    {
        follow(&st, update);
    }
    let (outcome, summary) = if status.is_client_error() || status.is_server_error() {
        let outcome = Outcome::Failed {
            status: status.as_u16(),
            source: FailureSource::Upstream,
        };
        (outcome, rejection::error_summary(&body))
    } else {
        (Outcome::Completed, None)
    };
    let response = build_response(&meta, status, &resp_headers, Body::from(body.clone()));
    record_exchange(
        &st,
        meta,
        status.as_u16(),
        outcome,
        summary,
        body.len() as u64,
    );
    response
}

/// What a 2xx answer to `call` says about its job, for the row that submitted it. A cancel that was
/// accepted is the job's end. A status read gives the status it names; `queued` is what the receipt said
/// already, so it is nothing new.
fn job_update(
    st: &ProxyState,
    meta: &RequestMeta,
    call: &JobCall,
    response_headers: &HeaderMap,
    body: &Bytes,
) -> Option<JobUpdate> {
    let seen_at = Utc::now();
    match call {
        JobCall::Cancel(id) => Some(JobUpdate {
            backend: meta.backend,
            job_id: id.clone(),
            status: "canceled".to_string(),
            terminal: true,
            charged: false,
            error: None,
            seen_at,
            body: None,
        }),
        JobCall::Status(id) => {
            let answer = JobAnswer::read(body)?;
            let status = answer.status.filter(|status| status != "queued")?;
            let terminal = is_terminal(&status);
            // The final answer takes the receipt's place in the inspector, as the client received it.
            let stored = (terminal && meta.flags.capture_bodies).then(|| {
                let content_type = response_headers
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                stored_body(
                    st,
                    meta,
                    Direction::Response,
                    content_type,
                    body.len() as u64,
                    body.to_vec(),
                    false,
                )
            });
            Some(JobUpdate {
                backend: meta.backend,
                job_id: id.clone(),
                // Higgsfield charges a request that completes, and no other.
                charged: status == "completed",
                error: answer.error.filter(|_| status == "failed"),
                status,
                terminal,
                seen_at,
                body: stored,
            })
        }
    }
}

/// Makes one change to a written row and tells what came of it, as a single turn: `change` is the command
/// to the store, `tell` gets its reply.
///
/// A row can have two changes under way at once, each from a task of its own: the job's end from a
/// status read and the cost from the estimate. The store applies them in the order they were sent, but
/// each task tells the dashboard of the row as its own change left it, when that task next runs, and a
/// dashboard keeps the last snapshot it is told. Told in the other order, the older one would stand
/// until the page is reloaded. Under `turns` a change is not sent before the one ahead of it has been
/// told, so the order of the telling is the order of the store.
async fn in_turn<T>(
    turns: &tokio::sync::Mutex<()>,
    change: impl Future<Output = T>,
    tell: impl FnOnce(T),
) {
    let _turn = turns.lock().await;
    tell(change.await);
}

/// Applies `update` to the row of the request that submitted the job and tells the dashboard of each row
/// it changed. In a task of its own: the reply comes after the store's commit, and the client's answer
/// does not wait for it.
fn follow(st: &ProxyState, update: JobUpdate) {
    let Some(store) = st.ctx.store.clone() else {
        return;
    };
    let ctx = st.ctx.clone();
    tokio::spawn(async move {
        let change = if update.terminal {
            RecordChange::JobFinished
        } else {
            RecordChange::JobStatus
        };
        in_turn(
            &ctx.row_updates,
            store.update_job(update),
            |updated| match updated {
                Ok(records) => {
                    for record in records {
                        let record = Box::new(record);
                        publish(&ctx.events, GatewayEvent::RequestUpdated { record, change });
                    }
                }
                Err(err) => warn!(error = %format!("{err:#}"), "could not update a job's record"),
            },
        )
        .await;
    });
}

/// How long Higgsfield has to say what a request costs.
const ESTIMATE_TIMEOUT: Duration = Duration::from_secs(10);

/// What the gateway asks Higgsfield once it has accepted a generation: what that request costs. The
/// API's answers carry no cost and it publishes no price list, but `POST /estimate/{endpoint id}` with a
/// generation's parameters answers `{"usd": "0.094"}`, the amount for the account the credential belongs
/// to.
///
/// This is the one request the gateway makes that no client made. It goes to the same upstream as the
/// submission it prices, with the same body (which the DLP scan has passed) and the client's own
/// credential, which is held for this call and dropped with it.
pub struct CostProbe {
    url: reqwest::Url,
    headers: HeaderMap,
    body: Bytes,
}

impl CostProbe {
    /// The estimate call for the submission `meta` describes, when the backend's `estimate_cost` is on
    /// and the request carries a credential to ask with.
    pub fn for_submission(
        meta: &RequestMeta,
        request_headers: &HeaderMap,
        body: &Bytes,
    ) -> Option<CostProbe> {
        if meta.backend != Backend::Higgsfield || !meta.flags.estimate_cost {
            return None;
        }
        let endpoint = endpoint_id(&meta.forward_path)?;
        let url = estimate_url(&meta.upstream, endpoint)?;
        let mut headers = HeaderMap::new();
        for name in [
            header::AUTHORIZATION,
            HeaderName::from_static("hf-api-key"),
            HeaderName::from_static("hf-secret"),
        ] {
            for value in request_headers.get_all(&name) {
                let mut value = value.clone();
                value.set_sensitive(true);
                headers.append(name.clone(), value);
            }
        }
        if headers.is_empty() {
            return None;
        }
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        Some(CostProbe {
            url,
            headers,
            body: body.clone(),
        })
    }
}

/// Where the estimate for `endpoint` is asked: `{upstream}/estimate/{endpoint}`, and only when that is the
/// address the HTTP client will read out of it. The same body sent to the model's own endpoint is a
/// generation, so a URL that resolved to anything but the estimate's path is not asked at all.
fn estimate_url(upstream: &str, endpoint: &str) -> Option<reqwest::Url> {
    let base = reqwest::Url::parse(upstream).ok()?;
    let url = reqwest::Url::parse(&format!("{upstream}/estimate/{endpoint}")).ok()?;
    let path = format!("{}/estimate/{endpoint}", base.path().trim_end_matches('/'));
    let same_origin = url.origin() == base.origin();
    (same_origin && url.path() == path && url.query().is_none() && url.fragment().is_none())
        .then_some(url)
}

/// Whether a submission whose answer said `status` is one to ask the price of: a request that has already
/// ended without a result is not charged, so there is nothing to estimate.
pub fn is_priced(status: Option<&str>) -> bool {
    !matches!(status, Some("failed" | "nsfw" | "canceled"))
}

/// Asks Higgsfield what the request `id` costs and gives the row that cost. Run in a task of its own
/// after the record has been handed to the store, so the client's answer never waits for it and the
/// update finds its row. Without a store there is no row to price. A probe that fails leaves the request
/// without a cost, as a model without a rate has none; nothing of the probe is logged but how it ended.
pub async fn estimate(st: ProxyState, id: Uuid, probe: CostProbe) {
    let Some(store) = st.ctx.store.clone() else {
        return;
    };
    let answer = st
        .ctx
        .client_for(Backend::Higgsfield)
        .post(probe.url)
        .headers(probe.headers)
        .body(probe.body)
        .timeout(ESTIMATE_TIMEOUT)
        .send()
        .await;
    let usd = match answer {
        Ok(answer) if answer.status().is_success() => match read_answer(answer).await {
            Ok(whole) => estimate_usd(&whole),
            Err(_) => None,
        },
        Ok(answer) => {
            warn!(request = %id, status = answer.status().as_u16(), "Higgsfield gave no estimate; the request has no cost");
            return;
        }
        Err(err) => {
            warn!(request = %id, error = %err.without_url(), "the estimate call failed; the request has no cost");
            return;
        }
    };
    let Some(usd) = usd else {
        warn!(request = %id, "Higgsfield's estimate could not be read; the request has no cost");
        return;
    };
    let cost = store.set_request_cost(id, usd);
    in_turn(&st.ctx.row_updates, cost, |priced| match priced {
        Ok(Some(record)) => publish(
            &st.ctx.events,
            GatewayEvent::RequestUpdated {
                record: Box::new(record),
                change: RecordChange::Cost,
            },
        ),
        // The row had a cost already: the job ended without being charged before the estimate came.
        Ok(None) => {}
        Err(err) => {
            warn!(request = %id, error = %format!("{err:#}"), "could not record a request's cost")
        }
    })
    .await;
}

/// The amount an estimate names. As captured it is `{"type": "estimate", "credits": "0.240", "usd": "0.015",
/// "discount": null}`: dollars as a decimal string, beside the credits they are reckoned from. A number is
/// taken too. Anything that is not a plain non-negative amount is no estimate.
fn estimate_usd(body: &[u8]) -> Option<f64> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let usd = match value.as_object()?.get("usd")? {
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        Value::Number(number) => number.as_f64()?,
        _ => return None,
    };
    (usd.is_finite() && (0.0..=1_000_000.0).contains(&usd)).then_some(usd)
}

/// Records the exchange as a passthrough row (metadata only), or just lets go of it when the backend's
/// passthrough rows are not recorded. In a task of its own, so the answer does not wait for the store.
fn record_exchange(
    st: &ProxyState,
    meta: RequestMeta,
    status: u16,
    outcome: Outcome,
    error_summary: Option<String>,
    response_bytes: u64,
) {
    if !meta.flags.record_passthrough {
        st.ctx.inflight_remove(meta.id);
        return;
    }
    let st = st.clone();
    tokio::spawn(async move {
        finish_simple(
            &st,
            meta,
            RequestKind::Http,
            Some(status),
            outcome,
            error_summary,
            response_bytes,
        )
        .await;
    });
}

/// The address to move an answer's job URLs to, when this answer is to be rewritten: a Higgsfield target
/// with the switch on, a client address that could be read from the request, and a body that can hold
/// the URLs (`is_json_in_the_clear`).
pub fn rewrite_target<'a>(meta: &'a RequestMeta, response_headers: &HeaderMap) -> Option<&'a str> {
    (meta.backend == Backend::Higgsfield
        && meta.flags.rewrite_job_urls
        && is_json_in_the_clear(response_headers))
    .then_some(meta.client_base.as_deref())
    .flatten()
}

/// Whether an answer is one to read whole for its job URLs: not compressed, and JSON by its content type
/// (or of no stated type). To be rewritten an answer is held until it has all arrived, which is nothing
/// for a receipt of a few hundred bytes and would stall an answer that streams. One that says it is
/// something else has no `status_url` to move, and goes to the client as it comes.
fn is_json_in_the_clear(response_headers: &HeaderMap) -> bool {
    let json = match response_headers.get(header::CONTENT_TYPE) {
        // The media type itself: `application/x-ndjson` has "json" in its name and is a stream.
        Some(kind) => kind.to_str().is_ok_and(|kind| {
            let media = kind.split(';').next().unwrap_or("").trim();
            media.eq_ignore_ascii_case("application/json")
                || media.to_ascii_lowercase().ends_with("+json")
        }),
        None => true,
    };
    json && !is_encoded(response_headers)
}

/// The answer's body is compressed. The gateway asks a provider for none and decompresses none, so such
/// a body goes to the client unread.
fn is_encoded(response_headers: &HeaderMap) -> bool {
    response_headers
        .get(header::CONTENT_ENCODING)
        .is_some_and(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"))
}

/// An answer with its `status_url` and `cancel_url` moved from the API's origin (`upstream`) to
/// `client_base`: `https://api.higgsfield.ai/requests/{id}/status` becomes
/// `https://gateway.lan:4000/higgsfield/requests/{id}/status`. `None` when there is nothing to move: the
/// body is not a JSON object, names neither URL, or names them on another origin (those are left alone,
/// and the client reaches them directly).
///
/// What changes is the value of those two members of the top-level object, where each stands in the text,
/// and nothing else: every other byte of the answer is the upstream's, the same URL elsewhere in it
/// included. The place of a value is the parser's own word for it (`Members`), not a search for its text,
/// so a value written with escapes (`https:\/\/…`) is found as surely as a plain one.
pub fn rewrite_job_urls(body: &[u8], upstream: &str, client_base: &str) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(body).ok()?;
    let Members(members) = serde_json::from_str(text).ok()?;
    let mut moves: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    for (name, value) in members {
        if name != "status_url" && name != "cancel_url" {
            continue;
        }
        let Ok(named) = serde_json::from_str::<String>(value.get()) else {
            continue;
        };
        let Some(moved) = moved_url(&named, upstream, client_base) else {
            continue;
        };
        moves.push((
            place_in(text, value.get())?,
            serde_json::to_string(&moved).ok()?,
        ));
    }
    if moves.is_empty() {
        return None;
    }
    // The members came in the order of the text, so the places do too.
    let mut rewritten = String::with_capacity(text.len() + 64 * moves.len());
    let mut copied = 0;
    for (place, moved) in moves {
        rewritten.push_str(text.get(copied..place.start)?);
        rewritten.push_str(&moved);
        copied = place.end;
    }
    rewritten.push_str(text.get(copied..)?);
    Some(rewritten.into_bytes())
}

/// The members of a JSON object in the order they are written, each value as the piece of the input it
/// is: borrowed from the text, not read into anything. A name written twice is two members.
struct Members<'a>(Vec<(String, &'a RawValue)>);

impl<'de> Deserialize<'de> for Members<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct InOrder;
        impl<'de> Visitor<'de> for InOrder {
            type Value = Members<'de>;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut members = Vec::new();
                while let Some(member) = map.next_entry::<String, &'de RawValue>()? {
                    members.push(member);
                }
                Ok(Members(members))
            }
        }
        deserializer.deserialize_map(InOrder)
    }
}

/// Where `piece` stands in `text`, when it is a piece of it: the parser lends a value as a slice of its
/// input, and the slice's address says where. A slice that is not of `text` has no place.
fn place_in(text: &str, piece: &str) -> Option<std::ops::Range<usize>> {
    let start = (piece.as_ptr() as usize).checked_sub(text.as_ptr() as usize)?;
    let end = start.checked_add(piece.len())?;
    (text.get(start..end) == Some(piece)).then_some(start..end)
}

/// `named` under `client_base` when it is a URL under `upstream` (the origin compared without regard to
/// case, and a path after it).
fn moved_url(named: &str, upstream: &str, client_base: &str) -> Option<String> {
    let upstream = upstream.trim_end_matches('/');
    let head = named.get(..upstream.len())?;
    let rest = &named[upstream.len()..];
    (head.eq_ignore_ascii_case(upstream) && rest.starts_with('/'))
        .then(|| format!("{client_base}{rest}"))
}

/// Reads an answer whole when it fits `ANSWER_CAP`. Otherwise (it is longer, or the read failed part way)
/// gives back a stream of exactly what the upstream sent and how it ended, for the caller to relay.
pub async fn read_answer(mut upstream: reqwest::Response) -> Result<Bytes, ByteStream> {
    let mut chunks: Vec<Bytes> = Vec::new();
    let mut total = 0usize;
    loop {
        match upstream.chunk().await {
            Ok(Some(chunk)) => {
                total += chunk.len();
                chunks.push(chunk);
                if total > ANSWER_CAP {
                    let head = stream::iter(chunks.into_iter().map(Ok::<Bytes, reqwest::Error>));
                    return Err(Box::pin(head.chain(upstream.bytes_stream())));
                }
            }
            Ok(None) => {
                let mut whole = BytesMut::with_capacity(total);
                for chunk in &chunks {
                    whole.extend_from_slice(chunk);
                }
                return Ok(whole.freeze());
            }
            Err(err) => {
                let head = chunks.into_iter().map(Ok).chain(std::iter::once(Err(err)));
                return Err(Box::pin(stream::iter(head)));
            }
        }
    }
}

/// A body already in hand, as the stream the pipeline's driver takes.
pub fn one_chunk(body: Bytes) -> ByteStream {
    Box::pin(stream::iter([Ok::<Bytes, reqwest::Error>(body)]))
}

/// A value kept and shown as it is: a word of letters, digits, `_` and `-`, at most `max` bytes. Anything
/// else in such a field is not what the field is for.
fn word(value: &str, max: usize) -> Option<String> {
    let plain = !value.is_empty()
        && value.len() <= max
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    plain.then(|| value.to_string())
}

/// Whether an answer from `backend` to a request it accepted is given to the response scan. Higgsfield's
/// are not. That scan is for what a model wrote, and nothing this API answers is that: a receipt, a
/// status, a price, an upload slot. What its answers do carry is addresses in its storage, and a signed
/// address names the key it was signed with. An upload slot's `upload_url` is an S3 presigned URL, and
/// the one captured on 2026-11-26 was signed with a temporary key: its query holds that key's id and its
/// session token. To the scan those are a leaked AWS key and a secret beside it, found again each time a
/// client asks where to put a reference image.
///
/// This is about the answers alone, and about those that are not refusals. Everything sent to the API is
/// scanned as for any provider, and so is an error answer of its (`pipeline::scan_error_answer`): a
/// refusal of a parameter carries the value it refused, which is the client's text and no storage
/// address.
pub fn answers_are_scanned(backend: Backend) -> bool {
    backend != Backend::Higgsfield
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_endpoint_id_is_a_path_of_two_or_more_segments_outside_the_apis_own() {
        for (path, id) in [
            ("/xai/grok-imagine-image-2.0", "xai/grok-imagine-image-2.0"),
            ("/ideogram/v4.0", "ideogram/v4.0"),
            ("/z-image/turbo/", "z-image/turbo"),
            (
                "/higgsfield-ai/soul/v2/standard",
                "higgsfield-ai/soul/v2/standard",
            ),
            (
                "/kling-video/v3.0/pro/text-to-video",
                "kling-video/v3.0/pro/text-to-video",
            ),
            // A vendor that is also a backend here: under `/higgsfield/` it is Higgsfield's model.
            ("/openai/some-image-model", "openai/some-image-model"),
        ] {
            assert_eq!(endpoint_id(path), Some(id), "{path}");
        }
        for path in [
            "/requests/6f1c9a52/status",
            "/requests/6f1c9a52/cancel",
            "/requests/6f1c9a52",
            "/files/generate-upload-url",
            "/estimate/z-image/turbo",
            "/models/usage",
            "/v1/custom-references",
            "/v1/text2image/soul",
            "/V1/job-sets/abc",
            "/turbo",
            "/",
            "",
            "/z-image//turbo",
            "/z-image/tur\nbo",
        ] {
            assert_eq!(endpoint_id(path), None, "{path:?}");
        }
        assert_eq!(
            endpoint_id(&format!("/a/{}", "b".repeat(MAX_MODEL_NAME))),
            None,
            "longer than a model name is kept"
        );
    }

    /// Two changes to one row, each from a task of its own: the one begun first is told first, however
    /// long the store takes over it. Without the turn the quick one would be told first, and a dashboard
    /// that keeps the last snapshot would be left with the older one.
    #[tokio::test]
    async fn changes_to_a_row_are_told_in_the_order_they_were_begun() {
        let turns = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let change = |what: &'static str, takes: Duration| {
            let (turns, told) = (turns.clone(), told.clone());
            tokio::spawn(async move {
                let stored = async move {
                    tokio::time::sleep(takes).await;
                    what
                };
                in_turn(&turns, stored, |what| told.lock().unwrap().push(what)).await;
            })
        };
        let end = change("the job's end", Duration::from_millis(40));
        // The first change has begun: it holds the turn and waits for the store.
        tokio::task::yield_now().await;
        let cost = change("the cost", Duration::ZERO);
        end.await.unwrap();
        cost.await.unwrap();
        assert_eq!(*told.lock().unwrap(), ["the job's end", "the cost"]);
    }

    /// What Higgsfield answered on 2026-11-26, read by what reads it here. The completed status is not
    /// among the captures: the address of its picture carries an identifier of the account, so its shape
    /// is written out below with names of no one's.
    #[test]
    fn the_captured_answers_say_how_a_job_stands() {
        macro_rules! captured {
            ($name:literal) => {
                &include_bytes!(concat!("../../../fixtures/higgsfield/", $name))[..]
            };
        }
        let receipt = JobAnswer::read(captured!("submit-receipt.json")).unwrap();
        assert_eq!(receipt.status.as_deref(), Some("queued"));
        assert_eq!(
            receipt.request_id.as_deref(),
            Some("01a2192b-aade-787e-88bd-9e1898ac3bd7")
        );
        assert!(receipt.is_pending());

        let running = JobAnswer::read(captured!("status-in-progress.json")).unwrap();
        assert_eq!(running.status.as_deref(), Some("in_progress"));
        assert_eq!(running.request_id, receipt.request_id);
        assert!(running.is_pending());

        let canceled = JobAnswer::read(captured!("status-canceled.json")).unwrap();
        assert_eq!(canceled.status.as_deref(), Some("canceled"));
        assert!(!canceled.is_pending());
        assert_eq!(canceled.error, None);

        let completed = JobAnswer::read(
            br#"{"status":"completed","request_id":"01a2192b-aade-787e-88bd-9e1898ac3bd7","status_url":"https://api.higgsfield.ai/requests/01a2192b-aade-787e-88bd-9e1898ac3bd7/status","cancel_url":"https://api.higgsfield.ai/requests/01a2192b-aade-787e-88bd-9e1898ac3bd7/cancel","expires_at":"2026-12-03T18:44:02.680606+00:00","images":[{"url":"https://dexample.cloudfront.net/00000000-0000-4000-8000-000000000000/01a2192b-aade-787e-88bd-9e1898ac3bd7/11111111-1111-4111-8111-111111111111.png"}]}"#,
        )
        .unwrap();
        assert_eq!(completed.status.as_deref(), Some("completed"));
        assert!(!completed.is_pending());

        // A deleted request and a refused cancel are not states of a job.
        let deleted = JobAnswer::read(captured!("delete.json")).unwrap();
        assert_eq!(deleted.status.as_deref(), Some("deleted"));
        assert!(
            !is_terminal("deleted"),
            "a status read still answers `completed` afterwards"
        );
        let refused = JobAnswer::read(captured!("cancel-400-in-progress.json")).unwrap();
        assert_eq!(refused.status, None);
        assert_eq!(refused.request_id, None);
    }

    /// The estimates as they came: an amount in dollars as a decimal string, beside the credits it is
    /// reckoned from. It follows the batch size (four pictures of `soul/v2` are four times one's credits)
    /// and, for `z-image/turbo`, not the resolution: `1k` and `2k` were the same answer.
    #[test]
    fn the_captured_estimates_give_their_dollars() {
        for (estimate, usd) in [
            (
                &include_bytes!("../../../fixtures/higgsfield/estimate-z-image-turbo.json")[..],
                0.015,
            ),
            (
                &include_bytes!("../../../fixtures/higgsfield/estimate-soul-v2-batch-1.json")[..],
                0.004,
            ),
            (
                &include_bytes!("../../../fixtures/higgsfield/estimate-soul-v2-batch-4.json")[..],
                0.013,
            ),
        ] {
            assert_eq!(estimate_usd(estimate), Some(usd));
        }
        // A refusal of an estimate is no price.
        assert_eq!(
            estimate_usd(include_bytes!(
                "../../../fixtures/higgsfield/400-not-one-of.json"
            )),
            None
        );
    }

    /// The captured receipt with its two URLs moved: Higgsfield names them on the origin the gateway is
    /// configured with, so they are found, and every other byte of the receipt is as it was sent.
    #[test]
    fn the_captured_receipts_urls_move_and_nothing_else_does() {
        let receipt = std::str::from_utf8(include_bytes!(
            "../../../fixtures/higgsfield/submit-receipt.json"
        ))
        .unwrap();
        let moved = rewritten(receipt).expect("its URLs are on the API's origin");
        let id = "01a2192b-aade-787e-88bd-9e1898ac3bd7";
        assert_eq!(
            moved,
            format!(
                r#"{{"status":"queued","request_id":"{id}","status_url":"{GATEWAY}/requests/{id}/status","cancel_url":"{GATEWAY}/requests/{id}/cancel","expires_after":604800}}"#
            )
        );
        assert_eq!(
            moved,
            receipt.replace(
                &format!("\"{API}/requests/"),
                &format!("\"{GATEWAY}/requests/")
            ),
            "the two origins, and no other byte"
        );
        // A status carries the same two URLs, and they move the same way.
        let running = std::str::from_utf8(include_bytes!(
            "../../../fixtures/higgsfield/status-in-progress.json"
        ))
        .unwrap();
        assert_eq!(
            rewritten(running).unwrap(),
            running.replace(
                &format!("\"{API}/requests/"),
                &format!("\"{GATEWAY}/requests/")
            )
        );
        // An answer without them is left alone.
        for untouched in [
            &include_bytes!("../../../fixtures/higgsfield/delete.json")[..],
            &include_bytes!("../../../fixtures/higgsfield/estimate-z-image-turbo.json")[..],
            &include_bytes!("../../../fixtures/higgsfield/401-invalid-credentials.json")[..],
        ] {
            assert_eq!(rewrite_job_urls(untouched, API, GATEWAY), None);
        }
    }

    /// An answer is held and read whole only when it can be a receipt: JSON, and not compressed. Anything
    /// else, a stream above all, goes to the client as it comes.
    #[test]
    fn only_a_json_answer_in_the_clear_is_read_for_its_job_urls() {
        let headers = |pairs: &[(&str, &str)]| {
            let mut headers = HeaderMap::new();
            for (name, value) in pairs {
                headers.insert(
                    HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    HeaderValue::from_str(value).unwrap(),
                );
            }
            headers
        };
        for readable in [
            headers(&[("content-type", "application/json")]),
            headers(&[("content-type", "Application/JSON; charset=utf-8")]),
            headers(&[("content-type", "application/problem+json")]),
            headers(&[
                ("content-type", "application/json"),
                ("content-encoding", "identity"),
            ]),
            headers(&[]),
        ] {
            assert!(is_json_in_the_clear(&readable), "{readable:?}");
        }
        for relayed in [
            headers(&[("content-type", "text/event-stream")]),
            headers(&[("content-type", "application/x-ndjson")]),
            headers(&[("content-type", "image/png")]),
            headers(&[("content-type", "text/html")]),
            headers(&[
                ("content-type", "application/json"),
                ("content-encoding", "gzip"),
            ]),
        ] {
            assert!(!is_json_in_the_clear(&relayed), "{relayed:?}");
        }
    }

    #[test]
    fn an_endpoint_id_holds_nothing_a_url_parser_would_resolve() {
        for path in [
            "/../z-image/turbo",
            "/%2e%2e/z-image/turbo",
            "/%2E%2E/z-image/turbo",
            "/.%2e/z-image/turbo",
            "/%2E./z-image/turbo",
            "/z-image/../turbo",
            "/z-image/turbo/..",
            "/./z-image/turbo",
            "/z-image/%2e/turbo",
            "/z-image/turbo/.",
            r"/z-image\turbo/x",
            r"/z-image/turbo\..\x",
        ] {
            assert_eq!(endpoint_id(path), None, "{path:?}");
        }
        // A dot inside a name is a name: versions are written with them.
        for path in [
            "/xai/grok-imagine-image-2.0",
            "/ideogram/v4.0",
            "/a/...",
            "/a/..b",
            "/a/.hidden",
            "/a/b%2e",
        ] {
            assert!(endpoint_id(path).is_some(), "{path:?}");
        }
    }

    #[test]
    fn an_estimate_is_asked_at_its_own_path_or_not_at_all() {
        let url = |upstream: &str, endpoint: &str| {
            estimate_url(upstream, endpoint).map(|url| url.to_string())
        };
        assert_eq!(
            url("https://api.higgsfield.ai", "z-image/turbo").as_deref(),
            Some("https://api.higgsfield.ai/estimate/z-image/turbo")
        );
        assert_eq!(
            url("http://127.0.0.1:44010/base", "xai/grok-imagine-image-2.0").as_deref(),
            Some("http://127.0.0.1:44010/base/estimate/xai/grok-imagine-image-2.0")
        );
        // Whatever would resolve to another address is not asked: `../z-image/turbo` under `/estimate/`
        // is the model's own endpoint, where the same body is a generation.
        for endpoint in [
            "../z-image/turbo",
            "%2e%2e/z-image/turbo",
            "z-image/./turbo",
            r"z-image\turbo",
            "z-image/turbo?x=1",
            "z-image/turbo#x",
        ] {
            assert_eq!(
                url("https://api.higgsfield.ai", endpoint),
                None,
                "{endpoint:?}"
            );
        }
        assert_eq!(url("not a url", "z-image/turbo"), None);
    }

    #[test]
    fn an_answer_gives_its_status_word_and_nothing_else_as_one() {
        let receipt = br#"{"status":"queued","request_id":"6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11","status_url":"https://api.higgsfield.ai/requests/6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11/status","cancel_url":"https://api.higgsfield.ai/requests/6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11/cancel"}"#;
        assert_eq!(
            JobAnswer::read(receipt).unwrap().status.as_deref(),
            Some("queued")
        );
        for word in ["in_progress", "completed", "failed", "nsfw", "canceled"] {
            let body = format!(r#"{{"status":"{word}"}}"#);
            assert_eq!(
                JobAnswer::read(body.as_bytes()).unwrap().status.as_deref(),
                Some(word)
            );
        }
        for body in [
            r#"{"status":"two words"}"#,
            r#"{"status":""}"#,
            r#"{"status":7}"#,
            r#"{"detail":"Invalid credentials"}"#,
        ] {
            assert_eq!(
                JobAnswer::read(body.as_bytes()).unwrap().status,
                None,
                "{body}"
            );
        }
        let long = format!(r#"{{"status":"{}"}}"#, "x".repeat(STATUS_MAX + 1));
        assert_eq!(JobAnswer::read(long.as_bytes()).unwrap().status, None);
        assert_eq!(JobAnswer::read(b"[]"), None);
        assert_eq!(JobAnswer::read(b"not json"), None);
        assert_eq!(JobAnswer::read(b""), None);
    }

    /// A receipt names a job that is pending until a status says it ended. An id that is not one plain
    /// word is not kept: it is matched against a path segment later.
    #[test]
    fn an_answer_names_its_job_and_whether_it_is_still_to_end() {
        let read = |body: &str| JobAnswer::read(body.as_bytes()).unwrap();
        let receipt =
            read(r#"{"status":"queued","request_id":"6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11"}"#);
        assert_eq!(
            receipt.request_id.as_deref(),
            Some("6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11")
        );
        assert!(receipt.is_pending());
        assert!(read(r#"{"status":"in_progress","request_id":"r1"}"#).is_pending());
        assert!(
            read(r#"{"status":"warming_up","request_id":"r1"}"#).is_pending(),
            "a word the API adds later does not end a request"
        );
        assert!(
            read(r#"{"request_id":"r1"}"#).is_pending(),
            "a receipt without a status is still a job"
        );
        for word in ["completed", "failed", "nsfw", "canceled"] {
            assert!(is_terminal(word));
            let body = format!(r#"{{"status":"{word}","request_id":"r1"}}"#);
            assert!(!read(&body).is_pending(), "{word}");
        }
        assert!(!is_terminal("queued"));
        assert!(!is_terminal("in_progress"));
        assert!(!is_terminal("Completed"), "the API's words are lower case");
        assert!(
            !read(r#"{"status":"queued"}"#).is_pending(),
            "no id, no job to follow"
        );
        for id in ["a b", "a/b", "../x", "", "r\n1"] {
            let body = serde_json::json!({"status": "queued", "request_id": id}).to_string();
            assert_eq!(read(&body).request_id, None, "{id:?}");
            assert_eq!(job_id(id), None, "{id:?}");
        }
        assert_eq!(
            job_id(&"x".repeat(JOB_ID_MAX)),
            Some("x".repeat(JOB_ID_MAX))
        );
        assert_eq!(job_id(&"x".repeat(JOB_ID_MAX + 1)), None);
        assert_eq!(read(r#"{"request_id":7}"#).request_id, None);
    }

    #[test]
    fn a_status_read_and_a_cancel_are_calls_about_a_request() {
        let id = "6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11";
        assert_eq!(
            job_call(&Method::GET, &format!("/requests/{id}/status")),
            Some(JobCall::Status(id.to_string()))
        );
        assert_eq!(
            job_call(&Method::POST, &format!("/requests/{id}/cancel/")),
            Some(JobCall::Cancel(id.to_string()))
        );
        assert_eq!(JobCall::Cancel("r1".into()).job_id(), "r1");
        for (method, path) in [
            (Method::POST, "/requests/r1/status"),
            (Method::GET, "/requests/r1/cancel"),
            (Method::DELETE, "/requests/r1"),
            (Method::GET, "/requests/r1"),
            (Method::GET, "/requests/r1/status/extra"),
            (Method::GET, "/requests//status"),
            (Method::GET, "/requests/a b/status"),
            (Method::GET, "/Requests/r1/status"),
            (Method::GET, "/v1/requests/r1/status"),
            (Method::GET, "/z-image/turbo"),
            (Method::GET, "/"),
        ] {
            assert_eq!(job_call(&method, path), None, "{method} {path}");
        }
    }

    #[test]
    fn a_failed_requests_reason_is_kept_as_one_line() {
        let read = |body: &str| JobAnswer::read(body.as_bytes()).unwrap();
        assert_eq!(
            read(r#"{"status":"failed","request_id":"r1","error":"Generation failed"}"#)
                .error
                .as_deref(),
            Some("Generation failed")
        );
        assert_eq!(
            read(r#"{"status":"failed","error":"\n  first line \nsecond"}"#)
                .error
                .as_deref(),
            Some("first line")
        );
        assert_eq!(read(r#"{"status":"nsfw","error":null}"#).error, None);
        assert_eq!(read(r#"{"status":"failed","error":""}"#).error, None);
        assert_eq!(
            read(r#"{"status":"failed","error":{"code":7}}"#).error,
            None
        );
        let long = format!(
            r#"{{"status":"failed","error":"{}"}}"#,
            "x".repeat(rejection::ERROR_MESSAGE_MAX + 50)
        );
        assert_eq!(
            read(&long).error.unwrap().len(),
            rejection::ERROR_MESSAGE_MAX
        );
    }

    #[test]
    fn an_estimate_is_a_plain_amount_in_dollars() {
        assert_eq!(estimate_usd(br#"{"usd": "0.094"}"#), Some(0.094));
        assert_eq!(estimate_usd(br#"{"usd":" 0.0032 "}"#), Some(0.0032));
        assert_eq!(estimate_usd(br#"{"usd": 1.12}"#), Some(1.12));
        assert_eq!(estimate_usd(br#"{"usd": 0}"#), Some(0.0));
        for unusable in [
            r#"{"usd": "free"}"#,
            r#"{"usd": ""}"#,
            r#"{"usd": "-0.01"}"#,
            r#"{"usd": "NaN"}"#,
            r#"{"usd": "inf"}"#,
            r#"{"usd": 1e12}"#,
            r#"{"usd": null}"#,
            r#"{"usd": ["0.01"]}"#,
            r#"{"price": "0.01"}"#,
            r#"["0.01"]"#,
            r#"{"detail":"Invalid credentials"}"#,
            "0.01",
            "",
        ] {
            assert_eq!(estimate_usd(unusable.as_bytes()), None, "{unusable}");
        }
    }

    #[test]
    fn a_request_that_ended_without_a_result_is_not_priced() {
        for status in [None, Some("queued"), Some("in_progress"), Some("completed")] {
            assert!(is_priced(status), "{status:?}");
        }
        for status in ["failed", "nsfw", "canceled"] {
            assert!(!is_priced(Some(status)), "{status}");
        }
    }

    const API: &str = "https://api.higgsfield.ai";
    const GATEWAY: &str = "https://gateway.lan:4000/higgsfield";

    fn rewritten(body: &str) -> Option<String> {
        rewrite_job_urls(body.as_bytes(), API, GATEWAY).map(|b| String::from_utf8(b).unwrap())
    }

    /// The receipt as the reference prints it, key order and spacing included: the two URLs move and
    /// every other byte stands.
    #[test]
    fn the_job_urls_move_to_the_clients_address_and_nothing_else_changes() {
        let receipt = r#"{
  "status": "queued",
  "request_id": "6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11",
  "status_url": "https://api.higgsfield.ai/requests/6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11/status",
  "cancel_url": "https://api.higgsfield.ai/requests/6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11/cancel",
  "expires_after": 604800
}"#;
        assert_eq!(
            rewritten(receipt).unwrap(),
            r#"{
  "status": "queued",
  "request_id": "6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11",
  "status_url": "https://gateway.lan:4000/higgsfield/requests/6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11/status",
  "cancel_url": "https://gateway.lan:4000/higgsfield/requests/6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11/cancel",
  "expires_after": 604800
}"#
        );
        // A finished request: the picture's address is of a host Higgsfield chose, and stays.
        let completed = r#"{"status":"completed","request_id":"r1","status_url":"HTTPS://API.Higgsfield.ai/requests/r1/status?x=1","images":[{"url":"https://api.higgsfield.ai/requests/r1/status"},{"url":"https://cdn.example.com/out/r1.png"}]}"#;
        assert_eq!(
            rewritten(completed).unwrap(),
            r#"{"status":"completed","request_id":"r1","status_url":"https://gateway.lan:4000/higgsfield/requests/r1/status?x=1","images":[{"url":"https://api.higgsfield.ai/requests/r1/status"},{"url":"https://cdn.example.com/out/r1.png"}]}"#,
            "the origin is compared without regard to case, the query is kept, and only the two fields move"
        );
        // A listener of the backend's own: no prefix. An upstream given with a trailing slash or a path.
        assert_eq!(
            rewrite_job_urls(
                br#"{"cancel_url":"http://127.0.0.1:9000/hf/requests/r1/cancel"}"#,
                "http://127.0.0.1:9000/hf/",
                "http://127.0.0.1:4010"
            )
            .map(|b| String::from_utf8(b).unwrap())
            .as_deref(),
            Some(r#"{"cancel_url":"http://127.0.0.1:4010/requests/r1/cancel"}"#)
        );
    }

    #[test]
    fn an_answer_with_nothing_to_move_is_left_alone() {
        for body in [
            // Another origin: the client reaches it directly, as Higgsfield meant.
            r#"{"status_url":"https://queue.higgsfield.ai/requests/r1/status"}"#,
            // The API's origin as the start of a longer host is another origin.
            r#"{"status_url":"https://api.higgsfield.ai.evil.example/requests/r1/status"}"#,
            r#"{"status_url":"https://api.higgsfield.ai"}"#,
            r#"{"status_url":7,"cancel_url":null}"#,
            r#"{"detail":"Invalid credentials"}"#,
            r#"{"status":"queued","nested":{"status_url":"https://api.higgsfield.ai/requests/r1/status"}}"#,
            r#"["https://api.higgsfield.ai/requests/r1/status"]"#,
            "not json",
            "",
        ] {
            assert_eq!(rewritten(body), None, "{body}");
        }
        assert_eq!(rewrite_job_urls(&[0xff, 0xfe], API, GATEWAY), None);
    }

    /// A server that escapes `/` in its strings: the value is found where the parser found it, and the
    /// rest of the answer stands as it was written.
    #[test]
    fn an_escaped_url_is_moved_where_it_stands() {
        let escaped = r#"{"status":"queued","status_url":"https:\/\/api.higgsfield.ai\/requests\/r1\/status","request_id":"r1","note":"a\/b"}"#;
        assert_eq!(
            rewritten(escaped).unwrap(),
            r#"{"status":"queued","status_url":"https://gateway.lan:4000/higgsfield/requests/r1/status","request_id":"r1","note":"a\/b"}"#
        );
        // The same URL stands verbatim elsewhere and escaped in the field: the field is the one moved.
        let both = r#"{"seen":["https://api.higgsfield.ai/requests/r1/status"],"status_url":"https:\/\/api.higgsfield.ai\/requests\/r1\/status"}"#;
        assert_eq!(
            rewritten(both).unwrap(),
            r#"{"seen":["https://api.higgsfield.ai/requests/r1/status"],"status_url":"https://gateway.lan:4000/higgsfield/requests/r1/status"}"#
        );
    }

    /// Only the two members of the top-level object move. The same URL as another member's value, in an
    /// array, deeper in the object or as a name is part of what Higgsfield said, and stays.
    #[test]
    fn the_same_url_elsewhere_in_the_answer_is_not_moved() {
        let url = "https://api.higgsfield.ai/requests/r1/status";
        let answer = format!(
            r#"{{"status_url":"{url}","links":["{url}"],"self":"{url}","job":{{"status_url":"{url}"}},"{url}":true}}"#
        );
        let moved = "https://gateway.lan:4000/higgsfield/requests/r1/status";
        assert_eq!(
            rewritten(&answer).unwrap(),
            format!(
                r#"{{"status_url":"{moved}","links":["{url}"],"self":"{url}","job":{{"status_url":"{url}"}},"{url}":true}}"#
            )
        );
    }

    /// Two members that name one URL are two values, each moved where it stands; the bytes between them
    /// are not written again (a number keeps its digits, the members their order and spacing).
    #[test]
    fn two_members_with_one_url_are_each_moved_and_the_rest_stands() {
        let url = "https://api.higgsfield.ai/requests/r1";
        let answer = format!(
            r#"{{ "z": 2.50,"cancel_url":"{url}",  "big": 123456789012345678901234567890, "status_url" : "{url}", "a": [1, 2 ] }}"#
        );
        let moved = "https://gateway.lan:4000/higgsfield/requests/r1";
        assert_eq!(
            rewritten(&answer).unwrap(),
            format!(
                r#"{{ "z": 2.50,"cancel_url":"{moved}",  "big": 123456789012345678901234567890, "status_url" : "{moved}", "a": [1, 2 ] }}"#
            )
        );
        // A name written twice is two members, and both are moved.
        let twice = format!(r#"{{"status_url":"{url}","status_url":"{url}"}}"#);
        assert_eq!(
            rewritten(&twice).unwrap(),
            format!(r#"{{"status_url":"{moved}","status_url":"{moved}"}}"#)
        );
        // A name spelled with an escape is the same name.
        let spelled = format!(r#"{{"status_url":"{url}"}}"#);
        assert_eq!(
            rewritten(&spelled).unwrap(),
            format!(r#"{{"status_url":"{moved}"}}"#)
        );
    }

    #[test]
    fn a_piece_of_a_text_has_its_place_and_another_string_has_none() {
        let text = String::from(r#"{"a":"bc"}"#);
        assert_eq!(place_in(&text, &text[5..9]), Some(5..9));
        assert_eq!(place_in(&text, &text[..0]), Some(0..0));
        let elsewhere = String::from(r#""bc""#);
        assert_eq!(place_in(&text, &elsewhere), None);
    }
}
