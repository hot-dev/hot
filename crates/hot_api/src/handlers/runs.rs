//! Run execution tracking handlers

use crate::ApiStateData;
use crate::models::*;
use axum::{
    Extension, Json,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header::CONTENT_LENGTH},
    response::sse::{Event as SseEvent, KeepAlive, Sse},
};
use futures::stream::Stream;
use hot::blob::BlobStore;
use hot::db::{
    api_key::ApiKey,
    run::{Run, RunError, RunScope, RunStatus, RunType, RunVersion},
};
use hot::time_range::TimeRange;
use serde::{Deserialize, Serialize};
use std::{convert::Infallible, sync::Arc, time::Duration};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{
    blob_store_from_ext, deserialize_clamped_limit, deserialize_clamped_offset,
    rehydrate_payload_json,
};
use crate::{auth::AuthContext, rate_limit};

#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "type")]
pub enum RunEvent {
    #[serde(rename = "run:update")]
    RunUpdate { run: RunResponse },
}

fn run_error(error: RunError) -> (StatusCode, Json<ApiErrorResponse>) {
    match error {
        RunError::NotFound => (
            StatusCode::NOT_FOUND,
            Json(ApiErrorResponse::not_found("Run")),
        ),
        other => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiErrorResponse::internal_error(&other.to_string())),
        ),
    }
}

fn run_is_terminal(run: &Run) -> bool {
    matches!(run.status.as_str(), "succeeded" | "failed" | "cancelled")
}

async fn authorize_run(
    db: &hot::db::DatabasePool,
    api_key: &ApiKey,
    run_id: &Uuid,
) -> Result<Run, (StatusCode, Json<ApiErrorResponse>)> {
    let run = Run::get_run(db, run_id).await.map_err(run_error)?;
    if run.env_id != api_key.env_id {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ApiErrorResponse::not_found("Run")),
        ));
    }
    Ok(run)
}

pub(crate) async fn run_to_response(
    db: &hot::db::DatabasePool,
    blob_store: Option<&Arc<BlobStore>>,
    run: &Run,
) -> RunResponse {
    let result = rehydrate_payload_json(db, blob_store, run.env_id, run.result.clone()).await;
    RunResponse {
        run_id: run.run_id,
        env_id: run.env_id,
        stream_id: run.stream_id,
        build_id: run.build_id,
        run_type: run.run_type.clone(),
        status: run.status.clone(),
        start_time: run.start_time,
        stop_time: run.stop_time,
        origin_run_id: run.origin_run_id,
        event_id: run.event_id,
        result,
        project_id: run.project_id,
        project_name: run.project_name.clone(),
        retry_attempt: run.retry_attempt,
        next_retry_at: run.next_retry_at,
    }
}

fn default_limit() -> i64 {
    20
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct RunFilters {
    #[serde(
        default = "default_limit",
        deserialize_with = "deserialize_clamped_limit"
    )]
    pub limit: i64,
    #[serde(default, deserialize_with = "deserialize_clamped_offset")]
    pub offset: i64,
    pub status: Option<String>, // running|succeeded|failed|cancelled|pending_retry
    #[serde(rename = "type")]
    pub run_type: Option<String>, // call|event|schedule|run|eval|repl
    pub time_range: Option<String>, // P7D|PT1H (ISO 8601 duration)|all
    pub project_id: Option<Uuid>,
    pub stream_id: Option<Uuid>,
    pub function: Option<String>, // whole name, e.g. ::myapp::orders/on-placed
}

fn bad_filter(message: &str) -> (StatusCode, Json<ApiErrorResponse>) {
    (
        StatusCode::BAD_REQUEST,
        Json(ApiErrorResponse::bad_request(message)),
    )
}

/// The status, type and start-time filters, when each is one this endpoint
/// knows. A value it doesn't know is refused: dropping the filter would answer
/// with runs the caller asked to leave out, and matching nothing would look
/// like there were none.
type CheckedFilters = (
    Option<RunStatus>,
    Option<RunType>,
    Option<chrono::DateTime<chrono::Utc>>,
);

