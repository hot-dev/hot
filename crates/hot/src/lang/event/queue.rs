use super::{Event, EventPublisher, ExecutionContext};
use crate::data::msg::Message;
use crate::data::serialization::Serialization;
use crate::db::{Build, DatabasePool};
use crate::queue::{ProcessingQueue, Queue, QueueType};
use crate::val::Val;
use ahash::{AHashMap, AHashSet};
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use std::sync::Arc;
use uuid::Uuid;

/// Message format for deployment events
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploymentMessage {
    pub id: Uuid,
    pub head: AHashMap<String, String>,
    pub body: DeploymentMessageBody,
}

/// Deployment message body containing build information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploymentMessageBody {
    pub build_id: Uuid,
}

impl From<DeploymentMessage> for Message {
    fn from(deployment_msg: DeploymentMessage) -> Self {
        // Convert head HashMap to Val
        let head_val = Val::from(
            deployment_msg
                .head
                .into_iter()
                .map(|(k, v)| (Val::from(k), Val::from(v)))
                .collect::<Vec<_>>(),
        );

        // Create head with type discriminator and head
        let head = crate::val!({
            "__type": "DeploymentMessage",
            "head": head_val
        });

        // Convert deployment message body to Val
        let body = crate::val!({
            "build_id": deployment_msg.body.build_id.to_string()
        });

        Message {
            id: deployment_msg.id,
            head,
            body,
        }
    }
}

impl TryFrom<Message> for DeploymentMessage {
    type Error = String;

    fn try_from(msg: Message) -> Result<Self, Self::Error> {
        // Debug: log the actual message structure
        tracing::debug!(
            "Attempting to parse DeploymentMessage from: head={}, body={}",
            msg.head.pretty_print(),
            msg.body.pretty_print()
        );

        // Check type discriminator
        let msg_type = msg.head.get_str("__type");
        if msg_type != "DeploymentMessage" {
            return Err(format!(
                "Expected DeploymentMessage type, got: '{}'. Message head: {}",
                msg_type,
                msg.head.pretty_print()
            ));
        }

        let head_val = msg.head.get("head").ok_or_else(|| {
            format!(
                "Missing head in DeploymentMessage. Message head: {}",
                msg.head.pretty_print()
            )
        })?;

        let mut head = AHashMap::new();
        if let Val::Map(header_map) = head_val {
            for (k, v) in header_map.iter() {
                if let (Val::Str(key), Val::Str(value)) = (k, v) {
                    head.insert((**key).to_owned(), (**value).to_owned());
                }
            }
        }

        // Extract deployment data
        let build_id = msg
            .body
            .get_str("build_id")
            .parse::<Uuid>()
            .map_err(|e| format!("Invalid build_id: {}", e))?;

        Ok(DeploymentMessage {
            id: msg.id,
            head,
            body: DeploymentMessageBody { build_id },
        })
    }
}

/// Enqueue a `DeploymentMessage` on the shared `hot:event` queue so the worker
/// re-runs the full deploy pipeline for `build_id`.
///
/// The worker side (`hot::build::load_build_manifest_data`) is what re-derives
/// event handlers, schedules, MCP tools, webhooks, and agents from the bundle's
/// `manifest.hot`. Without this enqueue, flipping `build.deployed = true` in
/// the database is not enough — schedules stay deactivated (e.g. after a
/// project deactivate/reactivate cycle) and worker-side handler caches stay
/// stale. Every deploy code path (API, UI, future automation) MUST go through
/// [`enqueue_deployment_or_mark_failed`] to keep behavior consistent.
async fn enqueue_deployment_message(conf: &Val, build_id: Uuid) -> Result<(), String> {
    let deployment_message = DeploymentMessage {
        id: Uuid::now_v7(),
        head: AHashMap::from_iter([("build_id".to_string(), build_id.to_string())]),
        body: DeploymentMessageBody { build_id },
    };
    let message: Message = deployment_message.into();

    let queue_type_str = conf.get_str_or_default("queue.type", "sqlite");
    let queue_type = QueueType::from_str(&queue_type_str).unwrap_or(QueueType::Memory);

    let redis_uri_str = conf.get_str_or_default("redis.uri", "");
    let redis_uri = if redis_uri_str.is_empty() || redis_uri_str == "null" {
        None
    } else {
        Some(redis_uri_str)
    };
    let redis_cluster = conf.get_bool_or_default("redis.cluster", false);

    let serialization_str = conf.get_str_or_default("serialization.type", "zstdjson");
    let serialization = Serialization::from_str(&serialization_str).unwrap_or_default();

    let queue = ProcessingQueue::<Message>::new_with_cluster(
        queue_type,
        "hot:event".to_string(),
        redis_uri,
        redis_cluster,
        serialization,
    )
    .map_err(|e| format!("Failed to create deployment queue: {}", e))?;

    queue
        .enqueue(message)
        .await
        .map_err(|e| format!("Failed to enqueue deployment message: {}", e))?;

    Ok(())
}

/// Queue the deployment of `build_id` for a worker, or mark the build failed.
///
/// The error returned is the queue's own, which can name hosts: it is for the
/// log or the operator's terminal. The build's page shows what is stored with
/// the build, so that is [`Build::DEPLOYMENT_NOT_QUEUED`] instead.
pub async fn enqueue_deployment_or_mark_failed(
    db: &DatabasePool,
    conf: &Val,
    build_id: &Uuid,
) -> Result<(), String> {
    let queued = enqueue_deployment_message(conf, *build_id).await;
    if queued.is_err()
        && let Err(error) =
            Build::mark_runtime_failed(db, build_id, Build::DEPLOYMENT_NOT_QUEUED).await
    {
        tracing::warn!(%build_id, %error, "Cannot mark the build failed");
    }
    queued
}

/// On project reactivation, find the latest build for the project and put it
/// back in the same state a fresh `hot deploy` would: bundle builds are queued
/// for worker preparation/activation, while live builds activate directly.
///
/// This is the inverse of what `Project::toggle_active(active=false)` did:
/// it had set `deployed = false` on every build and `active = false` on every
/// schedule, which is enough to silence the project but not enough to bring it
/// back online — schedules in particular stay deactivated forever otherwise.
///
/// Returns `Ok(Some(build_id))` if a build was found and redeployed,
/// `Ok(None)` if the project has no builds yet (nothing to do — typical for a
/// project that was just reactivated as part of a fresh upload flow).
pub async fn enqueue_redeploy_for_project_reactivation(
    db: &DatabasePool,
    conf: &Val,
    project_id: &Uuid,
    deploying_user_id: &Uuid,
) -> Result<Option<Uuid>, String> {
    let latest = Build::get_latest_build_for_project(db, project_id)
        .await
        .map_err(|e| format!("Failed to look up latest build for project: {}", e))?;

    let Some(build) = latest else {
        return Ok(None);
    };

    if build.is_bundle() {
        Build::request_bundle_deployment(db, &build.build_id, deploying_user_id)
            .await
            .map_err(|e| {
                format!(
                    "Failed to request bundle redeploy during reactivation: {}",
                    e
                )
            })?;

        enqueue_deployment_or_mark_failed(db, conf, &build.build_id).await?;
    } else {
        Build::activate_build_directly(db, &build.build_id, deploying_user_id)
            .await
            .map_err(|e| format!("Failed to activate live build during reactivation: {}", e))?;
    }

    Ok(Some(build.build_id))
}

// ============================================================================
// MaintenanceMessage — system maintenance tasks
// ============================================================================

/// Message format for system maintenance events.
///
/// The scheduler enqueues these daily; the worker handles them by running
/// DB cleanup tasks (session expiry, call record purging, etc.).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceMessage {
    pub id: Uuid,
    pub head: AHashMap<String, String>,
    pub body: MaintenanceMessageBody,
}

/// Body containing the list of maintenance tasks to perform.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceMessageBody {
    /// Which tasks to run. e.g. ["session_cleanup", "call_record_purge", "inactive_schedule_cleanup"]
    pub tasks: Vec<String>,
}

impl MaintenanceMessage {
    /// Create a new maintenance message for a single task.
    pub fn single_task(task: &str) -> Self {
        Self {
            id: Uuid::now_v7(),
            head: AHashMap::new(),
            body: MaintenanceMessageBody {
                tasks: vec![task.to_string()],
            },
        }
    }

