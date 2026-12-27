/// Database Writer - Dedicated sequential writer for reliable, ordered database operations
///
/// This module provides a production-grade database writer that:
/// - Never blocks the event emitter
/// - Guarantees ordering of all writes
/// - Handles both SQLite and PostgreSQL optimally
/// - Provides backpressure visibility
/// - Ensures graceful shutdown with full data persistence
use crate::blob::{
    BLOB_REF_TYPE, BlobError, BlobScope, BlobStore, RemaskedBlobs, SpillSource, SpilledPayload,
    blob_refs_in_json,
};
use crate::db::{DatabasePool, DatabaseScope, current_database_scope};
use crate::lang::emitter::postgres_safety::{sanitize_json_for_jsonb, sanitize_text_for_postgres};
use crate::lang::emitter::record_json::RecordJson;
use crate::lang::event::ExecutionContext;
use crate::lang::masking::RecordMask;
use crate::val::Val;
use ahash::{AHashMap, AHashSet};
use sqlx::Sqlite;
use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::Instant;
use tokio::sync::{RwLock, mpsc, oneshot, watch};
use uuid::Uuid;

/// Serialize a `Val` to JSON for storage in a Postgres `jsonb` column,
/// scrubbing characters Postgres rejects (`\u0000`, lone UTF-16
/// surrogates) but JSON otherwise allows. Returns `"{}"` if
/// serialization fails. See [`crate::lang::emitter::postgres_safety`]
/// for the full forbidden-character rationale.
fn val_to_jsonb_string(v: &Val) -> String {
    let storage_val = v.to_record_repr();
    let raw = serde_json::to_string(&storage_val).unwrap_or_else(|_| "{}".to_string());
    sanitize_json_for_jsonb(&raw).into_owned()
}

fn duration_ms_between(
    start: chrono::DateTime<chrono::Utc>,
    stop: chrono::DateTime<chrono::Utc>,
) -> i64 {
    stop.signed_duration_since(start).num_milliseconds().max(0)
}

/// Maximum number of pending writes before backpressure warning
const BACKPRESSURE_THRESHOLD: usize = 1000;

/// Batch size before the writer shard flushes pending call writes (SQLite and Postgres).
const WRITE_BATCH_SIZE: usize = 100;

/// Run info tuple: (run_type_id, build_id, event_id, env_id, retry_attempt, status_id, event_handler_fn)
type RunInfo = (
    i16,
    Option<Uuid>,
    Option<Uuid>,
    Uuid,
    i16,
    i16,
    Option<String>,
);

/// A timestamp as `serde_json` wrote it into a trace row.
fn json_timestamp(value: &serde_json::Value) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?).ok()
}

/// Waits before each retry of a run lifecycle write that hit a transient
/// database error. The worker acknowledges the event whether or not the write
/// lands, so one connection reset must not cost a run its start or its
/// terminal status.
const RUN_WRITE_RETRY_DELAYS_MS: [u64; 3] = [50, 100, 200];
/// No retry starts once a write has been failing this long. Retries hold the
/// run's shard, and callers wait 2s for a run:start flush and 5s for a result.
const RUN_WRITE_RETRY_BUDGET: std::time::Duration = std::time::Duration::from_millis(1000);

/// Whether the same statement can succeed on a second attempt: the connection
/// or pool failed, or the database turned the transaction away for
/// concurrency. Constraint and data errors are not transient.
pub(crate) fn is_transient_db_error(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut | sqlx::Error::WorkerCrashed => true,
        sqlx::Error::Database(database) => {
            let Some(code) = database.code() else {
                return false;
            };
            if database
                .try_downcast_ref::<sqlx::sqlite::SqliteError>()
                .is_some()
            {
                // SQLITE_BUSY and SQLITE_LOCKED, with their extended codes.
                return code
                    .parse::<i32>()
                    .is_ok_and(|code| matches!(code & 0xff, 5 | 6));
            }
            // Connection exceptions, serialization failure, deadlock, lock
            // timeout, connection limit, and a server shutting down or starting.
            code.starts_with("08")
                || matches!(
                    code.as_ref(),
                    "40001" | "40P01" | "55P03" | "53300" | "57P01" | "57P02" | "57P03"
                )
        }
        _ => false,
    }
}

/// How many times a write that names an origin run waits for that run's own
/// run:start to land, and how long between tries.
const ORIGIN_WAIT_ATTEMPTS: u32 = 5;
const ORIGIN_WAIT_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

/// Whether a run write failed because its origin run has no row yet, as when
/// a child's run:start is written before its parent's. PostgreSQL's
/// `resource_scope_integrity` trigger reports this before the foreign key
/// can, so both are recognized. Only call it for a write that sets an origin.
fn is_unwritten_origin_error(error: &sqlx::Error) -> bool {
    let message = error.to_string();
    message.contains("Origin run ownership mismatch")
        || message.contains("origin_run_id_fkey")
        || message.contains("FOREIGN KEY constraint failed")
}

/// Run a run lifecycle write, retrying transient database errors within
/// `RUN_WRITE_RETRY_BUDGET`. Each write is idempotent: inserts ignore an
/// existing run, and terminal updates only move a run that is still running.
async fn retry_transient_run_write<T, F, Fut>(
    what: &'static str,
    run_id: Uuid,
    mut write: F,
) -> Result<T, sqlx::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, sqlx::Error>>,
{
    let started = Instant::now();
    let mut delays = RUN_WRITE_RETRY_DELAYS_MS.iter();
    loop {
        match write().await {
            Err(error)
                if is_transient_db_error(&error) && started.elapsed() < RUN_WRITE_RETRY_BUDGET =>
            {
                let Some(delay_ms) = delays.next() else {
                    return Err(error);
                };
                tracing::warn!(
                    "DatabaseWriter: {} write for run {} hit a transient error, retrying in {}ms: {}",
                    what,
                    run_id,
                    delay_ms,
                    error
                );
                tokio::time::sleep(std::time::Duration::from_millis(*delay_ms)).await;
            }
            result => return result,
        }
    }
}

fn elapsed_ms(elapsed: std::time::Duration) -> u64 {
    elapsed.as_millis().min(u128::from(u64::MAX)) as u64
}

fn atomic_max(cell: &AtomicU64, value: u64) {
    let mut current = cell.load(Ordering::Relaxed);
    while value > current {
        match cell.compare_exchange_weak(current, value, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(next) => current = next,
        }
    }
}

struct DatabaseWriterPressureStats {
    enqueued: AtomicU64,
    enqueued_run: AtomicU64,
    enqueued_call: AtomicU64,
    batches: AtomicU64,
    input_writes: AtomicU64,
    run_writes: AtomicU64,
    other_writes: AtomicU64,
    other_write_errors: AtomicU64,
    batch_ms: AtomicU64,
    max_batch_ms: AtomicU64,
    run_write_ms: AtomicU64,
    max_run_write_ms: AtomicU64,
    other_write_ms: AtomicU64,
    max_other_write_ms: AtomicU64,
    max_local_pending: AtomicU64,
    last_log_at: StdMutex<Instant>,
}

impl DatabaseWriterPressureStats {
    fn new() -> Self {
        Self {
            enqueued: AtomicU64::new(0),
            enqueued_run: AtomicU64::new(0),
            enqueued_call: AtomicU64::new(0),
            batches: AtomicU64::new(0),
            input_writes: AtomicU64::new(0),
            run_writes: AtomicU64::new(0),
            other_writes: AtomicU64::new(0),
            other_write_errors: AtomicU64::new(0),
            batch_ms: AtomicU64::new(0),
            max_batch_ms: AtomicU64::new(0),
            run_write_ms: AtomicU64::new(0),
            max_run_write_ms: AtomicU64::new(0),
            other_write_ms: AtomicU64::new(0),
            max_other_write_ms: AtomicU64::new(0),
            max_local_pending: AtomicU64::new(0),
            last_log_at: StdMutex::new(Instant::now()),
        }
    }

