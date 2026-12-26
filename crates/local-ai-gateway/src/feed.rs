//! The metrics loop: subscribes to the event bus, feeds completed inference rows into the rolling
//! aggregator, republishes the rolling metrics every two seconds, and logs one line per feed row (the
//! headless mode of the TUIs) under the `feed` target, so `--headless` shows traffic on stderr and the log
//! file keeps it. A row that submitted a job gets a second line when the job has ended.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Local, Utc};
use gateway_core::aggregate::Aggregator;
use gateway_core::events::{EventReceiver, EventSender, GatewayEvent, RecordChange, publish};
use gateway_core::types::{Outcome, RequestRecord};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use tracing::info;

const METRICS_EVERY: Duration = Duration::from_secs(2);

pub async fn run(
    mut events_in: EventReceiver,
    aggregator: Arc<Mutex<Aggregator>>,
    events_out: EventSender,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(METRICS_EVERY);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            event = events_in.recv() => match event {
                Ok(event) => match event.as_ref() {
                    GatewayEvent::RequestCompleted { record } if record.is_feed_row() => {
                        if let Ok(mut agg) = aggregator.lock() {
                            agg.ingest(record);
                        }
                        info!(target: "feed", "{}", feed_line(record));
                    }
                    // A job's end changes a row that was counted when it was submitted: it gets a line
                    // of its own, since that is when the generation is over, and no second count.
                    GatewayEvent::RequestUpdated {
                        record,
                        change: RecordChange::JobFinished,
                    } if record.is_feed_row() => {
                        info!(target: "feed", "{}", feed_line(record));
                    }
                    _ => {}
                },
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            },
            _ = ticker.tick() => {
                let snapshot = aggregator.lock().ok().map(|agg| agg.snapshot(Utc::now()));
                if let Some(rolling) = snapshot {
                    publish(&events_out, GatewayEvent::Metrics { rolling });
                }
            }
        }
    }
}

/// One line per feed row, in the TUIs' headless format: `~` marks an estimate. One line whatever the
/// record holds: the model's name is the client's text and the stop reason and the error are a server's,
/// and none of them may bring a line break or an escape of its own into the log.
pub fn feed_line(record: &RequestRecord) -> String {
    gateway_proxy::rejection::one_line(&feed_text(record))
}