    /// Session + inactive-schedule + queue + call-retention cleanup (no custom-domain / AWS work).
    pub fn daily_core_tasks() -> Self {
        Self {
            id: Uuid::now_v7(),
            head: AHashMap::new(),
            body: MaintenanceMessageBody {
                tasks: vec![
                    "session_cleanup".to_string(),
                    "inactive_schedule_cleanup".to_string(),
                    "queue_cleanup".to_string(),
                    "zombie_run_cleanup".to_string(),
                    "call_retention_cleanup".to_string(),
                    "run_admission_cleanup".to_string(),
                    "blob_cleanup".to_string(),
                    "sqlite_maintenance".to_string(),
                ],
            },
        }
    }

    /// Create a new maintenance message requesting all standard tasks (includes domain verification).
    pub fn all_tasks() -> Self {
        let mut msg = Self::daily_core_tasks();
        msg.body.tasks.push("domain_verification".to_string());
        msg
    }
}

impl From<MaintenanceMessage> for Message {
    fn from(msg: MaintenanceMessage) -> Self {
        let head_val = Val::from(
            msg.head
                .into_iter()
                .map(|(k, v)| (Val::from(k), Val::from(v)))
                .collect::<Vec<_>>(),
        );

        let head = crate::val!({
            "__type": "MaintenanceMessage",
            "head": head_val
        });

        let tasks_val = Val::from(
            msg.body
                .tasks
                .into_iter()
                .map(Val::from)
                .collect::<Vec<_>>(),
        );

        let body = crate::val!({
            "tasks": tasks_val
        });

        Message {
            id: msg.id,
            head,
            body,
        }
    }
}

impl TryFrom<Message> for MaintenanceMessage {
    type Error = String;