    fn observe_enqueued(&self, write: &DatabaseWrite) {
        self.enqueued.fetch_add(1, Ordering::Relaxed);
        if write.is_run_record() {
            self.enqueued_run.fetch_add(1, Ordering::Relaxed);
        } else {
            self.enqueued_call.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn observe_local_pending(&self, pending: usize) {
        atomic_max(&self.max_local_pending, pending as u64);
    }

    fn observe_batch(
        &self,
        input_writes: usize,
        run_writes: usize,
        other_writes: usize,
        other_write_errors: usize,
        elapsed_ms: u64,
    ) {
        self.batches.fetch_add(1, Ordering::Relaxed);
        self.input_writes
            .fetch_add(input_writes as u64, Ordering::Relaxed);
        self.run_writes
            .fetch_add(run_writes as u64, Ordering::Relaxed);
        self.other_writes
            .fetch_add(other_writes as u64, Ordering::Relaxed);
        self.other_write_errors
            .fetch_add(other_write_errors as u64, Ordering::Relaxed);
        self.batch_ms.fetch_add(elapsed_ms, Ordering::Relaxed);
        atomic_max(&self.max_batch_ms, elapsed_ms);
    }

    fn observe_run_write_ms(&self, elapsed_ms: u64) {
        self.run_write_ms.fetch_add(elapsed_ms, Ordering::Relaxed);
        atomic_max(&self.max_run_write_ms, elapsed_ms);
    }

    fn observe_other_write_ms(&self, elapsed_ms: u64) {
        self.other_write_ms.fetch_add(elapsed_ms, Ordering::Relaxed);
        atomic_max(&self.max_other_write_ms, elapsed_ms);
    }

    fn maybe_log(&self) {
        let Ok(mut last_log_at) = self.last_log_at.try_lock() else {
            return;
        };
        if last_log_at.elapsed() < std::time::Duration::from_secs(5) {
            return;
        }
        *last_log_at = Instant::now();

        let batches = self.batches.load(Ordering::Relaxed);
        let input_writes = self.input_writes.load(Ordering::Relaxed);
        if batches == 0 && input_writes == 0 {
            return;
        }

        let batch_ms = self.batch_ms.load(Ordering::Relaxed);
        let run_writes = self.run_writes.load(Ordering::Relaxed);
        let run_write_ms = self.run_write_ms.load(Ordering::Relaxed);
        let other_writes = self.other_writes.load(Ordering::Relaxed);
        let other_write_ms = self.other_write_ms.load(Ordering::Relaxed);

        tracing::info!(
            target: "hot::db_writer::pressure",
            enqueued = self.enqueued.load(Ordering::Relaxed),
            enqueued_run = self.enqueued_run.load(Ordering::Relaxed),
            enqueued_call = self.enqueued_call.load(Ordering::Relaxed),
            batches,
            input_writes,
            run_writes,
            other_writes,
            other_write_errors = self.other_write_errors.load(Ordering::Relaxed),
            avg_batch_ms = batch_ms.checked_div(batches).unwrap_or(0),
            max_batch_ms = self.max_batch_ms.load(Ordering::Relaxed),
            avg_run_write_ms = run_write_ms.checked_div(run_writes).unwrap_or(0),
            max_run_write_ms = self.max_run_write_ms.load(Ordering::Relaxed),
            avg_other_write_ms = other_write_ms.checked_div(other_writes).unwrap_or(0),
            max_other_write_ms = self.max_other_write_ms.load(Ordering::Relaxed),
            max_local_pending = self.max_local_pending.load(Ordering::Relaxed),
            "DatabaseWriter pressure"
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum DatabaseWriterFlushTrigger {
    AutoRunWrite,
    BatchSize,
    ChannelEmpty,
    ExplicitFlush,
    ChannelClosed,
    Shutdown,
}

impl DatabaseWriterFlushTrigger {
    fn as_str(self) -> &'static str {
        match self {
            DatabaseWriterFlushTrigger::AutoRunWrite => "auto_run_write",
            DatabaseWriterFlushTrigger::BatchSize => "batch_size",
            DatabaseWriterFlushTrigger::ChannelEmpty => "channel_empty",
            DatabaseWriterFlushTrigger::ExplicitFlush => "explicit_flush",
            DatabaseWriterFlushTrigger::ChannelClosed => "channel_closed",
            DatabaseWriterFlushTrigger::Shutdown => "shutdown",
        }
    }
}

/// All possible database write operations
#[derive(Debug, Clone)]
// A run's writes are few and short-lived on the writer's channel: boxing their
// context would only trade one allocation for another.
#[allow(clippy::large_enum_variant)]
pub enum DatabaseWrite {
    /// Insert a new run record
    RunStart {
        execution_context: ExecutionContext,
        event_time: chrono::DateTime<chrono::Utc>,
    },
    /// Update run with stop time, success status, and result
    RunStop {
        run_id: Uuid,
        event_time: chrono::DateTime<chrono::Utc>,
        result: Val,
    },
    /// Update run with stop time, failed status, and failure data
    RunFail {
        run_id: Uuid,
        event_time: chrono::DateTime<chrono::Utc>,
        failure: Val,
    },
    /// Update run with stop time, cancelled status, and cancellation data
    RunCancel {
        run_id: Uuid,
        event_time: chrono::DateTime<chrono::Utc>,
        cancellation: Val,
    },
    /// Merge keys into a run's info
    RunInfo {
        run_id: Uuid,
        info: serde_json::Value,
    },
    /// Insert or update a call record
    Call {
        execution_context: Box<ExecutionContext>,
        call_id: Uuid,
        parent_call_id: Option<Uuid>,
        function_name: String,
        static_scope: String,
        runtime_path: String,
        call_depth: i64,
        args: Option<RecordJson>,
        return_value: Option<RecordJson>,
        error: Option<String>,
        flow: Option<RecordJson>,
        file: Option<String>,
        line: Option<i64>,
        column: Option<i64>,
        position: Option<i64>,
        start_time: Option<chrono::DateTime<chrono::Utc>>,
        stop_time: Option<chrono::DateTime<chrono::Utc>>,
        duration_us: Option<i64>,
    },
    /// Mask a run's written calls again, after their writes: it registered a
    /// secret they may hold.
    RemaskCalls {
        execution_context: Box<ExecutionContext>,
        /// Where their large values are.
        blob_store: Option<Arc<BlobStore>>,
    },
    /// Let go of blobs that a call's row referred to until the write before
    /// this one.
    ReleaseBlobs {
        execution_context: Box<ExecutionContext>,
        call_id: Uuid,
        blob_refs: Vec<Uuid>,
        blob_store: Arc<BlobStore>,
    },
}

impl DatabaseWrite {
    /// Whether this is part of the run's own row.
    fn is_run_record(&self) -> bool {
        matches!(
            self,
            DatabaseWrite::RunStart { .. }
                | DatabaseWrite::RunStop { .. }
                | DatabaseWrite::RunFail { .. }
                | DatabaseWrite::RunCancel { .. }
                | DatabaseWrite::RunInfo { .. }
        )
    }

    fn run_id(&self) -> Uuid {
        match self {
            DatabaseWrite::RunStart {
                execution_context, ..
            } => execution_context.run_id,
            DatabaseWrite::Call {
                execution_context, ..
            }
            | DatabaseWrite::RemaskCalls {
                execution_context, ..
            }
            | DatabaseWrite::ReleaseBlobs {
                execution_context, ..
            } => execution_context.run_id,
            DatabaseWrite::RunStop { run_id, .. }
            | DatabaseWrite::RunFail { run_id, .. }
            | DatabaseWrite::RunCancel { run_id, .. }
            | DatabaseWrite::RunInfo { run_id, .. } => *run_id,
        }
    }
}

/// How long to wait before each further try at masking a run's written calls.
#[cfg(not(test))]
const REMASK_RETRY_DELAYS: [std::time::Duration; 3] = [
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(4),
];
#[cfg(test)]
const REMASK_RETRY_DELAYS: [std::time::Duration; 3] = [
    std::time::Duration::from_millis(100),
    std::time::Duration::from_millis(200),
    std::time::Duration::from_millis(400),
];

/// A call, and a blob reference its row had.
type ReplacedBlob = (Uuid, Uuid);

/// Where a run's calls keep their large values.
fn blob_scope(ctx: &ExecutionContext) -> Option<BlobScope> {
    Some(BlobScope {
        org_id: ctx.org_id?,
        env_id: ctx.env_id,
        run_id: Some(ctx.run_id),
    })
}

/// What a written call recorded: its id, args, return value, flow and error.
type CallPayloads = (
    Uuid,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Why a run's written calls, or the blobs they refer to, couldn't be masked.
#[derive(Debug, thiserror::Error)]
enum RemaskError {
    #[error(transparent)]
    Call(#[from] sqlx::Error),
    #[error(transparent)]
    Blob(#[from] BlobError),
}

struct ScopedWrite {
    write: DatabaseWrite,
    scope: Option<DatabaseScope>,
}

#[derive(Clone)]
struct DatabaseWriterShard {
    write_sender: mpsc::UnboundedSender<ScopedWrite>,
    flush_sender: mpsc::UnboundedSender<oneshot::Sender<()>>,
    shutdown_sender: mpsc::UnboundedSender<(ShutdownStep, oneshot::Sender<()>)>,
}

/// What a shard writes as the writer shuts down. Every shard finishes a step
/// before any begins the next.
#[derive(Clone, Copy)]
enum ShutdownStep {
    /// How runs started and ended. A run whose end is lost stays running until
    /// a cleanup fails it, so these go before the traces, which can wait long
    /// for a busy account and hold connections as they do.
    RunRecords,
    /// Everything else. The shard ends after it.
    Rest,
}

/// How long a finished run keeps its scope for trailing writes. The emitter
/// batches calls, so they routinely arrive after the run's terminal write.
const FINISHED_RUN_SCOPE_TTL: std::time::Duration = std::time::Duration::from_secs(300);
const RUN_SCOPE_PRUNE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

enum RunScope {
    Active(DatabaseScope),
    Finished(DatabaseScope, Instant),
}

impl RunScope {
    fn scope(&self) -> &DatabaseScope {
        match self {
            Self::Active(scope) | Self::Finished(scope, _) => scope,
        }
    }
}

/// Execution scope of each run seen by this writer. Terminal writes carry no
/// execution context, so they rely on it.
#[derive(Default)]
struct RunScopes {
    runs: AHashMap<Uuid, RunScope>,
    pruned_at: Option<Instant>,
}

impl RunScopes {
    /// Drop finished runs once trailing writes can no longer need them.
    fn prune(&mut self, now: Instant) {
        if self
            .pruned_at
            .is_some_and(|at| now.duration_since(at) < RUN_SCOPE_PRUNE_INTERVAL)
        {
            return;
        }
        self.runs.retain(|_, run| match run {
            RunScope::Active(_) => true,
            RunScope::Finished(_, at) => now.duration_since(*at) < FINISHED_RUN_SCOPE_TTL,
        });
        self.pruned_at = Some(now);
    }
}

/// Handle to the database writer - allows sending writes without blocking
#[derive(Clone)]
pub struct DatabaseWriter {
    shards: Arc<Vec<DatabaseWriterShard>>,
    run_scopes: Arc<StdMutex<RunScopes>>,
    failed_runs: Arc<StdMutex<AHashMap<Uuid, Instant>>>,
    pressure_stats: Option<Arc<DatabaseWriterPressureStats>>,
    /// Set once the writer shuts down.
    stopping: watch::Sender<bool>,
}

/// Write a batch of calls: `$1` is an array of call objects. Gives the rows it
/// wrote and their bytes before and after, as the `usage_storage` triggers
/// count them, so the caller can check the account's limit without reading the
/// counters again. A call that belongs to another run is left alone.
const UPSERT_CALLS_SQL: &str = r#"
WITH written AS (
INSERT INTO hot.call (call_id, run_id, parent_call_id, function_name, static_scope, runtime_path, call_depth, args, return_value, error, flow, file, line, "column", position, start_time, stop_time, duration_us, size, env_id)
SELECT call_id, run_id, parent_call_id, function_name, static_scope, runtime_path, call_depth, args::jsonb, return_value::jsonb, error, flow::jsonb, file, line, "column", position, start_time, stop_time, duration_us,
    COALESCE(octet_length(args::jsonb::text),0) + COALESCE(octet_length(return_value::jsonb::text),0) + COALESCE(octet_length(error),0) + COALESCE(octet_length(flow::jsonb::text),0) + 50, env_id
FROM jsonb_to_recordset($1::jsonb) AS c(call_id uuid, run_id uuid, parent_call_id uuid, function_name text, static_scope text, runtime_path text, call_depth integer, args text, return_value text, error text, flow text, file text, line bigint, "column" bigint, position bigint, start_time timestamptz, stop_time timestamptz, duration_us bigint, env_id uuid)
ON CONFLICT (call_id) DO UPDATE SET
    stop_time = COALESCE(EXCLUDED.stop_time, hot.call.stop_time),
    return_value = COALESCE(EXCLUDED.return_value, hot.call.return_value),
    error = COALESCE(EXCLUDED.error, hot.call.error),
    flow = COALESCE(EXCLUDED.flow, hot.call.flow),
    duration_us = COALESCE(EXCLUDED.duration_us, hot.call.duration_us),
    -- A stop flushed after its start carries the stop time as a NOT NULL
    -- placeholder, so the earlier start always wins.
    start_time = LEAST(hot.call.start_time, EXCLUDED.start_time),
    parent_call_id = COALESCE(EXCLUDED.parent_call_id, hot.call.parent_call_id),
    -- Use NULLIF to treat 'unknown' as NULL, preferring real function names
    function_name = COALESCE(NULLIF(EXCLUDED.function_name, 'unknown'), NULLIF(hot.call.function_name, 'unknown'), 'unknown'),
    static_scope = COALESCE(NULLIF(EXCLUDED.static_scope, 'unknown'), NULLIF(hot.call.static_scope, 'unknown'), 'unknown'),
    runtime_path = COALESCE(NULLIF(EXCLUDED.runtime_path, 'unknown'), NULLIF(hot.call.runtime_path, 'unknown'), 'unknown'),
    call_depth = CASE WHEN EXCLUDED.call_depth = 0 AND hot.call.call_depth != 0 THEN hot.call.call_depth ELSE COALESCE(EXCLUDED.call_depth, hot.call.call_depth) END,
    args = COALESCE(EXCLUDED.args, hot.call.args),
    file = COALESCE(EXCLUDED.file, hot.call.file),
    line = COALESCE(EXCLUDED.line, hot.call.line),
    "column" = COALESCE(EXCLUDED."column", hot.call."column"),
    position = COALESCE(EXCLUDED.position, hot.call.position),
    size = COALESCE(octet_length(COALESCE(EXCLUDED.args, hot.call.args)::text), 0) +
           COALESCE(octet_length(COALESCE(EXCLUDED.return_value, hot.call.return_value)::text), 0) +
           COALESCE(octet_length(COALESCE(EXCLUDED.flow, hot.call.flow)::text), 0) +
           COALESCE(octet_length(COALESCE(EXCLUDED.error, hot.call.error)), 0) + 50
WHERE hot.call.run_id = EXCLUDED.run_id
RETURNING GREATEST(COALESCE(old.size, 0), 0)::bigint AS old_size, GREATEST(new.size, 0)::bigint AS new_size
)
SELECT COUNT(*), COALESCE(SUM(old_size), 0)::bigint, COALESCE(SUM(new_size), 0)::bigint FROM written
"#;

impl DatabaseWriter {
    /// Create a new database writer with the given database pool
    pub fn new(db: Arc<RwLock<Option<DatabasePool>>>) -> Self {
        let shard_count = Self::shard_count_for_db(&db);
        let database_required = db.try_read().map(|state| state.is_some()).unwrap_or(true);
        let mut shards = Vec::with_capacity(shard_count);
        let pressure_stats = Self::pressure_stats_from_env();
        let failed_runs = Arc::new(StdMutex::new(AHashMap::new()));
        let stopping = watch::Sender::new(false);

        for shard_idx in 0..shard_count {
            let (write_sender, mut write_receiver) = mpsc::unbounded_channel::<ScopedWrite>();
            let (flush_sender, mut flush_receiver) =
                mpsc::unbounded_channel::<oneshot::Sender<()>>();
            let (shutdown_sender, mut shutdown_receiver) =
                mpsc::unbounded_channel::<(ShutdownStep, oneshot::Sender<()>)>();
            let db = Arc::clone(&db);
            let stopping = stopping.subscribe();
            let pressure_stats_for_task = pressure_stats.clone();
            let failed_runs = failed_runs.clone();

            // Spawn the dedicated writer shard task.
            tokio::spawn(async move {
                tracing::debug!(
                    shard_idx,
                    shard_count,
                    "DatabaseWriter shard started, entering event loop"
                );
                let mut pending_writes = Vec::new();
                let mut last_backpressure_warning = std::time::Instant::now();

                loop {
                    tokio::select! {
                        // Receive write operations
                        write = write_receiver.recv() => {
                            match write {
                                Some(w) => {
                                    pending_writes.push(w);
                                    if let Some(stats) = pressure_stats_for_task.as_deref() {
                                        stats.observe_local_pending(pending_writes.len());
                                    }

                                    // Check for backpressure
                                    if pending_writes.len() > BACKPRESSURE_THRESHOLD
                                        && last_backpressure_warning.elapsed() > std::time::Duration::from_secs(5)
                                    {
                                        tracing::warn!(
                                            shard_idx,
                                            pending = pending_writes.len(),
                                            "DatabaseWriter shard high backpressure detected"
                                        );
                                        last_backpressure_warning = std::time::Instant::now();
                                    }

                                    // Run writes stay ordered with their run's call writes by
                                    // shard affinity. They still flush promptly, but only this
                                    // shard is blocked; sibling runs drain on sibling shards.
                                    let has_run_write =
                                        pending_writes.iter().any(|w| w.write.is_run_record());

                                    // The steps of a shutdown write what is left.
                                    let should_flush = !*stopping.borrow()
                                        && (has_run_write
                                            || pending_writes.len() >= WRITE_BATCH_SIZE
                                            || write_receiver.is_empty());

                                    if should_flush {
                                        let trigger = if has_run_write {
                                            DatabaseWriterFlushTrigger::AutoRunWrite
                                        } else if pending_writes.len() >= WRITE_BATCH_SIZE {
                                            DatabaseWriterFlushTrigger::BatchSize
                                        } else {
                                            DatabaseWriterFlushTrigger::ChannelEmpty
                                        };
                                        tracing::debug!(
                                            shard_idx,
                                            pending = pending_writes.len(),
                                            has_run_write,
                                            batch_size = pending_writes.len() >= WRITE_BATCH_SIZE,
                                            channel_empty = write_receiver.is_empty(),
                                            trigger = trigger.as_str(),
                                            "DatabaseWriter shard flushing writes"
                                        );
                                        Self::process_batch(
                                            &db,
                                            &mut pending_writes,
                                            shard_idx,
                                            trigger,
                                            pressure_stats_for_task.as_deref(),
                                            &failed_runs,
                                            database_required,
                                            Some(&stopping),
                                        )
                                        .await;
                                    }
                                }
                                None => {
                                    tracing::debug!(
                                        shard_idx,
                                        pending = pending_writes.len(),
                                        "DatabaseWriter shard write channel closed"
                                    );
                                    if !pending_writes.is_empty() {
                                        Self::process_batch(
                                            &db,
                                            &mut pending_writes,
                                            shard_idx,
                                            DatabaseWriterFlushTrigger::ChannelClosed,
                                            pressure_stats_for_task.as_deref(),
                                            &failed_runs,
                                            database_required,
                                            None,
                                        )
                                        .await;
                                    }
                                    while let Some((step, sender)) = shutdown_receiver.recv().await {
                                        let _ = sender.send(());
                                        if matches!(step, ShutdownStep::Rest) {
                                            break;
                                        }
                                    }
                                    break;
                                }
                            }
                        }
                        // Handle flush requests - flush all pending writes and acknowledge
                        flush_ack = flush_receiver.recv() => {
                            if let Some(ack_sender) = flush_ack {
                                while let Ok(write) = write_receiver.try_recv() {
                                    pending_writes.push(write);
                                }

                                if !pending_writes.is_empty() {
                                    tracing::debug!(
                                        shard_idx,
                                        pending = pending_writes.len(),
                                        "DatabaseWriter shard flushing pending writes on explicit request"
                                    );
                                    Self::process_batch(
                                        &db,
                                        &mut pending_writes,
                                        shard_idx,
                                        DatabaseWriterFlushTrigger::ExplicitFlush,
                                        pressure_stats_for_task.as_deref(),
                                        &failed_runs,
                                        database_required,
                                        Some(&stopping),
                                    )
                                    .await;
                                }

                                // What the shutdown has yet to write isn't flushed.
                                if pending_writes.is_empty() {
                                    let _ = ack_sender.send(());
                                }
                            }
                        }
                        // Handle shutdown
                        shutdown = shutdown_receiver.recv() => {
                            if let Some((step, sender)) = shutdown {
                                while let Ok(write) = write_receiver.try_recv() {
                                    pending_writes.push(write);
                                }
                                let mut writes = match step {
                                    ShutdownStep::RunRecords => pending_writes
                                        .extract_if(.., |w| w.write.is_run_record())
                                        .collect(),
                                    ShutdownStep::Rest => std::mem::take(&mut pending_writes),
                                };

                                if !writes.is_empty() {
                                    tracing::debug!(
                                        shard_idx,
                                        pending = writes.len(),
                                        "DatabaseWriter shard flushing pending writes before shutdown"
                                    );
                                    Self::process_batch(
                                        &db,
                                        &mut writes,
                                        shard_idx,
                                        DatabaseWriterFlushTrigger::Shutdown,
                                        pressure_stats_for_task.as_deref(),
                                        &failed_runs,
                                        database_required,
                                        None,
                                    )
                                    .await;
                                }

                                let _ = sender.send(());
                                if matches!(step, ShutdownStep::Rest) {
                                    break;
                                }
                            }
                        }
                    }
                }

                tracing::debug!(shard_idx, "DatabaseWriter shard shutdown complete");
            });

            shards.push(DatabaseWriterShard {
                write_sender,
                flush_sender,
                shutdown_sender,
            });
        }

        Self {
            shards: Arc::new(shards),
            run_scopes: Arc::new(StdMutex::new(RunScopes::default())),
            failed_runs,
            pressure_stats,
            stopping,
        }
    }

    /// Send a write operation to the database writer (never blocks)
    pub fn write(&self, write: DatabaseWrite) {
        if let Some(stats) = &self.pressure_stats {
            stats.observe_enqueued(&write);
        }
        let run_id = write.run_id();
        let context = match &write {
            DatabaseWrite::RunStart {
                execution_context, ..
            } => Some(execution_context),
            DatabaseWrite::Call {
                execution_context, ..
            }
            | DatabaseWrite::RemaskCalls {
                execution_context, ..
            }
            | DatabaseWrite::ReleaseBlobs {
                execution_context, ..
            } => Some(execution_context.as_ref()),
            _ => None,
        };
        let provided_scope = context
            .and_then(|context| {
                Some(DatabaseScope::Environment {
                    org_id: context.org_id?,
                    env_id: context.env_id?,
                })
            })
            .or_else(|| {
                current_database_scope()
                    .filter(|scope| matches!(scope, DatabaseScope::Environment { .. }))
            });
        let scope = {
            let mut scopes = self
                .run_scopes
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(scope) = &provided_scope {
                if scopes
                    .runs
                    .get(&run_id)
                    .is_some_and(|existing| existing.scope() != scope)
                {
                    self.failed_runs
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .insert(run_id, Instant::now());
                    tracing::error!(%run_id, "DatabaseWriter rejected a changed execution scope");
                    return;
                }
                // Writes trailing a terminal write must not re-register a
                // finished run, or every run would leave a permanent entry.
                scopes
                    .runs
                    .entry(run_id)
                    .or_insert_with(|| RunScope::Active(scope.clone()));
            }
            let scope =
                provided_scope.or_else(|| scopes.runs.get(&run_id).map(|run| run.scope().clone()));
            if matches!(
                write,
                DatabaseWrite::RunStop { .. }
                    | DatabaseWrite::RunFail { .. }
                    | DatabaseWrite::RunCancel { .. }
            ) {
                let now = Instant::now();
                if let Some(scope) = &scope {
                    scopes
                        .runs
                        .insert(run_id, RunScope::Finished(scope.clone(), now));
                }
                scopes.prune(now);
            }
            scope
        };
        let shard = self.shard_for_run(run_id);
        if shard
            .write_sender
            .send(ScopedWrite { write, scope })
            .is_err()
        {
            tracing::error!("DatabaseWriter: Failed to send write - writer task has shut down");
        }
    }

    /// Flush all pending writes and wait for completion
    /// This ensures all writes (including run:start) are committed to the database
    /// before returning. Use this before publishing events that reference the current run.
    pub fn flush(&self) -> Result<(), String> {
        // VM code runs in a blocking context, where `Handle::block_on` is the
        // correct sync-to-async bridge. Async worker code should call
        // `flush_async()` instead.
        tokio::runtime::Handle::current().block_on(self.flush_async())
    }

    pub async fn flush_async(&self) -> Result<(), String> {
        let mut receivers = Vec::with_capacity(self.shards.len());
        for shard in self.shards.iter() {
            let (ack_sender, ack_receiver) = oneshot::channel();

            if shard.flush_sender.send(ack_sender).is_err() {
                return Err("Failed to send flush request - writer task has shut down".to_string());
            }
            receivers.push(ack_receiver);
        }

        for ack_receiver in receivers {
            ack_receiver
                .await
                .map_err(|_| "Flush acknowledgment was dropped".to_string())?;
        }
        self.check_failures(None)
    }

    pub async fn flush_run(&self, run_id: Uuid) -> Result<(), String> {
        let shard = self.shard_for_run(run_id);
        let (ack_sender, ack_receiver) = oneshot::channel();

        if shard.flush_sender.send(ack_sender).is_err() {
            return Err("Failed to send flush request - writer task has shut down".to_string());
        }

        ack_receiver
            .await
            .map_err(|_| "Flush acknowledgment was dropped".to_string())?;
        self.check_failures(Some(run_id))
    }

    /// Gracefully shutdown the writer, ensuring all pending writes are flushed.
    /// A caller that doesn't wait for all of it loses traces before run records.
    pub async fn shutdown(&self) -> Result<(), String> {
        self.stopping.send_replace(true);
        for step in [ShutdownStep::RunRecords, ShutdownStep::Rest] {
            let mut receivers = Vec::with_capacity(self.shards.len());
            for shard in self.shards.iter() {
                let (completion_sender, completion_receiver) = oneshot::channel();

                if shard
                    .shutdown_sender
                    .send((step, completion_sender))
                    .is_err()
                {
                    return Err(
                        "Failed to send shutdown signal - writer already shut down".to_string()
                    );
                }
                receivers.push(completion_receiver);
            }

            for completion_receiver in receivers {
                completion_receiver
                    .await
                    .map_err(|_| "Shutdown completion signal was dropped".to_string())?;
            }
        }
        self.check_failures(None)
    }

    fn check_failures(&self, run_id: Option<Uuid>) -> Result<(), String> {
        let mut failed = self
            .failed_runs
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        failed.retain(|_, at| at.elapsed() < std::time::Duration::from_secs(3600));
        let has_failure = match run_id {
            Some(id) => failed.contains_key(&id),
            None => !failed.is_empty(),
        };
        if has_failure {
            Err("Database writer could not persist the execution; retry is required".into())
        } else {
            Ok(())
        }
    }

    fn shard_count_for_db(db: &Arc<RwLock<Option<DatabasePool>>>) -> usize {
        match db.try_read().ok().and_then(|guard| guard.as_ref().cloned()) {
            Some(DatabasePool::Postgres(_)) => std::env::var("HOT_DB_WRITER_SHARDS")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(4)
                .max(1),
            _ => 1,
        }
    }

    fn pressure_stats_from_env() -> Option<Arc<DatabaseWriterPressureStats>> {
        let enabled = std::env::var("HOT_DB_WRITER_METRICS_ENABLED")
            .ok()
            .map(|value| matches!(value.as_str(), "1" | "true" | "TRUE" | "yes" | "YES"))
            .unwrap_or(false);
        enabled.then(|| Arc::new(DatabaseWriterPressureStats::new()))
    }

    pub(crate) fn shard_count(&self) -> usize {
        self.shards.len().max(1)
    }

    pub(crate) fn shard_index_for_run(&self, run_id: Uuid) -> usize {
        let bytes = run_id.as_bytes();
        let hash = u64::from_be_bytes([
            bytes[0] ^ bytes[8],
            bytes[1] ^ bytes[9],
            bytes[2] ^ bytes[10],
            bytes[3] ^ bytes[11],
            bytes[4] ^ bytes[12],
            bytes[5] ^ bytes[13],
            bytes[6] ^ bytes[14],
            bytes[7] ^ bytes[15],
        ]);
        (hash as usize) % self.shards.len().max(1)
    }

    fn shard_for_run(&self, run_id: Uuid) -> &DatabaseWriterShard {
        &self.shards[self.shard_index_for_run(run_id)]
    }

    /// Process a batch of writes optimally based on database type
    /// Critical: Separates run writes from other writes to maintain foreign key ordering
    /// Write what is pending. Once `stopping` is set, a trace batch that isn't
    /// written yet is put back in `writes` with all that comes after it, for the
    /// steps of the shutdown.
    #[allow(clippy::too_many_arguments)]
    async fn process_batch(
        db: &Arc<RwLock<Option<DatabasePool>>>,
        writes: &mut Vec<ScopedWrite>,
        shard_idx: usize,
        trigger: DatabaseWriterFlushTrigger,
        pressure_stats: Option<&DatabaseWriterPressureStats>,
        failed_runs: &StdMutex<AHashMap<Uuid, Instant>>,
        database_required: bool,
        stopping: Option<&watch::Receiver<bool>>,
    ) {
        failed_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, at| at.elapsed() < std::time::Duration::from_secs(3600));
        // A shard is a scheduling optimization, not an authorization boundary.
        // Preserve per-run ordering but never mix owners in a transaction.
        let mut groups: Vec<(Option<DatabaseScope>, Vec<DatabaseWrite>)> = Vec::new();
        for entry in std::mem::take(writes) {
            if let Some((_, batch)) = groups.iter_mut().find(|(scope, batch)| {
                *scope == entry.scope
                    && batch
                        .first()
                        .is_some_and(|write| write.run_id() == entry.write.run_id())
            }) {
                batch.push(entry.write);
            } else {
                groups.push((entry.scope, vec![entry.write]));
            }
        }
        let pool = db.read().await.clone();
        if database_required && pool.is_none() {
            failed_runs
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .extend(groups.iter().flat_map(|(_, batch)| {
                    batch.iter().map(|write| (write.run_id(), Instant::now()))
                }));
            tracing::error!("Configured database disappeared before emitter flush");
            return;
        }
        for (scope, mut batch) in groups {
            let put_back = |write| ScopedWrite {
                write,
                scope: scope.clone(),
            };
            if !writes.is_empty() {
                writes.extend(batch.into_iter().map(put_back));
                continue;
            }
            let scoped_pool = match (&pool, scope.clone()) {
                (Some(pool), Some(scope)) => Some(pool.with_scope(scope)),
                // Local CLI evaluations may have no persisted organization. They
                // cannot acquire PostgreSQL authority from a writer task.
                (Some(DatabasePool::Postgres(_)), None) => {
                    failed_runs
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .extend(batch.iter().map(|write| (write.run_id(), Instant::now())));
                    tracing::error!(
                        writes = batch.len(),
                        "DatabaseWriter rejected missing execution scope"
                    );
                    continue;
                }
                (pool, None) => pool.clone(),
                (None, Some(_)) => None,
            };
            let after_calls: Vec<DatabaseWrite> = batch
                .extract_if(.., |write| {
                    matches!(
                        write,
                        DatabaseWrite::RemaskCalls { .. } | DatabaseWrite::ReleaseBlobs { .. }
                    )
                })
                .collect();
            let remask_pool = scoped_pool.clone();
            let scoped_db = Arc::new(RwLock::new(scoped_pool));
            let run_ids: Vec<_> = batch.iter().map(DatabaseWrite::run_id).collect();
            for chunk in batch.chunks_mut(WRITE_BATCH_SIZE) {
                let mut chunk = chunk.to_vec();
                if !writes.is_empty() {
                    writes.extend(chunk.into_iter().map(put_back));
                    continue;
                }
                let written = Self::process_scoped_batch(
                    &scoped_db,
                    &mut chunk,
                    shard_idx,
                    trigger,
                    pressure_stats,
                    stopping,
                )
                .await;
                writes.extend(chunk.into_iter().map(put_back));
                if !written {
                    failed_runs
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .extend(run_ids.iter().copied().map(|id| (id, Instant::now())));
                }
            }
            for write in after_calls {
                if !writes.is_empty() {
                    writes.push(put_back(write));
                    continue;
                }
                let (execution_context, blob_store) = match write {
                    DatabaseWrite::RemaskCalls {
                        execution_context,
                        blob_store,
                    } => (execution_context, blob_store),
                    DatabaseWrite::ReleaseBlobs {
                        execution_context,
                        call_id,
                        blob_refs,
                        blob_store,
                    } => {
                        let run_id = execution_context.run_id;
                        let Some(pool) = &remask_pool else { continue };
                        if let Err(error) = Self::release_replaced_blobs(
                            pool,
                            &blob_store,
                            &execution_context,
                            call_id,
                            blob_refs,
                        )
                        .await
                        {
                            tracing::error!(
                                run_id = %run_id,
                                "DatabaseWriter: Releasing a call's replaced blobs failed: {error}"
                            );
                            failed_runs
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .insert(run_id, Instant::now());
                        }
                        continue;
                    }
                    _ => continue,
                };
                let Some(pool) = &remask_pool else { continue };
                let blobs = blob_store.as_deref();
                if let Err(error) =
                    Self::remask_calls_retrying(pool, &execution_context, blobs).await
                {
                    tracing::error!(
                        run_id = %execution_context.run_id,
                        "DatabaseWriter: Masking a run's written calls failed: {error}"
                    );
                    failed_runs
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .insert(execution_context.run_id, Instant::now());
                }
            }
        }
    }

    /// Release blob references that no row has any more. Those that fail stay
    /// in `replaced`.
    async fn release_blobs(
        store: &BlobStore,
        ctx: &ExecutionContext,
        replaced: &mut Vec<ReplacedBlob>,
    ) -> Result<(), BlobError> {
        let Some(scope) = blob_scope(ctx) else {
            return Ok(());
        };
        let mut result = Ok(());
        for (call_id, blob_ref) in std::mem::take(replaced) {
            if let Err(error) = store.release_call_ref(blob_ref, call_id, scope).await {
                replaced.push((call_id, blob_ref));
                result = Err(error);
            }
        }
        result
    }

    /// Release the blobs a call's row referred to before it was written again,
    /// through a brief database failure. When that write failed, the row still
    /// refers to them: they stay, for the pass that masks the row to release.
    async fn release_replaced_blobs(
        pool: &DatabasePool,
        store: &BlobStore,
        ctx: &ExecutionContext,
        call_id: Uuid,
        blob_refs: Vec<Uuid>,
    ) -> Result<(), RemaskError> {
        const SELECT: &str = "SELECT call_id, CAST(args AS TEXT), CAST(return_value AS TEXT), \
             CAST(flow AS TEXT), error FROM call WHERE call_id = $1";
        let mut replaced: Vec<_> = blob_refs.into_iter().map(|id| (call_id, id)).collect();
        let mut delays = REMASK_RETRY_DELAYS.into_iter();
        loop {
            let row = match pool {
                DatabasePool::Postgres(pg) => {
                    sqlx::query_as::<_, CallPayloads>(SELECT)
                        .bind(call_id)
                        .fetch_optional(pg)
                        .await
                }
                DatabasePool::Sqlite(sqlite) => {
                    sqlx::query_as::<_, CallPayloads>(SELECT)
                        .bind(call_id)
                        .fetch_optional(sqlite)
                        .await
                }
            };
            let result = match row {
                Ok(row) => {
                    if let Some((_, args, return_value, flow, _)) = row {
                        for json in [args, return_value, flow].into_iter().flatten() {
                            let held = blob_refs_in_json(&json);
                            replaced.retain(|(_, id)| !held.contains(id));
                        }
                    }
                    let released = Self::release_blobs(store, ctx, &mut replaced).await;
                    released.map_err(RemaskError::Blob)
                }
                Err(error) => Err(error.into()),
            };
            let Err(error) = result else { return Ok(()) };
            let Some(delay) = delays.next() else {
                return Err(error);
            };
            tokio::time::sleep(delay).await;
        }
    }

    /// Mask a run's written calls, through a brief database failure: nothing
    /// asks for this pass again, and once the run's process is gone nothing can.
    /// A failure holds up only this shard, whose other writes are likely failing
    /// too.
    async fn remask_calls_retrying(
        pool: &DatabasePool,
        ctx: &ExecutionContext,
        blobs: Option<&BlobStore>,
    ) -> Result<(), RemaskError> {
        // Kept from one try to the next: a row that has been written again no
        // longer names what it referred to.
        let mut replaced = Vec::new();
        let mut delays = REMASK_RETRY_DELAYS.into_iter();
        loop {
            let masked = Self::remask_calls(pool, ctx, blobs, &mut replaced).await;
            let released = match blobs {
                Some(store) => Self::release_blobs(store, ctx, &mut replaced).await,
                None => Ok(()),
            };
            let Err(error) = masked.and(released.map_err(RemaskError::Blob)) else {
                return Ok(());
            };
            let Some(delay) = delays.next() else {
                return Err(error);
            };
            tracing::warn!(
                run_id = %ctx.run_id,
                "DatabaseWriter: Masking a run's written calls failed, retrying: {error}"
            );
            tokio::time::sleep(delay).await;
        }
    }

    /// Mask what a run's call rows hold with all it has registered, the values
    /// they keep in blob storage included. Rows are read in pages, and only
    /// those that change are written. A blob that fails doesn't stop the rest.
    /// The references those rows no longer have are added to `released`, for the
    /// caller to release: a blob left with none can't be read, and is then
    /// collected.
    async fn remask_calls(
        pool: &DatabasePool,
        ctx: &ExecutionContext,
        blobs: Option<&BlobStore>,
        released: &mut Vec<ReplacedBlob>,
    ) -> Result<(), RemaskError> {
        const PAGE: i64 = 200;
        const SELECT: &str = "SELECT call_id, CAST(args AS TEXT), CAST(return_value AS TEXT), \
             CAST(flow AS TEXT), error FROM call \
             WHERE run_id = $1 AND call_id > $2 ORDER BY call_id LIMIT $3";
        let mask = RecordMask::new(&ctx.secret_values, &ctx.secret_value_hashes);
        let blobs = blobs.zip(blob_scope(ctx));
        let mut remasked_blobs = RemaskedBlobs::default();
        let mut blob_error = None;
        let mut after = Uuid::nil();
        loop {
            let rows: Vec<CallPayloads> = match pool {
                DatabasePool::Postgres(pg) => {
                    sqlx::query_as::<_, CallPayloads>(SELECT)
                        .bind(ctx.run_id)
                        .bind(after)
                        .bind(PAGE)
                        .fetch_all(pg)
                        .await?
                }
                DatabasePool::Sqlite(sqlite) => {
                    sqlx::query_as::<_, CallPayloads>(SELECT)
                        .bind(ctx.run_id)
                        .bind(after)
                        .bind(PAGE)
                        .fetch_all(sqlite)
                        .await?
                }
            };
            let Some((last, ..)) = rows.last() else {
                break;
            };
            after = *last;
            let full_page = rows.len() as i64 == PAGE;
            let mut spilled = match &blobs {
                Some((store, scope)) => {
                    let mut spilled = Self::spilled_payloads(&rows);
                    let mut payloads: Vec<_> = spilled.values_mut().collect();
                    let failed = store
                        .remask_payloads(&mut payloads, scope, &mask, &mut remasked_blobs)
                        .await;
                    blob_error = blob_error.or(failed.into_iter().next());
                    spilled
                }
                None => AHashMap::new(),
            };
            for (call_id, args, return_value, flow, error) in rows {
                let mut replaced = Vec::new();
                let mut remask = |json: &Option<String>, source: SpillSource| {
                    let json = json.as_deref()?;
                    let stored_again = spilled
                        .remove(&(call_id, source))
                        .filter(|spilled| !spilled.replaced.is_empty())
                        .and_then(|spilled| {
                            let json = serde_json::to_string(&spilled.payload).ok()?;
                            replaced.extend(spilled.replaced);
                            Some(json)
                        });
                    let masked = mask.remask_json(stored_again.as_deref().unwrap_or(json));
                    masked
                        .or(stored_again)
                        .map(|masked| sanitize_json_for_jsonb(&masked).into_owned())
                };
                let (new_args, new_return, new_flow) = (
                    remask(&args, SpillSource::CallArgs),
                    remask(&return_value, SpillSource::CallReturn),
                    remask(&flow, SpillSource::CallFlow),
                );
                let new_error = error
                    .as_deref()
                    .and_then(|error| match mask.mask_text(error) {
                        std::borrow::Cow::Borrowed(_) => None,
                        std::borrow::Cow::Owned(masked) => {
                            Some(sanitize_text_for_postgres(&masked).into_owned())
                        }
                    });
                if new_args.is_none()
                    && new_return.is_none()
                    && new_flow.is_none()
                    && new_error.is_none()
                {
                    continue;
                }
                match pool {
                    DatabasePool::Postgres(pg) => {
                        sqlx::query(
                            "UPDATE call SET args = COALESCE($2::jsonb, args), \
                             return_value = COALESCE($3::jsonb, return_value), \
                             flow = COALESCE($4::jsonb, flow), error = COALESCE($5, error) \
                             WHERE call_id = $1",
                        )
                        .bind(call_id)
                        .bind(new_args)
                        .bind(new_return)
                        .bind(new_flow)
                        .bind(new_error)
                        .execute(pg)
                        .await?;
                    }
                    DatabasePool::Sqlite(sqlite) => {
                        sqlx::query(
                            "UPDATE call SET args = COALESCE($2, args), \
                             return_value = COALESCE($3, return_value), \
                             flow = COALESCE($4, flow), error = COALESCE($5, error) \
                             WHERE call_id = $1",
                        )
                        .bind(call_id)
                        .bind(new_args)
                        .bind(new_return)
                        .bind(new_flow)
                        .bind(new_error)
                        .execute(sqlite)
                        .await?;
                    }
                }
                released.extend(replaced.into_iter().map(|blob_ref| (call_id, blob_ref)));
            }
            if !full_page {
                break;
            }
        }
        match blob_error {
            Some(error) => Err(RemaskError::Blob(error)),
            None => Ok(()),
        }
    }

    /// The payloads of `rows` that refer to blobs, by call and column.
    fn spilled_payloads(rows: &[CallPayloads]) -> AHashMap<(Uuid, SpillSource), SpilledPayload> {
        let mut spilled = AHashMap::new();
        for (call_id, args, return_value, flow, _error) in rows {
            for (json, source) in [
                (args, SpillSource::CallArgs),
                (return_value, SpillSource::CallReturn),
                (flow, SpillSource::CallFlow),
            ] {
                let Some(json) = json.as_deref().filter(|json| json.contains(BLOB_REF_TYPE)) else {
                    continue;
                };
                if let Ok(payload) = serde_json::from_str::<Val>(json) {
                    let source_id = call_id.to_string();
                    let payload = SpilledPayload {
                        payload,
                        source,
                        source_id,
                        replaced: Vec::new(),
                    };
                    spilled.insert((*call_id, source), payload);
                }
            }
        }
        spilled
    }

    /// Returns whether nothing failed. Leaves in `writes` what `process_batch`
    /// puts back.
    async fn process_scoped_batch(
        db: &Arc<RwLock<Option<DatabasePool>>>,
        writes: &mut Vec<DatabaseWrite>,
        shard_idx: usize,
        trigger: DatabaseWriterFlushTrigger,
        pressure_stats: Option<&DatabaseWriterPressureStats>,
        stopping: Option<&watch::Receiver<bool>>,
    ) -> bool {
        let mut batch_failed = false;
        if writes.is_empty() {
            return !batch_failed;
        }

        let batch_started = std::time::Instant::now();
        let input_writes = writes.len();
        let db_guard = db.read().await;
        let pool = match db_guard.as_ref() {
            Some(p) => p,
            None => {
                tracing::warn!(
                    "DatabaseWriter: No database connection, dropping {} writes",
                    writes.len()
                );
                writes.clear();
                tracing::debug!(
                    target: "hot::db_writer::timing",
                    shard_idx,
                    trigger = trigger.as_str(),
                    backend = "none",
                    input_writes,
                    run_writes = 0usize,
                    other_writes = 0usize,
                    elapsed_ms = batch_started.elapsed().as_millis() as u64,
                    outcome = "no_db",
                    "TIMING: process_batch"
                );
                if let Some(stats) = pressure_stats {
                    stats.observe_batch(input_writes, 0, 0, 0, elapsed_ms(batch_started.elapsed()));
                    stats.maybe_log();
                }
                return !batch_failed;
            }
        };
        let backend = match pool {
            DatabasePool::Sqlite(_) => "sqlite",
            DatabasePool::Postgres(_) => "postgres",
        };

        // Separate critical run writes from other writes to maintain ordering
        // run:start MUST complete before var/flow/call writes that reference it
        let batch = std::mem::take(writes);
        let (run_writes, other_writes): (Vec<_>, Vec<_>) =
            batch.into_iter().partition(DatabaseWrite::is_run_record);
        let run_write_count = run_writes.len();
        let other_write_count = other_writes.len();

        // Process run writes first. If a short successful run has both
        // run:start and run:stop pending in this shard flush, insert it once
        // already terminal instead of doing insert+update.
        let run_write_started = Instant::now();
        let mut pending_starts: AHashMap<Uuid, (ExecutionContext, chrono::DateTime<chrono::Utc>)> =
            AHashMap::new();
        for write in run_writes {
            match write {
                DatabaseWrite::RunStart {
                    execution_context,
                    event_time,
                } => {
                    pending_starts
                        .insert(execution_context.run_id, (execution_context, event_time));
                }
                DatabaseWrite::RunStop {
                    run_id,
                    event_time,
                    result,
                } => {
                    if let Some((execution_context, start_time)) = pending_starts.remove(&run_id) {
                        if let Err(e) = retry_transient_run_write("run:start+stop", run_id, || {
                            Self::write_run_start_stop(
                                pool,
                                &execution_context,
                                start_time,
                                event_time,
                                &result,
                            )
                        })
                        .await
                        {
                            batch_failed = true;
                            tracing::error!(
                                "DatabaseWriter: Coalesced run write failed for {}: {}",
                                run_id,
                                e
                            );
                        }
                    } else if let Err(e) = retry_transient_run_write("run:stop", run_id, || {
                        Self::write_run_stop(pool, run_id, event_time, &result)
                    })
                    .await
                    {
                        batch_failed = true;
                        tracing::error!("DatabaseWriter: Critical run write failed: {}", e);
                    }
                }
                DatabaseWrite::RunFail {
                    run_id,
                    event_time,
                    failure,
                } => {
                    if let Some((execution_context, start_time)) = pending_starts.remove(&run_id)
                        && let Err(e) = retry_transient_run_write("run:start", run_id, || {
                            Self::write_run_start(pool, &execution_context, start_time)
                        })
                        .await
                    {
                        batch_failed = true;
                        tracing::error!("DatabaseWriter: Critical run:start write failed: {}", e);
                    }
                    if let Err(e) = retry_transient_run_write("run:fail", run_id, || {
                        Self::write_run_fail(pool, run_id, event_time, &failure)
                    })
                    .await
                    {
                        batch_failed = true;
                        tracing::error!("DatabaseWriter: Critical run write failed: {}", e);
                    }
                }
                DatabaseWrite::RunCancel {
                    run_id,
                    event_time,
                    cancellation,
                } => {
                    if let Some((execution_context, start_time)) = pending_starts.remove(&run_id)
                        && let Err(e) = retry_transient_run_write("run:start", run_id, || {
                            Self::write_run_start(pool, &execution_context, start_time)
                        })
                        .await
                    {
                        batch_failed = true;
                        tracing::error!("DatabaseWriter: Critical run:start write failed: {}", e);
                    }
                    if let Err(e) = retry_transient_run_write("run:cancel", run_id, || {
                        Self::write_run_cancel(pool, run_id, event_time, &cancellation)
                    })
                    .await
                    {
                        batch_failed = true;
                        tracing::error!("DatabaseWriter: Critical run write failed: {}", e);
                    }
                }
                DatabaseWrite::RunInfo { run_id, info } => {
                    if let Some((execution_context, start_time)) = pending_starts.remove(&run_id)
                        && let Err(e) = retry_transient_run_write("run:start", run_id, || {
                            Self::write_run_start(pool, &execution_context, start_time)
                        })
                        .await
                    {
                        batch_failed = true;
                        tracing::error!("DatabaseWriter: Critical run:start write failed: {}", e);
                    }
                    if let Err(e) =
                        crate::db::run::Run::update_info(pool, &run_id, Some(&info)).await
                    {
                        tracing::warn!(
                            "DatabaseWriter: Run info write failed for {}: {}",
                            run_id,
                            e
                        );
                    }
                }
                DatabaseWrite::Call { .. }
                | DatabaseWrite::RemaskCalls { .. }
                | DatabaseWrite::ReleaseBlobs { .. } => {
                    unreachable!("call writes were partitioned out")
                }
            }
        }

        for (run_id, (execution_context, start_time)) in pending_starts {
            if let Err(e) = retry_transient_run_write("run:start", run_id, || {
                Self::write_run_start(pool, &execution_context, start_time)
            })
            .await
            {
                batch_failed = true;
                tracing::error!("DatabaseWriter: Critical run:start write failed: {}", e);
            }
        }
        if let Some(stats) = pressure_stats
            && run_write_count > 0
        {
            stats.observe_run_write_ms(elapsed_ms(run_write_started.elapsed()));
        }

        let mut other_write_errors = 0usize;
        let mut outcome = "run_writes_only";

        // Then process other writes
        if other_writes.is_empty() {
            let batch_elapsed_ms = elapsed_ms(batch_started.elapsed());
            tracing::debug!(
                target: "hot::db_writer::timing",
                shard_idx,
                trigger = trigger.as_str(),
                backend,
                input_writes,
                run_writes = run_write_count,
                other_writes = other_write_count,
                other_write_errors,
                elapsed_ms = batch_elapsed_ms,
                outcome,
                "TIMING: process_batch"
            );
            if let Some(stats) = pressure_stats {
                stats.observe_batch(
                    input_writes,
                    run_write_count,
                    other_write_count,
                    other_write_errors,
                    batch_elapsed_ms,
                );
                stats.maybe_log();
            }
            return !batch_failed;
        }

        let (org_id, env_id) = match Self::trace_batch_scope(pool, &other_writes).await {
            Ok(scope) => scope,
            Err(error) => {
                tracing::error!("DatabaseWriter: Rejected trace batch ownership: {error}");
                return false;
            }
        };
        let other_write_started = Instant::now();
        match pool {
            DatabasePool::Sqlite(_) => {
                match crate::store::quota::begin_sqlite(
                    pool,
                    org_id,
                    env_id,
                    crate::store::quota::QuotaKind::Call,
                )
                .await
                {
                    Ok((mut tx, budget)) => {
                        let mut failed = false;

                        for write in &other_writes {
                            if let Err(e) = Self::execute_write_sqlite(&mut *tx, write).await {
                                batch_failed = true;
                                tracing::error!(
                                    "DatabaseWriter: SQLite write failed in transaction: {}",
                                    e
                                );
                                other_write_errors += 1;
                                failed = true;
                                break;
                            }
                        }

                        if !failed && let Err(error) = budget.check_sqlite(&mut tx).await {
                            tracing::error!(
                                "DatabaseWriter: Trace storage quota rejected SQLite batch: {error}"
                            );
                            batch_failed = true;
                            other_write_errors += 1;
                            failed = true;
                        }
                        if failed {
                            if let Err(e) = tx.rollback().await {
                                batch_failed = true;
                                tracing::error!("DatabaseWriter: SQLite rollback failed: {}", e);
                                outcome = "rollback_failed";
                            } else {
                                outcome = "rolled_back";
                            }
                        } else if let Err(e) = tx.commit().await {
                            batch_failed = true;
                            tracing::error!("DatabaseWriter: SQLite commit failed: {}", e);
                            outcome = "commit_failed";
                        } else {
                            outcome = "committed";
                        }
                    }
                    Err(e) => {
                        batch_failed = true;
                        tracing::error!(
                            "DatabaseWriter: Failed to begin SQLite transaction: {}",
                            e
                        );
                        other_write_errors += other_write_count;
                        outcome = "quota_transaction_failed";
                    }
                }
            }
            DatabasePool::Postgres(_) => {
                match Self::write_postgres_calls(pool, org_id, env_id, &other_writes, stopping)
                    .await
                {
                    Ok(true) => outcome = "committed",
                    Ok(false) => {
                        *writes = other_writes;
                        outcome = "put_back";
                    }
                    Err(error) => {
                        tracing::error!(%error, "DatabaseWriter: PostgreSQL trace batch rejected");
                        batch_failed = true;
                        other_write_errors += other_write_count;
                        outcome = "rolled_back";
                    }
                }
            }
        }
        if let Some(stats) = pressure_stats {
            stats.observe_other_write_ms(elapsed_ms(other_write_started.elapsed()));
        }
        let batch_elapsed_ms = elapsed_ms(batch_started.elapsed());
        tracing::debug!(
            target: "hot::db_writer::timing",
            shard_idx,
            trigger = trigger.as_str(),
            backend,
            input_writes,
            run_writes = run_write_count,
            other_writes = other_write_count,
            other_write_errors,
            elapsed_ms = batch_elapsed_ms,
            outcome,
            "TIMING: process_batch"
        );
        if let Some(stats) = pressure_stats {
            stats.observe_batch(
                input_writes,
                run_write_count,
                other_write_count,
                other_write_errors,
                batch_elapsed_ms,
            );
            stats.maybe_log();
        }
        !batch_failed
    }

    /// One bounded multi-row UPSERT per trace chunk. Duplicate call identities
    /// (start/stop in the same chunk) are merged before PostgreSQL sees them.
    ///
    /// Returns whether they are written. They wait for a busy account until
    /// `stopping` is set. One attempt may have been about to commit then:
    /// writing the same calls again changes nothing.
    async fn write_postgres_calls(
        pool: &DatabasePool,
        org: Uuid,
        env: Uuid,
        writes: &[DatabaseWrite],
        stopping: Option<&watch::Receiver<bool>>,
    ) -> Result<bool, String> {
        let mut rows = indexmap::IndexMap::<Uuid, serde_json::Value>::new();
        for write in writes {
            let DatabaseWrite::Call {
                execution_context,
                call_id,
                parent_call_id,
                function_name,
                static_scope,
                runtime_path,
                call_depth,
                args,
                return_value,
                error,
                flow,
                file,
                line,
                column,
                position,
                start_time,
                stop_time,
                duration_us,
            } = write
            else {
                return Err("Unexpected trace write".into());
            };
            let row = serde_json::json!({
                "call_id": call_id, "run_id": execution_context.run_id,
                "parent_call_id": parent_call_id, "function_name": function_name,
                "static_scope": static_scope, "runtime_path": runtime_path, "call_depth": *call_depth as i32,
                "args": args.as_ref().map(RecordJson::text),
                "return_value": return_value.as_ref().map(RecordJson::text),
                "error": error.as_deref().map(sanitize_text_for_postgres),
                "flow": flow.as_ref().map(RecordJson::text),
                "file": file, "line": line, "column": column, "position": position,
                "start_time": start_time, "stop_time": stop_time, "duration_us": duration_us,
                "env_id": execution_context.env_id,
            });
            if let Some(old) = rows.get_mut(call_id) {
                if old["run_id"] != row["run_id"] {
                    return Err("Trace call ownership changed".into());
                }
                for (key, value) in row.as_object().unwrap() {
                    if value.is_null() {
                        continue;
                    }
                    if matches!(
                        key.as_str(),
                        "function_name" | "static_scope" | "runtime_path"
                    ) && value == "unknown"
                    {
                        continue;
                    }
                    if key == "call_depth"
                        && value == 0
                        && old[key].as_i64().is_some_and(|n| n != 0)
                    {
                        continue;
                    }
                    // A stop's start_time is a placeholder (its stop time)
                    // when its start was flushed separately: keep the earlier.
                    if key == "start_time"
                        && let (Some(kept), Some(new)) =
                            (json_timestamp(&old[key]), json_timestamp(value))
                        && kept <= new
                    {
                        continue;
                    }
                    old[key] = value.clone();
                }
            } else {
                rows.insert(*call_id, row);
            }
        }
        let count = rows.len() as i64;
        let payload = serde_json::Value::Array(rows.into_values().collect());
        let write = async {
            let mut patience = crate::store::quota::Patience::new();
            loop {
                match Self::try_write_postgres_calls(pool, org, env, &payload, count).await {
                    Ok(()) => return Ok(true),
                    Err(error) => patience.wait(error).await?,
                }
            }
        };
        let stopped = async {
            if let Some(stopping) = stopping
                && stopping
                    .clone()
                    .wait_for(|stopping| *stopping)
                    .await
                    .is_ok()
            {
                return;
            }
            std::future::pending().await
        };
        tokio::select! {
            biased;
            written = write => written,
            () = stopped => Ok(false),
        }
    }

    async fn try_write_postgres_calls(
        pool: &DatabasePool,
        org: Uuid,
        env: Uuid,
        payload: &serde_json::Value,
        count: i64,
    ) -> Result<(), crate::store::quota::AdmissionError> {
        let (mut tx, mut budget) = crate::store::quota::try_begin_postgres(
            pool,
            org,
            env,
            crate::store::quota::QuotaKind::Call,
        )
        .await?;
        // A limited account's other writers wait from here on: write, check
        // against the sizes the statement itself reports, and commit.
        let written: Result<(i64, i64, i64), sqlx::Error> = sqlx::query_as(UPSERT_CALLS_SQL)
            .bind(sqlx::types::Json(payload))
            .fetch_one(&mut *tx)
            .await;
        let admitted = match written {
            Ok((affected, _, _)) if affected != count => Err("Trace call ownership changed".into()),
            Ok((_, old, new)) => budget.replace(old, new).map_err(Into::into),
            Err(error) => Err(error.into()),
        };
        match admitted {
            Ok(()) => Ok(tx.commit().await?),
            Err(error) => {
                let _ = tx.rollback().await;
                Err(error)
            }
        }
    }

    /// Verify trace authority using the original scope before acquiring the
    /// account-wide billing lock. SQLite needs these explicit owner checks too.
    async fn trace_batch_scope(
        pool: &DatabasePool,
        writes: &[DatabaseWrite],
    ) -> Result<(Uuid, Uuid), String> {
        let mut scope = None;
        let mut run_ids = AHashSet::new();
        let mut call_owners = AHashMap::new();
        for write in writes {
            let DatabaseWrite::Call {
                execution_context,
                call_id,
                ..
            } = write
            else {
                return Err("Unexpected non-call write in trace batch".into());
            };
            let (Some(org), Some(env)) = (execution_context.org_id, execution_context.env_id)
            else {
                return Err(
                    "Trace persistence requires an exact organization and environment".into(),
                );
            };
            if org.is_nil() || env.is_nil() || scope.is_some_and(|owner| owner != (org, env)) {
                return Err("Trace batch contains incompatible execution scopes".into());
            }
            scope = Some((org, env));
            run_ids.insert(execution_context.run_id);
            if call_owners
                .insert(*call_id, execution_context.run_id)
                .is_some_and(|run| run != execution_context.run_id)
            {
                return Err("Trace call identity changed run ownership".into());
            }
        }
        let (org_id, env_id) = scope.ok_or("Empty trace batch")?;
        if let DatabasePool::Postgres(pg) = pool
            && !matches!(pg.scope().map_err(|e| e.to_string())?, DatabaseScope::Environment { org_id: org, env_id: env } if org == org_id && env == env_id)
        {
            return Err("Trace writes require their exact environment scope".into());
        }
        for run_id in run_ids {
            let owner: Option<Uuid> = match pool {
                DatabasePool::Postgres(pg) => {
                    sqlx::query_scalar("SELECT env_id FROM run WHERE run_id=$1")
                        .bind(run_id)
                        .fetch_optional(pg)
                        .await
                }
                DatabasePool::Sqlite(sqlite) => {
                    sqlx::query_scalar("SELECT env_id FROM run WHERE run_id=$1")
                        .bind(run_id)
                        .fetch_optional(sqlite)
                        .await
                }
            }
            .map_err(|e| e.to_string())?;
            if owner != Some(env_id) {
                return Err("Trace context does not own its durable run".into());
            }
        }
        for write in writes {
            let DatabaseWrite::Call {
                execution_context,
                call_id,
                parent_call_id,
                ..
            } = write
            else {
                unreachable!("validated call batch");
            };
            for id in std::iter::once(call_id).chain(parent_call_id.iter()) {
                if call_owners
                    .get(id)
                    .is_some_and(|run| *run != execution_context.run_id)
                {
                    return Err("Trace parent belongs to a different run".into());
                }
            }
        }
        Ok((org_id, env_id))
    }

    /// Execute a call write inside the admitted SQLite transaction.
    async fn execute_write_sqlite<'e, E>(
        executor: E,
        write: &DatabaseWrite,
    ) -> Result<(), sqlx::Error>
    where
        E: sqlx::Executor<'e, Database = Sqlite>,
    {
        match write {
            DatabaseWrite::Call {
                execution_context,
                call_id,
                parent_call_id,
                function_name,
                static_scope,
                runtime_path,
                call_depth,
                args,
                return_value,
                error,
                flow,
                file,
                line,
                column,
                position,
                start_time,
                stop_time,
                duration_us,
            } => {
                Self::write_call_sqlite(
                    executor,
                    execution_context,
                    *call_id,
                    *parent_call_id,
                    function_name,
                    static_scope,
                    runtime_path,
                    *call_depth,
                    args.as_ref(),
                    return_value.as_ref(),
                    error.as_deref(),
                    flow.as_ref(),
                    file.as_deref(),
                    *line,
                    *column,
                    *position,
                    *start_time,
                    *stop_time,
                    *duration_us,
                )
                .await
            }
            other => {
                tracing::warn!(
                    "DatabaseWriter: Unexpected write type in SQLite transaction batch: {:?}",
                    other
                );
                Err(sqlx::Error::Protocol(
                    "unexpected write type in SQLite batch".into(),
                ))
            }
        }
    }

    /// Build phase timing diagnostics for the run's existing JSON info field.
    fn queue_timing_info(
        ctx: &ExecutionContext,
        start_time: chrono::DateTime<chrono::Utc>,
    ) -> Option<serde_json::Value> {
        let timing = ctx.queue_timing.as_ref()?;
        let handler_dispatched_at = timing.handler_dispatched_at.unwrap_or(timing.claimed_at);
        let handler_dispatch_wait_us = handler_dispatched_at
            .signed_duration_since(timing.claimed_at)
            .num_microseconds()
            .unwrap_or(0)
            .max(0);
        let worker_preparation_us = start_time
            .signed_duration_since(handler_dispatched_at)
            .num_microseconds()
            .unwrap_or(0)
            .max(0);
        let (queue_wait_us, retry_queue_age_us) = if timing.redelivered {
            (None, Some(timing.queue_wait_us))
        } else {
            (Some(timing.queue_wait_us), None)
        };

        let mut info = serde_json::json!({
            "queue_timing": {
                "backend": timing.backend.clone(),
                "enqueued_at": timing.enqueued_at.map(|value| value.to_rfc3339()),
                "claimed_at": timing.claimed_at.to_rfc3339(),
                "queue_wait_us": queue_wait_us,
                "retry_queue_age_us": retry_queue_age_us,
                "redelivered": timing.redelivered,
                "handler_dispatched_at": handler_dispatched_at.to_rfc3339(),
                "handler_dispatch_wait_us": handler_dispatch_wait_us,
                "worker_preparation_us": worker_preparation_us,
            }
        });
        Self::add_stage_timing(
            &mut info["queue_timing"],
            timing,
            handler_dispatched_at,
            start_time,
        );
        Some(info)
    }

    /// Split the two claim-to-start windows by stage, where the worker
    /// stamped the points between them. `handler_dispatch_wait_us` is the
    /// hand-off, hydrate and handler lookup; `worker_preparation_us` is the
    /// handler's setup, its wait for a blocking slot and the VM's start.
    fn add_stage_timing(
        info: &mut serde_json::Value,
        timing: &crate::lang::event::QueueExecutionTiming,
        handler_dispatched_at: chrono::DateTime<chrono::Utc>,
        start_time: chrono::DateTime<chrono::Utc>,
    ) {
        let between = |from: chrono::DateTime<chrono::Utc>, to: chrono::DateTime<chrono::Utc>| {
            to.signed_duration_since(from)
                .num_microseconds()
                .unwrap_or(0)
                .max(0)
        };
        let stages = &timing.stages;
        if let Some(prefetch_wait_us) = stages.prefetch_wait_us {
            info["prefetch_wait_us"] = prefetch_wait_us.into();
        }
        if let Some(executor_started_at) = stages.executor_started_at {
            info["handoff_wait_us"] = between(timing.claimed_at, executor_started_at).into();
            if let Some(hydrated_at) = stages.hydrated_at {
                info["hydrate_us"] = between(executor_started_at, hydrated_at).into();
                // For a second or later handler of one event this includes
                // the handlers that ran before it, as the window it splits does.
                info["handler_lookup_us"] = between(hydrated_at, handler_dispatched_at).into();
            }
        }
        if let Some(vm_scheduled_at) = stages.vm_scheduled_at {
            let slot_wait_us = stages.blocking_slot_wait_us.unwrap_or(0);
            let setup_us = between(handler_dispatched_at, vm_scheduled_at);
            info["handler_setup_us"] = (setup_us.saturating_sub(slot_wait_us as i64).max(0)).into();
            info["blocking_slot_wait_us"] = slot_wait_us.into();
            info["vm_start_us"] = between(vm_scheduled_at, start_time).into();
        }
    }

    /// The `info` a run starts with: its queue timing, and `call_tracing:
    /// false` when the run doesn't record calls, so a run with no calls can
    /// say why.
    fn run_start_info(
        ctx: &ExecutionContext,
        start_time: chrono::DateTime<chrono::Utc>,
    ) -> Option<serde_json::Value> {
        let mut info = Self::queue_timing_info(ctx, start_time);
        if !ctx.trace_calls {
            info.get_or_insert_with(|| serde_json::json!({}))["call_tracing"] = false.into();
        }
        info
    }

    /// Write a run:start record.
    ///
    /// `start_time` is the EngineEvent timestamp captured when execution
    /// actually begins. Origin FK failures are retried because a child event
    /// can race its parent's asynchronous run:start write.
    async fn write_run_start(
        pool: &DatabasePool,
        ctx: &ExecutionContext,
        event_time: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), sqlx::Error> {
        // Use event_time which is captured when EngineEvent::run_start() is created
        // (the actual moment the run starts executing), not when this DB write happens
        let start_time = event_time;
        let timing_info = Self::run_start_info(ctx, start_time);
        tracing::debug!(
            "DatabaseWriter: Writing run:start for run_id={}, event_id={:?}, origin_run_id={:?}",
            ctx.run_id,
            ctx.event_id,
            ctx.origin_run_id
        );
        tracing::debug!(
            "DatabaseWriter: run:start values: env_id={:?}, stream_id={}, build_id={:?}, run_type_id={}, user_id={:?}",
            ctx.env_id,
            ctx.stream_id,
            ctx.build_id,
            ctx.run_type_id,
            ctx.user_id
        );

        // Retries while the parent run's own run:start has not been written
        // yet (see ORIGIN_WAIT_ATTEMPTS).
        let mut last_error: Option<sqlx::Error> = None;
        let stream_env_id = ctx.env_id.unwrap_or_default();

        for attempt in 0..ORIGIN_WAIT_ATTEMPTS {
            // Batch stream creation, run insert, stream metrics update, and
            // event handled marking into a single scoped transaction.
            let result: Result<u64, sqlx::Error> = match pool {
                DatabasePool::Postgres(pg_pool) => {
                    let mut tx = pg_pool.begin().await?;
                    sqlx::query(
                        "INSERT INTO stream (stream_id, env_id, started_at) VALUES ($1, $2, now()) ON CONFLICT (stream_id) DO NOTHING",
                    )
                    .bind(ctx.stream_id)
                    .bind(stream_env_id)
                    .execute(&mut *tx)
                    .await?;
                    let inserted = sqlx::query(
                        // Omit conflict target so PostgreSQL suppresses conflicts
                        // across both run_pkey(run_id) and run_env_ownership_idx(run_id, env_id).
                        "INSERT INTO run (run_id, env_id, stream_id, build_id, run_type_id, origin_run_id, event_id, start_time, status_id, by_user_id, retry_attempt, access_id, agent_type, info, event_handler_fn)
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
                         ON CONFLICT DO NOTHING",
                    )
                    .bind(ctx.run_id)
                    .bind(ctx.env_id)
                    .bind(ctx.stream_id)
                    .bind(ctx.build_id)
                    .bind(ctx.run_type_id)
                    .bind(ctx.origin_run_id)
                    .bind(ctx.event_id)
                    .bind(start_time)
                    .bind(1i16) // running
                    .bind(ctx.user_id)
                    .bind(ctx.retry_attempt)
                    .bind(ctx.access_id)
                    .bind(&ctx.agent_type)
                    .bind(&timing_info)
                    .bind(&ctx.event_handler_fn)
                    .execute(&mut *tx)
                    .await
                    .map(|result| result.rows_affected());
                    match inserted {
                        Ok(rows_affected) => {
                            if rows_affected > 0 {
                                sqlx::query(
                                    "UPDATE stream SET total_runs = total_runs + 1, last_activity_at = now() WHERE stream_id = $1",
                                )
                                .bind(ctx.stream_id)
                                .execute(&mut *tx)
                                .await?;
                            }
                            if let Some(evt_id) = ctx.event_id {
                                sqlx::query(crate::db::event::MARK_HANDLED_PG)
                                    .bind(evt_id)
                                    .execute(&mut *tx)
                                    .await?;
                            }
                            tx.commit().await?;
                            Ok(rows_affected)
                        }
                        Err(e) => {
                            let _ = tx.rollback().await;
                            Err(e)
                        }
                    }
                }
                DatabasePool::Sqlite(sqlite_pool) => {
                    let mut tx = sqlite_pool.begin().await?;
                    sqlx::query(
                        "INSERT OR IGNORE INTO stream (stream_id, env_id, started_at) VALUES (?, ?, datetime('now'))",
                    )
                    .bind(ctx.stream_id)
                    .bind(stream_env_id)
                    .execute(&mut *tx)
                    .await?;
                    let inserted = sqlx::query(
                        "INSERT OR IGNORE INTO run (run_id, env_id, stream_id, build_id, run_type_id, origin_run_id, event_id, start_time, status_id, by_user_id, retry_attempt, access_id, agent_type, info, event_handler_fn)
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    )
                    .bind(ctx.run_id)
                    .bind(ctx.env_id)
                    .bind(ctx.stream_id)
                    .bind(ctx.build_id)
                    .bind(ctx.run_type_id)
                    .bind(ctx.origin_run_id)
                    .bind(ctx.event_id)
                    .bind(start_time)
                    .bind(1i16) // running
                    .bind(ctx.user_id)
                    .bind(ctx.retry_attempt)
                    .bind(ctx.access_id)
                    .bind(&ctx.agent_type)
                    .bind(timing_info.as_ref().map(serde_json::Value::to_string))
                    .bind(&ctx.event_handler_fn)
                    .execute(&mut *tx)
                    .await
                    .map(|result| result.rows_affected());
                    match inserted {
                        Ok(rows_affected) => {
                            if rows_affected > 0 {
                                sqlx::query(
                                    "UPDATE stream SET total_runs = total_runs + 1, last_activity_at = datetime('now') WHERE stream_id = ?",
                                )
                                .bind(ctx.stream_id)
                                .execute(&mut *tx)
                                .await?;
                            }
                            if let Some(evt_id) = ctx.event_id {
                                sqlx::query(crate::db::event::MARK_HANDLED_SQLITE)
                                    .bind(evt_id)
                                    .execute(&mut *tx)
                                    .await?;
                            }
                            tx.commit().await?;
                            Ok(rows_affected)
                        }
                        Err(e) => {
                            let _ = tx.rollback().await;
                            Err(e)
                        }
                    }
                }
            };

            match result {
                Ok(rows_affected) => {
                    if attempt > 0 {
                        tracing::debug!(
                            "DatabaseWriter: run:start for run_id={} succeeded on attempt {}",
                            ctx.run_id,
                            attempt + 1
                        );
                    }
                    if rows_affected == 0 {
                        // Row already exists: either a placeholder from
                        // ensure_run_exists (task/file provenance) or a
                        // duplicate run:start. Backfill authoritative fields
                        // the placeholder lacks; idempotent for duplicates.
                        // Best-effort: origin_run_id can FK-fail if the parent
                        // run is also still unflushed.
                        if let Err(e) = Self::backfill_run_provenance(pool, ctx, start_time).await {
                            tracing::warn!(
                                "DatabaseWriter: run provenance backfill failed for {}: {}",
                                ctx.run_id,
                                e
                            );
                        }
                    }
                    last_error = None;
                    break;
                }
                Err(e) => {
                    // The parent's own run:start may not have landed yet.
                    let is_origin_fk_error =
                        ctx.origin_run_id.is_some() && is_unwritten_origin_error(&e);

                    if is_origin_fk_error && attempt < ORIGIN_WAIT_ATTEMPTS - 1 {
                        tracing::debug!(
                            "DatabaseWriter: origin run {:?} not written yet, retrying in {}ms (attempt {}/{})",
                            ctx.origin_run_id,
                            ORIGIN_WAIT_DELAY.as_millis(),
                            attempt + 1,
                            ORIGIN_WAIT_ATTEMPTS
                        );
                        tokio::time::sleep(ORIGIN_WAIT_DELAY).await;
                        last_error = Some(e);
                    } else {
                        // Not a retryable error or max retries reached
                        return Err(e);
                    }
                }
            }
        }

        // If we exited the loop with an error, return it
        if let Some(e) = last_error {
            return Err(e);
        }

        Ok(())
    }

    /// Backfill provenance on a pre-existing run row.
    ///
    /// `Run::ensure_run_exists` (used by `::hot::task/start`, `::hot::box/start`,
    /// and file-metadata writes) inserts placeholder rows before the emitter's
    /// authoritative `run:start` lands. Those placeholders lack `event_id`,
    /// `origin_run_id`, `agent_type`, `event_handler_fn`, and `retry_attempt`,
    /// and carry an approximate `start_time`. When the real run:start hits the
    /// insert-or-ignore conflict, this fills in what the placeholder is missing.
    /// COALESCE/LEAST/GREATEST keeps it idempotent for genuine duplicate
    /// run:start events.
    ///
    /// `origin_run_id` is backfilled in a separate, best-effort statement.
    /// File-metadata placeholders leave it NULL on purpose, and the parent's
    /// own run:start may still be unflushed, so setting it can fail the
    /// `origin_run_id` FK. Keeping it apart means that failure cannot discard
    /// the other columns (`info` timing above all).
    async fn backfill_run_provenance(
        pool: &DatabasePool,
        ctx: &ExecutionContext,
        start_time: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), sqlx::Error> {
        let timing_info = Self::run_start_info(ctx, start_time);
        match pool {
            DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "UPDATE hot.run SET
                         event_id = COALESCE(event_id, $2),
                         agent_type = COALESCE(agent_type, $3),
                         start_time = LEAST(start_time, $4),
                         info = COALESCE(info, '{}'::jsonb) || COALESCE($5, '{}'::jsonb),
                         event_handler_fn = COALESCE(event_handler_fn, $6),
                         retry_attempt = GREATEST(retry_attempt, $7)
                     WHERE run_id = $1",
                )
                .bind(ctx.run_id)
                .bind(ctx.event_id)
                .bind(&ctx.agent_type)
                .bind(start_time)
                .bind(&timing_info)
                .bind(&ctx.event_handler_fn)
                .bind(ctx.retry_attempt)
                .execute(pg_pool)
                .await?;
            }
            DatabasePool::Sqlite(sqlite_pool) => {
                let timing_info = timing_info.as_ref().map(serde_json::Value::to_string);
                sqlx::query(
                    "WITH patch AS (
                         SELECT key, value, type FROM json_each(COALESCE(?5, '{}'))
                     ),
                     existing AS (
                         SELECT key, value, type
                         FROM run, json_each(COALESCE(run.info, '{}'))
                         WHERE run.run_id = ?1
                           AND key NOT IN (SELECT key FROM patch)
                     ),
                     merged AS (
                         SELECT key, value, type FROM existing
                         UNION ALL
                         SELECT key, value, type FROM patch
                     ),
                     replacement AS (
                         SELECT COALESCE(
                             json_group_object(
                                 key,
                                 CASE
                                     WHEN type IN ('array', 'object') THEN json(value)
                                     WHEN type = 'true' THEN json('true')
                                     WHEN type = 'false' THEN json('false')
                                     WHEN type = 'null' THEN json('null')
                                     ELSE value
                                 END
                             ),
                             '{}'
                         ) AS info
                         FROM merged
                     )
                     UPDATE run SET
                         event_id = COALESCE(event_id, ?2),
                         agent_type = COALESCE(agent_type, ?3),
                         start_time = MIN(start_time, ?4),
                         info = CASE
                             WHEN ?5 IS NULL THEN info
                             ELSE (SELECT info FROM replacement)
                         END,
                         event_handler_fn = COALESCE(event_handler_fn, ?6),
                         retry_attempt = MAX(retry_attempt, ?7)
                     WHERE run_id = ?1",
                )
                .bind(ctx.run_id)
                .bind(ctx.event_id)
                .bind(&ctx.agent_type)
                .bind(start_time)
                .bind(&timing_info)
                .bind(&ctx.event_handler_fn)
                .bind(ctx.retry_attempt)
                .execute(sqlite_pool)
                .await?;
            }
        }

        if let Some(origin_run_id) = ctx.origin_run_id {
            // Nothing else revisits this row, so wait briefly for the parent's
            // own run:start, as write_run_start does, before giving up.
            let mut origin = Ok(());
            for attempt in 0..ORIGIN_WAIT_ATTEMPTS {
                if attempt > 0 {
                    tokio::time::sleep(ORIGIN_WAIT_DELAY).await;
                }
                origin = match pool {
                    DatabasePool::Postgres(pg_pool) => sqlx::query(
                        "UPDATE hot.run SET origin_run_id = $2 WHERE run_id = $1 AND origin_run_id IS NULL",
                    )
                    .bind(ctx.run_id)
                    .bind(origin_run_id)
                    .execute(pg_pool)
                    .await
                    .map(|_| ()),
                    DatabasePool::Sqlite(sqlite_pool) => sqlx::query(
                        "UPDATE run SET origin_run_id = ? WHERE run_id = ? AND origin_run_id IS NULL",
                    )
                    .bind(origin_run_id)
                    .bind(ctx.run_id)
                    .execute(sqlite_pool)
                    .await
                    .map(|_| ()),
                };
                match &origin {
                    Err(e) if is_unwritten_origin_error(e) => continue,
                    _ => break,
                }
            }
            if let Err(e) = origin {
                tracing::warn!(
                    "DatabaseWriter: origin_run_id backfill failed for {} (origin {}): {}",
                    ctx.run_id,
                    origin_run_id,
                    e
                );
            }
        }
        Ok(())
    }

    /// Write a run's start and stop together, waiting for its origin run's
    /// own run:start as write_run_start does: a short child run can finish
    /// before its parent's start is written by another writer.
    async fn write_run_start_stop(
        pool: &DatabasePool,
        ctx: &ExecutionContext,
        start_time: chrono::DateTime<chrono::Utc>,
        stop_time: chrono::DateTime<chrono::Utc>,
        result: &Val,
    ) -> Result<(), sqlx::Error> {
        let mut attempt = 1;
        loop {
            match Self::write_run_start_stop_once(pool, ctx, start_time, stop_time, result).await {
                Err(e)
                    if attempt < ORIGIN_WAIT_ATTEMPTS
                        && ctx.origin_run_id.is_some()
                        && is_unwritten_origin_error(&e) =>
                {
                    tracing::debug!(
                        "DatabaseWriter: origin run {:?} not written yet for run:start+stop, retrying in {}ms (attempt {}/{})",
                        ctx.origin_run_id,
                        ORIGIN_WAIT_DELAY.as_millis(),
                        attempt,
                        ORIGIN_WAIT_ATTEMPTS
                    );
                    attempt += 1;
                    tokio::time::sleep(ORIGIN_WAIT_DELAY).await;
                }
                outcome => return outcome,
            }
        }
    }

    async fn write_run_start_stop_once(
        pool: &DatabasePool,
        ctx: &ExecutionContext,
        start_time: chrono::DateTime<chrono::Utc>,
        stop_time: chrono::DateTime<chrono::Utc>,
        result: &Val,
    ) -> Result<(), sqlx::Error> {
        let result_json = val_to_jsonb_string(result);
        let timing_info = Self::run_start_info(ctx, start_time);
        let stream_env_id = ctx.env_id.unwrap_or_default();
        let duration_ms = duration_ms_between(start_time, stop_time).max(0);

        let rows_affected = match pool {
            DatabasePool::Postgres(pg_pool) => {
                let mut tx = pg_pool.begin().await?;
                sqlx::query(
                    "INSERT INTO stream (stream_id, env_id, started_at) VALUES ($1, $2, now()) ON CONFLICT (stream_id) DO NOTHING",
                )
                .bind(ctx.stream_id)
                .bind(stream_env_id)
                .execute(&mut *tx)
                .await?;
                // Use targetless ON CONFLICT DO NOTHING so PostgreSQL suppresses
                // conflicts across both run_pkey(run_id) and
                // run_env_ownership_idx(run_id, env_id). When a placeholder row
                // already exists, rows_affected == 0 falls through to
                // backfill_run_provenance + write_run_stop below.
                let rows_affected = sqlx::query(
                    "INSERT INTO hot.run (run_id, env_id, stream_id, build_id, run_type_id, origin_run_id, event_id, start_time, stop_time, status_id, result, by_user_id, retry_attempt, access_id, agent_type, info, event_handler_fn)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11::jsonb, $12, $13, $14, $15, $16, $17)
                     ON CONFLICT DO NOTHING",
                )
                .bind(ctx.run_id)
                .bind(ctx.env_id)
                .bind(ctx.stream_id)
                .bind(ctx.build_id)
                .bind(ctx.run_type_id)
                .bind(ctx.origin_run_id)
                .bind(ctx.event_id)
                .bind(start_time)
                .bind(stop_time)
                .bind(2i16)
                .bind(&result_json)
                .bind(ctx.user_id)
                .bind(ctx.retry_attempt)
                .bind(ctx.access_id)
                .bind(&ctx.agent_type)
                .bind(&timing_info)
                .bind(&ctx.event_handler_fn)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if rows_affected > 0 {
                    sqlx::query(
                        "UPDATE stream SET total_runs = total_runs + 1, total_duration_ms = total_duration_ms + $2, last_activity_at = now() WHERE stream_id = $1",
                    )
                    .bind(ctx.stream_id)
                    .bind(duration_ms)
                    .execute(&mut *tx)
                    .await?;
                }
                if let Some(evt_id) = ctx.event_id {
                    sqlx::query(crate::db::event::MARK_HANDLED_PG)
                        .bind(evt_id)
                        .execute(&mut *tx)
                        .await?;
                }
                tx.commit().await?;
                rows_affected
            }
            DatabasePool::Sqlite(sqlite_pool) => {
                let mut tx = sqlite_pool.begin().await?;
                sqlx::query(
                    "INSERT OR IGNORE INTO stream (stream_id, env_id, started_at) VALUES (?, ?, datetime('now'))",
                )
                .bind(ctx.stream_id)
                .bind(stream_env_id)
                .execute(&mut *tx)
                .await?;
                let rows_affected = sqlx::query(
                    "INSERT OR IGNORE INTO run (run_id, env_id, stream_id, build_id, run_type_id, origin_run_id, event_id, start_time, stop_time, status_id, result, by_user_id, retry_attempt, access_id, agent_type, info, event_handler_fn)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(ctx.run_id)
                .bind(ctx.env_id)
                .bind(ctx.stream_id)
                .bind(ctx.build_id)
                .bind(ctx.run_type_id)
                .bind(ctx.origin_run_id)
                .bind(ctx.event_id)
                .bind(start_time)
                .bind(stop_time)
                .bind(2i16)
                .bind(&result_json)
                .bind(ctx.user_id)
                .bind(ctx.retry_attempt)
                .bind(ctx.access_id)
                .bind(&ctx.agent_type)
                .bind(timing_info.as_ref().map(serde_json::Value::to_string))
                .bind(&ctx.event_handler_fn)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if rows_affected > 0 {
                    sqlx::query(
                        "UPDATE stream SET total_runs = total_runs + 1, total_duration_ms = total_duration_ms + ?, last_activity_at = datetime('now') WHERE stream_id = ?",
                    )
                    .bind(duration_ms)
                    .bind(ctx.stream_id)
                    .execute(&mut *tx)
                    .await?;
                }
                if let Some(evt_id) = ctx.event_id {
                    sqlx::query(crate::db::event::MARK_HANDLED_SQLITE)
                        .bind(evt_id)
                        .execute(&mut *tx)
                        .await?;
                }
                tx.commit().await?;
                rows_affected
            }
        };

        if rows_affected == 0 {
            // Placeholder row exists (ensure_run_exists): backfill provenance
            // the placeholder lacks before finalizing the terminal status.
            // Best-effort: origin_run_id can FK-fail if the parent run is
            // also still unflushed.
            if let Err(e) = Self::backfill_run_provenance(pool, ctx, start_time).await {
                tracing::warn!(
                    "DatabaseWriter: run provenance backfill failed for {}: {}",
                    ctx.run_id,
                    e
                );
            }
            Self::write_run_stop(pool, ctx.run_id, stop_time, result).await?;
        }

        Ok(())
    }

    /// Write a run:stop record
    async fn write_run_stop(
        pool: &DatabasePool,
        run_id: Uuid,
        event_time: chrono::DateTime<chrono::Utc>,
        result: &Val,
    ) -> Result<(), sqlx::Error> {
        let result_json = val_to_jsonb_string(result);

        let rows_affected = match pool {
            DatabasePool::Postgres(pg_pool) => {
                // Fuse the `hot.run` stop update and `hot.stream` duration/activity
                // update into one scoped PostgreSQL CTE statement, debouncing
                // `last_activity_at` to preserve HOT updates on `hot.stream`.
                let count: i64 = sqlx::query_scalar(
                    r#"
                    WITH updated AS (
                        UPDATE hot.run
                        SET stop_time = $1, status_id = $2, result = $3::jsonb
                        WHERE run_id = $4 AND status_id = $5
                        RETURNING stream_id,
                                  COALESCE(EXTRACT(EPOCH FROM (stop_time - start_time)) * 1000, 0)::bigint AS duration_ms
                    ),
                    stream_upd AS (
                        UPDATE hot.stream s
                        SET total_duration_ms = s.total_duration_ms + u.duration_ms,
                            last_activity_at = CASE
                                WHEN s.last_activity_at IS NULL OR s.last_activity_at < now() - interval '1 second'
                                THEN now()
                                ELSE s.last_activity_at
                            END
                        FROM updated u
                        WHERE s.stream_id = u.stream_id
                    )
                    SELECT COUNT(*)::bigint FROM updated
                    "#,
                )
                .bind(event_time)
                .bind(2i16) // succeeded
                .bind(&result_json)
                .bind(run_id)
                .bind(1i16) // running
                .fetch_one(pg_pool)
                .await?;
                if count == 0 {
                    Self::require_visible_terminal_run(pool, run_id).await?;
                }
                return Ok(());
            }
            DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query(
                    "UPDATE run SET stop_time = ?, status_id = ?, result = ? WHERE run_id = ? AND status_id = ?",
                )
                .bind(event_time)
                .bind(2i16) // succeeded
                .bind(&result_json)
                .bind(run_id)
                .bind(1i16) // running
                .execute(sqlite_pool)
                .await?
                .rows_affected()
            }
        };

        if rows_affected > 0 {
            Self::record_run_finished(pool, run_id).await?;
        } else {
            Self::require_visible_terminal_run(pool, run_id).await?;
        }
        Ok(())
    }

    async fn require_visible_terminal_run(
        pool: &DatabasePool,
        run_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        let status: Option<i16> = match pool {
            DatabasePool::Postgres(pool) => {
                sqlx::query_scalar("SELECT status_id FROM run WHERE run_id=$1")
                    .bind(run_id)
                    .fetch_optional(pool)
                    .await?
            }
            DatabasePool::Sqlite(pool) => {
                sqlx::query_scalar("SELECT status_id FROM run WHERE run_id=?")
                    .bind(run_id)
                    .fetch_optional(pool)
                    .await?
            }
        };
        match status {
            Some(status) if status != 1 => Ok(()),
            _ => Err(sqlx::Error::RowNotFound),
        }
    }

    /// Write a run:fail record
    /// If the run has retry config and hasn't exhausted retries, sets status to pending_retry
    /// Retry config is looked up from the event handler or schedule metadata
    async fn write_run_fail(
        pool: &DatabasePool,
        run_id: Uuid,
        event_time: chrono::DateTime<chrono::Utc>,
        failure: &Val,
    ) -> Result<(), sqlx::Error> {
        use crate::env::retry::{RetryConfig, calculate_retry_delay};

        // Store the failure value directly - the status_id already indicates failure
        let result_json = val_to_jsonb_string(failure);

        // Query run to get type, build_id, event_id, env_id, current retry attempt,
        // and status. Late `run:fail` events from detached timed-out VMs must not
        // overwrite a terminal run or schedule a duplicate retry.
        let run_info: Option<RunInfo> = match pool {
            DatabasePool::Postgres(pg_pool) => {
                sqlx::query_as("SELECT run_type_id, build_id, event_id, env_id, retry_attempt, status_id, event_handler_fn FROM hot.run WHERE run_id = $1")
                    .bind(run_id)
                    .fetch_optional(pg_pool)
                    .await?
            }
            DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_as("SELECT run_type_id, build_id, event_id, env_id, retry_attempt, status_id, event_handler_fn FROM run WHERE run_id = ?")
                    .bind(run_id)
                    .fetch_optional(sqlite_pool)
                    .await?
            }
        };

        let Some((
            run_type_id,
            build_id,
            event_id,
            env_id,
            retry_attempt,
            status_id,
            event_handler_fn,
        )) = run_info
        else {
            return Err(sqlx::Error::RowNotFound);
        };

        if status_id != 1 {
            tracing::debug!(
                run_id = %run_id,
                status_id,
                "Ignoring late run:fail for non-running run"
            );
            return Ok(());
        }

        // Look up retry config from handler/schedule metadata based on run type
        let retry_config = match run_type_id {
            2 => {
                // Event run - look up its event handler
                Self::get_event_handler_retry_config(
                    pool,
                    build_id,
                    event_id,
                    event_handler_fn.as_deref(),
                )
                .await
            }
            3 => {
                // Schedule run - look up schedule
                Self::get_schedule_retry_config(pool, build_id, event_id).await
            }
            _ => {
                // Call, Run, Eval, Repl - no automatic retry
                RetryConfig::default()
            }
        };

        // Check if we should retry (current attempt < max_retries)
        let should_retry = retry_config.max_retries > 0 && retry_attempt < retry_config.max_retries;

        if should_retry {
            // A run's worker looks for requests to cancel it about once a
            // second, so it can fail before the worker sees one. The scheduler
            // looks again before it queues the retry.
            match crate::db::CancelRequest::reason_for(pool, &run_id, event_id.as_ref()).await {
                Ok(Some(reason)) => {
                    let cancellation = crate::db::run::cancellation(&reason);
                    let cancellation = serde_json::from_value(cancellation).unwrap_or(Val::Null);
                    return Self::write_run_cancel(pool, run_id, event_time, &cancellation).await;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%run_id, %error, "Could not check whether a failed run was to be cancelled");
                }
            }

            // Calculate next retry time using backoff strategy
            let delay_ms = calculate_retry_delay(
                retry_config.delay_ms,
                retry_attempt,
                retry_config.backoff,
                retry_config.max_delay_ms,
                retry_config.jitter,
            );
            let next_retry_at = event_time + chrono::Duration::milliseconds(delay_ms);
            let new_attempt = retry_attempt + 1;

            tracing::info!(
                "Run {} failed, scheduling retry {}/{} at {} (delay: {}ms, backoff: {:?})",
                run_id,
                new_attempt,
                retry_config.max_retries,
                next_retry_at,
                delay_ms,
                retry_config.backoff
            );

            let updated = match pool {
                DatabasePool::Postgres(pg_pool) => {
                    sqlx::query(
                        "UPDATE hot.run SET stop_time = $1, status_id = $2, result = $3::jsonb, retry_attempt = $4, next_retry_at = $5 WHERE run_id = $6 AND status_id = $7"
                    )
                    .bind(event_time)
                    .bind(5i16) // pending_retry
                    .bind(&result_json)
                    .bind(new_attempt)
                    .bind(next_retry_at)
                    .bind(run_id)
                    .bind(1i16) // running
                    .execute(pg_pool)
                    .await?
                    .rows_affected()
                }
                DatabasePool::Sqlite(sqlite_pool) => {
                    sqlx::query(
                        "UPDATE run SET stop_time = ?, status_id = ?, result = ?, retry_attempt = ?, next_retry_at = ? WHERE run_id = ? AND status_id = ?",
                    )
                    .bind(event_time)
                    .bind(5i16) // pending_retry
                    .bind(&result_json)
                    .bind(new_attempt)
                    .bind(next_retry_at)
                    .bind(run_id)
                    .bind(1i16) // running
                    .execute(sqlite_pool)
                    .await?
                    .rows_affected()
                }
            };
            if updated == 0 {
                tracing::debug!(
                    run_id = %run_id,
                    "Skipped retry scheduling for run that is no longer running"
                );
                return Ok(());
            }
            Self::record_run_finished(pool, run_id).await?;
        } else {
            // No retries or exhausted - mark as failed and publish alert
            if retry_config.max_retries > 0 {
                tracing::info!(
                    "Run {} failed after {} retry attempts (max: {})",
                    run_id,
                    retry_attempt,
                    retry_config.max_retries
                );
            }

            let updated = Self::update_run_failed(
                pool,
                run_id,
                event_time,
                &result_json,
                Some(env_id),
                Some(run_type_id),
            )
            .await?;
            if !updated {
                tracing::debug!(
                    run_id = %run_id,
                    "Skipped run:fail update for run that is no longer running"
                );
            }
        }

        Ok(())
    }

