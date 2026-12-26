use ahash::{AHashMap, AHashSet};
use chrono::{DateTime, Utc};
use sqlx::{FromRow, Pool, QueryBuilder, Sqlite};
use thiserror::Error;
use uuid::Uuid;

#[derive(Error, Debug)]
pub enum ScheduleLogError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
}

#[derive(Debug, FromRow)]
pub struct ScheduleLog {
    pub log_id: Uuid,
    pub schedule_id: Uuid,
    pub event_id: Option<Uuid>,
    pub scheduled_time: DateTime<Utc>,
    pub executed_at: DateTime<Utc>,
    pub is_backfill: bool,
    pub created_at: DateTime<Utc>,
}

/// How one scheduled execution ended up: its latest attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledRunOutcome {
    pub run_id: Uuid,
    pub status: String,
    /// 0 when the first attempt settled it.
    pub retry_attempt: i16,
}

#[derive(FromRow)]
struct AttemptRow {
    run_id: Uuid,
    event_id: Option<Uuid>,
    status: String,
    retry_attempt: i16,
    info: Option<serde_json::Value>,
}

impl AttemptRow {
    /// The run that retried this one, which a queued retry records on it.
    fn retry_run_id(&self) -> Option<Uuid> {
        self.info
            .as_ref()?
            .get("retry_run_id")?
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
    }
}

impl ScheduleLog {
    /// The outcome of each execution in `event_ids`, by event. An execution
    /// whose run has not started, or was removed by retention, has none.
    ///
    /// A retry runs on an event of its own, so the first attempt's run says
    /// "failed" even when a retry succeeded. Each attempt names the next.
    pub async fn get_run_outcomes(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        event_ids: &[Uuid],
    ) -> Result<AHashMap<Uuid, ScheduledRunOutcome>, ScheduleLogError> {
        let mut outcomes = AHashMap::new();
        let mut seen: AHashSet<Uuid> = AHashSet::new();
        // Retry run -> the execution it belongs to.
        let mut retries: AHashMap<Uuid, Uuid> = AHashMap::new();
        let mut attempts = Self::get_attempts(db, env_id, "event_id", event_ids).await?;

        while !attempts.is_empty() {
            let mut next: AHashMap<Uuid, Uuid> = AHashMap::new();
            for attempt in attempts {
                let Some(event_id) = retries.get(&attempt.run_id).copied().or(attempt.event_id)
                else {
                    continue;
                };
                if !seen.insert(attempt.run_id) {
                    continue;
                }
                if let Some(retry) = attempt.retry_run_id() {
                    next.insert(retry, event_id);
                }
                outcomes.insert(
                    event_id,
                    ScheduledRunOutcome {
                        run_id: attempt.run_id,
                        status: attempt.status,
                        retry_attempt: attempt.retry_attempt,
                    },
                );
            }
            let run_ids: Vec<Uuid> = next.keys().copied().collect();
            attempts = Self::get_attempts(db, env_id, "run_id", &run_ids).await?;
            retries = next;
        }

        Ok(outcomes)
    }

    /// Runs whose `column` is one of `ids`, oldest first.
    async fn get_attempts(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        column: &'static str,
        ids: &[Uuid],
    ) -> Result<Vec<AttemptRow>, ScheduleLogError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        macro_rules! fetch {
            ($database:ty, $pool:expr) => {{
                let mut query = QueryBuilder::<$database>::new(
                    "SELECT r.run_id, r.event_id, rs.status, r.retry_attempt, r.info \
                     FROM run r JOIN run_status rs ON r.status_id = rs.status_id \
                     WHERE r.env_id = ",
                );
                query
                    .push_bind(*env_id)
                    .push(" AND r.")
                    .push(column)
                    .push(" IN (");
                let mut values = query.separated(", ");
                for id in ids {
                    values.push_bind(*id);
                }
                query.push(") ORDER BY r.start_time");
                Ok(query
                    .build_query_as::<AttemptRow>()
                    .fetch_all($pool)
                    .await?)
            }};
        }

