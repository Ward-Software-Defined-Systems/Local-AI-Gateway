//! End-to-end store tests: write through the writer task, read through the pool.

use std::collections::BTreeMap;

use chrono::{Duration, Utc};
use uuid::Uuid;

use super::read::{self, FindingFilter, RequestFilter, SeriesMetric, SeriesQuery};
use super::retention::RetentionPolicy;
use super::{JobUpdate, open, open_writer_connection, rows, temp_db_path};
use crate::types::{
    Alert, AlertKind, ApiFormat, Backend, BackendGroup, Body, CacheTokens, Direction, DlpAction,
    FailureSource, Finding, FindingCategory, HardwareSample, ModelInfo, ModelState, Outcome,
    ProcStats, RequestKind, RequestRecord, Severity,
};

const PROMPT: &str = r#"{"messages":[{"role":"user","content":"my key is AKIAIOSFODNN7EXAMPLE"}]}"#;

fn record(
    session_id: i64,
    backend: Backend,
    api_format: ApiFormat,
    outcome: Outcome,
    ended_ago_ms: i64,
) -> RequestRecord {
    // The store keeps milliseconds; build the record at that precision so it round-trips exactly.
    let ended = rows::from_ms(rows::ms(Utc::now() - Duration::milliseconds(ended_ago_ms)));
    RequestRecord {
        id: Uuid::now_v7(),
        session_id,
        backend,
        listener: "127.0.0.1:11435".into(),
        kind: RequestKind::Http,
        client_ip: "10.0.0.7".into(),
        user_agent: Some("curl/8".into()),
        client_request_id: None,
        method: "POST".into(),
        path: "/v1/chat/completions".into(),
        query: None,
        api_format,
        streamed: true,
        model_requested: Some("qwen3:14b".into()),
        model_resolved: Some("qwen3:14b".into()),
        is_cloud: false,
        started_at: ended - Duration::milliseconds(1200),
        first_byte_at: Some(ended - Duration::milliseconds(900)),
        ended_at: ended,
        status: Some(match &outcome {
            Outcome::Failed { status, .. } => *status,
            _ => 200,
        }),
        outcome,
        error_summary: None,
        prompt_tokens: Some(11),
        cache: CacheTokens {
            read: Some(6),
            write: Some(3),
            write_long: Some(1),
        },
        gen_tokens: Some(5),
        tokens_estimated: false,
        ttft_ms: Some(300.0),
        total_ms: 1200.0,
        tokens_per_sec: Some(18.5),
        timings_estimated: true,
        stop_reason: Some("stop".into()),
        request_bytes: 120,
        response_bytes: 340,
        request_headers: vec![("content-type".into(), "application/json".into())],
        response_headers: vec![("content-type".into(), "text/event-stream".into())],
        chunk_timeline: vec![(300, 80), (650, 120), (1200, 140)],
        finding_count: 0,
        max_severity: None,
        hypothetical_cost: BTreeMap::from([("claude-fable-5-1".to_string(), 0.00036)]),
        actual_cost_usd: None,
        routed_by: None,
        job_id: None,
        job_pending: false,
    }
}

/// Returns once everything sent to the writer so far is committed. `persist_request` only queues its
/// write, which is what the proxy needs of it, so a test that reads next would race the writer's thread:
/// it asks for a reply first, and a reply comes after the commit.
async fn committed(store: &super::Store) {
    store.writer.checkpoint().await.unwrap();
}

