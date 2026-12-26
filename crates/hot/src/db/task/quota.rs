use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use super::{Task, TaskError};
use crate::db::{DatabasePool, DatabaseScope, Features, MaintenanceOperation};

type TaskAccountPlan<T> = (
    Option<T>,
    Option<String>,
    Option<chrono::DateTime<Utc>>,
    Option<chrono::DateTime<Utc>>,
);

/// Lifecycle, org overrides, and active plan of a task's account, in one query
/// inside the Billing transaction.
const PG_TASK_ACCOUNT_STATE: &str = "SELECT \
    (e.active AND o.active AND o.lifecycle_state='active' \
     AND r.active AND r.lifecycle_state='active' AND r.parent_org_id IS NULL), \
    r.features, \
    CASE WHEN op.org_plan_id IS NULL THEN NULL \
         WHEN op.status_id = 1 THEN COALESCE(p.features,'{}'::jsonb) \
         ELSE '{}'::jsonb END, \
    CASE WHEN op.status_id = 1 THEN p.plan_id ELSE NULL END, \
    op.current_period_start, \
    op.current_period_end \
    FROM env e \
    JOIN org o ON o.org_id=e.org_id \
    JOIN org r ON r.org_id=CASE WHEN o.parent_org_id IS NULL THEN o.org_id ELSE o.parent_org_id END \
    LEFT JOIN org_plan op ON op.org_id=r.org_id \
    LEFT JOIN plan p ON p.plan_uuid=op.plan_uuid \
    WHERE e.env_id=$1 AND e.org_id=$2 AND r.org_id=$3";
type PgTaskAccountRow = (
    bool,
    Option<Value>,
    Option<Value>,
    Option<String>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
);

const SQLITE_TASK_PLAN: &str = "SELECT CASE WHEN op.status_id = 1 THEN COALESCE(p.features,'{}') ELSE '{}' END,CASE WHEN op.status_id = 1 THEN p.plan_id ELSE NULL END,op.current_period_start,op.current_period_end FROM org_plan op JOIN plan p ON p.plan_uuid=op.plan_uuid WHERE op.org_id=?";

/// Backend-resolved maximum billable execution. The worker computes this from
/// the same effective resource profile and timeout used to execute the task.
#[derive(Debug, Clone, Copy)]
pub struct TaskQuotaReservation {
    pub compute_units: i64,
    pub duration_ms: i64,
}

/// What an account's limits and usage leave for a container, as read once by
/// [`Task::container_capacity`].
pub struct ContainerCapacity {
    account: Uuid,
    plan: Option<Value>,
    overrides: Option<Value>,
    is_free: bool,
    usage: (i64, i64, i64, i64, i64),
}

impl ContainerCapacity {
    /// The organization that the limits and the usage belong to: the
    /// environment's own, or its parent.
    pub fn account(&self) -> Uuid {
        self.account
    }

    pub fn features(&self) -> Features {
        claim_features(self.plan.as_ref(), self.overrides.as_ref())
    }

    /// The capacity check a claim makes. `AccountLimit` means a claim now would
    /// be turned away until one of the account's running tasks finishes.
    pub fn check(&self, reserve: &TaskQuotaReservation) -> Result<(), TaskError> {
        check_capacity(
            self.plan.as_ref(),
            self.overrides.as_ref(),
            self.is_free,
            true,
            reserve,
            self.usage,
        )
    }
}

/// A box that can be waiting for one of its account's running tasks to finish.
#[derive(sqlx::FromRow)]
pub struct WaitingContainer {
    pub task_id: Uuid,
    pub env_id: Uuid,
    pub args: Option<Value>,
}

impl Task {
    pub async fn count_reserved_containers_for_account(
        db: &DatabasePool,
        org: &Uuid,
    ) -> Result<i64, TaskError> {
        let root = crate::db::Org::billing_owner_id_for(db, org)
            .await
            .map_err(|e| TaskError::Database(sqlx::Error::Protocol(e.to_string())))?;
        let billing = db.with_scope(DatabaseScope::Maintenance {
            operation: MaintenanceOperation::Billing,
            org_id: Some(root),
        });
        let sql = "SELECT CAST(COALESCE(SUM(u.active_containers),0) AS BIGINT) FROM usage_task u JOIN org o ON o.org_id=u.org_id WHERE o.org_id=$1 OR o.parent_org_id=$1";
        Ok(match &billing {
            DatabasePool::Postgres(pool) => {
                sqlx::query_scalar(sql).bind(root).fetch_one(pool).await?
            }
            DatabasePool::Sqlite(pool) => {
                sqlx::query_scalar(sql).bind(root).fetch_one(pool).await?
            }
        })
    }

    pub async fn quota_reservation(
        db: &DatabasePool,
        task_id: &Uuid,
    ) -> Result<TaskQuotaReservation, TaskError> {
        let (compute_units, duration_ms): (i64, i64) =
            match db {
                DatabasePool::Postgres(pool) => sqlx::query_as(
                    "SELECT reserved_compute_units,reserved_duration_ms FROM task WHERE task_id=$1",
                )
                .bind(task_id)
                .fetch_one(pool)
                .await?,
                DatabasePool::Sqlite(pool) => sqlx::query_as(
                    "SELECT reserved_compute_units,reserved_duration_ms FROM task WHERE task_id=?",
                )
                .bind(task_id)
                .fetch_one(pool)
                .await?,
            };
        Ok(TaskQuotaReservation {
            compute_units,
            duration_ms,
        })
    }

    /// Discovery only; callers must verify local runtime ownership and termination
    /// before settling. An old heartbeat alone never releases cancelled capacity.
    pub async fn unsettled_cancelled_containers(db: &DatabasePool) -> Result<Vec<Task>, TaskError> {
        match db {
            DatabasePool::Postgres(pool) => Ok(crate::db::collect_decodable(sqlx::query_as("SELECT t.*,ts.name AS status FROM task t JOIN task_status ts ON ts.task_status_id=t.task_status_id WHERE t.task_status_id=5 AND t.task_type='container' AND t.reserved_duration_ms>0").fetch(pool)).await?),
            DatabasePool::Sqlite(pool) => Ok(crate::db::collect_decodable(sqlx::query_as("SELECT t.*,ts.name AS status FROM task t JOIN task_status ts ON ts.task_status_id=t.task_status_id WHERE t.task_status_id=5 AND t.task_type='container' AND t.reserved_duration_ms>0").fetch(pool)).await?),
        }
    }

