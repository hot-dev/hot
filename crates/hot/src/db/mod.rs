use crate::val::Val;
use sqlx::{Executor, Pool, Sqlite, postgres::PgPoolOptions};
use std::path::PathBuf;
use thiserror::Error;
use tracing::debug;
use url::Url;
use uuid::Uuid;

/// Decode fleet reads one row at a time. A malformed legacy JSON column must
/// not stop reconciliation or scheduling for every other tenant.
pub(crate) async fn collect_decodable<T>(
    mut rows: impl futures::Stream<Item = Result<T, sqlx::Error>> + Unpin,
) -> Result<Vec<T>, sqlx::Error> {
    use futures::StreamExt;
    let mut decoded = Vec::new();
    let mut count = 0;
    while let Some(row) = rows.next().await {
        count += 1;
        match row {
            Ok(row) => decoded.push(row),
            Err(error @ (sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_))) => {
                tracing::error!(row_index = count, %error, "Skipping undecodable row in fleet read");
            }
            Err(error) => return Err(error),
        }
    }
    Ok(decoded)
}

/// Whether `error` is the database failing to answer, which says nothing
/// about the statement or the rows it was for: the connection or the pool
/// failed, the statement timed out, or the transaction was turned away for
/// concurrency. The same statement can succeed later. One that cannot
/// succeed as written (a row that does not decode, a missing column, a type
/// mismatch, a constraint) is not such an error.
pub fn is_unavailable_error(error: &sqlx::Error) -> bool {
    // Decided by what is known to be the statement's or the row's own
    // failure, and everything else counts as the database not answering. The
    // callers fail queued work on an error that is not this one, so an error
    // class nobody listed (the server out of memory or disk, a rejected login
    // after a password rotation, a schema a migration has not reached yet)
    // must wait rather than fail the work.
    match error {
        sqlx::Error::RowNotFound
        | sqlx::Error::ColumnNotFound(_)
        | sqlx::Error::ColumnIndexOutOfBounds { .. }
        | sqlx::Error::ColumnDecode { .. }
        | sqlx::Error::Decode(_)
        | sqlx::Error::Encode(_)
        | sqlx::Error::TypeNotFound { .. } => false,
        // SQLSTATE classes 22 (data exception) and 23 (integrity constraint
        // violation) are about the values, on either backend's own codes too.
        sqlx::Error::Database(database) => {
            !(database.is_unique_violation()
                || database.is_foreign_key_violation()
                || database.is_check_violation()
                || database
                    .code()
                    .is_some_and(|code| code.starts_with("22") || code.starts_with("23")))
        }
        _ => true,
    }
}

/// Macro to log database errors consistently
#[macro_export]
macro_rules! log_db_error {
    ($operation:expr, $error:expr) => {
        tracing::error!("Database operation '{}' failed: {:?}", $operation, $error);
        match &$error {
            sqlx::Error::RowNotFound => {
                tracing::warn!("No rows found for operation: {}", $operation);
            }
            sqlx::Error::Database(db_err) => {
                tracing::error!(
                    "Database-specific error in '{}': code={:?}, message={}",
                    $operation,
                    db_err.code(),
                    db_err.message()
                );
            }
            sqlx::Error::ColumnNotFound(col) => {
                tracing::error!("Column '{}' not found in operation: {}", col, $operation);
            }
            sqlx::Error::TypeNotFound { type_name } => {
                tracing::error!(
                    "Type '{}' not found in operation: {}",
                    type_name,
                    $operation
                );
            }
            sqlx::Error::Configuration(msg) => {
                tracing::error!("Configuration error in '{}': {}", $operation, msg);
            }
            sqlx::Error::Tls(msg) => {
                tracing::error!("TLS error in '{}': {}", $operation, msg);
            }
            sqlx::Error::Protocol(msg) => {
                tracing::error!("Protocol error in '{}': {}", $operation, msg);
            }
            sqlx::Error::Io(io_err) => {
                tracing::error!("IO error in '{}': {}", $operation, io_err);
            }
            sqlx::Error::WorkerCrashed => {
                tracing::error!("Database worker crashed during operation: {}", $operation);
            }
            _ => {
                tracing::error!("Unknown database error in '{}': {:?}", $operation, $error);
            }
        }
    };
    ($operation:expr, $error:expr, $context:expr) => {
        tracing::error!(
            "Database operation '{}' failed with context '{}': {:?}",
            $operation,
            $context,
            $error
        );
        match &$error {
            sqlx::Error::RowNotFound => {
                tracing::warn!(
                    "No rows found for operation '{}' with context: {}",
                    $operation,
                    $context
                );
            }
            sqlx::Error::Database(db_err) => {
                tracing::error!(
                    "Database-specific error in '{}' ({}): code={:?}, message={}",
                    $operation,
                    $context,
                    db_err.code(),
                    db_err.message()
                );
            }
            sqlx::Error::ColumnNotFound(col) => {
                tracing::error!(
                    "Column '{}' not found in operation '{}' ({})",
                    col,
                    $operation,
                    $context
                );
            }
            sqlx::Error::TypeNotFound { type_name } => {
                tracing::error!(
                    "Type '{}' not found in operation '{}' ({})",
                    type_name,
                    $operation,
                    $context
                );
            }
            _ => {
                tracing::error!(
                    "Database error in '{}' ({}): {:?}",
                    $operation,
                    $context,
                    $error
                );
            }
        }
    };
}

// Re-export the macro for use in other modules
pub use log_db_error;

// Module declarations for entity files
/// Run the same statement on either database. SQLite takes `$1` as well.
/// `execute` gives the number of rows it changed.
macro_rules! on_pool {
    ($db:expr, |$pool:ident| $query:expr => rows) => {
        match $db {
            DatabasePool::Postgres($pool) => $query.await.map(|result| result.rows_affected()),
            DatabasePool::Sqlite($pool) => $query.await.map(|result| result.rows_affected()),
        }
    };
    ($db:expr, |$pool:ident| $query:expr) => {
        match $db {
            DatabasePool::Postgres($pool) => $query.await,
            DatabasePool::Sqlite($pool) => $query.await,
        }
    };
}

pub mod access;
pub mod agent;
pub mod alert;
pub mod api_key;
pub mod blob;
pub mod build;
pub mod call;
pub mod cancel_request;
pub mod context;
pub mod domain;
pub mod email_queue;
pub mod email_verification;
pub(crate) mod entity_cache;
pub mod env;
pub mod event;
pub mod event_handler;
pub mod features;
pub mod file;
pub mod file_upload;
pub mod hierarchy;
pub mod invite;
pub mod mcp_task;
pub mod mcp_tool;
pub mod oauth;
pub mod org;
pub mod org_api_key;
pub mod org_note;
pub mod port;
pub mod project;
pub mod rls;
pub mod run;
pub mod schedule;
pub mod schedule_log;
pub mod scheduler_state;
pub mod scope;
pub mod scoped_postgres;
pub(crate) mod search;
pub mod service_key;
pub mod session;
pub mod sqlite;
pub mod sqlite_template;
pub mod stream;
pub mod subscription;
pub mod task;
pub mod team;
pub mod usage;
pub mod user;
pub mod webhook;
pub mod workflow;

// Re-export structs and errors for convenience
pub use access::{Access, AccessError};
pub use agent::{
    Agent, AgentError, AgentHealthSummary, AgentNonAgentCounts, AgentRunStats, AgentStats,
    AgentWithProject,
};
pub use build::{Build, BuildError};
pub use call::{CALL_BLOB_REF_KINDS, Call, CallHeader, CallPurge, CallPurgeScope};
pub use cancel_request::CancelRequest;
pub use context::{Context, ContextError};
pub use domain::{Domain, DomainError};
pub use email_verification::{EmailVerification, EmailVerificationError, VerificationStatus};
pub use env::{Env, EnvError};
pub use event::{Event, EventError};
pub use event_handler::{EventHandler, EventHandlerError, EventHandlerWithProject};
pub use features::Features;
pub use hierarchy::{HierarchyNode, HierarchyResponse, build_hierarchy};
pub use invite::{Invite, InviteError, InviteStatus};
pub use mcp_task::McpTask;
pub use mcp_tool::{McpServiceSummary, McpTool, McpToolError, McpToolWithProject};
pub use org::{Org, OrgError, OrgUser};
pub use org_note::{OrgNote, OrgNoteError};
pub use project::{Project, ProjectError};
pub use run::{Run, RunError, RunStatus, RunStatusParseError};
pub use schedule::{
    AT_SCHEDULE_PREFIX, DueSchedule, RECURRING_SCHEDULE_FORMS, RecurringSchedule, Schedule,
    ScheduleError, ScheduleIntervalValidation, SchedulePolicy, ScheduleType, ScheduleWithProject,
    normalize_recurring_schedule_expression, parse_cron, parse_schedule_expression,
    parse_schedule_expression_at, validate_recurring_schedule_interval,
};
pub use schedule_log::{ScheduleLog, ScheduleLogError, ScheduledRunOutcome};
pub use scheduler_state::{SchedulerState, SchedulerStateError};
pub use scope::{
    BootstrapOperation, DatabaseScope, MaintenanceOperation, current_database_scope,
    with_database_scope,
};
pub use scoped_postgres::{ScopedPgPool, ScopedPgTransaction};
pub use service_key::{ServiceKey, ServiceKeyError};
pub use session::{Session, SessionError};
pub use stream::{Stream, StreamError, StreamSummary};
pub use subscription::{
    BillingPeriod, OrgPlan, OrgPlanStatus, OrgUsage, OrgUsageStats, Plan, PlanError,
};
pub use task::{InfraRetryFinalizeOutcome, Task, TaskError, TaskStatus};
pub use team::{Team, TeamError, TeamUser, TeamUserWithRole};
pub use user::{User, UserAuth, UserError};
pub use webhook::{Webhook, WebhookError, WebhookServiceSummary, WebhookWithProject};
pub use workflow::{Workflow, WorkflowError, WorkflowWithProject};

pub const DEFAULT_DB_URI: &str = "sqlite:./.hot/db/hot.sqlite.db";
pub const DEFAULT_DB_SCHEMA: &str = "hot";

