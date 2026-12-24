//! Tool calls that an MCP client follows as a task (the Tasks extension,
//! `io.modelcontextprotocol/tasks`).
//!
//! The runs of the call's event say how a task is doing, so a row changes only
//! when the client does something: answer a question or cancel.

use super::DatabasePool;
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value as JsonValue, json};
use sqlx::{FromRow, types::Json};
use uuid::Uuid;

/// How long a client can ask about a task.
pub const MCP_TASK_TTL: Duration = Duration::hours(24);

#[derive(Debug, Clone, FromRow)]
pub struct McpTask {
    pub task_id: Uuid,
    pub env_id: Uuid,
    pub service: String,
    pub caller: Option<String>,
    pub call: Json<JsonValue>,
    pub event_id: Uuid,
    pub round: i32,
    pub input_responses: Json<JsonValue>,
    pub error: Option<Json<JsonValue>>,
    pub cancelled_at: Option<DateTime<Utc>>,
    version: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl McpTask {
    pub fn new(
        env_id: Uuid,
        service: &str,
        caller: Option<String>,
        call: JsonValue,
        event_id: Uuid,
    ) -> Self {
        let now = Utc::now();
        Self {
            task_id: Uuid::new_v4(),
            env_id,
            service: service.to_string(),
            caller,
            call: Json(call),
            event_id,
            round: 0,
            input_responses: Json(json!({})),
            error: None,
            cancelled_at: None,
            version: 0,
            created_at: now,
            updated_at: now,
            expires_at: now + MCP_TASK_TTL,
        }
    }

    pub async fn insert(&self, db: &DatabasePool) -> Result<(), sqlx::Error> {
        on_pool!(db, |pool| sqlx::query(
            "INSERT INTO mcp_task (task_id, env_id, service, caller, call, event_id, round,
                 input_responses, version, created_at, updated_at, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(self.task_id)
        .bind(self.env_id)
        .bind(&self.service)
        .bind(&self.caller)
        .bind(&self.call)
        .bind(self.event_id)
        .bind(self.round)
        .bind(&self.input_responses)
        .bind(self.version)
        .bind(self.created_at)
        .bind(self.updated_at)
        .bind(self.expires_at)
        .execute(pool) => rows)?;
        Ok(())
    }

    /// A task of a service, if `caller` made it.
    pub async fn get(
        db: &DatabasePool,
        env_id: &Uuid,
        service: &str,
        caller: Option<&str>,
        task_id: &Uuid,
    ) -> Result<Option<Self>, sqlx::Error> {
        let task: Option<Self> = on_pool!(db, |pool| sqlx::query_as(
            "SELECT * FROM mcp_task
             WHERE task_id = $1 AND env_id = $2 AND service = $3 AND expires_at > $4",
        )
        .bind(task_id)
        .bind(env_id)
        .bind(service)
        .bind(Utc::now())
        .fetch_optional(pool))?;
        Ok(task.filter(|task| task.caller.as_deref() == caller))
    }

    /// Store what changed since the task was read. Returns `false`, and stores
    /// nothing, when somebody else changed it in the meantime.
    pub async fn save(&mut self, db: &DatabasePool) -> Result<bool, sqlx::Error> {
        let now = Utc::now();
        let rows = on_pool!(db, |pool| sqlx::query(
            "UPDATE mcp_task SET event_id = $1, round = $2, input_responses = $3, error = $4,
                 cancelled_at = $5, updated_at = $6, version = version + 1
             WHERE task_id = $7 AND version = $8",
        )
        .bind(self.event_id)
        .bind(self.round)
        .bind(&self.input_responses)
        .bind(&self.error)
        .bind(self.cancelled_at)
        .bind(now)
        .bind(self.task_id)
        .bind(self.version)
        .execute(pool) => rows)?;
        if rows == 0 {
            return Ok(false);
        }
        self.updated_at = now;
        self.version += 1;
        Ok(true)
    }

    pub async fn cleanup(db: &DatabasePool) -> Result<u64, sqlx::Error> {
        on_pool!(db, |pool| sqlx::query("DELETE FROM mcp_task WHERE expires_at < $1")
            .bind(Utc::now())
            .execute(pool) => rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{insert_test_data, test_db};

    #[tokio::test]
    async fn only_the_caller_finds_a_task_and_only_one_change_wins() {
        let db = test_db().await;
        let env_id = insert_test_data(&db).await.unwrap().env_id;
        let caller = Some("api-key:1".to_string());
        let call = json!({"name": "report"});
        let task = McpTask::new(env_id, "billing", caller, call, Uuid::now_v7());
        task.insert(&db).await.unwrap();
        let get = async |env_id: Uuid, service: &str, caller: Option<&str>| {
            McpTask::get(&db, &env_id, service, caller, &task.task_id)
                .await
                .unwrap()
        };
        let mut first = get(env_id, "billing", Some("api-key:1")).await.unwrap();
        assert_eq!(first.call.0["name"], "report");
        assert!(get(env_id, "billing", Some("api-key:2")).await.is_none());
        assert!(get(env_id, "billing", None).await.is_none());
        assert!(get(env_id, "other", Some("api-key:1")).await.is_none());
        assert!(
            get(Uuid::now_v7(), "billing", Some("api-key:1"))
                .await
                .is_none()
        );

        let mut second = first.clone();
        first.round = 1;
        assert!(first.save(&db).await.unwrap());
        second.cancelled_at = Some(Utc::now());
        assert!(!second.save(&db).await.unwrap());
        first.cancelled_at = Some(Utc::now());
        assert!(first.save(&db).await.unwrap());
        let stored = get(env_id, "billing", Some("api-key:1")).await.unwrap();
        assert_eq!((stored.round, stored.cancelled_at.is_some()), (1, true));

        assert_eq!(McpTask::cleanup(&db).await.unwrap(), 0);
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE mcp_task SET expires_at = ?")
            .bind(Utc::now() - Duration::minutes(1))
            .execute(pool)
            .await
            .unwrap();
        assert!(get(env_id, "billing", Some("api-key:1")).await.is_none());
        assert_eq!(McpTask::cleanup(&db).await.unwrap(), 1);
    }
}