    fn try_from(msg: Message) -> Result<Self, Self::Error> {
        let msg_type = msg.head.get_str("__type");
        if msg_type != "MaintenanceMessage" {
            return Err(format!(
                "Expected MaintenanceMessage type, got: '{}'",
                msg_type
            ));
        }

        let head_val = msg
            .head
            .get("head")
            .ok_or("Missing head in MaintenanceMessage")?;
        let mut head = AHashMap::new();
        if let Val::Map(header_map) = head_val {
            for (k, v) in header_map.iter() {
                if let (Val::Str(key), Val::Str(value)) = (k, v) {
                    head.insert((**key).to_owned(), (**value).to_owned());
                }
            }
        }

        // Extract tasks array
        let tasks = if let Some(Val::Vec(task_vec)) = msg.body.get("tasks") {
            task_vec
                .iter()
                .filter_map(|v| {
                    if let Val::Str(s) = v {
                        Some((**s).to_owned())
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            Vec::new()
        };

        Ok(MaintenanceMessage {
            id: msg.id,
            head,
            body: MaintenanceMessageBody { tasks },
        })
    }
}

/// Message head key naming the one event handler (`ns/var`) a retry is for.
pub const RETRIED_HANDLER_HEAD: &str = "retried_event_handler_fn";

/// Message head of an event another message may already have delivered. A
/// publish that names its event can enqueue it twice: a resend takes over from
/// a publish that died before saying it had enqueued, and a retried enqueue
/// repeats one that timed out but arrived. The queue sees separate messages.
pub const MAY_REPEAT_HEAD: &str = "may_repeat";

/// Message format for queue events
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventMessage {
    pub id: Uuid,
    pub head: AHashMap<String, String>,
    pub body: EventMessageBody,
}

impl EventMessage {
    /// The handler a retry is for. Any other event runs all its handlers.
    pub fn retried_handler(&self) -> Option<&str> {
        self.head.get(RETRIED_HANDLER_HEAD).map(String::as_str)
    }

    /// Whether this message may repeat a delivery its queue has no record of.
    pub fn may_repeat(&self) -> bool {
        self.head.contains_key(MAY_REPEAT_HEAD)
    }
}

/// Event message body containing the event and execution context
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventMessageBody {
    pub event: Event,
    pub execution_context: ExecutionContext,
}

impl From<EventMessage> for Message {
    fn from(event_msg: EventMessage) -> Self {
        // Convert head HashMap to Val
        let head_val = Val::from(
            event_msg
                .head
                .into_iter()
                .map(|(k, v)| (Val::from(k), Val::from(v)))
                .collect::<Vec<_>>(),
        );

        // Create head with type discriminator and head
        let head = crate::val!({
            "__type": "EventMessage",
            "head": head_val
        });

        // Keep the envelope thin: authoritative event_data comes from the DB.
        // Only raw webhook URL hints survive separately because the durable
        // event deliberately redacts their capability token.
        let original_urls =
            crate::webhook_url::event_data_original_url_hints(&event_msg.body.event.event_data);
        let mut body = crate::val!({
            "event": {
                "event_id": event_msg.body.event.event_id.to_string(),
                "env_id": event_msg.body.event.env_id.to_string(),
                "stream_id": event_msg.body.event.stream_id.to_string(),
                "event_type": event_msg.body.event.event_type,
                "event_time": event_msg.body.event.event_time.to_rfc3339(),
                "target_project_id": event_msg.body.event.target_project_id.map(|id| id.to_string()),
                "target_project_name": event_msg.body.event.target_project_name
            },
            "execution_context": {
                "run_id": event_msg.body.execution_context.run_id.to_string(),
                "stream_id": event_msg.body.execution_context.stream_id.to_string(),
                "run_type_id": event_msg.body.execution_context.run_type_id as i64,
                "env_id": event_msg.body.execution_context.env_id.map(|id| id.to_string()),
                "user_id": event_msg.body.execution_context.user_id.map(|id| id.to_string()),
                "org_id": event_msg.body.execution_context.org_id.map(|id| id.to_string()),
                "build_id": event_msg.body.execution_context.build_id.map(|id| id.to_string()),
                "event_id": event_msg.body.execution_context.event_id.map(|id| id.to_string()),
                "origin_run_id": event_msg.body.execution_context.origin_run_id.map(|id| id.to_string()),
                "retry_attempt": event_msg.body.execution_context.retry_attempt as i64,
            }
        });
        if let (Val::Map(map), Some(original_urls)) = (&mut body, original_urls) {
            Arc::make_mut(map).insert(Val::from("webhook_original_urls"), original_urls);
        }
        // What the API handler identified as secret in the request, for the
        // worker to find in the event: hashes only, never the values.
        let hashes = &event_msg.body.execution_context.secret_value_hashes;
        if let (Val::Map(map), false) = (&mut body, hashes.is_empty()) {
            Arc::make_mut(map).insert(
                Val::from("secret_value_hashes"),
                Val::vec(hashes.iter().map(|hash| Val::Int(*hash as i64)).collect()),
            );
        }

        Message {
            id: event_msg.id,
            head,
            body,
        }
    }
}

impl TryFrom<Message> for EventMessage {
    type Error = String;

    fn try_from(msg: Message) -> Result<Self, Self::Error> {
        // URL hints may contain webhook capability tokens. Never log the raw
        // queue body or head while parsing the envelope.
        tracing::debug!(
            message_id = %msg.id,
            "Attempting to parse EventMessage"
        );

        // Check type discriminator
        let msg_type = msg.head.get_str("__type");
        if msg_type != "EventMessage" {
            return Err("Expected EventMessage type discriminator".to_string());
        }

        let head_val = msg.head.get("head").ok_or("Missing head in EventMessage")?;

        let mut head = AHashMap::new();
        if let Val::Map(header_map) = head_val {
            for (k, v) in header_map.iter() {
                if let (Val::Str(key), Val::Str(value)) = (k, v) {
                    head.insert((**key).to_owned(), (**value).to_owned());
                }
            }
        }

        // Extract event data
        let event_val = msg
            .body
            .get("event")
            .ok_or("Missing event in EventMessage body")?;

        let event_id = event_val
            .get_str("event_id")
            .parse::<Uuid>()
            .map_err(|e| format!("Invalid event_id: {}", e))?;

        let env_id = event_val
            .get_str("env_id")
            .parse::<Uuid>()
            .map_err(|e| format!("Invalid env_id: {}", e))?;

        let event_stream_id = event_val
            .get_str("stream_id")
            .parse::<Uuid>()
            .map_err(|e| format!("Invalid stream_id in event: {}", e))?;

        let event_type = event_val.get_str("event_type");
        // New queue messages are thin and omit event_data; older in-flight
        // messages may still carry it. Only allowlisted original-url hints
        // accompany the placeholder; the worker corroborates each against
        // the redacted durable URL before restoring it.
        let event_data = event_val.get("event_data").unwrap_or_else(|| {
            let mut hints = msg
                .body
                .get("webhook_original_urls")
                .and_then(|hints| crate::webhook_url::event_data_original_url_hints(&hints))
                .unwrap_or_else(|| crate::val!({}));
            if let Val::Map(map) = &mut hints {
                Arc::make_mut(map).insert(Val::from("event_id"), Val::from(event_id.to_string()));
            }
            hints
        });

        let event_time_str = event_val.get_str("event_time");
        let event_time = chrono::DateTime::parse_from_rfc3339(&event_time_str)
            .map_err(|e| format!("Invalid event_time: {}", e))?
            .with_timezone(&chrono::Utc);

        // Extract target project info for routing (optional, for tie-breaking)
        let target_project_id = if let Some(Val::Str(s)) = event_val.get("target_project_id") {
            Some(
                s.parse::<Uuid>()
                    .map_err(|e| format!("Invalid target_project_id: {}", e))?,
            )
        } else {
            None
        };

        let target_project_name = if let Some(Val::Str(s)) = event_val.get("target_project_name") {
            Some(s.to_string())
        } else {
            None
        };

        // Extract execution context
        let ctx_val = msg
            .body
            .get("execution_context")
            .ok_or("Missing execution_context in EventMessage body")?;

        let run_id = ctx_val
            .get_str("run_id")
            .parse::<Uuid>()
            .map_err(|e| format!("Invalid run_id: {}", e))?;

        let run_type_id = ctx_val.get_int("run_type_id");

        // Handle stream_id - generate new one if not present (backward compatibility)
        let stream_id = if let Some(Val::Str(s)) = ctx_val.get("stream_id") {
            s.parse::<Uuid>()
                .map_err(|e| format!("Invalid stream_id: {}", e))?
        } else {
            // Generate new stream_id for old messages that don't have one
            Uuid::now_v7()
        };

        let env_id_opt = if let Some(Val::Str(s)) = ctx_val.get("env_id") {
            Some(
                s.parse::<Uuid>()
                    .map_err(|e| format!("Invalid env_id in context: {}", e))?,
            )
        } else {
            None
        };

        let user_id_opt = if let Some(Val::Str(s)) = ctx_val.get("user_id") {
            Some(
                s.parse::<Uuid>()
                    .map_err(|e| format!("Invalid user_id: {}", e))?,
            )
        } else {
            None
        };

        let org_id_opt = if let Some(Val::Str(s)) = ctx_val.get("org_id") {
            Some(
                s.parse::<Uuid>()
                    .map_err(|e| format!("Invalid org_id: {}", e))?,
            )
        } else {
            None
        };

        let build_id_opt = if let Some(Val::Str(s)) = ctx_val.get("build_id") {
            Some(
                s.parse::<Uuid>()
                    .map_err(|e| format!("Invalid build_id: {}", e))?,
            )
        } else {
            None
        };

        let event_id_opt = if let Some(Val::Str(s)) = ctx_val.get("event_id") {
            Some(
                s.parse::<Uuid>()
                    .map_err(|e| format!("Invalid event_id in context: {}", e))?,
            )
        } else {
            None
        };

        let origin_run_id_opt = if let Some(Val::Str(s)) = ctx_val.get("origin_run_id") {
            Some(
                s.parse::<Uuid>()
                    .map_err(|e| format!("Invalid origin_run_id in context: {}", e))?,
            )
        } else {
            None
        };

        let event = Event {
            event_id,
            env_id,
            stream_id: event_stream_id,
            event_type,
            event_data,
            event_time,
            target_project_id,
            target_project_name,
        };

        let execution_context = ExecutionContext {
            run_id,
            stream_id,
            run_type_id: run_type_id as i16,
            env_id: env_id_opt,
            env_name: None,
            user_id: user_id_opt,
            org_id: org_id_opt,
            org_slug: None,
            build_id: build_id_opt,
            build_hash: None,
            project_id: None,
            project_name: None,
            event_id: event_id_opt,
            origin_run_id: origin_run_id_opt,
            retry_attempt: ctx_val.get_int_or_default("retry_attempt", 0) as i16,
            max_retries: 0,
            retry_delay_ms: 0,
            secret_keys: AHashSet::new(),
            secret_value_hashes: match msg.body.get("secret_value_hashes") {
                Some(Val::Vec(hashes)) => hashes
                    .iter()
                    .filter_map(|hash| match hash {
                        Val::Int(hash) => Some(*hash as u64),
                        _ => None,
                    })
                    .collect(),
                _ => AHashSet::new(),
            },
            secret_values: Default::default(),
            access_id: ctx_val.get("access_id").and_then(|v| {
                if let crate::val::Val::Str(s) = v {
                    Uuid::parse_str(s.as_ref()).ok()
                } else {
                    None
                }
            }),
            agent_type: ctx_val.get("agent_type").and_then(|v| {
                if let crate::val::Val::Str(s) = v {
                    Some(s.to_string())
                } else {
                    None
                }
            }),
            event_handler_fn: None,
            deadline_at: None,
            trace_calls: true,
            queue_timing: None,
        };

        Ok(EventMessage {
            id: msg.id,
            head,
            body: EventMessageBody {
                event,
                execution_context,
            },
        })
    }
}

/// Event queue interface - simplified wrapper around the hot queue system
///
/// Event publisher that sends events to a queue
type PendingEnqueue = tokio::task::JoinHandle<Result<(), String>>;
type PendingEnqueues = Arc<std::sync::Mutex<Vec<PendingEnqueue>>>;

pub struct QueueEventPublisher {
    // ProcessingQueue::clone creates independent Redis consumer state and a
    // fresh connection cache. Publishers only produce, so all publisher
    // clones should share one queue/connection instead.
    queue: Arc<ProcessingQueue<Message>>,
    queue_name: String,
    /// Queue writes are spawned because `EventPublisher::publish` is a sync
    /// interface invoked by the VM. One-shot CLI commands call `shutdown`,
    /// which drains these handles so a durable SQLite/Redis enqueue cannot be
    /// lost when the process exits immediately after `send()`.
    pending_enqueues: PendingEnqueues,
}

impl QueueEventPublisher {
    /// Create a new QueueEventPublisher
    pub fn new(
        queue_type: QueueType,
        queue_name: String,
        redis_uri: Option<String>,
        serialization: Serialization,
    ) -> Result<Self, String> {
        Self::new_with_cluster(queue_type, queue_name, redis_uri, false, serialization)
    }

    /// Create a new QueueEventPublisher with cluster support
    pub fn new_with_cluster(
        queue_type: QueueType,
        queue_name: String,
        redis_uri: Option<String>,
        redis_cluster: bool,
        serialization: Serialization,
    ) -> Result<Self, String> {
        // Create the actual queue using the hot queue system with cluster support
        let queue = Arc::new(
            ProcessingQueue::<Message>::new_with_cluster(
                queue_type,
                queue_name.clone(),
                redis_uri,
                redis_cluster,
                serialization,
            )
            .map_err(|error| format!("Failed to create event queue '{queue_name}': {error}"))?,
        );

        Ok(Self {
            queue,
            queue_name,
            pending_enqueues: Arc::new(std::sync::Mutex::new(Vec::new())),
        })
    }

    /// Create a QueueEventPublisher with default settings for the "hot:event" queue
    pub fn new_default() -> Result<Self, String> {
        Self::new(
            QueueType::default(),
            "hot:event".to_string(),
            None,
            Serialization::Json,
        )
    }

    /// Shutdown implementation
    async fn shutdown_impl(&self) -> Result<(), String> {
        let pending = {
            let mut guard = self
                .pending_enqueues
                .lock()
                .map_err(|_| "Queue enqueue tracker mutex poisoned".to_string())?;
            std::mem::take(&mut *guard)
        };
        if pending.is_empty() {
            return Ok(());
        }

        let drain = async move {
            let mut errors = Vec::new();
            for result in futures::future::join_all(pending).await {
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => errors.push(error),
                    Err(error) => errors.push(format!("Queue enqueue task failed: {error}")),
                }
            }
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), drain)
            .await
            .map_err(|_| "Timed out draining pending queue enqueues after 5s".to_string())?
    }
}

/// Stamp `MAY_REPEAT_HEAD` on a serialized `EventMessage` envelope (`Message`)
/// when a delivery may repeat an earlier enqueue (retry attempt >= 2, outbox
/// replay, parked replay, or named idempotent resend).
pub fn mark_message_may_repeat(message: &mut Message) {
    if let Val::Map(outer) = &mut message.head {
        let outer = Arc::make_mut(outer);
        let head_key = Val::from("head");
        if let Some(Val::Map(inner)) = outer.get_mut(&head_key) {
            Arc::make_mut(inner).insert(Val::from(MAY_REPEAT_HEAD), Val::from("true"));
        }
    }
}

pub(crate) fn durable_event_message(
    queue_name: &str,
    ctx: &ExecutionContext,
    event: Event,
) -> Message {
    durable_event_message_with_repeat(queue_name, ctx, event, true)
}

pub(crate) fn durable_event_message_with_repeat(
    queue_name: &str,
    ctx: &ExecutionContext,
    event: Event,
    may_repeat: bool,
) -> Message {
    let mut head = AHashMap::new();
    head.insert("queue".to_string(), queue_name.to_string());
    head.insert("event_type".to_string(), event.event_type.clone());
    if may_repeat {
        head.insert(MAY_REPEAT_HEAD.to_string(), "true".to_string());
    }
    for (key, value) in [
        ("env_id", ctx.env_id),
        ("org_id", ctx.org_id),
        ("user_id", ctx.user_id),
    ] {
        if let Some(value) = value {
            head.insert(key.to_string(), value.to_string());
        }
    }
    head.insert("run_id".to_string(), ctx.run_id.to_string());
    EventMessage {
        id: event.event_id,
        head,
        body: EventMessageBody {
            event,
            execution_context: ctx.clone(),
        },
    }
    .into()
}

/// Recover a publisher that died after the durable event write. Atomic lease
/// claims let multiple schedulers sweep safely; retries carry MAY_REPEAT so
/// an enqueue whose acknowledgment was lost cannot rerun finished handlers.
pub async fn recover_event_outbox(
    db: &DatabasePool,
    queue: &dyn Queue<Message>,
    env_id: Option<Uuid>,
) -> Result<usize, String> {
    use crate::db::event::{EnqueueClaim, Event as EventRow};
    let now = chrono::Utc::now();
    let mut recovered = 0;
    for (event_id, _) in EventRow::due_enqueues(db, now, 100, env_id)
        .await
        .map_err(|error| error.to_string())?
    {
        if EventRow::claim_enqueue(db, &event_id, now, now + chrono::Duration::minutes(2))
            .await
            .map_err(|error| error.to_string())?
            != EnqueueClaim::Claimed
        {
            continue;
        }
        let Some(payload) = EventRow::enqueue_payload(db, &event_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            continue;
        };
        let packet: Message = match serde_json::from_value(payload) {
            Ok(packet) => packet,
            Err(error) => {
                // A packet that can't decode never will: settle it so it isn't
                // re-claimed every lease forever.
                tracing::error!(%event_id, %error, "Dropping invalid durable event packet");
                EventRow::finish_enqueue(db, &event_id)
                    .await
                    .map_err(|error| error.to_string())?;
                continue;
            }
        };
        if let Err(error) =
            crate::queue::enqueue_with_retries(queue, packet, &crate::queue::PUBLISH_RETRY_DELAYS)
                .await
        {
            let _ = EventRow::release_enqueue(db, &event_id, chrono::Utc::now()).await;
            return Err(format!("Recovering event {event_id}: {error}"));
        }
        EventRow::finish_enqueue(db, &event_id)
            .await
            .map_err(|error| error.to_string())?;
        recovered += 1;
    }
    Ok(recovered)
}

/// Emails one recovery pass enqueues at most, how long it waits on one
/// enqueue, and how long it keeps starting new ones.
const EMAIL_RECOVERY_BATCH: usize = 50;
const EMAIL_RECOVERY_ENQUEUE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const EMAIL_RECOVERY_PASS_BUDGET: std::time::Duration = std::time::Duration::from_secs(15);

/// Enqueue again the app emails that are still pending with no queue message
/// to send them: their enqueue failed after the `email_queue` row was written,
/// their sender died between the two, their message was dead-lettered by
/// deliveries that never held the send claim (which fails no pending email),
/// or their worker died mid-send (see `EmailQueueEntry::settle_stale`, which
/// the caller runs beside this and which fails the emails too old to recover).
///
/// Emails are claimed and enqueued one at a time, and the pass stops at the
/// first enqueue that fails, giving that claim back: a queue outage costs no
/// email a recovery attempt. Claims are atomic, so several schedulers can
/// sweep (see `EmailQueueEntry::claim_overdue`). A message enqueued here can
/// be an email's second or third; the worker's send claim sends it once.
pub async fn recover_pending_emails(
    db: &DatabasePool,
    queue: &dyn Queue<Message>,
) -> Result<usize, String> {
    use crate::db::email_queue::EmailQueueEntry;
    let started = std::time::Instant::now();
    let mut recovered = 0;
    while recovered < EMAIL_RECOVERY_BATCH && started.elapsed() < EMAIL_RECOVERY_PASS_BUDGET {
        let Some(entry) = EmailQueueEntry::claim_overdue(db, chrono::Utc::now(), 1)
            .await
            .map_err(|error| error.to_string())?
            .pop()
        else {
            break;
        };
        let email_queue_id = entry.email_queue_id;
        let message: Message = EmailMessage {
            id: Uuid::now_v7(),
            head: AHashMap::new(),
            body: EmailMessageBody {
                email_queue_id,
                to_address: entry.to_address,
                subject: entry.subject,
                html_body: entry.html_body,
                text_body: entry.text_body,
                from_address: entry.from_address,
            },
        }
        .into();
        // One attempt: the sweep is the retry. A message that did get through
        // after its enqueue was given up is one more duplicate for the send
        // claim to drop.
        let failure = match tokio::time::timeout(
            EMAIL_RECOVERY_ENQUEUE_TIMEOUT,
            queue.enqueue(message),
        )
        .await
        {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error.to_string()),
            Err(_) => Some("the enqueue timed out".to_string()),
        };
        if let Some(failure) = failure {
            if let Err(error) = EmailQueueEntry::unclaim_overdue(db, &email_queue_id).await {
                tracing::warn!(%email_queue_id, %error, "Could not give back a pending app email's recovery claim");
            }
            return Err(format!("Recovering email {email_queue_id}: {failure}"));
        }
        tracing::info!(%email_queue_id, "Enqueued a pending app email again");
        recovered += 1;
    }
    Ok(recovered)
}