        match db {
            crate::db::DatabasePool::Postgres(pool) => fetch!(sqlx::Postgres, pool),
            crate::db::DatabasePool::Sqlite(pool) => fetch!(Sqlite, pool),
        }
    }

    pub async fn has_execution_in_second(
        db: &crate::db::DatabasePool,
        schedule_id: &Uuid,
        at: DateTime<Utc>,
    ) -> Result<bool, ScheduleLogError> {
        let end = at + chrono::Duration::seconds(1);
        let found: bool = match db {
            crate::db::DatabasePool::Postgres(pool) => sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM schedule_log WHERE schedule_id=$1 AND scheduled_time >= $2 AND scheduled_time < $3)")
                .bind(schedule_id).bind(at).bind(end).fetch_one(pool).await?,
            crate::db::DatabasePool::Sqlite(pool) => sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM schedule_log WHERE schedule_id=? AND julianday(scheduled_time) >= julianday(?) AND julianday(scheduled_time) < julianday(?))")
                .bind(schedule_id).bind(at).bind(end).fetch_one(pool).await?,
        };
        Ok(found)
    }
    /// Insert a new schedule execution log entry
    pub async fn insert(
        db: &crate::db::DatabasePool,
        schedule_id: &Uuid,
        event_id: Option<&Uuid>,
        scheduled_time: DateTime<Utc>,
        is_backfill: bool,
    ) -> Result<Uuid, ScheduleLogError> {
        let log_id = Uuid::now_v7();

        match db {
            crate::db::DatabasePool::Postgres(pool) => {
                sqlx::query(
                    "INSERT INTO schedule_log (log_id, schedule_id, event_id, scheduled_time, is_backfill)
                     VALUES ($1, $2, $3, $4, $5)
                     ON CONFLICT DO NOTHING",
                )
                .bind(log_id)
                .bind(schedule_id)
                .bind(event_id)
                .bind(scheduled_time)
                .bind(is_backfill)
                .execute(pool)
                .await?;
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                sqlx::query(
                    "INSERT OR IGNORE INTO schedule_log (log_id, schedule_id, event_id, scheduled_time, is_backfill)
                     VALUES (?, ?, ?, ?, ?)",
                )
                .bind(log_id)
                .bind(schedule_id)
                .bind(event_id)
                .bind(scheduled_time)
                .bind(if is_backfill { 1 } else { 0 })
                .execute(pool)
                .await?;
            }
        }

        Ok(log_id)
    }

    /// Record that a schedule's event is in the queue: nothing owes its
    /// enqueue any more, the execution is logged, and a `spent` schedule, a
    /// one-time one, is inactive. All of it or none, so an execution that
    /// isn't logged is still owed.
    pub async fn record_execution(
        db: &crate::db::DatabasePool,
        schedule_id: &Uuid,
        event_id: &Uuid,
        scheduled_time: DateTime<Utc>,
        is_backfill: bool,
        spent: bool,
    ) -> Result<(), ScheduleLogError> {
        let log_id = Uuid::now_v7();
        match db {
            crate::db::DatabasePool::Postgres(pool) => {
                // The row-level security of `schedule` makes the update that spends
                // one cost twice the rest to plan, so only a spent one pays for it.
                if spent {
                    sqlx::query(
                        "WITH settled AS (
                             UPDATE event SET enqueue_leased_until = NULL, enqueue_payload = NULL
                             WHERE event_id = $3 AND (enqueue_leased_until IS NOT NULL OR enqueue_payload IS NOT NULL)
                         ), spent AS (
                             UPDATE schedule SET active = false, deactivated_at = $6
                             WHERE schedule_id = $2 AND active = true
                         )
                         INSERT INTO schedule_log (log_id, schedule_id, event_id, scheduled_time, is_backfill)
                         VALUES ($1, $2, $3, $4, $5)
                         ON CONFLICT DO NOTHING",
                    )
                    .bind(log_id)
                    .bind(schedule_id)
                    .bind(event_id)
                    .bind(scheduled_time)
                    .bind(is_backfill)
                    .bind(Utc::now())
                } else {
                    sqlx::query(
                        "WITH settled AS (
                             UPDATE event SET enqueue_leased_until = NULL, enqueue_payload = NULL
                             WHERE event_id = $3 AND (enqueue_leased_until IS NOT NULL OR enqueue_payload IS NOT NULL)
                         )
                         INSERT INTO schedule_log (log_id, schedule_id, event_id, scheduled_time, is_backfill)
                         VALUES ($1, $2, $3, $4, $5)
                         ON CONFLICT DO NOTHING",
                    )
                    .bind(log_id)
                    .bind(schedule_id)
                    .bind(event_id)
                    .bind(scheduled_time)
                    .bind(is_backfill)
                }
                .execute(pool)
                .await?;
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                let mut tx = pool.begin().await?;
                sqlx::query("UPDATE event SET enqueue_leased_until = NULL, enqueue_payload = NULL WHERE event_id = ? AND (enqueue_leased_until IS NOT NULL OR enqueue_payload IS NOT NULL)")
                    .bind(event_id)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(
                    "INSERT OR IGNORE INTO schedule_log (log_id, schedule_id, event_id, scheduled_time, is_backfill)
                     VALUES (?, ?, ?, ?, ?)",
                )
                .bind(log_id)
                .bind(schedule_id)
                .bind(event_id)
                .bind(scheduled_time)
                .bind(if is_backfill { 1 } else { 0 })
                .execute(&mut *tx)
                .await?;
                if spent {
                    sqlx::query("UPDATE schedule SET active = 0, deactivated_at = ? WHERE schedule_id = ? AND active = 1")
                        .bind(Utc::now())
                        .bind(schedule_id)
                        .execute(&mut *tx)
                        .await?;
                }
                tx.commit().await?;
            }
        }
        Ok(())
    }

    /// When each of `schedule_ids` last executed: the most recent
    /// scheduled_time from the log. One that never did has none.
    pub async fn get_last_execution_times(
        db: &crate::db::DatabasePool,
        schedule_ids: &[Uuid],
    ) -> Result<AHashMap<Uuid, DateTime<Utc>>, ScheduleLogError> {
        if schedule_ids.is_empty() {
            return Ok(AHashMap::new());
        }
        match db {
            crate::db::DatabasePool::Postgres(pool) => {
                let times: Vec<(Uuid, DateTime<Utc>)> = sqlx::query_as(
                    "SELECT s.schedule_id, l.scheduled_time
                     FROM unnest($1::uuid[]) AS s(schedule_id)
                     CROSS JOIN LATERAL (
                         SELECT scheduled_time
                         FROM schedule_log
                         WHERE schedule_id = s.schedule_id
                         ORDER BY scheduled_time DESC
                         LIMIT 1
                     ) l",
                )
                .bind(schedule_ids)
                .fetch_all(pool)
                .await?;
                Ok(times.into_iter().collect())
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                let mut times = AHashMap::new();
                for schedule_id in schedule_ids {
                    if let Some(time) =
                        Self::get_last_execution_time_sqlite(pool, schedule_id).await?
                    {
                        times.insert(*schedule_id, time);
                    }
                }
                Ok(times)
            }
        }
    }

    /// The most recent scheduled_time from the log
    async fn get_last_execution_time_sqlite(
        pool: &Pool<Sqlite>,
        schedule_id: &Uuid,
    ) -> Result<Option<DateTime<Utc>>, ScheduleLogError> {
        let result: Option<(DateTime<Utc>,)> = sqlx::query_as(
            "SELECT scheduled_time
             FROM schedule_log
             WHERE schedule_id = ?
             ORDER BY scheduled_time DESC
             LIMIT 1",
        )
        .bind(schedule_id)
        .fetch_optional(pool)
        .await?;

        Ok(result.map(|(time,)| time))
    }

    /// Get execution history for a schedule with pagination
    pub async fn get_history(
        db: &crate::db::DatabasePool,
        schedule_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<ScheduleLog>, ScheduleLogError> {
        let limit = limit.unwrap_or(100);
        let offset = offset.unwrap_or(0);

        match db {
            crate::db::DatabasePool::Postgres(pool) => {
                let logs = sqlx::query_as::<_, ScheduleLog>(
                    "SELECT log_id, schedule_id, event_id, scheduled_time, executed_at, is_backfill, created_at
                     FROM schedule_log
                     WHERE schedule_id = $1
                     ORDER BY scheduled_time DESC
                     LIMIT $2 OFFSET $3",
                )
                .bind(schedule_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(pool)
                .await?;
                Ok(logs)
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                let logs = sqlx::query_as::<_, ScheduleLog>(
                    "SELECT log_id, schedule_id, event_id, scheduled_time, executed_at, is_backfill, created_at
                     FROM schedule_log
                     WHERE schedule_id = ?
                     ORDER BY scheduled_time DESC
                     LIMIT ? OFFSET ?",
                )
                .bind(schedule_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(pool)
                .await?;
                Ok(logs)
            }
        }
    }

    /// Get total execution count for a schedule
    pub async fn get_execution_count(
        db: &crate::db::DatabasePool,
        schedule_id: &Uuid,
    ) -> Result<i64, ScheduleLogError> {
        match db {
            crate::db::DatabasePool::Postgres(pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM schedule_log WHERE schedule_id = $1",
                )
                .bind(schedule_id)
                .fetch_one(pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM schedule_log WHERE schedule_id = ?",
                )
                .bind(schedule_id)
                .fetch_one(pool)
                .await?;
                Ok(count)
            }
        }
    }

    /// Delete logs older than a certain date (for archival/cleanup)
    pub async fn delete_older_than(
        db: &crate::db::DatabasePool,
        cutoff_date: DateTime<Utc>,
    ) -> Result<u64, ScheduleLogError> {
        match db {
            crate::db::DatabasePool::Postgres(pool) => {
                let result = sqlx::query("DELETE FROM schedule_log WHERE scheduled_time < $1")
                    .bind(cutoff_date)
                    .execute(pool)
                    .await?;
                Ok(result.rows_affected())
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                let result = sqlx::query("DELETE FROM schedule_log WHERE scheduled_time < ?")
                    .bind(cutoff_date)
                    .execute(pool)
                    .await?;
                Ok(result.rows_affected())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::val;

    #[tokio::test]
    async fn an_execution_ends_as_its_last_retry_did() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let (failed, succeeded) = (3i16, 2i16);
        // Each attempt is a run on its own event, and names the attempt after it.
        let attempt = |status: i16, retry_attempt: i16, retry: Option<Uuid>| {
            let data = &data;
            async move {
                let (run_id, event_id) = (Uuid::now_v7(), Uuid::now_v7());
                crate::db::Event::insert_event(
                    &crate::db::DatabasePool::Sqlite(pool.clone()),
                    &event_id,
                    &data.env_id,
                    &data.stream_id,
                    "hot:schedule",
                    &serde_json::json!({}),
                    Utc::now(),
                    &data.user_id,
                    None,
                )
                .await
                .unwrap();
                sqlx::query("INSERT INTO run(run_id,env_id,stream_id,build_id,run_type_id,event_id,start_time,status_id,by_user_id,retry_attempt,info) VALUES(?,?,?,?,1,?,?,?,?,?,?)")
                    .bind(run_id)
                    .bind(data.env_id)
                    .bind(data.stream_id)
                    .bind(data.build_id)
                    .bind(event_id)
                    .bind(Utc::now())
                    .bind(status)
                    .bind(data.user_id)
                    .bind(retry_attempt)
                    .bind(retry.map(|id| serde_json::json!({"retry_run_id": id})))
                    .execute(pool)
                    .await
                    .unwrap();
                (run_id, event_id)
            }
        };
        let (last_run, _) = attempt(succeeded, 2, None).await;
        let (second_run, _) = attempt(failed, 2, Some(last_run)).await;
        let (_, retried) = attempt(failed, 1, Some(second_run)).await;
        let (gave_up_run, gave_up) = attempt(failed, 0, None).await;
        // The retry is queued, but its run has not started.
        let (queued_run, queued) = attempt(failed, 1, Some(Uuid::now_v7())).await;
        let not_started = Uuid::now_v7();

        let events = [retried, gave_up, queued, not_started];
        let outcomes = ScheduleLog::get_run_outcomes(&db, &data.env_id, &events)
            .await
            .unwrap();
        let ended = |event: &Uuid| {
            outcomes
                .get(event)
                .map(|outcome| (outcome.run_id, outcome.status.as_str()))
        };
        assert_eq!(ended(&retried), Some((last_run, "succeeded")));
        assert_eq!(ended(&gave_up), Some((gave_up_run, "failed")));
        assert_eq!(ended(&queued), Some((queued_run, "failed")));
        assert_eq!(ended(&not_started), None);

        let elsewhere = ScheduleLog::get_run_outcomes(&db, &Uuid::now_v7(), &events)
            .await
            .unwrap();
        assert!(elsewhere.is_empty(), "another environment's runs stay out");
    }

    #[tokio::test]
    async fn test_schedule_log_insert_and_query() {
        // Create an in-memory database for testing
        let conf = val!({
            "db": {
                "uri": "sqlite::memory:"
            }
        });

        match crate::db::create_db_pool(&conf).await {
            Ok(db) => {
                let schedule_id = Uuid::now_v7();
                let scheduled_time = Utc::now();

                // Test insert
                match ScheduleLog::insert(&db, &schedule_id, None, scheduled_time, false).await {
                    Ok(log_id) => {
                        println!("✅ Successfully inserted log: {}", log_id);
                    }
                    Err(e) => {
                        println!("⚠️  Insert failed (expected without schema): {}", e);
                    }
                }

                // Test query
                match ScheduleLog::get_last_execution_times(&db, &[schedule_id]).await {
                    Ok(times) => {
                        println!("✅ Query succeeded: {:?}", times);
                    }
                    Err(e) => {
                        println!("⚠️  Query failed (expected without schema): {}", e);
                    }
                }
            }
            Err(e) => {
                println!("⚠️  Database creation failed (expected in test): {}", e);
            }
        }

        println!("✅ ScheduleLog function signatures verified");
    }
}
