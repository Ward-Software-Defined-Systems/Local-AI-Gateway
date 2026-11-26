//! The single writer. One blocking task owns the read-write connection and applies commands in batches:
//! every command waiting in the channel (up to 64) goes into one transaction, so a burst of completions
//! costs one fsync. Replies are sent after the commit, so a reply means the row is durable. Retention and
//! checkpoints manage their own transactions and run between batches.

use std::collections::VecDeque;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, TransactionBehavior, params};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::retention::{self, RetentionPolicy, RetentionReport};
use super::rows;
use crate::types::{Alert, Backend, Body, Finding, HardwareSample, ModelInfo, RequestRecord};

pub const CHANNEL_CAPACITY: usize = 1024;
const BATCH_MAX: usize = 64;

/// What a later request said about a job, for the row of the request that submitted it. A request to an
/// asynchronous API is answered with a receipt and its result arrives on another request (a read of the
/// job's status, or its cancel), so that row is the one place a record is changed after it was written.
#[derive(Debug, Clone, PartialEq)]
pub struct JobUpdate {
    pub backend: Backend,
    pub job_id: String,
    /// The job's status in the provider's own word; it becomes the row's stop reason.
    pub status: String,
    /// The status ends the job: the row stops being pending and takes the job's end as its own
    /// (`ended_at`, `total_ms`).
    pub terminal: bool,
    /// The provider charges for the job as it ended. One that is not charged (it failed, was refused or
    /// was canceled) costs nothing, whatever was estimated for it.
    pub charged: bool,
    /// The provider's reason for a job that failed, cut to a line.
    pub error: Option<String>,
    pub seen_at: DateTime<Utc>,
    /// The final answer, to stand as the row's response body in place of the receipt. Its `request_id`
    /// is set to the row's. It replaces a stored body and never adds one, so bodies that were not
    /// captured, or that the operator deleted, stay absent.
    pub body: Option<Body>,
}

pub enum StoreCommand {
    PersistRequest {
        record: Box<RequestRecord>,
        bodies: Vec<Body>,
        findings: Vec<Finding>,
    },
    /// Applies a job's status to the pending row(s) that submitted it; the reply is each row it changed,
    /// as it now reads.
    UpdateJob {
        update: Box<JobUpdate>,
        reply: oneshot::Sender<Result<Vec<RequestRecord>>>,
    },
    /// Gives a request the cost that became known after it was written; the reply is the row as it now
    /// reads, or nothing when the row has a cost already or is not there.
    SetRequestCost {
        id: Uuid,
        usd: f64,
        reply: oneshot::Sender<Result<Option<Box<RequestRecord>>>>,
    },
    PersistAlert {
        alert: Alert,
        reply: oneshot::Sender<Result<i64>>,
    },
    AckAlert {
        id: i64,
        reply: oneshot::Sender<Result<bool>>,
    },
    AckAllAlerts {
        reply: oneshot::Sender<Result<usize>>,
    },
    PersistHardware(HardwareSample),
    UpsertModelsSeen(Vec<ModelInfo>),
    StartSession {
        app_version: String,
        reply: oneshot::Sender<Result<i64>>,
    },
    EndSession {
        id: i64,
        reply: oneshot::Sender<Result<()>>,
    },
    DeleteBodies {
        request_id: Uuid,
        reply: oneshot::Sender<Result<usize>>,
    },
    RunRetention {
        policy: RetentionPolicy,
        now: DateTime<Utc>,
        reply: oneshot::Sender<Result<RetentionReport>>,
    },
    /// `PRAGMA optimize` and a truncating WAL checkpoint, for shutdown.
    Checkpoint {
        reply: oneshot::Sender<Result<()>>,
    },
}

impl StoreCommand {
    /// Commands that manage their own transactions and must not sit inside a batch.
    fn is_standalone(&self) -> bool {
        matches!(
            self,
            StoreCommand::RunRetention { .. } | StoreCommand::Checkpoint { .. }
        )
    }
}