    /// Settle a cancelled row that no worker owns: `release_worker` cleared
    /// its `worker_id` before the cancel landed, so the owner fence of
    /// `Task::complete` can never match it. Applies only while the row is
    /// still cancelled, unsettled and ownerless. Returns true when settled.
    pub async fn settle_ownerless_cancelled(
        db: &DatabasePool,
        task_id: &Uuid,
        result: &Value,
        duration_ms: i64,
    ) -> Result<bool, TaskError> {
        let now = Utc::now();
        let rows = match db {
            DatabasePool::Postgres(pool) => sqlx::query("UPDATE task SET stop_time=$2,duration_ms=$3,result=$4,reserved_compute_units=0,reserved_duration_ms=0 WHERE task_id=$1 AND task_status_id=5 AND reserved_duration_ms>0 AND worker_id IS NULL")
                .bind(task_id).bind(now).bind(duration_ms).bind(result).execute(pool).await?.rows_affected(),
            DatabasePool::Sqlite(pool) => sqlx::query("UPDATE task SET stop_time=?2,duration_ms=?3,result=?4,reserved_compute_units=0,reserved_duration_ms=0 WHERE task_id=?1 AND task_status_id=5 AND reserved_duration_ms>0 AND worker_id IS NULL")
                .bind(task_id).bind(now).bind(duration_ms).bind(result.to_string()).execute(pool).await?.rows_affected(),
        };
        Ok(rows == 1)
    }

    /// The container capacity of the account of `env_id`, read without the
    /// claim's account lock. It reserves nothing and admits nothing: only a
    /// claim does.
    pub async fn container_capacity(
        db: &DatabasePool,
        env_id: &Uuid,
    ) -> Result<ContainerCapacity, TaskError> {
        const OWNERS: &str = "SELECT e.org_id,COALESCE(o.parent_org_id,o.org_id) \
             FROM env e JOIN org o ON o.org_id=e.org_id WHERE e.env_id=$1";
        let limited =
            |overrides: &Option<Value>, plan: &Option<Value>, plan_id: &Option<String>| {
                let is_free = plan_id.as_deref() == Some("hot-free");
                usage_required(plan.as_ref(), overrides.as_ref(), is_free, true)
            };
        let now = Utc::now();
        let (account, overrides, plan, plan_id, usage) = match db {
            DatabasePool::Postgres(pool) => {
                let mut tx = pool.begin().await?;
                let (org_id, root_id): (Uuid, Uuid) = sqlx::query_as(OWNERS)
                    .bind(env_id)
                    .fetch_one(&mut *tx)
                    .await?;
                DatabaseScope::Maintenance {
                    operation: MaintenanceOperation::Billing,
                    org_id: Some(root_id),
                }
                .apply_to_connection(&mut tx)
                .await?;
                let (_, overrides, plan_features, plan_id, period_start, period_end): PgTaskAccountRow =
                    sqlx::query_as(PG_TASK_ACCOUNT_STATE)
                        .bind(env_id)
                        .bind(org_id)
                        .bind(root_id)
                        .fetch_one(&mut *tx)
                        .await?;
                let usage = if limited(&overrides, &plan_features, &plan_id) {
                    let period =
                        crate::db::subscription::monthly_usage_start(now, period_start, period_end);
                    crate::db::usage::task_usage_postgres(&mut tx, root_id, period).await?
                } else {
                    (0, 0, 0, 0, 0)
                };
                tx.commit().await?;
                (root_id, overrides, plan_features, plan_id, usage)
            }
            DatabasePool::Sqlite(pool) => {
                let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
                let (_, root_id): (Uuid, Uuid) = sqlx::query_as(OWNERS)
                    .bind(env_id)
                    .fetch_one(&mut *tx)
                    .await?;
                let overrides: Option<String> =
                    sqlx::query_scalar("SELECT features FROM org WHERE org_id=?")
                        .bind(root_id)
                        .fetch_one(&mut *tx)
                        .await?;
                let plan: Option<TaskAccountPlan<String>> = sqlx::query_as(SQLITE_TASK_PLAN)
                    .bind(root_id)
                    .fetch_optional(&mut *tx)
                    .await?;
                let period = crate::db::subscription::monthly_usage_start(
                    now,
                    plan.as_ref().and_then(|p| p.2),
                    plan.as_ref().and_then(|p| p.3),
                );
                let (plan_features, plan_id) = plan.map_or((None, None), |p| (p.0, p.1));
                let overrides = parse_features(overrides)?;
                let plan_features = parse_features(plan_features)?;
                let usage = if limited(&overrides, &plan_features, &plan_id) {
                    crate::db::usage::task_usage_sqlite(&mut tx, root_id, period).await?
                } else {
                    (0, 0, 0, 0, 0)
                };
                tx.commit().await?;
                (root_id, overrides, plan_features, plan_id, usage)
            }
        };
        Ok(ContainerCapacity {
            account,
            is_free: plan_id.as_deref() == Some("hot-free"),
            plan,
            overrides,
            usage,
        })
    }

    /// Queued containers in the account of the task `beside` that a worker has
    /// already tried to claim, longest waiting first: those that can be waiting
    /// for one of the account's running tasks to finish. One no worker has tried
    /// is still on its way there, or, a policy retry, not due yet.
    pub async fn waiting_containers(
        db: &DatabasePool,
        beside: &Uuid,
        limit: i64,
    ) -> Result<Vec<WaitingContainer>, TaskError> {
        let sql = "SELECT t.task_id,t.env_id,t.args \
             FROM (SELECT COALESCE(bo.parent_org_id,bo.org_id) AS org_id \
                   FROM task bt JOIN env be ON be.env_id=bt.env_id \
                   JOIN org bo ON bo.org_id=be.org_id WHERE bt.task_id=$1) root \
             JOIN org r ON r.org_id=root.org_id \
             JOIN org o ON o.org_id=root.org_id OR o.parent_org_id=root.org_id \
             JOIN env e ON e.org_id=o.org_id \
             JOIN task t ON t.env_id=e.env_id \
             JOIN build b ON b.build_id=t.build_id \
             JOIN project p ON p.project_id=b.project_id \
             WHERE t.task_status_id=1 AND t.task_type='container' AND t.timing IS NOT NULL \
               AND e.active=true AND o.active=true AND r.active=true AND p.active=true \
               AND o.lifecycle_state='active' AND r.lifecycle_state='active' \
             ORDER BY t.created_at,t.task_id LIMIT $2";
        Ok(match db {
            DatabasePool::Postgres(pool) => {
                sqlx::query_as(sql)
                    .bind(beside)
                    .bind(limit)
                    .fetch_all(pool)
                    .await?
            }
            DatabasePool::Sqlite(pool) => {
                sqlx::query_as(sql)
                    .bind(beside)
                    .bind(limit)
                    .fetch_all(pool)
                    .await?
            }
        })
    }

