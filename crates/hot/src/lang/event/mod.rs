use crate::val::Val;
use ahash::AHashSet;
use chrono::{DateTime, Utc};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use uuid::Uuid;

pub mod database;
pub mod queue;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Event {
    pub event_id: Uuid,
    pub env_id: Uuid,
    pub stream_id: Uuid,
    pub event_type: String,
    pub event_data: Val,
    pub event_time: DateTime<Utc>,
    /// Optional target project for routing (used as tie-breaker when multiple builds have same function)
    /// Propagated from originating run's project context
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_project_id: Option<Uuid>,
    /// Target project name (for logging/debugging)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_project_name: Option<String>,
}

impl Event {
    pub fn new(env_id: Uuid, stream_id: Uuid, event_type: String, event_data: Val) -> Self {
        Self {
            event_id: Uuid::now_v7(),
            env_id,
            stream_id,
            event_type,
            event_data,
            event_time: Utc::now(),
            target_project_id: None,
            target_project_name: None,
        }
    }

    /// Create a new event with target project context (for routing)
    pub fn new_with_project(
        env_id: Uuid,
        stream_id: Uuid,
        event_type: String,
        event_data: Val,
        target_project_id: Option<Uuid>,
        target_project_name: Option<String>,
    ) -> Self {
        Self {
            event_id: Uuid::now_v7(),
            env_id,
            stream_id,
            event_type,
            event_data,
            event_time: Utc::now(),
            target_project_id,
            target_project_name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct QueueExecutionTiming {
    pub backend: String,
    pub enqueued_at: Option<DateTime<Utc>>,
    pub claimed_at: DateTime<Utc>,
    pub queue_wait_us: u64,
    #[serde(default)]
    pub redelivered: bool,
    /// Captured immediately before dispatching this particular handler.
    /// Older serialized queue messages fall back to claimed_at.
    #[serde(default)]
    pub handler_dispatched_at: Option<DateTime<Utc>>,
    /// Points inside the claim-to-start window, for splitting it by stage.
    #[serde(default)]
    pub stages: QueueStageTiming,
}

/// Where a delivery's time went between its claim and its run's start. Every
/// field is optional: a stage the worker did not stamp is left out of the
/// run's timing, and older serialized contexts read as all-empty.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct QueueStageTiming {
    /// The part of `queue_wait_us` spent in this worker's prefetch buffer
    /// after the backend delivered the item (Redis only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefetch_wait_us: Option<u64>,
    /// When an executor began processing the delivery: after the hand-off
    /// from the claimer, the pickup check and any crash-quarantine wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor_started_at: Option<DateTime<Utc>>,
    /// When the event had been loaded from the database and admitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hydrated_at: Option<DateTime<Utc>>,
    /// How long this handler waited for a blocking execution slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocking_slot_wait_us: Option<u64>,
    /// When the handler's setup was complete and its code was handed to a VM
    /// thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_scheduled_at: Option<DateTime<Utc>>,
}

/// What cut a run's wait short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutOff {
    /// Its worker cancelled the run.
    Cancelled,
    /// The run reached its deadline.
    TimedOut,
}

/// When an execution must end. It also notes the first wait cut short there
/// or by a cancel: what the program computes after that is no result, even if
/// it handled the wait's error. Clones share the note, so the worker learns of
/// it whichever of the two reached the deadline first. Serializes as the time.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(from = "DateTime<Utc>", into = "DateTime<Utc>")]
pub struct RunDeadline {
    at: DateTime<Utc>,
    cut_off: Arc<OnceLock<CutOff>>,
}

impl RunDeadline {
    pub fn at(&self) -> DateTime<Utc> {
        self.at
    }

    /// What first cut one of the run's waits short, if anything did.
    pub fn cut_off(&self) -> Option<CutOff> {
        self.cut_off.get().copied()
    }

