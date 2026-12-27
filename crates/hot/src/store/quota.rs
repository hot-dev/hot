//! Atomic account storage admission. The privileged transaction never escapes a
//! Store write and is narrowed back to its verified environment before mutation.
use crate::db::{DatabasePool, DatabaseScope, Env, Features, MaintenanceOperation, Org};
use serde_json::Value;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(crate) enum QuotaKind {
    Store,
    Call,
}
impl QuotaKind {
    fn key(self) -> &'static str {
        match self {
            Self::Store => "store_storage_bytes",
            Self::Call => "call_storage_bytes",
        }
    }
    fn usage_sql(self) -> &'static str {
        match self {
            Self::Store => {
                "SELECT CAST(COALESCE(SUM(s.store_bytes),0) AS BIGINT) FROM usage_storage s JOIN org o ON o.org_id=s.org_id WHERE o.org_id=$1 OR o.parent_org_id=$1"
            }
            Self::Call => {
                "SELECT CAST(COALESCE(SUM(c.call_bytes),0) AS BIGINT) FROM usage_storage c JOIN org o ON o.org_id=c.org_id WHERE o.org_id=$1 OR o.parent_org_id=$1"
            }
        }
    }
}

pub(crate) struct Budget {
    used: i64,
    limit: i64,
    root_id: Uuid,
    kind: QuotaKind,
}
impl Budget {
    fn check_total(&self, total: i64) -> Result<(), String> {
        if total < 0 {
            return Err("Invalid storage accounting".into());
        }
        if total > self.used && self.limit >= 0 && total > self.limit {
            return Err(format!("Account {} limit reached", self.kind.key()));
        }
        Ok(())
    }
    /// Read the counters after a batch of call writes, under the held writer lock.
    pub(crate) async fn check_sqlite(
        &self,
        conn: &mut sqlx::SqliteConnection,
    ) -> Result<(), String> {
        if self.limit < 0 {
            return Ok(());
        }
        let total = sqlx::query_scalar(sqlx::AssertSqlSafe(self.kind.usage_sql()))
            .bind(self.root_id)
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| e.to_string())?;
        self.check_total(total)
    }

    pub fn replace(&mut self, old: i64, new: i64) -> Result<(), String> {
        if old < 0 || new < 0 {
            return Err("Invalid store storage accounting".into());
        }
        // Unlimited accounts skip admission reads; triggers still maintain usage.
        if self.limit < 0 {
            return Ok(());
        }
        let next = self
            .used
            .checked_sub(old)
            .and_then(|v| v.checked_add(new))
            .filter(|v| *v >= 0)
            .ok_or("Store storage accounting overflow")?;
        if new > old && self.limit >= 0 && next > self.limit {
            return Err(format!("Account {} limit reached", self.kind.key()));
        }
        self.used = next;
        Ok(())
    }
}

pub(super) fn entry_size(
    key: usize,
    value: usize,
    text: usize,
    embedding_bytes: usize,
) -> Result<i64, String> {
    key.checked_add(value)
        .and_then(|n| n.checked_add(text))
        .and_then(|n| n.checked_add(embedding_bytes))
        .and_then(|n| i64::try_from(n).ok())
        .ok_or_else(|| "Store entry is too large".into())
}

async fn root_for(db: &DatabasePool, org: Uuid, env: Uuid) -> Result<Uuid, String> {
    if let DatabasePool::Postgres(pool) = db
        && !matches!(pool.scope().map_err(|e| e.to_string())?, DatabaseScope::Environment { org_id, env_id } if org_id==org && env_id==env)
    {
        return Err("Store write requires its exact environment scope".into());
    }
    let owner = Env::get_env_uncached(db, &env)
        .await
        .map_err(|e| e.to_string())?;
    if owner.org_id != org {
        return Err("Store environment ownership mismatch".into());
    }
    Org::billing_owner_id_for(db, &org)
        .await
        .map_err(|e| e.to_string())
}

fn limit(plan: Option<String>, overrides: Option<String>, kind: QuotaKind) -> Result<i64, String> {
    let parse = |raw: String| -> Result<Value, String> {
        let value: Value =
            serde_json::from_str(&raw).map_err(|_| "Malformed account storage limits")?;
        if !value.is_object()
            || value
                .get(kind.key())
                .is_some_and(|n| n.as_i64().is_none_or(|limit| limit < -1))
        {
            return Err("Malformed account storage limits".into());
        }
        Ok(value)
    };
    let plan = plan.map(parse).transpose()?;
    let overrides = overrides.map(parse).transpose()?;
    if plan.is_none() && overrides.is_none() {
        return Ok(-1);
    }
    Features::for_account(plan.as_ref(), overrides.as_ref())
        .get_i64(kind.key())
        .ok_or_else(|| "Missing account store limit".into())
}

const OVERRIDES_SQL: &str = "SELECT CAST(features AS TEXT) FROM org WHERE org_id=$1";
const PLAN_SQL: &str = "SELECT CASE WHEN op.status_id = 1 THEN CAST(COALESCE(p.features,'{}') AS TEXT) ELSE '{}' END FROM org_plan op JOIN plan p ON p.plan_uuid=op.plan_uuid WHERE op.org_id=$1";