#[tokio::test]
async fn cloud_spend_and_group_scopes_separate_the_providers_from_the_local_servers() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&temp_db_path(&dir)).await.unwrap();
    let session = store.writer.start_session("0.1.0-test").await.unwrap();
    let mut priced = record(
        session,
        Backend::Anthropic,
        ApiFormat::AnthropicMessages,
        Outcome::Completed,
        10,
    );
    priced.is_cloud = true;
    priced.actual_cost_usd = Some(0.25);
    let mut unpriced = record(
        session,
        Backend::Anthropic,
        ApiFormat::AnthropicMessages,
        Outcome::Completed,
        20,
    );
    unpriced.is_cloud = true;
    let mut gemini = record(
        session,
        Backend::Gemini,
        ApiFormat::GeminiGenerate,
        Outcome::Completed,
        30,
    );
    gemini.is_cloud = true;
    gemini.actual_cost_usd = Some(1.5);
    let mut gemini_failed = record(
        session,
        Backend::Gemini,
        ApiFormat::GeminiGenerate,
        Outcome::Failed {
            status: 429,
            source: FailureSource::Upstream,
        },
        40,
    );
    gemini_failed.is_cloud = true;
    let local = record(
        session,
        Backend::Ollama,
        ApiFormat::OllamaNative,
        Outcome::Completed,
        50,
    );
    for rec in [&priced, &unpriced, &gemini, &gemini_failed, &local] {
        store
            .writer
            .persist_request(rec.clone(), Vec::new(), Vec::new())
            .await
            .unwrap();
    }
    committed(&store).await;
    let from = Utc::now() - Duration::hours(1);
    let to = Utc::now() + Duration::hours(1);
    let spend = store
        .reads
        .run(move |c| read::cloud_spend(c, from, to))
        .await
        .unwrap();
    assert_eq!(spend.len(), 2, "{spend:?}");
    let anthropic = &spend[0];
    assert_eq!(anthropic.backend, Backend::Anthropic);
    assert_eq!(anthropic.requests, 2);
    assert_eq!(anthropic.unpriced, 1);
    assert_eq!(anthropic.spend_usd, 0.25);
    assert_eq!(anthropic.prompt_tokens, 22);
    assert_eq!(
        (anthropic.cache_read_tokens, anthropic.cache_write_tokens),
        (12, 6),
        "of the 22"
    );
    let gemini_row = &spend[1];
    assert_eq!(gemini_row.backend, Backend::Gemini);
    assert_eq!(gemini_row.requests, 1, "failed requests do not count");
    assert_eq!(gemini_row.spend_usd, 1.5);

    let (cloud_prompt, _) = store
        .reads
        .run(move |c| read::token_totals(c, from, to, None, Some(BackendGroup::Cloud)))
        .await
        .unwrap();
    assert_eq!(
        cloud_prompt, 33,
        "three completed cloud requests at 11 prompt tokens"
    );
    let (local_prompt, _) = store
        .reads
        .run(move |c| read::token_totals(c, from, to, None, Some(BackendGroup::Local)))
        .await
        .unwrap();
    assert_eq!(local_prompt, 11);
    let page = store
        .reads
        .run(|c| {
            read::list_requests(
                c,
                &RequestFilter {
                    group: Some(BackendGroup::Cloud),
                    limit: 10,
                    ..RequestFilter::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(page.items.len(), 4);
    assert!(
        page.items
            .iter()
            .all(|r| r.record.backend.is_cloud_provider())
    );
    let activity = store
        .reads
        .run(move |c| read::activity_since(c, from))
        .await
        .unwrap();
    assert_eq!(activity.cloud_requests, 4);
    assert_eq!(activity.cloud_spend_usd, 1.75);
}

#[tokio::test]
async fn the_routing_decision_and_real_cost_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&temp_db_path(&dir)).await.unwrap();
    let session = store.writer.start_session("0.1.0-test").await.unwrap();
    let mut rec = record(
        session,
        Backend::Anthropic,
        ApiFormat::AnthropicMessages,
        Outcome::Completed,
        10,
    );
    rec.is_cloud = true;
    rec.actual_cost_usd = Some(0.0123);
    rec.routed_by = Some("alias".into());
    store
        .writer
        .persist_request(rec.clone(), Vec::new(), Vec::new())
        .await
        .unwrap();
    committed(&store).await;
    let id = rec.id;
    let detail = store
        .reads
        .run(move |c| read::get_request(c, id))
        .await
        .unwrap()
        .expect("stored");
    assert_eq!(detail.record, rec);
    let page = store
        .reads
        .run(|c| {
            read::list_requests(
                c,
                &RequestFilter {
                    backend: Some(Backend::Anthropic),
                    limit: 10,
                    ..RequestFilter::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].record.routed_by.as_deref(), Some("alias"));
    assert_eq!(page.items[0].record.actual_cost_usd, Some(0.0123));
    assert_eq!(page.items[0].record.cache, rec.cache);
}

/// The dashboard and API clients read a record as one flat object, and one written before the counts were
/// kept still reads.
#[test]
fn a_records_json_has_the_cache_counts_beside_the_other_tokens() {
    let rec = record(
        1,
        Backend::Anthropic,
        ApiFormat::AnthropicMessages,
        Outcome::Completed,
        10,
    );
    let mut json = serde_json::to_value(&rec).unwrap();
    for (key, count) in [
        ("prompt_tokens", 11),
        ("cache_read_tokens", 6),
        ("cache_write_tokens", 3),
        ("cache_write_long_tokens", 1),
        ("gen_tokens", 5),
    ] {
        assert_eq!(json[key], count, "{key}");
    }
    assert_eq!(
        serde_json::from_value::<RequestRecord>(json.clone()).unwrap(),
        rec
    );
    let object = json.as_object_mut().unwrap();
    object.retain(|key, _| !key.starts_with("cache_"));
    let old = serde_json::from_value::<RequestRecord>(json).unwrap();
    assert_eq!(old.cache, CacheTokens::default());
}

/// A Higgsfield submission as the pipeline records it: a generation whose model is its endpoint and whose
/// answer named a job that is still to end. No tokens, no cost yet.
fn higgsfield_submission(session_id: i64, job: &str, ended_ago_ms: i64) -> RequestRecord {
    let mut rec = record(
        session_id,
        Backend::Higgsfield,
        ApiFormat::HiggsfieldGenerate,
        Outcome::Completed,
        ended_ago_ms,
    );
    rec.is_cloud = true;
    rec.streamed = false;
    rec.path = "/higgsfield/z-image/turbo".into();
    rec.model_requested = Some("z-image/turbo".into());
    rec.model_resolved = Some("z-image/turbo".into());
    rec.prompt_tokens = None;
    rec.cache = CacheTokens::default();
    rec.gen_tokens = None;
    rec.tokens_per_sec = None;
    rec.ttft_ms = None;
    rec.first_byte_at = None;
    rec.stop_reason = Some("queued".into());
    rec.hypothetical_cost = BTreeMap::new();
    rec.routed_by = Some("prefix".into());
    rec.job_id = Some(job.to_string());
    rec.job_pending = true;
    rec
}

#[tokio::test]
async fn a_job_and_its_pending_mark_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&temp_db_path(&dir)).await.unwrap();
    let session = store.writer.start_session("0.1.0-test").await.unwrap();
    let job = "6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11";
    let submission = higgsfield_submission(session, job, 10);
    // A status read about the same job: a passthrough row that names it and owns nothing.
    let mut poll = record(
        session,
        Backend::Higgsfield,
        ApiFormat::Passthrough,
        Outcome::Completed,
        5,
    );
    poll.method = "GET".into();
    poll.path = format!("/higgsfield/requests/{job}/status");
    poll.job_id = Some(job.to_string());
    let plain = record(
        session,
        Backend::Ollama,
        ApiFormat::OllamaNative,
        Outcome::Completed,
        1,
    );
    for rec in [&submission, &poll, &plain] {
        store
            .writer
            .persist_request(rec.clone(), Vec::new(), Vec::new())
            .await
            .unwrap();
    }
    committed(&store).await;
    for rec in [&submission, &poll, &plain] {
        let id = rec.id;
        let detail = store
            .reads
            .run(move |c| read::get_request(c, id))
            .await
            .unwrap()
            .expect("stored");
        assert_eq!(&detail.record, rec);
    }
    let page = store
        .reads
        .run(|c| {
            read::list_requests(
                c,
                &RequestFilter {
                    backend: Some(Backend::Higgsfield),
                    limit: 10,
                    ..RequestFilter::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1, "the status read is a passthrough row");
    let listed = &page.items[0].record;
    assert_eq!(listed.job_id.as_deref(), Some(job));
    assert!(listed.job_pending);
    assert_eq!(listed.stop_reason.as_deref(), Some("queued"));
    // The cloud's figures count the generation, as a request with no tokens and no rate yet.
    let from = Utc::now() - Duration::hours(1);
    let to = Utc::now() + Duration::hours(1);
    let spend = store
        .reads
        .run(move |c| read::cloud_spend(c, from, to))
        .await
        .unwrap();
    assert_eq!(spend.len(), 1, "{spend:?}");
    assert_eq!(spend[0].backend, Backend::Higgsfield);
    assert_eq!((spend[0].requests, spend[0].unpriced), (1, 1));
    assert_eq!((spend[0].prompt_tokens, spend[0].gen_tokens), (0, 0));
    assert_eq!(spend[0].spend_usd, 0.0);
}

fn body(request_id: Uuid, direction: Direction, text: &str) -> Body {
    Body {
        request_id,
        direction,
        content_type: Some("application/json".into()),
        original_bytes: text.len() as u64,
        stored_bytes: text.len() as u64,
        truncated: false,
        redacted: false,
        is_text: true,
        text: text.to_string(),
    }
}

const JOB: &str = "6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11";
const RECEIPT: &str = r#"{"status":"queued","request_id":"6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11"}"#;
const FINISHED: &str = r#"{"status":"completed","request_id":"6f1c9a52-3d1e-4c0b-9a57-2f0e8d7b4c11","images":[{"url":"https://cdn.example.com/output/lighthouse.png"}]}"#;

/// What a status read said about `JOB`, seen now.
fn job_update(status: &str, terminal: bool) -> JobUpdate {
    JobUpdate {
        backend: Backend::Higgsfield,
        job_id: JOB.to_string(),
        status: status.to_string(),
        terminal,
        charged: status == "completed",
        error: None,
        seen_at: rows::from_ms(rows::ms(Utc::now())),
        body: None,
    }
}

/// The ids of the non-passthrough rows whose stored bodies match `word`.
async fn rows_matching(store: &super::Store, word: &str) -> Vec<Uuid> {
    let word = word.to_string();
    store
        .reads
        .run(move |c| {
            read::list_requests(
                c,
                &RequestFilter {
                    limit: 10,
                    q: Some(word),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap()
        .items
        .into_iter()
        .map(|item| item.record.id)
        .collect()
}

/// A job's row follows its status and ends once: `queued`, `in_progress`, then the end, which gives the
/// row the generation's own time and puts the final answer where the receipt stood.
#[tokio::test]
async fn a_job_moves_through_its_statuses_and_ends_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&temp_db_path(&dir)).await.unwrap();
    let session = store.writer.start_session("t").await.unwrap();
    let mut submission = higgsfield_submission(session, JOB, 40_000);
    submission.actual_cost_usd = Some(0.0125);
    store
        .writer
        .persist_request(
            submission.clone(),
            vec![
                body(
                    submission.id,
                    Direction::Request,
                    r#"{"prompt":"a lighthouse"}"#,
                ),
                body(submission.id, Direction::Response, RECEIPT),
            ],
            vec![],
        )
        .await
        .unwrap();
    committed(&store).await;
    assert_eq!(rows_matching(&store, "queued").await, [submission.id]);

    let changed = store
        .writer
        .update_job(job_update("in_progress", false))
        .await
        .unwrap();
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].id, submission.id);
    assert_eq!(changed[0].stop_reason.as_deref(), Some("in_progress"));
    assert!(changed[0].job_pending);
    assert_eq!(
        (changed[0].ended_at, changed[0].total_ms),
        (submission.ended_at, submission.total_ms),
        "a status that does not end the job leaves the row's times alone"
    );
    assert_eq!(
        changed[0].request_headers, submission.request_headers,
        "the row comes back whole"
    );
    assert!(
        store
            .writer
            .update_job(job_update("in_progress", false))
            .await
            .unwrap()
            .is_empty(),
        "the same status again changes nothing"
    );

    let mut end = job_update("completed", true);
    end.body = Some(body(Uuid::nil(), Direction::Request, FINISHED));
    let changed = store.writer.update_job(end.clone()).await.unwrap();
    assert_eq!(changed.len(), 1);
    let finished = &changed[0];
    assert!(!finished.job_pending);
    assert_eq!(finished.stop_reason.as_deref(), Some("completed"));
    assert_eq!(finished.outcome, Outcome::Completed);
    assert_eq!(finished.ended_at, end.seen_at);
    assert_eq!(
        finished.total_ms,
        (rows::ms(end.seen_at) - rows::ms(submission.started_at)) as f64,
        "from the submission to the moment the end was seen"
    );
    assert!(finished.total_ms > 40_000.0, "{}", finished.total_ms);
    assert!(finished.timings_estimated);
    assert_eq!(
        finished.actual_cost_usd,
        Some(0.0125),
        "a completed job is charged"
    );
    assert_eq!(finished.started_at, submission.started_at);
    assert_eq!(finished.job_id.as_deref(), Some(JOB));

    // The final answer stands where the receipt stood, under the row's own id, and the index follows.
    let id = submission.id;
    let answer = store
        .reads
        .run(move |c| read::get_body(c, id, Direction::Response))
        .await
        .unwrap()
        .expect("an answer is stored");
    assert_eq!(answer.text, FINISHED);
    assert_eq!(answer.request_id, submission.id);
    assert_eq!(answer.direction, Direction::Response);
    assert_eq!(answer.original_bytes, FINISHED.len() as u64);
    let request = store
        .reads
        .run(move |c| read::get_body(c, id, Direction::Request))
        .await
        .unwrap()
        .expect("the prompt stays");
    assert_eq!(request.text, r#"{"prompt":"a lighthouse"}"#);
    assert_eq!(rows_matching(&store, "lighthouse").await, [submission.id]);
    assert_eq!(rows_matching(&store, "images").await, [submission.id]);
    assert!(
        rows_matching(&store, "queued").await.is_empty(),
        "the receipt is out of the index"
    );
    // A job ends once: a second read of the finished request, or a late status, changes nothing.
    for late in [
        job_update("completed", true),
        job_update("failed", true),
        job_update("in_progress", false),
    ] {
        assert!(store.writer.update_job(late).await.unwrap().is_empty());
    }
    let detail = store
        .reads
        .run(move |c| read::get_request(c, id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&detail.record, finished);
}

/// A job that failed, was refused or was canceled is not charged, whatever was estimated for it, and
/// keeps the provider's reason.
#[tokio::test]
async fn a_job_that_is_not_charged_costs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&temp_db_path(&dir)).await.unwrap();
    let session = store.writer.start_session("t").await.unwrap();
    for (job, status, estimate) in [
        ("job-failed", "failed", Some(0.0125)),
        ("job-nsfw", "nsfw", Some(0.05)),
        ("job-canceled", "canceled", None),
    ] {
        let mut submission = higgsfield_submission(session, job, 5000);
        submission.actual_cost_usd = estimate;
        store
            .writer
            .persist_request(submission.clone(), vec![], vec![])
            .await
            .unwrap();
        let mut end = job_update(status, true);
        end.job_id = job.to_string();
        end.error = (status == "failed").then(|| "Generation failed".to_string());
        let changed = store.writer.update_job(end).await.unwrap();
        assert_eq!(changed.len(), 1, "{status}");
        assert_eq!(changed[0].actual_cost_usd, Some(0.0), "{status}");
        assert_eq!(changed[0].stop_reason.as_deref(), Some(status));
        assert!(!changed[0].job_pending);
        assert_eq!(
            changed[0].outcome,
            Outcome::Completed,
            "the exchange that submitted it completed; how the job ended is its stop reason"
        );
        assert_eq!(
            changed[0].error_summary.as_deref(),
            (status == "failed").then_some("Generation failed")
        );
    }
    let from = Utc::now() - Duration::hours(1);
    let to = Utc::now() + Duration::hours(1);
    let spend = store
        .reads
        .run(move |c| read::cloud_spend(c, from, to))
        .await
        .unwrap();
    assert_eq!(
        (spend[0].requests, spend[0].unpriced, spend[0].spend_usd),
        (3, 0, 0.0)
    );
}

/// The final answer replaces a stored receipt and never adds a body: where bodies were not captured, or
/// the operator deleted them, none comes back. The row is updated all the same.
#[tokio::test]
async fn a_jobs_answer_does_not_bring_back_a_body_that_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&temp_db_path(&dir)).await.unwrap();
    let session = store.writer.start_session("t").await.unwrap();
    let submission = higgsfield_submission(session, JOB, 5000);
    store
        .writer
        .persist_request(
            submission.clone(),
            vec![
                body(submission.id, Direction::Request, "{}"),
                body(submission.id, Direction::Response, RECEIPT),
            ],
            vec![],
        )
        .await
        .unwrap();
    assert_eq!(store.writer.delete_bodies(submission.id).await.unwrap(), 2);
    let mut end = job_update("completed", true);
    end.body = Some(body(Uuid::nil(), Direction::Response, FINISHED));
    let changed = store.writer.update_job(end).await.unwrap();
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].stop_reason.as_deref(), Some("completed"));
    let id = submission.id;
    let detail = store
        .reads
        .run(move |c| read::get_request(c, id))
        .await
        .unwrap()
        .unwrap();
    assert!(detail.response_body.is_none());
    assert!(detail.request_body.is_none());
    assert!(rows_matching(&store, "lighthouse").await.is_empty());
}

