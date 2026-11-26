//! Higgsfield end to end, through the unified listener's `/higgsfield` prefix and through a listener of
//! its own. The mock upstream speaks Higgsfield's API as it answered on 2026-11-26 (`fixtures/higgsfield/`
//! holds the bodies; its reference is `https://docs.higgsfield.ai/docs/`): a submission to a model's
//! endpoint is answered at once with a request id and two URLs of the API's own origin, and the result is
//! read from the status URL.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

use axum::response::{IntoResponse, Response};
use gateway_core::events::RecordChange;
use gateway_core::store::Store;
use serde_json::{Value, json};

use super::*;

/// The request id the mock gives every submission.
const JOB: &str = "6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11";
/// A credential in the form Higgsfield's API takes it.
const KEY: &str = "Key key-id:key-secret";

/// What the mock was asked.
#[derive(Debug, Clone)]
struct Call {
    method: String,
    /// The path with its query.
    path: String,
    headers: HeaderMap,
    body: String,
}

/// A stand-in for `api.higgsfield.ai`. A submission is answered `queued` with a status and a cancel URL of
/// the mock's own origin, as Higgsfield names its own; a status read of that request takes the next word
/// of `statuses` (the last one repeats, `completed` when none was given) and of any other request is a
/// 404; a cancel answers 202, or 400 once `started` is set; an estimate a price. `scripted`, when set, is
/// what the next submission is answered with instead.
#[derive(Clone, Default)]
struct Higgsfield {
    calls: Arc<Mutex<Vec<Call>>>,
    statuses: Arc<Mutex<VecDeque<&'static str>>>,
    scripted: Arc<Mutex<Option<(StatusCode, Value)>>>,
    started: Arc<AtomicBool>,
    /// What an estimate is answered with instead of the price, when set.
    estimate: Arc<Mutex<Option<(StatusCode, Value)>>>,
    /// When set, the next answer is sent in two halves, and the second waits for this.
    stall: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,
}

impl Higgsfield {
    fn router(&self) -> Router {
        let mock = self.clone();
        Router::new().fallback(any(move |req: Request| {
            let mock = mock.clone();
            async move { mock.answer(req).await }
        }))
    }

    async fn answer(&self, req: Request) -> Response {
        let response = self.respond(req).await;
        let Some(release) = self.stall.lock().unwrap().take() else {
            return response;
        };
        // The head and the first half at once, the rest when the test says so.
        let (mut parts, body) = response.into_parts();
        let whole = axum::body::to_bytes(body, 1 << 20)
            .await
            .unwrap_or_default();
        let rest = whole.slice(whole.len() / 2..);
        let first = whole.slice(..whole.len() / 2);
        parts.headers.remove(header::CONTENT_LENGTH);
        let halves = futures_util::stream::once(async move { Ok::<_, Infallible>(first) }).chain(
            futures_util::stream::once(async move {
                release.notified().await;
                Ok::<_, Infallible>(rest)
            }),
        );
        Response::from_parts(parts, Body::from_stream(halves))
    }

    async fn respond(&self, req: Request) -> Response {
        let (parts, body) = req.into_parts();
        let bytes = axum::body::to_bytes(body, 1 << 20)
            .await
            .unwrap_or_default();
        let origin = format!(
            "http://{}",
            parts
                .headers
                .get(header::HOST)
                .and_then(|h| h.to_str().ok())
                .unwrap_or("mock")
        );
        self.calls.lock().unwrap().push(Call {
            method: parts.method.to_string(),
            path: parts
                .uri
                .path_and_query()
                .map(|p| p.to_string())
                .unwrap_or_default(),
            headers: parts.headers.clone(),
            body: String::from_utf8_lossy(&bytes).into_owned(),
        });
        let path = parts.uri.path().trim_matches('/').to_string();
        let segments: Vec<&str> = path.split('/').collect();
        match (parts.method.as_str(), segments.as_slice()) {
            ("GET", ["requests", id, "status"]) if *id == JOB => {
                let status = self.next_status();
                answer(StatusCode::OK, status_body(&origin, id, status))
            }
            ("GET", ["requests", _, "status"]) => {
                answer(StatusCode::NOT_FOUND, json!({"detail": "Not found"}))
            }
            ("POST", ["requests", _, "cancel"]) if self.started.load(Ordering::SeqCst) => answer(
                StatusCode::BAD_REQUEST,
                json!({"detail": "Request is in progress"}),
            ),
            ("POST", ["requests", _, "cancel"]) => StatusCode::ACCEPTED.into_response(),
            ("POST", ["estimate", _, ..]) => match self.estimate.lock().unwrap().clone() {
                Some((status, body)) => answer(status, body),
                None => answer(
                    StatusCode::OK,
                    json!({"type": "estimate", "credits": "0.200", "usd": "0.0125", "discount": null}),
                ),
            },
            // The slot as it was captured, with made-up names: a public address on a CDN and a presigned
            // one in storage, signed with a temporary key and its session token.
            ("POST", ["files", "generate-upload-url"]) => answer(
                StatusCode::OK,
                json!({
                    "public_url": "https://cdn.example.com/account/reference.png",
                    "upload_url": upload_url(),
                    "content_type": "image/png",
                    "upload_headers": {"Content-Type": "image/png", "x-amz-tagging": "retention=temporary"},
                }),
            ),
            ("POST", [_, _, ..]) => match self.scripted.lock().unwrap().take() {
                Some((status, body)) => answer(status, body),
                None => answer(StatusCode::OK, receipt(&origin, JOB)),
            },
            _ => answer(StatusCode::NOT_FOUND, json!({"detail": "Not Found"})),
        }
    }

    fn answer_next(&self, status: StatusCode, body: Value) {
        *self.scripted.lock().unwrap() = Some((status, body));
    }

    /// What the status reads to come will say, in order; the last word repeats.
    fn will_say(&self, statuses: &[&'static str]) {
        *self.statuses.lock().unwrap() = statuses.iter().copied().collect();
    }

    fn next_status(&self) -> &'static str {
        let mut statuses = self.statuses.lock().unwrap();
        match statuses.len() {
            0 => "completed",
            1 => statuses[0],
            _ => statuses.pop_front().expect("more than one"),
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    /// The estimate calls the mock was sent.
    fn estimates(&self) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| call.path.starts_with("/estimate/"))
            .collect()
    }

    fn last(&self) -> Call {
        self.calls().last().cloned().expect("the mock was called")
    }
}

/// A presigned upload address of the shape Higgsfield hands out: the storage's own host, and a query that
/// names the temporary key it was signed with and carries that key's session token. Put together here so
/// that no line of this file holds something a secret scanner would take for a credential.
fn upload_url() -> String {
    format!(
        "https://uploads-example.s3.amazonaws.com/account/reference.png?X-Amz-Algorithm=AWS4-HMAC-SHA256\
         &X-Amz-Credential={}{}%2F20261126%2Feu-north-1%2Fs3%2Faws4_request&X-Amz-Date=20261126T184200Z\
         &X-Amz-Expires=3600&X-Amz-SignedHeaders=content-type%3Bhost%3Bx-amz-tagging\
         &X-Amz-Security-Token={}&X-Amz-Signature={}",
        "ASIA",
        "QWERTYUIOPASDFGH",
        "made-up-session-token-".repeat(8),
        "0f1e2d3c".repeat(8),
    )
}

