use chrono::{DateTime, Utc};
use sqlx::FromRow;
use std::sync::LazyLock;
use thiserror::Error;
use uuid::Uuid;

use super::entity_cache::EntityCache;

static BUILD_CACHE: LazyLock<EntityCache<Uuid, Build>> = LazyLock::new(|| EntityCache::new(2_000));

type ManifestVersions = (Option<String>, Option<String>);

/// The event each activation publishes to its environment, once the build is live.
pub const BUILD_ACTIVATED_EVENT: &str = "hot:deploy:activated";

/// What an activation's event says, read before its transaction starts.
struct ActivationEventSource {
    build_id: Uuid,
    env_id: Uuid,
    org_id: Uuid,
    project_name: String,
    user_id: Uuid,
}

/// An activation's event, written in the activation's transaction so it exists
/// exactly when the build went live. Its lease has already ended, so the
/// scheduler's outbox sweep enqueues it.
struct ActivationEvent {
    event_id: Uuid,
    stream_id: Uuid,
    env_id: Uuid,
    user_id: Uuid,
    event_time: DateTime<Utc>,
    data: serde_json::Value,
    payload: serde_json::Value,
}

impl ActivationEventSource {
    async fn load(
        db: &crate::db::DatabasePool,
        build: &Build,
        env_id: Uuid,
        user_id: Uuid,
    ) -> Result<Self, BuildError> {
        let project = crate::db::Project::get_project(db, &build.project_id)
            .await
            .map_err(activation_event_error)?;
        let env = crate::db::Env::get_env(db, &env_id)
            .await
            .map_err(activation_event_error)?;
        Ok(Self {
            build_id: build.build_id,
            env_id,
            org_id: env.org_id,
            project_name: project.name,
            user_id,
        })
    }

    fn event(&self, schedules: CarriedSchedules) -> Result<ActivationEvent, BuildError> {
        use crate::lang::event::{Event, ExecutionContext, queue::durable_event_message};
        // Addressed to no project: like any event, it reaches every handler
        // for its type in the environment, which can filter on `project`.
        let stream_id = Uuid::now_v7();
        let event = Event::new_with_project(
            self.env_id,
            stream_id,
            BUILD_ACTIVATED_EVENT.to_string(),
            crate::val!({
                "project": self.project_name.clone(),
                "build-id": self.build_id.to_string(),
                "carried-schedules": schedules.carried as i64,
                "cancelled-schedules": schedules.cancelled as i64,
            }),
            None,
            None,
        );
        let context = ExecutionContext::new(
            Uuid::now_v7(),
            stream_id,
            crate::db::run::RunType::Event.as_id(),
            Some(self.env_id),
            Some(self.user_id),
            Some(self.org_id),
            None,
        );
        let data = serde_json::Value::from(&event.event_data);
        let (event_id, event_time) = (event.event_id, event.event_time);
        let message = durable_event_message("hot:event", &context, event);
        let payload = serde_json::to_value(&message)
            .map_err(|error| BuildError::Database(sqlx::Error::Protocol(error.to_string())))?;
        Ok(ActivationEvent {
            event_id,
            stream_id,
            env_id: self.env_id,
            user_id: self.user_id,
            event_time,
            data,
            payload,
        })
    }

    fn log_schedules(&self, schedules: CarriedSchedules) {
        if schedules.carried > 0 || schedules.cancelled > 0 {
            tracing::info!(
                "hot.dev: deploy of build {} ({}) carried {} dynamic schedule(s) from the build it replaced, and cancelled {} identical to one on the deployed build",
                self.build_id,
                self.project_name,
                schedules.carried,
                schedules.cancelled
            );
        }
    }
}

/// What an activation did with the active dynamic schedules of the build it
/// replaced.
#[derive(Clone, Copy, Debug, Default)]
struct CarriedSchedules {
    /// Moved to the activated build, or armed there again as an identical
    /// schedule it already held.
    carried: u64,
    /// Cancelled because an identical schedule is on the activated build.
    cancelled: u64,
}

/// The reason a carried schedule records when it merges with an identical
/// one on the activated build.
const MERGED_SCHEDULE_REASON: &str = "an identical schedule is on the deployed build";

// SQL fragments the carry statements share, as literals for `concat!`. `$1`
// is the activated build and `$2` the build it replaces.
macro_rules! pg_carried {
    () => {
        "schedule.active AND schedule.value IS NOT NULL AND schedule.build_id = $2"
    };
}

macro_rules! pg_same_call {
    () => {
        "o.ns = schedule.ns AND o.var = schedule.var AND o.cron = schedule.cron AND o.value::text = schedule.value::text"
    };
}

macro_rules! sqlite_carried {
    () => {
        "schedule.active = 1 AND schedule.value IS NOT NULL AND schedule.build_id = ?2"
    };
}

macro_rules! sqlite_same_call {
    () => {
        "o.ns = schedule.ns AND o.var = schedule.var AND o.cron = schedule.cron AND o.value = schedule.value"
    };
}

/// Carry the active dynamic schedules of the build an activation replaces to
/// the activated build, in the activation's transaction. A dynamic schedule
/// calls a function by name with stored args, so the new build runs it: when
/// the args no longer fit the function, its run fails and says so, and when
/// the build no longer defines the function, the schedule is cancelled as it
/// fires (`::hot::schedule/retire`).
///
/// Only the replaced build's schedules can fire, so only they are carried.
/// Schedules still marked active on older builds, as deployments before Hot
/// 3.0.5 left them, stay where they are and never fire, as before.
///
/// `(build, function, timing, args)` is unique across active and inactive
/// schedules, and arming an identical schedule again reuses its row unless it
/// is a one-time schedule that already ran. Carrying follows that rule, so a
/// rollback to a build that already holds an identical schedule never fails:
/// that schedule is armed again, and the carried one is cancelled in its
/// favour.
async fn carry_dynamic_schedules_postgres(
    tx: &mut sqlx::PgConnection,
    build_id: &Uuid,
    replaced: Option<Uuid>,
) -> Result<CarriedSchedules, BuildError> {
    let Some(replaced) = replaced else {
        return Ok(CarriedSchedules::default());
    };
    if replaced == *build_id {
        return Ok(CarriedSchedules::default());
    }
    let rearmed = sqlx::query(concat!(
        "UPDATE schedule SET active = true, deactivated_at = NULL, meta = NULLIF(meta - 'deactivation-reason', '{}'::jsonb) \
         WHERE schedule.build_id = $1 AND NOT schedule.active AND schedule.value IS NOT NULL \
         AND NOT (schedule.cron LIKE '@at:%' AND EXISTS (SELECT 1 FROM schedule_log l WHERE l.schedule_id = schedule.schedule_id)) \
         AND EXISTS (SELECT 1 FROM schedule o WHERE o.active AND o.value IS NOT NULL AND o.build_id = $2 AND ",
        pg_same_call!(),
        ")"
    ))
    .bind(build_id)
    .bind(replaced)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    // Only merge against an *active* matching schedule on the target build.
    // Any non-spent inactive row was already re-armed above; any remaining
    // inactive matching row is a spent one-time `@at:` schedule that must not
    // cancel the replaced build's pending `@at:` schedule.
    let merged = sqlx::query(concat!(
        "UPDATE schedule SET active = false, deactivated_at = NOW(), meta = COALESCE(meta, '{}'::jsonb) || $3 WHERE ",
        pg_carried!(),
        " AND EXISTS (SELECT 1 FROM schedule o WHERE o.build_id = $1 AND o.active AND ",
        pg_same_call!(),
        ")"
    ))
    .bind(build_id)
    .bind(replaced)
    .bind(serde_json::json!({ "deactivation-reason": MERGED_SCHEDULE_REASON }))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    // If the target build holds a spent inactive `@at:` row with the same
    // (ns, var, cron, value) as an active carried row on `replaced` (e.g. on
    // rollback), temporarily tag its cron so moving the pending row to `$1`
    // does not violate `idx_schedule_unique_call`, then swap the spent row
    // onto `$2` with its original cron and `schedule_log` history intact.
    let parked = sqlx::query(concat!(
        "UPDATE schedule SET cron = '@swap:' || schedule.schedule_id::text || ':' || schedule.cron \
         WHERE schedule.build_id = $1 AND NOT schedule.active AND schedule.value IS NOT NULL \
         AND schedule.cron LIKE '@at:%' \
         AND EXISTS (SELECT 1 FROM schedule o WHERE o.active AND o.value IS NOT NULL AND o.build_id = $2 AND ",
        pg_same_call!(),
        ")"
    ))
    .bind(build_id)
    .bind(replaced)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let moved = sqlx::query(concat!(
        "UPDATE schedule SET build_id = $1 WHERE ",
        pg_carried!()
    ))
    .bind(build_id)
    .bind(replaced)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if parked > 0 {
        sqlx::query(
            "UPDATE schedule SET build_id = $2, \
             cron = substr(cron, length('@swap:' || schedule_id::text || ':') + 1) \
             WHERE build_id = $1 AND cron LIKE '@swap:' || schedule_id::text || ':%'",
        )
        .bind(build_id)
        .bind(replaced)
        .execute(&mut *tx)
        .await?;
    }
    Ok(CarriedSchedules {
        carried: moved + rearmed,
        cancelled: merged,
    })
}

/// [`carry_dynamic_schedules_postgres`] on SQLite.
async fn carry_dynamic_schedules_sqlite(
    tx: &mut sqlx::SqliteConnection,
    build_id: &Uuid,
    replaced: Option<Uuid>,
) -> Result<CarriedSchedules, BuildError> {
    let Some(replaced) = replaced else {
        return Ok(CarriedSchedules::default());
    };
    if replaced == *build_id {
        return Ok(CarriedSchedules::default());
    }
    let rearmed = sqlx::query(concat!(
        "UPDATE schedule SET active = 1, deactivated_at = NULL, meta = NULLIF(json_remove(meta, '$.deactivation-reason'), '{}') \
         WHERE schedule.build_id = ?1 AND schedule.active = 0 AND schedule.value IS NOT NULL \
         AND NOT (schedule.cron LIKE '@at:%' AND EXISTS (SELECT 1 FROM schedule_log l WHERE l.schedule_id = schedule.schedule_id)) \
         AND EXISTS (SELECT 1 FROM schedule o WHERE o.active = 1 AND o.value IS NOT NULL AND o.build_id = ?2 AND ",
        sqlite_same_call!(),
        ")"
    ))
    .bind(build_id)
    .bind(replaced)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let merged = sqlx::query(concat!(
        "UPDATE schedule SET active = 0, deactivated_at = CURRENT_TIMESTAMP, meta = json_set(COALESCE(meta, '{}'), '$.deactivation-reason', ?3) WHERE ",
        sqlite_carried!(),
        " AND EXISTS (SELECT 1 FROM schedule o WHERE o.build_id = ?1 AND o.active = 1 AND ",
        sqlite_same_call!(),
        ")"
    ))
    .bind(build_id)
    .bind(replaced)
    .bind(MERGED_SCHEDULE_REASON)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let parked = sqlx::query(concat!(
        "UPDATE schedule SET cron = '@swap:' || hex(schedule.schedule_id) || ':' || schedule.cron \
         WHERE schedule.build_id = ?1 AND schedule.active = 0 AND schedule.value IS NOT NULL \
         AND schedule.cron LIKE '@at:%' \
         AND EXISTS (SELECT 1 FROM schedule o WHERE o.active = 1 AND o.value IS NOT NULL AND o.build_id = ?2 AND ",
        sqlite_same_call!(),
        ")"
    ))
    .bind(build_id)
    .bind(replaced)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let moved = sqlx::query(concat!(
        "UPDATE schedule SET build_id = ?1 WHERE ",
        sqlite_carried!()
    ))
    .bind(build_id)
    .bind(replaced)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if parked > 0 {
        sqlx::query(
            "UPDATE schedule SET build_id = ?2, \
             cron = substr(cron, length('@swap:' || hex(schedule_id) || ':') + 1) \
             WHERE build_id = ?1 AND cron LIKE '@swap:' || hex(schedule_id) || ':%'",
        )
        .bind(build_id)
        .bind(replaced)
        .execute(&mut *tx)
        .await?;
    }
    Ok(CarriedSchedules {
        carried: moved + rearmed,
        cancelled: merged,
    })
}