    /// Claim and reserve account capacity in one root-locked transaction.
    /// A quota error leaves the task queued for a later delivery. A false result
    /// means another claim or terminal transition already won.
    pub async fn claim_for_worker_with_quota(
        db: &DatabasePool,
        task_id: &Uuid,
        worker_id: &str,
        reserve: TaskQuotaReservation,
    ) -> Result<bool, TaskError> {
        Self::claim_for_worker_with_quota_and_timing(db, task_id, worker_id, reserve, None).await
    }

    /// Like [`Self::claim_for_worker_with_quota`], optionally merging
    /// `initial_timing` into `task.timing` in the same `UPDATE task` statement
    /// so workers do not pay a separate synchronous `Task::set_timing` tx.
    pub async fn claim_for_worker_with_quota_and_timing(
        db: &DatabasePool,
        task_id: &Uuid,
        worker_id: &str,
        reserve: TaskQuotaReservation,
        initial_timing: Option<&serde_json::Value>,
    ) -> Result<bool, TaskError> {
        if reserve.compute_units < 0 || reserve.duration_ms <= 0 {
            return Err(TaskError::QuotaExhausted(
                "Invalid task quota reservation".into(),
            ));
        }
        let now = Utc::now();
        match db {
            DatabasePool::Postgres(pool) => {
                // Read task status/type and resolve env/org/root ownership in
                // one lightweight query under the caller's exact scope instead
                // of separate Task::get + Env::get_env + Org::billing_owner_id_for.
                let row: Option<(i16, String, Uuid, Uuid, Uuid)> = sqlx::query_as(
                    "SELECT t.task_status_id, t.task_type, t.env_id, e.org_id, \
                            COALESCE(o.parent_org_id, o.org_id) \
                     FROM task t \
                     JOIN env e ON e.env_id = t.env_id \
                     JOIN org o ON o.org_id = e.org_id \
                     WHERE t.task_id = $1",
                )
                .bind(task_id)
                .fetch_optional(pool)
                .await?;
                let Some((task_status_id, task_type, task_env_id, env_org_id, root_id)) = row
                else {
                    return Err(TaskError::NotFound);
                };
                if task_status_id != 1 {
                    return Ok(false);
                }
                let container = task_type == "container";
                if container && reserve.compute_units == 0 {
                    return Err(TaskError::QuotaExhausted(
                        "Container claim requires a compute reservation".into(),
                    ));
                }
                if !matches!(
                    pool.scope()?,
                    DatabaseScope::Environment { org_id, env_id }
                        if org_id == env_org_id && env_id == task_env_id
                ) {
                    return Err(TaskError::QuotaExceeded(
                        "Task claim requires its exact environment scope".into(),
                    ));
                }
                let billing = db.with_scope(DatabaseScope::Maintenance {
                    operation: MaintenanceOperation::Billing,
                    org_id: Some(root_id),
                });
                let DatabasePool::Postgres(billing_pool) = &billing else {
                    unreachable!()
                };

                let mut tx = billing_pool.begin().await?;
                let (admitted, overrides, plan_features, plan_id, period_start, period_end): PgTaskAccountRow =
                    sqlx::query_as(PG_TASK_ACCOUNT_STATE)
                        .bind(task_env_id)
                        .bind(env_org_id)
                        .bind(root_id)
                        .fetch_one(&mut *tx)
                        .await?;
                let is_free = plan_id.as_deref() == Some("hot-free");
                let needs_usage = usage_required(
                    plan_features.as_ref(),
                    overrides.as_ref(),
                    is_free,
                    container,
                );
                // Lock the account root only for a limit that reads usage or
                // caps monthly runs. NO KEY UPDATE doesn't block foreign-key
                // checks on inserts that reference the org. A malformed run
                // limit counts as limited.
                let run_limit_res =
                    crate::db::run::quota::run_limit(plan_features.as_ref(), overrides.as_ref());
                let lock_root =
                    needs_usage || run_limit_res.as_ref().map_or(true, |limit| *limit >= 0);

                if !lock_root {
                    // Unlimited account: no root lock or usage counter needed.
                    // Admit the run ledger row under the already-active Billing
                    // scope, then switch once to Environment scope to atomically
                    // claim the queued task row. A concurrent claim loser rolls
                    // back the whole transaction including the admission insert.
                    // (If a plan flips from unlimited to limited mid-claim while
                    // two workers race on the same task_id, PostgreSQL aborts one
                    // with 40P01 and the worker retries it as an infra error.)
                    if !admitted {
                        return Err(TaskError::Suspended);
                    }
                    let period =
                        crate::db::subscription::monthly_usage_start(now, period_start, period_end);
                    check_capacity(
                        plan_features.as_ref(),
                        overrides.as_ref(),
                        is_free,
                        container,
                        &reserve,
                        (0, 0, 0, 0, 0),
                    )?;
                    let limit = run_limit_res.map_err(admission_error)?;
                    crate::db::run::quota::admit_run_with_account_postgres(
                        &mut tx,
                        root_id,
                        env_org_id,
                        task_env_id,
                        *task_id,
                        limit,
                        period,
                        now,
                    )
                    .await
                    .map_err(admission_error)?;
                    DatabaseScope::Environment {
                        org_id: env_org_id,
                        env_id: task_env_id,
                    }
                    .apply_to_connection(&mut tx)
                    .await?;
                    let changed = sqlx::query(
                        "UPDATE task SET task_status_id=2,start_time=$2,worker_id=$3,\
                         last_heartbeat_at=clock_timestamp(),reserved_compute_units=$4,\
                         reserved_duration_ms=$5,\
                         timing=CASE WHEN $6::jsonb IS NOT NULL THEN COALESCE(timing,'{}'::jsonb)||$6::jsonb ELSE timing END \
                         WHERE task_id=$1 AND task_status_id=1",
                    )
                    .bind(task_id)
                    .bind(now)
                    .bind(worker_id)
                    .bind(reserve.compute_units)
                    .bind(reserve.duration_ms)
                    .bind(initial_timing)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                    if changed == 0 {
                        tx.rollback().await?;
                        return Ok(false);
                    }
                    tx.commit().await?;
                    return Ok(true);
                }

                // Metered / limited account: initialize any new period's usage
                // counters outside the account lock ONLY when a counter is
                // actually missing or on an older period (the steady-state
                // path stays inside the already-open transaction).
                if needs_usage {
                    let period =
                        crate::db::subscription::monthly_usage_start(now, period_start, period_end);
                    if crate::db::usage::has_stale_task_period_pg(&mut tx, root_id, period).await? {
                        tx.rollback().await?;
                        if !crate::db::usage::prepare_task_period(&billing, root_id, period).await?
                        {
                            return Err(TaskError::QuotaExceeded(
                                "Usage counters are still moving to the new billing period".into(),
                            ));
                        }
                        tx = billing_pool.begin().await?;
                    }
                }
                // Preserve strict org -> task lock order to prevent deadlocks.
                sqlx::query("SELECT org_id FROM org WHERE org_id=$1 FOR NO KEY UPDATE")
                    .bind(root_id)
                    .execute(&mut *tx)
                    .await?;
                // Row locks also require UPDATE policy visibility. Billing
                // authority can read sibling tasks, but may not mutate them.
                // Lock this candidate under its verified environment first.
                DatabaseScope::Environment {
                    org_id: env_org_id,
                    env_id: task_env_id,
                }
                .apply_to_connection(&mut tx)
                .await?;
                let queued: bool = sqlx::query_scalar(
                    "SELECT task_status_id=1 FROM task WHERE task_id=$1 FOR UPDATE",
                )
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await?;
                if !queued {
                    tx.rollback().await?;
                    return Ok(false);
                }
                DatabaseScope::Maintenance {
                    operation: MaintenanceOperation::Billing,
                    org_id: Some(root_id),
                }
                .apply_to_connection(&mut tx)
                .await?;
                // Re-read lifecycle, overrides, and plan freshly under the root lock.
                let (admitted, overrides, plan_features, plan_id, period_start, period_end): PgTaskAccountRow =
                    sqlx::query_as(PG_TASK_ACCOUNT_STATE)
                        .bind(task_env_id)
                        .bind(env_org_id)
                        .bind(root_id)
                        .fetch_one(&mut *tx)
                        .await?;
                if !admitted {
                    return Err(TaskError::Suspended);
                }
                let period =
                    crate::db::subscription::monthly_usage_start(now, period_start, period_end);
                let is_free = plan_id.as_deref() == Some("hot-free");
                let usage: (i64, i64, i64, i64, i64) = if !usage_required(
                    plan_features.as_ref(),
                    overrides.as_ref(),
                    is_free,
                    container,
                ) {
                    (0, 0, 0, 0, 0)
                } else {
                    crate::db::usage::task_usage_postgres(&mut tx, root_id, period).await?
                };
                check_capacity(
                    plan_features.as_ref(),
                    overrides.as_ref(),
                    is_free,
                    container,
                    &reserve,
                    usage,
                )?;
                let limit =
                    crate::db::run::quota::run_limit(plan_features.as_ref(), overrides.as_ref())
                        .map_err(admission_error)?;
                crate::db::run::quota::admit_run_with_account_postgres(
                    &mut tx,
                    root_id,
                    env_org_id,
                    task_env_id,
                    *task_id,
                    limit,
                    period,
                    now,
                )
                .await
                .map_err(admission_error)?;
                DatabaseScope::Environment {
                    org_id: env_org_id,
                    env_id: task_env_id,
                }
                .apply_to_connection(&mut tx)
                .await?;
                let changed = sqlx::query(
                    "UPDATE task SET task_status_id=2,start_time=$2,worker_id=$3,\
                     last_heartbeat_at=clock_timestamp(),reserved_compute_units=$4,\
                     reserved_duration_ms=$5,\
                     timing=CASE WHEN $6::jsonb IS NOT NULL THEN COALESCE(timing,'{}'::jsonb)||$6::jsonb ELSE timing END \
                     WHERE task_id=$1 AND task_status_id=1",
                )
                .bind(task_id)
                .bind(now)
                .bind(worker_id)
                .bind(reserve.compute_units)
                .bind(reserve.duration_ms)
                .bind(initial_timing)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if changed == 0 {
                    tx.rollback().await?;
                    return Ok(false);
                }
                tx.commit().await?;
                Ok(true)
            }
            DatabasePool::Sqlite(_) => {
                // Read through the caller's already-authorized exact task scope first.
                let task = Self::get(db, task_id).await?;
                if task.task_status_id != 1 {
                    return Ok(false);
                }
                if task.task_type == "container" && reserve.compute_units == 0 {
                    return Err(TaskError::QuotaExhausted(
                        "Container claim requires a compute reservation".into(),
                    ));
                }
                let env = crate::db::env::Env::get_env(db, &task.env_id)
                    .await
                    .map_err(|e| {
                        TaskError::QuotaExceeded(format!("Cannot resolve task owner: {e}"))
                    })?;
                let root_id = crate::db::org::Org::billing_owner_id_for(db, &env.org_id)
                    .await
                    .map_err(|e| {
                        TaskError::QuotaExceeded(format!("Cannot resolve task account: {e}"))
                    })?;
                let billing = db.with_scope(DatabaseScope::Maintenance {
                    operation: MaintenanceOperation::Billing,
                    org_id: Some(root_id),
                });
                let DatabasePool::Sqlite(pool) = &billing else {
                    unreachable!()
                };
                let mut tx = pool.begin().await?;
                sqlx::query("UPDATE org SET updated_at=updated_at WHERE org_id=?")
                    .bind(root_id)
                    .execute(&mut *tx)
                    .await?;
                let overrides: Option<String> =
                    sqlx::query_scalar("SELECT features FROM org WHERE org_id=?")
                        .bind(root_id)
                        .fetch_one(&mut *tx)
                        .await?;
                let queued: bool =
                    sqlx::query_scalar("SELECT task_status_id=1 FROM task WHERE task_id=?")
                        .bind(task_id)
                        .fetch_one(&mut *tx)
                        .await?;
                if !queued {
                    tx.rollback().await?;
                    return Ok(false);
                }
                let admitted: bool = sqlx::query_scalar("SELECT e.active AND o.active AND o.lifecycle_state='active' AND r.active AND r.lifecycle_state='active' FROM env e JOIN org o ON o.org_id=e.org_id JOIN org r ON r.org_id=CASE WHEN o.parent_org_id IS NULL THEN o.org_id ELSE o.parent_org_id END WHERE e.env_id=?")
                    .bind(task.env_id).fetch_one(&mut *tx).await?;
                if !admitted {
                    return Err(TaskError::Suspended);
                }
                let plan: Option<TaskAccountPlan<String>> = sqlx::query_as(SQLITE_TASK_PLAN)
                    .bind(root_id)
                    .fetch_optional(&mut *tx)
                    .await?;
                let period = crate::db::subscription::monthly_usage_start(
                    now,
                    plan.as_ref().and_then(|p| p.2),
                    plan.as_ref().and_then(|p| p.3),
                );
                let overrides = parse_features(overrides)?;
                let plan_features = parse_features(plan.as_ref().and_then(|p| p.0.clone()))?;
                let is_free = plan
                    .as_ref()
                    .is_some_and(|p| p.1.as_deref() == Some("hot-free"));
                let container = task.task_type == "container";
                let usage: (i64, i64, i64, i64, i64) = if !usage_required(
                    plan_features.as_ref(),
                    overrides.as_ref(),
                    is_free,
                    container,
                ) {
                    (0, 0, 0, 0, 0)
                } else {
                    crate::db::usage::task_usage_sqlite(&mut tx, root_id, period).await?
                };
                check_capacity(
                    plan_features.as_ref(),
                    overrides.as_ref(),
                    is_free,
                    container,
                    &reserve,
                    usage,
                )?;
                {
                    crate::db::run::quota::admit_sqlite(&mut tx, env.org_id, task.env_id, *task_id)
                        .await
                        .map_err(admission_error)?;
                }
                let changed=sqlx::query("UPDATE task SET task_status_id=2,start_time=?,worker_id=?,last_heartbeat_at=?,reserved_compute_units=?,reserved_duration_ms=? WHERE task_id=? AND task_status_id=1")
                    .bind(now).bind(worker_id).bind(now).bind(reserve.compute_units).bind(reserve.duration_ms).bind(task_id).execute(&mut *tx).await?.rows_affected();
                if changed == 0 {
                    tx.rollback().await?;
                    return Ok(false);
                }
                tx.commit().await?;
                Ok(true)
            }
        }
    }
}