#[derive(Error, Debug)]
pub enum DatabaseError {
    #[error("Database connection error: {0}")]
    Connection(#[from] sqlx::Error),
    #[error("Database URL parsing error: {0}")]
    UrlParse(#[from] url::ParseError),
    #[error("Migration error: {0}")]
    Migration(String),
    #[error("Database not initialized: {0}")]
    NotInitialized(String),
    #[error("Unsupported database type: {0}")]
    UnsupportedType(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("API key error: {0}")]
    ApiKey(#[from] api_key::ApiKeyError),
    #[error("Build error: {0}")]
    Build(#[from] BuildError),
    #[error("Environment error: {0}")]
    Env(#[from] EnvError),
    #[error("Event error: {0}")]
    Event(#[from] EventError),
    #[error("Event handler error: {0}")]
    EventHandler(#[from] event_handler::EventHandlerError),
    #[error("MCP tool error: {0}")]
    McpTool(#[from] mcp_tool::McpToolError),
    #[error("Webhook error: {0}")]
    Webhook(#[from] webhook::WebhookError),
    #[error("Invite error: {0}")]
    Invite(#[from] InviteError),
    #[error("Schedule error: {0}")]
    Schedule(#[from] ScheduleError),
    #[error("Schedule log error: {0}")]
    ScheduleLog(#[from] ScheduleLogError),
    #[error("Scheduler state error: {0}")]
    SchedulerState(#[from] SchedulerStateError),
    #[error("Organization error: {0}")]
    Org(#[from] OrgError),
    #[error("Project error: {0}")]
    Project(#[from] ProjectError),
    #[error("User error: {0}")]
    User(#[from] UserError),
    #[error("Subscription error: {0}")]
    Subscription(#[from] PlanError),
    #[error("Run error: {0}")]
    Run(#[from] run::RunError),
    #[error("Blob error: {0}")]
    Blob(#[from] blob::BlobDbError),
}

#[derive(Debug, Clone)]
pub enum DatabaseType {
    Sqlite,
    Postgres,
}

#[derive(Clone)]
pub enum DatabasePool {
    Sqlite(Pool<Sqlite>),
    Postgres(ScopedPgPool),
}

impl DatabasePool {
    /// Bind trusted scope to a cloned handle for work crossing task boundaries.
    /// SQLite repositories retain explicit application scope predicates.
    pub fn with_scope(&self, scope: DatabaseScope) -> Self {
        match self {
            Self::Postgres(pool) => Self::Postgres(pool.with_scope(scope)),
            Self::Sqlite(pool) => Self::Sqlite(pool.clone()),
        }
    }
}

/// A held cross-process coordination lock returned by [`try_acquire_advisory_lock`].
///
/// On Postgres this owns the session connection that holds a `pg_advisory_lock`;
/// the lock is released when [`AdvisoryLock::release`] is called (or when the
/// connection is dropped / the session ends). On SQLite there is no fleet to
/// coordinate, so the lock is a no-op marker that simply lets the caller proceed.
pub struct AdvisoryLock {
    inner: AdvisoryLockInner,
}

// Keep the raw session private: callers receive only the lifetime/release
// guard, never an alternate executor around ScopedPgPool.
enum AdvisoryLockInner {
    Postgres {
        conn: Option<sqlx::PgConnection>,
        lock_id: i64,
    },
    /// SQLite (local, single process): no coordination needed, caller proceeds.
    NotRequired,
}

impl AdvisoryLock {
    /// Explicitly release the lock. Prefer calling this as soon as the guarded
    /// critical section completes so the pooled connection is returned promptly
    /// rather than held for the lifetime of the process.
    pub async fn release(mut self) {
        let AdvisoryLockInner::Postgres { conn, lock_id } = &mut self.inner else {
            return;
        };
        let Some(mut conn) = conn.take() else {
            return;
        };

        if let Err(e) = sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(*lock_id)
            .execute(&mut conn)
            .await
        {
            tracing::warn!(lock_id = *lock_id, "failed to release advisory lock: {e}");
        }
        let _ = sqlx::Connection::close(conn).await;
    }

    /// Whether this guard's session still holds the lock. A session advisory
    /// lock disappears silently when its backend ends (failover, termination,
    /// an idle timeout), so long-lived holders must check before relying on it.
    /// An error means the session is gone.
    pub async fn ensure_held(&mut self) -> Result<bool, sqlx::Error> {
        let AdvisoryLockInner::Postgres { conn, lock_id } = &mut self.inner else {
            return Ok(true);
        };
        let Some(conn) = conn.as_mut() else {
            return Ok(false);
        };
        // A bigint key is stored as classid (high 32 bits) and objid (low 32 bits).
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND granted \
             AND pid = pg_backend_pid() AND objsubid = 1 \
             AND classid = (($1 >> 32) & 4294967295)::oid AND objid = ($1 & 4294967295)::oid)",
        )
        .bind(*lock_id)
        .fetch_one(conn)
        .await
    }
}

/// Try to acquire a session-scoped Postgres advisory lock without blocking.
///
/// Returns:
/// - `Ok(Some(lock))` when this process now holds the lock (or no coordination
///   is needed on SQLite). The caller owns the guarded critical section and
///   should call [`AdvisoryLock::release`] when done.
/// - `Ok(None)` when another holder currently owns the lock; the caller should
///   skip the guarded work.
///
/// Use this to elect a single owner for fleet-wide actions (e.g. database
/// mutations that would otherwise be performed redundantly by every worker).
pub async fn try_acquire_advisory_lock(
    db: &DatabasePool,
    lock_id: i64,
) -> Result<Option<AdvisoryLock>, sqlx::Error> {
    match db {
        DatabasePool::Postgres(pool) => {
            let mut conn = pool.acquire_advisory_connection().await?;
            let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
                .bind(lock_id)
                .fetch_one(&mut conn)
                .await?;
            if acquired {
                Ok(Some(AdvisoryLock {
                    inner: AdvisoryLockInner::Postgres {
                        conn: Some(conn),
                        lock_id,
                    },
                }))
            } else {
                Ok(None)
            }
        }
        DatabasePool::Sqlite(_) => Ok(Some(AdvisoryLock {
            inner: AdvisoryLockInner::NotRequired,
        })),
    }
}

impl DatabaseType {
    pub fn from_uri(uri: &str) -> Result<Self, DatabaseError> {
        if uri.starts_with("sqlite:") {
            Ok(DatabaseType::Sqlite)
        } else if uri.starts_with("postgres:") || uri.starts_with("postgresql:") {
            Ok(DatabaseType::Postgres)
        } else {
            // Only the scheme: the rest of a URI can hold its password.
            let scheme: String = uri
                .split(':')
                .next()
                .unwrap_or_default()
                .chars()
                .take(32)
                .flat_map(char::escape_debug)
                .collect();
            Err(DatabaseError::UnsupportedType(format!(
                "Unsupported database URI scheme \"{scheme}\": use sqlite:, postgres: or postgresql:"
            )))
        }
    }

    pub fn migration_dir(&self) -> Result<PathBuf, DatabaseError> {
        let db_type_str = match self {
            DatabaseType::Sqlite => "sqlite",
            DatabaseType::Postgres => "postgres",
        };

        crate::resources::get_migration_path(db_type_str).map_err(|e| {
            DatabaseError::Migration(format!("Failed to locate migration directory: {}", e))
        })
    }
}

/// The default database URI: the project's `.hot/db/hot.sqlite.db`, or
/// `$HOT_HOME/db/hot.sqlite.db` when `HOT_HOME` is set.
pub fn default_db_uri() -> String {
    let db_path = crate::lang::cache::paths::get_db_dir().join("hot.sqlite.db");
    format!("sqlite:{}", db_path.to_string_lossy())
}

/// Create a resolved database configuration from the full config using dotted paths
pub fn get_resolved_conf(conf: Val) -> Val {
    // Database is always project-local (.hot/db/), never system-level.
    // This ensures project state is isolated and never accidentally shared.
    let default_db_uri = default_db_uri();

    // Create db defaults
    let db_defaults = crate::val!({
        "uri": default_db_uri,
        "schema": DEFAULT_DB_SCHEMA,
        "statement-timeout-ms": 30_000i64,
        "lock-timeout-ms": 5_000i64,
        "min-connections": i64::from(crate::runtime_budget::DEFAULT_POSTGRES_MIN_CONNECTIONS),
        "max-connections": "auto",
        "reserved-connections": crate::runtime_budget::DEFAULT_POSTGRES_RESERVED_CONNECTIONS as i64,
    });

    // Extract db-specific configuration from the full config
    let db_section = conf.get("db").unwrap_or(crate::val::Val::map_empty());

    // Merge defaults with db-specific config (config overrides defaults)
    db_defaults.merge(&db_section)
}

/// Local dev call data retention in days (default 7). Set to -1 to disable cleanup.
/// Reads from `db.local.retention.call.days` in the full (pre-resolved) config,
/// overridable via `HOT_DB_LOCAL_RETENTION_CALL_DAYS`.
pub fn get_local_call_retention_days(conf: &Val) -> i32 {
    conf.get_int_or_default("db.local.retention.call.days", 7) as i32
}

/// Call data retention in days for organizations without a plan, as on a
/// self-hosted installation. Reads `db.retention.call.days`, overridable via
/// `HOT_DB_RETENTION_CALL_DAYS`. The default keeps calls forever (-1), and so
/// does anything [`call_retention_setting`] refuses: zero would delete every
/// call, and a misread setting must not delete anything.
pub fn get_call_retention_days(conf: &Val) -> i32 {
    call_retention_setting(conf).unwrap_or(-1)
}

/// [`get_call_retention_days`], or what is wrong with the setting, for the
/// worker to log: refusing it turns retention off, which no one would
/// otherwise see until the data disk fills.
pub fn call_retention_setting(conf: &Val) -> Result<i32, String> {
    let refuse = |value: &dyn std::fmt::Display| {
        format!(
            "db.retention.call.days must be a whole number of days from 1 to 36500, or -1 to \
             keep calls forever; keeping calls forever instead of using {value}"
        )
    };
    let days: i64 = match conf.get("db.retention.call.days") {
        None | Some(Val::Null) => return Ok(-1),
        Some(Val::Int(days)) => days,
        Some(Val::Str(text)) if text.trim().is_empty() => return Ok(-1),
        Some(Val::Str(text)) => text.trim().parse().map_err(|_| refuse(&text))?,
        Some(other) => return Err(refuse(&other)),
    };
    match days {
        -1 => Ok(-1),
        1..=36500 => Ok(days as i32),
        _ => Err(refuse(&days)),
    }
}

/// Get database URI from configuration
pub fn get_db_uri_from_conf(conf: &Val) -> String {
    // First try to get from the full config path (db.uri)
    if let Some(crate::val::Val::Str(uri_str)) = conf.get("db.uri") {
        return (*uri_str).to_string();
    }

    // If that doesn't exist, try the resolved config path (uri)
    if let Some(crate::val::Val::Str(uri_str)) = conf.get("uri") {
        return (*uri_str).to_string();
    }

    // Default to SQLite if no URI is configured
    DEFAULT_DB_URI.to_string()
}

/// Production PostgreSQL is role-validated by default. Disabling this is only
/// for explicit privileged fixtures/isolated development; scoped queries and
/// database policies still apply. SQLite does not use PostgreSQL role checks.
pub fn rls_enforcement_required(conf: &Val) -> bool {
    conf.get_bool_or_default(
        "db.rls.enforce",
        conf.get_bool_or_default("rls.enforce", true),
    )
}

/// Redact password from database URI for safe display. A URI that doesn't
/// parse as one with a host, such as a mistyped `postgres:user:pass@host`,
/// still loses everything before its last `@`, where credentials go.
pub fn redact_password(uri: &str) -> String {
    match Url::parse(uri) {
        Ok(mut url) if !url.cannot_be_a_base() => {
            if url.password().is_some() {
                let _ = url.set_password(Some("***"));
            }
            url.to_string()
        }
        _ => match uri.rfind('@') {
            Some(at) => {
                let start = uri.find("://").map(|i| i + 3).unwrap_or(0).min(at);
                format!("{}***{}", &uri[..start], &uri[at..])
            }
            None => uri.to_string(),
        },
    }
}

/// Fail fast on pool acquisition instead of stalling callers indefinitely.
const POSTGRES_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Reap burst connections after 60s idle while `min_connections` keeps a warm
/// baseline open for immediate reuse.
const POSTGRES_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// Periodically recycle connections (30 minutes) so PostgreSQL backends release
/// session-local memory and prepared-statement caches.
const POSTGRES_MAX_LIFETIME: std::time::Duration = std::time::Duration::from_secs(1800);
/// Ping pooled connections idle for at least this long before returning them
/// to a caller.
///
/// sqlx's idle reaper runs on a period of `min(idle_timeout, max_lifetime)`
/// (60s), so a connection returned just after a reaper tick can remain in the
/// idle queue for nearly `2 * idle_timeout` (~120s) before reaping. In
/// distributed deployments (Cloud SQL Auth Proxy, RDS Proxy, PgBouncer, NAT
/// gateways, L4 load balancers, or primary failovers), intermediaries can
/// silently half-close idle TCP sockets within that window.
///
/// Pairing `test_before_acquire(false)` with this conditional `before_acquire`
/// ping preserves both latency and distributed reliability:
/// - Hot/warm connections (`idle_for < 30s`) incur zero extra network RTT.
/// - Longer-idle connections (`idle_for >= 30s`) run PostgreSQL's lightweight
///   protocol `Sync` ping (`Connection::ping`) inside `Pool::acquire`, so dead
///   sockets are hard-closed and transparently replaced before
///   `ScopedPgPool::begin` sends `BEGIN; SELECT hot.apply_scope(...)`.
const POSTGRES_IDLE_PING_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(30);

/// Validate a PostgreSQL schema identifier before interpolating it into session
/// initialization SQL.
///
/// Accepts lowercase ASCII SQL identifiers (`[a-z_][a-z0-9_]*`, up to
/// PostgreSQL's 63-byte `NAMEDATALEN - 1` limit), rejecting uppercase
/// characters (which PostgreSQL folds to lowercase when creating unquoted
/// schemas while `SET search_path = "Mixed"` preserves case and silently falls
/// back to `public`), quotes, semicolons, whitespace, `$` (which has special
/// `$user` meaning in `search_path`), NUL bytes, and other characters that
/// could break quoting or inject SQL.
fn validate_postgres_schema_name(schema: &str) -> Result<&str, DatabaseError> {
    if schema.is_empty() || schema.len() > 63 {
        return Err(DatabaseError::Connection(sqlx::Error::Configuration(
            format!(
                "Invalid PostgreSQL schema name {:?}: must be 1..=63 lowercase ASCII identifier characters",
                schema
            )
            .into(),
        )));
    }
    let mut chars = schema.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_');
    let rest_ok = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !(first_ok && rest_ok) {
        return Err(DatabaseError::Connection(sqlx::Error::Configuration(
            format!(
                "Invalid PostgreSQL schema name {:?}: must match [a-z_][a-z0-9_]* (lowercase ASCII identifier)",
                schema
            )
            .into(),
        )));
    }
    Ok(schema)
}

/// Build the single multi-statement PostgreSQL `after_connect` session init SQL.
///
/// Executed via `sqlx::raw_sql` (PostgreSQL Simple Query protocol, no prepared
/// statements), combining `search_path`, `statement_timeout`, `lock_timeout`,
/// and optional `jit = off` into a single network round trip per new connection.
fn build_postgres_after_connect_sql(
    schema: &str,
    statement_timeout_ms: i64,
    lock_timeout_ms: i64,
    jit: bool,
) -> Result<String, DatabaseError> {
    let schema = validate_postgres_schema_name(schema)?;
    // Defense-in-depth double-quoted identifier escaping even after strict
    // identifier validation above. Double-quoting preserves exact schema casing.
    let quoted_schema = format!("\"{}\"", schema.replace('"', "\"\""));
    let statement_timeout_ms = statement_timeout_ms.clamp(0, i64::from(i32::MAX));
    let lock_timeout_ms = lock_timeout_ms.clamp(0, i64::from(i32::MAX));

    let mut sql = format!(
        "SET search_path = {quoted_schema}, \"public\"; \
         SET statement_timeout = {statement_timeout_ms}; \
         SET lock_timeout = {lock_timeout_ms}"
    );
    // Hot's statements are short lookups. Under RLS their cost estimates can
    // still cross PostgreSQL's JIT thresholds, and compiling then dwarfs
    // running them.
    if !jit {
        sql.push_str("; SET jit = off");
    }
    Ok(sql)
}

/// Create a database connection pool
/// PostgreSQL under `sslmode=verify-ca`, as on managed Cloud SQL, builds its
/// TLS settings from rustls's process default, which panics while none is
/// installed. The `hot` binary installs one at start; this covers any other
/// caller that connects first.
fn ensure_tls_provider() {
    crate::redis::init_crypto_provider();
}

pub async fn create_db_pool(conf: &Val) -> Result<DatabasePool, DatabaseError> {
    ensure_tls_provider();
    let uri = get_db_uri_from_conf(conf);
    let db_type = DatabaseType::from_uri(&uri)?;

    tracing::debug!("Creating database pool for: {}", redact_password(&uri));
    tracing::debug!("Database type: {:?}", db_type);

    match db_type {
        DatabaseType::Sqlite => {
            // Check if the SQLite directory exists - don't auto-create it.
            // Directory creation should only happen during `hot init`.
            // This prevents polluting random directories when users run scripts
            // outside of a project context.
            //
            // Skip check for:
            // - In-memory databases (:memory:)
            // - Empty parent paths (just a filename in current dir)
            let path_part = uri.strip_prefix("sqlite:").unwrap_or(&uri);
            let is_memory_db = path_part == ":memory:" || path_part.contains(":memory:");
            if !is_memory_db
                && let Some(parent) = PathBuf::from(path_part).parent()
                // Only check if parent is non-empty (has a directory component)
                && !parent.as_os_str().is_empty()
                && !parent.exists()
            {
                return Err(DatabaseError::NotInitialized(format!(
                    "Database directory does not exist: {}. Run 'hot init' to initialize a project.",
                    parent.display()
                )));
            }

            // Add connection options to enable database creation
            let uri_with_options = format!("{}?mode=rwc", uri);
            tracing::debug!(
                "Connecting to SQLite with URI: {}",
                redact_password(&uri_with_options)
            );

            use sqlx::sqlite::SqlitePoolOptions;
            let max_connections = crate::runtime_budget::derive_sqlite_pool_connections(conf);
            let sqlite_pragmas = sqlite::SqlitePragmaConfig::from_conf(conf);
            tracing::debug!(
                "SQLite pool max_connections={} (read concurrency + write headroom)",
                max_connections
            );
            let db = SqlitePoolOptions::new()
                .max_connections(max_connections)
                .acquire_timeout(std::time::Duration::from_secs(30))
                .after_connect({
                    let sqlite_pragmas = sqlite_pragmas.clone();
                    move |conn, _meta| {
                        let sqlite_pragmas = sqlite_pragmas.clone();
                        Box::pin(async move {
                            sqlite_pragmas.apply(conn).await?;
                            Ok(())
                        })
                    }
                })
                .connect(&uri_with_options)
                .await
                .map_err(|e| {
                    tracing::error!("Failed to connect to SQLite database: {:?}", e);
                    DatabaseError::Connection(e)
                })?;
            tracing::debug!("Successfully connected to SQLite database");
            Ok(DatabasePool::Sqlite(db))
        }
        DatabaseType::Postgres => {
            tracing::debug!("Connecting to Postgres with URI: {}", redact_password(&uri));

            // Get schema configuration - try multiple paths for compatibility
            let schema = {
                let db_schema = conf.get_str_or_default("db.schema", "");
                if !db_schema.is_empty() {
                    db_schema
                } else {
                    conf.get_str_or_default("schema", DEFAULT_DB_SCHEMA)
                }
            };
            tracing::debug!("Using Postgres schema: {}", schema);
            if rls_enforcement_required(conf) && schema != DEFAULT_DB_SCHEMA {
                return Err(DatabaseError::Migration(
                    "The public PostgreSQL migration chain currently requires schema 'hot'; custom-schema RLS installations are not supported".into()
                ));
            }
            let validation_schema = schema.clone();

            let statement_timeout_ms = conf
                .get_int_or_default(
                    "db.statement-timeout-ms",
                    conf.get_int_or_default("statement-timeout-ms", 30_000),
                )
                .clamp(0, i64::from(i32::MAX));
            let lock_timeout_ms = conf
                .get_int_or_default(
                    "db.lock-timeout-ms",
                    conf.get_int_or_default("lock-timeout-ms", 5_000),
                )
                .clamp(0, i64::from(i32::MAX));

            let jit = conf.get_bool_or_default("db.jit", conf.get_bool_or_default("jit", false));
            let after_connect_sql: std::sync::Arc<str> = build_postgres_after_connect_sql(
                &schema,
                statement_timeout_ms,
                lock_timeout_ms,
                jit,
            )?
            .into();
            let max_connections = crate::runtime_budget::derive_postgres_pool_connections(conf);
            let min_connections =
                crate::runtime_budget::derive_postgres_pool_min_connections(conf, max_connections);
            tracing::debug!(
                "Postgres pool min_connections={}, max_connections={}",
                min_connections,
                max_connections
            );

            let db = PgPoolOptions::new()
                .max_connections(max_connections)
                .min_connections(min_connections)
                .test_before_acquire(false)
                .before_acquire(|connection, metadata| {
                    Box::pin(async move {
                        if metadata.idle_for >= POSTGRES_IDLE_PING_THRESHOLD {
                            sqlx::Connection::ping(connection).await?;
                        }
                        Ok(true)
                    })
                })
                .acquire_timeout(POSTGRES_ACQUIRE_TIMEOUT)
                .idle_timeout(POSTGRES_IDLE_TIMEOUT)
                .max_lifetime(POSTGRES_MAX_LIFETIME)
                .after_connect(move |conn, _meta| {
                    let init_sql = std::sync::Arc::clone(&after_connect_sql);
                    Box::pin(async move {
                        // Run all session SET statements in one Simple Query
                        // network round trip without preparing statements.
                        sqlx::raw_sql(sqlx::AssertSqlSafe(init_sql))
                            .execute(conn)
                            .await?;
                        Ok(())
                    })
                })
                .connect(&uri)
                .await
                .map_err(|e| {
                    tracing::error!("Failed to connect to Postgres database: {:?}", e);
                    DatabaseError::Connection(e)
                })?;
            tracing::debug!("Successfully connected to Postgres database");
            if rls_enforcement_required(conf) {
                rls::validate_runtime_role(&db, &validation_schema).await?;
            } else {
                tracing::warn!(
                    "PostgreSQL runtime role validation is explicitly disabled; this connection is not qualified for production RLS isolation"
                );
            }
            Ok(DatabasePool::Postgres(ScopedPgPool::new(db)))
        }
    }
}

/// Opens the configured database to look something up and leaves it as it is.
/// A SQLite file that isn't there is an error, not a new database.
pub async fn open_db_for_reading(conf: &Val) -> Result<DatabasePool, DatabaseError> {
    use sqlx::{ConnectOptions, Connection};
    use std::str::FromStr;
    let uri = get_db_uri_from_conf(conf);
    match DatabaseType::from_uri(&uri)? {
        DatabaseType::Sqlite => {
            let options = sqlx::sqlite::SqliteConnectOptions::from_str(&uri)?
                .create_if_missing(false)
                .read_only(true);
            let db = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(options)
                .await?;
            Ok(DatabasePool::Sqlite(db))
        }
        DatabaseType::Postgres => {
            // A pool retries a refused connection until its timeout. One
            // connection of our own finds a server that is down at once.
            ensure_tls_provider();
            sqlx::postgres::PgConnectOptions::from_str(&uri)?
                .connect()
                .await?
                .close()
                .await?;
            create_db_pool(conf).await
        }
    }
}

/// Test database connection by executing a simple query
pub async fn test_connection(db: &DatabasePool) -> Result<(), DatabaseError> {
    match db {
        DatabasePool::Sqlite(db) => {
            let _row = sqlx::query("SELECT 1").fetch_one(db).await?;
        }
        DatabasePool::Postgres(db) => {
            let health_db = db.with_scope(DatabaseScope::Bootstrap(BootstrapOperation::Health));
            let _row = sqlx::query("SELECT 1").fetch_one(&health_db).await?;
        }
    }
    Ok(())
}

/// Schema-owner credentials (`db.migration-uri`, or `migration-uri` in a
/// resolved database section); empty when not configured.
/// The separate schema-owner login, which only a PostgreSQL runtime database
/// uses. A SQLite database migrates itself, so a `db.migration-uri` meant for
/// a deployment never redirects a local project's migrations elsewhere.
fn get_migration_uri_from_conf(conf: &Val) -> String {
    let migration_uri = conf.get_str_or_default(
        "db.migration-uri",
        &conf.get_str_or_default("migration-uri", ""),
    );
    if !migration_uri.is_empty()
        && !matches!(
            DatabaseType::from_uri(&get_db_uri_from_conf(conf)),
            Ok(DatabaseType::Postgres)
        )
    {
        tracing::debug!("Ignoring db.migration-uri: the runtime database isn't PostgreSQL");
        return String::new();
    }
    migration_uri
}

/// Whether this process may change the schema. Enforced PostgreSQL keeps
/// migration credentials out of long-running services, so there only a process
/// configured with `db.migration-uri` migrates and bootstraps.
pub fn schema_changes_enabled(conf: &Val) -> bool {
    !get_migration_uri_from_conf(conf).is_empty()
        || !matches!(
            DatabaseType::from_uri(&get_db_uri_from_conf(conf)),
            Ok(DatabaseType::Postgres)
        )
        || !rls_enforcement_required(conf)
}

/// Configuration for a schema bootstrap provider. Bootstrap runs right after
/// migrations and may create tables or seed reference data, so it connects with
/// the migration credentials, which are not a qualified runtime login.
pub fn bootstrap_conf(conf: &Val) -> Val {
    let migration_uri = get_migration_uri_from_conf(conf);
    if migration_uri.is_empty() {
        return conf.clone();
    }
    conf.set_str("db.uri", Some(migration_uri), "")
        .set_bool("db.rls.enforce", Some(false), false)
}

/// A database's migration ledger compared with this release's migrations.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MigrationState {
    /// Versions applied with the checksum this release has.
    pub applied: Vec<i64>,
    /// This release's migrations the database hasn't applied.
    pub pending: Vec<i64>,
    /// Versions applied from a file whose contents differ from this release's.
    pub modified: Vec<i64>,
    /// Versions applied that this release doesn't have: a newer Hot ran them.
    pub unknown: Vec<i64>,
}

impl MigrationState {
    fn compare(migrator: &sqlx::migrate::Migrator, ledger: &[(i64, Vec<u8>)]) -> Self {
        let mut state = MigrationState::default();
        for migration in migrator.iter() {
            match ledger
                .iter()
                .find(|(version, _)| *version == migration.version)
            {
                None => state.pending.push(migration.version),
                Some((_, checksum)) if *checksum == *migration.checksum => {
                    state.applied.push(migration.version)
                }
                Some(_) => state.modified.push(migration.version),
            }
        }
        state.unknown = ledger
            .iter()
            .map(|(version, _)| *version)
            .filter(|version| migrator.iter().all(|m| m.version != *version))
            .collect();
        state
    }

    /// The database can't be used by this release as it is: another Hot
    /// migrated it, and only that release, or a restore, can continue.
    pub fn conflict(&self) -> Option<String> {
        let versions = |list: &[i64]| {
            list.iter()
                .map(|v| format!("{v:03}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        if !self.unknown.is_empty() {
            Some(format!(
                "this database was migrated by a newer Hot release (migration {}, which this Hot \
                 doesn't have). Downgrading isn't supported: upgrade Hot, or restore a backup \
                 taken before the upgrade. Don't delete the database",
                versions(&self.unknown)
            ))
        } else if !self.modified.is_empty() {
            Some(format!(
                "migration {} was applied from a file that differs from this Hot release's. \
                 Don't delete the database; see \
                 https://hot.dev/docs/migrations#a-migration-was-applied-from-a-different-file",
                versions(&self.modified)
            ))
        } else {
            None
        }
    }
}

const LEDGER_QUERY: &str =
    "SELECT version, checksum FROM _sqlx_migrations WHERE success ORDER BY version";

/// A database no migration ran against has no ledger yet.
fn no_ledger_yet(
    result: Result<Vec<(i64, Vec<u8>)>, sqlx::Error>,
) -> Result<Vec<(i64, Vec<u8>)>, sqlx::Error> {
    match result {
        Err(sqlx::Error::Database(e))
            if e.message().contains("no such table") || e.code().as_deref() == Some("42P01") =>
        {
            Ok(Vec::new())
        }
        result => result,
    }
}

/// A PostgreSQL ledger, or none when no migration ran. `search_path` skips a
/// schema the login has no USAGE on without saying so, and the ledger in it then
/// reads as missing, so a migrated database would look empty. That is an error.
async fn read_postgres_ledger(
    db: &sqlx::PgPool,
    schema: &str,
) -> Result<Vec<(i64, Vec<u8>)>, DatabaseError> {
    let ledger = no_ledger_yet(sqlx::query_as(LEDGER_QUERY).fetch_all(db).await)?;
    if !ledger.is_empty() {
        return Ok(ledger);
    }
    let usable: Option<bool> = sqlx::query_scalar(
        "SELECT has_schema_privilege(current_user, oid, 'USAGE') FROM pg_namespace WHERE nspname = $1",
    )
    .bind(schema)
    .fetch_optional(db)
    .await?;
    if usable == Some(false) {
        return Err(DatabaseError::Migration(format!(
            "the db.migration-uri login has no USAGE on schema '{schema}', so it can't read the \
             migration ledger there. This says nothing about the database: don't restore it. \
             Use the schema owner's login"
        )));
    }
    Ok(ledger)
}

/// A SQLite database's migration state, read without changing the file.
pub async fn sqlite_migration_state(uri: &str) -> Result<MigrationState, DatabaseError> {
    use sqlx::ConnectOptions;
    use std::str::FromStr;
    let migrator = sqlx::migrate::Migrator::new(DatabaseType::Sqlite.migration_dir()?)
        .await
        .map_err(|e| DatabaseError::Migration(e.to_string()))?;
    let mut conn = sqlx::sqlite::SqliteConnectOptions::from_str(uri)?
        .read_only(true)
        .connect()
        .await?;
    let ledger = no_ledger_yet(sqlx::query_as(LEDGER_QUERY).fetch_all(&mut conn).await)?;
    Ok(MigrationState::compare(&migrator, &ledger))
}

/// The database's migration state, when this process can read the ledger: a
/// SQLite database, or PostgreSQL with `db.migration-uri`, since the runtime
/// login has no access to the ledger.
pub async fn migration_state(conf: &Val) -> Result<Option<MigrationState>, DatabaseError> {
    ensure_tls_provider();
    let uri = get_db_uri_from_conf(conf);
    match DatabaseType::from_uri(&uri)? {
        DatabaseType::Sqlite => sqlite_migration_state(&uri).await.map(Some),
        DatabaseType::Postgres => {
            let migration_uri = get_migration_uri_from_conf(conf);
            if migration_uri.is_empty() {
                return Ok(None);
            }
            // Another database's ledger would report that database's level.
            check_migration_target(&uri, &migration_uri)?;
            let schema = conf.get_str_or_default(
                "db.schema",
                &conf.get_str_or_default("schema", DEFAULT_DB_SCHEMA),
            );
            let schema = validate_postgres_schema_name(&schema)?.to_string();
            let quoted_schema = format!("\"{}\"", schema.replace('"', "\"\""));
            let ledger_schema = schema.clone();
            let migrator = sqlx::migrate::Migrator::new(DatabaseType::Postgres.migration_dir()?)
                .await
                .map_err(|e| DatabaseError::Migration(e.to_string()))?;
            let pool = PgPoolOptions::new()
                .max_connections(1)
                .after_connect(move |conn, _meta| {
                    let quoted_schema = quoted_schema.clone();
                    Box::pin(async move {
                        conn.execute(sqlx::AssertSqlSafe(format!(
                            "SET search_path = {quoted_schema}, \"public\""
                        )))
                        .await?;
                        Ok(())
                    })
                })
                .connect(&migration_uri)
                .await
                .map_err(DatabaseError::Connection)?;
            let ledger = read_postgres_ledger(&pool, &ledger_schema).await;
            pool.close().await;
            Ok(Some(MigrationState::compare(&migrator, &ledger?)))
        }
    }
}

/// The migrations this release has that a SQLite database hasn't applied,
/// by version. A database with no migration table has applied none. A
/// database another Hot migrated is an error: using it as it is would run
/// this release against a schema it doesn't know.
pub async fn pending_sqlite_migrations(uri: &str) -> Result<Vec<i64>, DatabaseError> {
    let state = sqlite_migration_state(uri).await?;
    match state.conflict() {
        Some(conflict) => Err(DatabaseError::Migration(conflict)),
        None => Ok(state.pending),
    }
}

/// `db.migration-uri` changes the schema the runtime login reads, so it must
/// be PostgreSQL and name the runtime's database. Hosts may differ, for
/// example a pooler for the runtime and a direct connection for migrations.
/// Refuse a PostgreSQL server too old for Hot's migrations, which call
/// `uuidv7()`, before the first of them fails on it. `version_num` is the
/// server's `server_version_num`, such as `170011`.
fn check_postgres_version(version_num: &str, version: &str) -> Result<(), DatabaseError> {
    if version_num.parse::<u32>().unwrap_or(0) >= MIN_POSTGRES_VERSION_NUM {
        return Ok(());
    }
    let version = version.split_whitespace().next().unwrap_or(version);
    Err(DatabaseError::Migration(format!(
        "Hot needs PostgreSQL {MIN_POSTGRES_MAJOR} or newer, and this server is {version}. \
         No migrations were applied. See https://hot.dev/docs/configuration/postgres"
    )))
}

fn check_migration_target(runtime_uri: &str, migration_uri: &str) -> Result<(), DatabaseError> {
    if !matches!(
        DatabaseType::from_uri(migration_uri)?,
        DatabaseType::Postgres
    ) {
        return Err(DatabaseError::Migration(
            "db.migration-uri must be a PostgreSQL URI when db.uri is PostgreSQL".into(),
        ));
    }
    let database = |uri: &str, name: &str| {
        url::Url::parse(uri)
            .map(|url| url.path().trim_start_matches('/').to_string())
            .map_err(|_| DatabaseError::Migration(format!("Invalid {name} database URI")))
    };
    if database(runtime_uri, "db.uri")? != database(migration_uri, "db.migration-uri")? {
        return Err(DatabaseError::Migration(
            "db.uri and db.migration-uri must name the same database".into(),
        ));
    }
    Ok(())
}

/// The lock file that processes migrating one SQLite database take turns on.
/// sqlx takes no lock on SQLite, so migrators started together would apply the
/// same migration twice, and replace the copy made before migrating with a
/// half-migrated one. None when the database has no file, or its directory
/// can't hold a lock file: migrating alone still works.
fn open_sqlite_migrator_lock(path: &str) -> Option<fd_lock::RwLock<std::fs::File>> {
    if path.contains(":memory:") {
        return None;
    }
    let lock_path = format!("{path}.migrate.lock");
    match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
    {
        Ok(file) => Some(fd_lock::RwLock::new(file)),
        Err(e) => {
            tracing::debug!("Migrating without {lock_path}: {e}");
            None
        }
    }
}

/// Copy a local database that already holds data before migrations change
/// it, so a failed or unwanted upgrade can be undone by restoring the copy.
/// Only the latest copy is kept. A copy that fails doesn't stop the upgrade.
async fn backup_sqlite_before_migrating(
    db: &Pool<Sqlite>,
    migrator: &sqlx::migrate::Migrator,
    path: &str,
) {
    if path.contains(":memory:") || !std::path::Path::new(path).is_file() {
        return;
    }
    let Ok(ledger) = no_ledger_yet(sqlx::query_as(LEDGER_QUERY).fetch_all(db).await) else {
        return;
    };
    let state = MigrationState::compare(migrator, &ledger);
    if state.applied.is_empty() || state.pending.is_empty() || state.conflict().is_some() {
        return;
    }
    let backup = format!("{path}.pre-migrate.bak");
    let _ = std::fs::remove_file(&backup);
    match sqlx::query("VACUUM INTO ?").bind(&backup).execute(db).await {
        Ok(_) => tracing::info!("Backed up the database to {backup} before migrating"),
        Err(e) => tracing::warn!("Could not back up the database before migrating: {e}"),
    }
}

/// How long a PostgreSQL migration statement waits for a lock, and how often a
/// migration that gave up waiting is retried. Deploys migrate while the
/// previous release still serves, so an exclusive lock queued behind a long
/// transaction would otherwise stall every reader of that table until it is
/// granted.
const MIGRATION_LOCK_TIMEOUT_MS: i64 = 5_000;
/// The oldest PostgreSQL major version Hot's migrations run on.
const MIN_POSTGRES_MAJOR: u32 = 18;
const MIN_POSTGRES_VERSION_NUM: u32 = MIN_POSTGRES_MAJOR * 10_000;
const MIGRATION_LOCK_RETRIES: u32 = 5;
/// Indexes that `-- no-transaction` migrations build concurrently.
const CONCURRENT_INDEXES: &[&str] = &[
    "run_build_start_time_idx",
    "run_env_agent_start_time_idx",
    "file_env_updated_at_idx",
    "alert_org_created_at_idx",
    "call_env_start_time_size_idx",
    "event_outbox_due_idx",
    "event_env_event_time_idx",
    "event_stream_event_time_idx",
    "email_queue_sending_idx",
    "blob_ref_call_active_idx",
    "idx_task_env_status_created_at",
    "run_stream_start_time_idx",
    "idx_task_queued_created_at",
    "idx_store_map_entry_key_hash",
];
/// Taken around every migrator's work, and only ever polled for.
const MIGRATOR_LOCK: i64 = 0x484f_545f_4d49_4752;
const MIGRATOR_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// The timeouts for migrations of one kind. `reset` returns to the statement
/// timeout that the role, the database or the URI set, if any.
async fn set_migration_timeouts(
    conn: &mut sqlx::PgConnection,
    no_tx: bool,
    lock_timeout_ms: i64,
) -> Result<(), sqlx::Error> {
    let timeouts = if no_tx {
        "set lock_timeout = 0; set statement_timeout = 0".to_string()
    } else {
        format!("set lock_timeout = {lock_timeout_ms}; reset statement_timeout")
    };
    conn.execute(sqlx::AssertSqlSafe(timeouts)).await?;
    Ok(())
}

/// A concurrent build that fails or is killed leaves its index behind, invalid.
/// Its migration isn't recorded, so it runs again, and `IF NOT EXISTS` would
/// accept that index: PostgreSQL would then maintain it and never read it.
/// Holding `MIGRATOR_LOCK` means no build is still running.
async fn clear_interrupted_index_builds(conn: &mut sqlx::PgConnection) -> Result<(), sqlx::Error> {
    let invalid: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_index i JOIN pg_class c ON c.oid=i.indexrelid JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='hot' AND NOT i.indisvalid AND c.relname::text=ANY($1)",
    )
    .bind(CONCURRENT_INDEXES)
    .fetch_all(&mut *conn)
    .await?;
    for index in invalid {
        tracing::warn!("Dropping invalid index hot.{index} left by an interrupted build");
        // The name comes from CONCURRENT_INDEXES.
        let drop = format!("DROP INDEX CONCURRENTLY IF EXISTS hot.{index}");
        conn.execute(sqlx::AssertSqlSafe(drop)).await?;
    }
    Ok(())
}

/// A concurrent index build blocks no traffic, but it waits for every older
/// transaction, including read-only ones, and a lock timeout there would throw
/// away the finished build. So migrations marked `-- no-transaction` run without
/// one, and without a statement timeout, which would cancel a long build or
/// backfill and isn't retried.
async fn run_pending_migrations(
    migrator: &sqlx::migrate::Migrator,
    conn: &mut sqlx::PgConnection,
    lock_timeout_ms: i64,
) -> Result<(), sqlx::migrate::MigrateError> {
    set_migration_timeouts(conn, true, lock_timeout_ms).await?;
    clear_interrupted_index_builds(conn).await?;
    let ledger = no_ledger_yet(sqlx::query_as(LEDGER_QUERY).fetch_all(&mut *conn).await)?;
    // Consecutive migrations of a kind share a run, under the timeout for that kind.
    let mut runs: Vec<(i64, bool)> = Vec::new();
    for migration in migrator.iter() {
        if !migration.migration_type.is_up_migration() {
            continue;
        }
        match runs.last_mut() {
            Some((through, no_tx)) if *no_tx == migration.no_tx => *through = migration.version,
            _ => runs.push((migration.version, migration.no_tx)),
        }
    }
    for (through, no_tx) in runs {
        if no_tx && ledger.iter().all(|(version, _)| *version != through) {
            tracing::info!(
                "Running migrations through {through:03} while traffic keeps running. This may \
                 read a whole table and wait for older transactions to finish"
            );
        }
        set_migration_timeouts(conn, no_tx, lock_timeout_ms).await?;
        // `run_to` takes `Acquire`, whose future isn't `Send`, and `hot app` runs
        // this on a spawned task.
        migrator
            .run_direct(Some(through), &mut *conn, false)
            .await?;
    }
    set_migration_timeouts(conn, false, lock_timeout_ms).await?;
    Ok(())
}

/// Migrators queue here by polling. One blocked in sqlx's `pg_advisory_lock`
/// would hold a snapshot, which a concurrent index build waits for, while it
/// waits for the build: PostgreSQL would call that a deadlock and abort the
/// build. Past this lock, sqlx's is uncontended.
async fn run_postgres_migrator(
    migrator: &sqlx::migrate::Migrator,
    db: &sqlx::PgPool,
    lock_timeout_ms: i64,
) -> Result<(), sqlx::migrate::MigrateError> {
    let mut conn = db.acquire().await?;
    while !sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
        .bind(MIGRATOR_LOCK)
        .fetch_one(&mut *conn)
        .await?
    {
        tokio::time::sleep(MIGRATOR_LOCK_POLL).await;
    }
    let result = run_pending_migrations(migrator, &mut conn, lock_timeout_ms).await;
    // This also releases sqlx's lock, which it keeps when a migration fails.
    let unlocked = sqlx::query("SELECT pg_advisory_unlock_all()")
        .execute(&mut *conn)
        .await;
    result?;
    unlocked?;
    Ok(())
}

/// A lock timeout or deadlock: running traffic, not the migration, is at fault.
fn is_lock_contention(err: &sqlx::migrate::MigrateError) -> bool {
    use sqlx::migrate::MigrateError;
    match err {
        MigrateError::Execute(sqlx::Error::Database(e))
        | MigrateError::ExecuteMigration(sqlx::Error::Database(e), _) => {
            matches!(e.code().as_deref(), Some("55P03" | "40P01"))
        }
        _ => false,
    }
}

/// Every Hot 2+ ledger starts with Hot 2's baseline; a Hot 1.x ledger doesn't.
const HOT2_LEDGER_QUERY: &str = "SELECT description FROM _sqlx_migrations WHERE version = 1";

fn is_hot2_ledger(baseline: Result<Option<String>, sqlx::Error>) -> Option<bool> {
    match baseline {
        Ok(description) => Some(description.as_deref() == Some("hot 2 initial schema")),
        Err(_) => None,
    }
}

/// Run database migrations
pub async fn run_migrations(conf: &Val) -> Result<(), DatabaseError> {
    ensure_tls_provider();
    let runtime_uri = get_db_uri_from_conf(conf);
    let migration_uri = get_migration_uri_from_conf(conf);
    if !migration_uri.is_empty() {
        // A migration URI survives only beside a PostgreSQL runtime.
        check_migration_target(&runtime_uri, &migration_uri)?;
    }
    let uri = if migration_uri.is_empty() {
        if matches!(
            DatabaseType::from_uri(&runtime_uri)?,
            DatabaseType::Postgres
        ) && rls_enforcement_required(conf)
        {
            return Err(DatabaseError::Migration("PostgreSQL requires a separate db.migration-uri for schema changes; runtime credentials must not own tables".into()));
        }
        runtime_uri
    } else {
        migration_uri
    };
    let db_type = DatabaseType::from_uri(&uri)?;
    let migration_path = db_type.migration_dir()?;

    tracing::debug!("Starting database migrations");
    tracing::debug!("Database URI: {}", redact_password(&uri));
    tracing::debug!("Database type: {:?}", db_type);
    tracing::debug!("Migration directory: {}", migration_path.display());

    // Check if migration directory exists
    if !migration_path.exists() {
        let error_msg = format!(
            "Migration directory does not exist: {}",
            migration_path.display()
        );
        tracing::error!("{}", error_msg);
        return Err(DatabaseError::Migration(error_msg));
    }

    debug!(
        "Running database migrations from: {}",
        migration_path.display()
    );

    // Create pool and run migrations based on database type
    match db_type {
        DatabaseType::Sqlite => {
            tracing::debug!("Running SQLite migrations");
            // Ensure the directory exists for SQLite databases
            let path_part = uri.strip_prefix("sqlite:").unwrap_or(&uri);
            if let Some(parent) = PathBuf::from(path_part).parent() {
                tracing::debug!("Creating SQLite migration directory: {:?}", parent);
                std::fs::create_dir_all(parent)?;
            }

            // Held until this function returns. The system releases it if the
            // process dies first.
            let mut migrator_lock = open_sqlite_migrator_lock(path_part);
            let mut waiting = false;
            let _migrator_guard = loop {
                let Some(lock) = migrator_lock.as_mut() else {
                    break None;
                };
                match lock.try_write() {
                    Ok(guard) => break Some(guard),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => {
                        tracing::debug!("Migrating without a lock: {e}");
                        break None;
                    }
                }
                if !waiting {
                    tracing::info!("Waiting for another process to migrate the database");
                    waiting = true;
                }
                tokio::time::sleep(MIGRATOR_LOCK_POLL).await;
            };

            // Add connection options to enable database creation
            let uri_with_options = format!("{}?mode=rwc", uri);
            tracing::debug!(
                "Connecting to SQLite for migrations: {}",
                redact_password(&uri_with_options)
            );

            use sqlx::sqlite::SqlitePoolOptions;
            let sqlite_pragmas = sqlite::SqlitePragmaConfig::from_conf(conf);
            let db = SqlitePoolOptions::new()
                .max_connections(10)
                .acquire_timeout(std::time::Duration::from_secs(30))
                .after_connect({
                    let sqlite_pragmas = sqlite_pragmas.clone();
                    move |conn, _meta| {
                        let sqlite_pragmas = sqlite_pragmas.clone();
                        Box::pin(async move {
                            sqlite_pragmas.apply(conn).await?;
                            Ok(())
                        })
                    }
                })
                .connect(&uri_with_options)
                .await
                .map_err(|e| {
                    tracing::error!("Failed to connect to SQLite for migrations: {:?}", e);
                    DatabaseError::Connection(e)
                })?;

            tracing::debug!("Creating migrator for SQLite");
            let migrator = sqlx::migrate::Migrator::new(migration_path)
                .await
                .map_err(|e| {
                    tracing::error!("Failed to create SQLite migrator: {:?}", e);
                    DatabaseError::Migration(e.to_string())
                })?;

            tracing::debug!("Executing SQLite migrations");
            let latest = migrator.iter().map(|m| m.version).max();
            backup_sqlite_before_migrating(&db, &migrator, path_part).await;
            if let Err(e) = migrator.run(&db).await {
                tracing::error!("SQLite migration failed: {:?}", e);
                let hot2 = is_hot2_ledger(
                    sqlx::query_scalar(HOT2_LEDGER_QUERY)
                        .fetch_optional(&db)
                        .await,
                );
                db.close().await;
                return Err(translate_migrate_error(
                    &DatabaseType::Sqlite,
                    e,
                    latest,
                    hot2,
                ));
            }

            // Explicitly close the pool to ensure all connections are released
            // and SQLite WAL is properly checkpointed before other connections open
            tracing::debug!("Closing SQLite migration pool");
            db.close().await;
        }
        DatabaseType::Postgres => {
            tracing::debug!("Running Postgres migrations");
            // Get schema configuration - try multiple paths for compatibility
            let schema = {
                let db_schema = conf.get_str_or_default("db.schema", "");
                if !db_schema.is_empty() {
                    db_schema
                } else {
                    conf.get_str_or_default("schema", DEFAULT_DB_SCHEMA)
                }
            };
            let schema = validate_postgres_schema_name(&schema)?.to_string();
            let quoted_schema = format!("\"{}\"", schema.replace('"', "\"\""));
            tracing::debug!("Using Postgres migration schema: {}", schema);
            let marker_schema = schema.clone();

            let lock_timeout_ms = conf
                .get_int_or_default(
                    "db.migration-lock-timeout-ms",
                    conf.get_int_or_default("migration-lock-timeout-ms", MIGRATION_LOCK_TIMEOUT_MS),
                )
                .clamp(0, i64::from(i32::MAX));
            let db = PgPoolOptions::new()
                .max_connections(1)
                .after_connect(move |conn, _meta| {
                    let schema = schema.clone();
                    let quoted_schema = quoted_schema.clone();
                    Box::pin(async move {
                        conn.execute(sqlx::AssertSqlSafe(format!(
                            "set lock_timeout = {}",
                            lock_timeout_ms
                        )))
                        .await?;
                        tracing::debug!("Creating schema if not exists: {}", schema);
                        conn.execute(sqlx::AssertSqlSafe(format!(
                            "create schema if not exists {quoted_schema}"
                        )))
                        .await?;
                        tracing::debug!("Setting migration search path to: {}", schema);
                        conn.execute(sqlx::AssertSqlSafe(format!(
                            "set search_path = {quoted_schema}, \"public\""
                        )))
                        .await?;
                        Ok(())
                    })
                })
                .connect(&uri)
                .await
                .map_err(|e| {
                    tracing::error!("Failed to connect to Postgres for migrations: {:?}", e);
                    DatabaseError::Connection(e)
                })?;

            let (version_num, version): (String, String) = sqlx::query_as(
                "SELECT current_setting('server_version_num'), current_setting('server_version')",
            )
            .fetch_one(&db)
            .await
            .map_err(|e| DatabaseError::Migration(e.to_string()))?;
            check_postgres_version(&version_num, &version)?;

            tracing::debug!("Creating migrator for Postgres");
            let migrator = sqlx::migrate::Migrator::new(migration_path)
                .await
                .map_err(|e| {
                    tracing::error!("Failed to create Postgres migrator: {:?}", e);
                    DatabaseError::Migration(e.to_string())
                })?;

            tracing::debug!("Executing Postgres migrations");
            let latest = migrator.iter().map(|m| m.version).max();
            let mut attempt = 0;
            loop {
                let Err(e) = run_postgres_migrator(&migrator, &db, lock_timeout_ms).await else {
                    break;
                };
                // Each migration commits on its own, so a retry resumes at
                // the one that gave up waiting for a lock.
                if attempt < MIGRATION_LOCK_RETRIES && is_lock_contention(&e) {
                    attempt += 1;
                    let delay = std::time::Duration::from_secs(1 << attempt.min(4));
                    tracing::warn!(
                        "A migration timed out waiting for a lock held by running traffic; \
                         retrying in {}s ({attempt}/{MIGRATION_LOCK_RETRIES}): {e}",
                        delay.as_secs()
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }
                tracing::error!("Postgres migration failed: {:?}", e);
                let hot2 = is_hot2_ledger(
                    sqlx::query_scalar(HOT2_LEDGER_QUERY)
                        .fetch_optional(&db)
                        .await,
                );
                db.close().await;
                return Err(translate_migrate_error(
                    &DatabaseType::Postgres,
                    e,
                    latest,
                    hot2,
                ));
            }

            if let Some(latest) = latest {
                let marker = format!("{}{latest}", rls::SCHEMA_MARKER);
                let current: Option<String> = sqlx::query_scalar(
                    "SELECT obj_description(oid, 'pg_namespace') FROM pg_namespace WHERE nspname = $1",
                )
                .bind(&marker_schema)
                .fetch_optional(&db)
                .await
                .ok()
                .flatten();
                // Processes that migrate together would otherwise race to
                // rewrite the same catalog row.
                if current.as_deref() != Some(marker.as_str()) {
                    let comment = format!(
                        "COMMENT ON SCHEMA \"{}\" IS '{marker}'",
                        marker_schema.replace('"', "\"\"")
                    );
                    if let Err(e) = db.execute(sqlx::AssertSqlSafe(comment)).await {
                        tracing::warn!("Cannot record the schema version for runtime checks: {e}");
                    }
                }
            }

            // Explicitly close the pool to ensure all connections are released
            tracing::debug!("Closing Postgres migration pool");
            db.close().await;
        }
    }

    debug!("Migrations completed successfully");
    Ok(())
}

/// Translate a sqlx migrator error into a `DatabaseError::Migration` with a user-facing
/// hint for the ledger mismatches whose raw sqlx wording (for example "migration 2 was
/// previously applied but is missing in the resolved migrations") tells users nothing.
///
/// `hot2_ledger` says whether the database's ledger starts with Hot 2's baseline, when
/// it could be read. Only a Hot 1.x ledger gets the 1.x recovery path (`hot db
/// port-v1-to-v2` for SQLite, a fresh database for Postgres). A Hot 2+ ledger that
/// differs was migrated by another build of Hot 2+, and deleting it would lose data.
fn translate_migrate_error(
    db_type: &DatabaseType,
    err: sqlx::migrate::MigrateError,
    latest_known: Option<i64>,
    hot2_ledger: Option<bool>,
) -> DatabaseError {
    use sqlx::migrate::MigrateError;
    // A migration newer than any this release knows means a newer Hot
    // migrated the database: a downgrade, not a Hot 1.x database.
    if let MigrateError::VersionMissing(version) = err
        && let Some(latest) = latest_known.filter(|latest| version > *latest)
    {
        return DatabaseError::Migration(format!(
            "{err}\n\nThis database was migrated by a newer Hot release: it has migration {version}, \
             and this Hot knows migrations up to {latest}. Downgrading isn't supported. Upgrade Hot \
             to that release, or restore a backup taken before the upgrade. Don't delete the \
             database. See https://hot.dev/docs/migrations"
        ));
    }
    let needs_hint = matches!(
        err,
        MigrateError::VersionMissing(_)
            | MigrateError::VersionMismatch(_)
            | MigrateError::VersionNotPresent(_)
            | MigrateError::VersionTooOld(_, _)
            | MigrateError::VersionTooNew(_, _)
            | MigrateError::Dirty(_)
    );
    let base = migrate_error_text(&err);
    if !needs_hint {
        return DatabaseError::Migration(base);
    }
    if hot2_ledger == Some(true) {
        return DatabaseError::Migration(format!(
            "{base}\n\nThis database's migration history doesn't match this Hot release's. A Hot \
             build whose migrations differ, such as an unreleased development build, migrated \
             it. Don't delete the database: restore the backup taken before that build ran, or \
             see https://hot.dev/docs/migrations#a-migration-was-applied-from-a-different-file"
        ));
    }
    let hint = match db_type {
        DatabaseType::Sqlite => {
            "Hot 2 detected a Hot 1.x SQLite database. Run `hot db port-v1-to-v2` to back up \
             your v1 database and copy its data into a fresh Hot 2 database, or delete the \
             SQLite file (typically `.hot/db/hot.sqlite.db`) to start fresh without preserving \
             data. \
             See https://hot.dev/docs/migrations#upgrading-from-hot-1x-to-hot-2"
        }
        DatabaseType::Postgres => {
            "Hot 2 detected a Hot 1.x Postgres database. Hot 2 does not auto-port Postgres data; \
             point Hot 2 at a fresh Postgres database (or schema). \
             See https://hot.dev/docs/migrations#upgrading-from-hot-1x-to-hot-2"
        }
    };
    DatabaseError::Migration(format!("{base}\n\n{hint}"))
}

/// sqlx shows only a database error's message. A failed migration's detail
/// and hint name what to repair (the duplicated key, the missing reference).
fn migrate_error_text(err: &sqlx::migrate::MigrateError) -> String {
    use sqlx::migrate::MigrateError;
    let mut text = err.to_string();
    if let MigrateError::Execute(sqlx::Error::Database(e))
    | MigrateError::ExecuteMigration(sqlx::Error::Database(e), _) = err
        && let Some(pg) = e.try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
    {
        if let Some(detail) = pg.detail().filter(|detail| !text.contains(*detail)) {
            text.push_str(&format!("\n{detail}"));
        }
        if let Some(hint) = pg.hint() {
            text.push_str(&format!("\n{hint}"));
        }
    }
    text
}

/// Check if there are any existing organizations and users in the database
pub async fn check_default_data_exists(db: &DatabasePool) -> Result<(i64, i64), DatabaseError> {
    let scoped = db.with_scope(DatabaseScope::Bootstrap(BootstrapOperation::Onboarding));
    let db = &scoped;
    let org_count = Org::get_count(db).await?;
    let user_count = User::get_count(db).await?;
    Ok((org_count, user_count))
}

/// Insert default organization and user if none exist
pub async fn insert_default_data(
    db: &DatabasePool,
) -> Result<(uuid::Uuid, uuid::Uuid, uuid::Uuid), DatabaseError> {
    use uuid::Uuid;

    let scoped = db.with_scope(DatabaseScope::Bootstrap(BootstrapOperation::Onboarding));
    let db = &scoped;

    // Generate new UUIDs
    let org_id = Uuid::now_v7();
    let user_id = Uuid::now_v7();
    let org_user_id = Uuid::now_v7();
    let env_id = Uuid::now_v7();

    // Begin transaction by using the entity functions
    // Insert user first (self-referential for created_by_user_id)
    User::insert_user(
        db,
        &user_id,
        "local@hot.dev",
        Some("Hot Dev"),
        Some(&user_id),
    )
    .await?;

    // The local identity has no password. The App signs it in automatically
    // in local development; every other account signs up.

    // Insert org (individual type for local dev)
    Org::insert_org(db, &org_id, "Local", "local", "individual", &user_id).await?;

    // Insert org_user relationship (created by the user)
    OrgUser::insert_org_user(
        db,
        &org_user_id,
        &org_id,
        &user_id,
        Some(2), // Use admin role for local dev (ID 2 = admin)
        &user_id,
    )
    .await?;

    // Insert default environment for the organization
    Env::insert_env(db, &env_id, &org_id, "development", &user_id).await?;

    Ok((org_id, user_id, org_user_id))
}

/// Get the default organization and user IDs (assumes they exist)
pub async fn get_default_org_and_user_ids(
    db: &DatabasePool,
) -> Result<(Uuid, Uuid), DatabaseError> {
    let org = Org::get_default_org(db).await?;
    let user = User::get_default_user(db).await?;
    Ok((org.org_id, user.user_id))
}

/// Test data IDs returned from insert_test_data
#[derive(Debug, Clone)]
pub struct TestData {
    pub org_id: Uuid,
    pub user_id: Uuid,
    pub env_id: Uuid,
    pub project_id: Uuid,
    pub build_id: Uuid,
    pub run_id: Uuid,
    pub stream_id: Uuid,
}

/// Insert all data needed for tests: user, org, env, project, build, and run
/// This is a convenience function for test setup that creates a complete
/// environment for file operations and other tests that need database context.
pub async fn insert_test_data(db: &DatabasePool) -> Result<TestData, DatabaseError> {
    use uuid::Uuid;

    // First insert the default data (user, org, env)
    let (org_id, user_id, _org_user_id) = insert_default_data(db).await?;

    // Resolve the fixture's own environment before switching to execution scope.
    let metadata = db.with_scope(DatabaseScope::Organization { org_id });
    let env = Env::get_default_env_by_org(&metadata, &org_id).await?;
    let env_id = env.env_id;
    let scoped = db.with_scope(DatabaseScope::Environment { org_id, env_id });
    let db = &scoped;

    // Create a test project
    let project_id = Uuid::now_v7();
    project::Project::insert_project(db, &project_id, &env_id, "test-project", &user_id).await?;

    // Create a test build
    let build_id = Uuid::now_v7();
    build::Build::insert_build(
        db,
        &build_id,
        &project_id,
        "test-hash",
        0,
        build::Build::BUILD_TYPE_LIVE,
        &user_id,
    )
    .await?;

    // Create a test run
    let run_id = Uuid::now_v7();
    let stream_id = Uuid::now_v7();
    let run_type_id = run::RunType::Run.as_id();

    run::Run::insert_run(
        db,
        &run_id,
        &env_id,
        &stream_id,
        Some(&build_id),
        run_type_id,
        None, // origin_run_id
        &user_id,
        None, // start_time
        None, // access_id
    )
    .await?;

    Ok(TestData {
        org_id,
        user_id,
        env_id,
        project_id,
        build_id,
        run_id,
        stream_id,
    })
}

/// Resolve a meta `Val` for DB storage by converting any `Val::Box` references
/// (TypeRef, FunctionRef, AstNode) into plain strings. This prevents unresolved
/// AST nodes from being serialized as opaque `{"$box": ...}` objects in the meta
/// JSON column.
pub fn resolve_meta_val(val: &crate::val::Val) -> crate::val::Val {
    val.resolve_boxes()
}

/// Merge statically-detected send targets into a handler's meta JSON.
///
/// Takes the existing `meta` (which may already contain a user-declared `sends` array)
/// and a list of statically-detected event names. Returns updated meta with the union
/// of both sets under `meta.sends`. User-declared entries are preserved as-is; static
/// entries that aren't already present are appended.
pub fn merge_sends_into_meta(
    meta: Option<serde_json::Value>,
    static_sends: &[String],
) -> Option<serde_json::Value> {
    if static_sends.is_empty() && meta.as_ref().and_then(|m| m.get("sends")).is_none() {
        return meta;
    }

    let mut meta_map = match meta {
        Some(serde_json::Value::Object(m)) => m,
        Some(other) => return Some(other),
        None => serde_json::Map::new(),
    };

    // Collect existing manual sends (may be strings or objects with "event" key)
    let mut known_events: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut sends_array: Vec<serde_json::Value> = Vec::new();

    if let Some(existing) = meta_map.remove("sends") {
        match existing {
            serde_json::Value::Array(arr) => {
                for item in arr {
                    match &item {
                        serde_json::Value::String(s) => {
                            known_events.insert(s.clone());
                        }
                        serde_json::Value::Object(obj) => {
                            if let Some(serde_json::Value::String(s)) = obj.get("event") {
                                known_events.insert(s.clone());
                            }
                        }
                        _ => {}
                    }
                    sends_array.push(item);
                }
            }
            serde_json::Value::String(s) => {
                known_events.insert(s.clone());
                sends_array.push(serde_json::Value::String(s));
            }
            other => {
                sends_array.push(other);
            }
        }
    }

    // Append static sends that aren't already declared
    for event_name in static_sends {
        if !known_events.contains(event_name) {
            sends_array.push(serde_json::Value::String(event_name.clone()));
            known_events.insert(event_name.clone());
        }
    }

    if !sends_array.is_empty() {
        meta_map.insert("sends".to_string(), serde_json::Value::Array(sends_array));
    }

    Some(serde_json::Value::Object(meta_map))
}

/// Create an in-memory SQLite database with all migrations applied.
/// Use this in tests instead of hand-rolling CREATE TABLE statements
/// so schemas never drift from the real migrations.
///
/// Foreign keys are disabled so tests can insert rows with arbitrary
/// UUIDs without needing to populate every referenced parent table.
///
/// The pool may replace its connection: one released on a runtime that is
/// shutting down is closed. So every connection opens with foreign keys off,
/// and the one that migrated stays open as long as the pool, since an
/// in-memory database ends with its last connection.
#[cfg(any(test, feature = "test-utils"))]
pub async fn test_db() -> DatabasePool {
    use sqlx::ConnectOptions;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    let migration_path = crate::resources::get_migration_path("sqlite")
        .expect("SQLite migration path should resolve");

    // The parsed options name one in-memory database, so clones share it.
    let options: SqliteConnectOptions = "sqlite::memory:"
        .parse()
        .expect("The in-memory SQLite URI should parse");
    let mut keeper = options
        .connect()
        .await
        .expect("Failed to create in-memory SQLite database");

    sqlx::migrate::Migrator::new(migration_path)
        .await
        .expect("Failed to load migrations")
        .run(&mut keeper)
        .await
        .expect("All SQLite migrations should apply cleanly");

    // The ownership-integrity triggers are foreign-key checks the pragma cannot
    // reach; drop them for the same reason. schema_parity covers them.
    let integrity: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type='trigger' AND name LIKE '%resource_scope_integrity%'",
    )
    .fetch_all(&mut keeper)
    .await
    .expect("Failed to list integrity triggers");
    for trigger in integrity {
        keeper
            .execute(sqlx::AssertSqlSafe(format!("DROP TRIGGER {trigger}")))
            .await
            .expect("Failed to drop integrity trigger");
    }

    let keeper = std::sync::Mutex::new(keeper);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .after_connect(move |_, _| {
            let _open = &keeper;
            Box::pin(async { Ok(()) })
        })
        .connect_with(options.foreign_keys(false))
        .await
        .expect("Failed to connect to the in-memory SQLite database");

    DatabasePool::Sqlite(pool)
}

/// Make every query on `table` in a [`test_db`] fail with a database error
/// other than a missing row.
#[cfg(test)]
pub(crate) async fn hide_test_table(pool: &sqlx::SqlitePool, table: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE \"{table}\" RENAME TO hidden_{table}"
    )))
    .execute(pool)
    .await
    .expect("Failed to hide the table");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pool that replaces its connection keeps the rows, and foreign keys
    /// stay off.
    #[tokio::test]
    async fn test_db_outlives_its_connection() {
        let db = test_db().await;
        let user_id = insert_test_data(&db).await.unwrap().user_id;
        let DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db should use SQLite");
        };
        pool.acquire().await.unwrap().close().await.unwrap();

        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(foreign_keys, 0);
        assert!(User::get_user(&db, &user_id).await.is_ok());
    }

    #[test]
    fn migrations_need_postgres_18() {
        for (num, version) in [("180000", "18.0"), ("180006", "18.6"), ("190001", "19.1")] {
            assert!(check_postgres_version(num, version).is_ok(), "{version}");
        }
        let error = check_postgres_version("170011", "17.11 (Debian 17.11-1.pgdg13+1)")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("PostgreSQL 18 or newer, and this server is 17.11."),
            "{error}"
        );
        assert!(check_postgres_version("not a number", "unknown").is_err());
    }

    #[test]
    fn migration_uri_must_name_the_runtime_database() {
        let runtime = "postgres://hot_runtime@pooler:6432/hot";
        assert!(check_migration_target(runtime, "postgres://hot_owner@db:5432/hot").is_ok());
        assert!(check_migration_target(runtime, "postgres://hot_owner@db:5432/staging").is_err());
        assert!(check_migration_target(runtime, "sqlite:.hot/db/hot.sqlite.db").is_err());
    }

    /// A self-signed CA, only for sslrootcert to parse.
    const TEST_ROOT_CERT: &str = "\
-----BEGIN CERTIFICATE-----
MIIBYTCCAQigAwIBAgIUAXrQEuHz07HEBtQWIepXLAoMdrAwCgYIKoZIzj0EAwIw
FjEUMBIGA1UEAwwLaG90LXRlc3QtY2EwIBcNMjYxMTE3MTUyNDQ2WhgPMjEyNjEw
MjQxNTI0NDZaMBYxFDASBgNVBAMMC2hvdC10ZXN0LWNhMFkwEwYHKoZIzj0CAQYI
KoZIzj0DAQcDQgAEgq+YJp+DAwnUjyctu/0rV4+bZ6LWYq6bfGDNT4+q70k/GYm7
zZqjS0x7LWqrnbKDPPt17V7SI/9y39TPkjAHH6MyMDAwHQYDVR0OBBYEFJVSxnOD
Y+wj9G/3pPoY0GuD8yc7MA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDRwAw
RAIgVLtiEAJqJUn5jcrbBp64dybn2lSZLjwWiOuRu/15XO8CIHYES7qOpXLcobdc
88NZgKovF2/U+kt5ajCwiwSsps+F
-----END CERTIFICATE-----
";

    /// A server that agrees to TLS, then hangs up before the handshake: far
    /// enough for the driver to build its TLS settings from the root
    /// certificate.
    async fn hang_up_after_accepting_tls() -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut ssl_request = [0u8; 8];
                if socket.read_exact(&mut ssl_request).await.is_ok() {
                    let _ = socket.write_all(b"S").await;
                }
            }
        });
        port
    }

    #[tokio::test]
    async fn a_verified_tls_connection_fails_instead_of_panicking() {
        // Without a crypto provider, verify-ca's TLS settings panic ("Could
        // not automatically determine the process-level CryptoProvider").
        // With one, the hang-up is an ordinary error. verify-full is here so
        // neither mode can start to panic unseen.
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, TEST_ROOT_CERT).unwrap();
        let port = hang_up_after_accepting_tls().await;
        for sslmode in ["verify-ca", "verify-full"] {
            let uri = format!(
                "postgres://hot_owner:x@127.0.0.1:{port}/hot?sslmode={sslmode}&sslrootcert={}",
                ca.display()
            );
            let conf = crate::val!({"db": {"uri": uri.clone(), "migration-uri": uri.clone()}});
            assert!(create_db_pool(&conf).await.is_err(), "{sslmode}: pool");
            assert!(
                migration_state(&conf).await.is_err(),
                "{sslmode}: migration state"
            );
            assert!(
                run_migrations(&conf).await.is_err(),
                "{sslmode}: migrations"
            );
        }
    }

    #[tokio::test]
    async fn migration_state_refuses_a_migration_uri_naming_another_database() {
        // This fails before connecting, so nothing here reaches a server.
        let conf = crate::val!({"db": {
            "uri": "postgres://hot_runtime@127.0.0.1:1/hot",
            "migration-uri": "postgres://hot_owner@127.0.0.1:1/staging"
        }});
        let error = migration_state(&conf).await.err().unwrap().to_string();
        assert!(error.contains("same database"), "{error}");
    }

    #[tokio::test]
    async fn migration_state_refuses_a_login_that_cannot_read_the_ledger() {
        let Ok(uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
            eprintln!("skipping: HOT_TEST_POSTGRES_URI not set");
            return;
        };
        // Its own schema and login: tests of the real schema share this server.
        let name = format!("ledger_{}", Uuid::new_v4().simple());
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&uri)
            .await
            .unwrap();
        let run = async |statement: String| {
            admin.execute(sqlx::AssertSqlSafe(statement)).await.unwrap();
        };
        run(format!("CREATE SCHEMA {name}")).await;
        run(format!(
            "CREATE TABLE {name}._sqlx_migrations AS \
             SELECT 1::bigint AS version, ''::bytea AS checksum, true AS success"
        ))
        .await;
        run(format!("CREATE ROLE {name} LOGIN PASSWORD 'ledger'")).await;

        let mut login = Url::parse(&uri).unwrap();
        login.set_username(&name).unwrap();
        login.set_password(Some("ledger")).unwrap();
        let login = login.to_string();
        let conf = |schema: String| crate::val!({"db": {"uri": login.clone(), "migration-uri": login.clone(), "schema": schema}});

        let no_usage = migration_state(&conf(name.clone())).await;
        // Nothing hides this one: it doesn't exist, so no migration ran there.
        let no_schema = migration_state(&conf(format!("{name}_missing"))).await;
        run(format!("GRANT USAGE ON SCHEMA {name} TO {name}")).await;
        let no_select = migration_state(&conf(name.clone())).await;
        run(format!("GRANT SELECT ON {name}._sqlx_migrations TO {name}")).await;
        let readable = migration_state(&conf(name.clone())).await;
        run(format!("DROP SCHEMA {name} CASCADE")).await;
        run(format!("DROP ROLE {name}")).await;

        let error = no_usage
            .expect_err("no USAGE must not read as no ledger")
            .to_string();
        assert!(
            error.contains(&format!("no USAGE on schema '{name}'")),
            "{error}"
        );
        let nothing = no_schema.unwrap().unwrap();
        assert!(
            nothing.applied.is_empty() && nothing.modified.is_empty(),
            "{nothing:?}"
        );
        assert!(!nothing.pending.is_empty(), "{nothing:?}");
        let error = no_select.expect_err("no SELECT must not read as no ledger");
        assert!(error.to_string().contains("permission denied"), "{error}");
        // The row's checksum isn't this release's, which still counts as read.
        assert_eq!(readable.unwrap().unwrap().modified, vec![1]);
    }

    #[tokio::test]
    async fn sqlite_local_identity_has_no_password() {
        let db = test_db().await;
        insert_default_data(&db).await.unwrap();
        let local = User::get_user_by_email(&db, "local@hot.dev").await.unwrap();
        assert!(matches!(
            UserAuth::get_user_auth(&db, &local.user_id, "email_password").await,
            Err(UserError::Database(sqlx::Error::RowNotFound))
        ));
    }

    #[tokio::test]
    async fn postgres_local_identity_has_no_password() {
        let Ok(uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
            eprintln!("skipping: HOT_TEST_POSTGRES_URI not set");
            return;
        };
        let conf = crate::val!({"uri": uri, "schema": "hot", "rls": {"enforce": false}});
        run_migrations(&conf).await.unwrap();
        let pool = create_db_pool(&conf).await.unwrap();
        let db = pool.with_scope(DatabaseScope::Bootstrap(BootstrapOperation::Onboarding));
        if User::get_user_by_email(&db, "local@hot.dev").await.is_err() {
            insert_default_data(&db).await.unwrap();
        }
        let local = User::get_user_by_email(&db, "local@hot.dev").await.unwrap();
        assert!(matches!(
            UserAuth::get_user_auth(&db, &local.user_id, "email_password").await,
            Err(UserError::Database(sqlx::Error::RowNotFound))
        ));
    }

    // ========================================================================
    // merge_sends_into_meta tests
    // ========================================================================

    #[test]
    fn test_merge_sends_both_empty() {
        let result = merge_sends_into_meta(None, &[]);
        assert!(result.is_none());
    }

    #[test]
    fn test_merge_sends_meta_none_with_static() {
        let result = merge_sends_into_meta(None, &["event-a".to_string(), "event-b".to_string()]);
        let obj = result.unwrap();
        let sends = obj.get("sends").unwrap().as_array().unwrap();
        assert_eq!(sends.len(), 2);
        assert_eq!(sends[0].as_str().unwrap(), "event-a");
        assert_eq!(sends[1].as_str().unwrap(), "event-b");
    }

    #[test]
    fn test_merge_sends_existing_manual_no_static() {
        let meta = serde_json::json!({"on-event": "order:created", "sends": ["email:send"]});
        let result = merge_sends_into_meta(Some(meta), &[]);
        let obj = result.unwrap();
        let sends = obj.get("sends").unwrap().as_array().unwrap();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].as_str().unwrap(), "email:send");
        assert_eq!(
            obj.get("on-event").unwrap().as_str().unwrap(),
            "order:created"
        );
    }

    #[test]
    fn test_merge_sends_union_dedup() {
        let meta = serde_json::json!({"sends": ["event-a", "event-b"]});
        let result =
            merge_sends_into_meta(Some(meta), &["event-b".to_string(), "event-c".to_string()]);
        let obj = result.unwrap();
        let sends = obj.get("sends").unwrap().as_array().unwrap();
        assert_eq!(sends.len(), 3);
        assert_eq!(sends[0].as_str().unwrap(), "event-a");
        assert_eq!(sends[1].as_str().unwrap(), "event-b");
        assert_eq!(sends[2].as_str().unwrap(), "event-c");
    }

    #[test]
    fn test_merge_sends_rich_objects_preserved() {
        let meta = serde_json::json!({
            "sends": [{"event": "email:send", "doc": "Send welcome email"}]
        });
        let result = merge_sends_into_meta(
            Some(meta),
            &["email:send".to_string(), "audit:log".to_string()],
        );
        let obj = result.unwrap();
        let sends = obj.get("sends").unwrap().as_array().unwrap();
        assert_eq!(sends.len(), 2);
        assert!(sends[0].is_object(), "Rich object should be preserved");
        assert_eq!(
            sends[0].get("event").unwrap().as_str().unwrap(),
            "email:send"
        );
        assert_eq!(sends[1].as_str().unwrap(), "audit:log");
    }

    #[test]
    fn test_merge_sends_single_string_sends() {
        let meta = serde_json::json!({"sends": "single-event"});
        let result = merge_sends_into_meta(Some(meta), &["another-event".to_string()]);
        let obj = result.unwrap();
        let sends = obj.get("sends").unwrap().as_array().unwrap();
        assert_eq!(sends.len(), 2);
        assert_eq!(sends[0].as_str().unwrap(), "single-event");
        assert_eq!(sends[1].as_str().unwrap(), "another-event");
    }

    #[test]
    fn test_merge_sends_preserves_other_meta_keys() {
        let meta = serde_json::json!({
            "on-event": "user:created",
            "retry": 3,
            "sends": ["email:send"]
        });
        let result = merge_sends_into_meta(Some(meta), &["audit:log".to_string()]);
        let obj = result.unwrap();
        assert_eq!(
            obj.get("on-event").unwrap().as_str().unwrap(),
            "user:created"
        );
        assert_eq!(obj.get("retry").unwrap().as_i64().unwrap(), 3);
        let sends = obj.get("sends").unwrap().as_array().unwrap();
        assert_eq!(sends.len(), 2);
    }

    #[test]
    fn test_merge_sends_meta_not_object_passthrough() {
        let meta = serde_json::json!("just a string");
        let result = merge_sends_into_meta(Some(meta.clone()), &["event-a".to_string()]);
        assert_eq!(result.unwrap(), meta);
    }

    #[test]
    fn test_merge_sends_no_sends_key_no_static() {
        let meta = serde_json::json!({"on-event": "user:created"});
        let result = merge_sends_into_meta(Some(meta.clone()), &[]);
        assert_eq!(result.unwrap(), meta, "Should return meta unchanged");
    }

    #[test]
    fn test_merge_sends_empty_static_with_existing_sends_preserved() {
        let meta = serde_json::json!({"sends": ["keep-me"]});
        let result = merge_sends_into_meta(Some(meta), &[]);
        let obj = result.unwrap();
        let sends = obj.get("sends").unwrap().as_array().unwrap();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].as_str().unwrap(), "keep-me");
    }

    #[tokio::test]
    async fn sqlite_migration_state_refuses_a_database_another_hot_migrated() {
        let directory = tempfile::tempdir().unwrap();
        let uri = format!("sqlite:{}", directory.path().join("hot.db").display());
        run_migrations(&crate::val!({"uri": uri.clone()}))
            .await
            .unwrap();
        let state = sqlite_migration_state(&uri).await.unwrap();
        assert!(
            state.pending.is_empty() && state.conflict().is_none(),
            "{state:?}"
        );
        assert!(pending_sqlite_migrations(&uri).await.unwrap().is_empty());

        let pool = sqlx::SqlitePool::connect(&uri).await.unwrap();
        sqlx::query("INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time) VALUES(999,'future',1,x'00',0)")
            .execute(&pool)
            .await
            .unwrap();
        let newer = pending_sqlite_migrations(&uri)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            newer.contains("newer Hot release") && newer.contains("999"),
            "{newer}"
        );
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version=999")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE _sqlx_migrations SET checksum=x'00' WHERE version=2")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        let state = sqlite_migration_state(&uri).await.unwrap();
        assert_eq!(state.modified, vec![2]);
        let modified = pending_sqlite_migrations(&uri)
            .await
            .unwrap_err()
            .to_string();
        assert!(modified.contains("Don't delete"), "{modified}");
    }