impl ActivationEvent {
    async fn insert_postgres(&self, connection: &mut sqlx::PgConnection) -> Result<(), BuildError> {
        sqlx::query(
            "INSERT INTO stream (stream_id, env_id, started_at, last_activity_at, total_events) VALUES ($1, $2, now(), now(), 1)",
        )
        .bind(self.stream_id)
        .bind(self.env_id)
        .execute(&mut *connection)
        .await?;
        sqlx::query(
            "INSERT INTO event (event_id, env_id, stream_id, event_type, event_data, event_time, created_by_user_id, enqueue_leased_until, enqueue_payload) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(self.event_id)
        .bind(self.env_id)
        .bind(self.stream_id)
        .bind(BUILD_ACTIVATED_EVENT)
        .bind(&self.data)
        .bind(self.event_time)
        .bind(self.user_id)
        .bind(Utc::now())
        .bind(&self.payload)
        .execute(&mut *connection)
        .await?;
        Ok(())
    }

    async fn insert_sqlite(
        &self,
        connection: &mut sqlx::SqliteConnection,
    ) -> Result<(), BuildError> {
        sqlx::query(
            "INSERT INTO stream (stream_id, env_id, started_at, last_activity_at, total_events) VALUES (?, ?, datetime('now'), datetime('now'), 1)",
        )
        .bind(self.stream_id)
        .bind(self.env_id)
        .execute(&mut *connection)
        .await?;
        let now = Utc::now();
        sqlx::query(
            "INSERT INTO event (event_id, env_id, stream_id, event_type, event_data, event_time, created_at, created_by_user_id, enqueue_leased_until, enqueue_payload) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(self.event_id)
        .bind(self.env_id)
        .bind(self.stream_id)
        .bind(BUILD_ACTIVATED_EVENT)
        .bind(self.data.to_string())
        .bind(self.event_time)
        .bind(now)
        .bind(self.user_id)
        .bind(now)
        .bind(self.payload.to_string())
        .execute(&mut *connection)
        .await?;
        Ok(())
    }
}

#[derive(Error, Debug)]
pub enum BuildError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Build admission denied: {0}")]
    Admission(String),
    #[error("Build not found")]
    NotFound,
}

fn activation_event_error(error: impl std::fmt::Display) -> BuildError {
    BuildError::Database(sqlx::Error::Protocol(error.to_string()))
}

/// A schedule cap denies an activation; a database failure during schedule
/// admission doesn't, so callers can retry it instead of failing the build.
fn schedule_admission_error(error: super::schedule::ScheduleError) -> BuildError {
    match error {
        super::schedule::ScheduleError::Database(error) => BuildError::Database(error),
        error => BuildError::Admission(error.to_string()),
    }
}

#[derive(Debug, Clone, FromRow)]
pub struct Build {
    pub build_id: Uuid,
    pub project_id: Uuid,
    pub hash: String,
    pub size: i32,
    pub build_type_id: i16,
    pub build_type: String,
    pub deployed: bool,
    pub active: bool,
    pub created_by_user_id: Uuid,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub updated_by_user_id: Option<Uuid>,
    pub active_toggle_at: Option<DateTime<Utc>>,
    pub active_toggle_by_user_id: Option<Uuid>,
    pub storage_path: Option<String>,
    pub storage_backend: Option<String>,
    pub runtime_status: String,
    pub runtime_ready_at: Option<DateTime<Utc>>,
    pub runtime_error: Option<String>,
    pub deployment_sequence: i64,
    #[sqlx(default)]
    pub engine_version: Option<String>,
    #[sqlx(default)]
    pub hot_std_version: Option<String>,
}

impl Build {
    pub const RUNTIME_STATUS_PENDING: &'static str = "pending";
    pub const RUNTIME_STATUS_LOADING: &'static str = "loading";
    pub const RUNTIME_STATUS_READY: &'static str = "ready";
    pub const RUNTIME_STATUS_FAILED: &'static str = "failed";
    pub const RUNTIME_STATUS_SUPERSEDED: &'static str = "superseded";

    /// The stored error of a build whose deployment never reached the queue.
    pub const DEPLOYMENT_NOT_QUEUED: &'static str =
        "Deployment could not be queued. Try deploying again.";

    pub fn runtime_version_warning(&self) -> Option<crate::version::RuntimeVersionWarning> {
        if !self.is_bundle() {
            return None;
        }

        crate::version::check_runtime_version_compatibility(
            self.engine_version.as_deref(),
            self.hot_std_version.as_deref(),
            crate::version::current_runtime_version(),
        )
        .warning
    }

    pub fn runtime_version_warning_message(&self) -> Option<String> {
        self.runtime_version_warning()
            .map(|warning| warning.message)
    }

    pub fn runtime_version_error_message(&self) -> Option<String> {
        Self::runtime_version_error(
            self.build_type_id,
            self.engine_version.as_deref(),
            self.hot_std_version.as_deref(),
        )
    }

    /// As `runtime_version_error_message`, from a build's columns.
    pub fn runtime_version_error(
        build_type_id: i16,
        engine_version: Option<&str>,
        hot_std_version: Option<&str>,
    ) -> Option<String> {
        if build_type_id != Self::BUILD_TYPE_BUNDLE {
            return None;
        }

        crate::version::check_runtime_version_compatibility(
            engine_version,
            hot_std_version,
            crate::version::current_runtime_version(),
        )
        .error
        .map(|error| format!("Build is incompatible with this Hot runtime: {error}"))
    }

    /// Error message to show for a failed build.
    ///
    /// Prefer the error recorded at failure time (already sanitized on write, so
    /// it reflects what the runtime that processed the build actually observed).
    /// Fall back to a freshly derived version-incompatibility message only when
    /// no error was recorded or when older records have only the generic
    /// manifest-load failure.
    pub fn runtime_display_error_message(&self) -> Option<String> {
        let version_error = self.runtime_version_error_message();
        match self.runtime_error.as_deref() {
            Some("Build manifest data could not be loaded") => {
                version_error.or_else(|| self.runtime_error.clone())
            }
            // Hot 3.0.34 and earlier stored the queue's own error.
            Some(error)
                if error.starts_with("Failed to enqueue deployment message: ")
                    || error.starts_with("Cannot queue the deployment: ") =>
            {
                Some(Self::DEPLOYMENT_NOT_QUEUED.to_string())
            }
            Some(runtime_error) => Some(runtime_error.to_string()),
            None => version_error,
        }
    }

