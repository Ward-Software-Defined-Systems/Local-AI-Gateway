//! Higgsfield end to end, through the unified listener's `/higgsfield` prefix and through a listener of
//! its own. The mock upstream speaks Higgsfield's API as its reference describes it
//! (`https://docs.higgsfield.ai/docs/`, read 2026-11-26): a submission to a model's endpoint is answered at
//! once with a request id and two URLs of the API's own origin, and the result is read from the status URL.

use std::collections::VecDeque;
use std::sync::Mutex;

use axum::response::{IntoResponse, Response};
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
/// the mock's own origin, as Higgsfield names its own; a status read takes the next word of `statuses`
/// (the last one repeats, `completed` when none was given); a cancel answers 202; an estimate a price.
/// `refusal`, when set, is what the next submission is answered with instead.
#[derive(Clone, Default)]
struct Higgsfield {
    calls: Arc<Mutex<Vec<Call>>>,
    statuses: Arc<Mutex<VecDeque<&'static str>>>,
    refusal: Arc<Mutex<Option<(StatusCode, Value)>>>,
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
            ("GET", ["requests", id, "status"]) => {
                let status = self.next_status();
                answer(StatusCode::OK, status_body(&origin, id, status))
            }
            ("POST", ["requests", _, "cancel"]) => StatusCode::ACCEPTED.into_response(),
            ("POST", ["estimate", _, ..]) => answer(StatusCode::OK, json!({"usd": "0.0125"})),
            ("POST", ["files", "generate-upload-url"]) => answer(
                StatusCode::OK,
                json!({
                    "public_url": "https://cdn.example.com/input/reference.png",
                    "upload_url": "https://storage.example.com/presigned-upload-url",
                    "content_type": "image/png",
                    "upload_headers": {"Content-Type": "image/png"},
                }),
            ),
            ("POST", [_, _, ..]) => match self.refusal.lock().unwrap().take() {
                Some((status, body)) => answer(status, body),
                None => answer(StatusCode::OK, status_body(&origin, JOB, "queued")),
            },
            _ => answer(StatusCode::NOT_FOUND, json!({"detail": "Not Found"})),
        }
    }

    fn refuse_next(&self, status: StatusCode, body: Value) {
        *self.refusal.lock().unwrap() = Some((status, body));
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

    fn last(&self) -> Call {
        self.calls().last().cloned().expect("the mock was called")
    }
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

/// The unified listener over the mock and, beside it, a local server and OpenAI, so a request that should
/// not reach either can be seen not to.
struct Fixture {
    proxy: TestProxy,
    higgsfield: Higgsfield,
    lmstudio: SeenLog,
    openai: SeenLog,
    client: reqwest::Client,
}

async fn unified(opts: Options) -> Fixture {
    let higgsfield = Higgsfield::default();
    let (lms_router, lmstudio) = recording_mock("lmstudio");
    let (openai_router, openai) = recording_mock("openai");
    let targets = BTreeMap::from([
        (
            Backend::Higgsfield,
            spawn_upstream(higgsfield.router()).await,
        ),
        (Backend::LmStudio, spawn_upstream(lms_router).await),
        (Backend::OpenAi, spawn_upstream(openai_router).await),
    ]);
    Fixture {
        proxy: start_unified(targets, RoutingTable::default(), opts),
        higgsfield,
        lmstudio,
        openai,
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
/// and what was wrong with it, not the value the client sent.
#[tokio::test]
async fn a_refused_generation_is_recorded_with_higgsfields_message() {
    let mut fx = unified(Options::default()).await;
    let refusal = json!({"detail": [{
        "type": "literal_error",
        "loc": ["body", "resolution"],
        "msg": "Input should be '1k' or '2k'",
        "input": "8k",
    }]});
    fx.higgsfield
        .refuse_next(StatusCode::UNPROCESSABLE_ENTITY, refusal.clone());
    let resp = fx
        .post(
            "/higgsfield/z-image/turbo",
            r#"{"prompt":"x","resolution":"8k"}"#,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body, refusal, "the client gets Higgsfield's answer");
    let record = next_record(&mut fx.proxy.events).await;
    assert_eq!(
        record.outcome,
        Outcome::Failed {
            status: 422,
            source: FailureSource::Upstream
        }
    );
    assert_eq!(
        record.error_summary.as_deref(),
        Some("resolution: Input should be '1k' or '2k'")
    );
    assert_eq!(record.stop_reason, None);
    assert_eq!(record.job_id, None, "a refused submission is no job");
    assert!(!record.job_pending);

    fx.higgsfield.refuse_next(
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
    assert_eq!(
        body["upload_url"],
        "https://storage.example.com/presigned-upload-url"
    );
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