    async fn record_run_finished(pool: &DatabasePool, run_id: Uuid) -> Result<(), sqlx::Error> {
        crate::db::stream::Stream::record_run_finished(pool, &run_id)
            .await
            .map_err(|e| {
                sqlx::Error::Protocol(format!("Failed to update stream run metrics: {}", e))
            })
    }

    /// Helper to update run as failed and publish alert
    async fn update_run_failed(
        pool: &DatabasePool,
        run_id: Uuid,
        event_time: chrono::DateTime<chrono::Utc>,
        result_json: &str,
        env_id: Option<Uuid>,
        run_type_id: Option<i16>,
    ) -> Result<bool, sqlx::Error> {
        let (rows_affected, stream_already_updated) = match pool {
            DatabasePool::Postgres(pg_pool) => {
                let count: i64 = sqlx::query_scalar(
                    r#"
                    WITH updated AS (
                        UPDATE hot.run
                        SET stop_time = $1, status_id = $2, result = $3::jsonb
                        WHERE run_id = $4 AND status_id = $5
                        RETURNING stream_id,
                                  COALESCE(EXTRACT(EPOCH FROM (stop_time - start_time)) * 1000, 0)::bigint AS duration_ms
                    ),
                    stream_upd AS (
                        UPDATE hot.stream s
                        SET total_duration_ms = s.total_duration_ms + u.duration_ms,
                            last_activity_at = CASE
                                WHEN s.last_activity_at IS NULL OR s.last_activity_at < now() - interval '1 second'
                                THEN now()
                                ELSE s.last_activity_at
                            END
                        FROM updated u
                        WHERE s.stream_id = u.stream_id
                    )
                    SELECT COUNT(*)::bigint FROM updated
                    "#,
                )
                .bind(event_time)
                .bind(3i16) // failed
                .bind(result_json)
                .bind(run_id)
                .bind(1i16) // running
                .fetch_one(pg_pool)
                .await?;
                (count.max(0) as u64, true)
            }
            DatabasePool::Sqlite(sqlite_pool) => (
                sqlx::query(
                    "UPDATE run SET stop_time = ?, status_id = ?, result = ? WHERE run_id = ? AND status_id = ?",
                )
                .bind(event_time)
                .bind(3i16) // failed
                .bind(result_json)
                .bind(run_id)
                .bind(1i16) // running
                .execute(sqlite_pool)
                .await?
                .rows_affected(),
                false,
            ),
        };

        if rows_affected == 0 {
            return Ok(false);
        }

        if !stream_already_updated {
            Self::record_run_finished(pool, run_id).await?;
        }

        // Publish run:failed alert if we have env_id
        // Skip for task-type runs (id=7) — the task worker handles its own task:failed alerts
        if let Some(env_id) = env_id
            && run_type_id != Some(7)
        {
            Self::publish_run_failed_alert(pool, run_id, env_id, result_json).await;
        }

        Ok(true)
    }