fn check_filters(
    filters: &RunFilters,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<CheckedFilters, (StatusCode, Json<ApiErrorResponse>)> {
    let status = filters
        .status
        .as_deref()
        .map(str::parse::<RunStatus>)
        .transpose()
        .map_err(|_| {
            bad_filter(
                "status must be one of running, succeeded, failed, cancelled or pending_retry",
            )
        })?;
    // `task` is a run type, though this list leaves task runs out.
    let run_type = filters
        .run_type
        .as_deref()
        .map(str::parse::<RunType>)
        .transpose()
        .map_err(|_| bad_filter("type must be one of call, event, schedule, run, eval or repl"))?;
    let since = match filters.time_range.as_deref() {
        None | Some("" | "all") => None,
        Some(value) => {
            let range = TimeRange::parse(value).map_err(|_| {
                bad_filter(
                    "time_range must be an ISO 8601 duration of at most 10 years, such as P7D or PT1H, or all",
                )
            })?;
            Some(range.cutoff(now))
        }
    };
    Ok((status, run_type, since))
}

pub async fn list_runs(
    State((db, _storage, _conf, _stream_pubsub)): State<ApiStateData>,
    Extension(auth): Extension<AuthContext>,
    Extension(api_key): Extension<ApiKey>,
    blob_store: Option<Extension<Option<Arc<BlobStore>>>>,
    Query(filters): Query<RunFilters>,
) -> Result<Json<ApiListResponse<RunResponse>>, (StatusCode, Json<ApiErrorResponse>)> {
    super::require_api_key(&auth, "Only API keys can list runs.")?;
    let blob_store = blob_store_from_ext(blob_store);

    let (status, run_type, time_range_cutoff) = check_filters(&filters, chrono::Utc::now())?;
    let statuses: Option<Vec<&str>> = status.map(|s| vec![s.as_str()]);
    let run_types: Option<Vec<&str>> = run_type.map(|t| vec![t.as_str()]);
    let scope = RunScope {
        project_id: filters.project_id.as_ref(),
        stream_id: filters.stream_id.as_ref(),
        function: filters.function.as_deref(),
    };

    let runs = Run::get_filtered_runs_by_env(
        &db,
        &api_key.env_id,
        statuses.as_deref(),
        run_types.as_deref(),
        time_range_cutoff,
        scope,
        None, // search_term - not supported in API yet
        Some(filters.limit),
        Some(filters.offset),
    )
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiErrorResponse::internal_error(&e.to_string())),
        )
    })?;

    let total = Run::get_filtered_count_by_env(
        &db,
        &api_key.env_id,
        statuses.as_deref(),
        run_types.as_deref(),
        time_range_cutoff,
        scope,
        None, // search_term - not supported in API yet
    )
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiErrorResponse::internal_error(&e.to_string())),
        )
    })?;

    let mut run_responses: Vec<RunResponse> = Vec::with_capacity(runs.len());
    for r in runs {
        let result = rehydrate_payload_json(&db, blob_store.as_ref(), r.env_id, r.result).await;
        run_responses.push(RunResponse {
            run_id: r.run_id,
            env_id: r.env_id,
            stream_id: r.stream_id,
            build_id: r.build_id,
            run_type: r.run_type,
            status: r.status,
            start_time: r.start_time,
            stop_time: r.stop_time,
            origin_run_id: r.origin_run_id,
            event_id: r.event_id,
            result,
            project_id: r.project_id,
            project_name: r.project_name,
            retry_attempt: r.retry_attempt,
            next_retry_at: r.next_retry_at,
        });
    }

    Ok(Json(ApiListResponse::new(
        run_responses,
        total,
        filters.limit,
        filters.offset,
    )))
}