fn parse_features(json: Option<String>) -> Result<Option<Value>, TaskError> {
    json.map(|s| {
        serde_json::from_str(&s)
            .map_err(|_| TaskError::QuotaExhausted("Malformed account features".into()))
    })
    .transpose()
}

/// Run admission failures other than suspension cannot clear by retrying this
/// claim: the account limit holds for the rest of the billing period.
fn admission_error(error: crate::db::run::RunError) -> TaskError {
    match error {
        crate::db::run::RunError::Database(error) => TaskError::Database(error),
        crate::db::run::RunError::Suspended(_) => TaskError::Suspended,
        _ => TaskError::QuotaExhausted(error.to_string()),
    }
}

fn claim_features(plan: Option<&Value>, overrides: Option<&Value>) -> Features {
    Features::for_account(plan, overrides)
}

/// Whether any limit in `check_capacity` reads account usage; unlimited
/// accounts skip the aggregate over their task history.
fn usage_required(
    plan: Option<&Value>,
    overrides: Option<&Value>,
    is_free: bool,
    container: bool,
) -> bool {
    let features = claim_features(plan, overrides);
    // Compute units meter containers only; a code task never spends them.
    (container && (features.box_concurrent_tasks() >= 0 || features.compute_units_budget() > 0))
        || (is_free
            && (features.compute_units_per_month() >= 0 || features.task_minutes_per_month() >= 0))
}