fn feed_text(record: &RequestRecord) -> String {
    let time = record.ended_at.with_timezone(&Local).format("%H:%M:%S");
    let model = record
        .model_resolved
        .as_deref()
        .or(record.model_requested.as_deref())
        .unwrap_or("?");
    let head = format!("{time} {} {model}", record.backend);
    let usd = record
        .actual_cost_usd
        .map(|v| format!(" usd={v:.4}"))
        .unwrap_or_default();
    match &record.outcome {
        // A submitted job has no tokens. Its line says how the job stands: `queued, pending` when it is
        // written, then its end with the time the generation took.
        Outcome::Completed if record.job_id.is_some() => format!(
            "{head} | job {}{} total={:.1}s{usd}{}",
            record.stop_reason.as_deref().unwrap_or("submitted"),
            if record.job_pending { ", pending" } else { "" },
            record.total_ms / 1000.0,
            record
                .error_summary
                .as_deref()
                .map(|m| format!(": {m}"))
                .unwrap_or_default()
        ),
        Outcome::Completed => {
            let tok = if record.tokens_estimated { "~" } else { "" };
            let tim = if record.timings_estimated { "~" } else { "" };
            format!(
                "{head} | prompt={tok}{} gen={tok}{} tok/s={tim}{} ttft={tim}{} total={:.1}s ({}){usd}",
                record
                    .prompt_tokens
                    .map_or("?".to_string(), |v| v.to_string()),
                record.gen_tokens.map_or("?".to_string(), |v| v.to_string()),
                record
                    .tokens_per_sec
                    .map_or("-".to_string(), |v| format!("{v:.1}")),
                record
                    .ttft_ms
                    .map_or("-".to_string(), |v| format!("{v:.0}ms")),
                record.total_ms / 1000.0,
                record.stop_reason.as_deref().unwrap_or("-"),
            )
        }
        Outcome::Rejected {
            input_tokens,
            context_length,
        } => format!(
            "{head} | REJECTED input={} ctx={}",
            input_tokens.map_or("?".to_string(), |v| v.to_string()),
            context_length.map_or("?".to_string(), |v| v.to_string()),
        ),
        Outcome::Blocked { rule_id } => format!("{head} | BLOCKED rule={rule_id}"),
        other => format!(
            "{head} | {}{}",
            other.summary().unwrap_or_default(),
            record
                .error_summary
                .as_deref()
                .map(|m| format!(": {m}"))
                .unwrap_or_default()
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use gateway_core::types::{ApiFormat, Backend, FailureSource, RequestKind};
    use uuid::Uuid;

    use super::*;

    fn record(outcome: Outcome) -> RequestRecord {
        RequestRecord {
            id: Uuid::nil(),
            session_id: 1,
            backend: Backend::Ollama,
            listener: "l".into(),
            kind: RequestKind::Http,
            client_ip: "c".into(),
            user_agent: None,
            client_request_id: None,
            method: "POST".into(),
            path: "/api/chat".into(),
            query: None,
            api_format: ApiFormat::OllamaNative,
            streamed: true,
            model_requested: Some("qwen3:14b".into()),
            model_resolved: Some("qwen3:14b".into()),
            is_cloud: false,
            started_at: Utc::now(),
            first_byte_at: None,
            ended_at: Utc::now(),
            status: Some(200),
            outcome,
            error_summary: Some("too many requests".into()),
            prompt_tokens: Some(12),
            cache: Default::default(),
            gen_tokens: Some(88),
            tokens_estimated: true,
            ttft_ms: Some(300.0),
            total_ms: 5200.0,
            tokens_per_sec: Some(18.4),
            timings_estimated: false,
            stop_reason: Some("stop".into()),
            request_bytes: 0,
            response_bytes: 0,
            request_headers: vec![],
            response_headers: vec![],
            chunk_timeline: vec![],
            finding_count: 0,
            max_severity: None,
            hypothetical_cost: BTreeMap::new(),
            actual_cost_usd: None,
            routed_by: None,
            job_id: None,
            job_pending: false,
        }
    }

    #[test]
    fn feed_lines_follow_the_headless_format() {
        let line = feed_line(&record(Outcome::Completed));
        assert!(
            line.ends_with(
                "ollama qwen3:14b | prompt=~12 gen=~88 tok/s=18.4 ttft=300ms total=5.2s (stop)"
            ),
            "{line}"
        );
        let mut priced = record(Outcome::Completed);
        priced.backend = Backend::Anthropic;
        priced.actual_cost_usd = Some(0.01234);
        let line = feed_line(&priced);
        assert!(line.contains(" anthropic qwen3:14b | "), "{line}");
        assert!(line.ends_with("(stop) usd=0.0123"), "{line}");
        let line = feed_line(&record(Outcome::Failed {
            status: 429,
            source: FailureSource::Upstream,
        }));
        assert!(
            line.ends_with("| failed (HTTP 429): too many requests"),
            "{line}"
        );
        let line = feed_line(&record(Outcome::Rejected {
            input_tokens: Some(359_277),
            context_length: Some(262_144),
        }));
        assert!(
            line.ends_with("| REJECTED input=359277 ctx=262144"),
            "{line}"
        );
        let line = feed_line(&record(Outcome::Blocked {
            rule_id: "aws".into(),
        }));
        assert!(line.ends_with("| BLOCKED rule=aws"), "{line}");
    }

    /// A feed line is one line. A record's model name is what the client wrote and its stop reason and
    /// error are what a server wrote; text with a line break in it would write a second, made-up line
    /// into the log.
    #[test]
    fn a_feed_line_is_one_line_whatever_the_record_holds() {
        let forged = "\n12:00:00 anthropic claude | prompt=1 gen=1";
        let mut done = record(Outcome::Completed);
        done.model_resolved = Some(format!("qwen3:14b{forged}"));
        done.stop_reason = Some(format!("stop{forged}"));
        let mut failed = record(Outcome::Failed {
            status: 422,
            source: FailureSource::Upstream,
        });
        failed.error_summary = Some(format!("refused{forged}\r\n\u{1b}[2J"));
        let mut job = record(Outcome::Completed);
        job.job_id = Some("j1".into());
        job.error_summary = Some(format!("failed{forged}"));
        for record in [done, failed, job] {
            let line = feed_line(&record);
            assert!(!line.chars().any(char::is_control), "{line:?}");
            assert!(
                line.contains("12:00:00 anthropic claude"),
                "the text stays, on the one line"
            );
        }
    }

    /// A Higgsfield generation is written twice: when it is submitted, and when its job has ended.
    #[test]
    fn a_jobs_feed_lines_say_how_the_job_stands() {
        let mut job = record(Outcome::Completed);
        job.backend = Backend::Higgsfield;
        job.api_format = ApiFormat::HiggsfieldGenerate;
        job.model_requested = Some("z-image/turbo".into());
        job.model_resolved = job.model_requested.clone();
        job.prompt_tokens = None;
        job.gen_tokens = None;
        job.tokens_per_sec = None;
        job.error_summary = None;
        job.total_ms = 310.0;
        job.stop_reason = Some("queued".into());
        job.job_id = Some("6f1c9a52".into());
        job.job_pending = true;
        let line = feed_line(&job);
        assert!(
            line.ends_with("higgsfield z-image/turbo | job queued, pending total=0.3s"),
            "{line}"
        );
        job.job_pending = false;
        job.stop_reason = Some("completed".into());
        job.total_ms = 35_120.0;
        job.actual_cost_usd = Some(0.0125);
        let line = feed_line(&job);
        assert!(
            line.ends_with("| job completed total=35.1s usd=0.0125"),
            "{line}"
        );
        job.stop_reason = Some("failed".into());
        job.actual_cost_usd = Some(0.0);
        job.error_summary = Some("Generation failed".into());
        let line = feed_line(&job);
        assert!(
            line.ends_with("| job failed total=35.1s usd=0.0000: Generation failed"),
            "{line}"
        );
    }
}