impl QueueEventPublisher {
    async fn enqueue_message(&self, message: Message) -> Result<(), String> {
        crate::queue::enqueue_with_retries_mut(
            &*self.queue,
            message,
            &crate::queue::PUBLISH_RETRY_DELAYS,
            mark_message_may_repeat,
        )
        .await
        .map_err(|error| error.to_string())
    }
}

impl EventPublisher for QueueEventPublisher {
    fn publish_checked(&self, ctx: &ExecutionContext, event: Event) -> Result<(), String> {
        crate::lang::hot::native_io::block_on_result("send enqueue", async {
            self.enqueue_message(durable_event_message_with_repeat(
                &self.queue_name,
                ctx,
                event,
                false,
            ))
            .await
            .map_err(Val::from)
        })
        .map_err(|error| error.to_string())
    }

    fn publish(&self, ctx: &ExecutionContext, event: Event) {
        // Create head with context information
        let mut head = AHashMap::new();
        head.insert("queue".to_string(), self.queue_name.clone());
        head.insert("event_type".to_string(), event.event_type.clone());

        if let Some(env_id) = ctx.env_id {
            head.insert("env_id".to_string(), env_id.to_string());
        }
        if let Some(user_id) = ctx.user_id {
            head.insert("user_id".to_string(), user_id.to_string());
        }
        if let Some(org_id) = ctx.org_id {
            head.insert("org_id".to_string(), org_id.to_string());
        }
        head.insert("run_id".to_string(), ctx.run_id.to_string());

        // Create the EventMessage
        let event_message = EventMessage {
            id: event.event_id,
            head,
            body: EventMessageBody {
                event,
                execution_context: ctx.clone(),
            },
        };

        // Convert to unified Message format
        let message: Message = event_message.into();

        // Send to queue (fire and forget). The event row is already written,
        // so a failed enqueue would lose the event: retry a few times.
        let queue = self.queue.clone();
        let handle = tokio::spawn(async move {
            crate::queue::enqueue_with_retries_mut(
                &*queue,
                message,
                &crate::queue::PUBLISH_RETRY_DELAYS,
                mark_message_may_repeat,
            )
            .await
            .map_err(|error| {
                let error = format!("QueueEventPublisher: Failed to enqueue event: {error}");
                tracing::error!("{}", error);
                error
            })
        });
        let mut pending = self
            .pending_enqueues
            .lock()
            .expect("queue enqueue tracker mutex poisoned");
        pending.retain(|task| !task.is_finished());
        pending.push(handle);
    }