    /// Publish a run:failed alert (async, doesn't block)
    async fn publish_run_failed_alert(
        pool: &DatabasePool,
        run_id: Uuid,
        env_id: Uuid,
        result_json: &str,
    ) {
        use crate::db::alert::publish_alert;

        // Get org_id from env
        let org_id: Option<Uuid> = match pool {
            DatabasePool::Postgres(pg_pool) => {
                sqlx::query_scalar("SELECT org_id FROM env WHERE env_id = $1")
                    .bind(env_id)
                    .fetch_optional(pg_pool)
                    .await
                    .ok()
                    .flatten()
            }
            DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_scalar("SELECT org_id FROM env WHERE env_id = ?")
                    .bind(env_id)
                    .fetch_optional(sqlite_pool)
                    .await
                    .ok()
                    .flatten()
            }
        };

        let Some(org_id) = org_id else {
            tracing::warn!(
                "Could not find org_id for env {} when publishing run:failed alert",
                env_id
            );
            return;
        };

        // Build alert data
        let data = serde_json::json!({
            "run_id": run_id.to_string(),
            "env_id": env_id.to_string(),
            "error": serde_json::from_str::<serde_json::Value>(result_json).unwrap_or_default(),
            "timestamp": chrono::Utc::now().to_rfc3339(),
        });