fn check_capacity(
    plan: Option<&Value>,
    overrides: Option<&Value>,
    is_free: bool,
    container: bool,
    reserve: &TaskQuotaReservation,
    usage: (i64, i64, i64, i64, i64),
) -> Result<(), TaskError> {
    let features = claim_features(plan, overrides);
    let concurrent = features.box_concurrent_tasks();
    // No container capacity will ever free up: fail instead of retrying.
    if container && concurrent == 0 {
        return Err(TaskError::QuotaExhausted(
            "Container tasks are disabled on this account".into(),
        ));
    }
    if container && concurrent >= 0 && usage.0 >= concurrent {
        return Err(TaskError::AccountLimit(
            "Account concurrent container limit reached".into(),
        ));
    }
    let monthly = features.compute_units_per_month();
    if container && monthly == 0 {
        return Err(TaskError::QuotaExhausted(
            "Container tasks are disabled on this account".into(),
        ));
    }
    let total = usage
        .1
        .checked_add(usage.2)
        .and_then(|v| v.checked_add(reserve.compute_units));
    let budget = features.compute_units_budget();
    if container
        && ((budget > 0 && total.is_none_or(|v| v > budget))
            || (is_free && monthly >= 0 && total.is_none_or(|v| v > monthly)))
    {
        // Only running reservations can free capacity during this period.
        let message = "Account compute quota cannot cover this task's maximum execution; reduce its timeout or increase capacity".to_string();
        return Err(if usage.1 == 0 {
            TaskError::QuotaExhausted(message)
        } else {
            TaskError::AccountLimit(message)
        });
    }
    let minutes = i64::from(features.task_minutes_per_month());
    if is_free
        && minutes >= 0
        && usage
            .3
            .checked_add(usage.4)
            .and_then(|v| v.checked_add(reserve.duration_ms))
            .is_none_or(|v| v > minutes.saturating_mul(60_000))
    {
        let message =
            "Account task-minute quota cannot cover this task's maximum execution".to_string();
        return Err(if usage.3 == 0 {
            TaskError::QuotaExhausted(message)
        } else {
            TaskError::AccountLimit(message)
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::task::TaskStatus;

    async fn fixture(features: &str) -> (DatabasePool, Uuid, Uuid, Uuid) {
        let db = crate::db::test_db().await;
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let root = Uuid::now_v7();
        sqlx::query("INSERT INTO org (org_id,name,slug,org_type,features,created_by_user_id) VALUES (?,'Root',?,'organization',?,?)")
            .bind(root).bind(root.to_string()).bind(features).bind(root).execute(pool).await.unwrap();
        let mut envs = Vec::new();
        for _ in 0..2 {
            let child = Uuid::now_v7();
            let env = Uuid::now_v7();
            sqlx::query("INSERT INTO org (org_id,parent_org_id,name,slug,org_type,created_by_user_id) VALUES (?,?,'Child',?,'organization',?)")
                .bind(child).bind(root).bind(child.to_string()).bind(root).execute(pool).await.unwrap();
            sqlx::query("INSERT INTO env (env_id,org_id,name,created_by_user_id) VALUES (?,?,'development',?)")
                .bind(env).bind(child).bind(root).execute(pool).await.unwrap();
            envs.push(env);
        }
        (db, root, envs[0], envs[1])
    }
    async fn queued(db: &DatabasePool, env: Uuid) -> Uuid {
        let id = Uuid::now_v7();
        Task::insert(
            db,
            &id,
            &env,
            &Uuid::now_v7(),
            &Uuid::now_v7(),
            None,
            "::box/run",
            None,
            None,
            "container",
            60_000,
            None,
        )
        .await
        .unwrap();
        id
    }
    #[test]
    fn code_tasks_ignore_container_compute_budget_and_zero_concurrency_is_final() {
        let plan = serde_json::json!({"compute_units_budget":1,"box_concurrent_tasks":0,"task_minutes_per_month":-1});
        let reserve = TaskQuotaReservation {
            compute_units: 0,
            duration_ms: 1000,
        };
        assert!(
            check_capacity(Some(&plan), None, false, false, &reserve, (0, 0, 100, 0, 0)).is_ok()
        );
        assert!(matches!(
            check_capacity(Some(&plan), None, false, true, &reserve, (0, 0, 0, 0, 0)),
            Err(TaskError::QuotaExhausted(_))
        ));
    }

    #[tokio::test]
    async fn early_usage_checks_read_what_admission_charged() {
        let (db, root, e1, e2) = fixture(
            r#"{"runs_per_month":-1,"box_concurrent_tasks":-1,"compute_units_per_month":-1,"compute_units_budget":100}"#,
        )
        .await;
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let period = crate::db::subscription::monthly_usage_start(Utc::now(), None, None);
        for (env, units) in [(e1, 7), (e2, 5)] {
            let task = queued(&db, env).await;
            let reserve = TaskQuotaReservation {
                compute_units: 20,
                duration_ms: 60_000,
            };
            assert!(
                Task::claim_for_worker_with_quota(&db, &task, "w", reserve)
                    .await
                    .unwrap()
            );
            sqlx::query("UPDATE task SET task_status_id=3,stop_time=?,duration_ms=1000,result=? WHERE task_id=?")
                .bind(Utc::now())
                .bind(serde_json::json!({"compute-units":units}).to_string())
                .bind(task)
                .execute(pool)
                .await
                .unwrap();
        }
        let usage = crate::db::usage::account_task_usage(&db, &root, period)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((usage.compute_units, usage.duration_ms), (12, 2000));
        // Admission sees the same 12 used: 88 more fit the budget, 89 do not.
        let next = queued(&db, e1).await;
        let reserve = |compute_units| TaskQuotaReservation {
            compute_units,
            duration_ms: 60_000,
        };
        assert!(matches!(
            Task::claim_for_worker_with_quota(&db, &next, "w", reserve(89)).await,
            Err(TaskError::QuotaExhausted(_))
        ));
        assert!(
            Task::claim_for_worker_with_quota(&db, &next, "w", reserve(88))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn interrupted_containers_charge_their_runtime_not_their_reservation() {
        let (db, _root, e1, e2) = fixture(
            r#"{"runs_per_month":-1,"box_concurrent_tasks":-1,"compute_units_per_month":-1,"compute_units_budget":100}"#,
        )
        .await;
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        // Reaped after 10% of its timeout, with no recorded compute units.
        let reaped = queued(&db, e1).await;
        let now = Utc::now();
        sqlx::query("UPDATE task SET task_status_id=?,start_time=?,stop_time=?,duration_ms=6000,reserved_compute_units=90,reserved_duration_ms=60000,result=? WHERE task_id=?")
            .bind(TaskStatus::Failed.as_id())
            .bind(now - chrono::Duration::seconds(6))
            .bind(now)
            .bind(r#"{"msg":"worker lost","err":null}"#)
            .bind(reaped)
            .execute(pool)
            .await
            .unwrap();
        let next = queued(&db, e2).await;
        let reserve = TaskQuotaReservation {
            compute_units: 20,
            duration_ms: 60_000,
        };
        assert!(
            Task::claim_for_worker_with_quota(&db, &next, "w", reserve)
                .await
                .unwrap()
        );
        // With nothing running, a reservation the budget cannot cover is final.
        let large = queued(&db, e2).await;
        assert!(matches!(
            Task::claim_for_worker_with_quota(
                &db,
                &large,
                "w",
                TaskQuotaReservation {
                    compute_units: 200,
                    duration_ms: 60_000,
                }
            )
            .await,
            Err(TaskError::AccountLimit(_))
        ));
        sqlx::query("UPDATE task SET task_status_id=3,stop_time=?,duration_ms=1000,result=? WHERE task_id=?")
            .bind(Utc::now())
            .bind(r#"{"compute-units":2}"#)
            .bind(next)
            .execute(pool)
            .await
            .unwrap();
        assert!(matches!(
            Task::claim_for_worker_with_quota(
                &db,
                &large,
                "w",
                TaskQuotaReservation {
                    compute_units: 200,
                    duration_ms: 60_000,
                }
            )
            .await,
            Err(TaskError::QuotaExhausted(_))
        ));
    }

    /// For every kind of limit, with a sibling's container running: the
    /// read-only check says what a claim would, and reserves nothing.
    #[tokio::test]
    async fn the_capacity_check_agrees_with_the_claim() {
        let kind = |result: Result<(), TaskError>| match result {
            Ok(()) => "admitted",
            Err(TaskError::AccountLimit(_)) => "waits",
            Err(TaskError::QuotaExhausted(_)) => "exhausted",
            Err(_) => "failed otherwise",
        };
        for (features, running, expected) in [
            (r#"{"runs_per_month":-1}"#, true, "admitted"),
            (
                r#"{"runs_per_month":-1,"box_concurrent_tasks":1}"#,
                false,
                "admitted",
            ),
            (
                r#"{"runs_per_month":-1,"box_concurrent_tasks":1}"#,
                true,
                "waits",
            ),
            (
                r#"{"runs_per_month":-1,"box_concurrent_tasks":2}"#,
                true,
                "admitted",
            ),
            (
                r#"{"runs_per_month":-1,"box_concurrent_tasks":0}"#,
                false,
                "exhausted",
            ),
            (
                r#"{"runs_per_month":-1,"compute_units_budget":120}"#,
                true,
                "admitted",
            ),
            (
                r#"{"runs_per_month":-1,"compute_units_budget":100}"#,
                true,
                "waits",
            ),
            (
                r#"{"runs_per_month":-1,"compute_units_budget":50}"#,
                false,
                "exhausted",
            ),
        ] {
            let (db, root, e1, e2) = fixture(features).await;
            let reserve = TaskQuotaReservation {
                compute_units: 60,
                duration_ms: 60_000,
            };
            if running {
                let other = queued(&db, e1).await;
                assert!(
                    Task::claim_for_worker_with_quota(&db, &other, "w", reserve)
                        .await
                        .unwrap()
                );
            }
            let task = queued(&db, e2).await;
            for _ in 0..2 {
                let checked = Task::container_capacity(&db, &e2)
                    .await
                    .unwrap()
                    .check(&reserve);
                assert_eq!(kind(checked), expected, "{features}, running: {running}");
            }
            assert_eq!(
                Task::count_reserved_containers_for_account(&db, &root)
                    .await
                    .unwrap(),
                i64::from(running),
                "{features}: a check reserves nothing"
            );
            let claimed = Task::claim_for_worker_with_quota(&db, &task, "w", reserve)
                .await
                .map(|claimed| assert!(claimed));
            assert_eq!(kind(claimed), expected, "{features}, running: {running}");
        }
    }

    #[tokio::test]
    async fn waiting_containers_are_the_tried_ones_oldest_first() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let insert = |task_type: &'static str, tried: bool| {
            let db = db.clone();
            async move {
                let id = Uuid::now_v7();
                Task::insert(
                    &db,
                    &id,
                    &data.env_id,
                    &data.stream_id,
                    &data.build_id,
                    None,
                    "::box/run",
                    None,
                    None,
                    task_type,
                    60_000,
                    None,
                )
                .await
                .unwrap();
                if tried {
                    Task::set_timing(&db, &id, &serde_json::json!({"redelivered": false}))
                        .await
                        .unwrap();
                }
                id
            }
        };
        let cancelled = insert("container", true).await;
        let first = insert("container", true).await;
        // No worker has tried these to a claim: one is on its way, or a
        // policy retry that must not start before its delay.
        insert("container", false).await;
        insert("code", true).await;
        let second = insert("container", true).await;
        let third = insert("container", true).await;
        assert!(Task::cancel(&db, &cancelled, &data.env_id).await.unwrap());

        let waiting = |beside: Uuid, limit| {
            let db = db.clone();
            async move {
                let rows = Task::waiting_containers(&db, &beside, limit).await.unwrap();
                assert!(rows.iter().all(|row| row.env_id == data.env_id));
                rows.iter().map(|row| row.task_id).collect::<Vec<_>>()
            }
        };
        assert_eq!(waiting(cancelled, 10).await, vec![first, second, third]);
        assert_eq!(waiting(cancelled, 2).await, vec![first, second]);
        let elsewhere = {
            let (org, env) = (Uuid::now_v7(), Uuid::now_v7());
            sqlx::query("INSERT INTO org (org_id,name,slug,org_type,created_by_user_id) VALUES (?,'Other',?,'organization',?)")
                .bind(org).bind(org.to_string()).bind(data.user_id).execute(pool).await.unwrap();
            sqlx::query("INSERT INTO env (env_id,org_id,name,created_by_user_id) VALUES (?,?,'development',?)")
                .bind(env).bind(org).bind(data.user_id).execute(pool).await.unwrap();
            queued(&db, env).await
        };
        assert!(waiting(elsewhere, 10).await.is_empty(), "another account");

        // Its message would be dropped on delivery.
        sqlx::query("UPDATE project SET active=false WHERE project_id=?")
            .bind(data.project_id)
            .execute(pool)
            .await
            .unwrap();
        assert!(waiting(cancelled, 10).await.is_empty());
    }

    #[tokio::test]
    async fn concurrent_sibling_claims_share_one_atomic_container_slot() {
        let (db, root, e1, e2) = fixture(
            r#"{"runs_per_month":-1,"box_concurrent_tasks":1,"compute_units_per_month":-1}"#,
        )
        .await;
        let a = queued(&db, e1).await;
        let b = queued(&db, e2).await;
        let reserve = TaskQuotaReservation {
            compute_units: 60,
            duration_ms: 60_000,
        };
        let (ar, br) = tokio::join!(
            Task::claim_for_worker_with_quota(&db, &a, "a", reserve),
            Task::claim_for_worker_with_quota(&db, &b, "b", reserve)
        );
        assert_eq!(
            usize::from(matches!(ar, Ok(true))) + usize::from(matches!(br, Ok(true))),
            1
        );
        // The loser waits for the winner: a deferral, not a failure.
        assert!(matches!(
            if ar.is_ok() { &br } else { &ar },
            Err(TaskError::AccountLimit(_))
        ));
        let (running, pending) = if ar.is_ok() { (a, b) } else { (b, a) };
        assert_eq!(Task::get(&db, &pending).await.unwrap().task_status_id, 1);
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let consumed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM run_admission WHERE run_id=?")
            .bind(pending)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(
            consumed, 0,
            "a rejected task claim cannot consume a run slot"
        );
        Task::complete(
            &db,
            &running,
            &TaskStatus::Completed,
            Some(&serde_json::json!({"compute-units":1})),
            Some(1000),
            None,
        )
        .await
        .unwrap();
        assert!(
            Task::claim_for_worker_with_quota(&db, &pending, "retry", reserve)
                .await
                .unwrap()
        );
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE org SET lifecycle_state='suspended',active=0 WHERE org_id=?")
            .bind(root)
            .execute(pool)
            .await
            .unwrap();
        let next = queued(&db, e1).await;
        assert!(
            Task::claim_for_worker_with_quota(&db, &next, "blocked", reserve)
                .await
                .is_err()
        );
    }
    #[tokio::test]
    async fn compute_reservations_cover_siblings_and_release_unused_capacity() {
        let (db,_,e1,e2)=fixture(r#"{"runs_per_month":-1,"box_concurrent_tasks":10,"compute_units_per_month":-1,"compute_units_budget":100}"#).await;
        let a = queued(&db, e1).await;
        let b = queued(&db, e2).await;
        let reserve = TaskQuotaReservation {
            compute_units: 60,
            duration_ms: 60_000,
        };
        assert!(
            Task::claim_for_worker_with_quota(&db, &a, "a", reserve)
                .await
                .unwrap()
        );
        assert!(matches!(
            Task::claim_for_worker_with_quota(&db, &b, "b", reserve).await,
            Err(TaskError::AccountLimit(_))
        ));
        Task::complete(
            &db,
            &a,
            &TaskStatus::Completed,
            Some(&serde_json::json!({"compute-units":20})),
            Some(20_000),
            None,
        )
        .await
        .unwrap();
        assert!(
            Task::claim_for_worker_with_quota(&db, &b, "b", reserve)
                .await
                .unwrap()
        );
        let c = queued(&db, e1).await;
        let small = TaskQuotaReservation {
            compute_units: 30,
            duration_ms: 30_000,
        };
        assert!(
            Task::claim_for_worker_with_quota(&db, &c, "c", small)
                .await
                .is_err()
        );
        Task::complete(
            &db,
            &b,
            &TaskStatus::Failed,
            Some(&serde_json::json!({"compute-units":0})),
            Some(0),
            None,
        )
        .await
        .unwrap();
        assert!(
            Task::claim_for_worker_with_quota(&db, &c, "c", small)
                .await
                .unwrap()
        );
        assert!(
            !Task::claim_for_worker_with_quota(&db, &c, "duplicate", small)
                .await
                .unwrap()
        );
    }
    #[tokio::test]
    async fn cancellation_holds_sibling_capacity_until_fenced_usage_settlement() {
        let (db,_,e1,e2)=fixture(r#"{"runs_per_month":-1,"box_concurrent_tasks":1,"compute_units_per_month":-1,"compute_units_budget":100}"#).await;
        let a = queued(&db, e1).await;
        let b = queued(&db, e2).await;
        let unstarted = queued(&db, e1).await;
        assert!(Task::cancel(&db, &unstarted, &e1).await.unwrap());
        let reservation = TaskQuotaReservation {
            compute_units: 60,
            duration_ms: 60000,
        };
        assert!(
            Task::claim_for_worker_with_quota(&db, &a, "owner", reservation)
                .await
                .unwrap()
        );
        assert!(Task::cancel(&db, &a, &e1).await.unwrap());
        assert!(!Task::cancel(&db, &a, &e1).await.unwrap());
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE task SET last_heartbeat_at='2000-01-01 00:00:00' WHERE task_id=?")
            .bind(a)
            .execute(pool)
            .await
            .unwrap();
        assert!(
            Task::claim_for_worker_with_quota(&db, &b, "next", reservation)
                .await
                .is_err(),
            "cancellation or stale heartbeat cannot release running capacity"
        );
        let measured = serde_json::json!({"compute-units":50});
        assert!(
            !Task::complete(
                &db,
                &a,
                &TaskStatus::Cancelled,
                Some(&measured),
                Some(50000),
                None
            )
            .await
            .unwrap()
        );
        assert!(
            !Task::complete(
                &db,
                &a,
                &TaskStatus::Cancelled,
                Some(&measured),
                Some(50000),
                Some("stale")
            )
            .await
            .unwrap()
        );
        assert!(
            !Task::complete(
                &db,
                &a,
                &TaskStatus::Completed,
                Some(&measured),
                Some(50000),
                Some("owner")
            )
            .await
            .unwrap()
        );
        assert!(
            !Task::complete(
                &db,
                &a,
                &TaskStatus::Cancelled,
                None,
                Some(50000),
                Some("owner")
            )
            .await
            .unwrap()
        );
        assert_eq!(
            Task::quota_reservation(&db, &a)
                .await
                .unwrap()
                .compute_units,
            60
        );
        assert!(
            Task::complete(
                &db,
                &a,
                &TaskStatus::Cancelled,
                Some(&measured),
                Some(50000),
                Some("owner")
            )
            .await
            .unwrap()
        );
        assert_eq!(
            Task::get(&db, &a).await.unwrap().task_status_id,
            TaskStatus::Cancelled.as_id()
        );
        assert!(
            !Task::complete(
                &db,
                &a,
                &TaskStatus::Cancelled,
                Some(&serde_json::json!({"compute-units":0})),
                Some(0),
                Some("owner")
            )
            .await
            .unwrap(),
            "duplicate settlement cannot refund billed compute"
        );
        assert_eq!(
            Task::quota_reservation(&db, &a).await.unwrap().duration_ms,
            0
        );
        assert!(
            Task::claim_for_worker_with_quota(&db, &b, "next", reservation)
                .await
                .is_err(),
            "settled cancellation still consumes measured compute"
        );
        let small = TaskQuotaReservation {
            compute_units: 40,
            duration_ms: 40000,
        };
        assert!(
            Task::claim_for_worker_with_quota(&db, &b, "next", small)
                .await
                .unwrap()
        );
    }
}
