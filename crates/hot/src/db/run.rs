use ahash::AHashMap;
use chrono::{DateTime, Utc};
use sqlx::{FromRow, Row};
use std::str::FromStr;
use thiserror::Error;
use uuid::Uuid;

use super::search::{IdSearch, id_filter, sqlite_placeholders};
use super::sqlite::{since_binds, since_clause};

pub(crate) mod quota;
pub use quota::ADMISSION_RETENTION_DAYS;
#[doc(hidden)]
pub use quota::{PG_ADMIT_RUN_LIMITED_LOOKUP_SQL, PG_ADMIT_RUN_UNLIMITED_UPSERT_SQL};

#[derive(Error, Debug)]
pub enum RunError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Run admission denied: {0}")]
    QuotaExceeded(String),
    /// The environment or account is not admitting work; accepted work stays
    /// pending until it is.
    #[error("Run admission deferred: {0}")]
    Suspended(String),
    #[error("Run scope does not match its environment owner")]
    ScopeDenied,
    #[error("Run not found")]
    NotFound,
}

#[derive(Error, Debug)]
#[error("Invalid run status: {0}")]
pub struct RunStatusParseError(String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    PendingRetry,
}

impl RunStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            RunStatus::Running => "running",
            RunStatus::Succeeded => "succeeded",
            RunStatus::Failed => "failed",
            RunStatus::Cancelled => "cancelled",
            RunStatus::PendingRetry => "pending_retry",
        }
    }

    pub fn as_id(&self) -> i16 {
        match self {
            RunStatus::Running => 1,
            RunStatus::Succeeded => 2,
            RunStatus::Failed => 3,
            RunStatus::Cancelled => 4,
            RunStatus::PendingRetry => 5,
        }
    }

    pub fn from_id(id: i16) -> Option<Self> {
        match id {
            1 => Some(RunStatus::Running),
            2 => Some(RunStatus::Succeeded),
            3 => Some(RunStatus::Failed),
            4 => Some(RunStatus::Cancelled),
            5 => Some(RunStatus::PendingRetry),
            _ => None,
        }
    }
}

impl std::fmt::Display for RunStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for RunStatus {
    type Err = RunStatusParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "running" => Ok(RunStatus::Running),
            "succeeded" => Ok(RunStatus::Succeeded),
            "failed" => Ok(RunStatus::Failed),
            "cancelled" => Ok(RunStatus::Cancelled),
            "pending_retry" => Ok(RunStatus::PendingRetry),
            _ => Err(RunStatusParseError(s.to_string())),
        }
    }
}

/// How many runs an environment has in each status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunStatusCounts {
    pub total: i64,
    pub running: i64,
    pub succeeded: i64,
    pub failed: i64,
    pub cancelled: i64,
    pub pending_retry: i64,
}

/// The parts of a run row that change as it progresses. Every write of a run's
/// `result` also changes one of these, so a poller compares versions and reads
/// the full row, which can hold a large result, only when they differ.
#[derive(Debug, Clone, PartialEq, FromRow)]
pub struct RunVersion {
    pub status_id: i16,
    pub stop_time: Option<DateTime<Utc>>,
    pub retry_attempt: i16,
    pub next_retry_at: Option<DateTime<Utc>>,
}

impl From<&Run> for RunVersion {
    fn from(run: &Run) -> Self {
        Self {
            status_id: run.status_id,
            stop_time: run.stop_time,
            retry_attempt: run.retry_attempt,
            next_retry_at: run.next_retry_at,
        }
    }
}

/// What a stream subscription checks about a run on every poll. It reads the
/// full row, which can hold a large result, only when it has something to
/// report about the run.
#[derive(Debug, Clone, PartialEq, FromRow)]
pub struct RunHead {
    pub run_id: Uuid,
    pub origin_run_id: Option<Uuid>,
    pub run_type_id: i16,
    pub status_id: i16,
    pub stop_time: Option<DateTime<Utc>>,
    pub retry_attempt: i16,
}

// Every subscriber runs this every second, so it must read `limit` rows, not
// the stream's history or the environment's. The `+` is for SQLite, which keeps
// no statistics here to tell a stream from an environment: it bars the indexes
// on `env_id`.
#[doc(hidden)]
pub const HEADS_BY_STREAM_PG: &str = "\
    SELECT run_id, origin_run_id, run_type_id, status_id, stop_time, retry_attempt FROM run \
    WHERE stream_id = $1 AND env_id = $2 ORDER BY start_time DESC LIMIT $3";
const HEADS_BY_STREAM_SQLITE: &str = "\
    SELECT run_id, origin_run_id, run_type_id, status_id, stop_time, retry_attempt FROM run \
    WHERE stream_id = ? AND +env_id = ? ORDER BY start_time DESC LIMIT ?";

/// What a handler run written by an earlier delivery of the same event means
/// for a redelivery. Event handler run ids derive from the event, so a
/// redelivered event finds the rows its earlier delivery wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EarlierDelivery {
    /// Still running: that delivery was cut short. Executing the handler
    /// again records its outcome on the same row.
    Running,
    /// Held for this redelivery by crash recovery
    /// ([`Run::hold_orphaned_runs_for_redelivery`]): reopen it, then execute.
    Held,
    /// Finished, or failed with its retry scheduled as a run of its own: the
    /// handler must not execute again.
    Finished,
}

impl EarlierDelivery {
    fn of(status_id: i16, next_retry_at: Option<DateTime<Utc>>) -> Self {
        match RunStatus::from_id(status_id) {
            Some(RunStatus::Succeeded | RunStatus::Failed | RunStatus::Cancelled) => Self::Finished,
            Some(RunStatus::PendingRetry) if next_retry_at.is_some() => Self::Finished,
            Some(RunStatus::PendingRetry) => Self::Held,
            Some(RunStatus::Running) | None => Self::Running,
        }
    }
}

/// The result of a run cancelled for `reason`.
pub(crate) fn cancellation(reason: &str) -> serde_json::Value {
    serde_json::json!({
        "$type": "::hot::run/Cancellation",
        "$val": {"msg": reason, "data": null}
    })
}

/// The row of an event handler run the worker writes itself, before or in
/// place of the run's own `run:start` (see [`Run::record_unstarted_run`] and
/// [`Run::open_event_run`]).
#[derive(Debug, Clone)]
pub struct UnstartedRun {
    pub run_id: Uuid,
    pub env_id: Uuid,
    pub stream_id: Uuid,
    pub build_id: Uuid,
    pub run_type_id: i16,
    pub origin_run_id: Option<Uuid>,
    pub event_id: Uuid,
    pub by_user_id: Uuid,
    pub retry_attempt: i16,
    pub event_handler_fn: String,
}

/// What narrows a run listing, beyond its status, type and time range.
#[derive(Debug, Clone, Copy, Default)]
pub struct RunScope<'a> {
    pub project_id: Option<&'a Uuid>,
    pub stream_id: Option<&'a Uuid>,
    /// The function a run executes, by its whole name.
    pub function: Option<&'a str>,
}

impl<'a> RunScope<'a> {
    pub fn project(project_id: Option<&'a Uuid>) -> Self {
        Self {
            project_id,
            ..Self::default()
        }
    }
}

/// SQL that keeps the runs in one of the named statuses.
///
/// It compares the run's own `status_id`, which the run indexes cover. A
/// condition on the joined `run_status.status` reads every run in the
/// environment to find a few. The IDs are part of the SQL rather than bound,
/// so a reused PostgreSQL plan still knows how rare the status is.
///
/// A name that isn't a status matches no runs.
fn status_filter(statuses: &[&str]) -> String {
    let ids = statuses
        .iter()
        .filter_map(|name| name.parse::<RunStatus>().ok())
        .map(|status| status.as_id());
    id_filter("r.status_id", ids)
}

/// SQL that keeps the runs of one of the named types. See [`status_filter`].
fn run_type_filter(run_types: &[&str]) -> String {
    let ids = run_types
        .iter()
        .filter_map(|name| name.parse::<RunType>().ok())
        .map(|run_type| run_type.as_id());
    id_filter("r.run_type_id", ids)
}

/// The function a run executes: what a `hot:call` or `hot:schedule` event
/// names, else its handler, which outlives its call rows, else its root call
/// or task. Any other event's data is the publisher's own, so a `fn` key in it
/// names nothing.
///
/// A run can have several root calls. Setting up a namespace's own values (a
/// store, a client) calls functions too, and those calls carry no source line,
/// so they come last. Arguments run before the function they are passed to, so
/// of the rest the latest is the one the run was started for.
const RUN_FUNCTION_POSTGRES: &str = "COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') \
     THEN e.event_data->>'fn' END, r.event_handler_fn, \
     (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), \
     (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1))";
const RUN_FUNCTION_SQLITE: &str = "COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') \
     THEN json_extract(e.event_data, '$.fn') END, r.event_handler_fn, \
     (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), \
     (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1))";

/// Whether a project has so few runs that SQLite had better read a listing from
/// them than walk the environment, newest first, until the page is full.
pub(crate) async fn project_has_few_runs(
    sqlite_pool: &sqlx::SqlitePool,
    project_id: &Uuid,
) -> Result<bool, sqlx::Error> {
    const FEW: i64 = 1000;
    let runs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM (SELECT 1 FROM build b JOIN run r ON r.build_id = b.build_id \
         WHERE b.project_id = ? LIMIT ?)",
    )
    .bind(project_id)
    .bind(FEW)
    .fetch_one(sqlite_pool)
    .await?;
    Ok(runs < FEW)
}

/// Keeps the runs in environment `$1`, for a query that also names a project.
///
/// The planner takes a run's build and its environment for independent, though
/// the build implies the environment. It expects few runs to match both, and
/// reads every run of the environment to intersect two indexes. `IS TRUE` keeps
/// this off the indexes, which leaves it the project's builds.
const PROJECT_ENV_POSTGRES: &str = "(r.env_id = $1) IS TRUE";

/// SQL for the IDs of one page of project `$2`'s runs in environment `$1`,
/// newest first, and by ID among runs that started together, so that no page
/// repeats or skips one. `$3` is the time range's cutoff, if it has one. The
/// page's limit, its offset and their sum are bound from `$param` on.
///
/// A build's newest runs come from its index in order, so each build reads no
/// more than the page. That holds only while nothing else narrows the runs.
#[doc(hidden)]
pub fn project_page_postgres(has_cutoff: bool, param: usize) -> String {
    let since = if has_cutoff {
        " AND r.start_time >= $3"
    } else {
        ""
    };
    let (limit, offset, end) = (param, param + 1, param + 2);
    format!(
        "SELECT newest.run_id FROM build b CROSS JOIN LATERAL (\
         SELECT r.run_id, r.start_time FROM run r WHERE r.build_id = b.build_id \
         AND {PROJECT_ENV_POSTGRES} AND r.run_type_id != 7{since} \
         ORDER BY r.start_time DESC, r.run_id DESC LIMIT ${end}) newest \
         WHERE b.project_id = $2 \
         ORDER BY newest.start_time DESC, newest.run_id DESC LIMIT ${limit} OFFSET ${offset}"
    )
}

/// The run id of an event's handler (`ns/var`): the same for every delivery of
/// the event, so a redelivery finds the runs earlier deliveries wrote, and what
/// queues a retry can name the run it will be. It derives from what a redeploy
/// keeps (the handler's project, namespace and name), not from the deployment's
/// `event_handler_id`, which every deploy and live build refresh replaces.
pub fn event_handler_run_id(
    event_id: Uuid,
    project_id: Uuid,
    event_type: &str,
    event_handler_fn: &str,
    retry_attempt: i16,
) -> Uuid {
    let identity =
        format!("{event_id}:{project_id}:{event_type}:{event_handler_fn}:{retry_attempt}");
    Uuid::new_v5(&Uuid::NAMESPACE_OID, identity.as_bytes())
}

#[derive(Debug, FromRow)]
pub struct RunStatusRecord {
    pub status_id: i16,
    pub status: String,
    pub sort_order: i16,
}

#[derive(Debug)]
pub struct RunTypeParseError(String);

impl std::fmt::Display for RunTypeParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Invalid run type: {}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunType {
    Call,
    Event,
    Schedule,
    Run,
    Eval,
    Repl,
    Task,
}

impl RunType {
    pub fn as_str(&self) -> &'static str {
        match self {
            RunType::Call => "call",
            RunType::Event => "event",
            RunType::Schedule => "schedule",
            RunType::Run => "run",
            RunType::Eval => "eval",
            RunType::Repl => "repl",
            RunType::Task => "task",
        }
    }

    pub fn as_id(&self) -> i16 {
        match self {
            RunType::Call => 1,
            RunType::Event => 2,
            RunType::Schedule => 3,
            RunType::Run => 4,
            RunType::Eval => 5,
            RunType::Repl => 6,
            RunType::Task => 7,
        }
    }

    pub fn from_id(id: i16) -> Option<Self> {
        match id {
            1 => Some(RunType::Call),
            2 => Some(RunType::Event),
            3 => Some(RunType::Schedule),
            4 => Some(RunType::Run),
            5 => Some(RunType::Eval),
            6 => Some(RunType::Repl),
            7 => Some(RunType::Task),
            _ => None,
        }
    }
}

impl std::fmt::Display for RunType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for RunType {
    type Err = RunTypeParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "call" => Ok(RunType::Call),
            "event" => Ok(RunType::Event),
            "schedule" => Ok(RunType::Schedule),
            "run" => Ok(RunType::Run),
            "eval" => Ok(RunType::Eval),
            "repl" => Ok(RunType::Repl),
            "task" => Ok(RunType::Task),
            _ => Err(RunTypeParseError(s.to_string())),
        }
    }
}

#[derive(Debug, FromRow)]
pub struct RunTypeRecord {
    pub run_type_id: i16,
    pub run_type: String,
    pub sort_order: i16,
}

#[derive(Debug, FromRow)]
pub struct Run {
    pub run_id: Uuid,
    pub env_id: Uuid,
    pub stream_id: Uuid,
    pub build_id: Option<Uuid>,
    pub run_type_id: i16,
    pub run_type: String,
    pub origin_run_id: Option<Uuid>,
    pub event_id: Option<Uuid>,
    pub start_time: DateTime<Utc>,
    pub stop_time: Option<DateTime<Utc>>,
    pub status_id: i16,
    pub status: String,
    pub by_user_id: Option<Uuid>,
    pub result: Option<serde_json::Value>, // JSON: Failure type for failed runs, return values for successful runs
    pub info: Option<serde_json::Value>, // JSON: Execution info - warnings, routing decisions, diagnostics (null when empty)
    pub project_id: Option<Uuid>,
    pub project_name: Option<String>,
    pub event_fn: Option<String>, // Function from a hot:call/hot:schedule event's data, else the run's handler, else its root call or task
    // Retry state fields (config is read from handler/schedule meta)
    pub retry_attempt: i16, // Current retry attempt (0 = first try)
    pub next_retry_at: Option<DateTime<Utc>>, // When to retry next (null = no pending retry)
    // Queue timing - when the event was enqueued (for calculating queue wait time)
    pub queued_at: Option<DateTime<Utc>>, // From event.created_at - null for non-event runs
    // Access attribution - links to the access audit record for API-initiated runs
    #[sqlx(default)]
    pub access_id: Option<Uuid>,
    // The event handler this run executes (`ns/var`), which its retries follow
    #[sqlx(default)]
    pub event_handler_fn: Option<String>,
    // Agent identity — qualified type name when run was produced by an agent handler
    #[sqlx(default)]
    pub agent_type: Option<String>,
}

/// Remembers that a run's row is in the database, so callers within one run
/// insert it once. Shared by a run's VM and its parallel worker VMs.
///
/// It holds one run at a time: a VM reused for another run gets a fresh cell
/// because the run id no longer matches. Concurrent callers wait on the first
/// insert instead of racing it, and a failed or cancelled insert leaves the
/// cell empty for the next caller to retry.
#[derive(Debug, Default)]
pub struct RunRowMemo {
    slot: parking_lot::Mutex<Option<(Uuid, std::sync::Arc<tokio::sync::OnceCell<()>>)>>,
}

impl RunRowMemo {
    /// Run `insert`, which writes this run's row, unless the row is already
    /// known to exist. Callers that arrive while another caller's insert is
    /// in flight wait for it. Returns whether this caller's `insert` ran.
    pub async fn ensure_with<E, F, Fut>(&self, run_id: Uuid, insert: F) -> Result<bool, E>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), E>>,
    {
        let cell = self.cell(run_id);
        let ran = std::sync::atomic::AtomicBool::new(false);
        cell.get_or_try_init(|| {
            ran.store(true, std::sync::atomic::Ordering::Relaxed);
            insert()
        })
        .await?;
        Ok(ran.load(std::sync::atomic::Ordering::Relaxed))
    }

    fn cell(&self, run_id: Uuid) -> std::sync::Arc<tokio::sync::OnceCell<()>> {
        let mut slot = self.slot.lock();
        match &*slot {
            Some((id, cell)) if *id == run_id => std::sync::Arc::clone(cell),
            _ => {
                let cell = std::sync::Arc::new(tokio::sync::OnceCell::new());
                *slot = Some((run_id, std::sync::Arc::clone(&cell)));
                cell
            }
        }
    }
}

impl Run {
    /// The event that retries run `run_id` as attempt `retry_attempt`: the same
    /// one however often it takes to queue it.
    pub fn retry_event_id(run_id: &Uuid, retry_attempt: i16) -> Uuid {
        Uuid::new_v5(run_id, format!("retry:{retry_attempt}").as_bytes())
    }

    /// The run a retry of this run's handler will be, on the retry's event and
    /// as its attempt. A run from before runs named their handler retries on
    /// all the event's handlers, so no one run is its retry.
    pub fn retry_run_id(
        &self,
        event_id: Uuid,
        event_type: &str,
        retry_attempt: i16,
    ) -> Option<Uuid> {
        Some(event_handler_run_id(
            event_id,
            self.project_id?,
            event_type,
            self.event_handler_fn.as_deref()?,
            retry_attempt,
        ))
    }