    #[tokio::test]
    async fn sqlite_upgrades_keep_a_copy_of_the_database_from_before() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hot.db");
        let uri = format!("sqlite:{}", path.display());
        let mut migrator =
            sqlx::migrate::Migrator::new(DatabaseType::Sqlite.migration_dir().unwrap())
                .await
                .unwrap();
        let latest = migrator.iter().map(|m| m.version).max().unwrap();
        migrator.migrations.to_mut().retain(|m| m.version < latest);
        let pool = sqlx::SqlitePool::connect(&format!("{uri}?mode=rwc"))
            .await
            .unwrap();
        migrator.run(&pool).await.unwrap();
        pool.close().await;

        run_migrations(&crate::val!({"uri": uri.clone()}))
            .await
            .unwrap();
        let backup = format!("sqlite:{}.pre-migrate.bak", path.display());
        assert_eq!(
            sqlite_migration_state(&backup).await.unwrap().pending,
            vec![latest]
        );
        assert!(
            sqlite_migration_state(&uri)
                .await
                .unwrap()
                .pending
                .is_empty()
        );
    }

    /// Several `hot` processes started at once in a project whose database is
    /// behind all migrate it. Each must succeed, and the copy kept must be the
    /// database from before the first of them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn sqlite_migrators_started_together_take_turns() {
        const SHIPPED: i64 = 7;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hot.db");
        let uri = format!("sqlite:{}", path.display());
        let mut migrator =
            sqlx::migrate::Migrator::new(DatabaseType::Sqlite.migration_dir().unwrap())
                .await
                .unwrap();
        let newer = migrator
            .iter()
            .map(|m| m.version)
            .filter(|version| *version > SHIPPED)
            .collect::<Vec<_>>();
        migrator
            .migrations
            .to_mut()
            .retain(|m| m.version <= SHIPPED);
        let pool = sqlx::SqlitePool::connect(&format!("{uri}?mode=rwc"))
            .await
            .unwrap();
        migrator.run(&pool).await.unwrap();
        pool.close().await;

        let started = (0..8)
            .map(|_| {
                let conf = crate::val!({"uri": uri.clone()});
                tokio::spawn(async move { run_migrations(&conf).await })
            })
            .collect::<Vec<_>>();
        for migrating in started {
            migrating.await.unwrap().unwrap();
        }
        let backup = format!("sqlite:{}.pre-migrate.bak", path.display());
        assert_eq!(
            sqlite_migration_state(&backup).await.unwrap().pending,
            newer
        );
        assert!(
            sqlite_migration_state(&uri)
                .await
                .unwrap()
                .pending
                .is_empty()
        );
    }

    #[test]
    fn test_unparseable_uris_never_show_a_password() {
        let bom = "\u{feff}postgres://hot:s3cret@db.internal:5432/hot";
        assert_eq!(
            redact_password(bom),
            "\u{feff}postgres://***@db.internal:5432/hot"
        );
        assert!(!redact_password("postgress://hot:s3cret@db/hot").contains("s3cret"));
        assert!(!redact_password("hot:s3cret@db/hot").contains("s3cret"));
        for uri in [bom, "postgress://hot:s3cret@db/hot"] {
            let error = DatabaseType::from_uri(uri).unwrap_err().to_string();
            assert!(!error.contains("s3cret"), "{error}");
        }
        assert!(
            DatabaseType::from_uri(bom)
                .unwrap_err()
                .to_string()
                .contains("\\u{feff}postgres"),
            "an invisible character in the scheme is shown escaped"
        );
    }

    #[test]
    fn test_redact_password() {
        assert_eq!(
            redact_password("postgres://user:password@localhost/db"),
            "postgres://user:***@localhost/db"
        );
        assert_eq!(redact_password("sqlite:./test.db"), "sqlite:./test.db");
    }

    #[test]
    fn test_database_type_from_uri() {
        assert!(matches!(
            DatabaseType::from_uri("sqlite:./test.db"),
            Ok(DatabaseType::Sqlite)
        ));
        assert!(matches!(
            DatabaseType::from_uri("postgres://localhost/db"),
            Ok(DatabaseType::Postgres)
        ));
        assert!(matches!(
            DatabaseType::from_uri("postgresql://localhost/db"),
            Ok(DatabaseType::Postgres)
        ));
        assert!(DatabaseType::from_uri("mysql://localhost/db").is_err());
    }

    /// Run all SQLite migrations against a fresh in-memory database.
    ///
    /// Catches invalid SQL, missing table references, bad foreign keys, and
    /// syntax errors before migration files are released.
    #[tokio::test]
    async fn test_sqlite_migrations_apply_cleanly() {
        let migration_path = crate::resources::get_migration_path("sqlite")
            .expect("SQLite migration path should resolve");

        assert!(
            migration_path.exists(),
            "Migration directory must exist: {}",
            migration_path.display()
        );

        use sqlx::sqlite::SqlitePoolOptions;
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .after_connect(|conn, _meta| {
                Box::pin(async move {
                    use sqlx::Executor;
                    conn.execute("PRAGMA foreign_keys = ON;").await?;
                    Ok(())
                })
            })
            .connect("sqlite::memory:")
            .await
            .expect("Failed to create in-memory SQLite database");

        let migrator = sqlx::migrate::Migrator::new(migration_path)
            .await
            .expect("Failed to load migrations");

        migrator
            .run(&db)
            .await
            .expect("All SQLite migrations should apply cleanly to a fresh database");

        // Verify the database has tables (migrations actually created something)
        let row: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE '_sqlx%'",
        )
        .fetch_one(&db)
        .await
        .expect("Should be able to query sqlite_master");

        assert!(
            row.0 > 0,
            "Migrations should create at least one table, found {}",
            row.0
        );

        db.close().await;
    }

    // ========================================================================
    // translate_migrate_error tests
    // ========================================================================

    #[test]
    fn test_translate_migrate_error_adds_sqlite_hint() {
        let err = sqlx::migrate::MigrateError::VersionMissing(2);
        let translated = translate_migrate_error(&DatabaseType::Sqlite, err, None, None);
        let msg = translated.to_string();
        assert!(msg.contains("migration 2"), "preserves original wording");
        assert!(msg.contains("hot db port-v1-to-v2"), "got: {msg}");
        assert!(msg.contains(".hot/db/hot.sqlite.db"), "got: {msg}");
        assert!(msg.contains("hot.dev/docs/migrations"), "got: {msg}");
    }

    #[test]
    fn test_translate_migrate_error_adds_postgres_hint() {
        let err = sqlx::migrate::MigrateError::VersionMismatch(5);
        let translated = translate_migrate_error(&DatabaseType::Postgres, err, None, None);
        let msg = translated.to_string();
        assert!(msg.contains("fresh Postgres"), "got: {msg}");
        assert!(
            !msg.contains(".hot/db/hot.sqlite.db"),
            "postgres hint must not mention sqlite path"
        );
        assert!(
            !msg.contains("hot db port-v1-to-v2"),
            "postgres has no port command; do not advertise it"
        );
    }

    #[test]
    fn test_translate_migrate_error_names_a_newer_database() {
        let err = sqlx::migrate::MigrateError::VersionMissing(15);
        let msg = translate_migrate_error(&DatabaseType::Sqlite, err, Some(14), None).to_string();
        assert!(msg.contains("newer Hot release"), "got: {msg}");
        assert!(msg.contains("Don't delete"), "got: {msg}");
        assert!(!msg.contains("port-v1-to-v2"), "not a 1.x database: {msg}");
    }

    #[test]
    fn test_translate_migrate_error_spares_a_hot2_database() {
        let err = sqlx::migrate::MigrateError::VersionMismatch(19);
        let msg =
            translate_migrate_error(&DatabaseType::Postgres, err, Some(22), Some(true)).to_string();
        assert!(msg.contains("Don't delete"), "got: {msg}");
        assert!(
            !msg.contains("Hot 1.x"),
            "a Hot 2+ ledger is not a 1.x database: {msg}"
        );
        assert!(!msg.contains("fresh Postgres"), "got: {msg}");
    }

    #[test]
    fn test_translate_migrate_error_passes_through_unrelated() {
        let inner = sqlx::Error::RowNotFound;
        let err = sqlx::migrate::MigrateError::Execute(inner);
        let translated = translate_migrate_error(&DatabaseType::Sqlite, err, None, None);
        let msg = translated.to_string();
        assert!(
            !msg.contains("hot.dev/docs/migrations"),
            "no v1→v2 hint for unrelated migration errors"
        );
    }

    /// Verify all SQLite migration files are valid SQL by checking they parse.
    /// Also ensures migration files are numbered sequentially without gaps.
    #[test]
    fn test_sqlite_migration_files_sequential() {
        let migration_path = crate::resources::get_migration_path("sqlite")
            .expect("SQLite migration path should resolve");

        let mut files: Vec<String> = std::fs::read_dir(&migration_path)
            .expect("Should be able to read migration directory")
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let name = entry.file_name().to_string_lossy().to_string();
                if name.ends_with(".sql") {
                    Some(name)
                } else {
                    None
                }
            })
            .collect();

        files.sort();
        assert!(!files.is_empty(), "Should have at least one migration file");

        // Verify sequential numbering
        for (i, file) in files.iter().enumerate() {
            let expected_prefix = format!("{:03}_", i + 1);
            assert!(
                file.starts_with(&expected_prefix),
                "Migration file '{}' should start with '{}' (sequential order)",
                file,
                expected_prefix
            );
        }
    }

    // ========================================================================
    // Postgres pool tuning & after_connect SQL builder tests
    // ========================================================================

    #[test]
    fn postgres_after_connect_sql_merges_settings_with_jit_off_and_on() {
        let with_jit_off = build_postgres_after_connect_sql("hot", 30_000, 5_000, false).unwrap();
        assert_eq!(
            with_jit_off,
            "SET search_path = \"hot\", \"public\"; \
             SET statement_timeout = 30000; \
             SET lock_timeout = 5000; \
             SET jit = off"
        );

        let with_jit_on = build_postgres_after_connect_sql("hot", 30_000, 5_000, true).unwrap();
        assert_eq!(
            with_jit_on,
            "SET search_path = \"hot\", \"public\"; \
             SET statement_timeout = 30000; \
             SET lock_timeout = 5000"
        );

        // Negative and out-of-range timeouts clamp safely to PostgreSQL's 0..=i32::MAX range.
        let clamped = build_postgres_after_connect_sql("hot", -50, i64::MAX, false).unwrap();
        assert_eq!(
            clamped,
            format!(
                "SET search_path = \"hot\", \"public\"; \
                 SET statement_timeout = 0; \
                 SET lock_timeout = {}; \
                 SET jit = off",
                i32::MAX
            )
        );
    }

    #[test]
    fn postgres_after_connect_sql_validates_and_quotes_schema() {
        let max_len_schema = "a".repeat(63);
        for valid in ["hot", "public", "_app_v2", "my_schema_1", &max_len_schema] {
            let sql = build_postgres_after_connect_sql(valid, 10_000, 2_000, true).unwrap();
            assert!(
                sql.starts_with(&format!("SET search_path = \"{valid}\", \"public\";")),
                "unexpected SQL for valid schema {valid:?}: {sql}"
            );
        }

        let too_long = "a".repeat(64);
        for invalid in [
            "",
            &too_long,
            "HOT",
            "MySchema_1",
            "123abc",
            "$user",
            "hot-dev",
            "hot public",
            "hot, pg_catalog",
            "hot'; DROP TABLE org; --",
            "hot\"; DROP TABLE org; --",
            "hot\0",
            "hot\nSET role = postgres",
        ] {
            let err = build_postgres_after_connect_sql(invalid, 30_000, 5_000, false)
                .expect_err(&format!("expected schema {invalid:?} to be rejected"));
            assert!(
                matches!(
                    err,
                    DatabaseError::Connection(sqlx::Error::Configuration(_))
                ),
                "expected configuration error for {invalid:?}, got: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn postgres_create_db_pool_rejects_invalid_schema_before_connecting() {
        let conf = crate::val!({
            "db": {
                "uri": "postgres://hot_runtime:x@127.0.0.1:1/hot",
                "schema": "hot\"; DROP TABLE org; --",
                "rls": {"enforce": false},
            }
        });
        let err = create_db_pool(&conf)
            .await
            .err()
            .expect("invalid schema must fail before connecting");
        assert!(
            matches!(
                err,
                DatabaseError::Connection(sqlx::Error::Configuration(_))
            ),
            "expected configuration error, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn postgres_migration_paths_reject_invalid_schema_before_connecting() {
        for bad_schema in ["MySchema", "hot\"; DROP TABLE org; --"] {
            let conf = crate::val!({
                "db": {
                    "uri": "postgres://hot_runtime:x@127.0.0.1:1/hot",
                    "migration-uri": "postgres://hot_owner:x@127.0.0.1:1/hot",
                    "schema": bad_schema,
                }
            });
            let state_err = migration_state(&conf)
                .await
                .expect_err("migration_state must reject invalid schema before connecting");
            assert!(
                matches!(
                    state_err,
                    DatabaseError::Connection(sqlx::Error::Configuration(_))
                ),
                "expected configuration error from migration_state for {bad_schema:?}, got: {state_err:?}"
            );

            let migrate_err = run_migrations(&conf)
                .await
                .expect_err("run_migrations must reject invalid schema before connecting");
            assert!(
                matches!(
                    migrate_err,
                    DatabaseError::Connection(sqlx::Error::Configuration(_))
                ),
                "expected configuration error from run_migrations for {bad_schema:?}, got: {migrate_err:?}"
            );
        }
    }

    #[test]
    fn postgres_resolved_conf_includes_default_and_overrides_pool_sizing() {
        let defaults = get_resolved_conf(Val::map_empty());
        assert_eq!(defaults.get_int("min-connections"), 2);
        assert_eq!(defaults.get_str("max-connections"), "auto");
        assert_eq!(defaults.get_int("reserved-connections"), 4);
        assert_eq!(
            crate::runtime_budget::derive_postgres_pool_connections(&defaults),
            10
        );

        // Resolved db_conf (as passed by hot_api and hot_app) preserves
        // explicit max-connections, min-connections, and reserved-connections.
        let explicit = get_resolved_conf(crate::val!({
            "db": {
                "min-connections": 0i64,
                "max-connections": 40i64,
                "reserved-connections": 8i64,
            }
        }));
        assert_eq!(explicit.get_int("min-connections"), 0);
        assert_eq!(explicit.get_int("max-connections"), 40);
        assert_eq!(explicit.get_int("reserved-connections"), 8);
        let max_conns = crate::runtime_budget::derive_postgres_pool_connections(&explicit);
        assert_eq!(max_conns, 40);
        assert_eq!(
            crate::runtime_budget::derive_postgres_pool_min_connections(&explicit, max_conns),
            0
        );
    }

    #[test]
    fn postgres_idle_ping_threshold_stays_below_idle_timeout() {
        const {
            assert!(POSTGRES_IDLE_PING_THRESHOLD.as_secs() < POSTGRES_IDLE_TIMEOUT.as_secs());
            assert!(POSTGRES_IDLE_TIMEOUT.as_secs() < POSTGRES_MAX_LIFETIME.as_secs());
        }
    }

    #[tokio::test]
    async fn postgres_pool_applies_merged_after_connect_and_min_connections() {
        let Ok(uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
            eprintln!("skipping: HOT_TEST_POSTGRES_URI not set");
            return;
        };
        let conf = crate::val!({
            "uri": uri,
            "schema": "hot",
            "rls": {"enforce": false},
            "statement-timeout-ms": 12_345i64,
            "lock-timeout-ms": 2_345i64,
            "jit": false,
            "min-connections": 2i64,
        });
        let DatabasePool::Postgres(pool) = create_db_pool(&conf).await.unwrap() else {
            panic!("expected Postgres pool");
        };
        assert!(
            pool.size() >= 2,
            "expected at least 2 warm connections, got {}",
            pool.size()
        );
        let health = pool.with_scope(DatabaseScope::Bootstrap(BootstrapOperation::Health));
        let (search_path, stmt_timeout, lock_timeout, jit): (String, String, String, String) =
            sqlx::query_as(
                "SELECT current_setting('search_path'), \
                        current_setting('statement_timeout'), \
                        current_setting('lock_timeout'), \
                        current_setting('jit')",
            )
            .fetch_one(&health)
            .await
            .unwrap();
        assert!(search_path.contains("hot"), "search_path={search_path}");
        assert!(search_path.contains("public"), "search_path={search_path}");
        assert_eq!(stmt_timeout, "12345ms");
        assert_eq!(lock_timeout, "2345ms");
        assert_eq!(jit, "off");
        pool.close().await;
    }
}