/// An update finds its rows by backend and job, and only pending ones: a job this gateway did not see
/// submitted changes nothing, the rows of the calls that asked about a job are not its owner, and a
/// repeated submission (one idempotency key, two rows) ends with the job on both.
#[tokio::test]
async fn an_update_touches_the_pending_rows_of_its_own_job_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&temp_db_path(&dir)).await.unwrap();
    let session = store.writer.start_session("t").await.unwrap();
    let first = higgsfield_submission(session, JOB, 9000);
    let replay = higgsfield_submission(session, JOB, 8000);
    let other = higgsfield_submission(session, "another-job", 7000);
    let mut poll = record(
        session,
        Backend::Higgsfield,
        ApiFormat::Passthrough,
        Outcome::Completed,
        6000,
    );
    poll.job_id = Some(JOB.to_string());
    poll.stop_reason = None;
    for rec in [&first, &replay, &other, &poll] {
        store
            .writer
            .persist_request(rec.clone(), vec![], vec![])
            .await
            .unwrap();
    }
    let mut unknown = job_update("completed", true);
    unknown.job_id = "never-submitted-here".into();
    assert!(store.writer.update_job(unknown).await.unwrap().is_empty());
    let mut elsewhere = job_update("completed", true);
    elsewhere.backend = Backend::Gemini;
    assert!(store.writer.update_job(elsewhere).await.unwrap().is_empty());

    let mut changed = store
        .writer
        .update_job(job_update("completed", true))
        .await
        .unwrap();
    changed.sort_by_key(|r| r.started_at);
    assert_eq!(
        changed.iter().map(|r| r.id).collect::<Vec<_>>(),
        [first.id, replay.id]
    );
    for (id, expected) in [(other.id, &other), (poll.id, &poll)] {
        let detail = store
            .reads
            .run(move |c| read::get_request(c, id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&detail.record, expected, "untouched");
    }
}