    /// Get run by ID with status information
    pub async fn get_run_with_status(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
    ) -> Result<Run, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let run = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN e.event_data->>'fn' END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at, r.access_id FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.run_id = $1"
                )
                .bind(run_id)
                .fetch_one(pg_pool)
                .await?;
                Ok(run)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let run = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN json_extract(e.event_data, '$.fn') END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at, r.access_id FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.run_id = ?"
                )
                .bind(run_id)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(run)
            }
        }
    }

    /// Get run by ID
    pub async fn get_run(db: &crate::db::DatabasePool, run_id: &Uuid) -> Result<Run, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let run = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, r.event_handler_fn, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN e.event_data->>'fn' END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at, r.access_id FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.run_id = $1"
                )
                .bind(run_id)
                .fetch_optional(pg_pool)
                .await
                .inspect_err(|e| tracing::error!("db error in Run::get_run: {}", e))?
                .ok_or(RunError::NotFound)?;
                Ok(run)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let run = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, r.event_handler_fn, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN json_extract(e.event_data, '$.fn') END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at, r.access_id FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.run_id = ?"
                )
                .bind(run_id)
                .fetch_optional(sqlite_pool)
                .await
                .inspect_err(|e| tracing::error!("db error in Run::get_run: {}", e))?
                .ok_or(RunError::NotFound)?;
                Ok(run)
            }
        }
    }

    /// The run's current [`RunVersion`].
    pub async fn get_version(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
    ) -> Result<RunVersion, RunError> {
        let version = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_as(
                    "SELECT status_id, stop_time, retry_attempt, next_retry_at FROM run WHERE run_id = $1",
                )
                .bind(run_id)
                .fetch_optional(pg_pool)
                .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_as(
                    "SELECT status_id, stop_time, retry_attempt, next_retry_at FROM run WHERE run_id = ?",
                )
                .bind(run_id)
                .fetch_optional(sqlite_pool)
                .await?
            }
        };
        version.ok_or(RunError::NotFound)
    }

    /// Why the run was cancelled, if it was.
    pub async fn cancellation_reason(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
    ) -> Result<Option<String>, RunError> {
        let query = "SELECT result FROM run WHERE run_id = $1 AND status_id = $2";
        macro_rules! result {
            ($pool:expr) => {
                sqlx::query_scalar(query)
                    .bind(run_id)
                    .bind(RunStatus::Cancelled.as_id())
                    .fetch_optional($pool)
                    .await?
            };
        }
        let result: Option<Option<serde_json::Value>> = match db {
            crate::db::DatabasePool::Postgres(pool) => result!(pool),
            crate::db::DatabasePool::Sqlite(pool) => result!(pool),
        };
        Ok(result.map(|result| {
            let reason = result.as_ref().and_then(|r| r["$val"]["msg"].as_str());
            reason.unwrap_or_default().to_string()
        }))
    }

    /// Get count of runs
    pub async fn get_count(db: &crate::db::DatabasePool) -> Result<i64, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM run")
                    .fetch_one(pg_pool)
                    .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM run")
                    .fetch_one(sqlite_pool)
                    .await?;
                Ok(count)
            }
        }
    }

    /// Get count of runs by environment
    pub async fn get_count_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
    ) -> Result<i64, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM run WHERE env_id = $1 AND run_type_id != 7",
                )
                .bind(env_id)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM run WHERE env_id = ? AND run_type_id != 7",
                )
                .bind(env_id)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }

    /// Get count of runs by status and environment
    pub async fn get_count_by_status_and_env(
        db: &crate::db::DatabasePool,
        status: &RunStatus,
        env_id: &Uuid,
    ) -> Result<i64, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM run WHERE status_id = $1 AND env_id = $2 AND run_type_id != 7",
                )
                .bind(status.as_id())
                .bind(env_id)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM run WHERE status_id = ? AND env_id = ? AND run_type_id != 7",
                )
                .bind(status.as_id())
                .bind(env_id)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }

    /// Count an environment's runs by status in one query, leaving out task
    /// runs as every other run count does.
    pub async fn get_all_status_counts_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
    ) -> Result<RunStatusCounts, RunError> {
        let rows: Vec<(i16, i64)> = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_as(
                    "SELECT status_id, COUNT(*) FROM run WHERE env_id = $1 AND run_type_id != 7 GROUP BY status_id",
                )
                .bind(env_id)
                .fetch_all(pg_pool)
                .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                // Left to choose, SQLite takes the full (env, status, start)
                // index and reads every run's row for its type. The partial
                // index already leaves task runs out.
                sqlx::query_as(
                    "SELECT status_id, COUNT(*) FROM run INDEXED BY idx_run_env_status_start_non_task WHERE env_id = ? AND run_type_id != 7 GROUP BY status_id",
                )
                .bind(env_id)
                .fetch_all(sqlite_pool)
                .await?
            }
        };
        let mut counts = RunStatusCounts::default();
        for (status_id, count) in rows {
            counts.total += count;
            match RunStatus::from_id(status_id) {
                Some(RunStatus::Running) => counts.running = count,
                Some(RunStatus::Succeeded) => counts.succeeded = count,
                Some(RunStatus::Failed) => counts.failed = count,
                Some(RunStatus::Cancelled) => counts.cancelled = count,
                Some(RunStatus::PendingRetry) => counts.pending_retry = count,
                None => {}
            }
        }
        Ok(counts)
    }

    /// Get count of runs by status, environment, and time range
    pub async fn get_count_by_status_time_and_env(
        db: &crate::db::DatabasePool,
        status: &RunStatus,
        env_id: &Uuid,
        start_time: DateTime<Utc>,
    ) -> Result<i64, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM run WHERE status_id = $1 AND env_id = $2 AND start_time >= $3 AND run_type_id != 7",
                )
                .bind(status.as_id())
                .bind(env_id)
                .bind(start_time)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM run WHERE status_id = ? AND env_id = ? AND start_time >= ? AND run_type_id != 7",
                )
                .bind(status.as_id())
                .bind(env_id)
                .bind(start_time)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }

    /// Get count of runs by run type, environment, and time range
    pub async fn get_count_by_type_time_and_env(
        db: &crate::db::DatabasePool,
        run_type: &RunType,
        env_id: &Uuid,
        start_time: DateTime<Utc>,
    ) -> Result<i64, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM run WHERE run_type_id = $1 AND env_id = $2 AND start_time >= $3",
                )
                .bind(run_type.as_id())
                .bind(env_id)
                .bind(start_time)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM run WHERE run_type_id = ? AND env_id = ? AND start_time >= ?",
                )
                .bind(run_type.as_id())
                .bind(env_id)
                .bind(start_time)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }

    /// Get count of runs by status, environment, time range, AND filtered by run types
    pub async fn get_count_by_status_time_env_and_types(
        db: &crate::db::DatabasePool,
        status: &RunStatus,
        env_id: &Uuid,
        start_time: DateTime<Utc>,
        run_types: &[&str],
    ) -> Result<i64, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let run_type_placeholders = (1..=run_types.len())
                    .map(|i| format!("${}", i + 3))
                    .collect::<Vec<String>>()
                    .join(", ");

                let query = format!(
                    "SELECT COUNT(*) FROM run r JOIN run_type rt ON r.run_type_id = rt.run_type_id WHERE r.status_id = $1 AND r.env_id = $2 AND r.start_time >= $3 AND rt.run_type IN ({})",
                    run_type_placeholders
                );

                let mut q = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query.as_str()))
                    .bind(status.as_id())
                    .bind(env_id)
                    .bind(start_time);

                for run_type in run_types {
                    q = q.bind(*run_type);
                }

                let count = q.fetch_one(pg_pool).await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let run_type_placeholders = (0..run_types.len())
                    .map(|_| "?")
                    .collect::<Vec<&str>>()
                    .join(", ");

                let query = format!(
                    "SELECT COUNT(*) FROM run r JOIN run_type rt ON r.run_type_id = rt.run_type_id WHERE r.status_id = ? AND r.env_id = ? AND r.start_time >= ? AND rt.run_type IN ({})",
                    run_type_placeholders
                );

                let mut q = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query.as_str()))
                    .bind(status.as_id())
                    .bind(env_id)
                    .bind(start_time);

                for run_type in run_types {
                    q = q.bind(*run_type);
                }

                let count = q.fetch_one(sqlite_pool).await?;
                Ok(count)
            }
        }
    }

    /// Get count of runs by run type, environment, time range, AND filtered by statuses
    pub async fn get_count_by_type_time_env_and_statuses(
        db: &crate::db::DatabasePool,
        run_type: &RunType,
        env_id: &Uuid,
        start_time: DateTime<Utc>,
        statuses: &[&str],
    ) -> Result<i64, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let query = format!(
                    "SELECT COUNT(*) FROM run r WHERE r.run_type_id = $1 AND r.env_id = $2 AND r.start_time >= $3 AND {}",
                    status_filter(statuses)
                );

                let count = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query.as_str()))
                    .bind(run_type.as_id())
                    .bind(env_id)
                    .bind(start_time)
                    .fetch_one(pg_pool)
                    .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let query = format!(
                    "SELECT COUNT(*) FROM run r WHERE r.run_type_id = ? AND r.env_id = ? AND r.start_time >= ? AND {}",
                    status_filter(statuses)
                );

                let count = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query.as_str()))
                    .bind(run_type.as_id())
                    .bind(env_id)
                    .bind(start_time)
                    .fetch_one(sqlite_pool)
                    .await?;
                Ok(count)
            }
        }
    }

    /// Get runs by environment ID with status information
    pub async fn get_runs_by_env_with_status(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Run>, RunError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let runs = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id WHERE r.env_id = $1 ORDER BY r.start_time DESC LIMIT $2 OFFSET $3"
                )
                .bind(env_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(pg_pool)
                .await?;
                Ok(runs)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let runs = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id WHERE r.env_id = ? ORDER BY r.start_time DESC LIMIT ? OFFSET ?"
                )
                .bind(env_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(sqlite_pool)
                .await?;
                Ok(runs)
            }
        }
    }

    /// Get runs by environment ID
    pub async fn get_runs_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Run>, RunError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        tracing::info!(
            "🔍 get_runs_by_env: env_id={}, limit={}, offset={}",
            env_id,
            limit,
            offset
        );

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let runs = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN e.event_data->>'fn' END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.env_id = $1 AND r.run_type_id != 7 ORDER BY r.start_time DESC LIMIT $2 OFFSET $3"
                )
                .bind(env_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(pg_pool)
                .await?;
                Ok(runs)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let result = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN json_extract(e.event_data, '$.fn') END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.env_id = ? AND r.run_type_id != 7 ORDER BY r.start_time DESC LIMIT ? OFFSET ?"
                )
                .bind(env_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(sqlite_pool)
                .await;

                match result {
                    Ok(runs) => {
                        tracing::debug!(
                            "get_runs_by_env: returned {} runs from SQLite",
                            runs.len()
                        );
                        Ok(runs)
                    }
                    Err(e) => {
                        tracing::error!("get_runs_by_env: SQLite query error: {}", e);
                        Err(RunError::Database(e))
                    }
                }
            }
        }
    }

    /// Get runs by user ID
    pub async fn get_runs_by_user(
        db: &crate::db::DatabasePool,
        user_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Run>, RunError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let runs = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id WHERE r.by_user_id = $1 ORDER BY r.start_time DESC LIMIT $2 OFFSET $3"
                )
                .bind(user_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(pg_pool)
                .await?;
                Ok(runs)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let runs = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id WHERE r.by_user_id = ? ORDER BY r.start_time DESC LIMIT ? OFFSET ?"
                )
                .bind(user_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(sqlite_pool)
                .await?;
                Ok(runs)
            }
        }
    }

    /// Get filtered runs by environment with pagination.
    ///
    /// `time_range_cutoff` filters to runs whose `start_time` is at or after
    /// the supplied UTC timestamp. Pass `None` for "all time". The handler
    /// is responsible for translating the user's ISO 8601 `time_range`
    /// query parameter into a cutoff via [`crate::time_range::parse_time_range_cutoff`].
    #[allow(clippy::too_many_arguments)]
    pub async fn get_filtered_runs_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        statuses: Option<&[&str]>,
        run_types: Option<&[&str]>,
        time_range_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        scope: RunScope<'_>,
        search_term: Option<&str>, // Optional search term for Run ID, Stream ID, Project Name, Run Type
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Run>, RunError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);
        let id_search = IdSearch::parse(search_term);
        let page_first = scope.project_id.is_some()
            && scope.stream_id.is_none()
            && scope.function.is_none()
            && id_search.is_none();

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                // Build dynamic WHERE clauses (exclude task-type runs from listings)
                let mut where_clauses = vec![
                    "r.env_id = $1".to_string(),
                    "r.run_type_id != 7".to_string(),
                ];
                let mut param_count = 2; // Start at 2 since $1 is env_id

                // Add the filters that narrow what the listing covers
                if scope.project_id.is_some() {
                    where_clauses.push(format!("b.project_id = ${}", param_count));
                    param_count += 1;
                }
                if scope.stream_id.is_some() {
                    where_clauses.push(format!("r.stream_id = ${}", param_count));
                    param_count += 1;
                }
                if scope.function.is_some() {
                    where_clauses.push(format!("{RUN_FUNCTION_POSTGRES} = ${}", param_count));
                    param_count += 1;
                }

                // Add time range filter
                if time_range_cutoff.is_some() {
                    where_clauses.push(format!("r.start_time >= ${}", param_count));
                    param_count += 1;
                }

                if let Some(search) = &id_search
                    && search.uuid().is_some()
                {
                    // UUID detected: exact match on UUID fields + pattern match on text fields
                    // This allows finding UUIDs in user data (results, event_data, etc.)
                    let base = param_count;
                    where_clauses.push(format!(
                        "(r.run_id = ${} OR r.stream_id = ${} OR p.name ILIKE ${} OR rt.run_type ILIKE ${} OR COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN e.event_data->>'fn' END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1)) ILIKE ${} OR CAST(r.result AS TEXT) ILIKE ${})",
                        base, base+1, base+2, base+3, base+4, base+5
                    ));
                    param_count += 6;
                } else if let Some(search) = &id_search
                    && search.is_short_id()
                {
                    // Short ID detected (12 hex chars): pattern match on UUID suffix + text fields
                    let base = param_count;
                    where_clauses.push(format!(
                        "(CAST(r.run_id AS TEXT) ILIKE ${} OR CAST(r.stream_id AS TEXT) ILIKE ${} OR CAST(r.event_id AS TEXT) ILIKE ${} OR CAST(r.origin_run_id AS TEXT) ILIKE ${} OR p.name ILIKE ${} OR rt.run_type ILIKE ${} OR COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN e.event_data->>'fn' END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1)) ILIKE ${} OR CAST(r.result AS TEXT) ILIKE ${})",
                        base, base+1, base+2, base+3, base+4, base+5, base+6, base+7
                    ));
                    param_count += 8;
                } else if id_search.is_some() {
                    // Pattern matching for non-UUID searches
                    let base = param_count;
                    where_clauses.push(format!(
                        "(p.name ILIKE ${} OR rt.run_type ILIKE ${} OR COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN e.event_data->>'fn' END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1)) ILIKE ${} OR CAST(r.result AS TEXT) ILIKE ${})",
                        base, base+1, base+2, base+3
                    ));
                    param_count += 4;
                }

                // Add status and run type filters
                let statuses = statuses.filter(|names| !names.is_empty());
                let run_types = run_types.filter(|names| !names.is_empty());
                if let Some(statuses) = statuses {
                    where_clauses.push(status_filter(statuses));
                }
                if let Some(run_types) = run_types {
                    where_clauses.push(run_type_filter(run_types));
                }

                // The page of a project's runs is chosen from the runs alone, and
                // joined to the rest after. With a status or type filter, a build
                // could be read to its end for a match, where the environment's
                // indexes have the matching runs in order.
                let page_first = page_first && statuses.is_none() && run_types.is_none();
                let (source, rest) = if page_first {
                    let page = project_page_postgres(time_range_cutoff.is_some(), param_count);
                    (
                        format!("({page}) page JOIN run r ON r.run_id = page.run_id"),
                        "ORDER BY r.start_time DESC, r.run_id DESC".to_string(),
                    )
                } else {
                    (
                        "run r".to_string(),
                        format!(
                            "WHERE {} ORDER BY r.start_time DESC, r.run_id DESC LIMIT ${} OFFSET ${}",
                            where_clauses.join(" AND "),
                            param_count,
                            param_count + 1
                        ),
                    )
                };
                let query = format!(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN e.event_data->>'fn' END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at FROM {source} JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id {rest}"
                );

                let mut q =
                    sqlx::query_as::<_, Run>(sqlx::AssertSqlSafe(query.as_str())).bind(env_id);

                // Bind what narrows the listing, in the order of its clauses
                if let Some(proj_id) = scope.project_id {
                    q = q.bind(proj_id);
                }
                if let Some(stream_id) = scope.stream_id {
                    q = q.bind(stream_id);
                }
                if let Some(function) = scope.function {
                    q = q.bind(function);
                }

                // Bind time range parameter
                if let Some(cutoff) = time_range_cutoff {
                    q = q.bind(cutoff);
                }

                if let Some(search) = &id_search
                    && let Some(uuid) = search.uuid()
                {
                    // Bind UUID for exact matching on UUID fields
                    q = q.bind(uuid); // run_id
                    q = q.bind(uuid); // stream_id
                    // Also bind pattern for searching UUID string in text fields
                    q = q.bind(search.text_pattern()); // project name
                    q = q.bind(search.text_pattern()); // run_type
                    q = q.bind(search.text_pattern()); // function name
                    q = q.bind(search.text_pattern()); // result (may contain UUIDs)
                } else if let Some(search) = &id_search
                    && let Some(suffix_pattern) = search.suffix_pattern()
                {
                    // Bind short ID suffix pattern for UUID fields + regular pattern for text fields
                    q = q.bind(suffix_pattern); // run_id suffix
                    q = q.bind(suffix_pattern); // stream_id suffix
                    q = q.bind(suffix_pattern); // event_id suffix
                    q = q.bind(suffix_pattern); // origin_run_id suffix
                    q = q.bind(search.text_pattern()); // project name
                    q = q.bind(search.text_pattern()); // run_type
                    q = q.bind(search.text_pattern()); // function name
                    q = q.bind(search.text_pattern()); // result
                } else if let Some(search) = &id_search {
                    // Bind for ILIKE pattern matching
                    q = q.bind(search.text_pattern()); // project name
                    q = q.bind(search.text_pattern()); // run_type
                    q = q.bind(search.text_pattern()); // function name
                    q = q.bind(search.text_pattern()); // result
                }

                // Bind limit and offset
                q = q.bind(limit).bind(offset);
                if page_first {
                    q = q.bind(limit.saturating_add(offset));
                }

                let runs = q.fetch_all(pg_pool).await?;
                Ok(runs)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                // Build dynamic WHERE clauses (exclude task-type runs from listings)
                let mut where_clauses =
                    vec!["r.env_id = ?".to_string(), "r.run_type_id != 7".to_string()];

                // Add the filters that narrow what the listing covers
                if scope.project_id.is_some() {
                    where_clauses.push("b.project_id = ?".to_string());
                }
                if scope.stream_id.is_some() {
                    where_clauses.push("r.stream_id = ?".to_string());
                }
                if scope.function.is_some() {
                    where_clauses.push(format!("{RUN_FUNCTION_SQLITE} = ?"));
                }

                // Add time range filter (cutoff bound below, after env_id/project_id binds)
                let time_cutoff = time_range_cutoff.map(since_binds);
                if time_cutoff.is_some() {
                    where_clauses.push(since_clause("r.start_time"));
                }

                if let Some(search) = &id_search
                    && search.uuid().is_some()
                {
                    // UUID detected: exact match on UUID fields + pattern match on text fields
                    where_clauses.push(
                        "(r.run_id = ? OR r.stream_id = ? OR p.name LIKE ? OR rt.run_type LIKE ? OR COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN json_extract(e.event_data, '$.fn') END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1)) LIKE ? OR CAST(r.result AS TEXT) LIKE ?)".to_string()
                    );
                } else if let Some(search) = &id_search
                    && search.is_short_id()
                {
                    // Short ID detected (12 hex chars): pattern match on UUID suffix + text fields
                    where_clauses.push(
                        "(LOWER(HEX(r.run_id)) LIKE ? OR LOWER(HEX(r.stream_id)) LIKE ? OR LOWER(HEX(r.event_id)) LIKE ? OR LOWER(HEX(r.origin_run_id)) LIKE ? OR p.name LIKE ? OR rt.run_type LIKE ? OR COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN json_extract(e.event_data, '$.fn') END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1)) LIKE ? OR CAST(r.result AS TEXT) LIKE ?)"
                            .to_string(),
                    );
                } else if id_search.is_some() {
                    // Pattern matching for non-UUID searches
                    where_clauses.push(
                        "(p.name LIKE ? OR rt.run_type LIKE ? OR COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN json_extract(e.event_data, '$.fn') END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1)) LIKE ? OR CAST(r.result AS TEXT) LIKE ?)"
                            .to_string(),
                    );
                }

                // Add status and run type filters
                if let Some(statuses) = statuses.filter(|names| !names.is_empty()) {
                    where_clauses.push(status_filter(statuses));
                }
                if let Some(run_types) = run_types.filter(|names| !names.is_empty()) {
                    where_clauses.push(run_type_filter(run_types));
                }

                let where_clause = where_clauses.join(" AND ");

                // Runs that started together come as they were inserted, which is the
                // order that the indexes have them in.
                // A project with few runs has its page chosen first, from those. Any
                // other comes from the environment's runs, newest first. A `+` keeps
                // it on that path: it bars the index on `build_id`, which would have
                // it read and sort the whole project.
                let page_first = match scope.project_id {
                    Some(project_id) if page_first => {
                        project_has_few_runs(sqlite_pool, project_id).await?
                    }
                    _ => false,
                };
                let (source, build_id, rest) = if page_first {
                    (
                        format!(
                            "(SELECT r.run_id FROM build b JOIN run r ON r.build_id = b.build_id \
                             WHERE {where_clause} ORDER BY r.start_time DESC, r.rowid LIMIT ? OFFSET ?) page \
                             JOIN run r ON r.run_id = page.run_id"
                        ),
                        "r.build_id",
                        "ORDER BY r.start_time DESC, r.rowid".to_string(),
                    )
                } else {
                    (
                        "run r".to_string(),
                        "+r.build_id",
                        format!(
                            "WHERE {where_clause} ORDER BY r.start_time DESC, r.rowid LIMIT ? OFFSET ?"
                        ),
                    )
                };
                let query = format!(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN json_extract(e.event_data, '$.fn') END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at FROM {source} JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON {build_id} = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id {rest}"
                );

                let mut q =
                    sqlx::query_as::<_, Run>(sqlx::AssertSqlSafe(query.as_str())).bind(env_id);

                // Bind what narrows the listing, in the order of its clauses
                if let Some(proj_id) = scope.project_id {
                    q = q.bind(proj_id);
                }
                if let Some(stream_id) = scope.stream_id {
                    q = q.bind(stream_id);
                }
                if let Some(function) = scope.function {
                    q = q.bind(function);
                }

                // Bind time range cutoff (matches the `since_clause` above)
                if let Some([day, instant]) = &time_cutoff {
                    q = q.bind(day).bind(instant);
                }

                if let Some(search) = &id_search
                    && let Some(uuid) = search.uuid()
                {
                    // Bind UUID for exact matching on UUID fields
                    q = q.bind(uuid); // run_id
                    q = q.bind(uuid); // stream_id
                    // Also bind pattern for searching UUID string in text fields
                    q = q.bind(search.text_pattern()); // project name
                    q = q.bind(search.text_pattern()); // run_type
                    q = q.bind(search.text_pattern()); // function name
                    q = q.bind(search.text_pattern()); // result (may contain UUIDs)
                } else if let Some(search) = &id_search
                    && let Some(suffix_pattern) = search.suffix_pattern()
                {
                    // Bind short ID suffix pattern for UUID fields + regular pattern for text fields
                    q = q.bind(suffix_pattern); // run_id suffix
                    q = q.bind(suffix_pattern); // stream_id suffix
                    q = q.bind(suffix_pattern); // event_id suffix
                    q = q.bind(suffix_pattern); // origin_run_id suffix
                    q = q.bind(search.text_pattern()); // project name
                    q = q.bind(search.text_pattern()); // run_type
                    q = q.bind(search.text_pattern()); // function name
                    q = q.bind(search.text_pattern()); // result
                } else if let Some(search) = &id_search {
                    // Bind for LIKE pattern matching
                    q = q.bind(search.text_pattern()); // project name
                    q = q.bind(search.text_pattern()); // run_type
                    q = q.bind(search.text_pattern()); // function name
                    q = q.bind(search.text_pattern()); // result
                }

                // Bind limit and offset
                q = q.bind(limit).bind(offset);

                let runs = q.fetch_all(sqlite_pool).await?;
                Ok(runs)
            }
        }
    }

    /// Get count of filtered runs by environment.
    ///
    /// See [`Self::get_filtered_runs_by_env`] for the meaning of `time_range_cutoff`.
    pub async fn get_filtered_count_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        statuses: Option<&[&str]>,
        run_types: Option<&[&str]>,
        time_range_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        scope: RunScope<'_>,
        search_term: Option<&str>, // Optional search term
    ) -> Result<i64, RunError> {
        // Only the function filter reads a run's event.
        let event_join = if scope.function.is_some() {
            " LEFT JOIN event e ON r.event_id = e.event_id"
        } else {
            ""
        };
        // Only the search reads a run type's name.
        let id_search = IdSearch::parse(search_term);
        let run_type_join = if id_search.is_some() {
            " JOIN run_type rt ON r.run_type_id = rt.run_type_id"
        } else {
            ""
        };
        // Only the search reads a project's name, and only the project filter a
        // build's project. SQLite doesn't drop the joins itself, and reads every
        // run's row for them.
        let project_join = if id_search.is_some() {
            " LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id"
        } else if scope.project_id.is_some() {
            " LEFT JOIN build b ON r.build_id = b.build_id"
        } else {
            ""
        };
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                // Build dynamic WHERE clauses (exclude task-type runs from counts)
                let mut where_clauses = vec![
                    "r.env_id = $1".to_string(),
                    "r.run_type_id != 7".to_string(),
                ];
                let mut param_count = 2; // Start at 2 since $1 is env_id

                // Add the filters that narrow what the listing covers
                if scope.project_id.is_some() {
                    // The environment's indexes find runs of one status or type.
                    let narrowed = [statuses, run_types]
                        .into_iter()
                        .flatten()
                        .any(|names| !names.is_empty());
                    if !narrowed {
                        where_clauses[0] = PROJECT_ENV_POSTGRES.to_string();
                    }
                    where_clauses.push(format!("b.project_id = ${}", param_count));
                    param_count += 1;
                }
                if scope.stream_id.is_some() {
                    where_clauses.push(format!("r.stream_id = ${}", param_count));
                    param_count += 1;
                }
                if scope.function.is_some() {
                    where_clauses.push(format!("{RUN_FUNCTION_POSTGRES} = ${}", param_count));
                    param_count += 1;
                }

                // Add time range filter
                if time_range_cutoff.is_some() {
                    where_clauses.push(format!("r.start_time >= ${}", param_count));
                    param_count += 1;
                }

                if let Some(search) = &id_search
                    && search.uuid().is_some()
                {
                    // UUID detected: exact match on UUID fields + pattern match on text fields
                    where_clauses.push(format!(
                        "(r.run_id = ${} OR r.stream_id = ${} OR p.name ILIKE ${} OR rt.run_type ILIKE ${})",
                        param_count, param_count + 1, param_count + 2, param_count + 3
                    ));
                } else if let Some(search) = &id_search
                    && search.is_short_id()
                {
                    // Short ID detected (12 hex chars): pattern match on UUID suffix + text fields
                    let base = param_count;
                    where_clauses.push(format!(
                        "(CAST(r.run_id AS TEXT) ILIKE ${} OR CAST(r.stream_id AS TEXT) ILIKE ${} OR p.name ILIKE ${} OR rt.run_type ILIKE ${})",
                        base, base + 1, base + 2, base + 3
                    ));
                } else if id_search.is_some() {
                    // Pattern matching for non-UUID searches
                    let base = param_count;
                    where_clauses.push(format!(
                        "(p.name ILIKE ${} OR rt.run_type ILIKE ${})",
                        base,
                        base + 1
                    ));
                }

                // Add status and run type filters
                if let Some(statuses) = statuses.filter(|names| !names.is_empty()) {
                    where_clauses.push(status_filter(statuses));
                }
                if let Some(run_types) = run_types.filter(|names| !names.is_empty()) {
                    where_clauses.push(run_type_filter(run_types));
                }

                let where_clause = where_clauses.join(" AND ");

                let query = format!(
                    "SELECT COUNT(*) FROM run r{run_type_join}{project_join}{event_join} WHERE {}",
                    where_clause
                );

                // Without a project, planned for this environment each time: a
                // reused plan is one for an average environment, and counts the
                // runs of a large one without the parallel workers that they are
                // worth. A project's count has the better plan when it is reused.
                let mut q = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query.as_str()))
                    .persistent(scope.project_id.is_some())
                    .bind(env_id);

                // Bind what narrows the listing, in the order of its clauses
                if let Some(proj_id) = scope.project_id {
                    q = q.bind(proj_id);
                }
                if let Some(stream_id) = scope.stream_id {
                    q = q.bind(stream_id);
                }
                if let Some(function) = scope.function {
                    q = q.bind(function);
                }

                // Bind time range cutoff
                if let Some(cutoff) = time_range_cutoff {
                    q = q.bind(cutoff);
                }

                if let Some(search) = &id_search
                    && let Some(uuid) = search.uuid()
                {
                    // Bind UUID for exact matching on UUID fields
                    q = q.bind(uuid); // run_id
                    q = q.bind(uuid); // stream_id
                    // Also bind pattern for searching UUID string in text fields
                    q = q.bind(search.text_pattern()); // project name
                    q = q.bind(search.text_pattern()); // run_type
                } else if let Some(search) = &id_search
                    && let Some(suffix_pattern) = search.suffix_pattern()
                {
                    // Bind short ID suffix pattern for UUID fields + regular pattern for text fields
                    q = q.bind(suffix_pattern); // run_id suffix
                    q = q.bind(suffix_pattern); // stream_id suffix
                    q = q.bind(search.text_pattern()); // project name
                    q = q.bind(search.text_pattern()); // run_type
                } else if let Some(search) = &id_search {
                    // Bind for ILIKE pattern matching
                    q = q.bind(search.text_pattern()); // project name
                    q = q.bind(search.text_pattern()); // run_type
                }

                let count = q.fetch_one(pg_pool).await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                // Build dynamic WHERE clauses (exclude task-type runs from counts)
                let mut where_clauses =
                    vec!["r.env_id = ?".to_string(), "r.run_type_id != 7".to_string()];

                // Add the filters that narrow what the listing covers
                if scope.project_id.is_some() {
                    where_clauses.push("b.project_id = ?".to_string());
                }
                if scope.stream_id.is_some() {
                    where_clauses.push("r.stream_id = ?".to_string());
                }
                if scope.function.is_some() {
                    where_clauses.push(format!("{RUN_FUNCTION_SQLITE} = ?"));
                }
                let time_cutoff = time_range_cutoff.map(since_binds);
                if time_cutoff.is_some() {
                    where_clauses.push(since_clause("r.start_time"));
                }

                if let Some(search) = &id_search
                    && search.uuid().is_some()
                {
                    // UUID detected: exact match on UUID fields + pattern match on text fields
                    where_clauses.push(
                        "(r.run_id = ? OR r.stream_id = ? OR p.name LIKE ? OR rt.run_type LIKE ?)"
                            .to_string(),
                    );
                } else if let Some(search) = &id_search
                    && search.is_short_id()
                {
                    // Short ID detected (12 hex chars): pattern match on UUID suffix + text fields
                    where_clauses.push(
                        "(LOWER(HEX(r.run_id)) LIKE ? OR LOWER(HEX(r.stream_id)) LIKE ? OR p.name LIKE ? OR rt.run_type LIKE ?)"
                            .to_string(),
                    );
                } else if id_search.is_some() {
                    // Pattern matching for non-UUID searches
                    where_clauses.push("(p.name LIKE ? OR rt.run_type LIKE ?)".to_string());
                }

                // Add status and run type filters
                if let Some(statuses) = statuses.filter(|names| !names.is_empty()) {
                    where_clauses.push(status_filter(statuses));
                }
                if let Some(run_types) = run_types.filter(|names| !names.is_empty()) {
                    where_clauses.push(run_type_filter(run_types));
                }

                let where_clause = where_clauses.join(" AND ");

                let query = format!(
                    "SELECT COUNT(*) FROM run r{run_type_join}{project_join}{event_join} WHERE {}",
                    where_clause
                );

                let mut q =
                    sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query.as_str())).bind(env_id);

                // Bind what narrows the listing, in the order of its clauses
                if let Some(proj_id) = scope.project_id {
                    q = q.bind(proj_id);
                }
                if let Some(stream_id) = scope.stream_id {
                    q = q.bind(stream_id);
                }
                if let Some(function) = scope.function {
                    q = q.bind(function);
                }

                // Bind time range cutoff (matches the `since_clause` above)
                if let Some([day, instant]) = &time_cutoff {
                    q = q.bind(day).bind(instant);
                }

                if let Some(search) = &id_search
                    && let Some(uuid) = search.uuid()
                {
                    // Bind UUID for exact matching on UUID fields
                    q = q.bind(uuid); // run_id
                    q = q.bind(uuid); // stream_id
                    // Also bind pattern for searching UUID string in text fields
                    q = q.bind(search.text_pattern()); // project name
                    q = q.bind(search.text_pattern()); // run_type
                } else if let Some(search) = &id_search
                    && let Some(suffix_pattern) = search.suffix_pattern()
                {
                    // Bind short ID suffix pattern for UUID fields + regular pattern for text fields
                    q = q.bind(suffix_pattern); // run_id suffix
                    q = q.bind(suffix_pattern); // stream_id suffix
                    q = q.bind(search.text_pattern()); // project name
                    q = q.bind(search.text_pattern()); // run_type
                } else if let Some(search) = &id_search {
                    // Bind for LIKE pattern matching
                    q = q.bind(search.text_pattern()); // project name
                    q = q.bind(search.text_pattern()); // run_type
                }

                let count = q.fetch_one(sqlite_pool).await?;
                Ok(count)
            }
        }
    }

    /// Get active runs (no stop_time)
    pub async fn get_active_runs(
        db: &crate::db::DatabasePool,
        limit: Option<i64>,
    ) -> Result<Vec<Run>, RunError> {
        let limit = limit.unwrap_or(10);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let runs = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN e.event_data->>'fn' END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.stop_time IS NULL AND r.run_type_id != 7 ORDER BY r.start_time DESC LIMIT $1"
                )
                .bind(limit)
                .fetch_all(pg_pool)
                .await?;
                Ok(runs)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let runs = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN json_extract(e.event_data, '$.fn') END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.stop_time IS NULL AND r.run_type_id != 7 ORDER BY r.start_time DESC LIMIT ?"
                )
                .bind(limit)
                .fetch_all(sqlite_pool)
                .await?;
                Ok(runs)
            }
        }
    }

    /// Insert a new run
    ///
    /// This function automatically ensures the stream exists before inserting the run.
    /// If the stream doesn't exist, it will be created with the provided parameters.
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_run(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
        env_id: &Uuid,
        stream_id: &Uuid,
        build_id: Option<&Uuid>,
        run_type_id: i16,
        origin_run_id: Option<&Uuid>,
        by_user_id: &Uuid,
        start_time: Option<DateTime<Utc>>,
        access_id: Option<&Uuid>,
    ) -> Result<(), RunError> {
        let start_time = start_time.unwrap_or_else(Utc::now);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let mut tx = pg_pool.begin().await?;
                sqlx::query(
                    "INSERT INTO stream (stream_id, env_id, started_at) VALUES ($1, $2, now()) ON CONFLICT (stream_id) DO NOTHING",
                )
                .bind(stream_id)
                .bind(env_id)
                .execute(&mut *tx)
                .await?;
                sqlx::query("INSERT INTO run (run_id, env_id, stream_id, build_id, run_type_id, origin_run_id, start_time, status_id, by_user_id, access_id) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)")
                    .bind(run_id)
                    .bind(env_id)
                    .bind(stream_id)
                    .bind(build_id)
                    .bind(run_type_id)
                    .bind(origin_run_id)
                    .bind(start_time)
                    .bind(RunStatus::Running.as_id())
                    .bind(by_user_id)
                    .bind(access_id)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(
                    "UPDATE stream SET \
                        total_runs = (SELECT COUNT(*) FROM run WHERE stream_id = $1), \
                        total_events = (SELECT COUNT(*) FROM event WHERE stream_id = $1), \
                        total_duration_ms = (SELECT COALESCE(SUM(EXTRACT(EPOCH FROM (stop_time - start_time)) * 1000), 0) FROM run WHERE stream_id = $1 AND stop_time IS NOT NULL), \
                        last_activity_at = now() \
                     WHERE stream_id = $1",
                )
                .bind(stream_id)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let mut tx = sqlite_pool.begin().await?;
                sqlx::query(
                    "INSERT OR IGNORE INTO stream (stream_id, env_id, started_at) VALUES (?, ?, datetime('now'))",
                )
                .bind(stream_id)
                .bind(env_id)
                .execute(&mut *tx)
                .await?;
                sqlx::query("INSERT INTO run (run_id, env_id, stream_id, build_id, run_type_id, origin_run_id, start_time, status_id, by_user_id, access_id) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
                    .bind(run_id)
                    .bind(env_id)
                    .bind(stream_id)
                    .bind(build_id)
                    .bind(run_type_id)
                    .bind(origin_run_id)
                    .bind(start_time)
                    .bind(RunStatus::Running.as_id())
                    .bind(by_user_id)
                    .bind(access_id)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(
                    "UPDATE stream SET \
                        total_runs = (SELECT COUNT(*) FROM run WHERE stream_id = ?), \
                        total_events = (SELECT COUNT(*) FROM event WHERE stream_id = ?), \
                        total_duration_ms = (SELECT CAST(ROUND(COALESCE(SUM((julianday(stop_time) - julianday(start_time)) * 86400000), 0)) AS INTEGER) FROM run WHERE stream_id = ? AND stop_time IS NOT NULL), \
                        last_activity_at = datetime('now') \
                     WHERE stream_id = ?",
                )
                .bind(stream_id)
                .bind(stream_id)
                .bind(stream_id)
                .bind(stream_id)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
            }
        }

        Ok(())
    }

    /// Ensure a run row exists, at most once per [`RunRowMemo`] and run.
    ///
    /// `::hot::box/start`, `::hot::task/start` and file writes all need the
    /// run row before they insert rows that reference it. Without the memo
    /// every such call, and every sibling of a wide `parallel` block, opens
    /// its own transaction and races the others on the same row.
    #[allow(clippy::too_many_arguments)]
    pub async fn ensure_run_exists_once(
        memo: &RunRowMemo,
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
        env_id: &Uuid,
        stream_id: &Uuid,
        build_id: Option<&Uuid>,
        run_type_id: i16,
        origin_run_id: Option<&Uuid>,
        by_user_id: &Uuid,
        access_id: Option<&Uuid>,
    ) -> Result<(), RunError> {
        let inserted = std::sync::atomic::AtomicU64::new(0);
        memo.ensure_with(*run_id, || async {
            let rows = Self::insert_placeholder_run(
                db,
                run_id,
                env_id,
                stream_id,
                build_id,
                run_type_id,
                origin_run_id,
                by_user_id,
                access_id,
            )
            .await?;
            inserted.store(rows, std::sync::atomic::Ordering::Relaxed);
            Ok::<(), RunError>(())
        })
        .await?;
        // Counted once the memo is settled, so waiting siblings never wait on
        // the stream row.
        Self::count_placeholder_run(
            db,
            run_id,
            stream_id,
            inserted.load(std::sync::atomic::Ordering::Relaxed),
        )
        .await;
        Ok(())
    }

    /// Count a run on its stream after a placeholder insert created its row.
    ///
    /// The writer counts the runs it inserts itself; whichever insert wins
    /// counts the run, so it is counted once. This runs after the run row has
    /// committed, in its own short transaction, so callers such as
    /// `::hot::box/start` never hold the run row while they wait for the
    /// stream row, and wait for the stream row at most `lock_timeout`. A
    /// failure only leaves the counter one short, so it is logged, not
    /// returned.
    pub(crate) async fn count_placeholder_run(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
        stream_id: &Uuid,
        inserted: u64,
    ) {
        if inserted == 0 {
            return;
        }
        let result: Result<(), sqlx::Error> = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => async {
                let mut tx = pg_pool.begin().await?;
                sqlx::query("SET LOCAL lock_timeout = '1s'")
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(
                    "UPDATE stream SET total_runs = total_runs + 1, last_activity_at = now() WHERE stream_id = $1",
                )
                .bind(stream_id)
                .execute(&mut *tx)
                .await?;
                tx.commit().await
            }
            .await,
            crate::db::DatabasePool::Sqlite(sqlite_pool) => sqlx::query(
                "UPDATE stream SET total_runs = total_runs + 1, last_activity_at = datetime('now') WHERE stream_id = ?",
            )
            .bind(stream_id)
            .execute(sqlite_pool)
            .await
            .map(|_| ()),
        };
        if let Err(e) = result {
            tracing::warn!(
                run_id = %run_id,
                stream_id = %stream_id,
                "Placeholder run not counted on its stream: {}",
                e
            );
        }
    }

    /// Ensure a run row exists in the DB, inserting it if absent.
    /// Uses INSERT ... ON CONFLICT DO NOTHING so it's safe to call even if the
    /// emitter's async writer already committed the row.
    /// This is used by `::hot::task/start` to guarantee the origin run exists
    /// before inserting a task row with an `origin_run_id` FK reference.
    #[allow(clippy::too_many_arguments)]
    pub async fn ensure_run_exists(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
        env_id: &Uuid,
        stream_id: &Uuid,
        build_id: Option<&Uuid>,
        run_type_id: i16,
        origin_run_id: Option<&Uuid>,
        by_user_id: &Uuid,
        access_id: Option<&Uuid>,
    ) -> Result<(), RunError> {
        let inserted = Self::insert_placeholder_run(
            db,
            run_id,
            env_id,
            stream_id,
            build_id,
            run_type_id,
            origin_run_id,
            by_user_id,
            access_id,
        )
        .await?;
        Self::count_placeholder_run(db, run_id, stream_id, inserted).await;
        Ok(())
    }

    /// Insert a run's placeholder row if it has none, without counting it on
    /// its stream. Returns the rows inserted: 0 when the row already existed.
    #[allow(clippy::too_many_arguments)]
    async fn insert_placeholder_run(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
        env_id: &Uuid,
        stream_id: &Uuid,
        build_id: Option<&Uuid>,
        run_type_id: i16,
        origin_run_id: Option<&Uuid>,
        by_user_id: &Uuid,
        access_id: Option<&Uuid>,
    ) -> Result<u64, RunError> {
        let now = Utc::now();

        let inserted = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let mut tx = pg_pool.begin().await?;
                sqlx::query(
                    "INSERT INTO stream (stream_id, env_id, started_at) VALUES ($1, $2, now()) ON CONFLICT (stream_id) DO NOTHING",
                )
                .bind(stream_id)
                .bind(env_id)
                .execute(&mut *tx)
                .await?;
                let inserted = sqlx::query(
                    // Omit conflict target so PostgreSQL suppresses conflicts
                    // across both run_pkey(run_id) and run_env_ownership_idx(run_id, env_id).
                    "INSERT INTO run (run_id, env_id, stream_id, build_id, run_type_id, origin_run_id, start_time, status_id, by_user_id, access_id) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
                     ON CONFLICT DO NOTHING",
                )
                .bind(run_id)
                .bind(env_id)
                .bind(stream_id)
                .bind(build_id)
                .bind(run_type_id)
                .bind(origin_run_id)
                .bind(now)
                .bind(RunStatus::Running.as_id())
                .bind(by_user_id)
                .bind(access_id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                tx.commit().await?;
                inserted
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let mut tx = sqlite_pool.begin().await?;
                sqlx::query(
                    "INSERT OR IGNORE INTO stream (stream_id, env_id, started_at) VALUES (?, ?, datetime('now'))",
                )
                .bind(stream_id)
                .bind(env_id)
                .execute(&mut *tx)
                .await?;
                let inserted = sqlx::query(
                    "INSERT OR IGNORE INTO run (run_id, env_id, stream_id, build_id, run_type_id, origin_run_id, start_time, status_id, by_user_id, access_id) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(run_id)
                .bind(env_id)
                .bind(stream_id)
                .bind(build_id)
                .bind(run_type_id)
                .bind(origin_run_id)
                .bind(now)
                .bind(RunStatus::Running.as_id())
                .bind(by_user_id)
                .bind(access_id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                tx.commit().await?;
                inserted
            }
        };
        Ok(inserted)
    }

    /// Update run stop time and status
    pub async fn update_stop_time_and_status(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
        stop_time: Option<DateTime<Utc>>,
        status: &RunStatus,
    ) -> Result<(), RunError> {
        let stop_time = stop_time.unwrap_or_else(Utc::now);

        // First get the stream_id for this run so we can update stream metrics
        let stream_id: Option<Uuid> = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_scalar("SELECT stream_id FROM run WHERE run_id = $1")
                    .bind(run_id)
                    .fetch_optional(pg_pool)
                    .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_scalar("SELECT stream_id FROM run WHERE run_id = ?")
                    .bind(run_id)
                    .fetch_optional(sqlite_pool)
                    .await?
            }
        };

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query("UPDATE run SET stop_time = $2, status_id = $3 WHERE run_id = $1")
                    .bind(run_id)
                    .bind(stop_time)
                    .bind(status.as_id())
                    .execute(pg_pool)
                    .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query("UPDATE run SET stop_time = ?, status_id = ? WHERE run_id = ?")
                    .bind(stop_time)
                    .bind(status.as_id())
                    .bind(run_id)
                    .execute(sqlite_pool)
                    .await?;
            }
        }

        // Update stream metrics after updating run completion
        if let Some(stream_id) = stream_id {
            crate::db::stream::Stream::update_metrics(db, &stream_id)
                .await
                .map_err(|e| {
                    RunError::Database(sqlx::Error::Protocol(format!(
                        "Failed to update stream metrics: {}",
                        e
                    )))
                })?;
        }

        Ok(())
    }

    /// Finish a host-managed run only while it is still running. The environment
    /// predicate protects SQLite callers too; already-terminal emitter results win.
    pub async fn finish_if_running(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        run_id: &Uuid,
        status: &RunStatus,
    ) -> Result<(), RunError> {
        if !matches!(
            status,
            RunStatus::Succeeded | RunStatus::Failed | RunStatus::Cancelled
        ) {
            return Err(RunError::ScopeDenied);
        }
        if let crate::db::DatabasePool::Postgres(pool) = db
            && !matches!(pool.scope()?, crate::db::DatabaseScope::Environment { env_id: scoped_env, .. } if scoped_env == *env_id)
        {
            return Err(RunError::ScopeDenied);
        }
        let run = Self::get_run(db, run_id).await?;
        if run.env_id != *env_id {
            return Err(RunError::ScopeDenied);
        }
        let stop_time = Utc::now();
        let changed = match db {
            crate::db::DatabasePool::Postgres(pool) => sqlx::query(
                "UPDATE run SET stop_time=$3, status_id=$4 WHERE run_id=$1 AND env_id=$2 AND status_id=$5",
            )
            .bind(run_id).bind(env_id).bind(stop_time).bind(status.as_id())
            .bind(RunStatus::Running.as_id()).execute(pool).await?.rows_affected(),
            crate::db::DatabasePool::Sqlite(pool) => sqlx::query(
                "UPDATE run SET stop_time=$3, status_id=$4 WHERE run_id=$1 AND env_id=$2 AND status_id=$5",
            )
            .bind(run_id).bind(env_id).bind(stop_time).bind(status.as_id())
            .bind(RunStatus::Running.as_id()).execute(pool).await?.rows_affected(),
        };
        if changed > 0 {
            crate::db::stream::Stream::update_metrics(db, &run.stream_id)
                .await
                .map_err(|error| RunError::Database(sqlx::Error::Protocol(error.to_string())))?;
        }
        Ok(())
    }

    /// Update run stop time (legacy method, now sets status to succeeded)
    pub async fn update_stop_time(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
        stop_time: Option<DateTime<Utc>>,
    ) -> Result<(), RunError> {
        Self::update_stop_time_and_status(db, run_id, stop_time, &RunStatus::Succeeded).await
    }

    /// Merge run info (for warnings, routing decisions, diagnostics).
    /// Existing keys not present in the patch are preserved.
    pub async fn update_info(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
        info: Option<&serde_json::Value>,
    ) -> Result<(), RunError> {
        // Only update if we have info to set
        let Some(info_val) = info else {
            return Ok(());
        };

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "UPDATE run
                     SET info = COALESCE(info, '{}'::jsonb) || $2
                     WHERE run_id = $1",
                )
                .bind(run_id)
                .bind(info_val)
                .execute(pg_pool)
                .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let info_str = info_val.to_string();
                sqlx::query(
                    "WITH patch AS (
                         SELECT key, value, type FROM json_each(?1)
                     ),
                     existing AS (
                         SELECT old.key, old.value, old.type
                         FROM run, json_each(COALESCE(run.info, '{}')) AS old
                         WHERE run.run_id = ?2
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
                     UPDATE run
                     SET info = (SELECT value FROM replacement)
                     WHERE run_id = ?2",
                )
                .bind(&info_str)
                .bind(run_id)
                .execute(sqlite_pool)
                .await?;
            }
        }

        Ok(())
    }

    /// Fail a run with an error message (sets status to Failed, stop_time to now, and result to error)
    pub async fn fail_run(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
        error_message: &str,
    ) -> Result<(), RunError> {
        let stop_time = Utc::now();
        // Use proper Hot type format: {$type: "::hot::run/Failure", $val: {msg: ..., err: ...}}
        let result_val = serde_json::json!({
            "$type": "::hot::run/Failure",
            "$val": {
                "msg": error_message,
                "err": serde_json::Value::Null
            }
        });

        // First get the stream_id for this run so we can update stream metrics
        let stream_id: Option<Uuid> = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_scalar("SELECT stream_id FROM run WHERE run_id = $1")
                    .bind(run_id)
                    .fetch_optional(pg_pool)
                    .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_scalar("SELECT stream_id FROM run WHERE run_id = ?")
                    .bind(run_id)
                    .fetch_optional(sqlite_pool)
                    .await?
            }
        };

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                // PostgreSQL: bind serde_json::Value directly for jsonb column
                sqlx::query(
                    "UPDATE run SET stop_time = $2, status_id = $3, result = $4 WHERE run_id = $1 AND status_id = $5",
                )
                .bind(run_id)
                .bind(stop_time)
                .bind(RunStatus::Failed.as_id())
                .bind(&result_val)
                .bind(RunStatus::Running.as_id())
                .execute(pg_pool)
                .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                // SQLite: convert to string since it doesn't have native jsonb
                let result_json = result_val.to_string();
                sqlx::query(
                    "UPDATE run SET stop_time = ?, status_id = ?, result = ? WHERE run_id = ? AND status_id = ?",
                )
                .bind(stop_time)
                .bind(RunStatus::Failed.as_id())
                .bind(&result_json)
                .bind(run_id)
                .bind(RunStatus::Running.as_id())
                .execute(sqlite_pool)
                .await?;
            }
        }

        // Update stream metrics after updating run completion
        if let Some(stream_id) = stream_id {
            crate::db::stream::Stream::update_metrics(db, &stream_id)
                .await
                .map_err(|e| {
                    RunError::Database(sqlx::Error::Protocol(format!(
                        "Failed to update stream metrics: {}",
                        e
                    )))
                })?;
        }

        Ok(())
    }

    /// Fail all runs for a given event_id that are still in "running" status,
    /// or held for a redelivery that will not come
    /// ([`Run::hold_orphaned_runs_for_redelivery`]).
    /// This is used during orphaned event recovery to clean up runs that were
    /// interrupted when a worker crashed.
    ///
    /// Returns the number of runs that were marked as failed.
    pub async fn fail_orphaned_runs_by_event_id(
        db: &crate::db::DatabasePool,
        event_id: &Uuid,
        error_message: &str,
    ) -> Result<u64, RunError> {
        let stop_time = Utc::now();
        // Use proper Hot type format: {$type: "::hot::run/Failure", $val: {msg: ..., err: ...}}
        let result_val = serde_json::json!({
            "$type": "::hot::run/Failure",
            "$val": {
                "msg": error_message,
                "err": serde_json::Value::Null
            }
        });

        let rows_affected = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let result = sqlx::query(
                    "UPDATE run SET stop_time = $2, status_id = $3, result = $4 WHERE event_id = $1 AND (status_id = $5 OR (status_id = $6 AND next_retry_at IS NULL))",
                )
                .bind(event_id)
                .bind(stop_time)
                .bind(RunStatus::Failed.as_id())
                .bind(&result_val)
                .bind(RunStatus::Running.as_id())
                .bind(RunStatus::PendingRetry.as_id())
                .execute(pg_pool)
                .await?;
                result.rows_affected()
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let result_json = result_val.to_string();
                let result = sqlx::query(
                    "UPDATE run SET stop_time = ?, status_id = ?, result = ? WHERE event_id = ? AND (status_id = ? OR (status_id = ? AND next_retry_at IS NULL))",
                )
                .bind(stop_time)
                .bind(RunStatus::Failed.as_id())
                .bind(&result_json)
                .bind(event_id)
                .bind(RunStatus::Running.as_id())
                .bind(RunStatus::PendingRetry.as_id())
                .execute(sqlite_pool)
                .await?;
                result.rows_affected()
            }
        };

        if rows_affected > 0 {
            tracing::info!(
                "Marked {} orphaned run(s) as failed for event_id {}",
                rows_affected,
                event_id
            );
        }

        Ok(rows_affected)
    }

    /// Fail all runs in a stream that are still in "running" status, whatever
    /// started them. Only for a caller that knows nothing else is executing
    /// in the stream, such as a local dev session reconciling the work its
    /// previous process abandoned.
    ///
    /// Returns the number of runs that were marked as failed.
    pub async fn fail_orphaned_runs_by_stream_id(
        db: &crate::db::DatabasePool,
        stream_id: &Uuid,
        error_message: &str,
    ) -> Result<u64, RunError> {
        Self::fail_orphaned_stream_runs(db, stream_id, error_message, false).await
    }

    /// Fail the runs in a stream that are still in "running" status and belong
    /// to no event (`event_id IS NULL`). Used by orphaned event recovery while
    /// other workers may be running sibling events in the same stream: an
    /// event's own runs are settled by event id, and a run without an event
    /// has no queue message to redeliver it.
    ///
    /// Returns the number of runs that were marked as failed.
    pub async fn fail_orphaned_non_event_runs_by_stream_id(
        db: &crate::db::DatabasePool,
        stream_id: &Uuid,
        error_message: &str,
    ) -> Result<u64, RunError> {
        Self::fail_orphaned_stream_runs(db, stream_id, error_message, true).await
    }

    async fn fail_orphaned_stream_runs(
        db: &crate::db::DatabasePool,
        stream_id: &Uuid,
        error_message: &str,
        non_event_only: bool,
    ) -> Result<u64, RunError> {
        let stop_time = Utc::now();
        // Use proper Hot type format: {$type: "::hot::run/Failure", $val: {msg: ..., err: ...}}
        let result_val = serde_json::json!({
            "$type": "::hot::run/Failure",
            "$val": {
                "msg": error_message,
                "err": serde_json::Value::Null
            }
        });

        let rows_affected = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let sql = if non_event_only {
                    "UPDATE run SET stop_time = $2, status_id = $3, result = $4 WHERE stream_id = $1 AND status_id = $5 AND event_id IS NULL"
                } else {
                    "UPDATE run SET stop_time = $2, status_id = $3, result = $4 WHERE stream_id = $1 AND status_id = $5"
                };
                let result = sqlx::query(sql)
                    .bind(stream_id)
                    .bind(stop_time)
                    .bind(RunStatus::Failed.as_id())
                    .bind(&result_val)
                    .bind(RunStatus::Running.as_id())
                    .execute(pg_pool)
                    .await?;
                result.rows_affected()
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let result_json = result_val.to_string();
                let sql = if non_event_only {
                    "UPDATE run SET stop_time = ?, status_id = ?, result = ? WHERE stream_id = ? AND status_id = ? AND event_id IS NULL"
                } else {
                    "UPDATE run SET stop_time = ?, status_id = ?, result = ? WHERE stream_id = ? AND status_id = ?"
                };
                let result = sqlx::query(sql)
                    .bind(stop_time)
                    .bind(RunStatus::Failed.as_id())
                    .bind(&result_json)
                    .bind(stream_id)
                    .bind(RunStatus::Running.as_id())
                    .execute(sqlite_pool)
                    .await?;
                result.rows_affected()
            }
        };

        if rows_affected > 0 {
            tracing::info!(
                "Marked {} orphaned run(s) as failed for stream_id {}",
                rows_affected,
                stream_id
            );
        }

        Ok(rows_affected)
    }

    /// Hold an event's runs that were still running when its worker stopped
    /// for the event's redelivery: they become pending retries without a
    /// retry time, which the retry scheduler never picks up. The redelivered
    /// handlers derive the same run ids, find these rows and reopen them
    /// ([`Run::reopen_held_runs`]). Failed runs would stay failed: a run's
    /// writes only update a running row.
    ///
    /// Returns the number of runs held.
    pub async fn hold_orphaned_runs_for_redelivery(
        db: &crate::db::DatabasePool,
        event_id: &Uuid,
    ) -> Result<u64, RunError> {
        let sql = "UPDATE run SET status_id = 5, next_retry_at = NULL WHERE event_id = $1 AND status_id = 1";
        let rows_affected = match db {
            crate::db::DatabasePool::Postgres(pool) => sqlx::query(sql)
                .bind(event_id)
                .execute(pool)
                .await?
                .rows_affected(),
            crate::db::DatabasePool::Sqlite(pool) => sqlx::query(sql)
                .bind(event_id)
                .execute(pool)
                .await?
                .rows_affected(),
        };
        Ok(rows_affected)
    }

    /// The runs earlier deliveries of an event wrote, by run id.
    pub async fn earlier_deliveries(
        db: &crate::db::DatabasePool,
        event_id: &Uuid,
    ) -> Result<AHashMap<Uuid, EarlierDelivery>, RunError> {
        let sql = "SELECT run_id, status_id, next_retry_at FROM run WHERE event_id = $1";
        let rows: Vec<(Uuid, i16, Option<DateTime<Utc>>)> = match db {
            crate::db::DatabasePool::Postgres(pool) => {
                sqlx::query_as(sql).bind(event_id).fetch_all(pool).await?
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                sqlx::query_as(sql).bind(event_id).fetch_all(pool).await?
            }
        };
        Ok(rows
            .into_iter()
            .map(|(run_id, status_id, next_retry_at)| {
                (run_id, EarlierDelivery::of(status_id, next_retry_at))
            })
            .collect())
    }

    /// Reopen held runs just before their redelivered handlers execute, so
    /// the runs can record their outcome.
    pub async fn reopen_held_runs(
        db: &crate::db::DatabasePool,
        run_ids: &[Uuid],
    ) -> Result<(), RunError> {
        let sql = "UPDATE run SET status_id = 1, stop_time = NULL, result = NULL WHERE run_id = $1 AND status_id = 5 AND next_retry_at IS NULL";
        for run_id in run_ids {
            match db {
                crate::db::DatabasePool::Postgres(pool) => {
                    sqlx::query(sql).bind(run_id).execute(pool).await?;
                }
                crate::db::DatabasePool::Sqlite(pool) => {
                    sqlx::query(sql).bind(run_id).execute(pool).await?;
                }
            }
        }
        Ok(())
    }

    /// Record an event handler run that never started: its setup failed
    /// before any of its code ran, so no `run:start` wrote its row. `held`
    /// keeps it for the event's redelivery, which reopens it like a run crash
    /// recovery held ([`Run::hold_orphaned_runs_for_redelivery`]); otherwise
    /// the failure is the run's outcome. A run an earlier delivery finished is
    /// left as it is.
    pub async fn record_unstarted_run(
        db: &crate::db::DatabasePool,
        run: &UnstartedRun,
        error_message: &str,
        held: bool,
    ) -> Result<(), RunError> {
        let status = if held {
            RunStatus::PendingRetry
        } else {
            RunStatus::Failed
        };
        let result = serde_json::json!({
            "$type": "::hot::run/Failure",
            "$val": {
                "msg": error_message,
                "err": serde_json::Value::Null
            }
        });
        Self::record_unstarted(db, run, status, result).await
    }

    /// Record a run somebody cancelled before any of its code ran.
    pub async fn record_cancelled_before_start(
        db: &crate::db::DatabasePool,
        run: &UnstartedRun,
        reason: &str,
    ) -> Result<(), RunError> {
        Self::record_unstarted(db, run, RunStatus::Cancelled, cancellation(reason)).await
    }

    async fn record_unstarted(
        db: &crate::db::DatabasePool,
        run: &UnstartedRun,
        status: RunStatus,
        result_val: serde_json::Value,
    ) -> Result<(), RunError> {
        let now = Utc::now();
        let stop_time = (status != RunStatus::PendingRetry).then_some(now);

        match db {
            crate::db::DatabasePool::Postgres(pool) => {
                let mut tx = pool.begin().await?;
                sqlx::query(
                    "INSERT INTO stream (stream_id, env_id, started_at) VALUES ($1, $2, now()) ON CONFLICT (stream_id) DO NOTHING",
                )
                .bind(run.stream_id)
                .bind(run.env_id)
                .execute(&mut *tx)
                .await?;
                // Use targetless ON CONFLICT DO NOTHING + conditional UPDATE so
                // PostgreSQL suppresses conflicts across both run_pkey(run_id)
                // and run_env_ownership_idx(run_id, env_id) under concurrency.
                let inserted = sqlx::query(
                    "INSERT INTO run (run_id, env_id, stream_id, build_id, run_type_id, origin_run_id, event_id, start_time, stop_time, status_id, by_user_id, retry_attempt, result, event_handler_fn) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) \
                     ON CONFLICT DO NOTHING",
                )
                .bind(run.run_id)
                .bind(run.env_id)
                .bind(run.stream_id)
                .bind(run.build_id)
                .bind(run.run_type_id)
                .bind(run.origin_run_id)
                .bind(run.event_id)
                .bind(now)
                .bind(stop_time)
                .bind(status.as_id())
                .bind(run.by_user_id)
                .bind(run.retry_attempt)
                .bind(&result_val)
                .bind(&run.event_handler_fn)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if inserted > 0 {
                    // Count the run only when this call created its row, matching
                    // open_event_run and DatabaseWriter: recomputing COUNT(*)
                    // here races a concurrent open_event_run whose post-commit
                    // count_placeholder_run has not run yet.
                    sqlx::query(
                        "UPDATE stream SET total_runs = total_runs + 1, last_activity_at = now() WHERE stream_id = $1",
                    )
                    .bind(run.stream_id)
                    .execute(&mut *tx)
                    .await?;
                } else {
                    let updated = sqlx::query(
                        "UPDATE run SET status_id = $2, stop_time = $3, result = $4, next_retry_at = NULL \
                         WHERE run_id = $1 AND (status_id = 1 OR (status_id = 5 AND next_retry_at IS NULL))",
                    )
                    .bind(run.run_id)
                    .bind(status.as_id())
                    .bind(stop_time)
                    .bind(&result_val)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                    if updated > 0 {
                        sqlx::query(
                            "UPDATE stream SET \
                                total_duration_ms = (SELECT COALESCE(SUM(EXTRACT(EPOCH FROM (stop_time - start_time)) * 1000), 0) FROM run WHERE stream_id = $1 AND stop_time IS NOT NULL), \
                                last_activity_at = now() \
                             WHERE stream_id = $1",
                        )
                        .bind(run.stream_id)
                        .execute(&mut *tx)
                        .await?;
                    }
                }
                tx.commit().await?;
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                let mut tx = pool.begin().await?;
                sqlx::query(
                    "INSERT OR IGNORE INTO stream (stream_id, env_id, started_at) VALUES (?, ?, datetime('now'))",
                )
                .bind(run.stream_id)
                .bind(run.env_id)
                .execute(&mut *tx)
                .await?;
                let inserted = sqlx::query(
                    "INSERT INTO run (run_id, env_id, stream_id, build_id, run_type_id, origin_run_id, event_id, start_time, stop_time, status_id, by_user_id, retry_attempt, result, event_handler_fn) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                     ON CONFLICT DO NOTHING",
                )
                .bind(run.run_id)
                .bind(run.env_id)
                .bind(run.stream_id)
                .bind(run.build_id)
                .bind(run.run_type_id)
                .bind(run.origin_run_id)
                .bind(run.event_id)
                .bind(now)
                .bind(stop_time)
                .bind(status.as_id())
                .bind(run.by_user_id)
                .bind(run.retry_attempt)
                .bind(result_val.to_string())
                .bind(&run.event_handler_fn)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if inserted > 0 {
                    sqlx::query(
                        "UPDATE stream SET total_runs = total_runs + 1, last_activity_at = datetime('now') WHERE stream_id = ?",
                    )
                    .bind(run.stream_id)
                    .execute(&mut *tx)
                    .await?;
                } else {
                    let updated = sqlx::query(
                        "UPDATE run SET status_id = ?, stop_time = ?, result = ?, next_retry_at = NULL \
                         WHERE run_id = ? AND (status_id = 1 OR (status_id = 5 AND next_retry_at IS NULL))",
                    )
                    .bind(status.as_id())
                    .bind(stop_time)
                    .bind(result_val.to_string())
                    .bind(run.run_id)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                    if updated > 0 {
                        sqlx::query(
                            "UPDATE stream SET \
                                total_duration_ms = (SELECT CAST(ROUND(COALESCE(SUM((julianday(stop_time) - julianday(start_time)) * 86400000), 0)) AS INTEGER) FROM run WHERE stream_id = ? AND stop_time IS NOT NULL), \
                                last_activity_at = datetime('now') \
                             WHERE stream_id = ?",
                        )
                        .bind(run.stream_id)
                        .bind(run.stream_id)
                        .execute(&mut *tx)
                        .await?;
                    }
                }
                tx.commit().await?;
            }
        }
        Ok(())
    }

    /// Write an event handler run's row before its handler executes, for a
    /// delivery that may stop its worker: a run the worker never got to
    /// record still has a row that dead-letter settlement can fail. The
    /// run's own `run:start` fills in the rest.
    pub async fn open_event_run(
        db: &crate::db::DatabasePool,
        run: &UnstartedRun,
    ) -> Result<(), RunError> {
        // Omit conflict target so PostgreSQL suppresses conflicts across both
        // run_pkey(run_id) and run_env_ownership_idx(run_id, env_id).
        let sql = "INSERT INTO run (run_id, env_id, stream_id, build_id, run_type_id, origin_run_id, event_id, start_time, status_id, by_user_id, retry_attempt, event_handler_fn) \
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
                   ON CONFLICT DO NOTHING";
        let inserted = match db {
            crate::db::DatabasePool::Postgres(pool) => {
                let mut tx = pool.begin().await?;
                sqlx::query(
                    "INSERT INTO stream (stream_id, env_id, started_at) VALUES ($1, $2, now()) ON CONFLICT (stream_id) DO NOTHING",
                )
                .bind(run.stream_id)
                .bind(run.env_id)
                .execute(&mut *tx)
                .await?;
                let inserted = sqlx::query(sql)
                    .bind(run.run_id)
                    .bind(run.env_id)
                    .bind(run.stream_id)
                    .bind(run.build_id)
                    .bind(run.run_type_id)
                    .bind(run.origin_run_id)
                    .bind(run.event_id)
                    .bind(Utc::now())
                    .bind(RunStatus::Running.as_id())
                    .bind(run.by_user_id)
                    .bind(run.retry_attempt)
                    .bind(&run.event_handler_fn)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                tx.commit().await?;
                inserted
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                let mut tx = pool.begin().await?;
                sqlx::query(
                    "INSERT OR IGNORE INTO stream (stream_id, env_id, started_at) VALUES (?, ?, datetime('now'))",
                )
                .bind(run.stream_id)
                .bind(run.env_id)
                .execute(&mut *tx)
                .await?;
                let inserted = sqlx::query(sql)
                    .bind(run.run_id)
                    .bind(run.env_id)
                    .bind(run.stream_id)
                    .bind(run.build_id)
                    .bind(run.run_type_id)
                    .bind(run.origin_run_id)
                    .bind(run.event_id)
                    .bind(Utc::now())
                    .bind(RunStatus::Running.as_id())
                    .bind(run.by_user_id)
                    .bind(run.retry_attempt)
                    .bind(&run.event_handler_fn)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                tx.commit().await?;
                inserted
            }
        };
        Self::count_placeholder_run(db, &run.run_id, &run.stream_id, inserted).await;
        Ok(())
    }

    /// Fail runs an earlier delivery of an event left running or held that
    /// its redelivery will not execute, such as runs of a handler a redeploy
    /// removed meanwhile.
    pub async fn fail_unrun_earlier_deliveries(
        db: &crate::db::DatabasePool,
        run_ids: &[Uuid],
        error_message: &str,
    ) -> Result<(), RunError> {
        let result_val = serde_json::json!({
            "$type": "::hot::run/Failure",
            "$val": {
                "msg": error_message,
                "err": serde_json::Value::Null
            }
        });
        let stop_time = Utc::now();
        let sql = "UPDATE run SET stop_time = $1, status_id = 3, result = $2 WHERE run_id = $3 AND (status_id = 1 OR (status_id = 5 AND next_retry_at IS NULL))";
        for run_id in run_ids {
            match db {
                crate::db::DatabasePool::Postgres(pool) => {
                    sqlx::query(sql)
                        .bind(stop_time)
                        .bind(&result_val)
                        .bind(run_id)
                        .execute(pool)
                        .await?;
                }
                crate::db::DatabasePool::Sqlite(pool) => {
                    sqlx::query(sql)
                        .bind(stop_time)
                        .bind(result_val.to_string())
                        .bind(run_id)
                        .execute(pool)
                        .await?;
                }
            }
        }
        Ok(())
    }

    /// Fail every run still flagged `running`, or held for a redelivery (see
    /// [`Run::hold_orphaned_runs_for_redelivery`]), whose `start_time` is
    /// older than `older_than`. This is the daily zombie-run reaper: runs can
    /// remain in `running` if the post-execution DB write is blocked or a
    /// worker exits before marking its tasks, and stay held if their
    /// redelivery never reaches a worker. Even with per-call DB timeouts in
    /// `hot_task_worker`, a periodic sweep is still needed as a final backstop.
    ///
    /// Caps at `limit` rows per call so a multi-thousand-row backlog can't
    /// stall the maintenance worker.
    ///
    /// Returns the number of runs that were marked as failed.
    pub async fn fail_stale_runs(
        db: &crate::db::DatabasePool,
        older_than: DateTime<Utc>,
        error_message: &str,
        limit: i64,
    ) -> Result<u64, RunError> {
        let stop_time = Utc::now();
        let result_val = serde_json::json!({
            "$type": "::hot::run/Failure",
            "$val": {
                "msg": error_message,
                "err": serde_json::Value::Null,
            }
        });

        let rows_affected = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                // Use a CTE so we can both bound the work (`LIMIT`) and report
                // back the affected rows in one round-trip.
                let result = sqlx::query(
                    "WITH stale AS (
                        SELECT run_id FROM run
                        WHERE (status_id = $1 OR (status_id = $7 AND next_retry_at IS NULL))
                          AND start_time < $2
                        ORDER BY start_time
                        LIMIT $5
                     )
                     UPDATE run
                        SET stop_time = $3, status_id = $4, result = $6
                      WHERE run_id IN (SELECT run_id FROM stale)",
                )
                .bind(RunStatus::Running.as_id())
                .bind(older_than)
                .bind(stop_time)
                .bind(RunStatus::Failed.as_id())
                .bind(limit)
                .bind(&result_val)
                .bind(RunStatus::PendingRetry.as_id())
                .execute(pg_pool)
                .await?;
                result.rows_affected()
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let result_json = result_val.to_string();
                let result = sqlx::query(
                    "UPDATE run
                        SET stop_time = ?, status_id = ?, result = ?
                      WHERE run_id IN (
                          SELECT run_id FROM run
                          WHERE (status_id = ? OR (status_id = ? AND next_retry_at IS NULL))
                            AND start_time < ?
                          ORDER BY start_time
                          LIMIT ?
                      )",
                )
                .bind(stop_time)
                .bind(RunStatus::Failed.as_id())
                .bind(&result_json)
                .bind(RunStatus::Running.as_id())
                .bind(RunStatus::PendingRetry.as_id())
                .bind(older_than)
                .bind(limit)
                .execute(sqlite_pool)
                .await?;
                result.rows_affected()
            }
        };

        if rows_affected > 0 {
            tracing::warn!(
                cutoff = %older_than,
                "Reaped {} zombie run(s) (running or held, start_time < cutoff)",
                rows_affected,
            );
        }

        Ok(rows_affected)
    }

    /// Update run status only
    pub async fn update_status(
        db: &crate::db::DatabasePool,
        run_id: &str,
        status: &RunStatus,
    ) -> Result<(), RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query("UPDATE run SET status_id = $2 WHERE run_id = $1")
                    .bind(run_id)
                    .bind(status.as_id())
                    .execute(pg_pool)
                    .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query("UPDATE run SET status_id = ? WHERE run_id = ?")
                    .bind(status.as_id())
                    .bind(run_id)
                    .execute(sqlite_pool)
                    .await?;
            }
        }
        Ok(())
    }

    /// Get recent runs within a time range
    pub async fn get_runs_by_time_range(
        db: &crate::db::DatabasePool,
        start_after: DateTime<Utc>,
        start_before: Option<DateTime<Utc>>,
        limit: Option<i64>,
    ) -> Result<Vec<Run>, RunError> {
        let limit = limit.unwrap_or(10);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                if let Some(start_before) = start_before {
                    let runs = sqlx::query_as::<_, Run>(
                        "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id WHERE r.start_time >= $1 AND r.start_time <= $2 ORDER BY r.start_time DESC LIMIT $3"
                    )
                    .bind(start_after)
                    .bind(start_before)
                    .bind(limit)
                    .fetch_all(pg_pool)
                    .await?;
                    Ok(runs)
                } else {
                    let runs = sqlx::query_as::<_, Run>(
                        "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id WHERE r.start_time >= $1 ORDER BY r.start_time DESC LIMIT $2"
                    )
                    .bind(start_after)
                    .bind(limit)
                    .fetch_all(pg_pool)
                    .await?;
                    Ok(runs)
                }
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                if let Some(start_before) = start_before {
                    let runs = sqlx::query_as::<_, Run>(
                        "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id WHERE r.start_time >= ? AND r.start_time <= ? ORDER BY r.start_time DESC LIMIT ?"
                    )
                    .bind(start_after)
                    .bind(start_before)
                    .bind(limit)
                    .fetch_all(sqlite_pool)
                    .await?;
                    Ok(runs)
                } else {
                    let runs = sqlx::query_as::<_, Run>(
                        "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id WHERE r.start_time >= ? ORDER BY r.start_time DESC LIMIT ?"
                    )
                    .bind(start_after)
                    .bind(limit)
                    .fetch_all(sqlite_pool)
                    .await?;
                    Ok(runs)
                }
            }
        }
    }

    /// Get recent runs within a time range filtered by environment
    pub async fn get_runs_by_time_range_and_env(
        db: &crate::db::DatabasePool,
        start_after: DateTime<Utc>,
        start_before: Option<DateTime<Utc>>,
        env_id: &Uuid,
        limit: Option<i64>,
    ) -> Result<Vec<Run>, RunError> {
        let limit = limit.unwrap_or(10);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                if let Some(start_before) = start_before {
                    let runs = sqlx::query_as::<_, Run>(
                        "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id WHERE r.start_time >= $1 AND r.start_time <= $2 AND r.env_id = $3 ORDER BY r.start_time DESC LIMIT $4"
                    )
                    .bind(start_after)
                    .bind(start_before)
                    .bind(env_id)
                    .bind(limit)
                    .fetch_all(pg_pool)
                    .await?;
                    Ok(runs)
                } else {
                    let runs = sqlx::query_as::<_, Run>(
                        "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id WHERE r.start_time >= $1 AND r.env_id = $2 ORDER BY r.start_time DESC LIMIT $3"
                    )
                    .bind(start_after)
                    .bind(env_id)
                    .bind(limit)
                    .fetch_all(pg_pool)
                    .await?;
                    Ok(runs)
                }
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                if let Some(start_before) = start_before {
                    let runs = sqlx::query_as::<_, Run>(
                        "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id WHERE r.start_time >= ? AND r.start_time <= ? AND r.env_id = ? ORDER BY r.start_time DESC LIMIT ?"
                    )
                    .bind(start_after)
                    .bind(start_before)
                    .bind(env_id)
                    .bind(limit)
                    .fetch_all(sqlite_pool)
                    .await?;
                    Ok(runs)
                } else {
                    let runs = sqlx::query_as::<_, Run>(
                        "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id WHERE r.start_time >= ? AND r.env_id = ? ORDER BY r.start_time DESC LIMIT ?"
                    )
                    .bind(start_after)
                    .bind(env_id)
                    .bind(limit)
                    .fetch_all(sqlite_pool)
                    .await?;
                    Ok(runs)
                }
            }
        }
    }

    /// Check if a run belongs to one of the specified environments
    pub async fn is_run_in_envs(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
        env_ids: &[Uuid],
    ) -> Result<bool, RunError> {
        if env_ids.is_empty() {
            return Ok(false);
        }

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let placeholders = (1..=env_ids.len())
                    .map(|i| format!("${}", i + 1))
                    .collect::<Vec<_>>()
                    .join(", ");

                let query = format!(
                    "SELECT COUNT(*) FROM run WHERE run_id = $1 AND env_id IN ({})",
                    placeholders
                );

                let mut q =
                    sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query.as_str())).bind(run_id);

                for env_id in env_ids {
                    q = q.bind(env_id);
                }

                let count = q.fetch_one(pg_pool).await?;
                Ok(count > 0)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let placeholders = (1..=env_ids.len())
                    .map(|_| "?")
                    .collect::<Vec<_>>()
                    .join(", ");

                let query = format!(
                    "SELECT COUNT(*) FROM run WHERE run_id = ? AND env_id IN ({})",
                    placeholders
                );

                let mut q =
                    sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query.as_str())).bind(run_id);

                for env_id in env_ids {
                    q = q.bind(env_id);
                }

                let count = q.fetch_one(sqlite_pool).await?;
                Ok(count > 0)
            }
        }
    }

    /// Delete run
    pub async fn delete_run(db: &crate::db::DatabasePool, run_id: &Uuid) -> Result<(), RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query("DELETE FROM run WHERE run_id = $1")
                    .bind(run_id)
                    .execute(pg_pool)
                    .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query("DELETE FROM run WHERE run_id = ?")
                    .bind(run_id)
                    .execute(sqlite_pool)
                    .await?;
            }
        }
        Ok(())
    }

    /// Get run duration statistics by environment
    pub async fn get_duration_stats_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        limit: Option<i64>,
    ) -> Result<Vec<(String, Option<i64>)>, RunError> {
        let limit = limit.unwrap_or(10);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let rows = sqlx::query(
                    r#"
                    SELECT
                        run_id,
                        EXTRACT(EPOCH FROM (stop_time - start_time))::bigint as duration_seconds
                    FROM run
                    WHERE env_id = $1 AND stop_time IS NOT NULL
                    ORDER BY start_time DESC
                    LIMIT $2
                    "#,
                )
                .bind(env_id)
                .bind(limit)
                .fetch_all(pg_pool)
                .await?;

                let mut stats = Vec::new();
                for row in rows {
                    let run_id: String = row.get("run_id");
                    let duration: Option<i64> = row.get("duration_seconds");
                    stats.push((run_id, duration));
                }
                Ok(stats)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let rows = sqlx::query(
                    r#"
                    SELECT
                        run_id,
                        CAST((julianday(stop_time) - julianday(start_time)) * 86400 AS INTEGER) as duration_seconds
                    FROM run
                    WHERE env_id = ? AND stop_time IS NOT NULL
                    ORDER BY start_time DESC
                    LIMIT ?
                    "#
                )
                .bind(env_id)
                .bind(limit)
                .fetch_all(sqlite_pool)
                .await?;

                let mut stats = Vec::new();
                for row in rows {
                    let run_id: String = row.get("run_id");
                    let duration: Option<i32> = row.get("duration_seconds");
                    stats.push((run_id, duration.map(|d| d as i64)));
                }
                Ok(stats)
            }
        }
    }

    /// Get daily run counts by run type for the last 30 days
    pub async fn get_daily_run_counts_by_type(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        days: i32,
    ) -> Result<AHashMap<String, AHashMap<String, i64>>, RunError> {
        let days_ago = Utc::now() - chrono::Duration::days(days as i64);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let rows = sqlx::query(
                    r#"
                    SELECT
                        (r.start_time AT TIME ZONE 'UTC')::date as run_date,
                        rt.run_type,
                        COUNT(*) as count
                    FROM run r
                    JOIN run_type rt ON r.run_type_id = rt.run_type_id
                    WHERE r.env_id = $1 AND r.start_time >= $2 AND r.run_type_id != 7
                    GROUP BY (r.start_time AT TIME ZONE 'UTC')::date, rt.run_type
                    ORDER BY run_date ASC, rt.run_type ASC
                    "#,
                )
                .bind(env_id)
                .bind(days_ago)
                .fetch_all(pg_pool)
                .await?;

                let mut result = AHashMap::new();
                for row in rows {
                    let date: chrono::NaiveDate = row.get("run_date");
                    let run_type: String = row.get("run_type");
                    let count: i64 = row.get("count");

                    let date_str = date.format("%Y-%m-%d").to_string();
                    result
                        .entry(date_str)
                        .or_insert_with(AHashMap::new)
                        .insert(run_type, count);
                }
                Ok(result)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let rows = sqlx::query(
                    r#"
                    SELECT
                        DATE(r.start_time) as run_date,
                        rt.run_type,
                        COUNT(*) as count
                    FROM run r
                    JOIN run_type rt ON r.run_type_id = rt.run_type_id
                    WHERE r.env_id = ? AND r.start_time >= ? AND r.run_type_id != 7
                    GROUP BY DATE(r.start_time), rt.run_type
                    ORDER BY run_date ASC, rt.run_type ASC
                    "#,
                )
                .bind(env_id)
                .bind(days_ago)
                .fetch_all(sqlite_pool)
                .await?;

                let mut result = AHashMap::new();
                for row in rows {
                    let date: String = row.get("run_date");
                    let run_type: String = row.get("run_type");
                    let count: i64 = row.get("count");

                    result
                        .entry(date)
                        .or_insert_with(AHashMap::new)
                        .insert(run_type, count);
                }
                Ok(result)
            }
        }
    }

    /// Get run type chart data with filters for time range, time unit, and run types
    pub async fn get_run_type_chart_data_with_filters(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        days: i32,
        time_unit: &str,
        run_types: &[&str],
    ) -> Result<AHashMap<String, AHashMap<String, i64>>, RunError> {
        let days_ago = Utc::now() - chrono::Duration::days(days as i64);

        // Create run type filter for SQL IN clause
        let run_type_placeholders = run_types.iter().map(|_| "?").collect::<Vec<_>>().join(", ");

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let (group_by_clause, date_format) = match time_unit {
                    "hour" => ("DATE_TRUNC('hour', r.start_time)", "%Y-%m-%d %H:00"),
                    "month" => ("DATE_TRUNC('month', r.start_time)", "%Y-%m"),
                    _ => ("DATE_TRUNC('day', r.start_time)", "%Y-%m-%d"), // default to day
                };

                let run_type_placeholders = (1..=run_types.len())
                    .map(|i| format!("${}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");

                let query = format!(
                    r#"
                    SELECT
                        {} as time_period,
                        rt.run_type,
                        COUNT(*) as count
                    FROM run r
                    JOIN run_type rt ON r.run_type_id = rt.run_type_id
                    WHERE r.env_id = $1 AND r.start_time >= $2 AND rt.run_type IN ({})
                    GROUP BY time_period, rt.run_type
                    ORDER BY time_period ASC, rt.run_type ASC
                    "#,
                    group_by_clause, run_type_placeholders
                );

                let mut q = sqlx::query(sqlx::AssertSqlSafe(query.as_str()))
                    .bind(env_id)
                    .bind(days_ago);
                for run_type in run_types {
                    q = q.bind(*run_type);
                }

                let rows = q.fetch_all(pg_pool).await?;

                let mut result = AHashMap::new();
                for row in rows {
                    let time_period: chrono::DateTime<Utc> = row.get("time_period");
                    let run_type: String = row.get("run_type");
                    let count: i64 = row.get("count");

                    let time_str = time_period.format(date_format).to_string();
                    result
                        .entry(time_str)
                        .or_insert_with(AHashMap::new)
                        .insert(run_type, count);
                }
                Ok(result)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let (group_by_clause, _date_format) = match time_unit {
                    "hour" => ("strftime('%Y-%m-%d %H:00', r.start_time)", "%Y-%m-%d %H:00"),
                    "month" => ("strftime('%Y-%m', r.start_time)", "%Y-%m"),
                    _ => ("DATE(r.start_time)", "%Y-%m-%d"), // default to day
                };

                let query = format!(
                    r#"
                    SELECT
                        {} as time_period,
                        rt.run_type,
                        COUNT(*) as count
                    FROM run r
                    JOIN run_type rt ON r.run_type_id = rt.run_type_id
                    WHERE r.env_id = ? AND r.start_time >= ? AND rt.run_type IN ({})
                    GROUP BY time_period, rt.run_type
                    ORDER BY time_period ASC, rt.run_type ASC
                    "#,
                    group_by_clause, run_type_placeholders
                );

                let mut q = sqlx::query(sqlx::AssertSqlSafe(query.as_str()))
                    .bind(env_id)
                    .bind(days_ago);
                for run_type in run_types {
                    q = q.bind(*run_type);
                }

                let rows = q.fetch_all(sqlite_pool).await?;

                let mut result = AHashMap::new();
                for row in rows {
                    let time_period: String = row.get("time_period");
                    let run_type: String = row.get("run_type");
                    let count: i64 = row.get("count");

                    result
                        .entry(time_period)
                        .or_insert_with(AHashMap::new)
                        .insert(run_type, count);
                }
                Ok(result)
            }
        }
    }

    /// Get run type chart data with filters for time range, time unit, and run types.
    ///
    /// `time_range_cutoff` is `None` for "all time" or `Some(cutoff)` to limit
    /// to runs whose `start_time` is at or after the cutoff. Compute via
    /// [`crate::time_range::parse_time_range_cutoff`].
    pub async fn get_run_type_chart_data_with_interval_filters(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        time_range_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        time_unit: &str,
        run_types: &[&str],
    ) -> Result<AHashMap<String, AHashMap<String, i64>>, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let (group_by_clause, date_format) = match time_unit {
                    "hour" => ("DATE_TRUNC('hour', r.start_time)", "%Y-%m-%d %H:00"),
                    "month" => ("DATE_TRUNC('month', r.start_time)", "%Y-%m"),
                    _ => ("DATE_TRUNC('day', r.start_time)", "%Y-%m-%d"), // default to day
                };

                // $1 = env_id; $2 = optional cutoff; run_types start at $2 or $3.
                let run_type_start = if time_range_cutoff.is_some() { 3 } else { 2 };
                let run_type_placeholders = (run_type_start..run_type_start + run_types.len())
                    .map(|i| format!("${}", i))
                    .collect::<Vec<_>>()
                    .join(", ");

                let time_clause = if time_range_cutoff.is_some() {
                    "AND r.start_time >= $2 "
                } else {
                    ""
                };

                let query = format!(
                    r#"
                    SELECT
                        {} as time_period,
                        rt.run_type,
                        COUNT(*) as count
                    FROM run r
                    JOIN run_type rt ON r.run_type_id = rt.run_type_id
                    WHERE r.env_id = $1 {}AND rt.run_type IN ({})
                    GROUP BY time_period, rt.run_type
                    ORDER BY time_period ASC, rt.run_type ASC
                    "#,
                    group_by_clause, time_clause, run_type_placeholders
                );

                let mut q = sqlx::query(sqlx::AssertSqlSafe(query.as_str())).bind(env_id);

                if let Some(cutoff) = time_range_cutoff {
                    q = q.bind(cutoff);
                }

                for run_type in run_types {
                    q = q.bind(*run_type);
                }

                let rows = q.fetch_all(pg_pool).await?;

                let mut result = AHashMap::new();
                for row in rows {
                    let time_period: chrono::DateTime<Utc> = row.get("time_period");
                    let run_type: String = row.get("run_type");
                    let count: i64 = row.get("count");

                    let time_str = time_period.format(date_format).to_string();
                    result
                        .entry(time_str)
                        .or_insert_with(AHashMap::new)
                        .insert(run_type, count);
                }
                Ok(result)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let (group_by_clause, _date_format) = match time_unit {
                    "hour" => ("strftime('%Y-%m-%d %H:00', r.start_time)", "%Y-%m-%d %H:00"),
                    "month" => ("strftime('%Y-%m', r.start_time)", "%Y-%m"),
                    _ => ("DATE(r.start_time)", "%Y-%m-%d"), // default to day
                };

                let time_cutoff = time_range_cutoff.map(since_binds);
                let time_filter = if time_cutoff.is_some() {
                    since_clause("r.start_time")
                } else {
                    "1=1".to_string()
                };

                let run_type_placeholders = (1..=run_types.len())
                    .map(|_| "?")
                    .collect::<Vec<_>>()
                    .join(", ");

                let query = format!(
                    r#"
                    SELECT
                        {} as time_period,
                        rt.run_type,
                        COUNT(*) as count
                    FROM run r
                    JOIN run_type rt ON r.run_type_id = rt.run_type_id
                    WHERE r.env_id = ? AND {} AND rt.run_type IN ({})
                    GROUP BY time_period, rt.run_type
                    ORDER BY time_period ASC, rt.run_type ASC
                    "#,
                    group_by_clause, time_filter, run_type_placeholders
                );

                let mut q = sqlx::query(sqlx::AssertSqlSafe(query.as_str())).bind(env_id);
                if let Some([day, instant]) = &time_cutoff {
                    q = q.bind(day).bind(instant);
                }
                for run_type in run_types {
                    q = q.bind(*run_type);
                }

                let rows = q.fetch_all(sqlite_pool).await?;

                let mut result = AHashMap::new();
                for row in rows {
                    let time_period: String = row.get("time_period");
                    let run_type: String = row.get("run_type");
                    let count: i64 = row.get("count");

                    result
                        .entry(time_period)
                        .or_insert_with(AHashMap::new)
                        .insert(run_type, count);
                }
                Ok(result)
            }
        }
    }

    /// Get run status chart data with filters for time range, time unit, and run statuses
    pub async fn get_run_status_chart_data_with_filters(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        days: i32,
        time_unit: &str,
        statuses: &[&str],
    ) -> Result<AHashMap<String, AHashMap<String, i64>>, RunError> {
        let days_ago = Utc::now() - chrono::Duration::days(days as i64);

        // Create status filter for SQL IN clause
        let status_placeholders = statuses.iter().map(|_| "?").collect::<Vec<_>>().join(", ");

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let (group_by_clause, date_format) = match time_unit {
                    "hour" => ("DATE_TRUNC('hour', r.start_time)", "%Y-%m-%d %H:00"),
                    "month" => ("DATE_TRUNC('month', r.start_time)", "%Y-%m"),
                    _ => ("DATE_TRUNC('day', r.start_time)", "%Y-%m-%d"), // default to day
                };

                let status_placeholders = (1..=statuses.len())
                    .map(|i| format!("${}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");

                let query = format!(
                    r#"
                    SELECT
                        {} as time_period,
                        rs.status,
                        COUNT(*) as count
                    FROM run r
                    JOIN run_status rs ON r.status_id = rs.status_id
                    WHERE r.env_id = $1 AND r.start_time >= $2 AND r.run_type_id != 7 AND rs.status IN ({})
                    GROUP BY time_period, rs.status
                    ORDER BY time_period ASC, rs.status ASC
                    "#,
                    group_by_clause, status_placeholders
                );

                let mut q = sqlx::query(sqlx::AssertSqlSafe(query.as_str()))
                    .bind(env_id)
                    .bind(days_ago);
                for status in statuses {
                    q = q.bind(*status);
                }

                let rows = q.fetch_all(pg_pool).await?;

                let mut result = AHashMap::new();
                for row in rows {
                    let time_period: chrono::DateTime<Utc> = row.get("time_period");
                    let status: String = row.get("status");
                    let count: i64 = row.get("count");

                    let time_str = time_period.format(date_format).to_string();
                    result
                        .entry(time_str)
                        .or_insert_with(AHashMap::new)
                        .insert(status, count);
                }
                Ok(result)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let (group_by_clause, _date_format) = match time_unit {
                    "hour" => ("strftime('%Y-%m-%d %H:00', r.start_time)", "%Y-%m-%d %H:00"),
                    "month" => ("strftime('%Y-%m', r.start_time)", "%Y-%m"),
                    _ => ("DATE(r.start_time)", "%Y-%m-%d"), // default to day
                };

                let query = format!(
                    r#"
                    SELECT
                        {} as time_period,
                        rs.status,
                        COUNT(*) as count
                    FROM run r
                    JOIN run_status rs ON r.status_id = rs.status_id
                    WHERE r.env_id = ? AND r.start_time >= ? AND r.run_type_id != 7 AND rs.status IN ({})
                    GROUP BY time_period, rs.status
                    ORDER BY time_period ASC, rs.status ASC
                    "#,
                    group_by_clause, status_placeholders
                );

                let mut q = sqlx::query(sqlx::AssertSqlSafe(query.as_str()))
                    .bind(env_id)
                    .bind(days_ago);
                for status in statuses {
                    q = q.bind(*status);
                }

                let rows = q.fetch_all(sqlite_pool).await?;

                let mut result = AHashMap::new();
                for row in rows {
                    let time_period: String = row.get("time_period");
                    let status: String = row.get("status");
                    let count: i64 = row.get("count");

                    result
                        .entry(time_period)
                        .or_insert_with(AHashMap::new)
                        .insert(status, count);
                }
                Ok(result)
            }
        }
    }

    /// Get run status chart data with filters for time range, time unit, and run statuses.
    ///
    /// See [`Self::get_run_type_chart_data_with_interval_filters`] for the
    /// meaning of `time_range_cutoff`.
    pub async fn get_run_status_chart_data_with_interval_filters(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        time_range_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        time_unit: &str,
        statuses: &[&str],
    ) -> Result<AHashMap<String, AHashMap<String, i64>>, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let (group_by_clause, date_format) = match time_unit {
                    "hour" => ("DATE_TRUNC('hour', r.start_time)", "%Y-%m-%d %H:00"),
                    "month" => ("DATE_TRUNC('month', r.start_time)", "%Y-%m"),
                    _ => ("DATE_TRUNC('day', r.start_time)", "%Y-%m-%d"), // default to day
                };

                let status_start = if time_range_cutoff.is_some() { 3 } else { 2 };
                let status_placeholders = (status_start..status_start + statuses.len())
                    .map(|i| format!("${}", i))
                    .collect::<Vec<_>>()
                    .join(", ");

                let time_clause = if time_range_cutoff.is_some() {
                    "AND r.start_time >= $2 "
                } else {
                    ""
                };

                let query = format!(
                    r#"
                    SELECT
                        {} as time_period,
                        rs.status,
                        COUNT(*) as count
                    FROM run r
                    JOIN run_status rs ON r.status_id = rs.status_id
                    WHERE r.env_id = $1 {}AND rs.status IN ({})
                    GROUP BY time_period, rs.status
                    ORDER BY time_period ASC, rs.status ASC
                    "#,
                    group_by_clause, time_clause, status_placeholders
                );

                let mut q = sqlx::query(sqlx::AssertSqlSafe(query.as_str())).bind(env_id);

                if let Some(cutoff) = time_range_cutoff {
                    q = q.bind(cutoff);
                }

                for status in statuses {
                    q = q.bind(*status);
                }

                let rows = q.fetch_all(pg_pool).await?;

                let mut result = AHashMap::new();
                for row in rows {
                    let time_period: chrono::DateTime<Utc> = row.get("time_period");
                    let status: String = row.get("status");
                    let count: i64 = row.get("count");

                    let time_str = time_period.format(date_format).to_string();
                    result
                        .entry(time_str)
                        .or_insert_with(AHashMap::new)
                        .insert(status, count);
                }
                Ok(result)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let (group_by_clause, _date_format) = match time_unit {
                    "hour" => ("strftime('%Y-%m-%d %H:00', r.start_time)", "%Y-%m-%d %H:00"),
                    "month" => ("strftime('%Y-%m', r.start_time)", "%Y-%m"),
                    _ => ("DATE(r.start_time)", "%Y-%m-%d"), // default to day
                };

                let time_cutoff = time_range_cutoff.map(since_binds);
                let time_filter = if time_cutoff.is_some() {
                    since_clause("r.start_time")
                } else {
                    "1=1".to_string()
                };

                let status_placeholders = (1..=statuses.len())
                    .map(|_| "?")
                    .collect::<Vec<_>>()
                    .join(", ");

                let query = format!(
                    r#"
                    SELECT
                        {} as time_period,
                        rs.status,
                        COUNT(*) as count
                    FROM run r
                    JOIN run_status rs ON r.status_id = rs.status_id
                    WHERE r.env_id = ? AND {} AND rs.status IN ({})
                    GROUP BY time_period, rs.status
                    ORDER BY time_period ASC, rs.status ASC
                    "#,
                    group_by_clause, time_filter, status_placeholders
                );

                let mut q = sqlx::query(sqlx::AssertSqlSafe(query.as_str())).bind(env_id);

                if let Some([day, instant]) = &time_cutoff {
                    q = q.bind(day).bind(instant);
                }

                for status in statuses {
                    q = q.bind(*status);
                }

                let rows = q.fetch_all(sqlite_pool).await?;

                let mut result = AHashMap::new();
                for row in rows {
                    let time_period: String = row.get("time_period");
                    let status: String = row.get("status");
                    let count: i64 = row.get("count");

                    result
                        .entry(time_period)
                        .or_insert_with(AHashMap::new)
                        .insert(status, count);
                }
                Ok(result)
            }
        }
    }

    /// Get the earliest run start time for an environment
    pub async fn get_earliest_run_time(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
    ) -> Result<Option<DateTime<Utc>>, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let earliest: Option<DateTime<Utc>> =
                    sqlx::query_scalar("SELECT MIN(start_time) FROM run WHERE env_id = $1")
                        .bind(env_id)
                        .fetch_one(pg_pool)
                        .await?;
                Ok(earliest)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let earliest: Option<DateTime<Utc>> =
                    sqlx::query_scalar("SELECT MIN(start_time) FROM run WHERE env_id = ?")
                        .bind(env_id)
                        .fetch_one(sqlite_pool)
                        .await?;
                Ok(earliest)
            }
        }
    }

    /// Get run type chart data with cross-filters across run types AND statuses.
    ///
    /// See [`Self::get_run_type_chart_data_with_interval_filters`] for the
    /// meaning of `time_range_cutoff`.
    pub async fn get_run_type_chart_data_with_cross_filters(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        project_id: Option<&Uuid>,
        time_range_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        time_unit: &str,
        run_types: &[&str],
        statuses: &[&str],
    ) -> Result<AHashMap<String, AHashMap<String, i64>>, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let (group_by_clause, date_format) = match time_unit {
                    "hour" => ("DATE_TRUNC('hour', r.start_time)", "%Y-%m-%d %H:00"),
                    "month" => ("DATE_TRUNC('month', r.start_time)", "%Y-%m"),
                    _ => ("DATE_TRUNC('day', r.start_time)", "%Y-%m-%d"), // default to day
                };

                let mut param_count = 1; // env_id is $1

                if time_range_cutoff.is_some() {
                    param_count += 1; // cutoff is $2
                }

                let (build_join, project_clause) = if project_id.is_some() {
                    param_count += 1;
                    (
                        "JOIN build b ON r.build_id = b.build_id",
                        format!("AND b.project_id = ${} ", param_count),
                    )
                } else {
                    ("", String::new())
                };

                let time_clause = if time_range_cutoff.is_some() {
                    "AND r.start_time >= $2 "
                } else {
                    ""
                };

                let query = format!(
                    r#"
                    SELECT
                        {} as time_period,
                        rt.run_type,
                        COUNT(*) as count
                    FROM run r
                    JOIN run_type rt ON r.run_type_id = rt.run_type_id
                    {}
                    WHERE r.env_id = $1 {}{}AND {} AND {}
                    GROUP BY time_period, rt.run_type
                    ORDER BY time_period ASC, rt.run_type ASC
                    "#,
                    group_by_clause,
                    build_join,
                    time_clause,
                    project_clause,
                    run_type_filter(run_types),
                    status_filter(statuses)
                );

                let mut q = sqlx::query(sqlx::AssertSqlSafe(query.as_str())).bind(env_id);

                if let Some(cutoff) = time_range_cutoff {
                    q = q.bind(cutoff);
                }

                if let Some(project_id) = project_id {
                    q = q.bind(project_id);
                }

                let rows = q.fetch_all(pg_pool).await?;

                let mut result = AHashMap::new();
                for row in rows {
                    let time_period: chrono::DateTime<Utc> = row.get("time_period");
                    let run_type: String = row.get("run_type");
                    let count: i64 = row.get("count");

                    let time_str = time_period.format(date_format).to_string();
                    result
                        .entry(time_str)
                        .or_insert_with(AHashMap::new)
                        .insert(run_type, count);
                }
                Ok(result)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let (group_by_clause, _date_format) = match time_unit {
                    "hour" => ("strftime('%Y-%m-%d %H:00', r.start_time)", "%Y-%m-%d %H:00"),
                    "month" => ("strftime('%Y-%m', r.start_time)", "%Y-%m"),
                    _ => ("DATE(r.start_time)", "%Y-%m-%d"), // default to day
                };

                let time_cutoff = time_range_cutoff.map(since_binds);
                let time_filter = if time_cutoff.is_some() {
                    since_clause("r.start_time")
                } else {
                    "1=1".to_string()
                };
                let (build_join, project_clause) = if project_id.is_some() {
                    (
                        "JOIN build b ON r.build_id = b.build_id",
                        "AND b.project_id = ?",
                    )
                } else {
                    ("", "")
                };

                let query = format!(
                    r#"
                    SELECT
                        {} as time_period,
                        rt.run_type,
                        COUNT(*) as count
                    FROM run r
                    JOIN run_type rt ON r.run_type_id = rt.run_type_id
                    {}
                    WHERE r.env_id = ? AND {} {} AND {} AND {}
                    GROUP BY time_period, rt.run_type
                    ORDER BY time_period ASC, rt.run_type ASC
                    "#,
                    group_by_clause,
                    build_join,
                    time_filter,
                    project_clause,
                    run_type_filter(run_types),
                    status_filter(statuses)
                );

                let mut q = sqlx::query(sqlx::AssertSqlSafe(query.as_str())).bind(env_id);

                if let Some([day, instant]) = &time_cutoff {
                    q = q.bind(day).bind(instant);
                }

                if let Some(project_id) = project_id {
                    q = q.bind(project_id);
                }

                let rows = q.fetch_all(sqlite_pool).await?;

                let mut result = AHashMap::new();
                for row in rows {
                    let time_period: String = row.get("time_period");
                    let run_type: String = row.get("run_type");
                    let count: i64 = row.get("count");

                    result
                        .entry(time_period)
                        .or_insert_with(AHashMap::new)
                        .insert(run_type, count);
                }
                Ok(result)
            }
        }
    }

    /// Get run status chart data with cross-filters across statuses AND run types.
    ///
    /// See [`Self::get_run_type_chart_data_with_interval_filters`] for the
    /// meaning of `time_range_cutoff`.
    pub async fn get_run_status_chart_data_with_cross_filters(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        project_id: Option<&Uuid>,
        time_range_cutoff: Option<chrono::DateTime<chrono::Utc>>,
        time_unit: &str,
        statuses: &[&str],
        run_types: &[&str],
    ) -> Result<AHashMap<String, AHashMap<String, i64>>, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let (group_by_clause, date_format) = match time_unit {
                    "hour" => ("DATE_TRUNC('hour', r.start_time)", "%Y-%m-%d %H:00"),
                    "month" => ("DATE_TRUNC('month', r.start_time)", "%Y-%m"),
                    _ => ("DATE_TRUNC('day', r.start_time)", "%Y-%m-%d"), // default to day
                };

                let mut param_count = 1; // env_id is $1

                if time_range_cutoff.is_some() {
                    param_count += 1; // cutoff is $2
                }

                let (build_join, project_clause) = if project_id.is_some() {
                    param_count += 1;
                    (
                        "JOIN build b ON r.build_id = b.build_id",
                        format!("AND b.project_id = ${} ", param_count),
                    )
                } else {
                    ("", String::new())
                };

                let time_clause = if time_range_cutoff.is_some() {
                    "AND r.start_time >= $2 "
                } else {
                    ""
                };

                let query = format!(
                    r#"
                    SELECT
                        {} as time_period,
                        rs.status,
                        COUNT(*) as count
                    FROM run r
                    JOIN run_status rs ON r.status_id = rs.status_id
                    {}
                    WHERE r.env_id = $1 {}{}AND {} AND {}
                    GROUP BY time_period, rs.status
                    ORDER BY time_period ASC, rs.status ASC
                    "#,
                    group_by_clause,
                    build_join,
                    time_clause,
                    project_clause,
                    status_filter(statuses),
                    run_type_filter(run_types)
                );

                let mut q = sqlx::query(sqlx::AssertSqlSafe(query.as_str())).bind(env_id);

                if let Some(cutoff) = time_range_cutoff {
                    q = q.bind(cutoff);
                }

                if let Some(project_id) = project_id {
                    q = q.bind(project_id);
                }

                let rows = q.fetch_all(pg_pool).await?;

                let mut result = AHashMap::new();
                for row in rows {
                    let time_period: chrono::DateTime<Utc> = row.get("time_period");
                    let status: String = row.get("status");
                    let count: i64 = row.get("count");

                    let time_str = time_period.format(date_format).to_string();
                    result
                        .entry(time_str)
                        .or_insert_with(AHashMap::new)
                        .insert(status, count);
                }
                Ok(result)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let (group_by_clause, _date_format) = match time_unit {
                    "hour" => ("strftime('%Y-%m-%d %H:00', r.start_time)", "%Y-%m-%d %H:00"),
                    "month" => ("strftime('%Y-%m', r.start_time)", "%Y-%m"),
                    _ => ("DATE(r.start_time)", "%Y-%m-%d"), // default to day
                };

                let time_cutoff = time_range_cutoff.map(since_binds);
                let time_filter = if time_cutoff.is_some() {
                    since_clause("r.start_time")
                } else {
                    "1=1".to_string()
                };
                let (build_join, project_clause) = if project_id.is_some() {
                    (
                        "JOIN build b ON r.build_id = b.build_id",
                        "AND b.project_id = ?",
                    )
                } else {
                    ("", "")
                };

                let query = format!(
                    r#"
                    SELECT
                        {} as time_period,
                        rs.status,
                        COUNT(*) as count
                    FROM run r
                    JOIN run_status rs ON r.status_id = rs.status_id
                    {}
                    WHERE r.env_id = ? AND {} {} AND {} AND {}
                    GROUP BY time_period, rs.status
                    ORDER BY time_period ASC, rs.status ASC
                    "#,
                    group_by_clause,
                    build_join,
                    time_filter,
                    project_clause,
                    status_filter(statuses),
                    run_type_filter(run_types)
                );

                let mut q = sqlx::query(sqlx::AssertSqlSafe(query.as_str())).bind(env_id);

                if let Some([day, instant]) = &time_cutoff {
                    q = q.bind(day).bind(instant);
                }

                if let Some(project_id) = project_id {
                    q = q.bind(project_id);
                }

                let rows = q.fetch_all(sqlite_pool).await?;

                let mut result = AHashMap::new();
                for row in rows {
                    let time_period: String = row.get("time_period");
                    let status: String = row.get("status");
                    let count: i64 = row.get("count");

                    result
                        .entry(time_period)
                        .or_insert_with(AHashMap::new)
                        .insert(status, count);
                }
                Ok(result)
            }
        }
    }

    /// Get runs by stream_id with pagination
    pub async fn get_runs_by_stream(
        db: &crate::db::DatabasePool,
        stream_id: &Uuid,
        env_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Run>, RunError> {
        let limit = limit.unwrap_or(50);
        let offset = offset.unwrap_or(0);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                // Postgres assumes that an offset it is given as a parameter skips
                // rows. The reused plan then looks so much worse that it plans the
                // query again on every call, which takes longer than running it.
                let paging = if offset == 0 {
                    "LIMIT $3"
                } else {
                    "LIMIT $3 OFFSET $4"
                };
                let query = format!(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN e.event_data->>'fn' END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.stream_id = $1 AND r.env_id = $2 ORDER BY r.start_time DESC, r.run_id DESC {paging}"
                );
                let mut rows = sqlx::query_as::<_, Run>(sqlx::AssertSqlSafe(query.as_str()))
                    .bind(stream_id)
                    .bind(env_id)
                    .bind(limit);
                if offset != 0 {
                    rows = rows.bind(offset);
                }
                let runs = rows.fetch_all(pg_pool).await?;
                Ok(runs)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let runs = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN json_extract(e.event_data, '$.fn') END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.stream_id = ? AND r.env_id = ? ORDER BY r.start_time DESC, r.rowid LIMIT ? OFFSET ?"
                )
                .bind(stream_id)
                .bind(env_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(sqlite_pool)
                .await?;
                Ok(runs)
            }
        }
    }

    /// The [`RunHead`]s of the runs [`Run::get_runs_by_stream`] returns for the
    /// same `limit`, in the same order but for runs that started together.
    pub async fn get_heads_by_stream(
        db: &crate::db::DatabasePool,
        stream_id: &Uuid,
        env_id: &Uuid,
        limit: i64,
    ) -> Result<Vec<RunHead>, RunError> {
        let heads = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_as(HEADS_BY_STREAM_PG)
                    .bind(stream_id)
                    .bind(env_id)
                    .bind(limit)
                    .fetch_all(pg_pool)
                    .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_as(HEADS_BY_STREAM_SQLITE)
                    .bind(stream_id)
                    .bind(env_id)
                    .bind(limit)
                    .fetch_all(sqlite_pool)
                    .await?
            }
        };
        Ok(heads)
    }

    /// The rows [`Run::get_runs_by_stream`] returns for `run_ids`, in the order
    /// of `run_ids`. The IDs come from [`Run::get_heads_by_stream`], which
    /// checks the stream and environment; repeating that here would let
    /// PostgreSQL read the whole stream instead of these rows.
    pub async fn get_runs_by_ids(
        db: &crate::db::DatabasePool,
        run_ids: &[Uuid],
    ) -> Result<Vec<Run>, RunError> {
        let mut runs = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN e.event_data->>'fn' END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.run_id = ANY($1)"
                )
                .bind(run_ids)
                .fetch_all(pg_pool)
                .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let q = format!(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN json_extract(e.event_data, '$.fn') END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.run_id IN ({})",
                    sqlite_placeholders(run_ids.len())
                );
                let mut query = sqlx::query_as::<_, Run>(sqlx::AssertSqlSafe(q));
                for run_id in run_ids {
                    query = query.bind(run_id);
                }
                query.fetch_all(sqlite_pool).await?
            }
        };
        runs.sort_by_cached_key(|run| run_ids.iter().position(|id| *id == run.run_id));
        Ok(runs)
    }

    /// Get count of runs by stream_id
    pub async fn get_count_by_stream(
        db: &crate::db::DatabasePool,
        stream_id: &Uuid,
        env_id: &Uuid,
    ) -> Result<i64, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM run WHERE stream_id = $1 AND env_id = $2",
                )
                .bind(stream_id)
                .bind(env_id)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM run WHERE stream_id = ? AND env_id = ?",
                )
                .bind(stream_id)
                .bind(env_id)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }

    /// Get runs that are pending retry and ready to be retried (next_retry_at <= now)
    /// Limited to batch_size runs to avoid overwhelming the system. The
    /// scheduler defers retries whose environment is not admitting work (see
    /// [`Run::deferred_retry_at`]), so a suspended tenant's backlog leaves the
    /// due set instead of occupying every batch or slowing this indexed scan.
    pub async fn get_pending_retries(
        db: &crate::db::DatabasePool,
        batch_size: i64,
    ) -> Result<Vec<Run>, RunError> {
        Self::get_pending_retries_for_environment(db, batch_size, None).await
    }

    /// Pending retries, optionally limited to one environment, as a
    /// profile-scoped development scheduler needs.
    pub async fn get_pending_retries_for_environment(
        db: &crate::db::DatabasePool,
        batch_size: i64,
        env_id: Option<Uuid>,
    ) -> Result<Vec<Run>, RunError> {
        let now = chrono::Utc::now();

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let runs = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, r.event_handler_fn, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN e.event_data->>'fn' END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.status_id = 5 AND r.next_retry_at IS NOT NULL AND r.next_retry_at <= $1 AND ($3::uuid IS NULL OR r.env_id = $3) ORDER BY r.next_retry_at ASC LIMIT $2"
                )
                .bind(now)
                .bind(batch_size)
                .bind(env_id)
                .fetch_all(pg_pool)
                .await?;
                Ok(runs)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let runs = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, r.event_handler_fn, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN json_extract(e.event_data, '$.fn') END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.status_id = 5 AND r.next_retry_at IS NOT NULL AND r.next_retry_at <= ? AND (? IS NULL OR r.env_id = ?) ORDER BY r.next_retry_at ASC LIMIT ?"
                )
                .bind(now)
                .bind(env_id)
                .bind(env_id)
                .bind(batch_size)
                .fetch_all(sqlite_pool)
                .await?;
                Ok(runs)
            }
        }
    }

    /// Get runs for a specific agent_type (qualified name) with pagination.
    pub async fn get_runs_by_agent_type(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        agent_type: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Run>, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let runs = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN e.event_data->>'fn' END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at, r.access_id, r.agent_type FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.env_id = $1 AND r.agent_type = $2 ORDER BY r.start_time DESC, r.run_id DESC LIMIT $3 OFFSET $4",
                )
                .bind(env_id)
                .bind(agent_type)
                .bind(limit)
                .bind(offset)
                .fetch_all(pg_pool)
                .await?;
                Ok(runs)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let runs = sqlx::query_as::<_, Run>(
                    "SELECT r.run_id, r.env_id, r.stream_id, r.build_id, r.run_type_id, rt.run_type, r.origin_run_id, r.event_id, r.start_time, r.stop_time, r.status_id, rs.status, r.by_user_id, r.result, r.info, r.retry_attempt, r.next_retry_at, b.project_id, p.name as project_name, COALESCE(CASE WHEN e.event_type IN ('hot:call', 'hot:schedule') THEN json_extract(e.event_data, '$.fn') END, r.event_handler_fn, (SELECT function_name FROM call WHERE run_id = r.run_id AND parent_call_id IS NULL ORDER BY COALESCE(line, 0) > 0 DESC, start_time DESC, call_id DESC LIMIT 1), (SELECT function_name FROM task WHERE run_id = r.run_id LIMIT 1)) as event_fn, e.created_at as queued_at, r.access_id, r.agent_type FROM run r JOIN run_status rs ON r.status_id = rs.status_id JOIN run_type rt ON r.run_type_id = rt.run_type_id LEFT JOIN build b ON r.build_id = b.build_id LEFT JOIN project p ON b.project_id = p.project_id LEFT JOIN event e ON r.event_id = e.event_id WHERE r.env_id = ? AND r.agent_type = ? ORDER BY r.start_time DESC, r.rowid LIMIT ? OFFSET ?",
                )
                .bind(env_id)
                .bind(agent_type)
                .bind(limit)
                .bind(offset)
                .fetch_all(sqlite_pool)
                .await?;
                Ok(runs)
            }
        }
    }

    /// Count runs for a specific agent_type.
    pub async fn get_count_by_agent_type(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        agent_type: &str,
    ) -> Result<i64, RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM run WHERE env_id = $1 AND agent_type = $2",
                )
                .bind(env_id)
                .bind(agent_type)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM run WHERE env_id = ? AND agent_type = ?",
                )
                .bind(env_id)
                .bind(agent_type)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }

    /// Count distinct stream_ids for a specific agent_type (recent 24h).
    pub async fn count_active_streams_by_agent_type(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        agent_type: &str,
    ) -> Result<i64, RunError> {
        let since = chrono::Utc::now() - chrono::Duration::hours(24);
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(DISTINCT stream_id) FROM run WHERE env_id = $1 AND agent_type = $2 AND start_time >= $3",
                )
                .bind(env_id)
                .bind(agent_type)
                .bind(since)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(DISTINCT stream_id) FROM run WHERE env_id = ? AND agent_type = ? AND start_time >= ?",
                )
                .bind(env_id)
                .bind(agent_type)
                .bind(since)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }

    /// When to look again at a pending retry whose environment is not
    /// admitting work. The wait is half the run's age, between one minute and
    /// one day, so a suspended tenant's backlog is re-checked rarely instead of
    /// staying at the head of the due set. A reactivated environment's old
    /// retries resume within that wait.
    pub fn deferred_retry_at(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        retry_deferral(self.stop_time.unwrap_or(self.start_time), now)
    }

    /// Move a pending retry out of the due window until `until`.
    pub async fn defer_pending_retry(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
        until: DateTime<Utc>,
    ) -> Result<(), RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query("UPDATE hot.run SET next_retry_at = $2 WHERE run_id = $1 AND status_id = 5 AND next_retry_at IS NOT NULL")
                    .bind(run_id)
                    .bind(until)
                    .execute(pg_pool)
                    .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query("UPDATE run SET next_retry_at = ? WHERE run_id = ? AND status_id = 5 AND next_retry_at IS NOT NULL")
                    .bind(until)
                    .bind(run_id)
                    .execute(sqlite_pool)
                    .await?;
            }
        }
        Ok(())
    }

    /// Mark a pending retry run as failed (exhausted retries or manual cancellation)
    pub async fn mark_retry_as_failed(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
    ) -> Result<(), RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "UPDATE hot.run SET status_id = 3, next_retry_at = NULL WHERE run_id = $1",
                )
                .bind(run_id)
                .execute(pg_pool)
                .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query("UPDATE run SET status_id = 3, next_retry_at = NULL WHERE run_id = ?")
                    .bind(run_id)
                    .execute(sqlite_pool)
                    .await?;
            }
        }
        Ok(())
    }

    /// The newest run that an event of `env_id` started.
    pub async fn newest_of_event(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        event_id: &Uuid,
    ) -> Result<Option<Run>, RunError> {
        let query = "SELECT run_id FROM run WHERE event_id = $1 AND env_id = $2
             ORDER BY start_time DESC, run_id DESC LIMIT 1";
        let run_id: Option<Uuid> = match db {
            crate::db::DatabasePool::Postgres(pool) => {
                sqlx::query_scalar(query)
                    .bind(event_id)
                    .bind(env_id)
                    .fetch_optional(pool)
                    .await?
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                sqlx::query_scalar(query)
                    .bind(event_id)
                    .bind(env_id)
                    .fetch_optional(pool)
                    .await?
            }
        };
        match run_id {
            Some(run_id) => Self::get_run(db, &run_id).await.map(Some),
            None => Ok(None),
        }
    }

    /// Cancel a failed run that waits for its retry. Returns whether it still
    /// did. The retry may be on its way to the queue, or in it, before the run
    /// is marked, so the retry's event is cancelled as well.
    pub async fn cancel_pending_retry(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
        reason: &str,
    ) -> Result<bool, RunError> {
        let result = cancellation(reason);
        let query =
            "UPDATE run SET status_id = $1, stop_time = $2, next_retry_at = NULL, result = $3
             WHERE run_id = $4 AND status_id = $5 RETURNING env_id, retry_attempt";
        macro_rules! cancel {
            ($pool:expr, $now:literal $(, $bound:expr)?) => {{
                let mut tx = $pool.begin().await?;
                let waiting: Option<(Uuid, i16)> = sqlx::query_as(query)
                    .bind(RunStatus::Cancelled.as_id())
                    .bind(Utc::now())
                    .bind(&result)
                    .bind(run_id)
                    .bind(RunStatus::PendingRetry.as_id())
                    .fetch_optional(&mut *tx)
                    .await?;
                let Some((env_id, retry_attempt)) = waiting else {
                    return Ok(false);
                };
                sqlx::query(concat!(
                    "INSERT INTO cancel_request (target_id, env_id, reason, created_at) \
                     VALUES ($1, $2, $3, ",
                    $now,
                    ") ON CONFLICT (target_id) DO NOTHING"
                ))
                .bind(Self::retry_event_id(run_id, retry_attempt))
                .bind(env_id)
                .bind(reason)
                $(.bind($bound))?
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
            }};
        }
        match db {
            crate::db::DatabasePool::Postgres(pool) => cancel!(pool, "now()"),
            crate::db::DatabasePool::Sqlite(pool) => cancel!(pool, "$4", Utc::now()),
        }
        Ok(true)
    }

    /// [`Run::cancel_pending_retry`] if somebody asked for the run, or for the
    /// runs of its event, to be cancelled. Its worker looks for such requests
    /// about once a second, so a run can fail before the worker sees one.
    /// Returns whether somebody did.
    pub async fn cancel_requested_retry(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
        event_id: Option<&Uuid>,
    ) -> Result<bool, RunError> {
        let Some(reason) = crate::db::CancelRequest::reason_for(db, run_id, event_id).await? else {
            return Ok(false);
        };
        Self::cancel_pending_retry(db, run_id, &reason).await?;
        Ok(true)
    }

    /// Mark a pending retry whose retry is queued as failed, settle the enqueue
    /// of the retry's event, and record the retry's run, if it is one, in
    /// `info.retry_run_id`. All at once, so the attempt names its retry from the
    /// moment it reads as failed, and an attempt still due isn't settled. One
    /// that was cancelled meanwhile stays so.
    pub async fn mark_retry_queued(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
        retry_event_id: &Uuid,
        retry_run_id: Option<&Uuid>,
    ) -> Result<(), RunError> {
        let retry = retry_run_id.map(Uuid::to_string);
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                // `IS TRUE` keeps this off the index of the status, which has
                // every run that waits for its retry.
                sqlx::query(
                    "WITH settled AS ( \
                         UPDATE event SET enqueue_leased_until = NULL, enqueue_payload = NULL \
                         WHERE event_id = $3 AND (enqueue_leased_until IS NOT NULL OR enqueue_payload IS NOT NULL) \
                     ) \
                     UPDATE run SET status_id = 3, next_retry_at = NULL, \
                     info = CASE WHEN $2::text IS NULL THEN info \
                         ELSE COALESCE(info, '{}'::jsonb) || jsonb_build_object('retry_run_id', $2::text) END \
                     WHERE run_id = $1 AND (status_id = 5) IS TRUE",
                )
                .bind(run_id)
                .bind(retry)
                .bind(retry_event_id)
                .execute(pg_pool)
                .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let mut tx = sqlite_pool.begin().await?;
                sqlx::query("UPDATE event SET enqueue_leased_until = NULL, enqueue_payload = NULL WHERE event_id = ? AND (enqueue_leased_until IS NOT NULL OR enqueue_payload IS NOT NULL)")
                    .bind(retry_event_id)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(
                    "UPDATE run SET status_id = 3, next_retry_at = NULL, \
                     info = CASE WHEN $1 IS NULL THEN info \
                         ELSE json_set(COALESCE(info, '{}'), '$.retry_run_id', $1) END \
                     WHERE run_id = $2 AND status_id = 5",
                )
                .bind(retry)
                .bind(run_id)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
            }
        }
        Ok(())
    }

    /// Mark a pending retry that cannot run (its event is gone) as failed for
    /// good. The worker raised `retry_attempt` when it scheduled the retry;
    /// lowering it back to the attempt that ran keeps the failure from reading
    /// as a retried attempt.
    pub async fn mark_retry_abandoned(
        db: &crate::db::DatabasePool,
        run_id: &Uuid,
    ) -> Result<(), RunError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "UPDATE run SET status_id = 3, next_retry_at = NULL, \
                     retry_attempt = GREATEST(retry_attempt - 1, 0) \
                     WHERE run_id = $1 AND status_id = 5",
                )
                .bind(run_id)
                .execute(pg_pool)
                .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query(
                    "UPDATE run SET status_id = 3, next_retry_at = NULL, \
                     retry_attempt = MAX(retry_attempt - 1, 0) \
                     WHERE run_id = ? AND status_id = 5",
                )
                .bind(run_id)
                .execute(sqlite_pool)
                .await?;
            }
        }
        Ok(())
    }
}

