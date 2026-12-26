//! Stream subscription (SSE) handlers
//!
//! Supports two transport styles:
//!   - **GET /v1/streams/{id}/subscribe** — Classic SSE (persistent stream, client subscribes)
//!   - **POST /v1/streams/{id}/subscribe** — Streamable HTTP (subscribe via POST, SSE response)
//!
//! Both return the same SSE events; the difference is how the connection starts.

use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::sse::{Event as SseEvent, KeepAlive, Sse},
};
use futures::stream::Stream;
use hot::db::{
    DatabasePool,
    api_key::ApiKey,
    run::{Run, RunError, RunHead, RunStatus, RunType},
    stream::{Stream as DbStream, StreamError},
    task::{Task, TaskError, TaskVersion},
};
use hot::permission::actions;
use hot::stream::{
    StreamEvent as PubSubEvent, StreamNext, StreamPubSub, StreamSubscriber, StreamSubscriberFactory,
};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, MissedTickBehavior};
use utoipa::ToSchema;
use uuid::Uuid;

use hot::blob::BlobStore;

use super::{
    blob_store_from_ext, get_and_verify_project, publish_event_internal, rehydrate_payloads,
};
use crate::ApiStateData;
use crate::access_log::OptionalAccessId;
use crate::auth::AuthContext;
use crate::models::*;
use crate::rate_limit;

fn stream_not_found() -> (StatusCode, Json<ApiErrorResponse>) {
    (
        StatusCode::NOT_FOUND,
        Json(ApiErrorResponse::not_found("Stream")),
    )
}

fn stream_lookup_error(e: StreamError) -> (StatusCode, Json<ApiErrorResponse>) {
    match e {
        StreamError::NotFound => stream_not_found(),
        other => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiErrorResponse::internal_error(&format!(
                "Failed to look up stream: {}",
                other
            ))),
        ),
    }
}

enum StreamLookup {
    Found,
    Missing,
    WrongEnv,
}

async fn lookup_stream_for_env(
    db: &hot::db::DatabasePool,
    stream_id: &Uuid,
    env_id: Uuid,
) -> Result<StreamLookup, (StatusCode, Json<ApiErrorResponse>)> {
    match DbStream::get_env_id(db, *stream_id).await {
        Ok(Some(owner)) if owner == env_id => Ok(StreamLookup::Found),
        Ok(Some(_)) => Ok(StreamLookup::WrongEnv),
        Ok(None) => Ok(StreamLookup::Missing),
        Err(e) => Err(stream_lookup_error(e)),
    }
}

async fn require_stream_in_env(
    db: &hot::db::DatabasePool,
    stream_id: &Uuid,
    env_id: Uuid,
) -> Result<(), (StatusCode, Json<ApiErrorResponse>)> {
    match lookup_stream_for_env(db, stream_id, env_id).await? {
        StreamLookup::Found => Ok(()),
        StreamLookup::Missing | StreamLookup::WrongEnv => Err(stream_not_found()),
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct StreamSubscribeParams {
    /// Optional project filter - only include runs from this project
    pub project: Option<String>,
}

/// SSE event types for stream subscription
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "type")]
pub enum StreamEvent {
    #[serde(rename = "run:start")]
    RunStart { run: RunResponse },
    #[serde(rename = "run:stop")]
    RunStop { run: RunResponse },
    /// A run failed. When the failure is retried, `run.status` is
    /// `pending_retry` (also after the retry scheduler stores the attempt as
    /// `failed`), and `retry_run_id` names the retry once it has started.
    #[serde(rename = "run:fail")]
    RunFail {
        run: RunResponse,
        #[serde(skip_serializing_if = "Option::is_none")]
        retry_run_id: Option<Uuid>,
    },
    #[serde(rename = "run:cancel")]
    RunCancel { run: RunResponse },
    /// Durable task snapshot for a task associated with this stream.
    #[serde(rename = "task:update")]
    TaskUpdate { task: TaskResponse },
    /// User-emitted stream data (partial results, progress, SSE events, etc.)
    #[serde(rename = "stream:data")]
    StreamData {
        stream_data_id: Uuid,
        run_id: Uuid,
        data_type: String,
        payload: serde_json::Value,
    },
    /// Sent first to a client that reconnects with `Last-Event-ID` when some
    /// `stream:data` since then is no longer available.
    #[serde(rename = "stream:gap")]
    StreamGap { stream_id: Uuid },
    #[serde(rename = "stream:complete")]
    StreamComplete { stream_id: Uuid },
    #[serde(rename = "keepalive")]
    Keepalive,
}

async fn task_update_sse(
    db: &hot::db::DatabasePool,
    blob_store: Option<&Arc<BlobStore>>,
    task: &Task,
) -> Option<SseEvent> {
    let task = super::task_to_response(db, blob_store, task).await;
    let event = StreamEvent::TaskUpdate { task };
    serde_json::to_string(&event)
        .ok()
        .map(|json| SseEvent::default().event("task:update").data(json))
}

/// Subscribe to a stream via Server-Sent Events
///
/// This endpoint provides real-time updates for all events and runs in a stream.
/// Uses push-based pub/sub when available, with database polling as fallback.
///
/// Events emitted:
/// - `run:start` - A new run has started
/// - `stream:data` - Real-time streaming data from a run
/// - `run:stop` - A run completed successfully
/// - `run:fail` - A run failed
/// - `run:cancel` - A run was cancelled
/// - `task:update` - A durable task snapshot changed
/// - `stream:complete` - The stream has completed (no more updates expected)
/// - `stream:gap` - Some `stream:data` since `Last-Event-ID` is gone
///
/// Event IDs are positions in the stream's `stream:data`. A client that sends
/// the last one back as `Last-Event-ID` gets what it missed. Run and task
/// events come from the database, so they start over on every connection.
///
/// Each run's `run:start` comes before its `stream:data` and its end (see
/// `StreamSubscription`).
pub async fn subscribe_to_stream(
    State((db, _storage, conf, stream_pubsub)): State<ApiStateData>,
    Extension(auth): Extension<AuthContext>,
    Extension(api_key): Extension<ApiKey>,
    blob_store: Option<Extension<Option<Arc<BlobStore>>>>,
    Path(stream_id): Path<Uuid>,
    Query(params): Query<StreamSubscribeParams>,
    headers: HeaderMap,
) -> Result<
    Sse<impl Stream<Item = Result<SseEvent, Infallible>>>,
    (StatusCode, Json<ApiErrorResponse>),
> {
    let blob_store = blob_store_from_ext(blob_store);
    let env_id = auth.env_id();

    // Verify the stream exists and belongs to this environment
    require_stream_in_env(&db, &stream_id, env_id).await?;

    let resource = format!("stream:{}", stream_id);
    super::require_permission(
        &auth,
        &resource,
        actions::READ,
        "Credential does not have read access to this stream",
    )?;

    // Optional: resolve project filter to project_id (require project read permission
    // so scoped stream-only credentials cannot probe project names/IDs).
    let project_filter: Option<Uuid> = if let Some(ref project_name_or_id) = params.project {
        let project = get_and_verify_project(&db, &api_key, project_name_or_id).await?;
        let project_resource = format!("project:{}", project.project_id);
        super::require_permission(
            &auth,
            &project_resource,
            actions::READ,
            "Credential does not have read access to this project",
        )?;
        Some(project.project_id)
    } else {
        None
    };
    let connection_guard =
        rate_limit::acquire_sse_connection(&db, &conf, &auth, "stream-subscribe")
            .await
            .map_err(|exceeded| {
                (
                    exceeded.status_code(),
                    Json(rate_limit::rate_limit_error_body(exceeded)),
                )
            })?;

    let feed = open_feed(
        stream_pubsub.as_deref(),
        env_id,
        stream_id,
        last_event_id(&headers),
    )
    .await;

    // Create the SSE stream with push from Redis Streams + poll fallback for run status
    let stream_scope = crate::auth::runtime_database_scope(&db, auth.env_id())
        .await
        .map_err(super::environment_unavailable)?;
    let stream_auth = auth.clone();
    let guard_permissions = vec![(format!("stream:{}", stream_id), "read".into())];
    let stream_db = db.clone();
    let subscription = StreamSubscription::new(db, blob_store, env_id, stream_id, project_filter);
    let stream = subscription_events(subscription, feed, connection_guard, None);

    // KeepAlive sends a comment every 15 seconds by default, preventing ALB idle timeout
    Ok(Sse::new(crate::auth::guard_stream(
        stream,
        stream_db,
        Some(stream_auth),
        stream_scope,
        guard_permissions,
    ))
    .keep_alive(KeepAlive::default()))
}