/// A job whose end never passed through the gateway stops being pending after a day and keeps what was
/// last seen of it.
#[tokio::test]
async fn retention_releases_a_job_that_was_never_seen_to_finish() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&temp_db_path(&dir)).await.unwrap();
    let session = store.writer.start_session("t").await.unwrap();
    let mut abandoned = higgsfield_submission(session, "abandoned", 25 * 3_600_000);
    abandoned.actual_cost_usd = Some(0.0125);
    let recent = higgsfield_submission(session, "recent", 23 * 3_600_000);
    for rec in [&abandoned, &recent] {
        store
            .writer
            .persist_request(rec.clone(), vec![], vec![])
            .await
            .unwrap();
    }
    let policy = RetentionPolicy::from_config(&crate::config::CaptureConfig::default());
    let report = store
        .writer
        .run_retention(policy.clone(), Utc::now())
        .await
        .unwrap();
    assert_eq!(report.pending_jobs_released, 1);
    let id = abandoned.id;
    let released = store
        .reads
        .run(move |c| read::get_request(c, id))
        .await
        .unwrap()
        .unwrap()
        .record;
    assert!(!released.job_pending);
    assert_eq!(released.stop_reason.as_deref(), Some("queued"));
    assert_eq!(
        released.actual_cost_usd,
        Some(0.0125),
        "nothing says it was not charged"
    );
    let id = recent.id;
    let still = store
        .reads
        .run(move |c| read::get_request(c, id))
        .await
        .unwrap()
        .unwrap()
        .record;
    assert!(still.job_pending);
    let again = store
        .writer
        .run_retention(policy, Utc::now())
        .await
        .unwrap();
    assert_eq!(again.pending_jobs_released, 0);
    // A late end finds no pending row.
    let mut late = job_update("completed", true);
    late.job_id = "abandoned".into();
    assert!(store.writer.update_job(late).await.unwrap().is_empty());
}