pub async fn get_run(
    State((db, _storage, _conf, _stream_pubsub)): State<ApiStateData>,
    Extension(auth): Extension<AuthContext>,
    Extension(api_key): Extension<ApiKey>,
    blob_store: Option<Extension<Option<Arc<BlobStore>>>>,
    Path(run_id): Path<Uuid>,
) -> Result<Json<ApiResponse<RunResponse>>, (StatusCode, Json<ApiErrorResponse>)> {
    super::require_api_key(&auth, "Only API keys can read runs.")?;
    let blob_store = blob_store_from_ext(blob_store);

    let run = authorize_run(&db, &api_key, &run_id).await?;
    Ok(Json(ApiResponse::new(
        run_to_response(&db, blob_store.as_ref(), &run).await,
    )))
}

#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(default)]
pub struct CancelRunRequest {
    /// Shown as the reason the run ended. At most 500 characters.
    pub reason: Option<String>,
}

/// The reason to record for a cancel request. Its body is optional, with or
/// without a content type.
fn cancel_reason(
    headers: &HeaderMap,
    body: Result<Option<Json<CancelRunRequest>>, JsonRejection>,
) -> Result<String, (StatusCode, Json<ApiErrorResponse>)> {
    let request = match body {
        Ok(request) => request.map(|Json(request)| request),
        Err(_)
            if headers
                .get(CONTENT_LENGTH)
                .is_some_and(|length| length == "0") =>
        {
            None
        }
        Err(rejection) => {
            let mut error = ApiErrorResponse::for_status(rejection.status());
            error.error.message = rejection.body_text();
            return Err((rejection.status(), Json(error)));
        }
    };
    let reason = request.and_then(|request| request.reason);
    let reason = reason.as_deref().map(str::trim).unwrap_or_default();
    if reason.chars().count() > 500 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiErrorResponse::bad_request(
                "`reason` must be at most 500 characters",
            )),
        ));
    }
    Ok(if reason.is_empty() {
        "Cancelled through the API".to_string()
    } else {
        reason.to_string()
    })
}

/// Ask for a run to stop. A running one stops shortly after, one that waits
/// for its next retry at once. The response has the run as it is now.
pub async fn cancel_run(
    State((db, _storage, _conf, stream_pubsub)): State<ApiStateData>,
    Extension(auth): Extension<AuthContext>,
    Extension(api_key): Extension<ApiKey>,
    blob_store: Option<Extension<Option<Arc<BlobStore>>>>,
    Path(run_id): Path<Uuid>,
    headers: HeaderMap,
    body: Result<Option<Json<CancelRunRequest>>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<RunResponse>>), (StatusCode, Json<ApiErrorResponse>)> {
    super::require_api_key(&auth, "Only API keys can cancel runs.")?;
    let reason = cancel_reason(&headers, body)?;
    let blob_store = blob_store_from_ext(blob_store);
    let run = authorize_run(&db, &api_key, &run_id).await?;
    let failed = |error: &dyn std::fmt::Display| {
        tracing::error!("Failed to cancel run {run_id}: {error}");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiErrorResponse::internal_error("Failed to cancel the run")),
        )
    };
    let waiting = run.status == RunStatus::PendingRetry.as_str()
        && Run::cancel_pending_retry(&db, &run_id, &reason)
            .await
            .map_err(run_error)?;
    if !waiting {
        // Its retry may have started since.
        let run = authorize_run(&db, &api_key, &run_id).await?;
        if run.status != RunStatus::Running.as_str() {
            return Err((
                StatusCode::CONFLICT,
                Json(ApiErrorResponse::new(
                    "run_not_active",
                    format!("The run has already ended: {}", run.status),
                )),
            ));
        }
        if run.run_type_id == RunType::Task.as_id() {
            // The run of a task has the task's ID.
            hot::lang::hot::task::cancel_task(&db, stream_pubsub.as_deref(), run_id, run.env_id)
                .await
                .map_err(|error| failed(&error))?;
        } else {
            hot::db::CancelRequest::create(&db, &run.env_id, &run_id, &reason)
                .await
                .map_err(|error| failed(&error))?;
        }
    }
    let run = authorize_run(&db, &api_key, &run_id).await?;
    let response = run_to_response(&db, blob_store.as_ref(), &run).await;
    Ok((StatusCode::ACCEPTED, Json(ApiResponse::new(response))))
}