/// The cloneable sender side. Every method is async because the channel is bounded: a flood of
/// completions backpressures the proxy's driver tasks rather than growing memory.
#[derive(Clone)]
pub struct StoreHandle {
    tx: mpsc::Sender<StoreCommand>,
}

impl StoreHandle {
    async fn send(&self, cmd: StoreCommand) -> Result<()> {
        self.tx
            .send(cmd)
            .await
            .map_err(|_| anyhow!("store writer has stopped"))
    }

    async fn ask<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<T>>) -> StoreCommand,
    ) -> Result<T> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send(make(reply_tx)).await?;
        reply_rx
            .await
            .map_err(|_| anyhow!("store writer dropped the reply"))?
    }

    pub async fn persist_request(
        &self,
        record: RequestRecord,
        bodies: Vec<Body>,
        findings: Vec<Finding>,
    ) -> Result<()> {
        self.send(StoreCommand::PersistRequest {
            record: Box::new(record),
            bodies,
            findings,
        })
        .await
    }

    /// Applies what a later request said about a job. The reply comes after the commit and holds every
    /// row the update changed; a status the row already shows, or a job no pending row submitted, changes
    /// none.
    pub async fn update_job(&self, update: JobUpdate) -> Result<Vec<RequestRecord>> {
        self.ask(|reply| StoreCommand::UpdateJob {
            update: Box::new(update),
            reply,
        })
        .await
    }

    /// Gives a request the cost that became known after it was written (a provider's estimate for it).
    /// Only a request without a cost takes one, so a job that was not charged keeps its zero; and of
    /// several rows that submitted the same job (a submission repeated under one idempotency key) only
    /// the first to be priced carries the cost, the others take zero.
    pub async fn set_request_cost(&self, id: Uuid, usd: f64) -> Result<Option<RequestRecord>> {
        self.ask(|reply| StoreCommand::SetRequestCost { id, usd, reply })
            .await
            .map(|record| record.map(|boxed| *boxed))
    }

    pub async fn persist_alert(&self, alert: Alert) -> Result<i64> {
        self.ask(|reply| StoreCommand::PersistAlert { alert, reply })
            .await
    }

    pub async fn ack_alert(&self, id: i64) -> Result<bool> {
        self.ask(|reply| StoreCommand::AckAlert { id, reply }).await
    }

    pub async fn ack_all_alerts(&self) -> Result<usize> {
        self.ask(|reply| StoreCommand::AckAllAlerts { reply }).await
    }

    pub async fn persist_hardware(&self, sample: HardwareSample) -> Result<()> {
        self.send(StoreCommand::PersistHardware(sample)).await
    }

    pub async fn upsert_models_seen(&self, models: Vec<ModelInfo>) -> Result<()> {
        self.send(StoreCommand::UpsertModelsSeen(models)).await
    }

    pub async fn start_session(&self, app_version: &str) -> Result<i64> {
        let app_version = app_version.to_string();
        self.ask(|reply| StoreCommand::StartSession { app_version, reply })
            .await
    }

    pub async fn end_session(&self, id: i64) -> Result<()> {
        self.ask(|reply| StoreCommand::EndSession { id, reply })
            .await
    }

    pub async fn delete_bodies(&self, request_id: Uuid) -> Result<usize> {
        self.ask(|reply| StoreCommand::DeleteBodies { request_id, reply })
            .await
    }

    pub async fn run_retention(
        &self,
        policy: RetentionPolicy,
        now: DateTime<Utc>,
    ) -> Result<RetentionReport> {
        self.ask(|reply| StoreCommand::RunRetention { policy, now, reply })
            .await
    }

    pub async fn checkpoint(&self) -> Result<()> {
        self.ask(|reply| StoreCommand::Checkpoint { reply }).await
    }
}