        // Publish alert (fire and forget - don't fail the run update if alert fails)
        match publish_alert(pool, &org_id, &env_id, "run:failed", &data).await {
            Ok(alert) => {
                tracing::debug!(
                    "Published run:failed alert {} for run {}",
                    alert.alert_id,
                    run_id
                );
            }
            Err(e) => {
                tracing::error!(
                    "Failed to publish run:failed alert for run {}: {}",
                    run_id,
                    e
                );
            }
        }
    }

    /// Get retry config from the metadata of the run's event handler. A run
    /// from before runs named their handler goes by its event's first handler.
    async fn get_event_handler_retry_config(
        pool: &DatabasePool,
        build_id: Option<Uuid>,
        event_id: Option<Uuid>,
        event_handler_fn: Option<&str>,
    ) -> crate::env::retry::RetryConfig {
        use crate::env::retry::RetryConfig;

        let Some(build_id) = build_id else {
            return RetryConfig::default();
        };
        let Some(event_id) = event_id else {
            return RetryConfig::default();
        };

        // Get event type from event
        let event_type: Option<String> = match pool {
            DatabasePool::Postgres(pg_pool) => {
                sqlx::query_scalar("SELECT event_type FROM hot.event WHERE event_id = $1")
                    .bind(event_id)
                    .fetch_optional(pg_pool)
                    .await
                    .ok()
                    .flatten()
            }
            DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_scalar("SELECT event_type FROM event WHERE event_id = ?")
                    .bind(event_id)
                    .fetch_optional(sqlite_pool)
                    .await
                    .ok()
                    .flatten()
            }
        };

        let Some(event_type) = event_type else {
            return RetryConfig::default();
        };

        // Look up event handler by build_id, event_type and function
        let meta: Option<serde_json::Value> = match pool {
            DatabasePool::Postgres(pg_pool) => {
                sqlx::query_scalar(
                    "SELECT meta FROM hot.event_handler WHERE build_id = $1 AND event_type = $2 AND ($3::text IS NULL OR ns || '/' || var = $3) LIMIT 1"
                )
                .bind(build_id)
                .bind(&event_type)
                .bind(event_handler_fn)
                .fetch_optional(pg_pool)
                .await
                .ok()
                .flatten()
            }
            DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_scalar(
                    "SELECT meta FROM event_handler WHERE build_id = ?1 AND event_type = ?2 AND (?3 IS NULL OR ns || '/' || var = ?3) LIMIT 1"
                )
                .bind(build_id)
                .bind(&event_type)
                .bind(event_handler_fn)
                .fetch_optional(sqlite_pool)
                .await
                .ok()
                .flatten()
            }
        };

        RetryConfig::from_meta(meta.as_ref())
    }

    /// Get retry config from schedule metadata
    async fn get_schedule_retry_config(
        pool: &DatabasePool,
        build_id: Option<Uuid>,
        event_id: Option<Uuid>,
    ) -> crate::env::retry::RetryConfig {
        use crate::env::retry::RetryConfig;

        let Some(build_id) = build_id else {
            return RetryConfig::default();
        };
        let Some(event_id) = event_id else {
            return RetryConfig::default();
        };

        // Get function name from event data (hot:schedule events store fn in event_data)
        let fn_name: Option<String> = match pool {
            DatabasePool::Postgres(pg_pool) => {
                sqlx::query_scalar("SELECT event_data->>'fn' FROM hot.event WHERE event_id = $1")
                    .bind(event_id)
                    .fetch_optional(pg_pool)
                    .await
                    .ok()
                    .flatten()
            }
            DatabasePool::Sqlite(sqlite_pool) => sqlx::query_scalar(
                "SELECT json_extract(event_data, '$.fn') FROM event WHERE event_id = ?",
            )
            .bind(event_id)
            .fetch_optional(sqlite_pool)
            .await
            .ok()
            .flatten(),
        };

        let Some(fn_name) = fn_name else {
            return RetryConfig::default();
        };

        crate::db::Schedule::get_retry_config_by_build_fn(pool, &build_id, &fn_name).await
    }

    /// Write a run:cancel record
    async fn write_run_cancel(
        pool: &DatabasePool,
        run_id: Uuid,
        event_time: chrono::DateTime<chrono::Utc>,
        cancellation: &Val,
    ) -> Result<(), sqlx::Error> {
        // Store the cancellation value directly - the status_id already indicates cancellation
        // No need to wrap in a Result type since that's implied by the status
        let result_json = val_to_jsonb_string(cancellation);

        // Get env_id and run_type_id before updating so we can publish the alert
        let run_cancel_info: Option<(Uuid, i16)> = match pool {
            DatabasePool::Postgres(pg_pool) => {
                sqlx::query_as("SELECT env_id, run_type_id FROM hot.run WHERE run_id = $1")
                    .bind(run_id)
                    .fetch_optional(pg_pool)
                    .await
                    .ok()
                    .flatten()
            }
            DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_as("SELECT env_id, run_type_id FROM run WHERE run_id = ?")
                    .bind(run_id)
                    .fetch_optional(sqlite_pool)
                    .await
                    .ok()
                    .flatten()
            }
        };

        // Only transition a *running* run to cancelled. A late run:cancel from a
        // detached, cooperatively-cancelled VM (e.g. one signalled by the worker
        // run-timeout backstop, which already recorded the run as failed) must not
        // overwrite a terminal status.
        let rows_affected = match pool {
            DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "UPDATE hot.run SET stop_time = $1, status_id = $2, result = $3::jsonb WHERE run_id = $4 AND status_id = $5"
                )
                .bind(event_time)
                .bind(4i16) // cancelled
                .bind(&result_json)
                .bind(run_id)
                .bind(1i16) // running
                .execute(pg_pool)
                .await?
                .rows_affected()
            }
            DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query(
                    "UPDATE run SET stop_time = ?, status_id = ?, result = ? WHERE run_id = ? AND status_id = ?",
                )
                .bind(event_time)
                .bind(4i16) // cancelled
                .bind(&result_json)
                .bind(run_id)
                .bind(1i16) // running
                .execute(sqlite_pool)
                .await?
                .rows_affected()
            }
        };

        if rows_affected == 0 {
            Self::require_visible_terminal_run(pool, run_id).await?;
            tracing::debug!(
                run_id = %run_id,
                "Ignoring late run:cancel for run that is no longer running"
            );
            return Ok(());
        }

        Self::record_run_finished(pool, run_id).await?;

        // Publish run:cancelled alert if we have env_id
        // Skip for task-type runs (id=7) — the task worker handles its own task:cancelled alerts
        if let Some((env_id, run_type_id)) = run_cancel_info
            && run_type_id != 7
        {
            Self::publish_run_cancelled_alert(pool, run_id, env_id, &result_json).await;
        }

        Ok(())
    }

    /// Publish a run:cancelled alert (async, doesn't block)
    async fn publish_run_cancelled_alert(
        pool: &DatabasePool,
        run_id: Uuid,
        env_id: Uuid,
        result_json: &str,
    ) {
        use crate::db::alert::publish_alert;

        // Get org_id from env
        let org_id: Option<Uuid> = match pool {
            DatabasePool::Postgres(pg_pool) => {
                sqlx::query_scalar("SELECT org_id FROM env WHERE env_id = $1")
                    .bind(env_id)
                    .fetch_optional(pg_pool)
                    .await
                    .ok()
                    .flatten()
            }
            DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_scalar("SELECT org_id FROM env WHERE env_id = ?")
                    .bind(env_id)
                    .fetch_optional(sqlite_pool)
                    .await
                    .ok()
                    .flatten()
            }
        };

        let Some(org_id) = org_id else {
            tracing::warn!(
                "Could not find org_id for env {} when publishing run:cancelled alert",
                env_id
            );
            return;
        };

        // Build alert data
        let data = serde_json::json!({
            "run_id": run_id.to_string(),
            "env_id": env_id.to_string(),
            "reason": serde_json::from_str::<serde_json::Value>(result_json).unwrap_or_default(),
            "timestamp": chrono::Utc::now().to_rfc3339(),
        });

        // Publish alert (fire and forget)
        match publish_alert(pool, &org_id, &env_id, "run:cancelled", &data).await {
            Ok(alert) => {
                tracing::debug!(
                    "Published run:cancelled alert {} for run {}",
                    alert.alert_id,
                    run_id
                );
            }
            Err(e) => {
                tracing::error!(
                    "Failed to publish run:cancelled alert for run {}: {}",
                    run_id,
                    e
                );
            }
        }
    }

    /// Write a call record to SQLite using UPSERT (pool connection or transaction).
    #[allow(clippy::too_many_arguments)]
    async fn write_call_sqlite<'e, E>(
        executor: E,
        ctx: &ExecutionContext,
        call_id: Uuid,
        parent_call_id: Option<Uuid>,
        function_name: &str,
        static_scope: &str,
        runtime_path: &str,
        call_depth: i64,
        args: Option<&RecordJson>,
        return_value: Option<&RecordJson>,
        error: Option<&str>,
        flow: Option<&RecordJson>,
        file: Option<&str>,
        line: Option<i64>,
        column: Option<i64>,
        position: Option<i64>,
        start_time: Option<chrono::DateTime<chrono::Utc>>,
        stop_time: Option<chrono::DateTime<chrono::Utc>>,
        duration_us: Option<i64>,
    ) -> Result<(), sqlx::Error>
    where
        E: sqlx::Executor<'e, Database = Sqlite>,
    {
        let args = args.map(RecordJson::text);
        let return_value = return_value.map(RecordJson::text);
        let error_safe = error.map(sanitize_text_for_postgres);
        let flow = flow.map(RecordJson::text);

        let result = sqlx::query(
            "INSERT INTO call (call_id, run_id, parent_call_id, function_name, static_scope, runtime_path, call_depth, args, return_value, error, flow, start_time, stop_time, duration_us, file, line, \"column\", position, size, env_id)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
                 COALESCE(length(CAST(?8 AS BLOB)), 0) + COALESCE(length(CAST(?9 AS BLOB)), 0) +
                 COALESCE(length(CAST(?10 AS BLOB)), 0) + COALESCE(length(CAST(?11 AS BLOB)), 0) + 50, ?19
             WHERE ?3 IS NULL OR NOT EXISTS (SELECT 1 FROM call parent WHERE parent.call_id=?3 AND parent.run_id<>?2)
             ON CONFLICT (call_id) DO UPDATE SET
                 stop_time = COALESCE(excluded.stop_time, call.stop_time),
                 return_value = COALESCE(excluded.return_value, call.return_value),
                 error = COALESCE(excluded.error, call.error),
                 flow = COALESCE(excluded.flow, call.flow),
                 duration_us = COALESCE(excluded.duration_us, call.duration_us),
                 -- A stop flushed after its start carries the stop time as a NOT NULL
                 -- placeholder, so the earlier start always wins.
                 start_time = CASE WHEN excluded.start_time IS NULL OR julianday(call.start_time) <= julianday(excluded.start_time) THEN call.start_time ELSE excluded.start_time END,
                 parent_call_id = COALESCE(excluded.parent_call_id, call.parent_call_id),
                 -- Use NULLIF to treat 'unknown' as NULL, preferring real function names
                 function_name = COALESCE(NULLIF(excluded.function_name, 'unknown'), NULLIF(call.function_name, 'unknown'), 'unknown'),
                 static_scope = COALESCE(NULLIF(excluded.static_scope, 'unknown'), NULLIF(call.static_scope, 'unknown'), 'unknown'),
                 runtime_path = COALESCE(NULLIF(excluded.runtime_path, 'unknown'), NULLIF(call.runtime_path, 'unknown'), 'unknown'),
                 call_depth = CASE WHEN excluded.call_depth = 0 AND call.call_depth != 0 THEN call.call_depth ELSE COALESCE(excluded.call_depth, call.call_depth) END,
                 args = COALESCE(excluded.args, call.args),
                 file = COALESCE(excluded.file, call.file),
                 line = COALESCE(excluded.line, call.line),
                 \"column\" = COALESCE(excluded.\"column\", call.\"column\"),
                 position = COALESCE(excluded.position, call.position),
                 size = COALESCE(length(CAST(COALESCE(excluded.args, call.args) AS BLOB)), 0) +
                        COALESCE(length(CAST(COALESCE(excluded.return_value, call.return_value) AS BLOB)), 0) +
                        COALESCE(length(CAST(COALESCE(excluded.flow, call.flow) AS BLOB)), 0) +
                        COALESCE(length(CAST(COALESCE(excluded.error, call.error) AS BLOB)), 0) + 50
             WHERE call.run_id = excluded.run_id",
        )
        .bind(call_id)
        .bind(ctx.run_id)
        .bind(parent_call_id)
        .bind(function_name)
        .bind(static_scope)
        .bind(runtime_path)
        .bind(call_depth as i32)
        .bind(args.as_deref())
        .bind(return_value.as_deref())
        .bind(error_safe.as_deref())
        .bind(flow.as_deref())
        .bind(start_time)
        .bind(stop_time)
        .bind(duration_us)
        .bind(file)
        .bind(line)
        .bind(column)
        .bind(position)
        .bind(ctx.env_id)
        .execute(executor)
        .await?;
        if result.rows_affected() != 1 {
            return Err(sqlx::Error::Protocol(
                "Trace call or parent ownership changed".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::bytecode::LambdaInfo;

    fn trace_write(
        ctx: &ExecutionContext,
        call_id: Uuid,
        args: Option<&str>,
        error: &str,
    ) -> DatabaseWrite {
        DatabaseWrite::Call {
            execution_context: Box::new(ctx.clone()),
            call_id,
            parent_call_id: None,
            function_name: "test/trace".into(),
            static_scope: "test/trace".into(),
            runtime_path: "test/trace".into(),
            call_depth: 0,
            args: args.map(RecordJson::from),
            return_value: None,
            error: Some(error.into()),
            flow: None,
            file: None,
            line: None,
            column: None,
            position: None,
            start_time: Some(chrono::Utc::now()),
            stop_time: None,
            duration_us: None,
        }
    }

    #[tokio::test]
    async fn postgres_trace_batch_merges_calls_and_admits_one_of_two_concurrent_over_quota_writers()
    {
        use sqlx::Executor;
        let Ok(uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
            return;
        };
        let admin = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&uri)
            .await
            .unwrap();
        let name = format!("review_trace_{}", Uuid::new_v4().simple());
        admin
            .execute(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .await
            .unwrap();
        let mut url = url::Url::parse(&uri).unwrap();
        url.set_path(&name);
        let conf = crate::val!({"uri":url.to_string(),"schema":"hot","rls":{"enforce":false}});
        crate::db::run_migrations(&conf).await.unwrap();
        let db = crate::db::create_db_pool(&conf).await.unwrap();
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let db = db.with_scope(DatabaseScope::Environment {
            org_id: data.org_id,
            env_id: data.env_id,
        });
        let ctx = ExecutionContext::new(
            data.run_id,
            data.stream_id,
            4,
            Some(data.env_id),
            Some(data.org_id),
            Some(data.user_id),
            Some(data.build_id),
        );
        let id = Uuid::now_v7();
        let first = trace_write(&ctx, id, Some("[1]"), "before");
        let mut last = trace_write(&ctx, id, None, "after");
        if let DatabaseWrite::Call {
            return_value,
            stop_time,
            ..
        } = &mut last
        {
            *return_value = Some("42".into());
            *stop_time = Some(chrono::Utc::now());
        }
        DatabaseWriter::write_postgres_calls(&db, data.org_id, data.env_id, &[first, last], None)
            .await
            .unwrap();
        let DatabasePool::Postgres(pool) = &db else {
            unreachable!()
        };
        let row: (String, String, String) =
            sqlx::query_as("SELECT args::text,return_value::text,error FROM call WHERE call_id=$1")
                .bind(id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(row, ("[1]".into(), "42".into(), "after".into()));
        let used: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(call_bytes),0)::bigint FROM usage_storage WHERE env_id=$1",
        )
        .bind(data.env_id)
        .fetch_one(pool)
        .await
        .unwrap();
        let features = serde_json::json!({"call_storage_bytes":used+80});
        sqlx::query("UPDATE org SET features=$1 WHERE org_id=$2")
            .bind(sqlx::types::Json(features))
            .bind(data.org_id)
            .execute(pool)
            .await
            .unwrap();
        let one = vec![trace_write(&ctx, Uuid::now_v7(), None, &"x".repeat(20))];
        let two = vec![trace_write(&ctx, Uuid::now_v7(), None, &"x".repeat(20))];
        let (one, two) = tokio::join!(
            DatabaseWriter::write_postgres_calls(&db, data.org_id, data.env_id, &one, None),
            DatabaseWriter::write_postgres_calls(&db, data.org_id, data.env_id, &two, None)
        );
        assert_eq!(
            usize::from(one.is_ok()) + usize::from(two.is_ok()),
            1,
            "{one:?} {two:?}"
        );
        pool.close().await;
        admin
            .execute(sqlx::AssertSqlSafe(format!(
                "DROP DATABASE {name} WITH (FORCE)"
            )))
            .await
            .unwrap();
    }

    /// Many writers of one account can queue for its lock for longer than one
    /// `lock-timeout-ms`. None of their writes may be lost, and the limit must
    /// still hold to the byte when they all get in.
    /// A process that stops waits only so long for its writer. While an account
    /// stays busy, its runs' ends don't wait behind their traces.
    #[tokio::test]
    async fn postgres_shutdown_writes_run_ends_before_a_busy_account_is_free() {
        use sqlx::{Connection, Executor};
        let Ok(uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
            eprintln!("skipping: HOT_TEST_POSTGRES_URI not set");
            return;
        };
        let mut admin = sqlx::PgConnection::connect(&uri).await.unwrap();
        let name = format!("review_stop_{}", Uuid::new_v4().simple());
        let create = format!("CREATE DATABASE {name}");
        admin.execute(sqlx::AssertSqlSafe(create)).await.unwrap();
        let mut url = url::Url::parse(&uri).unwrap();
        url.set_path(&name);
        let conf = crate::val!({
            "uri": url.to_string(),
            "schema": "hot",
            // One attempt may wait for longer than the process does.
            "lock-timeout-ms": 60_000i64,
            "rls": {"enforce": false},
        });
        crate::db::run_migrations(&conf).await.unwrap();
        let db = crate::db::create_db_pool(&conf).await.unwrap();
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let mut holder = sqlx::PgConnection::connect(url.as_str()).await.unwrap();
        sqlx::query(
            r#"UPDATE hot.org SET features='{"call_storage_bytes":100000}' WHERE org_id=$1"#,
        )
        .bind(data.org_id)
        .execute(&mut holder)
        .await
        .unwrap();

        let writer = DatabaseWriter::new(Arc::new(RwLock::new(Some(db))));
        // More runs than the writer has shards, so that some share one.
        let runs: Vec<_> = (0..writer.shards.len() + 2)
            .map(|_| {
                ExecutionContext::new(
                    Uuid::now_v7(),
                    data.stream_id,
                    4,
                    Some(data.env_id),
                    Some(data.user_id),
                    Some(data.org_id),
                    Some(data.build_id),
                )
            })
            .collect();
        let now = chrono::Utc::now();
        for run in &runs {
            writer.write(DatabaseWrite::RunStart {
                execution_context: run.clone(),
                event_time: now,
            });
        }
        for run in &runs {
            writer.flush_run(run.run_id).await.unwrap();
        }

        let mut held = holder.begin().await.unwrap();
        sqlx::query("SELECT org_id FROM hot.org WHERE org_id=$1 FOR NO KEY UPDATE")
            .bind(data.org_id)
            .execute(&mut *held)
            .await
            .unwrap();
        for run in &runs {
            writer.write(trace_write(run, Uuid::now_v7(), None, "traced"));
        }
        // Each shard waits for the lock when the runs end.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        for run in &runs {
            writer.write(DatabaseWrite::RunStop {
                run_id: run.run_id,
                event_time: now,
                result: Val::Null,
            });
        }

        let mut reader = sqlx::PgConnection::connect(url.as_str()).await.unwrap();
        let all_ended = async {
            loop {
                let running: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM hot.run WHERE run_id = ANY($1) AND status_id <> 2",
                )
                .bind(runs.iter().map(|run| run.run_id).collect::<Vec<_>>())
                .fetch_one(&mut reader)
                .await
                .unwrap();
                if running == 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        };
        let mut shutdown = std::pin::pin!(writer.shutdown());
        tokio::select! {
            result = &mut shutdown => panic!("the traces can't be written yet: {result:?}"),
            ended = tokio::time::timeout(std::time::Duration::from_secs(10), all_ended) => {
                ended.expect("the runs' ends are written while the account is busy");
            }
        }

        // The traces follow when there is time for them.
        held.commit().await.unwrap();
        shutdown.await.unwrap();
        let traces: i64 = sqlx::query_scalar("SELECT count(*) FROM hot.call")
            .fetch_one(&mut holder)
            .await
            .unwrap();
        assert_eq!(traces, runs.len() as i64);
        let drop = format!("DROP DATABASE {name} WITH (FORCE)");
        admin.execute(sqlx::AssertSqlSafe(drop)).await.unwrap();
    }

    #[tokio::test]
    async fn postgres_writes_outlast_a_busy_account_lock_and_keep_its_limit() {
        use crate::store::Store;
        use sqlx::{Connection, Executor};
        let Ok(uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
            eprintln!("skipping: HOT_TEST_POSTGRES_URI not set");
            return;
        };
        let mut admin = sqlx::PgConnection::connect(&uri).await.unwrap();
        let name = format!("review_lock_{}", Uuid::new_v4().simple());
        let create = format!("CREATE DATABASE {name}");
        admin.execute(sqlx::AssertSqlSafe(create)).await.unwrap();
        let mut url = url::Url::parse(&uri).unwrap();
        url.set_path(&name);
        let conf = crate::val!({
            "uri": url.to_string(),
            "schema": "hot",
            "lock-timeout-ms": 200i64,
            "rls": {"enforce": false},
        });
        crate::db::run_migrations(&conf).await.unwrap();
        let db = crate::db::create_db_pool(&conf).await.unwrap();
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let (org, env) = (data.org_id, data.env_id);
        let db = db.with_scope(DatabaseScope::Environment {
            org_id: org,
            env_id: env,
        });
        let ctx = ExecutionContext::new(
            data.run_id,
            data.stream_id,
            4,
            Some(env),
            Some(org),
            Some(data.user_id),
            Some(data.build_id),
        );
        // `trace_write` with a 20 byte error is 70 bytes.
        let limit = async |sql: &str| {
            let mut conn = sqlx::PgConnection::connect(url.as_str()).await.unwrap();
            sqlx::query(sqlx::AssertSqlSafe(sql.to_string()))
                .bind(org)
                .execute(&mut conn)
                .await
                .unwrap();
        };
        limit(
            r#"UPDATE hot.org SET features='{"call_storage_bytes":100000,"store_storage_bytes":100000,"file_storage_bytes":100000}' WHERE org_id=$1"#,
        )
        .await;

        let mut holder = sqlx::PgConnection::connect(url.as_str()).await.unwrap();
        let mut held = holder.begin().await.unwrap();
        sqlx::query("SELECT org_id FROM hot.org WHERE org_id=$1 FOR NO KEY UPDATE")
            .bind(org)
            .execute(&mut *held)
            .await
            .unwrap();
        let release = async {
            // Several lock timeouts long.
            tokio::time::sleep(std::time::Duration::from_millis(900)).await;
            held.commit().await.unwrap();
        };
        let trace = [trace_write(&ctx, Uuid::now_v7(), None, &"x".repeat(20))];
        let store = crate::store::postgres::PgStore::new(Arc::new(db.clone()), org, env);
        let (_, traced, stored, filed) = tokio::join!(
            release,
            DatabaseWriter::write_postgres_calls(&db, org, env, &trace, None),
            store.put("busy", 1.into(), 2.into(), None, None),
            crate::db::file::insert_file_record(
                &db,
                "busy.txt",
                5,
                None,
                None,
                "local",
                "busy/busy.txt",
                org,
                Some(env),
                data.user_id,
                None,
            )
        );
        assert_eq!(traced, Ok(true));
        stored.unwrap();
        filed.unwrap();

        // Room for exactly three more of eight writers that start together.
        limit(
            "UPDATE hot.org SET features=jsonb_build_object('call_storage_bytes', 280) WHERE org_id=$1",
        )
        .await;
        let batches: Vec<_> = (0..8)
            .map(|_| [trace_write(&ctx, Uuid::now_v7(), None, &"x".repeat(20))])
            .collect();
        let written = futures::future::join_all(
            batches
                .iter()
                .map(|batch| DatabaseWriter::write_postgres_calls(&db, org, env, batch, None)),
        )
        .await;
        let admitted = written.iter().filter(|result| result.is_ok()).count();
        assert_eq!(admitted, 3, "{written:?}");
        let totals: (i64, i64, i64) = sqlx::query_as(
            "SELECT count(*), COALESCE(SUM(size),0)::bigint, (SELECT COALESCE(SUM(call_bytes),0)::bigint FROM hot.usage_storage) FROM hot.call",
        )
        .fetch_one(&mut holder)
        .await
        .unwrap();
        assert_eq!(totals, (4, 280, 280));

        // At the limit, a stored call may be written again, but may not grow.
        let DatabaseWrite::Call { call_id, .. } = &trace[0] else {
            unreachable!()
        };
        let again = |length| [trace_write(&ctx, *call_id, None, &"x".repeat(length))];
        let write = async |length| {
            DatabaseWriter::write_postgres_calls(&db, org, env, &again(length), None).await
        };
        assert_eq!(write(20).await, Ok(true));
        assert!(write(21).await.unwrap_err().contains("limit reached"));
        let drop = format!("DROP DATABASE {name} WITH (FORCE)");
        admin.execute(sqlx::AssertSqlSafe(drop)).await.unwrap();
    }

    #[tokio::test]
    async fn trace_quota_counts_utf8_errors_and_rolls_back_upsert_without_losing_terminal_run() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE org SET features=? WHERE org_id=?")
            .bind(r#"{"call_storage_bytes":57}"#)
            .bind(data.org_id)
            .execute(pool)
            .await
            .unwrap();
        let context = ExecutionContext::new(
            data.run_id,
            data.stream_id,
            4,
            Some(data.env_id),
            Some(data.user_id),
            Some(data.org_id),
            Some(data.build_id),
        );
        let call = Uuid::new_v4();
        let writer = DatabaseWriter::new(Arc::new(RwLock::new(Some(db.clone()))));
        writer.write(trace_write(&context, call, Some("\"é\""), "ø"));
        writer.flush_run(data.run_id).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT size FROM call WHERE call_id=?")
                .bind(call)
                .fetch_one(pool)
                .await
                .unwrap(),
            56
        );
        // The merged update retains the old args and grows the error by two
        // bytes. Only its trace transaction rolls back when the account is full.
        writer.write(trace_write(&context, call, None, "øø"));
        writer.write(DatabaseWrite::RunStop {
            run_id: data.run_id,
            event_time: chrono::Utc::now(),
            result: Val::Null,
        });
        assert!(writer.flush_run(data.run_id).await.is_err());
        assert!(writer.flush_run(data.run_id).await.is_err());
        assert!(writer.shutdown().await.is_err());
        let row: (i64, String) = sqlx::query_as("SELECT size,error FROM call WHERE call_id=?")
            .bind(call)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(row, (56, "ø".into()));
        assert_eq!(
            crate::db::Run::get_run(&db, &data.run_id)
                .await
                .unwrap()
                .status_id,
            crate::db::RunStatus::Succeeded.as_id()
        );

        // The upgrade backfill uses the same byte accounting as new writes.
        sqlx::query("UPDATE call SET size=0 WHERE call_id=?")
            .bind(call)
            .execute(pool)
            .await
            .unwrap();
        let migration =
            include_str!("../../../../../resources/db/sqlite/migrations/013_scope_isolation.sql");
        let start = migration.find("UPDATE call SET").unwrap();
        let end = start + migration[start..].find(';').unwrap() + 1;
        sqlx::raw_sql(&migration[start..end])
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT size FROM call WHERE call_id=?")
                .bind(call)
                .fetch_one(pool)
                .await
                .unwrap(),
            56
        );
    }

    #[tokio::test]
    async fn schedule_run_failures_retry_up_to_the_schedule_retry_meta() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let event_id = Uuid::now_v7();
        crate::db::Event::insert_event(
            &db,
            &event_id,
            &data.env_id,
            &data.stream_id,
            "hot:schedule",
            &serde_json::json!({"fn": "::app::jobs/nightly", "args": []}),
            chrono::Utc::now(),
            &data.user_id,
            None,
        )
        .await
        .unwrap();
        crate::db::Schedule::insert_dynamic_schedule(
            &db,
            &Uuid::now_v7(),
            &data.build_id,
            &crate::db::ScheduleType::Cron("0 * * * * *".to_string()),
            crate::db::SchedulePolicy::self_hosted_default(),
            "::app::jobs",
            "nightly",
            Some(&serde_json::json!({"retry": {"attempts": 2, "delay": 5000}})),
            None,
        )
        .await
        .unwrap();
        // A redeploy deactivates the schedule, but its retries still run.
        crate::db::Schedule::deactivate_schedules_by_build(&db, &data.build_id)
            .await
            .unwrap();
        let writer = DatabaseWriter::new(Arc::new(RwLock::new(Some(db.clone()))));
        let fail_at_attempt = |attempt: i16| {
            let writer = &writer;
            async move {
                sqlx::query(
                    "UPDATE run SET run_type_id=3, event_id=?, status_id=1, retry_attempt=? WHERE run_id=?",
                )
                .bind(event_id)
                .bind(attempt)
                .bind(data.run_id)
                .execute(pool)
                .await
                .unwrap();
                writer.write(DatabaseWrite::RunFail {
                    run_id: data.run_id,
                    event_time: chrono::Utc::now(),
                    failure: Val::from("failed"),
                });
                writer.flush_run(data.run_id).await.unwrap();
                sqlx::query_as::<_, (i16, i16)>(
                    "SELECT status_id, retry_attempt FROM run WHERE run_id=?",
                )
                .bind(data.run_id)
                .fetch_one(pool)
                .await
                .unwrap()
            }
        };
        let pending_retry = crate::db::RunStatus::PendingRetry.as_id();
        let failed = crate::db::RunStatus::Failed.as_id();

        assert_eq!(fail_at_attempt(0).await, (pending_retry, 1));
        assert_eq!(fail_at_attempt(1).await, (pending_retry, 2));
        assert_eq!(fail_at_attempt(2).await, (failed, 2));
    }

    /// A run that fails before its worker sees the request to cancel it, or to
    /// cancel the runs of its event, isn't tried again. One that has no retry
    /// left has just failed.
    async fn a_cancel_requested_before_a_failure_stops_the_retry(
        db: DatabasePool,
        data: crate::db::TestData,
    ) {
        use crate::db::run::{Run, RunStatus, RunType};
        use crate::db::{CancelRequest, Event};
        crate::db::Schedule::insert_dynamic_schedule(
            &db,
            &Uuid::now_v7(),
            &data.build_id,
            &crate::db::ScheduleType::Cron("0 * * * * *".to_string()),
            crate::db::SchedulePolicy::self_hosted_default(),
            "::app::jobs",
            "nightly",
            Some(&serde_json::json!({"retry": {"attempts": 2, "delay": 5000}})),
            None,
        )
        .await
        .unwrap();
        let writer = DatabaseWriter::new(Arc::new(RwLock::new(Some(db.clone()))));
        // A run's start tells the writer whose run it is.
        let scope = DatabaseScope::Environment {
            org_id: data.org_id,
            env_id: data.env_id,
        };
        let fail = async |attempt: i16, cancel: &[&str]| {
            let (run_id, event_id) = (Uuid::now_v7(), Uuid::now_v7());
            Event::insert_event(
                &db,
                &event_id,
                &data.env_id,
                &data.stream_id,
                "hot:schedule",
                &serde_json::json!({"fn": "::app::jobs/nightly", "args": []}),
                chrono::Utc::now(),
                &data.user_id,
                None,
            )
            .await
            .unwrap();
            Run::insert_run(
                &db,
                &run_id,
                &data.env_id,
                &data.stream_id,
                Some(&data.build_id),
                RunType::Schedule.as_id(),
                None,
                &data.user_id,
                None,
                None,
            )
            .await
            .unwrap();
            let sql = "UPDATE run SET event_id = $1, retry_attempt = $2 WHERE run_id = $3";
            macro_rules! update {
                ($pool:expr) => {
                    sqlx::query(sql)
                        .bind(event_id)
                        .bind(attempt)
                        .bind(run_id)
                        .execute($pool)
                        .await
                        .map(|_| ())
                };
            }
            match &db {
                DatabasePool::Postgres(pool) => update!(pool),
                DatabasePool::Sqlite(pool) => update!(pool),
            }
            .unwrap();
            for target in cancel {
                let target_id = if *target == "run" { run_id } else { event_id };
                CancelRequest::create(&db, &data.env_id, &target_id, target)
                    .await
                    .unwrap();
            }
            let failure = DatabaseWrite::RunFail {
                run_id,
                event_time: chrono::Utc::now(),
                failure: Val::from("failed"),
            };
            crate::db::with_database_scope(scope.clone(), async { writer.write(failure) }).await;
            writer.flush_run(run_id).await.unwrap();
            let run = Run::get_run(&db, &run_id).await.unwrap();
            let retries = run.status == RunStatus::PendingRetry.as_str();
            assert_eq!(run.retry_attempt, attempt + i16::from(retries));
            let reason = run.result.unwrap()["$val"]["msg"]
                .as_str()
                .map(String::from);
            // What the worker looks up before it publishes the failure.
            let recorded = Run::cancellation_reason(&db, &run_id).await.unwrap();
            let cancelled = run.status == RunStatus::Cancelled.as_str();
            assert_eq!(recorded, reason.clone().filter(|_| cancelled));
            (run.status, run.next_retry_at.is_some(), reason)
        };
        let ends_as = |status: RunStatus, retries: bool, reason: Option<&str>| {
            (
                status.as_str().to_string(),
                retries,
                reason.map(String::from),
            )
        };

        let waiting = ends_as(RunStatus::PendingRetry, true, None);
        assert_eq!(fail(0, &[]).await, waiting);
        for target in ["run", "event"] {
            let cancelled = ends_as(RunStatus::Cancelled, false, Some(target));
            assert_eq!(fail(0, &[target]).await, cancelled);
            assert_eq!(fail(1, &[target]).await, cancelled, "a retry fails");
        }
        let failed = ends_as(RunStatus::Failed, false, None);
        assert_eq!(fail(2, &["run"]).await, failed, "no retry is left");
    }

    #[tokio::test]
    async fn a_cancel_requested_before_a_failure_stops_the_retry_on_sqlite() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        a_cancel_requested_before_a_failure_stops_the_retry(db, data).await;
    }

    #[tokio::test]
    async fn a_cancel_requested_before_a_failure_stops_the_retry_on_postgres() {
        let Ok(uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
            eprintln!("skipping: HOT_TEST_POSTGRES_URI not set");
            return;
        };
        let admin = sqlx::PgPool::connect(&uri).await.unwrap();
        let name = format!("review_cancel_{}", Uuid::new_v4().simple());
        let run_as_admin = async |sql: String| {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&admin)
                .await
                .unwrap()
        };
        run_as_admin(format!("CREATE DATABASE {name}")).await;
        let mut url = url::Url::parse(&uri).unwrap();
        url.set_path(&name);
        let conf =
            crate::val!({"uri": url.to_string(), "schema": "hot", "rls": {"enforce": false}});
        crate::db::run_migrations(&conf).await.unwrap();
        let db = crate::db::create_db_pool(&conf).await.unwrap();
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let env_db = db.with_scope(DatabaseScope::Environment {
            org_id: data.org_id,
            env_id: data.env_id,
        });
        a_cancel_requested_before_a_failure_stops_the_retry(env_db, data).await;
        run_as_admin(format!("DROP DATABASE {name} WITH (FORCE)")).await;
    }

    #[tokio::test]
    async fn calls_after_terminal_write_do_not_retain_run_scope() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let context = ExecutionContext::new(
            data.run_id,
            data.stream_id,
            4,
            Some(data.env_id),
            Some(data.user_id),
            Some(data.org_id),
            Some(data.build_id),
        );
        let writer = DatabaseWriter::new(Arc::new(RwLock::new(Some(db.clone()))));
        writer.write(trace_write(&context, Uuid::new_v4(), None, "early"));
        writer.write(DatabaseWrite::RunStop {
            run_id: data.run_id,
            event_time: chrono::Utc::now(),
            result: Val::Null,
        });
        // The emitter batches calls, so they routinely follow run:stop.
        writer.write(trace_write(&context, Uuid::new_v4(), None, "late"));
        writer.flush_run(data.run_id).await.unwrap();
        let mut scopes = writer
            .run_scopes
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert!(matches!(
            scopes.runs.get(&data.run_id),
            Some(RunScope::Finished(..))
        ));
        scopes.prune(Instant::now() + FINISHED_RUN_SCOPE_TTL + RUN_SCOPE_PRUNE_INTERVAL);
        assert!(scopes.runs.is_empty());
    }

    #[tokio::test]
    async fn missing_run_failure_is_sticky_across_flushes() {
        let db = crate::db::test_db().await;
        let writer = DatabaseWriter::new(Arc::new(RwLock::new(Some(db))));
        let run_id = Uuid::new_v4();
        writer.write(DatabaseWrite::RunStop {
            run_id,
            event_time: chrono::Utc::now(),
            result: Val::Null,
        });
        assert!(writer.flush_run(run_id).await.is_err());
        assert!(writer.flush_run(run_id).await.is_err());
        assert!(writer.shutdown().await.is_err());
    }

    #[test]
    fn queue_timing_info_splits_queue_and_worker_preparation() {
        let claimed_at = chrono::Utc::now();
        let mut context = ExecutionContext::minimal(Uuid::now_v7(), Uuid::now_v7(), 4);
        context.queue_timing = Some(crate::lang::event::QueueExecutionTiming {
            backend: "redis".to_string(),
            enqueued_at: Some(claimed_at - chrono::Duration::milliseconds(7)),
            claimed_at,
            queue_wait_us: 7_000,
            redelivered: false,
            handler_dispatched_at: Some(claimed_at + chrono::Duration::milliseconds(3)),
            stages: Default::default(),
        });

        let info = DatabaseWriter::queue_timing_info(
            &context,
            claimed_at + chrono::Duration::milliseconds(11),
        )
        .unwrap();
        assert_eq!(info["queue_timing"]["backend"], "redis");
        assert_eq!(info["queue_timing"]["queue_wait_us"], 7_000);
        assert_eq!(info["queue_timing"]["handler_dispatch_wait_us"], 3_000);
        assert_eq!(info["queue_timing"]["worker_preparation_us"], 8_000);
        // No stage was stamped, so none is reported.
        assert!(info["queue_timing"].get("hydrate_us").is_none());
        assert!(info["queue_timing"].get("vm_start_us").is_none());
    }

    #[test]
    fn queue_timing_info_splits_the_claim_to_start_windows_by_stage() {
        let claimed_at = chrono::Utc::now();
        let at = |ms| claimed_at + chrono::Duration::milliseconds(ms);
        let mut context = ExecutionContext::minimal(Uuid::now_v7(), Uuid::now_v7(), 4);
        context.queue_timing = Some(crate::lang::event::QueueExecutionTiming {
            backend: "redis".to_string(),
            enqueued_at: Some(at(-7)),
            claimed_at,
            queue_wait_us: 7_000,
            redelivered: false,
            handler_dispatched_at: Some(at(6)),
            stages: crate::lang::event::QueueStageTiming {
                prefetch_wait_us: Some(2_000),
                executor_started_at: Some(at(1)),
                hydrated_at: Some(at(4)),
                blocking_slot_wait_us: Some(5_000),
                vm_scheduled_at: Some(at(15)),
            },
        });

        let info = DatabaseWriter::queue_timing_info(&context, at(16)).unwrap();
        let timing = &info["queue_timing"];
        assert_eq!(timing["prefetch_wait_us"], 2_000);
        // The stages add up to the windows they split.
        assert_eq!(timing["handoff_wait_us"], 1_000);
        assert_eq!(timing["hydrate_us"], 3_000);
        assert_eq!(timing["handler_lookup_us"], 2_000);
        assert_eq!(timing["handler_dispatch_wait_us"], 6_000);
        assert_eq!(timing["handler_setup_us"], 4_000);
        assert_eq!(timing["blocking_slot_wait_us"], 5_000);
        assert_eq!(timing["vm_start_us"], 1_000);
        assert_eq!(timing["worker_preparation_us"], 10_000);
    }

    #[test]
    fn queue_timing_info_does_not_label_redelivery_age_as_queue_wait() {
        let claimed_at = chrono::Utc::now();
        let mut context = ExecutionContext::minimal(Uuid::now_v7(), Uuid::now_v7(), 4);
        context.queue_timing = Some(crate::lang::event::QueueExecutionTiming {
            backend: "redis".to_string(),
            enqueued_at: Some(claimed_at - chrono::Duration::seconds(20)),
            claimed_at,
            queue_wait_us: 20_000_000,
            redelivered: true,
            handler_dispatched_at: Some(claimed_at),
            stages: Default::default(),
        });

        let info = DatabaseWriter::queue_timing_info(
            &context,
            claimed_at + chrono::Duration::milliseconds(2),
        )
        .unwrap();
        assert!(info["queue_timing"]["queue_wait_us"].is_null());
        assert_eq!(
            info["queue_timing"]["retry_queue_age_us"],
            serde_json::json!(20_000_000)
        );
        assert_eq!(info["queue_timing"]["redelivered"], true);
    }

    #[test]
    fn run_start_info_records_that_calls_are_untraced() {
        let now = chrono::Utc::now();
        let mut context = ExecutionContext::minimal(Uuid::now_v7(), Uuid::now_v7(), 4);
        assert_eq!(DatabaseWriter::run_start_info(&context, now), None);

        context.trace_calls = false;
        assert_eq!(
            DatabaseWriter::run_start_info(&context, now),
            Some(serde_json::json!({"call_tracing": false}))
        );

        context.queue_timing = Some(crate::lang::event::QueueExecutionTiming {
            backend: "redis".to_string(),
            enqueued_at: None,
            claimed_at: now,
            queue_wait_us: 1,
            redelivered: false,
            handler_dispatched_at: None,
            stages: Default::default(),
        });
        let info = DatabaseWriter::run_start_info(&context, now).unwrap();
        assert_eq!(info["call_tracing"], false);
        assert_eq!(info["queue_timing"]["backend"], "redis");
    }

    #[tokio::test]
    async fn sqlite_backfill_uses_postgres_shallow_merge_semantics() {
        let db = crate::db::test_db().await;
        let DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db should return SQLite");
        };
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let env_id = data.env_id;
        let stream_id = data.stream_id;
        let run_id = data.run_id;
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM run WHERE run_id = ?")
                .bind(run_id)
                .fetch_one(pool)
                .await
                .unwrap(),
            1
        );
        sqlx::query(
            r#"UPDATE run
               SET info = '{"queue_timing":{"old":true},"nullable":null,"flag":true,"nested":{"keep":true}}'
               WHERE run_id = ?"#,
        )
        .bind(run_id)
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM run WHERE run_id = ?")
                .bind(run_id)
                .fetch_one(pool)
                .await
                .unwrap(),
            1
        );

        let claimed_at = chrono::Utc::now();
        let mut context = ExecutionContext::minimal(run_id, stream_id, 4)
            .with_event_handler_fn("::orders/on-created".to_string());
        context.env_id = Some(env_id);
        context.retry_attempt = 2;
        context.queue_timing = Some(crate::lang::event::QueueExecutionTiming {
            backend: "memory".to_string(),
            enqueued_at: None,
            claimed_at,
            queue_wait_us: 10,
            redelivered: false,
            handler_dispatched_at: Some(claimed_at),
            stages: Default::default(),
        });
        DatabaseWriter::backfill_run_provenance(
            &db,
            &context,
            claimed_at + chrono::Duration::milliseconds(1),
        )
        .await
        .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM run WHERE run_id = ?")
                .bind(run_id)
                .fetch_one(pool)
                .await
                .unwrap(),
            1
        );

        let info: String = sqlx::query_scalar("SELECT info FROM run WHERE run_id = ?")
            .bind(run_id)
            .fetch_one(pool)
            .await
            .unwrap();
        let info: serde_json::Value = serde_json::from_str(&info).unwrap();
        assert_eq!(info["nullable"], serde_json::Value::Null);
        assert_eq!(info["flag"], true);
        assert_eq!(info["nested"]["keep"], true);
        assert!(info["queue_timing"].get("old").is_none());
        assert_eq!(info["queue_timing"]["backend"], "memory");
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT event_handler_fn FROM run WHERE run_id = ?")
                .bind(run_id)
                .fetch_one(pool)
                .await
                .unwrap(),
            "::orders/on-created"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i16>("SELECT retry_attempt FROM run WHERE run_id = ?")
                .bind(run_id)
                .fetch_one(pool)
                .await
                .unwrap(),
            2
        );
    }

    #[tokio::test]
    async fn placeholder_run_counts_once_and_backfills_through_coalesced_start_stop() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };

        let stream_id = Uuid::now_v7();
        let event_id = Uuid::now_v7();
        let run_id = Uuid::now_v7();
        crate::db::stream::Stream::create_or_get_stream(&db, stream_id, data.env_id)
            .await
            .unwrap();
        crate::db::Event::insert_event_with_outbox(
            &db,
            &event_id,
            &data.env_id,
            &stream_id,
            "probe:tick",
            &serde_json::json!({}),
            chrono::Utc::now(),
            &data.user_id,
            None,
            &serde_json::json!({"pending":true}),
        )
        .await
        .unwrap();

        // Placeholder inserted first (e.g. ::hot::box/start), then repeated.
        crate::db::run::Run::ensure_run_exists(
            &db,
            &run_id,
            &data.env_id,
            &stream_id,
            Some(&data.build_id),
            crate::db::run::RunType::Schedule.as_id(),
            None,
            &data.user_id,
            None,
        )
        .await
        .unwrap();
        crate::db::run::Run::ensure_run_exists(
            &db,
            &run_id,
            &data.env_id,
            &stream_id,
            Some(&data.build_id),
            crate::db::run::RunType::Schedule.as_id(),
            None,
            &data.user_id,
            None,
        )
        .await
        .unwrap();

        let total_runs = |sid: Uuid| async move {
            sqlx::query_scalar::<_, i32>("SELECT total_runs FROM stream WHERE stream_id = ?")
                .bind(sid)
                .fetch_one(pool)
                .await
                .unwrap()
        };
        assert_eq!(total_runs(stream_id).await, 1);

        let start_time = chrono::Utc::now() - chrono::Duration::milliseconds(25);
        let stop_time = chrono::Utc::now();
        let mut ctx =
            ExecutionContext::minimal(run_id, stream_id, crate::db::run::RunType::Schedule.as_id())
                .with_event_handler_fn("::probe/check".to_string());
        ctx.env_id = Some(data.env_id);
        ctx.build_id = Some(data.build_id);
        ctx.user_id = Some(data.user_id);
        ctx.event_id = Some(event_id);
        ctx.retry_attempt = 1;

        let writer = DatabaseWriter::new(Arc::new(RwLock::new(Some(db.clone()))));
        writer.write(DatabaseWrite::RunStart {
            execution_context: ctx.clone(),
            event_time: start_time,
        });
        writer.write(DatabaseWrite::RunStop {
            run_id,
            event_time: stop_time,
            result: Val::from("ok"),
        });
        writer.flush_run(run_id).await.unwrap();

        // Run creation also settles the outbox if the publisher exited early.
        let settled: bool = sqlx::query_scalar(
            "SELECT handled AND enqueue_payload IS NULL AND enqueue_leased_until IS NULL FROM event WHERE event_id = ?",
        )
        .bind(event_id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert!(settled);

        assert_eq!(total_runs(stream_id).await, 1);
        let run = crate::db::run::Run::get_run(&db, &run_id).await.unwrap();
        assert_eq!(run.status_id, crate::db::run::RunStatus::Succeeded.as_id());
        assert_eq!(run.event_id, Some(event_id));
        assert_eq!(run.event_handler_fn.as_deref(), Some("::probe/check"));
        assert_eq!(run.retry_attempt, 1);
        assert!(run.stop_time.is_some());

        // Task::insert_with_origin_run and Run::open_event_run also count once.
        let task_stream = Uuid::now_v7();
        let task_run = Uuid::now_v7();
        crate::db::Task::insert_with_origin_run(
            &db,
            &Uuid::now_v7(),
            &data.env_id,
            &task_stream,
            &data.build_id,
            &task_run,
            crate::db::run::RunType::Call.as_id(),
            None,
            &data.user_id,
            None,
            "::demo/work",
            None,
            None,
            "function",
            5_000,
            Some(&data.user_id),
        )
        .await
        .unwrap();
        assert_eq!(total_runs(task_stream).await, 1);

        let opened_stream = Uuid::now_v7();
        let opened_event = Uuid::now_v7();
        let opened_run = Uuid::now_v7();
        crate::db::stream::Stream::create_or_get_stream(&db, opened_stream, data.env_id)
            .await
            .unwrap();
        crate::db::Event::insert_event(
            &db,
            &opened_event,
            &data.env_id,
            &opened_stream,
            "demo:event",
            &serde_json::json!({}),
            chrono::Utc::now(),
            &data.user_id,
            None,
        )
        .await
        .unwrap();
        let unstarted = crate::db::run::UnstartedRun {
            run_id: opened_run,
            env_id: data.env_id,
            stream_id: opened_stream,
            build_id: data.build_id,
            run_type_id: crate::db::run::RunType::Event.as_id(),
            origin_run_id: None,
            event_id: opened_event,
            by_user_id: data.user_id,
            retry_attempt: 0,
            event_handler_fn: "::demo/on-event".to_string(),
        };
        crate::db::run::Run::open_event_run(&db, &unstarted)
            .await
            .unwrap();
        crate::db::run::Run::open_event_run(&db, &unstarted)
            .await
            .unwrap();
        assert_eq!(total_runs(opened_stream).await, 1);
    }

    #[test]
    fn unwritten_origin_errors_include_the_postgres_scope_trigger() {
        let error = |message: &str| sqlx::Error::Protocol(message.to_string());
        // PostgreSQL's resource_scope_integrity trigger fires before the FK.
        assert!(is_unwritten_origin_error(&error(
            "error returned from database: Origin run ownership mismatch"
        )));
        assert!(is_unwritten_origin_error(&error(
            "insert or update on table \"run\" violates foreign key constraint \"run_origin_run_id_fkey\""
        )));
        assert!(is_unwritten_origin_error(&error(
            "FOREIGN KEY constraint failed"
        )));
        assert!(!is_unwritten_origin_error(&error(
            "error returned from database: Build ownership mismatch"
        )));
    }

    #[tokio::test]
    async fn coalesced_start_stop_waits_for_its_origin_run() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let stream_id = Uuid::now_v7();
        crate::db::stream::Stream::create_or_get_stream(&db, stream_id, data.env_id)
            .await
            .unwrap();
        // test_db disables FK enforcement; the origin FK is the point here.
        // The pool has a single connection, so the pragma sticks.
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(pool)
            .await
            .unwrap();

        let parent = Uuid::now_v7();
        let child = Uuid::now_v7();
        let mut ctx =
            ExecutionContext::minimal(child, stream_id, crate::db::run::RunType::Call.as_id());
        ctx.env_id = Some(data.env_id);
        ctx.build_id = Some(data.build_id);
        ctx.user_id = Some(data.user_id);
        ctx.origin_run_id = Some(parent);

        // The parent's row lands while the child's write is waiting for it.
        let parent_write = {
            let db = db.clone();
            async move {
                tokio::time::sleep(ORIGIN_WAIT_DELAY + ORIGIN_WAIT_DELAY / 2).await;
                crate::db::run::Run::ensure_run_exists(
                    &db,
                    &parent,
                    &data.env_id,
                    &stream_id,
                    Some(&data.build_id),
                    crate::db::run::RunType::Call.as_id(),
                    None,
                    &data.user_id,
                    None,
                )
                .await
            }
        };
        let start_time = chrono::Utc::now();
        let result = Val::from("done");
        let child_write = DatabaseWriter::write_run_start_stop(
            &db,
            &ctx,
            start_time,
            start_time + chrono::Duration::milliseconds(5),
            &result,
        );
        let (parent_result, child_result) = tokio::join!(parent_write, child_write);
        parent_result.unwrap();
        child_result.unwrap();

        let run = crate::db::run::Run::get_run(&db, &child).await.unwrap();
        assert_eq!(run.status_id, crate::db::run::RunStatus::Succeeded.as_id());
        assert_eq!(run.origin_run_id, Some(parent));
    }

    #[tokio::test]
    async fn placeholder_backfill_keeps_info_when_origin_parent_is_unflushed() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };

        let stream_id = Uuid::now_v7();
        let event_id = Uuid::now_v7();
        let run_id = Uuid::now_v7();
        // The parent's run:start has not been written, so no row exists.
        let unflushed_parent = Uuid::now_v7();
        crate::db::stream::Stream::create_or_get_stream(&db, stream_id, data.env_id)
            .await
            .unwrap();
        crate::db::Event::insert_event(
            &db,
            &event_id,
            &data.env_id,
            &stream_id,
            "probe:tick",
            &serde_json::json!({}),
            chrono::Utc::now(),
            &data.user_id,
            None,
        )
        .await
        .unwrap();

        // A file-metadata placeholder: no origin_run_id, by design.
        crate::db::run::Run::ensure_run_exists(
            &db,
            &run_id,
            &data.env_id,
            &stream_id,
            Some(&data.build_id),
            crate::db::run::RunType::Call.as_id(),
            None,
            &data.user_id,
            None,
        )
        .await
        .unwrap();

        // test_db disables FK enforcement; the origin FK is the point here.
        // The pool has a single connection, so the pragma sticks.
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(pool)
            .await
            .unwrap();

        let start_time = chrono::Utc::now() - chrono::Duration::milliseconds(25);
        let stop_time = chrono::Utc::now();
        let mut ctx =
            ExecutionContext::minimal(run_id, stream_id, crate::db::run::RunType::Call.as_id())
                .with_event_handler_fn("::probe/child".to_string());
        ctx.env_id = Some(data.env_id);
        ctx.build_id = Some(data.build_id);
        ctx.user_id = Some(data.user_id);
        ctx.event_id = Some(event_id);
        ctx.origin_run_id = Some(unflushed_parent);
        ctx.retry_attempt = 1;
        ctx.trace_calls = false;

        let writer = DatabaseWriter::new(Arc::new(RwLock::new(Some(db.clone()))));
        writer.write(DatabaseWrite::RunStart {
            execution_context: ctx.clone(),
            event_time: start_time,
        });
        writer.write(DatabaseWrite::RunStop {
            run_id,
            event_time: stop_time,
            result: Val::from("ok"),
        });
        writer.flush_run(run_id).await.unwrap();

        let run = crate::db::run::Run::get_run(&db, &run_id).await.unwrap();
        assert_eq!(run.status_id, crate::db::run::RunStatus::Succeeded.as_id());
        assert_eq!(run.event_id, Some(event_id));
        assert_eq!(run.event_handler_fn.as_deref(), Some("::probe/child"));
        assert_eq!(run.retry_attempt, 1);
        // The parent row is missing, so its FK keeps origin unset.
        assert_eq!(run.origin_run_id, None);
        let info: Option<String> = sqlx::query_scalar("SELECT info FROM run WHERE run_id = ?")
            .bind(run_id)
            .fetch_one(pool)
            .await
            .unwrap();
        let info: serde_json::Value = serde_json::from_str(&info.unwrap()).unwrap();
        assert_eq!(info["call_tracing"], serde_json::json!(false));

        // Once the parent row lands, a later backfill fills the origin in.
        crate::db::run::Run::ensure_run_exists(
            &db,
            &unflushed_parent,
            &data.env_id,
            &stream_id,
            Some(&data.build_id),
            crate::db::run::RunType::Call.as_id(),
            None,
            &data.user_id,
            None,
        )
        .await
        .unwrap();
        DatabaseWriter::backfill_run_provenance(&db, &ctx, start_time)
            .await
            .unwrap();
        let run = crate::db::run::Run::get_run(&db, &run_id).await.unwrap();
        assert_eq!(run.origin_run_id, Some(unflushed_parent));
    }

    #[tokio::test]
    async fn event_run_failures_retry_on_the_meta_of_their_own_handler() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let event_id = Uuid::now_v7();
        crate::db::Event::insert_event(
            &db,
            &event_id,
            &data.env_id,
            &data.stream_id,
            "order:created",
            &serde_json::json!({}),
            chrono::Utc::now(),
            &data.user_id,
            None,
        )
        .await
        .unwrap();
        for (var, meta) in [
            ("no-retry", r#"{"on-event": "order:created"}"#),
            ("retries", r#"{"on-event": "order:created", "retry": 2}"#),
        ] {
            sqlx::query(
                "INSERT INTO event_handler (event_handler_id, build_id, event_type, ns, var, meta) VALUES (?, ?, 'order:created', '::orders', ?, ?)",
            )
            .bind(Uuid::now_v7())
            .bind(data.build_id)
            .bind(var)
            .bind(meta)
            .execute(pool)
            .await
            .unwrap();
        }
        let writer = DatabaseWriter::new(Arc::new(RwLock::new(Some(db.clone()))));
        let fail_as = |event_handler_fn: Option<&'static str>, attempt: i16| {
            let writer = &writer;
            async move {
                sqlx::query(
                    "UPDATE run SET run_type_id=2, event_id=?, status_id=1, retry_attempt=?, event_handler_fn=? WHERE run_id=?",
                )
                .bind(event_id)
                .bind(attempt)
                .bind(event_handler_fn)
                .bind(data.run_id)
                .execute(pool)
                .await
                .unwrap();
                writer.write(DatabaseWrite::RunFail {
                    run_id: data.run_id,
                    event_time: chrono::Utc::now(),
                    failure: Val::from("failed"),
                });
                writer.flush_run(data.run_id).await.unwrap();
                sqlx::query_scalar::<_, i16>("SELECT status_id FROM run WHERE run_id=?")
                    .bind(data.run_id)
                    .fetch_one(pool)
                    .await
                    .unwrap()
            }
        };
        let pending_retry = crate::db::RunStatus::PendingRetry.as_id();
        let failed = crate::db::RunStatus::Failed.as_id();

        assert_eq!(fail_as(Some("::orders/no-retry"), 0).await, failed);
        assert_eq!(fail_as(Some("::orders/retries"), 0).await, pending_retry);
        assert_eq!(fail_as(Some("::orders/retries"), 1).await, pending_retry);
        assert_eq!(fail_as(Some("::orders/retries"), 2).await, failed);

        // A run from before runs named their handler goes by its event's
        // handler, when the event has just the one.
        sqlx::query("DELETE FROM event_handler WHERE var = 'no-retry'")
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(fail_as(None, 0).await, pending_retry);
    }

    #[test]
    fn test_val_to_jsonb_string_uses_hot_data_repr() {
        let mut closure_env = ahash::AHashMap::new();
        closure_env.insert("value".to_string(), Val::Bool(false));

        let lazy_thunk = LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            parameters: vec![],
            instructions: vec![
                crate::lang::bytecode::Instruction::LoadVar {
                    dest: 0,
                    var_name: 0,
                },
                crate::lang::bytecode::Instruction::LoadConst {
                    dest: 1,
                    constant: 0,
                },
                crate::lang::bytecode::Instruction::Return { value: 1 },
            ],
            register_count: 2,
            moves: Vec::new(),
            capture_vars: vec!["value".to_string()],
            closure_env,
            defining_namespace: "::hot::test".to_string(),
            is_lazy_param: true,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });

        let json = val_to_jsonb_string(&Val::Box(Box::new(lazy_thunk)));

        assert!(!json.contains("\"$box\""));
        assert!(!json.contains("instructions"));
        assert!(!json.contains("register_count"));

        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["$type"], "::hot::type/Fn");
        assert_eq!(parsed["$val"]["lazy"], true);
        assert_eq!(parsed["$val"]["captures"]["value"], false);
    }

    #[tokio::test]
    async fn transient_run_write_errors_are_retried_and_others_are_not() {
        assert!(is_transient_db_error(&sqlx::Error::PoolTimedOut));
        assert!(is_transient_db_error(&sqlx::Error::Io(
            std::io::ErrorKind::ConnectionReset.into()
        )));
        assert!(!is_transient_db_error(&sqlx::Error::RowNotFound));
        assert!(!is_transient_db_error(&sqlx::Error::Protocol("x".into())));

        // A constraint violation is a database error, but not a transient one.
        let db = crate::db::test_db().await;
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let constraint = sqlx::query("INSERT INTO run (run_id) VALUES (NULL)")
            .execute(pool)
            .await
            .unwrap_err();
        assert!(matches!(constraint, sqlx::Error::Database(_)));
        assert!(!is_transient_db_error(&constraint));

        let run_id = Uuid::new_v4();
        let mut attempts = 0;
        let result = retry_transient_run_write("test", run_id, || {
            attempts += 1;
            let attempt = attempts;
            async move {
                if attempt < 3 {
                    Err(sqlx::Error::PoolTimedOut)
                } else {
                    Ok(attempt)
                }
            }
        })
        .await;
        assert_eq!(result.unwrap(), 3);

        let mut attempts = 0;
        let result: Result<(), _> = retry_transient_run_write("test", run_id, || {
            attempts += 1;
            async { Err(sqlx::Error::RowNotFound) }
        })
        .await;
        assert!(matches!(result, Err(sqlx::Error::RowNotFound)));
        assert_eq!(attempts, 1);

        // A write that keeps failing gives up after its bounded retries.
        let mut attempts = 0;
        let started = Instant::now();
        let result: Result<(), _> = retry_transient_run_write("test", run_id, || {
            attempts += 1;
            async { Err(sqlx::Error::PoolTimedOut) }
        })
        .await;
        assert!(matches!(result, Err(sqlx::Error::PoolTimedOut)));
        assert_eq!(attempts, RUN_WRITE_RETRY_DELAYS_MS.len() + 1);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn a_stop_flushed_after_its_start_keeps_the_call_start_time() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let context = ExecutionContext::new(
            data.run_id,
            data.stream_id,
            4,
            Some(data.env_id),
            Some(data.user_id),
            Some(data.org_id),
            Some(data.build_id),
        );
        let call = Uuid::new_v4();
        let started =
            chrono::DateTime::from_timestamp_millis(chrono::Utc::now().timestamp_millis()).unwrap();
        let stopped = started + chrono::Duration::seconds(2);
        let writer = DatabaseWriter::new(Arc::new(RwLock::new(Some(db.clone()))));
        let mut start = trace_write(&context, call, None, "start");
        if let DatabaseWrite::Call { start_time, .. } = &mut start {
            *start_time = Some(started);
        }
        writer.write(start);
        writer.flush_run(data.run_id).await.unwrap();
        // The emitter builds a stop whose start it already flushed with the
        // stop time standing in for the NOT NULL start_time.
        let mut stop = trace_write(&context, call, None, "stop");
        if let DatabaseWrite::Call {
            start_time,
            stop_time,
            ..
        } = &mut stop
        {
            *start_time = Some(stopped);
            *stop_time = Some(stopped);
        }
        writer.write(stop);
        writer.flush_run(data.run_id).await.unwrap();
        let row: (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) =
            sqlx::query_as("SELECT start_time, stop_time FROM call WHERE call_id=?")
                .bind(call)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(row, (started, stopped));
        writer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn sqlite_call_with_a_missing_parent_does_not_roll_back_its_chunk() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let context = ExecutionContext::new(
            data.run_id,
            data.stream_id,
            4,
            Some(data.env_id),
            Some(data.user_id),
            Some(data.org_id),
            Some(data.build_id),
        );
        let (sibling, orphan) = (Uuid::new_v4(), Uuid::new_v4());
        let writer = DatabaseWriter::new(Arc::new(RwLock::new(Some(db.clone()))));
        writer.write(trace_write(&context, sibling, None, "sibling"));
        // Its parent was purged, or was in a chunk that never landed.
        let mut child = trace_write(&context, orphan, None, "orphan");
        if let DatabaseWrite::Call { parent_call_id, .. } = &mut child {
            *parent_call_id = Some(Uuid::new_v4());
        }
        writer.write(child);
        writer.flush_run(data.run_id).await.unwrap();
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM call WHERE call_id IN (?, ?)")
            .bind(sibling)
            .bind(orphan)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(stored, 2);
        writer.shutdown().await.unwrap();
    }
}