/// How long a write keeps asking for a busy account lock. One wait ends at
/// `db.lock-timeout-ms`, 5 seconds by default. Many writers of one account on a
/// slow database can queue for longer than that, and none of them has failed.
pub(crate) const LOCK_PATIENCE: std::time::Duration = std::time::Duration::from_secs(20);

/// Why a write was not admitted.
#[derive(Debug)]
pub(crate) struct AdmissionError {
    pub(crate) message: String,
    /// Another transaction was in the way: nothing is wrong with this write,
    /// and the same transaction can succeed when it is tried again.
    pub(crate) contended: bool,
}
impl From<sqlx::Error> for AdmissionError {
    fn from(error: sqlx::Error) -> Self {
        // Serialization failure, deadlock, lock timeout.
        let contended = matches!(&error, sqlx::Error::Database(e)
            if matches!(e.code().as_deref(), Some("40001" | "40P01" | "55P03")));
        Self {
            message: error.to_string(),
            contended,
        }
    }
}
impl From<String> for AdmissionError {
    fn from(message: String) -> Self {
        Self {
            message,
            contended: false,
        }
    }
}
impl From<&str> for AdmissionError {
    fn from(message: &str) -> Self {
        message.to_string().into()
    }
}

/// Decides whether a transaction that failed is tried again.
pub(crate) struct Patience {
    started: tokio::time::Instant,
    pause: std::time::Duration,
}
impl Patience {
    pub(crate) fn new() -> Self {
        Self {
            started: tokio::time::Instant::now(),
            pause: std::time::Duration::from_millis(5),
        }
    }
    /// Wait a moment before the next try when another transaction was in the
    /// way. Any other error, or a busy one after [`LOCK_PATIENCE`], comes back.
    /// The failed transaction must have rolled back.
    pub(crate) async fn wait(&mut self, error: AdmissionError) -> Result<(), String> {
        if !error.contended || self.started.elapsed() >= LOCK_PATIENCE {
            return Err(error.message);
        }
        tracing::debug!(error = %error.message, "Account is busy; trying the write again");
        tokio::time::sleep(self.pause).await;
        self.pause = (self.pause * 2).min(std::time::Duration::from_millis(250));
        Ok(())
    }
}

/// Begin a store write, waiting for the account lock as long as
/// [`LOCK_PATIENCE`] allows. Nothing is written yet, so trying again is safe.
pub(crate) async fn begin_postgres(
    db: &DatabasePool,
    org: Uuid,
    env: Uuid,
    kind: QuotaKind,
) -> Result<(crate::db::ScopedPgTransaction, Budget), String> {
    let mut patience = Patience::new();
    loop {
        match try_begin_postgres(db, org, env, kind).await {
            Ok(begun) => return Ok(begun),
            Err(error) => patience.wait(error).await?,
        }
    }
}