fn retry_deferral(failed_at: DateTime<Utc>, now: DateTime<Utc>) -> DateTime<Utc> {
    let age = (now - failed_at).max(chrono::Duration::zero());
    now + (age / 2).clamp(chrono::Duration::minutes(1), chrono::Duration::days(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_run_version_changes_when_its_outcome_does() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let run = Run::get_run(&db, &data.run_id).await.unwrap();
        let before = RunVersion::from(&run);
        assert_eq!(Run::get_version(&db, &data.run_id).await.unwrap(), before);
        Run::fail_run(&db, &data.run_id, "boom").await.unwrap();
        let after = Run::get_version(&db, &data.run_id).await.unwrap();
        assert_ne!(after, before);
        let run = Run::get_run(&db, &data.run_id).await.unwrap();
        assert_eq!(RunVersion::from(&run), after);
        assert!(matches!(
            Run::get_version(&db, &Uuid::now_v7()).await,
            Err(RunError::NotFound)
        ));
    }

    /// A subscription's poll reads `get_heads_by_stream`, and the rows it needs
    /// by ID, in place of `get_runs_by_stream`.
    #[tokio::test]
    async fn stream_heads_and_rows_by_id_match_the_streams_runs() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let start = Utc::now();
        let mut origin = None;
        for i in 1..=5i64 {
            let run_id = Uuid::now_v7();
            Run::insert_run(
                &db,
                &run_id,
                &data.env_id,
                &data.stream_id,
                Some(&data.build_id),
                RunType::Event.as_id(),
                origin.as_ref(),
                &data.user_id,
                // Not in ID order.
                Some(start + chrono::Duration::seconds(i * 7 % 5 + 1)),
                None,
            )
            .await
            .unwrap();
            if i % 2 == 0 {
                Run::fail_run(&db, &run_id, "böom 💥").await.unwrap();
            }
            origin = Some(run_id);
        }

        for limit in [0, 1, 4, 6, 100] {
            let runs =
                Run::get_runs_by_stream(&db, &data.stream_id, &data.env_id, Some(limit), None)
                    .await
                    .unwrap();
            assert_eq!(runs.len() as i64, limit.min(6));
            let heads = Run::get_heads_by_stream(&db, &data.stream_id, &data.env_id, limit)
                .await
                .unwrap();
            let expected: Vec<RunHead> = runs
                .iter()
                .map(|run| RunHead {
                    run_id: run.run_id,
                    origin_run_id: run.origin_run_id,
                    run_type_id: run.run_type_id,
                    status_id: run.status_id,
                    stop_time: run.stop_time,
                    retry_attempt: run.retry_attempt,
                })
                .collect();
            assert_eq!(heads, expected);
            // The first ID names a run that is gone.
            let mut ids = vec![Uuid::now_v7()];
            ids.extend(heads.iter().map(|head| head.run_id));
            let mut by_id = Run::get_runs_by_ids(&db, &ids).await.unwrap();
            assert_eq!(format!("{by_id:?}"), format!("{runs:?}"));
            ids.reverse();
            by_id.reverse();
            let reversed = Run::get_runs_by_ids(&db, &ids).await.unwrap();
            assert_eq!(format!("{reversed:?}"), format!("{by_id:?}"));
        }
        assert!(Run::get_runs_by_ids(&db, &[]).await.unwrap().is_empty());
        for (stream_id, env_id) in [
            (data.stream_id, Uuid::now_v7()),
            (Uuid::now_v7(), data.env_id),
        ] {
            let heads = Run::get_heads_by_stream(&db, &stream_id, &env_id, 100).await;
            assert!(heads.unwrap().is_empty());
        }

        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let plan: Vec<String> = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {HEADS_BY_STREAM_SQLITE}"
        )))
        .bind(data.stream_id)
        .bind(data.env_id)
        .bind(100)
        .fetch_all(pool)
        .await
        .unwrap()
        .iter()
        .map(|row| row.get("detail"))
        .collect();
        assert_eq!(
            plan,
            ["SEARCH run USING INDEX run_stream_start_time_idx (stream_id=?)"]
        );
    }

    #[tokio::test]
    async fn run_row_memo_inserts_a_run_once_and_resets_for_another_run() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let memo = RunRowMemo::default();
        let stream_id = Uuid::now_v7();
        let ensure = |run_id: Uuid| {
            let (db, memo) = (&db, &memo);
            async move {
                Run::ensure_run_exists_once(
                    memo,
                    db,
                    &run_id,
                    &data.env_id,
                    &stream_id,
                    Some(&data.build_id),
                    RunType::Call.as_id(),
                    None,
                    &data.user_id,
                    None,
                )
                .await
            }
        };

        let first = Uuid::now_v7();
        let (a, b, c) = tokio::join!(ensure(first), ensure(first), ensure(first));
        a.unwrap();
        b.unwrap();
        c.unwrap();

        // Deleting the row shows the memo, not the database, answers later
        // calls: the run is not inserted again.
        sqlx::query("DELETE FROM run WHERE run_id = ?")
            .bind(first)
            .execute(pool)
            .await
            .unwrap();
        ensure(first).await.unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM run WHERE run_id = ?")
            .bind(first)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);

        // Another run gets a fresh cell and its own insert.
        let second = Uuid::now_v7();
        ensure(second).await.unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM run WHERE run_id = ?")
            .bind(second)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
        let total_runs: i32 =
            sqlx::query_scalar("SELECT total_runs FROM stream WHERE stream_id = ?")
                .bind(stream_id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(total_runs, 2, "each run counted once on its stream");

        // ensure_with reports whether the caller's own insert ran, and a
        // failed insert leaves the run for the next caller to retry.
        let third = Uuid::now_v7();
        let failed: Result<bool, &str> = memo.ensure_with(third, || async { Err("down") }).await;
        assert_eq!(failed, Err("down"));
        let ran: Result<bool, &str> = memo.ensure_with(third, || async { Ok(()) }).await;
        assert_eq!(ran, Ok(true));
        let ran: Result<bool, &str> = memo.ensure_with(third, || async { Ok(()) }).await;
        assert_eq!(ran, Ok(false));
    }

    #[tokio::test]
    async fn a_run_is_named_for_its_own_call_not_for_setup_or_arguments() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        // In the order they start: a namespace's store, the call's argument,
        // the call, and a store that the call was the first to reach.
        let calls = [
            ("::hot::store/Map", Some(0)),
            ("::shop/load-order", Some(12)),
            ("::shop/refund", Some(75)),
            ("::hot::store/Map", None),
        ];
        for (index, (function_name, line)) in calls.into_iter().enumerate() {
            sqlx::query("INSERT INTO call(call_id,run_id,env_id,function_name,static_scope,runtime_path,call_depth,start_time,line,size) VALUES(?,?,?,?,'root','root',0,?,?,1)")
                .bind(Uuid::now_v7())
                .bind(data.run_id)
                .bind(data.env_id)
                .bind(function_name)
                .bind(Utc::now() + chrono::Duration::milliseconds(index as i64))
                .bind(line)
                .execute(pool)
                .await
                .unwrap();
        }
        let run = Run::get_run(&db, &data.run_id).await.unwrap();
        assert_eq!(run.event_fn.as_deref(), Some("::shop/refund"));

        // A run whose calls carry no source line is still named.
        sqlx::query("DELETE FROM call WHERE line > 0")
            .execute(pool)
            .await
            .unwrap();
        let run = Run::get_run(&db, &data.run_id).await.unwrap();
        assert_eq!(run.event_fn.as_deref(), Some("::hot::store/Map"));
    }

    #[tokio::test]
    async fn record_unstarted_run_does_not_double_count_uncounted_placeholder() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let stream_id = Uuid::now_v7();
        let event_id = Uuid::now_v7();
        crate::db::stream::Stream::create_or_get_stream(&db, stream_id, data.env_id)
            .await
            .unwrap();
        crate::db::Event::insert_event(
            &db,
            &event_id,
            &data.env_id,
            &stream_id,
            "demo:event",
            &serde_json::json!({}),
            Utc::now(),
            &data.user_id,
            None,
        )
        .await
        .unwrap();

        // Simulate open_event_run committing the run row before its post-commit
        // count_placeholder_run runs, with record_unstarted_run landing in between.
        let run_id = Uuid::now_v7();
        let inserted = Run::insert_placeholder_run(
            &db,
            &run_id,
            &data.env_id,
            &stream_id,
            Some(&data.build_id),
            RunType::Event.as_id(),
            None,
            &data.user_id,
            None,
        )
        .await
        .unwrap();
        assert_eq!(inserted, 1);

        let unstarted = UnstartedRun {
            run_id,
            env_id: data.env_id,
            stream_id,
            build_id: data.build_id,
            run_type_id: RunType::Event.as_id(),
            origin_run_id: None,
            event_id,
            by_user_id: data.user_id,
            retry_attempt: 0,
            event_handler_fn: "::demo/on-event".to_string(),
        };
        Run::record_unstarted_run(&db, &unstarted, "boom", false)
            .await
            .unwrap();
        Run::count_placeholder_run(&db, &run_id, &stream_id, inserted).await;

        let total_runs: i32 =
            sqlx::query_scalar("SELECT total_runs FROM stream WHERE stream_id = ?")
                .bind(stream_id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(total_runs, 1);
        assert_eq!(
            Run::get_run(&db, &run_id).await.unwrap().status_id,
            RunStatus::Failed.as_id()
        );

        // When record_unstarted_run creates a new row itself, it counts it once
        // and a repeated call does not count it again.
        let second = UnstartedRun {
            run_id: Uuid::now_v7(),
            ..unstarted
        };
        Run::record_unstarted_run(&db, &second, "boom", true)
            .await
            .unwrap();
        Run::record_unstarted_run(&db, &second, "still broken", false)
            .await
            .unwrap();
        let total_runs: i32 =
            sqlx::query_scalar("SELECT total_runs FROM stream WHERE stream_id = ?")
                .bind(stream_id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(total_runs, 2);
    }

    #[tokio::test]
    async fn deferred_retries_leave_the_due_batch() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE run SET status_id = 5, next_retry_at = ? WHERE run_id = ?")
            .bind(chrono::Utc::now() - chrono::Duration::minutes(1))
            .bind(data.run_id)
            .execute(pool)
            .await
            .unwrap();
        let due = Run::get_pending_retries(&db, 50).await.unwrap();
        let run = due
            .into_iter()
            .find(|run| run.run_id == data.run_id)
            .unwrap();

        let now = chrono::Utc::now();
        Run::defer_pending_retry(&db, &run.run_id, run.deferred_retry_at(now))
            .await
            .unwrap();
        let due = Run::get_pending_retries(&db, 50).await.unwrap();
        assert!(due.iter().all(|due| due.run_id != data.run_id));
        let deferred: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT next_retry_at FROM run WHERE run_id = ?")
                .bind(data.run_id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert!(deferred >= now + chrono::Duration::minutes(1));
    }

    /// The fixture run, as the handler run of a new event.
    async fn handler_run_of_new_event(
        db: &crate::db::DatabasePool,
        data: &crate::db::TestData,
    ) -> Uuid {
        let event_id = Uuid::now_v7();
        crate::db::Event::insert_event(
            db,
            &event_id,
            &data.env_id,
            &data.stream_id,
            "demo:event",
            &serde_json::json!({}),
            Utc::now(),
            &data.user_id,
            None,
        )
        .await
        .unwrap();
        let crate::db::DatabasePool::Sqlite(pool) = db else {
            unreachable!()
        };
        sqlx::query("UPDATE run SET event_id = ?, status_id = 1 WHERE run_id = ?")
            .bind(event_id)
            .bind(data.run_id)
            .execute(pool)
            .await
            .unwrap();
        event_id
    }

    #[tokio::test]
    async fn held_runs_wait_for_the_redelivery_that_reopens_them() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let event_id = handler_run_of_new_event(&db, &data).await;
        let finish = async || {
            Run::finish_if_running(&db, &data.env_id, &data.run_id, &RunStatus::Succeeded)
                .await
                .unwrap();
            Run::get_run(&db, &data.run_id).await.unwrap().status_id
        };

        assert_eq!(
            Run::hold_orphaned_runs_for_redelivery(&db, &event_id)
                .await
                .unwrap(),
            1
        );
        let earlier = Run::earlier_deliveries(&db, &event_id).await.unwrap();
        assert_eq!(earlier.get(&data.run_id), Some(&EarlierDelivery::Held));
        // A held run is no scheduled retry, and records nothing until reopened.
        let due = Run::get_pending_retries(&db, 50).await.unwrap();
        assert!(due.iter().all(|run| run.run_id != data.run_id));
        assert_eq!(finish().await, RunStatus::PendingRetry.as_id());

        Run::reopen_held_runs(&db, &[data.run_id]).await.unwrap();
        assert_eq!(finish().await, RunStatus::Succeeded.as_id());
        let earlier = Run::earlier_deliveries(&db, &event_id).await.unwrap();
        assert_eq!(earlier.get(&data.run_id), Some(&EarlierDelivery::Finished));
    }

    #[tokio::test]
    async fn held_runs_fail_when_their_redelivery_will_not_run_them() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let event_id = handler_run_of_new_event(&db, &data).await;
        let status = async || Run::get_run(&db, &data.run_id).await.unwrap().status_id;

        Run::hold_orphaned_runs_for_redelivery(&db, &event_id)
            .await
            .unwrap();
        assert_eq!(
            Run::fail_orphaned_runs_by_event_id(&db, &event_id, "dead-lettered")
                .await
                .unwrap(),
            1
        );
        assert_eq!(status().await, RunStatus::Failed.as_id());

        // A scheduled retry is not held: dropping a held handler leaves it alone.
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE run SET status_id = 5, next_retry_at = ? WHERE run_id = ?")
            .bind(Utc::now())
            .bind(data.run_id)
            .execute(pool)
            .await
            .unwrap();
        Run::fail_unrun_earlier_deliveries(&db, &[data.run_id], "dropped")
            .await
            .unwrap();
        assert_eq!(status().await, RunStatus::PendingRetry.as_id());
        sqlx::query("UPDATE run SET next_retry_at = NULL WHERE run_id = ?")
            .bind(data.run_id)
            .execute(pool)
            .await
            .unwrap();
        Run::fail_unrun_earlier_deliveries(&db, &[data.run_id], "dropped")
            .await
            .unwrap();
        assert_eq!(status().await, RunStatus::Failed.as_id());
    }

    /// A held run whose redelivery never reaches a worker is reaped like a
    /// zombie running one; a scheduled retry is not.
    #[tokio::test]
    async fn stale_run_sweep_fails_held_runs_but_not_scheduled_retries() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let event_id = handler_run_of_new_event(&db, &data).await;
        let status = async || Run::get_run(&db, &data.run_id).await.unwrap().status_id;
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let cutoff = Utc::now() + chrono::Duration::seconds(1);

        sqlx::query("UPDATE run SET status_id = 5, next_retry_at = ? WHERE run_id = ?")
            .bind(Utc::now())
            .bind(data.run_id)
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(
            Run::fail_stale_runs(&db, cutoff, "abandoned", 10)
                .await
                .unwrap(),
            0
        );
        assert_eq!(status().await, RunStatus::PendingRetry.as_id());

        sqlx::query("UPDATE run SET status_id = 1, next_retry_at = NULL WHERE run_id = ?")
            .bind(data.run_id)
            .execute(pool)
            .await
            .unwrap();
        Run::hold_orphaned_runs_for_redelivery(&db, &event_id)
            .await
            .unwrap();
        assert_eq!(
            Run::fail_stale_runs(&db, cutoff, "abandoned", 10)
                .await
                .unwrap(),
            1
        );
        assert_eq!(status().await, RunStatus::Failed.as_id());
    }

    #[test]
    fn earlier_deliveries_only_rerun_unfinished_handlers() {
        let at = Some(Utc::now());
        assert_eq!(EarlierDelivery::of(1, None), EarlierDelivery::Running);
        assert_eq!(EarlierDelivery::of(5, None), EarlierDelivery::Held);
        // A failed run with its retry scheduled as a run of its own.
        assert_eq!(EarlierDelivery::of(5, at), EarlierDelivery::Finished);
        for finished in [2, 3, 4] {
            assert_eq!(
                EarlierDelivery::of(finished, None),
                EarlierDelivery::Finished
            );
        }
    }

    #[test]
    fn deferred_retry_wait_grows_with_age_and_is_bounded() {
        let now = chrono::Utc::now();
        let wait = |age: chrono::Duration| retry_deferral(now - age, now) - now;
        assert_eq!(wait(chrono::Duration::zero()), chrono::Duration::minutes(1));
        assert_eq!(
            wait(-chrono::Duration::hours(1)),
            chrono::Duration::minutes(1)
        );
        assert_eq!(wait(chrono::Duration::hours(4)), chrono::Duration::hours(2));
        assert_eq!(wait(chrono::Duration::days(30)), chrono::Duration::days(1));
    }

    #[tokio::test]
    async fn sqlite_update_info_matches_postgres_shallow_merge_semantics() {
        let db = crate::db::test_db().await;
        let test_data = crate::db::insert_test_data(&db).await.unwrap();

        Run::update_info(
            &db,
            &test_data.run_id,
            Some(&serde_json::json!({
                "nested": {"a": 1, "b": 2},
                "preserved": true,
                "nullable": 9
            })),
        )
        .await
        .unwrap();
        Run::update_info(
            &db,
            &test_data.run_id,
            Some(&serde_json::json!({
                "nested": {"a": 3},
                "nullable": null,
                "array": [1, 2]
            })),
        )
        .await
        .unwrap();

        let run = Run::get_run(&db, &test_data.run_id).await.unwrap();
        assert_eq!(
            run.info,
            Some(serde_json::json!({
                "nested": {"a": 3},
                "preserved": true,
                "nullable": null,
                "array": [1, 2]
            }))
        );
    }

    #[tokio::test]
    async fn dashboard_run_charts_apply_project_filter_within_environment() {
        let db = crate::db::test_db().await;
        let test_data = crate::db::insert_test_data(&db).await.unwrap();

        let other_project_id = Uuid::now_v7();
        crate::db::Project::insert_project(
            &db,
            &other_project_id,
            &test_data.env_id,
            "other-project",
            &test_data.user_id,
        )
        .await
        .unwrap();
        let other_build_id = Uuid::now_v7();
        crate::db::Build::insert_build(
            &db,
            &other_build_id,
            &other_project_id,
            "other-build",
            0,
            crate::db::Build::BUILD_TYPE_LIVE,
            &test_data.user_id,
        )
        .await
        .unwrap();
        Run::insert_run(
            &db,
            &Uuid::now_v7(),
            &test_data.env_id,
            &Uuid::now_v7(),
            Some(&other_build_id),
            RunType::Run.as_id(),
            None,
            &test_data.user_id,
            None,
            None,
        )
        .await
        .unwrap();

        let type_data = Run::get_run_type_chart_data_with_cross_filters(
            &db,
            &test_data.env_id,
            Some(&test_data.project_id),
            None,
            "day",
            &["run"],
            &["running"],
        )
        .await
        .unwrap();
        let status_data = Run::get_run_status_chart_data_with_cross_filters(
            &db,
            &test_data.env_id,
            Some(&test_data.project_id),
            None,
            "day",
            &["running"],
            &["run"],
        )
        .await
        .unwrap();

        assert_eq!(
            type_data
                .values()
                .filter_map(|bucket| bucket.get("run"))
                .sum::<i64>(),
            1
        );
        assert_eq!(
            status_data
                .values()
                .filter_map(|bucket| bucket.get("running"))
                .sum::<i64>(),
            1
        );
    }

    #[test]
    fn name_filters_compare_the_runs_own_ids() {
        assert_eq!(status_filter(&["failed"]), "r.status_id IN (3)");
        assert_eq!(
            status_filter(&["bogus", "failed", "cancelled"]),
            "r.status_id IN (3, 4)"
        );
        assert_eq!(
            run_type_filter(&["event", "repl"]),
            "r.run_type_id IN (2, 6)"
        );
        for unknown in [&["bogus"][..], &["Failed"], &[""], &[]] {
            assert_eq!(status_filter(unknown), "1 = 0");
            assert_eq!(run_type_filter(unknown), "1 = 0");
        }
    }

    #[tokio::test]
    async fn run_filters_by_name_keep_the_matching_runs() {
        let db = crate::db::test_db().await;
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            panic!("the test database is SQLite");
        };
        let data = crate::db::insert_test_data(&db).await.unwrap();
        // The filters use the IDs in the code, so they must be the database's.
        let stored: Vec<(i16, String)> = sqlx::query_as("SELECT status_id, status FROM run_status")
            .fetch_all(pool)
            .await
            .unwrap();
        assert_eq!(stored.len(), 5);
        for (id, name) in stored {
            assert_eq!(name.parse::<RunStatus>().unwrap().as_id(), id);
        }
        let stored: Vec<(i16, String)> =
            sqlx::query_as("SELECT run_type_id, run_type FROM run_type")
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(stored.len(), 7);
        for (id, name) in stored {
            assert_eq!(name.parse::<RunType>().unwrap().as_id(), id);
        }

        sqlx::query("DELETE FROM run").execute(pool).await.unwrap();
        for (run_type, status) in [
            (RunType::Event, RunStatus::Failed),
            (RunType::Event, RunStatus::Succeeded),
            (RunType::Schedule, RunStatus::Failed),
            (RunType::Repl, RunStatus::PendingRetry),
            (RunType::Task, RunStatus::Failed),
        ] {
            let id = Uuid::now_v7();
            Run::insert_run(
                &db,
                &id,
                &data.env_id,
                &data.stream_id,
                Some(&data.build_id),
                run_type.as_id(),
                None,
                &data.user_id,
                None,
                None,
            )
            .await
            .unwrap();
            sqlx::query("UPDATE run SET status_id = ? WHERE run_id = ?")
                .bind(status.as_id())
                .bind(id)
                .execute(pool)
                .await
                .unwrap();
        }

        // Each case: the statuses, the types, and the runs they keep. Listings
        // leave out task runs.
        type Names = Option<&'static [&'static str]>;
        let cases: [(Names, Names, usize); 10] = [
            (None, None, 4),
            (Some(&[]), Some(&[]), 4),
            (Some(&["failed"]), None, 2),
            (Some(&["failed", "pending_retry"]), None, 3),
            (Some(&["cancelled"]), None, 0),
            (None, Some(&["event"]), 2),
            (None, Some(&["task"]), 0),
            (Some(&["failed"]), Some(&["event", "repl"]), 1),
            (Some(&["bogus"]), None, 0),
            (Some(&["bogus", "failed"]), Some(&["bogus", "schedule"]), 1),
        ];
        for (statuses, types, kept) in cases {
            for search in [None, Some("e")] {
                let scope = RunScope::default();
                let runs = Run::get_filtered_runs_by_env(
                    &db,
                    &data.env_id,
                    statuses,
                    types,
                    None,
                    scope,
                    search,
                    None,
                    None,
                )
                .await
                .unwrap();
                let count = Run::get_filtered_count_by_env(
                    &db,
                    &data.env_id,
                    statuses,
                    types,
                    None,
                    scope,
                    search,
                )
                .await
                .unwrap();
                let case = format!("{statuses:?} {types:?} {search:?}");
                assert_eq!(runs.len(), kept, "{case}");
                assert_eq!(count, kept as i64, "{case}");
            }
        }

        let by_type = Run::get_run_type_chart_data_with_cross_filters(
            &db,
            &data.env_id,
            None,
            None,
            "month",
            &["event", "schedule", "bogus"],
            &["failed"],
        )
        .await
        .unwrap();
        let sum = |data: &AHashMap<String, AHashMap<String, i64>>, name: &str| {
            data.values().filter_map(|b| b.get(name)).sum::<i64>()
        };
        assert_eq!((sum(&by_type, "event"), sum(&by_type, "schedule")), (1, 1));
        let by_status = Run::get_run_status_chart_data_with_cross_filters(
            &db,
            &data.env_id,
            None,
            None,
            "month",
            &["failed", "succeeded"],
            &["event"],
        )
        .await
        .unwrap();
        assert_eq!(
            (sum(&by_status, "failed"), sum(&by_status, "succeeded")),
            (1, 1)
        );
        let since = Utc::now() - chrono::Duration::hours(1);
        let failed_events = Run::get_count_by_type_time_env_and_statuses(
            &db,
            &RunType::Event,
            &data.env_id,
            since,
            &["failed", "bogus"],
        );
        assert_eq!(failed_events.await.unwrap(), 1);
    }
}