/// Starts the writer task over an opened, migrated connection.
pub fn spawn(conn: Connection, path: PathBuf) -> StoreHandle {
    let (tx, mut rx) = mpsc::channel::<StoreCommand>(CHANNEL_CAPACITY);
    tokio::task::spawn_blocking(move || {
        let mut conn = conn;
        info!(db = %path.display(), "store writer started");
        while let Some(first) = rx.blocking_recv() {
            let mut batch = VecDeque::with_capacity(BATCH_MAX);
            batch.push_back(first);
            while batch.len() < BATCH_MAX {
                match rx.try_recv() {
                    Ok(cmd) => batch.push_back(cmd),
                    Err(_) => break,
                }
            }
            apply_batch(&mut conn, batch);
        }
        info!("store writer stopped");
    });
    StoreHandle { tx }
}

type Reply = Box<dyn FnOnce(&Result<()>) + Send>;

fn apply_batch(conn: &mut Connection, mut queue: VecDeque<StoreCommand>) {
    while let Some(cmd) = queue.pop_front() {
        if cmd.is_standalone() {
            run_standalone(conn, cmd);
            continue;
        }
        let mut group = vec![cmd];
        while queue.front().is_some_and(|next| !next.is_standalone()) {
            if let Some(cmd) = queue.pop_front() {
                group.push(cmd);
            }
        }
        run_transaction(conn, group);
    }
}

fn run_transaction(conn: &mut Connection, group: Vec<StoreCommand>) {
    let mut replies: Vec<Reply> = Vec::new();
    let committed = (|| -> Result<()> {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("begin write transaction")?;
        for cmd in group {
            apply_command(&tx, cmd, &mut replies);
        }
        tx.commit().context("commit write transaction")
    })();
    if let Err(err) = &committed {
        warn!(error = %format!("{err:#}"), "store write batch failed");
    }
    for reply in replies {
        reply(&committed);
    }
}

/// Runs one command inside the open transaction; a failing statement is logged and does not abort the
/// batch, since every command writes independent rows.
fn apply_command(tx: &Connection, cmd: StoreCommand, replies: &mut Vec<Reply>) {
    match cmd {
        StoreCommand::PersistRequest {
            record,
            bodies,
            findings,
        } => {
            if let Err(err) = persist_request(tx, &record, &bodies, &findings) {
                warn!(request = %record.id, error = %format!("{err:#}"), "failed to persist request");
            }
        }
        StoreCommand::UpdateJob { update, reply } => {
            let result = in_savepoint(tx, |tx| rows::update_job(tx, &update));
            if let Err(err) = &result {
                warn!(job = %update.job_id, error = %format!("{err:#}"), "failed to update a job's record");
            }
            replies.push(Box::new(move |commit| {
                let _ = reply.send(after_commit(commit, result));
            }));
        }
        StoreCommand::SetRequestCost { id, usd, reply } => {
            let result = rows::set_request_cost(tx, id, usd).map(|record| record.map(Box::new));
            if let Err(err) = &result {
                warn!(request = %id, error = %format!("{err:#}"), "failed to set a request's cost");
            }
            replies.push(Box::new(move |commit| {
                let _ = reply.send(after_commit(commit, result));
            }));
        }
        StoreCommand::PersistAlert { alert, reply } => {
            let result = rows::insert_alert(tx, &alert);
            replies.push(Box::new(move |commit| {
                let _ = reply.send(after_commit(commit, result));
            }));
        }
        StoreCommand::AckAlert { id, reply } => {
            let result = tx
                .execute(
                    "UPDATE alerts SET acknowledged_at = ?1 WHERE id = ?2 AND acknowledged_at IS NULL",
                    params![Utc::now().timestamp_millis(), id],
                )
                .map(|n| n > 0)
                .context("ack alert");
            replies.push(Box::new(move |commit| {
                let _ = reply.send(after_commit(commit, result));
            }));
        }
        StoreCommand::AckAllAlerts { reply } => {
            let result = tx
                .execute(
                    "UPDATE alerts SET acknowledged_at = ?1 WHERE acknowledged_at IS NULL",
                    params![Utc::now().timestamp_millis()],
                )
                .context("ack all alerts");
            replies.push(Box::new(move |commit| {
                let _ = reply.send(after_commit(commit, result));
            }));
        }
        StoreCommand::PersistHardware(sample) => {
            if let Err(err) = rows::insert_hardware(tx, &sample) {
                warn!(error = %format!("{err:#}"), "failed to persist hardware sample");
            }
        }
        StoreCommand::UpsertModelsSeen(models) => {
            let now = Utc::now();
            for model in &models {
                if let Err(err) = rows::upsert_model_seen(tx, model, now) {
                    warn!(model = %model.id, error = %format!("{err:#}"), "failed to upsert model");
                }
            }
        }
        StoreCommand::StartSession { app_version, reply } => {
            let result = tx
                .execute(
                    "INSERT INTO sessions (started_at, app_version) VALUES (?1, ?2)",
                    params![Utc::now().timestamp_millis(), app_version],
                )
                .map(|_| tx.last_insert_rowid())
                .context("insert session");
            replies.push(Box::new(move |commit| {
                let _ = reply.send(after_commit(commit, result));
            }));
        }
        StoreCommand::EndSession { id, reply } => {
            let result = tx
                .execute(
                    "UPDATE sessions SET ended_at = ?1 WHERE id = ?2 AND ended_at IS NULL",
                    params![Utc::now().timestamp_millis(), id],
                )
                .map(|updated| {
                    if updated == 0 {
                        warn!(session_id = id, "no open session row to close");
                    }
                })
                .context("end session");
            replies.push(Box::new(move |commit| {
                let _ = reply.send(after_commit(commit, result));
            }));
        }
        StoreCommand::DeleteBodies { request_id, reply } => {
            let result = tx
                .execute(
                    "DELETE FROM bodies WHERE request_id = ?1",
                    params![request_id.to_string()],
                )
                .context("delete bodies");
            replies.push(Box::new(move |commit| {
                let _ = reply.send(after_commit(commit, result));
            }));
        }
        StoreCommand::RunRetention { .. } | StoreCommand::Checkpoint { .. } => {
            debug!("standalone command reached the batch path; ignored");
        }
    }
}