/// The cost the stored row `id` carries.
async fn cost_of(store: &super::Store, id: Uuid) -> Option<f64> {
    store
        .reads
        .run(move |c| read::get_request(c, id))
        .await
        .unwrap()
        .unwrap()
        .record
        .actual_cost_usd
}

/// A provider's estimate arrives after the request was written, and in no fixed order with the job's
/// end. Whichever comes first, a job that is charged ends with the estimate and one that is not ends
/// with zero.
#[tokio::test]
async fn a_cost_learned_later_is_set_once_and_never_over_a_job_that_was_not_charged() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&temp_db_path(&dir)).await.unwrap();
    let session = store.writer.start_session("t").await.unwrap();
    let submit = |job: &str| higgsfield_submission(session, job, 5000);
    let end = |job: &str, status: &str| {
        let mut update = job_update(status, true);
        update.job_id = job.to_string();
        update
    };
    let persist = |rec: &RequestRecord| store.writer.persist_request(rec.clone(), vec![], vec![]);

    // The estimate, then the job completes: charged.
    let first = submit("estimate-then-completed");
    persist(&first).await.unwrap();
    let priced = store
        .writer
        .set_request_cost(first.id, 0.0125)
        .await
        .unwrap()
        .expect("the row changed");
    assert_eq!(priced.id, first.id);
    assert_eq!(priced.actual_cost_usd, Some(0.0125));
    assert!(priced.job_pending, "a cost says nothing of the job");
    assert_eq!(priced.stop_reason.as_deref(), Some("queued"));
    assert_eq!(
        store.writer.set_request_cost(first.id, 9.0).await.unwrap(),
        None,
        "a request that has a cost keeps it"
    );
    store
        .writer
        .update_job(end("estimate-then-completed", "completed"))
        .await
        .unwrap();
    assert_eq!(cost_of(&store, first.id).await, Some(0.0125));

    // The job completes, then the estimate: charged all the same.
    let late = submit("completed-then-estimate");
    persist(&late).await.unwrap();
    let ended = store
        .writer
        .update_job(end("completed-then-estimate", "completed"))
        .await
        .unwrap();
    assert_eq!(ended[0].actual_cost_usd, None, "no estimate yet");
    let priced = store
        .writer
        .set_request_cost(late.id, 0.05)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(priced.actual_cost_usd, Some(0.05));
    assert!(!priced.job_pending);

    // The estimate, then the job fails: nothing is charged.
    let refunded = submit("estimate-then-failed");
    persist(&refunded).await.unwrap();
    store
        .writer
        .set_request_cost(refunded.id, 0.0125)
        .await
        .unwrap()
        .unwrap();
    store
        .writer
        .update_job(end("estimate-then-failed", "failed"))
        .await
        .unwrap();
    assert_eq!(cost_of(&store, refunded.id).await, Some(0.0));

    // The job fails, then the estimate: the zero stands.
    let failed_first = submit("failed-then-estimate");
    persist(&failed_first).await.unwrap();
    store
        .writer
        .update_job(end("failed-then-estimate", "nsfw"))
        .await
        .unwrap();
    assert_eq!(
        store
            .writer
            .set_request_cost(failed_first.id, 0.0125)
            .await
            .unwrap(),
        None
    );
    assert_eq!(cost_of(&store, failed_first.id).await, Some(0.0));

    // A submission repeated under one idempotency key names the same job on two rows and is charged
    // once: the second row to be priced takes zero.
    let original = submit("submitted-twice");
    let replay = submit("submitted-twice");
    persist(&original).await.unwrap();
    persist(&replay).await.unwrap();
    store
        .writer
        .set_request_cost(original.id, 0.0125)
        .await
        .unwrap()
        .unwrap();
    let second = store
        .writer
        .set_request_cost(replay.id, 0.0125)
        .await
        .unwrap()
        .expect("the replay is priced too, at nothing");
    assert_eq!(second.actual_cost_usd, Some(0.0));
    assert_eq!(cost_of(&store, original.id).await, Some(0.0125));

    // A request this store does not have changes nothing.
    assert_eq!(
        store
            .writer
            .set_request_cost(Uuid::now_v7(), 1.0)
            .await
            .unwrap(),
        None
    );

    let from = Utc::now() - Duration::hours(1);
    let to = Utc::now() + Duration::hours(1);
    let spend = store
        .reads
        .run(move |c| read::cloud_spend(c, from, to))
        .await
        .unwrap();
    assert_eq!(spend.len(), 1);
    assert_eq!((spend[0].requests, spend[0].unpriced), (6, 0));
    assert!(
        (spend[0].spend_usd - (0.0125 + 0.05 + 0.0125)).abs() < 1e-12,
        "{}",
        spend[0].spend_usd
    );
}

