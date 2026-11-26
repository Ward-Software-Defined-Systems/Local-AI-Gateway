//! What is Higgsfield's own. Its API (`https://docs.higgsfield.ai/docs/`) is not a language model API:
//!
//! - a generation is submitted to the model's own endpoint, `POST /{endpoint id}`, so the model is the
//!   path (`xai/grok-imagine-image-2.0`, `higgsfield-ai/soul/v2/standard`) and the body carries no `model`;
//! - the answer comes at once and is a receipt, `{"status": "queued", "request_id", "status_url",
//!   "cancel_url"}`; the result is read later from `GET /requests/{id}/status`;
//! - an error is `{"detail": …}`, where the detail is a string, a list of validation items or an object
//!   with a `code` and a `message`.
//!
//! The pipeline asks this module what a path is and what an answer says; everything else about a
//! Higgsfield request (the scan, the capture, the forwarding with the client's own key) is the pipeline's
//! ordinary work.
//!
//! One thing here is unlike the rest of the gateway: an answer is changed on its way to the client. The
//! receipt names its `status_url` and `cancel_url` on the API's own origin, and a client that follows them
//! (the official SDKs do) would ask Higgsfield directly from then on, so the gateway would never see the
//! result. `rewrite_job_urls` moves the two URLs to the address the client used. It is a switch of the
//! backend (`rewrite_job_urls`), and nothing else in an answer is touched.

use std::pin::Pin;

use axum::http::{HeaderMap, header};
use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt, stream};
use gateway_core::types::Backend;
use serde_json::Value;

use crate::http::MAX_MODEL_NAME;
use crate::pipeline::RequestMeta;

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
pub fn endpoint_id(path: &str) -> Option<&str> {
    let id = path.trim_matches('/');
    if id.len() > MAX_MODEL_NAME || id.chars().any(char::is_control) {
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

/// What an answer of the API says about a request: the submission's receipt and a status read share the
/// shape.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JobAnswer {
    /// `queued`, `in_progress`, `completed`, `failed`, `nsfw`, `canceled`, or a word the API adds later.
    pub status: Option<String>,
    /// The request's id, which its status and cancel paths carry.
    pub request_id: Option<String>,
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

/// The address to move an answer's job URLs to, when this answer is to be rewritten: a Higgsfield target
/// with the switch on, a client address that could be read from the request, and a body in the clear.
pub fn rewrite_target<'a>(meta: &'a RequestMeta, response_headers: &HeaderMap) -> Option<&'a str> {
    let encoded = response_headers
        .get(header::CONTENT_ENCODING)
        .is_some_and(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"));
    (meta.backend == Backend::Higgsfield && meta.flags.rewrite_job_urls && !encoded)
        .then_some(meta.client_base.as_deref())
        .flatten()
}

/// An answer with its `status_url` and `cancel_url` moved from the API's origin (`upstream`) to
/// `client_base`: `https://api.higgsfield.ai/requests/{id}/status` becomes
/// `https://gateway.lan:4000/higgsfield/requests/{id}/status`. `None` when there is nothing to move: the
/// body is not a JSON object, names neither URL, or names them on another origin (those are left alone,
/// and the client reaches them directly).
///
/// The new value replaces the old one where it stands in the text, so every other byte of the answer is
/// the upstream's. Only when the old value is not there verbatim (a server that escapes `/`) is the object
/// written out again.
pub fn rewrite_job_urls(body: &[u8], upstream: &str, client_base: &str) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(body).ok()?;
    let value: Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    let moved: Vec<(&str, &str, String)> = ["status_url", "cancel_url"]
        .into_iter()
        .filter_map(|field| {
            let named = object.get(field)?.as_str()?;
            Some((field, named, moved_url(named, upstream, client_base)?))
        })
        .collect();
    if moved.is_empty() {
        return None;
    }
    let mut rewritten = text.to_string();
    let mut verbatim = true;
    for (_, old, new) in &moved {
        let (Ok(old), Ok(new)) = (serde_json::to_string(old), serde_json::to_string(new)) else {
            return None;
        };
        if rewritten.contains(&old) {
            rewritten = rewritten.replace(&old, &new);
        } else {
            verbatim = false;
            break;
        }
    }
    if verbatim {
        return Some(rewritten.into_bytes());
    }
    let mut object = object.clone();
    for (field, _, new) in moved {
        object.insert(field.to_string(), Value::String(new));
    }
    serde_json::to_vec(&Value::Object(object)).ok()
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

    /// A server that escapes `/` in its strings: the value is not in the text verbatim, so the object is
    /// written out again with the two fields replaced. The answer says the same thing.
    #[test]
    fn an_escaped_url_is_moved_by_writing_the_object_again() {
        let escaped = r#"{"status":"queued","status_url":"https:\/\/api.higgsfield.ai\/requests\/r1\/status","request_id":"r1"}"#;
        let moved: Value = serde_json::from_str(&rewritten(escaped).unwrap()).unwrap();
        assert_eq!(
            moved,
            serde_json::json!({
                "status": "queued",
                "status_url": "https://gateway.lan:4000/higgsfield/requests/r1/status",
                "request_id": "r1",
            })
        );
    }
}