/// POST /v1/streams/{stream_id}/subscribe — Streamable HTTP variant
///
/// Same as the GET variant but triggered via POST. This allows clients that
/// prefer the Streamable HTTP pattern (request → SSE response on the same
/// connection) to subscribe without maintaining a separate persistent stream.
///
/// The response is identical: an SSE event stream with run lifecycle events.
pub async fn subscribe_to_stream_post(
    State(state): State<ApiStateData>,
    Extension(auth): Extension<AuthContext>,
    Extension(api_key): Extension<ApiKey>,
    blob_store: Option<Extension<Option<Arc<BlobStore>>>>,
    Path(stream_id): Path<Uuid>,
    Query(params): Query<StreamSubscribeParams>,
    headers: HeaderMap,
) -> Result<
    Sse<impl Stream<Item = Result<SseEvent, Infallible>>>,
    (StatusCode, Json<ApiErrorResponse>),
> {
    // Delegate to the same implementation as the GET handler
    subscribe_to_stream(
        State(state),
        Extension(auth),
        Extension(api_key),
        blob_store,
        Path(stream_id),
        Query(params),
        headers,
    )
    .await
}

// ============================================================================
// Shared subscription loop
// ============================================================================

/// The position a reconnecting client was at.
pub(super) fn last_event_id(headers: &HeaderMap) -> Option<&str> {
    let id = headers.get("last-event-id")?.to_str().ok()?.trim();
    Some(id).filter(|id| !id.is_empty())
}

/// What pub/sub pushes to one subscription. Without a subscriber the
/// subscription polls the database, which has no `stream:data`.
struct PushFeed {
    subscriber: Option<Box<dyn StreamSubscriber>>,
    /// The client asked for events that may be gone.
    gap: bool,
}

/// Subscribe to a stream, from where the client was if it says so.
async fn open_feed(
    pubsub: Option<&StreamPubSub>,
    env_id: Uuid,
    stream_id: Uuid,
    position: Option<&str>,
) -> PushFeed {
    let opened = match (pubsub, position) {
        (None, _) => None,
        (Some(pubsub), None) => Some(
            pubsub
                .subscribe_in_env(env_id, stream_id)
                .await
                .map(|subscriber| (subscriber, false)),
        ),
        (Some(pubsub), Some(position)) => Some(
            pubsub
                .subscribe_in_env_after(env_id, stream_id, position)
                .await
                .map(|resumed| (resumed.subscriber, !resumed.complete)),
        ),
    };
    match opened {
        Some(Ok((subscriber, gap))) => PushFeed {
            subscriber: Some(subscriber),
            gap,
        },
        unavailable => {
            if let Some(Err(error)) = unavailable {
                tracing::debug!("Stream {stream_id} falls back to polling: {error}");
            }
            PushFeed {
                subscriber: None,
                gap: position.is_some(),
            }
        }
    }
}

/// DB poll interval while pub/sub pushes `stream:data` and run events: the
/// poll is only a safety net then.
const PUSHED_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// DB poll interval without pub/sub.
const POLL_ONLY_INTERVAL: Duration = Duration::from_millis(100);
/// A subscription ends with `stream:complete` after this long.
const SUBSCRIPTION_TIMEOUT: Duration = Duration::from_secs(300);
/// Attempts to read a run whose pushed event arrived before its row is
/// visible (the worker flushes the row first, so this is rare).
const RUN_LOOKUP_ATTEMPTS: u32 = 5;
const RUN_LOOKUP_DELAY: Duration = Duration::from_millis(50);
/// While pub/sub delivers, the poll holds back the end of a run it sees for
/// this long. The worker publishes a run's end after its `stream:data`, so
/// the pushed end delivers it after them; the poll covers a lost push.
const POLLED_RUN_END_GRACE: Duration = Duration::from_secs(2);
/// How many of a stream's newest runs, and of its newest tasks, a subscription
/// looks at.
const POLL_LIMIT: i64 = 100;

/// How a run ended, as its SSE event names it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum RunEnd {
    Stop,
    Fail,
    Cancel,
}

impl RunEnd {
    /// The end a stored run status reports. A run waiting to be retried
    /// failed; its retry is a run of its own.
    fn from_status(status: &str) -> Self {
        match status {
            "failed" | "pending_retry" => RunEnd::Fail,
            "cancelled" => RunEnd::Cancel,
            _ => RunEnd::Stop,
        }
    }

    fn event_type(self) -> &'static str {
        match self {
            RunEnd::Stop => "run:stop",
            RunEnd::Fail => "run:fail",
            RunEnd::Cancel => "run:cancel",
        }
    }
}

/// How much `stream:data` a subscription holds for runs its project filter
/// cannot judge yet (see `StreamSubscription::held_data`).
const MAX_HELD_DATA_RUNS: usize = 64;
const MAX_HELD_DATA_PER_RUN: usize = 1024;
/// How long the held data of one run keeps event IDs from being sent. A run's
/// row comes within moments, or never.
const HELD_DATA_GRACE: Duration = Duration::from_secs(30);

/// `stream:data` of a run that has no row yet.
struct HeldData {
    since: Instant,
    events: Vec<SseEvent>,
}

/// What one SSE stream subscription has told its client.
///
/// Every run the subscription reports gets `run:start` before any of its
/// `stream:data` and before its end, and each of those at most once, however
/// pub/sub and the DB poll interleave: a pushed `stream:data` or end for a
/// run not yet announced announces it first, from the run's row. Only a run
/// whose `run:fail` said that it waits for its retry can end again, with
/// `run:cancel`.
struct StreamSubscription {
    db: Arc<DatabasePool>,
    blob_store: Option<Arc<BlobStore>>,
    env_id: Uuid,
    stream_id: Uuid,
    project_filter: Option<Uuid>,
    /// Runs announced with `run:start` (or skipped by the project filter).
    started: ahash::AHashSet<Uuid>,
    /// Runs excluded by `project_filter` (must also drop their `stream:data`).
    rejected: ahash::AHashSet<Uuid>,
    /// Runs whose end was sent (or skipped by the project filter).
    ended: ahash::AHashSet<Uuid>,
    /// Runs of `ended` that waited for their retry then, and so can still be
    /// cancelled.
    waiting: ahash::AHashSet<Uuid>,
    /// Runs of pushed `stream:data` that had no row to announce them.
    unknown: ahash::AHashSet<Uuid>,
    /// `stream:data` of runs the project filter cannot judge yet, because
    /// their row is not visible: sent once the run is announced, dropped if
    /// the filter rejects it. Bounded by `MAX_HELD_DATA_*`.
    held_data: ahash::AHashMap<Uuid, HeldData>,
    /// When the poll first saw each run's end, while pub/sub is delivering.
    polled_ends: ahash::AHashMap<Uuid, Instant>,
    task_versions: ahash::AHashMap<Uuid, TaskVersion>,
}

impl StreamSubscription {
    fn new(
        db: Arc<DatabasePool>,
        blob_store: Option<Arc<BlobStore>>,
        env_id: Uuid,
        stream_id: Uuid,
        project_filter: Option<Uuid>,
    ) -> Self {
        Self {
            db,
            blob_store,
            env_id,
            stream_id,
            project_filter,
            started: Default::default(),
            rejected: Default::default(),
            ended: Default::default(),
            waiting: Default::default(),
            unknown: Default::default(),
            held_data: Default::default(),
            polled_ends: Default::default(),
            task_versions: Default::default(),
        }
    }

    /// This stream's run `run_id` as it is sent, trying `attempts` times.
    async fn load_run(&self, run_id: Uuid, attempts: u32) -> Option<Run> {
        for attempt in 1..=attempts {
            if let Ok(mut run) = Run::get_run(&self.db, &run_id).await {
                if run.env_id != self.env_id || run.stream_id != self.stream_id {
                    return None;
                }
                self.restore_results(std::slice::from_mut(&mut run)).await;
                return Some(run);
            }
            if attempt < attempts {
                tokio::time::sleep(RUN_LOOKUP_DELAY).await;
            }
        }
        None
    }