/// Runs a command of several statements so that it applies whole or not at all. A batch is one
/// transaction and a failing command does not abort it, so without this a command that failed part way
/// would leave its first statements behind.
fn in_savepoint<T>(tx: &Connection, work: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    tx.execute_batch("SAVEPOINT command")
        .context("open savepoint")?;
    match work(tx) {
        Ok(value) => {
            tx.execute_batch("RELEASE command")
                .context("release savepoint")?;
            Ok(value)
        }
        Err(err) => {
            if let Err(undo) = tx.execute_batch("ROLLBACK TO command; RELEASE command") {
                warn!(error = %undo, "could not roll a failed store command back");
            }
            Err(err)
        }
    }
}

fn after_commit<T>(commit: &Result<()>, result: Result<T>) -> Result<T> {
    match commit {
        Ok(()) => result,
        Err(err) => Err(anyhow!("{err:#}")),
    }
}

fn persist_request(
    tx: &Connection,
    record: &RequestRecord,
    bodies: &[Body],
    findings: &[Finding],
) -> Result<()> {
    rows::insert_request(tx, record)?;
    for body in bodies {
        rows::insert_body(tx, body, record.ended_at)?;
    }
    for finding in findings {
        rows::insert_finding(tx, finding)?;
    }
    rows::upsert_request_rollup(tx, record)?;
    Ok(())
}

fn run_standalone(conn: &mut Connection, cmd: StoreCommand) {
    match cmd {
        StoreCommand::RunRetention { policy, now, reply } => {
            let result = retention::run(conn, &policy, now);
            if let Err(err) = &result {
                warn!(error = %format!("{err:#}"), "retention failed");
            }
            let _ = reply.send(result);
        }
        StoreCommand::Checkpoint { reply } => {
            let result = conn
                .execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);")
                .context("checkpoint");
            let _ = reply.send(result);
        }
        _ => {}
    }
}