    /// Note that a wait was cut short. The first note stands.
    pub fn note_cut_off(&self, by: CutOff) {
        let _ = self.cut_off.set(by);
    }
}

impl From<DateTime<Utc>> for RunDeadline {
    fn from(at: DateTime<Utc>) -> Self {
        Self {
            at,
            cut_off: Arc::default(),
        }
    }
}

impl From<RunDeadline> for DateTime<Utc> {
    fn from(deadline: RunDeadline) -> Self {
        deadline.at
    }
}

impl PartialEq for RunDeadline {
    fn eq(&self, other: &Self) -> bool {
        self.at == other.at
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExecutionContext {
    pub env_id: Option<Uuid>,
    pub env_name: Option<String>,
    pub user_id: Option<Uuid>,
    pub org_id: Option<Uuid>,
    pub org_slug: Option<String>,
    pub run_id: Uuid,
    pub stream_id: Uuid,
    pub run_type_id: i16,
    pub build_id: Option<Uuid>,
    pub build_hash: Option<String>,
    pub project_id: Option<Uuid>,
    pub project_name: Option<String>,
    pub event_id: Option<Uuid>,
    pub origin_run_id: Option<Uuid>,
    // Retry state. Hot's retry decision reads handler/schedule meta itself;
    // the worker copies the policy here for the run to read through `info()`.
    #[serde(default)]
    pub retry_attempt: i16,
    /// Retries Hot makes if this run fails (0 = no retries)
    #[serde(default)]
    pub max_retries: i16,
    /// Base delay between those retries in milliseconds (0 = no retries)
    #[serde(default)]
    pub retry_delay_ms: i32,
    /// Context keys that are secrets (should be masked in call return values)
    #[serde(default)]
    pub secret_keys: AHashSet<String>,
    /// Secret value hashes that should be masked in call logs
    /// Populated when ctx/get returns a secret value
    /// We store hashes (u64) for efficient comparison and to handle any Val type
    #[serde(default)]
    pub secret_value_hashes: AHashSet<u64>,
    /// Secret values this run registered, for masking inside strings. Shared
    /// by every clone of this context and never serialized: a queue message
    /// carries the hashes above, not the values.
    #[serde(skip)]
    pub secret_values: crate::lang::masking::SecretValues,
    /// Access log ID from the API request that triggered this execution.
    /// Propagated from access_log_middleware → event → execution context → run.
    #[serde(default)]
    pub access_id: Option<Uuid>,
    /// Qualified agent type name (e.g. "::acme::support/SupportAgent") when the
    /// handler belongs to an agent via `meta {agent: "TypeName"}`.
    #[serde(default)]
    pub agent_type: Option<String>,
    /// The event handler (`ns/var`) a run executes, for its row. Queued events
    /// don't carry it: what a run sends is published with the run's context,
    /// and belongs to whichever handlers take the event. A retry names its
    /// handler in the message head ([`EventMessage::retried_handler`]).
    #[serde(default)]
    pub event_handler_fn: Option<String>,
    /// Queue timestamps captured by the worker before tenant hydration and
    /// propagated to run:start for phase-level observability.
    #[serde(default)]
    pub queue_timing: Option<QueueExecutionTiming>,
    /// Wall-clock deadline for the current execution. Native operations that
    /// wait on child work use this to leave time for the parent to unwind and
    /// persist its terminal state before the worker hard timeout.
    #[serde(default)]
    pub deadline_at: Option<RunDeadline>,
    /// Whether this run records call traces (`call:start`/`call:stop`). The
    /// worker sets it from the org's `call_tracing` feature before the run
    /// executes; run lifecycle events are recorded either way.
    #[serde(default = "default_trace_calls")]
    pub trace_calls: bool,
}

fn default_trace_calls() -> bool {
    true
}

impl ExecutionContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        run_id: Uuid,
        stream_id: Uuid,
        run_type_id: i16,
        env_id: Option<Uuid>,
        user_id: Option<Uuid>,
        org_id: Option<Uuid>,
        build_id: Option<Uuid>,
    ) -> Self {
        Self {
            env_id,
            env_name: None,
            user_id,
            org_id,
            org_slug: None,
            run_id,
            stream_id,
            run_type_id,
            build_id,
            build_hash: None,
            project_id: None,
            project_name: None,
            event_id: None,
            origin_run_id: None,
            retry_attempt: 0,
            max_retries: 0,
            retry_delay_ms: 0,
            secret_keys: AHashSet::new(),
            secret_value_hashes: AHashSet::new(),
            secret_values: Default::default(),
            access_id: None,
            agent_type: None,
            event_handler_fn: None,
            queue_timing: None,
            deadline_at: None,
            trace_calls: true,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_event_and_origin(
        run_id: Uuid,
        stream_id: Uuid,
        run_type_id: i16,
        env_id: Option<Uuid>,
        user_id: Option<Uuid>,
        org_id: Option<Uuid>,
        build_id: Option<Uuid>,
        event_id: Option<Uuid>,
        origin_run_id: Option<Uuid>,
    ) -> Self {
        Self {
            env_id,
            env_name: None,
            user_id,
            org_id,
            org_slug: None,
            run_id,
            stream_id,
            run_type_id,
            build_id,
            build_hash: None,
            project_id: None,
            project_name: None,
            event_id,
            origin_run_id,
            retry_attempt: 0,
            max_retries: 0,
            retry_delay_ms: 0,
            secret_keys: AHashSet::new(),
            secret_value_hashes: AHashSet::new(),
            secret_values: Default::default(),
            access_id: None,
            agent_type: None,
            event_handler_fn: None,
            queue_timing: None,
            deadline_at: None,
            trace_calls: true,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_full(
        run_id: Uuid,
        stream_id: Uuid,
        run_type_id: i16,
        env_id: Option<Uuid>,
        env_name: Option<String>,
        user_id: Option<Uuid>,
        org_id: Option<Uuid>,
        build_id: Option<Uuid>,
        build_hash: Option<String>,
        project_id: Option<Uuid>,
        project_name: Option<String>,
        event_id: Option<Uuid>,
        origin_run_id: Option<Uuid>,
    ) -> Self {
        Self {
            env_id,
            env_name,
            user_id,
            org_id,
            org_slug: None,
            run_id,
            stream_id,
            run_type_id,
            build_id,
            build_hash,
            project_id,
            project_name,
            event_id,
            origin_run_id,
            retry_attempt: 0,
            max_retries: 0,
            retry_delay_ms: 0,
            secret_keys: AHashSet::new(),
            secret_value_hashes: AHashSet::new(),
            secret_values: Default::default(),
            access_id: None,
            agent_type: None,
            event_handler_fn: None,
            queue_timing: None,
            deadline_at: None,
            trace_calls: true,
        }
    }

    pub fn minimal(run_id: Uuid, stream_id: Uuid, run_type_id: i16) -> Self {
        Self {
            env_id: None,
            env_name: None,
            user_id: None,
            org_id: None,
            org_slug: None,
            run_id,
            stream_id,
            run_type_id,
            build_id: None,
            build_hash: None,
            project_id: None,
            project_name: None,
            event_id: None,
            origin_run_id: None,
            retry_attempt: 0,
            max_retries: 0,
            retry_delay_ms: 0,
            secret_keys: AHashSet::new(),
            secret_value_hashes: AHashSet::new(),
            secret_values: Default::default(),
            access_id: None,
            agent_type: None,
            event_handler_fn: None,
            queue_timing: None,
            deadline_at: None,
            trace_calls: true,
        }
    }

    /// Helper to set secret keys for masking ctx/get return values
    pub fn with_secret_keys(mut self, secret_keys: AHashSet<String>) -> Self {
        self.secret_keys = secret_keys;
        self
    }

    /// Helper to set project information after construction
    pub fn with_project(mut self, project_id: Option<Uuid>, project_name: Option<String>) -> Self {
        self.project_id = project_id;
        self.project_name = project_name;
        self
    }

    /// Helper to set build hash after construction
    pub fn with_build_hash(mut self, build_hash: Option<String>) -> Self {
        self.build_hash = build_hash;
        self
    }

    /// Helper to set environment name after construction
    pub fn with_env_name(mut self, env_name: Option<String>) -> Self {
        self.env_name = env_name;
        self
    }

    /// Helper to set organization slug after construction
    pub fn with_org_slug(mut self, org_slug: Option<String>) -> Self {
        self.org_slug = org_slug;
        self
    }

    /// Helper to set retry attempt after construction (for retries)
    pub fn with_retry_attempt(mut self, retry_attempt: i16) -> Self {
        self.retry_attempt = retry_attempt;
        self
    }

    /// The context of an event this run sends. It's a new event, so its
    /// handlers count their own attempts and retries: this run's would leave a
    /// handler woken by a last attempt with no retries. The rest, lineage
    /// included, is this run's.
    pub fn for_sent_event(&self) -> Self {
        Self {
            retry_attempt: 0,
            max_retries: 0,
            retry_delay_ms: 0,
            ..self.clone()
        }
    }

    /// Helper to set the retry policy Hot applies if this run fails. A policy
    /// that makes no retries has no delay, whatever its meta says.
    pub fn with_retry_config(mut self, retry: &crate::env::retry::RetryConfig) -> Self {
        self.max_retries = retry.max_retries;
        self.retry_delay_ms = if retry.is_enabled() {
            retry.delay_ms
        } else {
            0
        };
        self
    }

    /// Helper to set access_id after construction (for API request attribution)
    pub fn with_access_id(mut self, access_id: Option<Uuid>) -> Self {
        self.access_id = access_id;
        self
    }

    /// Helper to set agent_type after construction (for agent handler runs)
    pub fn with_agent_type(mut self, agent_type: Option<String>) -> Self {
        self.agent_type = agent_type;
        self
    }

    /// Helper to name the event handler a run executes
    pub fn with_event_handler_fn(mut self, event_handler_fn: String) -> Self {
        self.event_handler_fn = Some(event_handler_fn);
        self
    }

    pub fn with_queue_timing(mut self, queue_timing: QueueExecutionTiming) -> Self {
        self.queue_timing = Some(queue_timing);
        self
    }

    pub fn with_trace_calls(mut self, trace_calls: bool) -> Self {
        self.trace_calls = trace_calls;
        self
    }

    pub fn with_deadline(mut self, deadline_at: Option<DateTime<Utc>>) -> Self {
        self.deadline_at = deadline_at.map(RunDeadline::from);
        self
    }

    /// Cap a child wait to this execution's remaining budget after reserving
    /// time for cancellation, run finalization, and queue acknowledgement.
    pub fn cap_wait_to_deadline(
        &self,
        requested: std::time::Duration,
        reserve: std::time::Duration,
    ) -> Option<std::time::Duration> {
        let Some(deadline) = &self.deadline_at else {
            return Some(requested);
        };
        let remaining = (deadline.at() - Utc::now()).to_std().unwrap_or_default();
        let available = remaining.saturating_sub(reserve);
        if available.is_zero() {
            None
        } else {
            Some(requested.min(available))
        }
    }
}

pub trait EventPublisher: Send + Sync {
    fn publish(&self, ctx: &ExecutionContext, event: Event);

    /// Publish an event, and report whether it was stored. A publisher that
    /// can't tell reports success, as [`Self::publish`] gives no answer.
    fn publish_checked(&self, ctx: &ExecutionContext, event: Event) -> Result<(), String> {
        self.publish(ctx, event);
        Ok(())
    }

    fn shutdown(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

// Re-export the publisher implementations
pub use database::DatabaseEventPublisher;
pub use queue::{
    DeploymentMessage, DeploymentMessageBody, EventMessage, EventMessageBody, MAY_REPEAT_HEAD,
    MaintenanceMessage, MaintenanceMessageBody, QueueAndDatabaseEventPublisher,
    QueueEventPublisher, RETRIED_HANDLER_HEAD, enqueue_deployment_or_mark_failed,
    enqueue_redeploy_for_project_reactivation, mark_message_may_repeat,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_wait_is_capped_before_parent_deadline() {
        let context = ExecutionContext::minimal(Uuid::now_v7(), Uuid::now_v7(), 1)
            .with_deadline(Some(Utc::now() + chrono::Duration::seconds(5)));
        let capped = context
            .cap_wait_to_deadline(
                std::time::Duration::from_secs(30),
                std::time::Duration::from_secs(1),
            )
            .expect("deadline should have usable budget");
        assert!(capped >= std::time::Duration::from_secs(3));
        assert!(capped <= std::time::Duration::from_secs(4));
    }

    #[test]
    fn child_wait_rejects_exhausted_parent_budget() {
        let context = ExecutionContext::minimal(Uuid::now_v7(), Uuid::now_v7(), 1)
            .with_deadline(Some(Utc::now() + chrono::Duration::milliseconds(50)));
        assert!(
            context
                .cap_wait_to_deadline(
                    std::time::Duration::from_secs(1),
                    std::time::Duration::from_millis(100),
                )
                .is_none()
        );
    }

    #[test]
    fn old_execution_context_payloads_default_to_no_deadline() {
        let context = ExecutionContext::minimal(Uuid::now_v7(), Uuid::now_v7(), 1);
        let mut json = serde_json::to_value(&context).unwrap();
        json.as_object_mut().unwrap().remove("deadline_at");
        let decoded: ExecutionContext = serde_json::from_value(json).unwrap();
        assert!(decoded.deadline_at.is_none());
    }
}