    /// Read the spilled results of `runs` that are sent. Only once for each run
    /// read from the database, which can be sent twice: a restored value may
    /// hold what looks like another spilled one.
    async fn restore_results(&self, runs: &mut [Run]) {
        let results = runs
            .iter_mut()
            .filter(|run| self.passes_filter(run))
            .filter_map(|run| run.result.as_mut())
            .collect();
        rehydrate_payloads(&self.db, self.blob_store.as_ref(), self.env_id, results).await;
    }

    fn passes_filter(&self, run: &Run) -> bool {
        self.project_filter
            .is_none_or(|project_id| run.project_id == Some(project_id))
    }

    /// `retry` is the run's scheduled retry (see `scheduled_retry`).
    fn run_event(
        &self,
        event_type: &'static str,
        run: &Run,
        retry: Option<Option<Uuid>>,
    ) -> Option<SseEvent> {
        let mut run = run_to_response(run);
        if retry.is_some() {
            run.status = "pending_retry".to_string();
        }
        let event = match event_type {
            "run:start" => StreamEvent::RunStart { run },
            "run:fail" => StreamEvent::RunFail {
                run,
                retry_run_id: retry.flatten(),
            },
            "run:cancel" => StreamEvent::RunCancel { run },
            _ => StreamEvent::RunStop { run },
        };
        serde_json::to_string(&event)
            .ok()
            .map(|json| SseEvent::default().event(event_type).data(json))
    }

    async fn announce(
        &mut self,
        run: &Run,
        recent: &mut Option<Vec<RunHead>>,
        out: &mut Vec<SseEvent>,
    ) {
        if self.started.contains(&run.run_id) {
            return;
        }
        let retry = self.scheduled_retry(run, recent).await;
        self.announce_with(run, retry, out).await;
    }

    async fn announce_with(
        &mut self,
        run: &Run,
        retry: Option<Option<Uuid>>,
        out: &mut Vec<SseEvent>,
    ) {
        if !self.started.insert(run.run_id) {
            return;
        }
        if !self.passes_filter(run) {
            self.rejected.insert(run.run_id);
            self.held_data.remove(&run.run_id);
            return;
        }
        if let Some(event) = self.run_event("run:start", run, retry) {
            tracing::debug!("SSE: run:start for {}", run.run_id);
            out.push(event);
        }
        if let Some(held) = self.held_data.remove(&run.run_id) {
            out.extend(held.events);
        }
    }

    /// Keep `stream:data` of a run the project filter cannot judge yet. Past
    /// the bounds it is dropped, as all of it was before the run's row
    /// appeared.
    fn hold_data(&mut self, run_id: Uuid, event: SseEvent) {
        if !self.held_data.contains_key(&run_id) && self.held_data.len() >= MAX_HELD_DATA_RUNS {
            return;
        }
        let held = self.held_data.entry(run_id).or_insert_with(|| HeldData {
            since: Instant::now(),
            events: Vec::new(),
        });
        if held.events.len() < MAX_HELD_DATA_PER_RUN {
            held.events.push(event);
        }
    }

    /// Whether the client is owed data that it may still get, so that no event
    /// ID may say that it has everything.
    fn owes_data(&self) -> bool {
        self.held_data
            .values()
            .any(|held| held.since.elapsed() < HELD_DATA_GRACE)
    }

    async fn end(
        &mut self,
        run: &Run,
        end: RunEnd,
        recent: &mut Option<Vec<RunHead>>,
        out: &mut Vec<SseEvent>,
    ) {
        // A retried attempt is never a success, whatever reported its end, and
        // one that failed is cancelled if somebody had asked for that.
        let retry = self.scheduled_retry(run, recent).await;
        let end = match RunEnd::from_status(&run.status) {
            RunEnd::Cancel => RunEnd::Cancel,
            _ if retry.is_some() => RunEnd::Fail,
            _ => end,
        };
        self.announce_with(run, retry, out).await;
        self.polled_ends.remove(&run.run_id);
        let stopped_waiting = end == RunEnd::Cancel && self.waiting.remove(&run.run_id);
        let first = self.ended.insert(run.run_id);
        if !(first || stopped_waiting) || !self.passes_filter(run) {
            return;
        }
        if run.status_id == RunStatus::PendingRetry.as_id() {
            self.waiting.insert(run.run_id);
        }
        if let Some(event) = self.run_event(end.event_type(), run, retry) {
            tracing::debug!("SSE: {} for {}", end.event_type(), run.run_id);
            out.push(event);
        }
    }

    /// Whether `run` is a failed attempt whose retry was scheduled (`Some`),
    /// with the retry's run once it has started.
    ///
    /// The worker stores a retryable failure as `pending_retry` and raises
    /// `retry_attempt` by one. When the retry scheduler queues the retry it
    /// stores the attempt as `failed`, before the retry's run exists, so the
    /// raised `retry_attempt` is what tells it apart from a final failure,
    /// which keeps the attempt number it ran with: 0, or its origin's when it
    /// is itself a retry (retries share their origin's run type; runs of
    /// events another run sent need not). A task retries through new task
    /// rows instead, so a task's run only ever keeps the attempt it ran as.
    ///
    /// `recent` holds the stream's newest runs once something needed them.
    /// Share it only between rows read before the first call with it: a retry
    /// starts after its attempt is stored, so a later row's may be missing.
    async fn scheduled_retry(
        &self,
        run: &Run,
        recent: &mut Option<Vec<RunHead>>,
    ) -> Option<Option<Uuid>> {
        if run.status == "pending_retry" {
            return Some(None);
        }
        if run.status != "failed"
            || run.retry_attempt == 0
            || run.run_type_id == RunType::Task.as_id()
        {
            return None;
        }
        let recorded = run
            .info
            .as_ref()
            .and_then(|info| info.get("retry_run_id"))
            .and_then(|id| id.as_str())
            .and_then(|id| Uuid::parse_str(id).ok());
        if recorded.is_some() {
            return Some(recorded);
        }
        if recent.is_none() {
            *recent = Run::get_heads_by_stream(&self.db, &self.stream_id, &self.env_id, POLL_LIMIT)
                .await
                .ok();
        }
        let recent = recent.as_deref().unwrap_or_default();
        if let Some(retry) = recent.iter().find(|retry| {
            retry.origin_run_id == Some(run.run_id)
                && retry.run_type_id == run.run_type_id
                && retry.retry_attempt >= run.retry_attempt
        }) {
            return Some(Some(retry.run_id));
        }
        let ran_as = match run.origin_run_id {
            None => 0,
            Some(origin_id) => {
                let recent = recent.iter().find(|origin| origin.run_id == origin_id);
                let (run_type_id, attempt) = match recent {
                    Some(origin) => (origin.run_type_id, origin.retry_attempt),
                    None => match Run::get_run(&self.db, &origin_id).await {
                        Ok(origin) => (origin.run_type_id, origin.retry_attempt),
                        Err(_) => return None,
                    },
                };
                if run_type_id == run.run_type_id {
                    attempt
                } else {
                    0
                }
            }
        };
        (run.retry_attempt > ran_as).then_some(None)
    }

