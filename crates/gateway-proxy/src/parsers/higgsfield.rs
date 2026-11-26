//! Higgsfield's answer to a generation submission: one small JSON object, a receipt rather than a result
//! (`{"status": "queued", "request_id": "…", "status_url": "…", "cancel_url": "…"}`). There are no tokens
//! and no reply text in it; the status is kept as the stop reason, which is where a generation's state is
//! shown, and the request id as the record's job, pending until a status says it ended. The result
//! arrives later on the request's status URL.

use super::{Parsed, StreamParser, WallClock};
use crate::higgsfield::{ANSWER_CAP, JobAnswer};

#[derive(Debug, Default)]
pub struct SubmitParser {
    buf: Vec<u8>,
    overflow: bool,
}

impl SubmitParser {
    pub fn new() -> Self {
        Self::default()
    }
}

impl StreamParser for SubmitParser {
    fn push(&mut self, chunk: &[u8]) {
        if self.buf.len() + chunk.len() <= ANSWER_CAP {
            self.buf.extend_from_slice(chunk);
        } else {
            self.overflow = true;
        }
    }

    fn take_text_deltas(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// A receipt is all of a piece: there is no job to record until the whole object has arrived. A client
    /// that hangs up while it is arriving has submitted its generation all the same, so the driver reads
    /// on for the rest of it, as it does for a language model's usage frame.
    fn awaiting_trailer(&self) -> bool {
        !self.overflow && serde_json::from_slice::<serde_json::Value>(&self.buf).is_err()
    }

    fn finalize(self: Box<Self>, wall: &WallClock) -> Option<Parsed> {
        if self.overflow {
            return None;
        }
        let answer = JobAnswer::read(&self.buf)?;
        Some(
            Parsed {
                job_pending: answer.is_pending(),
                stop_reason: answer.status,
                job_id: answer.request_id,
                ..Default::default()
            }
            .with_wall_timings(wall, false),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsers::parse_all;

    const RECEIPT: &[u8] = br#"{"status":"queued","request_id":"6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11","status_url":"https://api.higgsfield.ai/requests/6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11/status","cancel_url":"https://api.higgsfield.ai/requests/6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11/cancel"}"#;

    #[test]
    fn a_receipt_gives_its_status_as_the_stop_reason_and_no_counts() {
        for chunk in [1, 7, 64, 4096] {
            let parsed = parse_all(Box::new(SubmitParser::new()), RECEIPT, chunk).unwrap();
            assert_eq!(
                parsed.stop_reason.as_deref(),
                Some("queued"),
                "chunk {chunk}"
            );
            assert_eq!(parsed.prompt_tokens, None);
            assert_eq!(parsed.gen_tokens, None);
            assert_eq!(parsed.tokens_per_sec, None);
            assert_eq!(
                parsed.job_id.as_deref(),
                Some("6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11")
            );
            assert!(parsed.job_pending, "queued: the result is still to come");
            assert_eq!(parsed.ttft_ms, None, "nothing streams");
            assert_eq!(parsed.model, None, "the model is the request's path");
            assert_eq!(parsed.in_stream_error, None);
            assert!(parsed.text.is_empty());
            assert!(parsed.timings_estimated);
            assert!(parsed.total_ms > 0.0);
        }
    }

    /// The receipts Higgsfield sent on 2026-11-26: for a submission, and for the same submission sent
    /// again under its `Idempotency-Key` after the generation had completed. The second still says
    /// `queued` and names the first request, as its reference warns.
    #[test]
    fn the_captured_receipts_name_their_job_and_say_it_is_queued() {
        for (receipt, job) in [
            (
                &include_bytes!("../../../../fixtures/higgsfield/submit-receipt.json")[..],
                "01a2192b-aade-787e-88bd-9e1898ac3bd7",
            ),
            (
                &include_bytes!("../../../../fixtures/higgsfield/submit-replay-receipt.json")[..],
                "01a2192e-35cc-75da-b5e4-b76569dd28e8",
            ),
        ] {
            for chunk in [1, 64, 4096] {
                let parsed = parse_all(Box::new(SubmitParser::new()), receipt, chunk).unwrap();
                assert_eq!(parsed.stop_reason.as_deref(), Some("queued"));
                assert_eq!(parsed.job_id.as_deref(), Some(job));
                assert!(parsed.job_pending);
                assert!(parsed.text.is_empty());
                assert_eq!(parsed.prompt_tokens, None);
            }
        }
        // A refusal is no receipt and names no job.
        let refusal = &include_bytes!("../../../../fixtures/higgsfield/400-not-one-of.json")[..];
        let parsed = parse_all(Box::new(SubmitParser::new()), refusal, 64).unwrap();
        assert_eq!(parsed.job_id, None);
        assert_eq!(parsed.stop_reason, None);
        assert!(!parsed.job_pending);
    }

    /// What the driver asks when the client has hung up: is there more of this answer worth reading? Of
    /// a receipt, all of it, until the object is whole.
    #[test]
    fn a_receipt_is_awaited_until_it_is_whole() {
        let mut parser = SubmitParser::new();
        assert!(parser.awaiting_trailer(), "nothing has arrived");
        let (first, rest) = RECEIPT.split_at(RECEIPT.len() / 2);
        parser.push(first);
        assert!(parser.awaiting_trailer(), "half a receipt names no job");
        parser.push(rest);
        assert!(!parser.awaiting_trailer(), "the receipt is whole");

        let mut too_long = SubmitParser::new();
        too_long.push(&vec![b'x'; ANSWER_CAP + 1]);
        assert!(
            !too_long.awaiting_trailer(),
            "an answer past the cap is not read, so there is nothing to wait for"
        );
    }

    #[test]
    fn anything_but_a_json_object_is_no_receipt() {
        assert!(parse_all(Box::new(SubmitParser::new()), b"", 5).is_none());
        assert!(parse_all(Box::new(SubmitParser::new()), b"<html>", 5).is_none());
        assert!(parse_all(Box::new(SubmitParser::new()), b"[1,2]", 5).is_none());
        let unknown = parse_all(Box::new(SubmitParser::new()), br#"{"ok":true}"#, 5).unwrap();
        assert_eq!(unknown.stop_reason, None, "an object without a status");
        assert_eq!(unknown.job_id, None);
        assert!(!unknown.job_pending, "no job was named");
        // A repeated submission can be answered with a request that has already ended.
        let ended = parse_all(
            Box::new(SubmitParser::new()),
            br#"{"status":"completed","request_id":"r1"}"#,
            5,
        )
        .unwrap();
        assert_eq!(ended.job_id.as_deref(), Some("r1"));
        assert!(!ended.job_pending);
        let mut big = br#"{"status":"queued","pad":""#.to_vec();
        big.extend(std::iter::repeat_n(b'x', ANSWER_CAP));
        big.extend_from_slice(br#""}"#);
        assert!(
            parse_all(Box::new(SubmitParser::new()), &big, 4096).is_none(),
            "an answer past the cap is not read"
        );
    }
}
