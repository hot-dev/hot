use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, Row};
use std::str::FromStr;
use thiserror::Error;
use uuid::Uuid;

mod quota;
pub use quota::{ContainerCapacity, TaskQuotaReservation, WaitingContainer};

use super::search::{IdSearch, id_filter, pg_placeholders, sqlite_placeholders};
use super::sqlite::{since_binds, since_clause};

#[derive(Error, Debug)]
pub enum TaskError {
    #[error("Invalid task value: {0}")]
    InvalidValue(String),
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Task quota exceeded: {0}")]
    QuotaExceeded(String),
    /// The account is at a limit that its own running tasks free as they
    /// finish (concurrent boxes, compute or task-minute reservations). An
    /// expected wait, not a fault: the claimant defers the task and tries
    /// again.
    #[error("Task quota exceeded: {0}")]
    AccountLimit(String),
    /// Retrying cannot admit this task within the current billing period
    /// (or ever, for an invalid request); the claimant should fail it.
    #[error("Task quota exhausted: {0}")]
    QuotaExhausted(String),
    #[error("Task environment is suspended")]
    Suspended,
    #[error("Task not found")]
    NotFound,
}

/// Heartbeat freshness window used by quota / "remaining concurrency" callers.
///
/// A `running` task whose `last_heartbeat_at` is older than this is treated as
/// a zombie and is *not* counted against an org's box-concurrency quota. The
/// background reaper in the task worker will eventually flip such rows to
/// `failed`; until then we don't want a single dead worker to brick an org's
/// ability to launch boxes.
///
/// Sized at ~8× the worker heartbeat interval (15s). Anything fresher than
/// 120s is almost certainly a live task; anything staler is almost certainly
/// a zombie waiting to be reaped.
pub const QUOTA_HEARTBEAT_FRESH_SECS: i64 = 120;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    TimedOut,
}

impl TaskStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskStatus::Queued => "queued",
            TaskStatus::Running => "running",
            TaskStatus::Completed => "completed",
            TaskStatus::Failed => "failed",
            TaskStatus::Cancelled => "cancelled",
            TaskStatus::TimedOut => "timed_out",
        }
    }

    pub fn as_id(&self) -> i16 {
        match self {
            TaskStatus::Queued => 1,
            TaskStatus::Running => 2,
            TaskStatus::Completed => 3,
            TaskStatus::Failed => 4,
            TaskStatus::Cancelled => 5,
            TaskStatus::TimedOut => 6,
        }
    }

    pub fn from_id(id: i16) -> Option<Self> {
        match id {
            1 => Some(TaskStatus::Queued),
            2 => Some(TaskStatus::Running),
            3 => Some(TaskStatus::Completed),
            4 => Some(TaskStatus::Failed),
            5 => Some(TaskStatus::Cancelled),
            6 => Some(TaskStatus::TimedOut),
            _ => None,
        }
    }
}

impl std::fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for TaskStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "queued" => Ok(TaskStatus::Queued),
            "running" => Ok(TaskStatus::Running),
            "completed" => Ok(TaskStatus::Completed),
            "failed" => Ok(TaskStatus::Failed),
            "cancelled" => Ok(TaskStatus::Cancelled),
            "timed_out" => Ok(TaskStatus::TimedOut),
            _ => Err(format!("Invalid task status: {}", s)),
        }
    }
}

#[derive(Debug, FromRow)]
pub struct Task {
    pub task_id: Uuid,
    pub env_id: Uuid,
    pub stream_id: Uuid,
    pub build_id: Uuid,
    pub origin_run_id: Option<Uuid>,
    pub task_status_id: i16,
    pub status: String,
    pub function_name: String,
    pub args: Option<serde_json::Value>,
    pub options: Option<serde_json::Value>,
    pub task_type: String,
    pub start_time: Option<DateTime<Utc>>,
    pub stop_time: Option<DateTime<Utc>>,
    pub duration_ms: Option<i64>,
    pub result: Option<serde_json::Value>,
    pub info: Option<serde_json::Value>,
    #[sqlx(default)]
    pub timing: Option<serde_json::Value>,
    pub timeout_ms: i64,
    pub retry_attempt: i16,
    /// Number of budget-exempt infrastructure retries in this task's current
    /// lineage. User-policy retries reset this counter to zero.
    #[sqlx(default)]
    pub infra_retry_count: i16,
    pub next_retry_at: Option<DateTime<Utc>>,
    /// The task this row retries, when the row was created by
    /// [`Task::insert_retry`]. `None` for first-run tasks and for retry rows
    /// created before lineage tracking existed. A partial unique index on
    /// `(parent_task_id, retry_attempt)` makes retry creation idempotent.
    #[sqlx(default)]
    pub parent_task_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub by_user_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub worker_id: Option<String>,
    pub last_heartbeat_at: Option<DateTime<Utc>>,
    pub container_id: Option<String>,
    #[sqlx(default)]
    pub origin_run_fn: Option<String>,
}

/// The parts of a task row that change as it progresses. Every write of a
/// task's `result` also changes one of these, so a poller compares versions and
/// reads the full row, which can hold a large result, only when they differ.
#[derive(Debug, Clone, PartialEq, FromRow)]
pub struct TaskVersion {
    pub task_status_id: i16,
    pub run_id: Option<Uuid>,
    pub start_time: Option<DateTime<Utc>>,
    pub stop_time: Option<DateTime<Utc>>,
    pub duration_ms: Option<i64>,
    pub retry_attempt: i16,
    pub next_retry_at: Option<DateTime<Utc>>,
}

impl From<&Task> for TaskVersion {
    fn from(task: &Task) -> Self {
        Self {
            task_status_id: task.task_status_id,
            run_id: task.run_id,
            start_time: task.start_time,
            stop_time: task.stop_time,
            duration_ms: task.duration_ms,
            retry_attempt: task.retry_attempt,
            next_retry_at: task.next_retry_at,
        }
    }
}

/// One of a stream's tasks and its current version.
#[derive(Debug, Clone, PartialEq, FromRow)]
pub struct StreamTaskVersion {
    pub task_id: Uuid,
    #[sqlx(flatten)]
    pub version: TaskVersion,
}

/// Result of atomically terminalizing an infrastructure-interrupted task and
/// making its recovery durable in the same database transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InfraRetryFinalizeOutcome {
    RetryReady {
        retry_task_id: Uuid,
        retry_attempt: i16,
        infra_retry_count: i16,
        /// True only for the transaction that inserted this child. A false
        /// value means a prior writer already made it durable; the queued-row
        /// reconciler owns recovery and callers must not duplicate its XADD.
        should_enqueue: bool,
        duration_ms: Option<i64>,
    },
    Exhausted {
        duration_ms: Option<i64>,
    },
    AlreadyTerminal,
}

/// The next attempt of a task's `retry` policy, inserted in the transaction
/// that failed the attempt before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedRetry {
    pub retry_task_id: Uuid,
    pub retry_attempt: i16,
    pub next_retry_at: DateTime<Utc>,
}

/// What [`Task::complete_with_retry`] or
/// [`Task::fail_stale_running_with_retry`] did. Both of its parts commit
/// together or not at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureWrite {
    /// The terminal write applied: the row was still this writer's to finish.
    pub applied: bool,
    /// The retry this transaction inserted. `None` when the write did not
    /// apply, the policy owes no retry, or the retry row already existed.
    pub retry: Option<CommittedRetry>,
}

impl FailureWrite {
    const NOT_APPLIED: Self = Self {
        applied: false,
        retry: None,
    };
}

/// The attempt number and start time of the retry a failing attempt's `retry`
/// policy still owes, read from the row's own `options`. `None` without a
/// policy or once its attempts are spent.
fn policy_retry_due(
    options: Option<&serde_json::Value>,
    retry_attempt: i16,
) -> Option<(i16, DateTime<Utc>)> {
    let policy = crate::env::retry::RetryConfig::from_meta(Some(options?));
    if !policy.is_enabled() || retry_attempt >= policy.max_retries {
        return None;
    }
    let next_attempt = retry_attempt + 1;
    let delay_ms = policy.delay_for_attempt(next_attempt);
    Some((
        next_attempt,
        Utc::now() + chrono::Duration::milliseconds(delay_ms),
    ))
}

// A policy retry copies the failing row, `info` (its latest checkpoint)
// included, under a new id. The unique index on `(parent_task_id,
// retry_attempt)` makes a second insert for the same attempt a no-op.
const POLICY_RETRY_INSERT_PG: &str = "\
    INSERT INTO task (task_id, env_id, stream_id, build_id, origin_run_id, parent_task_id, \
        task_status_id, function_name, args, options, task_type, timeout_ms, retry_attempt, \
        infra_retry_count, next_retry_at, by_user_id, info) \
    SELECT $1, env_id, stream_id, build_id, origin_run_id, task_id, $2, function_name, args, \
        options, task_type, timeout_ms, $3, 0, $4, by_user_id, info \
    FROM task WHERE task_id = $5 \
    ON CONFLICT (parent_task_id, retry_attempt) WHERE parent_task_id IS NOT NULL DO NOTHING";

const POLICY_RETRY_INSERT_SQLITE: &str = "\
    INSERT INTO task (task_id, env_id, stream_id, build_id, origin_run_id, parent_task_id, \
        task_status_id, function_name, args, options, task_type, timeout_ms, retry_attempt, \
        infra_retry_count, next_retry_at, by_user_id, created_at, info) \
    SELECT ?, env_id, stream_id, build_id, origin_run_id, task_id, ?, function_name, args, \
        options, task_type, timeout_ms, ?, 0, ?, by_user_id, ?, info \
    FROM task WHERE task_id = ? \
    ON CONFLICT (parent_task_id, retry_attempt) WHERE parent_task_id IS NOT NULL DO NOTHING";

const TASK_ORIGIN_FN_PG: &str = "\
    COALESCE(\
        origin_e.event_data->>'fn', \
        (SELECT function_name FROM call WHERE run_id = origin_r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), \
        (SELECT function_name FROM task t2 WHERE t2.run_id = origin_r.run_id LIMIT 1)\
    ) as origin_run_fn";

const TASK_ORIGIN_FN_SQLITE: &str = "\
    COALESCE(\
        json_extract(origin_e.event_data, '$.fn'), \
        (SELECT function_name FROM call WHERE run_id = origin_r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), \
        (SELECT function_name FROM task t2 WHERE t2.run_id = origin_r.run_id LIMIT 1)\
    ) as origin_run_fn";

const TASK_ORIGIN_JOIN: &str = "\
    LEFT JOIN run origin_r ON origin_r.run_id = t.origin_run_id \
    LEFT JOIN event origin_e ON origin_r.event_id = origin_e.event_id";

const TASK_ORIGIN_FN_EXPR_PG: &str = "\
    COALESCE(\
        origin_e.event_data->>'fn', \
        (SELECT function_name FROM call WHERE run_id = origin_r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), \
        (SELECT function_name FROM task t2 WHERE t2.run_id = origin_r.run_id LIMIT 1)\
    )";

const TASK_ORIGIN_FN_EXPR_SQLITE: &str = "\
    COALESCE(\
        json_extract(origin_e.event_data, '$.fn'), \
        (SELECT function_name FROM call WHERE run_id = origin_r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), \
        (SELECT function_name FROM task t2 WHERE t2.run_id = origin_r.run_id LIMIT 1)\
    )";

/// SQL that keeps the rows whose `column` is the ID of one of the named
/// statuses, or None when there is nothing to filter by. A name that isn't a
/// status matches no tasks.
///
/// A condition on the joined `task_status.name` hides from the planner which
/// tasks it keeps, and it reads every task in the environment to find a few.
fn status_filter(column: &str, statuses: Option<&[&str]>) -> Option<String> {
    let ids = statuses
        .filter(|names| !names.is_empty())?
        .iter()
        .filter_map(|name| name.parse::<TaskStatus>().ok())
        .map(|status| status.as_id());
    Some(id_filter(column, ids))
}

/// The conditional terminal UPDATE of [`Task::complete`], runnable on a pool
/// or inside a transaction.
struct TerminalWrite<'a> {
    task_id: &'a Uuid,
    status: &'a TaskStatus,
    result: Option<&'a serde_json::Value>,
    duration_ms_override: Option<i64>,
    fence_worker: Option<&'a str>,
    run_id: Option<&'a Uuid>,
    finalize_timing: bool,
}

impl TerminalWrite<'_> {
    /// Cancellation requests are terminal to callers, but keep their quota
    /// reservation until the owning worker confirms termination and usage.
    fn settles_cancelled(&self) -> bool {
        *self.status == TaskStatus::Cancelled
            && self.fence_worker.is_some()
            && self
                .duration_ms_override
                .is_some_and(|duration| duration >= 0)
            && self
                .result
                .and_then(|value| value.get("compute-units"))
                .and_then(serde_json::Value::as_i64)
                .is_some_and(|units| units >= 0)
    }

    async fn execute_pg<'e, E>(&self, executor: E) -> Result<u64, sqlx::Error>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        Ok(if self.execute_pg_returning(executor).await?.is_some() {
            1
        } else {
            0
        })
    }

    /// Execute the terminal transition on PostgreSQL, optionally linking
    /// `run_id` and finalizing `timing` in the same `UPDATE task` statement,
    /// returning `Some(duration_ms)` when applied or `None` when 0 rows matched.
    async fn execute_pg_returning<'e, E>(
        &self,
        executor: E,
    ) -> Result<Option<Option<i64>>, sqlx::Error>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        let now = Utc::now();
        let now_rfc3339 = now.to_rfc3339();
        let row: Option<(Option<i64>,)> = sqlx::query_as(
            r#"UPDATE task SET
                        task_status_id = $1,
                        stop_time = $2,
                        duration_ms = COALESCE($8::bigint, EXTRACT(EPOCH FROM ($2 - start_time)) * 1000),
                        result = $3,
                        run_id = COALESCE($10, run_id),
                        timing = CASE WHEN $11 THEN
                            COALESCE(timing, '{}'::jsonb) || jsonb_strip_nulls(jsonb_build_object(
                                'completed_at', $12::text,
                                'waiting_ms', CASE
                                    WHEN timing ? 'workload_started_at' THEN
                                        GREATEST(0, (EXTRACT(EPOCH FROM ((timing->>'workload_started_at')::timestamptz - created_at)) * 1000))::bigint
                                    ELSE
                                        GREATEST(0, (EXTRACT(EPOCH FROM ($2 - created_at)) * 1000))::bigint
                                END,
                                'execution_ms', CASE
                                    WHEN timing ? 'workload_started_at' THEN
                                        GREATEST(0, (EXTRACT(EPOCH FROM ($2 - (timing->>'workload_started_at')::timestamptz)) * 1000))::bigint
                                    ELSE 0::bigint
                                END,
                                'total_ms', GREATEST(0, (EXTRACT(EPOCH FROM ($2 - created_at)) * 1000))::bigint,
                                'workload_execution_ms', CASE
                                    WHEN timing ? 'workload_started_at' AND NOT (timing ? 'workload_execution_ms') THEN
                                        GREATEST(0, (EXTRACT(EPOCH FROM ($2 - (timing->>'workload_started_at')::timestamptz)) * 1000))::bigint
                                    ELSE NULL
                                END
                            ))
                        ELSE timing END,
                        reserved_compute_units = CASE WHEN $9 THEN 0 ELSE reserved_compute_units END,
                        reserved_duration_ms = CASE WHEN $9 THEN 0 ELSE reserved_duration_ms END
                    WHERE task_id = $4
                      AND (task_status_id IN ($5, $6) OR ($9 AND task_status_id=5 AND reserved_duration_ms>0))
                      AND ($7::text IS NULL OR worker_id = $7)
                    RETURNING duration_ms"#,
        )
        .bind(self.status.as_id())
        .bind(now)
        .bind(self.result)
        .bind(self.task_id)
        .bind(TaskStatus::Queued.as_id())
        .bind(TaskStatus::Running.as_id())
        .bind(self.fence_worker)
        .bind(self.duration_ms_override)
        .bind(self.settles_cancelled())
        .bind(self.run_id)
        .bind(self.finalize_timing)
        .bind(&now_rfc3339)
        .fetch_optional(executor)
        .await?;
        Ok(row.map(|(duration_ms,)| duration_ms))
    }

    async fn execute_sqlite<'e, E>(&self, executor: E) -> Result<u64, sqlx::Error>
    where
        E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
    {
        let result_str = self
            .result
            .map(|r| serde_json::to_string(r).unwrap_or_default());
        Ok(sqlx::query(
            r#"UPDATE task SET
                        task_status_id = ?1,
                        stop_time = ?2,
                        duration_ms = COALESCE(?8, CAST((julianday(?2) - julianday(start_time)) * 86400000 AS INTEGER)),
                        result = ?3,
                        run_id = COALESCE(?10, run_id),
                        reserved_compute_units = CASE WHEN ?9 THEN 0 ELSE reserved_compute_units END,
                        reserved_duration_ms = CASE WHEN ?9 THEN 0 ELSE reserved_duration_ms END
                    WHERE task_id = ?4
                      AND (task_status_id IN (?5, ?6) OR (?9 AND task_status_id=5 AND reserved_duration_ms>0))
                      AND (?7 IS NULL OR worker_id = ?7)"#,
        )
        .bind(self.status.as_id())
        .bind(Utc::now())
        .bind(result_str)
        .bind(self.task_id)
        .bind(TaskStatus::Queued.as_id())
        .bind(TaskStatus::Running.as_id())
        .bind(self.fence_worker)
        .bind(self.duration_ms_override)
        .bind(self.settles_cancelled())
        .bind(self.run_id)
        .execute(executor)
        .await?
        .rows_affected())
    }
}

impl Task {
    pub fn status(&self) -> Option<TaskStatus> {
        TaskStatus::from_id(self.task_status_id)
    }