    fn shutdown(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(self.shutdown_impl())
    }
}

impl Clone for QueueEventPublisher {
    fn clone(&self) -> Self {
        Self {
            queue: Arc::clone(&self.queue),
            queue_name: self.queue_name.clone(),
            pending_enqueues: Arc::clone(&self.pending_enqueues),
        }
    }
}

/// Event publisher that publishes to both a queue and database
pub struct QueueAndDatabaseEventPublisher {
    queue_publisher: QueueEventPublisher,
    database_publisher: super::database::DatabaseEventPublisher,
}

impl QueueAndDatabaseEventPublisher {
    /// Create a new QueueAndDatabaseEventPublisher
    pub fn new(
        queue_publisher: QueueEventPublisher,
        database_publisher: super::database::DatabaseEventPublisher,
    ) -> Self {
        database_publisher.enable_outbox(&queue_publisher.queue_name);
        Self {
            queue_publisher,
            database_publisher,
        }
    }

    /// Create a QueueAndDatabaseEventPublisher with default queue settings
    pub fn new_with_database(
        database_publisher: super::database::DatabaseEventPublisher,
    ) -> Result<Self, String> {
        let queue_publisher = QueueEventPublisher::new_default()?;
        Ok(Self::new(queue_publisher, database_publisher))
    }