    /// Turn one pushed event into the SSE events it calls for.
    async fn pushed(&mut self, event: PubSubEvent, out: &mut Vec<SseEvent>) {
        let (run_id, end) = match event {
            PubSubEvent::RunStart {
                run_id, stream_id, ..
            } => {
                if stream_id == self.stream_id
                    && !self.started.contains(&run_id)
                    && let Some(run) = self.load_run(run_id, RUN_LOOKUP_ATTEMPTS).await
                {
                    self.announce(&run, &mut None, out).await;
                }
                return;
            }
            PubSubEvent::RunStop {
                run_id, stream_id, ..
            } if stream_id == self.stream_id => (run_id, RunEnd::Stop),
            PubSubEvent::RunFail {
                run_id, stream_id, ..
            } if stream_id == self.stream_id => (run_id, RunEnd::Fail),
            PubSubEvent::RunCancel {
                run_id, stream_id, ..
            } if stream_id == self.stream_id => (run_id, RunEnd::Cancel),
            PubSubEvent::StreamData {
                stream_data_id,
                run_id,
                env_id,
                stream_id,
                data_type,
                payload,
            } => {
                if stream_id != self.stream_id || env_id != Some(self.env_id) {
                    return;
                }
                // Announce the run first; a run with no row is looked up once.
                if !self.started.contains(&run_id)
                    && self.unknown.insert(run_id)
                    && let Some(run) = self.load_run(run_id, 1).await
                {
                    self.unknown.remove(&run_id);
                    self.announce(&run, &mut None, out).await;
                }
                // With a project filter, a run's data follows its `run:start`:
                // a rejected run's is dropped, and a run with no row yet has
                // its data held until the row says which project it is in.
                if self.project_filter.is_some() && self.rejected.contains(&run_id) {
                    return;
                }
                let hold = self.project_filter.is_some() && !self.started.contains(&run_id);
                let event = StreamEvent::StreamData {
                    stream_data_id,
                    run_id,
                    data_type,
                    payload,
                };
                if let Ok(json) = serde_json::to_string(&event) {
                    tracing::debug!(
                        "SSE push: stream:data {} for run {}",
                        stream_data_id,
                        run_id
                    );
                    let event = SseEvent::default().event("stream:data").data(json);
                    if hold {
                        self.hold_data(run_id, event);
                    } else {
                        out.push(event);
                    }
                }
                return;
            }
            _ => return,
        };
        let stopped_waiting = end == RunEnd::Cancel && self.waiting.contains(&run_id);
        if self.ended.contains(&run_id) && !stopped_waiting {
            return;
        }
        if let Some(run) = self.load_run(run_id, RUN_LOOKUP_ATTEMPTS).await {
            self.end(&run, end, &mut None, out).await;
        }
    }

    /// Whether the poll reports the end of a run that stopped at `stop_time`
    /// now. The first look at the end of a run starts its grace period. A run
    /// cancelled while it waited for its retry has no more data to wait for.
    fn end_is_due(
        &mut self,
        run_id: Uuid,
        status_id: i16,
        stop_time: Option<chrono::DateTime<chrono::Utc>>,
        pushing: bool,
    ) -> bool {
        if status_id == RunStatus::Cancelled.as_id() && self.waiting.contains(&run_id) {
            return true;
        }
        if stop_time.is_none() || self.ended.contains(&run_id) {
            return false;
        }
        if !pushing {
            return true;
        }
        let seen = *self.polled_ends.entry(run_id).or_insert_with(Instant::now);
        seen.elapsed() >= POLLED_RUN_END_GRACE
    }

    /// The runs the poll has something to report about, newest first. Most
    /// polls find none, so this reads the full rows, with their results, of
    /// only those.
    async fn due_runs(&mut self, pushing: bool) -> Result<Vec<Run>, RunError> {
        let (db, stream_id, env_id) = (Arc::clone(&self.db), self.stream_id, self.env_id);
        if self.started.is_empty() {
            // Every run is new, so checking which ones are due saves nothing.
            return Run::get_runs_by_stream(&db, &stream_id, &env_id, Some(POLL_LIMIT), Some(0))
                .await;
        }
        let mut heads = Run::get_heads_by_stream(&db, &stream_id, &env_id, POLL_LIMIT).await?;
        heads.retain(|head| {
            let due = self.end_is_due(head.run_id, head.status_id, head.stop_time, pushing);
            due || !self.started.contains(&head.run_id)
        });
        if heads.is_empty() {
            return Ok(Vec::new());
        }
        let run_ids: Vec<Uuid> = heads.iter().map(|head| head.run_id).collect();
        Run::get_runs_by_ids(&db, &run_ids).await
    }

    /// The tasks that changed since the last poll, newest first.
    async fn changed_tasks(&self) -> Result<Vec<Task>, TaskError> {
        let mut tasks =
            Task::get_versions_by_stream(&self.db, &self.stream_id, &self.env_id, POLL_LIMIT)
                .await?;
        tasks.retain(|task| self.task_versions.get(&task.task_id) != Some(&task.version));
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        let task_ids: Vec<Uuid> = tasks.iter().map(|task| task.task_id).collect();
        Task::get_by_ids(&self.db, &task_ids).await
    }

    /// The DB poll: announce and end the stream's runs, and send changed
    /// task snapshots. `pushing` says pub/sub is delivering.
    async fn poll(&mut self, pushing: bool, out: &mut Vec<SseEvent>) {
        match self.due_runs(pushing).await {
            Ok(mut runs) => {
                // For the whole page: one at a time takes several queries.
                self.restore_results(&mut runs).await;
                let mut recent = None;
                // Newest first from the query; report them in start order.
                for run in runs.iter().rev() {
                    self.announce(run, &mut recent, out).await;
                    if self.end_is_due(run.run_id, run.status_id, run.stop_time, pushing) {
                        let end = RunEnd::from_status(&run.status);
                        self.end(run, end, &mut recent, out).await;
                    }
                }
            }
            Err(e) => {
                tracing::error!("Error polling runs for stream {}: {}", self.stream_id, e);
            }
        }
        match self.changed_tasks().await {
            Ok(tasks) => {
                for task in tasks {
                    let version = TaskVersion::from(&task);
                    if self.task_versions.get(&task.task_id) == Some(&version) {
                        continue;
                    }
                    self.task_versions.insert(task.task_id, version);
                    if let Some(event) =
                        task_update_sse(&self.db, self.blob_store.as_ref(), &task).await
                    {
                        tracing::debug!(task_id = %task.task_id, "SSE poll: task:update");
                        out.push(event);
                    }
                }
            }
            Err(error) => {
                tracing::error!(stream_id = %self.stream_id, %error, "Error polling tasks for stream");
            }
        }
        // stream:data is not stored; it only arrives through pub/sub.
    }
}

fn poll_timer(pushing: bool) -> tokio::time::Interval {
    let mut timer = tokio::time::interval(if pushing {
        PUSHED_POLL_INTERVAL
    } else {
        POLL_ONLY_INTERVAL
    });
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    timer
}

async fn next_pushed(subscriber: &mut Option<Box<dyn StreamSubscriber>>) -> StreamNext {
    match subscriber {
        Some(subscriber) => subscriber.next().await,
        None => std::future::pending().await,
    }
}

/// The SSE events of one stream subscription: `first` (if any), then pushed
/// events and the DB poll until the subscription times out.
///
/// An event ID says that the client has everything pushed up to there. So the
/// first event carries where the subscription starts, and of the events one
/// push turns into only the last carries its position. While data is held
/// back, none does, up to `HELD_DATA_GRACE`.
///
/// The poll runs on its own interval. It used to be a fresh sleep raced
/// against each pushed event, so steady `stream:data` kept resetting it and
/// a run's `run:start` came from the poll only after the run had ended.
fn subscription_events(
    mut subscription: StreamSubscription,
    feed: PushFeed,
    connection_guard: rate_limit::SseConnectionGuard,
    first: Option<SseEvent>,
) -> impl Stream<Item = Result<SseEvent, Infallible>> {
    async_stream::stream! {
        let _connection_guard = connection_guard;
        let PushFeed { mut subscriber, gap } = feed;
        let start = subscriber.as_ref().and_then(|subscriber| subscriber.position());
        // Without data, an ID only tells the client where it is.
        match (first, start) {
            (Some(first), Some(start)) => yield Ok(first.id(start)),
            (None, Some(start)) => yield Ok(SseEvent::default().id(start)),
            (Some(first), None) => yield Ok(first),
            (None, None) => {}
        }
        if gap {
            let gap = StreamEvent::StreamGap { stream_id: subscription.stream_id };
            if let Ok(json) = serde_json::to_string(&gap) {
                yield Ok(SseEvent::default().event("stream:gap").data(json));
            }
        }
        let mut poll = poll_timer(subscriber.is_some());
        let deadline = Instant::now() + SUBSCRIPTION_TIMEOUT;

        loop {
            let mut out = Vec::new();
            let mut position = None;
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    let complete = StreamEvent::StreamComplete { stream_id: subscription.stream_id };
                    if let Ok(json) = serde_json::to_string(&complete) {
                        yield Ok(SseEvent::default().event("stream:complete").data(json));
                    }
                    break;
                }
                next = next_pushed(&mut subscriber) => match next {
                    StreamNext::Event(event) => {
                        subscription.pushed(event, &mut out).await;
                        if !subscription.owes_data() {
                            position = subscriber.as_ref().and_then(|s| s.position());
                        }
                    }
                    StreamNext::Idle => {}
                    StreamNext::Closed => {
                        // The Redis subscriber resubscribes on its own; this
                        // is a backend that cannot continue at all.
                        tracing::debug!("SSE pub/sub subscription closed, falling back to polling");
                        subscriber = None;
                        poll = poll_timer(false);
                    }
                },
                _ = poll.tick() => subscription.poll(subscriber.is_some(), &mut out).await,
            }
            let last = out.pop();
            for event in out {
                yield Ok(event);
            }
            if let Some(last) = last {
                yield Ok(match position {
                    Some(position) => last.id(position),
                    None => last,
                });
            }
        }
    }
}

