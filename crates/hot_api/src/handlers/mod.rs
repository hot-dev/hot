//! API Handlers organized by functional area

mod blobs;
mod builds;
mod calls;
mod context;
mod domains;
mod env;
mod event_handlers;
mod events;
mod files;
mod health;
mod mcp;
pub(crate) mod mcp_oauth;
mod mcp_tasks;
mod org;
pub mod orgs;
mod projects;
pub(crate) mod request;
mod runs;
mod schedules;
mod service_keys;
mod sessions;
mod streams;
mod tasks;
mod webhook;

// Re-export all handlers
pub use blobs::*;
pub use builds::*;
pub use calls::*;
pub use context::*;
pub use domains::*;
pub use env::*;
pub use event_handlers::*;
pub use events::*;
pub use files::*;
pub use health::*;
pub use mcp::*;
pub use org::*;
pub use projects::*;
pub use runs::*;
pub use schedules::*;
pub use service_keys::*;
pub use sessions::*;
pub use streams::*;
pub use tasks::*;
pub use webhook::*;

// ============================================================================
// Shared Types
// ============================================================================

use serde::Deserialize;
use utoipa::ToSchema;

#[derive(Debug, Deserialize, ToSchema)]
pub struct ListQueryParams {
    #[serde(
        default = "default_limit",
        deserialize_with = "deserialize_clamped_limit"
    )]
    pub limit: i64,
    #[serde(default, deserialize_with = "deserialize_clamped_offset")]
    pub offset: i64,
}

pub const MAX_LIST_LIMIT: i64 = 500;

fn default_limit() -> i64 {
    20
}

pub fn deserialize_clamped_limit<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = i64::deserialize(deserializer)?;
    Ok(v.clamp(1, MAX_LIST_LIMIT))
}

pub fn deserialize_clamped_offset<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = i64::deserialize(deserializer)?;
    Ok(v.max(0))
}

// ============================================================================
// Shared Helper Functions
// ============================================================================

/// The longest configured wait honored for a public call. It only keeps a
/// misconfigured value from overflowing a deadline: an installation that sets
/// a long timeout on purpose gets it.
const MAX_CONF_TIMEOUT_SECS: i64 = 24 * 60 * 60;

/// A configured timeout in seconds: at least one second, so a zero or
/// negative setting cannot wrap into an unbounded wait.
pub(crate) fn conf_timeout_secs(conf: &hot::val::Val, key: &str, default_secs: i64) -> u64 {
    conf.get_int_or_default(key, default_secs)
        .clamp(1, MAX_CONF_TIMEOUT_SECS) as u64
}

use axum::{Json, http::StatusCode};
use hot::db::{DatabasePool, api_key::ApiKey, project::Project};
use std::time::Duration;
use uuid::Uuid;

use crate::auth::AuthContext;
use crate::models::ApiErrorResponse;

/// Require a first-party API key principal for administrative endpoints.
pub fn require_api_key(
    auth: &AuthContext,
    message: &'static str,
) -> Result<(), (StatusCode, Json<ApiErrorResponse>)> {
    if auth.is_api_key() {
        return Ok(());
    }

    Err((
        StatusCode::FORBIDDEN,
        Json(ApiErrorResponse::new("forbidden", message)),
    ))
}

/// Require a permission for any scoped credential, including scoped API keys.
///
/// Full-access API keys continue to pass through their `*:*` / `*` grant.
pub fn require_permission(
    auth: &AuthContext,
    resource: &str,
    action: &str,
    message: &'static str,
) -> Result<(), (StatusCode, Json<ApiErrorResponse>)> {
    if auth.has_permission(resource, action) {
        return Ok(());
    }

    Err((
        StatusCode::FORBIDDEN,
        Json(ApiErrorResponse::new("forbidden", message)),
    ))
}

/// The answer when an environment's scope could not be resolved: 403 when it is
/// not admitting requests, and the failure's own status when the database could
/// not say, which a client should retry.
pub(crate) fn environment_unavailable(status: StatusCode) -> (StatusCode, Json<ApiErrorResponse>) {
    let body = if status == StatusCode::FORBIDDEN {
        ApiErrorResponse::new("forbidden", "Environment is not admitting requests")
    } else {
        ApiErrorResponse::for_status(status)
    };
    (status, Json(body))
}