    /// Insert a new task with status 'queued'.
    #[allow(clippy::too_many_arguments)]
    pub async fn insert(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        env_id: &Uuid,
        stream_id: &Uuid,
        build_id: &Uuid,
        origin_run_id: Option<&Uuid>,
        function_name: &str,
        args: Option<&serde_json::Value>,
        options: Option<&serde_json::Value>,
        task_type: &str,
        timeout_ms: i64,
        by_user_id: Option<&Uuid>,
    ) -> Result<(), TaskError> {
        for value in args.into_iter().chain(options) {
            crate::val::check_json_shape(value, "task write").map_err(TaskError::InvalidValue)?;
        }
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "INSERT INTO task (task_id, env_id, stream_id, build_id, origin_run_id, task_status_id, function_name, args, options, task_type, timeout_ms, by_user_id) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
                )
                .bind(task_id)
                .bind(env_id)
                .bind(stream_id)
                .bind(build_id)
                .bind(origin_run_id)
                .bind(TaskStatus::Queued.as_id())
                .bind(function_name)
                .bind(args)
                .bind(options)
                .bind(task_type)
                .bind(timeout_ms)
                .bind(by_user_id)
                .execute(pg_pool)
                .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                // Bind this explicitly so SQLite retains sub-second precision
                // instead of using its seconds-only CURRENT_TIMESTAMP default.
                let created_at = Utc::now();
                let args_str = args.map(|a| serde_json::to_string(a).unwrap_or_default());
                let options_str = options.map(|o| serde_json::to_string(o).unwrap_or_default());
                sqlx::query(
                    "INSERT INTO task (task_id, env_id, stream_id, build_id, origin_run_id, task_status_id, function_name, args, options, task_type, timeout_ms, by_user_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(task_id)
                .bind(env_id)
                .bind(stream_id)
                .bind(build_id)
                .bind(origin_run_id)
                .bind(TaskStatus::Queued.as_id())
                .bind(function_name)
                .bind(args_str)
                .bind(options_str)
                .bind(task_type)
                .bind(timeout_ms)
                .bind(by_user_id)
                .bind(created_at)
                .execute(sqlite_pool)
                .await?;
            }
        }
        Ok(())
    }

    /// Ensure the stream and origin run placeholder exist and insert a queued
    /// task in a single database transaction. Used by `::hot::task/start` to
    /// guarantee FK integrity without paying for three separate scoped
    /// transactions on PostgreSQL.
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_with_origin_run(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        env_id: &Uuid,
        stream_id: &Uuid,
        build_id: &Uuid,
        origin_run_id: &Uuid,
        origin_run_type_id: i16,
        origin_parent_run_id: Option<&Uuid>,
        origin_user_id: &Uuid,
        origin_access_id: Option<&Uuid>,
        function_name: &str,
        args: Option<&serde_json::Value>,
        options: Option<&serde_json::Value>,
        task_type: &str,
        timeout_ms: i64,
        by_user_id: Option<&Uuid>,
    ) -> Result<(), TaskError> {
        let run_inserted = Self::insert_task_and_origin_run(
            db,
            task_id,
            env_id,
            stream_id,
            build_id,
            origin_run_id,
            origin_run_type_id,
            origin_parent_run_id,
            origin_user_id,
            origin_access_id,
            function_name,
            args,
            options,
            task_type,
            timeout_ms,
            by_user_id,
        )
        .await?;
        crate::db::run::Run::count_placeholder_run(db, origin_run_id, stream_id, run_inserted)
            .await;
        Ok(())
    }

    /// [`Task::insert_with_origin_run`] without counting the origin run on its
    /// stream, for callers that count it themselves outside a deadline.
    /// Returns the origin run rows inserted: 0 when its row already existed.
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_task_and_origin_run(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        env_id: &Uuid,
        stream_id: &Uuid,
        build_id: &Uuid,
        origin_run_id: &Uuid,
        origin_run_type_id: i16,
        origin_parent_run_id: Option<&Uuid>,
        origin_user_id: &Uuid,
        origin_access_id: Option<&Uuid>,
        function_name: &str,
        args: Option<&serde_json::Value>,
        options: Option<&serde_json::Value>,
        task_type: &str,
        timeout_ms: i64,
        by_user_id: Option<&Uuid>,
    ) -> Result<u64, TaskError> {
        for value in args.into_iter().chain(options) {
            crate::val::check_json_shape(value, "task write").map_err(TaskError::InvalidValue)?;
        }
        let now = Utc::now();
        let run_inserted = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let mut tx = pg_pool.begin().await?;
                sqlx::query(
                    "INSERT INTO stream (stream_id, env_id, started_at) VALUES ($1, $2, now()) ON CONFLICT (stream_id) DO NOTHING",
                )
                .bind(stream_id)
                .bind(env_id)
                .execute(&mut *tx)
                .await?;
                let run_inserted = sqlx::query(
                    // Omit conflict target so PostgreSQL suppresses conflicts
                    // across both run_pkey(run_id) and run_env_ownership_idx(run_id, env_id).
                    "INSERT INTO run (run_id, env_id, stream_id, build_id, run_type_id, origin_run_id, start_time, status_id, by_user_id, access_id) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
                     ON CONFLICT DO NOTHING",
                )
                .bind(origin_run_id)
                .bind(env_id)
                .bind(stream_id)
                .bind(build_id)
                .bind(origin_run_type_id)
                .bind(origin_parent_run_id)
                .bind(now)
                .bind(crate::db::run::RunStatus::Running.as_id())
                .bind(origin_user_id)
                .bind(origin_access_id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                sqlx::query(
                    "INSERT INTO task (task_id, env_id, stream_id, build_id, origin_run_id, task_status_id, function_name, args, options, task_type, timeout_ms, by_user_id) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
                )
                .bind(task_id)
                .bind(env_id)
                .bind(stream_id)
                .bind(build_id)
                .bind(origin_run_id)
                .bind(TaskStatus::Queued.as_id())
                .bind(function_name)
                .bind(args)
                .bind(options)
                .bind(task_type)
                .bind(timeout_ms)
                .bind(by_user_id)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                run_inserted
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let args_str = args.map(|a| serde_json::to_string(a).unwrap_or_default());
                let options_str = options.map(|o| serde_json::to_string(o).unwrap_or_default());
                let mut tx = sqlite_pool.begin().await?;
                sqlx::query(
                    "INSERT OR IGNORE INTO stream (stream_id, env_id, started_at) VALUES (?, ?, datetime('now'))",
                )
                .bind(stream_id)
                .bind(env_id)
                .execute(&mut *tx)
                .await?;
                let run_inserted = sqlx::query(
                    "INSERT OR IGNORE INTO run (run_id, env_id, stream_id, build_id, run_type_id, origin_run_id, start_time, status_id, by_user_id, access_id) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(origin_run_id)
                .bind(env_id)
                .bind(stream_id)
                .bind(build_id)
                .bind(origin_run_type_id)
                .bind(origin_parent_run_id)
                .bind(now)
                .bind(crate::db::run::RunStatus::Running.as_id())
                .bind(origin_user_id)
                .bind(origin_access_id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                sqlx::query(
                    "INSERT INTO task (task_id, env_id, stream_id, build_id, origin_run_id, task_status_id, function_name, args, options, task_type, timeout_ms, by_user_id, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(task_id)
                .bind(env_id)
                .bind(stream_id)
                .bind(build_id)
                .bind(origin_run_id)
                .bind(TaskStatus::Queued.as_id())
                .bind(function_name)
                .bind(args_str)
                .bind(options_str)
                .bind(task_type)
                .bind(timeout_ms)
                .bind(by_user_id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                run_inserted
            }
        };
        Ok(run_inserted)
    }

    /// Lightweight check for whether a task row is in a terminal state, without
    /// joining `run`/`event` or fetching payload blobs.
    pub async fn is_terminal(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
    ) -> Result<bool, TaskError> {
        let status_id: Option<i16> = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_scalar("SELECT task_status_id FROM task WHERE task_id = $1")
                    .bind(task_id)
                    .fetch_optional(pg_pool)
                    .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_scalar("SELECT task_status_id FROM task WHERE task_id = ?")
                    .bind(task_id)
                    .fetch_optional(sqlite_pool)
                    .await?
            }
        };
        Ok(status_id.is_some_and(|id| {
            matches!(
                TaskStatus::from_id(id),
                Some(
                    TaskStatus::Completed
                        | TaskStatus::Failed
                        | TaskStatus::Cancelled
                        | TaskStatus::TimedOut
                )
            )
        }))
    }

    /// Finalize terminal task timing fields and return `duration_ms` in a
    /// single scoped transaction, replacing separate `Task::get` +
    /// `Task::merge_timing` + `Task::get` round trips on task completion.
    pub async fn finalize_timing_and_get_duration(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
    ) -> Result<Option<i64>, TaskError> {
        let build_patch = |created_at: DateTime<Utc>,
                           stop_time: DateTime<Utc>,
                           timing: Option<&serde_json::Value>| {
            let workload_started_at = timing
                .and_then(|t| t.get("workload_started_at"))
                .and_then(serde_json::Value::as_str)
                .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
                .map(|v| v.with_timezone(&Utc));
            let (waiting_ms, execution_ms) = if let Some(workload_started_at) = workload_started_at
            {
                (
                    workload_started_at
                        .signed_duration_since(created_at)
                        .num_milliseconds()
                        .max(0),
                    stop_time
                        .signed_duration_since(workload_started_at)
                        .num_milliseconds()
                        .max(0),
                )
            } else {
                (
                    stop_time
                        .signed_duration_since(created_at)
                        .num_milliseconds()
                        .max(0),
                    0,
                )
            };
            let total_ms = stop_time
                .signed_duration_since(created_at)
                .num_milliseconds()
                .max(0);
            let mut patch = serde_json::json!({
                "completed_at": stop_time.to_rfc3339(),
                "waiting_ms": waiting_ms,
                "execution_ms": execution_ms,
                "total_ms": total_ms,
            });
            if workload_started_at.is_some()
                && timing
                    .and_then(|t| t.get("workload_execution_ms"))
                    .is_none()
            {
                patch["workload_execution_ms"] = serde_json::json!(execution_ms);
            }
            patch
        };

        type TimingRow<T> = (DateTime<Utc>, Option<DateTime<Utc>>, Option<i64>, Option<T>);
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let mut tx = pg_pool.begin().await?;
                let row: Option<TimingRow<serde_json::Value>> = sqlx::query_as(
                    "SELECT created_at, stop_time, duration_ms, timing FROM task WHERE task_id = $1",
                )
                .bind(task_id)
                .fetch_optional(&mut *tx)
                .await?;
                let Some((created_at, stop_time, duration_ms, timing)) = row else {
                    tx.rollback().await?;
                    return Ok(None);
                };
                if let Some(stop_time) = stop_time {
                    let patch = build_patch(created_at, stop_time, timing.as_ref());
                    sqlx::query(
                        "UPDATE task SET timing = COALESCE(timing, '{}'::jsonb) || $2 WHERE task_id = $1",
                    )
                    .bind(task_id)
                    .bind(&patch)
                    .execute(&mut *tx)
                    .await?;
                }
                tx.commit().await?;
                Ok(duration_ms)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let mut tx = sqlite_pool.begin().await?;
                let row: Option<TimingRow<String>> = sqlx::query_as(
                    "SELECT created_at, stop_time, duration_ms, timing FROM task WHERE task_id = ?",
                )
                .bind(task_id)
                .fetch_optional(&mut *tx)
                .await?;
                let Some((created_at, stop_time, duration_ms, timing_raw)) = row else {
                    tx.rollback().await?;
                    return Ok(None);
                };
                if let Some(stop_time) = stop_time {
                    let timing = timing_raw
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
                    let patch = build_patch(created_at, stop_time, timing.as_ref());
                    sqlx::query(
                        "WITH patch AS (
                             SELECT key, value, type FROM json_each(?1)
                         ),
                         existing AS (
                             SELECT old.key, old.value, old.type
                             FROM task, json_each(COALESCE(task.timing, '{}')) AS old
                             WHERE task.task_id = ?2
                               AND old.key NOT IN (SELECT key FROM patch)
                         ),
                         merged AS (
                             SELECT * FROM existing
                             UNION ALL
                             SELECT * FROM patch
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
                             ) AS timing
                             FROM merged
                         )
                         UPDATE task
                         SET timing = (SELECT timing FROM replacement)
                         WHERE task_id = ?2",
                    )
                    .bind(patch.to_string())
                    .bind(task_id)
                    .execute(&mut *tx)
                    .await?;
                }
                tx.commit().await?;
                Ok(duration_ms)
            }
        }
    }

    /// Insert a retry task — copies fields from the original but with a new ID
    /// and the caller's attempt number, recording `original` as the parent.
    ///
    /// Idempotent at the database level: the partial unique index on
    /// `(parent_task_id, retry_attempt)` turns a duplicate insert for the same
    /// parent + attempt into a no-op (`ON CONFLICT DO NOTHING`). Returns `true`
    /// when this call created the retry row, `false` when another writer (or a
    /// crashed earlier attempt) already created it — callers must then skip
    /// their enqueue, because the existing row's creator owns delivery and the
    /// queued-task reconciler re-enqueues it if that creator crashed first.
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_retry(
        db: &crate::db::DatabasePool,
        new_task_id: &Uuid,
        original: &Task,
        retry_attempt: i16,
        next_retry_at: DateTime<Utc>,
    ) -> Result<bool, TaskError> {
        Self::insert_retry_with_infra_count(
            db,
            new_task_id,
            original,
            retry_attempt,
            0,
            next_retry_at,
        )
        .await
    }

    /// Insert a budget-exempt infrastructure retry while carrying a persisted
    /// lineage counter. Callers enforce their policy cap before invoking this
    /// method; database uniqueness still makes a repeated insertion for the
    /// same parent/attempt idempotent.
    pub async fn insert_infra_retry(
        db: &crate::db::DatabasePool,
        new_task_id: &Uuid,
        original: &Task,
        next_retry_at: DateTime<Utc>,
    ) -> Result<bool, TaskError> {
        Self::insert_retry_with_infra_count(
            db,
            new_task_id,
            original,
            original.retry_attempt,
            original.infra_retry_count.saturating_add(1),
            next_retry_at,
        )
        .await
    }

    /// The child starts with its parent's latest checkpoint: `info` is read
    /// from the parent row inside the insert itself, not from `original`,
    /// which may predate the last `set_checkpoint`.
    async fn insert_retry_with_infra_count(
        db: &crate::db::DatabasePool,
        new_task_id: &Uuid,
        original: &Task,
        retry_attempt: i16,
        infra_retry_count: i16,
        next_retry_at: DateTime<Utc>,
    ) -> Result<bool, TaskError> {
        let rows_affected = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "INSERT INTO task (task_id, env_id, stream_id, build_id, origin_run_id, parent_task_id, task_status_id, function_name, args, options, task_type, timeout_ms, retry_attempt, infra_retry_count, next_retry_at, by_user_id, info) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, (SELECT info FROM task WHERE task_id = $6)) ON CONFLICT (parent_task_id, retry_attempt) WHERE parent_task_id IS NOT NULL DO NOTHING",
                )
                .bind(new_task_id)
                .bind(original.env_id)
                .bind(original.stream_id)
                .bind(original.build_id)
                .bind(original.origin_run_id)
                .bind(original.task_id)
                .bind(TaskStatus::Queued.as_id())
                .bind(&original.function_name)
                .bind(&original.args)
                .bind(&original.options)
                .bind(&original.task_type)
                .bind(original.timeout_ms)
                .bind(retry_attempt)
                .bind(infra_retry_count)
                .bind(next_retry_at)
                .bind(original.by_user_id)
                .execute(pg_pool)
                .await?
                .rows_affected()
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let created_at = Utc::now();
                let args_str = original
                    .args
                    .as_ref()
                    .map(|a| serde_json::to_string(a).unwrap_or_default());
                let options_str = original
                    .options
                    .as_ref()
                    .map(|o| serde_json::to_string(o).unwrap_or_default());
                sqlx::query(
                    "INSERT INTO task (task_id, env_id, stream_id, build_id, origin_run_id, parent_task_id, task_status_id, function_name, args, options, task_type, timeout_ms, retry_attempt, infra_retry_count, next_retry_at, by_user_id, created_at, info) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, (SELECT info FROM task WHERE task_id = ?)) ON CONFLICT (parent_task_id, retry_attempt) WHERE parent_task_id IS NOT NULL DO NOTHING",
                )
                .bind(new_task_id)
                .bind(original.env_id)
                .bind(original.stream_id)
                .bind(original.build_id)
                .bind(original.origin_run_id)
                .bind(original.task_id)
                .bind(TaskStatus::Queued.as_id())
                .bind(&original.function_name)
                .bind(args_str)
                .bind(options_str)
                .bind(&original.task_type)
                .bind(original.timeout_ms)
                .bind(retry_attempt)
                .bind(infra_retry_count)
                .bind(next_retry_at)
                .bind(original.by_user_id)
                .bind(created_at)
                .bind(original.task_id)
                .execute(sqlite_pool)
                .await?
                .rows_affected()
            }
        };
        Ok(rows_affected == 1)
    }

    /// Atomically fail an interrupted queued/running task and either create
    /// its budget-exempt retry child or persist an honest exhausted result.
    ///
    /// The retry row is inserted before the original becomes terminal, in the
    /// same transaction. Therefore a child-insert failure rolls back the
    /// terminal write, while an ambiguous client timeout can only leave one
    /// of two recoverable states: neither write committed, or both committed
    /// (with the queued-row reconciler able to enqueue the durable child).
    #[allow(clippy::too_many_arguments)]
    pub async fn finalize_with_infra_retry(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        new_task_id: &Uuid,
        max_generations: i16,
        retry_error: &serde_json::Value,
        exhausted_error: &serde_json::Value,
        next_retry_at: DateTime<Utc>,
    ) -> Result<InfraRetryFinalizeOutcome, TaskError> {
        let queued_id = TaskStatus::Queued.as_id();
        let running_id = TaskStatus::Running.as_id();
        let failed_id = TaskStatus::Failed.as_id();
        let now = Utc::now();

        match db {
            crate::db::DatabasePool::Postgres(pool) => {
                let mut tx = pool.begin().await?;
                let row = sqlx::query_as::<_, (i16, i16, i16)>(
                    "SELECT task_status_id, retry_attempt, infra_retry_count FROM task WHERE task_id = $1 FOR UPDATE",
                )
                .bind(task_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(TaskError::NotFound)?;
                if row.0 != queued_id && row.0 != running_id {
                    tx.rollback().await?;
                    return Ok(InfraRetryFinalizeOutcome::AlreadyTerminal);
                }

                if row.2 >= max_generations {
                    let duration_ms = sqlx::query_scalar::<_, Option<i64>>(
                        r#"UPDATE task SET
                               task_status_id = $1,
                               stop_time = $2,
                               duration_ms = COALESCE((EXTRACT(EPOCH FROM ($2 - start_time)) * 1000)::bigint, 0),
                               result = $3
                           WHERE task_id = $4 AND task_status_id IN ($5, $6)
                           RETURNING duration_ms"#,
                    )
                    .bind(failed_id)
                    .bind(now)
                    .bind(exhausted_error)
                    .bind(task_id)
                    .bind(queued_id)
                    .bind(running_id)
                    .fetch_one(&mut *tx)
                    .await?;
                    tx.commit().await?;
                    return Ok(InfraRetryFinalizeOutcome::Exhausted { duration_ms });
                }

                let next_count = row.2.saturating_add(1);
                let inserted = sqlx::query_scalar::<_, Uuid>(
                    r#"INSERT INTO task (
                           task_id, env_id, stream_id, build_id, origin_run_id,
                           parent_task_id, task_status_id, function_name, args,
                           options, task_type, timeout_ms, retry_attempt,
                           infra_retry_count, next_retry_at, by_user_id, info
                       )
                       SELECT $1, env_id, stream_id, build_id, origin_run_id,
                              task_id, $2, function_name, args, options,
                              task_type, timeout_ms, retry_attempt, $3, $4, by_user_id, info
                       FROM task WHERE task_id = $5
                       ON CONFLICT (parent_task_id, retry_attempt)
                           WHERE parent_task_id IS NOT NULL DO NOTHING
                       RETURNING task_id"#,
                )
                .bind(new_task_id)
                .bind(queued_id)
                .bind(next_count)
                .bind(next_retry_at)
                .bind(task_id)
                .fetch_optional(&mut *tx)
                .await?;
                let should_enqueue = inserted.is_some();
                let retry_task_id = match inserted {
                    Some(id) => id,
                    None => sqlx::query_scalar::<_, Uuid>(
                        "SELECT task_id FROM task WHERE parent_task_id = $1 AND retry_attempt = $2",
                    )
                    .bind(task_id)
                    .bind(row.1)
                    .fetch_one(&mut *tx)
                    .await?,
                };
                let duration_ms = sqlx::query_scalar::<_, Option<i64>>(
                    r#"UPDATE task SET
                           task_status_id = $1,
                           stop_time = $2,
                           duration_ms = 0,
                           result = $3
                       WHERE task_id = $4 AND task_status_id IN ($5, $6)
                       RETURNING duration_ms"#,
                )
                .bind(failed_id)
                .bind(now)
                .bind(retry_error)
                .bind(task_id)
                .bind(queued_id)
                .bind(running_id)
                .fetch_one(&mut *tx)
                .await?;
                tx.commit().await?;
                Ok(InfraRetryFinalizeOutcome::RetryReady {
                    retry_task_id,
                    retry_attempt: row.1,
                    infra_retry_count: next_count,
                    should_enqueue,
                    duration_ms,
                })
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                // Reads before writing, so take the writer lock up front.
                let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
                let row = sqlx::query_as::<_, (i16, i16, i16)>(
                    "SELECT task_status_id, retry_attempt, infra_retry_count FROM task WHERE task_id = ?",
                )
                .bind(task_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(TaskError::NotFound)?;
                if row.0 != queued_id && row.0 != running_id {
                    tx.rollback().await?;
                    return Ok(InfraRetryFinalizeOutcome::AlreadyTerminal);
                }

                let retry_error = serde_json::to_string(retry_error).unwrap_or_default();
                let exhausted_error = serde_json::to_string(exhausted_error).unwrap_or_default();
                if row.2 >= max_generations {
                    sqlx::query(
                        r#"UPDATE task SET
                               task_status_id = ?, stop_time = ?,
                               duration_ms = COALESCE(CAST((julianday(?) - julianday(start_time)) * 86400000 AS INTEGER), 0),
                               result = ?
                           WHERE task_id = ? AND task_status_id IN (?, ?)"#,
                    )
                    .bind(failed_id)
                    .bind(now)
                    .bind(now)
                    .bind(exhausted_error)
                    .bind(task_id)
                    .bind(queued_id)
                    .bind(running_id)
                    .execute(&mut *tx)
                    .await?;
                    let duration_ms = sqlx::query_scalar::<_, Option<i64>>(
                        "SELECT duration_ms FROM task WHERE task_id = ?",
                    )
                    .bind(task_id)
                    .fetch_one(&mut *tx)
                    .await?;
                    tx.commit().await?;
                    return Ok(InfraRetryFinalizeOutcome::Exhausted { duration_ms });
                }

                let next_count = row.2.saturating_add(1);
                let created_at = Utc::now();
                let inserted = sqlx::query(
                    r#"INSERT INTO task (
                           task_id, env_id, stream_id, build_id, origin_run_id,
                           parent_task_id, task_status_id, function_name, args,
                           options, task_type, timeout_ms, retry_attempt,
                           infra_retry_count, next_retry_at, by_user_id, created_at, info
                       )
                       SELECT ?, env_id, stream_id, build_id, origin_run_id,
                              task_id, ?, function_name, args, options,
                              task_type, timeout_ms, retry_attempt, ?, ?, by_user_id, ?, info
                       FROM task WHERE task_id = ?
                       ON CONFLICT (parent_task_id, retry_attempt)
                           WHERE parent_task_id IS NOT NULL DO NOTHING"#,
                )
                .bind(new_task_id)
                .bind(queued_id)
                .bind(next_count)
                .bind(next_retry_at)
                .bind(created_at)
                .bind(task_id)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    == 1;
                let retry_task_id = if inserted {
                    *new_task_id
                } else {
                    sqlx::query_scalar::<_, Uuid>(
                        "SELECT task_id FROM task WHERE parent_task_id = ? AND retry_attempt = ?",
                    )
                    .bind(task_id)
                    .bind(row.1)
                    .fetch_one(&mut *tx)
                    .await?
                };
                sqlx::query(
                    r#"UPDATE task SET
                           task_status_id = ?, stop_time = ?,
                           duration_ms = 0,
                           result = ?
                       WHERE task_id = ? AND task_status_id IN (?, ?)"#,
                )
                .bind(failed_id)
                .bind(now)
                .bind(retry_error)
                .bind(task_id)
                .bind(queued_id)
                .bind(running_id)
                .execute(&mut *tx)
                .await?;
                let duration_ms = sqlx::query_scalar::<_, Option<i64>>(
                    "SELECT duration_ms FROM task WHERE task_id = ?",
                )
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await?;
                tx.commit().await?;
                Ok(InfraRetryFinalizeOutcome::RetryReady {
                    retry_task_id,
                    retry_attempt: row.1,
                    infra_retry_count: next_count,
                    should_enqueue: inserted,
                    duration_ms,
                })
            }
        }
    }

    /// Mark a task as running and set start_time.
    pub async fn mark_running(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
    ) -> Result<bool, TaskError> {
        let now = Utc::now();
        let rows_affected = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "UPDATE task SET task_status_id = $1, start_time = $2 WHERE task_id = $3 AND task_status_id = $4",
                )
                .bind(TaskStatus::Running.as_id())
                .bind(now)
                .bind(task_id)
                .bind(TaskStatus::Queued.as_id())
                .execute(pg_pool)
                .await?
                .rows_affected()
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query(
                    "UPDATE task SET task_status_id = ?, start_time = ? WHERE task_id = ? AND task_status_id = ?",
                )
                .bind(TaskStatus::Running.as_id())
                .bind(now)
                .bind(task_id)
                .bind(TaskStatus::Queued.as_id())
                .execute(sqlite_pool)
                .await?
                .rows_affected()
            }
        };
        Ok(rows_affected == 1)
    }

    /// Atomically claim a queued task and persist its worker ownership.
    /// A concurrent cancellation or another worker's claim wins by making the
    /// guarded update affect zero rows.
    pub async fn claim_for_worker(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        worker_id: &str,
    ) -> Result<bool, TaskError> {
        let now = Utc::now();
        let rows_affected = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => sqlx::query(
                // Heartbeat from the database clock (see `heartbeat`).
                "UPDATE task SET task_status_id = $1, start_time = $2, worker_id = $3, last_heartbeat_at = NOW() WHERE task_id = $4 AND task_status_id = $5",
            )
            .bind(TaskStatus::Running.as_id())
            .bind(now)
            .bind(worker_id)
            .bind(task_id)
            .bind(TaskStatus::Queued.as_id())
            .execute(pg_pool)
            .await?
            .rows_affected(),
            crate::db::DatabasePool::Sqlite(sqlite_pool) => sqlx::query(
                "UPDATE task SET task_status_id = ?, start_time = ?, worker_id = ?, last_heartbeat_at = ? WHERE task_id = ? AND task_status_id = ?",
            )
            .bind(TaskStatus::Running.as_id())
            .bind(now)
            .bind(worker_id)
            .bind(now)
            .bind(task_id)
            .bind(TaskStatus::Queued.as_id())
            .execute(sqlite_pool)
            .await?
            .rows_affected(),
        };
        Ok(rows_affected == 1)
    }

    /// Cancel a task in `env_id`. Only affects tasks in queued or running state.
    /// Returns true if the task was actually cancelled, false if it is already
    /// in a terminal state or belongs to another environment.
    pub async fn cancel(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        env_id: &Uuid,
    ) -> Result<bool, TaskError> {
        let now = Utc::now();
        let cancelled_id = TaskStatus::Cancelled.as_id();
        let queued_id = TaskStatus::Queued.as_id();
        let running_id = TaskStatus::Running.as_id();

        let rows_affected = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "UPDATE task SET reserved_compute_units=CASE WHEN task_status_id=2 AND task_type='container' AND reserved_compute_units=0 THEN ((GREATEST(timeout_ms,0)*32+999)/1000) ELSE reserved_compute_units END, reserved_duration_ms=CASE WHEN task_status_id=2 AND reserved_duration_ms=0 THEN GREATEST(timeout_ms,0) ELSE reserved_duration_ms END, task_status_id = $1, stop_time = $2, duration_ms = CASE WHEN start_time IS NOT NULL THEN EXTRACT(EPOCH FROM ($2 - start_time)) * 1000 ELSE 0 END WHERE task_id = $3 AND env_id = $6 AND task_status_id IN ($4, $5)",
                )
                .bind(cancelled_id)
                .bind(now)
                .bind(task_id)
                .bind(queued_id)
                .bind(running_id)
                .bind(env_id)
                .execute(pg_pool)
                .await?
                .rows_affected()
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query(
                    "UPDATE task SET reserved_compute_units=CASE WHEN task_status_id=2 AND task_type='container' AND reserved_compute_units=0 THEN ((MAX(timeout_ms,0)*32+999)/1000) ELSE reserved_compute_units END, reserved_duration_ms=CASE WHEN task_status_id=2 AND reserved_duration_ms=0 THEN MAX(timeout_ms,0) ELSE reserved_duration_ms END, task_status_id = ?, stop_time = ?, duration_ms = CASE WHEN start_time IS NOT NULL THEN CAST((julianday(?) - julianday(start_time)) * 86400000 AS INTEGER) ELSE 0 END WHERE task_id = ? AND env_id = ? AND task_status_id IN (?, ?)",
                )
                .bind(cancelled_id)
                .bind(now)
                .bind(now)
                .bind(task_id)
                .bind(env_id)
                .bind(queued_id)
                .bind(running_id)
                .execute(sqlite_pool)
                .await?
                .rows_affected()
            }
        };
        Ok(rows_affected > 0)
    }

    /// Complete a task with a final status, result, and computed duration.
    ///
    /// `duration_ms_override` persists an explicitly measured billable
    /// duration instead of the default `stop_time - start_time` computation.
    /// `start_time` is stamped at CLAIM, so the stop-start span covers
    /// worker-side setup and teardown too; container tasks pass their
    /// execution-window snapshot here so the row's `duration_ms` (read back
    /// for `task:complete` events and summed into the task-minutes quota)
    /// matches what the user was actually billed. `None` preserves the
    /// historical stop-start computation unchanged.
    ///
    /// `fence_worker` is an optional ownership fence: when `Some(worker_id)`
    /// the update additionally requires the row's `worker_id` to match, so a
    /// worker's terminal write cannot land on a row whose ownership has been
    /// taken away (e.g. after `release_worker` or a reaper takeover).
    /// `complete` never modifies `worker_id` itself, so the fence stays
    /// meaningful across repeated attempts. `None` preserves the historical
    /// unfenced behavior.
    pub async fn complete(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        status: &TaskStatus,
        result: Option<&serde_json::Value>,
        duration_ms_override: Option<i64>,
        fence_worker: Option<&str>,
    ) -> Result<bool, TaskError> {
        let write = TerminalWrite {
            task_id,
            status,
            result,
            duration_ms_override,
            fence_worker,
            run_id: None,
            finalize_timing: false,
        };
        let rows_affected = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => write.execute_pg(pg_pool).await?,
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                write.execute_sqlite(sqlite_pool).await?
            }
        };
        Ok(rows_affected == 1)
    }

    /// Like [`Self::complete`], folding optional `run_id` linking and timing
    /// finalization into the single PostgreSQL `UPDATE task ... RETURNING duration_ms`
    /// statement. Returns `Ok(None)` if not applied; `Ok(Some(Some(ms)))` if
    /// applied and finalized inline on Postgres; `Ok(Some(None))` if applied on
    /// SQLite (caller should still finalize timing if desired).
    #[allow(clippy::too_many_arguments)]
    pub async fn complete_and_finalize(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        status: &TaskStatus,
        result: Option<&serde_json::Value>,
        duration_ms_override: Option<i64>,
        fence_worker: Option<&str>,
        run_id: Option<&Uuid>,
    ) -> Result<Option<Option<Option<i64>>>, TaskError> {
        let write = TerminalWrite {
            task_id,
            status,
            result,
            duration_ms_override,
            fence_worker,
            run_id,
            finalize_timing: true,
        };
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Ok(write.execute_pg_returning(pg_pool).await?.map(Some))
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                if write.execute_sqlite(sqlite_pool).await? == 1 {
                    Ok(Some(None))
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// [`Task::complete`] for a failure whose `retry` policy may owe another
    /// attempt: the terminal write and the retry row commit in one
    /// transaction, so nobody can see the failure without its retry.
    ///
    /// The retry is decided from the locked row before the write (see
    /// [`policy_retry_due`]) and only for `failed` and `timed_out`. It is
    /// inserted only if the terminal write applied: a row that was cancelled,
    /// finished by someone else or fenced away from `fence_worker` gets no
    /// retry, and a replay of a write that already committed inserts nothing.
    /// An insert that fails rolls the terminal write back. Enqueueing the
    /// retry is the caller's job, after the commit; the queued-row reconciler
    /// covers a caller that stops before it.
    pub async fn complete_with_retry(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        status: &TaskStatus,
        result: Option<&serde_json::Value>,
        duration_ms_override: Option<i64>,
        fence_worker: Option<&str>,
        retry_task_id: &Uuid,
    ) -> Result<FailureWrite, TaskError> {
        Self::complete_with_retry_and_finalize(
            db,
            task_id,
            status,
            result,
            duration_ms_override,
            fence_worker,
            retry_task_id,
            None,
            false,
        )
        .await
        .map(|(write, _)| write)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn complete_with_retry_and_finalize(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        status: &TaskStatus,
        result: Option<&serde_json::Value>,
        duration_ms_override: Option<i64>,
        fence_worker: Option<&str>,
        retry_task_id: &Uuid,
        run_id: Option<&Uuid>,
        finalize_timing: bool,
    ) -> Result<(FailureWrite, Option<Option<i64>>), TaskError> {
        let retryable = matches!(status, TaskStatus::Failed | TaskStatus::TimedOut);
        let write = TerminalWrite {
            task_id,
            status,
            result,
            duration_ms_override,
            fence_worker,
            run_id,
            finalize_timing,
        };
        match db {
            crate::db::DatabasePool::Postgres(pool) => {
                let mut tx = pool.begin().await?;
                let Some(due) = Self::lock_for_policy_retry_pg(&mut tx, task_id).await? else {
                    tx.rollback().await?;
                    return Ok((FailureWrite::NOT_APPLIED, None));
                };
                let Some(duration_ms) = write.execute_pg_returning(&mut *tx).await? else {
                    tx.rollback().await?;
                    return Ok((FailureWrite::NOT_APPLIED, None));
                };
                let retry = match due.filter(|_| retryable) {
                    Some(due) => {
                        Self::insert_policy_retry_pg(&mut tx, task_id, retry_task_id, due).await?
                    }
                    None => None,
                };
                tx.commit().await?;
                Ok((
                    FailureWrite {
                        applied: true,
                        retry,
                    },
                    finalize_timing.then_some(duration_ms),
                ))
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                // Reads before writing, so take the writer lock up front.
                let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
                let Some(due) = Self::read_for_policy_retry_sqlite(&mut tx, task_id).await? else {
                    tx.rollback().await?;
                    return Ok((FailureWrite::NOT_APPLIED, None));
                };
                if write.execute_sqlite(&mut *tx).await? != 1 {
                    tx.rollback().await?;
                    return Ok((FailureWrite::NOT_APPLIED, None));
                }
                let retry = match due.filter(|_| retryable) {
                    Some(due) => {
                        Self::insert_policy_retry_sqlite(&mut tx, task_id, retry_task_id, due)
                            .await?
                    }
                    None => None,
                };
                tx.commit().await?;
                Ok((
                    FailureWrite {
                        applied: true,
                        retry,
                    },
                    None,
                ))
            }
        }
    }

    /// Lock `task_id`'s row and decide its policy retry. The outer `None`
    /// means the row does not exist.
    async fn lock_for_policy_retry_pg(
        conn: &mut sqlx::PgConnection,
        task_id: &Uuid,
    ) -> Result<Option<Option<(i16, DateTime<Utc>)>>, sqlx::Error> {
        let row = sqlx::query_as::<_, (i16, Option<serde_json::Value>)>(
            "SELECT retry_attempt, options FROM task WHERE task_id = $1 FOR UPDATE",
        )
        .bind(task_id)
        .fetch_optional(conn)
        .await?;
        Ok(row.map(|(retry_attempt, options)| policy_retry_due(options.as_ref(), retry_attempt)))
    }

    /// [`Self::lock_for_policy_retry_pg`] on SQLite, where the transaction
    /// already holds the writer lock.
    async fn read_for_policy_retry_sqlite(
        conn: &mut sqlx::SqliteConnection,
        task_id: &Uuid,
    ) -> Result<Option<Option<(i16, DateTime<Utc>)>>, sqlx::Error> {
        let row = sqlx::query_as::<_, (i16, Option<serde_json::Value>)>(
            "SELECT retry_attempt, options FROM task WHERE task_id = ?",
        )
        .bind(task_id)
        .fetch_optional(conn)
        .await?;
        Ok(row.map(|(retry_attempt, options)| policy_retry_due(options.as_ref(), retry_attempt)))
    }

    async fn insert_policy_retry_pg(
        conn: &mut sqlx::PgConnection,
        parent_task_id: &Uuid,
        retry_task_id: &Uuid,
        (retry_attempt, next_retry_at): (i16, DateTime<Utc>),
    ) -> Result<Option<CommittedRetry>, sqlx::Error> {
        let inserted = sqlx::query(POLICY_RETRY_INSERT_PG)
            .bind(retry_task_id)
            .bind(TaskStatus::Queued.as_id())
            .bind(retry_attempt)
            .bind(next_retry_at)
            .bind(parent_task_id)
            .execute(conn)
            .await?
            .rows_affected()
            == 1;
        Ok(inserted.then_some(CommittedRetry {
            retry_task_id: *retry_task_id,
            retry_attempt,
            next_retry_at,
        }))
    }

    async fn insert_policy_retry_sqlite(
        conn: &mut sqlx::SqliteConnection,
        parent_task_id: &Uuid,
        retry_task_id: &Uuid,
        (retry_attempt, next_retry_at): (i16, DateTime<Utc>),
    ) -> Result<Option<CommittedRetry>, sqlx::Error> {
        let inserted = sqlx::query(POLICY_RETRY_INSERT_SQLITE)
            .bind(retry_task_id)
            .bind(TaskStatus::Queued.as_id())
            .bind(retry_attempt)
            .bind(next_retry_at)
            .bind(Utc::now())
            .bind(parent_task_id)
            .execute(conn)
            .await?
            .rows_affected()
            == 1;
        Ok(inserted.then_some(CommittedRetry {
            retry_task_id: *retry_task_id,
            retry_attempt,
            next_retry_at,
        }))
    }

    /// Terminally fail a task only while it is still `queued`.
    ///
    /// Compensation for enqueue failures after the task row was inserted: a
    /// client-side enqueue error or timeout does not prove the queue entry
    /// never landed server-side, so once a worker has claimed the task
    /// (queued -> running) this write must affect zero rows instead of
    /// clobbering a legitimately executing task and suppressing its real
    /// result. Returns true when the row was flipped to `failed`, false when
    /// the task was no longer queued.
    pub async fn fail_if_queued(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        error: Option<&serde_json::Value>,
    ) -> Result<bool, TaskError> {
        let now = Utc::now();
        let failed_id = TaskStatus::Failed.as_id();
        let queued_id = TaskStatus::Queued.as_id();
        // Queued rows have never started, so duration is always 0.
        let rows_affected = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => sqlx::query(
                r#"UPDATE task SET
                        task_status_id = $1,
                        stop_time = $2,
                        duration_ms = 0,
                        result = $3
                    WHERE task_id = $4
                      AND task_status_id = $5"#,
            )
            .bind(failed_id)
            .bind(now)
            .bind(error)
            .bind(task_id)
            .bind(queued_id)
            .execute(pg_pool)
            .await?
            .rows_affected(),
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let error_str = error.map(|e| serde_json::to_string(e).unwrap_or_default());
                sqlx::query(
                    r#"UPDATE task SET
                        task_status_id = ?,
                        stop_time = ?,
                        duration_ms = 0,
                        result = ?
                    WHERE task_id = ?
                      AND task_status_id = ?"#,
                )
                .bind(failed_id)
                .bind(now)
                .bind(error_str)
                .bind(task_id)
                .bind(queued_id)
                .execute(sqlite_pool)
                .await?
                .rows_affected()
            }
        };
        Ok(rows_affected == 1)
    }

    /// Link a task to its execution run (the task-type run created by the task worker).
    pub async fn set_run_id(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        run_id: &Uuid,
    ) -> Result<(), TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query("UPDATE task SET run_id = $1 WHERE task_id = $2")
                    .bind(run_id)
                    .bind(task_id)
                    .execute(pg_pool)
                    .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query("UPDATE task SET run_id = ? WHERE task_id = ?")
                    .bind(run_id)
                    .bind(task_id)
                    .execute(sqlite_pool)
                    .await?;
            }
        }
        Ok(())
    }

    /// Another actor (a cooperative cancellation, the zombie reaper) can make
    /// the row terminal before the worker's own terminal write. Preserve that
    /// state and only fill a missing run link for the same owner.
    pub async fn link_terminal_run(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        worker_id: &str,
        run_id: &Uuid,
    ) -> Result<(), TaskError> {
        const SQL: &str = "UPDATE task SET run_id = $1 WHERE task_id = $2 AND worker_id = $3 AND task_status_id NOT IN (1, 2) AND run_id IS NULL";
        match db {
            crate::db::DatabasePool::Postgres(pool) => {
                sqlx::query(SQL)
                    .bind(run_id)
                    .bind(task_id)
                    .bind(worker_id)
                    .execute(pool)
                    .await?;
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                sqlx::query(SQL)
                    .bind(run_id)
                    .bind(task_id)
                    .bind(worker_id)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }

    /// Get a task by its execution run_id.
    pub async fn get_by_run_id(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
    ) -> Result<Option<Task>, TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_PG} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.run_id = $1"
                );
                let task = sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(run_id)
                    .fetch_optional(pg_pool)
                    .await?;
                Ok(task)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_SQLITE} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.run_id = ?"
                );
                let task = sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(run_id)
                    .fetch_optional(sqlite_pool)
                    .await?;
                Ok(task)
            }
        }
    }

    /// Get tasks spawned by a given origin run, ordered by creation time.
    pub async fn get_by_origin_run_id(
        db: &crate::db::DatabasePool,
        origin_run_id: &Uuid,
        limit: Option<i64>,
    ) -> Result<Vec<Task>, TaskError> {
        let limit = limit.unwrap_or(50);
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_PG} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.origin_run_id = $1 ORDER BY t.created_at DESC LIMIT $2"
                );
                let tasks = sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(origin_run_id)
                    .bind(limit)
                    .fetch_all(pg_pool)
                    .await?;
                Ok(tasks)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_SQLITE} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.origin_run_id = ? ORDER BY t.created_at DESC LIMIT ?"
                );
                let tasks = sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(origin_run_id)
                    .bind(limit)
                    .fetch_all(sqlite_pool)
                    .await?;
                Ok(tasks)
            }
        }
    }

    /// Get a task by ID with status name.
    ///
    /// Returns `TaskError::NotFound` when no row exists for `task_id`; every
    /// other failure (pool exhaustion/closure, connectivity, auth, ...)
    /// surfaces as `TaskError::Database`, so callers can tell "the row is
    /// gone" apart from "the database could not be reached" and must not
    /// treat a transport error as proof the task does not exist.
    /// Lightweight cancellation poll avoiding `Task::get`'s multi-table joins
    /// and TOAST payload columns (`args`, `result`, `timing`, `options`).
    pub async fn is_cancelled(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
    ) -> Result<bool, TaskError> {
        let cancelled = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => sqlx::query_scalar::<_, bool>(
                "SELECT task_status_id = 5 FROM task WHERE task_id = $1",
            )
            .bind(task_id)
            .fetch_optional(pg_pool)
            .await?
            .unwrap_or(false),
            crate::db::DatabasePool::Sqlite(sqlite_pool) => sqlx::query_scalar::<_, bool>(
                "SELECT task_status_id = 5 FROM task WHERE task_id = ?",
            )
            .bind(task_id)
            .fetch_optional(sqlite_pool)
            .await?
            .unwrap_or(false),
        };
        Ok(cancelled)
    }

    /// Load a task together with its owning environment/organization admission
    /// state in ONE scoped PostgreSQL transaction under `Maintenance(Queue)`
    /// (eliminating the separate `Org::resolve_admitted_env` transaction).
    pub async fn get_with_admitted_env(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
    ) -> Result<(Task, Option<crate::db::org::AdmittedEnvInfo>), TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let mut tx = pg_pool.begin().await?;
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_PG} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.task_id = $1"
                );
                let task = sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(task_id)
                    .fetch_optional(&mut *tx)
                    .await?;
                let Some(task) = task else {
                    let _ = tx.rollback().await;
                    return Err(TaskError::NotFound);
                };
                let env_row: Option<(Uuid, Uuid, String, String, bool)> = sqlx::query_as(
                    "SELECT e.env_id, e.org_id, e.name, o.slug, \
                            (e.active AND o.active AND r.active \
                             AND o.lifecycle_state = 'active' \
                             AND r.lifecycle_state = 'active' \
                             AND r.parent_org_id IS NULL) \
                     FROM env e \
                     JOIN org o ON o.org_id = e.org_id \
                     JOIN org r ON r.org_id = CASE WHEN o.parent_org_id IS NULL THEN o.org_id ELSE o.parent_org_id END \
                     WHERE e.env_id = $1",
                )
                .bind(task.env_id)
                .fetch_optional(&mut *tx)
                .await?;
                tx.commit().await?;
                let env_info = env_row.map(|(env_id, org_id, env_name, org_slug, admitted)| {
                    crate::db::org::AdmittedEnvInfo {
                        env_id,
                        org_id,
                        env_name,
                        org_slug,
                        admitted,
                    }
                });
                Ok((task, env_info))
            }
            crate::db::DatabasePool::Sqlite(_) => {
                let task = Self::get(db, task_id).await?;
                let env_info = crate::db::Org::resolve_admitted_env(
                    db,
                    &task.env_id,
                    crate::db::BootstrapOperation::Membership,
                )
                .await
                .ok()
                .flatten();
                Ok((task, env_info))
            }
        }
    }

    pub async fn get(db: &crate::db::DatabasePool, task_id: &Uuid) -> Result<Task, TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_PG} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.task_id = $1"
                );
                let task = sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(task_id)
                    .fetch_optional(pg_pool)
                    .await?;
                task.ok_or(TaskError::NotFound)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_SQLITE} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.task_id = ?"
                );
                let task = sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(task_id)
                    .fetch_optional(sqlite_pool)
                    .await?;
                task.ok_or(TaskError::NotFound)
            }
        }
    }

    /// The task's current [`TaskVersion`].
    pub async fn get_version(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
    ) -> Result<TaskVersion, TaskError> {
        let version = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_as(
                    "SELECT task_status_id, run_id, start_time, stop_time, duration_ms, \
                     retry_attempt, next_retry_at FROM task WHERE task_id = $1",
                )
                .bind(task_id)
                .fetch_optional(pg_pool)
                .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_as(
                    "SELECT task_status_id, run_id, start_time, stop_time, duration_ms, \
                     retry_attempt, next_retry_at FROM task WHERE task_id = ?",
                )
                .bind(task_id)
                .fetch_optional(sqlite_pool)
                .await?
            }
        };
        version.ok_or(TaskError::NotFound)
    }

    /// Get a task only if it belongs to `env_id`.
    ///
    /// User code reaches tasks by ID, so lookups on its behalf must not depend
    /// on RLS alone: SQLite has none, and PostgreSQL can run without it.
    /// Another environment's task is reported as `TaskError::NotFound`.
    pub async fn get_in_env(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        env_id: &Uuid,
    ) -> Result<Task, TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_PG} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.task_id = $1 AND t.env_id = $2"
                );
                let task = sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(task_id)
                    .bind(env_id)
                    .fetch_optional(pg_pool)
                    .await?;
                task.ok_or(TaskError::NotFound)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_SQLITE} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.task_id = ? AND t.env_id = ?"
                );
                let task = sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(task_id)
                    .bind(env_id)
                    .fetch_optional(sqlite_pool)
                    .await?;
                task.ok_or(TaskError::NotFound)
            }
        }
    }

    /// [`Task::get_in_env`] for a caller waiting on the task: None until it is
    /// completed, failed, cancelled or timed out. An unfinished task's payloads
    /// stay in the database, so polling this costs little however large they are.
    pub async fn get_finished_in_env(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        env_id: &Uuid,
    ) -> Result<Option<Task>, TaskError> {
        // `polled` is the task itself, and `t` is the same row once it is final.
        let finished = id_filter(
            "t.task_status_id",
            [
                TaskStatus::Completed,
                TaskStatus::Failed,
                TaskStatus::Cancelled,
                TaskStatus::TimedOut,
            ]
            .iter()
            .map(TaskStatus::as_id),
        );
        let from = format!(
            "FROM task polled \
             LEFT JOIN task t ON t.task_id = polled.task_id AND {finished} \
             LEFT JOIN task_status ts ON t.task_status_id = ts.task_status_id \
             {TASK_ORIGIN_JOIN}"
        );
        macro_rules! fetch {
            ($pool:expr, $q:expr) => {{
                let row = sqlx::query(sqlx::AssertSqlSafe($q.as_str()))
                    .bind(task_id)
                    .bind(env_id)
                    .fetch_optional($pool)
                    .await?
                    .ok_or(TaskError::NotFound)?;
                match row.try_get::<Option<Uuid>, _>("task_id")? {
                    Some(_) => Ok(Some(Task::from_row(&row)?)),
                    None => Ok(None),
                }
            }};
        }
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_PG} {from} \
                     WHERE polled.task_id = $1 AND polled.env_id = $2"
                );
                fetch!(pg_pool, q)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_SQLITE} {from} \
                     WHERE polled.task_id = ? AND polled.env_id = ?"
                );
                fetch!(sqlite_pool, q)
            }
        }
    }

    /// Get queued tasks old enough that a lost queue entry should be reconciled.
    /// `next_retry_at` is reused as a throttle so the reconciler does not
    /// enqueue duplicate copies on every tick while a stale queued task waits.
    pub async fn get_stale_queued(
        db: &crate::db::DatabasePool,
        cutoff: DateTime<Utc>,
        now: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<Task>, TaskError> {
        let queued_id = TaskStatus::Queued.as_id();
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_PG} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     JOIN env qe ON qe.env_id=t.env_id JOIN org qo ON qo.org_id=qe.org_id JOIN org qr ON qr.org_id=CASE WHEN qo.parent_org_id IS NULL THEN qo.org_id ELSE qo.parent_org_id END \
                     JOIN build qb ON qb.build_id=t.build_id JOIN project qp ON qp.project_id=qb.project_id \
                     {TASK_ORIGIN_JOIN} \
                     WHERE t.task_status_id = $1 \
                       AND qe.active=true AND qo.active=true AND qr.active=true AND qo.lifecycle_state='active' AND qr.lifecycle_state='active' AND qp.active=true \
                       AND t.created_at <= $2 \
                       AND (t.next_retry_at IS NULL OR t.next_retry_at <= $3) \
                     ORDER BY t.created_at ASC LIMIT $4"
                );
                let tasks = crate::db::collect_decodable(
                    sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                        .bind(queued_id)
                        .bind(cutoff)
                        .bind(now)
                        .bind(limit)
                        .fetch(pg_pool),
                )
                .await?;
                Ok(tasks)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_SQLITE} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     JOIN env qe ON qe.env_id=t.env_id JOIN org qo ON qo.org_id=qe.org_id JOIN org qr ON qr.org_id=CASE WHEN qo.parent_org_id IS NULL THEN qo.org_id ELSE qo.parent_org_id END \
                     JOIN build qb ON qb.build_id=t.build_id JOIN project qp ON qp.project_id=qb.project_id \
                     {TASK_ORIGIN_JOIN} \
                     WHERE t.task_status_id = ? \
                       AND qe.active=true AND qo.active=true AND qr.active=true AND qo.lifecycle_state='active' AND qr.lifecycle_state='active' AND qp.active=true \
                       AND t.created_at <= ? \
                       AND (t.next_retry_at IS NULL OR t.next_retry_at <= ?) \
                     ORDER BY t.created_at ASC LIMIT ?"
                );
                let tasks = crate::db::collect_decodable(
                    sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                        .bind(queued_id)
                        .bind(cutoff)
                        .bind(now)
                        .bind(limit)
                        .fetch(sqlite_pool),
                )
                .await?;
                Ok(tasks)
            }
        }
    }

    /// Defer the next queued-task reconciliation attempt after successfully
    /// enqueueing a replacement queue entry.
    pub async fn defer_queued_reconcile(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        next_check_at: DateTime<Utc>,
    ) -> Result<(), TaskError> {
        let queued_id = TaskStatus::Queued.as_id();
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "UPDATE task SET next_retry_at = $1 \
                     WHERE task_id = $2 AND task_status_id = $3",
                )
                .bind(next_check_at)
                .bind(task_id)
                .bind(queued_id)
                .execute(pg_pool)
                .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query(
                    "UPDATE task SET next_retry_at = ? \
                     WHERE task_id = ? AND task_status_id = ?",
                )
                .bind(next_check_at)
                .bind(task_id)
                .bind(queued_id)
                .execute(sqlite_pool)
                .await?;
            }
        }
        Ok(())
    }

    /// Get tasks by stream ID, ordered by creation time.
    pub async fn get_by_stream(
        db: &crate::db::DatabasePool,
        stream_id: &Uuid,
        env_id: &Uuid,
        limit: Option<i64>,
    ) -> Result<Vec<Task>, TaskError> {
        let limit = limit.unwrap_or(50);
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_PG} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.stream_id = $1 AND t.env_id = $2 ORDER BY t.created_at DESC LIMIT $3"
                );
                let tasks = sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(stream_id)
                    .bind(env_id)
                    .bind(limit)
                    .fetch_all(pg_pool)
                    .await?;
                Ok(tasks)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_SQLITE} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.stream_id = ? AND t.env_id = ? ORDER BY t.created_at DESC LIMIT ?"
                );
                let tasks = sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(stream_id)
                    .bind(env_id)
                    .bind(limit)
                    .fetch_all(sqlite_pool)
                    .await?;
                Ok(tasks)
            }
        }
    }

    /// The versions of the tasks [`Task::get_by_stream`] returns for the same
    /// `limit`, in the same order.
    pub async fn get_versions_by_stream(
        db: &crate::db::DatabasePool,
        stream_id: &Uuid,
        env_id: &Uuid,
        limit: i64,
    ) -> Result<Vec<StreamTaskVersion>, TaskError> {
        const SELECT: &str = "SELECT task_id, task_status_id, run_id, start_time, stop_time, \
                              duration_ms, retry_attempt, next_retry_at FROM task";
        let versions = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let q = format!(
                    "{SELECT} WHERE stream_id = $1 AND env_id = $2 \
                     ORDER BY created_at DESC LIMIT $3"
                );
                sqlx::query_as(sqlx::AssertSqlSafe(q))
                    .bind(stream_id)
                    .bind(env_id)
                    .bind(limit)
                    .fetch_all(pg_pool)
                    .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                // SQLite has no statistics here to tell a stream from an
                // environment. The `+` bars the index on `env_id`, through
                // which this would read every task of the environment.
                let q = format!(
                    "{SELECT} WHERE stream_id = ? AND +env_id = ? \
                     ORDER BY created_at DESC LIMIT ?"
                );
                sqlx::query_as(sqlx::AssertSqlSafe(q))
                    .bind(stream_id)
                    .bind(env_id)
                    .bind(limit)
                    .fetch_all(sqlite_pool)
                    .await?
            }
        };
        Ok(versions)
    }

    /// The rows [`Task::get_by_stream`] returns for `task_ids`, in the order of
    /// `task_ids`. The IDs come from [`Task::get_versions_by_stream`], which
    /// checks the stream and environment.
    pub async fn get_by_ids(
        db: &crate::db::DatabasePool,
        task_ids: &[Uuid],
    ) -> Result<Vec<Task>, TaskError> {
        let mut tasks = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_PG} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.task_id = ANY($1)"
                );
                sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(task_ids)
                    .fetch_all(pg_pool)
                    .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_SQLITE} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.task_id IN ({})",
                    sqlite_placeholders(task_ids.len())
                );
                let mut query = sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q));
                for task_id in task_ids {
                    query = query.bind(task_id);
                }
                query.fetch_all(sqlite_pool).await?
            }
        };
        tasks.sort_by_cached_key(|task| task_ids.iter().position(|id| *id == task.task_id));
        Ok(tasks)
    }

    /// Count running container tasks for an organization (for concurrent limit enforcement).
    ///
    /// Tasks whose heartbeat is older than `stale_heartbeat_secs` are excluded
    /// from the count: those are zombies belonging to a dead worker that the
    /// periodic reaper hasn't gotten to yet, and they should not consume the
    /// org's quota. Pass `0` to disable the freshness filter (count every
    /// `running` row regardless of heartbeat age).
    ///
    /// Tasks created very recently (within the heartbeat interval, ~15s) may
    /// have a `last_heartbeat_at` that is older than `stale_heartbeat_secs`
    /// purely because the periodic heartbeat hasn't fired yet — those are
    /// covered by the `OR start_time > NOW() - <threshold>` clause so we
    /// don't undercount genuinely fresh work.
    pub async fn count_running_containers_for_org(
        db: &crate::db::DatabasePool,
        org_id: &Uuid,
        stale_heartbeat_secs: i64,
    ) -> Result<i64, TaskError> {
        let running_id = TaskStatus::Running.as_id();
        if stale_heartbeat_secs <= 0 {
            return Self::count_running_containers_for_org_unfiltered(db, org_id).await;
        }
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let row: (i64,) = sqlx::query_as(
                    "SELECT COUNT(*)::bigint FROM task t
                     JOIN env e ON e.env_id = t.env_id
                     WHERE e.org_id = $1
                       AND t.task_status_id = $2
                       AND t.task_type = 'container'
                       AND (
                           (t.last_heartbeat_at IS NOT NULL
                            AND t.last_heartbeat_at >= NOW() - ($3 || ' seconds')::interval)
                        OR (t.start_time IS NOT NULL
                            AND t.start_time >= NOW() - ($3 || ' seconds')::interval)
                        OR (t.start_time IS NULL
                            AND t.created_at >= NOW() - ($3 || ' seconds')::interval)
                       )",
                )
                .bind(org_id)
                .bind(running_id)
                .bind(stale_heartbeat_secs.to_string())
                .fetch_one(pg_pool)
                .await?;
                Ok(row.0)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let row: (i64,) = sqlx::query_as(
                    "SELECT COUNT(*) FROM task t
                     JOIN env e ON e.env_id = t.env_id
                     WHERE e.org_id = ?
                       AND t.task_status_id = ?
                       AND t.task_type = 'container'
                       AND (
                           (t.last_heartbeat_at IS NOT NULL
                            AND julianday(t.last_heartbeat_at) >= julianday('now', '-' || ? || ' seconds'))
                        OR (t.start_time IS NOT NULL
                            AND julianday(t.start_time) >= julianday('now', '-' || ? || ' seconds'))
                        OR (t.start_time IS NULL
                            AND julianday(t.created_at) >= julianday('now', '-' || ? || ' seconds'))
                       )",
                )
                .bind(org_id)
                .bind(running_id)
                .bind(stale_heartbeat_secs.to_string())
                .bind(stale_heartbeat_secs.to_string())
                .bind(stale_heartbeat_secs.to_string())
                .fetch_one(sqlite_pool)
                .await?;
                Ok(row.0)
            }
        }
    }

    /// Unfiltered variant kept for callers that want a strict row count
    /// (e.g. UI displays of "what the DB thinks is running") without applying
    /// the heartbeat freshness filter.
    pub async fn count_running_containers_for_org_unfiltered(
        db: &crate::db::DatabasePool,
        org_id: &Uuid,
    ) -> Result<i64, TaskError> {
        let running_id = TaskStatus::Running.as_id();
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let row: (i64,) = sqlx::query_as(
                    "SELECT COUNT(*)::bigint FROM task t
                     JOIN env e ON e.env_id = t.env_id
                     WHERE e.org_id = $1 AND t.task_status_id = $2 AND t.task_type = 'container'",
                )
                .bind(org_id)
                .bind(running_id)
                .fetch_one(pg_pool)
                .await?;
                Ok(row.0)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let row: (i64,) = sqlx::query_as(
                    "SELECT COUNT(*) FROM task t
                     JOIN env e ON e.env_id = t.env_id
                     WHERE e.org_id = ? AND t.task_status_id = ? AND t.task_type = 'container'",
                )
                .bind(org_id)
                .bind(running_id)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(row.0)
            }
        }
    }

    /// Count all tasks for an environment.
    pub async fn get_count_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
    ) -> Result<i64, TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let row: (i64,) =
                    sqlx::query_as("SELECT COUNT(*)::bigint FROM task WHERE env_id = $1")
                        .bind(env_id)
                        .fetch_one(pg_pool)
                        .await?;
                Ok(row.0)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM task WHERE env_id = ?")
                    .bind(env_id)
                    .fetch_one(sqlite_pool)
                    .await?;
                Ok(row.0)
            }
        }
    }

    /// Count tasks by status for an environment.
    pub async fn get_count_by_status_and_env(
        db: &crate::db::DatabasePool,
        status: &TaskStatus,
        env_id: &Uuid,
    ) -> Result<i64, TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let row: (i64,) = sqlx::query_as(
                    "SELECT COUNT(*)::bigint FROM task WHERE env_id = $1 AND task_status_id = $2",
                )
                .bind(env_id)
                .bind(status.as_id())
                .fetch_one(pg_pool)
                .await?;
                Ok(row.0)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let row: (i64,) = sqlx::query_as(
                    "SELECT COUNT(*) FROM task WHERE env_id = ? AND task_status_id = ?",
                )
                .bind(env_id)
                .bind(status.as_id())
                .fetch_one(sqlite_pool)
                .await?;
                Ok(row.0)
            }
        }
    }

    /// Get all status counts for an environment in a single query.
    /// Returns (total, queued, running, completed, failed, cancelled, timed_out).
    pub async fn get_all_status_counts_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
    ) -> Result<(i64, i64, i64, i64, i64, i64, i64), TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let rows: Vec<(i16, i64)> = sqlx::query_as(
                    "SELECT task_status_id, COUNT(*)::bigint FROM task WHERE env_id = $1 GROUP BY task_status_id",
                )
                .bind(env_id)
                .fetch_all(pg_pool)
                .await?;

                let mut queued = 0i64;
                let mut running = 0i64;
                let mut completed = 0i64;
                let mut failed = 0i64;
                let mut cancelled = 0i64;
                let mut timed_out = 0i64;
                let mut total = 0i64;
                for (status_id, count) in &rows {
                    total += count;
                    match TaskStatus::from_id(*status_id) {
                        Some(TaskStatus::Queued) => queued = *count,
                        Some(TaskStatus::Running) => running = *count,
                        Some(TaskStatus::Completed) => completed = *count,
                        Some(TaskStatus::Failed) => failed = *count,
                        Some(TaskStatus::Cancelled) => cancelled = *count,
                        Some(TaskStatus::TimedOut) => timed_out = *count,
                        None => {}
                    }
                }
                Ok((
                    total, queued, running, completed, failed, cancelled, timed_out,
                ))
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let rows: Vec<(i16, i64)> = sqlx::query_as(
                    "SELECT task_status_id, COUNT(*) FROM task WHERE env_id = ? GROUP BY task_status_id",
                )
                .bind(env_id)
                .fetch_all(sqlite_pool)
                .await?;

                let mut queued = 0i64;
                let mut running = 0i64;
                let mut completed = 0i64;
                let mut failed = 0i64;
                let mut cancelled = 0i64;
                let mut timed_out = 0i64;
                let mut total = 0i64;
                for (status_id, count) in &rows {
                    total += count;
                    match TaskStatus::from_id(*status_id) {
                        Some(TaskStatus::Queued) => queued = *count,
                        Some(TaskStatus::Running) => running = *count,
                        Some(TaskStatus::Completed) => completed = *count,
                        Some(TaskStatus::Failed) => failed = *count,
                        Some(TaskStatus::Cancelled) => cancelled = *count,
                        Some(TaskStatus::TimedOut) => timed_out = *count,
                        None => {}
                    }
                }
                Ok((
                    total, queued, running, completed, failed, cancelled, timed_out,
                ))
            }
        }
    }

    /// Get tasks by environment, ordered by creation time.
    pub async fn get_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Task>, TaskError> {
        let limit = limit.unwrap_or(50);
        let offset = offset.unwrap_or(0);
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_PG} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.env_id = $1 ORDER BY t.created_at DESC LIMIT $2 OFFSET $3"
                );
                let tasks = sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(env_id)
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(pg_pool)
                    .await?;
                Ok(tasks)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_SQLITE} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.env_id = ? ORDER BY t.created_at DESC LIMIT ? OFFSET ?"
                );
                let tasks = sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(env_id)
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(sqlite_pool)
                    .await?;
                Ok(tasks)
            }
        }
    }

    /// Get filtered tasks by environment with pagination.
    ///
    /// `time_range_cutoff` filters to rows whose `created_at` is at or after
    /// the supplied UTC timestamp. Pass `None` for "all time". The handler
    /// is responsible for translating the user's ISO 8601 `time_range`
    /// query parameter into a cutoff via [`crate::time_range::parse_time_range_cutoff`].
    #[allow(clippy::too_many_arguments)]
    pub async fn get_filtered_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        statuses: Option<&[&str]>,
        task_types: Option<&[&str]>,
        time_range_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        search_term: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Task>, TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let mut where_clauses = vec!["t.env_id = $1".to_string()];
                let mut param_count = 2;

                if time_range_cutoff.is_some() {
                    where_clauses.push(format!("t.created_at >= ${}", param_count));
                    param_count += 1;
                }

                let id_search = IdSearch::parse(search_term);

                if let Some(search) = &id_search
                    && search.uuid().is_some()
                {
                    let b = param_count;
                    where_clauses.push(format!(
                        "(t.task_id = ${} OR t.stream_id = ${} OR t.function_name ILIKE ${} OR t.task_type ILIKE ${} \
                         OR {TASK_ORIGIN_FN_EXPR_PG} ILIKE ${} OR CAST(t.args AS TEXT) ILIKE ${})",
                        b, b + 1, b + 2, b + 3, b + 4, b + 5
                    ));
                    param_count += 6;
                } else if let Some(search) = &id_search
                    && search.is_short_id()
                {
                    let b = param_count;
                    where_clauses.push(format!(
                        "(CAST(t.task_id AS TEXT) ILIKE ${} OR CAST(t.stream_id AS TEXT) ILIKE ${} OR t.function_name ILIKE ${} OR t.task_type ILIKE ${} \
                         OR {TASK_ORIGIN_FN_EXPR_PG} ILIKE ${} OR CAST(t.args AS TEXT) ILIKE ${})",
                        b, b + 1, b + 2, b + 3, b + 4, b + 5
                    ));
                    param_count += 6;
                } else if id_search.is_some() {
                    let b = param_count;
                    where_clauses.push(format!(
                        "(t.function_name ILIKE ${} OR t.task_type ILIKE ${} \
                         OR {TASK_ORIGIN_FN_EXPR_PG} ILIKE ${} OR CAST(t.args AS TEXT) ILIKE ${})",
                        b,
                        b + 1,
                        b + 2,
                        b + 3
                    ));
                    param_count += 4;
                }

                if let Some(task_types) = task_types
                    && !task_types.is_empty()
                {
                    let placeholders = pg_placeholders(param_count, task_types.len());
                    param_count += task_types.len();
                    where_clauses.push(format!("t.task_type IN ({})", placeholders));
                }

                let where_clause = where_clauses.join(" AND ");
                // Only a search needs the origins to find the page.
                let searched = if id_search.is_some() {
                    TASK_ORIGIN_JOIN
                } else {
                    ""
                };
                // Read the newest matches of each status from its own index
                // range, then merge. In one scan over all of them, how many
                // tasks have a status is a guess across environments, and a
                // wrong one reads the whole environment.
                let by_status = status_filter("ts.task_status_id", statuses);
                let page = if let Some(by_status) = &by_status {
                    format!(
                        "SELECT newest.* FROM task_status ts CROSS JOIN LATERAL (\
                         SELECT t.task_id, t.created_at FROM task t {searched} \
                         WHERE {where_clause} AND t.task_status_id = ts.task_status_id \
                         ORDER BY t.created_at DESC, t.task_id DESC LIMIT ${}) newest \
                         WHERE {by_status} \
                         ORDER BY newest.created_at DESC, newest.task_id DESC \
                         LIMIT ${} OFFSET ${}",
                        param_count + 2,
                        param_count,
                        param_count + 1
                    )
                } else {
                    format!(
                        "SELECT t.task_id, t.created_at FROM task t {searched} \
                         WHERE {where_clause} \
                         ORDER BY t.created_at DESC, t.task_id DESC LIMIT ${} OFFSET ${}",
                        param_count,
                        param_count + 1
                    )
                };
                // Whole rows and their origins are read for the page alone, not for
                // every row before it.
                let query = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_PG} FROM ({page}) page \
                     JOIN task t ON t.task_id = page.task_id \
                     JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} ORDER BY page.created_at DESC, page.task_id DESC"
                );

                let mut q =
                    sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(query.as_str())).bind(env_id);

                if let Some(cutoff) = time_range_cutoff {
                    q = q.bind(cutoff);
                }

                if let Some(search) = &id_search
                    && let Some(uuid) = search.uuid()
                {
                    q = q.bind(uuid);
                    q = q.bind(uuid);
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                } else if let Some(search) = &id_search
                    && let Some(suffix_pattern) = search.suffix_pattern()
                {
                    q = q.bind(suffix_pattern);
                    q = q.bind(suffix_pattern);
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                } else if let Some(search) = &id_search {
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                }

                if let Some(task_types) = task_types {
                    for tt in task_types {
                        q = q.bind(*tt);
                    }
                }

                q = q.bind(limit).bind(offset);
                if by_status.is_some() {
                    q = q.bind(limit.saturating_add(offset));
                }
                let tasks = q.fetch_all(pg_pool).await?;
                Ok(tasks)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let mut where_clauses = vec!["t.env_id = ?".to_string()];
                let mut binds: Vec<String> = Vec::new();

                if let Some(cutoff) = time_range_cutoff {
                    where_clauses.push(since_clause("t.created_at"));
                    binds.extend(since_binds(cutoff));
                }

                let id_search = IdSearch::parse(search_term);

                if let Some(search) = &id_search
                    && let Some(uuid) = search.uuid()
                {
                    where_clauses.push(format!(
                        "(LOWER(HEX(t.task_id)) = ? OR LOWER(HEX(t.stream_id)) = ? OR t.function_name LIKE ? OR t.task_type LIKE ? \
                         OR {TASK_ORIGIN_FN_EXPR_SQLITE} LIKE ? OR CAST(t.args AS TEXT) LIKE ?)"
                    ));
                    let uuid_str = uuid.simple().to_string();
                    binds.extend([
                        uuid_str.clone(),
                        uuid_str,
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                    ]);
                } else if let Some(search) = &id_search
                    && let Some(suffix) = search.suffix_pattern()
                {
                    where_clauses.push(format!(
                        "(LOWER(HEX(t.task_id)) LIKE ? OR LOWER(HEX(t.stream_id)) LIKE ? OR t.function_name LIKE ? OR t.task_type LIKE ? \
                         OR {TASK_ORIGIN_FN_EXPR_SQLITE} LIKE ? OR CAST(t.args AS TEXT) LIKE ?)"
                    ));
                    binds.extend([
                        suffix.to_string(),
                        suffix.to_string(),
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                    ]);
                } else if let Some(search) = &id_search {
                    where_clauses.push(format!(
                        "(t.function_name LIKE ? OR t.task_type LIKE ? \
                         OR {TASK_ORIGIN_FN_EXPR_SQLITE} LIKE ? OR CAST(t.args AS TEXT) LIKE ?)"
                    ));
                    binds.extend([
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                    ]);
                }

                where_clauses.extend(status_filter("t.task_status_id", statuses));

                if let Some(task_types) = task_types
                    && !task_types.is_empty()
                {
                    let placeholders = sqlite_placeholders(task_types.len());
                    where_clauses.push(format!("t.task_type IN ({})", placeholders));
                    for tt in task_types {
                        binds.push(tt.to_string());
                    }
                }

                let where_clause = where_clauses.join(" AND ");
                let query = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_SQLITE} FROM task t \
                     JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} \
                     WHERE {} ORDER BY t.created_at DESC, t.rowid LIMIT ? OFFSET ?",
                    where_clause
                );

                let mut q =
                    sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(query.as_str())).bind(env_id);
                for b in &binds {
                    q = q.bind(b);
                }
                q = q.bind(limit).bind(offset);
                let tasks = q.fetch_all(sqlite_pool).await?;
                Ok(tasks)
            }
        }
    }

    /// Count filtered tasks by environment (for pagination).
    ///
    /// See [`Self::get_filtered_by_env`] for the meaning of `time_range_cutoff`.
    #[allow(clippy::too_many_arguments)]
    pub async fn get_filtered_count_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        statuses: Option<&[&str]>,
        task_types: Option<&[&str]>,
        time_range_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        search_term: Option<&str>,
    ) -> Result<i64, TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let mut where_clauses = vec!["t.env_id = $1".to_string()];
                let mut param_count = 2;

                if time_range_cutoff.is_some() {
                    where_clauses.push(format!("t.created_at >= ${}", param_count));
                    param_count += 1;
                }

                let id_search = IdSearch::parse(search_term);

                if let Some(search) = &id_search
                    && search.uuid().is_some()
                {
                    let b = param_count;
                    where_clauses.push(format!(
                        "(t.task_id = ${} OR t.stream_id = ${} OR t.function_name ILIKE ${} OR t.task_type ILIKE ${} \
                         OR {TASK_ORIGIN_FN_EXPR_PG} ILIKE ${} OR CAST(t.args AS TEXT) ILIKE ${})",
                        b, b + 1, b + 2, b + 3, b + 4, b + 5
                    ));
                    param_count += 6;
                } else if let Some(search) = &id_search
                    && search.is_short_id()
                {
                    let b = param_count;
                    where_clauses.push(format!(
                        "(CAST(t.task_id AS TEXT) ILIKE ${} OR CAST(t.stream_id AS TEXT) ILIKE ${} OR t.function_name ILIKE ${} OR t.task_type ILIKE ${} \
                         OR {TASK_ORIGIN_FN_EXPR_PG} ILIKE ${} OR CAST(t.args AS TEXT) ILIKE ${})",
                        b, b + 1, b + 2, b + 3, b + 4, b + 5
                    ));
                    param_count += 6;
                } else if id_search.is_some() {
                    let b = param_count;
                    where_clauses.push(format!(
                        "(t.function_name ILIKE ${} OR t.task_type ILIKE ${} \
                         OR {TASK_ORIGIN_FN_EXPR_PG} ILIKE ${} OR CAST(t.args AS TEXT) ILIKE ${})",
                        b,
                        b + 1,
                        b + 2,
                        b + 3
                    ));
                    param_count += 4;
                }

                where_clauses.extend(status_filter("t.task_status_id", statuses));

                if let Some(task_types) = task_types
                    && !task_types.is_empty()
                {
                    let placeholders = pg_placeholders(param_count, task_types.len());
                    where_clauses.push(format!("t.task_type IN ({})", placeholders));
                }

                let where_clause = where_clauses.join(" AND ");
                let origin_join = if id_search.is_some() {
                    TASK_ORIGIN_JOIN
                } else {
                    ""
                };
                let query = format!(
                    "SELECT COUNT(*)::bigint FROM task t \
                     {origin_join} \
                     WHERE {}",
                    where_clause
                );

                let mut q =
                    sqlx::query_as::<_, (i64,)>(sqlx::AssertSqlSafe(query.as_str())).bind(env_id);

                if let Some(cutoff) = time_range_cutoff {
                    q = q.bind(cutoff);
                }

                if let Some(search) = &id_search
                    && let Some(uuid) = search.uuid()
                {
                    q = q.bind(uuid);
                    q = q.bind(uuid);
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                } else if let Some(search) = &id_search
                    && let Some(suffix_pattern) = search.suffix_pattern()
                {
                    q = q.bind(suffix_pattern);
                    q = q.bind(suffix_pattern);
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                } else if let Some(search) = &id_search {
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                    q = q.bind(search.text_pattern());
                }

                if let Some(task_types) = task_types {
                    for tt in task_types {
                        q = q.bind(*tt);
                    }
                }

                let row = q.fetch_one(pg_pool).await?;
                Ok(row.0)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let mut where_clauses = vec!["t.env_id = ?".to_string()];
                let mut binds: Vec<String> = Vec::new();

                if let Some(cutoff) = time_range_cutoff {
                    where_clauses.push(since_clause("t.created_at"));
                    binds.extend(since_binds(cutoff));
                }

                let id_search = IdSearch::parse(search_term);

                if let Some(search) = &id_search
                    && let Some(uuid) = search.uuid()
                {
                    where_clauses.push(format!(
                        "(LOWER(HEX(t.task_id)) = ? OR LOWER(HEX(t.stream_id)) = ? OR t.function_name LIKE ? OR t.task_type LIKE ? \
                         OR {TASK_ORIGIN_FN_EXPR_SQLITE} LIKE ? OR CAST(t.args AS TEXT) LIKE ?)"
                    ));
                    let uuid_str = uuid.simple().to_string();
                    binds.extend([
                        uuid_str.clone(),
                        uuid_str,
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                    ]);
                } else if let Some(search) = &id_search
                    && let Some(suffix) = search.suffix_pattern()
                {
                    where_clauses.push(format!(
                        "(LOWER(HEX(t.task_id)) LIKE ? OR LOWER(HEX(t.stream_id)) LIKE ? OR t.function_name LIKE ? OR t.task_type LIKE ? \
                         OR {TASK_ORIGIN_FN_EXPR_SQLITE} LIKE ? OR CAST(t.args AS TEXT) LIKE ?)"
                    ));
                    binds.extend([
                        suffix.to_string(),
                        suffix.to_string(),
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                    ]);
                } else if let Some(search) = &id_search {
                    where_clauses.push(format!(
                        "(t.function_name LIKE ? OR t.task_type LIKE ? \
                         OR {TASK_ORIGIN_FN_EXPR_SQLITE} LIKE ? OR CAST(t.args AS TEXT) LIKE ?)"
                    ));
                    binds.extend([
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                        search.text_pattern().to_string(),
                    ]);
                }

                where_clauses.extend(status_filter("t.task_status_id", statuses));

                if let Some(task_types) = task_types
                    && !task_types.is_empty()
                {
                    let placeholders = sqlite_placeholders(task_types.len());
                    where_clauses.push(format!("t.task_type IN ({})", placeholders));
                    for tt in task_types {
                        binds.push(tt.to_string());
                    }
                }

                let where_clause = where_clauses.join(" AND ");
                let origin_join = if id_search.is_some() {
                    TASK_ORIGIN_JOIN
                } else {
                    ""
                };
                let query = format!(
                    "SELECT COUNT(*) FROM task t \
                     {origin_join} \
                     WHERE {}",
                    where_clause
                );

                let mut q =
                    sqlx::query_as::<_, (i64,)>(sqlx::AssertSqlSafe(query.as_str())).bind(env_id);
                for b in &binds {
                    q = q.bind(b);
                }
                let row = q.fetch_one(sqlite_pool).await?;
                Ok(row.0)
            }
        }
    }

    /// Set worker_id and initial heartbeat when a task starts running.
    pub async fn set_worker(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        worker_id: &str,
    ) -> Result<bool, TaskError> {
        let now = Utc::now();
        let rows_affected = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    // Heartbeat from the database clock (see `heartbeat`).
                    "UPDATE task SET worker_id = $1, last_heartbeat_at = NOW() WHERE task_id = $2 AND task_status_id = $3",
                )
                .bind(worker_id)
                .bind(task_id)
                .bind(TaskStatus::Running.as_id())
                .execute(pg_pool)
                .await?
                .rows_affected()
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query(
                    "UPDATE task SET worker_id = ?, last_heartbeat_at = ? WHERE task_id = ? AND task_status_id = ?",
                )
                .bind(worker_id)
                .bind(now)
                .bind(task_id)
                .bind(TaskStatus::Running.as_id())
                .execute(sqlite_pool)
                .await?
                .rows_affected()
            }
        };
        Ok(rows_affected == 1)
    }

    /// Release ownership of a task whose terminal state could not be
    /// persisted. Aging the heartbeat lets the next zombie-reaper pass
    /// reconcile it, and clearing ownership prevents this live worker's batch
    /// heartbeat from keeping the row in `running` after execution has ended.
    ///
    /// `expected_worker` is an ownership fence: the release only applies
    /// while the row is still owned by that worker, so a stale release can
    /// never strip ownership from a task another worker has since claimed.
    /// Returns true when the row was released.
    pub async fn release_worker(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        expected_worker: &str,
    ) -> Result<bool, TaskError> {
        let running_id = TaskStatus::Running.as_id();
        let stale_heartbeat = Utc::now() - chrono::Duration::days(1);
        let rows_affected = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "UPDATE task SET worker_id = NULL, last_heartbeat_at = $1 WHERE task_id = $2 AND task_status_id = $3 AND worker_id = $4",
                )
                .bind(stale_heartbeat)
                .bind(task_id)
                .bind(running_id)
                .bind(expected_worker)
                .execute(pg_pool)
                .await?
                .rows_affected()
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query(
                    "UPDATE task SET worker_id = NULL, last_heartbeat_at = ? WHERE task_id = ? AND task_status_id = ? AND worker_id = ?",
                )
                .bind(stale_heartbeat)
                .bind(task_id)
                .bind(running_id)
                .bind(expected_worker)
                .execute(sqlite_pool)
                .await?
                .rows_affected()
            }
        };
        Ok(rows_affected == 1)
    }

    /// Batch-update heartbeats for all tasks owned by this worker that are still running.
    ///
    /// The heartbeat is stamped with the database clock, the same clock
    /// `find_zombie_tasks` and `fail_stale_running` compare it against, so a
    /// worker whose own clock runs behind cannot age its rows into zombies.
    pub async fn heartbeat(
        db: &crate::db::DatabasePool,
        worker_id: &str,
    ) -> Result<u64, TaskError> {
        let running_id = TaskStatus::Running.as_id();
        let rows = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "UPDATE task SET last_heartbeat_at = NOW() WHERE worker_id = $1 AND task_status_id = $2",
                )
                .bind(worker_id)
                .bind(running_id)
                .execute(pg_pool)
                .await?
                .rows_affected()
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                // RFC 3339, the text form sqlx writes for a bound `DateTime<Utc>`.
                sqlx::query(
                    "UPDATE task SET last_heartbeat_at = strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now') WHERE worker_id = ? AND task_status_id = ?",
                )
                .bind(worker_id)
                .bind(running_id)
                .execute(sqlite_pool)
                .await?
                .rows_affected()
            }
        };
        Ok(rows)
    }

    /// Set the container_id for a container task (Phase 2 adoption).
    pub async fn set_container_id(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        container_id: &str,
    ) -> Result<(), TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query("UPDATE task SET container_id = $1 WHERE task_id = $2")
                    .bind(container_id)
                    .bind(task_id)
                    .execute(pg_pool)
                    .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query("UPDATE task SET container_id = ? WHERE task_id = ?")
                    .bind(container_id)
                    .bind(task_id)
                    .execute(sqlite_pool)
                    .await?;
            }
        }
        Ok(())
    }

    /// Find zombie tasks: running tasks whose heartbeat is older than the threshold.
    /// These are tasks whose worker crashed or was killed without graceful shutdown.
    pub async fn find_zombie_tasks(
        db: &crate::db::DatabasePool,
        stale_threshold_secs: i64,
    ) -> Result<Vec<Task>, TaskError> {
        let running_id = TaskStatus::Running.as_id();
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let tasks = crate::db::collect_decodable(
                    sqlx::query_as::<_, Task>(
                        r#"SELECT t.*, ts.name as status
                       FROM task t
                       JOIN task_status ts ON t.task_status_id = ts.task_status_id
                       WHERE t.task_status_id = $1
                         AND t.last_heartbeat_at IS NOT NULL
                         AND t.last_heartbeat_at < NOW() - ($2 || ' seconds')::interval"#,
                    )
                    .bind(running_id)
                    .bind(stale_threshold_secs.to_string())
                    .fetch(pg_pool),
                )
                .await?;
                Ok(tasks)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let tasks = crate::db::collect_decodable(
                    sqlx::query_as::<_, Task>(
                        r#"SELECT t.*, ts.name as status
                       FROM task t
                       JOIN task_status ts ON t.task_status_id = ts.task_status_id
                       WHERE t.task_status_id = ?
                         AND t.last_heartbeat_at IS NOT NULL
                         AND julianday(t.last_heartbeat_at) < julianday('now', '-' || ? || ' seconds')"#,
                    )
                    .bind(running_id)
                    .bind(stale_threshold_secs.to_string())
                    .fetch(sqlite_pool),
                )
                .await?;
                Ok(tasks)
            }
        }
    }

    /// Fail a `running` task only while it is still the zombie a reaper pass
    /// observed: still owned by `observed_worker` and still stale by the
    /// database clock at write time (the predicates of `find_zombie_tasks`
    /// and `find_running_without_heartbeat`, repeated in the UPDATE).
    ///
    /// The reaper lists candidates and then awaits per-task work, and a
    /// candidate's worker may only have been cut off from the database for a
    /// while. A heartbeat, an adoption (`set_worker`) or a terminal write that
    /// lands in between makes this affect zero rows, so a live task is never
    /// failed out from under its worker. Returns true when the row was failed.
    pub async fn fail_stale_running(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        observed_worker: Option<&str>,
        stale_threshold_secs: i64,
        error: Option<&serde_json::Value>,
    ) -> Result<bool, TaskError> {
        let rows_affected = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::fail_stale_running_pg(
                    pg_pool,
                    task_id,
                    observed_worker,
                    stale_threshold_secs,
                    error,
                )
                .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::fail_stale_running_sqlite(
                    sqlite_pool,
                    task_id,
                    observed_worker,
                    stale_threshold_secs,
                    error,
                )
                .await?
            }
        };
        Ok(rows_affected == 1)
    }

    /// [`Task::fail_stale_running`] plus the retry the zombie's `retry` policy
    /// still owes, in one transaction: the retry row is inserted only if the
    /// fenced update applied, and both commit together. A candidate that is
    /// no longer the observed zombie gets neither. See
    /// [`Task::complete_with_retry`] for the rest of the contract.
    pub async fn fail_stale_running_with_retry(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        observed_worker: Option<&str>,
        stale_threshold_secs: i64,
        error: Option<&serde_json::Value>,
        retry_task_id: &Uuid,
    ) -> Result<FailureWrite, TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pool) => {
                let mut tx = pool.begin().await?;
                let Some(due) = Self::lock_for_policy_retry_pg(&mut tx, task_id).await? else {
                    tx.rollback().await?;
                    return Ok(FailureWrite::NOT_APPLIED);
                };
                let rows_affected = Self::fail_stale_running_pg(
                    &mut *tx,
                    task_id,
                    observed_worker,
                    stale_threshold_secs,
                    error,
                )
                .await?;
                if rows_affected != 1 {
                    tx.rollback().await?;
                    return Ok(FailureWrite::NOT_APPLIED);
                }
                let retry = match due {
                    Some(due) => {
                        Self::insert_policy_retry_pg(&mut tx, task_id, retry_task_id, due).await?
                    }
                    None => None,
                };
                tx.commit().await?;
                Ok(FailureWrite {
                    applied: true,
                    retry,
                })
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                // Reads before writing, so take the writer lock up front.
                let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
                let Some(due) = Self::read_for_policy_retry_sqlite(&mut tx, task_id).await? else {
                    tx.rollback().await?;
                    return Ok(FailureWrite::NOT_APPLIED);
                };
                let rows_affected = Self::fail_stale_running_sqlite(
                    &mut *tx,
                    task_id,
                    observed_worker,
                    stale_threshold_secs,
                    error,
                )
                .await?;
                if rows_affected != 1 {
                    tx.rollback().await?;
                    return Ok(FailureWrite::NOT_APPLIED);
                }
                let retry = match due {
                    Some(due) => {
                        Self::insert_policy_retry_sqlite(&mut tx, task_id, retry_task_id, due)
                            .await?
                    }
                    None => None,
                };
                tx.commit().await?;
                Ok(FailureWrite {
                    applied: true,
                    retry,
                })
            }
        }
    }

    async fn fail_stale_running_pg<'e, E>(
        executor: E,
        task_id: &Uuid,
        observed_worker: Option<&str>,
        stale_threshold_secs: i64,
        error: Option<&serde_json::Value>,
    ) -> Result<u64, sqlx::Error>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        Ok(sqlx::query(
            r#"UPDATE task SET
                        task_status_id = $1,
                        stop_time = $2,
                        duration_ms = EXTRACT(EPOCH FROM ($2 - start_time)) * 1000,
                        result = $3
                    WHERE task_id = $4
                      AND task_status_id = $5
                      AND worker_id IS NOT DISTINCT FROM $6::text
                      AND ((last_heartbeat_at IS NOT NULL
                            AND last_heartbeat_at < NOW() - ($7 || ' seconds')::interval)
                        OR (last_heartbeat_at IS NULL
                            AND start_time < NOW() - interval '5 minutes'))"#,
        )
        .bind(TaskStatus::Failed.as_id())
        .bind(Utc::now())
        .bind(error)
        .bind(task_id)
        .bind(TaskStatus::Running.as_id())
        .bind(observed_worker)
        .bind(stale_threshold_secs.to_string())
        .execute(executor)
        .await?
        .rows_affected())
    }

    async fn fail_stale_running_sqlite<'e, E>(
        executor: E,
        task_id: &Uuid,
        observed_worker: Option<&str>,
        stale_threshold_secs: i64,
        error: Option<&serde_json::Value>,
    ) -> Result<u64, sqlx::Error>
    where
        E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
    {
        let error_str = error.map(|e| serde_json::to_string(e).unwrap_or_default());
        Ok(sqlx::query(
            r#"UPDATE task SET
                        task_status_id = ?1,
                        stop_time = ?2,
                        duration_ms = CAST((julianday(?2) - julianday(start_time)) * 86400000 AS INTEGER),
                        result = ?3
                    WHERE task_id = ?4
                      AND task_status_id = ?5
                      AND worker_id IS ?6
                      AND ((last_heartbeat_at IS NOT NULL
                            AND julianday(last_heartbeat_at) < julianday('now', '-' || ?7 || ' seconds'))
                        OR (last_heartbeat_at IS NULL
                            AND julianday(start_time) < julianday('now', '-5 minutes')))"#,
        )
        .bind(TaskStatus::Failed.as_id())
        .bind(Utc::now())
        .bind(error_str)
        .bind(task_id)
        .bind(TaskStatus::Running.as_id())
        .bind(observed_worker)
        .bind(stale_threshold_secs.to_string())
        .execute(executor)
        .await?
        .rows_affected())
    }

    /// Save checkpoint data for a task (application-level state persistence).
    /// Stores serialized data in the `info` JSONB column.
    pub async fn set_checkpoint(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        checkpoint: &serde_json::Value,
    ) -> Result<(), TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query("UPDATE task SET info = $1 WHERE task_id = $2")
                    .bind(checkpoint)
                    .bind(task_id)
                    .execute(pg_pool)
                    .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let json_str = serde_json::to_string(checkpoint).unwrap_or_default();
                sqlx::query("UPDATE task SET info = ? WHERE task_id = ?")
                    .bind(json_str)
                    .bind(task_id)
                    .execute(sqlite_pool)
                    .await?;
            }
        }
        Ok(())
    }

    /// Retrieve checkpoint data for a task in `env_id`.
    pub async fn get_checkpoint(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        env_id: &Uuid,
    ) -> Result<Option<serde_json::Value>, TaskError> {
        let task = Self::get_in_env(db, task_id, env_id).await?;
        Ok(task.info)
    }

    /// The newest retry of `parent_task_id` in `env_id`, if one exists.
    ///
    /// A retry is a new row with a new id, so callers holding the parent's id
    /// (`::hot::task/await`, `cancel`, `send`) use this to follow the lineage.
    pub async fn get_retry_child(
        db: &crate::db::DatabasePool,
        parent_task_id: &Uuid,
        env_id: &Uuid,
    ) -> Result<Option<Task>, TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_PG} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.parent_task_id = $1 AND t.env_id = $2 \
                     ORDER BY t.created_at DESC, t.task_id DESC LIMIT 1"
                );
                Ok(sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(parent_task_id)
                    .bind(env_id)
                    .fetch_optional(pg_pool)
                    .await?)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let q = format!(
                    "SELECT t.*, ts.name as status, {TASK_ORIGIN_FN_SQLITE} \
                     FROM task t JOIN task_status ts ON t.task_status_id = ts.task_status_id \
                     {TASK_ORIGIN_JOIN} WHERE t.parent_task_id = ? AND t.env_id = ? \
                     ORDER BY t.created_at DESC, t.task_id DESC LIMIT 1"
                );
                Ok(sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(q.as_str()))
                    .bind(parent_task_id)
                    .bind(env_id)
                    .fetch_optional(sqlite_pool)
                    .await?)
            }
        }
    }

    /// Replace task observability timing without touching application
    /// checkpoint state in `info`.
    pub async fn set_timing(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        timing: &serde_json::Value,
    ) -> Result<(), TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query("UPDATE task SET timing = $1 WHERE task_id = $2")
                    .bind(timing)
                    .bind(task_id)
                    .execute(pg_pool)
                    .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query("UPDATE task SET timing = ? WHERE task_id = ?")
                    .bind(timing.to_string())
                    .bind(task_id)
                    .execute(sqlite_pool)
                    .await?;
            }
        }
        Ok(())
    }

    /// Atomically apply a shallow timing patch. This intentionally matches
    /// PostgreSQL JSONB `||` semantics on SQLite.
    pub async fn merge_timing(
        db: &crate::db::DatabasePool,
        task_id: &Uuid,
        patch: &serde_json::Value,
    ) -> Result<(), TaskError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "UPDATE task
                     SET timing = COALESCE(timing, '{}'::jsonb) || $2
                     WHERE task_id = $1",
                )
                .bind(task_id)
                .bind(patch)
                .execute(pg_pool)
                .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query(
                    "WITH patch AS (
                         SELECT key, value, type FROM json_each(?1)
                     ),
                     existing AS (
                         SELECT old.key, old.value, old.type
                         FROM task, json_each(COALESCE(task.timing, '{}')) AS old
                         WHERE task.task_id = ?2
                           AND old.key NOT IN (SELECT key FROM patch)
                     ),
                     merged AS (
                         SELECT * FROM existing
                         UNION ALL
                         SELECT * FROM patch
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
                         ) AS value
                         FROM merged
                     )
                     UPDATE task
                     SET timing = (SELECT value FROM replacement)
                     WHERE task_id = ?2",
                )
                .bind(patch.to_string())
                .bind(task_id)
                .execute(sqlite_pool)
                .await?;
            }
        }
        Ok(())
    }

    /// Find running tasks that have no heartbeat at all (legacy rows or pre-heartbeat tasks).
    /// These are tasks created before the heartbeat system was added.
    pub async fn find_running_without_heartbeat(
        db: &crate::db::DatabasePool,
    ) -> Result<Vec<Task>, TaskError> {
        let running_id = TaskStatus::Running.as_id();
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let tasks = crate::db::collect_decodable(
                    sqlx::query_as::<_, Task>(
                        r#"SELECT t.*, ts.name as status
                       FROM task t
                       JOIN task_status ts ON t.task_status_id = ts.task_status_id
                       WHERE t.task_status_id = $1
                         AND t.last_heartbeat_at IS NULL
                         AND t.start_time < NOW() - interval '5 minutes'"#,
                    )
                    .bind(running_id)
                    .fetch(pg_pool),
                )
                .await?;
                Ok(tasks)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let tasks = crate::db::collect_decodable(
                    sqlx::query_as::<_, Task>(
                        r#"SELECT t.*, ts.name as status
                       FROM task t
                       JOIN task_status ts ON t.task_status_id = ts.task_status_id
                       WHERE t.task_status_id = ?
                         AND t.last_heartbeat_at IS NULL
                         AND julianday(t.start_time) < julianday('now', '-5 minutes')"#,
                    )
                    .bind(running_id)
                    .fetch(sqlite_pool),
                )
                .await?;
                Ok(tasks)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_task_version_changes_when_its_outcome_does() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let id = Uuid::now_v7();
        Task::insert(
            &db,
            &id,
            &data.env_id,
            &data.stream_id,
            &data.build_id,
            None,
            "::demo/work",
            None,
            None,
            "code",
            60_000,
            None,
        )
        .await
        .unwrap();
        let before = TaskVersion::from(&Task::get(&db, &id).await.unwrap());
        assert_eq!(Task::get_version(&db, &id).await.unwrap(), before);
        Task::set_run_id(&db, &id, &data.run_id).await.unwrap();
        let linked = Task::get_version(&db, &id).await.unwrap();
        assert_ne!(linked, before);
        assert!(
            Task::complete(&db, &id, &TaskStatus::Failed, None, None, None)
                .await
                .unwrap()
        );
        let after = Task::get_version(&db, &id).await.unwrap();
        assert_ne!(after, linked);
        assert_eq!(
            TaskVersion::from(&Task::get(&db, &id).await.unwrap()),
            after
        );
        assert!(matches!(
            Task::get_version(&db, &Uuid::now_v7()).await,
            Err(TaskError::NotFound)
        ));
    }
    use std::str::FromStr;

    fn test_ids() -> (Uuid, Uuid, Uuid, Uuid, Uuid, Uuid) {
        (
            Uuid::now_v7(), // task_id
            Uuid::now_v7(), // env_id
            Uuid::now_v7(), // stream_id
            Uuid::now_v7(), // build_id
            Uuid::now_v7(), // run_id
            Uuid::now_v7(), // user_id
        )
    }

    // -----------------------------------------------------------------------
    // TaskStatus conversion tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_task_status_as_id_round_trip() {
        let statuses = vec![
            (TaskStatus::Queued, 1, "queued"),
            (TaskStatus::Running, 2, "running"),
            (TaskStatus::Completed, 3, "completed"),
            (TaskStatus::Failed, 4, "failed"),
            (TaskStatus::Cancelled, 5, "cancelled"),
            (TaskStatus::TimedOut, 6, "timed_out"),
        ];
        for (status, expected_id, expected_str) in statuses {
            assert_eq!(status.as_id(), expected_id);
            assert_eq!(status.as_str(), expected_str);
            assert_eq!(TaskStatus::from_id(expected_id), Some(status.clone()));
            assert_eq!(format!("{}", status), expected_str);
            assert_eq!(TaskStatus::from_str(expected_str).unwrap(), status);
        }
    }

    #[test]
    fn test_task_status_from_id_invalid() {
        assert!(TaskStatus::from_id(0).is_none());
        assert!(TaskStatus::from_id(7).is_none());
        assert!(TaskStatus::from_id(-1).is_none());
    }

    #[test]
    fn test_task_status_from_str_invalid() {
        assert!(TaskStatus::from_str("bogus").is_err());
        assert!(TaskStatus::from_str("").is_err());
    }

    // -----------------------------------------------------------------------
    // CRUD tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn reconciler_skips_corrupt_task_args_and_rejects_deep_writes() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let bad = Uuid::now_v7();
        let good = Uuid::now_v7();
        for id in [bad, good] {
            Task::insert(
                &db,
                &id,
                &data.env_id,
                &data.stream_id,
                &data.build_id,
                None,
                "::app/work",
                Some(&serde_json::json!([])),
                None,
                "code",
                60000,
                None,
            )
            .await
            .unwrap();
        }
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE task SET args=? WHERE task_id=?")
            .bind(format!("{}0{}", "[".repeat(200), "]".repeat(200)))
            .bind(bad)
            .execute(pool)
            .await
            .unwrap();
        let now = Utc::now();
        let tasks = Task::get_stale_queued(&db, now + chrono::Duration::minutes(1), now, 100)
            .await
            .unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].task_id, good);
        sqlx::query("UPDATE task SET task_status_id=2,start_time=datetime('now','-10 minutes'),last_heartbeat_at=NULL WHERE task_id IN (?,?)")
            .bind(bad).bind(good).execute(pool).await.unwrap();
        let legacy = Task::find_running_without_heartbeat(&db).await.unwrap();
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].task_id, good);
        let deep = (0..130).fold(serde_json::json!(0), |value, _| serde_json::json!([value]));
        assert!(
            Task::insert(
                &db,
                &Uuid::now_v7(),
                &data.env_id,
                &data.stream_id,
                &data.build_id,
                None,
                "::app/work",
                Some(&deep),
                None,
                "code",
                60000,
                None
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn test_insert_and_get() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, run_id, user_id) = test_ids();
        let args = serde_json::json!({"key": "value"});

        Task::insert(
            &db,
            &task_id,
            &env_id,
            &stream_id,
            &build_id,
            Some(&run_id),
            "::app/my-task",
            Some(&args),
            None,
            "code",
            60_000,
            Some(&user_id),
        )
        .await
        .unwrap();

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.task_id, task_id);
        assert_eq!(task.env_id, env_id);
        assert_eq!(task.stream_id, stream_id);
        assert_eq!(task.build_id, build_id);
        assert_eq!(task.origin_run_id, Some(run_id));
        assert_eq!(task.task_status_id, TaskStatus::Queued.as_id());
        assert_eq!(task.status, "queued");
        assert_eq!(task.function_name, "::app/my-task");
        assert_eq!(task.task_type, "code");
        assert_eq!(task.timeout_ms, 60_000);
        assert_eq!(task.by_user_id, Some(user_id));
        assert!(task.start_time.is_none());
        assert!(task.stop_time.is_none());
        assert!(task.duration_ms.is_none());
        assert!(task.result.is_none());
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db should return SQLite");
        };
        let raw_created_at: String =
            sqlx::query_scalar("SELECT created_at FROM task WHERE task_id = ?")
                .bind(task_id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert!(
            raw_created_at.contains('.'),
            "task creation timestamp should retain sub-second precision: {raw_created_at}"
        );
    }

    #[tokio::test]
    async fn test_task_timing_is_separate_and_shallow_merged() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();
        Task::insert(
            &db,
            &task_id,
            &env_id,
            &stream_id,
            &build_id,
            None,
            "::app/timed",
            None,
            None,
            "code",
            60_000,
            None,
        )
        .await
        .unwrap();

        Task::set_timing(
            &db,
            &task_id,
            &serde_json::json!({
                "queue_wait_ms": 7,
                "nested": {"before": true}
            }),
        )
        .await
        .unwrap();
        Task::merge_timing(
            &db,
            &task_id,
            &serde_json::json!({
                "nested": {"after": true},
                "execution_ms": 11
            }),
        )
        .await
        .unwrap();

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(
            task.timing,
            Some(serde_json::json!({
                "queue_wait_ms": 7,
                "nested": {"after": true},
                "execution_ms": 11
            }))
        );
        assert!(task.info.is_none());
    }

    #[tokio::test]
    async fn test_insert_minimal() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db,
            &task_id,
            &env_id,
            &stream_id,
            &build_id,
            None,
            "::app/simple",
            None,
            None,
            "code",
            1_800_000,
            None,
        )
        .await
        .unwrap();

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.origin_run_id, None);
        assert!(task.args.is_none());
        assert_eq!(task.by_user_id, None);
    }

    #[tokio::test]
    async fn test_get_stale_queued_throttles_by_next_retry_at() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let (task_id, env_id, stream_id, build_id) =
            (Uuid::now_v7(), data.env_id, data.stream_id, data.build_id);
        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();

        let now = Utc::now();
        let stale_created_at = now - chrono::Duration::minutes(5);
        if let crate::db::DatabasePool::Sqlite(pool) = &db {
            sqlx::query("UPDATE task SET created_at = ? WHERE task_id = ?")
                .bind(stale_created_at)
                .bind(task_id)
                .execute(pool)
                .await
                .unwrap();
        }

        let stale = Task::get_stale_queued(&db, now - chrono::Duration::minutes(1), now, 10)
            .await
            .unwrap();
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].task_id, task_id);

        let next_check_at = now + chrono::Duration::minutes(1);
        Task::defer_queued_reconcile(&db, &task_id, next_check_at)
            .await
            .unwrap();
        let throttled = Task::get_stale_queued(&db, now - chrono::Duration::minutes(1), now, 10)
            .await
            .unwrap();
        assert!(throttled.is_empty());

        let due_again = Task::get_stale_queued(
            &db,
            now - chrono::Duration::minutes(1),
            now + chrono::Duration::minutes(2),
            10,
        )
        .await
        .unwrap();
        assert_eq!(due_again.len(), 1);
        assert_eq!(due_again[0].task_id, task_id);
    }

    #[tokio::test]
    async fn test_mark_running() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();

        assert!(Task::mark_running(&db, &task_id).await.unwrap());

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.status, "running");
        assert_eq!(task.task_status_id, TaskStatus::Running.as_id());
        assert!(task.start_time.is_some());
    }

    #[tokio::test]
    async fn test_complete_success() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();

        assert!(Task::mark_running(&db, &task_id).await.unwrap());

        // Small delay to ensure measurable duration
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let result = serde_json::json!({"output": "done"});
        assert!(
            Task::complete(
                &db,
                &task_id,
                &TaskStatus::Completed,
                Some(&result),
                None,
                None
            )
            .await
            .unwrap()
        );

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.status, "completed");
        assert_eq!(task.task_status_id, TaskStatus::Completed.as_id());
        assert!(task.stop_time.is_some());
        assert!(task.duration_ms.is_some());
        assert!(task.duration_ms.unwrap() >= 0);
    }

    #[tokio::test]
    async fn test_complete_duration_override_persists_verbatim() {
        // `start_time` is stamped at claim, so the default stop-start
        // duration covers worker-side setup and teardown too. A caller that
        // measured the billable window itself (container tasks) passes it
        // as `duration_ms_override` and the row must store it verbatim.
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();
        assert!(Task::mark_running(&db, &task_id).await.unwrap());

        // Accrue a real claim-to-persist gap so the stop-start computation
        // could not coincidentally equal the override.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let result = serde_json::json!({"exit-code": 0});
        assert!(
            Task::complete(
                &db,
                &task_id,
                &TaskStatus::Completed,
                Some(&result),
                Some(543_210),
                None,
            )
            .await
            .unwrap()
        );

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.task_status_id, TaskStatus::Completed.as_id());
        assert!(task.stop_time.is_some());
        assert_eq!(
            task.duration_ms,
            Some(543_210),
            "an explicit override must be persisted verbatim, not the \
             stop-start computation"
        );
        assert_eq!(task.result.unwrap(), result, "result payload unaffected");
    }

    #[tokio::test]
    async fn test_complete_without_override_keeps_stop_start_duration() {
        // `None` must preserve the historical behavior: duration_ms is the
        // stop-start computation from the claim-stamped start_time.
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();
        assert!(Task::mark_running(&db, &task_id).await.unwrap());
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        assert!(
            Task::complete(&db, &task_id, &TaskStatus::Completed, None, None, None)
                .await
                .unwrap()
        );

        let task = Task::get(&db, &task_id).await.unwrap();
        let duration = task
            .duration_ms
            .expect("stop-start duration must still be computed when no override is given");
        let start_time = task
            .start_time
            .expect("mark_running must persist the task start time");
        let stop_time = task
            .stop_time
            .expect("complete must persist the task stop time");
        let expected_duration = stop_time
            .signed_duration_since(start_time)
            .num_milliseconds();

        // SQLite computes this through floating-point julianday values before
        // truncating to an integer. It can therefore land one millisecond
        // below Chrono's calculation from the persisted timestamps.
        assert!(
            (duration - expected_duration).abs() <= 1,
            "duration must match stop_time - start_time within database rounding \
             (got {duration}, expected {expected_duration})"
        );
    }

    #[tokio::test]
    async fn test_claim_for_worker_sets_running_state_and_owner_together() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();

        assert!(
            Task::claim_for_worker(&db, &task_id, "worker-atomic")
                .await
                .unwrap()
        );
        assert!(
            !Task::claim_for_worker(&db, &task_id, "worker-late")
                .await
                .unwrap()
        );

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.task_status_id, TaskStatus::Running.as_id());
        assert_eq!(task.worker_id.as_deref(), Some("worker-atomic"));
        assert!(task.start_time.is_some());
        assert!(task.last_heartbeat_at.is_some());
    }

    #[tokio::test]
    async fn test_complete_does_not_overwrite_terminal_status() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();
        assert!(Task::mark_running(&db, &task_id).await.unwrap());

        let first = serde_json::json!({"output": "done"});
        assert!(
            Task::complete(
                &db,
                &task_id,
                &TaskStatus::Completed,
                Some(&first),
                None,
                None
            )
            .await
            .unwrap()
        );

        let stale = serde_json::json!({"error": "late stale write"});
        assert!(
            !Task::complete(&db, &task_id, &TaskStatus::Failed, Some(&stale), None, None)
                .await
                .unwrap()
        );

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.status, "completed");
        assert_eq!(task.task_status_id, TaskStatus::Completed.as_id());
        assert_eq!(task.result.unwrap(), first);
    }

    #[tokio::test]
    async fn test_complete_failed() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();
        Task::mark_running(&db, &task_id).await.unwrap();

        let error = serde_json::json!({"error": "something broke"});
        Task::complete(&db, &task_id, &TaskStatus::Failed, Some(&error), None, None)
            .await
            .unwrap();

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.status, "failed");
        assert!(task.stop_time.is_some());
    }

    #[tokio::test]
    async fn test_cancelled_task_cannot_be_claimed_or_completed() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();
        assert!(Task::cancel(&db, &task_id, &env_id).await.unwrap());

        assert!(
            !Task::claim_for_worker(&db, &task_id, "late-worker")
                .await
                .unwrap()
        );
        assert!(!Task::mark_running(&db, &task_id).await.unwrap());
        assert!(
            !Task::set_worker(&db, &task_id, "late-worker")
                .await
                .unwrap()
        );
        let stale = serde_json::json!({"output": "late"});
        assert!(
            !Task::complete(
                &db,
                &task_id,
                &TaskStatus::Completed,
                Some(&stale),
                None,
                None
            )
            .await
            .unwrap()
        );

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.task_status_id, TaskStatus::Cancelled.as_id());
        assert!(task.worker_id.is_none());
        assert!(task.result.is_none());
    }

    #[tokio::test]
    async fn test_complete_timed_out() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            100, None,
        )
        .await
        .unwrap();
        Task::mark_running(&db, &task_id).await.unwrap();

        Task::complete(&db, &task_id, &TaskStatus::TimedOut, None, None, None)
            .await
            .unwrap();

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.status, "timed_out");
        assert!(task.result.is_none());
    }

    #[tokio::test]
    async fn test_complete_fenced_with_matching_worker_succeeds() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();
        assert!(
            Task::claim_for_worker(&db, &task_id, "worker-fence")
                .await
                .unwrap()
        );

        let result = serde_json::json!({"output": "done"});
        assert!(
            Task::complete(
                &db,
                &task_id,
                &TaskStatus::Completed,
                Some(&result),
                None,
                Some("worker-fence"),
            )
            .await
            .unwrap()
        );

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.task_status_id, TaskStatus::Completed.as_id());
        assert_eq!(task.result.unwrap(), result);
        // complete never modifies worker_id, so the fence stays meaningful.
        assert_eq!(task.worker_id.as_deref(), Some("worker-fence"));
    }

    #[tokio::test]
    async fn test_complete_fenced_with_mismatched_worker_is_noop() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();
        assert!(
            Task::claim_for_worker(&db, &task_id, "worker-owner")
                .await
                .unwrap()
        );

        let stale = serde_json::json!({"error": "stale timed-out write"});
        assert!(
            !Task::complete(
                &db,
                &task_id,
                &TaskStatus::TimedOut,
                Some(&stale),
                None,
                Some("worker-other"),
            )
            .await
            .unwrap()
        );

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.task_status_id, TaskStatus::Running.as_id());
        assert_eq!(task.worker_id.as_deref(), Some("worker-owner"));
        assert!(task.result.is_none());
        assert!(task.stop_time.is_none());
    }

    #[tokio::test]
    async fn test_complete_fenced_after_release_is_noop() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();
        assert!(
            Task::claim_for_worker(&db, &task_id, "worker-orig")
                .await
                .unwrap()
        );
        assert!(
            Task::release_worker(&db, &task_id, "worker-orig")
                .await
                .unwrap()
        );

        // Ownership was released: the original worker's fenced write must not
        // land, while an unfenced write (e.g. the zombie reaper) still can.
        assert!(
            !Task::complete(
                &db,
                &task_id,
                &TaskStatus::TimedOut,
                None,
                None,
                Some("worker-orig")
            )
            .await
            .unwrap()
        );
        assert!(
            Task::complete(&db, &task_id, &TaskStatus::Failed, None, None, None)
                .await
                .unwrap()
        );

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.task_status_id, TaskStatus::Failed.as_id());
    }

    // -----------------------------------------------------------------------
    // Enqueue-failure compensation tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_fail_if_queued_flips_queued_task() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();

        let failure = serde_json::json!({"error": "enqueue failed"});
        assert!(
            Task::fail_if_queued(&db, &task_id, Some(&failure))
                .await
                .unwrap()
        );

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.status, "failed");
        assert_eq!(task.task_status_id, TaskStatus::Failed.as_id());
        assert_eq!(task.result.unwrap(), failure);
        assert!(task.stop_time.is_some());
        assert_eq!(task.duration_ms, Some(0));
    }

    #[tokio::test]
    async fn test_fail_if_queued_does_not_clobber_claimed_task() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();
        // A worker won the race and claimed the task before compensation ran.
        assert!(
            Task::claim_for_worker(&db, &task_id, "worker-claimed")
                .await
                .unwrap()
        );

        let failure = serde_json::json!({"error": "enqueue failed"});
        assert!(
            !Task::fail_if_queued(&db, &task_id, Some(&failure))
                .await
                .unwrap()
        );

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.task_status_id, TaskStatus::Running.as_id());
        assert_eq!(task.worker_id.as_deref(), Some("worker-claimed"));
        assert!(task.result.is_none());
        assert!(task.stop_time.is_none());
    }

    #[tokio::test]
    async fn test_fail_if_queued_does_not_touch_terminal_task() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();
        assert!(Task::mark_running(&db, &task_id).await.unwrap());
        let real = serde_json::json!({"output": "done"});
        assert!(
            Task::complete(
                &db,
                &task_id,
                &TaskStatus::Completed,
                Some(&real),
                None,
                None
            )
            .await
            .unwrap()
        );

        let failure = serde_json::json!({"error": "late compensation"});
        assert!(
            !Task::fail_if_queued(&db, &task_id, Some(&failure))
                .await
                .unwrap()
        );

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.status, "completed");
        assert_eq!(task.result.unwrap(), real);
    }

    #[tokio::test]
    async fn test_get_not_found() {
        let db = crate::db::test_db().await;
        let random_id = Uuid::now_v7();
        let result = Task::get(&db, &random_id).await;
        assert!(
            matches!(result, Err(TaskError::NotFound)),
            "a missing row must map to TaskError::NotFound, got: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_get_closed_pool_error_is_not_not_found() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();
        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();

        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db should return SQLite");
        };
        pool.close().await;

        // The row exists but the database is unreachable: this must surface
        // as a transport error, never as NotFound.
        let result = Task::get(&db, &task_id).await;
        assert!(
            matches!(result, Err(TaskError::Database(_))),
            "a transport failure must not be reported as NotFound, got: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_get_by_stream() {
        let db = crate::db::test_db().await;
        let env_id = Uuid::now_v7();
        let stream_a = Uuid::now_v7();
        let stream_b = Uuid::now_v7();
        let build_id = Uuid::now_v7();

        for i in 0..3 {
            let tid = Uuid::now_v7();
            Task::insert(
                &db,
                &tid,
                &env_id,
                &stream_a,
                &build_id,
                None,
                &format!("::app/task-{}", i),
                None,
                None,
                "code",
                60_000,
                None,
            )
            .await
            .unwrap();
        }

        let tid_b = Uuid::now_v7();
        Task::insert(
            &db,
            &tid_b,
            &env_id,
            &stream_b,
            &build_id,
            None,
            "::app/other",
            None,
            None,
            "code",
            60_000,
            None,
        )
        .await
        .unwrap();

        let tasks_a = Task::get_by_stream(&db, &stream_a, &env_id, None)
            .await
            .unwrap();
        assert_eq!(tasks_a.len(), 3);
        for t in &tasks_a {
            assert_eq!(t.stream_id, stream_a);
        }

        let tasks_b = Task::get_by_stream(&db, &stream_b, &env_id, None)
            .await
            .unwrap();
        assert_eq!(tasks_b.len(), 1);
        assert_eq!(tasks_b[0].stream_id, stream_b);
    }

    #[tokio::test]
    async fn test_get_by_stream_respects_limit() {
        let db = crate::db::test_db().await;
        let env_id = Uuid::now_v7();
        let stream_id = Uuid::now_v7();
        let build_id = Uuid::now_v7();

        for _ in 0..5 {
            let tid = Uuid::now_v7();
            Task::insert(
                &db, &tid, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
                60_000, None,
            )
            .await
            .unwrap();
        }

        let tasks = Task::get_by_stream(&db, &stream_id, &env_id, Some(2))
            .await
            .unwrap();
        assert_eq!(tasks.len(), 2);
    }

    /// A stream subscription's poll reads `get_versions_by_stream`, and the
    /// rows it needs by ID, in place of `get_by_stream`.
    #[tokio::test]
    async fn stream_task_versions_and_rows_by_id_match_the_streams_tasks() {
        let db = crate::db::test_db().await;
        let (env_id, stream_id, build_id) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        for i in 0..5 {
            let task_id = Uuid::now_v7();
            Task::insert(
                &db,
                &task_id,
                &env_id,
                &stream_id,
                &build_id,
                None,
                "::app/fn",
                Some(&serde_json::json!({"text": "héllo 💥"})),
                None,
                "code",
                60_000,
                None,
            )
            .await
            .unwrap();
            if i % 2 == 0 {
                assert!(Task::mark_running(&db, &task_id).await.unwrap());
            }
        }

        for limit in [0, 1, 3, 100] {
            let tasks = Task::get_by_stream(&db, &stream_id, &env_id, Some(limit))
                .await
                .unwrap();
            assert_eq!(tasks.len() as i64, limit.min(5));
            let versions = Task::get_versions_by_stream(&db, &stream_id, &env_id, limit)
                .await
                .unwrap();
            let expected: Vec<StreamTaskVersion> = tasks
                .iter()
                .map(|task| StreamTaskVersion {
                    task_id: task.task_id,
                    version: TaskVersion::from(task),
                })
                .collect();
            assert_eq!(versions, expected);
            let mut ids = vec![Uuid::now_v7()];
            ids.extend(versions.iter().map(|task| task.task_id));
            let mut by_id = Task::get_by_ids(&db, &ids).await.unwrap();
            assert_eq!(format!("{by_id:?}"), format!("{tasks:?}"));
            ids.reverse();
            by_id.reverse();
            let reversed = Task::get_by_ids(&db, &ids).await.unwrap();
            assert_eq!(format!("{reversed:?}"), format!("{by_id:?}"));
        }
        assert!(Task::get_by_ids(&db, &[]).await.unwrap().is_empty());
        for (stream_id, env_id) in [(stream_id, Uuid::now_v7()), (Uuid::now_v7(), env_id)] {
            let versions = Task::get_versions_by_stream(&db, &stream_id, &env_id, 100).await;
            assert!(versions.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn test_get_by_env() {
        let db = crate::db::test_db().await;
        let env_a = Uuid::now_v7();
        let env_b = Uuid::now_v7();
        let build_id = Uuid::now_v7();

        for _ in 0..3 {
            let tid = Uuid::now_v7();
            let sid = Uuid::now_v7();
            Task::insert(
                &db, &tid, &env_a, &sid, &build_id, None, "::app/fn", None, None, "code", 60_000,
                None,
            )
            .await
            .unwrap();
        }

        let tid = Uuid::now_v7();
        let sid = Uuid::now_v7();
        Task::insert(
            &db, &tid, &env_b, &sid, &build_id, None, "::app/fn", None, None, "code", 60_000, None,
        )
        .await
        .unwrap();

        let tasks = Task::get_by_env(&db, &env_a, None, None).await.unwrap();
        assert_eq!(tasks.len(), 3);

        let tasks = Task::get_by_env(&db, &env_a, Some(2), None).await.unwrap();
        assert_eq!(tasks.len(), 2);

        let tasks = Task::get_by_env(&db, &env_a, Some(10), Some(2))
            .await
            .unwrap();
        assert_eq!(tasks.len(), 1);
    }

    // -----------------------------------------------------------------------
    // Worker tracking tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_set_worker() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();

        assert!(Task::mark_running(&db, &task_id).await.unwrap());
        assert!(Task::set_worker(&db, &task_id, "worker-abc").await.unwrap());

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.worker_id.as_deref(), Some("worker-abc"));
        assert!(task.last_heartbeat_at.is_some());
    }

    #[tokio::test]
    async fn test_heartbeat() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();

        Task::mark_running(&db, &task_id).await.unwrap();
        Task::set_worker(&db, &task_id, "worker-hb").await.unwrap();

        let before = Task::get(&db, &task_id).await.unwrap();
        let before_hb = before.last_heartbeat_at.unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let rows = Task::heartbeat(&db, "worker-hb").await.unwrap();
        assert_eq!(rows, 1);

        let after = Task::get(&db, &task_id).await.unwrap();
        assert!(after.last_heartbeat_at.unwrap() > before_hb);
    }

    #[tokio::test]
    async fn test_release_worker_stops_heartbeat_for_unfinished_task() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();
        Task::mark_running(&db, &task_id).await.unwrap();
        Task::set_worker(&db, &task_id, "worker-release")
            .await
            .unwrap();

        assert!(
            Task::release_worker(&db, &task_id, "worker-release")
                .await
                .unwrap()
        );

        let released = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(released.task_status_id, TaskStatus::Running.as_id());
        assert!(released.worker_id.is_none());
        assert!(released.last_heartbeat_at.is_some());
        assert_eq!(Task::heartbeat(&db, "worker-release").await.unwrap(), 0);
        assert!(
            Task::find_zombie_tasks(&db, 30)
                .await
                .unwrap()
                .iter()
                .any(|task| task.task_id == task_id)
        );
    }

    #[tokio::test]
    async fn test_release_worker_requires_matching_owner() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();
        assert!(
            Task::claim_for_worker(&db, &task_id, "worker-owner")
                .await
                .unwrap()
        );
        let before = Task::get(&db, &task_id).await.unwrap();

        // A stale release from a different worker must leave the row untouched.
        assert!(
            !Task::release_worker(&db, &task_id, "worker-imposter")
                .await
                .unwrap()
        );

        let after = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(after.task_status_id, TaskStatus::Running.as_id());
        assert_eq!(after.worker_id.as_deref(), Some("worker-owner"));
        assert_eq!(after.last_heartbeat_at, before.last_heartbeat_at);

        assert!(
            Task::release_worker(&db, &task_id, "worker-owner")
                .await
                .unwrap()
        );
        let released = Task::get(&db, &task_id).await.unwrap();
        assert!(released.worker_id.is_none());
    }

    #[tokio::test]
    async fn test_heartbeat_only_updates_running_tasks() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();

        // Task is still queued, not running
        assert!(!Task::set_worker(&db, &task_id, "worker-hb2").await.unwrap());

        let rows = Task::heartbeat(&db, "worker-hb2").await.unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn test_set_container_id() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db,
            &task_id,
            &env_id,
            &stream_id,
            &build_id,
            None,
            "::app/fn",
            None,
            None,
            "container",
            60_000,
            None,
        )
        .await
        .unwrap();

        Task::set_container_id(&db, &task_id, "docker-abc123")
            .await
            .unwrap();

        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.container_id.as_deref(), Some("docker-abc123"));
    }

    // -----------------------------------------------------------------------
    // Checkpoint tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_checkpoint_and_restore() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();

        // No checkpoint initially
        let checkpoint = Task::get_checkpoint(&db, &task_id, &env_id).await.unwrap();
        assert!(checkpoint.is_none());

        // Save checkpoint
        let data = serde_json::json!({"offset": 500, "processed": 500});
        Task::set_checkpoint(&db, &task_id, &data).await.unwrap();

        // Restore checkpoint
        let restored = Task::get_checkpoint(&db, &task_id, &env_id).await.unwrap();
        assert_eq!(restored.unwrap(), data);

        // Overwrite checkpoint
        let data2 = serde_json::json!({"offset": 1000, "processed": 1000});
        Task::set_checkpoint(&db, &task_id, &data2).await.unwrap();

        let restored2 = Task::get_checkpoint(&db, &task_id, &env_id).await.unwrap();
        assert_eq!(restored2.unwrap(), data2);
    }

    // -----------------------------------------------------------------------
    // Zombie detection tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_find_zombie_tasks() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();

        Task::mark_running(&db, &task_id).await.unwrap();
        Task::set_worker(&db, &task_id, "worker-z").await.unwrap();

        // With a very short threshold (0 seconds), the task should be stale
        // since its heartbeat was just set (but the query uses < NOW() - interval)
        // Use a large threshold to confirm it's NOT found
        let zombies = Task::find_zombie_tasks(&db, 9999).await.unwrap();
        assert!(
            zombies.iter().all(|t| t.task_id != task_id),
            "task with fresh heartbeat should not be a zombie"
        );
    }

    /// A claimed (`running`, owned, heartbeating) code task.
    async fn insert_claimed(db: &crate::db::DatabasePool, worker: &str) -> Uuid {
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();
        Task::insert(
            db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();
        assert!(Task::claim_for_worker(db, &task_id, worker).await.unwrap());
        task_id
    }

    /// Move a task's heartbeat and start `seconds` into the past, in the
    /// RFC 3339 text form the worker's own writes store on SQLite.
    async fn backdate(db: &crate::db::DatabasePool, task_id: &Uuid, seconds: i64, heartbeat: bool) {
        let crate::db::DatabasePool::Sqlite(pool) = db else {
            panic!("expected sqlite test pool")
        };
        let at = Utc::now() - chrono::Duration::seconds(seconds);
        sqlx::query("UPDATE task SET last_heartbeat_at = ?, start_time = ? WHERE task_id = ?")
            .bind(heartbeat.then_some(at))
            .bind(at)
            .bind(task_id)
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_zombie_queries_find_same_day_stale_rows() {
        let db = crate::db::test_db().await;
        // Two minutes stale, so on the same UTC date as now except right
        // after midnight. As text, the stored 'T' form sorts after
        // `datetime('now')`'s space form for the whole day.
        let stale = insert_claimed(&db, "worker-same-day").await;
        backdate(&db, &stale, 120, true).await;
        let is_zombie = |tasks: Vec<Task>| tasks.iter().any(|t| t.task_id == stale);
        assert!(is_zombie(Task::find_zombie_tasks(&db, 60).await.unwrap()));
        assert!(!is_zombie(Task::find_zombie_tasks(&db, 600).await.unwrap()));

        // A row written by a heartbeat is fresh again.
        assert_eq!(Task::heartbeat(&db, "worker-same-day").await.unwrap(), 1);
        assert!(!is_zombie(Task::find_zombie_tasks(&db, 60).await.unwrap()));

        // The legacy path: no heartbeat, started ten minutes ago.
        let legacy = insert_claimed(&db, "worker-legacy").await;
        backdate(&db, &legacy, 600, false).await;
        assert!(
            Task::find_running_without_heartbeat(&db)
                .await
                .unwrap()
                .iter()
                .any(|t| t.task_id == legacy)
        );
    }

    #[tokio::test]
    async fn test_fail_stale_running_requires_the_observed_zombie() {
        let db = crate::db::test_db().await;
        let error = serde_json::json!({"msg": "zombie"});
        let fail = |task_id: Uuid, worker: Option<&'static str>| {
            let (db, error) = (db.clone(), error.clone());
            async move {
                Task::fail_stale_running(&db, &task_id, worker, 60, Some(&error))
                    .await
                    .unwrap()
            }
        };
        let status = |task_id: Uuid| {
            let db = db.clone();
            async move { Task::get(&db, &task_id).await.unwrap().status() }
        };

        // Fresh heartbeat: not a zombie.
        let task_id = insert_claimed(&db, "worker-a").await;
        assert!(!fail(task_id, Some("worker-a")).await);

        // Stale, but owned by someone other than the worker the reaper saw.
        backdate(&db, &task_id, 120, true).await;
        assert!(!fail(task_id, Some("worker-b")).await);
        assert!(!fail(task_id, None).await);

        // Stale when listed, but its heartbeat landed before the write.
        assert_eq!(Task::heartbeat(&db, "worker-a").await.unwrap(), 1);
        assert!(!fail(task_id, Some("worker-a")).await);
        assert_eq!(status(task_id).await, Some(TaskStatus::Running));

        // Still the zombie that was listed: failed exactly once.
        backdate(&db, &task_id, 120, true).await;
        assert!(fail(task_id, Some("worker-a")).await);
        assert_eq!(status(task_id).await, Some(TaskStatus::Failed));
        assert!(!fail(task_id, Some("worker-a")).await);

        // A released row has no owner and an aged heartbeat.
        let released = insert_claimed(&db, "worker-a").await;
        assert!(
            Task::release_worker(&db, &released, "worker-a")
                .await
                .unwrap()
        );
        assert!(fail(released, None).await);

        // The legacy path: no heartbeat, started ten minutes ago.
        let legacy = insert_claimed(&db, "worker-a").await;
        backdate(&db, &legacy, 600, false).await;
        assert!(fail(legacy, Some("worker-a")).await);
    }

    #[tokio::test]
    async fn test_find_running_without_heartbeat() {
        let db = crate::db::test_db().await;
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();

        Task::insert(
            &db, &task_id, &env_id, &stream_id, &build_id, None, "::app/fn", None, None, "code",
            60_000, None,
        )
        .await
        .unwrap();

        Task::mark_running(&db, &task_id).await.unwrap();
        // Don't set worker/heartbeat - simulates pre-heartbeat task

        // The query requires start_time < NOW() - 5 minutes, so a just-started
        // task won't appear. This confirms the method runs without errors.
        let orphans = Task::find_running_without_heartbeat(&db).await.unwrap();
        assert!(
            orphans.iter().all(|t| t.task_id != task_id),
            "just-started task should not appear (5-minute grace period)"
        );
    }

    // -----------------------------------------------------------------------
    // Concurrent-container quota tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_count_running_containers_for_org_excludes_stale() {
        let db = crate::db::test_db().await;
        let org_id = Uuid::now_v7();
        let env_id = Uuid::now_v7();
        let build_id = Uuid::now_v7();

        // Seed an env row that joins to the org so the WHERE clause matches.
        // FK enforcement is off in test_db so we can skip the parent org row.
        let env_id_str = env_id.to_string();
        let org_id_str = org_id.to_string();
        let pool = match &db {
            crate::db::DatabasePool::Sqlite(p) => p,
            _ => panic!("expected sqlite test pool"),
        };
        let _ = (env_id_str, org_id_str);
        sqlx::query(
            "INSERT INTO env (env_id, org_id, name, created_by_user_id) VALUES (?, ?, ?, ?)",
        )
        .bind(env_id)
        .bind(org_id)
        .bind("test")
        .bind(org_id)
        .execute(pool)
        .await
        .unwrap();

        // Helper: insert a `running` container task with a heartbeat at
        // `seconds_ago` seconds in the past.
        async fn insert_running_container(
            db: &crate::db::DatabasePool,
            env_id: &Uuid,
            build_id: &Uuid,
            seconds_ago: i64,
        ) -> Uuid {
            let task_id = Uuid::now_v7();
            let stream_id = Uuid::now_v7();
            Task::insert(
                db,
                &task_id,
                env_id,
                &stream_id,
                build_id,
                None,
                "::hot::box/start",
                None,
                None,
                "container",
                60_000,
                None,
            )
            .await
            .unwrap();
            Task::mark_running(db, &task_id).await.unwrap();

            // Backdate the heartbeat AND start_time so the row counts as
            // "stale" by both the heartbeat clause and the start-time
            // grace-period clause in `count_running_containers_for_org`.
            let pool = match db {
                crate::db::DatabasePool::Sqlite(p) => p,
                _ => panic!("expected sqlite test pool"),
            };
            let stamp = format!("-{} seconds", seconds_ago);
            sqlx::query(
                "UPDATE task
                   SET last_heartbeat_at = datetime('now', ?),
                       start_time        = datetime('now', ?)
                 WHERE task_id = ?",
            )
            .bind(&stamp)
            .bind(&stamp)
            .bind(task_id)
            .execute(pool)
            .await
            .unwrap();
            task_id
        }

        // 2 fresh (heartbeat 5s ago) + 3 stale (heartbeat 10 minutes ago)
        for _ in 0..2 {
            insert_running_container(&db, &env_id, &build_id, 5).await;
        }
        for _ in 0..3 {
            insert_running_container(&db, &env_id, &build_id, 600).await;
        }

        // Unfiltered: all 5 are counted.
        let unfiltered = Task::count_running_containers_for_org_unfiltered(&db, &org_id)
            .await
            .unwrap();
        assert_eq!(unfiltered, 5, "raw row count should include zombies");

        // 120s threshold: only the 2 fresh-heartbeat rows survive.
        let fresh = Task::count_running_containers_for_org(&db, &org_id, 120)
            .await
            .unwrap();
        assert_eq!(fresh, 2, "stale rows must not consume the org's quota");

        // Threshold of 0 = disabled, so it must equal the unfiltered count.
        let disabled = Task::count_running_containers_for_org(&db, &org_id, 0)
            .await
            .unwrap();
        assert_eq!(disabled, unfiltered);
    }

    // -----------------------------------------------------------------------
    // insert_retry idempotency (partial unique index on parent + attempt)
    // -----------------------------------------------------------------------

    async fn insert_parent_task(db: &crate::db::DatabasePool) -> Task {
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();
        Task::insert(
            db,
            &task_id,
            &env_id,
            &stream_id,
            &build_id,
            None,
            "::app/retried",
            None,
            None,
            "code",
            60_000,
            None,
        )
        .await
        .unwrap();
        Task::get(db, &task_id).await.unwrap()
    }

    #[tokio::test]
    async fn test_insert_retry_duplicate_parent_attempt_is_noop() {
        let db = crate::db::test_db().await;
        let parent = insert_parent_task(&db).await;
        assert_eq!(
            parent.parent_task_id, None,
            "first-run rows carry no lineage"
        );

        let first_id = Uuid::now_v7();
        let second_id = Uuid::now_v7();
        let at = Utc::now();
        assert!(
            Task::insert_retry(&db, &first_id, &parent, 1, at)
                .await
                .unwrap()
        );
        assert!(
            !Task::insert_retry(&db, &second_id, &parent, 1, at)
                .await
                .unwrap(),
            "a second retry insert for the same parent + attempt must report not-inserted"
        );

        // Exactly one retry row exists, and it is the first writer's.
        assert_eq!(
            Task::get_count_by_env(&db, &parent.env_id).await.unwrap(),
            2
        );
        let child = Task::get(&db, &first_id).await.unwrap();
        assert_eq!(child.parent_task_id, Some(parent.task_id));
        assert_eq!(child.retry_attempt, 1);
        assert_eq!(child.infra_retry_count, 0);
        assert!(matches!(
            Task::get(&db, &second_id).await,
            Err(TaskError::NotFound)
        ));
    }

    #[tokio::test]
    async fn test_insert_retry_infra_and_budget_attempts_occupy_distinct_slots() {
        let db = crate::db::test_db().await;
        let parent = insert_parent_task(&db).await;
        let at = Utc::now();

        // Infra retries (shutdown drain) preserve the parent's attempt number
        // while budget retries increment it, so the two kinds must never
        // collide with each other — only with a duplicate of their own kind.
        let budget_attempt = parent.retry_attempt + 1;
        assert!(
            Task::insert_infra_retry(&db, &Uuid::now_v7(), &parent, at)
                .await
                .unwrap(),
            "the first infra retry must insert"
        );
        assert!(
            Task::insert_retry(&db, &Uuid::now_v7(), &parent, budget_attempt, at)
                .await
                .unwrap(),
            "a budget retry must not collide with the parent's infra retry"
        );
        assert!(
            !Task::insert_infra_retry(&db, &Uuid::now_v7(), &parent, at)
                .await
                .unwrap(),
            "a second infra retry of the same parent must collide"
        );
        assert!(
            !Task::insert_retry(&db, &Uuid::now_v7(), &parent, budget_attempt, at)
                .await
                .unwrap(),
            "a second budget retry of the same parent must collide"
        );
        assert_eq!(
            Task::get_count_by_env(&db, &parent.env_id).await.unwrap(),
            3,
            "parent + one infra retry + one budget retry"
        );
    }

    #[tokio::test]
    async fn test_infra_retry_count_carries_across_generations_and_budget_retry_resets_it() {
        let db = crate::db::test_db().await;
        let parent = insert_parent_task(&db).await;
        let first_id = Uuid::now_v7();
        assert!(
            Task::insert_infra_retry(&db, &first_id, &parent, Utc::now())
                .await
                .unwrap()
        );
        let first = Task::get(&db, &first_id).await.unwrap();
        assert_eq!(first.infra_retry_count, 1);

        let second_id = Uuid::now_v7();
        assert!(
            Task::insert_infra_retry(&db, &second_id, &first, Utc::now())
                .await
                .unwrap()
        );
        let second = Task::get(&db, &second_id).await.unwrap();
        assert_eq!(second.infra_retry_count, 2);
        assert_eq!(second.parent_task_id, Some(first_id));

        let budget_id = Uuid::now_v7();
        assert!(
            Task::insert_retry(
                &db,
                &budget_id,
                &second,
                second.retry_attempt + 1,
                Utc::now(),
            )
            .await
            .unwrap()
        );
        assert_eq!(
            Task::get(&db, &budget_id).await.unwrap().infra_retry_count,
            0,
            "a user-policy retry starts a fresh infrastructure retry budget"
        );
    }

    #[tokio::test]
    async fn test_insert_retry_concurrent_racers_create_exactly_one_row() {
        let db = crate::db::test_db().await;
        let parent = insert_parent_task(&db).await;
        let at = Utc::now();

        let first_id = Uuid::now_v7();
        let second_id = Uuid::now_v7();
        let (a, b) = tokio::join!(
            Task::insert_retry(&db, &first_id, &parent, 1, at),
            Task::insert_retry(&db, &second_id, &parent, 1, at),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(
            a ^ b,
            "exactly one racer may create the retry row (got {a} and {b})"
        );
        assert_eq!(
            Task::get_count_by_env(&db, &parent.env_id).await.unwrap(),
            2
        );
    }

    #[tokio::test]
    async fn finalize_with_infra_retry_rolls_back_terminal_write_when_child_insert_fails() {
        let db = crate::db::test_db().await;
        let parent = insert_parent_task(&db).await;
        assert!(Task::mark_running(&db, &parent.task_id).await.unwrap());
        let retry_error = serde_json::json!({"msg": "will retry"});
        let exhausted_error = serde_json::json!({"msg": "exhausted"});

        // Reusing the parent's id forces the retry INSERT to violate the task
        // primary key. The original must remain running because both writes
        // belong to one transaction.
        assert!(
            Task::finalize_with_infra_retry(
                &db,
                &parent.task_id,
                &parent.task_id,
                3,
                &retry_error,
                &exhausted_error,
                Utc::now(),
            )
            .await
            .is_err()
        );

        let unchanged = Task::get(&db, &parent.task_id).await.unwrap();
        assert_eq!(unchanged.task_status_id, TaskStatus::Running.as_id());
        assert!(unchanged.result.is_none());
        assert_eq!(
            Task::get_count_by_env(&db, &parent.env_id).await.unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn finalize_with_infra_retry_commits_terminal_and_child_together() {
        let db = crate::db::test_db().await;
        let parent = insert_parent_task(&db).await;
        assert!(Task::mark_running(&db, &parent.task_id).await.unwrap());
        let child_id = Uuid::now_v7();
        let retry_error = serde_json::json!({"msg": "will retry"});
        let exhausted_error = serde_json::json!({"msg": "exhausted"});

        let outcome = Task::finalize_with_infra_retry(
            &db,
            &parent.task_id,
            &child_id,
            3,
            &retry_error,
            &exhausted_error,
            Utc::now(),
        )
        .await
        .unwrap();
        assert!(matches!(
            outcome,
            InfraRetryFinalizeOutcome::RetryReady {
                retry_task_id,
                should_enqueue: true,
                ..
            } if retry_task_id == child_id
        ));
        assert_eq!(
            Task::get(&db, &parent.task_id)
                .await
                .unwrap()
                .task_status_id,
            TaskStatus::Failed.as_id()
        );
        let child = Task::get(&db, &child_id).await.unwrap();
        assert_eq!(child.parent_task_id, Some(parent.task_id));
        assert_eq!(child.infra_retry_count, 1);
    }

    #[tokio::test]
    async fn sqlite_finalize_with_infra_retry_waits_for_another_writer() {
        let dir = tempfile::tempdir().unwrap();
        let conf =
            crate::val!({"uri": format!("sqlite:{}", dir.path().join("tasks.db").display())});
        crate::db::run_migrations(&conf).await.unwrap();
        let db = crate::db::create_db_pool(&conf).await.unwrap();
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let task_id = Uuid::now_v7();
        Task::insert(
            &db,
            &task_id,
            &data.env_id,
            &data.stream_id,
            &data.build_id,
            None,
            "::app/retried",
            None,
            None,
            "code",
            60_000,
            None,
        )
        .await
        .unwrap();
        assert!(Task::mark_running(&db, &task_id).await.unwrap());
        // Another connection holds the writer lock while finalizing starts.
        let mut holder = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        sqlx::query("UPDATE env SET name=name WHERE env_id=?")
            .bind(data.env_id)
            .execute(&mut *holder)
            .await
            .unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            holder.commit().await.unwrap();
        });
        let error = serde_json::json!({"msg": "interrupted"});
        let outcome = Task::finalize_with_infra_retry(
            &db,
            &task_id,
            &Uuid::now_v7(),
            3,
            &error,
            &error,
            Utc::now(),
        )
        .await
        .unwrap();
        assert!(matches!(
            outcome,
            InfraRetryFinalizeOutcome::RetryReady { .. }
        ));
        release.await.unwrap();
    }

    #[tokio::test]
    async fn test_first_run_rows_with_null_parent_never_collide() {
        let db = crate::db::test_db().await;

        // Pre-migration rows and every first-run task share NULL parent and
        // retry_attempt 0; the partial index must exempt them all.
        let p1 = insert_parent_task(&db).await;
        let p2 = insert_parent_task(&db).await;
        assert_eq!((p1.parent_task_id, p1.retry_attempt), (None, 0));
        assert_eq!((p2.parent_task_id, p2.retry_attempt), (None, 0));
    }

    // -----------------------------------------------------------------------
    // Retries start from the parent's checkpoint, and are found by parent id
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn retry_children_inherit_the_parents_latest_checkpoint() {
        let db = crate::db::test_db().await;
        // `stale` is read before the checkpoint is written, as a worker's
        // copy of the row is: the child must still get the stored checkpoint.
        let stale = insert_parent_task(&db).await;
        let checkpoint = serde_json::json!({"offset": 200});
        Task::set_checkpoint(&db, &stale.task_id, &checkpoint)
            .await
            .unwrap();
        Task::set_timing(&db, &stale.task_id, &serde_json::json!({"queue_ms": 7}))
            .await
            .unwrap();

        let budget_child = Uuid::now_v7();
        assert!(
            Task::insert_retry(&db, &budget_child, &stale, 1, Utc::now())
                .await
                .unwrap()
        );
        let child = Task::get(&db, &budget_child).await.unwrap();
        assert_eq!(child.info, Some(checkpoint.clone()));
        assert!(child.timing.is_none(), "only the checkpoint carries over");
        assert_eq!(
            Task::get_checkpoint(&db, &budget_child, &stale.env_id)
                .await
                .unwrap(),
            Some(checkpoint.clone())
        );

        let infra_child = Uuid::now_v7();
        assert!(
            Task::insert_infra_retry(&db, &infra_child, &stale, Utc::now())
                .await
                .unwrap()
        );
        assert_eq!(
            Task::get(&db, &infra_child).await.unwrap().info,
            Some(checkpoint)
        );

        // A parent that never checkpointed hands on nothing.
        let plain = insert_parent_task(&db).await;
        let plain_child = Uuid::now_v7();
        assert!(
            Task::insert_retry(&db, &plain_child, &plain, 1, Utc::now())
                .await
                .unwrap()
        );
        assert!(Task::get(&db, &plain_child).await.unwrap().info.is_none());
    }

    #[tokio::test]
    async fn finalize_with_infra_retry_child_inherits_checkpoint() {
        let db = crate::db::test_db().await;
        let parent = insert_parent_task(&db).await;
        assert!(Task::mark_running(&db, &parent.task_id).await.unwrap());
        let checkpoint = serde_json::json!({"step": 3});
        Task::set_checkpoint(&db, &parent.task_id, &checkpoint)
            .await
            .unwrap();

        let child_id = Uuid::now_v7();
        let error = serde_json::json!({"msg": "interrupted"});
        Task::finalize_with_infra_retry(
            &db,
            &parent.task_id,
            &child_id,
            3,
            &error,
            &error,
            Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(
            Task::get_checkpoint(&db, &child_id, &parent.env_id)
                .await
                .unwrap(),
            Some(checkpoint)
        );
    }

    #[tokio::test]
    async fn get_retry_child_finds_the_retry_in_its_own_env_only() {
        let db = crate::db::test_db().await;
        let parent = insert_parent_task(&db).await;
        assert!(
            Task::get_retry_child(&db, &parent.task_id, &parent.env_id)
                .await
                .unwrap()
                .is_none()
        );

        let child_id = Uuid::now_v7();
        assert!(
            Task::insert_retry(&db, &child_id, &parent, 1, Utc::now())
                .await
                .unwrap()
        );
        let child = Task::get_retry_child(&db, &parent.task_id, &parent.env_id)
            .await
            .unwrap()
            .expect("the retry is found by its parent's id");
        assert_eq!(child.task_id, child_id);
        assert_eq!(child.status, "queued");
        assert!(
            Task::get_retry_child(&db, &parent.task_id, &Uuid::now_v7())
                .await
                .unwrap()
                .is_none(),
            "another environment must not see the retry"
        );
    }

    // -----------------------------------------------------------------------
    // A `retry` policy's retry commits with the failure it follows
    // -----------------------------------------------------------------------

    /// A running task owned by `worker` with two `retry` attempts.
    async fn insert_claimed_with_retry(db: &crate::db::DatabasePool, worker: &str) -> Task {
        let (task_id, env_id, stream_id, build_id, _, _) = test_ids();
        let options = serde_json::json!({"retry": {"attempts": 2, "delay": 0}});
        Task::insert(
            db,
            &task_id,
            &env_id,
            &stream_id,
            &build_id,
            None,
            "::app/retried",
            Some(&serde_json::json!({"n": 1})),
            Some(&options),
            "code",
            60_000,
            None,
        )
        .await
        .unwrap();
        assert!(Task::claim_for_worker(db, &task_id, worker).await.unwrap());
        Task::get(db, &task_id).await.unwrap()
    }

    async fn fail_with_retry(
        db: &crate::db::DatabasePool,
        task: &Task,
        fence_worker: Option<&str>,
        retry_task_id: &Uuid,
    ) -> Result<FailureWrite, TaskError> {
        Task::complete_with_retry(
            db,
            &task.task_id,
            &TaskStatus::Failed,
            Some(&serde_json::json!({"msg": "boom"})),
            None,
            fence_worker,
            retry_task_id,
        )
        .await
    }

    #[tokio::test]
    async fn complete_with_retry_commits_the_failure_and_its_retry_together() {
        let db = crate::db::test_db().await;
        let parent = insert_claimed_with_retry(&db, "worker-a").await;
        let checkpoint = serde_json::json!({"step": 3});
        Task::set_checkpoint(&db, &parent.task_id, &checkpoint)
            .await
            .unwrap();

        // One transaction: a retry insert that fails (here on the task
        // primary key) takes the terminal write back with it.
        assert!(
            fail_with_retry(&db, &parent, Some("worker-a"), &parent.task_id)
                .await
                .is_err()
        );
        let unchanged = Task::get(&db, &parent.task_id).await.unwrap();
        assert_eq!(unchanged.task_status_id, TaskStatus::Running.as_id());
        assert!(unchanged.result.is_none());

        let retry_id = Uuid::now_v7();
        let write = fail_with_retry(&db, &parent, Some("worker-a"), &retry_id)
            .await
            .unwrap();
        assert!(write.applied);
        let committed = write.retry.expect("the policy owes a first retry");
        assert_eq!(
            (committed.retry_task_id, committed.retry_attempt),
            (retry_id, 1)
        );

        // No step between seeing `failed` and seeing the retry.
        let failed = Task::get(&db, &parent.task_id).await.unwrap();
        assert_eq!(failed.task_status_id, TaskStatus::Failed.as_id());
        let retry = Task::get_retry_child(&db, &parent.task_id, &parent.env_id)
            .await
            .unwrap()
            .expect("the retry is visible as soon as the failure is");
        assert_eq!(retry.task_id, retry_id);
        assert_eq!(retry.task_status_id, TaskStatus::Queued.as_id());
        assert_eq!((retry.retry_attempt, retry.infra_retry_count), (1, 0));
        assert_eq!(retry.parent_task_id, Some(parent.task_id));
        assert_eq!(retry.function_name, parent.function_name);
        assert_eq!(
            (&retry.args, &retry.options),
            (&parent.args, &parent.options)
        );
        assert_eq!(retry.timeout_ms, parent.timeout_ms);
        assert_eq!(
            retry.info,
            Some(checkpoint),
            "the retry starts from the checkpoint"
        );
        assert!(retry.next_retry_at.is_some());
        assert!(retry.worker_id.is_none() && retry.result.is_none());
    }

    #[tokio::test]
    async fn complete_with_retry_replays_create_no_second_retry() {
        let db = crate::db::test_db().await;
        let parent = insert_claimed_with_retry(&db, "worker-a").await;
        let first = fail_with_retry(&db, &parent, Some("worker-a"), &Uuid::now_v7())
            .await
            .unwrap();
        assert!(first.applied && first.retry.is_some());

        // The same write again, as after a lost answer, and the reaper
        // arriving late: neither applies, neither inserts.
        for _ in 0..2 {
            let replay = fail_with_retry(&db, &parent, Some("worker-a"), &Uuid::now_v7())
                .await
                .unwrap();
            assert_eq!(replay, FailureWrite::NOT_APPLIED);
        }
        let late_reap = Task::fail_stale_running_with_retry(
            &db,
            &parent.task_id,
            Some("worker-a"),
            0,
            None,
            &Uuid::now_v7(),
        )
        .await
        .unwrap();
        assert_eq!(late_reap, FailureWrite::NOT_APPLIED);
        assert_eq!(
            Task::get_count_by_env(&db, &parent.env_id).await.unwrap(),
            2
        );

        // A retry row somebody already made for the attempt (an older
        // worker's) is left as the one retry: the failure still applies.
        let other = insert_claimed_with_retry(&db, "worker-a").await;
        let existing = Uuid::now_v7();
        assert!(
            Task::insert_retry(&db, &existing, &other, 1, Utc::now())
                .await
                .unwrap()
        );
        let write = fail_with_retry(&db, &other, None, &Uuid::now_v7())
            .await
            .unwrap();
        assert!(write.applied);
        assert_eq!(write.retry, None);
        assert_eq!(Task::get_count_by_env(&db, &other.env_id).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn complete_with_retry_inserts_only_for_an_applied_retryable_failure() {
        let db = crate::db::test_db().await;
        let children = |task: &Task| {
            let (db, parent, env) = (db.clone(), task.task_id, task.env_id);
            async move { Task::get_retry_child(&db, &parent, &env).await.unwrap() }
        };

        // Fenced out: the row belongs to another worker now.
        let stolen = insert_claimed_with_retry(&db, "worker-a").await;
        let write = fail_with_retry(&db, &stolen, Some("worker-b"), &Uuid::now_v7())
            .await
            .unwrap();
        assert_eq!(write, FailureWrite::NOT_APPLIED);
        assert!(children(&stolen).await.is_none());
        assert_eq!(
            Task::get(&db, &stolen.task_id)
                .await
                .unwrap()
                .task_status_id,
            TaskStatus::Running.as_id()
        );

        // Cancelled first: cancellation is final.
        let cancelled = insert_claimed_with_retry(&db, "worker-a").await;
        assert!(
            Task::cancel(&db, &cancelled.task_id, &cancelled.env_id)
                .await
                .unwrap()
        );
        let write = fail_with_retry(&db, &cancelled, Some("worker-a"), &Uuid::now_v7())
            .await
            .unwrap();
        assert_eq!(write, FailureWrite::NOT_APPLIED);
        assert!(children(&cancelled).await.is_none());

        // A success is never retried, whatever the policy.
        let done = insert_claimed_with_retry(&db, "worker-a").await;
        let write = Task::complete_with_retry(
            &db,
            &done.task_id,
            &TaskStatus::Completed,
            None,
            None,
            Some("worker-a"),
            &Uuid::now_v7(),
        )
        .await
        .unwrap();
        assert!(write.applied);
        assert_eq!(write.retry, None);
        assert!(children(&done).await.is_none());

        // A timeout is retried like a failure, and the last attempt is not.
        let timed_out = insert_claimed_with_retry(&db, "worker-a").await;
        let first_retry = Uuid::now_v7();
        let write = Task::complete_with_retry(
            &db,
            &timed_out.task_id,
            &TaskStatus::TimedOut,
            None,
            None,
            Some("worker-a"),
            &first_retry,
        )
        .await
        .unwrap();
        assert_eq!(write.retry.map(|retry| retry.retry_attempt), Some(1));
        let mut attempt = Task::get(&db, &first_retry).await.unwrap();
        for expected in [Some(2), None] {
            assert!(Task::mark_running(&db, &attempt.task_id).await.unwrap());
            let next = Uuid::now_v7();
            let write = fail_with_retry(&db, &attempt, None, &next).await.unwrap();
            assert!(write.applied);
            assert_eq!(write.retry.map(|retry| retry.retry_attempt), expected);
            if expected.is_some() {
                attempt = Task::get(&db, &next).await.unwrap();
            }
        }
        assert!(children(&attempt).await.is_none(), "attempts are spent");

        // No policy, no retry.
        let plain = insert_parent_task(&db).await;
        let write = fail_with_retry(&db, &plain, None, &Uuid::now_v7())
            .await
            .unwrap();
        assert!(write.applied);
        assert_eq!(write.retry, None);

        // No row, nothing written.
        let mut missing = insert_parent_task(&db).await;
        missing.task_id = Uuid::now_v7();
        let write = fail_with_retry(&db, &missing, None, &Uuid::now_v7())
            .await
            .unwrap();
        assert_eq!(write, FailureWrite::NOT_APPLIED);
    }

    #[tokio::test]
    async fn fail_stale_running_with_retry_inserts_only_when_the_fenced_update_applies() {
        let db = crate::db::test_db().await;
        let error = serde_json::json!({"msg": "zombie"});
        let reap = |task_id: Uuid, worker: Option<&'static str>| {
            let (db, error) = (db.clone(), error.clone());
            async move {
                Task::fail_stale_running_with_retry(
                    &db,
                    &task_id,
                    worker,
                    60,
                    Some(&error),
                    &Uuid::now_v7(),
                )
                .await
                .unwrap()
            }
        };
        let task = insert_claimed_with_retry(&db, "worker-a").await;
        let task_id = task.task_id;

        // Fresh heartbeat, then stale but owned by someone else, then a
        // heartbeat that lands before the write: the fenced update applies
        // to none of them, so none gets a retry.
        assert_eq!(
            reap(task_id, Some("worker-a")).await,
            FailureWrite::NOT_APPLIED
        );
        backdate(&db, &task_id, 120, true).await;
        assert_eq!(
            reap(task_id, Some("worker-b")).await,
            FailureWrite::NOT_APPLIED
        );
        assert_eq!(Task::heartbeat(&db, "worker-a").await.unwrap(), 1);
        assert_eq!(
            reap(task_id, Some("worker-a")).await,
            FailureWrite::NOT_APPLIED
        );
        let row = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(row.task_status_id, TaskStatus::Running.as_id());
        assert_eq!(Task::get_count_by_env(&db, &task.env_id).await.unwrap(), 1);

        // Still the zombie that was listed: failed and retried, once.
        backdate(&db, &task_id, 120, true).await;
        let write = reap(task_id, Some("worker-a")).await;
        assert!(write.applied);
        let committed = write.retry.expect("the zombie's policy owes a retry");
        let failed = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(failed.task_status_id, TaskStatus::Failed.as_id());
        assert_eq!(failed.result, Some(error.clone()));
        let retry = Task::get_retry_child(&db, &task_id, &task.env_id)
            .await
            .unwrap()
            .expect("the retry is visible as soon as the failure is");
        assert_eq!(
            (retry.task_id, retry.retry_attempt, retry.task_status_id),
            (committed.retry_task_id, 1, TaskStatus::Queued.as_id())
        );
        assert_eq!(
            reap(task_id, Some("worker-a")).await,
            FailureWrite::NOT_APPLIED
        );
        assert_eq!(Task::get_count_by_env(&db, &task.env_id).await.unwrap(), 2);

        // A zombie without a policy is failed and left at that.
        let plain = insert_claimed(&db, "worker-a").await;
        backdate(&db, &plain, 120, true).await;
        let write = reap(plain, Some("worker-a")).await;
        assert!(write.applied);
        assert_eq!(write.retry, None);
    }
}