/// Helper to convert a Run database record to RunResponse. Its spilled result
/// is read before, by `StreamSubscription::restore_results`.
fn run_to_response(run: &Run) -> RunResponse {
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
        result: run.result.clone(),
        project_id: run.project_id,
        project_name: run.project_name.clone(),
        retry_attempt: run.retry_attempt,
        next_retry_at: run.next_retry_at,
    }
}

// ============================================================================
// Subscribe with Event (Atomic SSE + Publish)
// ============================================================================

/// Request body for subscribe-with-event endpoint
#[derive(Debug, Deserialize, ToSchema)]
pub struct SubscribeWithEventRequest {
    /// Optional id for this event, which makes the request safe to send again,
    /// as on `POST /v1/events`. A second request with the same id, `event_type`,
    /// `event_data` and `stream_id` publishes nothing new: it subscribes to the
    /// first one's stream and reports the runs already there. `stream:data` sent
    /// while no one was connected is not repeated.
    #[serde(default)]
    pub event_id: Option<Uuid>,
    /// The event type to publish
    pub event_type: String,
    /// The event data payload
    pub event_data: serde_json::Value,
    /// Optional stream ID to add this event to an existing stream.
    /// If not provided, a new stream will be created.
    #[serde(default)]
    pub stream_id: Option<Uuid>,
}

/// Query parameters for subscribe-with-event endpoint
#[derive(Debug, Deserialize, ToSchema)]
pub struct SubscribeWithEventParams {
    /// Optional project filter - only include runs from this project
    pub project: Option<String>,
}

/// SSE event for confirming event publication
#[derive(Debug, Serialize, ToSchema)]
pub struct EventPublishedEvent {
    pub event_id: Uuid,
    pub stream_id: Uuid,
    pub event_type: String,
}

/// Subscribe to a stream and publish an event atomically
///
/// This endpoint establishes the SSE subscription BEFORE publishing the event,
/// guaranteeing that no events are missed. This eliminates race conditions
/// present in the separate publish-then-subscribe pattern.
///
/// The endpoint:
/// 1. Creates/validates the stream (ensuring it belongs to this API key)
/// 2. Establishes the pub/sub subscription
/// 3. Publishes the event
/// 4. Streams all events (run:start, stream:data, run:stop, etc.)
///
/// The connection stays open until timeout (5 minutes) or client disconnect,
/// allowing multiple events and runs on the same stream.
///
/// Events emitted:
/// - `event:published` - Confirms the event was published (first event)
/// - `run:start` - A new run has started
/// - `stream:data` - Real-time streaming data from the run
/// - `run:stop` - A run completed successfully
/// - `run:fail` - A run failed
/// - `run:cancel` - A run was cancelled
/// - `task:update` - A durable task snapshot changed
/// - `stream:complete` - The stream subscription timed out
///
/// Each run's `run:start` comes before its `stream:data` and its end (see
/// `StreamSubscription`).
#[allow(clippy::too_many_arguments)]
pub async fn subscribe_with_event(
    State((db, _storage, conf, stream_pubsub)): State<ApiStateData>,
    Extension(auth): Extension<AuthContext>,
    Extension(api_key): Extension<ApiKey>,
    blob_store: Option<Extension<Option<Arc<BlobStore>>>>,
    OptionalAccessId(access_id): OptionalAccessId,
    Query(params): Query<SubscribeWithEventParams>,
    headers: HeaderMap,
    Json(req): Json<SubscribeWithEventRequest>,
) -> Result<
    Sse<impl Stream<Item = Result<SseEvent, Infallible>>>,
    (StatusCode, Json<ApiErrorResponse>),