/// How often a run or task subscription looks for a new snapshot.
const SNAPSHOT_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// The longest wait between looks while the database is failing.
const SNAPSHOT_POLL_MAX_BACKOFF: Duration = Duration::from_secs(5);

/// Poll until `read` returns a snapshot newer than the last one sent. `None`
/// when the row is gone, which `is_gone` recognizes.
///
/// Any other failed read is tried again, less often while it lasts. Ending the
/// stream would look like the run or task had finished, and `guard_stream`
/// likewise keeps subscribers through an outage.
pub(crate) async fn next_snapshot<T, E, F>(
    kind: &'static str,
    id: Uuid,
    mut read: impl FnMut() -> F,
    is_gone: impl Fn(&E) -> bool,
) -> Option<T>
where
    F: Future<Output = Result<Option<T>, E>>,
    E: std::fmt::Display,
{
    let mut wait = SNAPSHOT_POLL_INTERVAL;
    loop {
        tokio::time::sleep(wait).await;
        match read().await {
            Ok(Some(snapshot)) => return Some(snapshot),
            Ok(None) => wait = SNAPSHOT_POLL_INTERVAL,
            Err(error) if is_gone(&error) => return None,
            Err(error) => {
                tracing::warn!(kind, %id, %error, "subscription poll failed; trying again");
                wait = (wait * 2).min(SNAPSHOT_POLL_MAX_BACKOFF);
            }
        }
    }
}

fn project_error_response(
    error: hot::db::project::ProjectError,
) -> (StatusCode, Json<ApiErrorResponse>) {
    match error {
        hot::db::project::ProjectError::NotFound => (
            StatusCode::NOT_FOUND,
            Json(ApiErrorResponse::not_found("Project")),
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiErrorResponse::internal_error(&error.to_string())),
        ),
    }
}

/// Helper to get project and verify ownership
pub async fn get_and_verify_project(
    db: &DatabasePool,
    api_key: &ApiKey,
    project_id_or_slug: &str,
) -> Result<Project, (StatusCode, Json<ApiErrorResponse>)> {
    let project = if let Ok(project_id) = Uuid::parse_str(project_id_or_slug) {
        Project::get_project(db, &project_id).await
    } else {
        Project::get_project_by_env_and_name(db, &api_key.env_id, project_id_or_slug)
            .await
            .and_then(|opt| opt.ok_or(hot::db::project::ProjectError::NotFound))
    }
    .map_err(project_error_response)?;

    // Verify ownership
    if project.env_id != api_key.env_id {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ApiErrorResponse::not_found("Project")),
        ));
    }

    Ok(project)
}

/// Resolve ownership without mutating an inactive project before its related
/// resource has been authorized.
pub(super) async fn get_and_verify_project_including_inactive(
    db: &DatabasePool,
    api_key: &ApiKey,
    project_id_or_slug: &str,
) -> Result<Project, (StatusCode, Json<ApiErrorResponse>)> {
    let project = if let Ok(project_id) = Uuid::parse_str(project_id_or_slug) {
        Project::get_project_including_inactive(db, &project_id).await
    } else {
        Project::get_project_by_env_and_name(db, &api_key.env_id, project_id_or_slug)
            .await
            .and_then(|opt| opt.ok_or(hot::db::project::ProjectError::NotFound))
    }
    .map_err(project_error_response)?;

    if project.env_id != api_key.env_id {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ApiErrorResponse::not_found("Project")),
        ));
    }

    Ok(project)
}

/// Helper for write paths that should bring an inactive project back online.
pub async fn get_and_ensure_active_project(
    db: &DatabasePool,
    api_key: &ApiKey,
    project_id_or_slug: &str,
) -> Result<Project, (StatusCode, Json<ApiErrorResponse>)> {
    let project =
        get_and_verify_project_including_inactive(db, api_key, project_id_or_slug).await?;

    if project.active {
        return Ok(project);
    }

    Project::toggle_active(db, &project.project_id, true, &api_key.created_by_user_id)
        .await
        .map_err(project_error_response)?;

    tracing::info!(
        "Reactivated project {} while handling write request",
        project.project_id
    );

    Project::get_project(db, &project.project_id)
        .await
        .map_err(project_error_response)
}

/// Unwrap the optional blob-store request extension. The layer is absent in
/// some test routers, and the store itself is None when blob spill is
/// disabled; both mean "no rehydration".
pub(crate) fn blob_store_from_ext(
    ext: Option<axum::Extension<Option<std::sync::Arc<hot::blob::BlobStore>>>>,
) -> Option<std::sync::Arc<hot::blob::BlobStore>> {
    ext.and_then(|axum::Extension(store)| store)
}