    /// Get build by ID
    pub async fn get_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
    ) -> Result<Build, BuildError> {
        if matches!(db, crate::db::DatabasePool::Sqlite(_))
            && let Some(build) = BUILD_CACHE.get(build_id)
        {
            return Ok(build);
        }

        let build = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence, b.engine_version, b.hot_std_version FROM build b JOIN build_type bt ON b.build_type_id = bt.build_type_id WHERE b.build_id = $1"
                )
                .bind(build_id)
                .fetch_one(pg_pool)
                .await
                .map_err(|e| match e {
                    sqlx::Error::RowNotFound => BuildError::NotFound,
                    _ => {
                        tracing::error!("db error in Build::get_build: {}", e);
                        BuildError::Database(e)
                    }
                })
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence, b.engine_version, b.hot_std_version FROM build b JOIN build_type bt ON b.build_type_id = bt.build_type_id WHERE b.build_id = ?"
                )
                .bind(build_id)
                .fetch_one(sqlite_pool)
                .await
                .map_err(|e| match e {
                    sqlx::Error::RowNotFound => BuildError::NotFound,
                    _ => {
                        tracing::error!("db error in Build::get_build: {}", e);
                        BuildError::Database(e)
                    }
                })
            }
        }?;

        if matches!(db, crate::db::DatabasePool::Sqlite(_)) {
            BUILD_CACHE.insert(*build_id, build.clone());
        }
        Ok(build)
    }

    /// Load a build and its owning project (even if inactive) in a single
    /// scoped PostgreSQL transaction so task setup does not pay two scoped
    /// round trips.
    pub async fn get_build_with_project_including_inactive(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
    ) -> Result<(Build, Option<crate::db::Project>), BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let mut tx = pg_pool.begin().await?;
                let build = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence, b.engine_version, b.hot_std_version FROM build b JOIN build_type bt ON b.build_type_id = bt.build_type_id WHERE b.build_id = $1",
                )
                .bind(build_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| match e {
                    sqlx::Error::RowNotFound => BuildError::NotFound,
                    _ => {
                        tracing::error!("db error in Build::get_build_with_project_including_inactive: {}", e);
                        BuildError::Database(e)
                    }
                })?;
                let project = sqlx::query_as::<_, crate::db::Project>(
                    "SELECT project_id, env_id, name, active, created_by_user_id, created_at, updated_at, updated_by_user_id, active_toggle_at, active_toggle_by_user_id, deployment_sequence FROM project WHERE project_id = $1",
                )
                .bind(build.project_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(BuildError::Database)?;
                tx.commit().await?;
                Ok((build, project))
            }
            crate::db::DatabasePool::Sqlite(_) => {
                let build = Self::get_build(db, build_id).await?;
                let project =
                    match crate::db::Project::get_project_including_inactive(db, &build.project_id)
                        .await
                    {
                        Ok(project) => Some(project),
                        Err(crate::db::ProjectError::NotFound) => None,
                        Err(crate::db::ProjectError::Database(e)) => {
                            return Err(BuildError::Database(e));
                        }
                        Err(e) => {
                            return Err(BuildError::Database(sqlx::Error::Protocol(e.to_string())));
                        }
                    };
                Ok((build, project))
            }
        }
    }

    pub fn invalidate_build_cache(build_id: &Uuid) {
        BUILD_CACHE.invalidate(build_id);
    }

    pub fn invalidate_all_build_cache() {
        BUILD_CACHE.clear();
    }

    fn manifest_version_columns_missing(error: &sqlx::Error) -> bool {
        let sqlx::Error::Database(db_error) = error else {
            return false;
        };
        if db_error.code().as_deref() == Some("42703") {
            return true;
        }
        let message = db_error.message();
        (message.contains("engine_version") || message.contains("hot_std_version"))
            && (message.contains("no such column") || message.contains("does not exist"))
    }

    pub fn manifest_version_metadata_unavailable(error: &BuildError) -> bool {
        matches!(error, BuildError::Database(e) if Self::manifest_version_columns_missing(e))
    }

    /// Best-effort metadata hydration for app/API display paths.
    ///
    /// The broad build fetch methods don't select these columns. The ones
    /// that decide whether this runtime can run a build do: `get_build`,
    /// `get_deployed_build_by_project`, and the runtime warm-up and recovery
    /// queries.
    pub async fn hydrate_manifest_versions(
        db: &crate::db::DatabasePool,
        build: &mut Build,
    ) -> Result<(), BuildError> {
        let result: Result<Option<ManifestVersions>, sqlx::Error> = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_as(
                    "SELECT engine_version, hot_std_version FROM build WHERE build_id = $1",
                )
                .bind(build.build_id)
                .fetch_optional(pg_pool)
                .await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_as(
                    "SELECT engine_version, hot_std_version FROM build WHERE build_id = ?",
                )
                .bind(build.build_id)
                .fetch_optional(sqlite_pool)
                .await
            }
        };

        match result {
            Ok(Some((engine_version, hot_std_version))) => {
                build.engine_version = engine_version;
                build.hot_std_version = hot_std_version;
                Ok(())
            }
            Ok(None) => Err(BuildError::NotFound),
            Err(e) if Self::manifest_version_columns_missing(&e) => Ok(()),
            Err(e) => Err(BuildError::Database(e)),
        }
    }

    pub async fn hydrate_manifest_versions_for_builds(
        db: &crate::db::DatabasePool,
        builds: &mut [Build],
    ) -> Result<(), BuildError> {
        for build in builds {
            Self::hydrate_manifest_versions(db, build).await?;
        }
        Ok(())
    }

    /// Get builds by project ID
    pub async fn get_builds_by_project(
        db: &crate::db::DatabasePool,
        project_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Build>, BuildError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let builds = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence FROM build b JOIN build_type bt ON b.build_type_id = bt.build_type_id WHERE b.project_id = $1 ORDER BY b.deployed DESC, b.created_at DESC LIMIT $2 OFFSET $3"
                )
                .bind(project_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(pg_pool)
                .await?;
                Ok(builds)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let builds = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence FROM build b JOIN build_type bt ON b.build_type_id = bt.build_type_id WHERE b.project_id = ? ORDER BY b.deployed DESC, b.created_at DESC LIMIT ? OFFSET ?"
                )
                .bind(project_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(sqlite_pool)
                .await?;
                Ok(builds)
            }
        }
    }

    /// Get builds by environment ID (across all projects in that environment)
    pub async fn get_builds_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Build>, BuildError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let builds = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence
                     FROM build b
                     JOIN build_type bt ON b.build_type_id = bt.build_type_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE p.env_id = $1
                     ORDER BY b.deployed DESC, b.created_at DESC
                     LIMIT $2 OFFSET $3"
                )
                .bind(env_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(pg_pool)
                .await?;
                Ok(builds)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let builds = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence
                     FROM build b
                     JOIN build_type bt ON b.build_type_id = bt.build_type_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE p.env_id = ?
                     ORDER BY b.deployed DESC, b.created_at DESC
                     LIMIT ? OFFSET ?"
                )
                .bind(env_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(sqlite_pool)
                .await?;
                Ok(builds)
            }
        }
    }

    /// Get count of builds by environment ID
    pub async fn get_count_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
    ) -> Result<i64, BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM build b
                     JOIN project p ON b.project_id = p.project_id
                     WHERE p.env_id = $1",
                )
                .bind(env_id)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM build b
                     JOIN project p ON b.project_id = p.project_id
                     WHERE p.env_id = ?",
                )
                .bind(env_id)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }

    /// Get count of builds
    pub async fn get_count(db: &crate::db::DatabasePool) -> Result<i64, BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM build")
                    .fetch_one(pg_pool)
                    .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM build")
                    .fetch_one(sqlite_pool)
                    .await?;
                Ok(count)
            }
        }
    }

    /// Bundle builds that are currently runtime-visible and that this worker
    /// process should prepare in its own local extraction/cache directory.
    ///
    /// Every worker process has its own on-disk `.hot/run` cache, so each must
    /// warm these independently after a (re)start: the database can report a
    /// build as `ready` while this particular process has nothing on disk yet.
    /// This query is read-only and is therefore safe to run on every worker.
    pub async fn get_ready_bundle_runtime_builds(
        db: &crate::db::DatabasePool,
        limit: i64,
    ) -> Result<Vec<Build>, BuildError> {
        let limit = limit.max(1);
        let builds = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence, b.engine_version, b.hot_std_version
                     FROM build b
                     JOIN build_type bt ON b.build_type_id = bt.build_type_id
                     JOIN project p ON b.project_id = p.project_id
                     JOIN env e ON p.env_id = e.env_id
                     WHERE p.active = true
                       AND e.active = true
                       AND b.active = true
                       AND b.build_type_id = $1
                       AND b.deployed = true
                       AND b.runtime_status = 'ready'
                     ORDER BY p.updated_at DESC, b.updated_at DESC
                     LIMIT $2",
                )
                .bind(Self::BUILD_TYPE_BUNDLE)
                .bind(limit)
                .fetch_all(pg_pool)
                .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence, b.engine_version, b.hot_std_version
                     FROM build b
                     JOIN build_type bt ON b.build_type_id = bt.build_type_id
                     JOIN project p ON b.project_id = p.project_id
                     JOIN env e ON p.env_id = e.env_id
                     WHERE p.active = 1
                       AND e.active = 1
                       AND b.active = 1
                       AND b.build_type_id = ?
                       AND b.deployed = 1
                       AND b.runtime_status = 'ready'
                     ORDER BY p.updated_at DESC, b.updated_at DESC
                     LIMIT ?",
                )
                .bind(Self::BUILD_TYPE_BUNDLE)
                .bind(limit)
                .fetch_all(sqlite_pool)
                .await?
            }
        };
        Ok(builds)
    }

    /// Bundle deployments that were requested but never reached `ready` for an
    /// active project that currently has no ready deployed build.
    ///
    /// These are deployments interrupted by a prior worker rollout (left in
    /// `pending`/`loading`/`failed`). Recovering them re-prepares the runtime
    /// and activates the build so the project comes back online without a manual
    /// redeploy. Because recovery mutates the database (manifest reload +
    /// activation), callers MUST run it under a single-owner guard (advisory
    /// lock) rather than letting every worker do it concurrently.
    ///
    /// We only ever resume the exact build the user requested for deployment
    /// (`p.deployment_sequence > 0 AND b.deployment_sequence = p.deployment_sequence`),
    /// never a build that was merely uploaded but never deployed.
    ///
    /// That includes a deployed build marked `superseded`, which earlier
    /// releases could leave when recovery and the deployment's own message
    /// raced: nothing else would ever bring it back.
    pub async fn get_recoverable_bundle_deployments(
        db: &crate::db::DatabasePool,
        limit: i64,
    ) -> Result<Vec<Build>, BuildError> {
        let limit = limit.max(1);
        let builds = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence, b.engine_version, b.hot_std_version
                     FROM build b
                     JOIN build_type bt ON b.build_type_id = bt.build_type_id
                     JOIN project p ON b.project_id = p.project_id
                     JOIN env e ON p.env_id = e.env_id
                     WHERE p.active = true
                       AND e.active = true
                       AND b.active = true
                       AND b.build_type_id = $1
                       AND (b.runtime_status IN ('pending', 'loading', 'failed')
                            OR (b.deployed = true AND b.runtime_status = 'superseded'))
                       AND p.deployment_sequence > 0
                       AND b.deployment_sequence = p.deployment_sequence
                       AND NOT EXISTS (
                         SELECT 1
                         FROM build ready
                         WHERE ready.project_id = p.project_id
                           AND ready.active = true
                           AND ready.deployed = true
                           AND ready.runtime_status = 'ready'
                       )
                     ORDER BY b.deployment_sequence DESC, b.updated_at DESC
                     LIMIT $2",
                )
                .bind(Self::BUILD_TYPE_BUNDLE)
                .bind(limit)
                .fetch_all(pg_pool)
                .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence, b.engine_version, b.hot_std_version
                     FROM build b
                     JOIN build_type bt ON b.build_type_id = bt.build_type_id
                     JOIN project p ON b.project_id = p.project_id
                     JOIN env e ON p.env_id = e.env_id
                     WHERE p.active = 1
                       AND e.active = 1
                       AND b.active = 1
                       AND b.build_type_id = ?
                       AND (b.runtime_status IN ('pending', 'loading', 'failed')
                            OR (b.deployed = 1 AND b.runtime_status = 'superseded'))
                       AND p.deployment_sequence > 0
                       AND b.deployment_sequence = p.deployment_sequence
                       AND NOT EXISTS (
                         SELECT 1
                         FROM build ready
                         WHERE ready.project_id = p.project_id
                           AND ready.active = 1
                           AND ready.deployed = 1
                           AND ready.runtime_status = 'ready'
                       )
                     ORDER BY b.deployment_sequence DESC, b.updated_at DESC
                     LIMIT ?",
                )
                .bind(Self::BUILD_TYPE_BUNDLE)
                .bind(limit)
                .fetch_all(sqlite_pool)
                .await?
            }
        };
        Ok(builds)
    }

    /// Whether a project in this environment has a requested bundle deployment
    /// a worker hasn't finished preparing. Events that find no handler wait
    /// for it instead of being acknowledged as unhandled.
    pub async fn has_deployment_in_progress(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
    ) -> Result<bool, BuildError> {
        let in_progress = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_scalar(
                    "SELECT EXISTS (
                       SELECT 1
                       FROM build b
                       JOIN project p ON b.project_id = p.project_id
                       WHERE p.env_id = $1
                         AND p.active = true
                         AND b.active = true
                         AND b.build_type_id = $2
                         AND b.runtime_status IN ('pending', 'loading')
                         AND p.deployment_sequence > 0
                         AND b.deployment_sequence = p.deployment_sequence
                     )",
                )
                .bind(env_id)
                .bind(Self::BUILD_TYPE_BUNDLE)
                .fetch_one(pg_pool)
                .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_scalar(
                    "SELECT EXISTS (
                       SELECT 1
                       FROM build b
                       JOIN project p ON b.project_id = p.project_id
                       WHERE p.env_id = ?
                         AND p.active = 1
                         AND b.active = 1
                         AND b.build_type_id = ?
                         AND b.runtime_status IN ('pending', 'loading')
                         AND p.deployment_sequence > 0
                         AND b.deployment_sequence = p.deployment_sequence
                     )",
                )
                .bind(env_id)
                .bind(Self::BUILD_TYPE_BUNDLE)
                .fetch_one(sqlite_pool)
                .await?
            }
        };
        Ok(in_progress)
    }

    /// Deployed bundle builds whose manifest version metadata has not yet been
    /// copied from the stored bundle artifact into the database.
    pub async fn get_deployed_bundle_builds_missing_versions(
        db: &crate::db::DatabasePool,
        limit: i64,
    ) -> Result<Vec<Build>, BuildError> {
        let limit = limit.max(1);
        let builds = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence, b.engine_version, b.hot_std_version
                     FROM build b
                     JOIN build_type bt ON b.build_type_id = bt.build_type_id
                     JOIN project p ON b.project_id = p.project_id
                     JOIN env e ON p.env_id = e.env_id
                     WHERE p.active = true
                       AND e.active = true
                       AND b.active = true
                       AND b.build_type_id = $1
                       AND b.deployed = true
                       AND b.runtime_status = 'ready'
                       AND (b.engine_version IS NULL OR b.hot_std_version IS NULL)
                     ORDER BY b.updated_at DESC
                     LIMIT $2",
                )
                .bind(Self::BUILD_TYPE_BUNDLE)
                .bind(limit)
                .fetch_all(pg_pool)
                .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence, b.engine_version, b.hot_std_version
                     FROM build b
                     JOIN build_type bt ON b.build_type_id = bt.build_type_id
                     JOIN project p ON b.project_id = p.project_id
                     JOIN env e ON p.env_id = e.env_id
                     WHERE p.active = 1
                       AND e.active = 1
                       AND b.active = 1
                       AND b.build_type_id = ?
                       AND b.deployed = 1
                       AND b.runtime_status = 'ready'
                       AND (b.engine_version IS NULL OR b.hot_std_version IS NULL)
                     ORDER BY b.updated_at DESC
                     LIMIT ?",
                )
                .bind(Self::BUILD_TYPE_BUNDLE)
                .bind(limit)
                .fetch_all(sqlite_pool)
                .await?
            }
        };
        Ok(builds)
    }

    pub async fn get_deployed_ready_bundle_builds_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        project_id: Option<&Uuid>,
        limit: i64,
    ) -> Result<Vec<Build>, BuildError> {
        let limit = limit.max(1);
        let builds = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let project_clause = if project_id.is_some() {
                    " AND b.project_id = $3"
                } else {
                    ""
                };
                let sql = format!(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence, b.engine_version, b.hot_std_version
                     FROM build b
                     JOIN build_type bt ON b.build_type_id = bt.build_type_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE p.env_id = $1
                       AND p.active = true
                       AND b.active = true
                       AND b.build_type_id = {}
                       AND b.deployed = true
                       AND b.runtime_status = 'ready'
                       {}
                     ORDER BY b.updated_at DESC
                     LIMIT $2",
                    Self::BUILD_TYPE_BUNDLE,
                    project_clause
                );
                let mut query = sqlx::query_as::<_, Build>(sqlx::AssertSqlSafe(sql.as_str()))
                    .bind(env_id)
                    .bind(limit);
                if let Some(project_id) = project_id {
                    query = query.bind(project_id);
                }
                query.fetch_all(pg_pool).await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let project_clause = if project_id.is_some() {
                    " AND b.project_id = ?"
                } else {
                    ""
                };
                let sql = format!(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence, b.engine_version, b.hot_std_version
                     FROM build b
                     JOIN build_type bt ON b.build_type_id = bt.build_type_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE p.env_id = ?
                       AND p.active = 1
                       AND b.active = 1
                       AND b.build_type_id = {}
                       AND b.deployed = 1
                       AND b.runtime_status = 'ready'
                       {}
                     ORDER BY b.updated_at DESC
                     LIMIT ?",
                    Self::BUILD_TYPE_BUNDLE,
                    project_clause
                );
                let mut query =
                    sqlx::query_as::<_, Build>(sqlx::AssertSqlSafe(sql.as_str())).bind(env_id);
                if let Some(project_id) = project_id {
                    query = query.bind(project_id);
                }
                query.bind(limit).fetch_all(sqlite_pool).await?
            }
        };
        Ok(builds)
    }

    pub async fn update_manifest_versions(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        engine_version: Option<&str>,
        hot_std_version: Option<&str>,
    ) -> Result<(), BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "UPDATE build SET engine_version = $2, hot_std_version = $3, updated_at = NOW() WHERE build_id = $1",
                )
                .bind(build_id)
                .bind(engine_version)
                .bind(hot_std_version)
                .execute(pg_pool)
                .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query(
                    "UPDATE build SET engine_version = ?, hot_std_version = ?, updated_at = CURRENT_TIMESTAMP WHERE build_id = ?",
                )
                .bind(engine_version)
                .bind(hot_std_version)
                .bind(build_id)
                .execute(sqlite_pool)
                .await?;
            }
        }
        Self::invalidate_build_cache(build_id);
        Ok(())
    }

    /// Get count of builds by project ID
    pub async fn get_count_by_project(
        db: &crate::db::DatabasePool,
        project_id: &Uuid,
    ) -> Result<i64, BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM build WHERE project_id = $1")
                        .bind(project_id)
                        .fetch_one(pg_pool)
                        .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM build WHERE project_id = ?")
                        .bind(project_id)
                        .fetch_one(sqlite_pool)
                        .await?;
                Ok(count)
            }
        }
    }

    /// Insert a new build with storage information
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_build_with_storage(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        project_id: &Uuid,
        hash: &str,
        size: i32,
        build_type_id: i16,
        created_by_user_id: &Uuid,
        storage_path: Option<&str>,
        storage_backend: Option<&str>,
    ) -> Result<(), BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query("INSERT INTO build (build_id, project_id, hash, size, build_type_id, created_by_user_id, storage_path, storage_backend) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)")
                    .bind(build_id)
                    .bind(project_id)
                    .bind(hash)
                    .bind(size)
                    .bind(build_type_id)
                    .bind(created_by_user_id)
                    .bind(storage_path)
                    .bind(storage_backend)
                    .execute(pg_pool)
                    .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query("INSERT INTO build (build_id, project_id, hash, size, build_type_id, created_by_user_id, storage_path, storage_backend) VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
                    .bind(build_id)
                    .bind(project_id)
                    .bind(hash)
                    .bind(size)
                    .bind(build_type_id)
                    .bind(created_by_user_id)
                    .bind(storage_path)
                    .bind(storage_backend)
                    .execute(sqlite_pool)
                    .await?;
            }
        }
        Self::invalidate_build_cache(build_id);
        Ok(())
    }

    /// Insert a new build (backward compatible - calls insert_build_with_storage with None for storage fields)
    pub async fn insert_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        project_id: &Uuid,
        hash: &str,
        size: i32,
        build_type_id: i16,
        created_by_user_id: &Uuid,
    ) -> Result<(), BuildError> {
        Self::insert_build_with_storage(
            db,
            build_id,
            project_id,
            hash,
            size,
            build_type_id,
            created_by_user_id,
            None,
            None,
        )
        .await
    }

    /// Toggle build active status
    pub async fn toggle_active(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        active: bool,
        toggled_by_user_id: &Uuid,
    ) -> Result<(), BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query("UPDATE build SET active = $2, active_toggle_at = NOW(), active_toggle_by_user_id = $3, updated_at = NOW() WHERE build_id = $1")
                    .bind(build_id)
                    .bind(active)
                    .bind(toggled_by_user_id)
                    .execute(pg_pool)
                    .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let active_int = if active { 1 } else { 0 };
                sqlx::query("UPDATE build SET active = ?, active_toggle_at = CURRENT_TIMESTAMP, active_toggle_by_user_id = ?, updated_at = CURRENT_TIMESTAMP WHERE build_id = ?")
                    .bind(active_int)
                    .bind(toggled_by_user_id)
                    .bind(build_id)
                    .execute(sqlite_pool)
                    .await?;
            }
        }
        Self::invalidate_build_cache(build_id);
        Ok(())
    }

    /// Delete build
    pub async fn delete_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
    ) -> Result<(), BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query("DELETE FROM build WHERE build_id = $1")
                    .bind(build_id)
                    .execute(pg_pool)
                    .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query("DELETE FROM build WHERE build_id = ?")
                    .bind(build_id)
                    .execute(sqlite_pool)
                    .await?;
            }
        }
        Self::invalidate_build_cache(build_id);
        Ok(())
    }

    /// Get recent builds across all bundles
    pub async fn get_recent_builds(
        db: &crate::db::DatabasePool,
        limit: Option<i64>,
    ) -> Result<Vec<Build>, BuildError> {
        let limit = limit.unwrap_or(10);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let builds = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence FROM build b JOIN build_type bt ON b.build_type_id = bt.build_type_id ORDER BY b.deployed DESC, b.created_at DESC LIMIT $1"
                )
                .bind(limit)
                .fetch_all(pg_pool)
                .await?;
                Ok(builds)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let builds = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence FROM build b JOIN build_type bt ON b.build_type_id = bt.build_type_id ORDER BY b.deployed DESC, b.created_at DESC LIMIT ?"
                )
                .bind(limit)
                .fetch_all(sqlite_pool)
                .await?;
                Ok(builds)
            }
        }
    }

    /// Get builds by hash (for deduplication)
    pub async fn get_builds_by_hash(
        db: &crate::db::DatabasePool,
        hash: &str,
    ) -> Result<Vec<Build>, BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let builds = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence FROM build b JOIN build_type bt ON b.build_type_id = bt.build_type_id WHERE b.hash = $1"
                )
                .bind(hash)
                .fetch_all(pg_pool)
                .await?;
                Ok(builds)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let builds = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence FROM build b JOIN build_type bt ON b.build_type_id = bt.build_type_id WHERE b.hash = ?"
                )
                .bind(hash)
                .fetch_all(sqlite_pool)
                .await?;
                Ok(builds)
            }
        }
    }

    /// Check if this build is a live (directory-based) build
    pub fn is_live(&self) -> bool {
        self.build_type_id == Self::BUILD_TYPE_LIVE
    }

    /// Check if this build is a bundle (zip file) build
    pub fn is_bundle(&self) -> bool {
        self.build_type_id == Self::BUILD_TYPE_BUNDLE
    }

    /// Build type constants
    pub const BUILD_TYPE_BUNDLE: i16 = 1;
    pub const BUILD_TYPE_LIVE: i16 = 2;

    /// Get the live build for a project (there should only be one)
    pub async fn get_live_build_by_project(
        db: &crate::db::DatabasePool,
        project_id: &Uuid,
    ) -> Result<Option<Build>, BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let build = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence FROM build b JOIN build_type bt ON b.build_type_id = bt.build_type_id WHERE b.project_id = $1 AND b.build_type_id = $2"
                )
                .bind(project_id)
                .bind(Self::BUILD_TYPE_LIVE)
                .fetch_optional(pg_pool)
                .await?;
                Ok(build)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let build = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence FROM build b JOIN build_type bt ON b.build_type_id = bt.build_type_id WHERE b.project_id = ? AND b.build_type_id = ?"
                )
                .bind(project_id)
                .bind(Self::BUILD_TYPE_LIVE)
                .fetch_optional(sqlite_pool)
                .await?;
                Ok(build)
            }
        }
    }

    /// Insert or update the live build for a bundle
    /// If a live build already exists for this bundle, update it; otherwise create a new one
    pub async fn insert_or_update_live_build(
        db: &crate::db::DatabasePool,
        project_id: &Uuid,
        hash: &str,
        size: i32,
        created_by_user_id: &Uuid,
    ) -> Result<Build, BuildError> {
        // Check if live build already exists
        if let Some(existing_build) = Self::get_live_build_by_project(db, project_id).await? {
            // Update existing live build
            match db {
                crate::db::DatabasePool::Postgres(pg_pool) => {
                    sqlx::query(
                        "UPDATE build SET hash = $2, size = $3, updated_at = NOW(), updated_by_user_id = $4 WHERE build_id = $1"
                    )
                    .bind(existing_build.build_id)
                    .bind(hash)
                    .bind(size)
                    .bind(created_by_user_id)
                    .execute(pg_pool)
                    .await?;
                }
                crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                    sqlx::query(
                        "UPDATE build SET hash = ?, size = ?, updated_at = CURRENT_TIMESTAMP, updated_by_user_id = ? WHERE build_id = ?"
                    )
                    .bind(hash)
                    .bind(size)
                    .bind(created_by_user_id)
                    .bind(existing_build.build_id)
                    .execute(sqlite_pool)
                    .await?;
                }
            }
            Self::invalidate_build_cache(&existing_build.build_id);
            // Return updated build
            Self::get_build(db, &existing_build.build_id).await
        } else {
            // Create new live build
            let build_id = Uuid::now_v7();
            Self::insert_build(
                db,
                &build_id,
                project_id,
                hash,
                size,
                Self::BUILD_TYPE_LIVE,
                created_by_user_id,
            )
            .await?;
            Self::get_build(db, &build_id).await
        }
    }

    /// Request deployment for a bundle build without making it runtime-visible yet.
    ///
    /// This increments the project-scoped deployment sequence, attaches that sequence
    /// to the candidate build, and leaves the currently deployed build active until a
    /// worker successfully prepares and activates the candidate.
    pub async fn request_bundle_deployment(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        requested_by_user_id: &Uuid,
    ) -> Result<(), BuildError> {
        let build = Self::get_build(db, build_id).await?;
        if !build.is_bundle() {
            return Self::activate_build_directly(db, build_id, requested_by_user_id).await;
        }

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let mut tx = pg_pool.begin().await?;
                let deployment_sequence: i64 = sqlx::query_scalar(
                    "UPDATE project SET deployment_sequence = deployment_sequence + 1, updated_at = NOW(), updated_by_user_id = $2 WHERE project_id = $1 RETURNING deployment_sequence"
                )
                .bind(build.project_id)
                .bind(requested_by_user_id)
                .fetch_one(&mut *tx)
                .await?;

                sqlx::query(
                    "UPDATE build SET runtime_status = 'superseded', runtime_error = 'superseded by newer deployment', updated_at = NOW(), updated_by_user_id = $3 WHERE project_id = $1 AND build_id != $2 AND runtime_status IN ('pending', 'loading')"
                )
                .bind(build.project_id)
                .bind(build_id)
                .bind(requested_by_user_id)
                .execute(&mut *tx)
                .await?;

                sqlx::query(
                    "UPDATE build SET deployed = false, runtime_status = 'pending', runtime_ready_at = NULL, runtime_error = NULL, deployment_sequence = $2, updated_at = NOW(), updated_by_user_id = $3 WHERE build_id = $1"
                )
                .bind(build_id)
                .bind(deployment_sequence)
                .bind(requested_by_user_id)
                .execute(&mut *tx)
                .await?;

                tx.commit().await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let mut tx = sqlite_pool.begin().await?;
                sqlx::query(
                    "UPDATE project SET deployment_sequence = deployment_sequence + 1, updated_at = CURRENT_TIMESTAMP, updated_by_user_id = ? WHERE project_id = ?"
                )
                .bind(requested_by_user_id)
                .bind(build.project_id)
                .execute(&mut *tx)
                .await?;

                let deployment_sequence: i64 = sqlx::query_scalar(
                    "SELECT deployment_sequence FROM project WHERE project_id = ?",
                )
                .bind(build.project_id)
                .fetch_one(&mut *tx)
                .await?;

                sqlx::query(
                    "UPDATE build SET runtime_status = 'superseded', runtime_error = 'superseded by newer deployment', updated_at = CURRENT_TIMESTAMP, updated_by_user_id = ? WHERE project_id = ? AND build_id != ? AND runtime_status IN ('pending', 'loading')"
                )
                .bind(requested_by_user_id)
                .bind(build.project_id)
                .bind(build_id)
                .execute(&mut *tx)
                .await?;

                sqlx::query(
                    "UPDATE build SET deployed = 0, runtime_status = 'pending', runtime_ready_at = NULL, runtime_error = NULL, deployment_sequence = ?, updated_at = CURRENT_TIMESTAMP, updated_by_user_id = ? WHERE build_id = ?"
                )
                .bind(deployment_sequence)
                .bind(requested_by_user_id)
                .bind(build_id)
                .execute(&mut *tx)
                .await?;

                tx.commit().await?;
            }
        }

        Self::invalidate_build_cache(build_id);
        Ok(())
    }

    /// Activate a prepared bundle candidate if it is still the latest requested
    /// deployment for its project.
    pub async fn activate_prepared_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        activated_by_user_id: &Uuid,
    ) -> Result<bool, BuildError> {
        let build = Self::get_build(db, build_id).await?;
        if build.deployed && build.runtime_status == Self::RUNTIME_STATUS_READY {
            return Ok(false);
        }

        let env_id = Self::get_env_id_for_build(db, build_id).await?;
        let activation =
            ActivationEventSource::load(db, &build, env_id, *activated_by_user_id).await?;

        let admission = super::schedule::quota::Admission::begin(db, build_id, -1)
            .await
            .map_err(schedule_admission_error)?;
        let schedules = match admission {
            super::schedule::quota::Admission::Postgres {
                mut tx,
                root,
                limit,
            } => {
                let current_sequence: i64 = sqlx::query_scalar(
                    "SELECT deployment_sequence FROM project WHERE project_id = $1 AND active = true"
                )
                .bind(build.project_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| match e {
                    sqlx::Error::RowNotFound => BuildError::NotFound,
                    _ => BuildError::Database(e),
                })?;

                let env_active: bool =
                    sqlx::query_scalar("SELECT active FROM env WHERE env_id = $1")
                        .bind(env_id)
                        .fetch_one(&mut *tx)
                        .await?;
                if !env_active || build.deployment_sequence != current_sequence {
                    tx.commit().await?;
                    return Ok(false);
                }

                // The build this activation replaces, whose dynamic schedules
                // it carries.
                let replaced: Option<Uuid> = sqlx::query_scalar(
                    "SELECT build_id FROM build WHERE project_id = $1 AND deployed = true AND build_id <> $2 ORDER BY deployment_sequence DESC LIMIT 1",
                )
                .bind(build.project_id)
                .bind(build_id)
                .fetch_optional(&mut *tx)
                .await?;
                sqlx::query(
                    "UPDATE build SET deployed = false, updated_at = NOW(), updated_by_user_id = $2 WHERE project_id = $1"
                )
                .bind(build.project_id)
                .bind(activated_by_user_id)
                .execute(&mut *tx)
                .await?;

                sqlx::query(
                    "UPDATE build SET deployed = true, runtime_status = 'ready', runtime_ready_at = NOW(), runtime_error = NULL, updated_at = NOW(), updated_by_user_id = $2 WHERE build_id = $1"
                )
                .bind(build_id)
                .bind(activated_by_user_id)
                .execute(&mut *tx)
                .await?;

                sqlx::query(
                    "UPDATE env SET runtime_revision = runtime_revision + 1, updated_at = NOW(), updated_by_user_id = $2 WHERE env_id = $1"
                )
                .bind(env_id)
                .bind(activated_by_user_id)
                .execute(&mut *tx)
                .await?;

                // The project's dynamic schedules move with its deployment.
                let schedules =
                    carry_dynamic_schedules_postgres(&mut tx, build_id, replaced).await?;
                activation
                    .event(schedules)?
                    .insert_postgres(&mut tx)
                    .await?;

                super::schedule::quota::validate_postgres(&mut tx, root, limit)
                    .await
                    .map_err(schedule_admission_error)?;
                tx.commit().await?;
                schedules
            }
            super::schedule::quota::Admission::Sqlite {
                mut tx,
                root,
                limit,
            } => {
                let current_sequence: i64 = sqlx::query_scalar(
                    "SELECT deployment_sequence FROM project WHERE project_id = ? AND active = 1",
                )
                .bind(build.project_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| match e {
                    sqlx::Error::RowNotFound => BuildError::NotFound,
                    _ => BuildError::Database(e),
                })?;

                let env_active: bool =
                    sqlx::query_scalar("SELECT active FROM env WHERE env_id = ?")
                        .bind(env_id)
                        .fetch_one(&mut *tx)
                        .await?;
                if !env_active || build.deployment_sequence != current_sequence {
                    tx.commit().await?;
                    return Ok(false);
                }

                // The build this activation replaces, whose dynamic schedules
                // it carries.
                let replaced: Option<Uuid> = sqlx::query_scalar(
                    "SELECT build_id FROM build WHERE project_id = ? AND deployed = 1 AND build_id <> ? ORDER BY deployment_sequence DESC LIMIT 1",
                )
                .bind(build.project_id)
                .bind(build_id)
                .fetch_optional(&mut *tx)
                .await?;
                sqlx::query(
                    "UPDATE build SET deployed = 0, updated_at = CURRENT_TIMESTAMP, updated_by_user_id = ? WHERE project_id = ?"
                )
                .bind(activated_by_user_id)
                .bind(build.project_id)
                .execute(&mut *tx)
                .await?;

                sqlx::query(
                    "UPDATE build SET deployed = 1, runtime_status = 'ready', runtime_ready_at = CURRENT_TIMESTAMP, runtime_error = NULL, updated_at = CURRENT_TIMESTAMP, updated_by_user_id = ? WHERE build_id = ?"
                )
                .bind(activated_by_user_id)
                .bind(build_id)
                .execute(&mut *tx)
                .await?;

                sqlx::query(
                    "UPDATE env SET runtime_revision = runtime_revision + 1, updated_at = CURRENT_TIMESTAMP, updated_by_user_id = ? WHERE env_id = ?"
                )
                .bind(activated_by_user_id)
                .bind(env_id)
                .execute(&mut *tx)
                .await?;

                let schedules = carry_dynamic_schedules_sqlite(&mut tx, build_id, replaced).await?;
                activation.event(schedules)?.insert_sqlite(&mut tx).await?;

                super::schedule::quota::validate_sqlite(&mut tx, root, limit)
                    .await
                    .map_err(schedule_admission_error)?;
                tx.commit().await?;
                schedules
            }
        };

        crate::db::event_handler::EventHandler::invalidate_event_handler_cache_for_env(&env_id);
        Self::invalidate_all_build_cache();
        activation.log_schedules(schedules);
        Ok(true)
    }

    /// Directly activate a build. This is appropriate for live/local builds that
    /// are already prepared in-process. Bundle deploys should use
    /// `request_bundle_deployment` followed by worker-side `activate_prepared_build`.
    pub async fn activate_build_directly(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        deployed_by_user_id: &Uuid,
    ) -> Result<(), BuildError> {
        // First get the build to find its project_id
        let build = Self::get_build(db, build_id).await?;

        // Get env_id for cache invalidation
        let env_id = Self::get_env_id_for_build(db, build_id).await?;
        let activation =
            ActivationEventSource::load(db, &build, env_id, *deployed_by_user_id).await?;

        let admission = super::schedule::quota::Admission::begin(db, build_id, -1)
            .await
            .map_err(schedule_admission_error)?;
        let schedules = match admission {
            super::schedule::quota::Admission::Postgres {
                mut tx,
                root,
                limit,
            } => {
                // Start a transaction

                let deployment_sequence: i64 = sqlx::query_scalar(
                    "UPDATE project SET deployment_sequence = deployment_sequence + 1, updated_at = NOW(), updated_by_user_id = $2 WHERE project_id = $1 RETURNING deployment_sequence"
                )
                .bind(build.project_id)
                .bind(deployed_by_user_id)
                .fetch_one(&mut *tx)
                .await?;

                // Set all builds in this bundle to not deployed
                // The build this activation replaces, whose dynamic schedules
                // it carries.
                let replaced: Option<Uuid> = sqlx::query_scalar(
                    "SELECT build_id FROM build WHERE project_id = $1 AND deployed = true AND build_id <> $2 ORDER BY deployment_sequence DESC LIMIT 1",
                )
                .bind(build.project_id)
                .bind(build_id)
                .fetch_optional(&mut *tx)
                .await?;
                sqlx::query(
                    "UPDATE build SET deployed = false, updated_at = NOW(), updated_by_user_id = $2 WHERE project_id = $1"
                )
                .bind(build.project_id)
                .bind(deployed_by_user_id)
                .execute(&mut *tx)
                .await?;

                // Set this specific build to deployed
                sqlx::query(
                    "UPDATE build SET deployed = true, runtime_status = 'ready', runtime_ready_at = NOW(), runtime_error = NULL, deployment_sequence = $3, updated_at = NOW(), updated_by_user_id = $2 WHERE build_id = $1"
                )
                .bind(build_id)
                .bind(deployed_by_user_id)
                .bind(deployment_sequence)
                .execute(&mut *tx)
                .await?;

                sqlx::query(
                    "UPDATE env SET runtime_revision = runtime_revision + 1, updated_at = NOW(), updated_by_user_id = $2 WHERE env_id = $1"
                )
                .bind(env_id)
                .bind(deployed_by_user_id)
                .execute(&mut *tx)
                .await?;

                // The project's dynamic schedules move with its deployment.
                let schedules =
                    carry_dynamic_schedules_postgres(&mut tx, build_id, replaced).await?;
                activation
                    .event(schedules)?
                    .insert_postgres(&mut tx)
                    .await?;

                super::schedule::quota::validate_postgres(&mut tx, root, limit)
                    .await
                    .map_err(schedule_admission_error)?;
                tx.commit().await?;
                schedules
            }
            super::schedule::quota::Admission::Sqlite {
                mut tx,
                root,
                limit,
            } => {
                // Start a transaction

                sqlx::query(
                    "UPDATE project SET deployment_sequence = deployment_sequence + 1, updated_at = CURRENT_TIMESTAMP, updated_by_user_id = ? WHERE project_id = ?"
                )
                .bind(deployed_by_user_id)
                .bind(build.project_id)
                .execute(&mut *tx)
                .await?;

                let deployment_sequence: i64 = sqlx::query_scalar(
                    "SELECT deployment_sequence FROM project WHERE project_id = ?",
                )
                .bind(build.project_id)
                .fetch_one(&mut *tx)
                .await?;

                // Set all builds in this bundle to not deployed
                // The build this activation replaces, whose dynamic schedules
                // it carries.
                let replaced: Option<Uuid> = sqlx::query_scalar(
                    "SELECT build_id FROM build WHERE project_id = ? AND deployed = 1 AND build_id <> ? ORDER BY deployment_sequence DESC LIMIT 1",
                )
                .bind(build.project_id)
                .bind(build_id)
                .fetch_optional(&mut *tx)
                .await?;
                sqlx::query(
                    "UPDATE build SET deployed = 0, updated_at = CURRENT_TIMESTAMP, updated_by_user_id = ? WHERE project_id = ?"
                )
                .bind(deployed_by_user_id)
                .bind(build.project_id)
                .execute(&mut *tx)
                .await?;

                // Set this specific build to deployed
                sqlx::query(
                    "UPDATE build SET deployed = 1, runtime_status = 'ready', runtime_ready_at = CURRENT_TIMESTAMP, runtime_error = NULL, deployment_sequence = ?, updated_at = CURRENT_TIMESTAMP, updated_by_user_id = ? WHERE build_id = ?"
                )
                .bind(deployment_sequence)
                .bind(deployed_by_user_id)
                .bind(build_id)
                .execute(&mut *tx)
                .await?;

                sqlx::query(
                    "UPDATE env SET runtime_revision = runtime_revision + 1, updated_at = CURRENT_TIMESTAMP, updated_by_user_id = ? WHERE env_id = ?"
                )
                .bind(deployed_by_user_id)
                .bind(env_id)
                .execute(&mut *tx)
                .await?;

                // The project's dynamic schedules move with its deployment.
                let schedules = carry_dynamic_schedules_sqlite(&mut tx, build_id, replaced).await?;
                activation.event(schedules)?.insert_sqlite(&mut tx).await?;

                super::schedule::quota::validate_sqlite(&mut tx, root, limit)
                    .await
                    .map_err(schedule_admission_error)?;
                tx.commit().await?;
                schedules
            }
        };

        // Invalidate event handler cache for this environment
        crate::db::event_handler::EventHandler::invalidate_event_handler_cache_for_env(&env_id);
        Self::invalidate_all_build_cache();
        activation.log_schedules(schedules);

        Ok(())
    }

    /// Backward-compatible direct activation wrapper. Prefer
    /// `request_bundle_deployment` for bundle deploy paths and
    /// `activate_build_directly` for live deploy paths.
    pub async fn deploy_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        deployed_by_user_id: &Uuid,
    ) -> Result<(), BuildError> {
        Self::activate_build_directly(db, build_id, deployed_by_user_id).await
    }

    pub async fn mark_runtime_loading(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
    ) -> Result<(), BuildError> {
        Self::mark_runtime_status(db, build_id, Self::RUNTIME_STATUS_LOADING, None, false).await
    }

    pub async fn mark_runtime_ready(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
    ) -> Result<(), BuildError> {
        Self::mark_runtime_status(db, build_id, Self::RUNTIME_STATUS_READY, None, true).await
    }

    pub async fn mark_runtime_failed(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        runtime_error: &str,
    ) -> Result<(), BuildError> {
        let sanitized_error = Self::sanitize_runtime_error(runtime_error);
        Self::mark_runtime_status(
            db,
            build_id,
            Self::RUNTIME_STATUS_FAILED,
            Some(&sanitized_error),
            false,
        )
        .await
    }

    fn sanitize_runtime_error(runtime_error: &str) -> String {
        let lower = runtime_error.to_ascii_lowercase();
        let classified = if lower.contains("failed to create build storage") {
            Some("Build storage could not be initialized".to_string())
        } else if lower.contains("failed to retrieve build") {
            Some("Build artifact could not be retrieved from storage".to_string())
        } else if lower.contains("failed to extract build") {
            Some("Build artifact could not be extracted".to_string())
        } else if let Some((_, details)) = runtime_error.split_once(" is incompatible: ") {
            Some(format!(
                "Build is incompatible with this Hot runtime: {details}"
            ))
        } else if lower.contains("runtime must be greater than or equal to the build version") {
            Some(runtime_error.to_string())
        } else if lower.contains("failed to load handlers and schedules") {
            Some("Build manifest data could not be loaded".to_string())
        } else if lower.contains("failed to activate build") {
            Some("Build could not be activated".to_string())
        } else {
            None
        };

        classified
            .unwrap_or_else(|| runtime_error.to_string())
            .chars()
            .filter(|ch| !ch.is_control())
            .take(512)
            .collect()
    }

    pub async fn mark_runtime_superseded(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        runtime_error: &str,
    ) -> Result<(), BuildError> {
        Self::mark_runtime_status(
            db,
            build_id,
            Self::RUNTIME_STATUS_SUPERSEDED,
            Some(runtime_error),
            false,
        )
        .await
    }

    /// Set a build's runtime status. A live build leaves `ready` only through
    /// a new deployment request, so anything else marking it is ignored: no
    /// handler matches a build that isn't ready, and no error would say so.
    async fn mark_runtime_status(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        runtime_status: &str,
        runtime_error: Option<&str>,
        set_ready_at: bool,
    ) -> Result<(), BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                if set_ready_at {
                    sqlx::query(
                        "UPDATE build SET runtime_status = $2, runtime_ready_at = NOW(), runtime_error = $3, updated_at = NOW() WHERE build_id = $1"
                    )
                    .bind(build_id)
                    .bind(runtime_status)
                    .bind(runtime_error)
                    .execute(pg_pool)
                    .await?;
                } else {
                    sqlx::query(
                        "UPDATE build SET runtime_status = $2, runtime_ready_at = NULL, runtime_error = $3, updated_at = NOW() WHERE build_id = $1 AND NOT (deployed AND runtime_status = 'ready')"
                    )
                    .bind(build_id)
                    .bind(runtime_status)
                    .bind(runtime_error)
                    .execute(pg_pool)
                    .await?;
                }
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                if set_ready_at {
                    sqlx::query(
                        "UPDATE build SET runtime_status = ?, runtime_ready_at = CURRENT_TIMESTAMP, runtime_error = ?, updated_at = CURRENT_TIMESTAMP WHERE build_id = ?"
                    )
                    .bind(runtime_status)
                    .bind(runtime_error)
                    .bind(build_id)
                    .execute(sqlite_pool)
                    .await?;
                } else {
                    sqlx::query(
                        "UPDATE build SET runtime_status = ?, runtime_ready_at = NULL, runtime_error = ?, updated_at = CURRENT_TIMESTAMP WHERE build_id = ? AND NOT (deployed = 1 AND runtime_status = 'ready')"
                    )
                    .bind(runtime_status)
                    .bind(runtime_error)
                    .bind(build_id)
                    .execute(sqlite_pool)
                    .await?;
                }
            }
        }
        Self::invalidate_build_cache(build_id);
        Ok(())
    }

    /// Update storage path and backend for a build
    /// Used when uploading a build file for an existing build record
    pub async fn update_build_storage(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        storage_path: &str,
        storage_backend: &str,
    ) -> Result<(), BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "UPDATE build SET storage_path = $2, storage_backend = $3, updated_at = NOW() WHERE build_id = $1",
                )
                .bind(build_id)
                .bind(storage_path)
                .bind(storage_backend)
                .execute(pg_pool)
                .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query(
                    "UPDATE build SET storage_path = ?, storage_backend = ?, updated_at = CURRENT_TIMESTAMP WHERE build_id = ?",
                )
                .bind(storage_path)
                .bind(storage_backend)
                .bind(build_id)
                .execute(sqlite_pool)
                .await?;
            }
        }
        Self::invalidate_build_cache(build_id);
        Ok(())
    }

    /// Get the currently deployed build for a project
    pub async fn get_deployed_build_by_project(
        db: &crate::db::DatabasePool,
        project_id: &Uuid,
    ) -> Result<Option<Build>, BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let build = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence, b.engine_version, b.hot_std_version FROM build b JOIN build_type bt ON b.build_type_id = bt.build_type_id WHERE b.project_id = $1 AND b.deployed = true AND b.runtime_status = 'ready'"
                )
                .bind(project_id)
                .fetch_optional(pg_pool)
                .await?;
                Ok(build)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let build = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence, b.engine_version, b.hot_std_version FROM build b JOIN build_type bt ON b.build_type_id = bt.build_type_id WHERE b.project_id = ? AND b.deployed = 1 AND b.runtime_status = 'ready'"
                )
                .bind(project_id)
                .fetch_optional(sqlite_pool)
                .await?;
                Ok(build)
            }
        }
    }

    /// Get all currently deployed, runtime-ready builds for active projects in an environment.
    pub async fn get_deployed_builds_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
    ) -> Result<Vec<Build>, BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let builds = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence, b.engine_version, b.hot_std_version \
                     FROM build b \
                     JOIN build_type bt ON b.build_type_id = bt.build_type_id \
                     JOIN project p ON b.project_id = p.project_id \
                     WHERE p.env_id = $1 AND p.active = true AND b.deployed = true AND b.runtime_status = 'ready' \
                     ORDER BY p.created_at DESC, b.build_id"
                )
                .bind(env_id)
                .fetch_all(pg_pool)
                .await?;
                Ok(builds)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let builds = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence, b.engine_version, b.hot_std_version \
                     FROM build b \
                     JOIN build_type bt ON b.build_type_id = bt.build_type_id \
                     JOIN project p ON b.project_id = p.project_id \
                     WHERE p.env_id = ? AND p.active = 1 AND b.deployed = 1 AND b.runtime_status = 'ready' \
                     ORDER BY p.created_at DESC, b.build_id"
                )
                .bind(env_id)
                .fetch_all(sqlite_pool)
                .await?;
                Ok(builds)
            }
        }
    }

    /// Check if this build is currently deployed
    pub fn is_deployed(&self) -> bool {
        self.deployed
    }

    /// Get the most recently created build for a project, regardless of
    /// `deployed` / `active` flags. Used by the project reactivation path to
    /// pick the build to auto-redeploy after the user reactivates a project
    /// (which deactivation had marked all builds undeployed).
    pub async fn get_latest_build_for_project(
        db: &crate::db::DatabasePool,
        project_id: &Uuid,
    ) -> Result<Option<Build>, BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let build = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence FROM build b JOIN build_type bt ON b.build_type_id = bt.build_type_id WHERE b.project_id = $1 ORDER BY b.created_at DESC LIMIT 1"
                )
                .bind(project_id)
                .fetch_optional(pg_pool)
                .await?;
                Ok(build)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let build = sqlx::query_as::<_, Build>(
                    "SELECT b.build_id, b.project_id, b.hash, b.size, b.build_type_id, bt.build_type, b.deployed, b.active, b.created_by_user_id, b.created_at, b.updated_at, b.updated_by_user_id, b.active_toggle_at, b.active_toggle_by_user_id, b.storage_path, b.storage_backend, b.runtime_status, b.runtime_ready_at, b.runtime_error, b.deployment_sequence FROM build b JOIN build_type bt ON b.build_type_id = bt.build_type_id WHERE b.project_id = ? ORDER BY b.created_at DESC LIMIT 1"
                )
                .bind(project_id)
                .fetch_optional(sqlite_pool)
                .await?;
                Ok(build)
            }
        }
    }

    /// Undeploy all builds for a project
    /// Used when deactivating a project to ensure no builds are running
    pub async fn undeploy_all_builds_for_project(
        db: &crate::db::DatabasePool,
        project_id: &Uuid,
    ) -> Result<u64, BuildError> {
        let rows_affected = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let result = sqlx::query(
                    "UPDATE build SET deployed = false, updated_at = NOW() WHERE project_id = $1 AND deployed = true"
                )
                .bind(project_id)
                .execute(pg_pool)
                .await?;
                result.rows_affected()
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let result = sqlx::query(
                    "UPDATE build SET deployed = 0, updated_at = CURRENT_TIMESTAMP WHERE project_id = ? AND deployed = 1"
                )
                .bind(project_id)
                .execute(sqlite_pool)
                .await?;
                result.rows_affected()
            }
        };

        // If any builds were undeployed, invalidate event handler cache
        // (Invalidate all since we don't have env_id here and this is a rare operation)
        if rows_affected > 0 {
            crate::db::event_handler::EventHandler::invalidate_all_event_handler_cache();
            Self::invalidate_all_build_cache();
        }

        Ok(rows_affected)
    }

    /// Get environment ID for a build (follows build -> project -> env_id chain)
    pub async fn get_env_id_for_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
    ) -> Result<Uuid, BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => sqlx::query_scalar::<_, Uuid>(
                "SELECT p.env_id
                     FROM build b
                     JOIN project p ON b.project_id = p.project_id
                     WHERE b.build_id = $1",
            )
            .bind(build_id)
            .fetch_one(pg_pool)
            .await
            .map_err(|e| match e {
                sqlx::Error::RowNotFound => BuildError::NotFound,
                _ => BuildError::Database(e),
            }),
            crate::db::DatabasePool::Sqlite(sqlite_pool) => sqlx::query_scalar::<_, Uuid>(
                "SELECT p.env_id
                     FROM build b
                     JOIN project p ON b.project_id = p.project_id
                     WHERE b.build_id = ?",
            )
            .bind(build_id)
            .fetch_one(sqlite_pool)
            .await
            .map_err(|e| match e {
                sqlx::Error::RowNotFound => BuildError::NotFound,
                _ => BuildError::Database(e),
            }),
        }
    }

    /// Get project_id for a build (helper function for quick lookups)
    pub async fn get_project_id_for_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
    ) -> Result<Uuid, BuildError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_scalar::<_, Uuid>("SELECT project_id FROM build WHERE build_id = $1")
                    .bind(build_id)
                    .fetch_one(pg_pool)
                    .await
                    .map_err(|e| match e {
                        sqlx::Error::RowNotFound => BuildError::NotFound,
                        _ => BuildError::Database(e),
                    })
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_scalar::<_, Uuid>("SELECT project_id FROM build WHERE build_id = ?")
                    .bind(build_id)
                    .fetch_one(sqlite_pool)
                    .await
                    .map_err(|e| match e {
                        sqlx::Error::RowNotFound => BuildError::NotFound,
                        _ => BuildError::Database(e),
                    })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{create_db_pool, test_db};
    use crate::val;
    use uuid::Uuid;

    async fn insert_test_project(db: &crate::db::DatabasePool, user_id: &Uuid) -> (Uuid, Uuid) {
        let org_id = Uuid::now_v7();
        let env_id = Uuid::now_v7();
        let project_id = Uuid::now_v7();
        crate::db::Org::insert_org(
            db,
            &org_id,
            "Build test",
            &org_id.to_string(),
            "organization",
            user_id,
        )
        .await
        .unwrap();

        crate::db::Env::insert_env(db, &env_id, &org_id, "test-env", user_id)
            .await
            .unwrap();
        crate::db::Project::insert_project(db, &project_id, &env_id, "test-project", user_id)
            .await
            .unwrap();

        (env_id, project_id)
    }

    async fn insert_test_build(
        db: &crate::db::DatabasePool,
        project_id: &Uuid,
        user_id: &Uuid,
    ) -> Uuid {
        let build_id = Uuid::now_v7();
        Build::insert_build(
            db,
            &build_id,
            project_id,
            "test-hash",
            1024,
            Build::BUILD_TYPE_BUNDLE,
            user_id,
        )
        .await
        .unwrap();
        build_id
    }

    #[test]
    fn sanitize_runtime_error_preserves_version_incompatibility() {
        let build_id = Uuid::now_v7();
        let error = format!(
            "Failed to load handlers and schedules for build {build_id}: Build {build_id} is incompatible: Bundle engine version 2.4.4 is incompatible with runtime 2.4.3; runtime must be greater than or equal to the build version"
        );

        assert_eq!(
            Build::sanitize_runtime_error(&error),
            "Build is incompatible with this Hot runtime: Bundle engine version 2.4.4 is incompatible with runtime 2.4.3; runtime must be greater than or equal to the build version"
        );
    }

    #[test]
    fn runtime_display_error_replaces_generic_manifest_and_queue_errors() {
        let now = Utc::now();
        let runtime_version = crate::version::current_runtime_version();
        let runtime_major = runtime_version
            .split('.')
            .next()
            .and_then(|major| major.parse::<u64>().ok())
            .unwrap_or(0);
        let incompatible_version = format!("{}.0.0", runtime_major + 1);
        let mut build = Build {
            build_id: Uuid::now_v7(),
            project_id: Uuid::now_v7(),
            hash: "test-hash".to_string(),
            size: 1024,
            build_type_id: Build::BUILD_TYPE_BUNDLE,
            build_type: "bundle".to_string(),
            deployed: false,
            active: true,
            created_by_user_id: Uuid::now_v7(),
            created_at: now,
            updated_at: now,
            updated_by_user_id: None,
            active_toggle_at: None,
            active_toggle_by_user_id: None,
            storage_path: None,
            storage_backend: None,
            runtime_status: Build::RUNTIME_STATUS_FAILED.to_string(),
            runtime_ready_at: None,
            runtime_error: Some("Build manifest data could not be loaded".to_string()),
            deployment_sequence: 0,
            engine_version: Some(incompatible_version.clone()),
            hot_std_version: Some(incompatible_version.clone()),
        };

        assert_eq!(
            build.runtime_display_error_message(),
            Some(format!(
                "Build is incompatible with this Hot runtime: Bundle engine version {incompatible_version} is incompatible with runtime {runtime_version}; major versions must match"
            ))
        );

        // Builds that Hot 3.0.34 and earlier couldn't queue.
        for stored in [
            "Failed to enqueue deployment message: Failed to connect to Redis: queue.internal",
            "Cannot queue the deployment: Failed to connect to Redis: queue.internal",
        ] {
            build.runtime_error = Some(stored.to_string());
            assert_eq!(
                build.runtime_display_error_message().as_deref(),
                Some(Build::DEPLOYMENT_NOT_QUEUED)
            );
        }
    }

    #[tokio::test]
    async fn both_activation_paths_carry_dynamic_schedules_to_the_new_build() {
        for prepared in [false, true] {
            let db = test_db().await;
            let user = Uuid::now_v7();
            let (_, project) = insert_test_project(&db, &user).await;
            let old = insert_test_build(&db, &project, &user).await;
            let new = insert_test_build(&db, &project, &user).await;
            activate(&db, &old, &user, prepared).await;
            let schedule = insert_dynamic_schedule(&db, &old, 1).await;

            activate(&db, &new, &user, prepared).await;

            // The same schedule, with its args, now on the new build.
            let carried = super::super::Schedule::get_schedule(&db, &schedule)
                .await
                .unwrap();
            assert!(carried.active);
            assert_eq!(carried.build_id, new);
            assert_eq!(carried.value, Some(serde_json::json!([1])));
            assert!(carried.deactivated_at.is_none());
        }
    }

    /// Activating a build that already holds a schedule identical to a carried
    /// one (same function, timing and args), as a rollback can, keeps one of
    /// them armed, as arming it again would.
    #[tokio::test]
    async fn a_carried_schedule_merges_with_an_identical_one_on_the_new_build() {
        use super::super::Schedule;
        for prepared in [false, true] {
            let db = test_db().await;
            let user = Uuid::now_v7();
            let (_, project) = insert_test_project(&db, &user).await;
            let new = insert_test_build(&db, &project, &user).await;
            let old = insert_test_build(&db, &project, &user).await;
            activate(&db, &old, &user, prepared).await;
            // On the new build: an identical schedule left inactive, and one
            // still active.
            let inactive_twin = insert_dynamic_schedule(&db, &new, 1).await;
            Schedule::deactivate_schedule(&db, &inactive_twin)
                .await
                .unwrap();
            let active_twin = insert_dynamic_schedule(&db, &new, 2).await;
            let reactivated = insert_dynamic_schedule(&db, &old, 1).await;
            let duplicate = insert_dynamic_schedule(&db, &old, 2).await;
            let moved = insert_dynamic_schedule(&db, &old, 3).await;

            activate(&db, &new, &user, prepared).await;

            let get = |id: Uuid| {
                let db = db.clone();
                async move { Schedule::get_schedule(&db, &id).await.unwrap() }
            };
            assert!(get(inactive_twin).await.active, "the twin is armed again");
            assert!(get(active_twin).await.active);
            for merged in [reactivated, duplicate] {
                let merged = get(merged).await;
                assert!(!merged.active);
                assert_eq!(merged.build_id, old);
                assert_eq!(
                    merged.meta.unwrap()["deactivation-reason"],
                    "an identical schedule is on the deployed build"
                );
            }
            let moved = get(moved).await;
            assert!(moved.active);
            assert_eq!(moved.build_id, new);
        }
    }

    /// Rolling back to a build that holds a spent one-time `@at:` schedule
    /// must not cancel an active pending `@at:` schedule with the same call
    /// carried from the replaced build, and must keep the spent row's log intact.
    #[tokio::test]
    async fn rollback_with_spent_at_schedule_carries_pending_at_schedule_intact() {
        use super::super::{Schedule, ScheduleLog};
        for prepared in [false, true] {
            let db = test_db().await;
            let user = Uuid::now_v7();
            let (_, project) = insert_test_project(&db, &user).await;
            let target = insert_test_build(&db, &project, &user).await;
            let replaced = insert_test_build(&db, &project, &user).await;
            activate(&db, &target, &user, prepared).await;

            let cron = "@at:2030-01-01T00:00:00Z";
            let args = serde_json::json!(["job-1"]);

            // Spent one-time `@at:` schedule on `target`: already ran & logged, now inactive.
            let spent_id = Uuid::now_v7();
            Schedule::insert_schedule(
                &db,
                &spent_id,
                &target,
                cron,
                "::app",
                "once",
                None,
                Some(&args),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            ScheduleLog::insert(&db, &spent_id, None, Utc::now(), false)
                .await
                .unwrap();
            Schedule::deactivate_schedule(&db, &spent_id).await.unwrap();

            // Deploy `replaced` and arm a fresh pending `@at:` schedule with identical call.
            activate(&db, &replaced, &user, prepared).await;
            let pending_id = Uuid::now_v7();
            Schedule::insert_schedule(
                &db,
                &pending_id,
                &replaced,
                cron,
                "::app",
                "once",
                None,
                Some(&args),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

            // Roll back to `target`: `pending_id` must be carried active onto `target`,
            // while `spent_id` remains inactive with its history intact.
            activate(&db, &target, &user, prepared).await;

            let pending = Schedule::get_schedule(&db, &pending_id).await.unwrap();
            assert!(
                pending.active,
                "pending @at: schedule must not be cancelled by a spent row on the target build"
            );
            assert_eq!(pending.build_id, target);
            assert_eq!(pending.cron, cron);
            assert_eq!(pending.value, Some(args.clone()));

            let spent = Schedule::get_schedule(&db, &spent_id).await.unwrap();
            assert!(!spent.active, "spent @at: schedule must remain inactive");
            assert_eq!(spent.build_id, replaced);
            assert_eq!(
                spent.cron, cron,
                "spent row's cron must be restored verbatim"
            );
            let log_count = ScheduleLog::get_execution_count(&db, &spent_id)
                .await
                .unwrap();
            assert_eq!(
                log_count, 1,
                "spent row's schedule_log entry must stay intact"
            );
        }
    }

    /// Only the build an activation replaces holds schedules that can fire.
    /// A schedule still marked active on an older build, as deployments
    /// before 3.0.5 left them, stays there and never fires.
    #[tokio::test]
    async fn only_the_replaced_builds_schedules_are_carried() {
        use super::super::Schedule;
        for prepared in [false, true] {
            let db = test_db().await;
            let user = Uuid::now_v7();
            let (_, project) = insert_test_project(&db, &user).await;
            let older = insert_test_build(&db, &project, &user).await;
            let old = insert_test_build(&db, &project, &user).await;
            let new = insert_test_build(&db, &project, &user).await;
            activate(&db, &older, &user, prepared).await;
            activate(&db, &old, &user, prepared).await;
            // Left behind on a build replaced before.
            let leftover = insert_dynamic_schedule(&db, &older, 1).await;
            let pending = insert_dynamic_schedule(&db, &old, 2).await;

            activate(&db, &new, &user, prepared).await;

            let leftover = Schedule::get_schedule(&db, &leftover).await.unwrap();
            assert_eq!(leftover.build_id, older, "a leftover stays where it is");
            assert!(leftover.active);
            let pending = Schedule::get_schedule(&db, &pending).await.unwrap();
            assert_eq!(pending.build_id, new);
            assert!(pending.active);

            // A first activation replaces nothing, and carries nothing.
            let (_, fresh) = insert_test_project(&db, &user).await;
            let undeployed = insert_test_build(&db, &fresh, &user).await;
            let first = insert_test_build(&db, &fresh, &user).await;
            let waiting = insert_dynamic_schedule(&db, &undeployed, 3).await;
            activate(&db, &first, &user, prepared).await;
            assert_eq!(
                Schedule::get_schedule(&db, &waiting)
                    .await
                    .unwrap()
                    .build_id,
                undeployed
            );
        }
    }

    /// A schedule moves only between builds of one project.
    #[tokio::test]
    async fn a_schedule_never_moves_to_another_projects_build() {
        let db = test_db().await;
        let user = Uuid::now_v7();
        let (_, project) = insert_test_project(&db, &user).await;
        let (_, elsewhere) = insert_test_project(&db, &user).await;
        let build = insert_test_build(&db, &project, &user).await;
        let sibling = insert_test_build(&db, &project, &user).await;
        let foreign = insert_test_build(&db, &elsewhere, &user).await;
        let schedule = insert_dynamic_schedule(&db, &build, 1).await;
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db is SQLite");
        };
        let move_to = |target: Uuid| {
            sqlx::query("UPDATE schedule SET build_id = ? WHERE schedule_id = ?")
                .bind(target)
                .bind(schedule)
                .execute(pool)
        };

        for refused in [foreign, Uuid::now_v7()] {
            let error = move_to(refused).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Resource ownership is immutable"),
                "{error}"
            );
        }
        move_to(sibling).await.unwrap();
        let moved = super::super::Schedule::get_schedule(&db, &schedule)
            .await
            .unwrap();
        assert_eq!(moved.build_id, sibling);
    }

    /// The activation events of an environment, as (data, payload).
    async fn activation_events(
        db: &crate::db::DatabasePool,
        env: &Uuid,
    ) -> Vec<(serde_json::Value, serde_json::Value)> {
        let crate::db::DatabasePool::Sqlite(pool) = db else {
            panic!("test_db is SQLite");
        };
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT event_data, enqueue_payload FROM event WHERE env_id = ? AND event_type = ? ORDER BY event_id",
        )
        .bind(env)
        .bind(BUILD_ACTIVATED_EVENT)
        .fetch_all(pool)
        .await
        .unwrap();
        rows.into_iter()
            .map(|(data, payload)| {
                (
                    serde_json::from_str(&data).unwrap(),
                    serde_json::from_str(payload.as_deref().unwrap_or("null")).unwrap(),
                )
            })
            .collect()
    }

    async fn insert_dynamic_schedule(
        db: &crate::db::DatabasePool,
        build: &Uuid,
        step: i64,
    ) -> Uuid {
        let schedule = Uuid::now_v7();
        super::super::Schedule::insert_schedule(
            db,
            &schedule,
            build,
            "0 * * * * *",
            "::app",
            "work",
            None,
            Some(&serde_json::json!([step])),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        schedule
    }

    async fn activate(db: &crate::db::DatabasePool, build: &Uuid, user: &Uuid, prepared: bool) {
        if prepared {
            Build::request_bundle_deployment(db, build, user)
                .await
                .unwrap();
            assert!(
                Build::activate_prepared_build(db, build, user)
                    .await
                    .unwrap()
            );
        } else {
            Build::activate_build_directly(db, build, user)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn each_activation_publishes_one_event_with_its_schedule_counts() {
        for prepared in [false, true] {
            let db = test_db().await;
            let user = Uuid::now_v7();
            let (env, project) = insert_test_project(&db, &user).await;
            let project_name = crate::db::Project::get_project(&db, &project)
                .await
                .unwrap()
                .name;
            let old = insert_test_build(&db, &project, &user).await;
            let new = insert_test_build(&db, &project, &user).await;

            activate(&db, &old, &user, prepared).await;
            for step in 0..3 {
                insert_dynamic_schedule(&db, &old, step).await;
            }
            activate(&db, &new, &user, prepared).await;

            let events = activation_events(&db, &env).await;
            assert_eq!(events.len(), 2, "one event per activation");
            assert_eq!(
                events[0].0,
                serde_json::json!({
                    "project": project_name,
                    "build-id": old.to_string(),
                    "carried-schedules": 0,
                    "cancelled-schedules": 0,
                })
            );
            assert_eq!(
                events[1].0,
                serde_json::json!({
                    "project": project_name,
                    "build-id": new.to_string(),
                    "carried-schedules": 3,
                    "cancelled-schedules": 0,
                })
            );
        }
    }

    #[tokio::test]
    async fn an_activation_event_is_enqueued_by_the_outbox_sweep() {
        use crate::data::msg::Message;
        use crate::lang::event::queue::{EventMessage, recover_event_outbox};
        use crate::queue::{Queue, mem::MemQueue};

        let db = test_db().await;
        let user = Uuid::now_v7();
        let (env, project) = insert_test_project(&db, &user).await;
        let build = insert_test_build(&db, &project, &user).await;
        activate(&db, &build, &user, false).await;

        let queue: MemQueue<Message> =
            MemQueue::new(format!("test:activation:{}", Uuid::now_v7())).unwrap();
        assert_eq!(recover_event_outbox(&db, &queue, None).await.unwrap(), 1);

        let message = queue.dequeue().await.unwrap().expect("the event's packet");
        let event = EventMessage::try_from(message).unwrap().body.event;
        assert_eq!(event.event_type, BUILD_ACTIVATED_EVENT);
        assert_eq!(event.env_id, env);
        assert!(event.target_project_id.is_none());

        // Settled: a second sweep leaves it alone.
        assert_eq!(recover_event_outbox(&db, &queue, None).await.unwrap(), 0);
        assert_eq!(
            activation_events(&db, &env).await[0].1,
            serde_json::Value::Null
        );
    }

    #[tokio::test]
    async fn an_activation_that_changes_nothing_publishes_nothing() {
        let db = test_db().await;
        let user = Uuid::now_v7();
        let (env, project) = insert_test_project(&db, &user).await;
        let build = insert_test_build(&db, &project, &user).await;
        activate(&db, &build, &user, false).await;

        // Already live: nothing to activate.
        assert!(
            !Build::activate_prepared_build(&db, &build, &user)
                .await
                .unwrap()
        );
        assert_eq!(activation_events(&db, &env).await.len(), 1);
    }

    #[tokio::test]
    async fn test_build_runtime_readiness_defaults_and_deploy_metadata() {
        let db = test_db().await;
        let user_id = Uuid::now_v7();
        let (env_id, project_id) = insert_test_project(&db, &user_id).await;
        let build_id = insert_test_build(&db, &project_id, &user_id).await;

        let build = Build::get_build(&db, &build_id).await.unwrap();
        assert_eq!(build.runtime_status, Build::RUNTIME_STATUS_PENDING);
        assert_eq!(build.deployment_sequence, 0);
        assert!(build.runtime_ready_at.is_none());
        assert!(build.runtime_error.is_none());

        Build::deploy_build(&db, &build_id, &user_id).await.unwrap();

        let build = Build::get_build(&db, &build_id).await.unwrap();
        let project_sequence = crate::db::Project::get_deployment_sequence(&db, &project_id)
            .await
            .unwrap();
        let env_revision = crate::db::Env::get_runtime_revision(&db, &env_id)
            .await
            .unwrap();

        assert!(build.deployed);
        assert_eq!(build.runtime_status, Build::RUNTIME_STATUS_READY);
        assert_eq!(build.deployment_sequence, 1);
        assert_eq!(project_sequence, 1);
        assert_eq!(env_revision, 1);
        assert!(build.runtime_ready_at.is_some());
        assert!(build.runtime_error.is_none());
    }

    #[tokio::test]
    async fn test_bundle_deploy_request_keeps_existing_build_active_until_activation() {
        let db = test_db().await;
        let user_id = Uuid::now_v7();
        let (env_id, project_id) = insert_test_project(&db, &user_id).await;
        let old_build_id = insert_test_build(&db, &project_id, &user_id).await;
        let new_build_id = insert_test_build(&db, &project_id, &user_id).await;

        Build::activate_build_directly(&db, &old_build_id, &user_id)
            .await
            .unwrap();
        Build::request_bundle_deployment(&db, &new_build_id, &user_id)
            .await
            .unwrap();

        let old_build = Build::get_build(&db, &old_build_id).await.unwrap();
        let new_build = Build::get_build(&db, &new_build_id).await.unwrap();
        let project_sequence = crate::db::Project::get_deployment_sequence(&db, &project_id)
            .await
            .unwrap();
        let env_revision = crate::db::Env::get_runtime_revision(&db, &env_id)
            .await
            .unwrap();

        assert!(old_build.deployed);
        assert!(!new_build.deployed);
        assert_eq!(new_build.runtime_status, Build::RUNTIME_STATUS_PENDING);
        assert_eq!(new_build.deployment_sequence, project_sequence);
        assert_eq!(project_sequence, 2);
        assert_eq!(env_revision, 1);
        assert_eq!(
            Build::get_deployed_build_by_project(&db, &project_id)
                .await
                .unwrap()
                .map(|build| build.build_id),
            Some(old_build_id)
        );

        let activated = Build::activate_prepared_build(&db, &new_build_id, &user_id)
            .await
            .unwrap();
        let old_build = Build::get_build(&db, &old_build_id).await.unwrap();
        let new_build = Build::get_build(&db, &new_build_id).await.unwrap();
        let env_revision = crate::db::Env::get_runtime_revision(&db, &env_id)
            .await
            .unwrap();

        assert!(activated);
        assert!(!old_build.deployed);
        assert!(new_build.deployed);
        assert_eq!(new_build.runtime_status, Build::RUNTIME_STATUS_READY);
        assert_eq!(env_revision, 2);
    }

    #[tokio::test]
    async fn test_stale_bundle_candidate_cannot_activate_over_newer_request() {
        let db = test_db().await;
        let user_id = Uuid::now_v7();
        let (_, project_id) = insert_test_project(&db, &user_id).await;
        let active_build_id = insert_test_build(&db, &project_id, &user_id).await;
        let stale_build_id = insert_test_build(&db, &project_id, &user_id).await;
        let newest_build_id = insert_test_build(&db, &project_id, &user_id).await;

        Build::activate_build_directly(&db, &active_build_id, &user_id)
            .await
            .unwrap();
        Build::request_bundle_deployment(&db, &stale_build_id, &user_id)
            .await
            .unwrap();
        Build::request_bundle_deployment(&db, &newest_build_id, &user_id)
            .await
            .unwrap();

        let stale_build = Build::get_build(&db, &stale_build_id).await.unwrap();
        assert_eq!(stale_build.runtime_status, Build::RUNTIME_STATUS_SUPERSEDED);
        assert_eq!(
            stale_build.runtime_error.as_deref(),
            Some("superseded by newer deployment")
        );

        let activated_stale = Build::activate_prepared_build(&db, &stale_build_id, &user_id)
            .await
            .unwrap();
        assert!(!activated_stale);
        assert!(
            Build::get_build(&db, &active_build_id)
                .await
                .unwrap()
                .deployed
        );

        let activated_newest = Build::activate_prepared_build(&db, &newest_build_id, &user_id)
            .await
            .unwrap();
        assert!(activated_newest);
        assert!(
            Build::get_build(&db, &newest_build_id)
                .await
                .unwrap()
                .deployed
        );
    }

    #[tokio::test]
    async fn test_build_runtime_status_transitions() {
        let db = test_db().await;
        let user_id = Uuid::now_v7();
        let (_, project_id) = insert_test_project(&db, &user_id).await;
        let build_id = insert_test_build(&db, &project_id, &user_id).await;

        Build::mark_runtime_loading(&db, &build_id).await.unwrap();
        let build = Build::get_build(&db, &build_id).await.unwrap();
        assert_eq!(build.runtime_status, Build::RUNTIME_STATUS_LOADING);
        assert!(build.runtime_ready_at.is_none());
        assert!(build.runtime_error.is_none());

        Build::mark_runtime_failed(&db, &build_id, "classified failure")
            .await
            .unwrap();
        let build = Build::get_build(&db, &build_id).await.unwrap();
        assert_eq!(build.runtime_status, Build::RUNTIME_STATUS_FAILED);
        assert_eq!(build.runtime_error.as_deref(), Some("classified failure"));

        Build::mark_runtime_failed(
            &db,
            &build_id,
            "Failed to retrieve build 123 from storage: /private/tmp/secret-token",
        )
        .await
        .unwrap();
        let build = Build::get_build(&db, &build_id).await.unwrap();
        assert_eq!(
            build.runtime_error.as_deref(),
            Some("Build artifact could not be retrieved from storage")
        );

        Build::mark_runtime_superseded(&db, &build_id, "superseded")
            .await
            .unwrap();
        let build = Build::get_build(&db, &build_id).await.unwrap();
        assert_eq!(build.runtime_status, Build::RUNTIME_STATUS_SUPERSEDED);
        assert_eq!(build.runtime_error.as_deref(), Some("superseded"));

        Build::mark_runtime_ready(&db, &build_id).await.unwrap();
        let build = Build::get_build(&db, &build_id).await.unwrap();
        assert_eq!(build.runtime_status, Build::RUNTIME_STATUS_READY);
        assert!(build.runtime_ready_at.is_some());
        assert!(build.runtime_error.is_none());
    }

    #[tokio::test]
    async fn test_single_deployed_build_per_project_invariant() {
        let db = test_db().await;
        let user_id = Uuid::now_v7();
        let (_, project_id) = insert_test_project(&db, &user_id).await;
        let first_build_id = insert_test_build(&db, &project_id, &user_id).await;
        let second_build_id = insert_test_build(&db, &project_id, &user_id).await;

        match &db {
            crate::db::DatabasePool::Sqlite(pool) => {
                sqlx::query("UPDATE build SET deployed = 1 WHERE build_id = ?")
                    .bind(first_build_id)
                    .execute(pool)
                    .await
                    .unwrap();

                let err = sqlx::query("UPDATE build SET deployed = 1 WHERE build_id = ?")
                    .bind(second_build_id)
                    .execute(pool)
                    .await
                    .expect_err("second deployed build should violate unique index");
                assert!(
                    err.to_string().contains("UNIQUE constraint failed"),
                    "unexpected error: {err}"
                );
            }
            crate::db::DatabasePool::Postgres(_) => unreachable!("test_db returns SQLite"),
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_build_operations() {
        // Use an in-memory SQLite database for testing
        let conf = val!({
            "db": {
                "uri": "sqlite::memory:"
            }
        });
        let db = create_db_pool(&conf).await.unwrap();

        // Run migrations
        crate::db::run_migrations(&conf).await.unwrap();

        // Create test data
        let build_id = Uuid::now_v7();
        let org_id = Uuid::now_v7();
        let user_id = Uuid::now_v7();

        // Insert test user, org, and bundle first
        crate::db::User::insert_user(&db, &user_id, "test@example.com", Some("Test User"), None)
            .await
            .unwrap();
        crate::db::Org::insert_org(
            &db,
            &org_id,
            "Test Org",
            "test-org",
            "organization",
            &user_id,
        )
        .await
        .unwrap();
        // Insert test project first
        let project_id = Uuid::now_v7();
        let env_id = Uuid::now_v7();
        crate::db::Env::insert_env(&db, &env_id, &org_id, "test-env", &user_id)
            .await
            .unwrap();
        crate::db::Project::insert_project(&db, &project_id, &env_id, "test-project", &user_id)
            .await
            .unwrap();

        // Test insert_build
        Build::insert_build(
            &db,
            &build_id,
            &project_id,
            "test-hash",
            1024,
            Build::BUILD_TYPE_BUNDLE,
            &user_id,
        )
        .await
        .unwrap();

        // Test get_build
        let build = Build::get_build(&db, &build_id).await.unwrap();
        assert_eq!(build.hash, "test-hash");
        assert_eq!(build.size, 1024);
        assert_eq!(build.project_id, project_id);

        // Test get_builds_by_project
        let builds = Build::get_builds_by_project(&db, &project_id, None, None)
            .await
            .unwrap();
        assert_eq!(builds.len(), 1);
        assert_eq!(builds[0].build_id, build_id);
    }

    fn build_ids(builds: &[Build]) -> Vec<Uuid> {
        builds.iter().map(|b| b.build_id).collect()
    }

    #[tokio::test]
    async fn test_ready_bundle_runtime_builds_lists_deployed_ready() {
        let db = test_db().await;
        let user_id = Uuid::now_v7();
        let (_, project_id) = insert_test_project(&db, &user_id).await;
        let build_id = insert_test_build(&db, &project_id, &user_id).await;

        // Freshly uploaded build: not ready, and not recoverable (sequence 0).
        assert!(
            Build::get_ready_bundle_runtime_builds(&db, 100)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            Build::get_recoverable_bundle_deployments(&db, 100)
                .await
                .unwrap()
                .is_empty()
        );

        Build::deploy_build(&db, &build_id, &user_id).await.unwrap();

        let ready = Build::get_ready_bundle_runtime_builds(&db, 100)
            .await
            .unwrap();
        assert_eq!(build_ids(&ready), vec![build_id]);

        // A ready, deployed build is never a recovery candidate.
        assert!(
            Build::get_recoverable_bundle_deployments(&db, 100)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Startup recovery and a deployment's queued message both work on one
    /// build. Whichever comes second finds it live, and whatever it then
    /// reports must not take the build away: no handler matches a build that
    /// isn't ready, and nothing would say so.
    #[tokio::test]
    async fn a_late_status_leaves_a_live_build_live() {
        let db = test_db().await;
        let user_id = Uuid::now_v7();
        let (_, project_id) = insert_test_project(&db, &user_id).await;
        let build_id = insert_test_build(&db, &project_id, &user_id).await;
        Build::request_bundle_deployment(&db, &build_id, &user_id)
            .await
            .unwrap();
        assert!(
            Build::activate_prepared_build(&db, &build_id, &user_id)
                .await
                .unwrap()
        );
        let assert_live = async || {
            let build = Build::get_build(&db, &build_id).await.unwrap();
            assert!(build.deployed);
            assert_eq!(build.runtime_status, Build::RUNTIME_STATUS_READY);
            assert!(build.runtime_ready_at.is_some());
            assert!(build.runtime_error.is_none());
        };

        Build::mark_runtime_loading(&db, &build_id).await.unwrap();
        assert_live().await;
        Build::mark_runtime_superseded(&db, &build_id, "superseded")
            .await
            .unwrap();
        assert_live().await;
        Build::mark_runtime_failed(&db, &build_id, "failed")
            .await
            .unwrap();
        assert_live().await;

        // A new deployment of the same build is a new request: it can fail.
        Build::request_bundle_deployment(&db, &build_id, &user_id)
            .await
            .unwrap();
        Build::mark_runtime_failed(&db, &build_id, "failed")
            .await
            .unwrap();
        let build = Build::get_build(&db, &build_id).await.unwrap();
        assert_eq!(build.runtime_status, Build::RUNTIME_STATUS_FAILED);
    }

    /// Earlier releases could leave the requested build deployed and marked
    /// superseded. Nothing else would ever bring it back.
    #[tokio::test]
    async fn recovery_finds_a_deployed_build_marked_superseded() {
        let db = test_db().await;
        let user_id = Uuid::now_v7();
        let (_, project_id) = insert_test_project(&db, &user_id).await;
        let build_id = insert_test_build(&db, &project_id, &user_id).await;
        Build::request_bundle_deployment(&db, &build_id, &user_id)
            .await
            .unwrap();
        assert!(
            Build::activate_prepared_build(&db, &build_id, &user_id)
                .await
                .unwrap()
        );
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE build SET runtime_status = 'superseded' WHERE build_id = ?")
            .bind(build_id)
            .execute(pool)
            .await
            .unwrap();
        Build::invalidate_build_cache(&build_id);

        let recoverable = Build::get_recoverable_bundle_deployments(&db, 100)
            .await
            .unwrap();
        assert_eq!(build_ids(&recoverable), vec![build_id]);
        assert!(
            Build::activate_prepared_build(&db, &build_id, &user_id)
                .await
                .unwrap()
        );
        assert_eq!(
            Build::get_build(&db, &build_id)
                .await
                .unwrap()
                .runtime_status,
            Build::RUNTIME_STATUS_READY
        );

        // A superseded build no one deployed is what it says it is.
        let replaced = insert_test_build(&db, &project_id, &user_id).await;
        Build::mark_runtime_superseded(&db, &replaced, "superseded")
            .await
            .unwrap();
        assert!(
            Build::get_recoverable_bundle_deployments(&db, 100)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn test_recoverable_bundle_deployments_includes_interrupted_request() {
        let db = test_db().await;
        let user_id = Uuid::now_v7();
        let (_, project_id) = insert_test_project(&db, &user_id).await;
        let build_id = insert_test_build(&db, &project_id, &user_id).await;

        // A requested-but-never-activated deployment is what a worker rollout can
        // leave behind. It must be recoverable, but never appears in the ready set.
        Build::request_bundle_deployment(&db, &build_id, &user_id)
            .await
            .unwrap();

        let recoverable = Build::get_recoverable_bundle_deployments(&db, 100)
            .await
            .unwrap();
        assert_eq!(build_ids(&recoverable), vec![build_id]);
        assert!(
            Build::get_ready_bundle_runtime_builds(&db, 100)
                .await
                .unwrap()
                .is_empty()
        );

        // A build that failed to compile under a prior worker is still recoverable
        // (a newer worker may compile it successfully).
        Build::mark_runtime_failed(&db, &build_id, "compile failed")
            .await
            .unwrap();
        let recoverable = Build::get_recoverable_bundle_deployments(&db, 100)
            .await
            .unwrap();
        assert_eq!(build_ids(&recoverable), vec![build_id]);
    }

    #[tokio::test]
    async fn test_recoverable_excludes_uploaded_but_never_deployed_build() {
        let db = test_db().await;
        let user_id = Uuid::now_v7();
        let (_, project_id) = insert_test_project(&db, &user_id).await;
        let _build_id = insert_test_build(&db, &project_id, &user_id).await;

        // Pending, but the user never requested deployment (project + build stay at
        // sequence 0), so we must not auto-deploy it on worker startup.
        assert!(
            Build::get_recoverable_bundle_deployments(&db, 100)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn test_recoverable_excludes_project_with_active_ready_build() {
        let db = test_db().await;
        let user_id = Uuid::now_v7();
        let (_, project_id) = insert_test_project(&db, &user_id).await;
        let old_build_id = insert_test_build(&db, &project_id, &user_id).await;
        let new_build_id = insert_test_build(&db, &project_id, &user_id).await;

        Build::activate_build_directly(&db, &old_build_id, &user_id)
            .await
            .unwrap();
        Build::request_bundle_deployment(&db, &new_build_id, &user_id)
            .await
            .unwrap();

        // The project is still served by the old ready build, so the pending new
        // build must not be recovered out from under it.
        assert!(
            Build::get_recoverable_bundle_deployments(&db, 100)
                .await
                .unwrap()
                .is_empty()
        );

        // Only the still-serving build is warmed.
        let ready = Build::get_ready_bundle_runtime_builds(&db, 100)
            .await
            .unwrap();
        assert_eq!(build_ids(&ready), vec![old_build_id]);
    }
}
