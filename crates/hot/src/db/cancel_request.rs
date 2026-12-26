//! Requests to stop a run, from the API, an MCP client or the app. Any
//! process may write one; the worker that executes the run acts on it.

use super::DatabasePool;
use ahash::AHashMap;
use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

/// How long a request waits for its run to start. An event still queued after
/// that runs as if nobody had asked.
pub const KEPT: Duration = Duration::hours(24);

pub struct CancelRequest;

impl CancelRequest {
    /// Ask for a run to stop, or for every run of an event, also one that
    /// hasn't started. The first request and its reason stand.
    pub async fn create(
        db: &DatabasePool,
        env_id: &Uuid,
        target_id: &Uuid,
        reason: &str,
    ) -> Result<(), sqlx::Error> {
        match db {
            DatabasePool::Postgres(pool) => {
                // The clock `recent` compares with.
                sqlx::query(
                    "INSERT INTO cancel_request (target_id, env_id, reason, created_at)
                     VALUES ($1, $2, $3, now()) ON CONFLICT (target_id) DO NOTHING",
                )
                .bind(target_id)
                .bind(env_id)
                .bind(reason)
                .execute(pool)
                .await?;
            }
            DatabasePool::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO cancel_request (target_id, env_id, reason, created_at)
                     VALUES (?, ?, ?, ?) ON CONFLICT (target_id) DO NOTHING",
                )
                .bind(target_id)
                .bind(env_id)
                .bind(reason)
                .bind(Utc::now())
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    /// The reasons of the requests of the last `age`, by target.
    pub async fn recent(
        db: &DatabasePool,
        age: Duration,
    ) -> Result<AHashMap<Uuid, (String, DateTime<Utc>)>, sqlx::Error> {
        let rows: Vec<(Uuid, String, DateTime<Utc>)> =
            match db {
                DatabasePool::Postgres(pool) => {
                    sqlx::query_as(
                        "SELECT target_id, reason, created_at FROM cancel_request
                     WHERE created_at > now() - make_interval(secs => $1)",
                    )
                    .bind(age.num_milliseconds() as f64 / 1000.0)
                    .fetch_all(pool)
                    .await?
                }
                DatabasePool::Sqlite(pool) => sqlx::query_as(
                    "SELECT target_id, reason, created_at FROM cancel_request WHERE created_at > ?",
                )
                .bind(Utc::now() - age)
                .fetch_all(pool)
                .await?,
            };
        Ok(rows
            .into_iter()
            .map(|(target_id, reason, created_at)| (target_id, (reason, created_at)))
            .collect())
    }

    /// Why somebody asked for a run, or for the runs of its event, to stop, if
    /// anybody did.
    pub async fn reason_for(
        db: &DatabasePool,
        run_id: &Uuid,
        event_id: Option<&Uuid>,
    ) -> Result<Option<String>, sqlx::Error> {
        let query = "SELECT reason FROM cancel_request WHERE target_id IN ($1, $2)
                     ORDER BY created_at LIMIT 1";
        macro_rules! reason {
            ($pool:expr) => {
                sqlx::query_scalar(query)
                    .bind(run_id)
                    .bind(event_id)
                    .fetch_optional($pool)
                    .await
            };
        }
        match db {
            DatabasePool::Postgres(pool) => reason!(pool),
            DatabasePool::Sqlite(pool) => reason!(pool),
        }
    }

    /// Delete requests no worker needs any more.
    pub async fn cleanup(db: &DatabasePool) -> Result<u64, sqlx::Error> {
        let before = Utc::now() - KEPT;
        Ok(match db {
            DatabasePool::Postgres(pool) => {
                sqlx::query("DELETE FROM cancel_request WHERE created_at < $1")
                    .bind(before)
                    .execute(pool)
                    .await?
                    .rows_affected()
            }
            DatabasePool::Sqlite(pool) => {
                sqlx::query("DELETE FROM cancel_request WHERE created_at < ?")
                    .bind(before)
                    .execute(pool)
                    .await?
                    .rows_affected()
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::run::{Run, RunStatus, RunType, UnstartedRun};
    use crate::db::{insert_test_data, test_db};

    #[tokio::test]
    async fn the_first_request_stands_until_it_is_old() {
        let db = test_db().await;
        let env_id = insert_test_data(&db).await.unwrap().env_id;
        let target = Uuid::now_v7();
        for reason in ["First", "Second"] {
            CancelRequest::create(&db, &env_id, &target, reason)
                .await
                .unwrap();
        }
        let recent = CancelRequest::recent(&db, KEPT).await.unwrap();
        assert_eq!(recent[&target].0, "First");
        assert_eq!(CancelRequest::cleanup(&db).await.unwrap(), 0);
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE cancel_request SET created_at = ?")
            .bind(Utc::now() - KEPT - Duration::minutes(1))
            .execute(pool)
            .await
            .unwrap();
        assert!(CancelRequest::recent(&db, KEPT).await.unwrap().is_empty());
        assert_eq!(CancelRequest::cleanup(&db).await.unwrap(), 1);
    }

    /// A run cancelled before its code ran, or while it waited for its next
    /// retry, ends as cancelled with the reason. One that ended stays as it is.
    #[tokio::test]
    async fn a_run_that_does_not_execute_is_cancelled_in_the_database() {
        let db = test_db().await;
        let data = insert_test_data(&db).await.unwrap();
        let event_id = Uuid::now_v7();
        crate::db::Event::insert_event(
            &db,
            &event_id,
            &data.env_id,
            &data.stream_id,
            "app:event",
            &serde_json::json!({}),
            Utc::now(),
            &data.user_id,
            None,
        )
        .await
        .unwrap();
        let unstarted = UnstartedRun {
            run_id: Uuid::now_v7(),
            env_id: data.env_id,
            stream_id: data.stream_id,
            build_id: data.build_id,
            run_type_id: RunType::Event.as_id(),
            origin_run_id: None,
            event_id,
            by_user_id: data.user_id,
            retry_attempt: 0,
            event_handler_fn: "::app/handler".to_string(),
        };
        Run::record_cancelled_before_start(&db, &unstarted, "Not needed")
            .await
            .unwrap();
        let run = Run::get_run(&db, &unstarted.run_id).await.unwrap();
        assert_eq!(run.status, RunStatus::Cancelled.as_str());
        assert_eq!(run.result.unwrap()["$val"]["msg"], "Not needed");
        let newest = Run::newest_of_event(&db, &data.env_id, &event_id)
            .await
            .unwrap();
        assert_eq!(newest.unwrap().run_id, unstarted.run_id);
        assert!(
            Run::newest_of_event(&db, &Uuid::now_v7(), &event_id)
                .await
                .unwrap()
                .is_none()
        );

        // Not waiting for a retry.
        let again = Run::cancel_pending_retry(&db, &unstarted.run_id, "Again").await;
        assert!(!again.unwrap());
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE run SET status_id = ?, next_retry_at = ? WHERE run_id = ?")
            .bind(RunStatus::PendingRetry.as_id())
            .bind(Utc::now() + Duration::minutes(5))
            .bind(unstarted.run_id)
            .execute(pool)
            .await
            .unwrap();
        let waiting = Run::cancel_pending_retry(&db, &unstarted.run_id, "Give up").await;
        assert!(waiting.unwrap());
        let run = Run::get_run(&db, &unstarted.run_id).await.unwrap();
        assert_eq!(run.status, RunStatus::Cancelled.as_str());
        assert_eq!(run.next_retry_at, None);
        assert_eq!(run.result.unwrap()["$val"]["msg"], "Give up");
    }
}