fn finding(request_id: Uuid) -> Finding {
    Finding {
        request_id,
        direction: Direction::Request,
        rule_id: "aws-access-key-id".into(),
        category: FindingCategory::Secret,
        severity: Severity::Critical,
        location: "$.messages[0].content".into(),
        offset: Some(31),
        length: 20,
        fingerprint: "0123456789abcdef0123456789abcdef".into(),
        preview: "AKIA…MPLE".into(),
        action: DlpAction::Alert,
        created_at: Utc::now(),
    }
}

#[tokio::test]
async fn writes_are_durable_and_readable() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&temp_db_path(&dir)).await.unwrap();
    let session = store.writer.start_session("0.1.0-test").await.unwrap();
    assert_eq!(session, 1);

    let mut r1 = record(
        session,
        Backend::Ollama,
        ApiFormat::OpenAiChat,
        Outcome::Completed,
        3000,
    );
    r1.finding_count = 1;
    r1.max_severity = Some(Severity::Critical);
    store
        .writer
        .persist_request(
            r1.clone(),
            vec![
                body(r1.id, Direction::Request, PROMPT),
                body(r1.id, Direction::Response, "hello world"),
            ],
            vec![finding(r1.id)],
        )
        .await
        .unwrap();
    let r2 = record(
        session,
        Backend::LmStudio,
        ApiFormat::OpenAiChat,
        Outcome::Failed {
            status: 404,
            source: FailureSource::Upstream,
        },
        2000,
    );
    store
        .writer
        .persist_request(r2.clone(), vec![], vec![])
        .await
        .unwrap();
    let mut r3 = record(
        session,
        Backend::Ollama,
        ApiFormat::Passthrough,
        Outcome::Completed,
        1000,
    );
    r3.method = "GET".into();
    r3.path = "/api/tags".into();
    store
        .writer
        .persist_request(r3.clone(), vec![], vec![])
        .await
        .unwrap();
    // Replies come after the commit, so everything above is on disk once this returns.
    store.writer.end_session(session).await.unwrap();

    let totals = store.reads.run(read::lifetime_totals).await.unwrap();
    assert_eq!(totals.session_count, 1);
    assert_eq!(
        totals.request_count, 1,
        "only completed inference rows count"
    );
    assert_eq!((totals.prompt_tokens, totals.gen_tokens), (11, 5));

    let page = store
        .reads
        .run(|c| {
            read::list_requests(
                c,
                &RequestFilter {
                    limit: 10,
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(page.items.len(), 2, "passthrough hidden by default");
    assert_eq!(page.items[0].record.id, r2.id, "newest first");
    assert_eq!(page.items[1].record.id, r1.id);
    assert!(page.items[1].has_request_body && page.items[1].has_response_body);
    assert!(!page.items[0].has_request_body);
    assert!(page.next_cursor.is_none());
    assert!(
        page.items[1].record.request_headers.is_empty(),
        "summaries skip the heavy columns"
    );

    let all = store
        .reads
        .run(|c| {
            read::list_requests(
                c,
                &RequestFilter {
                    limit: 10,
                    include_passthrough: true,
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(all.items.len(), 3);

    let ollama = store
        .reads
        .run(|c| {
            read::list_requests(
                c,
                &RequestFilter {
                    limit: 10,
                    backend: Some(Backend::Ollama),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(ollama.items.len(), 1);
    let failed = store
        .reads
        .run(|c| {
            read::list_requests(
                c,
                &RequestFilter {
                    limit: 10,
                    outcome: Some("failed".into()),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(
        failed.items[0].record.outcome,
        Outcome::Failed {
            status: 404,
            source: FailureSource::Upstream
        }
    );
    let with_findings = store
        .reads
        .run(|c| {
            read::list_requests(
                c,
                &RequestFilter {
                    limit: 10,
                    has_findings: Some(true),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(with_findings.items.len(), 1);
    let by_model = store
        .reads
        .run(|c| {
            read::list_requests(
                c,
                &RequestFilter {
                    limit: 10,
                    model: Some("qwen3:14b".into()),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(by_model.items.len(), 2);

    let hit = store
        .reads
        .run(|c| {
            read::list_requests(
                c,
                &RequestFilter {
                    limit: 10,
                    q: Some("AKIAIOSFODNN7EXAMPLE".into()),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(hit.items.len(), 1);
    assert_eq!(hit.items[0].record.id, r1.id);
    let prefix = store
        .reads
        .run(|c| {
            read::list_requests(
                c,
                &RequestFilter {
                    limit: 10,
                    q: Some("AKIAIOSF*".into()),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(prefix.items.len(), 1, "prefix search");
    let miss = store
        .reads
        .run(|c| {
            read::list_requests(
                c,
                &RequestFilter {
                    limit: 10,
                    q: Some("zebra".into()),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    assert!(miss.items.is_empty());

    let first = store
        .reads
        .run(|c| {
            read::list_requests(
                c,
                &RequestFilter {
                    limit: 1,
                    include_passthrough: true,
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(first.items.len(), 1);
    let cursor = first.next_cursor.clone().expect("more pages");
    let second = store
        .reads
        .run(move |c| {
            read::list_requests(
                c,
                &RequestFilter {
                    limit: 1,
                    include_passthrough: true,
                    cursor: Some(cursor),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(second.items[0].record.id, r2.id);
    assert!(second.next_cursor.is_some());

    let id = r1.id;
    let detail = store
        .reads
        .run(move |c| read::get_request(c, id))
        .await
        .unwrap()
        .expect("r1 exists");
    assert_eq!(
        detail.record, r1,
        "the full record round-trips, headers and timeline included"
    );
    assert_eq!(
        detail.request_body.as_ref().unwrap().stored_bytes,
        PROMPT.len() as u64
    );
    assert!(detail.response_body.is_some());
    assert_eq!(detail.findings.len(), 1);
    assert_eq!(detail.findings[0].rule_id, "aws-access-key-id");
    assert_eq!(detail.findings[0].preview, "AKIA…MPLE");
    let response = store
        .reads
        .run(move |c| read::get_body(c, id, Direction::Response))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.text, "hello world");
    let missing = store
        .reads
        .run(|c| read::get_request(c, Uuid::nil()))
        .await
        .unwrap();
    assert!(missing.is_none());

    let (findings, next) = store
        .reads
        .run(|c| {
            read::list_findings(
                c,
                &FindingFilter {
                    limit: 10,
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].backend, Backend::Ollama);
    assert_eq!(findings[0].model.as_deref(), Some("qwen3:14b"));
    assert!(next.is_none());

    let sessions = store
        .reads
        .run(|c| read::list_sessions(c, 10))
        .await
        .unwrap();
    assert_eq!(sessions.len(), 1);
    assert!(sessions[0].ended_at.is_some());
    assert_eq!(sessions[0].app_version, "0.1.0-test");

    let alert_id = store
        .writer
        .persist_alert(Alert {
            id: 0,
            created_at: Utc::now(),
            kind: AlertKind::DlpFinding,
            severity: Severity::Critical,
            title: "secret in prompt".into(),
            detail: serde_json::json!({"rule": "aws-access-key-id"}),
            request_id: Some(r1.id),
            acknowledged_at: None,
            delivered: vec!["in_app".into()],
        })
        .await
        .unwrap();
    assert!(alert_id > 0);
    assert_eq!(store.reads.run(read::unacked_alert_count).await.unwrap(), 1);
    assert!(store.writer.ack_alert(alert_id).await.unwrap());
    assert!(
        !store.writer.ack_alert(alert_id).await.unwrap(),
        "already acknowledged"
    );
    let (alerts, _) = store
        .reads
        .run(|c| read::list_alerts(c, false, None, 10))
        .await
        .unwrap();
    assert_eq!(alerts[0].title, "secret in prompt");
    assert!(alerts[0].acknowledged_at.is_some());

    assert_eq!(store.writer.delete_bodies(r1.id).await.unwrap(), 2);
    assert!(
        store
            .reads
            .run(move |c| read::get_body(c, id, Direction::Request))
            .await
            .unwrap()
            .is_none()
    );
    let gone = store
        .reads
        .run(|c| {
            read::list_requests(
                c,
                &RequestFilter {
                    limit: 10,
                    q: Some("AKIAIOSFODNN7EXAMPLE".into()),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    assert!(gone.items.is_empty(), "the FTS index follows the delete");

    let series = store
        .reads
        .run(|c| {
            let q = SeriesQuery {
                metric: SeriesMetric::ReqPerMin,
                from: Utc::now() - Duration::hours(1),
                to: Utc::now() + Duration::hours(1),
                bucket_ms: 3_600_000,
                backend: None,
                group: None,
                model: None,
            };
            Ok(read::aggregate_series(&read::series_rows(c, &q)?, &q))
        })
        .await
        .unwrap();
    assert_eq!(
        series.iter().map(|p| p.values["requests"]).sum::<f64>(),
        2.0
    );
    let (prompt, gen_n) = store
        .reads
        .run(|c| {
            read::token_totals(
                c,
                Utc::now() - Duration::hours(1),
                Utc::now() + Duration::hours(1),
                None,
                None,
            )
        })
        .await
        .unwrap();
    assert_eq!((prompt, gen_n), (11, 5));
    assert!(store.reads.run(read::db_size_bytes).await.unwrap() > 0);
    store.writer.checkpoint().await.unwrap();
}

#[tokio::test]
async fn hardware_samples_roll_up_by_minute() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&temp_db_path(&dir)).await.unwrap();
    let base = Utc::now() - Duration::minutes(10);
    let base = base - Duration::milliseconds(base.timestamp_millis().rem_euclid(60_000));
    for (offset_s, cpu, gpu) in [
        (0, 10.0, Some(20.0)),
        (20, 30.0, None),
        (40, 50.0, Some(40.0)),
        (70, 70.0, Some(60.0)),
    ] {
        store
            .writer
            .persist_hardware(HardwareSample {
                at: base + Duration::seconds(offset_s),
                system_cpu_pct: cpu,
                mem_used_bytes: 1_000,
                mem_total_bytes: 2_000,
                mem_available_bytes: 1_000,
                lmstudio: ProcStats::default(),
                ollama: ProcStats {
                    process_count: 1,
                    cpu_pct: 5.0,
                    rss_bytes: 500,
                },
                gpu_util_pct: gpu,
                gpu_renderer_pct: None,
                gpu_tiler_pct: None,
                gpu_mem_used_bytes: Some(300),
                gpu_mem_alloc_bytes: None,
                ane_power_mw: None,
            })
            .await
            .unwrap();
    }
    committed(&store).await;

    let raw = store
        .reads
        .run(move |c| {
            read::hardware_series(
                c,
                base - Duration::minutes(1),
                base + Duration::minutes(5),
                60_000,
            )
        })
        .await
        .unwrap();
    assert_eq!(raw.len(), 2);
    assert!(
        (raw[0].cpu.unwrap() - 30.0).abs() < 1e-9,
        "average of 10, 30, 50"
    );
    assert!(
        (raw[0].gpu.unwrap() - 30.0).abs() < 1e-9,
        "average of the two GPU readings"
    );
    assert_eq!(raw[1].cpu, Some(70.0));

    let rolled = store
        .reads
        .run(move |c| {
            read::hardware_series(
                c,
                base - Duration::hours(3),
                base + Duration::minutes(5),
                60_000,
            )
        })
        .await
        .unwrap();
    assert_eq!(rolled.len(), 2, "long windows read the minute rollups");
    assert!((rolled[0].cpu.unwrap() - 30.0).abs() < 1e-9);
    assert!((rolled[0].gpu.unwrap() - 30.0).abs() < 1e-9);
    assert_eq!(rolled[0].gpu_mem, Some(300.0));
}

#[tokio::test]
async fn retention_deletes_bodies_and_passthrough_rows_but_keeps_records() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&temp_db_path(&dir)).await.unwrap();
    let session = store.writer.start_session("t").await.unwrap();
    let old = record(
        session,
        Backend::Ollama,
        ApiFormat::OpenAiChat,
        Outcome::Completed,
        10 * 86_400_000,
    );
    store
        .writer
        .persist_request(
            old.clone(),
            vec![body(old.id, Direction::Request, "ancient prompt")],
            vec![],
        )
        .await
        .unwrap();
    let fresh = record(
        session,
        Backend::Ollama,
        ApiFormat::OpenAiChat,
        Outcome::Completed,
        1000,
    );
    store
        .writer
        .persist_request(
            fresh.clone(),
            vec![body(fresh.id, Direction::Request, "fresh prompt")],
            vec![],
        )
        .await
        .unwrap();
    let mut passthrough = record(
        session,
        Backend::Ollama,
        ApiFormat::Passthrough,
        Outcome::Completed,
        2 * 86_400_000,
    );
    passthrough.path = "/api/tags".into();
    store
        .writer
        .persist_request(passthrough.clone(), vec![], vec![])
        .await
        .unwrap();

    let policy = RetentionPolicy::from_config(&crate::config::CaptureConfig::default());
    let report = store
        .writer
        .run_retention(policy, Utc::now())
        .await
        .unwrap();
    assert_eq!(report.bodies_deleted, 1);
    assert_eq!(report.passthrough_records_deleted, 1);
    assert_eq!(report.hardware_samples_deleted, 0);

    let id = old.id;
    let detail = store
        .reads
        .run(move |c| read::get_request(c, id))
        .await
        .unwrap()
        .expect("metadata stays");
    assert!(detail.request_body.is_none(), "the old body is gone");
    let fresh_id = fresh.id;
    let detail = store
        .reads
        .run(move |c| read::get_request(c, fresh_id))
        .await
        .unwrap()
        .unwrap();
    assert!(detail.request_body.is_some(), "the fresh body stays");
    let pt = passthrough.id;
    assert!(
        store
            .reads
            .run(move |c| read::get_request(c, pt))
            .await
            .unwrap()
            .is_none()
    );
    let hit = store
        .reads
        .run(|c| {
            read::list_requests(
                c,
                &RequestFilter {
                    limit: 10,
                    q: Some("ancient".into()),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    assert!(hit.items.is_empty(), "the FTS index follows retention");
}

#[test]
fn models_seen_keeps_first_seen_and_hourly_rollups_accumulate() {
    let dir = tempfile::tempdir().unwrap();
    let conn = open_writer_connection(&temp_db_path(&dir)).unwrap();
    let model = ModelInfo {
        backend: Backend::Ollama,
        id: "qwen3:14b".into(),
        kind: Some("llm".into()),
        compatibility_type: Some("gguf".into()),
        quantization: Some("Q4_K_M".into()),
        max_context_length: Some(40_960),
        loaded_context_length: None,
        state: ModelState::Loaded,
        publisher: None,
        arch: None,
        capabilities: vec![],
        size_bytes: None,
        size_vram_bytes: None,
        expires_at: None,
        remote_host: None,
    };
    let t1 = Utc::now() - Duration::hours(1);
    let t2 = Utc::now();
    rows::upsert_model_seen(&conn, &model, t1).unwrap();
    let mut unloaded = model.clone();
    unloaded.state = ModelState::NotLoaded;
    rows::upsert_model_seen(&conn, &unloaded, t2).unwrap();
    let (first, last, state): (i64, i64, String) = conn
        .query_row(
            "SELECT first_seen, last_seen, last_state FROM models_seen",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(first, t1.timestamp_millis());
    assert_eq!(last, t2.timestamp_millis());
    assert_eq!(state, "not-loaded");

    conn.execute(
        "INSERT INTO sessions (started_at, app_version) VALUES (0, 't')",
        [],
    )
    .unwrap();
    let a = record(
        1,
        Backend::Ollama,
        ApiFormat::OpenAiChat,
        Outcome::Completed,
        1000,
    );
    let mut b = record(
        1,
        Backend::Ollama,
        ApiFormat::OpenAiChat,
        Outcome::Failed {
            status: 500,
            source: FailureSource::Upstream,
        },
        500,
    );
    b.tokens_per_sec = None;
    for r in [&a, &b] {
        rows::insert_request(&conn, r).unwrap();
        rows::upsert_request_rollup(&conn, r).unwrap();
    }
    let (requests, completed, failed, tps_count): (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT requests, completed, failed, tps_count FROM request_rollups_hourly",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!((requests, completed, failed, tps_count), (2, 1, 1, 1));
}