fn answer(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// A request's state as the status endpoint gives it (and, for `queued`, the submission's own answer).
fn status_body(origin: &str, id: &str, status: &str) -> Value {
    let mut body = json!({
        "status": status,
        "request_id": id,
        "status_url": format!("{origin}/requests/{id}/status"),
        "cancel_url": format!("{origin}/requests/{id}/cancel"),
    });
    match status {
        "completed" => {
            body["images"] = json!([{"url": "https://cdn.example.com/output/picture.png"}]);
            body["expires_at"] = json!("2026-12-03T12:05:12.481Z");
        }
        "failed" => body["error"] = json!("Generation failed"),
        _ => {}
    }
    body
}

/// A submission's own answer: the request as it stands when it is accepted, and how long its data is kept
/// once it has finished.
fn receipt(origin: &str, id: &str) -> Value {
    let mut receipt = status_body(origin, id, "queued");
    receipt["expires_after"] = json!(604_800);
    receipt
}

/// The unified listener over the mock and, beside it, a local server and OpenAI, so a request that should
/// not reach either can be seen not to.
struct Fixture {
    proxy: TestProxy,
    /// A second view of the bus, for the changes to rows already written: `proxy.events` is read for the
    /// completed records, and a reader of one kind lets the other go by.
    updates: EventReceiver,
    higgsfield: Higgsfield,
    /// The mock's own origin, which is what it names its job URLs on.
    origin: String,
    lmstudio: SeenLog,
    openai: SeenLog,
    client: reqwest::Client,
}

async fn unified(opts: Options) -> Fixture {
    let higgsfield = Higgsfield::default();
    let origin = spawn_upstream(higgsfield.router()).await;
    let (lms_router, lmstudio) = recording_mock("lmstudio");
    let (openai_router, openai) = recording_mock("openai");
    let targets = BTreeMap::from([
        (Backend::Higgsfield, origin.clone()),
        (Backend::LmStudio, spawn_upstream(lms_router).await),
        (Backend::OpenAi, spawn_upstream(openai_router).await),
    ]);
    let proxy = start_unified(targets, RoutingTable::default(), opts);
    Fixture {
        updates: proxy.ctx.events.subscribe(),
        proxy,
        higgsfield,
        origin,
        lmstudio,
        openai,
        client: reqwest::Client::new(),
    }
}

/// The unified listener with a real store behind it, which is what a job's row is followed through.
async fn stored(opts: Options) -> (Fixture, Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = gateway_core::store::open(&dir.path().join("t.db"))
        .await
        .unwrap();
    let session_id = store.writer.start_session("test").await.unwrap();
    let fx = unified(Options {
        store: Some(store.writer.clone()),
        session_id,
        ..opts
    })
    .await;
    (fx, store, dir)
}

/// The switches of a test that is about the job and not its price: no estimate is asked, so the only
/// changes to a row are the job's own.
fn unpriced() -> Options {
    Options {
        estimate_cost: false,
        ..Default::default()
    }
}

/// The next change to a row already written, within five seconds.
async fn next_update(updates: &mut EventReceiver) -> (RequestRecord, RecordChange) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match updates.recv().await.expect("bus open").as_ref() {
                GatewayEvent::RequestUpdated { record, change } => {
                    return (*record.clone(), *change);
                }
                _ => continue,
            }
        }
    })
    .await
    .expect("an update within five seconds")
}

/// No row changed within `wait`.
async fn no_update_within(updates: &mut EventReceiver, wait: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match tokio::time::timeout_at(deadline, updates.recv()).await {
            Ok(Ok(event)) => {
                if matches!(event.as_ref(), GatewayEvent::RequestUpdated { .. }) {
                    return false;
                }
            }
            Ok(Err(_)) | Err(_) => return true,
        }
    }
}

/// A listener of Higgsfield's own (`[backends.higgsfield] listen`): no prefix, nothing else behind it.
async fn own_listener(opts: Options) -> Fixture {
    let higgsfield = Higgsfield::default();
    let origin = spawn_upstream(higgsfield.router()).await;
    let proxy = start_proxy(
        origin.clone(),
        Options {
            backend: Backend::Higgsfield,
            ..opts
        },
    );
    Fixture {
        updates: proxy.ctx.events.subscribe(),
        proxy,
        higgsfield,
        origin,
        lmstudio: SeenLog::default(),
        openai: SeenLog::default(),
        client: reqwest::Client::new(),
    }
}