/// Subscribe to durable run snapshots until the run reaches a terminal state.
///
/// The first event is always the run's current persisted state. This makes a
/// reconnect safe even when completion happened while the client was offline.
pub async fn subscribe_to_run(
    State((db, _storage, conf, _stream_pubsub)): State<ApiStateData>,
    Extension(auth): Extension<AuthContext>,
    Extension(api_key): Extension<ApiKey>,
    blob_store: Option<Extension<Option<Arc<BlobStore>>>>,
    Path(run_id): Path<Uuid>,
) -> Result<
    Sse<impl Stream<Item = Result<SseEvent, Infallible>>>,
    (StatusCode, Json<ApiErrorResponse>),
> {
    super::require_api_key(&auth, "Only API keys can read runs.")?;
    let blob_store = blob_store_from_ext(blob_store);
    let initial = authorize_run(&db, &api_key, &run_id).await?;
    let connection_guard = rate_limit::acquire_sse_connection(&db, &conf, &auth, "run-subscribe")
        .await
        .map_err(|exceeded| {
            (
                exceeded.status_code(),
                Json(rate_limit::rate_limit_error_body(exceeded)),
            )
        })?;

    let db_clone = db.clone();
    let blob_store_clone = blob_store.clone();
    let stream_scope = crate::auth::runtime_database_scope(&db, auth.env_id())
        .await
        .map_err(super::environment_unavailable)?;
    let stream_auth = auth.clone();
    let guard_permissions = vec![(format!("run:{}", run_id), "read".into())];
    let stream_db = db.clone();
    let stream = async_stream::stream! {
        let _connection_guard = connection_guard;
        let mut run = initial;

        loop {
            let terminal = run_is_terminal(&run);
            let response = run_to_response(&db_clone, blob_store_clone.as_ref(), &run).await;
            let event = RunEvent::RunUpdate { run: response };
            if let Ok(json) = serde_json::to_string(&event) {
                yield Ok(SseEvent::default().event("run:update").data(json));
            }
            if terminal {
                break;
            }

            let seen = RunVersion::from(&run);
            let next = super::next_snapshot("run", run_id, || async {
                if Run::get_version(&db_clone, &run_id).await? == seen {
                    return Ok(None);
                }
                Run::get_run(&db_clone, &run_id).await.map(Some)
            }, |error| matches!(error, RunError::NotFound))
            .await;
            let Some(next) = next else { break; };
            run = next;
        }
    };

    Ok(Sse::new(crate::auth::guard_stream(
        stream,
        stream_db,
        Some(stream_auth),
        stream_scope,
        guard_permissions,
    ))
    .keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    ))
}

pub async fn get_run_stats(
    State((db, _storage, _conf, _stream_pubsub)): State<ApiStateData>,
    Extension(auth): Extension<AuthContext>,
    Extension(api_key): Extension<ApiKey>,
) -> Result<Json<ApiResponse<RunStatsResponse>>, (StatusCode, Json<ApiErrorResponse>)> {
    super::require_api_key(&auth, "Only API keys can read run stats.")?;

    let counts = Run::get_all_status_counts_by_env(&db, &api_key.env_id)
        .await
        .map_err(run_error)?;

    Ok(Json(ApiResponse::new(RunStatsResponse {
        total_runs: counts.total,
        running: counts.running,
        succeeded: counts.succeeded,
        failed: counts.failed,
        cancelled: counts.cancelled,
        pending_retry: counts.pending_retry,
    })))
}