/// Begin a write: verify who owns the environment, read the account's limit
/// and, when it has one, lock the account and read what it uses. The
/// transaction comes back in the environment's scope.
///
/// The account's other writers wait for as long as this transaction holds the
/// lock, so everything that can happen before it does, and a caller should
/// commit in as few statements as it can.
pub(crate) async fn try_begin_postgres(
    db: &DatabasePool,
    org: Uuid,
    env: Uuid,
    kind: QuotaKind,
) -> Result<(crate::db::ScopedPgTransaction, Budget), AdmissionError> {
    let root = root_for(db, org, env).await?;
    let billing = db.with_scope(DatabaseScope::Maintenance {
        operation: MaintenanceOperation::Billing,
        org_id: Some(root),
    });
    let DatabasePool::Postgres(pool) = &billing else {
        return Err("Incorrect store database backend".into());
    };
    let environment = DatabaseScope::Environment {
        org_id: org,
        env_id: env,
    };
    let mut tx = pool.begin().await?;
    match admit(&mut tx, root, environment, kind).await {
        Ok(budget) => Ok((tx, budget)),
        Err(error) => {
            // Dropping the transaction would close its connection, and a busy
            // database would have to open another for every try.
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

async fn admit(
    tx: &mut sqlx::PgConnection,
    root: Uuid,
    environment: DatabaseScope,
    kind: QuotaKind,
) -> Result<Budget, AdmissionError> {
    let overrides: Option<String> = sqlx::query_scalar(OVERRIDES_SQL)
        .bind(root)
        .fetch_one(&mut *tx)
        .await?;
    let plan: Option<String> = sqlx::query_scalar(PLAN_SQL)
        .bind(root)
        .fetch_optional(&mut *tx)
        .await?;
    let limit = limit(plan, overrides, kind)?;
    // Unlimited accounts need neither the sibling-serializing account lock nor
    // a recount of every stored byte in the account.
    let used = if limit < 0 {
        environment.apply_to_connection(tx).await?;
        0
    } else {
        // Every limited write, traces included, takes the account lock. Under
        // SERIALIZABLE instead, any two overlapping trace batches in one
        // account read the shared usage sum and write a slot of it, so one
        // aborts with 40001 and a busy account exhausts its retries and
        // re-runs handlers.
        sqlx::query("SELECT org_id FROM org WHERE org_id=$1 FOR NO KEY UPDATE")
            .bind(root)
            .execute(&mut *tx)
            .await?;
        // A statement of its own: the lock's snapshot is from before the wait,
        // and misses what the previous holder committed.
        environment
            .apply_after_reading(tx, kind.usage_sql(), root)
            .await?
    };
    Ok(Budget {
        used,
        limit,
        root_id: root,
        kind,
    })
}

/// Admission reads before it writes. A deferred SQLite transaction that has
/// read cannot wait for the writer lock: its first write fails at once with
/// SQLITE_BUSY instead of honoring busy_timeout. Take the writer lock up front.
pub(crate) async fn begin_sqlite(
    db: &DatabasePool,
    org: Uuid,
    env: Uuid,
    kind: QuotaKind,
) -> Result<(sqlx::Transaction<'static, sqlx::Sqlite>, Budget), String> {
    let root = root_for(db, org, env).await?;
    let DatabasePool::Sqlite(pool) = db else {
        return Err("Incorrect store database backend".into());
    };
    let begin = async || -> Result<_, sqlx::Error> {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let overrides: Option<String> = sqlx::query_scalar(OVERRIDES_SQL)
            .bind(root)
            .fetch_one(&mut *tx)
            .await?;
        let plan: Option<String> = sqlx::query_scalar(PLAN_SQL)
            .bind(root)
            .fetch_optional(&mut *tx)
            .await?;
        Ok((tx, overrides, plan))
    };
    let (mut tx, overrides, plan) = begin().await.map_err(|e| e.to_string())?;
    let limit = limit(plan, overrides, kind)?;
    let used = if limit < 0 {
        0
    } else {
        sqlx::query("UPDATE org SET updated_at=updated_at WHERE org_id=$1")
            .bind(root)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query_scalar(sqlx::AssertSqlSafe(kind.usage_sql()))
            .bind(root)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| e.to_string())?
    };
    Ok((
        tx,
        Budget {
            used,
            limit,
            root_id: root,
            kind,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_limits_allow_only_minus_one_for_unlimited() {
        for kind in [QuotaKind::Store, QuotaKind::Call] {
            let encoded = |number: i64| Some(serde_json::json!({(kind.key()):number}).to_string());
            assert_eq!(limit(None, None, kind).unwrap(), -1);
            assert_eq!(limit(None, encoded(-1), kind).unwrap(), -1);
            assert_eq!(limit(None, encoded(0), kind).unwrap(), 0);
            assert!(limit(None, encoded(-2), kind).is_err());
            assert!(
                limit(
                    None,
                    Some(serde_json::json!({(kind.key()):"unlimited"}).to_string()),
                    kind
                )
                .is_err()
            );
            // Overrides without a plan leave every other limit unlimited.
            assert_eq!(limit(None, Some("{}".into()), kind).unwrap(), -1);
            assert_eq!(limit(Some("{}".into()), None, kind).unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn sqlite_admission_waits_for_another_writer_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let conf =
            crate::val!({"uri": format!("sqlite:{}", dir.path().join("quota.db").display())});
        crate::db::run_migrations(&conf).await.unwrap();
        let db = crate::db::create_db_pool(&conf).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let (org, env) = (data.org_id, data.env_id);
        // Another connection holds the writer lock while admission starts.
        let mut holder = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        sqlx::query("UPDATE env SET name=name WHERE env_id=?")
            .bind(env)
            .execute(&mut *holder)
            .await
            .unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            holder.commit().await.unwrap();
        });
        let (mut tx, budget) = begin_sqlite(&db, org, env, QuotaKind::Store).await.unwrap();
        // The first write after admission's reads must not hit SQLITE_BUSY.
        sqlx::query("UPDATE org SET updated_at=updated_at WHERE org_id=?")
            .bind(org)
            .execute(&mut *tx)
            .await
            .unwrap();
        budget.check_sqlite(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
        release.await.unwrap();
    }

    /// Every busy try is repeated until the patience ends; nothing else is.
    #[tokio::test(start_paused = true)]
    async fn only_a_contended_write_is_tried_again_and_not_forever() {
        let busy = || AdmissionError {
            message: "canceling statement due to lock timeout".into(),
            contended: true,
        };
        let mut patience = Patience::new();
        assert!(patience.wait("Account limit reached".into()).await.is_err());
        let started = tokio::time::Instant::now();
        let mut tries = 0;
        while patience.wait(busy()).await.is_ok() {
            tries += 1;
        }
        assert!(tries > 10, "{tries}");
        let waited = started.elapsed();
        assert!(waited >= LOCK_PATIENCE, "{waited:?}");
        assert!(waited < LOCK_PATIENCE * 2, "{waited:?}");
    }
}