impl Fixture {
    fn post(&self, path: &str, body: &str) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}{path}", self.proxy.url))
            .header(header::AUTHORIZATION, KEY)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .get(format!("{}{path}", self.proxy.url))
            .header(header::AUTHORIZATION, KEY)
    }

    /// Submits a generation under the prefix and gives its record.
    async fn submit(&mut self) -> RequestRecord {
        let resp = self
            .post("/higgsfield/z-image/turbo", r#"{"prompt":"a lighthouse"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let _ = resp.text().await.unwrap();
        next_record(&mut self.proxy.events).await
    }

    /// Reads the job's status under the prefix; gives Higgsfield's answer and the read's own record.
    async fn poll(&mut self) -> (Value, RequestRecord) {
        let resp = self
            .get(&format!("/higgsfield/requests/{JOB}/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        (body, next_record(&mut self.proxy.events).await)
    }
}

/// The prefix decides, the rest of the path is Higgsfield's own, and the client's key and headers go with
/// it: `Idempotency-Key` is what makes a repeated submission safe, so it must arrive.
#[tokio::test]
async fn the_prefix_reaches_higgsfield_with_the_clients_own_key() {
    let mut fx = unified(Options::default()).await;
    let resp = fx
        .post(
            "/higgsfield/z-image/turbo?hf_webhook=https%3A%2F%2Fexample.com%2Fhook",
            r#"{"prompt":"a lighthouse at dusk","resolution":"1k"}"#,
        )
        .header("idempotency-key", "one-per-call")
        .header(header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        resp.headers().get(GATEWAY_HEADER).unwrap(),
        GATEWAY_VERSION,
        "the header a client checks before it routes Higgsfield through the gateway"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["request_id"], JOB);

    let call = fx.higgsfield.last();
    assert_eq!(call.method, "POST");
    assert_eq!(
        call.path, "/z-image/turbo?hf_webhook=https%3A%2F%2Fexample.com%2Fhook",
        "the prefix is stripped and the query kept"
    );
    assert_eq!(call.headers.get(header::AUTHORIZATION).unwrap(), KEY);
    assert_eq!(call.headers.get("idempotency-key").unwrap(), "one-per-call");
    assert!(
        !call.headers.contains_key(header::ACCEPT_ENCODING),
        "a cloud provider is asked for an answer the gateway can read"
    );
    assert_eq!(
        call.body,
        r#"{"prompt":"a lighthouse at dusk","resolution":"1k"}"#
    );

    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(record.backend, Backend::Higgsfield);
    assert_eq!(record.routed_by.as_deref(), Some("prefix"));
    assert!(record.is_cloud);
    assert_eq!(
        record.path, "/higgsfield/z-image/turbo",
        "the client's path is what is recorded"
    );
    assert!(
        record
            .request_headers
            .iter()
            .any(|(k, v)| k == "authorization" && v == "[REDACTED]"),
        "{:?}",
        record.request_headers
    );
    assert!(fx.lmstudio.lock().unwrap().is_empty());
    assert!(fx.openai.lock().unwrap().is_empty());

    // The submission is a generation: a feed row whose model is the endpoint it was posted to.
    assert_eq!(record.api_format, ApiFormat::HiggsfieldGenerate);
    assert!(record.is_feed_row());
    assert_eq!(record.model_requested.as_deref(), Some("z-image/turbo"));
    assert_eq!(record.model_resolved.as_deref(), Some("z-image/turbo"));
    assert_eq!(record.outcome, Outcome::Completed);
    assert_eq!(
        record.stop_reason.as_deref(),
        Some("queued"),
        "the receipt's status"
    );
    assert!(!record.streamed);
    assert_eq!((record.prompt_tokens, record.gen_tokens), (None, None));
    assert_eq!(record.tokens_per_sec, None);
    assert_eq!(record.ttft_ms, None);
    assert_eq!(record.actual_cost_usd, None);
    assert!(record.hypothetical_cost.is_empty());

    // The receipt named a job, and the job is still to end.
    assert_eq!(record.job_id.as_deref(), Some(JOB));
    assert!(record.job_pending);
}

/// A secret in a prompt is refused before anything is sent, in the shape Higgsfield's own errors take, so
/// its clients show the gateway's reason.
#[tokio::test]
async fn a_generation_carrying_a_secret_is_blocked_in_higgsfields_error_shape() {
    let mut fx = unified(Options {
        scanner: Some(Arc::new(BlockAkia {
            calls: AtomicUsize::new(0),
        })),
        ..Default::default()
    })
    .await;
    let resp = fx
        .post(
            "/higgsfield/xai/grok-imagine-image-2.0",
            r#"{"prompt":"a poster that reads AKIAIOSFODNN7EXAMPLE"}"#,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(resp.headers().get("x-gateway-blocked").unwrap(), "dlp");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body,
        json!({"detail": {
            "code": "dlp_blocked",
            "message": "request blocked by gateway DLP policy (rule aws-access-key-id)"
        }})
    );
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(
        record.outcome,
        Outcome::Blocked {
            rule_id: "aws-access-key-id".into()
        }
    );
    assert_eq!(record.api_format, ApiFormat::HiggsfieldGenerate);
    assert_eq!(
        record.model_requested.as_deref(),
        Some("xai/grok-imagine-image-2.0")
    );
    assert_eq!(record.job_id, None, "nothing was submitted");
    assert!(!record.job_pending);
    assert!(fx.higgsfield.calls().is_empty(), "nothing left the machine");
}

/// Higgsfield's own refusal reaches the client as it was sent and is recorded with its message: the field
/// and what was wrong with it, not the value the client sent. The refusal is the one captured on
/// 2026-11-26, a 400 whose one line quotes the value.
#[tokio::test]
async fn a_refused_generation_is_recorded_with_higgsfields_message() {
    let mut fx = unified(Options::default()).await;
    let refusal: Value = serde_json::from_slice(include_bytes!(
        "../../../../fixtures/higgsfield/400-not-one-of.json"
    ))
    .unwrap();
    assert_eq!(
        refusal["detail"],
        "resolution: '8k' is not one of ['1k', '2k']"
    );
    fx.higgsfield
        .answer_next(StatusCode::BAD_REQUEST, refusal.clone());
    let resp = fx
        .post(
            "/higgsfield/z-image/turbo",
            r#"{"prompt":"x","resolution":"8k"}"#,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body, refusal, "the client gets Higgsfield's answer");
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(
        record.outcome,
        Outcome::Failed {
            status: 400,
            source: FailureSource::Upstream
        }
    );
    assert_eq!(
        record.error_summary.as_deref(),
        Some("resolution: is not one of ['1k', '2k']"),
        "the field and the validator's words, without the value"
    );
    assert_eq!(record.stop_reason, None);
    assert_eq!(record.job_id, None, "a refused submission is no job");
    assert!(!record.job_pending);

    fx.higgsfield.answer_next(
        StatusCode::UNAUTHORIZED,
        json!({"detail": "Invalid credentials"}),
    );
    let resp = fx
        .post("/higgsfield/z-image/turbo", r#"{"prompt":"x"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(record.error_summary.as_deref(), Some("Invalid credentials"));
}

/// Calls of the API itself are not generations: one with a body is scanned and kept as cloud passthrough,
/// and the gateway's own refusal of any of them takes Higgsfield's error shape too.
#[tokio::test]
async fn higgsfields_other_calls_are_scanned_and_refused_in_its_shape() {
    let mut fx = unified(Options::default()).await;
    let resp = fx
        .post(
            "/higgsfield/files/generate-upload-url",
            r#"{"content_type":"image/png"}"#,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["upload_url"], upload_url(), "as Higgsfield sent it");
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(record.api_format, ApiFormat::CloudPassthrough);
    assert_eq!(record.model_requested, None);
    assert!(!record.is_feed_row());

    let resp = fx
        .post(
            "/higgsfield/estimate/z-image/turbo",
            r#"{"prompt":"a lighthouse"}"#,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(
        record.api_format,
        ApiFormat::CloudPassthrough,
        "an estimate is not a generation"
    );
    assert_eq!(fx.higgsfield.last().path, "/estimate/z-image/turbo");

    let seen = fx.higgsfield.calls().len();
    let resp = fx
        .get(&format!("/higgsfield/requests/{JOB}/status"))
        .header("x-goog-api-key", "a-gemini-key")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["detail"]["code"], "credential_mismatch", "{body}");
    assert!(
        body["detail"]["message"]
            .as_str()
            .unwrap()
            .contains("x-goog-api-key"),
        "{body}"
    );
    let _ = next_record(&mut fx.proxy.events).await;
    assert_eq!(fx.higgsfield.calls().len(), seen, "nothing was sent");
}

/// A status read has no body: it is forwarded and recorded as a passthrough row, like any provider's GET.
#[tokio::test]
async fn a_status_read_is_forwarded_under_the_prefix() {
    let mut fx = unified(Options::default()).await;
    let resp = fx
        .get(&format!("/higgsfield/requests/{JOB}/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(fx.higgsfield.last().path, format!("/requests/{JOB}/status"));
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(record.backend, Backend::Higgsfield);
    assert_eq!(record.api_format, ApiFormat::Passthrough);
    assert_eq!(record.routed_by.as_deref(), Some("prefix"));
}

/// Higgsfield's model ids begin with a vendor's name, and some vendors are backends here. Without the
/// `/higgsfield` prefix, `/openai/<model>` is OpenAI's prefix: the request is refused rather than sent
/// there with a Higgsfield key. The same key under the prefix is Higgsfield's `/openai/<model>`.
#[tokio::test]
async fn a_higgsfield_key_is_not_carried_to_another_provider() {
    let mut fx = unified(Options::default()).await;
    let resp = fx
        .post("/openai/some-image-model", r#"{"prompt":"x"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "credential_mismatch", "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("an Authorization of scheme Key"),
        "{body}"
    );
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(record.backend, Backend::OpenAi);
    assert_eq!(
        record.outcome,
        Outcome::Failed {
            status: 400,
            source: FailureSource::Gateway
        }
    );
    assert!(
        fx.openai.lock().unwrap().is_empty(),
        "nothing reached OpenAI"
    );
    assert!(fx.higgsfield.calls().is_empty());

    let resp = fx
        .post("/higgsfield/openai/some-image-model", r#"{"prompt":"x"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(fx.higgsfield.last().path, "/openai/some-image-model");
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(record.backend, Backend::Higgsfield);
    assert!(fx.openai.lock().unwrap().is_empty());
}

/// Nothing but the prefix (or a listener of its own) reaches Higgsfield: a model's path without it names
/// no backend, so the request goes where every undecided one goes, the default backend. And a language
/// model request under the prefix is refused, since Higgsfield serves none of those formats.
#[tokio::test]
async fn without_the_prefix_nothing_is_routed_to_higgsfield() {
    let mut fx = unified(Options::default()).await;
    let resp = fx
        .post("/z-image/turbo", r#"{"prompt":"x"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.text().await.unwrap(), r#"{"served_by":"lmstudio"}"#);
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(record.backend, Backend::LmStudio);
    assert_eq!(record.routed_by.as_deref(), Some("default"));
    assert!(fx.higgsfield.calls().is_empty());

    let resp = fx
        .post(
            "/v1/chat/completions",
            r#"{"model":"higgsfield/z-image/turbo","messages":[]}"#,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.text().await.unwrap(),
        r#"{"served_by":"lmstudio"}"#,
        "a provider spelling does not route to Higgsfield either"
    );
    let _ = next_record(&mut fx.proxy.events).await;
    assert!(fx.higgsfield.calls().is_empty());

    let resp = fx
        .post(
            "/higgsfield/v1/chat/completions",
            r#"{"model":"z-image/turbo","messages":[]}"#,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "format_not_served", "{body}");
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(record.backend, Backend::Higgsfield);
    assert!(fx.higgsfield.calls().is_empty(), "nothing was sent");
}

/// Higgsfield names a request's status and cancel URLs on its own origin, and a client that follows them
/// would leave the gateway. They come back under the address the client used, prefix included, and
/// nothing else in the answer differs; following one reaches Higgsfield through the gateway.
#[tokio::test]
async fn the_job_urls_come_back_under_the_address_the_client_used() {
    let mut fx = unified(Options::default()).await;
    let resp = fx
        .post("/higgsfield/z-image/turbo", r#"{"prompt":"a lighthouse"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let text = resp.text().await.unwrap();
    let here = format!("{}/higgsfield", fx.proxy.url);
    assert_eq!(
        text,
        receipt(&here, JOB).to_string(),
        "the two URLs moved, every other byte is Higgsfield's"
    );
    assert!(!text.contains(&fx.origin), "{text}");
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(
        record.response_bytes,
        text.len() as u64,
        "what the client received is what is counted"
    );

    // The client follows the status URL it was given.
    let receipt: Value = serde_json::from_str(&text).unwrap();
    let status_url = receipt["status_url"].as_str().unwrap();
    assert_eq!(status_url, format!("{here}/requests/{JOB}/status"));
    let resp = fx
        .client
        .get(status_url)
        .header(header::AUTHORIZATION, KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(fx.higgsfield.last().path, format!("/requests/{JOB}/status"));
    let _ = next_record(&mut fx.proxy.events).await;

    // The prefix is handed back as the client spelled it.
    let resp = fx
        .post("/Higgsfield/z-image/turbo", r#"{"prompt":"a lighthouse"}"#)
        .send()
        .await
        .unwrap();
    let receipt: Value = resp.json().await.unwrap();
    assert_eq!(
        receipt["cancel_url"],
        format!("{}/Higgsfield/requests/{JOB}/cancel", fx.proxy.url)
    );
}

/// On a listener of its own the address has no prefix.
#[tokio::test]
async fn a_listener_of_higgsfields_own_hands_back_urls_without_a_prefix() {
    let mut fx = own_listener(Options::default()).await;
    let resp = fx
        .post(
            "/xai/grok-imagine-image-2.0",
            r#"{"prompt":"a lighthouse"}"#,
        )
        .send()
        .await
        .unwrap();
    let receipt: Value = resp.json().await.unwrap();
    assert_eq!(
        receipt["status_url"],
        format!("{}/requests/{JOB}/status", fx.proxy.url)
    );
    assert_eq!(
        receipt["cancel_url"],
        format!("{}/requests/{JOB}/cancel", fx.proxy.url)
    );
    assert_eq!(fx.higgsfield.last().path, "/xai/grok-imagine-image-2.0");
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(record.routed_by.as_deref(), Some("listener"));
    assert_eq!(record.api_format, ApiFormat::HiggsfieldGenerate);
    assert_eq!(
        record.model_requested.as_deref(),
        Some("xai/grok-imagine-image-2.0")
    );
    assert_eq!(record.job_id.as_deref(), Some(JOB));
}

/// `rewrite_job_urls = false`: the answer is Higgsfield's, byte for byte.
#[tokio::test]
async fn with_the_rewrite_off_the_answer_is_higgsfields_byte_for_byte() {
    let mut fx = unified(Options {
        rewrite_job_urls: false,
        ..Default::default()
    })
    .await;
    let resp = fx
        .post("/higgsfield/z-image/turbo", r#"{"prompt":"a lighthouse"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.text().await.unwrap(),
        receipt(&fx.origin, JOB).to_string()
    );
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(
        record.job_id.as_deref(),
        Some(JOB),
        "the job is recorded all the same"
    );
}

/// An answer too long to be a receipt is not read: it reaches the client as it was sent, URLs included.
/// An answer that names its URLs on another origin is left alone too.
#[tokio::test]
async fn an_answer_that_is_not_a_receipt_is_relayed_untouched() {
    let mut fx = unified(Options::default()).await;
    let long = json!({
        "status": "queued",
        "request_id": JOB,
        "status_url": format!("{}/requests/{JOB}/status", fx.origin),
        "pad": "x".repeat(crate::higgsfield::ANSWER_CAP),
    });
    fx.higgsfield.answer_next(StatusCode::OK, long.clone());
    let resp = fx
        .post("/higgsfield/z-image/turbo", r#"{"prompt":"x"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let text = resp.text().await.unwrap();
    assert_eq!(text, long.to_string());
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(record.response_bytes, text.len() as u64);
    assert_eq!(record.job_id, None, "an answer past the cap is not read");

    let elsewhere = json!({
        "status": "queued",
        "request_id": JOB,
        "status_url": format!("https://queue.example.com/requests/{JOB}/status"),
    });
    fx.higgsfield.answer_next(StatusCode::OK, elsewhere.clone());
    let resp = fx
        .post("/higgsfield/z-image/turbo", r#"{"prompt":"x"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.text().await.unwrap(), elsewhere.to_string());
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(record.job_id.as_deref(), Some(JOB));
}

/// The inspector keeps what the client received: the answer with the moved URLs.
#[tokio::test]
async fn the_stored_answer_is_the_one_the_client_received() {
    let dir = tempfile::tempdir().unwrap();
    let store = gateway_core::store::open(&dir.path().join("t.db"))
        .await
        .unwrap();
    let session_id = store.writer.start_session("test").await.unwrap();
    let mut fx = unified(Options {
        store: Some(store.writer.clone()),
        session_id,
        ..Default::default()
    })
    .await;
    let resp = fx
        .post("/higgsfield/z-image/turbo", r#"{"prompt":"a lighthouse"}"#)
        .send()
        .await
        .unwrap();
    let text = resp.text().await.unwrap();
    let record = next_record(&mut fx.proxy.events).await;
    store.writer.checkpoint().await.unwrap();
    let id = record.id;
    let stored = store
        .reads
        .run(move |c| gateway_core::store::read::get_body(c, id, Direction::Response))
        .await
        .unwrap()
        .expect("the answer is stored");
    assert_eq!(stored.text, text);
    assert!(
        stored
            .text
            .contains(&format!("{}/higgsfield/requests/", fx.proxy.url))
    );
    let request = store
        .reads
        .run(move |c| gateway_core::store::read::get_body(c, id, Direction::Request))
        .await
        .unwrap()
        .expect("the prompt is stored");
    assert_eq!(request.text, r#"{"prompt":"a lighthouse"}"#);
    let detail = store
        .reads
        .run(move |c| gateway_core::store::read::get_request(c, id))
        .await
        .unwrap()
        .expect("stored");
    assert_eq!(detail.record.job_id.as_deref(), Some(JOB));
    assert!(detail.record.job_pending);
}

/// One generation, one row. The submission's row follows the job through the status reads that pass by:
/// `queued` is what the receipt said, `in_progress` moves it on, and the end gives the row the
/// generation's own time and puts the final answer where the receipt stood. Each status read is a
/// passthrough row that names the job.
#[tokio::test]
async fn a_job_is_followed_from_its_receipt_to_its_end() {
    let (mut fx, store, _dir) = stored(unpriced()).await;
    fx.higgsfield
        .will_say(&["queued", "in_progress", "in_progress", "completed"]);
    let submission = fx.submit().await;
    assert!(submission.job_pending);
    assert_eq!(submission.stop_reason.as_deref(), Some("queued"));

    let (answer, read) = fx.poll().await;
    assert_eq!(answer["status"], "queued");
    assert_eq!(
        answer["status_url"],
        format!("{}/higgsfield/requests/{JOB}/status", fx.proxy.url),
        "a status read's own URLs are moved like the receipt's"
    );
    assert_eq!(read.api_format, ApiFormat::Passthrough);
    assert_eq!(read.job_id.as_deref(), Some(JOB));
    assert!(
        !read.job_pending,
        "the read asks about the job, it owns none"
    );
    assert_eq!(read.outcome, Outcome::Completed);
    assert!(
        no_update_within(&mut fx.updates, Duration::from_millis(200)).await,
        "queued is what the row says already"
    );

    let (answer, _) = fx.poll().await;
    assert_eq!(answer["status"], "in_progress");
    let (row, change) = next_update(&mut fx.updates).await;
    assert_eq!(change, RecordChange::JobStatus);
    assert_eq!(row.id, submission.id);
    assert_eq!(row.stop_reason.as_deref(), Some("in_progress"));
    assert!(row.job_pending);
    assert_eq!(row.total_ms, submission.total_ms);

    let _ = fx.poll().await;
    assert!(
        no_update_within(&mut fx.updates, Duration::from_millis(200)).await,
        "the same status again changes nothing"
    );

    tokio::time::sleep(Duration::from_millis(30)).await;
    let (answer, _) = fx.poll().await;
    assert_eq!(answer["status"], "completed");
    let (row, change) = next_update(&mut fx.updates).await;
    assert_eq!(change, RecordChange::JobFinished);
    assert_eq!(row.id, submission.id);
    assert_eq!(row.stop_reason.as_deref(), Some("completed"));
    assert!(!row.job_pending);
    assert_eq!(row.outcome, Outcome::Completed);
    assert!(
        row.total_ms >= 30.0 && row.total_ms > submission.total_ms,
        "the generation's time, not the submission's: {} vs {}",
        row.total_ms,
        submission.total_ms
    );
    assert!(row.ended_at > submission.ended_at);
    assert_eq!(
        row.started_at.timestamp_millis(),
        submission.started_at.timestamp_millis()
    );
    assert_eq!(row.model_resolved.as_deref(), Some("z-image/turbo"));
    assert_eq!(row.path, "/higgsfield/z-image/turbo");

    // The final answer, as the client received it, stands where the receipt stood; the prompt stays.
    let id = submission.id;
    let stored_answer = store
        .reads
        .run(move |c| gateway_core::store::read::get_body(c, id, Direction::Response))
        .await
        .unwrap()
        .expect("an answer is stored");
    let stored_json: Value = serde_json::from_str(&stored_answer.text).unwrap();
    assert_eq!(stored_json, answer);
    assert_eq!(
        stored_json["images"][0]["url"],
        "https://cdn.example.com/output/picture.png"
    );
    assert_eq!(
        stored_answer.content_type.as_deref(),
        Some("application/json")
    );
    let prompt = store
        .reads
        .run(move |c| gateway_core::store::read::get_body(c, id, Direction::Request))
        .await
        .unwrap()
        .expect("the prompt stays");
    assert_eq!(prompt.text, r#"{"prompt":"a lighthouse"}"#);
    let detail = store
        .reads
        .run(move |c| gateway_core::store::read::get_request(c, id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        detail.record, row,
        "the event carries the row as it is stored"
    );

    // A job ends once.
    let _ = fx.poll().await;
    assert!(no_update_within(&mut fx.updates, Duration::from_millis(200)).await);
}

/// A job that fails or is refused by moderation ends its row with that word, Higgsfield's reason, and a
/// cost of zero: such a request is not charged.
#[tokio::test]
async fn a_job_that_fails_ends_its_row_with_the_reason_and_no_cost() {
    for (status, reason) in [("failed", Some("Generation failed")), ("nsfw", None)] {
        let (mut fx, _store, _dir) = stored(unpriced()).await;
        fx.higgsfield.will_say(&[status]);
        let submission = fx.submit().await;
        let (answer, _) = fx.poll().await;
        assert_eq!(answer["status"], status);
        let (row, change) = next_update(&mut fx.updates).await;
        assert_eq!(change, RecordChange::JobFinished);
        assert_eq!(row.id, submission.id);
        assert_eq!(row.stop_reason.as_deref(), Some(status));
        assert!(!row.job_pending);
        assert_eq!(row.error_summary.as_deref(), reason, "{status}");
        assert_eq!(row.actual_cost_usd, Some(0.0), "{status}");
        assert_eq!(
            row.outcome,
            Outcome::Completed,
            "the submission itself was accepted"
        );
    }
}

/// A cancel that Higgsfield accepts is the job's end; one it refuses (the request had started) changes
/// nothing, and reaches the client with Higgsfield's words.
#[tokio::test]
async fn an_accepted_cancel_ends_the_job_and_a_refused_one_does_not() {
    let (mut fx, _store, _dir) = stored(unpriced()).await;
    let submission = fx.submit().await;
    fx.higgsfield.started.store(true, Ordering::SeqCst);
    let cancel = format!("{}/higgsfield/requests/{JOB}/cancel", fx.proxy.url);
    let resp = fx
        .client
        .post(&cancel)
        .header(header::AUTHORIZATION, KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["detail"], "Request is in progress");
    let refused = next_record(&mut fx.proxy.events).await;
    assert_eq!(
        refused.outcome,
        Outcome::Failed {
            status: 400,
            source: FailureSource::Upstream
        }
    );
    assert_eq!(
        refused.error_summary.as_deref(),
        Some("Request is in progress")
    );
    assert_eq!(refused.job_id.as_deref(), Some(JOB));
    assert!(no_update_within(&mut fx.updates, Duration::from_millis(200)).await);

    fx.higgsfield.started.store(false, Ordering::SeqCst);
    let resp = fx
        .client
        .post(&cancel)
        .header(header::AUTHORIZATION, KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    assert!(resp.bytes().await.unwrap().is_empty());
    let call = fx.higgsfield.last();
    assert_eq!(
        (call.method.as_str(), call.path.as_str()),
        ("POST", &*format!("/requests/{JOB}/cancel"))
    );
    assert_eq!(call.headers.get(header::AUTHORIZATION).unwrap(), KEY);
    let accepted = next_record(&mut fx.proxy.events).await;
    assert_eq!(accepted.status, Some(202));
    assert_eq!(accepted.api_format, ApiFormat::Passthrough);
    let (row, change) = next_update(&mut fx.updates).await;
    assert_eq!(change, RecordChange::JobFinished);
    assert_eq!(row.id, submission.id);
    assert_eq!(row.stop_reason.as_deref(), Some("canceled"));
    assert!(!row.job_pending);
    assert_eq!(
        row.actual_cost_usd,
        Some(0.0),
        "a canceled request is not charged"
    );
}

/// The job is followed whether or not its status reads are recorded and its bodies kept: those two
/// switches say what is stored of an exchange, not whether the gateway reads what the answer says.
#[tokio::test]
async fn a_job_is_followed_without_passthrough_rows_or_stored_bodies() {
    let (mut fx, store, _dir) = stored(Options {
        record_passthrough: false,
        capture_bodies: false,
        ..unpriced()
    })
    .await;
    let submission = fx.submit().await;
    let mut all = fx.proxy.ctx.events.subscribe();
    let resp = fx
        .get(&format!("/higgsfield/requests/{JOB}/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let _ = resp.text().await.unwrap();
    let (row, change) = next_update(&mut fx.updates).await;
    assert_eq!(change, RecordChange::JobFinished);
    assert_eq!(row.id, submission.id);
    assert_eq!(row.stop_reason.as_deref(), Some("completed"));
    assert!(
        no_record_within(&mut fx.proxy.events, Duration::from_millis(200)).await,
        "the status read left no row"
    );
    assert_eq!(fx.proxy.ctx.inflight_count(), 0);
    assert_eq!(
        announced(&mut all),
        0,
        "a read that leaves no row is not announced: nothing would ever say it ended"
    );
    let id = submission.id;
    let detail = store
        .reads
        .run(move |c| gateway_core::store::read::get_request(c, id))
        .await
        .unwrap()
        .unwrap();
    assert!(
        detail.response_body.is_none(),
        "no body was kept, so none is put in its place"
    );
    assert!(detail.request_body.is_none());
    assert!(!detail.record.job_pending);
}

/// Answers that say nothing about the job change nothing: a request Higgsfield does not know (404), and
/// a cancel that carries a body, which is scanned like any body bound for a provider instead.
#[tokio::test]
async fn an_answer_that_says_nothing_of_the_job_changes_no_row() {
    let (mut fx, _store, _dir) = stored(unpriced()).await;
    let _ = fx.submit().await;
    let resp = fx
        .get("/higgsfield/requests/another-request/status")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["detail"], "Not found");
    let read = next_record(&mut fx.proxy.events).await;
    assert_eq!(
        read.outcome,
        Outcome::Failed {
            status: 404,
            source: FailureSource::Upstream
        }
    );
    assert_eq!(read.error_summary.as_deref(), Some("Not found"));
    assert_eq!(read.job_id.as_deref(), Some("another-request"));

    let resp = fx
        .post(&format!("/higgsfield/requests/{JOB}/cancel"), "{}")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    let scanned = next_record(&mut fx.proxy.events).await;
    assert_eq!(scanned.api_format, ApiFormat::CloudPassthrough);
    assert!(no_update_within(&mut fx.updates, Duration::from_millis(200)).await);
}

/// Without a store there is no row to follow: the calls are forwarded and answered as always.
#[tokio::test]
async fn without_a_store_status_reads_are_forwarded_and_nothing_is_followed() {
    let mut fx = own_listener(Options::default()).await;
    let resp = fx
        .post("/z-image/turbo", r#"{"prompt":"a lighthouse"}"#)
        .send()
        .await
        .unwrap();
    let _ = resp.text().await.unwrap();
    let _ = next_record(&mut fx.proxy.events).await;
    let resp = fx
        .get(&format!("/requests/{JOB}/status"))
        .send()
        .await
        .unwrap();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(
        body["status_url"],
        format!("{}/requests/{JOB}/status", fx.proxy.url)
    );
    let read = next_record(&mut fx.proxy.events).await;
    assert_eq!(read.routed_by.as_deref(), Some("listener"));
    assert_eq!(read.job_id.as_deref(), Some(JOB));
    assert!(no_update_within(&mut fx.updates, Duration::from_millis(200)).await);
}

/// Higgsfield's answers carry no cost. Once it has accepted a generation the gateway asks its estimate
/// endpoint what that request costs, with the same parameters and the client's own credential, and the
/// row takes the answer. The job's end keeps it when the request completed.
#[tokio::test]
async fn an_accepted_generation_is_priced_by_higgsfields_estimate() {
    let (mut fx, _store, _dir) = stored(Options::default()).await;
    let resp = fx
        .post(
            "/higgsfield/z-image/turbo?hf_webhook=https%3A%2F%2Fexample.com%2Fhook",
            r#"{"prompt":"a lighthouse","resolution":"2k"}"#,
        )
        .header("idempotency-key", "one-per-call")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let _ = resp.text().await.unwrap();
    let submission = next_record(&mut fx.proxy.events).await;
    assert_eq!(
        submission.actual_cost_usd, None,
        "the record is written before the price is known"
    );

    let (row, change) = next_update(&mut fx.updates).await;
    assert_eq!(change, RecordChange::Cost);
    assert_eq!(row.id, submission.id);
    assert_eq!(row.actual_cost_usd, Some(0.0125));
    assert!(row.job_pending, "the price says nothing of the job");
    assert_eq!(row.stop_reason.as_deref(), Some("queued"));

    let estimates = fx.higgsfield.estimates();
    assert_eq!(estimates.len(), 1, "one question for one generation");
    let asked = &estimates[0];
    assert_eq!(asked.method, "POST");
    assert_eq!(
        asked.path, "/estimate/z-image/turbo",
        "the model's endpoint under /estimate, without the submission's query"
    );
    assert_eq!(asked.headers.get(header::AUTHORIZATION).unwrap(), KEY);
    assert_eq!(
        asked.headers.get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    assert!(
        !asked.headers.contains_key("idempotency-key"),
        "an estimate submits nothing"
    );
    assert_eq!(asked.body, r#"{"prompt":"a lighthouse","resolution":"2k"}"#);
    assert!(
        no_record_within(&mut fx.proxy.events, Duration::from_millis(200)).await,
        "the gateway's own question is no client's request"
    );

    let (answer, _) = fx.poll().await;
    assert_eq!(answer["status"], "completed");
    let (row, change) = next_update(&mut fx.updates).await;
    assert_eq!(change, RecordChange::JobFinished);
    assert_eq!(
        row.actual_cost_usd,
        Some(0.0125),
        "a request that completed is charged"
    );
    assert_eq!(fx.higgsfield.estimates().len(), 1);
}

/// A request that fails, is refused or is canceled is not charged: the estimate it was given is undone.
#[tokio::test]
async fn a_generation_that_does_not_complete_costs_nothing_whatever_was_estimated() {
    let (mut fx, _store, _dir) = stored(Options::default()).await;
    fx.higgsfield.will_say(&["nsfw"]);
    let submission = fx.submit().await;
    let (row, change) = next_update(&mut fx.updates).await;
    assert_eq!(
        (change, row.actual_cost_usd),
        (RecordChange::Cost, Some(0.0125))
    );
    let _ = fx.poll().await;
    let (row, change) = next_update(&mut fx.updates).await;
    assert_eq!(change, RecordChange::JobFinished);
    assert_eq!(row.id, submission.id);
    assert_eq!(row.stop_reason.as_deref(), Some("nsfw"));
    assert_eq!(row.actual_cost_usd, Some(0.0));
}

/// The legacy credential pair asks with itself, and a listener of Higgsfield's own asks the same
/// question without a prefix to strip.
#[tokio::test]
async fn the_estimate_is_asked_with_whichever_credential_the_client_sent() {
    let dir = tempfile::tempdir().unwrap();
    let store = gateway_core::store::open(&dir.path().join("t.db"))
        .await
        .unwrap();
    let session_id = store.writer.start_session("test").await.unwrap();
    let mut fx = own_listener(Options {
        store: Some(store.writer.clone()),
        session_id,
        ..Default::default()
    })
    .await;
    let resp = fx
        .client
        .post(format!("{}/higgsfield-ai/soul/v2/standard", fx.proxy.url))
        .header("hf-api-key", "key-id")
        .header("hf-secret", "key-secret")
        .header(header::CONTENT_TYPE, "application/json")
        .body(r#"{"prompt":"a portrait","batch_size":4}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let _ = resp.text().await.unwrap();
    let submission = next_record(&mut fx.proxy.events).await;
    assert!(
        submission
            .request_headers
            .iter()
            .filter(|(name, _)| name == "hf-api-key" || name == "hf-secret")
            .all(|(_, value)| value == "[REDACTED]"),
        "{:?}",
        submission.request_headers
    );
    let (row, _) = next_update(&mut fx.updates).await;
    assert_eq!(row.actual_cost_usd, Some(0.0125));
    let asked = &fx.higgsfield.estimates()[0];
    assert_eq!(asked.path, "/estimate/higgsfield-ai/soul/v2/standard");
    assert_eq!(asked.headers.get("hf-api-key").unwrap(), "key-id");
    assert_eq!(asked.headers.get("hf-secret").unwrap(), "key-secret");
    assert!(!asked.headers.contains_key(header::AUTHORIZATION));
    assert_eq!(asked.body, r#"{"prompt":"a portrait","batch_size":4}"#);
}

/// Nothing is asked when the switch is off, when the request never reached Higgsfield, or when Higgsfield
/// refused it: there is no generation to price.
#[tokio::test]
async fn no_estimate_is_asked_for_a_generation_that_was_not_accepted_or_with_the_switch_off() {
    let (mut fx, _store, _dir) = stored(Options {
        scanner: Some(Arc::new(BlockAkia {
            calls: AtomicUsize::new(0),
        })),
        ..Default::default()
    })
    .await;
    let resp = fx
        .post(
            "/higgsfield/z-image/turbo",
            r#"{"prompt":"a poster that reads AKIAIOSFODNN7EXAMPLE"}"#,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let _ = next_record(&mut fx.proxy.events).await;
    fx.higgsfield.answer_next(
        StatusCode::FORBIDDEN,
        json!({"detail": "Insufficient balance"}),
    );
    let resp = fx
        .post("/higgsfield/z-image/turbo", r#"{"prompt":"x"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let refused = next_record(&mut fx.proxy.events).await;
    assert_eq!(
        refused.error_summary.as_deref(),
        Some("Insufficient balance")
    );
    // An answer that names a request already ended without a result is nothing to price either.
    fx.higgsfield.answer_next(
        StatusCode::OK,
        json!({"status": "failed", "request_id": JOB, "error": "Generation failed"}),
    );
    let ended = fx.submit().await;
    assert_eq!(ended.stop_reason.as_deref(), Some("failed"));
    assert!(!ended.job_pending);
    assert!(no_update_within(&mut fx.updates, Duration::from_millis(300)).await);
    assert!(fx.higgsfield.estimates().is_empty());
    assert_eq!(
        fx.higgsfield.calls().len(),
        2,
        "the blocked request reached nothing; the other two were submissions"
    );

    let (mut off, _store, _dir) = stored(unpriced()).await;
    let submission = off.submit().await;
    assert_eq!(submission.actual_cost_usd, None);
    assert!(no_update_within(&mut off.updates, Duration::from_millis(300)).await);
    assert!(off.higgsfield.estimates().is_empty());
}

/// An estimate that cannot be had leaves the request without a cost, as a model without a rate has none.
/// The generation itself is not touched.
#[tokio::test]
async fn an_estimate_that_cannot_be_had_leaves_the_request_unpriced() {
    for unusable in [
        (
            StatusCode::TOO_MANY_REQUESTS,
            json!({"detail": "slow down"}),
        ),
        (StatusCode::OK, json!({"usd": "free"})),
        (StatusCode::OK, json!({"usd": -1})),
        (StatusCode::OK, json!({"price": "0.01"})),
        (StatusCode::OK, json!(["0.01"])),
    ] {
        let (mut fx, store, _dir) = stored(Options::default()).await;
        *fx.higgsfield.estimate.lock().unwrap() = Some(unusable.clone());
        let submission = fx.submit().await;
        assert!(
            no_update_within(&mut fx.updates, Duration::from_millis(300)).await,
            "{unusable:?}"
        );
        assert_eq!(fx.higgsfield.estimates().len(), 1, "asked once, not again");
        store.writer.checkpoint().await.unwrap();
        let id = submission.id;
        let stored = store
            .reads
            .run(move |c| gateway_core::store::read::get_request(c, id))
            .await
            .unwrap()
            .unwrap()
            .record;
        assert_eq!(stored.actual_cost_usd, None, "{unusable:?}");
        assert!(stored.job_pending);
    }
    // A number is taken as well as the reference's decimal string.
    let (mut fx, _store, _dir) = stored(Options::default()).await;
    *fx.higgsfield.estimate.lock().unwrap() = Some((StatusCode::OK, json!({"usd": 0.094})));
    let _ = fx.submit().await;
    let (row, _) = next_update(&mut fx.updates).await;
    assert_eq!(row.actual_cost_usd, Some(0.094));
}

/// A scanner that finds nothing and keeps note of what it was shown.
#[derive(Default)]
struct Watching {
    /// The backend and the body of each request it was given.
    requests: Mutex<Vec<(Backend, String)>>,
    /// The backend and the text of each answer it was given.
    answers: Mutex<Vec<(Backend, String)>>,
}

impl RequestScanner for Watching {
    fn scan_request(&self, ctx: &ScanContext, body: &[u8]) -> ScanOutcome {
        let body = String::from_utf8_lossy(body).into_owned();
        self.requests.lock().unwrap().push((ctx.backend, body));
        ScanOutcome::clean()
    }

    fn scan_response(&self, ctx: &ScanContext, text: &str, _raw: &[u8]) -> ScanOutcome {
        let text = text.to_string();
        self.answers.lock().unwrap().push((ctx.backend, text));
        ScanOutcome::clean()
    }
}

/// Everything sent to Higgsfield is scanned and nothing it answers is. Its answers are not a model's words,
/// and the storage URL an upload slot hands out is signed with a key id that a scan would report as leaked
/// at every upload. The same kind of call to another provider has its answer scanned as before.
#[tokio::test]
async fn what_is_sent_to_higgsfield_is_scanned_and_what_it_answers_is_not() {
    let watching = Arc::new(Watching::default());
    let mut fx = unified(Options {
        scanner: Some(watching.clone()),
        ..unpriced()
    })
    .await;
    let sent = [
        (
            "/higgsfield/files/generate-upload-url",
            r#"{"content_type":"image/png"}"#,
        ),
        (
            "/higgsfield/estimate/z-image/turbo",
            r#"{"prompt":"a lighthouse"}"#,
        ),
        ("/higgsfield/z-image/turbo", r#"{"prompt":"a harbour"}"#),
    ];
    for (path, body) in sent {
        let resp = fx.post(path, body).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "{path}");
        assert!(!resp.text().await.unwrap().is_empty(), "{path}");
        let record = next_record(&mut fx.proxy.events).await;
        assert_eq!(record.backend, Backend::Higgsfield, "{path}");
    }
    assert_eq!(
        *watching.requests.lock().unwrap(),
        sent.map(|(_, body)| (Backend::Higgsfield, body.to_string())),
        "each body bound for Higgsfield was scanned"
    );
    assert!(
        watching.answers.lock().unwrap().is_empty(),
        "no answer of Higgsfield's was"
    );

    let resp = fx
        .client
        .post(format!("{}/openai/v1/files", fx.proxy.url))
        .header(header::AUTHORIZATION, "Bearer sk-test")
        .header(header::CONTENT_TYPE, "application/json")
        .body(r#"{"purpose":"batch"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let answer = resp.text().await.unwrap();
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(record.api_format, ApiFormat::CloudPassthrough);
    assert_eq!(
        *watching.answers.lock().unwrap(),
        [(Backend::OpenAi, answer)],
        "another provider's answer to such a call is scanned"
    );
}

/// The paths the mock was asked, in order.
fn asked(mock: &Higgsfield) -> Vec<String> {
    mock.calls()
        .iter()
        .map(|call| format!("{} {}", call.method, call.path))
        .collect()
}

/// A dot segment never turns the estimate into a submission. The HTTP client resolves the URL it is
/// given, so were `/%2e%2e/z-image/turbo` read as an endpoint of that name, the estimate's own URL,
/// `/estimate/%2e%2e/z-image/turbo`, would resolve to the model's endpoint and the generation would be
/// submitted, and charged, a second time. The path is read resolved, so the endpoint is the model's and
/// the estimate goes where estimates go.
#[tokio::test]
async fn a_dot_segment_never_turns_the_estimate_into_a_submission() {
    let key = [("Authorization", KEY), ("Content-Type", "application/json")];
    let prompt = r#"{"prompt":"a lighthouse"}"#;

    // A listener of Higgsfield's own.
    for spelling in [
        "/%2e%2e/z-image/turbo",
        "/../z-image/turbo",
        "/x/.%2E/z-image/turbo",
        "/z-image/./turbo",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = gateway_core::store::open(&dir.path().join("t.db"))
            .await
            .unwrap();
        let session_id = store.writer.start_session("test").await.unwrap();
        let mut fx = own_listener(Options {
            store: Some(store.writer.clone()),
            session_id,
            ..Default::default()
        })
        .await;
        let answer = post_as_written(&fx.proxy.url, spelling, &key, prompt).await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{spelling}: {answer}");
        let record = next_record(&mut fx.proxy.events).await;
        assert_eq!(
            record.api_format,
            ApiFormat::HiggsfieldGenerate,
            "{spelling}"
        );
        assert_eq!(
            record.model_requested.as_deref(),
            Some("z-image/turbo"),
            "{spelling}"
        );
        assert_eq!(record.path, "/z-image/turbo", "{spelling}");
        let (row, change) = next_update(&mut fx.updates).await;
        assert_eq!(change, RecordChange::Cost, "{spelling}");
        assert_eq!(row.actual_cost_usd, Some(0.0125), "{spelling}");
        assert_eq!(
            asked(&fx.higgsfield),
            ["POST /z-image/turbo", "POST /estimate/z-image/turbo"],
            "{spelling}: one submission, one estimate"
        );
    }

    // Under the prefix, a dot segment after it is resolved the same way.
    let (mut fx, _store, _dir) = stored(Options::default()).await;
    let spelling = "/higgsfield/x/%2e%2e/z-image/turbo";
    let answer = post_as_written(&fx.proxy.url, spelling, &key, prompt).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(record.backend, Backend::Higgsfield);
    assert_eq!(record.model_requested.as_deref(), Some("z-image/turbo"));
    assert_eq!(record.path, "/higgsfield/z-image/turbo");
    let (_, change) = next_update(&mut fx.updates).await;
    assert_eq!(change, RecordChange::Cost);
    assert_eq!(
        asked(&fx.higgsfield),
        ["POST /z-image/turbo", "POST /estimate/z-image/turbo"]
    );

    // One that climbs out of the prefix leaves a path without it, which is not Higgsfield's: the request
    // goes where a path of that shape goes on this listener, and Higgsfield is asked nothing.
    let (mut fx, _store, _dir) = stored(Options::default()).await;
    let _ = post_as_written(
        &fx.proxy.url,
        "/higgsfield/%2e%2e/z-image/turbo",
        &key,
        prompt,
    )
    .await;
    let record = next_record(&mut fx.proxy.events).await;
    assert_ne!(record.backend, Backend::Higgsfield);
    assert_eq!(record.path, "/z-image/turbo");
    assert!(asked(&fx.higgsfield).is_empty());
}

/// Opens a connection, writes `request` and hands the socket back, for a client that hangs up when the
/// test says so.
async fn connect_and_send(proxy_url: &str, request: String) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;
    let addr = proxy_url.trim_start_matches("http://");
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    stream
}

/// Whether the head of an answer arrives on `stream` within two seconds.
async fn head_arrives(stream: &mut tokio::net::TcpStream) -> bool {
    use tokio::io::AsyncReadExt;
    let read = async {
        let mut seen = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return false,
                Ok(n) => seen.extend_from_slice(&buf[..n]),
            }
            if seen.windows(4).any(|w| w == b"\r\n\r\n") {
                return true;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(2), read)
        .await
        .unwrap_or(false)
}

/// Returns once the mock has been asked `n` times.
async fn asked_times(mock: &Higgsfield, n: usize) {
    let asked = async {
        while mock.calls().len() < n {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), asked)
        .await
        .expect("the mock is asked");
}

/// A client that hangs up while Higgsfield's receipt is still arriving has submitted a generation all the
/// same: it was accepted, and it will be charged. The answer's head goes to the client at once, the receipt
/// is read to its end whoever is still listening, and the row is the job's.
#[tokio::test]
async fn a_client_that_hangs_up_mid_receipt_still_leaves_the_jobs_row() {
    let (mut fx, _store, _dir) = stored(unpriced()).await;
    let release = Arc::new(tokio::sync::Notify::new());
    *fx.higgsfield.stall.lock().unwrap() = Some(release.clone());
    let body = r#"{"prompt":"a lighthouse"}"#;
    let mut client = connect_and_send(
        &fx.proxy.url,
        format!(
            "POST /higgsfield/z-image/turbo HTTP/1.1\r\nHost: gateway\r\nAuthorization: {KEY}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    )
    .await;
    assert!(
        head_arrives(&mut client).await,
        "the head is sent before the receipt has been read whole"
    );
    // Half the receipt is with the gateway. The client leaves, and then the rest comes.
    drop(client);
    tokio::time::sleep(Duration::from_millis(150)).await;
    release.notify_one();
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(record.api_format, ApiFormat::HiggsfieldGenerate);
    assert_eq!(record.job_id.as_deref(), Some(JOB));
    assert!(record.job_pending);
    assert_eq!(record.stop_reason.as_deref(), Some("queued"));
    assert_eq!(record.outcome, Outcome::Completed, "Higgsfield answered");
    assert_eq!(fx.proxy.ctx.inflight_count(), 0);
}

/// A status read whose client hangs up before the answer has come is carried to its end all the same: what
/// it says of the job reaches the row, the exchange is recorded and nothing is left in flight.
#[tokio::test]
async fn a_status_read_whose_client_hangs_up_still_ends_the_job() {
    let (mut fx, _store, _dir) = stored(unpriced()).await;
    let submission = fx.submit().await;
    fx.higgsfield.will_say(&["completed"]);
    let release = Arc::new(tokio::sync::Notify::new());
    *fx.higgsfield.stall.lock().unwrap() = Some(release.clone());
    let client = connect_and_send(
        &fx.proxy.url,
        format!(
            "GET /higgsfield/requests/{JOB}/status HTTP/1.1\r\nHost: gateway\r\nAuthorization: {KEY}\r\n\r\n"
        ),
    )
    .await;
    asked_times(&fx.higgsfield, 2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(client);
    tokio::time::sleep(Duration::from_millis(150)).await;
    release.notify_one();
    let (row, change) = next_update(&mut fx.updates).await;
    assert_eq!(change, RecordChange::JobFinished);
    assert_eq!(row.id, submission.id);
    assert_eq!(row.stop_reason.as_deref(), Some("completed"));
    let read = next_record(&mut fx.proxy.events).await;
    assert_eq!(read.job_id.as_deref(), Some(JOB));
    assert_eq!(read.api_format, ApiFormat::Passthrough);
    assert_eq!(fx.proxy.ctx.inflight_count(), 0);
}

/// A submission whose client goes before Higgsfield has answered is dropped like any other call and
/// recorded as the client's abort. Nothing came back to name a job, so the row is not one: Higgsfield may
/// have accepted the generation all the same, and the gateway does not claim to know. No estimate is
/// asked for it.
#[tokio::test]
async fn a_submission_abandoned_before_higgsfield_answers_is_the_clients_abort_and_no_job() {
    let backend = slow_backend(Duration::from_millis(1500));
    let asked = Arc::new(AtomicUsize::new(0));
    let asked2 = asked.clone();
    let counted = backend.router.layer(axum::middleware::from_fn(
        move |req: Request, next: axum::middleware::Next| {
            let asked = asked2.clone();
            async move {
                asked.fetch_add(1, Ordering::SeqCst);
                next.run(req).await
            }
        },
    ));
    let mut proxy = spawn_proxy(
        counted,
        Options {
            backend: Backend::Higgsfield,
            ..Default::default()
        },
    )
    .await;
    let body = r#"{"prompt":"a lighthouse"}"#;
    let client = send_and_hold(
        &proxy.url,
        format!(
            "POST /z-image/turbo HTTP/1.1\r\nHost: gateway\r\nAuthorization: {KEY}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    )
    .await;
    backend.asked.notified().await;
    drop(client);
    let record = next_record(&mut proxy.events).await;
    assert_eq!(record.backend, Backend::Higgsfield);
    assert_eq!(record.api_format, ApiFormat::HiggsfieldGenerate);
    assert_eq!(record.model_requested.as_deref(), Some("z-image/turbo"));
    assert_eq!(record.outcome, Outcome::ClientAborted);
    assert_eq!(record.status, None);
    assert_eq!(record.job_id, None, "no receipt came to name one");
    assert!(!record.job_pending);
    assert_eq!(record.actual_cost_usd, None);
    assert_eq!(proxy.ctx.inflight_count(), 0);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        asked.load(Ordering::SeqCst),
        1,
        "the submission and nothing after it: no estimate for a request with no receipt"
    );
    assert!(!backend.finished.load(Ordering::SeqCst));
}

/// A refusal is another matter than an answer. Higgsfield's refusal of a parameter carries the value it
/// refused, which is the client's text, so an error answer of its goes to the scan like any backend's;
/// only what it answers to a request it accepted is left out.
#[tokio::test]
async fn a_refusal_from_higgsfield_is_scanned_though_its_answers_are_not() {
    let watching = Arc::new(Watching::default());
    let mut fx = unified(Options {
        scanner: Some(watching.clone()),
        ..unpriced()
    })
    .await;
    let refusal = json!({"detail": [{
        "type": "string_too_long",
        "loc": ["body", "prompt"],
        "msg": "String should have at most 800 characters",
        "input": "a long prompt that the client sent",
    }]});
    fx.higgsfield
        .answer_next(StatusCode::UNPROCESSABLE_ENTITY, refusal.clone());
    let resp = fx
        .post(
            "/higgsfield/z-image/turbo",
            r#"{"prompt":"a long prompt that the client sent"}"#,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body, refusal, "the client gets Higgsfield's answer");
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(
        record.error_summary.as_deref(),
        Some("prompt: String should have at most 800 characters")
    );
    assert_eq!(
        *watching.answers.lock().unwrap(),
        [(Backend::Higgsfield, refusal.to_string())],
        "the refusal was scanned"
    );

    // The receipt of a request it accepts is still not.
    let _ = fx.submit().await;
    assert_eq!(watching.answers.lock().unwrap().len(), 1);
}
