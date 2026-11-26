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

use serde_json::Value;

use crate::http::MAX_MODEL_NAME;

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
}