/// [`rehydrate_payloads`] for one payload.
pub(crate) async fn rehydrate_payload_json(
    db: &DatabasePool,
    blob_store: Option<&std::sync::Arc<hot::blob::BlobStore>>,
    env_id: Uuid,
    mut payload: Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    rehydrate_payloads(db, blob_store, env_id, payload.iter_mut().collect()).await;
    payload
}

/// Rehydrate spilled BlobRefs in persisted JSON payloads of one environment
/// (run results, event data, call args) before returning them to API callers.
/// A list passes its whole page at once, so that it is looked up and read
/// together. Display reads fail open: on rehydration errors the original JSON
/// (still holding the BlobRef map) is left in place and a warning is logged,
/// so one oversized or missing blob does not break list endpoints.
pub(crate) async fn rehydrate_payloads(
    db: &DatabasePool,
    blob_store: Option<&std::sync::Arc<hot::blob::BlobStore>>,
    env_id: Uuid,
    mut payloads: Vec<&mut serde_json::Value>,
) {
    let Some(store) = blob_store else {
        return;
    };
    payloads.retain(|payload| hot::blob::json_contains_blob_ref(payload));
    if payloads.is_empty() {
        return;
    }
    let org_id = match hot::db::Env::get_env(db, &env_id).await {
        Ok(env) => env.org_id,
        Err(e) => {
            tracing::warn!(%env_id, error = %e, "cannot resolve org for blob rehydration; returning payload as-is");
            return;
        }
    };
    let scope = hot::blob::BlobScope {
        org_id,
        env_id: Some(env_id),
        run_id: None,
    };
    let budget = hot::blob::RehydrateBudget::from_config(store.config());
    for e in store.rehydrate_json_page(payloads, scope, budget).await {
        tracing::warn!(%env_id, error = %e, "blob rehydration failed; returning payload as-is");
    }
}

/// Get org_id for the API key's environment
pub async fn get_org_id_for_env(
    db: &DatabasePool,
    env_id: &Uuid,
) -> Result<Uuid, (StatusCode, Json<ApiErrorResponse>)> {
    let env = hot::db::Env::get_env(db, env_id).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiErrorResponse::internal_error(&e.to_string())),
        )
    })?;
    Ok(env.org_id)
}