    /// Shutdown implementation that shuts down both publishers
    async fn shutdown_impl(&self) -> Result<(), String> {
        // Shutdown both publishers concurrently
        let queue_result = self.queue_publisher.shutdown_impl();
        let database_result = self.database_publisher.shutdown_impl();

        let (queue_res, db_res) = tokio::join!(queue_result, database_result);

        // Collect any errors
        let mut errors = Vec::new();
        if let Err(e) = queue_res {
            errors.push(format!("Queue shutdown error: {}", e));
        }
        if let Err(e) = db_res {
            errors.push(format!("Database shutdown error: {}", e));
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

impl EventPublisher for QueueAndDatabaseEventPublisher {
    fn publish(&self, ctx: &ExecutionContext, event: Event) {
        let event_id = event.event_id;
        let event_type = event.event_type.clone();
        if let Err(e) = self.publish_checked(ctx, event) {
            tracing::error!(
                event_id = %event_id,
                event_type = %event_type,
                "Failed to write event to database; event will NOT be enqueued: {}",
                e
            );
        }
    }

    fn publish_checked(&self, ctx: &ExecutionContext, event: Event) -> Result<(), String> {
        // CRITICAL: Database write MUST complete before queue enqueue
        // to prevent race condition where worker dequeues event before
        // the event record exists in the database (causing FK violations on run.event_id)

        // Step 1: Write to database and WAIT for completion
        // Don't enqueue if database write failed - this prevents orphaned queue messages
        let packet_from_insert = self
            .database_publisher
            .publish_and_wait_returning_message(ctx, event.clone())?;

        // Step 2: Now that database write is complete, enqueue to queue
        // Worker can now safely process this event knowing the event record exists
        crate::lang::hot::native_io::block_on_result("send enqueue", async {
            // The event row and its packet are committed: the outbox now owes
            // the delivery, so a packet that can't be read back or a failed
            // enqueue is recovered, not reported. An error here would tell
            // `send` the event was lost while recovery still delivers it, and
            // a retried send would deliver it twice. Only a packet nothing can
            // deliver is an error.
            let packet = match packet_from_insert {
                Some(packet) => packet,
                None => match self.database_publisher.pending_message(ctx, event.event_id).await {
                    Ok(packet) => packet,
                    Err(super::database::PendingMessageError::Unread(error)) => {
                        tracing::warn!(event_id = %event.event_id, %error, "Event enqueue packet could not be read; outbox recovery will enqueue it");
                        if let Err(error) = self.database_publisher.release_enqueue(ctx, event.event_id).await {
                            tracing::warn!(event_id = %event.event_id, %error, "Event outbox lease not released; recovery waits for it to expire");
                        }
                        return Ok(());
                    }
                    Err(super::database::PendingMessageError::Unusable(error)) => {
                        return Err(Val::from(error));
                    }
                },
            };
            if let Err(error) = self.queue_publisher.enqueue_message(packet).await {
                tracing::warn!(event_id = %event.event_id, %error, "Event enqueue failed; outbox recovery will enqueue it");
                if let Err(error) = self.database_publisher.release_enqueue(ctx, event.event_id).await {
                    tracing::warn!(event_id = %event.event_id, %error, "Event outbox lease not released; recovery waits for it to expire");
                }
                return Ok(());
            }
            if let Err(error) = self.database_publisher.finish_enqueue(ctx, event.event_id).await {
                tracing::warn!(event_id = %event.event_id, %error, "Event enqueued; outbox settlement will be recovered");
            }
            Ok(())
        }).map_err(|error| error.to_string())
    }

    fn shutdown(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(self.shutdown_impl())
    }
}

impl Clone for QueueAndDatabaseEventPublisher {
    fn clone(&self) -> Self {
        Self {
            queue_publisher: self.queue_publisher.clone(),
            database_publisher: self.database_publisher.clone(),
        }
    }
}

// =============================================================================
// Alert Delivery Message (for hot:alert queue)
// =============================================================================

/// Message format for alert delivery processing
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertDeliveryMessage {
    pub id: Uuid,
    pub head: AHashMap<String, String>,
    pub body: AlertDeliveryMessageBody,
}

/// Alert delivery message body
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertDeliveryMessageBody {
    /// The alert_delivery_id referencing the alert_delivery table row
    pub alert_delivery_id: Uuid,
    /// The alert_id for logging/correlation
    pub alert_id: Uuid,
    /// Destination type hint for quick routing ("email", "slack", "pagerduty", "webhook")
    pub destination_type: String,
}

impl From<AlertDeliveryMessage> for Message {
    fn from(msg: AlertDeliveryMessage) -> Self {
        let head_val = Val::from(
            msg.head
                .into_iter()
                .map(|(k, v)| (Val::from(k), Val::from(v)))
                .collect::<Vec<_>>(),
        );

        let head = crate::val!({
            "__type": "AlertDeliveryMessage",
            "head": head_val
        });

        let body = crate::val!({
            "alert_delivery_id": msg.body.alert_delivery_id.to_string(),
            "alert_id": msg.body.alert_id.to_string(),
            "destination_type": msg.body.destination_type
        });

        Message {
            id: msg.id,
            head,
            body,
        }
    }
}

impl TryFrom<Message> for AlertDeliveryMessage {
    type Error = String;

    fn try_from(msg: Message) -> Result<Self, Self::Error> {
        let msg_type = msg.head.get_str("__type");
        if msg_type != "AlertDeliveryMessage" {
            return Err(format!(
                "Expected AlertDeliveryMessage type, got: '{}'",
                msg_type
            ));
        }

        let head_val = msg
            .head
            .get("head")
            .ok_or("Missing head in AlertDeliveryMessage")?;
        let mut head = AHashMap::new();
        if let Val::Map(header_map) = head_val {
            for (k, v) in header_map.iter() {
                if let (Val::Str(key), Val::Str(value)) = (k, v) {
                    head.insert((**key).to_owned(), (**value).to_owned());
                }
            }
        }

        let alert_delivery_id = msg
            .body
            .get_str("alert_delivery_id")
            .parse::<Uuid>()
            .map_err(|e| format!("Invalid alert_delivery_id: {}", e))?;

        let alert_id = msg
            .body
            .get_str("alert_id")
            .parse::<Uuid>()
            .map_err(|e| format!("Invalid alert_id: {}", e))?;

        let destination_type = msg.body.get_str("destination_type");

        Ok(AlertDeliveryMessage {
            id: msg.id,
            head,
            body: AlertDeliveryMessageBody {
                alert_delivery_id,
                alert_id,
                destination_type,
            },
        })
    }
}

// =============================================================================
// Email Message (for hot:email queue)
// =============================================================================

/// Message format for app email sending
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailMessage {
    pub id: Uuid,
    pub head: AHashMap<String, String>,
    pub body: EmailMessageBody,
}

/// Email message body containing pre-rendered email content
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailMessageBody {
    /// Reference to email_queue table row for status updates
    pub email_queue_id: Uuid,
    /// Recipient email address
    pub to_address: String,
    /// Email subject line
    pub subject: String,
    /// Pre-rendered HTML content
    pub html_body: Option<String>,
    /// Pre-rendered plain text content
    pub text_body: Option<String>,
    /// Formatted "From" address (e.g. "Hot Dev <hi@notifications.hot.dev>")
    pub from_address: String,
}

impl From<EmailMessage> for Message {
    fn from(msg: EmailMessage) -> Self {
        let head_val = Val::from(
            msg.head
                .into_iter()
                .map(|(k, v)| (Val::from(k), Val::from(v)))
                .collect::<Vec<_>>(),
        );

        let head = crate::val!({
            "__type": "EmailMessage",
            "head": head_val
        });

        let body = crate::val!({
            "email_queue_id": msg.body.email_queue_id.to_string(),
            "to_address": msg.body.to_address,
            "subject": msg.body.subject,
            "html_body": msg.body.html_body.unwrap_or_default(),
            "text_body": msg.body.text_body.unwrap_or_default(),
            "from_address": msg.body.from_address
        });

        Message {
            id: msg.id,
            head,
            body,
        }
    }
}

impl TryFrom<Message> for EmailMessage {
    type Error = String;

    fn try_from(msg: Message) -> Result<Self, Self::Error> {
        let msg_type = msg.head.get_str("__type");
        if msg_type != "EmailMessage" {
            return Err(format!("Expected EmailMessage type, got: '{}'", msg_type));
        }

        let head_val = msg.head.get("head").ok_or("Missing head in EmailMessage")?;
        let mut head = AHashMap::new();
        if let Val::Map(header_map) = head_val {
            for (k, v) in header_map.iter() {
                if let (Val::Str(key), Val::Str(value)) = (k, v) {
                    head.insert((**key).to_owned(), (**value).to_owned());
                }
            }
        }

        let email_queue_id = msg
            .body
            .get_str("email_queue_id")
            .parse::<Uuid>()
            .map_err(|e| format!("Invalid email_queue_id: {}", e))?;

        let to_address = msg.body.get_str("to_address");
        let subject = msg.body.get_str("subject");
        let from_address = msg.body.get_str("from_address");

        let html_body = {
            let s = msg.body.get_str("html_body");
            if s.is_empty() { None } else { Some(s) }
        };

        let text_body = {
            let s = msg.body.get_str("text_body");
            if s.is_empty() { None } else { Some(s) }
        };

        Ok(EmailMessage {
            id: msg.id,
            head,
            body: EmailMessageBody {
                email_queue_id,
                to_address,
                subject,
                html_body,
                text_body,
                from_address,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::DatabaseEventPublisher;
    use super::*;
    use uuid::Uuid;

    fn test_queue_publisher() -> QueueEventPublisher {
        QueueEventPublisher::new(
            QueueType::Memory,
            format!("hot:event:test:{}", Uuid::now_v7()),
            None,
            Serialization::Json,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_deployment_that_cannot_be_queued_keeps_the_queue_error_off_the_build() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let conf = crate::val!({
            "queue": {"type": "redis"}, "redis": {"uri": "redis://127.0.0.1:1"}
        });
        // A project of its own, so this is its latest build.
        let project_id = Uuid::now_v7();
        crate::db::Project::insert_project(&db, &project_id, &data.env_id, "queue", &data.user_id)
            .await
            .unwrap();
        let build_id = Uuid::now_v7();
        Build::insert_build(
            &db,
            &build_id,
            &project_id,
            "bundle",
            1,
            Build::BUILD_TYPE_BUNDLE,
            &data.user_id,
        )
        .await
        .unwrap();

        // Directly, as a deploy does, then through a project's reactivation.
        Build::request_bundle_deployment(&db, &build_id, &data.user_id)
            .await
            .unwrap();
        let direct = enqueue_deployment_or_mark_failed(&db, &conf, &build_id).await;
        let deployed = Build::get_build(&db, &build_id).await.unwrap();
        let reactivated =
            enqueue_redeploy_for_project_reactivation(&db, &conf, &project_id, &data.user_id)
                .await
                .map(|_| ());
        let redeployed = Build::get_build(&db, &build_id).await.unwrap();

        for (result, build) in [(direct, deployed), (reactivated, redeployed)] {
            // The caller logs the queue's own error.
            let error = result.unwrap_err();
            assert!(error.contains("Redis"), "{error}");
            assert_eq!(build.runtime_status, Build::RUNTIME_STATUS_FAILED);
            assert_eq!(
                build.runtime_error.as_deref(),
                Some(Build::DEPLOYMENT_NOT_QUEUED)
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn durable_send_waits_for_queue_and_crash_outbox_recovers_once() {
        use crate::db::event::Event as EventRow;
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let publisher = test_queue_publisher();
        let queue = publisher.queue.clone();
        let combined = QueueAndDatabaseEventPublisher::new(
            publisher,
            DatabaseEventPublisher::new_with_pool(db.clone()),
        );
        let ctx = ExecutionContext::new(
            data.run_id,
            data.stream_id,
            4,
            Some(data.env_id),
            Some(data.org_id),
            Some(data.user_id),
            Some(data.build_id),
        );
        let event = Event::new(
            data.env_id,
            data.stream_id,
            "outbox-test".into(),
            Val::from("hello"),
        );
        let event_id = event.event_id;
        let producer = combined.clone();
        let context = ctx.clone();
        tokio::task::spawn_blocking(move || producer.publish_checked(&context, event))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(queue.dequeue().await.unwrap().unwrap().id, event_id);
        assert!(
            EventRow::enqueue_payload(&db, &event_id)
                .await
                .unwrap()
                .is_none()
        );
        // Simulate a process dying after the row commit, before queue enqueue.
        let event = Event::new(
            data.env_id,
            data.stream_id,
            "outbox-recovery".into(),
            Val::from("saved"),
        );
        let id = event.event_id;
        let packet = durable_event_message("hot:event", &ctx, event);
        EventRow::insert_event_with_outbox(
            &db,
            &id,
            &data.env_id,
            &data.stream_id,
            "outbox-recovery",
            &serde_json::json!("saved"),
            chrono::Utc::now(),
            &data.user_id,
            None,
            &serde_json::to_value(&packet).unwrap(),
        )
        .await
        .unwrap();
        EventRow::release_enqueue(&db, &id, chrono::Utc::now())
            .await
            .unwrap();
        let (one, two) = tokio::join!(
            recover_event_outbox(&db, &*queue, None),
            recover_event_outbox(&db, &*queue, None)
        );
        assert_eq!(one.unwrap() + two.unwrap(), 1);
        assert_eq!(queue.dequeue().await.unwrap().unwrap().id, id);
        assert!(queue.dequeue().await.unwrap().is_none());
        combined.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_pending_email_whose_enqueue_was_lost_is_enqueued_again_once() {
        use crate::db::email_queue::EmailQueueEntry;
        let db = crate::db::test_db().await;
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let queue = test_queue_publisher().queue;
        let enqueue = async |to: &'static str| {
            EmailQueueEntry::enqueue(&db, to, "Subject", None, Some("Hello"), "from@example.com")
                .await
                .unwrap()
        };
        // Written, and then never enqueued.
        let lost = enqueue("lost@example.com").await;
        sqlx::query(
            "UPDATE email_queue SET created_at = datetime('now', '-15 minutes'), updated_at = datetime('now', '-15 minutes')",
        )
        .execute(pool)
        .await
        .unwrap();
        // Just written: its own queue message is still on its way.
        enqueue("fresh@example.com").await;

        let (one, two) = tokio::join!(
            recover_pending_emails(&db, &*queue),
            recover_pending_emails(&db, &*queue)
        );
        assert_eq!(one.unwrap() + two.unwrap(), 1);
        let message = EmailMessage::try_from(queue.dequeue().await.unwrap().unwrap()).unwrap();
        assert_eq!(message.body.email_queue_id, lost);
        assert_eq!(message.body.to_address, "lost@example.com");
        assert_eq!(message.body.text_body.as_deref(), Some("Hello"));
        assert!(queue.dequeue().await.unwrap().is_none());
    }

    /// A queue whose first enqueues fail, as through an outage.
    struct FailingQueue {
        failures_left: std::sync::atomic::AtomicUsize,
        enqueued: std::sync::Mutex<Vec<Message>>,
    }

    #[async_trait::async_trait]
    impl Queue<Message> for FailingQueue {
        async fn enqueue(
            &self,
            item: Message,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            use std::sync::atomic::Ordering::SeqCst;
            if self
                .failures_left
                .try_update(SeqCst, SeqCst, |left| left.checked_sub(1))
                .is_ok()
            {
                return Err("queue unavailable".into());
            }
            self.enqueued.lock().unwrap().push(item);
            Ok(())
        }

        async fn dequeue(
            &self,
        ) -> Result<Option<Message>, Box<dyn std::error::Error + Send + Sync>> {
            Ok(None)
        }

        async fn len(&self) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
            Ok(self.enqueued.lock().unwrap().len())
        }

        async fn move_to_dead_letter_queue(
            &self,
            _item: Message,
            _reason: String,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_failed_re_enqueue_leaves_every_pending_email_due_at_once() {
        use crate::db::email_queue::EmailQueueEntry;
        let db = crate::db::test_db().await;
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        for to in ["a@example.com", "b@example.com", "c@example.com"] {
            EmailQueueEntry::enqueue(&db, to, "Subject", None, Some("Hello"), "from@example.com")
                .await
                .unwrap();
        }
        sqlx::query(
            "UPDATE email_queue SET created_at = datetime('now', '-15 minutes'), updated_at = datetime('now', '-15 minutes')",
        )
        .execute(pool)
        .await
        .unwrap();

        // Two passes through a queue outage: each stops at its first email,
        // and no email is left waiting out a backoff for a message it never got.
        let queue = FailingQueue {
            failures_left: 2.into(),
            enqueued: Default::default(),
        };
        for _ in 0..2 {
            let error = recover_pending_emails(&db, &queue).await.unwrap_err();
            assert!(error.contains("queue unavailable"), "{error}");
            let untouched: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM email_queue WHERE status_id = 1 AND updated_at = created_at",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            assert_eq!(untouched, 3);
        }

        // The queue is back: the next pass enqueues all three, once each.
        assert_eq!(recover_pending_emails(&db, &queue).await.unwrap(), 3);
        assert_eq!(recover_pending_emails(&db, &queue).await.unwrap(), 0);
        let mut recipients: Vec<String> = std::mem::take(&mut *queue.enqueued.lock().unwrap())
            .into_iter()
            .map(|message| EmailMessage::try_from(message).unwrap().body.to_address)
            .collect();
        recipients.sort();
        assert_eq!(
            recipients,
            ["a@example.com", "b@example.com", "c@example.com"]
        );
    }

    #[test]
    fn default_publisher_uses_managed_sqlite_queue() {
        let publisher = QueueEventPublisher::new_default().unwrap();
        assert!(matches!(&*publisher.queue, ProcessingQueue::Sqlite(_)));
    }

    #[test]
    fn invalid_queue_configuration_returns_error_instead_of_panicking() {
        let result = QueueEventPublisher::new(
            QueueType::Redis,
            "hot:event".to_string(),
            Some("not-a-redis-uri".to_string()),
            Serialization::Json,
        );
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_queue_event_publisher_creation() {
        let publisher = test_queue_publisher();
        let publisher_clone = publisher.clone();
        assert!(
            Arc::ptr_eq(&publisher.queue, &publisher_clone.queue),
            "publisher clones must reuse producer connection state"
        );

        // Create a test event
        let event = Event::new(
            Uuid::now_v7(),
            Uuid::now_v7(), // stream_id
            "test_event".to_string(),
            crate::val::Val::from("test_data"),
        );
        let ctx = ExecutionContext::new(
            Uuid::now_v7(),
            Uuid::now_v7(), // stream_id
            4,              // 'run' type for test
            Some(Uuid::now_v7()),
            Some(Uuid::now_v7()),
            Some(Uuid::now_v7()),
            Some(Uuid::now_v7()), // build_id
        );

        // This should not panic
        publisher.publish(&ctx, event);

        // Test shutdown
        assert!(publisher.shutdown().await.is_ok());
        assert_eq!(
            publisher.queue.len().await.unwrap(),
            1,
            "shutdown must wait until the spawned enqueue is durable"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_queue_and_database_event_publisher() {
        let queue_publisher = test_queue_publisher();
        let database_publisher = DatabaseEventPublisher::new("sqlite::memory:".to_string());
        let combined_publisher =
            QueueAndDatabaseEventPublisher::new(queue_publisher, database_publisher);

        // Create a test event
        let event = Event::new(
            Uuid::now_v7(),
            Uuid::now_v7(), // stream_id
            "test_combined_event".to_string(),
            crate::val::Val::from("test_data"),
        );
        let ctx = ExecutionContext::new(
            Uuid::now_v7(),
            Uuid::now_v7(), // stream_id
            4,              // 'run' type for test
            Some(Uuid::now_v7()),
            Some(Uuid::now_v7()),
            Some(Uuid::now_v7()),
            Some(Uuid::now_v7()), // build_id
        );

        let publisher_for_vm = combined_publisher.clone();
        tokio::task::spawn_blocking(move || {
            publisher_for_vm.publish(&ctx, event);
        })
        .await
        .expect("spawn_blocking publisher call should not panic");

        // Test shutdown
        assert!(combined_publisher.shutdown().await.is_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_queue_and_database_event_publisher_from_spawn_blocking() {
        let queue_publisher = test_queue_publisher();
        let database_publisher = DatabaseEventPublisher::new("sqlite::memory:".to_string());
        let combined_publisher =
            QueueAndDatabaseEventPublisher::new(queue_publisher, database_publisher);
        let publisher_for_vm = combined_publisher.clone();

        let event = Event::new(
            Uuid::now_v7(),
            Uuid::now_v7(),
            "test_combined_event_from_vm".to_string(),
            crate::val::Val::from("test_data"),
        );
        let ctx = ExecutionContext::new(
            Uuid::now_v7(),
            Uuid::now_v7(),
            4,
            Some(Uuid::now_v7()),
            Some(Uuid::now_v7()),
            Some(Uuid::now_v7()),
            Some(Uuid::now_v7()),
        );

        tokio::task::spawn_blocking(move || {
            publisher_for_vm.publish(&ctx, event);
        })
        .await
        .expect("spawn_blocking publisher call should not panic");

        assert!(combined_publisher.shutdown().await.is_ok());
    }

    #[test]
    fn test_event_message_omits_event_data_from_queue_payload() {
        let event = Event::new(
            Uuid::now_v7(),
            Uuid::now_v7(),
            "test_event".to_string(),
            crate::val!({
                "large": "payload",
                "nested": {
                    "ok": true,
                    "count": 3,
                },
            }),
        );
        let ctx = ExecutionContext::new(
            Uuid::now_v7(),
            Uuid::now_v7(),
            4,
            Some(Uuid::now_v7()),
            Some(Uuid::now_v7()),
            Some(Uuid::now_v7()),
            Some(Uuid::now_v7()),
        );
        let message: Message = EventMessage {
            id: event.event_id,
            head: AHashMap::new(),
            body: EventMessageBody {
                event,
                execution_context: ctx,
            },
        }
        .into();

        let event_val = message.body.get("event").expect("event envelope");
        assert!(event_val.get("event_id").is_some());
        assert!(event_val.get("event_data").is_none());
    }

    #[test]
    fn test_secret_value_hashes_survive_the_queue_but_values_do_not() {
        let secret = "request-secret-value";
        let event = Event::new(
            Uuid::now_v7(),
            Uuid::now_v7(),
            "hot:call".to_string(),
            crate::val!({"caller": {"auth": {"key": secret}}}),
        );
        let mut ctx = ExecutionContext::new(
            Uuid::now_v7(),
            Uuid::now_v7(),
            4,
            Some(Uuid::now_v7()),
            Some(Uuid::now_v7()),
            Some(Uuid::now_v7()),
            Some(Uuid::now_v7()),
        );
        let hash = crate::lang::masking::value_hash(&Val::from(secret));
        ctx.secret_value_hashes.insert(hash);
        // One with the high bit set too, since these travel as an i64.
        ctx.secret_value_hashes.insert(u64::MAX - 1);
        ctx.secret_values.register(&Val::from(secret));
        let message: Message = EventMessage {
            id: event.event_id,
            head: AHashMap::new(),
            body: EventMessageBody {
                event,
                execution_context: ctx,
            },
        }
        .into();

        assert!(!format!("{:?}", message.body).contains(secret));
        let parsed = EventMessage::try_from(message).unwrap();
        assert!(
            parsed
                .body
                .execution_context
                .secret_value_hashes
                .contains(&hash)
        );
        assert!(
            parsed
                .body
                .execution_context
                .secret_value_hashes
                .contains(&(u64::MAX - 1))
        );
    }

    #[test]
    fn test_webhook_url_hints_survive_thin_message_without_request_payload() {
        let raw = "https://hooks.example.test/webhook/svc/path/abcdef123456?x=1";
        let request = crate::val!({
            "original-url": raw,
            "headers": {"authorization": "Bearer secret-credential"},
            "body": "private-request-body",
            "auth": {"type": "api-key"}
        });
        let data = crate::val!({
            "fn": "::durable/handler",
            "args": Val::vec(vec![Val::Null, request.clone()]),
            "caller": request
        });
        let event = Event::new(
            Uuid::now_v7(),
            Uuid::now_v7(),
            "hot:call".into(),
            data.clone(),
        );
        let context = ExecutionContext::new(
            Uuid::now_v7(),
            event.stream_id,
            4,
            Some(event.env_id),
            None,
            None,
            None,
        );
        let message: Message = EventMessage {
            id: event.event_id,
            head: AHashMap::new(),
            body: EventMessageBody {
                event,
                execution_context: context,
            },
        }
        .into();
        assert!(
            message
                .body
                .get("event")
                .unwrap()
                .get("event_data")
                .is_none()
        );
        let serialized = message.body.pretty_print();
        assert!(!serialized.contains("secret-credential"));
        assert!(!serialized.contains("private-request-body"));
        assert!(!serialized.contains("::durable/handler"));
        assert!(!serialized.contains("api-key"));

        let parsed = EventMessage::try_from(message).unwrap();
        let mut durable = crate::webhook_url::redact_event_data_original_urls(&data);
        assert!(!durable.pretty_print().contains("abcdef123456"));
        crate::webhook_url::restore_event_data_original_urls(
            &mut durable,
            &parsed.body.event.event_data,
        );
        assert_eq!(durable, data);
    }

    #[test]
    fn test_thin_event_message_roundtrip_uses_placeholder_data() {
        let event_id = Uuid::now_v7();
        let env_id = Uuid::now_v7();
        let stream_id = Uuid::now_v7();
        let run_id = Uuid::now_v7();
        let message = Message {
            id: event_id,
            head: crate::val!({
                "__type": "EventMessage",
                "head": {},
            }),
            body: crate::val!({
                "event": {
                    "event_id": event_id.to_string(),
                    "env_id": env_id.to_string(),
                    "stream_id": stream_id.to_string(),
                    "event_type": "test_event",
                    "event_time": chrono::Utc::now().to_rfc3339(),
                },
                "execution_context": {
                    "run_id": run_id.to_string(),
                    "stream_id": stream_id.to_string(),
                    "run_type_id": 4,
                    "env_id": env_id.to_string(),
                    "retry_attempt": 0,
                },
            }),
        };

        let parsed: EventMessage = message.try_into().unwrap();

        assert_eq!(parsed.body.event.event_id, event_id);
        assert_eq!(parsed.body.event.env_id, env_id);
        assert_eq!(parsed.body.event.event_type, "test_event");
        assert_eq!(
            parsed.body.event.event_data.get_str("event_id"),
            event_id.to_string()
        );
    }

    #[test]
    fn test_alert_delivery_message_roundtrip() {
        let original = AlertDeliveryMessage {
            id: Uuid::now_v7(),
            head: AHashMap::new(),
            body: AlertDeliveryMessageBody {
                alert_delivery_id: Uuid::now_v7(),
                alert_id: Uuid::now_v7(),
                destination_type: "email".to_string(),
            },
        };

        let original_id = original.id;
        let original_delivery_id = original.body.alert_delivery_id;
        let original_alert_id = original.body.alert_id;

        // Convert to Message
        let message: Message = original.into();

        // Verify type discriminator
        assert_eq!(message.head.get_str("__type"), "AlertDeliveryMessage");

        // Convert back
        let restored: AlertDeliveryMessage = message.try_into().unwrap();

        assert_eq!(restored.id, original_id);
        assert_eq!(restored.body.alert_delivery_id, original_delivery_id);
        assert_eq!(restored.body.alert_id, original_alert_id);
        assert_eq!(restored.body.destination_type, "email");
    }

    #[test]
    fn test_alert_delivery_message_with_headers() {
        let mut head = AHashMap::new();
        head.insert("org_id".to_string(), "test-org".to_string());
        head.insert("env_id".to_string(), "test-env".to_string());

        let original = AlertDeliveryMessage {
            id: Uuid::now_v7(),
            head,
            body: AlertDeliveryMessageBody {
                alert_delivery_id: Uuid::now_v7(),
                alert_id: Uuid::now_v7(),
                destination_type: "slack".to_string(),
            },
        };

        let message: Message = original.into();
        let restored: AlertDeliveryMessage = message.try_into().unwrap();

        assert_eq!(restored.head.get("org_id").unwrap(), "test-org");
        assert_eq!(restored.head.get("env_id").unwrap(), "test-env");
        assert_eq!(restored.body.destination_type, "slack");
    }

    #[test]
    fn test_alert_delivery_message_wrong_type_fails() {
        // Create a message with the wrong __type
        let head = crate::val!({
            "__type": "EventMessage"
        });
        let msg = Message {
            id: Uuid::now_v7(),
            head,
            body: crate::val!({}),
        };

        let result: Result<AlertDeliveryMessage, String> = msg.try_into();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .contains("Expected AlertDeliveryMessage")
        );
    }

    #[test]
    fn test_email_message_roundtrip() {
        let original = EmailMessage {
            id: Uuid::now_v7(),
            head: AHashMap::new(),
            body: EmailMessageBody {
                email_queue_id: Uuid::now_v7(),
                to_address: "user@example.com".to_string(),
                subject: "Test Subject".to_string(),
                html_body: Some("<p>Hello</p>".to_string()),
                text_body: Some("Hello".to_string()),
                from_address: "Hot Dev <hi@notifications.hot.dev>".to_string(),
            },
        };

        let original_id = original.id;
        let original_queue_id = original.body.email_queue_id;

        // Convert to Message
        let message: Message = original.into();

        // Verify type discriminator
        assert_eq!(message.head.get_str("__type"), "EmailMessage");

        // Convert back
        let restored: EmailMessage = message.try_into().unwrap();

        assert_eq!(restored.id, original_id);
        assert_eq!(restored.body.email_queue_id, original_queue_id);
        assert_eq!(restored.body.to_address, "user@example.com");
        assert_eq!(restored.body.subject, "Test Subject");
        assert_eq!(restored.body.html_body, Some("<p>Hello</p>".to_string()));
        assert_eq!(restored.body.text_body, Some("Hello".to_string()));
        assert_eq!(
            restored.body.from_address,
            "Hot Dev <hi@notifications.hot.dev>"
        );
    }

    #[test]
    fn test_email_message_with_no_body_content() {
        let original = EmailMessage {
            id: Uuid::now_v7(),
            head: AHashMap::new(),
            body: EmailMessageBody {
                email_queue_id: Uuid::now_v7(),
                to_address: "user@example.com".to_string(),
                subject: "No Body".to_string(),
                html_body: None,
                text_body: None,
                from_address: "test@example.com".to_string(),
            },
        };

        let message: Message = original.into();
        let restored: EmailMessage = message.try_into().unwrap();

        // None values become empty strings in Val, then back to None
        assert_eq!(restored.body.html_body, None);
        assert_eq!(restored.body.text_body, None);
    }

    #[test]
    fn test_email_message_wrong_type_fails() {
        let head = crate::val!({
            "__type": "DeploymentMessage"
        });
        let msg = Message {
            id: Uuid::now_v7(),
            head,
            body: crate::val!({}),
        };

        let result: Result<EmailMessage, String> = msg.try_into();
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Expected EmailMessage"));
    }
}