> {
    let blob_store = blob_store_from_ext(blob_store);
    let env_id = auth.env_id();
    super::events::require_external_event_type(&req.event_type)?;
    super::events::reject_reserved_external_event_fields(&req.event_type, &req.event_data)?;

    let event_resource = format!("event:{}", req.event_type);
    super::require_permission(
        &auth,
        &event_resource,
        actions::CREATE,
        "Credential does not have create permission for events",
    )?;

    // Step 1: Determine stream_id - the one a resent event is already on, the
    // one provided, or a new one
    let names_stream = req.stream_id.is_some();
    let mut publish = PublishEventRequest {
        event_id: req.event_id,
        event_type: req.event_type,
        event_data: req.event_data,
        stream_id: req.stream_id,
    };
    let stream_id = super::events::stream_for_publish(&db, &auth, &publish).await?;
    publish.stream_id = Some(stream_id);

    // Step 2: If stream_id was provided, verify it belongs to this principal's environment
    let mut position = last_event_id(&headers);
    if names_stream || position.is_some() {
        match lookup_stream_for_env(&db, &stream_id, env_id).await? {
            StreamLookup::Found => {}
            StreamLookup::Missing => {
                // If the stream doesn't exist yet, that's OK - we'll create it below.
                // The client can't have missed anything on it.
                position = None;
            }
            StreamLookup::WrongEnv => return Err(stream_not_found()),
        }
    }

    let stream_resource = format!("stream:{}", stream_id);
    super::require_permission(
        &auth,
        &stream_resource,
        actions::READ,
        "Credential does not have read access to this stream",
    )?;
    let connection_guard =
        rate_limit::acquire_sse_connection(&db, &conf, &auth, "stream-subscribe-with-event")
            .await
            .map_err(|exceeded| {
                (
                    exceeded.status_code(),
                    Json(rate_limit::rate_limit_error_body(exceeded)),
                )
            })?;

    // Resolve the project filter before publishing, for the same reason as the
    // scope below: a bad `?project=` must fail with nothing published.
    let project_filter: Option<Uuid> = if let Some(ref project_name_or_id) = params.project {
        let project = get_and_verify_project(&db, &api_key, project_name_or_id).await?;
        let project_resource = format!("project:{}", project.project_id);
        super::require_permission(
            &auth,
            &project_resource,
            actions::READ,
            "Credential does not have read access to this project",
        )?;
        Some(project.project_id)
    } else {
        None
    };

    // Resolve the stream's scope before publishing: failing after the event
    // is accepted would make the caller retry and publish it twice.
    let stream_scope = crate::auth::runtime_database_scope(&db, auth.env_id())
        .await
        .map_err(super::environment_unavailable)?;
    // Step 3: Create the stream record in the database BEFORE subscribing
    // This ensures the stream exists for the subscription and avoids race conditions
    let create_error = |e: StreamError| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiErrorResponse::internal_error(&format!(
                "Failed to create stream: {}",
                e
            ))),
        )
    };
    DbStream::create_or_get_stream(&db, stream_id, env_id)
        .await
        .map_err(create_error)?;
    // PostgreSQL RLS hides another environment's stream from the lookup above.
    if names_stream
        && !DbStream::belongs_to_env(&db, stream_id, env_id)
            .await
            .map_err(create_error)?
    {
        return Err(stream_not_found());
    }

    // Step 4: Subscribe to pub/sub BEFORE publishing the event
    // This is the key to eliminating race conditions
    let feed = open_feed(stream_pubsub.as_deref(), env_id, stream_id, position).await;

    // Step 5: NOW publish the event - subscriber is ready to receive all events
    let published = publish_event_internal(
        &db,
        &conf,
        &auth,
        api_key.created_by_user_id,
        &publish,
        access_id,
    )
    .await?;

    tracing::info!(
        "subscribe_with_event: event {} ({}) published to stream {}",
        published.event_id,
        published.event_type,
        stream_id
    );

    // Step 6: Create the SSE stream, opening with the publish confirmation
    let published_event = serde_json::to_string(&serde_json::json!({
        "type": "event:published",
        "event_id": published.event_id,
        "stream_id": stream_id,
        "event_type": published.event_type,
    }))
    .ok()
    .map(|json| SseEvent::default().event("event:published").data(json));
    let stream_auth = auth.clone();
    let guard_permissions = vec![(format!("stream:{}", stream_id), "read".into())];
    let stream_db = db.clone();
    let subscription = StreamSubscription::new(db, blob_store, env_id, stream_id, project_filter);
    let stream = subscription_events(subscription, feed, connection_guard, published_event);

    // KeepAlive sends a comment every 15 seconds by default, preventing ALB idle timeout
    Ok(Sse::new(crate::auth::guard_stream(
        stream,
        stream_db,
        Some(stream_auth),
        stream_scope,
        guard_permissions,
    ))
    .keep_alive(KeepAlive::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_event(run: &Run, run_id: Uuid) -> PubSubEvent {
        PubSubEvent::StreamData {
            stream_data_id: Uuid::now_v7(),
            run_id,
            env_id: Some(run.env_id),
            stream_id: run.stream_id,
            data_type: "text".to_string(),
            payload: serde_json::json!("chunk"),
        }
    }

    /// A project-filtered subscription cannot tell which project a run with
    /// no row yet belongs to. Its early `stream:data` is held, then sent
    /// after `run:start` or dropped once the row says.
    #[tokio::test]
    async fn filtered_subscription_holds_data_until_the_run_is_judged() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let db = Arc::new(db);
        let row = Run::get_run(&db, &data.run_id).await.unwrap();
        let mut subscription = StreamSubscription::new(
            Arc::clone(&db),
            None,
            row.env_id,
            row.stream_id,
            Some(data.project_id),
        );

        // Two runs whose rows are not visible yet: nothing is sent or lost.
        let (wanted, other) = (Uuid::now_v7(), Uuid::now_v7());
        let mut out = Vec::new();
        for run_id in [wanted, wanted, other] {
            subscription
                .pushed(data_event(&row, run_id), &mut out)
                .await;
        }
        assert!(out.is_empty());

        // Meanwhile no event ID may say that the client has everything, but
        // not for longer than a row takes to appear.
        assert!(subscription.owes_data());
        for held in subscription.held_data.values_mut() {
            held.since = held.since.checked_sub(HELD_DATA_GRACE).unwrap();
        }
        assert!(!subscription.owes_data());

        // The filter's project: `run:start`, then the held data in order.
        let mut late = Run::get_run(&db, &data.run_id).await.unwrap();
        late.run_id = wanted;
        late.project_id = Some(data.project_id);
        subscription.announce_with(&late, None, &mut out).await;
        assert_eq!(out.len(), 3);
        subscription
            .pushed(data_event(&row, wanted), &mut out)
            .await;
        assert_eq!(out.len(), 4);

        // Another project's run: its held data is dropped, as is later data.
        let mut rejected = Run::get_run(&db, &data.run_id).await.unwrap();
        rejected.run_id = other;
        rejected.project_id = Some(Uuid::now_v7());
        subscription.announce_with(&rejected, None, &mut out).await;
        subscription.pushed(data_event(&row, other), &mut out).await;
        assert_eq!(out.len(), 4);
        assert!(subscription.held_data.is_empty());
    }

    #[tokio::test]
    async fn held_data_is_bounded() {
        let db = Arc::new(hot::db::test_db().await);
        let mut subscription = StreamSubscription::new(
            db,
            None,
            Uuid::now_v7(),
            Uuid::now_v7(),
            Some(Uuid::now_v7()),
        );
        let run_id = Uuid::now_v7();
        for _ in 0..MAX_HELD_DATA_PER_RUN + 10 {
            subscription.hold_data(run_id, SseEvent::default());
        }
        assert_eq!(
            subscription.held_data[&run_id].events.len(),
            MAX_HELD_DATA_PER_RUN
        );
        for _ in 0..MAX_HELD_DATA_RUNS + 10 {
            subscription.hold_data(Uuid::now_v7(), SseEvent::default());
        }
        assert_eq!(subscription.held_data.len(), MAX_HELD_DATA_RUNS);
    }

    #[tokio::test]
    async fn stream_lookup_tells_a_missing_stream_from_another_environments() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let lookup = async |stream_id, env_id| {
            lookup_stream_for_env(&db, &stream_id, env_id)
                .await
                .unwrap()
        };
        let other = Uuid::now_v7();
        assert!(matches!(
            lookup(data.stream_id, data.env_id).await,
            StreamLookup::Found
        ));
        assert!(matches!(
            lookup(data.stream_id, other).await,
            StreamLookup::WrongEnv
        ));
        assert!(matches!(
            lookup(other, data.env_id).await,
            StreamLookup::Missing
        ));
    }

    /// A stream whose runs and tasks the polls below read.
    struct PolledStream {
        db: Arc<DatabasePool>,
        data: hot::db::TestData,
        start: chrono::DateTime<chrono::Utc>,
        runs: Vec<Uuid>,
        tasks: Vec<Uuid>,
    }

    impl PolledStream {
        async fn new() -> Self {
            let db = hot::db::test_db().await;
            let data = hot::db::insert_test_data(&db).await.unwrap();
            Self {
                db: Arc::new(db),
                runs: vec![data.run_id],
                data,
                start: chrono::Utc::now(),
                tasks: Vec::new(),
            }
        }

        fn sqlite(&self) -> &sqlx::SqlitePool {
            let DatabasePool::Sqlite(pool) = self.db.as_ref() else {
                unreachable!()
            };
            pool
        }

        fn subscription(&self, project_filter: Option<Uuid>) -> StreamSubscription {
            let data = &self.data;
            StreamSubscription::new(
                Arc::clone(&self.db),
                None,
                data.env_id,
                data.stream_id,
                project_filter,
            )
        }

        async fn start_run(&mut self, run_type: RunType, origin: Option<Uuid>, attempt: i16) {
            let run_id = Uuid::now_v7();
            Run::insert_run(
                &self.db,
                &run_id,
                &self.data.env_id,
                &self.data.stream_id,
                Some(&self.data.build_id),
                run_type.as_id(),
                origin.as_ref(),
                &self.data.user_id,
                Some(self.start + chrono::Duration::seconds(self.runs.len() as i64)),
                None,
            )
            .await
            .unwrap();
            self.runs.push(run_id);
            self.write_run(run_id, 1, attempt, false).await;
        }

        async fn write_run(&self, run_id: Uuid, status_id: i16, attempt: i16, stopped: bool) {
            sqlx::query(
                "UPDATE run SET status_id = ?, retry_attempt = ?, stop_time = ?, result = ? \
                 WHERE run_id = ?",
            )
            .bind(status_id)
            .bind(attempt)
            .bind(stopped.then(chrono::Utc::now))
            .bind(stopped.then(|| serde_json::json!({"reply": "héllo 💥\n", "run": run_id})))
            .bind(run_id)
            .execute(self.sqlite())
            .await
            .unwrap();
        }

        async fn start_task(&mut self) {
            let task_id = Uuid::now_v7();
            Task::insert(
                &self.db,
                &task_id,
                &self.data.env_id,
                &self.data.stream_id,
                &self.data.build_id,
                None,
                "::app/work",
                Some(&serde_json::json!({"n": self.tasks.len()})),
                None,
                "code",
                60_000,
                None,
            )
            .await
            .unwrap();
            self.tasks.push(task_id);
        }
    }

    /// The poll as it was: every row of the stream's newest runs and tasks
    /// read in full, and the runs read again for each failed attempt.
    async fn poll_every_row(
        subscription: &mut StreamSubscription,
        pushing: bool,
        out: &mut Vec<SseEvent>,
    ) {
        async fn scheduled_retry(s: &StreamSubscription, run: &Run) -> Option<Option<Uuid>> {
            if run.status == "pending_retry" {
                return Some(None);
            }
            if run.status != "failed"
                || run.retry_attempt == 0
                || run.run_type_id == RunType::Task.as_id()
            {
                return None;
            }
            let runs = Run::get_runs_by_stream(&s.db, &s.stream_id, &s.env_id, Some(100), Some(0))
                .await
                .unwrap();
            if let Some(retry) = runs.iter().find(|retry| {
                retry.origin_run_id == Some(run.run_id)
                    && retry.run_type_id == run.run_type_id
                    && retry.retry_attempt >= run.retry_attempt
            }) {
                return Some(Some(retry.run_id));
            }
            let ran_as = match run.origin_run_id {
                None => 0,
                Some(origin_id) => match Run::get_run(&s.db, &origin_id).await {
                    Ok(origin) if origin.run_type_id == run.run_type_id => origin.retry_attempt,
                    Ok(_) => 0,
                    Err(_) => return None,
                },
            };
            (run.retry_attempt > ran_as).then_some(None)
        }

        let s = subscription;
        let mut runs = Run::get_runs_by_stream(&s.db, &s.stream_id, &s.env_id, Some(100), Some(0))
            .await
            .unwrap();
        for run in &mut runs {
            s.restore_results(std::slice::from_mut(run)).await;
        }
        for run in runs.iter().rev() {
            if !s.started.contains(&run.run_id) {
                let retry = scheduled_retry(s, run).await;
                s.announce_with(run, retry, out).await;
            }
            let stopped_waiting = run.status == "cancelled" && s.waiting.remove(&run.run_id);
            if !stopped_waiting && (run.stop_time.is_none() || s.ended.contains(&run.run_id)) {
                continue;
            }
            if pushing && !stopped_waiting {
                let seen = *s.polled_ends.entry(run.run_id).or_insert_with(Instant::now);
                if seen.elapsed() < POLLED_RUN_END_GRACE {
                    continue;
                }
            }
            let retry = scheduled_retry(s, run).await;
            let end = match retry {
                Some(_) => RunEnd::Fail,
                None => RunEnd::from_status(&run.status),
            };
            s.polled_ends.remove(&run.run_id);
            if (s.ended.insert(run.run_id) || stopped_waiting)
                && s.passes_filter(run)
                && let Some(event) = s.run_event(end.event_type(), run, retry)
            {
                out.push(event);
                if run.status == "pending_retry" {
                    s.waiting.insert(run.run_id);
                }
            }
        }
        let tasks = Task::get_by_stream(&s.db, &s.stream_id, &s.env_id, Some(100))
            .await
            .unwrap();
        for task in tasks {
            let version = TaskVersion::from(&task);
            if s.task_versions.insert(task.task_id, version.clone()) != Some(version) {
                out.extend(task_update_sse(&s.db, None, &task).await);
            }
        }
    }

    /// Runs and tasks of every kind start, change and end, and each poll says
    /// what reading every row in full would have it say, byte for byte.
    #[tokio::test]
    async fn a_poll_reports_what_reading_every_row_would() {
        for seed in 0..6u64 {
            let mut stream = PolledStream::new().await;
            let mut random = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            let mut pick = |n: usize| {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                (random % n as u64) as usize
            };
            let pushing = seed % 2 == 1;
            let filter = match seed / 2 {
                0 => None,
                1 => Some(stream.data.project_id),
                _ => Some(Uuid::now_v7()),
            };
            let mut light = stream.subscription(filter);
            let mut full = stream.subscription(filter);
            let mut events = 0;
            for round in 0..14 {
                // The first round finds nothing new, and the sixth more runs
                // than a poll looks at.
                let changes = match round {
                    0 => 0,
                    5 => 260,
                    _ => pick(9),
                };
                for _ in 0..changes {
                    let run_id = stream.runs[pick(stream.runs.len())];
                    match pick(9) {
                        0..=2 => stream.start_run(RunType::Event, None, 0).await,
                        3 => stream.start_run(RunType::Event, Some(run_id), 1).await,
                        4 => stream.start_run(RunType::Task, Some(run_id), 1).await,
                        5 => stream.start_task().await,
                        6 if !stream.tasks.is_empty() => {
                            let task_id = stream.tasks[pick(stream.tasks.len())];
                            if pick(2) == 0 {
                                Task::mark_running(&stream.db, &task_id).await.unwrap();
                            } else {
                                let status = hot::db::task::TaskStatus::Completed;
                                let result = serde_json::json!({"answer": 42});
                                Task::complete(
                                    &stream.db,
                                    &task_id,
                                    &status,
                                    Some(&result),
                                    None,
                                    None,
                                )
                                .await
                                .unwrap();
                            }
                        }
                        // Succeeded, failed, cancelled or waiting for a retry,
                        // or running again after a redelivery.
                        _ => {
                            let status_id = 1 + pick(5) as i16;
                            let attempt = pick(3) as i16;
                            stream
                                .write_run(run_id, status_id, attempt, status_id != 1)
                                .await;
                        }
                    }
                }
                // Twice: when an end is first seen, and after its grace period.
                for _ in 0..2 {
                    let (mut got, mut want) = (Vec::new(), Vec::new());
                    light.poll(pushing, &mut got).await;
                    poll_every_row(&mut full, pushing, &mut want).await;
                    assert_eq!(
                        format!("{got:#?}"),
                        format!("{want:#?}"),
                        "seed {seed}, round {round}"
                    );
                    events += got.len();
                    for subscription in [&mut light, &mut full] {
                        for seen in subscription.polled_ends.values_mut() {
                            *seen = seen.checked_sub(POLLED_RUN_END_GRACE).unwrap();
                        }
                    }
                }
            }
            // The last filter names another project, so only tasks remain.
            let least = if seed < 4 { 100 } else { 5 };
            assert!(events > least, "{events} events");
        }
    }

    /// A poll reads the full rows, with their results, of only the runs and
    /// tasks it reports. Reading any other row here fails.
    #[tokio::test]
    async fn a_poll_reads_no_row_it_has_nothing_to_say_about() {
        let mut stream = PolledStream::new().await;
        for _ in 0..3 {
            stream.start_run(RunType::Event, None, 0).await;
            stream.start_task().await;
        }
        stream.write_run(stream.runs[1], 2, 0, true).await;
        // This one waits for its retry.
        stream.write_run(stream.runs[3], 5, 1, true).await;
        let mut subscription = stream.subscription(None);
        let mut out = Vec::new();
        subscription.poll(false, &mut out).await;
        assert_eq!(out.len(), 4 + 2 + 3);

        for unreadable in [
            "UPDATE run SET result = 'not JSON'",
            "UPDATE task SET args = 'not JSON'",
        ] {
            sqlx::query(unreadable)
                .execute(stream.sqlite())
                .await
                .unwrap();
        }
        let db = &stream.db;
        let (stream_id, env_id) = (stream.data.stream_id, stream.data.env_id);
        assert!(
            Run::get_runs_by_stream(db, &stream_id, &env_id, Some(100), None)
                .await
                .is_err()
        );
        assert!(
            Task::get_by_stream(db, &stream_id, &env_id, Some(100))
                .await
                .is_err()
        );
        out.clear();
        subscription.poll(false, &mut out).await;
        assert!(out.is_empty());

        stream.start_run(RunType::Event, None, 0).await;
        stream.write_run(stream.runs[2], 3, 0, true).await;
        stream.start_task().await;
        subscription.poll(false, &mut out).await;
        let sent = format!("{out:?}");
        assert_eq!(out.len(), 3, "{sent}");
        for id in [stream.runs[4], stream.runs[2], stream.tasks[3]] {
            assert!(sent.contains(&id.to_string()), "{sent}");
        }
    }

    fn blob_store(stream: &PolledStream, dir: &std::path::Path) -> Arc<BlobStore> {
        let storage = hot::file_storage::LocalFileStorage::new(dir.to_path_buf());
        let config = hot::blob::BlobConfig {
            mode: hot::blob::BlobMode::Service,
            spill_threshold_bytes: 1024,
            ..Default::default()
        };
        Arc::new(BlobStore::new(
            Arc::clone(&stream.db),
            Arc::new(storage),
            config,
        ))
    }

    fn blob_scope(stream: &PolledStream) -> hot::blob::BlobScope {
        hot::blob::BlobScope {
            org_id: stream.data.org_id,
            env_id: Some(stream.data.env_id),
            run_id: None,
        }
    }

    /// Spilled results are read together, and each run is sent its own.
    #[tokio::test]
    async fn a_poll_restores_every_spilled_result() {
        let mut stream = PolledStream::new().await;
        let dir = tempfile::tempdir().unwrap();
        let store = blob_store(&stream, dir.path());
        let scope = blob_scope(&stream);
        let texts = ["a", "b", "c", "d"].map(|text| text.repeat(2000));
        for text in &texts {
            stream.start_run(RunType::Event, None, 0).await;
            let run_id = *stream.runs.last().unwrap();
            stream.write_run(run_id, 2, 0, true).await;
            let spilled = store
                .spill_large_val(
                    hot::val!({"text": (text.clone())}),
                    scope,
                    hot::blob::SpillSource::RunResult,
                    Some(text),
                )
                .await
                .unwrap();
            let spilled = serde_json::to_value(&spilled).unwrap();
            assert!(hot::blob::json_contains_blob_ref(&spilled));
            sqlx::query("UPDATE run SET result = ? WHERE run_id = ?")
                .bind(spilled)
                .bind(run_id)
                .execute(stream.sqlite())
                .await
                .unwrap();
        }
        // One result can't be read. It is sent as it is stored.
        sqlx::query("UPDATE blob_ref SET active = 0 WHERE source_id = ?")
            .bind(&texts[2])
            .execute(stream.sqlite())
            .await
            .unwrap();

        let (mut light, mut full) = (stream.subscription(None), stream.subscription(None));
        light.blob_store = Some(Arc::clone(&store));
        full.blob_store = Some(store);
        let (mut got, mut want) = (Vec::new(), Vec::new());
        light.poll(false, &mut got).await;
        poll_every_row(&mut full, false, &mut want).await;
        let got = format!("{got:#?}");
        assert_eq!(got, format!("{want:#?}"));
        for (i, text) in texts.iter().enumerate() {
            assert_eq!(got.contains(text), i != 2, "result {i}");
        }
    }

    /// A program can return a value that looks like a reference to a blob.
    /// Restoring its spilled result once gives that value back, and restoring it
    /// again would replace the reference.
    #[tokio::test]
    async fn a_spilled_result_is_restored_once() {
        let mut stream = PolledStream::new().await;
        let dir = tempfile::tempdir().unwrap();
        let store = blob_store(&stream, dir.path());
        let scope = blob_scope(&stream);
        let source = hot::blob::SpillSource::RunResult;
        // The reference itself holds a preview of the value's start.
        let value = format!("\"{}another value\"", "x".repeat(4096));
        let other = store
            .spill_whole_json(&value, scope, source, None)
            .await
            .unwrap();
        let id = hot::blob::BlobRefVal::from_val(&other).unwrap().unwrap().id;
        let id = id.to_string();
        let returned = serde_json::json!({"copy": serde_json::to_value(&other).unwrap()});
        assert!(hot::blob::json_contains_blob_ref(&returned));

        stream.start_run(RunType::Event, None, 0).await;
        let run_id = stream.runs[1];
        stream.write_run(run_id, 2, 0, true).await;
        let spilled = store
            .spill_whole_json(&returned.to_string(), scope, source, None)
            .await
            .unwrap();
        sqlx::query("UPDATE run SET result = ? WHERE run_id = ?")
            .bind(serde_json::to_value(&spilled).unwrap())
            .bind(run_id)
            .execute(stream.sqlite())
            .await
            .unwrap();
        let run = Run::get_run(&stream.db, &run_id).await.unwrap();

        let ended = PubSubEvent::RunStop {
            run_id,
            env_id: run.env_id,
            stream_id: run.stream_id,
            event_id: None,
            result: None,
        };
        for pushed in [false, true] {
            let mut subscription = stream.subscription(None);
            subscription.blob_store = Some(Arc::clone(&store));
            // The stream's first run has nothing to restore.
            subscription.started.insert(stream.runs[0]);
            subscription.ended.insert(stream.runs[0]);
            let mut out = Vec::new();
            if pushed {
                subscription.pushed(ended.clone(), &mut out).await;
            } else {
                subscription.poll(false, &mut out).await;
            }
            let sent = format!("{out:?}");
            assert_eq!(out.len(), 2, "{sent}");
            assert_eq!(sent.matches(&id).count(), 2, "{sent}");
            assert!(!sent.contains("another value"), "{sent}");
        }
    }

    /// A run that failed after somebody asked to cancel it is stored as
    /// cancelled, and its end says so, though its worker reports a failure.
    #[tokio::test]
    async fn a_cancelled_run_ends_as_cancelled_whatever_its_worker_reports() {
        let mut stream = PolledStream::new().await;
        for (status, event) in [(4, "run:cancel"), (3, "run:fail"), (5, "run:fail")] {
            stream.start_run(RunType::Event, None, 0).await;
            let run_id = *stream.runs.last().unwrap();
            stream.write_run(run_id, status, 0, true).await;
            let mut out = Vec::new();
            let failure = PubSubEvent::RunFail {
                run_id,
                env_id: stream.data.env_id,
                stream_id: stream.data.stream_id,
                event_id: None,
                error: None,
            };
            stream.subscription(None).pushed(failure, &mut out).await;
            let sent = format!("{out:?}");
            assert_eq!(out.len(), 2, "{sent}");
            assert!(sent.contains(&format!("event: {event}")), "{sent}");
        }
    }

    /// A failed run that waits for its retry can still be cancelled, by
    /// somebody whose API tells subscribers or by the scheduler, which only
    /// stores it. Either way the client hears of it, once.
    #[tokio::test]
    async fn a_run_cancelled_while_it_waits_for_its_retry_ends_again() {
        let mut stream = PolledStream::new().await;
        let (env_id, stream_id) = (stream.data.env_id, stream.data.stream_id);
        for pushing in [false, true] {
            for published in [false, true] {
                stream.start_run(RunType::Event, None, 0).await;
                let cancelled = *stream.runs.last().unwrap();
                stream.start_run(RunType::Event, None, 0).await;
                let retried = *stream.runs.last().unwrap();
                let mut subscription = stream.subscription(None);
                let mut out = Vec::new();
                subscription.poll(pushing, &mut out).await;
                for run_id in [cancelled, retried] {
                    stream.write_run(run_id, 5, 1, true).await;
                    out.clear();
                    let failure = PubSubEvent::RunFail {
                        run_id,
                        env_id,
                        stream_id,
                        event_id: None,
                        error: None,
                    };
                    subscription.pushed(failure, &mut out).await;
                    let sent = format!("{out:?}");
                    assert_eq!(out.len(), 1, "{sent}");
                    assert!(sent.contains("event: run:fail"), "{sent}");
                }
                out.clear();
                subscription.poll(pushing, &mut out).await;
                assert!(out.is_empty(), "{out:?}");

                assert!(
                    Run::cancel_pending_retry(&stream.db, &cancelled, "no longer needed")
                        .await
                        .unwrap()
                );
                Run::mark_retry_queued(&stream.db, &retried, &Uuid::now_v7(), None)
                    .await
                    .unwrap();
                let cancel = PubSubEvent::RunCancel {
                    run_id: cancelled,
                    env_id,
                    stream_id,
                    event_id: None,
                    reason: None,
                };
                if published {
                    subscription.pushed(cancel.clone(), &mut out).await;
                } else {
                    subscription.poll(pushing, &mut out).await;
                }
                let sent = format!("{out:?}");
                assert_eq!(out.len(), 1, "{sent}");
                assert!(sent.contains("event: run:cancel"), "{sent}");
                assert!(sent.contains(&cancelled.to_string()), "{sent}");
                assert!(sent.contains("no longer needed"), "{sent}");

                subscription.pushed(cancel, &mut out).await;
                subscription.poll(pushing, &mut out).await;
                assert_eq!(out.len(), 1, "{out:?}");
            }
        }
    }

    /// Finding the retries of a poll's failed attempts takes one read of the
    /// stream's runs, not one for each attempt.
    #[tokio::test]
    async fn the_failed_attempts_of_one_poll_share_a_read() {
        let mut stream = PolledStream::new().await;
        for _ in 0..2 {
            stream.start_run(RunType::Event, None, 0).await;
        }
        let failed = [stream.runs[1], stream.runs[2]];
        for run_id in failed {
            stream.write_run(run_id, 3, 1, true).await;
        }
        stream.start_run(RunType::Event, Some(failed[0]), 1).await;
        let rows = Run::get_runs_by_ids(&stream.db, &failed).await.unwrap();
        let subscription = stream.subscription(None);
        let mut recent = None;
        let retry = subscription.scheduled_retry(&rows[0], &mut recent).await;
        assert_eq!(retry, Some(Some(stream.runs[3])));
        assert_eq!(recent.as_ref().map(Vec::len), Some(4));

        // Another read would find this retry.
        stream.start_run(RunType::Event, Some(failed[1]), 1).await;
        let retry = subscription.scheduled_retry(&rows[1], &mut recent).await;
        assert_eq!(retry, Some(None));
        let retry = subscription.scheduled_retry(&rows[1], &mut None).await;
        assert_eq!(retry, Some(Some(stream.runs[4])));
    }
}