/// Small results arrive inline. A completion without a payload refers to the
/// committed run row; the worker flushes that row before publishing the notice.
pub(crate) async fn resolve_stream_result(
    db: &DatabasePool,
    blob_store: Option<&std::sync::Arc<hot::blob::BlobStore>>,
    env_id: Uuid,
    run_id: Uuid,
    inline: Option<serde_json::Value>,
) -> Result<Option<serde_json::Value>, String> {
    if inline.is_some() {
        return Ok(inline);
    }
    let run = hot::db::Run::get_run(db, &run_id)
        .await
        .map_err(|e| e.to_string())?;
    if run.env_id != env_id {
        return Err("Run is outside the authorized environment".into());
    }
    Ok(rehydrate_payload_json(db, blob_store, env_id, run.result).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_poll_outlasts_a_failing_database_but_not_a_deleted_row() {
        let id = Uuid::now_v7();
        let mut answers = vec![Err("unavailable"), Ok(None), Ok(Some(7))].into_iter();
        let mut read = || std::future::ready(answers.next().unwrap());
        let is_gone = |error: &&str| *error == "gone";
        assert_eq!(next_snapshot("run", id, &mut read, is_gone).await, Some(7));
        let gone = || std::future::ready(Err::<Option<i32>, _>("gone"));
        assert_eq!(next_snapshot("run", id, gone, is_gone).await, None);
    }

    #[test]
    fn a_scope_that_could_not_be_read_is_not_forbidden() {
        for (status, code) in [
            (StatusCode::FORBIDDEN, "forbidden"),
            (StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
        ] {
            let (answered, Json(body)) = environment_unavailable(status);
            assert_eq!((answered, body.error.code.as_str()), (status, code));
        }
    }

    #[test]
    fn configured_timeouts_keep_long_values_and_floor_at_one_second() {
        let conf = hot::val!({"mcp": {"timeout": 900}, "webhook": {"timeout": -5}});
        assert_eq!(conf_timeout_secs(&conf, "mcp.timeout", 60), 900);
        assert_eq!(conf_timeout_secs(&conf, "webhook.timeout", 30), 1);
        assert_eq!(conf_timeout_secs(&conf, "missing.timeout", 30), 30);
        let huge = hot::val!({"mcp": {"timeout": 9_000_000_000_000_i64}});
        assert_eq!(
            conf_timeout_secs(&huge, "mcp.timeout", 60),
            MAX_CONF_TIMEOUT_SECS as u64
        );
    }
    use chrono::Utc;
    use hot::db::{self, Project, api_key::ApiKey};

    fn test_api_key(env_id: Uuid, user_id: Uuid) -> ApiKey {
        ApiKey {
            api_key_id: Uuid::now_v7(),
            env_id,
            description: "test".to_string(),
            key_data: serde_json::json!({}),
            active: true,
            created_by_user_id: user_id,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            updated_by_user_id: None,
            active_toggle_at: None,
            active_toggle_by_user_id: None,
            permissions: serde_json::json!({"*:*": ["*"]}),
        }
    }

    #[tokio::test]
    async fn completion_without_inline_result_reads_the_authorized_stored_value() {
        let db = db::test_db().await;
        let data = db::insert_test_data(&db).await.unwrap();
        let db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let result = serde_json::json!({"body":"x".repeat(70_000)});
        sqlx::query(
            "UPDATE run SET result=?,status_id=2,stop_time=CURRENT_TIMESTAMP WHERE run_id=?",
        )
        .bind(result.to_string())
        .bind(data.run_id)
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(
            resolve_stream_result(&db, None, data.env_id, data.run_id, None)
                .await
                .unwrap(),
            Some(result)
        );
        assert!(
            resolve_stream_result(&db, None, Uuid::now_v7(), data.run_id, None)
                .await
                .is_err()
        );
        assert_eq!(
            resolve_stream_result(
                &db,
                None,
                data.env_id,
                Uuid::now_v7(),
                Some(serde_json::json!(42))
            )
            .await
            .unwrap(),
            Some(serde_json::json!(42))
        );
    }

    #[test]
    fn scoped_api_key_permissions_are_enforced() {
        let mut api_key = test_api_key(Uuid::now_v7(), Uuid::now_v7());
        api_key.permissions = serde_json::json!({"event:order:*": ["create"]});
        let auth = AuthContext::ApiKey(api_key);

        assert!(
            require_permission(&auth, "event:order:placed", "create", "permission denied",).is_ok()
        );
        assert!(
            require_permission(&auth, "event:invoice:paid", "create", "permission denied",)
                .is_err()
        );
        assert!(require_api_key(&auth, "API key required").is_ok());
    }

    #[test]
    fn full_access_api_key_permissions_remain_unrestricted() {
        let auth = AuthContext::ApiKey(test_api_key(Uuid::now_v7(), Uuid::now_v7()));

        assert!(require_permission(&auth, "mcp:any/tool", "execute", "permission denied").is_ok());
        assert!(require_permission(&auth, "stream:any", "read", "permission denied").is_ok());
    }

    #[tokio::test]
    async fn write_project_lookup_reactivates_inactive_project_by_slug() {
        let db = db::test_db().await;
        let data = db::insert_test_data(&db).await.unwrap();
        let api_key = test_api_key(data.env_id, data.user_id);

        Project::toggle_active(&db, &data.project_id, false, &data.user_id)
            .await
            .unwrap();

        let project = get_and_ensure_active_project(&db, &api_key, "test-project")
            .await
            .unwrap();

        assert_eq!(project.project_id, data.project_id);
        assert!(project.active);
        assert!(
            Project::get_project(&db, &data.project_id)
                .await
                .unwrap()
                .active
        );
    }

    #[tokio::test]
    async fn write_project_lookup_reactivates_inactive_project_by_id() {
        let db = db::test_db().await;
        let data = db::insert_test_data(&db).await.unwrap();
        let api_key = test_api_key(data.env_id, data.user_id);

        Project::toggle_active(&db, &data.project_id, false, &data.user_id)
            .await
            .unwrap();

        let project = get_and_ensure_active_project(&db, &api_key, &data.project_id.to_string())
            .await
            .unwrap();

        assert_eq!(project.project_id, data.project_id);
        assert!(project.active);
        assert!(
            Project::get_project(&db, &data.project_id)
                .await
                .unwrap()
                .active
        );
    }
}
