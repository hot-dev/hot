use ahash::AHashMap;
use futures::future::join_all;
use hot::data::msg::Message;
use hot::data::serialization::Serialization;
use hot::lang::event::EventMessage;
use hot::queue::{
    ConsumerLifecycle, ProcessingQueue, ProcessingQueueLease, Queue, QueueInfrastructureError,
    QueueType, RecoveredQueueMessage, streams::PRESERVE_DELIVERY_COUNT_TOKEN,
};
use hot::val;
use hot::val::Val;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, OnceLock, RwLock};
use tokio::sync::{Mutex, Semaphore, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

/// Context from `hot/ctx.hot` for dev mode. Keys set there with `set-secret`
/// are listed under [`hot::lang::hot::ctx::LOADED_SECRET_KEYS`]; runs mask
/// their values.
pub type DevContextStorage = Arc<RwLock<Option<AHashMap<String, hot::val::Val>>>>;

/// Copy `dev_ctx` into a run's context `storage`, and record the hashes of the
/// values `hot/ctx.hot` set with `set-secret`, so call records and logs mask
/// them as they mask declared secrets.
fn merge_dev_context(
    dev_ctx: &AHashMap<String, Val>,
    storage: &mut AHashMap<String, Val>,
    secret_values: &hot::lang::masking::SecretValues,
) {
    let secret_keys = dev_ctx.get(hot::lang::hot::ctx::LOADED_SECRET_KEYS);
    for (key, val) in dev_ctx.iter() {
        if key == hot::lang::hot::ctx::LOADED_SECRET_KEYS {
            continue;
        }
        storage.insert(key.clone(), val.clone());
    }
    if let Some(Val::Vec(secret_keys)) = secret_keys {
        for key in secret_keys.iter() {
            if let Val::Str(key) = key
                && let Some(value) = dev_ctx.get(&**key)
            {
                secret_values.register(value);
            }
        }
    }
}
type WorkerError = Box<dyn std::error::Error + Send + Sync>;

enum ClaimedWorkerQueue {
    Request(ProcessingQueueLease<Message>),
    Event(ProcessingQueueLease<Message>),
    Alert(ProcessingQueueLease<Message>),
    Email(ProcessingQueueLease<Message>),
}

impl ClaimedWorkerQueue {
    fn into_lease(self) -> ProcessingQueueLease<Message> {
        let (Self::Request(lease) | Self::Event(lease) | Self::Alert(lease) | Self::Email(lease)) =
            self;
        lease
    }
}

const WORKER_SHUTDOWN_DRAIN_SECONDS: u64 = 30;
const LOCAL_DEV_WORKER_SHUTDOWN_DRAIN_SECONDS: u64 = 5;
const WORKER_HANDOFF_WAIT_LOG_MS: u64 = 100;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct TenantStoreKey {
    org_id: Uuid,
    env_id: Uuid,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct TenantContextKey {
    org_id: Uuid,
    env_id: Uuid,
    project_id: Uuid,
}

#[derive(Clone)]
struct CachedTenantContext {
    values: AHashMap<String, Val>,
    loaded_at: std::time::Instant,
}

#[derive(Clone)]
struct CachedTenantStore {
    store: Arc<dyn hot::store::Store>,
    last_used: std::time::Instant,
}

/// Worker-lifetime clients and strictly tenant-keyed execution state.
///
/// File storage is safe to share because every operation requires a
/// `FileStorageContext` and both local/S3 paths include org_id + env_id.
/// Stores embed tenant identity, so they are cached under that exact UUID
/// scope. Decrypted context is even narrower and also includes project_id.
struct WorkerExecutionServices {
    db: Arc<DatabasePool>,
    file_storage: Option<Arc<dyn hot::file_storage::FileStorage>>,
    embedding_provider: Option<Arc<dyn hot::store::embedding::EmbeddingProvider>>,
    run_slots: Option<hot::run_slots::RunSlots>,
    stores: Mutex<AHashMap<TenantStoreKey, CachedTenantStore>>,
    contexts: Mutex<AHashMap<TenantContextKey, CachedTenantContext>>,
    context_ttl: std::time::Duration,
    cache_max_entries: usize,
}

impl WorkerExecutionServices {
    async fn new(db: Arc<DatabasePool>, conf: &Val) -> Self {
        let file_storage = match hot::file_storage::file_storage_from_config(conf).await {
            Ok(storage) => Some(Arc::from(storage)),
            Err(e) => {
                tracing::debug!("File storage not available for worker: {}", e);
                None
            }
        };
        let embedding_provider =
            hot::store::embedding::embedding_provider_from_config(conf).map(Arc::from);
        let context_ttl_ms = conf
            .get_int_or_default("worker.context-cache-ttl-ms", 1_000)
            .max(0) as u64;
        let cache_max_entries = conf
            .get_int_or_default("worker.tenant-service-cache-max-entries", 1_024)
            .max(0) as usize;

        Self {
            db,
            file_storage,
            embedding_provider,
            run_slots: None,
            stores: Mutex::new(AHashMap::new()),
            contexts: Mutex::new(AHashMap::new()),
            context_ttl: std::time::Duration::from_millis(context_ttl_ms),
            cache_max_entries,
        }
    }

    fn with_run_slots(mut self, run_slots: hot::run_slots::RunSlots) -> Self {
        self.run_slots = Some(run_slots);
        self
    }

    async fn store_for(
        &self,
        conf: &Val,
        org_id: Uuid,
        env_id: Uuid,
    ) -> Option<Arc<dyn hot::store::Store>> {
        let key = TenantStoreKey { org_id, env_id };
        {
            let mut stores = self.stores.lock().await;
            if let Some(cached) = stores.get_mut(&key) {
                cached.last_used = std::time::Instant::now();
                return Some(Arc::clone(&cached.store));
            }
        }

        let store = match hot::store::store_from_config_with_db(
            conf,
            Some(Arc::new(
                self.db
                    .with_scope(DatabaseScope::Environment { org_id, env_id }),
            )),
            Some(org_id),
            Some(env_id),
        )
        .await
        {
            Ok(store) => Arc::from(store),
            Err(e) => {
                tracing::debug!(
                    org_id = %org_id,
                    env_id = %env_id,
                    "Store not available for tenant-scoped event handler: {}",
                    e
                );
                return None;
            }
        };

        // A concurrent miss may have initialized the same tenant. Reuse the
        // first inserted instance; UUID-keyed scopes can never cross tenants.
        if self.cache_max_entries == 0 {
            return Some(store);
        }

        let mut stores = self.stores.lock().await;
        if let Some(cached) = stores.get_mut(&key) {
            cached.last_used = std::time::Instant::now();
            return Some(Arc::clone(&cached.store));
        }
        Self::evict_oldest_store_if_full(&mut stores, self.cache_max_entries);
        stores.insert(
            key,
            CachedTenantStore {
                store: Arc::clone(&store),
                last_used: std::time::Instant::now(),
            },
        );
        Some(store)
    }

    /// The context variables a run of this project sees: the environment's,
    /// overridden by the project's. An environment with none configured
    /// yields an empty map. A failure to read or decrypt them is an error,
    /// never a partial map: a run started without its configuration and
    /// secrets would act on nulls. Only a complete load is cached.
    async fn context_for(
        &self,
        encryption: &ContextEncryption,
        key: TenantContextKey,
    ) -> Result<AHashMap<String, Val>, ContextLoadError> {
        {
            let mut contexts = self.contexts.lock().await;
            if self.context_ttl.is_zero() {
                // Drop decrypted values immediately when caching is disabled.
                contexts.clear();
            } else {
                Self::purge_expired_contexts(&mut contexts, self.context_ttl);
                if let Some(cached) = contexts.get(&key) {
                    return Ok(cached.values.clone());
                }
            }
        }

        let db = self.db.with_scope(DatabaseScope::Environment {
            org_id: key.org_id,
            env_id: key.env_id,
        });

        let (env_vars, project_vars) =
            Context::get_by_env_and_project(&db, &key.env_id, &key.project_id)
                .await
                .map_err(|e| {
                    tracing::warn!(
                        org_id = %key.org_id,
                        env_id = %key.env_id,
                        project_id = %key.project_id,
                        "Failed to load environment/project context variables: {}",
                        e
                    );
                    ContextLoadError::from_read("environment/project", &e)
                })?;
        let decrypt = |context_vars: Vec<Context>| {
            context_vars
                .into_iter()
                .filter(|value| value.active)
                .map(|context_var| {
                    let value = context_var
                        .get_decrypted_value(encryption, &key.org_id)
                        .map_err(|e| e.to_string());
                    (context_var.key, value)
                })
                .collect::<Vec<_>>()
        };
        let values =
            merge_context_values(decrypt(env_vars), decrypt(project_vars)).inspect_err(|e| {
                tracing::warn!(
                    org_id = %key.org_id,
                    env_id = %key.env_id,
                    project_id = %key.project_id,
                    "Failed to decrypt context variables: {}",
                    e
                );
            })?;

        if !self.context_ttl.is_zero() && self.cache_max_entries > 0 {
            let mut contexts = self.contexts.lock().await;
            Self::purge_expired_contexts(&mut contexts, self.context_ttl);
            Self::evict_oldest_context_if_full(&mut contexts, self.cache_max_entries);
            contexts.insert(
                key,
                CachedTenantContext {
                    values: values.clone(),
                    loaded_at: std::time::Instant::now(),
                },
            );
        }

        Ok(values)
    }

    fn evict_oldest_store_if_full(
        stores: &mut AHashMap<TenantStoreKey, CachedTenantStore>,
        max_entries: usize,
    ) {
        if stores.len() < max_entries {
            return;
        }
        if let Some(oldest_key) = stores
            .iter()
            .min_by_key(|(_, value)| value.last_used)
            .map(|(key, _)| *key)
        {
            stores.remove(&oldest_key);
        }
    }

    fn evict_oldest_context_if_full(
        contexts: &mut AHashMap<TenantContextKey, CachedTenantContext>,
        max_entries: usize,
    ) {
        if contexts.len() < max_entries {
            return;
        }
        if let Some(oldest_key) = contexts
            .iter()
            .min_by_key(|(_, value)| value.loaded_at)
            .map(|(key, _)| *key)
        {
            contexts.remove(&oldest_key);
        }
    }

    fn purge_expired_contexts(
        contexts: &mut AHashMap<TenantContextKey, CachedTenantContext>,
        ttl: std::time::Duration,
    ) {
        contexts.retain(|_, value| value.loaded_at.elapsed() < ttl);
    }
}

/// Starts a handler error for context variables the database could not
/// serve. The event executor matches on the token to leave the event for an
/// infrastructure retry (see `should_retry_context_load`).
const CONTEXT_LOAD_UNAVAILABLE_ERROR: &str =
    "[context-load-unavailable] Cannot load the run's context variables";

/// Starts a handler error for context variables that are stored but can't be
/// read. The event executor matches on the token to fail the run at once
/// (see `is_permanent_setup_failure`).
const CONTEXT_UNREADABLE_ERROR: &str =
    "[context-unreadable] Cannot read the run's context variables";

/// Why a run's context variables could not be loaded. Either way the run
/// does not start.
#[derive(Debug, PartialEq)]
enum ContextLoadError {
    /// The database could not be read: a later delivery may succeed.
    Unavailable(String),
    /// A stored value can't be decoded or decrypted: every delivery fails
    /// the same way until the variable is set again.
    Unreadable(String),
}

impl ContextLoadError {
    fn from_read(scope: &str, error: &hot::db::context::ContextError) -> Self {
        let reason = format!("{scope} context: {error}");
        match error {
            // The rows arrived but don't decode: reading them again won't help.
            hot::db::context::ContextError::Database(
                sqlx::Error::ColumnDecode { .. }
                | sqlx::Error::Decode(_)
                | sqlx::Error::ColumnNotFound(_)
                | sqlx::Error::TypeNotFound { .. },
            ) => Self::Unreadable(reason),
            _ => Self::Unavailable(reason),
        }
    }
}

impl std::fmt::Display for ContextLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(reason) => write!(f, "{CONTEXT_LOAD_UNAVAILABLE_ERROR}: {reason}"),
            Self::Unreadable(reason) => write!(f, "{CONTEXT_UNREADABLE_ERROR}: {reason}"),
        }
    }
}

/// Merge decrypted environment and project context variables, each a key
/// with its value or the reason it can't be decrypted. A project variable
/// overrides the environment's of the same key, readable or not. Any
/// variable left undecryptable fails the load: the run would see null for it.
fn merge_context_values(
    env_vars: Vec<(String, Result<Val, String>)>,
    project_vars: Vec<(String, Result<Val, String>)>,
) -> Result<AHashMap<String, Val>, ContextLoadError> {
    let mut values = AHashMap::new();
    let mut unreadable: Vec<(String, String)> = Vec::new();
    for (scope, vars) in [("environment", env_vars), ("project", project_vars)] {
        for (key, value) in vars {
            unreadable.retain(|(failed, _)| *failed != key);
            match value {
                Ok(value) => {
                    values.insert(key, value);
                }
                Err(reason) => {
                    values.remove(&key);
                    unreadable.push((
                        key.clone(),
                        format!("{scope} context variable '{key}' can't be decrypted ({reason})"),
                    ));
                }
            }
        }
    }
    if unreadable.is_empty() {
        return Ok(values);
    }
    let reasons: Vec<String> = unreadable.into_iter().map(|(_, reason)| reason).collect();
    Err(ContextLoadError::Unreadable(format!(
        "{}. Set the variable again",
        reasons.join("; ")
    )))
}

fn worker_queue_claimer_count(include_notifications: bool) -> usize {
    if include_notifications { 4 } else { 2 }
}

fn worker_handoff_capacity(worker_count: usize) -> usize {
    worker_count.max(1)
}

fn blocking_execution_capacity(worker_count: usize, configured_max: i64) -> usize {
    let workers = worker_count.max(1);
    let capacity = if configured_max < 0 {
        workers.saturating_mul(2)
    } else {
        usize::try_from(configured_max)
            .unwrap_or(usize::MAX)
            .max(workers)
    };
    // Semaphore::new panics above MAX_PERMITS, so an oversized configured
    // value must degrade to the largest legal ceiling instead of crashing
    // the worker at startup.
    capacity.min(Semaphore::MAX_PERMITS)
}

fn duration_ms(duration: std::time::Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

fn worker_shutdown_drain_timeout(is_local_dev: bool) -> tokio::time::Duration {
    tokio::time::Duration::from_secs(if is_local_dev {
        LOCAL_DEV_WORKER_SHUTDOWN_DRAIN_SECONDS
    } else {
        WORKER_SHUTDOWN_DRAIN_SECONDS
    })
}

fn worker_error(message: impl Into<String>) -> WorkerError {
    Box::new(std::io::Error::other(message.into()))
}

fn worker_infrastructure_retry_error(message: impl Into<String>, backoff_ms: u64) -> WorkerError {
    Box::new(QueueInfrastructureError::new(
        message,
        std::time::Duration::from_millis(backoff_ms),
    ))
}

/// Infrastructure-retry error for setup/admission-timeout redeliveries,
/// which opt IN to cumulative delivery counting.
///
/// These redeliveries flow through `requeue_msg_for_infrastructure_retry`,
/// which XADDs a FRESH stream entry and thereby resets the Redis delivery
/// counter — so without the opt-in a deterministically failing setup (e.g.
/// a bundle that can never finish downloading) would requeue forever. The
/// token makes the queue carry the cumulative count across requeues so
/// repeat offenders eventually reach the DLQ.
///
/// Only redeliveries after a failure that may repeat on every delivery use
/// this helper: a handler's setup failure or timeout, an exact-target event
/// with no runnable handler, and a failed app email send. Every other infrastructure retry —
/// especially the healthy running-task redelivery deferrals, which
/// legitimately requeue dozens of times while an hours-long task executes —
/// must keep the default reset behavior via
/// `worker_infrastructure_retry_error`.
fn worker_counted_redelivery_error(message: impl Into<String>, backoff_ms: u64) -> WorkerError {
    worker_infrastructure_retry_error(
        format!("{} {}", message.into(), PRESERVE_DELIVERY_COUNT_TOKEN),
        backoff_ms,
    )
}

/// Backoff before the redelivery that follows a counted attempt:
/// `base_ms`, four times longer after each attempt the message already
/// spent, up to `max_ms`.
fn growing_backoff_ms(base_ms: u64, max_ms: u64, prior_attempts: usize) -> u64 {
    let factor = 4u64.saturating_pow(prior_attempts.min(16) as u32);
    base_ms.saturating_mul(factor).min(max_ms)
}

/// First backoff for an exact-target call or schedule whose build has no
/// runnable handler here, as while its deployment is changing; it grows to
/// `EXACT_TARGET_RETRY_MAX_BACKOFF_MS`.
const EXACT_TARGET_RETRY_BACKOFF_MS: u64 = 15_000;
const EXACT_TARGET_RETRY_MAX_BACKOFF_MS: u64 = 300_000;

/// Deliveries an exact-target event gets before it is given up: the queues'
/// retry limit, which the counted redeliveries below spend.
const EXACT_TARGET_DELIVERY_ATTEMPTS: usize = 3;

/// Whether a failure of this delivery is the exact-target event's last. Only
/// the SQLite and memory queues say so themselves (`queue_last_attempt`);
/// Redis carries the count of the deliveries before this one.
fn exact_target_last_attempt(prior_attempts: usize, queue_last_attempt: bool) -> bool {
    queue_last_attempt || prior_attempts + 1 >= EXACT_TARGET_DELIVERY_ATTEMPTS
}

/// Whether a counted failure of this event delivery is the event's last, on
/// every queue: the one after it would be dead-lettered unrun. Redis never
/// says so itself (`ProcessingQueueLease::last_attempt`), so there it is the
/// count its counted redeliveries carry, as for an exact-target event. That
/// count is a lower bound (it leaves out this entry's own failed starts), so
/// on Redis a last delivery can still go unrecognized; the dead letter that
/// follows settles what it left.
fn event_last_delivery_attempt(prior_attempts: usize, queue_last_attempt: bool) -> bool {
    exact_target_last_attempt(prior_attempts, queue_last_attempt)
}

/// An exact-target call or schedule found no runnable handler for its build.
/// Its deployment may still be settling, so the event is delivered again
/// after a growing backoff, each delivery counted: only an event whose build
/// stays unavailable through them reaches the dead-letter queue.
///
/// The last of them fails as an ordinary error instead, which dead-letters
/// the event at once: a backoff there would only delay the dead letter, as
/// the delivery after it runs nothing.
fn exact_target_retry_error(
    message: impl Into<String>,
    infra_retry_backoff_ms: u64,
    prior_attempts: usize,
    queue_last_attempt: bool,
) -> WorkerError {
    if exact_target_last_attempt(prior_attempts, queue_last_attempt) {
        return Box::new(std::io::Error::other(message.into()));
    }
    worker_counted_redelivery_error(
        message,
        infra_retry_backoff_ms.max(growing_backoff_ms(
            EXACT_TARGET_RETRY_BACKOFF_MS,
            EXACT_TARGET_RETRY_MAX_BACKOFF_MS,
            prior_attempts,
        )),
    )
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

/// Pause after a panic in a worker task before it goes on, so a panic that
/// repeats cannot spin.
const WORKER_TASK_PANIC_BACKOFF: std::time::Duration = std::time::Duration::from_secs(1);

/// Panics in a row, each within `WORKER_TASK_STABLE_RUN` of its restart,
/// after which a supervised task is not restarted in place.
const WORKER_TASK_MAX_QUICK_PANICS: u32 = 5;
const WORKER_TASK_STABLE_RUN: std::time::Duration = std::time::Duration::from_secs(60);

/// Process one claimed delivery of an executor, containing a panic in it: a
/// panic that unwound the executor's task would remove the executor for the
/// life of the process, and one poison message could remove them all while
/// the process stays up consuming nothing. The delivery's lease is dropped
/// as the panic unwinds, which spends one of the message's attempts on every
/// queue backend, so a message that panics each time reaches the dead-letter
/// queue. Returns whether the delivery panicked.
async fn contain_delivery_panic(
    executor: &str,
    delivery: impl std::future::Future<Output = ()>,
) -> bool {
    use futures::FutureExt;
    let Err(panic) = std::panic::AssertUnwindSafe(delivery).catch_unwind().await else {
        return false;
    };
    error!(
        "hot.dev: WORKER {} panicked processing a delivery: {}. The delivery spent an attempt; the executor goes on",
        executor,
        panic_message(panic.as_ref())
    );
    tokio::time::sleep(WORKER_TASK_PANIC_BACKOFF).await;
    true
}

/// Notified when a supervised worker task keeps panicking: the worker then
/// drains and exits non-zero for its orchestrator to restart it.
fn worker_task_gave_up() -> &'static Arc<tokio::sync::Notify> {
    static GAVE_UP: OnceLock<Arc<tokio::sync::Notify>> = OnceLock::new();
    GAVE_UP.get_or_init(Default::default)
}

/// Spawn a long-lived worker task that is restarted when it panics. `task`
/// builds the task's future, again for each restart. A panic is logged at
/// error and the task restarts after `WORKER_TASK_PANIC_BACKOFF`; after
/// `WORKER_TASK_MAX_QUICK_PANICS` panics in a row the task stays down and
/// `gave_up` is notified.
fn spawn_supervised_worker_task<F, Fut>(
    name: String,
    gave_up: Arc<tokio::sync::Notify>,
    mut task: F,
) -> JoinHandle<Result<(), WorkerError>>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<(), WorkerError>> + Send + 'static,
{
    use futures::FutureExt;
    tokio::spawn(async move {
        let mut quick_panics = 0u32;
        loop {
            let started = tokio::time::Instant::now();
            let panic = match std::panic::AssertUnwindSafe(task()).catch_unwind().await {
                Ok(result) => return result,
                Err(panic) => panic,
            };
            quick_panics = if started.elapsed() >= WORKER_TASK_STABLE_RUN {
                1
            } else {
                quick_panics + 1
            };
            if quick_panics >= WORKER_TASK_MAX_QUICK_PANICS {
                error!(
                    "hot.dev: WORKER {} panicked {} times in a row: {}. Restarting the worker",
                    name,
                    quick_panics,
                    panic_message(panic.as_ref())
                );
                gave_up.notify_one();
                return Err(worker_error(format!("{name} kept panicking")));
            }
            error!(
                "hot.dev: WORKER {} panicked: {}. Restarting it",
                name,
                panic_message(panic.as_ref())
            );
            tokio::time::sleep(WORKER_TASK_PANIC_BACKOFF).await;
        }
    })
}

fn validate_worker_semantics_conf(conf: &Val) -> Result<(), WorkerError> {
    let event_ordering = conf.get_str_or_default("worker.event-ordering", "current");
    if event_ordering != "current" {
        return Err(worker_error(format!(
            "Unsupported worker.event-ordering '{}'; only 'current' is implemented",
            event_ordering
        )));
    }

    let handler_concurrency = conf.get_str_or_default("worker.handler-concurrency", "serial");
    if handler_concurrency != "serial" {
        return Err(worker_error(format!(
            "Unsupported worker.handler-concurrency '{}'; only 'serial' is implemented",
            handler_concurrency
        )));
    }

    Ok(())
}

fn alert_http_client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            hot::outbound::client_builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .expect("static alert HTTP client configuration should be valid")
        })
        .clone()
}

const CONSUMER_UNREGISTER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const CONSUMER_UNREGISTER_TOTAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const SHUTDOWN_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

async fn unregister_idle_consumer(queue_name: &str, queue: &ProcessingQueue<Message>) {
    let op = async {
        match queue.consumer_has_pending().await {
            Ok(false) => {
                if let Err(e) = queue.unregister_consumer().await {
                    warn!(
                        "hot.dev: WORKER failed to unregister {} consumer: {}",
                        queue_name, e
                    );
                }
            }
            Ok(true) => {
                warn!(
                    "hot.dev: WORKER leaving {} consumer registered because it still has pending messages",
                    queue_name
                );
            }
            Err(e) => {
                warn!(
                    "hot.dev: WORKER could not inspect {} consumer pending state before unregister: {}",
                    queue_name, e
                );
            }
        }
    };
    if tokio::time::timeout(CONSUMER_UNREGISTER_TIMEOUT, op)
        .await
        .is_err()
    {
        warn!(
            "hot.dev: WORKER timed out unregistering {} consumer after {}s",
            queue_name,
            CONSUMER_UNREGISTER_TIMEOUT.as_secs()
        );
    }
}

/// First wait after a failed queue claim; it doubles with every further
/// failure, up to `CLAIM_ERROR_BACKOFF_MAX`.
const CLAIM_ERROR_BACKOFF_MIN: std::time::Duration = std::time::Duration::from_millis(250);
const CLAIM_ERROR_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(4);
/// A claimer warns about failed claims at most this often.
const CLAIM_ERROR_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Wait before a claimer claims again after `consecutive_failures` (1 or
/// more) failed claims in a row.
fn claim_error_backoff(consecutive_failures: u32) -> std::time::Duration {
    let doublings = consecutive_failures.saturating_sub(1).min(16);
    CLAIM_ERROR_BACKOFF_MIN
        .saturating_mul(1 << doublings)
        .min(CLAIM_ERROR_BACKOFF_MAX)
}

/// A claimer's run of failed claims. With Redis refusing connections or
/// answering READONLY a claim fails at once, so retrying without a pause is
/// a busy loop per claimer.
#[derive(Default)]
struct ClaimErrors {
    consecutive: u32,
    last_warned: Option<std::time::Instant>,
}

impl ClaimErrors {
    /// A claim answered: the next failure starts a new run.
    fn recovered(&mut self, queue_name: &str) {
        if self.consecutive > 0 {
            info!(
                "hot.dev: WORKER {} claimer claims again after {} failed claim(s)",
                queue_name, self.consecutive
            );
            self.consecutive = 0;
        }
    }

    /// Count a failed claim and how long to wait before the next one;
    /// `warn` at most once per `CLAIM_ERROR_LOG_INTERVAL`.
    fn failed(&mut self, now: std::time::Instant) -> (std::time::Duration, bool) {
        self.consecutive = self.consecutive.saturating_add(1);
        let warn = self
            .last_warned
            .is_none_or(|at| now.saturating_duration_since(at) >= CLAIM_ERROR_LOG_INTERVAL);
        if warn {
            self.last_warned = Some(now);
        }
        (claim_error_backoff(self.consecutive), warn)
    }

    /// After a failed claim: wait out the backoff, or until shutdown begins.
    async fn pause(
        &mut self,
        queue_name: &str,
        error: &(dyn std::error::Error + Send + Sync),
        shutdown_rx: &mut watch::Receiver<bool>,
    ) {
        let (backoff, warn) = self.failed(std::time::Instant::now());
        if warn {
            warn!(
                "hot.dev: WORKER {} claimer cannot claim ({} failure(s) in a row, next try in {}ms): {}",
                queue_name,
                self.consecutive,
                duration_ms(backoff),
                error
            );
        } else {
            debug!("hot.dev: WORKER {} claimer error: {}", queue_name, error);
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = shutdown_rx.changed() => {}
        }
    }
}

/// How long a shutdown waits for a queue to take unstarted deliveries back.
const UNSTARTED_HAND_BACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// On shutdown, hand a claimed delivery this worker will not start back to
/// its queue: another worker gets it at once, where a dropped lease stays
/// with this consumer (Redis) until it has sat out the orphan idle, and
/// spends one of the message's attempts (SQLite, memory). No attempt is
/// counted, and the next delivery is marked redelivered.
///
/// False when the queue left the delivery claimed for its orphan recovery
/// instead (see `ProcessingQueueLease::hand_back_unstarted`): it takes over
/// from a delivery that never settled, so it must come back as one, or this
/// consumer no longer owns it. An error leaves it as a dropped lease would.
/// Neither dead-letters the message, so there are no runs to settle here.
async fn hand_back_unstarted_lease(
    lease: ProcessingQueueLease<Message>,
) -> Result<bool, WorkerError> {
    match tokio::time::timeout(UNSTARTED_HAND_BACK_TIMEOUT, lease.hand_back_unstarted()).await {
        Ok(handed_back) => handed_back,
        Err(_) => Err(worker_error(format!(
            "the queue did not take the delivery back within {}s",
            UNSTARTED_HAND_BACK_TIMEOUT.as_secs()
        ))),
    }
}

/// `hand_back_unstarted_lease` for `holder`, the task giving the lease up.
async fn hand_back_lease_on_shutdown(holder: &str, lease: ProcessingQueueLease<Message>) {
    match hand_back_unstarted_lease(lease).await {
        Ok(true) => debug!(
            "hot.dev: WORKER {} handed its claimed delivery back during shutdown",
            holder
        ),
        Ok(false) => debug!(
            "hot.dev: WORKER {} left its claimed delivery pending during shutdown; the queue recovers it",
            holder
        ),
        Err(e) => warn!(
            "hot.dev: WORKER {} could not hand a claimed delivery back during shutdown: {}",
            holder, e
        ),
    }
}

/// On shutdown, hand back what `queue`'s consumer holds without a lease (see
/// `ProcessingQueue::release_unstarted`).
async fn release_unstarted_deliveries(queue_name: &str, queue: &ProcessingQueue<Message>) {
    match tokio::time::timeout(UNSTARTED_HAND_BACK_TIMEOUT, queue.release_unstarted()).await {
        Ok(Ok(0)) => {}
        Ok(Ok(released)) => info!(
            "hot.dev: WORKER handed {} unstarted {} deliveries back to the queue for another worker",
            released, queue_name
        ),
        Ok(Err(e)) => warn!(
            "hot.dev: WORKER could not hand unstarted {} deliveries back; they stay pending until reclaimed: {}",
            queue_name, e
        ),
        Err(_) => warn!(
            "hot.dev: WORKER timed out handing unstarted {} deliveries back; the rest stay pending until reclaimed",
            queue_name
        ),
    }
}

/// On shutdown, hand this worker's own pending retries of `queue` to
/// another worker (see `ProcessingQueue::hand_back_retries`).
async fn hand_back_own_retries(
    queue_name: &str,
    queue: &ProcessingQueue<Message>,
    delivery_ids: &[String],
) {
    if delivery_ids.is_empty() {
        return;
    }
    match tokio::time::timeout(
        UNSTARTED_HAND_BACK_TIMEOUT,
        queue.hand_back_retries(delivery_ids),
    )
    .await
    {
        Ok(Ok(0)) => {}
        Ok(Ok(released)) => info!(
            "hot.dev: WORKER handed {} pending {} retries to the queue for another worker",
            released, queue_name
        ),
        Ok(Err(e)) => warn!(
            "hot.dev: WORKER could not hand its pending {} retries back; they stay pending until reclaimed: {}",
            queue_name, e
        ),
        Err(_) => warn!(
            "hot.dev: WORKER timed out handing its pending {} retries back; the rest stay pending until reclaimed",
            queue_name
        ),
    }
}

/// On shutdown, hand back the leases still waiting in a claimer-to-executor
/// channel once no executor receives from it any more: a drain timeout
/// aborts the executors with claimed deliveries left there, which nobody
/// started. Returns how many leases it took out of the channel.
async fn hand_back_channel_leftovers(
    channel: &str,
    claimed_rx: &Mutex<mpsc::Receiver<ClaimedWorkerQueue>>,
) -> usize {
    // An executor that still holds the receiver is still receiving.
    let Ok(mut claimed_rx) = claimed_rx.try_lock() else {
        return 0;
    };
    let mut leftovers = 0;
    while let Ok(claimed) = claimed_rx.try_recv() {
        hand_back_lease_on_shutdown(channel, claimed.into_lease()).await;
        leftovers += 1;
    }
    leftovers
}

/// How long a shutdown waits for the worker tasks it aborted to end.
const WORKER_ABORT_SETTLE: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether every task of `handles` has ended, waiting up to `within` for
/// the ones a drain timeout aborted: an aborted task ends at its next await.
async fn worker_tasks_stopped<T>(handles: &[JoinHandle<T>], within: std::time::Duration) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        if handles.iter().all(JoinHandle::is_finished) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// What a shutdown hands back to the queues once its drain has ended, so
/// that another worker runs it at once instead of after the orphan idle.
///
/// Never handed back this way, whatever the shutdown: a delivery recovered
/// from a stopped worker, and a delivery whose handlers this worker started
/// and did not settle (still running at the drain timeout, or cut off by
/// the abort):
///
/// - The abort ends only the executor's async task. A handler's VM runs on
///   a blocking thread that cannot be cancelled, and may execute until the
///   process exits. A copy handed back now could start on another worker
///   beside it.
/// - A handler that outlived the shutdown timeout, its cancellation and the
///   drain is what `CrashQuarantine` exists for, and the quarantine knows
///   such a delivery only as a recovered one. A plain handed-back copy is a
///   fresh entry: it would run beside other events on the next worker.
///
/// A recovered delivery nobody started here stays pending for the orphan
/// reclaim. The deliveries still running at the drain timeout are handed
/// back last and apart, delayed and marked recovered, when this process is
/// certain to be gone first (see `hands_back_interrupted`); otherwise they
/// stay pending for the orphan reclaim too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ShutdownHandBack {
    /// Deliveries nobody started: leases left in a handoff channel, a
    /// consumer's prefetch buffer, first deliveries left in its pending
    /// list. Each queue guards the handover itself (never started, still
    /// this consumer's), so this needs only that no task of this process
    /// can start one of them afterwards.
    unstarted: bool,
    /// This worker's own retries (`CrashQuarantine::own_retries_pending`),
    /// with their counted starts.
    own_retries: bool,
}

/// `tasks_stopped`: every claimer and executor task has ended, by itself
/// or aborted. One that has not might still start a delivery it holds,
/// beside the copy handed back: then nothing is.
///
/// `restarting`: the worker stops itself because its blocking executions
/// ran out or a task kept panicking. A handler that timed out there returns
/// an ordinary error while its thread keeps running, so this worker's own
/// retries may be what exhausted it: they stay pending, and come back to
/// the next worker as recovered deliveries.
fn shutdown_hand_back(tasks_stopped: bool, restarting: bool) -> ShutdownHandBack {
    ShutdownHandBack {
        unstarted: tasks_stopped,
        own_retries: tasks_stopped && !restarting,
    }
}

/// How long this process may live once its shutdown starts handing back the
/// deliveries it was still running: `arm_exit_bound` ends it then.
const INTERRUPTED_HAND_BACK_EXIT_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

/// How long after that hand-back another worker may take a delivery over.
/// Twice the exit bound: the process, and every handler thread in it, is
/// gone a whole bound before any of them can start again.
const INTERRUPTED_HAND_BACK_DELAY: std::time::Duration = std::time::Duration::from_secs(60);

const _: () = assert!(
    INTERRUPTED_HAND_BACK_DELAY.as_secs() >= 2 * INTERRUPTED_HAND_BACK_EXIT_BOUND.as_secs()
);

/// Whether a shutdown's last act hands the hot:event deliveries that were
/// still running at its drain timeout to another worker, instead of leaving
/// them pending for the orphan reclaim (several minutes on hot:event).
///
/// The next delivery must never run beside the handler thread it takes over
/// from, so this is safe only with a hard bound on the life of this process:
///
/// - Nothing else bounds it. After the shutdown `run` returns, and the CLI's
///   `main` drops its tokio runtime, which waits for every `spawn_blocking`
///   thread without limit: a handler that ignores its cancellation keeps
///   the process up until its supervisor kills it.
/// - So, as its last act (after the emitter and publisher have flushed, so
///   the bound cuts nothing short but a stuck handler), the shutdown arms
///   `arm_exit_bound`, a plain thread that ends the process (`exit_now`)
///   `INTERRUPTED_HAND_BACK_EXIT_BOUND` later, and only then hands the
///   deliveries back, not to be taken over for
///   `INTERRUPTED_HAND_BACK_DELAY` (twice the bound) by the Redis server's
///   clock (see `RedisStreamQueue::hand_back_interrupted_entry`). The bound
///   starts before any hand-back reaches Redis and the delay after, so the
///   process ends at least one bound before another worker can run one.
///
/// The worker that takes a delivery over reads the same entry from its own
/// pending list, as after an orphan reclaim: recovered and redelivered, with
/// its starts counted on. It runs alone (`CrashQuarantine`) and reads the
/// event's earlier runs, which reopens the runs this delivery left running.
///
/// Not when the workers drained (nothing was running), not when a task
/// outlived the abort (`hand_back.own_retries` is unset: it might still
/// start something), and not when the worker restarts itself: there the
/// handlers that exhausted it are the suspects, and they stay pending for
/// the next worker's reclaim, as its own retries do. And only in a process
/// that is this worker's alone (`standalone_worker_process`): the exit must
/// never cut short another service of a shared process.
fn hands_back_interrupted(
    hand_back: ShutdownHandBack,
    workers_drained: bool,
    standalone_process: bool,
) -> bool {
    hand_back.own_retries && !workers_drained && standalone_process
}

/// Whether this worker has its process to itself, from what `run` is given.
/// `hot worker` is the only caller that runs it so: it sets the
/// `runtime.profile` "production" and shares nothing in-process. `hot dev`
/// and `hot test` run the API, scheduler and task worker beside it, under
/// the profile "local-dev", and hand it the stream pub/sub (and `hot dev`
/// the context storage) they share with those. Any one of these says the
/// process is shared, whatever `HOT_ENV` is; an embedder that sets no
/// profile is taken for one too.
fn standalone_worker_process(
    runtime_profile: &str,
    shares_dev_context: bool,
    shares_stream_pubsub: bool,
) -> bool {
    runtime_profile == "production" && !shares_dev_context && !shares_stream_pubsub
}

/// A pending forced exit of this process (see `arm_exit_bound`).
struct ExitBound(Arc<std::sync::atomic::AtomicBool>);

impl ExitBound {
    /// Call the exit off: nothing was handed back that depends on it.
    fn disarm(self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Run `exit` after `bound`, on a thread of its own that no runtime
/// shutdown or stuck task can hold up, unless the result is disarmed first.
/// An error means no thread could be started: nothing bounds the process.
fn arm_exit_bound_with(
    bound: std::time::Duration,
    exit: impl FnOnce() + Send + 'static,
) -> std::io::Result<ExitBound> {
    let disarmed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let disarmed_by = Arc::clone(&disarmed);
    std::thread::Builder::new()
        .name("hot-worker-exit-bound".to_string())
        .spawn(move || {
            std::thread::sleep(bound);
            if !disarmed_by.load(std::sync::atomic::Ordering::SeqCst) {
                exit();
            }
        })?;
    Ok(ExitBound(disarmed))
}

/// End this process `INTERRUPTED_HAND_BACK_EXIT_BOUND` from now with the
/// status of a clean stop, which is what it was asked for: the hard bound
/// `hands_back_interrupted` relies on. The thread does nothing but exit: a
/// log line there could wait on a blocked writer. The hand-back announces
/// the exit instead.
fn arm_exit_bound() -> std::io::Result<ExitBound> {
    arm_exit_bound_with(INTERRUPTED_HAND_BACK_EXIT_BOUND, exit_now)
}

/// End the process at once, with the status of a clean stop.
///
/// On Unix without running exit handlers or static destructors, which
/// `std::process::exit` runs while the handler threads are still alive: one
/// that hung would keep the process up past the hand-back's delay. Nothing
/// is lost by skipping them: the bound is armed as the shutdown's last act,
/// after everything that needed flushing was flushed.
fn exit_now() {
    #[cfg(unix)]
    // SAFETY: `_exit` takes no pointers and has no preconditions: it ends
    // the process and never returns.
    unsafe {
        libc::_exit(0)
    }
    #[cfg(not(unix))]
    std::process::exit(0)
}

/// The last act of a shutdown that `hands_back_interrupted`: bound the life
/// of this process, then hand `delivery_ids`, the hot:event deliveries it
/// was still running, to another worker. Without the bound nothing is
/// handed back.
async fn hand_back_interrupted_deliveries(
    queue: &ProcessingQueue<Message>,
    delivery_ids: &[String],
) {
    if delivery_ids.is_empty() {
        return;
    }
    let exit_bound = match arm_exit_bound() {
        Ok(exit_bound) => exit_bound,
        Err(error) => {
            warn!(
                "hot.dev: WORKER cannot bound its exit ({}); the {} hot:event deliveries it was running stay pending until reclaimed",
                error,
                delivery_ids.len()
            );
            return;
        }
    };
    match tokio::time::timeout(
        UNSTARTED_HAND_BACK_TIMEOUT,
        queue.hand_back_interrupted(delivery_ids, INTERRUPTED_HAND_BACK_DELAY),
    )
    .await
    {
        // Nothing depends on the exit. The queue answers for every entry
        // it holds handed back, so not this when a resent command found its
        // first copy already applied.
        Ok(Ok(0)) => exit_bound.disarm(),
        Ok(Ok(released)) => warn!(
            "hot.dev: WORKER handed {} hot:event deliveries it was still running to the queue; another worker gets them in {}s, and this process exits within {}s, with any handler that ignored its cancellation",
            released,
            INTERRUPTED_HAND_BACK_DELAY.as_secs(),
            INTERRUPTED_HAND_BACK_EXIT_BOUND.as_secs()
        ),
        // Some may have been handed back: the exit stays armed.
        Ok(Err(e)) => warn!(
            "hot.dev: WORKER could not hand back all the hot:event deliveries it was running; the rest stay pending until reclaimed: {}",
            e
        ),
        Err(_) => warn!(
            "hot.dev: WORKER timed out handing back the hot:event deliveries it was running; the rest stay pending until reclaimed"
        ),
    }
}

/// Settles what a message stood for once a claim found it dead-lettered
/// (see `claim_dead_letter`).
type ClaimDeadLetterSettler = Arc<
    dyn Fn(RecoveredQueueMessage) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

/// Whether a claim failed only because the queue dead-lettered the message
/// it would have delivered: the memory queue's claim gate does, for a
/// message whose deliveries were all dropped or failed. That is no failed
/// claim, and the queue claims on. `Ok` holds the dead letter, when the
/// queue could return it: nothing else will settle what it stood for.
fn claim_dead_letter(error: WorkerError) -> Result<Option<RecoveredQueueMessage>, WorkerError> {
    use hot::queue::QueueProcessingError;
    match error.downcast::<QueueProcessingError>() {
        Ok(error) => match *error {
            QueueProcessingError::DeadLettered(message) => Ok(Some(message)),
            QueueProcessingError::RetryLimitExceeded => Ok(None),
            other => Err(Box::new(other)),
        },
        Err(error) => Err(error),
    }
}

/// After a claim that dead-lettered its message: settle what it stood for,
/// as the executors do for a delivery dead-lettered while processing.
async fn settle_claim_dead_letter(
    queue_name: &str,
    settle: Option<&ClaimDeadLetterSettler>,
    dead_letter: Option<RecoveredQueueMessage>,
) {
    warn!(
        "hot.dev: WORKER {} message exhausted its delivery retries and was moved to the dead-letter queue",
        queue_name
    );
    if let (Some(settle), Some(message)) = (settle, dead_letter) {
        settle(message).await;
    }
}

/// RAII guard that returns one executor capacity permit to a queue claimer's
/// `free_executors` semaphore on every exit path (completion, error, panic,
/// or shutdown hand-back).
struct ExecutorSlotGuard(Arc<Semaphore>);

impl Drop for ExecutorSlotGuard {
    fn drop(&mut self) {
        self.0.add_permits(1);
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn spawn_worker_queue_claimer(
    queue_name: &'static str,
    queue: ProcessingQueue<Message>,
    claimed_tx: mpsc::Sender<ClaimedWorkerQueue>,
    shutdown_rx: watch::Receiver<bool>,
    wrap: fn(ProcessingQueueLease<Message>) -> ClaimedWorkerQueue,
    queue_metrics_enabled: bool,
    on_dead_letter: Option<ClaimDeadLetterSettler>,
) -> JoinHandle<Result<(), WorkerError>> {
    spawn_worker_queue_claimer_with_slots(
        queue_name,
        Arc::new(queue),
        claimed_tx,
        shutdown_rx,
        wrap,
        queue_metrics_enabled,
        on_dead_letter,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_worker_queue_claimer_with_slots(
    queue_name: &'static str,
    queue: Arc<ProcessingQueue<Message>>,
    claimed_tx: mpsc::Sender<ClaimedWorkerQueue>,
    shutdown_rx: watch::Receiver<bool>,
    wrap: fn(ProcessingQueueLease<Message>) -> ClaimedWorkerQueue,
    queue_metrics_enabled: bool,
    on_dead_letter: Option<ClaimDeadLetterSettler>,
    available_slots: Option<Arc<Semaphore>>,
    run_slots: Option<hot::run_slots::RunSlots>,
) -> JoinHandle<Result<(), WorkerError>> {
    // A claimer that panicked claims nothing more for its queue while the
    // process stays up, so it runs supervised. Every restart claims through
    // the same queue handle: a clone of a Redis queue is another consumer.
    let name = format!("{queue_name} claimer");
    let claimer_name = name.clone();
    spawn_supervised_worker_task(name, Arc::clone(worker_task_gave_up()), move || {
        let queue = Arc::clone(&queue);
        let claimer_name = claimer_name.clone();
        let claimed_tx = claimed_tx.clone();
        let mut shutdown_rx = shutdown_rx.clone();
        let on_dead_letter = on_dead_letter.clone();
        let available_slots = available_slots.clone();
        let run_slots = run_slots.clone();
        async move {
            let queue: &ProcessingQueue<Message> = &queue;
            debug!("hot.dev: WORKER {} claimer started", queue_name);
            let mut claim_errors = ClaimErrors::default();

            loop {
                if *shutdown_rx.borrow() {
                    break;
                }

                // Wait for a free executor before claiming from Redis/SQLite so
                // a saturated worker never hoards unstarted PEL entries while
                // idle sibling workers could process them immediately.
                let slot_permit = if let Some(slots) = available_slots.as_ref() {
                    tokio::select! {
                        biased;
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                            continue;
                        }
                        permit = Arc::clone(slots).acquire_owned() => {
                            match permit {
                                Ok(permit) => Some(permit),
                                Err(_) => break,
                            }
                        }
                    }
                } else {
                    None
                };
                // Executors outnumber execution slots, as most hold runs that
                // wait. With every slot executing, a claimed event would only
                // queue here while an idle sibling could run it.
                if let Some(run_slots) = run_slots.as_ref() {
                    tokio::select! {
                        biased;
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                            continue;
                        }
                        _ = run_slots.ready() => {}
                    }
                }
                // Size any Redis XREADGROUP refill to the number of currently
                // free executors (1 for `slot_permit` plus any additional idle
                // permits) and execution slots, preserving burst batching
                // without unstarted hoarding.
                let mut max_batch = match available_slots.as_ref() {
                    Some(slots) => 1usize.saturating_add(slots.available_permits()),
                    None => 1,
                };
                if let Some(run_slots) = run_slots.as_ref() {
                    max_batch = max_batch.min(run_slots.available().max(1));
                }

                let lease = match &queue {
                    ProcessingQueue::Memory(_) | ProcessingQueue::Sqlite(_) => {
                        tokio::select! {
                            biased;

                            changed = shutdown_rx.changed() => {
                                if changed.is_err() || *shutdown_rx.borrow() {
                                    break;
                                }
                                continue;
                            }
                            result = queue.claim_blocking() => {
                                match result {
                                    Ok(Some(lease)) => lease,
                                    Ok(None) => {
                                        claim_errors.recovered(queue_name);
                                        continue;
                                    }
                                    Err(e) => {
                                        match claim_dead_letter(e) {
                                            Ok(dead_letter) => {
                                                claim_errors.recovered(queue_name);
                                                settle_claim_dead_letter(
                                                    queue_name,
                                                    on_dead_letter.as_ref(),
                                                    dead_letter,
                                                )
                                                .await;
                                            }
                                            Err(e) => {
                                                claim_errors
                                                    .pause(queue_name, e.as_ref(), &mut shutdown_rx)
                                                    .await;
                                            }
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    ProcessingQueue::Redis(_) => {
                        tokio::select! {
                            biased;

                            changed = shutdown_rx.changed() => {
                                if changed.is_err() || *shutdown_rx.borrow() {
                                    break;
                                }
                                continue;
                            }
                            result = queue.claim_blocking_with_limit(max_batch) => {
                                match result {
                                    Ok(Some(lease)) => lease,
                                    Ok(None) => {
                                        claim_errors.recovered(queue_name);
                                        continue;
                                    }
                                    Err(e) => {
                                        match claim_dead_letter(e) {
                                            Ok(dead_letter) => {
                                                claim_errors.recovered(queue_name);
                                                settle_claim_dead_letter(
                                                    queue_name,
                                                    on_dead_letter.as_ref(),
                                                    dead_letter,
                                                )
                                                .await;
                                            }
                                            Err(e) => {
                                                claim_errors
                                                    .pause(queue_name, e.as_ref(), &mut shutdown_rx)
                                                    .await;
                                            }
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                };
                claim_errors.recovered(queue_name);

                // The slot is reserved before the lease moves into the channel,
                // so a shutdown that wins the race still holds the lease and can
                // hand it back instead of leaving it pending for this consumer.
                let handoff_started = std::time::Instant::now();
                let mut lease = Some(lease);
                let mut slot_permit = slot_permit;
                let mut stop_claimer = false;
                while let Some(pending_lease) = lease.take() {
                    tokio::select! {
                        biased;

                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                hand_back_lease_on_shutdown(&claimer_name, pending_lease).await;
                                stop_claimer = true;
                                break;
                            }
                            // Non-shutdown watch update: keep the lease and continue waiting.
                            lease = Some(pending_lease);
                        }
                        permit = claimed_tx.reserve() => {
                            let send_result = match permit {
                                Ok(permit) => {
                                    permit.send(wrap(pending_lease));
                                    if let Some(slot) = slot_permit.take() {
                                        // Transferred to the receiving executor's
                                        // `ExecutorSlotGuard`, which returns it on drop.
                                        slot.forget();
                                    }
                                    Ok(())
                                }
                                Err(_) => Err(pending_lease),
                            };
                            let handoff_wait_ms = duration_ms(handoff_started.elapsed());
                            if queue_metrics_enabled && handoff_wait_ms >= WORKER_HANDOFF_WAIT_LOG_MS {
                                tracing::info!(
                                    target: "hot::queue::handoff",
                                    queue = queue_name,
                                    handoff_wait_ms = handoff_wait_ms,
                                    threshold_ms = WORKER_HANDOFF_WAIT_LOG_MS,
                                    "worker queue claimer handoff waited"
                                );
                            }
                            if let Err(pending_lease) = send_result {
                                debug!(
                                    "hot.dev: WORKER {} claimer stopping because executors are gone",
                                    queue_name
                                );
                                hand_back_lease_on_shutdown(&claimer_name, pending_lease).await;
                                stop_claimer = true;
                            }
                        }
                    }
                }
                if stop_claimer {
                    break;
                }
            }

            // The first deliveries this consumer holds unstarted (its prefetch
            // buffer) would otherwise wait out the orphan idle of a consumer
            // that is gone. The leases already handed off are the executors'
            // to hand back.
            release_unstarted_deliveries(queue_name, queue).await;

            info!("hot.dev: WORKER {} claimer stopped", queue_name);
            Ok(())
        }
    })
}

// Add imports for database operations and event handler execution
use hot::db::{
    Build, Context, DatabasePool, DatabaseScope, Env, EventHandler, MaintenanceOperation, Project,
    Schedule,
};
use hot::lang::event::{CutOff, ExecutionContext, RunDeadline};
use serde_json::Value as JsonValue;

// Add import for context encryption
use hot::context_encryption::ContextEncryption;

// Add imports for emitter and event publisher
use hot::lang::emitter::EngineEventEmitter;
use hot::lang::emitter::{CallCap, ConsoleEngineEventEmitter, DatabaseEngineEventEmitter};
use hot::lang::event::{DatabaseEventPublisher, EventPublisher, QueueAndDatabaseEventPublisher};

// Add imports for stream pub/sub
use hot::lang::hot::task::TaskRequest;
use hot::stream::{
    EnvEvent, EnvPublisher, StreamEvent, StreamPubSub, StreamPubSubType, StreamPublisher,
};

// Graceful shutdown module
mod graceful_shutdown {
    use super::*;
    use ahash::AHashSet;
    use hot::db::Run;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, RwLock};
    use tokio::time::{Duration, Instant, timeout};
    use tracing::{error, info, warn};
    use uuid::Uuid;

    /// The reason and time of each cancel request, by run or event.
    pub type CancelRequests = AHashMap<Uuid, (String, chrono::DateTime<chrono::Utc>)>;

    /// Tracks the shutdown state and active runs for graceful shutdown
    #[derive(Clone)]
    pub struct ShutdownCoordinator {
        /// Active run IDs being processed by all workers
        active_runs: Arc<RwLock<AHashSet<Uuid>>>,
        /// Cancellation tokens for active VMs, keyed by run ID
        active_cancel_tokens: Arc<RwLock<AHashMap<Uuid, Arc<AtomicBool>>>>,
        /// Requests to cancel a run or an event's runs, with their reasons
        cancel_requests: Arc<tokio::sync::watch::Sender<CancelRequests>>,
        /// Shutdown timeout duration
        timeout_duration: Duration,
        /// Shutdown initiated flag
        shutdown_initiated: Arc<RwLock<bool>>,
    }

    impl ShutdownCoordinator {
        /// Create a new shutdown coordinator
        pub fn new(timeout_secs: u64) -> Self {
            Self {
                active_runs: Arc::new(RwLock::new(AHashSet::new())),
                active_cancel_tokens: Arc::new(RwLock::new(AHashMap::new())),
                cancel_requests: Arc::new(tokio::sync::watch::Sender::default()),
                timeout_duration: Duration::from_secs(timeout_secs),
                shutdown_initiated: Arc::new(RwLock::new(false)),
            }
        }

        /// Register a run as active (being processed)
        pub fn register_run(&self, run_id: Uuid) {
            if let Ok(mut runs) = self.active_runs.write() {
                runs.insert(run_id);
            }
        }

        /// Unregister a run when it completes
        pub fn unregister_run(&self, run_id: &Uuid) {
            if let Ok(mut runs) = self.active_runs.write() {
                runs.remove(run_id);
            }
            if let Ok(mut tokens) = self.active_cancel_tokens.write() {
                tokens.remove(run_id);
            }
        }

        pub fn register_cancel_token(&self, run_id: Uuid, token: Arc<AtomicBool>) {
            if let Ok(mut tokens) = self.active_cancel_tokens.write() {
                tokens.insert(run_id, token);
            }
        }

        /// Note requests to cancel runs, and forget the old ones.
        pub fn add_cancel_requests(&self, requests: CancelRequests) {
            self.cancel_requests.send_if_modified(|known| {
                let oldest = chrono::Utc::now() - hot::db::cancel_request::KEPT;
                known.retain(|_, (_, created_at)| *created_at > oldest);
                let before = known.len();
                known.extend(requests);
                known.len() > before
            });
        }

        /// Wait until somebody asks for a run, or for the runs of its event,
        /// to be cancelled. Returns the reason.
        pub async fn cancel_requested(&self, run_id: Uuid, event_id: Uuid) -> String {
            let mut requests = self.cancel_requests.subscribe();
            loop {
                {
                    let known = requests.borrow_and_update();
                    if let Some((reason, _)) = known.get(&run_id).or_else(|| known.get(&event_id)) {
                        return reason.clone();
                    }
                }
                if requests.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        }

        fn cancel_active_tokens(&self, reason: &str) {
            let tokens: Vec<Arc<AtomicBool>> = self
                .active_cancel_tokens
                .read()
                .map(|tokens| tokens.values().cloned().collect())
                .unwrap_or_default();
            if tokens.is_empty() {
                return;
            }

            warn!(
                "Signaling cancellation to {} active VM run(s): {}",
                tokens.len(),
                reason
            );
            for token in tokens {
                token.store(true, Ordering::Release);
            }
        }

        #[cfg(test)]
        pub fn begin_shutdown_for_test(&self) {
            *self.shutdown_initiated.write().unwrap() = true;
        }

        /// Check if shutdown has been initiated
        pub fn is_shutting_down(&self) -> bool {
            self.shutdown_initiated.read().map(|s| *s).unwrap_or(false)
        }

        /// Get count of active runs
        pub fn active_run_count(&self) -> usize {
            self.active_runs.read().map(|runs| runs.len()).unwrap_or(0)
        }

        /// Initiate graceful shutdown
        /// Phase 1: Stop dequeueing (handled by caller checking is_shutting_down)
        /// Phase 2: Wait for in-flight work to complete or timeout
        /// Phase 3: Cancel remaining runs on timeout. Only mark remaining runs
        /// `Failed` directly when the queue backend does not redeliver
        /// interrupted deliveries (e.g. `Memory`); on persistent queues
        /// (`Redis`/`Sqlite`), redeliveries reopen `Running` runs via
        /// `earlier_deliveries` and would skip runs already marked `Failed`.
        pub async fn initiate_shutdown(
            &self,
            db: Option<&DatabasePool>,
            fail_active_on_timeout: bool,
        ) -> Result<(), String> {
            // Mark shutdown as initiated
            if let Ok(mut shutdown) = self.shutdown_initiated.write() {
                if *shutdown {
                    info!("Shutdown already initiated, skipping duplicate signal");
                    return Ok(());
                }
                *shutdown = true;
            }

            let active_count = self.active_run_count();
            if active_count == 0 {
                info!("No active runs, proceeding with immediate shutdown");
                return Ok(());
            }

            info!(
                "Worker shutdown initiated, waiting for {} in-flight runs to complete (timeout: {}s)",
                active_count,
                self.timeout_duration.as_secs()
            );

            // Wait for completion or timeout
            let start = Instant::now();
            let result = timeout(self.timeout_duration, async {
                loop {
                    let remaining = self.active_run_count();
                    if remaining == 0 {
                        info!("All in-flight work completed, shutting down cleanly");
                        return Ok(());
                    }

                    let elapsed = start.elapsed().as_secs();
                    if elapsed.is_multiple_of(5) && elapsed > 0 {
                        info!(
                            "Waiting for {} runs to complete ({}/{}s)",
                            remaining,
                            elapsed,
                            self.timeout_duration.as_secs()
                        );
                    }

                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            })
            .await;

            match result {
                Ok(Ok(())) => {
                    info!("Graceful shutdown completed successfully");
                    Ok(())
                }
                Ok(Err(e)) => Err(e),
                Err(_) => {
                    // Timeout reached
                    warn!(
                        "Shutdown timeout reached after {}s",
                        self.timeout_duration.as_secs()
                    );
                    self.cancel_active_tokens("worker shutdown timeout");

                    if fail_active_on_timeout {
                        if let Some(db) = db {
                            let failed_count = self.fail_active_runs(db).await?;
                            warn!(
                                "Failed {} remaining runs due to shutdown timeout (will retry if configured)",
                                failed_count
                            );
                        } else {
                            warn!("Database not available, cannot fail remaining runs");
                        }
                    } else {
                        warn!(
                            "Cancelled {} remaining active run(s); leaving unfinished runs open for redelivery",
                            self.active_run_count()
                        );
                    }

                    Ok(())
                }
            }
        }

        /// Fail all active runs due to shutdown timeout
        /// Marks runs as Failed (not Cancelled) so retry logic can kick in for functions with retry meta
        async fn fail_active_runs(&self, db: &DatabasePool) -> Result<usize, String> {
            const FAIL_ACTIVE_RUNS_TIMEOUT: Duration = Duration::from_secs(10);
            const FAIL_SINGLE_RUN_TIMEOUT: Duration = Duration::from_secs(3);

            let active_runs: Vec<Uuid> = self
                .active_runs
                .read()
                .map(|runs| runs.iter().copied().collect())
                .unwrap_or_default();

            let deadline = Instant::now() + FAIL_ACTIVE_RUNS_TIMEOUT;
            let mut failed_count = 0;

            for run_id in active_runs {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    warn!(
                        "Timed out failing remaining active runs during shutdown after {}s ({} failed)",
                        FAIL_ACTIVE_RUNS_TIMEOUT.as_secs(),
                        failed_count
                    );
                    break;
                }
                let step_timeout = remaining.min(FAIL_SINGLE_RUN_TIMEOUT);
                match timeout(
                    step_timeout,
                    Run::fail_run(db, &run_id, "Run interrupted by worker shutdown"),
                )
                .await
                {
                    Ok(Ok(_)) => {
                        warn!("Failed run {} due to shutdown timeout", run_id);
                        failed_count += 1;
                        // Unregister the run
                        self.unregister_run(&run_id);
                    }
                    Ok(Err(e)) => {
                        error!("Failed to mark run {} as failed: {}", run_id, e);
                    }
                    Err(_) => {
                        warn!(
                            "Timed out marking run {} as failed during shutdown after {}s",
                            run_id,
                            step_timeout.as_secs()
                        );
                    }
                }
            }

            Ok(failed_count)
        }
    }

    /// RAII guard that unregisters a run from the `ShutdownCoordinator` when
    /// dropped. `execute_single_event_handler` arms one as its first action so
    /// every exit path — success, VM/join errors, blocking-slot admission
    /// failure, early `?` returns, and the hard-timeout backstop — releases
    /// the caller's `register_run` entry. Without it, error exits leak
    /// `active_runs`/`active_cancel_tokens` entries forever, so
    /// `active_run_count()` never returns to zero and every graceful shutdown
    /// waits out the full drain timeout.
    ///
    /// Deliberately held by the async function and NOT moved into the blocking
    /// VM closure: on hard timeout the async function returns while the
    /// detached VM thread keeps running, and the run must stop counting as
    /// active the moment the executor slot is freed — not when the thread
    /// eventually dies. `unregister_run` is idempotent, so overlapping cleanup
    /// (e.g. `fail_active_runs` during shutdown) stays harmless.
    pub struct RunRegistration {
        coordinator: Arc<ShutdownCoordinator>,
        run_id: Uuid,
    }

    impl RunRegistration {
        pub fn new(coordinator: Arc<ShutdownCoordinator>, run_id: Uuid) -> Self {
            Self {
                coordinator,
                run_id,
            }
        }
    }

    impl Drop for RunRegistration {
        fn drop(&mut self) {
            self.coordinator.unregister_run(&self.run_id);
        }
    }
}

use graceful_shutdown::{RunRegistration, ShutdownCoordinator};

/// Cached per-build metadata for a completed immutable bundle extraction.
///
/// Populated once per extracted `build_id` and evicted alongside its directory
/// entry in `BuildPathCache` (on sweep or when a sibling process removes
/// `.extraction_complete`). `ResourceRegistry` re-validates symlink safety on
/// every actual resource read (`resource_path_for_read`), so caching the
/// parsed manifest, pre-canonicalized `BytecodeCache`, and `ResourceRegistry`
/// preserves full bundle resource isolation while avoiding per-event
/// `manifest.hot` parses, `canonicalize()`, and directory walks.
struct LoadedBundleMeta {
    extract_dir: PathBuf,
    src_paths: Vec<String>,
    effective_cache_dir: PathBuf,
    bytecode_cache: Arc<hot::lang::cache::bytecode_cache::BytecodeCache>,
    manifest: Option<Arc<hot::bundle::BundleManifest>>,
    resource_registry: Arc<hot::lang::hot::resource::ResourceRegistry>,
}

impl LoadedBundleMeta {
    /// Load bundle metadata and report whether the result is healthy enough to
    /// cache in `BuildPathCache`.
    ///
    /// A failed manifest or resources read (e.g. transient `EMFILE` or a race
    /// against sibling re-extraction) — as well as legacy bundles with no
    /// `manifest.hot` — returns `(meta, false)` so callers still get a fallback
    /// for the current event without poisoning the cache for the build's
    /// lifetime.
    fn load(extract_dir: PathBuf) -> (Self, bool) {
        let build_src_path = extract_dir.join("hot/src");
        let build_pkg_path = extract_dir.join("hot/pkg");
        let mut src_paths = vec![build_src_path.to_string_lossy().to_string()];
        if build_pkg_path.exists() {
            src_paths.push(build_pkg_path.to_string_lossy().to_string());
        }
        let manifest = match hot::bundle::read_bundle_manifest(&extract_dir) {
            Ok(manifest) => Some(Arc::new(manifest)),
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %extract_dir.display(),
                    "Cannot read bundle manifest; skipping LoadedBundleMeta cache"
                );
                None
            }
        };
        Self::from_parts(extract_dir, src_paths, manifest)
    }

    fn from_parts(
        extract_dir: PathBuf,
        src_paths: Vec<String>,
        manifest: Option<Arc<hot::bundle::BundleManifest>>,
    ) -> (Self, bool) {
        let effective_cache_dir = extract_dir.join(".hot").join("cache");
        let bytecode_cache = Arc::new(hot::lang::cache::bytecode_cache::BytecodeCache::new(
            effective_cache_dir.clone(),
        ));
        let (resource_registry, resources_ok) = try_build_event_resource_registry(&extract_dir);
        let cacheable = manifest.is_some() && resources_ok;
        (
            Self {
                extract_dir,
                src_paths,
                effective_cache_dir,
                bytecode_cache,
                manifest,
                resource_registry: Arc::new(resource_registry),
            },
            cacheable,
        )
    }
}

struct CachedBundleEntry {
    extract_dir: PathBuf,
    meta: Option<Arc<LoadedBundleMeta>>,
}

/// Cache for extracted build paths and lazily hydrated `LoadedBundleMeta`.
/// Maps build_id -> extracted directory path (+ cached manifest, registry, and bytecode cache).
/// Uses per-build locks to prevent race conditions during extraction (both in-process and cross-process).
///
/// The outer `extraction_locks` map uses parking_lot (no poisoning) because it is shared
/// across worker requests and a panic in one extraction must not permanently break the cache.
#[derive(Clone)]
struct BuildPathCache {
    /// Completed extractions: build_id -> extracted path + lazily hydrated metadata
    paths: Arc<RwLock<AHashMap<Uuid, CachedBundleEntry>>>,
    /// Per-build extraction locks to ensure only one thread extracts at a time (in-process)
    extraction_locks: Arc<parking_lot::Mutex<AHashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>>,
    /// The extracted directories themselves, and the runs using them
    extractions: hot::bundle_extractions::BundleExtractions,
}

impl BuildPathCache {
    fn new() -> Self {
        Self::with_extractions(hot::bundle_extractions::BundleExtractions::new(".hot/run"))
    }

    fn with_extractions(extractions: hot::bundle_extractions::BundleExtractions) -> Self {
        Self {
            paths: Arc::new(RwLock::new(AHashMap::new())),
            extraction_locks: Arc::new(parking_lot::Mutex::new(AHashMap::new())),
            extractions,
        }
    }

    /// Keep a build's extraction on disk while a run uses it.
    fn lease(&self, build_id: Uuid) -> hot::bundle_extractions::BundleLease {
        self.extractions.lease(build_id)
    }

    /// Remove the extractions of builds no deployment in any environment needs.
    async fn evict_unneeded_extractions(&self, db: &DatabasePool) {
        let paths = Arc::clone(&self.paths);
        let locks = Arc::clone(&self.extraction_locks);
        self.extractions
            .sweep(db, move |build_id| {
                if let Ok(mut paths) = paths.write() {
                    paths.remove(&build_id);
                }
                let mut locks = locks.lock();
                if locks
                    .get(&build_id)
                    .is_some_and(|lock| Arc::strong_count(lock) == 1)
                {
                    locks.remove(&build_id);
                }
            })
            .await;
    }

    fn get(&self, build_id: &Uuid) -> Option<PathBuf> {
        self.paths
            .read()
            .ok()?
            .get(build_id)
            .map(|entry| entry.extract_dir.clone())
    }

    fn get_meta(&self, build_id: &Uuid) -> Option<Arc<LoadedBundleMeta>> {
        self.paths
            .read()
            .ok()?
            .get(build_id)
            .and_then(|entry| entry.meta.as_ref().map(Arc::clone))
    }

    fn insert(&self, build_id: Uuid, path: PathBuf) {
        if let Ok(mut paths) = self.paths.write() {
            paths.insert(
                build_id,
                CachedBundleEntry {
                    extract_dir: path,
                    meta: None,
                },
            );
        }
    }

    fn insert_meta(&self, build_id: Uuid, meta: Arc<LoadedBundleMeta>) {
        if let Ok(mut paths) = self.paths.write() {
            paths.insert(
                build_id,
                CachedBundleEntry {
                    extract_dir: meta.extract_dir.clone(),
                    meta: Some(meta),
                },
            );
        }
    }

    fn get_or_load_meta(
        &self,
        build_id: &Uuid,
        extract_dir: &std::path::Path,
    ) -> Arc<LoadedBundleMeta> {
        if let Some(meta) = self.get_meta(build_id)
            && meta.extract_dir == extract_dir
            && meta.manifest.is_some()
        {
            return meta;
        }
        let (meta, cacheable) = LoadedBundleMeta::load(extract_dir.to_path_buf());
        let meta = Arc::new(meta);
        if cacheable {
            self.insert_meta(*build_id, Arc::clone(&meta));
        }
        meta
    }

    fn remove(&self, build_id: &Uuid) {
        if let Ok(mut paths) = self.paths.write() {
            paths.remove(build_id);
        }
    }

    /// Remove cache entries for builds that are no longer deployed.
    ///
    /// Never evicts `extraction_locks` entries where `Arc::strong_count(lock) > 1`
    /// (currently held by an active extractor), so a concurrent extraction
    /// cannot lose mutual exclusion.
    #[allow(dead_code)]
    fn retain_only(&self, valid_build_ids: &ahash::AHashSet<Uuid>) {
        // Clean up paths cache
        if let Ok(mut paths) = self.paths.write() {
            let before_count = paths.len();
            paths.retain(|build_id, _| valid_build_ids.contains(build_id));
            let removed = before_count - paths.len();
            if removed > 0 {
                tracing::debug!(
                    "BuildPathCache: pruned {} stale path entries, {} remaining",
                    removed,
                    paths.len()
                );
            }
        }

        // Clean up extraction locks for old builds, preserving any lock
        // currently held by an active extractor (`strong_count > 1`).
        {
            let mut locks = self.extraction_locks.lock();
            let before_count = locks.len();
            locks.retain(|build_id, lock| {
                valid_build_ids.contains(build_id) || Arc::strong_count(lock) > 1
            });
            let removed = before_count - locks.len();
            if removed > 0 {
                tracing::debug!(
                    "BuildPathCache: pruned {} stale lock entries, {} remaining",
                    removed,
                    locks.len()
                );
            }
        }
    }

    /// Get or create an in-process extraction lock for a build.
    /// Callers should acquire this lock before extracting to prevent thread races.
    fn get_extraction_lock(&self, build_id: &Uuid) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.extraction_locks.lock();
        locks
            .entry(*build_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Check if extraction is complete by looking for the completion marker file.
    /// This is used for cross-process coordination - another process may have extracted.
    fn is_extraction_complete(extract_dir: &std::path::Path) -> bool {
        extract_dir.join(".extraction_complete").exists()
    }

    /// Mark extraction as complete by creating a marker file.
    /// This signals to other processes that the extraction is done.
    fn mark_extraction_complete(extract_dir: &std::path::Path) {
        let marker = extract_dir.join(".extraction_complete");
        if let Err(e) = std::fs::write(&marker, "") {
            tracing::warn!("Failed to write extraction marker: {}", e);
        }
    }

    /// Path of the cross-process extraction lock file for `build_id`.
    fn lock_file_path(&self, build_id: &Uuid) -> PathBuf {
        self.extractions
            .extract_dir(build_id)
            .with_extension("lock")
    }

    /// Acquire an exclusive cross-process write lock for `build_id` asynchronously,
    /// verifying inode identity so an `unlink` during eviction cannot split locks.
    async fn acquire_file_write_lock_async(
        &self,
        build_id: &Uuid,
        timeout: std::time::Duration,
    ) -> Option<CrossProcessFileLock> {
        acquire_file_write_lock_at_path_async(self.lock_file_path(build_id), timeout).await
    }

    /// Acquire a cross-process file lock for extraction.
    /// Returns the lock file handle (which releases the lock when dropped).
    fn acquire_file_lock(
        build_id: &Uuid,
    ) -> Result<fd_lock::RwLock<std::fs::File>, std::io::Error> {
        // Ensure .hot/run directory exists
        let lock_dir = std::path::PathBuf::from(".hot/run");
        std::fs::create_dir_all(&lock_dir)?;

        let lock_path = lock_dir.join(format!("build-{}.lock", build_id.as_simple()));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;

        Ok(fd_lock::RwLock::new(file))
    }
}

/// Owned cross-process exclusive file lock acquired via `File::try_lock()`
/// (same OS `flock` mechanism as `fd_lock::RwLock`, interoperable with
/// `BundleExtractions` and `BytecodeCache`). Released on drop.
struct CrossProcessFileLock(std::fs::File);

impl Drop for CrossProcessFileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

const FILE_LOCK_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const FILE_LOCK_INITIAL_BACKOFF: std::time::Duration = std::time::Duration::from_millis(10);
const FILE_LOCK_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_millis(200);

/// Verify that `file` still refers to the inode currently linked at `path`
/// (prevents a `flock`-after-`unlink` split-lock race when another process
/// unlinks the lock file during bundle eviction).
fn is_same_inode_at_path(file: &std::fs::File, path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (Ok(fd_meta), Ok(path_meta)) = (file.metadata(), std::fs::metadata(path)) else {
            return false;
        };
        fd_meta.dev() == path_meta.dev() && fd_meta.ino() == path_meta.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path);
        true
    }
}

/// Open and lock `lock_path` asynchronously with bounded backoff, re-opening
/// if the path was unlinked while waiting for the lock.
async fn acquire_file_write_lock_at_path_async(
    lock_path: PathBuf,
    timeout: std::time::Duration,
) -> Option<CrossProcessFileLock> {
    if let Some(parent) = lock_path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return None;
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let mut backoff = FILE_LOCK_INITIAL_BACKOFF;
    loop {
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
        {
            Ok(file) => file,
            Err(err) => {
                tracing::debug!(error = %err, path = %lock_path.display(), "Failed to open cross-process file lock");
                return None;
            }
        };
        match file.try_lock() {
            Ok(()) => {
                if is_same_inode_at_path(&file, &lock_path) {
                    return Some(CrossProcessFileLock(file));
                }
                // The lock file was unlinked while we raced to lock it; release and reopen.
                let _ = file.unlock();
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    tracing::warn!(
                        timeout_ms = timeout.as_millis(),
                        path = %lock_path.display(),
                        "Timed out waiting for cross-process file lock"
                    );
                    return None;
                }
                tokio::time::sleep(backoff.min(remaining)).await;
                backoff = backoff.saturating_mul(2).min(FILE_LOCK_MAX_BACKOFF);
            }
            Err(std::fs::TryLockError::Error(err)) => {
                tracing::debug!(error = %err, path = %lock_path.display(), "Failed to acquire cross-process file lock");
                return None;
            }
        }
    }
}

/// Acquire an exclusive cross-process write lock asynchronously with bounded
/// exponential backoff on `WouldBlock`, instead of immediately proceeding
/// unlocked when another process holds the lock.
async fn acquire_file_write_lock_async(
    lock: fd_lock::RwLock<std::fs::File>,
    timeout: std::time::Duration,
) -> Option<CrossProcessFileLock> {
    let file = lock.into_inner();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut backoff = FILE_LOCK_INITIAL_BACKOFF;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(CrossProcessFileLock(file)),
            Err(std::fs::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    tracing::warn!(
                        timeout_ms = timeout.as_millis(),
                        "Timed out waiting for cross-process file lock"
                    );
                    return None;
                }
                tokio::time::sleep(backoff.min(remaining)).await;
                backoff = backoff.saturating_mul(2).min(FILE_LOCK_MAX_BACKOFF);
            }
            Err(std::fs::TryLockError::Error(err)) => {
                tracing::debug!(error = %err, "Failed to acquire cross-process file lock");
                return None;
            }
        }
    }
}

/// Synchronous bounded-backoff version for callers already running inside
/// `spawn_blocking`.
fn acquire_file_write_lock_blocking(
    lock: fd_lock::RwLock<std::fs::File>,
    timeout: std::time::Duration,
) -> Option<CrossProcessFileLock> {
    let file = lock.into_inner();
    let deadline = std::time::Instant::now() + timeout;
    let mut backoff = FILE_LOCK_INITIAL_BACKOFF;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(CrossProcessFileLock(file)),
            Err(std::fs::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    tracing::warn!(
                        timeout_ms = timeout.as_millis(),
                        "Timed out waiting for cross-process file lock"
                    );
                    return None;
                }
                std::thread::sleep(backoff.min(remaining));
                backoff = backoff.saturating_mul(2).min(FILE_LOCK_MAX_BACKOFF);
            }
            Err(std::fs::TryLockError::Error(err)) => {
                tracing::debug!(error = %err, "Failed to acquire cross-process file lock");
                return None;
            }
        }
    }
}

fn try_build_event_resource_registry(
    directory: &std::path::Path,
) -> (hot::lang::hot::resource::ResourceRegistry, bool) {
    match hot::bundle::read_bundle_resources(directory) {
        Ok(resources) => (
            hot::lang::hot::resource::build_registry_from_manifest(&resources, directory),
            true,
        ),
        Err(error) => {
            tracing::warn!(%error, "Cannot read bundle resources; using an empty registry");
            (
                hot::lang::hot::resource::build_registry_from_manifest(&Val::Null, directory),
                false,
            )
        }
    }
}

fn build_event_resource_registry(
    directory: &std::path::Path,
) -> hot::lang::hot::resource::ResourceRegistry {
    try_build_event_resource_registry(directory).0
}

/// Bundle execution must never inherit the host's process-global resources,
/// including when a legacy bundle has no resource manifest.
fn install_event_resource_scope(
    is_bundle: bool,
    extract_dir: Option<&std::path::Path>,
) -> Option<hot::lang::hot::resource::ThreadRegistryGuard> {
    if !is_bundle {
        return None;
    }
    let registry = extract_dir
        .map(build_event_resource_registry)
        .unwrap_or_default();
    Some(hot::lang::hot::resource::ThreadRegistryGuard::install(
        Arc::new(registry),
    ))
}

/// Keep bundle resource authority around the compiler entry point as well as
/// handler execution. The guard belongs on the synchronous compiler thread,
/// including callers running in `spawn_blocking`.
fn compile_event_bundle_to_cache(
    extract_dir: &std::path::Path,
    src_paths: &[String],
    cache: &hot::lang::cache::bytecode_cache::BytecodeCache,
    project_name: &str,
    cache_key: Option<&str>,
    file_hashes: Option<Vec<hot::lang::cache::bytecode_cache::FileHash>>,
) -> Result<(), String> {
    let _resource_guard = install_event_resource_scope(true, Some(extract_dir));
    hot::lang::engine::Engine::compile_to_cache(
        src_paths,
        cache,
        project_name,
        cache_key,
        file_hashes,
        None, // Deployed dependencies are already included in the bundle.
    )
}

struct PreparedEventBundle {
    src_paths: Vec<String>,
    extract_dir: std::path::PathBuf,
    manifest: Option<hot::bundle::BundleManifest>,
}

/// Perform bundle extraction and pre-compilation away from the Tokio runtime.
/// The caller moves a blocking-execution permit into this function's
/// spawn_blocking closure, so a timed-out setup cannot accumulate unlimited
/// detached filesystem/compiler work.
fn extract_and_precompile_event_bundle(
    build_data: Vec<u8>,
    extract_dir: std::path::PathBuf,
    build_id: Uuid,
    fallback_project_name: String,
    holds_file_lock: bool,
) -> Result<PreparedEventBundle, String> {
    clear_partial_bundle_extraction(&extract_dir, holds_file_lock)?;
    let prepared =
        extract_and_precompile_into(&build_data, &extract_dir, build_id, fallback_project_name);
    if prepared.is_err() && holds_file_lock {
        // Left behind, it would make every later extraction fail.
        let _ = std::fs::remove_dir_all(&extract_dir);
    }
    prepared
}

/// Remove a partial extraction of a bundle, left by a failed attempt or a
/// worker that stopped mid-way: extracting over it fails on every file that
/// exists. Only the holder of the build's file lock may, since another
/// process may be extracting it.
fn clear_partial_bundle_extraction(
    extract_dir: &std::path::Path,
    holds_file_lock: bool,
) -> Result<(), String> {
    if !extract_dir.exists() || BuildPathCache::is_extraction_complete(extract_dir) {
        return Ok(());
    }
    if !holds_file_lock {
        return Err(format!(
            "{} is being prepared by another process",
            extract_dir.display()
        ));
    }
    std::fs::remove_dir_all(extract_dir).map_err(|error| {
        format!(
            "Failed to remove the partial extraction {}: {error}",
            extract_dir.display()
        )
    })
}

fn extract_and_precompile_into(
    build_data: &[u8],
    extract_dir: &std::path::Path,
    build_id: Uuid,
    fallback_project_name: String,
) -> Result<PreparedEventBundle, String> {
    let extract_dir = extract_dir.to_path_buf();
    hot::bundle::extract_bundle_from_bytes(build_data, &extract_dir)?;

    let manifest = hot::bundle::read_bundle_manifest(&extract_dir);
    let build_src_path = extract_dir.join("hot/src");
    let build_pkg_path = extract_dir.join("hot/pkg");
    let mut src_paths = vec![build_src_path.to_string_lossy().to_string()];
    if build_pkg_path.exists() {
        src_paths.push(build_pkg_path.to_string_lossy().to_string());
    }

    let bundle_cache_dir = extract_dir.join(".hot").join("cache");
    if bundle_cache_dir.exists()
        && let Ok(entries) = std::fs::read_dir(&bundle_cache_dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.to_string_lossy().ends_with(".bc.zst")
                && let Err(error) = std::fs::remove_file(&path)
            {
                tracing::warn!(?path, %error, "Failed to remove stale bundle cache file");
            }
        }
    }

    let bundle_cache = hot::lang::cache::bytecode_cache::BytecodeCache::new(bundle_cache_dir);
    let (project_name, cache_key, file_hashes) = match &manifest {
        Ok(manifest) => (
            manifest.bundle_name.clone(),
            manifest.cache_key.clone(),
            Some(manifest.file_hashes.clone()),
        ),
        Err(_) => (fallback_project_name, None, None),
    };
    compile_event_bundle_to_cache(
        &extract_dir,
        &src_paths,
        &bundle_cache,
        &project_name,
        cache_key.as_deref(),
        file_hashes,
    )
    .map_err(|error| format!("Failed to pre-compile bundle {build_id}: {error}"))?;

    BuildPathCache::mark_extraction_complete(&extract_dir);
    Ok(PreparedEventBundle {
        src_paths,
        extract_dir,
        manifest: manifest.ok(),
    })
}

// Request message type for hot:request queue
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestMessage {
    pub id: Uuid,
    pub head: AHashMap<String, String>,
    pub body: serde_json::Value,
}

impl From<RequestMessage> for Message {
    fn from(request_msg: RequestMessage) -> Self {
        // Convert head HashMap to Val
        let head_val = Val::from(
            request_msg
                .head
                .into_iter()
                .map(|(k, v)| (Val::from(k), Val::from(v)))
                .collect::<Vec<_>>(),
        );

        // Create head with type discriminator and head
        let head = val!({
            "__type": "RequestMessage",
            "head": head_val
        });

        // Convert JSON Value to Val - this is a simplified conversion
        let body_val = match serde_json::to_string(&request_msg.body) {
            Ok(json_str) => Val::from(json_str),
            Err(_) => Val::Null,
        };

        Message {
            id: request_msg.id,
            head,
            body: body_val,
        }
    }
}

impl TryFrom<Message> for RequestMessage {
    type Error = String;

    fn try_from(msg: Message) -> Result<Self, Self::Error> {
        let msg_type = msg.head.get_str("__type");
        tracing::debug!(id = %msg.id, msg_type = %msg_type, "Attempting to parse RequestMessage");

        if msg_type != "RequestMessage" {
            return Err(format!(
                "Expected RequestMessage type for message {}, got: '{}'",
                msg.id, msg_type
            ));
        }

        // Extract head - handle both old "headers" and new "head" field names for backwards compatibility
        let head_val = msg
            .head
            .get("head")
            .or_else(|| msg.head.get("headers")) // Fallback for old messages
            .ok_or_else(|| format!("Missing head/headers in RequestMessage {}", msg.id))?;

        let mut head = AHashMap::new();
        if let Val::Map(header_map) = head_val {
            for (k, v) in header_map.iter() {
                if let (Val::Str(key), Val::Str(value)) = (k, v) {
                    head.insert((*key).to_string(), (*value).to_string());
                }
            }
        }

        // Convert body from Val to JSON Value
        let body = if let Val::Str(json_str) = &msg.body {
            serde_json::from_str(json_str)
                .map_err(|e| format!("Failed to parse JSON body: {}", e))?
        } else {
            // Try to convert Val directly to JSON Value
            match serde_json::to_value(&msg.body) {
                Ok(json_val) => json_val,
                Err(e) => return Err(format!("Failed to convert body to JSON: {}", e)),
            }
        };

        Ok(RequestMessage {
            id: msg.id,
            head,
            body,
        })
    }
}

// Response message type for hot:response queue
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseMessage {
    pub id: Uuid,
    pub head: AHashMap<String, String>,
    pub body: serde_json::Value,
}

impl From<ResponseMessage> for Message {
    fn from(response_msg: ResponseMessage) -> Self {
        // Convert head HashMap to Val
        let head_val = Val::from(
            response_msg
                .head
                .into_iter()
                .map(|(k, v)| (Val::from(k), Val::from(v)))
                .collect::<Vec<_>>(),
        );

        // Create head with type discriminator and head
        let head = val!({
            "__type": "ResponseMessage",
            "head": head_val
        });

        // Convert JSON Value to Val - this is a simplified conversion
        let body_val = match serde_json::to_string(&response_msg.body) {
            Ok(json_str) => Val::from(json_str),
            Err(_) => Val::Null,
        };

        Message {
            id: response_msg.id,
            head,
            body: body_val,
        }
    }
}

impl TryFrom<Message> for ResponseMessage {
    type Error = String;

    fn try_from(msg: Message) -> Result<Self, Self::Error> {
        let msg_type = msg.head.get_str("__type");
        tracing::debug!(id = %msg.id, msg_type = %msg_type, "Attempting to parse ResponseMessage");

        if msg_type != "ResponseMessage" {
            return Err(format!(
                "Expected ResponseMessage type for message {}, got: '{}'",
                msg.id, msg_type
            ));
        }

        // Extract head - handle both old "headers" and new "head" field names for backwards compatibility
        let head_val = msg
            .head
            .get("head")
            .or_else(|| msg.head.get("headers")) // Fallback for old messages
            .ok_or_else(|| format!("Missing head/headers in ResponseMessage {}", msg.id))?;

        let mut head = AHashMap::new();
        if let Val::Map(header_map) = head_val {
            for (k, v) in header_map.iter() {
                if let (Val::Str(key), Val::Str(value)) = (k, v) {
                    head.insert((*key).to_string(), (*value).to_string());
                }
            }
        }

        // Convert body from Val to JSON Value
        let body = if let Val::Str(json_str) = &msg.body {
            serde_json::from_str(json_str)
                .map_err(|e| format!("Failed to parse JSON body: {}", e))?
        } else {
            // Try to convert Val directly to JSON Value
            match serde_json::to_value(&msg.body) {
                Ok(json_val) => json_val,
                Err(e) => return Err(format!("Failed to convert body to JSON: {}", e)),
            }
        };

        Ok(ResponseMessage {
            id: msg.id,
            head,
            body,
        })
    }
}

pub const DEFAULT_WORKER_THREADS: usize = 2;
pub const DEFAULT_RUN_TIMEOUT_SECONDS: u64 = 300; // 5 minutes
/// Default cap on a function's own `timeout` meta (`worker.max-run-timeout`).
///
/// One hour is twice the half-hour model loops that motivated per-handler
/// timeouts, while still bounding how long one run can hold an executor slot
/// and a blocking VM thread. Longer work belongs in a task, whose timeout
/// goes to 24 hours. A run longer than `run-timeout` outlives the orphan
/// reclaim floor, so the keepalive keeps its event claimed and the claim
/// fence stops it if the claim lapses (see `ClaimFence`).
pub const DEFAULT_MAX_RUN_TIMEOUT_SECONDS: u64 = 3_600; // 1 hour
/// Ceiling for `worker.max-run-timeout`: a run must end well before the
/// maintenance reaper fails runs still `running` after 25 hours.
pub const MAX_RUN_TIMEOUT_CEILING_SECONDS: u64 = 86_400; // 24 hours
/// Extra grace period granted after `run-timeout` for a cooperatively-cancelled
/// VM to unwind before the worker hard-detaches the blocking thread and frees the
/// executor slot. Only applied when `worker.cancel-on-timeout` is enabled.
pub const RUN_TIMEOUT_HARD_GRACE: std::time::Duration = std::time::Duration::from_secs(5);
/// Persisting the timeout/result is best-effort after VM execution. It must not
/// contradict the hard-timeout guarantee by pinning the executor slot forever.
pub const RUN_RESULT_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Wall-clock ceiling for the post-retrieval half of handler preparation:
/// bytecode-cache work, context loading and store creation. The watchdog
/// window for this half starts once source resolution completes (see
/// `await_event_handler_setup`); the resolution half — which may include a
/// full bundle download — is bounded separately by
/// `EVENT_SOURCE_RETRIEVAL_TIMEOUT`.
pub const EVENT_SETUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Wall-clock ceiling for the source-resolution phase of handler setup —
/// tenant/build lookups plus, for cold bundle builds, retrieving the bundle
/// from storage and extracting/precompiling it.
///
/// Storage retrieval needs a bigger budget than the rest of setup because it
/// is plain async work with NO partial progress: a redelivery restarts the
/// download from byte zero (extraction/compile at least self-heal across
/// attempts via their on-disk completion marker). Under the flat 30s
/// watchdog a bundle that deterministically takes longer to download would
/// requeue forever — watchdog fires, the event requeues with a fresh
/// delivery counter, and the next attempt starts the download over. 120s
/// covers a 2 GB bundle at ~20 MB/s (~100s) with slack; before the setup
/// watchdog existed this phase was unbounded. For warm builds (live or
/// already-extracted) resolution completes in microseconds, so the
/// effective setup bound stays `EVENT_SETUP_TIMEOUT`.
pub const EVENT_SOURCE_RETRIEVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
pub const DEFAULT_QUEUE_TYPE: QueueType = QueueType::Sqlite;
pub const DEFAULT_SERIALIZATION: Serialization = Serialization::ZstdJson; // must match Serialization's #[default]

async fn bounded_run_result_write<F, T>(
    timeout: std::time::Duration,
    write: F,
) -> Result<T, tokio::time::error::Elapsed>
where
    F: std::future::Future<Output = T>,
{
    tokio::time::timeout(timeout, write).await
}

/// Ceiling on how long an admitted event handler may wait for a blocking
/// execution slot.
///
/// The wait happens while the handler already holds one of the worker's
/// executor slots and BEFORE its run budget starts (`deadline_at` is stamped
/// only after admission), so an unbounded `acquire` here can pin every
/// executor slot indefinitely once enough detached timed-out VM threads
/// accumulate — each detached thread intentionally holds its permit until it
/// actually exits. 30 seconds is long enough to ride out a burst of detached
/// work draining, but short enough that the un-ACKed event goes back for
/// redelivery promptly. Like the wait for an execution slot, it is on the
/// event's keepalive, so orphan reclaim can't start a duplicate execution
/// meanwhile.
pub const BLOCKING_SLOT_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Setup failures from before any of the run's code ran. The bracketed tokens
/// make them easy to find in logs.
const BLOCKING_SLOT_TIMEOUT_ERROR: &str =
    "[blocking-slot-admission-timeout] Timed out waiting for a blocking execution slot";
const EVENT_SETUP_TIMEOUT_ERROR: &str =
    "[event-setup-timeout] Timed out preparing an event handler for execution";

/// A handler that still waited for an execution slot when its worker began to
/// shut down. Nothing ran, so its event goes back to the queue with no attempt
/// spent, where that is safe (see `can_hand_back`).
const WORKER_STOPPING_ERROR: &str =
    "[worker-stopping] The worker is shutting down before the handler could start";

/// Work for a deployment this runtime can't run, made with another major
/// version of Hot, waits until the project is redeployed: minutes at best.
const AWAITING_REDEPLOY_BACKOFF_MS: u64 = 300_000;

/// Whether to log now that work waits on `key`, an account (run admission) or
/// a build (a redeploy): at most once a minute per key, so a pending backlog
/// can't flood the logs.
fn wait_log_due(key: Uuid) -> bool {
    static LAST_LOGGED: OnceLock<std::sync::Mutex<AHashMap<Uuid, std::time::Instant>>> =
        OnceLock::new();
    const INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
    let mut last = LAST_LOGGED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = std::time::Instant::now();
    if last.len() > 10_000 {
        last.retain(|_, at| now.duration_since(*at) < INTERVAL);
        if last.len() >= 10_000 {
            last.clear();
        }
    }
    match last.get(&key) {
        Some(at) if now.duration_since(*at) < INTERVAL => false,
        _ => {
            last.insert(key, now);
            true
        }
    }
}

/// Whether a failed handler should stay pending without spending a delivery:
/// only for the engine's own run-admission deferral (a suspended account or a
/// transient lookup), which happens before any user code, and only when no
/// earlier handler for the same event already started a run. Redelivering after
/// a run started would duplicate its side effects.
fn should_defer_run_admission(error: &str, started_any_handler: bool) -> bool {
    error.starts_with(hot::lang::runtime::vm::RUN_ADMISSION_DEFERRED) && !started_any_handler
}

/// Appended to a handler error that came before its run started: no
/// `run:start` was emitted, so none of the run's code ran and no run row
/// records it. Only `execute_single_event_handler` appends it.
const RUN_NOT_STARTED_TOKEN: &str = "[run-not-started]";

/// A handler error from before its run started (bundle download, extraction,
/// compilation, module initialization): the error without its token.
fn run_never_started(error: &str) -> Option<&str> {
    error.strip_suffix(RUN_NOT_STARTED_TOKEN).map(str::trim_end)
}

/// Whether a failed handler should stay pending without spending a delivery
/// because the database could not serve its context variables: nothing ran,
/// and the next delivery may load them. Only before any handler of the event
/// started; a later handler's failure is held and counted instead.
fn should_retry_context_load(error: &str, started_any_handler: bool) -> bool {
    error.starts_with(CONTEXT_LOAD_UNAVAILABLE_ERROR) && !started_any_handler
}

/// A setup failure no redelivery can get past, such as a stored context
/// variable that can't be decrypted: the run fails at once with the reason.
fn is_permanent_setup_failure(error: &str) -> bool {
    error.starts_with(CONTEXT_UNREADABLE_ERROR)
}

/// Whether every run in `run_ids` has recorded its end, so that a redelivery
/// of their event skips their handlers (see `EarlierDelivery::Finished`).
fn all_runs_finished(
    recorded: &AHashMap<Uuid, hot::db::run::EarlierDelivery>,
    run_ids: &[Uuid],
) -> bool {
    run_ids
        .iter()
        .all(|run_id| recorded.get(run_id) == Some(&hot::db::run::EarlierDelivery::Finished))
}

/// Whether an event can go back to the queue between two of its handlers: only
/// once every run this delivery executed has recorded its end, since one that
/// had not would run again.
async fn can_hand_back(
    db: &DatabasePool,
    event_id: &Uuid,
    nothing_started: bool,
    executed_runs: &[Uuid],
) -> bool {
    nothing_started
        || hot::db::run::Run::earlier_deliveries(db, event_id)
            .await
            .is_ok_and(|recorded| all_runs_finished(&recorded, executed_runs))
}

/// What decides whether a handler that still waits for its execution slot at
/// shutdown gives its event back to the queue (see `can_hand_back`).
struct HandBack<'a> {
    db: &'a DatabasePool,
    event_id: Uuid,
    nothing_started: bool,
    executed_runs: &'a [Uuid],
}

impl HandBack<'_> {
    async fn is_safe(&self) -> bool {
        can_hand_back(
            self.db,
            &self.event_id,
            self.nothing_started,
            self.executed_runs,
        )
        .await
    }
}

/// Redelivery backoff after a handler's setup failed: long enough for a
/// storage or database blip to pass before the next counted attempt.
const SETUP_FAILURE_BACKOFF_MS: u64 = 5_000;

/// Backoff for work this runtime is too old for: a newer worker of a rolling
/// deploy can take it meanwhile.
const NEWER_BUILD_RETRY_BACKOFF_MS: u64 = 15_000;

/// How long a deployment of a build only a newer runtime can run waits for a
/// newer worker, as during a rolling deploy, before this one fails it. A
/// fleet that is all older (a deploy from a newer CLI) fails it then.
const NEWER_RUNTIME_DEPLOY_GRACE: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// How long a deployment has waited: since its message was published (a
/// version 7 id), else since its build last changed.
fn deployment_wait(
    message_id: Uuid,
    build_updated_at: chrono::DateTime<chrono::Utc>,
) -> std::time::Duration {
    let published = message_id
        .get_timestamp()
        .and_then(|timestamp| {
            let (seconds, nanos) = timestamp.to_unix();
            chrono::DateTime::from_timestamp(i64::try_from(seconds).ok()?, nanos)
        })
        .unwrap_or(build_updated_at);
    chrono::Utc::now()
        .signed_duration_since(published)
        .to_std()
        .unwrap_or_default()
}

/// Whether a build this runtime can't run needs only a newer runtime of the
/// same major version, which a rolling deploy may be starting.
fn build_needs_newer_runtime(build: &Build) -> bool {
    build.is_bundle()
        && hot::version::needs_newer_runtime(
            build.engine_version.as_deref(),
            build.hot_std_version.as_deref(),
            hot::version::current_runtime_version(),
        )
}

/// Watchdog for event-handler preparation, split into two sequential
/// windows so a legitimate cold-bundle download is not confused with a hung
/// setup:
///
/// 1. Source resolution (everything up to the `source_resolved` signal,
///    which may include a full bundle retrieval from storage): bounded by
///    `retrieval_timeout`.
/// 2. Post-retrieval setup (bytecode cache, context loading, stores,
///    blocking-slot admission — until `setup_complete`): a fresh
///    `setup_timeout` that starts only when window 1 closes.
///
/// Builds that never touch storage pass the checkpoint immediately, so
/// their effective bound remains `setup_timeout`. Both windows produce the
/// same `[event-setup-timeout]` token: either way no run side effects have
/// happened and the event is safe to leave un-ACKed for redelivery.
async fn await_event_handler_setup<F>(
    execution: F,
    mut setup_complete: tokio::sync::oneshot::Receiver<()>,
    mut source_resolved: tokio::sync::oneshot::Receiver<()>,
    retrieval_timeout: std::time::Duration,
    setup_timeout: std::time::Duration,
) -> Result<(), String>
where
    F: std::future::Future<Output = Result<(), String>>,
{
    let watchdog = async {
        // A closed channel counts as passing the checkpoint: the execution
        // returned through an early error path, and the biased select below
        // surfaces that original error before this watchdog can fire.
        if tokio::time::timeout(retrieval_timeout, &mut source_resolved)
            .await
            .is_err()
        {
            return format!(
                "{} after {}s resolving handler sources",
                EVENT_SETUP_TIMEOUT_ERROR,
                retrieval_timeout.as_secs_f64(),
            );
        }
        tokio::time::sleep(setup_timeout).await;
        format!(
            "{} after {}s",
            EVENT_SETUP_TIMEOUT_ERROR,
            setup_timeout.as_secs_f64(),
        )
    };
    tokio::pin!(execution);
    tokio::pin!(watchdog);
    tokio::select! {
        biased;
        result = &mut execution => result,
        setup = &mut setup_complete => {
            // A closed channel means the execution returned through an early
            // error path before setup completed; await it to surface that
            // original error instead of misclassifying it as a timeout.
            let _ = setup;
            execution.await
        }
        message = &mut watchdog => Err(message),
    }
}

/// Acquire a blocking-execution permit, bounded by `acquire_timeout`
/// (production passes `BLOCKING_SLOT_ACQUIRE_TIMEOUT`; tests pass a short
/// duration to stay deterministic without waiting out the real ceiling).
async fn acquire_blocking_execution_slot(
    blocking_execution_slots: Arc<Semaphore>,
    run_id: Uuid,
    acquire_timeout: std::time::Duration,
) -> Result<tokio::sync::OwnedSemaphorePermit, String> {
    match tokio::time::timeout(
        acquire_timeout,
        Arc::clone(&blocking_execution_slots).acquire_owned(),
    )
    .await
    {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_)) => Err("Blocking execution limiter closed".to_string()),
        Err(_) => {
            warn!(
                run_id = %run_id,
                timeout_secs = acquire_timeout.as_secs(),
                available_permits = blocking_execution_slots.available_permits(),
                "Blocking execution slot admission timed out; detached timed-out VM threads are holding the permits"
            );
            Err(format!(
                "{} after {}s",
                BLOCKING_SLOT_TIMEOUT_ERROR,
                acquire_timeout.as_secs()
            ))
        }
    }
}

/// How often a run that waits for an execution slot checks that it may still
/// start.
const RUN_SLOT_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// Wait for a run's execution slot, for as long as the runs ahead of it take:
/// the event's keepalive holds its claim meanwhile. Gives up, with none of the
/// run's code executed, once another worker has the event or, while this one is
/// shutting down, once `hand_back` says that the event can go back. Until then,
/// or without a `hand_back`, the run keeps its place: a memory queue ends with
/// the process, and an earlier handler of the event may not have recorded its
/// end yet.
async fn acquire_run_slot(
    slots: &hot::run_slots::RunSlots,
    claim: Option<&watch::Receiver<Option<ClaimLoss>>>,
    shutdown_coordinator: &ShutdownCoordinator,
    hand_back: Option<&HandBack<'_>>,
) -> Result<hot::run_slots::RunSlot, String> {
    let mut acquire = std::pin::pin!(slots.acquire());
    loop {
        let slot = tokio::select! {
            biased;
            slot = &mut acquire => Some(slot),
            _ = tokio::time::sleep(RUN_SLOT_POLL) => None,
        };
        if let Some(loss) = claim_stops_new_runs(claim, tokio::time::Instant::now()) {
            return Err(RunStop::ClaimLost(loss).error());
        }
        if let Some(slot) = slot {
            return Ok(slot);
        }
        if let Some(hand_back) = hand_back
            && shutdown_coordinator.is_shutting_down()
            && hand_back.is_safe().await
        {
            return Err(WORKER_STOPPING_ERROR.to_string());
        }
    }
}

/// Wait for what a run needs to go to the VM: an execution slot, then a
/// blocking-execution permit. The slot comes first, because its wait has no
/// limit: runs that only wait must not use up the permits that bundle
/// preparation, the other handlers and task waits need.
///
/// None is free only while detached timed-out VMs hold the spare ones. One of
/// those may need this slot to finish, so the slot goes back while the run
/// waits for a permit, for `permit_timeout` at most. It then keeps the permit
/// and waits for a slot again.
async fn acquire_run_capacity(
    slots: Option<&hot::run_slots::RunSlots>,
    claim: Option<&watch::Receiver<Option<ClaimLoss>>>,
    shutdown_coordinator: &ShutdownCoordinator,
    hand_back: Option<&HandBack<'_>>,
    blocking_execution_slots: &Arc<Semaphore>,
    run_id: Uuid,
    permit_timeout: std::time::Duration,
) -> Result<
    (
        Option<hot::run_slots::RunSlot>,
        tokio::sync::OwnedSemaphorePermit,
    ),
    String,
> {
    let mut permit = None;
    loop {
        let slot = match slots {
            Some(slots) => {
                Some(acquire_run_slot(slots, claim, shutdown_coordinator, hand_back).await?)
            }
            None => None,
        };
        if let Some(permit) = permit.take().or_else(|| {
            Arc::clone(blocking_execution_slots)
                .try_acquire_owned()
                .ok()
        }) {
            return Ok((slot, permit));
        }
        drop(slot);
        let waited = std::time::Instant::now();
        permit = Some(
            acquire_blocking_execution_slot(
                Arc::clone(blocking_execution_slots),
                run_id,
                permit_timeout,
            )
            .await?,
        );
        warn!(
            run_id = %run_id,
            wait_ms = waited.elapsed().as_millis() as u64,
            "Event handler waited for a blocking execution slot; detached timed-out work is applying backpressure"
        );
    }
}

/// Floor for the hot:event orphan-reclaim idle threshold.
///
/// A handler that claimed an event may legally spend up to
/// `EVENT_SOURCE_RETRIEVAL_TIMEOUT` resolving sources (including a cold
/// bundle download), plus `EVENT_SETUP_TIMEOUT` in post-retrieval
/// preparation, then `run-timeout` plus
/// `RUN_TIMEOUT_HARD_GRACE` executing, before the worker gives up — and the
/// event is only ACKed after that. This floor budgets that FULL legal
/// pre-ACK lifetime: for a SINGLE-handler event, reclaiming below it would
/// XAUTOCLAIM an un-ACKed event whose handler is still legally live and start
/// a duplicate execution on another worker. The extra 5s covers result-flush
/// and scheduling slack.
///
/// In practice the retrieval window is already covered live by the
/// PEL-touch keepalive, which starts at executor pickup — BEFORE handler
/// setup begins (see the executor loop in `start_server`) — so this floor
/// is backstop-only math for the case where the keepalive dies with its
/// worker.
///
/// Multi-handler liveness: this floor budgets ONE full setup (retrieval,
/// preparation) plus ONE run budget, while an event with N matching handlers
/// executes them serially — each with its own setup and run budget — before the
/// single trailing ACK. That gap is closed by the PEL-touch keepalive
/// (`spawn_event_lease_keepalive`): while an event is being processed, the
/// executor periodically resets the delivery's PEL idle clock
/// (ownership-guarded `XCLAIM ... JUSTID`, delivery counter untouched) so
/// orphan reclaim keeps seeing it as live no matter how many handlers run.
/// The floor remains the backstop for the keepalive itself: if the touch
/// task dies with its worker, reclaim still waits out one full legal
/// single-handler lifetime before redelivering. Raising
/// `queue.event-orphan-idle-ms` (the configured value is only floored here,
/// never lowered) is therefore no longer required for multi-handler events,
/// though it remains available for a wider reclaim margin.
///
/// Slot waits: a run that is ready but has no execution slot yet waits for as
/// long as the runs ahead of it take, on the keepalive too. So does the bounded
/// wait for a blocking-execution permit.
///
/// Long runs: a function's `timeout` meta can give a run more than
/// `run-timeout`, up to `max-run-timeout`. Like a multi-handler event, such a
/// run outlives this floor and relies on the keepalive. The floor stays on
/// `run-timeout` rather than the cap so a crashed worker's events are
/// redelivered as promptly as before; instead, the claim fence
/// (`ClaimFence`) stops a run whose worker can no longer vouch for its claim,
/// before another worker could reclaim the event.
fn min_event_orphan_idle_floor_ms(run_timeout: std::time::Duration) -> u64 {
    run_timeout
        .saturating_add(EVENT_SOURCE_RETRIEVAL_TIMEOUT)
        .saturating_add(EVENT_SETUP_TIMEOUT)
        .saturating_add(RUN_TIMEOUT_HARD_GRACE)
        .saturating_add(std::time::Duration::from_secs(5))
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// Floor for the PEL-touch keepalive interval. Guards against a tiny
/// (test-sized) orphan-idle configuration turning the keepalive into a
/// Redis-hammering busy loop.
const EVENT_KEEPALIVE_MIN_INTERVAL_MS: u64 = 5_000;

/// Cadence of the PEL-touch keepalive for an executing event: one third of
/// the effective orphan-reclaim idle threshold, floored at
/// `EVENT_KEEPALIVE_MIN_INTERVAL_MS`. A live delivery gets at least two
/// touch opportunities inside every reclaim window, and failed touches
/// retry at half cadence, so a single missed or failed touch cannot let a
/// sibling janitor XAUTOCLAIM it mid-execution even at small configured
/// run-timeouts.
fn event_keepalive_interval_ms(effective_orphan_idle_ms: u64) -> u64 {
    (effective_orphan_idle_ms / 3).max(EVENT_KEEPALIVE_MIN_INTERVAL_MS)
}

/// How long the keepalive may go without confirming a delivery's claim
/// before the claim fence stops its runs: two thirds of the effective
/// reclaim idle. Another worker can reclaim the entry only once it has sat a
/// full idle window since its last touch, so the remaining third leaves time
/// for a stopped run to unwind (`RUN_TIMEOUT_HARD_GRACE`) and record its
/// failure before any redelivery could start it again.
fn event_claim_fence_after(effective_orphan_idle_ms: u64) -> std::time::Duration {
    std::time::Duration::from_millis(effective_orphan_idle_ms / 3 * 2)
}

/// Why a worker can no longer vouch for its claim on an event delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaimLoss {
    /// The delivery is no longer pending for this consumer: another worker
    /// reclaimed it.
    Lost,
    /// No touch has confirmed the claim for `unconfirmed`. Another worker
    /// can reclaim the delivery from `reclaimable_at`.
    Unconfirmed {
        unconfirmed: std::time::Duration,
        reclaimable_at: tokio::time::Instant,
    },
}

/// When the runs of a delivery whose claim is unconfirmed stop: at the last
/// moment that still leaves a stopped run time to unwind and record its
/// failure before another worker could reclaim the event, so a run that ends
/// before then is not stopped.
fn unconfirmed_claim_stop_at(reclaimable_at: tokio::time::Instant) -> tokio::time::Instant {
    reclaimable_at
        .checked_sub(RUN_TIMEOUT_HARD_GRACE + RUN_RESULT_FLUSH_TIMEOUT)
        .unwrap_or(reclaimable_at)
}

/// Whether a delivery may still start a run, checked before each handler:
/// not once another worker has the event, nor once an unconfirmed claim's
/// stop time has passed (the run would be stopped as soon as it started).
fn claim_stops_new_runs(
    claim: Option<&tokio::sync::watch::Receiver<Option<ClaimLoss>>>,
    now: tokio::time::Instant,
) -> Option<ClaimLoss> {
    let loss = (*claim?.borrow())?;
    match loss {
        ClaimLoss::Lost => Some(loss),
        ClaimLoss::Unconfirmed { reclaimable_at, .. } => {
            (unconfirmed_claim_stop_at(reclaimable_at) <= now).then_some(loss)
        }
    }
}

/// The claim fence: from the keepalive's touch results, decide when a worker
/// can no longer vouch for its claim on an event delivery, and tell that
/// delivery's runs, which stop (see `run_must_stop`). A run longer than the
/// orphan-reclaim floor relies on the keepalive alone, so without the fence
/// a run whose touches failed long enough would keep running while another
/// worker started it again.
///
/// Only `Lost` is final. An unconfirmed claim is revised by every later
/// touch: a confirmation clears it, so a Redis outage that ends in time
/// stops nothing, and the stop time always follows the latest confirmation.
struct ClaimFence {
    last_confirmed: tokio::time::Instant,
    fence_after: std::time::Duration,
    /// How long after its last confirmed touch another worker can reclaim
    /// the delivery: the effective orphan-reclaim idle.
    reclaim_after: std::time::Duration,
    loss: tokio::sync::watch::Sender<Option<ClaimLoss>>,
    /// Whether a touch was observed yet: the first one is the pickup touch,
    /// made before any handler of this delivery has started.
    touched_before: bool,
}

impl ClaimFence {
    /// A fence for a delivery whose PEL idle clock started at `delivered_at`:
    /// until a touch confirms it, that is when it was last vouched for.
    fn new(
        fence_after: std::time::Duration,
        reclaim_after: std::time::Duration,
        delivered_at: tokio::time::Instant,
    ) -> (Self, tokio::sync::watch::Receiver<Option<ClaimLoss>>) {
        let (loss, claim) = tokio::sync::watch::channel(None);
        (
            Self {
                last_confirmed: delivered_at,
                fence_after,
                reclaim_after,
                loss,
                touched_before: false,
            },
            claim,
        )
    }

    /// The current verdict.
    fn verdict(&self) -> Option<ClaimLoss> {
        *self.loss.borrow()
    }

    /// Record one touch: its outcome, or `None` when it failed to reach
    /// Redis. `confirmed_at` is the pre-RPC instant (when Redis could have
    /// reset the idle clock); `now` is the observation instant.
    /// Returns the loss when this touch trips the fence.
    #[cfg(test)]
    fn observe(
        &mut self,
        touched: Option<hot::queue::streams::PendingTouch>,
        now: tokio::time::Instant,
    ) -> Option<ClaimLoss> {
        self.observe_at(touched, now, now)
    }

    fn observe_at(
        &mut self,
        touched: Option<hot::queue::streams::PendingTouch>,
        confirmed_at: tokio::time::Instant,
        now: tokio::time::Instant,
    ) -> Option<ClaimLoss> {
        use hot::queue::streams::PendingTouch;
        let _pickup = !std::mem::replace(&mut self.touched_before, true);
        let current = self.verdict();
        if current == Some(ClaimLoss::Lost) {
            return None;
        }
        let verdict = match touched {
            Some(PendingTouch::Touched) => {
                self.last_confirmed = confirmed_at;
                None
            }
            // Acknowledged while this worker's handlers are still running:
            // the touch loop stops observing once they are done and this
            // worker settles the delivery (see `settling_delivery`), so an
            // Acked observation means another worker (or startup purge)
            // already took over and settled it.
            Some(PendingTouch::Acked | PendingTouch::Reclaimed) => Some(ClaimLoss::Lost),
            // Trimmed from the stream: no other worker can be handed the
            // delivery any more, so this copy's runs continue.
            Some(PendingTouch::Trimmed) => None,
            None => {
                let unconfirmed = now.saturating_duration_since(self.last_confirmed);
                let reclaimable_at = self.last_confirmed + self.reclaim_after;
                match current {
                    // Still unconfirmed since the same touch: keep the verdict.
                    Some(
                        loss @ ClaimLoss::Unconfirmed {
                            reclaimable_at: at, ..
                        },
                    ) if at == reclaimable_at => Some(loss),
                    _ => (unconfirmed >= self.fence_after).then_some(ClaimLoss::Unconfirmed {
                        unconfirmed,
                        reclaimable_at,
                    }),
                }
            }
        };
        if verdict == current {
            return None;
        }
        self.loss.send_replace(verdict);
        verdict
    }
}

/// Abort-on-drop guard around the keepalive task spawned by
/// `spawn_event_lease_keepalive`. Dropping the guard aborts the touch loop,
/// so it stops on EVERY processing exit path — ACK, handler error, executor
/// panic — and can never keep refreshing an entry the worker is no longer
/// working on. It also hands the delivery's runs the claim fence's verdict.
struct EventKeepaliveGuard {
    touch_loop: tokio::task::JoinHandle<()>,
    claim: tokio::sync::watch::Receiver<Option<ClaimLoss>>,
    /// What the first touch, at pickup, found (`None`: it failed).
    pickup: Option<tokio::sync::oneshot::Receiver<Option<hot::queue::streams::PendingTouch>>>,
    /// The delivery's stream entry id.
    delivery_id: String,
    /// Set once the delivery's handlers are done and this worker settles it
    /// (see `settling_delivery`): the touch loop then stops without a verdict.
    settling: Arc<std::sync::atomic::AtomicBool>,
}

/// Run a delivery's `worker`, then mark the delivery as settling before the
/// queue acknowledges it. The keepalive guard outlives that acknowledgement,
/// so without the mark a touch landing just after it would find the entry
/// acknowledged and report this worker's own ACK as a lost claim.
fn settling_delivery<'a, F, Fut, R>(
    settling: Option<Arc<std::sync::atomic::AtomicBool>>,
    worker: F,
) -> impl FnOnce(Message) -> futures::future::BoxFuture<'a, Result<R, WorkerError>> + Send
where
    F: FnOnce(Message) -> Fut + Send + 'a,
    Fut: std::future::Future<Output = Result<R, WorkerError>> + Send + 'a,
    R: Send + Sync,
{
    move |message| {
        Box::pin(async move {
            let result = worker(message).await;
            if let Some(settling) = settling {
                settling.store(true, std::sync::atomic::Ordering::Release);
            }
            result
        })
    }
}

/// How long an executor waits for the pickup touch before it starts the
/// delivery anyway: past the queue's own bound on one Redis command.
const EVENT_PICKUP_TOUCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

impl EventKeepaliveGuard {
    /// The claim fence's verdict for this delivery, for its runs to watch.
    fn claim(&self) -> tokio::sync::watch::Receiver<Option<ClaimLoss>> {
        self.claim.clone()
    }

    /// The mark `settling_delivery` sets when the handlers are done.
    fn settling(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&self.settling)
    }

    /// What the first touch found, once it has answered. `None` when it
    /// failed or did not answer in time: the claim is then as unknown as it
    /// was before the pickup touch existed, and the fence takes over.
    async fn pickup_touch(&mut self) -> Option<hot::queue::streams::PendingTouch> {
        let pickup = self.pickup.take()?;
        tokio::time::timeout(EVENT_PICKUP_TOUCH_TIMEOUT, pickup)
            .await
            .ok()?
            .ok()?
    }
}

/// What an executor does with a Redis delivery it picks up, decided by the
/// first keepalive touch before any handler starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickupVerdict {
    /// The claim is confirmed, or could not be checked.
    Run,
    /// Run it as a redelivery: the runs of earlier deliveries say what is
    /// left to do.
    RunAsRedelivery,
    /// Drop this copy: no handler, no ACK, no requeue, no counted attempt.
    Drop(&'static str),
}

/// A delivery waits in the prefetch buffer and the claimer->executor handoff
/// with no keepalive, so under sustained saturation another worker can
/// reclaim it before this one picks it up. The first touch tells:
///
/// - Acknowledged: that worker also ran and settled it. Running this copy
///   would run every handler a second time, and it is not marked
///   redelivered, so nothing would look for the earlier runs.
/// - Reclaimed: that worker has it now. Starting it here would count an
///   attempt against the other worker's delivery for runs the fence stops
///   before they start.
/// - Trimmed: the entry left the stream, and one touch can't tell whether a
///   reclaim ran it first. Nobody can be handed it again and this may be the
///   last copy of the message, so dropping it could lose the event: it runs,
///   as a redelivery, so handlers that finished elsewhere are skipped.
/// - A failed touch decides nothing: the delivery runs as it always did,
///   under the claim fence.
fn pickup_verdict(first_touch: Option<hot::queue::streams::PendingTouch>) -> PickupVerdict {
    use hot::queue::streams::PendingTouch;
    match first_touch {
        Some(PendingTouch::Touched) | None => PickupVerdict::Run,
        Some(PendingTouch::Trimmed) => PickupVerdict::RunAsRedelivery,
        Some(PendingTouch::Acked) => PickupVerdict::Drop("another worker already settled it"),
        Some(PendingTouch::Reclaimed) => PickupVerdict::Drop("another worker reclaimed it"),
    }
}

impl Drop for EventKeepaliveGuard {
    fn drop(&mut self) {
        self.touch_loop.abort();
    }
}

/// Keep a claimed hot:event delivery visibly alive in the Redis PEL while
/// its (possibly many) handlers execute serially.
///
/// `min_event_orphan_idle_floor_ms` budgets one full setup (source
/// retrieval plus post-retrieval preparation including admission) plus one
/// run budget, but an N-handler event pays the per-handler cost N times
/// before the single trailing ACK. Instead of asking operators to
/// over-provision the reclaim
/// idle, the executor touches the delivery every
/// `event_keepalive_interval_ms` (ownership-guarded `XCLAIM ... JUSTID`,
/// which does not increment the delivery counter) so sibling janitors keep
/// seeing it as live.
///
/// Returns `None` for memory queues (no PEL, no orphan reclaim — nothing to
/// keep alive) and for already-consumed leases. The returned guard must live
/// exactly as long as processing: dropping it aborts the touch task.
///
/// The touch results feed the claim fence (`ClaimFence`): when a touch finds
/// the delivery gone, or none has confirmed it for `event_claim_fence_after`,
/// the delivery's runs stop.
///
/// Coverage window: from executor pickup (the first touch fires
/// immediately, resetting any idle accrued in the prefetch buffer or the
/// claimer->executor handoff) through the trailing ACK. Time spent buffered
/// BEFORE pickup is covered only by the orphan-idle floor, so under
/// sustained executor saturation a still-buffered delivery can exceed the
/// reclaim idle and be XAUTOCLAIMed — a pre-existing tail risk the
/// keepalive narrows but does not close. The first touch reports it, and
/// the executor waits for that answer before it starts the delivery (see
/// `pickup_verdict`).
fn spawn_event_lease_keepalive(
    lease: &ProcessingQueueLease<Message>,
    effective_orphan_idle_ms: u64,
    worker_id: usize,
) -> Option<EventKeepaliveGuard> {
    let keepalive = match lease {
        ProcessingQueueLease::Memory(_) => return None,
        // SQLite leases renew inside `SqliteQueueLease::process`; the durable
        // lease itself is also the handoff backstop before processing starts.
        ProcessingQueueLease::Sqlite(_) => return None,
        ProcessingQueueLease::Redis(lease) => lease.keepalive()?,
    };
    let interval =
        std::time::Duration::from_millis(event_keepalive_interval_ms(effective_orphan_idle_ms));
    let elapsed = keepalive.delivered_at().elapsed();
    // A fresh delivery picked up well inside the orphan-idle floor cannot have
    // been XAUTOCLAIMed by a sibling janitor yet (reclaim requires idle >=
    // effective_orphan_idle_ms). Skip the synchronous 0ms pickup Lua RTT in
    // that case and schedule the first keepalive at `interval - elapsed`,
    // matching `hot_task_worker`. Recovered, redelivered, or delayed-handoff
    // deliveries still run the immediate pickup touch before any handler runs.
    let safe_fresh_window = std::time::Duration::from_millis(effective_orphan_idle_ms / 4);
    let needs_pickup_touch =
        lease.recovered() || lease.timing().redelivered || elapsed >= safe_fresh_window;
    // The delivery's PEL idle clock has run since Redis handed it over, not
    // since this executor picked it up.
    let (mut fence, claim) = ClaimFence::new(
        event_claim_fence_after(effective_orphan_idle_ms),
        std::time::Duration::from_millis(effective_orphan_idle_ms),
        keepalive.delivered_at(),
    );
    let delivery_id = keepalive.msg_id().to_string();
    let (mut pickup_tx, pickup) = if needs_pickup_touch {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let settling = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handlers_done = Arc::clone(&settling);
    let initial_delay = if needs_pickup_touch {
        std::time::Duration::ZERO
    } else {
        interval.saturating_sub(elapsed)
    };
    let touch_loop = tokio::spawn(async move {
        use hot::queue::streams::PendingTouch;
        let mut delay = initial_delay;
        loop {
            tokio::time::sleep(delay).await;
            // The handlers are done and this worker is settling the delivery:
            // there is nothing left to keep alive.
            if handlers_done.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            let touch_started = tokio::time::Instant::now();
            let touched = keepalive.touch().await;
            // They finished while the touch was in flight: an entry found
            // acknowledged now is this worker's own ACK, and no run is left
            // for a verdict to stop.
            if handlers_done.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            let unconfirmed = fence.verdict().is_some();
            if let Some(loss) = fence.observe_at(
                touched.as_ref().ok().copied(),
                touch_started,
                tokio::time::Instant::now(),
            ) {
                warn!(
                    "hot.dev: WORKER {} stopping the runs of event delivery {}: {:?}",
                    worker_id,
                    keepalive.msg_id(),
                    loss
                );
            } else if unconfirmed && fence.verdict().is_none() {
                info!(
                    "hot.dev: WORKER {} confirmed its claim on event delivery {} again; its runs continue",
                    worker_id,
                    keepalive.msg_id()
                );
            }
            // The executor waits for the first answer before it starts the
            // delivery (see `pickup_verdict`); the fence has it by now.
            if let Some(pickup_tx) = pickup_tx.take() {
                let _ = pickup_tx.send(touched.as_ref().ok().copied());
            }
            match touched {
                Ok(PendingTouch::Touched) => {
                    debug!(
                        "hot.dev: WORKER {} keepalive touched event delivery {}",
                        worker_id,
                        keepalive.msg_id()
                    );
                    delay = interval;
                }
                Ok(PendingTouch::Reclaimed) => {
                    // A sibling reclaimed the entry: there is nothing left to
                    // keep alive (and touching must never steal it back).
                    warn!(
                        "hot.dev: WORKER {} keepalive stopping: another worker reclaimed event delivery {}",
                        worker_id,
                        keepalive.msg_id()
                    );
                    break;
                }
                Ok(PendingTouch::Trimmed) => {
                    // The stream's length cap trimmed the entry. Nobody else
                    // can be handed it, so its runs go on, but its idle clock
                    // can't be reset, and if this worker dies the event is
                    // not redelivered.
                    warn!(
                        "hot.dev: WORKER {} keepalive stopping: event delivery {} was trimmed from the stream; its runs continue",
                        worker_id,
                        keepalive.msg_id()
                    );
                    break;
                }
                Ok(PendingTouch::Acked) => {
                    debug!(
                        "hot.dev: WORKER {} keepalive stopping: event delivery {} was acknowledged",
                        worker_id,
                        keepalive.msg_id()
                    );
                    break;
                }
                Err(e) => {
                    // Transient Redis failure: retry at half cadence so a
                    // single failed touch (worst case one command timeout
                    // plus a reconnect) cannot stack a full extra interval
                    // onto the gap between successful touches — this keeps
                    // the margin at small configured run-timeouts too.
                    debug!(
                        "hot.dev: WORKER {} keepalive touch failed for event delivery {}: {}",
                        worker_id,
                        keepalive.msg_id(),
                        e
                    );
                    delay = interval / 2;
                }
            }
        }
    });
    Some(EventKeepaliveGuard {
        touch_loop,
        claim,
        pickup,
        delivery_id,
        settling,
    })
}

/// The touch loop of `spawn_delivery_keepalive`. Dropping it aborts the
/// loop, so it stops however processing ends.
struct DeliveryKeepalive {
    touch_loop: tokio::task::JoinHandle<()>,
    /// The delivery's stream entry id.
    delivery_id: String,
}

impl Drop for DeliveryKeepalive {
    fn drop(&mut self) {
        self.touch_loop.abort();
    }
}

/// When a delivery's first keepalive touch is due: one interval after Redis
/// delivered it, which is when its PEL idle clock started. A delivery
/// processed within the interval costs Redis nothing; one that already
/// waited that long for its executor is touched at once.
fn delivery_keepalive_first_touch(
    interval: std::time::Duration,
    since_delivery: std::time::Duration,
) -> std::time::Duration {
    interval.saturating_sub(since_delivery)
}

/// Past a queue's own bound on processing one delivery, how much longer its
/// keepalive goes on: room for the reads and writes around the bounded step.
const DELIVERY_KEEPALIVE_MARGIN: std::time::Duration = std::time::Duration::from_secs(60);

/// How long the keepalive of a hot:email delivery goes on: the send's own
/// deadline, and the margin for its claim and for recording its outcome.
const EMAIL_KEEPALIVE_CAP: std::time::Duration =
    hot::db::email_queue::SEND_DEADLINE.saturating_add(DELIVERY_KEEPALIVE_MARGIN);

/// How long the keepalive of a hot:request or hot:alert delivery goes on.
/// No one timeout bounds either: a request is a queue write, and an alert is
/// database reads and writes around sends that are each bounded (ten seconds
/// for HTTP, the send deadline for email) but not as a whole. Ten minutes is
/// beyond any that makes progress.
const UNBOUNDED_DELIVERY_KEEPALIVE_CAP: std::time::Duration = std::time::Duration::from_secs(600);

/// The wait before a delivery keepalive's next touch, due `delay` from now,
/// or `None` when that is later than `cap` after delivery: the touches have
/// run their course.
fn delivery_keepalive_next_touch(
    delay: std::time::Duration,
    since_delivery: std::time::Duration,
    cap: std::time::Duration,
) -> Option<std::time::Duration> {
    (since_delivery.saturating_add(delay) <= cap).then_some(delay)
}

/// Keep a claimed hot:request, hot:alert or hot:email delivery pending for
/// this consumer while it is processed. These queues reclaim at the
/// configured orphan idle (a minute by default), and an email send alone may
/// take five (`hot::db::email_queue::SEND_DEADLINE`): without a touch another
/// worker's janitor reclaims the entry mid-send, and for an email the
/// original's counted requeue then fails on an entry it no longer owns, which
/// loses the retry.
///
/// The cadence is the event keepalive's (`event_keepalive_interval_ms`),
/// without its claim fence: nothing here runs long enough on a blocking
/// thread to need stopping. `None` for memory and SQLite, as there.
///
/// The touches stop `cap` after delivery, however processing fares: a
/// delivery still held then is taken for hung, and from an orphan idle later
/// another worker may reclaim it, as it could before this keepalive existed.
fn spawn_delivery_keepalive(
    queue_name: &'static str,
    lease: &ProcessingQueueLease<Message>,
    orphan_idle_ms: u64,
    cap: std::time::Duration,
) -> Option<DeliveryKeepalive> {
    let ProcessingQueueLease::Redis(lease) = lease else {
        return None;
    };
    let keepalive = lease.keepalive()?;
    let delivery_id = keepalive.msg_id().to_string();
    let interval = std::time::Duration::from_millis(event_keepalive_interval_ms(orphan_idle_ms));
    let touch_loop = tokio::spawn(async move {
        use hot::queue::streams::PendingTouch;
        let mut delay =
            delivery_keepalive_first_touch(interval, keepalive.delivered_at().elapsed());
        loop {
            let since_delivery = keepalive.delivered_at().elapsed();
            let Some(wait) = delivery_keepalive_next_touch(delay, since_delivery, cap) else {
                // Still being processed at the cap, or this would not run.
                tokio::time::sleep(cap.saturating_sub(since_delivery)).await;
                warn!(
                    "hot.dev: WORKER keepalive stopping: {} delivery {} is still being processed {}s after its delivery; another worker may reclaim it",
                    queue_name,
                    keepalive.msg_id(),
                    cap.as_secs()
                );
                break;
            };
            tokio::time::sleep(wait).await;
            match keepalive.touch().await {
                Ok(PendingTouch::Touched) => delay = interval,
                Ok(PendingTouch::Acked) => break,
                Ok(gone @ (PendingTouch::Reclaimed | PendingTouch::Trimmed)) => {
                    warn!(
                        "hot.dev: WORKER keepalive stopping: {} delivery {} is no longer this worker's to touch ({:?})",
                        queue_name,
                        keepalive.msg_id(),
                        gone
                    );
                    break;
                }
                // Sooner, so one failed touch does not add a whole interval
                // to the gap between two that succeed.
                Err(error) => {
                    debug!(
                        "hot.dev: WORKER keepalive touch failed for {} delivery {}: {}",
                        queue_name,
                        keepalive.msg_id(),
                        error
                    );
                    delay = interval / 2;
                }
            }
        }
    });
    Some(DeliveryKeepalive {
        touch_loop,
        delivery_id,
    })
}

/// Whether a failed delivery stays in this consumer's pending list for its
/// own retry: after an ordinary processing error only. An infrastructure
/// retry is a new entry, and a dead letter is settled.
fn leaves_own_retry_pending(error: &WorkerError) -> bool {
    matches!(
        error.downcast_ref::<hot::queue::QueueProcessingError>(),
        Some(hot::queue::QueueProcessingError::WorkerError(_))
    )
}

/// What the executors keep for the deliveries of one queue other than
/// hot:event: the cadence of their PEL keepalive, and this worker's own
/// pending retries of that queue, which a shutdown hands to another worker
/// (see `ShutdownHandBack`). Clones share the retries.
#[derive(Clone)]
struct DeliveryWatch {
    queue_name: &'static str,
    orphan_idle_ms: u64,
    /// How long after delivery the keepalive stops.
    keepalive_cap: std::time::Duration,
    own_retries: OwnRetries,
}

impl DeliveryWatch {
    fn new(
        queue_name: &'static str,
        orphan_idle_ms: u64,
        keepalive_cap: std::time::Duration,
    ) -> Self {
        Self {
            queue_name,
            orphan_idle_ms,
            keepalive_cap,
            own_retries: OwnRetries::default(),
        }
    }

    /// As processing of `lease` begins: keep it alive, and stop listing it
    /// as a pending retry. Hold the result for as long as processing runs.
    fn begin(&self, lease: &ProcessingQueueLease<Message>) -> WatchedDelivery<'_> {
        let keepalive = spawn_delivery_keepalive(
            self.queue_name,
            lease,
            self.orphan_idle_ms,
            self.keepalive_cap,
        );
        if let Some(keepalive) = &keepalive {
            self.own_retries.take(&keepalive.delivery_id);
        }
        WatchedDelivery {
            watch: self,
            keepalive,
        }
    }
}

/// A delivery being processed under a `DeliveryWatch`.
struct WatchedDelivery<'a> {
    watch: &'a DeliveryWatch,
    keepalive: Option<DeliveryKeepalive>,
}

impl WatchedDelivery<'_> {
    /// Processing ended with `result`: a delivery it left pending for this
    /// consumer is one of its own retries from now on.
    fn end<R>(self, result: &Result<R, WorkerError>) {
        if let (Some(keepalive), Err(error)) = (&self.keepalive, result)
            && leaves_own_retry_pending(error)
        {
            self.watch.own_retries.note(&keepalive.delivery_id);
        }
    }
}

/// The hot:event deliveries of this process whose processing has begun and
/// not ended, by Redis stream entry id. A drain timeout reads it just before
/// it aborts the executors: those are the deliveries still running then (see
/// `hands_back_interrupted`).
#[derive(Clone, Default)]
struct RunningDeliveries(Arc<std::sync::Mutex<std::collections::HashSet<String>>>);

/// Held while a delivery is processed (see `RunningDeliveries::enter`).
struct RunningDelivery(RunningDeliveries, String);

impl RunningDeliveries {
    fn enter(&self, delivery_id: &str) -> RunningDelivery {
        if let Ok(mut running) = self.0.lock() {
            running.insert(delivery_id.to_string());
        }
        RunningDelivery(self.clone(), delivery_id.to_string())
    }

    fn snapshot(&self) -> Vec<String> {
        self.0
            .lock()
            .map(|running| running.iter().cloned().collect())
            .unwrap_or_default()
    }
}

impl Drop for RunningDelivery {
    fn drop(&mut self) {
        if let Ok(mut running) = self.0.0.lock() {
            running.remove(&self.1);
        }
    }
}

// Simplified approach: ensure proper build isolation without complex caching
// Each build execution will be isolated by using fresh compilation contexts

// Helper functions for creating emitter and event publisher

/// Create a emitter based on worker configuration
async fn create_emitter(
    conf: &Val,
    db_pool: &DatabasePool,
    blob_store: Option<Arc<hot::blob::BlobStore>>,
) -> Result<Option<std::sync::Arc<dyn EngineEventEmitter>>, String> {
    // Get resolved emitter configuration (hot.emitter.type in config becomes emitter.type after load_conf)
    let emitter_conf = conf.get("emitter").unwrap_or_else(Val::map_empty);

    // Get emitter type
    let emitter_type = emitter_conf.get_str("type");

    tracing::debug!(
        "create_emitter: emitter_conf={:?}, emitter_type='{}'",
        emitter_conf,
        emitter_type
    );

    // Return None if emitter type is "none" or empty
    if emitter_type == "none" || emitter_type.is_empty() {
        tracing::warn!(
            "create_emitter: returning None (type is '{}' or empty)",
            emitter_type
        );
        return Ok(None);
    }

    // Get filter configuration
    let filter_conf = emitter_conf.get("filter");

    // Create the base emitter and wrap with filtering based on type
    match emitter_type.as_str() {
        "console" => {
            tracing::debug!("create_emitter: creating console emitter");
            let console_emitter = ConsoleEngineEventEmitter::new();
            let filtered_emitter =
                hot::lang::emitter::FilteredEmitter::new(console_emitter, filter_conf.as_ref())?;
            Ok(Some(std::sync::Arc::new(filtered_emitter)))
        }
        "db" => {
            tracing::debug!("create_emitter: creating db emitter");
            // Use existing database pool instead of creating a new one
            // Note: stream_data is no longer persisted to DB - delivered via Redis Streams only
            let max_calls_per_run = emitter_conf
                .get_int_or_default(
                    "max-calls-per-run",
                    hot::lang::emitter::database::DEFAULT_MAX_CALLS_PER_RUN as i64,
                )
                .max(0) as usize;
            let db_emitter = DatabaseEngineEventEmitter::new_with_pool_and_blob_store(
                db_pool.clone(),
                blob_store,
            )
            .with_max_calls_per_run(max_calls_per_run);
            let filtered_emitter =
                hot::lang::emitter::FilteredEmitter::new(db_emitter, filter_conf.as_ref())?;
            Ok(Some(std::sync::Arc::new(filtered_emitter)))
        }
        unknown => Err(format!(
            "Unknown emitter type: {}. Available options: none, console, db",
            unknown
        )),
    }
}

/// Create a event publisher based on worker configuration
async fn create_event_publisher(
    conf: &Val,
    db_pool: &DatabasePool,
    blob_store: Option<Arc<hot::blob::BlobStore>>,
) -> Result<Option<std::sync::Arc<dyn EventPublisher>>, String> {
    // Extract queue configuration
    let queue_type_str = conf.get_str("queue.type");
    let queue_type = QueueType::from_str(&queue_type_str).unwrap_or(QueueType::Memory);

    let redis_uri_str = conf.get_str("redis.uri");
    let redis_uri = if redis_uri_str == "null" || redis_uri_str.is_empty() {
        None
    } else {
        Some(redis_uri_str)
    };

    // Extract cluster mode configuration
    let redis_cluster = conf.get_bool_or_default("redis.cluster", false);

    let serialization_str = conf.get_str("serialization.type");
    let serialization = Serialization::from_str(&serialization_str).unwrap_or_default();

    // Create database publisher with existing pool (ensures connection is ready)
    let database_publisher =
        DatabaseEventPublisher::new_with_pool_and_blob_store(db_pool.clone(), blob_store);

    // Create queue publisher with extracted configuration including cluster mode
    let queue_publisher = hot::lang::event::QueueEventPublisher::new_with_cluster(
        queue_type,
        "hot:event".to_string(),
        redis_uri,
        redis_cluster,
        serialization,
    )?;

    // Create combined publisher
    let combined_publisher =
        QueueAndDatabaseEventPublisher::new(queue_publisher, database_publisher);
    Ok(Some(std::sync::Arc::new(combined_publisher)))
}

// Helper functions for event handler execution

/// Find ALL deployed builds for active projects in an environment (for multi-project support)
async fn find_all_deployed_builds_for_env(
    db: &DatabasePool,
    env_id: &Uuid,
) -> Result<Vec<Build>, String> {
    Build::get_deployed_builds_by_env(db, env_id)
        .await
        .map_err(|e| format!("Failed to get deployed builds for environment: {}", e))
}

/// Whether the environment has a deployment this runtime can't run, made
/// with another major version of Hot.
async fn env_awaits_redeploy(db: &DatabasePool, env_id: &Uuid) -> Result<bool, String> {
    Ok(find_all_deployed_builds_for_env(db, env_id)
        .await?
        .iter()
        .any(|build| build.runtime_version_error_message().is_some()))
}

/// Extract the target function name from hot:call or hot:schedule event data
fn extract_target_function_from_event(event_data: &Val) -> Option<String> {
    // Event data structure: { "fn": "::namespace/function", "args": [...] }
    match event_data {
        Val::Map(map) => map.get(&Val::from("fn")).and_then(|v| match v {
            Val::Str(s) => Some((*s).to_string()),
            _ => None,
        }),
        _ => None,
    }
}

#[derive(Debug)]
struct ParkedEvent;
impl std::fmt::Display for ParkedEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Event is durably parked until its environment or project is active")
    }
}
impl std::error::Error for ParkedEvent {}

async fn park_event(db: &DatabasePool, message: &EventMessage) -> Result<(), WorkerError> {
    park_event_with_epoch(db, message, None).await
}
async fn park_event_with_epoch(
    db: &DatabasePool,
    message: &EventMessage,
    epoch: Option<&str>,
) -> Result<(), WorkerError> {
    park_event_until(db, message, epoch, chrono::Utc::now()).await
}

/// Park an event whose project is inactive. Replay tells an inactive project
/// by the parked row's build, and an event that names only its project has
/// none: replay would hand it straight back, to be parked again. Such an
/// event waits out the project back-off before its next try instead.
async fn park_event_for_inactive_project(
    db: &DatabasePool,
    message: &EventMessage,
) -> Result<(), WorkerError> {
    let retry_at = chrono::Utc::now() + chrono::Duration::seconds(PARKED_PROJECT_BACKOFF_SECS);
    park_event_until(db, message, None, retry_at).await
}

/// Park `message` until `leased_until`, when replay looks at it next.
async fn park_event_until(
    db: &DatabasePool,
    message: &EventMessage,
    epoch: Option<&str>,
    leased_until: chrono::DateTime<chrono::Utc>,
) -> Result<(), WorkerError> {
    let mut parked = message.clone();
    // Replayed parked events arrive as fresh queue deliveries (`redelivered == false`),
    // so mark them repeatable to ensure multi-handler runs check `earlier_deliveries`.
    parked.head.insert(
        hot::lang::event::MAY_REPEAT_HEAD.to_string(),
        "true".to_string(),
    );
    // Never persist raw webhook capability tokens in `parked_event.payload`.
    parked.body.event.event_data =
        hot::webhook_url::redact_event_data_original_urls(&parked.body.event.event_data);
    let payload = serde_json::to_string(&parked)?;
    // Always bind a fresh `leased_until` and update it on conflict so a re-park
    // that races with `replay_parked_events`'s trailing guarded DELETE
    // (`WHERE message_id=$1 AND leased_until=$2`) never matches the replay lease
    // and gets silently deleted.
    let sql = "INSERT INTO parked_event(message_id,env_id,build_id,payload,quota_epoch,leased_until) \
        VALUES($1,$2,$3,$4,$5,$6) \
        ON CONFLICT(message_id) DO UPDATE SET \
            env_id=EXCLUDED.env_id, \
            build_id=EXCLUDED.build_id, \
            payload=EXCLUDED.payload, \
            quota_epoch=EXCLUDED.quota_epoch, \
            leased_until=EXCLUDED.leased_until";
    match db {
        DatabasePool::Postgres(pool) => {
            sqlx::query(sql)
                .bind(parked.id)
                .bind(parked.body.event.env_id)
                .bind(parked.body.execution_context.build_id)
                .bind(payload)
                .bind(epoch)
                .bind(leased_until)
                .execute(pool)
                .await?;
        }
        DatabasePool::Sqlite(pool) => {
            sqlx::query(sql)
                .bind(parked.id)
                .bind(parked.body.event.env_id)
                .bind(parked.body.execution_context.build_id)
                .bind(payload)
                .bind(epoch)
                .bind(leased_until)
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}

/// The environments with parked events that may run again. Their parked rows
/// can far outnumber them, and only a few environments are ever suspended, so
/// this skips through the distinct environments on the env index instead of
/// reading every parked row on each tick.
const ADMITTED_PARKED_ENVS: &str = "WITH RECURSIVE parked(env_id) AS (
        SELECT (SELECT env_id FROM parked_event ORDER BY env_id LIMIT 1)
        UNION ALL
        SELECT (SELECT pe.env_id FROM parked_event pe WHERE pe.env_id > parked.env_id ORDER BY pe.env_id LIMIT 1)
        FROM parked WHERE parked.env_id IS NOT NULL
    )
    SELECT e.env_id FROM parked JOIN env e ON e.env_id=parked.env_id
    JOIN org o ON o.org_id=e.org_id JOIN org r ON r.org_id=CASE WHEN o.parent_org_id IS NULL THEN o.org_id ELSE o.parent_org_id END
    WHERE e.active=true AND o.active=true AND r.active=true
    AND o.lifecycle_state='active' AND r.lifecycle_state='active'";

/// How long a parked event whose project is still inactive waits before its
/// environment's next replay looks at it again, so it doesn't hold the head of
/// that environment's due rows.
const PARKED_PROJECT_BACKOFF_SECS: i64 = 300;

async fn replay_parked_events(
    db: &DatabasePool,
    queue: &ProcessingQueue<Message>,
) -> Result<(), WorkerError> {
    let now = chrono::Utc::now();
    let lease = now + chrono::Duration::seconds(90);
    let backoff = now + chrono::Duration::seconds(PARKED_PROJECT_BACKOFF_SECS);
    let envs: Vec<Uuid> = match db {
        DatabasePool::Postgres(pool) => {
            sqlx::query_scalar(ADMITTED_PARKED_ENVS)
                .fetch_all(pool)
                .await?
        }
        DatabasePool::Sqlite(pool) => {
            sqlx::query_scalar(ADMITTED_PARKED_ENVS)
                .fetch_all(pool)
                .await?
        }
    };
    // Lease an admitted environment's due rows: those whose project is active
    // for replay, the others for a back-off.
    let sql = "UPDATE parked_event SET leased_until=CASE WHEN build_id IS NULL OR EXISTS (
            SELECT 1 FROM build b JOIN project p ON p.project_id=b.project_id
            WHERE b.build_id=parked_event.build_id AND p.active=true
        ) THEN $2 ELSE $3 END
        WHERE message_id IN (
            SELECT message_id FROM parked_event WHERE env_id=$4 AND leased_until <= $1 AND (quota_epoch IS NULL OR quota_epoch <> $5)
            ORDER BY leased_until LIMIT 100
        ) AND leased_until <= $1 RETURNING message_id,payload,leased_until=$2";
    for env_id in envs {
        let env = match hot::db::Env::get_env_uncached(db, &env_id).await {
            Ok(env) => env,
            Err(error) => {
                warn!(%env_id, %error, "Skipping parked event replay for environment");
                continue;
            }
        };
        let epoch = match hot::db::Run::admission_epoch(db, env.org_id).await {
            Ok(epoch) => epoch,
            Err(error) => {
                warn!(%env_id, %error, "Skipping parked event replay: could not read admission epoch");
                continue;
            }
        };
        let rows: Vec<(Uuid, String, bool)> = match db {
            DatabasePool::Postgres(pool) => {
                match sqlx::query_as(sql)
                    .bind(now)
                    .bind(lease)
                    .bind(backoff)
                    .bind(env_id)
                    .bind(&epoch)
                    .fetch_all(pool)
                    .await
                {
                    Ok(rows) => rows,
                    Err(error) => {
                        warn!(%env_id, %error, "Failed to lease parked events for replay");
                        continue;
                    }
                }
            }
            DatabasePool::Sqlite(pool) => {
                match sqlx::query_as(sql)
                    .bind(now)
                    .bind(lease)
                    .bind(backoff)
                    .bind(env_id)
                    .bind(&epoch)
                    .fetch_all(pool)
                    .await
                {
                    Ok(rows) => rows,
                    Err(error) => {
                        warn!(%env_id, %error, "Failed to lease parked events for replay");
                        continue;
                    }
                }
            }
        };
        let delete_sql = "DELETE FROM parked_event WHERE message_id=$1 AND leased_until=$2";
        for (id, payload, _) in rows.into_iter().filter(|(_, _, replay)| *replay) {
            let mut message: EventMessage = match serde_json::from_str(&payload) {
                Ok(message) => message,
                Err(error) => {
                    warn!(message_id = %id, %env_id, %error, "Deleting corrupt parked_event row");
                    let _ = match db {
                        DatabasePool::Postgres(pool) => sqlx::query(delete_sql)
                            .bind(id)
                            .bind(lease)
                            .execute(pool)
                            .await
                            .map(|_| ()),
                        DatabasePool::Sqlite(pool) => sqlx::query(delete_sql)
                            .bind(id)
                            .bind(lease)
                            .execute(pool)
                            .await
                            .map(|_| ()),
                    };
                    continue;
                }
            };
            message.head.insert(
                hot::lang::event::MAY_REPEAT_HEAD.to_string(),
                "true".to_string(),
            );
            if let Err(error) = queue.enqueue(message.into()).await {
                warn!(message_id = %id, %env_id, %error, "Failed to enqueue replayed parked event");
                continue;
            }
            let deleted = match db {
                DatabasePool::Postgres(pool) => sqlx::query(delete_sql)
                    .bind(id)
                    .bind(lease)
                    .execute(pool)
                    .await
                    .map(|_| ()),
                DatabasePool::Sqlite(pool) => sqlx::query(delete_sql)
                    .bind(id)
                    .bind(lease)
                    .execute(pool)
                    .await
                    .map(|_| ()),
            };
            if let Err(error) = deleted {
                warn!(message_id = %id, %env_id, %error, "Failed to delete replayed parked_event row");
            }
        }
    }
    Ok(())
}

async fn hydrate_event_message_from_db(
    worker_id: usize,
    db: &DatabasePool,
    blob_store: Option<&Arc<hot::blob::BlobStore>>,
    event_message: EventMessage,
    infra_retry_backoff_ms: u64,
) -> Result<EventMessage, WorkerError> {
    let env_id = event_message.body.event.env_id;
    let event_id = event_message.body.event.event_id;

    // The queue carries a thin event envelope. Load the authoritative event
    // together with its environment/organization admission state in ONE query
    // under `Maintenance(Queue)`, then verify env_id and hydrate event_data.
    let (stored_event, joined_env_info) =
        match hot::db::event::Event::get_event_with_admitted_env(db, &event_id).await {
            Ok((stored_event, env_info)) => {
                if stored_event.env_id != env_id {
                    let err_msg = format!(
                        "Event env_id mismatch - message claims {} but event {} belongs to {}",
                        env_id, event_id, stored_event.env_id
                    );
                    error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                    return Err(worker_error(err_msg));
                }
                debug!(
                    "hot.dev: WORKER {} verified event {} belongs to env {}",
                    worker_id, event_id, env_id
                );
                (stored_event, env_info)
            }
            Err(hot::db::event::EventError::NotFound) => {
                let err_msg = format!(
                    "Event {} not found in database - cannot verify env_id",
                    event_id
                );
                error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                return Err(worker_error(err_msg));
            }
            Err(e) => {
                let err_msg = format!(
                    "Failed to verify event {} env_id - database error: {}",
                    event_id, e
                );
                error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                return Err(worker_infrastructure_retry_error(
                    err_msg,
                    infra_retry_backoff_ms,
                ));
            }
        };
    let env_info = joined_env_info.ok_or_else(|| {
        worker_infrastructure_retry_error(
            format!(
                "Failed to load authoritative environment {} for event {}: Environment not found",
                stored_event.env_id, event_id
            ),
            infra_retry_backoff_ms,
        )
    })?;
    if event_message
        .body
        .execution_context
        .org_id
        .is_some_and(|id| id != env_info.org_id)
        || event_message
            .body
            .execution_context
            .env_id
            .is_some_and(|id| id != env_info.env_id)
        || event_message.body.event.stream_id != stored_event.stream_id
        || event_message.body.execution_context.stream_id != stored_event.stream_id
    {
        return Err(worker_error(
            "Queued event scope does not match durable event ownership",
        ));
    }
    if !env_info.admitted {
        park_event(db, &event_message).await?;
        return Err(Box::new(ParkedEvent));
    }
    let scoped_db = db.with_scope(DatabaseScope::Environment {
        org_id: env_info.org_id,
        env_id: env_info.env_id,
    });
    let db = &scoped_db;
    let org_slug = Some(env_info.org_slug);

    let (target_project_id, target_project_name) =
        if let Some(project_id) = event_message.body.event.target_project_id {
            // `get_project` returns active projects only: an inactive one
            // must be found to be parked for, not taken for a missing one.
            let project = match Project::get_project_including_inactive(db, &project_id).await {
                Ok(project) => project,
                Err(hot::db::project::ProjectError::Database(e)) => {
                    return Err(worker_infrastructure_retry_error(
                        format!(
                            "Failed to load target project {} for event {}: {}",
                            project_id, event_id, e
                        ),
                        infra_retry_backoff_ms,
                    ));
                }
                Err(e) => {
                    return Err(worker_error(format!(
                        "Target project {} for event {} is invalid: {}",
                        project_id, event_id, e
                    )));
                }
            };
            if project.env_id != stored_event.env_id {
                return Err(worker_error(format!(
                    "Target project {} does not belong to event environment {}",
                    project_id, stored_event.env_id
                )));
            }
            if !project.active {
                park_event_for_inactive_project(db, &event_message)
                    .await
                    .map_err(|e| {
                        worker_infrastructure_retry_error(
                            format!("Failed to park event for inactive project: {e}"),
                            infra_retry_backoff_ms,
                        )
                    })?;
                return Err(Box::new(ParkedEvent));
            }
            (Some(project.project_id), Some(project.name))
        } else {
            (None, None)
        };

    let claimed_context = &event_message.body.execution_context;
    let persisted_target_build_id = stored_event
        .event_data
        .get("_hot_target_build_id")
        .and_then(|value| value.as_str())
        .map(|value| {
            value.parse::<Uuid>().map_err(|e| {
                worker_error(format!(
                    "Persisted target build for event {} is invalid: {}",
                    event_id, e
                ))
            })
        })
        .transpose()?;
    if let (Some(persisted), Some(claimed)) = (persisted_target_build_id, claimed_context.build_id)
        && persisted != claimed
    {
        return Err(worker_error(format!(
            "Queued target build does not match persisted event {}",
            event_id
        )));
    }
    let target_build_id = persisted_target_build_id.or(claimed_context.build_id);
    let authoritative_build = if let Some(build_id) = target_build_id {
        // Load target build and its owning project (including inactive) in one
        // scoped PostgreSQL transaction.
        let (build, project) =
            match Build::get_build_with_project_including_inactive(db, &build_id).await {
                Ok((build, Some(project))) => (build, project),
                Ok((build, None)) => {
                    return Err(worker_error(format!(
                        "Project {} for target build {} is invalid: Project not found",
                        build.project_id, build_id
                    )));
                }
                Err(hot::db::build::BuildError::Database(e)) => {
                    return Err(worker_infrastructure_retry_error(
                        format!(
                            "Failed to load target build {} for event {}: {}",
                            build_id, event_id, e
                        ),
                        infra_retry_backoff_ms,
                    ));
                }
                Err(e) => {
                    return Err(worker_error(format!(
                        "Target build {} for event {} is invalid: {}",
                        build_id, event_id, e
                    )));
                }
            };
        if project.env_id != stored_event.env_id {
            return Err(worker_error(format!(
                "Target build {} does not belong to event environment {}",
                build_id, stored_event.env_id
            )));
        }
        if target_project_id.is_some_and(|project_id| project_id != build.project_id) {
            return Err(worker_error(format!(
                "Target build {} does not belong to target project",
                build_id
            )));
        }
        Some((build, project))
    } else {
        None
    };
    if authoritative_build
        .as_ref()
        .is_some_and(|(_, project)| !project.active)
    {
        park_event_for_inactive_project(db, &event_message)
            .await
            .map_err(|e| {
                worker_infrastructure_retry_error(
                    format!("Failed to park event for inactive project: {e}"),
                    infra_retry_backoff_ms,
                )
            })?;
        return Err(Box::new(ParkedEvent));
    }
    if !(0..=100).contains(&claimed_context.retry_attempt) {
        return Err(worker_error(format!(
            "Invalid retry attempt {} for event {}",
            claimed_context.retry_attempt, event_id
        )));
    }
    if let Some(origin_run_id) = claimed_context.origin_run_id {
        let origin = hot::db::run::Run::get_run(db, &origin_run_id)
            .await
            .map_err(|e| {
                worker_error(format!(
                    "Origin run {} for event {} is invalid: {}",
                    origin_run_id, event_id, e
                ))
            })?;
        if origin.env_id != stored_event.env_id {
            return Err(worker_error(format!(
                "Origin run {} does not belong to event environment {}",
                origin_run_id, stored_event.env_id
            )));
        }
    }

    let event_data: Val = serde_json::from_value(stored_event.event_data).map_err(|e| {
        let err_msg = format!(
            "Invalid event_data for event {} - cannot hydrate queued event: {}",
            event_id, e
        );
        error!("hot.dev: WORKER {} {}", worker_id, err_msg);
        worker_error(err_msg)
    })?;

    // Rehydrate spilled blob references before the payload reaches handler
    // code. Executable payloads fail closed: a BlobRef the store cannot
    // resolve (missing, inactive, or wrong tenant) fails the event rather
    // than silently handing user code a ref map.
    let event_data = if hot::blob::contains_blob_ref(&event_data) {
        let Some(store) = blob_store else {
            let err_msg = format!(
                "Event {} contains blob references but blob storage is not configured - cannot hydrate",
                event_id
            );
            error!("hot.dev: WORKER {} {}", worker_id, err_msg);
            return Err(worker_error(err_msg));
        };
        let scope = hot::blob::BlobScope {
            org_id: env_info.org_id,
            env_id: Some(stored_event.env_id),
            run_id: None,
        };
        let budget = hot::blob::RehydrateBudget::from_config(store.config());
        store
            .rehydrate_blob_refs(event_data, scope, budget)
            .await
            .map_err(|e| {
                let err_msg = format!(
                    "Failed to rehydrate blob references for event {}: {}",
                    event_id, e
                );
                error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                worker_error(err_msg)
            })?
    } else {
        event_data
    };

    // Webhook original-url values are persisted token-redacted; the queue
    // envelope carries the raw URL. Re-attach it for delivery — verifiers
    // hash the exact URL the provider called. Slots the envelope cannot
    // corroborate are dropped so verifiers fail closed on absence instead
    // of hashing a placeholder.
    let mut event_data = event_data;
    hot::webhook_url::restore_event_data_original_urls(
        &mut event_data,
        &event_message.body.event.event_data,
    );

    let run_type_id = match stored_event.event_type.as_str() {
        "hot:call" => hot::db::run::RunType::Call.as_id(),
        "hot:schedule" => hot::db::run::RunType::Schedule.as_id(),
        _ => hot::db::run::RunType::Event.as_id(),
    };
    let secret_value_hashes = claimed_context.secret_value_hashes.clone();
    let mut execution_context = ExecutionContext::new_with_event_and_origin(
        claimed_context.run_id,
        stored_event.stream_id,
        run_type_id,
        Some(stored_event.env_id),
        Some(stored_event.created_by_user_id),
        Some(env_info.org_id),
        authoritative_build
            .as_ref()
            .map(|(build, _)| build.build_id),
        Some(stored_event.event_id),
        claimed_context.origin_run_id,
    )
    .with_env_name(Some(env_info.env_name))
    .with_org_slug(org_slug)
    .with_project(
        authoritative_build
            .as_ref()
            .map(|(build, _)| build.project_id),
        authoritative_build
            .as_ref()
            .map(|(_, project)| project.name.clone()),
    )
    .with_build_hash(
        authoritative_build
            .as_ref()
            .map(|(build, _)| build.hash.clone()),
    )
    .with_retry_attempt(claimed_context.retry_attempt)
    .with_access_id(stored_event.access_id);
    execution_context.secret_value_hashes = secret_value_hashes;

    Ok(EventMessage {
        body: hot::lang::event::queue::EventMessageBody {
            event: hot::lang::event::Event {
                event_id: stored_event.event_id,
                env_id: stored_event.env_id,
                stream_id: stored_event.stream_id,
                event_type: stored_event.event_type,
                event_data,
                event_time: stored_event.event_time,
                target_project_id,
                target_project_name,
            },
            execution_context,
        },
        ..event_message
    })
}

/// Whether an event with nothing to run waits for a deployment: one is under
/// way, or the environment's handlers for the event aren't the ones in `found`
/// any more. A build can finish activating after `found` was read and before the
/// first check, which then sees no deployment. Its handlers are what the event
/// is for.
async fn should_defer_missing_event_handlers(
    worker_id: usize,
    db: &DatabasePool,
    env_id: &Uuid,
    event_type: &str,
    found: &[Uuid],
    infra_retry_backoff_ms: u64,
) -> Result<bool, WorkerError> {
    let deployment_in_progress = Build::has_deployment_in_progress(db, env_id)
        .await
        .map_err(|e| {
            let err_msg = format!(
                "Failed to inspect deployed builds before handling missing event handlers for '{}': {}",
                event_type, e
            );
            error!("hot.dev: WORKER {} {}", worker_id, err_msg);
            worker_infrastructure_retry_error(err_msg, infra_retry_backoff_ms)
        })?;

    if deployment_in_progress {
        debug!(
            "hot.dev: WORKER {} deferring event '{}' while bundle deployment preparation is in progress",
            worker_id, event_type
        );
        return Ok(true);
    }

    let now = EventHandler::read_event_handlers_by_env_and_event_type(db, env_id, event_type)
        .await
        .map_err(|e| {
            let err_msg = format!(
                "Failed to look again for event handlers for '{}': {}",
                event_type, e
            );
            error!("hot.dev: WORKER {} {}", worker_id, err_msg);
            worker_infrastructure_retry_error(err_msg, infra_retry_backoff_ms)
        })?;
    let appeared = now
        .iter()
        .any(|handler| !found.contains(&handler.event_handler_id));
    if appeared {
        info!(
            "hot.dev: WORKER {} deferring event '{}': a build went live while its handlers were looked up",
            worker_id, event_type
        );
    }

    Ok(appeared)
}

async fn acknowledge_unhandled_event_if_stable(
    worker_id: usize,
    db: &DatabasePool,
    env_id: &Uuid,
    event_type: &str,
    found: &[Uuid],
    err_msg: String,
    infra_retry_backoff_ms: u64,
) -> Result<(), WorkerError> {
    if should_defer_missing_event_handlers(
        worker_id,
        db,
        env_id,
        event_type,
        found,
        infra_retry_backoff_ms,
    )
    .await?
    {
        return Err(worker_infrastructure_retry_error(
            err_msg,
            infra_retry_backoff_ms,
        ));
    }

    debug!(
        "hot.dev: WORKER {} {}; acknowledging event as unhandled",
        worker_id, err_msg
    );
    Ok(())
}

/// What notification deliveries send through, built once per worker process.
/// An SMTP sender owns a connection pool: one per message would pay for a new
/// connection, TLS handshake, and login each time, which relays throttle, and
/// log a misconfiguration once per message.
struct NotificationSenders {
    app_email: hot::email::EmailSender,
    alert_email: hot::email::EmailSender,
    alert_email_config: hot::email::EmailConfig,
    alert_destinations: hot::outbound::DestinationPolicy,
}

impl NotificationSenders {
    fn from_conf(conf: &Val) -> Self {
        Self {
            app_email: hot::email::EmailSender::from_conf(conf),
            alert_email: hot::email::EmailSender::alerts_from_conf(conf),
            alert_email_config: hot::email::EmailConfig::alerts_from_conf(conf),
            alert_destinations: hot::outbound::DestinationPolicy::for_alert_delivery(conf),
        }
    }
}

async fn process_alert_delivery_message(
    worker_id: usize,
    db: Arc<DatabasePool>,
    senders: Arc<NotificationSenders>,
    message: Message,
) -> Result<(), WorkerError> {
    let db = Arc::new(db.with_scope(DatabaseScope::Maintenance {
        operation: MaintenanceOperation::Alerts,
        org_id: None,
    }));
    let alert_msg: hot::lang::event::queue::AlertDeliveryMessage =
        message.try_into().map_err(|e: String| worker_error(e))?;

    tracing::debug!(
        "hot.dev: WORKER {} processing alert delivery {} from hot:alert queue",
        worker_id,
        alert_msg.body.alert_delivery_id
    );

    let http_client = alert_http_client();

    let email_sender_ref: Option<&dyn hot::db::alert::AlertEmailSender> =
        if senders.alert_email.is_available() {
            Some(&senders.alert_email)
        } else {
            None
        };

    match hot::db::alert::process_single_alert_delivery(
        &db,
        &http_client,
        senders.alert_destinations.clone(),
        email_sender_ref,
        &senders.alert_email_config,
        &alert_msg.body.alert_delivery_id,
    )
    .await
    {
        Ok(success) => {
            if success {
                tracing::info!(
                    "Alert delivery {} sent successfully",
                    alert_msg.body.alert_delivery_id
                );
            } else {
                tracing::warn!(
                    "Alert delivery {} failed (DB retry state owns redelivery if attempts remain)",
                    alert_msg.body.alert_delivery_id
                );
            }
            Ok(())
        }
        Err(e) => {
            tracing::error!(
                "Alert delivery {} processing error: {}",
                alert_msg.body.alert_delivery_id,
                e
            );
            Err(worker_error(e.to_string()))
        }
    }
}

/// Deliveries one message of an app email gets: the queues' retry limit,
/// which the counted redeliveries below spend. An email whose message spent
/// them on failures that may pass is left to the recovery sweep, which
/// enqueues it again until `hot::db::email_queue::RECOVERY_WINDOW` ends.
const EMAIL_SEND_ATTEMPTS: usize = 3;

/// First backoff after an app email's send failed; it grows to
/// `EMAIL_RETRY_MAX_BACKOFF_MS`, so the attempts span a relay's short outage
/// or greylisting instead of all landing within it.
const EMAIL_RETRY_BACKOFF_MS: u64 = 30_000;
const EMAIL_RETRY_MAX_BACKOFF_MS: u64 = 600_000;

/// Where an app email's delivery stands in its retry budget.
#[derive(Clone, Copy, Debug)]
struct EmailAttempt {
    /// Deliveries that already counted toward the retry limit.
    prior_attempts: usize,
    /// Whether a failure of this delivery is the message's last one.
    last: bool,
}

impl EmailAttempt {
    fn of(lease: &ProcessingQueueLease<Message>) -> Self {
        Self::after(lease.prior_attempts(), lease.last_attempt())
    }

    fn after(prior_attempts: usize, queue_last_attempt: bool) -> Self {
        Self {
            prior_attempts,
            last: queue_last_attempt || prior_attempts + 1 >= EMAIL_SEND_ATTEMPTS,
        }
    }
}

/// What a failed app email send leads to.
#[derive(Debug, PartialEq)]
enum EmailSendFailure {
    /// Deliver the message again after the backoff, counted.
    Retry { backoff_ms: u64 },
    /// The message's attempts are spent on a failure that may pass: the
    /// email is pending again and the message acknowledged. The recovery
    /// sweep enqueues the email again, each time later, and fails it once it
    /// is older than the recovery window.
    LeaveToSweep,
    /// Record the failure on the `email_queue` row and acknowledge the
    /// message: no retry can send it.
    Failed,
}

fn email_send_failure(error: &hot::email::EmailError, attempt: EmailAttempt) -> EmailSendFailure {
    match error {
        hot::email::EmailError::SendFailed(_) if attempt.last => EmailSendFailure::LeaveToSweep,
        hot::email::EmailError::SendFailed(_) => EmailSendFailure::Retry {
            backoff_ms: growing_backoff_ms(
                EMAIL_RETRY_BACKOFF_MS,
                EMAIL_RETRY_MAX_BACKOFF_MS,
                attempt.prior_attempts,
            ),
        },
        hot::email::EmailError::Rejected(_) | hot::email::EmailError::NotConfigured => {
            EmailSendFailure::Failed
        }
    }
}

/// What a delivery of an app email does, from its try at the email's send
/// claim (see `EmailQueueEntry::claim_send`).
#[derive(Debug, PartialEq)]
enum EmailDelivery {
    /// This delivery holds the claim: send the email.
    Send,
    /// Another delivery has or had the email: acknowledge the message
    /// without sending.
    Skip,
    /// The claim could not be tried: deliver the message again later.
    RetryClaim(String),
}

fn email_delivery_for_claim(
    claim: Result<bool, hot::db::email_queue::EmailQueueError>,
) -> EmailDelivery {
    match claim {
        Ok(true) => EmailDelivery::Send,
        Ok(false) => EmailDelivery::Skip,
        Err(error) => EmailDelivery::RetryClaim(error.to_string()),
    }
}

/// Why a delivery that lost the send claim has nothing to send, from the
/// email's row as read after.
fn lost_email_claim_reason(
    status_id: Result<i16, hot::db::email_queue::EmailQueueError>,
) -> &'static str {
    use hot::db::email_queue::{EmailQueueError, EmailQueueStatus};

    match status_id {
        Ok(status_id) if status_id == EmailQueueStatus::Sending as i16 => {
            "another delivery is sending it"
        }
        Ok(status_id) if status_id == EmailQueueStatus::Sent as i16 => {
            "another message for it was already sent"
        }
        Ok(status_id) if status_id == EmailQueueStatus::Failed as i16 => {
            "it was already given up as failed"
        }
        Err(EmailQueueError::NotFound) => "its email_queue row is gone",
        // Pending again (the other delivery's send failed and will be
        // retried), or unreadable.
        Ok(_) | Err(EmailQueueError::Database(_)) => "another delivery claimed it",
    }
}

/// Pauses between tries to record an app email's outcome on its row. With
/// the send they stay well inside `SENDING_STALE_AFTER`.
const EMAIL_SETTLE_RETRY_DELAYS_MS: [u64; 3] = [250, 1_000, 3_000];

/// Run `write`, an update of an app email's row, again after each of
/// `delays_ms` while the database refuses it.
async fn settle_email_row<T, F, Fut>(
    delays_ms: &[u64],
    mut write: F,
) -> Result<T, hot::db::email_queue::EmailQueueError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, hot::db::email_queue::EmailQueueError>>,
{
    let mut delays_ms = delays_ms.iter();
    loop {
        match write().await {
            Ok(written) => return Ok(written),
            Err(error) => {
                let Some(delay_ms) = delays_ms.next() else {
                    return Err(error);
                };
                tokio::time::sleep(std::time::Duration::from_millis(*delay_ms)).await;
            }
        }
    }
}

/// How the send of an app email a delivery claimed ended, for its row.
#[derive(Clone, Copy)]
enum EmailOutcome<'a> {
    Sent,
    /// Failed for now: pending again, for the retry delivery or a message
    /// the recovery sweep enqueues to claim.
    Retry(&'a str),
    Failed(&'a str),
}

/// Record `outcome` on the row of an app email this delivery claimed, which
/// ends the claim. When the database refuses through every retry the row
/// stays `sending` and `holds_claim` set: only the recovery sweep's
/// `SENDING_STALE_AFTER` bound, never the pending grace, then sends it again.
async fn settle_claimed_email(
    db: &DatabasePool,
    email_queue_id: &Uuid,
    holds_claim: &std::sync::atomic::AtomicBool,
    outcome: EmailOutcome<'_>,
) {
    use hot::db::email_queue::{EmailQueueEntry, SENDING_STALE_AFTER};

    let written = settle_email_row(&EMAIL_SETTLE_RETRY_DELAYS_MS, || async move {
        match outcome {
            EmailOutcome::Sent => EmailQueueEntry::mark_sent(db, email_queue_id).await,
            EmailOutcome::Retry(error) => {
                EmailQueueEntry::release_send(db, email_queue_id, error).await
            }
            EmailOutcome::Failed(error) => {
                EmailQueueEntry::mark_failed(db, email_queue_id, error).await
            }
        }
    })
    .await;
    match (written, outcome) {
        (Ok(()), _) => holds_claim.store(false, std::sync::atomic::Ordering::SeqCst),
        (Err(error), EmailOutcome::Sent) => error!(
            "hot.dev: WORKER app email {} was sent, but that could not be recorded; it stays in sending and may be sent again after {} minutes: {}",
            email_queue_id,
            SENDING_STALE_AFTER.num_minutes(),
            error
        ),
        (Err(error), _) => error!(
            "hot.dev: WORKER could not record the failed send of app email {}; it stays in sending for {} minutes: {}",
            email_queue_id,
            SENDING_STALE_AFTER.num_minutes(),
            error
        ),
    }
}

/// Process one claimed app email delivery, and settle its `email_queue` row
/// if the queue dead-letters the message instead of delivering it.
async fn process_email_lease(
    worker_id: usize,
    db: Arc<DatabasePool>,
    senders: Arc<NotificationSenders>,
    lease: ProcessingQueueLease<Message>,
) {
    let attempt = EmailAttempt::of(&lease);
    let process_db = Arc::clone(&db);
    // Set while this delivery holds the email's send claim.
    let holds_claim = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let claim = Arc::clone(&holds_claim);
    let Err(error) = lease
        .process(|message| async move {
            process_email_message(worker_id, process_db, senders, message, attempt, &claim).await
        })
        .await
    else {
        return;
    };
    let Some(hot::queue::QueueProcessingError::DeadLettered(message)) =
        error.downcast_ref::<hot::queue::QueueProcessingError>()
    else {
        // A send failure was logged where it happened.
        debug!("hot.dev: WORKER {} email queue error: {}", worker_id, error);
        return;
    };
    let claimed = holds_claim.load(std::sync::atomic::Ordering::SeqCst);
    settle_dead_lettered_email(worker_id, &db, message.decode::<Message>(), claimed).await;
}

/// A dead-lettered app email (`message`, as decoded from the queue) is never
/// sent by that message. With `claimed`, this delivery left the email's
/// `email_queue` row in `sending` and no one else settles it: the row fails.
/// Without, the row is not this delivery's to fail. A pending one can be
/// between the retries of another message for the email (the recovery sweep
/// enqueues more than one), and the sweep enqueues it again or, past the
/// recovery window, fails it; one in `sending` is another delivery's.
async fn settle_dead_lettered_email(
    worker_id: usize,
    db: &DatabasePool,
    message: Result<Message, String>,
    claimed: bool,
) {
    use hot::db::email_queue::{EmailQueueEntry, EmailQueueStatus, RECOVERY_WINDOW};

    let email_msg = message.and_then(hot::lang::event::queue::EmailMessage::try_from);
    let email_msg = match email_msg {
        Ok(email_msg) => email_msg,
        Err(e) => {
            error!(
                "hot.dev: WORKER {} an app email was moved to the dead-letter queue and could not be read: {}",
                worker_id, e
            );
            return;
        }
    };
    let email_queue_id = email_msg.body.email_queue_id;
    error!(
        "hot.dev: WORKER {} app email {} (to: {}) exhausted its delivery attempts and was moved to the dead-letter queue",
        worker_id, email_queue_id, email_msg.body.to_address
    );
    let db = db.with_scope(DatabaseScope::Maintenance {
        operation: MaintenanceOperation::Email,
        org_id: None,
    });
    if !claimed {
        // Sent, failed with the reason its last attempt recorded, held by
        // another delivery, or pending: only the last still needs sending.
        let status_id = EmailQueueEntry::get_by_id(&db, &email_queue_id)
            .await
            .map(|entry| entry.status_id);
        if matches!(status_id, Ok(status_id) if status_id == EmailQueueStatus::Pending as i16) {
            warn!(
                "hot.dev: WORKER {} dead-lettered app email {} is still pending: another message for it or the recovery sweep sends it, or the sweep fails it once it is {} hours old",
                worker_id,
                email_queue_id,
                RECOVERY_WINDOW.num_hours()
            );
        }
        return;
    }
    if let Err(e) = EmailQueueEntry::fail_sending(
        &db,
        &email_queue_id,
        "Exhausted its delivery attempts; moved to the dead-letter queue",
    )
    .await
    {
        warn!(
            "hot.dev: WORKER {} could not mark dead-lettered app email {} as failed; the recovery sweep settles it: {}",
            worker_id, email_queue_id, e
        );
    }
}

/// Deliver one message of an app email: claim the email's send, send it, and
/// record the outcome on its row. `holds_claim` is set while this delivery
/// holds the claim, and still set on return only if the outcome could not be
/// recorded.
async fn process_email_message(
    worker_id: usize,
    db: Arc<DatabasePool>,
    senders: Arc<NotificationSenders>,
    message: Message,
    attempt: EmailAttempt,
    holds_claim: &std::sync::atomic::AtomicBool,
) -> Result<(), WorkerError> {
    use hot::db::email_queue::{EmailQueueEntry, RECOVERY_WINDOW, SEND_DEADLINE};

    let db = Arc::new(db.with_scope(DatabaseScope::Maintenance {
        operation: MaintenanceOperation::Email,
        org_id: None,
    }));
    let email_msg: hot::lang::event::queue::EmailMessage =
        message.try_into().map_err(|e: String| worker_error(e))?;
    let email_queue_id = email_msg.body.email_queue_id;

    tracing::debug!(
        "hot.dev: WORKER {} processing app email to {} from hot:email queue",
        worker_id,
        email_msg.body.to_address
    );

    // More than one message can carry the same email: the recovery sweep
    // enqueues a pending email again once its message is overdue, which a
    // message waiting out a backlog or a retry backoff also is. The claim is
    // one conditional update of the `email_queue` row, so of the deliveries
    // that get here together one sends; without the claim's answer nothing
    // is sent blindly.
    match email_delivery_for_claim(EmailQueueEntry::claim_send(&db, &email_queue_id).await) {
        EmailDelivery::Send => holds_claim.store(true, std::sync::atomic::Ordering::SeqCst),
        EmailDelivery::Skip => {
            let why = lost_email_claim_reason(
                EmailQueueEntry::get_by_id(&db, &email_queue_id)
                    .await
                    .map(|entry| entry.status_id),
            );
            tracing::warn!(
                "hot.dev: WORKER {} skips app email {} (to: {}): {}",
                worker_id,
                email_queue_id,
                email_msg.body.to_address,
                why
            );
            return Ok(());
        }
        EmailDelivery::RetryClaim(error) => {
            return Err(worker_infrastructure_retry_error(
                format!(
                    "Cannot claim app email {} before sending it: {}",
                    email_queue_id, error
                ),
                SETUP_FAILURE_BACKOFF_MS,
            ));
        }
    }

    // The row is `sending` from here, and every way out settles it.
    let sender = &senders.app_email;
    if !sender.is_available() {
        let reason = EmailOutcome::Failed(sender.unavailable_reason());
        settle_claimed_email(&db, &email_queue_id, holds_claim, reason).await;
        return Ok(());
    }

    let email = hot::email::Email {
        to: email_msg.body.to_address.clone(),
        subject: email_msg.body.subject.clone(),
        html: email_msg.body.html_body.clone(),
        text: email_msg.body.text_body.clone(),
    };

    // A provider's own timeouts bound the steps of a send; the deadline
    // bounds the send, which the sweep's stuck-row bound relies on.
    let sent = tokio::time::timeout(
        SEND_DEADLINE,
        sender.send_email_with_from(&email, &email_msg.body.from_address),
    )
    .await
    .unwrap_or_else(|_| {
        Err(hot::email::EmailError::SendFailed(format!(
            "the email provider did not answer within {}s",
            SEND_DEADLINE.as_secs()
        )))
    });
    match sent {
        Ok(()) => {
            settle_claimed_email(&db, &email_queue_id, holds_claim, EmailOutcome::Sent).await;
            Ok(())
        }
        Err(e) => match email_send_failure(&e, attempt) {
            // The queue holds the message through the backoff, which grows
            // with each attempt: retries moments apart all meet the same
            // relay outage.
            EmailSendFailure::Retry { backoff_ms } => {
                tracing::warn!(
                    "hot.dev: WORKER {} failed to send app email {} (to: {}), attempt {} of {}, will retry in {}s: {}",
                    worker_id,
                    email_queue_id,
                    email_msg.body.to_address,
                    attempt.prior_attempts + 1,
                    EMAIL_SEND_ATTEMPTS,
                    backoff_ms / 1_000,
                    e
                );
                let reason = e.to_string();
                let retry = EmailOutcome::Retry(&reason);
                settle_claimed_email(&db, &email_queue_id, holds_claim, retry).await;
                Err(worker_counted_redelivery_error(
                    format!("app email send failed for {}: {}", email_queue_id, e),
                    backoff_ms,
                ))
            }
            // Acknowledged, not dead-lettered: the row is the record, and
            // the sweep sends a new message for it.
            EmailSendFailure::LeaveToSweep => {
                tracing::warn!(
                    "hot.dev: WORKER {} failed to send app email {} (to: {}), attempt {} of {} for this message; the recovery sweep retries it until it is {} hours old: {}",
                    worker_id,
                    email_queue_id,
                    email_msg.body.to_address,
                    attempt.prior_attempts + 1,
                    EMAIL_SEND_ATTEMPTS,
                    RECOVERY_WINDOW.num_hours(),
                    e
                );
                let reason = e.to_string();
                let retry = EmailOutcome::Retry(&reason);
                settle_claimed_email(&db, &email_queue_id, holds_claim, retry).await;
                Ok(())
            }
            EmailSendFailure::Failed => {
                tracing::error!(
                    "hot.dev: WORKER {} gave up sending app email {} (to: {}) after {} attempt(s): {}",
                    worker_id,
                    email_queue_id,
                    email_msg.body.to_address,
                    attempt.prior_attempts + 1,
                    e
                );
                let reason = e.to_string();
                let failed = EmailOutcome::Failed(&reason);
                settle_claimed_email(&db, &email_queue_id, holds_claim, failed).await;
                Ok(())
            }
        },
    }
}

/// IDs extracted from an orphaned queue message
#[derive(Debug, Clone)]
struct OrphanedMessageIds {
    /// The event_id (message.id for EventMessage)
    event_id: uuid::Uuid,
    /// The stream_id from execution_context (if available)
    stream_id: Option<uuid::Uuid>,
}

/// Extract event_id and stream_id from orphaned queue data.
/// The data might be either:
/// - A raw Message (JSON)
/// - A RetryWrapper<Message> (JSON, from the retry mechanism)
/// - Zstd compressed version of either
fn extract_ids_from_orphaned_data(raw_bytes: &[u8]) -> Option<OrphanedMessageIds> {
    use hot::data::msg::Message;
    use serde::Deserialize;
    use std::io::Read;

    const MAX_ORPHANED_MESSAGE_BYTES: u64 = 8 * 1024 * 1024;

    // RetryWrapper structure (matches the one in queue/redis.rs)
    #[derive(Deserialize)]
    struct RetryWrapper<T> {
        item: T,
        #[allow(dead_code)]
        retry_count: usize,
    }

    // Helper to extract stream_id from message body
    fn extract_stream_id(msg: &Message) -> Option<uuid::Uuid> {
        // Try execution_context.stream_id first
        if let Some(ctx) = msg.body.get("execution_context")
            && let Some(stream_id_val) = ctx.get("stream_id")
        {
            let id_str = stream_id_val.get_str("");
            if !id_str.is_empty()
                && let Ok(uuid) = uuid::Uuid::parse_str(&id_str)
            {
                return Some(uuid);
            }
        }
        // Try event.stream_id as fallback
        if let Some(event) = msg.body.get("event")
            && let Some(stream_id_val) = event.get("stream_id")
        {
            let id_str = stream_id_val.get_str("");
            if !id_str.is_empty()
                && let Ok(uuid) = uuid::Uuid::parse_str(&id_str)
            {
                return Some(uuid);
            }
        }
        None
    }

    // Helper to create OrphanedMessageIds from a Message
    fn ids_from_message(msg: &Message) -> OrphanedMessageIds {
        OrphanedMessageIds {
            event_id: msg.id,
            stream_id: extract_stream_id(msg),
        }
    }

    // Try to decompress if it's zstd compressed
    // Zstd magic number: 0x28, 0xB5, 0x2F, 0xFD
    let data = if raw_bytes.len() >= 4 && raw_bytes[0..4] == [0x28, 0xb5, 0x2f, 0xfd] {
        // Zstd compressed - decompress first
        let decoder = match zstd::Decoder::new(raw_bytes) {
            Ok(d) => d,
            Err(_) => return None,
        };
        let mut buf = Vec::new();
        if decoder
            .take(MAX_ORPHANED_MESSAGE_BYTES + 1)
            .read_to_end(&mut buf)
            .is_err()
            || buf.len() as u64 > MAX_ORPHANED_MESSAGE_BYTES
        {
            return None;
        }
        buf
    } else {
        raw_bytes.to_vec()
    };

    // Try to deserialize as RetryWrapper<Message> first (JSON)
    if let Ok(wrapper) = serde_json::from_slice::<RetryWrapper<Message>>(&data) {
        return Some(ids_from_message(&wrapper.item));
    }

    // Try to deserialize as raw Message (JSON)
    if let Ok(msg) = serde_json::from_slice::<Message>(&data) {
        return Some(ids_from_message(&msg));
    }

    // Could not extract IDs
    tracing::debug!("Could not extract IDs from orphaned data");
    None
}

/// The failure of a run whose event its stopped worker left and queue
/// recovery dead-lettered. The SQLite event queue dead-letters only events
/// that stopped their worker while running alone (see `CrashQuarantine`).
const CRASHED_EVENT_DEAD_LETTERED: &str = "The worker stopped while running this event, each time it ran alone, until the event exhausted its queue retry limit";

/// What queue recovery did with orphaned event messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrphanedEvents {
    /// Requeued: each event runs again, under the same handler run ids.
    Requeued,
    /// Dead-lettered: the events don't run again.
    DeadLettered,
}

async fn reconcile_orphaned_event_runs(
    db: &DatabasePool,
    messages: &[RecoveredQueueMessage],
    reason: &str,
    orphaned: OrphanedEvents,
) {
    let orphans = messages
        .iter()
        .filter_map(|message| extract_ids_from_orphaned_data(message.payload()));
    settle_orphaned_event_runs(db, orphans, reason, orphaned).await;
}

/// A dead-lettered event is never run again: fail the runs its earlier
/// deliveries left running (a worker that died mid-run) instead of leaving
/// them to the 25-hour reaper. Only its own runs: unlike after a crash, the
/// run that sent it, in the same stream, may well still be running.
async fn settle_dead_lettered_event_runs(db: &DatabasePool, payload: &[u8]) {
    let Some(ids) = extract_ids_from_orphaned_data(payload) else {
        return;
    };
    match hot::db::run::Run::fail_orphaned_runs_by_event_id(
        db,
        &ids.event_id,
        "The event exhausted its delivery retries and was moved to the dead-letter queue",
    )
    .await
    {
        Ok(0) => {}
        Ok(failed) => info!(
            "hot.dev: WORKER marked {} run(s) of dead-lettered event {} as failed",
            failed, ids.event_id
        ),
        Err(error) => warn!(
            "hot.dev: WORKER failed to settle the runs of dead-lettered event {}: {}",
            ids.event_id, error
        ),
    }
}

async fn settle_orphaned_event_runs(
    db: &DatabasePool,
    orphans: impl IntoIterator<Item = OrphanedMessageIds>,
    reason: &str,
    orphaned: OrphanedEvents,
) {
    let mut event_ids = ahash::AHashSet::new();
    let mut stream_ids = ahash::AHashSet::new();
    for ids in orphans {
        event_ids.insert(ids.event_id);
        if let Some(stream_id) = ids.stream_id {
            stream_ids.insert(stream_id);
        }
    }

    for event_id in &event_ids {
        let own_runs = match orphaned {
            OrphanedEvents::Requeued => {
                hot::db::run::Run::hold_orphaned_runs_for_redelivery(db, event_id).await
            }
            OrphanedEvents::DeadLettered => {
                hot::db::run::Run::fail_orphaned_runs_by_event_id(db, event_id, reason).await
            }
        };
        match own_runs {
            Ok(0) => {}
            Ok(count) => info!(
                "hot.dev: WORKER marked {} orphaned run(s) as {} for event {}",
                count,
                if orphaned == OrphanedEvents::Requeued {
                    "pending retry"
                } else {
                    "failed"
                },
                event_id
            ),
            Err(error) => {
                warn!(
                    "hot.dev: WORKER failed to reconcile orphaned runs for event {}: {}",
                    event_id, error
                );
            }
        }
    }

    // Also fail any remaining non-event runs (`event_id IS NULL`) in affected
    // streams that have no queue message to redeliver them, without touching
    // concurrent healthy sibling event runs that have their own `event_id`.
    for stream_id in &stream_ids {
        match hot::db::run::Run::fail_orphaned_non_event_runs_by_stream_id(db, stream_id, reason)
            .await
        {
            Ok(0) => {}
            Ok(count) => info!(
                "hot.dev: WORKER marked {} orphaned non-event run(s) as failed for stream {}",
                count, stream_id
            ),
            Err(error) => {
                warn!(
                    "hot.dev: WORKER failed to reconcile orphaned runs for stream {}: {}",
                    stream_id, error
                );
            }
        }
    }
}

fn event_run_type_id(event_type: &str) -> i16 {
    match event_type {
        "hot:call" => hot::db::run::RunType::Call.as_id(),
        "hot:schedule" => hot::db::run::RunType::Schedule.as_id(),
        _ => hot::db::run::RunType::Event.as_id(),
    }
}

/// The row the worker writes for an event handler run it executes.
fn event_handler_run_row(
    event_message: &EventMessage,
    build: &Build,
    event_handler: &EventHandler,
    run_id: Uuid,
) -> hot::db::run::UnstartedRun {
    let context = &event_message.body.execution_context;
    hot::db::run::UnstartedRun {
        run_id,
        env_id: event_message.body.event.env_id,
        stream_id: event_message.body.event.stream_id,
        build_id: build.build_id,
        run_type_id: event_run_type_id(&event_message.body.event.event_type),
        origin_run_id: context.origin_run_id,
        event_id: event_message.body.event.event_id,
        by_user_id: context.user_id.unwrap_or(build.created_by_user_id),
        retry_attempt: context.retry_attempt,
        event_handler_fn: event_handler.function_name(),
    }
}

/// Record a handler whose setup failed before its run started, so the
/// event's owner sees why it waits (`held`, for a redelivery) or why it
/// failed. Best-effort: the event's delivery goes on either way.
async fn record_unstarted_run(
    db: &DatabasePool,
    event_message: &EventMessage,
    build: &Build,
    event_handler: &EventHandler,
    run_id: Uuid,
    error: &str,
    held: bool,
) {
    let run = event_handler_run_row(event_message, build, event_handler, run_id);
    if let Err(record_error) = hot::db::run::Run::record_unstarted_run(db, &run, error, held).await
    {
        warn!(
            %run_id,
            "hot.dev: WORKER could not record the setup failure of run {}: {}",
            run_id,
            record_error
        );
    }
}

/// Fail runs an earlier delivery left running or held whose handlers this
/// delivery doesn't run. Best-effort: the event's own handlers run either way.
async fn fail_unrun_earlier_deliveries(db: &DatabasePool, run_ids: &[uuid::Uuid]) {
    if run_ids.is_empty() {
        return;
    }
    if let Err(error) = hot::db::run::Run::fail_unrun_earlier_deliveries(
        db,
        run_ids,
        "Worker stopped during event processing; the redelivered event no longer runs this handler",
    )
    .await
    {
        warn!(
            "hot.dev: WORKER could not mark {} earlier run(s) as failed after their redelivered event dropped the handlers: {}",
            run_ids.len(),
            error
        );
    }
}

/// Result of checking if a function exists in bytecode cache
#[derive(Debug, Clone, PartialEq)]
enum CacheCheckResult {
    /// Function was found in cache
    Found,
    /// Function was not found (cache loaded successfully, function just doesn't exist)
    NotFound,
    /// Cache exists but has version mismatch - needs recompilation
    NeedsRecompile,
    /// Cache doesn't exist at all
    CacheNotFound,
}

/// Check if a cached bytecode contains a specific function
fn bytecode_has_function(
    cache: &hot::lang::cache::bytecode_cache::BytecodeCache,
    cache_key: &str,
    function_name: &str,
) -> CacheCheckResult {
    // A function declared in a body is its body's alone: no call by name
    // from outside reaches it.
    if hot::lang::compiler::local_names::is_local_name(function_name) {
        return CacheCheckResult::NotFound;
    }
    // Check in-memory cache first via `try_load` without probing disk `stat()`.
    match cache.try_load(cache_key) {
        Ok(Some(cached)) => {
            // Check if the function exists in the function mapping
            // Function names in mapping are like "::namespace/function" or "::namespace/function/arity"
            if cached.function_mapping.contains_key(function_name) {
                tracing::debug!(
                    "ROUTING: Found exact match for function '{}'",
                    function_name
                );
                return CacheCheckResult::Found;
            }
            // Also match any arity-suffixed overload (e.g., "::ns/fn/6")
            let arity_prefix = format!("{}/", function_name);
            if let Some(arity_key) = cached.function_mapping.keys().find(|k| {
                k.starts_with(&arity_prefix)
                    && k[arity_prefix.len()..].chars().all(|c| c.is_ascii_digit())
            }) {
                tracing::debug!(
                    "ROUTING: Found arity match for function '{}' at '{}'",
                    function_name,
                    arity_key
                );
                return CacheCheckResult::Found;
            }
            // Log some functions from the mapping to help debug
            let sample_functions: Vec<_> = cached
                .function_mapping
                .keys()
                .filter(|k| k.contains("spark") || k.contains("nextjs"))
                .take(10)
                .collect();
            tracing::debug!(
                "ROUTING: Function '{}' not found. Sample matching functions: {:?}",
                function_name,
                sample_functions
            );
            CacheCheckResult::NotFound
        }
        Ok(None) => {
            tracing::debug!(
                "ROUTING: Cache does not exist for key {}",
                &cache_key[..12.min(cache_key.len())]
            );
            CacheCheckResult::CacheNotFound
        }
        Err(e) => {
            // Check if this is a version mismatch error
            if e.contains("version mismatch") {
                tracing::warn!(
                    "ROUTING: Cache version mismatch, needs recompilation: {}",
                    e
                );
                CacheCheckResult::NeedsRecompile
            } else {
                tracing::warn!("ROUTING: Failed to load cache: {}", e);
                CacheCheckResult::CacheNotFound
            }
        }
    }
}

/// Recompile a bundle build's bytecode cache
/// Returns true if recompilation succeeded
fn recompile_bundle_cache(
    extracted_path: &std::path::Path,
    manifest: &hot::bundle::BundleManifest,
) -> bool {
    tracing::debug!(
        "ROUTING: Recompiling bundle cache for '{}' due to version mismatch",
        manifest.bundle_name
    );

    // Derive source paths from standard bundle structure (same as extraction code)
    let build_src_path = extracted_path.join("hot/src");
    let build_pkg_path = extracted_path.join("hot/pkg");
    let mut paths = vec![build_src_path.to_string_lossy().to_string()];

    // Include pkg path if it exists (bundled dependencies)
    if build_pkg_path.exists() {
        paths.push(build_pkg_path.to_string_lossy().to_string());
    }

    if !build_src_path.exists() {
        tracing::error!(
            "ROUTING: Bundle source path {:?} does not exist",
            build_src_path
        );
        return false;
    }

    // Clear stale cache files before recompiling
    // Bundle may contain embedded cache from an older version that needs to be replaced
    let bundle_cache_dir = extracted_path.join(".hot").join("cache");
    if bundle_cache_dir.exists()
        && let Ok(entries) = std::fs::read_dir(&bundle_cache_dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.to_string_lossy().ends_with(".bc.zst") {
                if let Err(e) = std::fs::remove_file(&path) {
                    tracing::warn!(
                        "ROUTING: Failed to remove stale cache file {:?}: {}",
                        path,
                        e
                    );
                } else {
                    tracing::debug!("ROUTING: Removed stale cache file {:?}", path);
                }
            }
        }
    }

    let bundle_cache = hot::lang::cache::bytecode_cache::BytecodeCache::new(bundle_cache_dir);

    // Recompile
    match compile_event_bundle_to_cache(
        extracted_path,
        &paths,
        &bundle_cache,
        &manifest.bundle_name,
        manifest.cache_key.as_deref(),
        Some(manifest.file_hashes.clone()),
    ) {
        Ok(()) => {
            tracing::debug!(
                "ROUTING: Bundle '{}' recompiled successfully",
                manifest.bundle_name
            );
            true
        }
        Err(e) => {
            tracing::error!(
                "ROUTING: Failed to recompile bundle '{}': {}",
                manifest.bundle_name,
                e
            );
            false
        }
    }
}

struct PreparedBundleRuntime {
    extract_dir: PathBuf,
    build_data: Option<Vec<u8>>,
}

fn bundle_extract_dir(build_id: &Uuid) -> PathBuf {
    PathBuf::from(format!(".hot/run/build-{}", build_id.simple()))
}

fn bundle_bytecode_ready(extracted_path: &std::path::Path) -> bool {
    let cache_dir = extracted_path.join(".hot").join("cache");
    cache_dir.exists()
        && std::fs::read_dir(&cache_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .any(|entry| entry.path().to_string_lossy().ends_with(".bc.zst"))
            })
            .unwrap_or(false)
}

fn get_completed_bundle_extracted_path(
    build: &Build,
    build_path_cache: &Arc<BuildPathCache>,
) -> Option<PathBuf> {
    if let Some(path) = build_path_cache.get(&build.build_id) {
        if BuildPathCache::is_extraction_complete(&path) && bundle_bytecode_ready(&path) {
            tracing::debug!(
                "ROUTING: Bundle {} found in memory cache at {:?}",
                build.build_id,
                path
            );
            return Some(path);
        }

        tracing::debug!(
            "ROUTING: Bundle {} in memory cache but bytecode not ready, removing",
            build.build_id
        );
        build_path_cache.remove(&build.build_id);
    }

    let extract_dir = bundle_extract_dir(&build.build_id);
    if BuildPathCache::is_extraction_complete(&extract_dir) && bundle_bytecode_ready(&extract_dir) {
        tracing::debug!(
            "ROUTING: Bundle {} found on disk with bytecode, adding to cache",
            build.build_id
        );
        build_path_cache.insert(build.build_id, extract_dir.clone());
        return Some(extract_dir);
    }

    None
}

/// Warm-path bundle metadata + optional RAM bytecode lookup.
///
/// Requires the caller to hold a `BundleLease` for `build.build_id` first so
/// an extraction verified by `is_extraction_complete` stays pinned on disk.
/// When `LoadedBundleMeta` is already cached and its bytecode is hot in
/// `GLOBAL_MEMORY_CACHE`, this avoids `read_dir(".hot/cache")`, `manifest.hot`
/// parsing, `BytecodeCache::new` canonicalization, and `ResourceRegistry`
/// rebuilding — doing only one `stat(".extraction_complete")` check against
/// cross-process eviction.
fn get_completed_bundle_meta(
    build: &Build,
    build_path_cache: &Arc<BuildPathCache>,
) -> Option<(
    Arc<LoadedBundleMeta>,
    Option<Arc<hot::lang::cache::bytecode_cache::CachedBytecode>>,
)> {
    if let Some(meta) = build_path_cache.get_meta(&build.build_id)
        && meta.manifest.is_some()
    {
        if BuildPathCache::is_extraction_complete(&meta.extract_dir) {
            if let Some(cache_key) = meta
                .manifest
                .as_ref()
                .and_then(|m| m.cache_key.as_deref())
                .filter(|k| !k.is_empty())
                && let Some(cached) = meta.bytecode_cache.load_from_memory(cache_key)
            {
                return Some((meta, Some(cached)));
            }
            if bundle_bytecode_ready(&meta.extract_dir) {
                return Some((meta, None));
            }
        }
        tracing::debug!(
            "ROUTING: Bundle {} cached metadata no longer ready on disk, removing",
            build.build_id
        );
        build_path_cache.remove(&build.build_id);
    }

    let extract_dir = get_completed_bundle_extracted_path(build, build_path_cache)?;
    let meta = build_path_cache.get_or_load_meta(&build.build_id, &extract_dir);
    let cached = meta
        .manifest
        .as_ref()
        .and_then(|m| m.cache_key.as_deref())
        .filter(|k| !k.is_empty())
        .and_then(|key| meta.bytecode_cache.load_from_memory(key));
    Some((meta, cached))
}

fn bundle_source_paths(extracted_path: &std::path::Path) -> Result<Vec<String>, String> {
    let build_src_path = extracted_path.join("hot/src");
    if !build_src_path.exists() {
        return Err(format!(
            "Bundle source path {} does not exist",
            build_src_path.display()
        ));
    }

    let build_pkg_path = extracted_path.join("hot/pkg");
    let mut paths = vec![build_src_path.to_string_lossy().to_string()];
    if build_pkg_path.exists() {
        paths.push(build_pkg_path.to_string_lossy().to_string());
    }
    Ok(paths)
}

fn clear_bundle_bytecode_cache(bundle_cache_dir: &std::path::Path) {
    if bundle_cache_dir.exists()
        && let Ok(entries) = std::fs::read_dir(bundle_cache_dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.to_string_lossy().ends_with(".bc.zst") {
                if let Err(e) = std::fs::remove_file(&path) {
                    tracing::warn!("Failed to remove stale bundle cache file {:?}: {}", path, e);
                } else {
                    tracing::debug!("Removed stale bundle cache file {:?}", path);
                }
            }
        }
    }
}

async fn compile_bundle_cache(
    extracted_path: PathBuf,
    manifest: hot::bundle::BundleManifest,
) -> Result<(), String> {
    // Bytecode compilation is CPU-bound. Run it on the blocking pool so it does
    // not stall the async runtime (and event consumption) during startup warm-up.
    tokio::task::spawn_blocking(move || {
        let paths = bundle_source_paths(&extracted_path)?;
        let bundle_cache_dir = extracted_path.join(".hot").join("cache");
        std::fs::create_dir_all(&bundle_cache_dir).map_err(|e| {
            format!(
                "Failed to create bundle cache directory {}: {}",
                bundle_cache_dir.display(),
                e
            )
        })?;
        clear_bundle_bytecode_cache(&bundle_cache_dir);

        let bundle_cache = hot::lang::cache::bytecode_cache::BytecodeCache::new(bundle_cache_dir);
        compile_event_bundle_to_cache(
            &extracted_path,
            &paths,
            &bundle_cache,
            &manifest.bundle_name,
            manifest.cache_key.as_deref(),
            Some(manifest.file_hashes.clone()),
        )
        .map_err(|e| {
            format!(
                "Failed to compile bundle '{}' bytecode cache: {}",
                manifest.bundle_name, e
            )
        })
    })
    .await
    .map_err(|e| format!("Bundle compile task panicked or was cancelled: {e}"))?
}

async fn retrieve_build_data(
    build: &Build,
    project: &Project,
    env: &Env,
    worker_conf: &Val,
) -> Result<Vec<u8>, String> {
    let storage = hot::storage::build_storage_from_config(worker_conf)
        .await
        .map_err(|e| format!("Failed to create build storage: {}", e))?;

    storage
        .retrieve_build(&build.build_id, &env.org_id, &project.env_id)
        .await
        .map_err(|e| {
            format!(
                "Failed to retrieve build {} from storage: {}",
                build.build_id, e
            )
        })
}

async fn prepare_bundle_runtime(
    db: &DatabasePool,
    build: &Build,
    project: &Project,
    env: &Env,
    worker_conf: &Val,
    build_path_cache: &Arc<BuildPathCache>,
    include_build_data: bool,
) -> Result<PreparedBundleRuntime, String> {
    if !build.is_bundle() {
        return Err(format!("Build {} is not a bundle build", build.build_id));
    }
    if let Some(reason) = build.runtime_version_error_message() {
        return Err(reason);
    }

    let _bundle_lease = build_path_cache.lease(build.build_id);
    let mut build_data = None;
    let mut versions_persisted = false;
    let mut existing_path = get_bundle_extracted_path(build, build_path_cache).await;

    if existing_path.is_none() {
        let extraction_lock = build_path_cache.get_extraction_lock(&build.build_id);
        let _lock_guard = extraction_lock.lock().await;

        existing_path = get_completed_bundle_extracted_path(build, build_path_cache);
        if existing_path.is_none() {
            let extract_dir = build_path_cache.extractions.extract_dir(&build.build_id);
            // Download before acquiring the cross-process lock so slow network I/O
            // doesn't hold the 10s file lock against sibling worker processes.
            let pre_fetched = if !BuildPathCache::is_extraction_complete(&extract_dir) {
                Some(retrieve_build_data(build, project, env, worker_conf).await?)
            } else {
                None
            };

            let _file_lock_guard = build_path_cache
                .acquire_file_write_lock_async(&build.build_id, FILE_LOCK_WAIT_TIMEOUT)
                .await
                .ok_or_else(|| {
                    format!(
                        "Timed out waiting for cross-process extraction lock for build {}",
                        build.build_id
                    )
                })?;

            if BuildPathCache::is_extraction_complete(&extract_dir) {
                let manifest = hot::bundle::read_bundle_manifest(&extract_dir)?;
                compile_bundle_cache(extract_dir.clone(), manifest).await?;
                build_path_cache.insert(build.build_id, extract_dir.clone());
                existing_path = Some(extract_dir);
                build_data = pre_fetched;
            } else {
                let data = match pre_fetched {
                    Some(data) => data,
                    None => retrieve_build_data(build, project, env, worker_conf).await?,
                };
                let data_for_extract = data.clone();
                let dir_for_extract = extract_dir.clone();
                let build_id = build.build_id;
                let extracted = tokio::task::spawn_blocking(move || {
                    clear_partial_bundle_extraction(&dir_for_extract, true)?;
                    hot::bundle::extract_bundle_from_bytes(&data_for_extract, &dir_for_extract)
                        .map_err(|e| {
                            format!(
                                "Failed to extract build {} to {}: {}",
                                build_id,
                                dir_for_extract.display(),
                                e
                            )
                        })
                })
                .await
                .map_err(|e| {
                    format!(
                        "Bundle extraction task failed for {}: {}",
                        build.build_id, e
                    )
                })
                .and_then(|res| res);

                let prepared = match extracted {
                    Ok(()) => {
                        // Recorded before the version check, so a build this
                        // runtime can't run is known without fetching it again.
                        persist_bundle_manifest_versions(db, build, project, env, &extract_dir)
                            .await;
                        versions_persisted = true;
                        match hot::bundle::read_bundle_manifest(&extract_dir) {
                            Ok(manifest) => {
                                compile_bundle_cache(extract_dir.clone(), manifest).await
                            }
                            Err(e) => Err(e),
                        }
                    }
                    Err(e) => Err(e),
                };
                if let Err(error) = prepared {
                    // Safe because we exclusively hold `_file_lock_guard`.
                    let dir_to_clean = extract_dir.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = std::fs::remove_dir_all(&dir_to_clean);
                    })
                    .await;
                    return Err(error);
                }
                BuildPathCache::mark_extraction_complete(&extract_dir);
                build_path_cache.insert(build.build_id, extract_dir.clone());
                existing_path = Some(extract_dir);
                build_data = Some(data);
            }
        }
    }

    if include_build_data && build_data.is_none() {
        build_data = Some(retrieve_build_data(build, project, env, worker_conf).await?);
    }

    let extract_dir = existing_path.ok_or_else(|| {
        format!(
            "Build {} did not produce a prepared extraction path",
            build.build_id
        )
    })?;

    if !versions_persisted {
        persist_bundle_manifest_versions(db, build, project, env, &extract_dir).await;
    }

    Ok(PreparedBundleRuntime {
        extract_dir,
        build_data,
    })
}

async fn persist_bundle_manifest_versions(
    db: &DatabasePool,
    build: &Build,
    project: &Project,
    env: &Env,
    extract_dir: &std::path::Path,
) {
    let Ok(manifest) = hot::bundle::read_bundle_manifest_unchecked(extract_dir) else {
        return;
    };
    let compatibility = hot::version::check_runtime_version_compatibility(
        Some(manifest.engine_version.as_str()),
        Some(manifest.hot_std_version.as_str()),
        hot::version::current_runtime_version(),
    );
    if let Some(warning) = &compatibility.warning {
        warn!(
            build_id = %build.build_id,
            project_id = %project.project_id,
            env_id = %env.env_id,
            bundle_engine_version = %manifest.engine_version,
            bundle_hot_std_version = %manifest.hot_std_version,
            runtime_version = %warning.runtime_version,
            "ROUTING: Bundle runtime version drift detected"
        );
    }
    if build.engine_version.as_deref() == Some(manifest.engine_version.as_str())
        && build.hot_std_version.as_deref() == Some(manifest.hot_std_version.as_str())
    {
        return;
    }
    if let Err(e) = Build::update_manifest_versions(
        db,
        &build.build_id,
        Some(manifest.engine_version.as_str()),
        Some(manifest.hot_std_version.as_str()),
    )
    .await
    {
        if Build::manifest_version_metadata_unavailable(&e) {
            debug!(
                "ROUTING: Manifest version metadata columns are not available yet; skipping persist for build {}",
                build.build_id
            );
        } else {
            warn!(
                "ROUTING: Failed to persist manifest versions for build {}: {}",
                build.build_id, e
            );
        }
    }
}

/// Advisory lock id electing a single worker to perform startup deployment
/// recovery (the DB-mutating manifest reload + activation). Warm-up of the
/// local cache is read-only and always runs on every worker regardless of this
/// lock, because each worker process has its own on-disk extraction cache.
const WORKER_RUNTIME_REPAIR_LOCK_ID: i64 = 4_849_672_113_600_037;

async fn startup_repair_and_warm_bundle_runtimes(
    db: &DatabasePool,
    worker_conf: &Val,
    build_path_cache: &Arc<BuildPathCache>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let limit = worker_conf
        .get_int_or_default("worker.startup-runtime-build-limit", 1_000)
        .max(1);

    if *shutdown_rx.borrow() {
        debug!("hot.dev: WORKER startup runtime repair skipped during shutdown");
        return;
    }

    // Phase 1 (every worker): warm this process's local cache for builds the
    // database already considers ready. This is read-only and must run on each
    // worker because the on-disk extraction/bytecode cache is per-process.
    tokio::select! {
        _ = warm_ready_bundle_runtimes(db, worker_conf, build_path_cache, limit) => {}
        changed = shutdown_rx.changed() => {
            if changed.is_err() || *shutdown_rx.borrow() {
                info!("hot.dev: WORKER startup warm-up stopped for shutdown");
                return;
            }
        }
    }

    if *shutdown_rx.borrow() {
        info!("hot.dev: WORKER startup recovery skipped for shutdown");
        return;
    }

    // Phase 2 (single elected worker): recover deployments interrupted by a
    // prior worker rollout. This mutates the database (manifest reload +
    // activation), so we elect one owner via an advisory lock to avoid every
    // worker performing the same churn concurrently.
    match hot::db::try_acquire_advisory_lock(db, WORKER_RUNTIME_REPAIR_LOCK_ID).await {
        Ok(Some(lock)) => {
            if *shutdown_rx.borrow() {
                info!("hot.dev: WORKER startup recovery skipped for shutdown");
                lock.release().await;
                return;
            }

            tokio::select! {
                _ = backfill_deployed_bundle_manifest_versions(db, worker_conf, build_path_cache, limit) => {}
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        info!("hot.dev: WORKER startup version backfill stopped for shutdown");
                        lock.release().await;
                        return;
                    }
                }
            }

            if *shutdown_rx.borrow() {
                info!("hot.dev: WORKER startup recovery skipped for shutdown");
                lock.release().await;
                return;
            }

            tokio::select! {
                _ = recover_interrupted_bundle_deployments(db, worker_conf, build_path_cache, limit) => {}
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        info!("hot.dev: WORKER startup recovery stopped for shutdown");
                    }
                }
            }
            lock.release().await;
        }
        Ok(None) => {
            debug!(
                "hot.dev: WORKER startup deployment recovery skipped (another worker holds the repair lock)"
            );
        }
        Err(e) => {
            warn!(
                "hot.dev: WORKER startup deployment recovery skipped (could not acquire repair lock): {}",
                e
            );
        }
    }
}

async fn backfill_deployed_bundle_manifest_versions(
    db: &DatabasePool,
    worker_conf: &Val,
    build_path_cache: &Arc<BuildPathCache>,
    limit: i64,
) {
    let builds = match Build::get_deployed_bundle_builds_missing_versions(db, limit).await {
        Ok(builds) => builds,
        Err(e) => {
            if Build::manifest_version_metadata_unavailable(&e) {
                debug!(
                    "hot.dev: WORKER startup version backfill skipped because manifest version metadata columns are not available yet"
                );
            } else {
                warn!(
                    "hot.dev: WORKER startup version backfill could not list builds: {}",
                    e
                );
            }
            return;
        }
    };

    if builds.is_empty() {
        debug!("hot.dev: WORKER startup version backfill found no bundle builds missing versions");
        return;
    }

    info!(
        "hot.dev: WORKER startup version backfill preparing {} deployed bundle build(s)",
        builds.len()
    );

    let mut backfilled_count = 0usize;
    let mut failed_count = 0usize;
    for build in builds {
        let (project, env) = match resolve_build_project_env(db, &build).await {
            Ok(pair) => pair,
            Err(e) => {
                failed_count += 1;
                warn!(
                    "hot.dev: WORKER startup version backfill skipped build {}: {}",
                    build.build_id, e
                );
                continue;
            }
        };
        let scoped_db = db.with_scope(DatabaseScope::Environment {
            org_id: env.org_id,
            env_id: env.env_id,
        });
        let db = &scoped_db;

        match prepare_bundle_runtime(
            db,
            &build,
            &project,
            &env,
            worker_conf,
            build_path_cache,
            false,
        )
        .await
        {
            Ok(_) => backfilled_count += 1,
            Err(e) => {
                failed_count += 1;
                warn!(
                    "hot.dev: WORKER startup version backfill failed for build {} (project {}): {}",
                    build.build_id, project.name, e
                );
            }
        }
    }

    info!(
        "hot.dev: WORKER startup version backfill finished (backfilled={}, failed={})",
        backfilled_count, failed_count
    );
}

/// Resolve the owning project and env for a build, mapping lookup errors to a
/// human-readable string for log lines.
async fn resolve_build_project_env(
    db: &DatabasePool,
    build: &Build,
) -> Result<(Project, Env), String> {
    let project = Project::get_project(db, &build.project_id)
        .await
        .map_err(|e| format!("project lookup failed: {e}"))?;
    let env = Env::get_env(db, &project.env_id)
        .await
        .map_err(|e| format!("env lookup failed: {e}"))?;
    if !hot::db::Org::is_environment_admitted(db, &env.env_id)
        .await
        .map_err(|error| error.to_string())?
    {
        return Err("environment is suspended; deployment remains pending".into());
    }
    Ok((project, env))
}

/// Warm this worker process's local extraction/bytecode cache for every build
/// the database already reports as ready. Read-only; safe to run on all workers.
async fn warm_ready_bundle_runtimes(
    db: &DatabasePool,
    worker_conf: &Val,
    build_path_cache: &Arc<BuildPathCache>,
    limit: i64,
) {
    let builds = match Build::get_ready_bundle_runtime_builds(db, limit).await {
        Ok(builds) => builds,
        Err(e) => {
            warn!(
                "hot.dev: WORKER startup warm-up could not list ready builds: {}",
                e
            );
            return;
        }
    };

    if builds.is_empty() {
        debug!("hot.dev: WORKER startup warm-up found no ready bundle builds");
        return;
    }

    info!(
        "hot.dev: WORKER startup warm-up preparing {} ready bundle build(s)",
        builds.len()
    );

    let mut prepared_count = 0usize;
    let mut failed_count = 0usize;
    let mut awaiting_redeploy = 0usize;

    for build in builds {
        if build.runtime_version_error_message().is_some() {
            awaiting_redeploy += 1;
            continue;
        }
        let (project, env) = match resolve_build_project_env(db, &build).await {
            Ok(pair) => pair,
            Err(e) => {
                failed_count += 1;
                warn!(
                    "hot.dev: WORKER startup warm-up skipped build {}: {}",
                    build.build_id, e
                );
                continue;
            }
        };
        let scoped_db = db.with_scope(DatabaseScope::Environment {
            org_id: env.org_id,
            env_id: env.env_id,
        });
        let db = &scoped_db;

        match prepare_bundle_runtime(
            db,
            &build,
            &project,
            &env,
            worker_conf,
            build_path_cache,
            false,
        )
        .await
        {
            Ok(_) => prepared_count += 1,
            Err(e) => {
                failed_count += 1;
                warn!(
                    "hot.dev: WORKER startup warm-up failed to prepare build {} (project {}): {}",
                    build.build_id, project.name, e
                );
            }
        }
    }

    info!(
        "hot.dev: WORKER startup warm-up finished (prepared={}, failed={})",
        prepared_count, failed_count
    );
    if awaiting_redeploy > 0 {
        warn!(
            "hot.dev: WORKER found {} deployed build(s) made with another major version of Hot. Their work waits until they're redeployed: run `hot db redeploy`.",
            awaiting_redeploy
        );
    }
}

/// What [`activate_prepared_bundle`] found and did.
#[derive(Debug, PartialEq, Eq)]
enum BundleActivation {
    /// Its manifest is loaded and the build is live.
    Activated,
    /// It was already live, so nothing was loaded.
    AlreadyLive,
    /// It's no longer the project's latest deployment, or its environment is
    /// inactive.
    Stale,
    /// Another worker is activating it.
    Busy,
}

#[derive(Debug)]
enum BundleActivationError {
    Load(String),
    Activate(hot::db::build::BuildError),
}

/// The session lock on one build's activation. A version 7 UUID keeps its
/// random bits in its last 8 bytes.
fn bundle_activation_lock_id(build_id: &Uuid) -> i64 {
    let bytes = build_id.as_bytes();
    i64::from_be_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ])
}

/// Load a prepared bundle's manifest and make it live, once.
///
/// Startup recovery and a deployment's queued message both reach this for one
/// build, and a backlog ahead of the message decides which comes first. Loading
/// a manifest deletes and reinserts the build's handlers and deactivates its
/// schedules, so it must never run against a live build: an event in that gap
/// matches nothing, and a schedule armed since activation would be lost.
///
/// Callers hold the build's extraction lock across this, because SQLite's
/// advisory lock coordinates nothing; on PostgreSQL the advisory lock also
/// covers workers in other processes.
async fn activate_prepared_bundle(
    db: &DatabasePool,
    build_id: &Uuid,
    env_id: &Uuid,
    build_data: &[u8],
) -> Result<BundleActivation, BundleActivationError> {
    let Some(lock) = hot::db::try_acquire_advisory_lock(db, bundle_activation_lock_id(build_id))
        .await
        .map_err(|e| BundleActivationError::Activate(hot::db::build::BuildError::Database(e)))?
    else {
        return Ok(BundleActivation::Busy);
    };
    let activation = load_and_activate_unless_live(db, build_id, env_id, build_data).await;
    lock.release().await;
    activation
}

async fn load_and_activate_unless_live(
    db: &DatabasePool,
    build_id: &Uuid,
    env_id: &Uuid,
    build_data: &[u8],
) -> Result<BundleActivation, BundleActivationError> {
    let build = Build::get_build(db, build_id)
        .await
        .map_err(BundleActivationError::Activate)?;
    if build.deployed && build.runtime_status == Build::RUNTIME_STATUS_READY {
        return Ok(BundleActivation::AlreadyLive);
    }

    hot::build::load_build_manifest_data(db, build_id, env_id, build_data)
        .await
        .map_err(BundleActivationError::Load)?;

    let deployment_user_id = build.updated_by_user_id.unwrap_or(build.created_by_user_id);
    let activated = Build::activate_prepared_build(db, build_id, &deployment_user_id)
        .await
        .map_err(BundleActivationError::Activate)?;
    Ok(if activated {
        BundleActivation::Activated
    } else {
        BundleActivation::Stale
    })
}

/// Re-prepare and activate bundle deployments left interrupted (pending/loading/
/// failed with no ready build) by a prior worker rollout. Mutates the database,
/// so callers MUST run this under [`WORKER_RUNTIME_REPAIR_LOCK_ID`].
async fn recover_interrupted_bundle_deployments(
    db: &DatabasePool,
    worker_conf: &Val,
    build_path_cache: &Arc<BuildPathCache>,
    limit: i64,
) {
    let builds = match Build::get_recoverable_bundle_deployments(db, limit).await {
        Ok(builds) => builds,
        Err(e) => {
            warn!(
                "hot.dev: WORKER startup recovery could not list interrupted deployments: {}",
                e
            );
            return;
        }
    };

    if builds.is_empty() {
        debug!("hot.dev: WORKER startup recovery found no interrupted bundle deployments");
        return;
    }

    info!(
        "hot.dev: WORKER startup recovery preparing {} interrupted bundle deployment(s)",
        builds.len()
    );

    let mut repaired_count = 0usize;
    let mut failed_count = 0usize;

    for build in builds {
        let (project, env) = match resolve_build_project_env(db, &build).await {
            Ok(pair) => pair,
            Err(e) => {
                failed_count += 1;
                warn!(
                    "hot.dev: WORKER startup recovery skipped build {}: {}",
                    build.build_id, e
                );
                continue;
            }
        };
        let scoped_db = db.with_scope(DatabaseScope::Environment {
            org_id: env.org_id,
            env_id: env.env_id,
        });
        let db = &scoped_db;

        let prepared = match prepare_bundle_runtime(
            db,
            &build,
            &project,
            &env,
            worker_conf,
            build_path_cache,
            true,
        )
        .await
        {
            Ok(prepared) => prepared,
            Err(e) => {
                failed_count += 1;
                warn!(
                    "hot.dev: WORKER startup recovery failed to prepare build {} (project {}): {}",
                    build.build_id, project.name, e
                );
                continue;
            }
        };

        let Some(build_data) = prepared.build_data.as_deref() else {
            failed_count += 1;
            warn!(
                "hot.dev: WORKER startup recovery could not activate build {}: missing build data",
                build.build_id
            );
            continue;
        };

        // The deployment's own message may be here too: it holds this lock
        // through its activation.
        let activation_lock = build_path_cache.get_extraction_lock(&build.build_id);
        let _activation_guard = activation_lock.lock().await;
        match activate_prepared_bundle(db, &build.build_id, &project.env_id, build_data).await {
            Ok(BundleActivation::Activated) => {
                repaired_count += 1;
                info!(
                    "hot.dev: WORKER startup recovery activated build {} for project {} from {}",
                    build.build_id,
                    project.name,
                    prepared.extract_dir.display()
                );
                hot::db::alert::publish_deploy_succeeded_alert(
                    db,
                    &env.org_id,
                    &project.env_id,
                    &build.build_id,
                    &project.name,
                )
                .await;
            }
            Ok(outcome) => {
                debug!(
                    "hot.dev: WORKER startup recovery left build {} as it is: {:?}",
                    build.build_id, outcome
                );
            }
            Err(BundleActivationError::Load(e)) => {
                failed_count += 1;
                warn!(
                    "hot.dev: WORKER startup recovery could not load manifest for build {}: {}",
                    build.build_id, e
                );
            }
            Err(BundleActivationError::Activate(e)) => {
                failed_count += 1;
                warn!(
                    "hot.dev: WORKER startup recovery could not activate build {}: {}",
                    build.build_id, e
                );
            }
        }
    }

    info!(
        "hot.dev: WORKER startup recovery finished (repaired={}, failed={})",
        repaired_count, failed_count
    );
}

/// Recompile a live build's bytecode cache
/// Returns true if recompilation succeeded
fn recompile_live_build_cache(
    cache: &hot::lang::cache::bytecode_cache::BytecodeCache,
    src_paths: &[String],
    project_name: &str,
    cache_key: &str,
    file_hashes: &[hot::lang::cache::bytecode_cache::FileHash],
    conf: Option<&hot::val::Val>,
) -> bool {
    tracing::debug!(
        "ROUTING: Recompiling live build cache for '{}' (key={})",
        project_name,
        &cache_key[..12.min(cache_key.len())]
    );

    if src_paths.is_empty() {
        tracing::error!("ROUTING: No source paths for live build recompilation");
        return false;
    }

    // Recompile using the pre-calculated cache key to ensure consistency
    // For live builds, pass conf so dependencies can be resolved from project config.
    match hot::lang::engine::Engine::compile_to_cache(
        src_paths,
        cache,
        project_name,
        Some(cache_key), // Use the pre-calculated cache key
        Some(file_hashes.to_vec()),
        conf, // Pass config for live build dependency resolution
    ) {
        Ok(()) => {
            tracing::debug!(
                "ROUTING: Live build '{}' recompiled successfully",
                project_name
            );
            true
        }
        Err(e) => {
            tracing::error!(
                "ROUTING: Failed to recompile live build '{}': {}",
                project_name,
                e
            );
            false
        }
    }
}

/// Build the qualified agent type name stored on runs from handler/schedule meta.
///
/// Hot source writes `meta {agent: TeamAgent}`; manifest meta holds the full name
/// of the type, like `"::team/TeamAgent"`. Agent health matches runs using
/// `{namespace}/{type_name}` from the deployed agent table. Meta stored by an
/// older build holds the name as written, often a short name.
fn agent_type_from_meta(meta: &JsonValue, namespace: &str) -> Option<String> {
    let agent_name = meta.get("agent")?.as_str()?;
    if agent_name.contains('/') {
        Some(agent_name.to_string())
    } else {
        Some(format!("{}/{}", namespace, agent_name))
    }
}

/// Extract the qualified agent type name from an event handler's meta.
fn extract_agent_type_from_handler(handler: &EventHandler) -> Option<String> {
    handler
        .meta
        .as_ref()
        .and_then(|meta| agent_type_from_meta(meta, &handler.ns))
}

/// Read the `schedule_id` of a hot:schedule event. Events from schedulers
/// before 3.0.1 carry it only in the synthetic schedule arg; a dynamic
/// schedule's args are the user's own.
fn extract_schedule_id_from_event_data(event_data: &Val) -> Option<Uuid> {
    let schedule_id = match event_data.get("schedule_id") {
        Some(schedule_id) => schedule_id,
        None => {
            let Val::Vec(args_vec) = event_data.get("args")? else {
                return None;
            };
            args_vec.first()?.get("schedule_id")?
        }
    };
    match schedule_id {
        Val::Str(s) => Uuid::parse_str(s.as_ref()).ok(),
        _ => None,
    }
}

/// Scheduled runs execute through the generic `schedule-event-handler`, but they
/// should attribute agent health to the target scheduled function's meta.
async fn extract_agent_type_from_scheduled_event(
    db: &DatabasePool,
    build_id: &Uuid,
    event_data: &Val,
) -> Option<String> {
    if let Some(schedule_id) = extract_schedule_id_from_event_data(event_data)
        && let Ok(schedule) = Schedule::get_schedule(db, &schedule_id).await
        && schedule.build_id == *build_id
        && let Some(ref meta) = schedule.meta
        && let Some(agent_type) = agent_type_from_meta(meta, &schedule.ns)
    {
        return Some(agent_type);
    }

    let target_fn = extract_target_function_from_event(event_data)?;
    let (ns, var) = target_fn.rsplit_once('/')?;

    if let Ok(schedule) = Schedule::get_active_schedule_by_build_fn(db, build_id, ns, var).await
        && let Some(ref meta) = schedule.meta
    {
        return agent_type_from_meta(meta, &schedule.ns);
    }

    None
}

async fn resolve_agent_type_for_execution(
    db: &DatabasePool,
    build_id: &Uuid,
    event_handler: &EventHandler,
    event_message: &EventMessage,
) -> Option<String> {
    if let Some(agent_type) = extract_agent_type_from_handler(event_handler) {
        return Some(agent_type);
    }

    if event_message.body.event.event_type == "hot:schedule" {
        return extract_agent_type_from_scheduled_event(
            db,
            build_id,
            &event_message.body.event.event_data,
        )
        .await;
    }

    None
}

/// The retry policy Hot applies if this run fails, which the run reads through
/// `info()`: the `retry` meta of its handler, or of its schedule, since a
/// schedule runs through hot-std's generic handler. Hot doesn't retry a call.
async fn run_retry_config(
    db: &DatabasePool,
    build_id: &Uuid,
    run_type_id: i16,
    event_handler: &EventHandler,
    event_data: &Val,
) -> hot::env::retry::RetryConfig {
    if run_type_id == hot::db::run::RunType::Event.as_id() {
        hot::env::retry::RetryConfig::from_meta(event_handler.meta.as_ref())
    } else if run_type_id == hot::db::run::RunType::Schedule.as_id()
        && let Some(target) = extract_target_function_from_event(event_data)
    {
        Schedule::get_retry_config_by_build_fn(db, build_id, &target).await
    } else {
        hot::env::retry::RetryConfig::default()
    }
}

/// Check if an event handler has the `once: true` metadata flag
fn handler_has_once_flag(handler: &EventHandler) -> bool {
    if let Some(ref meta) = handler.meta
        && let Some(once_val) = meta.get("once")
    {
        return once_val.as_bool().unwrap_or(false);
    }
    false
}

/// Partition event handlers into (once_handlers, multi_handlers)
/// - once_handlers: handlers with `once: true` in metadata (run only one)
/// - multi_handlers: handlers without the flag (run all of them)
fn partition_handlers_by_once_flag(
    handlers: Vec<EventHandler>,
) -> (Vec<EventHandler>, Vec<EventHandler>) {
    let mut once_handlers = Vec::new();
    let mut multi_handlers = Vec::new();

    for handler in handlers {
        if handler_has_once_flag(&handler) {
            once_handlers.push(handler);
        } else {
            multi_handlers.push(handler);
        }
    }

    (once_handlers, multi_handlers)
}

/// Result of routing a function call to a build
#[derive(Debug)]
struct RoutingResult {
    /// The selected build to execute the function
    build: Build,
    /// Project name for logging
    project_name: String,
    /// Whether a tie-breaker was used (multiple builds had the function)
    tie_breaker_used: bool,
    /// Names of all projects that had the function (for warning info)
    matched_project_names: Vec<String>,
}

fn build_matches_exact_target(candidate: Uuid, target: Option<Uuid>) -> bool {
    target.is_none_or(|target| candidate == target)
}

/// Get the extracted path for a bundle build.
/// Returns None if the bundle is not yet extracted or extraction failed.
async fn get_bundle_extracted_path(
    build: &Build,
    build_path_cache: &Arc<BuildPathCache>,
) -> Option<std::path::PathBuf> {
    if let Some(path) = get_completed_bundle_extracted_path(build, build_path_cache) {
        return Some(path);
    }

    // Check disk
    let extract_dir = bundle_extract_dir(&build.build_id);
    tracing::debug!(
        "ROUTING: Checking for extracted bundle at {:?} (exists={})",
        extract_dir,
        extract_dir.exists()
    );

    if BuildPathCache::is_extraction_complete(&extract_dir) {
        // Extraction is marked complete but bytecode is missing, likely because
        // compilation is in progress or a prior compile failed. Wait for any
        // active extractor/compiler, then re-check without recursively waiting.
        tracing::debug!(
            "ROUTING: Bundle {} extracted but bytecode not ready, waiting for lock",
            build.build_id
        );
        let extraction_lock = build_path_cache.get_extraction_lock(&build.build_id);
        match tokio::time::timeout(std::time::Duration::from_secs(5), extraction_lock.lock()).await
        {
            Ok(_guard) => {
                if let Some(path) = get_completed_bundle_extracted_path(build, build_path_cache) {
                    tracing::debug!(
                        "ROUTING: Bundle {} bytecode ready after lock wait",
                        build.build_id
                    );
                    return Some(path);
                }

                tracing::warn!(
                    "ROUTING: Bundle {} bytecode still not ready after lock wait",
                    build.build_id
                );
            }
            Err(_) => {
                tracing::warn!(
                    "ROUTING: Bundle {} timed out waiting for extraction lock",
                    build.build_id
                );
            }
        }
    } else if extract_dir.exists() {
        // Directory exists but no marker - extraction in progress, wait
        tracing::debug!(
            "ROUTING: Bundle {} extraction in progress, waiting for lock",
            build.build_id
        );
        let extraction_lock = build_path_cache.get_extraction_lock(&build.build_id);
        match tokio::time::timeout(std::time::Duration::from_secs(5), extraction_lock.lock()).await
        {
            Ok(_guard) => {
                if let Some(path) = get_completed_bundle_extracted_path(build, build_path_cache) {
                    tracing::debug!(
                        "ROUTING: Bundle {} ready after waiting for extraction",
                        build.build_id
                    );
                    return Some(path);
                }

                tracing::warn!(
                    "ROUTING: Bundle {} still not ready after waiting",
                    build.build_id
                );
            }
            Err(_) => {
                tracing::warn!(
                    "ROUTING: Bundle {} timed out waiting for extraction",
                    build.build_id
                );
            }
        }
    }

    None
}
/// Find the build that contains a specific function (for hot:call routing)
/// Returns routing result with the selected build and whether tie-breaker was used.
/// An exact target build takes precedence; target_project_id remains the
/// compatibility tie-breaker for events that predate exact build routing.
async fn find_build_for_function(
    db: &DatabasePool,
    env_id: &Uuid,
    function_name: &str,
    cache: &hot::lang::cache::bytecode_cache::BytecodeCache,
    worker_conf: &Val,
    target: (Option<Uuid>, Option<Uuid>),
    build_path_cache: &Arc<BuildPathCache>,
) -> Result<Option<RoutingResult>, String> {
    let (target_build_id, target_project_id) = target;
    let deployed_builds = find_all_deployed_builds_for_env(db, env_id).await?;

    // Find ALL builds that have this function
    let mut matching_builds: Vec<(Build, String)> = Vec::new();
    // Builds that could not be inspected; the function may be in one.
    let mut unavailable_builds = 0usize;

    for build in deployed_builds {
        if !build_matches_exact_target(build.build_id, target_build_id) {
            continue;
        }
        // Get project for this build to generate cache key
        let project = Project::get_project(db, &build.project_id)
            .await
            .map_err(|e| format!("Failed to get project: {}", e))?;

        // Route based on explicit build type - no fall-throughs
        match build.build_type.as_str() {
            "bundle" if build.runtime_version_error_message().is_some() => {
                tracing::debug!(
                    "ROUTING: Bundle build {} (project {}) awaits a redeploy for this runtime, skipping",
                    build.build_id,
                    project.name
                );
                continue;
            }
            "bundle" => {
                // BUNDLE BUILD: Must have an extracted path with manifest and cache
                let mut extracted_path = get_bundle_extracted_path(&build, build_path_cache).await;

                // If bundle not extracted, try to extract it on demand
                if extracted_path.is_none() {
                    tracing::debug!(
                        "ROUTING: Bundle build {} (project {}) not extracted yet, extracting on demand...",
                        build.build_id,
                        project.name
                    );

                    let env = match hot::db::Env::get_env(db, &project.env_id).await {
                        Ok(env) => env,
                        Err(e) => {
                            tracing::warn!(
                                "ROUTING: Failed to get env for bundle {} extraction: {}",
                                build.build_id,
                                e
                            );
                            unavailable_builds += 1;
                            continue;
                        }
                    };

                    match prepare_bundle_runtime(
                        db,
                        &build,
                        &project,
                        &env,
                        worker_conf,
                        build_path_cache,
                        false,
                    )
                    .await
                    {
                        Ok(prepared) => {
                            tracing::debug!(
                                "ROUTING: Prepared bundle {} at {:?}",
                                build.build_id,
                                prepared.extract_dir
                            );
                            extracted_path = Some(prepared.extract_dir);
                        }
                        Err(e) => {
                            tracing::warn!(
                                "ROUTING: Failed to prepare bundle {} on demand: {}",
                                build.build_id,
                                e
                            );
                        }
                    }
                }

                let Some(extracted_path) = extracted_path else {
                    tracing::debug!(
                        "ROUTING: Bundle build {} (project {}) could not be extracted, skipping",
                        build.build_id,
                        project.name
                    );
                    unavailable_builds += 1;
                    continue;
                };

                // Use cached bundle metadata (manifest + pre-canonicalized BytecodeCache)
                // so warm legacy hot:call lookups do not re-parse manifest.hot per build.
                let bundle_meta =
                    build_path_cache.get_or_load_meta(&build.build_id, &extracted_path);
                match bundle_meta.manifest.as_ref() {
                    Some(manifest) => {
                        tracing::debug!(
                            "ROUTING: Loaded manifest for bundle {}, cache_key={:?}",
                            manifest.bundle_name,
                            manifest.cache_key.as_ref().map(|k| &k[..12.min(k.len())])
                        );
                        if let Some(ref cache_key) = manifest.cache_key {
                            tracing::debug!(
                                "ROUTING: Bundle cache dir={:?}",
                                bundle_meta.effective_cache_dir
                            );

                            let mut check_result = bytecode_has_function(
                                &bundle_meta.bytecode_cache,
                                cache_key,
                                function_name,
                            );

                            // If cache doesn't exist or needs recompilation, compile it now
                            if check_result == CacheCheckResult::NeedsRecompile
                                || check_result == CacheCheckResult::CacheNotFound
                            {
                                let reason = if check_result == CacheCheckResult::NeedsRecompile {
                                    "version mismatch"
                                } else {
                                    "cache not found"
                                };
                                tracing::debug!(
                                    "ROUTING: Bundle build {} cache needs compilation ({}), compiling...",
                                    build.build_id,
                                    reason
                                );
                                if recompile_bundle_cache(&extracted_path, manifest) {
                                    check_result = bytecode_has_function(
                                        &bundle_meta.bytecode_cache,
                                        cache_key,
                                        function_name,
                                    );
                                } else {
                                    tracing::error!(
                                        "ROUTING: Bundle build {} compilation failed",
                                        build.build_id
                                    );
                                }
                            }

                            match check_result {
                                CacheCheckResult::Found => {
                                    tracing::debug!(
                                        "ROUTING: Found function '{}' in bundle build {} (project {})",
                                        function_name,
                                        build.build_id,
                                        project.name
                                    );
                                    matching_builds.push((build, project.name));
                                }
                                CacheCheckResult::NotFound => {
                                    tracing::debug!(
                                        "ROUTING: Function '{}' NOT found in bundle {} (project {})",
                                        function_name,
                                        build.build_id,
                                        project.name
                                    );
                                }
                                CacheCheckResult::NeedsRecompile
                                | CacheCheckResult::CacheNotFound => {
                                    // Compilation was attempted but failed or still has issues
                                    tracing::error!(
                                        "ROUTING: Bundle build {} still has cache issues after compilation attempt",
                                        build.build_id
                                    );
                                    unavailable_builds += 1;
                                }
                            }
                        } else {
                            tracing::warn!(
                                "ROUTING: Bundle build {} manifest has no cache_key",
                                build.build_id
                            );
                            unavailable_builds += 1;
                        }
                    }
                    None => {
                        tracing::warn!(
                            "ROUTING: Failed to read manifest for bundle build {} at {:?}",
                            build.build_id,
                            extracted_path
                        );
                        unavailable_builds += 1;
                    }
                }
            }
            "live" => {
                if let Err(error) =
                    hot::profile::authorized_live_project(db, worker_conf, &build).await
                {
                    tracing::warn!(build_id = %build.build_id, %error, "Skipping live build outside host profile");
                    continue;
                }
                // LIVE BUILD: Calculate cache key from discovered source files
                let src_paths = hot::project::get_project_src_paths(worker_conf, &project.name);

                if src_paths.is_empty() {
                    tracing::warn!(
                        "ROUTING: Live build {} (project {}) has no source paths configured, skipping",
                        build.build_id,
                        project.name
                    );
                    continue;
                }

                // Calculate content-hashed cache key shared with `hot_task_worker`.
                // Retry once in case an atomic editor save briefly hid a file.
                let Ok(live_key) = hot::project::calculate_live_build_cache_key(
                    worker_conf,
                    &project.name,
                    &src_paths,
                )
                .or_else(|_| {
                    hot::project::calculate_live_build_cache_key(
                        worker_conf,
                        &project.name,
                        &src_paths,
                    )
                }) else {
                    tracing::error!(
                        "ROUTING: Live build {} failed to calculate cache key",
                        build.build_id
                    );
                    unavailable_builds += 1;
                    continue;
                };
                let cache_key = live_key.cache_key;
                let file_hashes = live_key.file_hashes;

                let mut check_result = bytecode_has_function(cache, &cache_key, function_name);

                // If cache doesn't exist or needs recompilation, compile it now
                if check_result == CacheCheckResult::NeedsRecompile
                    || check_result == CacheCheckResult::CacheNotFound
                {
                    let reason = if check_result == CacheCheckResult::NeedsRecompile {
                        "version mismatch"
                    } else {
                        "cache not found"
                    };
                    tracing::debug!(
                        "ROUTING: Live build {} cache needs compilation ({}), compiling...",
                        build.build_id,
                        reason
                    );
                    if recompile_live_build_cache(
                        cache,
                        &src_paths,
                        &project.name,
                        &cache_key,
                        &file_hashes,
                        Some(worker_conf),
                    ) {
                        // Create a fresh cache instance after compilation
                        let fresh_cache = hot::lang::cache::bytecode_cache::BytecodeCache::new(
                            cache.cache_dir().to_path_buf(),
                        );
                        check_result =
                            bytecode_has_function(&fresh_cache, &cache_key, function_name);
                    } else {
                        tracing::error!(
                            "ROUTING: Live build {} compilation failed",
                            build.build_id
                        );
                    }
                }

                if check_result == CacheCheckResult::Found {
                    debug!(
                        "Found function '{}' in live build {} (project {})",
                        function_name, build.build_id, project.name
                    );
                    matching_builds.push((build, project.name));
                } else {
                    if check_result != CacheCheckResult::NotFound {
                        unavailable_builds += 1;
                    }
                    tracing::debug!(
                        "ROUTING: Function '{}' NOT found in live build {} (project {})",
                        function_name,
                        build.build_id,
                        project.name
                    );
                }
            }
            other => {
                tracing::warn!(
                    "ROUTING: Build {} has unknown build_type '{}', skipping",
                    build.build_id,
                    other
                );
            }
        }
    }

    if matching_builds.is_empty() {
        // `None` claims no deployed build has the function, which fails the
        // call; a build that could not be inspected leaves that open.
        if unavailable_builds > 0 {
            return Err(format!(
                "{} deployed build(s) could not be inspected for it",
                unavailable_builds
            ));
        }
        // If not found in cache, try to infer from namespace
        if let Some((namespace, _)) = function_name.rsplit_once('/') {
            debug!(
                "Function '{}' not found in cache, trying namespace-based lookup for '{}'",
                function_name, namespace
            );
            // Future improvement: store namespace -> project mapping in DB.
        }
        return Ok(None);
    }

    // Single match - no tie-breaker needed
    if matching_builds.len() == 1 {
        let (build, project_name) = matching_builds.into_iter().next().unwrap();
        return Ok(Some(RoutingResult {
            build,
            project_name,
            tie_breaker_used: false,
            matched_project_names: vec![],
        }));
    }

    // Multiple matches - use target_project_id as tie-breaker if available
    let matched_project_names: Vec<String> = matching_builds
        .iter()
        .map(|(_, name)| name.clone())
        .collect();

    if let Some(target_id) = target_project_id {
        // Try to find the build from the target project
        if let Some((build, project_name)) = matching_builds
            .iter()
            .find(|(b, _)| b.project_id == target_id)
            .cloned()
        {
            debug!(
                "Using target_project_id {} as tie-breaker for function '{}' (matched {} projects)",
                target_id,
                function_name,
                matched_project_names.len()
            );
            return Ok(Some(RoutingResult {
                build,
                project_name,
                tie_breaker_used: true,
                matched_project_names,
            }));
        }
    }

    // No tie-breaker available or target project not in matches - use first match
    let (build, project_name) = matching_builds.into_iter().next().unwrap();
    warn!(
        "Multiple builds have function '{}', using first match '{}' (no tie-breaker available). Matched projects: {:?}",
        function_name, project_name, matched_project_names
    );
    Ok(Some(RoutingResult {
        build,
        project_name,
        tie_breaker_used: true, // Still flag as tie-breaker situation even though we used default
        matched_project_names,
    }))
}

fn is_schedule_mutation_event(event_type: &str) -> bool {
    matches!(event_type, "hot:schedule:new" | "hot:schedule:cancel")
}

/// The build an event must run in, when it names one: the sender's build, for
/// the event types bound to a build. A call or schedule fire runs a function
/// of that build. A schedule is created in, and cancelled by function from,
/// the build whose handler runs `hot:schedule:new` or `hot:schedule:cancel`;
/// in another project's build it would be bound to that project, and its
/// next deployment would cancel it. An event with no build, as the API
/// publishes, has no exact target.
fn exact_target_build(event_type: &str, build_id: Option<Uuid>) -> Option<Uuid> {
    build_id.filter(|_| {
        matches!(
            event_type,
            "hot:call" | "hot:schedule" | "hot:schedule:new" | "hot:schedule:cancel"
        )
    })
}

/// Resolve the effective target build for an exact-target event.
///
/// If the target build is no longer deployed/active/ready (superseded by a
/// newer deployment of the same project while the event was queued), an event
/// about the project's schedules moves to the project's currently deployed
/// active build instead of dropping into the DLQ: `hot:schedule:new` and
/// `hot:schedule:cancel` always, and a `hot:schedule` fire where that build
/// still runs the schedule. A `hot:call` stays with the build that sent it.
async fn resolve_exact_target_build(
    db: &DatabasePool,
    event_type: &str,
    event_data: &Val,
    exact_target_build: Option<Uuid>,
) -> Result<Option<Uuid>, hot::db::EventHandlerError> {
    let Some(build_id) = exact_target_build else {
        return Ok(None);
    };
    if !is_schedule_mutation_event(event_type) && event_type != "hot:schedule" {
        return Ok(Some(build_id));
    }
    let sender_build = match Build::get_build(db, &build_id).await {
        Ok(build) => build,
        Err(hot::db::BuildError::NotFound) => return Ok(Some(build_id)),
        Err(hot::db::BuildError::Database(err)) => {
            return Err(hot::db::EventHandlerError::Database(err));
        }
        Err(err) => {
            return Err(hot::db::EventHandlerError::RuntimeRevision(err.to_string()));
        }
    };
    if sender_build.deployed
        && sender_build.active
        && sender_build.runtime_status == Build::RUNTIME_STATUS_READY
    {
        return Ok(Some(build_id));
    }
    let deployed = match Build::get_deployed_build_by_project(db, &sender_build.project_id).await {
        Ok(deployed) => deployed,
        Err(hot::db::BuildError::Database(err)) => {
            return Err(hot::db::EventHandlerError::Database(err));
        }
        Err(err) => {
            return Err(hot::db::EventHandlerError::RuntimeRevision(err.to_string()));
        }
    };
    if let Some(deployed) = deployed
        && deployed.active
        && (is_schedule_mutation_event(event_type)
            || fired_schedule_runs_on_build(db, event_data, &deployed.build_id).await?)
    {
        debug!(
            "hot.dev: '{}' target build {} superseded by deployed build {} for project {}",
            event_type, build_id, deployed.build_id, sender_build.project_id
        );
        return Ok(Some(deployed.build_id));
    }
    Ok(Some(build_id))
}

/// Whether a fire of the schedule `event_data` names runs on `build_id`, the
/// build a deployment replaced the schedule's own with. A dynamic schedule
/// belongs to its project and runs on any of its builds, one-time ones that
/// are spent as they fire included. A metadata schedule belongs to the code:
/// it runs where the build schedules the same function at the same times.
async fn fired_schedule_runs_on_build(
    db: &DatabasePool,
    event_data: &Val,
    build_id: &Uuid,
) -> Result<bool, hot::db::EventHandlerError> {
    use hot::db::ScheduleError;
    let lookup_error = |err: ScheduleError| match err {
        ScheduleError::Database(err) => hot::db::EventHandlerError::Database(err),
        err => hot::db::EventHandlerError::RuntimeRevision(err.to_string()),
    };
    // An event sent with `send("hot:schedule", ...)` names no schedule.
    let Some(schedule_id) = extract_schedule_id_from_event_data(event_data) else {
        return Ok(false);
    };
    let schedule = match Schedule::get_schedule(db, &schedule_id).await {
        Ok(schedule) => schedule,
        Err(ScheduleError::Database(sqlx::Error::RowNotFound)) => return Ok(false),
        Err(err) => return Err(lookup_error(err)),
    };
    if schedule.value.is_some() {
        return Ok(true);
    }
    Ok(Schedule::get_counterpart_on_build(db, &schedule, build_id)
        .await
        .map_err(lookup_error)?
        .is_some())
}

/// The handlers an event may run, and the build they are bound to when the
/// event has an exact target: that build's own, or else every deployed
/// build's in the environment.
async fn event_handlers_for(
    db: &DatabasePool,
    env_id: &Uuid,
    event_type: &str,
    event_data: &Val,
    exact_target_build: Option<Uuid>,
) -> Result<(Option<Uuid>, Vec<EventHandler>), hot::db::EventHandlerError> {
    let target = resolve_exact_target_build(db, event_type, event_data, exact_target_build).await?;
    let handlers = match target {
        Some(build_id) => {
            EventHandler::get_event_handlers_by_build_and_event_type_cached(
                db, &build_id, event_type,
            )
            .await?
        }
        None => {
            EventHandler::get_event_handlers_by_env_and_event_type(db, env_id, event_type).await?
        }
    };
    Ok((target, handlers))
}

/// A runnable `once` handler for a hot:call whose function no deployed
/// build has, preferring the call's target project. Its run fails resolving
/// the function, so the caller gets a run:fail instead of waiting out its
/// timeout.
async fn handler_for_missing_function(
    db: &DatabasePool,
    once_handlers: &[EventHandler],
    target_project_id: Option<Uuid>,
) -> Result<Option<EventHandler>, String> {
    let mut first_runnable = None;
    for handler in once_handlers {
        let build = Build::get_build(db, &handler.build_id)
            .await
            .map_err(|e| format!("Cannot resolve handler build: {e}"))?;
        if !build.deployed
            || !build.active
            || build.runtime_status != Build::RUNTIME_STATUS_READY
            || build.runtime_version_error_message().is_some()
        {
            continue;
        }
        if target_project_id == Some(build.project_id) {
            return Ok(Some(handler.clone()));
        }
        first_runnable.get_or_insert_with(|| handler.clone());
    }
    Ok(first_runnable)
}

/// Execute a single event handler with isolated build context (test helper).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn execute_single_event_handler(
    db: &DatabasePool,
    build: &Build,
    env_id: &Uuid,
    worker_conf: &Val,
    event_handler: &EventHandler,
    event_message: &EventMessage,
    emitter: Option<std::sync::Arc<dyn EngineEventEmitter>>,
    event_publisher: Option<std::sync::Arc<dyn EventPublisher>>,
    encryption: Option<Arc<ContextEncryption>>,
    cache: Arc<hot::lang::cache::bytecode_cache::BytecodeCache>,
    shutdown_coordinator: Arc<ShutdownCoordinator>,
    run_id: Uuid,
    build_path_cache: Arc<BuildPathCache>,
    dev_context_storage: Option<DevContextStorage>,
    stream_publisher: Option<Arc<StreamPubSub>>,
    task_queue: Arc<ProcessingQueue<TaskRequest>>,
    execution_services: Arc<WorkerExecutionServices>,
    blocking_execution_slots: Arc<Semaphore>,
    claim: Option<watch::Receiver<Option<ClaimLoss>>>,
) -> Result<(), String> {
    execute_single_event_handler_with_opts(
        db,
        build,
        None,
        false,
        None,
        env_id,
        worker_conf,
        event_handler,
        event_message,
        emitter,
        event_publisher,
        encryption,
        cache,
        shutdown_coordinator,
        run_id,
        build_path_cache,
        dev_context_storage,
        stream_publisher,
        task_queue,
        execution_services,
        blocking_execution_slots,
        claim,
        None,
    )
    .await
}

/// Execute a single event handler with isolated build context, accepting an
/// already-loaded active `Project` plus proofs that the caller already durably
/// admitted this run and verified `origin_run_id` scope so setup skips
/// redundant Postgres round-trips.
#[allow(clippy::too_many_arguments)]
async fn execute_single_event_handler_with_opts(
    db: &DatabasePool,
    build: &Build,
    preloaded_project: Option<Project>,
    pre_admitted: bool,
    verified_origin: Option<Uuid>,
    env_id: &Uuid,
    worker_conf: &Val,
    event_handler: &EventHandler,
    event_message: &EventMessage,
    emitter: Option<std::sync::Arc<dyn EngineEventEmitter>>,
    event_publisher: Option<std::sync::Arc<dyn EventPublisher>>,
    encryption: Option<Arc<ContextEncryption>>,
    cache: Arc<hot::lang::cache::bytecode_cache::BytecodeCache>,
    shutdown_coordinator: Arc<ShutdownCoordinator>,
    run_id: Uuid,
    build_path_cache: Arc<BuildPathCache>,
    dev_context_storage: Option<DevContextStorage>,
    stream_publisher: Option<Arc<StreamPubSub>>,
    task_queue: Arc<ProcessingQueue<TaskRequest>>,
    execution_services: Arc<WorkerExecutionServices>,
    blocking_execution_slots: Arc<Semaphore>,
    claim: Option<watch::Receiver<Option<ClaimLoss>>>,
    hand_back: Option<HandBack<'_>>,
) -> Result<(), String> {
    let (setup_complete_tx, setup_complete_rx) = tokio::sync::oneshot::channel();
    let (source_resolved_tx, source_resolved_rx) = tokio::sync::oneshot::channel();
    let run_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let execution = execute_single_event_handler_inner(
        db,
        build,
        preloaded_project,
        pre_admitted,
        verified_origin,
        env_id,
        worker_conf,
        event_handler,
        event_message,
        emitter,
        event_publisher,
        encryption,
        cache,
        shutdown_coordinator,
        run_id,
        build_path_cache,
        dev_context_storage,
        stream_publisher,
        task_queue,
        execution_services,
        blocking_execution_slots,
        claim,
        hand_back,
        source_resolved_tx,
        setup_complete_tx,
        Arc::clone(&run_started),
    );

    await_event_handler_setup(
        execution,
        setup_complete_rx,
        source_resolved_rx,
        EVENT_SOURCE_RETRIEVAL_TIMEOUT,
        EVENT_SETUP_TIMEOUT,
    )
    .await
    .map_err(|error| {
        if run_started.load(std::sync::atomic::Ordering::Acquire) {
            error
        } else {
            format!("{error} {RUN_NOT_STARTED_TOKEN}")
        }
    })
}

async fn validate_event_origin_scope(
    db: &DatabasePool,
    env_id: Uuid,
    origin_run_id: Option<Uuid>,
    verified_origin: Option<Uuid>,
) -> Result<(), String> {
    if let Some(origin_run_id) = origin_run_id
        && Some(origin_run_id) != verified_origin
    {
        let origin = hot::db::Run::get_run(db, &origin_run_id)
            .await
            .map_err(|error| format!("Cannot resolve event origin run: {error}"))?;
        if origin.env_id != env_id {
            return Err("Event origin run belongs to another environment".into());
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn execute_single_event_handler_inner(
    db: &DatabasePool,
    build: &Build,
    preloaded_project: Option<Project>,
    pre_admitted: bool,
    verified_origin: Option<Uuid>,
    _env_id: &Uuid,
    worker_conf: &Val,
    event_handler: &EventHandler,
    event_message: &EventMessage,
    emitter: Option<std::sync::Arc<dyn EngineEventEmitter>>,
    event_publisher: Option<std::sync::Arc<dyn EventPublisher>>,
    encryption: Option<Arc<ContextEncryption>>,
    cache: Arc<hot::lang::cache::bytecode_cache::BytecodeCache>,
    shutdown_coordinator: Arc<ShutdownCoordinator>,
    run_id: Uuid, // Accept run_id as parameter (already registered by caller)
    build_path_cache: Arc<BuildPathCache>, // NEW: Cache for extracted build paths
    dev_context_storage: Option<DevContextStorage>, // Context from hot/ctx.hot for dev mode
    stream_publisher: Option<Arc<StreamPubSub>>, // Stream pub/sub for real-time SSE updates
    task_queue: Arc<ProcessingQueue<TaskRequest>>,
    execution_services: Arc<WorkerExecutionServices>,
    blocking_execution_slots: Arc<Semaphore>,
    claim: Option<watch::Receiver<Option<ClaimLoss>>>,
    hand_back: Option<HandBack<'_>>,
    source_resolved: tokio::sync::oneshot::Sender<()>,
    setup_complete: tokio::sync::oneshot::Sender<()>,
    // Set once the run has started (see `RunStartWatch`).
    run_has_started: Arc<std::sync::atomic::AtomicBool>,
) -> Result<(), String> {
    // The caller already registered `run_id`; from here this guard owns
    // unregistration on every exit path (see `RunRegistration` docs).
    let _run_registration = RunRegistration::new(Arc::clone(&shutdown_coordinator), run_id);
    // Before the build's extraction is looked up below: the run may outlive
    // this build's deployment. Moved into `spawn_blocking` so one lease covers
    // both setup and detached VM execution; live builds never use bundle dirs.
    let bundle_lease = (!build.is_live()).then(|| build_path_cache.lease(build.build_id));

    let org_id = event_message
        .body
        .execution_context
        .org_id
        .ok_or("Hydrated event has no organization scope")?;
    if event_message.body.event.env_id != *_env_id {
        return Err("Execution environment does not match hydrated event".into());
    }
    let scoped_db = db.with_scope(DatabaseScope::Environment {
        org_id,
        env_id: *_env_id,
    });
    let db = &scoped_db;

    // TIMING: Track execution phases
    let timing_start = std::time::Instant::now();

    // Get project information for execution
    debug!("Executing event handler for build: {}", build.build_id);

    // Reuse preloaded active project when provided by handler resolution;
    // fall back to DB lookup for direct/test callers.
    let project = match preloaded_project {
        Some(project) if project.active && project.project_id == build.project_id => project,
        _ => Project::get_project(db, &build.project_id)
            .await
            .map_err(|e| format!("Failed to get project for build: {}", e))?,
    };
    if project.env_id != event_message.body.event.env_id {
        return Err(format!(
            "Build {} belongs to environment {}, not event environment {}",
            build.build_id, project.env_id, event_message.body.event.env_id
        ));
    }

    let timing_after_project = timing_start.elapsed();
    debug!(
        "TIMING [{}]: get_project: {:?}",
        run_id.as_simple(),
        timing_after_project
    );

    // NOTE: run_id is now passed in and already registered by the caller
    // This allows the caller to handle timeout scenarios and unregister the run

    debug!(
        "Executing event handler: {} ({})",
        event_handler.event_handler_id, run_id
    );

    // Create execution context with same env_id, user_id, org_id but new run_id
    // Use appropriate run type based on event type
    let run_type_id = if event_message.body.event.event_type == "hot:call" {
        hot::db::run::RunType::Call.as_id()
    } else if event_message.body.event.event_type == "hot:schedule" {
        hot::db::run::RunType::Schedule.as_id()
    } else {
        hot::db::run::RunType::Event.as_id()
    };

    // Check for manual retry context in event data (for UI-triggered retries).
    // Ignore non-valid `"retry"` maps (missing `origin-run-id`) so arbitrary
    // user event data containing a `"retry"` field never corrupts run lineage.
    let retry_context = hot::env::retry::RetryContext::from_event_data(
        &event_message.body.event.event_data,
        worker_conf,
    )
    .filter(|ctx| ctx.is_valid());

    // For origin_run_id: determine based on event type and context
    let origin_run_id = if let Some(ref ctx) = retry_context {
        // Manual retry: use the origin_run_id from retry context
        ctx.origin_run_id
    } else if event_message.body.event.event_type == "hot:schedule" {
        // Scheduler retries carry origin_run_id in execution context;
        // normal scheduled events have it as None
        event_message.body.execution_context.origin_run_id
    } else if event_message.body.event.event_type == "hot:call" {
        // For hot:call events (UI-triggered retry/rerun), use origin_run_id from execution context
        // The app sets this correctly: Some(original_run_id) for retries, None for re-runs
        // We do NOT use execution_context.run_id here because that's the NEW run's ID
        event_message.body.execution_context.origin_run_id
    } else {
        // Check if this event was triggered by Hot code (send-event) or published via API
        // API-published events have origin_run_id = None in the execution context
        // Hot code send-event sets origin_run_id to the current run's ID
        //
        // We use the origin_run_id from the execution context if it exists,
        // otherwise None (for API-published events where run_id is just a new UUID placeholder)
        event_message.body.execution_context.origin_run_id
    };

    // Payload retry metadata can override the queue context checked during
    // hydration. Validate the final origin before any execution/trace writes,
    // including on SQLite where a scoped handle does not filter reads.
    validate_event_origin_scope(db, project.env_id, origin_run_id, verified_origin).await?;

    // For stream_id: use the stream_id from the event
    // The event was already created with a stream_id by the scheduler/publisher
    let stream_id = event_message.body.event.stream_id;

    // For user_id: if not provided in event context (e.g. for scheduled events),
    // use the build's creator as the user for this execution
    let user_id = event_message
        .body
        .execution_context
        .user_id
        .or(Some(build.created_by_user_id));

    // For org_id: if not provided in event context (e.g. scheduler sets it to None),
    // resolve it from the project's environment
    // Also resolve env_name and org_slug for RunInfo
    let (org_id, env_name, org_slug) =
        if let Some(org_id) = event_message.body.execution_context.org_id {
            // org_id provided, but we may still need env_name and org_slug
            let env_name = if event_message.body.execution_context.env_name.is_some() {
                event_message.body.execution_context.env_name.clone()
            } else if let Some(env_id) = event_message.body.execution_context.env_id {
                Env::get_env(db, &env_id).await.ok().map(|e| e.name)
            } else {
                None
            };
            let org_slug = if event_message.body.execution_context.org_slug.is_some() {
                event_message.body.execution_context.org_slug.clone()
            } else {
                hot::db::org::Org::get_org(db, &org_id)
                    .await
                    .ok()
                    .map(|o| o.slug)
            };
            (Some(org_id), env_name, org_slug)
        } else {
            // Fall back to getting org_id from project -> env
            debug!(
                "org_id not in execution context, resolving from env_id={}",
                project.env_id
            );
            match Env::get_env(db, &project.env_id).await {
                Ok(env) => {
                    debug!("Resolved org_id={} from environment", env.org_id);
                    let org_slug = hot::db::org::Org::get_org(db, &env.org_id)
                        .await
                        .ok()
                        .map(|o| o.slug);
                    (Some(env.org_id), Some(env.name), org_slug)
                }
                Err(e) => {
                    error!(
                        "Failed to resolve org_id from env {}: {}",
                        project.env_id, e
                    );
                    (None, None, None)
                }
            }
        };
    let org_id = org_id.ok_or_else(|| {
        format!(
            "Cannot execute build {} without an authoritative org_id for tenant-scoped services",
            build.build_id
        )
    })?;

    // Extract retry attempt: use retry context from event data if present (for retried runs)
    let retry_attempt = if let Some(ref ctx) = retry_context {
        ctx.attempt
    } else {
        // For scheduler-initiated retries, the retry_attempt is carried
        // in the execution context (not in event data "retry" key).
        // Normal (non-retry) scheduled events have retry_attempt = 0.
        event_message.body.execution_context.retry_attempt
    };

    let retry_config = run_retry_config(
        db,
        &build.build_id,
        run_type_id,
        event_handler,
        &event_message.body.event.event_data,
    )
    .await;

    // Until the run's program loads and names its function's own budget, it
    // has the default one.
    let default_budget = RunBudget::new(
        None,
        get_run_timeout(worker_conf),
        get_max_run_timeout(worker_conf),
    );

    let mut _execution_context = ExecutionContext::new_with_event_and_origin(
        run_id,
        stream_id,
        run_type_id,
        event_message.body.execution_context.env_id,
        user_id,
        Some(org_id),
        Some(build.build_id), // Use resolved deployed build_id (not event context which may be None for API-published events)
        Some(event_message.body.event.event_id), // Include the event_id (now exists in DB)
        origin_run_id,        // From retry context or event type
    )
    .with_build_hash(Some(build.hash.clone()))
    .with_project(Some(build.project_id), Some(project.name.clone()))
    .with_retry_attempt(retry_attempt)
    .with_retry_config(&retry_config)
    .with_env_name(env_name)
    .with_org_slug(org_slug)
    .with_event_handler_fn(event_handler.function_name())
    .with_agent_type(
        resolve_agent_type_for_execution(db, &build.build_id, event_handler, event_message).await,
    );
    if let Some(queue_timing) = event_message.body.execution_context.queue_timing.clone() {
        _execution_context = _execution_context.with_queue_timing(queue_timing);
    }
    _execution_context.secret_value_hashes = event_message
        .body
        .execution_context
        .secret_value_hashes
        .clone();
    // An org can turn call tracing off (the `call_tracing` feature); the run
    // still records its lifecycle.
    if emitter.is_some() {
        _execution_context = _execution_context.with_trace_calls(
            hot::db::features::Features::call_tracing_for_org_cached(db, &org_id).await,
        );
    }

    // Set once the worker decides to stop this run (see `run_must_stop`), so
    // the failure the VM records as it unwinds names the reason.
    let stopped = Arc::new(RunStopNote::default());
    let hard_stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));

    // Create event object with type and data structure
    let event_object = val!({
        "type": event_message.body.event.event_type.clone(),
        "data": event_message.body.event.event_data.clone()
    });

    // Build the function name in the format expected: namespace/variable
    let function_name = format!("{}/{}", event_handler.ns, event_handler.var);
    // The function whose `timeout` meta sets the run's budget: the target of
    // a call or a schedule, which run through hot-std's generic handlers, or
    // else the handler itself.
    let timeout_function = if event_message.body.event.event_type == "hot:call"
        || event_message.body.event.event_type == "hot:schedule"
    {
        extract_target_function_from_event(&event_message.body.event.event_data)
    } else {
        None
    }
    .unwrap_or_else(|| function_name.clone());

    debug!(
        event_type = %event_message.body.event.event_type,
        event_id = %event_message.body.event.event_id,
        run_id = %run_id,
        "Executing event handler function: {}",
        function_name
    );

    // Note: run:start event will be emitted by the VM when execution begins
    // We don't emit it here to avoid duplicate emissions
    //
    // CRITICAL: If ANY error occurs between here and VM.execute(), run:start will NEVER be emitted!
    // This means the run won't exist in the database even though the event was attempted.
    //
    // Stream and dashboard subscribers hear of the start from
    // `RunStartPublisher` asynchronously once the VM has recorded it. Keeping
    // `StoppedRunEmitter` outside `RunStartPublisher` drops any `run:start`
    // emitted after a hard stop so a detached VM thread cannot initiate a late
    // publication (a hard stop that lands after `emit(run:start)` while the
    // background flush is already in flight still lets `run:start` finish and
    // orders `run:fail` behind it). Keeping `RunStartWatch` inside guarantees
    // any path that observes `run_has_started` also waits on
    // `RunStartPublisher` before publishing a terminal event.
    let mut run_start_publisher = None;
    let emitter_for_events = emitter.clone().map(|inner| {
        let inner = RunStartWatch::wrap(inner, run_id, Arc::clone(&run_has_started));
        let inner = if let Some(publisher) = stream_publisher.as_ref() {
            let start_pub = Arc::new(RunStartPublisher::new(
                inner,
                Arc::clone(publisher),
                run_id,
                event_message.body.event.env_id,
                stream_id,
                event_message.body.execution_context.event_id,
                Some(build.project_id),
                function_name.clone(),
                run_type_name(&event_message.body.event.event_type),
            ));
            run_start_publisher = Some(Arc::clone(&start_pub));
            start_pub as Arc<dyn EngineEventEmitter>
        } else {
            inner
        };
        Arc::new(StoppedRunEmitter {
            inner,
            run_id,
            stopped: Arc::clone(&stopped),
            hard_stopped: Arc::clone(&hard_stopped),
        }) as Arc<dyn EngineEventEmitter>
    });

    // A live build may use host files and development context only after
    // matching the current profile. Deployed bundles must resolve their own bytes.
    if build.is_live() {
        hot::profile::authorized_live_project(db, worker_conf, build).await?;
    }

    // Get source paths and cached bundle metadata for the project.
    // For warm bundle builds, `get_completed_bundle_meta` returns cached
    // `src_paths`, `manifest`, pre-canonicalized `BytecodeCache`, and
    // `ResourceRegistry` (plus the in-memory `CachedBytecode` on RAM hit)
    // without re-parsing `manifest.hot` or scanning `.hot/cache/`.
    let (
        src_paths,
        is_bundle_build,
        bundle_extract_path,
        bundle_manifest,
        bundle_meta,
        preloaded_bytecode,
    ) = if build.is_live() {
        // Live builds (including local dev) always execute from configured
        // project source paths. Do not attempt bundle storage/extraction for
        // these builds; storage may not exist in local dev.
        (
            hot::project::get_project_src_paths(worker_conf, &project.name),
            false,
            None,
            None,
            None,
            None,
        )
    } else if let Some((meta, cached_in_memory)) =
        get_completed_bundle_meta(build, &build_path_cache)
    {
        if let Some(ref m) = meta.manifest {
            debug!(
                "Bundle manifest (cached): name={}, cache_key={:?}",
                m.bundle_name, m.cache_key
            );
        }
        (
            meta.src_paths.clone(),
            true,
            Some(meta.extract_dir.clone()),
            meta.manifest.clone(),
            Some(meta),
            cached_in_memory,
        )
    } else {
        // Build not in cache - need to extract it on-demand from storage
        // Use extraction lock to prevent race conditions between threads (in-process)
        let extraction_lock = build_path_cache.get_extraction_lock(&build.build_id);
        let _lock_guard = extraction_lock.lock().await;

        // Double-check in-memory cache after acquiring lock (another thread may have just finished)
        if let Some((meta, cached_in_memory)) = get_completed_bundle_meta(build, &build_path_cache)
        {
            debug!(
                "Build {} was extracted by another thread while waiting for lock",
                build.build_id
            );
            (
                meta.src_paths.clone(),
                true,
                Some(meta.extract_dir.clone()),
                meta.manifest.clone(),
                Some(meta),
                cached_in_memory,
            )
        } else {
            // Acquire cross-process file lock to prevent races with other hot processes
            let extract_dir =
                std::path::PathBuf::from(format!(".hot/run/build-{}", build.build_id.as_simple()));

            // Acquire cross-process file lock - must live for duration of extraction
            // The lock file itself provides cross-process synchronization
            let file_lock_guard = match BuildPathCache::acquire_file_lock(&build.build_id) {
                Ok(lock) => acquire_file_write_lock_async(lock, FILE_LOCK_WAIT_TIMEOUT).await,
                Err(_) => None,
            };

            // Check if another process already extracted (via marker file)
            if BuildPathCache::is_extraction_complete(&extract_dir) {
                debug!("Build {} was extracted by another process", build.build_id);
                let meta = build_path_cache.get_or_load_meta(&build.build_id, &extract_dir);
                (
                    meta.src_paths.clone(),
                    true,
                    Some(meta.extract_dir.clone()),
                    meta.manifest.clone(),
                    Some(meta),
                    None,
                )
            } else {
                debug!(
                    "Build {} not in cache, attempting to extract from storage",
                    build.build_id
                );

                let env = Env::get_env(db, &project.env_id)
                    .await
                    .map_err(|error| format!("Cannot resolve bundle environment: {error}"))?;
                let build_data = retrieve_build_data(build, &project, &env, worker_conf).await?;
                let prep_permit = acquire_blocking_execution_slot(
                    Arc::clone(&blocking_execution_slots),
                    run_id,
                    BLOCKING_SLOT_ACQUIRE_TIMEOUT,
                )
                .await?;
                let prep_build_id = build.build_id;
                let prep_project_name = project.name.clone();
                let holds_file_lock = file_lock_guard.is_some();
                // Move both the lease and the cross-process file lock into the
                // blocking closure so if the setup watchdog cancels this future
                // while extraction is still writing, neither is released early.
                let prep_lease = build_path_cache.lease(build.build_id);
                let prepared = tokio::task::spawn_blocking(move || {
                    let _prep_permit = prep_permit;
                    let _prep_lease = prep_lease;
                    let _prep_file_lock = file_lock_guard;
                    extract_and_precompile_event_bundle(
                        build_data,
                        extract_dir,
                        prep_build_id,
                        prep_project_name,
                        holds_file_lock,
                    )
                })
                .await
                .map_err(|error| format!("Bundle preparation task failed: {error}"))??;
                let (meta, cacheable) = LoadedBundleMeta::from_parts(
                    prepared.extract_dir,
                    prepared.src_paths,
                    prepared.manifest.map(Arc::new),
                );
                let meta = Arc::new(meta);
                if cacheable {
                    build_path_cache.insert_meta(build.build_id, Arc::clone(&meta));
                } else {
                    build_path_cache.insert(build.build_id, meta.extract_dir.clone());
                }
                (
                    meta.src_paths.clone(),
                    true,
                    Some(meta.extract_dir.clone()),
                    meta.manifest.clone(),
                    Some(meta),
                    None,
                )
            } // Close the else block for marker file check
        } // Close the else block for in-memory cache check
    };

    // Source resolution is done — every branch above (live paths, cached
    // extraction, and the cold storage-retrieval path) has produced its
    // src_paths. Hand the setup watchdog over from the roomy
    // EVENT_SOURCE_RETRIEVAL_TIMEOUT window to the tight EVENT_SETUP_TIMEOUT
    // window for the remaining preparation.
    let _ = source_resolved.send(());

    let timing_after_build_path = timing_start.elapsed();
    debug!(
        "TIMING [{}]: build_path_resolution: {:?} (delta: {:?})",
        run_id.as_simple(),
        timing_after_build_path,
        timing_after_build_path - timing_after_project
    );

    // ===== BYTECODE CACHE INTEGRATION =====
    // Calculate cache key for this project's bytecode
    // On first run: compile and save cache
    // On subsequent runs: load from cache (from memory if available, otherwise disk)
    // Note: cache is now a shared Arc passed from worker initialization

    // For bundle builds, use the manifest's pre-computed cache key and file hashes
    // This is more efficient and ensures we use the exact same hashes from build time
    let (cache_key, file_hashes) = if let Some(ref manifest) = bundle_manifest {
        // Use manifest's pre-computed values
        let key = manifest.cache_key.clone().unwrap_or_default();
        let hashes = manifest.file_hashes.clone();
        debug!(
            "Using manifest cache key for bundle '{}': {} ({} files)",
            manifest.bundle_name,
            if key.len() > 12 { &key[..12] } else { &key },
            hashes.len()
        );
        (key, hashes)
    } else if !is_bundle_build {
        // Live build: discover and hash dependencies + project source files on
        // the blocking pool so directory scans and file hashing never stall
        // Tokio async workers. Retry once for transient atomic editor saves.
        let conf_for_hash = worker_conf.clone();
        let project_name_for_hash = project.name.clone();
        let src_paths_for_hash = src_paths.clone();
        match tokio::task::spawn_blocking(move || {
            hot::project::calculate_live_build_cache_key(
                &conf_for_hash,
                &project_name_for_hash,
                &src_paths_for_hash,
            )
            .or_else(|_| {
                hot::project::calculate_live_build_cache_key(
                    &conf_for_hash,
                    &project_name_for_hash,
                    &src_paths_for_hash,
                )
            })
        })
        .await
        {
            Ok(Ok(live_key)) => (live_key.cache_key, live_key.file_hashes),
            Ok(Err(e)) => {
                tracing::warn!("Failed to calculate live build cache key: {}", e);
                (String::new(), Vec::new())
            }
            Err(e) => {
                tracing::warn!("Live build cache key task failed: {}", e);
                (String::new(), Vec::new())
            }
        }
    } else {
        // Bundle build without manifest (fallback): hash only bundled src_paths
        // off the async worker thread.
        let src_paths_for_hash = src_paths.clone();
        let project_name_for_hash = project.name.clone();
        tokio::task::spawn_blocking(move || {
            let mut all_source_files = Vec::new();
            for src_path in &src_paths_for_hash {
                if let Ok(files) = hot::lang::engine::Engine::discover_hot_files(src_path) {
                    all_source_files.extend(files);
                }
            }
            let hashes = match hot::lang::cache::bytecode_cache::BytecodeCache::hash_files(
                &all_source_files,
            ) {
                Ok(h) => h,
                Err(e) => {
                    tracing::warn!("Failed to calculate file hashes for cache: {}", e);
                    Vec::new()
                }
            };
            let key = match hot::lang::cache::bytecode_cache::BytecodeCache::calculate_cache_key(
                &project_name_for_hash,
                &hashes,
            ) {
                Ok(k) => k,
                Err(e) => {
                    tracing::warn!("Failed to calculate cache key: {}", e);
                    String::new()
                }
            };
            (key, hashes)
        })
        .await
        .unwrap_or_else(|e| {
            tracing::warn!("Fallback bundle cache key task failed: {}", e);
            (String::new(), Vec::new())
        })
    };

    let timing_after_cache_key = timing_start.elapsed();
    debug!(
        "TIMING [{}]: cache_key_calc: {:?} (delta: {:?})",
        run_id.as_simple(),
        timing_after_cache_key,
        timing_after_cache_key - timing_after_build_path
    );

    // Try to load from cache with registries.
    // Reuse the cached pre-canonicalized `BytecodeCache` (from `LoadedBundleMeta`
    // for bundles or the worker-shared `cache` for live builds) so warm runs
    // avoid per-event `canonicalize()` syscalls.
    let (effective_cache_dir, effective_cache): (
        std::path::PathBuf,
        Arc<hot::lang::cache::bytecode_cache::BytecodeCache>,
    ) = if let Some(ref meta) = bundle_meta {
        debug!(
            "Using bundle-specific cache directory: {}",
            meta.effective_cache_dir.display()
        );
        (
            meta.effective_cache_dir.clone(),
            Arc::clone(&meta.bytecode_cache),
        )
    } else if let Some(ref extract_path) = bundle_extract_path {
        let bundle_cache_dir = extract_path.join(".hot").join("cache");
        debug!(
            "Using bundle-specific cache directory: {}",
            bundle_cache_dir.display()
        );
        let bundle_cache = Arc::new(hot::lang::cache::bytecode_cache::BytecodeCache::new(
            bundle_cache_dir.clone(),
        ));
        (bundle_cache_dir, bundle_cache)
    } else {
        (cache.cache_dir().to_path_buf(), Arc::clone(&cache))
    };

    let cached_bytecode = if let Some(cached) = preloaded_bytecode {
        debug!(
            "✓ Bytecode RAM cache hit for bundle '{}' (key: {})",
            project.name,
            &cache_key[..cache_key.len().min(12)]
        );
        Some(cached)
    } else if !cache_key.is_empty() {
        match effective_cache.try_load_async(&cache_key).await {
            Ok(Some(cached)) => {
                // Both bundle manifests and live builds already address the
                // cache by a fresh content hash of all compiled inputs (sources
                // plus dependencies), so a key hit is already hash-validated.
                debug!(
                    "✓ Bytecode cache hit for {} '{}' (key: {})",
                    if bundle_manifest.is_some() {
                        "bundle"
                    } else {
                        "project"
                    },
                    project.name,
                    &cache_key[..cache_key.len().min(12)]
                );
                Some(cached)
            }
            Ok(None) => {
                debug!(
                    "✗ No cache found for project '{}', will compile and cache",
                    project.name
                );
                None
            }
            Err(e) => {
                tracing::warn!("Failed to load cache: {}, will compile from source", e);
                None
            }
        }
    } else {
        debug!(
            "✗ No cache found for project '{}', will compile and cache",
            project.name
        );
        None
    };
    // ===== END CACHE INTEGRATION =====

    let timing_after_bytecode_cache = timing_start.elapsed();
    debug!(
        "TIMING [{}]: bytecode_cache_check: {:?} (delta: {:?})",
        run_id.as_simple(),
        timing_after_bytecode_cache,
        timing_after_bytecode_cache - timing_after_cache_key
    );

    // Load context variables for this project
    // Merge from multiple sources (later sources override earlier for same keys):
    // 1. Dev context storage (from hot/ctx.hot) - provides defaults/fallback for local dev
    // 2. Environment-level ctx vars (shared across all projects in this env) - override hot/ctx.hot
    // 3. Project-level ctx vars (project-specific) - override env-level and hot/ctx.hot
    //
    // This order ensures database values always win over hot/ctx.hot placeholders,
    // while hot/ctx.hot provides fallback values for keys not set in the database.
    let context_storage: Option<AHashMap<String, hot::val::Val>> = {
        let mut storage = AHashMap::new();

        // 1. First, load dev context storage (from hot/ctx.hot) as the base/fallback
        if build.is_live()
            && let Some(ref dev_ctx_storage) = dev_context_storage
        {
            match dev_ctx_storage.read() {
                Ok(dev_ctx_guard) => {
                    if let Some(ref dev_ctx) = *dev_ctx_guard {
                        debug!(
                            "Loading dev context storage with {} variables for project '{}' (as fallback/defaults)",
                            dev_ctx.len(),
                            project.name
                        );
                        merge_dev_context(dev_ctx, &mut storage, &_execution_context.secret_values);
                    }
                }
                Err(_) => {
                    warn!(
                        "Failed to read dev context storage for project '{}'; continuing without ctx.hot values",
                        project.name
                    );
                }
            }
        }

        // Load tenant-scoped database values from the short-lived cache.
        // Database values override hot/ctx.hot; the cache key includes the
        // authoritative org, environment, and project UUIDs.
        if let Some(encryption) = &encryption {
            debug!(
                "Loading context variables for project '{}' from database (encryption available)",
                project.name
            );
            let database_context = execution_services
                .context_for(
                    encryption,
                    TenantContextKey {
                        org_id,
                        env_id: project.env_id,
                        project_id: project.project_id,
                    },
                )
                .await
                // The run has not started: it must not, without the
                // configuration and secrets its code expects. The event
                // executor classifies the error by its leading token.
                .map_err(|error| error.to_string())?;
            for (key, value) in database_context {
                storage.insert(key, value);
            }
        }

        if storage.is_empty() {
            debug!(
                "No context available for project '{}' (no dev context, no database context)",
                project.name
            );
            None
        } else {
            debug!(
                "Context storage for project '{}': {} total variables (env + project + dev)",
                project.name,
                storage.len()
            );
            Some(storage)
        }
    };

    // Inject hot.request context from caller identity in event data.
    // The MCP handler includes a "caller" map in event.data for service key / session / api key
    // identity. We extract it as a ctx variable so the Hot function can access caller metadata.
    // The API handler hashes only the sensitive fields, not the entire
    // hot.request: the values it hashed are registered here, where they are
    // known, so that they mask inside strings too.
    let context_storage = {
        let mut storage = context_storage.unwrap_or_default();
        if event_message.body.event.event_type == "hot:call"
            && let hot::val::Val::Map(ref data_map) = event_message.body.event.event_data
            && let Some(caller) = data_map.get(&hot::val::Val::from("caller"))
        {
            _execution_context
                .secret_values
                .register_hashed(caller, &_execution_context.secret_value_hashes);
            storage.insert("hot.request".to_string(), caller.clone());
            debug!(
                "Injected hot.request ctx from caller identity for project '{}'",
                project.name
            );
        }
        if storage.is_empty() {
            None
        } else {
            Some(storage)
        }
    };

    let timing_after_context = timing_start.elapsed();
    debug!(
        "TIMING [{}]: context_loading: {:?} (delta: {:?})",
        run_id.as_simple(),
        timing_after_context,
        timing_after_context - timing_after_bytecode_cache
    );

    // Use engine to execute the event handler function with emitter and event publisher
    // NEW: Call function directly with Val arguments (no source code generation/parsing!)
    // This avoids the massive parsing overhead when event_object contains large data (e.g., base64 images)
    debug!(
        "Calling function '{}' directly with Val argument (skipping source code generation)",
        function_name
    );

    // Execute using cached bytecode if available.
    // Engine execution is CPU-intensive and must run on a blocking thread
    // to avoid starving the Tokio runtime. The runtime is configured with
    // a 64 MB thread stack (see hot_cli main) because the Hot VM is deeply
    // recursive and overflows the default ~8 MB stack on complex workloads.
    let timing_before_spawn = timing_start.elapsed();
    debug!(
        "TIMING [{}]: pre_spawn_blocking: {:?} (total setup)",
        run_id.as_simple(),
        timing_before_spawn
    );

    let file_storage = execution_services.file_storage.clone();
    let store = execution_services
        .store_for(worker_conf, org_id, project.env_id)
        .await;
    let embedding_provider = execution_services.embedding_provider.clone();

    // From this point onward all potentially blocking user-code compilation
    // and execution runs in spawn_blocking behind its owned permit. Disarm the
    // setup watchdog immediately before starting the independent run budget.
    let _ = setup_complete.send(());

    // Acquire a CPU RunSlot right before entering the VM (never held during
    // async setup or post-run flushes). I/O-waiting VMs park and release this
    // slot via `native_io::park_current()` so other runs use the CPU while
    // network/task awaits are pending. The wait is part of neither the setup,
    // which has not stalled, nor the run's budget, which starts below.
    //
    // A Tokio spawn_blocking task cannot be forcefully cancelled. Keep the
    // permit inside the blocking closure so a timed-out, detached VM continues
    // to count against the process-wide ceiling until it actually exits. When
    // those hold every permit for BLOCKING_SLOT_ACQUIRE_TIMEOUT, the error
    // leaves the event un-ACKed for redelivery (no run side effects yet).
    let capacity_wait_started = std::time::Instant::now();
    let (run_slot, blocking_execution_permit) = acquire_run_capacity(
        execution_services.run_slots.as_ref(),
        claim.as_ref(),
        &shutdown_coordinator,
        hand_back.as_ref(),
        &blocking_execution_slots,
        run_id,
        BLOCKING_SLOT_ACQUIRE_TIMEOUT,
    )
    .await?;
    let run_slot_handle = run_slot.as_ref().map(|slot| slot.handle());
    let capacity_wait = capacity_wait_started.elapsed();
    if capacity_wait >= std::time::Duration::from_secs(1) {
        info!(
            run_id = %run_id,
            wait_ms = capacity_wait.as_millis() as u64,
            "Event handler waited for an execution slot"
        );
    }

    // Without an emitter no run:start can be seen, and none records a run:
    // the run counts as started once its code goes to the VM.
    if emitter.is_none() {
        run_has_started.store(true, std::sync::atomic::Ordering::Release);
    }

    // The run budget starts now. Time spent queued behind detached blocking
    // work is backpressure, not part of the newly admitted handler's budget.
    // The blocking thread stamps the propagated parent deadline once it has
    // resolved the function's own budget (see `arm_run_budget`).
    let run_started = tokio::time::Instant::now();
    let run_started_at = chrono::Utc::now();
    let (budget_tx, budget_rx) = tokio::sync::oneshot::channel();
    let mut execution_context_for_events = _execution_context.clone();
    if let Some(timing) = execution_context_for_events.queue_timing.as_mut() {
        timing.stages.blocking_slot_wait_us =
            Some(capacity_wait.as_micros().min(u128::from(u64::MAX)) as u64);
        timing.stages.vm_scheduled_at = Some(run_started_at);
    }

    let external_cancel = if worker_conf.get_bool_or_default("worker.cancel-on-timeout", true) {
        let token = Arc::new(std::sync::atomic::AtomicBool::new(false));
        shutdown_coordinator.register_cancel_token(run_id, Arc::clone(&token));
        Some(token)
    } else {
        None
    };

    let (execution_complete, _execution_watch) =
        hot::execution_watchdog::events().execution(Some(org_id), run_id);
    let handle = {
        // Clone/move all data needed for the blocking task
        let function_name = function_name.clone();
        let event_object = event_object.clone();
        let worker_conf = worker_conf.clone();
        let emitter_for_events = emitter_for_events.clone();
        let mut execution_context_for_events = execution_context_for_events.clone();
        let timeout_function = timeout_function.clone();
        let event_publisher = event_publisher.clone();
        let db = db.clone();
        let stream_publisher = stream_publisher.clone();
        let project_name = project.name.clone();
        let src_paths = src_paths.clone();
        let cache_key = cache_key.clone();
        let file_hashes = file_hashes.clone();
        let effective_cache_dir = effective_cache_dir.clone();
        let task_queue = task_queue.clone();
        let file_storage = file_storage.clone();
        let run_id_for_timing = run_id;
        let external_cancel = external_cancel.clone();
        let stopped = Arc::clone(&stopped);
        let blocking_execution_permit = blocking_execution_permit;
        let bundle_resource_registry = bundle_meta
            .as_ref()
            .map(|meta| Arc::clone(&meta.resource_registry));

        let panic_label = format!("worker:{}", function_name);
        let spawn_scheduled = std::time::Instant::now();
        let pre_admitted_env_id = *_env_id;
        tokio::task::spawn_blocking(move || {
            let _execution_complete = execution_complete;
            let _pre_admitted = pre_admitted.then(|| {
                hot::lang::runtime::vm::enter_pre_admitted_execution(
                    org_id,
                    pre_admitted_env_id,
                    run_id_for_timing,
                )
            });
            let _run_slot_scope = hot::run_slots::enter_run_slot(run_slot_handle);
            let _blocking_pool_scope = hot::lang::hot::native_io::BlockingPoolScope::enter(
                Arc::clone(blocking_execution_permit.semaphore()),
            );
            let _blocking_execution_permit = blocking_execution_permit;
            // A timed-out VM keeps running detached and can still read resources.
            let _bundle_lease = bundle_lease;
            let _resource_scope = if let Some(registry) = bundle_resource_registry {
                Some(hot::lang::hot::resource::ThreadRegistryGuard::install(
                    registry,
                ))
            } else {
                install_event_resource_scope(is_bundle_build, bundle_extract_path.as_deref())
            };
            let spawn_entered = std::time::Instant::now();
            debug!(
                "TIMING [{}]: spawn_blocking entered",
                run_id_for_timing.as_simple()
            );
            debug!(
                "TIMING [{}]: spawn_blocking_queue_wait: {:?}",
                run_id_for_timing.as_simple(),
                spawn_entered.duration_since(spawn_scheduled)
            );

            // Wrap all user-code execution in run_user_code so any panic from
            // user-supplied Hot code (or from a third-party crate it triggers)
            // is converted to a structured UserCodePanic and surfaced as a
            // request error, rather than crashing the worker process.
            // spawn_blocking still provides defense-in-depth catching outside
            // this boundary in case run_user_code itself misses something.
            hot::lang::user_code::run_user_code(&panic_label, || {
                if let Some(cached) = cached_bytecode {
                    // ===== CACHE HIT: Call function directly with cached bytecode =====
                    debug!(
                        "TIMING [{}]: cache HIT - calling function (spawn wait: {:?})",
                        run_id_for_timing.as_simple(),
                        spawn_entered.elapsed()
                    );
                    debug!(
                        "✓ Calling function with cached bytecode for project '{}' (no parsing!)",
                        project_name
                    );
                    arm_run_budget(
                        &cached.ast_program,
                        &timeout_function,
                        &worker_conf,
                        run_started_at,
                        &mut execution_context_for_events,
                        &stopped,
                        budget_tx,
                    );
                    let call_started = std::time::Instant::now();
                    let result = hot::lang::engine::Engine::call_function_with_cached_bytecode(
                        &function_name,
                        std::slice::from_ref(&event_object),
                        cached,
                        Some(&worker_conf),
                        emitter_for_events.clone(),
                        Some(execution_context_for_events.clone()),
                        event_publisher.clone(),
                        context_storage,
                        Some(Arc::new(db.clone())),
                        stream_publisher.clone(),
                        Some(task_queue.clone()),
                        file_storage.clone(),
                        store.clone(),
                        embedding_provider.clone(),
                        external_cancel.clone(),
                    );
                    debug!(
                        "TIMING [{}]: call_function_with_cached_bytecode: {:?}",
                        run_id_for_timing.as_simple(),
                        call_started.elapsed()
                    );
                    debug!(
                        "TIMING [{}]: function execution complete (total spawn_blocking: {:?})",
                        run_id_for_timing.as_simple(),
                        spawn_entered.elapsed()
                    );
                    result
                } else {
                    // ===== CACHE MISS: Compile project, cache, then call function directly =====
                    // Use locking to prevent duplicate compilation across threads and processes
                    let cache_for_locking = hot::lang::cache::bytecode_cache::BytecodeCache::new(
                        effective_cache_dir.clone(),
                    );

                    // In-process lock (prevents thread races)
                    let compilation_lock = cache_for_locking.get_compilation_lock(&cache_key);
                    let lock_wait_started = std::time::Instant::now();
                    let _compilation_guard = compilation_lock.lock();
                    debug!(
                        "TIMING [{}]: bytecode_lock_wait: {:?}",
                        run_id_for_timing.as_simple(),
                        lock_wait_started.elapsed()
                    );

                    // Re-check cache after acquiring in-process lock (another thread may have just finished)
                    let reload_started = std::time::Instant::now();
                    let cached_after_lock = if !cache_key.is_empty() {
                        cache_for_locking.try_load(&cache_key).ok().flatten()
                    } else {
                        None
                    };
                    debug!(
                        "TIMING [{}]: bytecode_reload_after_lock: {:?}",
                        run_id_for_timing.as_simple(),
                        reload_started.elapsed()
                    );
                    let cached_result = if let Some(cached) = cached_after_lock {
                        debug!(
                            "✓ Bytecode cache populated by another thread for '{}' while waiting",
                            project_name
                        );
                        Ok(cached)
                    } else {
                        // Cross-process file lock (prevents process races)
                        let file_lock_wait_started = std::time::Instant::now();
                        let _file_lock_guard = if cache_key.is_empty() {
                            None
                        } else {
                            cache_for_locking
                                .acquire_file_lock(&cache_key)
                                .ok()
                                .and_then(|lock| {
                                    acquire_file_write_lock_blocking(lock, FILE_LOCK_WAIT_TIMEOUT)
                                })
                        };
                        debug!(
                            "TIMING [{}]: bytecode_file_lock_wait: {:?}",
                            run_id_for_timing.as_simple(),
                            file_lock_wait_started.elapsed()
                        );

                        // Re-check cache after acquiring file lock (another process may have just finished)
                        let reload_started = std::time::Instant::now();
                        let cached_after_file_lock = if !cache_key.is_empty() {
                            cache_for_locking.try_load(&cache_key).ok().flatten()
                        } else {
                            None
                        };
                        debug!(
                            "TIMING [{}]: bytecode_reload_after_file_lock: {:?}",
                            run_id_for_timing.as_simple(),
                            reload_started.elapsed()
                        );
                        if let Some(cached) = cached_after_file_lock {
                            debug!(
                                "✓ Bytecode cache populated by another process for '{}' while waiting",
                                project_name
                            );
                            Ok(cached)
                        } else {
                            debug!("Compiling project from source for '{}'", project_name);

                            // Compile the project sources ONLY (no function call code to parse!)
                            // Don't pass emitter/execution_context here - we're just compiling, not recording a run
                            // The run will be recorded when we call the function via call_function_with_cached_bytecode
                            //
                            // IMPORTANT: For bundle builds, pass None for project_name to skip global dependency
                            // resolution in the engine. Bundle builds have dependencies pre-bundled in hot/pkg/
                            // which is already included in src_paths. Passing project_name would cause the engine
                            // to also load dependencies from the global cache, causing double-loading or version
                            // mismatches.
                            let compile_project_name: Option<&str> = if is_bundle_build {
                                None
                            } else {
                                Some(&project_name)
                            };
                            let compile_started = std::time::Instant::now();
                            let compile_result =
                                hot::lang::engine::Engine::compile_project_for_cache(
                                    &src_paths,
                                    Some(&worker_conf),
                                    compile_project_name,
                                    None, // No emitter during compilation
                                    None, // No execution_context during compilation
                                    event_publisher.clone(),
                                    context_storage.clone(),
                                    Some(Arc::new(db.clone())),
                                    stream_publisher.clone(),
                                );
                            debug!(
                                "TIMING [{}]: compile_project_for_cache: {:?}",
                                run_id_for_timing.as_simple(),
                                compile_started.elapsed()
                            );

                            match compile_result {
                                Ok((_init_result, artifacts)) => {
                                    // Build the runtime-ready CachedBytecode once (including
                                    // tool/skill specs, call-graph ctx requirements, and core
                                    // variables), persist it if cacheable, and reuse the same
                                    // Arc directly for handler execution below.
                                    if !cache_key.is_empty() && !file_hashes.is_empty() {
                                        let metadata =
                                            hot::lang::cache::bytecode_cache::create_cache_metadata(
                                                &project_name,
                                                file_hashes.clone(),
                                                cache_key.clone(),
                                            );
                                        let artifacts_convert_started = std::time::Instant::now();
                                        let cached = hot::lang::engine::Engine::artifacts_to_cached_bytecode_with_metadata(
                                            metadata,
                                            artifacts,
                                        );
                                        debug!(
                                            "TIMING [{}]: artifacts_to_cached_bytecode: {:?}",
                                            run_id_for_timing.as_simple(),
                                            artifacts_convert_started.elapsed()
                                        );

                                        let cache_for_save =
                                            hot::lang::cache::bytecode_cache::BytecodeCache::new(
                                                effective_cache_dir.clone(),
                                            );
                                        let cache_save_started = std::time::Instant::now();
                                        let fn_count = cached.function_mapping.len();
                                        match cache_for_save
                                            .save_cached(&cache_key, Arc::clone(&cached))
                                        {
                                            Ok(_) => {
                                                debug!(
                                                    "✓ Saved bytecode cache for project '{}' (key: {}) with {} functions",
                                                    project_name,
                                                    &cache_key[..12.min(cache_key.len())],
                                                    fn_count,
                                                );
                                            }
                                            Err(e) => {
                                                tracing::warn!(
                                                    "Failed to save bytecode cache: {}",
                                                    e
                                                );
                                            }
                                        }
                                        debug!(
                                            "TIMING [{}]: bytecode_cache_save: {:?}",
                                            run_id_for_timing.as_simple(),
                                            cache_save_started.elapsed()
                                        );
                                        Ok(cached)
                                    } else {
                                        let artifacts_convert_started = std::time::Instant::now();
                                        let cached =
                                            hot::lang::engine::Engine::artifacts_to_cached_bytecode(
                                                artifacts,
                                            );
                                        debug!(
                                            "TIMING [{}]: artifacts_to_cached_bytecode: {:?}",
                                            run_id_for_timing.as_simple(),
                                            artifacts_convert_started.elapsed()
                                        );
                                        Ok(cached)
                                    }
                                }
                                Err(e) => Err(e),
                            }
                        }
                    };

                    drop(_compilation_guard);

                    match cached_result {
                        Ok(cached) => {
                            arm_run_budget(
                                &cached.ast_program,
                                &timeout_function,
                                &worker_conf,
                                run_started_at,
                                &mut execution_context_for_events,
                                &stopped,
                                budget_tx,
                            );
                            let call_started = std::time::Instant::now();
                            let result =
                                hot::lang::engine::Engine::call_function_with_cached_bytecode(
                                    &function_name,
                                    std::slice::from_ref(&event_object),
                                    cached,
                                    Some(&worker_conf),
                                    emitter_for_events.clone(),
                                    Some(execution_context_for_events.clone()),
                                    event_publisher.clone(),
                                    context_storage,
                                    Some(Arc::new(db.clone())),
                                    stream_publisher.clone(),
                                    Some(task_queue.clone()),
                                    file_storage.clone(),
                                    store.clone(),
                                    embedding_provider.clone(),
                                    external_cancel.clone(),
                                );
                            debug!(
                                "TIMING [{}]: call_function_with_cached_bytecode: {:?}",
                                run_id_for_timing.as_simple(),
                                call_started.elapsed()
                            );
                            debug!(
                                "TIMING [{}]: function execution complete (total spawn_blocking: {:?})",
                                run_id_for_timing.as_simple(),
                                spawn_entered.elapsed()
                            );
                            result
                        }
                        Err(e) => Err(e),
                    }
                }.and_then(hot::val::CheckedOutput::new)
            }) // end run_user_code
        }) // end spawn_blocking
    };

    // Hard run-timeout backstop.
    //
    // The run's budget is its function's `timeout` meta, else `run-timeout`,
    // capped at `max-run-timeout`; the claim fence can also stop it early (see
    // `run_must_stop`). The cooperative cancel token (when
    // `worker.cancel-on-timeout` is enabled) fires at the stop and asks the
    // VM to unwind. This select! guarantees
    // the executor slot is freed even when the VM cannot observe cancellation
    // (tight native loop, blocking syscall, or `cancel-on-timeout` disabled). On
    // the backstop we record the run as failed and detach the blocking thread:
    // it keeps running until it returns naturally, but no longer holds up the
    // worker. We still set the cancel token so a cooperative VM can exit.
    //
    // Caveat: the timeout failure flows through the retry policy, so a
    // retry-configured handler may start a fresh run while a detached,
    // non-cooperative orphan is still executing. Cooperative VMs unwind promptly
    // and avoid overlap; for non-cooperative ones the two can briefly run
    // concurrently, which is why event handlers must be idempotent.
    let must_stop = run_must_stop(
        run_started,
        default_budget,
        budget_rx,
        claim,
        shutdown_coordinator.cancel_requested(run_id, event_message.body.event.event_id),
        Arc::clone(&stopped),
        external_cancel.clone(),
    );
    let vm_wait_started = std::time::Instant::now();
    let mask_worker_failure = |text: &str| mask_end_text(&_execution_context, text);
    let publish_worker_end_events = |masked_error: String, cancelled: bool| {
        if let Some(ref publisher) = stream_publisher {
            let run_type = if event_message.body.event.event_type == "hot:call" {
                "call"
            } else if event_message.body.event.event_type == "hot:schedule" {
                "schedule"
            } else {
                "event"
            }
            .to_string();
            let env_id = event_message.body.event.env_id;
            let event_id = Some(event_message.body.event.event_id);
            let project_id = Some(build.project_id);
            let fn_name = Some(function_name.clone());
            let text = Some(masked_error);
            let (stream_event, env_event) = if cancelled {
                (
                    StreamEvent::RunCancel {
                        run_id,
                        env_id,
                        stream_id,
                        event_id,
                        reason: text.clone(),
                    },
                    EnvEvent::RunCancel {
                        run_id,
                        env_id,
                        stream_id,
                        event_id,
                        project_id,
                        fn_name,
                        run_type,
                        duration_ms: None,
                        reason: text,
                    },
                )
            } else {
                (
                    StreamEvent::RunFail {
                        run_id,
                        env_id,
                        stream_id,
                        event_id,
                        error: text.clone(),
                    },
                    EnvEvent::RunFail {
                        run_id,
                        env_id,
                        stream_id,
                        event_id,
                        project_id,
                        fn_name,
                        run_type,
                        duration_ms: None,
                        error: text,
                    },
                )
            };
            tokio::spawn(publish_run_end(
                Arc::clone(publisher),
                run_start_publisher.clone(),
                (!cancelled).then(|| (db.clone(), _execution_context.clone())),
                stream_event,
                env_event,
            ));
        }
    };
    let mut panicked_or_aborted = false;
    let result = tokio::select! {
        joined = handle => {
            let joined_result = match joined {
                Ok(Ok(val)) => val,
                Ok(Err(panic)) => {
                    panicked_or_aborted = true;
                    let masked_msg = mask_worker_failure(&panic.message);
                    let masked_summary = mask_worker_failure(&panic.summary());
                    tracing::error!(
                        target: "hot::panic",
                        location = panic.location.as_deref().unwrap_or("<unknown>"),
                        thread = %panic.thread,
                        "user code panicked in worker event handler: {}",
                        masked_msg,
                    );
                    Err(format!("Event handler panicked: {}", masked_summary))
                }
                Err(e) => {
                    panicked_or_aborted = true;
                    Err(format!("Blocking task failed: {}", e))
                }
            };
            debug!(
                "TIMING [{}]: vm_spawn_blocking_wait: {:?}",
                run_id.as_simple(),
                vm_wait_started.elapsed()
            );
            joined_result
        }
        stop = must_stop => {
            // Fence off late lifecycle events from the detached VM thread, and
            // note whether `run:start` had already been emitted before we took
            // over finalization.
            let had_started = run_has_started.swap(true, std::sync::atomic::Ordering::AcqRel);
            hard_stopped.store(true, std::sync::atomic::Ordering::Release);
            if let Some(token) = &external_cancel {
                token.store(true, std::sync::atomic::Ordering::Release);
            }
            let cancelled = stop == RunStop::Cancelled;
            let stop_error = stopped.message(stop);
            let note = format!(
                "Event handler '{}' stopped for event '{}' (run {}); freeing executor slot: {}",
                function_name, event_message.body.event.event_type, run_id, stop_error
            );
            if cancelled {
                info!("{note}");
            } else {
                error!("{note}");
            }
            // Route the timeout through the emitter so it is treated like any other
            // run failure: the database writer applies the handler/schedule retry
            // policy (a timed-out run may be retried) and publishes the standard
            // `run:failed` alert. This is intentional — a timeout is a failure.
            // If `run:start` never ran (e.g. timed out during compilation), insert
            // the failed run row directly via `record_unstarted_run` instead of
            // emitting `run:fail` against a nonexistent row.
            if !stop.records_end() {
                // Another worker took the event over and records how the run ends.
            } else if stopped.settle().is_none() {
                // The program's own end is recorded; only its thread hangs.
            } else if cancelled && !had_started {
                let run = event_handler_run_row(event_message, build, event_handler, run_id);
                if let Err(error) =
                    hot::db::Run::record_cancelled_before_start(db, &run, &stop_error).await
                {
                    warn!(%run_id, "Could not record a cancelled run: {error}");
                }
                publish_worker_end_events(mask_worker_failure(&stop_error), true);
            } else if !had_started {
                record_unstarted_run(
                    db,
                    event_message,
                    build,
                    event_handler,
                    run_id,
                    &stop_error,
                    false,
                )
                .await;
                publish_worker_end_events(mask_worker_failure(&stop_error), cancelled);
            } else if let Some(ref em) = emitter {
                stopped.record_unless_program_did(|| {
                    em.emit(stopped.end_event(stop, &execution_context_for_events));
                });
                flush_stopped_run(em.as_ref(), run_id).await;
                publish_worker_end_events(mask_worker_failure(&stop_error), cancelled);
            } else {
                match bounded_run_result_write(
                    RUN_RESULT_FLUSH_TIMEOUT,
                    hot::db::Run::fail_run(db, &run_id, &stop_error),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        error!("Failed to mark run {} as timed out: {}", run_id, e);
                    }
                    Err(_) => {
                        error!(
                            run_id = %run_id,
                            timeout_secs = RUN_RESULT_FLUSH_TIMEOUT.as_secs(),
                            "Marking timed-out run failed to finish before executor release"
                        );
                    }
                }
                publish_worker_end_events(mask_worker_failure(&stop_error), cancelled);
            }
            // The RunRegistration guard unregisters the run as this return
            // unwinds — the run stops counting as active now, even though the
            // detached VM thread may keep executing.
            return if cancelled { Ok(()) } else { Err(stop_error) };
        }
    };
    // Release the CPU RunSlot immediately once the VM handle has settled (or
    // timed out) so post-run DB flushes and stream publishes never occupy CPU
    // execution capacity.
    drop(run_slot);

    // The program's end reached us, but the run was stopped: that is how it
    // was recorded, so callers and stream listeners hear the same.
    if !panicked_or_aborted
        && run_has_started.load(std::sync::atomic::Ordering::Acquire)
        && let Some(stop) = stopped.settle()
    {
        let cancelled = stop == RunStop::Cancelled;
        let stop_error = stopped.message(stop);
        let note = format!(
            "Event handler '{}' stopped for event '{}' (run {}): {}",
            function_name, event_message.body.event.event_type, run_id, stop_error
        );
        if cancelled {
            info!("{note}");
        } else {
            error!("{note}");
        }
        if stop.records_end() {
            if let Some(ref em) = emitter {
                flush_stopped_run(em.as_ref(), run_id).await;
            }
            publish_worker_end_events(mask_worker_failure(&stop_error), cancelled);
        }
        return if cancelled { Ok(()) } else { Err(stop_error) };
    }

    // Handle result (rest of function continues as before)
    let mut result = match result {
        Ok(val) => val,
        Err(e) => {
            let masked_error = mask_worker_failure(&e);
            error!(
                "Event handler '{}' failed for event '{}': {}",
                function_name, event_message.body.event.event_type, masked_error
            );
            // A panic/abort inside the blocking task unwinds before the VM can
            // emit `run:fail` or notify stream listeners. When `run:start` had
            // already been emitted (and another worker has not taken over the
            // claim), settle the run row and wake stream subscribers here so
            // neither stays stuck until the 25h zombie reaper / caller timeout.
            if panicked_or_aborted
                && run_has_started.load(std::sync::atomic::Ordering::Acquire)
                && !stopped.reason().is_some_and(|s| !s.records_end())
            {
                hard_stopped.store(true, std::sync::atomic::Ordering::Release);
                if let Some(ref em) = emitter {
                    let failure = val!({
                        "$type": "::hot::run/Failure",
                        "$val": {
                            "msg": masked_error.clone(),
                            "err": Val::Null,
                        },
                    });
                    em.emit(hot::lang::emitter::EngineEvent::run_fail(
                        &execution_context_for_events,
                        failure,
                    ));
                    match bounded_run_result_write(RUN_RESULT_FLUSH_TIMEOUT, em.flush_run(run_id))
                        .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(flush_err)) => {
                            error!(
                                "Failed to flush panic failure for run {}: {}",
                                run_id, flush_err
                            );
                        }
                        Err(_) => {
                            error!(
                                run_id = %run_id,
                                timeout_secs = RUN_RESULT_FLUSH_TIMEOUT.as_secs(),
                                "Flushing panic failure timed out"
                            );
                        }
                    }
                } else {
                    match bounded_run_result_write(
                        RUN_RESULT_FLUSH_TIMEOUT,
                        hot::db::Run::fail_run(db, &run_id, &masked_error),
                    )
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(fail_err)) => {
                            error!(
                                "Failed to mark panicked run {} failed: {}",
                                run_id, fail_err
                            );
                        }
                        Err(_) => {
                            error!(
                                run_id = %run_id,
                                timeout_secs = RUN_RESULT_FLUSH_TIMEOUT.as_secs(),
                                "Marking panicked run failed timed out"
                            );
                        }
                    }
                }
                publish_worker_end_events(masked_error.clone(), false);
            }
            return Err(masked_error);
        }
    };

    // Check if the result is an error Result type (from fail() or other failures)
    // or a Cancellation type (from cancel())
    // Result.Err format: { $type: "::hot::type/Result.Err", $val: error }
    // Cancellation format: { $type: "::hot::run/Cancellation" | "::hot::task/Cancellation", $val: {...} }
    let is_error_result = result.is_err();
    let is_cancelled_result = result.is_cancelled();

    // Note: An error Result from Hot code (e.g., Result.Err("...")) is NOT
    // a worker-level failure. The event handler executed successfully and emitted
    // run:start + run:fail. We should return Ok() to indicate successful execution.
    // Similarly, a Cancellation is not an error - it's a deliberate early termination.
    if is_error_result {
        debug!(
            "Event handler {} completed with error Result (failure)",
            event_handler.event_handler_id
        );
    } else if is_cancelled_result {
        debug!(
            "Event handler {} completed with Cancellation",
            event_handler.event_handler_id
        );
    } else {
        debug!(
            "Event handler {} completed successfully",
            event_handler.event_handler_id
        );
    }

    let mut result_durable = false;
    // Flush emitter to ensure run is written to database BEFORE publishing stream event
    // This guarantees the SSE handler can query the run from the database
    if let Some(ref em) = emitter {
        let flush_started = std::time::Instant::now();
        match bounded_run_result_write(RUN_RESULT_FLUSH_TIMEOUT, em.flush_run(run_id)).await {
            Ok(Ok(())) => {
                result_durable = true;
            }
            Ok(Err(e)) => {
                tracing::warn!("Failed to flush emitter before stream publish: {}", e);
            }
            Err(_) => {
                tracing::warn!(
                    run_id = %run_id,
                    timeout_secs = RUN_RESULT_FLUSH_TIMEOUT.as_secs(),
                    "Emitter flush timed out before stream publish"
                );
            }
        }
        debug!(
            "TIMING [{}]: flush_run: {:?}",
            run_id.as_simple(),
            flush_started.elapsed()
        );
    }

    // Publish stream event for real-time SSE updates (fire-and-forget)
    if let Some(ref publisher) = stream_publisher {
        let stream_id = event_message.body.execution_context.stream_id;
        let event_id = event_message.body.execution_context.event_id;
        // env_id is required for events being processed - use event's env_id which is always present
        let env_id = event_message.body.event.env_id;

        // Convert result to JSON for the stream event
        // None is a completion notice whose result is read from the durable
        // run row. Keep inline delivery if persistence failed or is disabled.
        let result_json = if result.stream_inline || !result_durable {
            Some(std::mem::take(&mut result.json))
        } else {
            None
        };
        // A failure is recorded, and logged by what waits on it. A run's result
        // is left whole: this event delivers it to the webhook or MCP caller
        // waiting for it, and it may be what they asked for.
        let mask_failure = |text: String| mask_end_text(&_execution_context, &text);

        // Get run type as string for env event
        let run_type = if event_message.body.event.event_type == "hot:call" {
            "call"
        } else if event_message.body.event.event_type == "hot:schedule" {
            "schedule"
        } else {
            "event"
        }
        .to_string();

        // Get project_id from build (project was already looked up earlier)
        let project_id = Some(build.project_id);

        let stream_event = if is_error_result {
            StreamEvent::RunFail {
                run_id,
                env_id,
                stream_id,
                event_id,
                error: result_json
                    .map(|v| mask_failure(v.to_string()))
                    .or_else(|| result.failure_text.clone().map(mask_failure)),
            }
        } else if is_cancelled_result {
            // Extract cancellation reason from the Cancellation type if available
            let reason = result.cancellation_reason.clone().map(mask_failure);
            StreamEvent::RunCancel {
                run_id,
                env_id,
                stream_id,
                event_id,
                reason,
            }
        } else {
            StreamEvent::RunStop {
                run_id,
                env_id,
                stream_id,
                event_id,
                result: result_json,
            }
        };

        // Create env event for dashboard real-time updates
        let env_event = if is_error_result {
            EnvEvent::RunFail {
                run_id,
                env_id,
                stream_id,
                event_id,
                project_id,
                fn_name: Some(function_name.clone()),
                run_type: run_type.clone(),
                duration_ms: None, // Duration is tracked by the run record
                error: result.failure_text.clone().map(mask_failure),
            }
        } else if is_cancelled_result {
            let reason = result.cancellation_reason.clone().map(mask_failure);
            EnvEvent::RunCancel {
                run_id,
                env_id,
                stream_id,
                event_id,
                project_id,
                fn_name: Some(function_name.clone()),
                run_type: run_type.clone(),
                duration_ms: None,
                reason,
            }
        } else {
            EnvEvent::RunStop {
                run_id,
                env_id,
                stream_id,
                event_id,
                project_id,
                fn_name: Some(function_name.clone()),
                run_type,
                duration_ms: None,
            }
        };

        // Don't block execution on it.
        tokio::spawn(publish_run_end(
            Arc::clone(publisher),
            run_start_publisher.clone(),
            is_error_result.then(|| (db.clone(), _execution_context.clone())),
            stream_event,
            env_event,
        ));
    }

    // The RunRegistration guard unregisters the run as this function returns.
    Ok(())
}

/// Text about how a run ended, as its followers may see it: masked, and at most
/// 4 KB of it.
fn mask_end_text(context: &ExecutionContext, text: &str) -> String {
    let mask =
        hot::lang::masking::RecordMask::new(&context.secret_values, &context.secret_value_hashes);
    let masked = mask.mask_text(text);
    let mut end = masked.len().min(4096);
    while !masked.is_char_boundary(end) {
        end -= 1;
    }
    masked[..end].to_string()
}

/// How long publishing a failure waits to learn whether it was recorded as one.
const RECORDED_END_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Publish how a run ended to its stream and its environment, once its
/// `run:start` is out, so neither hears of them in the wrong order.
///
/// A run that would be tried again can fail just before its worker sees the
/// request to cancel it. It is recorded as cancelled, and published as that:
/// `failed` is what it takes to look, given for a run that failed.
async fn publish_run_end(
    publisher: Arc<StreamPubSub>,
    start: Option<Arc<RunStartPublisher>>,
    failed: Option<(DatabasePool, ExecutionContext)>,
    mut stream_event: StreamEvent,
    mut env_event: EnvEvent,
) {
    if let Some(start) = start {
        start.wait_published().await;
    }
    // A call is never tried again, and its caller waits for this.
    if let Some((db, context)) = failed
        && let EnvEvent::RunFail {
            run_id, run_type, ..
        } = &env_event
        && run_type != "call"
    {
        let recorded = hot::db::Run::cancellation_reason(&db, run_id);
        match tokio::time::timeout(RECORDED_END_TIMEOUT, recorded).await {
            Ok(Ok(Some(reason))) => {
                let reason = Some(mask_end_text(&context, &reason));
                (stream_event, env_event) = as_cancelled(stream_event, env_event, reason);
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => {
                warn!(%run_id, "Could not check how a failed run was recorded: {error}");
            }
            Err(_) => warn!(%run_id, "Checking how a failed run was recorded timed out"),
        }
    }
    let (stream_res, env_res) = tokio::join!(
        publisher.publish(stream_event),
        publisher.publish_env(env_event),
    );
    if let Err(e) = stream_res {
        warn!("Failed to publish a run's end to its stream: {e}");
    }
    if let Err(e) = env_res {
        warn!("Failed to publish a run's end to its environment: {e}");
    }
}

/// The events of a run's failure as those of its cancellation.
fn as_cancelled(
    stream_event: StreamEvent,
    env_event: EnvEvent,
    reason: Option<String>,
) -> (StreamEvent, EnvEvent) {
    let stream_event = match stream_event {
        StreamEvent::RunFail {
            run_id,
            env_id,
            stream_id,
            event_id,
            ..
        } => StreamEvent::RunCancel {
            run_id,
            env_id,
            stream_id,
            event_id,
            reason: reason.clone(),
        },
        other => other,
    };
    let env_event = match env_event {
        EnvEvent::RunFail {
            run_id,
            env_id,
            stream_id,
            event_id,
            project_id,
            fn_name,
            run_type,
            duration_ms,
            ..
        } => EnvEvent::RunCancel {
            run_id,
            env_id,
            stream_id,
            event_id,
            project_id,
            fn_name,
            run_type,
            duration_ms,
            reason,
        },
        other => other,
    };
    (stream_event, env_event)
}

pub const DEFAULT_SHUTDOWN_TIMEOUT_SECONDS: u64 = 60;

pub fn get_resolved_conf(conf: Val) -> Val {
    // Start with defaults
    let default_conf = val!({
        "threads": DEFAULT_WORKER_THREADS as i64,
        "run-timeout": DEFAULT_RUN_TIMEOUT_SECONDS as i64,
        "max-run-timeout": DEFAULT_MAX_RUN_TIMEOUT_SECONDS as i64,
        "shutdown-timeout": DEFAULT_SHUTDOWN_TIMEOUT_SECONDS as i64,
        "vm-concurrency": "auto",
        "vm-memory-mb": 256i64,
        "reserved-memory-mb": 512i64,
        "cancel-on-timeout": true,
        "event-ordering": "current",
        "handler-concurrency": "serial",
        "shared-process": false,
        "local-write-concurrency": 1i64,
        "read-batch-size": 8i64,
        "tenant-service-cache-max-entries": 1_024i64,
        "startup-runtime-build-limit": 1_000i64,
        "startup-runtime-repair": true,
        "max-blocking-executions": -1i64
    });

    // Merge with provided conf (the provided conf will override defaults)
    default_conf.merge(&conf)
}

/// Get the run timeout from worker config (in seconds)
pub fn get_run_timeout(worker_conf: &Val) -> std::time::Duration {
    let timeout_secs =
        worker_conf.get_int_or_default("worker.run-timeout", DEFAULT_RUN_TIMEOUT_SECONDS as i64);
    let timeout = if timeout_secs > 0 {
        timeout_secs as u64
    } else {
        DEFAULT_RUN_TIMEOUT_SECONDS
    };
    std::time::Duration::from_secs(timeout)
}

/// Get the cap on a function's own `timeout` meta from worker config (in
/// seconds). It never rises above `MAX_RUN_TIMEOUT_CEILING_SECONDS`, and
/// below that never falls below `worker.run-timeout`, so a function may
/// always ask for the default.
pub fn get_max_run_timeout(worker_conf: &Val) -> std::time::Duration {
    let cap_secs = worker_conf.get_int_or_default(
        "worker.max-run-timeout",
        DEFAULT_MAX_RUN_TIMEOUT_SECONDS as i64,
    );
    let cap = if cap_secs > 0 {
        (cap_secs as u64).min(MAX_RUN_TIMEOUT_CEILING_SECONDS)
    } else {
        DEFAULT_MAX_RUN_TIMEOUT_SECONDS
    };
    std::time::Duration::from_secs(cap)
        .max(get_run_timeout(worker_conf))
        .min(std::time::Duration::from_secs(
            MAX_RUN_TIMEOUT_CEILING_SECONDS,
        ))
}

/// How long one run may take: the `timeout` meta of the function it runs,
/// else `worker.run-timeout`, capped at `worker.max-run-timeout`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RunBudget {
    timeout: std::time::Duration,
    /// The meta's seconds, when the cap lowered them.
    capped_from: Option<u64>,
}

impl RunBudget {
    fn new(
        meta_timeout: Option<u64>,
        default: std::time::Duration,
        cap: std::time::Duration,
    ) -> Self {
        match meta_timeout {
            Some(secs) if std::time::Duration::from_secs(secs) > cap => Self {
                timeout: cap,
                capped_from: Some(secs),
            },
            Some(secs) => Self {
                timeout: std::time::Duration::from_secs(secs),
                capped_from: None,
            },
            None => Self {
                timeout: default,
                capped_from: None,
            },
        }
    }

    /// Resolve the budget of a run of `function` (`::ns/var`) from that
    /// function's meta in the program the run executes. A value `hot check`
    /// rejects leaves the default in place.
    fn for_function(program: &hot::lang::ast::Program, function: &str, worker_conf: &Val) -> Self {
        let meta_timeout = function
            .rsplit_once('/')
            .and_then(|(ns, var)| {
                hot::lang::compiler::artifact_extraction::effective_function_meta(program, ns, var)
            })
            .and_then(|meta| hot::lang::compiler::artifact_extraction::run_timeout_from_meta(&meta))
            .and_then(|timeout| match timeout {
                Ok(secs) => Some(secs),
                Err(message) => {
                    warn!(function, "Ignoring invalid timeout meta: {}", message);
                    None
                }
            });
        let budget = Self::new(
            meta_timeout,
            get_run_timeout(worker_conf),
            get_max_run_timeout(worker_conf),
        );
        if let Some(requested) = budget.capped_from {
            warn!(
                function,
                requested_secs = requested,
                timeout_secs = budget.timeout.as_secs(),
                "Function timeout meta exceeds worker.max-run-timeout; capping the run"
            );
        }
        budget
    }

    /// The failure a run records when it outlives this budget.
    fn timeout_error(&self) -> String {
        match self.capped_from {
            Some(requested) => format!(
                "Run timed out after {} seconds (its timeout of {} seconds is capped by worker.max-run-timeout)",
                self.timeout.as_secs(),
                requested
            ),
            None => format!("Run timed out after {} seconds", self.timeout.as_secs()),
        }
    }

    /// `start` plus this budget, saturating far in the future.
    fn deadline(&self, start: tokio::time::Instant) -> tokio::time::Instant {
        start
            .checked_add(self.timeout)
            .unwrap_or_else(|| start + std::time::Duration::from_secs(86_400 * 365 * 30))
    }
}

/// Wait for a run to reach its budget. Until its program loads a run has the
/// default budget; the blocking thread then sends the function's own budget,
/// which moves the deadline to `run_started` plus that budget.
async fn run_budget_reached(
    run_started: tokio::time::Instant,
    default_budget: RunBudget,
    mut budget_rx: tokio::sync::oneshot::Receiver<RunBudget>,
) -> RunBudget {
    let budget = tokio::select! {
        biased;
        Ok(budget) = &mut budget_rx => budget,
        _ = tokio::time::sleep_until(default_budget.deadline(run_started)) => default_budget,
    };
    tokio::time::sleep_until(budget.deadline(run_started)).await;
    budget
}

/// Wait for the claim fence to report a loss; never resolves without a fence
/// (memory and SQLite queues) or once the keepalive ends without one. An
/// unconfirmed claim resolves only at its stop time (see
/// `unconfirmed_claim_stop_at`), and not at all if a later touch confirms
/// the claim first; a touch that fails again after a confirmation moves the
/// stop time.
async fn claim_lost(
    claim: Option<tokio::sync::watch::Receiver<Option<ClaimLoss>>>,
) -> Option<ClaimLoss> {
    let Some(mut claim) = claim else {
        return std::future::pending().await;
    };
    loop {
        let loss = *claim.borrow_and_update();
        let stop_at = match loss {
            Some(ClaimLoss::Lost) => return loss,
            Some(ClaimLoss::Unconfirmed { reclaimable_at, .. }) => {
                Some(unconfirmed_claim_stop_at(reclaimable_at))
            }
            None => None,
        };
        let stop = async {
            match stop_at {
                Some(stop_at) => tokio::time::sleep_until(stop_at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            changed = claim.changed() => {
                if changed.is_err() {
                    // The keepalive ended: the last verdict is final.
                    let Some(stop_at) = stop_at else {
                        return std::future::pending().await;
                    };
                    tokio::time::sleep_until(stop_at).await;
                    return loss;
                }
            }
            _ = stop => return loss,
        }
    }
}

/// Why the worker stops a run it is executing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunStop {
    TimedOut(RunBudget),
    ClaimLost(ClaimLoss),
    /// Somebody asked for it. The run's `RunStopNote` has the reason.
    Cancelled,
}

impl RunStop {
    /// Whether this worker records how the stopped run ended. Not once
    /// another worker has taken the event over: that worker runs the event's
    /// handlers again under the same run ids and records how they end.
    fn records_end(&self) -> bool {
        !matches!(self, RunStop::ClaimLost(ClaimLoss::Lost))
    }

    /// Why the run stopped, and the failure it records.
    fn error(&self) -> String {
        match self {
            RunStop::TimedOut(budget) => budget.timeout_error(),
            RunStop::ClaimLost(ClaimLoss::Lost) => {
                "Run stopped: another worker took over its event".to_string()
            }
            RunStop::ClaimLost(ClaimLoss::Unconfirmed { unconfirmed, .. }) => format!(
                "Run stopped: its worker could not refresh its claim on the event for {} seconds",
                unconfirmed.as_secs()
            ),
            RunStop::Cancelled => "Run cancelled".to_string(),
        }
    }

    /// The event that records the stop as the run's failure.
    fn failure(&self, context: &ExecutionContext) -> hot::lang::emitter::EngineEvent {
        hot::lang::emitter::EngineEvent::run_fail(
            context,
            val!({
                "$type": "::hot::run/Failure",
                "$val": {
                    "msg": self.error(),
                    "err": Val::Null,
                },
            }),
        )
    }
}

/// Whether a run was stopped, and why. A run's program and its worker both
/// watch the run's deadline, and either can get there first; the run's end is
/// also recorded on one thread and handled on another. Everything that reports
/// how a run ended asks `settle`, so it all tells the same story.
#[derive(Default)]
struct RunStopNote {
    /// Set when the worker decides to stop the run.
    stop: OnceLock<RunStop>,
    /// Why somebody asked to cancel the run.
    cancel_reason: OnceLock<String>,
    /// The run's budget and the deadline its program watches, once loaded.
    limit: OnceLock<(RunBudget, RunDeadline)>,
    /// How the run ended: stopped, or (`None`) by itself.
    end: OnceLock<Option<RunStop>>,
    /// Whether the program's thread recorded the run's end. Held while either
    /// thread records it, so that the other finds that record in place.
    program_recorded: std::sync::Mutex<bool>,
}

impl RunStopNote {
    /// The event that records how a run stopped for `stop` ended.
    fn end_event(
        &self,
        stop: RunStop,
        context: &ExecutionContext,
    ) -> hot::lang::emitter::EngineEvent {
        if stop != RunStop::Cancelled {
            return stop.failure(context);
        }
        hot::lang::emitter::EngineEvent::run_cancel(
            context,
            val!({
                "$type": "::hot::run/Cancellation",
                "$val": {
                    "msg": self.message(stop),
                    "data": Val::Null,
                },
            }),
        )
    }

    /// What people read about a stop.
    fn message(&self, stop: RunStop) -> String {
        match (stop, self.cancel_reason.get()) {
            (RunStop::Cancelled, Some(reason)) => reason.clone(),
            _ => stop.error(),
        }
    }

    fn stop(&self, stop: RunStop) {
        let _ = self.stop.set(stop);
    }

    /// Why the run is being stopped, if it is: the worker decided so, or the
    /// program's own wait was cut off at the deadline before the worker did.
    fn reason(&self) -> Option<RunStop> {
        self.stop.get().copied().or_else(|| {
            let (budget, deadline) = self.limit.get()?;
            (deadline.cut_off() == Some(CutOff::TimedOut)).then_some(RunStop::TimedOut(*budget))
        })
    }

    /// The run ends now: why it was stopped, or `None` when it ended by
    /// itself. The first call decides, and later stops don't change it.
    fn settle(&self) -> Option<RunStop> {
        *self.end.get_or_init(|| self.reason())
    }

    fn program_recorded(&self) -> std::sync::MutexGuard<'_, bool> {
        self.program_recorded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The worker gives up on the run's thread and records the run's end for
    /// it, unless that thread has just done so. Call it with `hard_stopped`
    /// set, which keeps the thread from recording an end from then on.
    fn record_unless_program_did(&self, record: impl FnOnce()) {
        let program_recorded = self.program_recorded();
        if !*program_recorded {
            record();
        }
    }
}

/// How often a worker looks for requests to cancel a run.
const CANCEL_POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// Keep the coordinator's cancel requests up to date.
async fn watch_cancel_requests(
    db: &DatabasePool,
    coordinator: &graceful_shutdown::ShutdownCoordinator,
) {
    // A request written just before a poll can become visible after it.
    const OVERLAP: chrono::Duration = chrono::Duration::seconds(10);
    let mut last: Option<tokio::time::Instant> = None;
    let mut ticks = tokio::time::interval(CANCEL_POLL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let started = tokio::time::Instant::now();
        let age = last.map_or(hot::db::cancel_request::KEPT, |last| {
            chrono::Duration::from_std(started - last).unwrap_or(hot::db::cancel_request::KEPT)
                + OVERLAP
        });
        match hot::db::CancelRequest::recent(db, age).await {
            Ok(requests) => {
                last = Some(started);
                if !requests.is_empty() {
                    coordinator.add_cancel_requests(requests);
                }
            }
            Err(error) => debug!("Could not read cancel requests: {error}"),
        }
    }
}

/// Wait until the worker must stop a run: at its budget (see
/// `run_budget_reached`), when the claim fence reports its event's claim lost,
/// or when `cancel_request` gives a reason. Then note the stop in `stopped`,
/// fire the cooperative cancel token, and after `RUN_TIMEOUT_HARD_GRACE` more
/// (none without a token) return, so the caller frees the executor slot. A run
/// that recorded its own end first gets that long again, as its thread is
/// about to hand over the result.
async fn run_must_stop(
    run_started: tokio::time::Instant,
    default_budget: RunBudget,
    budget_rx: tokio::sync::oneshot::Receiver<RunBudget>,
    claim: Option<tokio::sync::watch::Receiver<Option<ClaimLoss>>>,
    cancel_request: impl Future<Output = String>,
    stopped: Arc<RunStopNote>,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> RunStop {
    let stop = tokio::select! {
        budget = run_budget_reached(run_started, default_budget, budget_rx) => RunStop::TimedOut(budget),
        Some(loss) = claim_lost(claim) => RunStop::ClaimLost(loss),
        reason = cancel_request => {
            let _ = stopped.cancel_reason.set(reason);
            RunStop::Cancelled
        }
    };
    stopped.stop(stop);
    if let Some(token) = cancel {
        token.store(true, std::sync::atomic::Ordering::Release);
        tokio::time::sleep(RUN_TIMEOUT_HARD_GRACE).await;
    }
    if let Some(stop) = stopped.settle() {
        return stop;
    }
    tokio::time::sleep(RUN_TIMEOUT_HARD_GRACE).await;
    stop
}

/// Wraps a run's emitter so that a stopped run records the reason for the
/// stop as its failure, whatever end its program came to: a bare "Execution
/// cancelled", or a result it reached although a wait was cut off. A run whose
/// event another worker took over records no end at all (see
/// `RunStop::records_end`).
struct StoppedRunEmitter {
    inner: Arc<dyn EngineEventEmitter>,
    run_id: Uuid,
    stopped: Arc<RunStopNote>,
    /// Set once the worker's hard timeout / claim-loss backstop has finalized
    /// the run and detached the VM thread, so late VM lifecycle events cannot
    /// overwrite or duplicate the terminal state.
    hard_stopped: Arc<std::sync::atomic::AtomicBool>,
}

impl EngineEventEmitter for StoppedRunEmitter {
    fn emit(&self, event: hot::lang::emitter::EngineEvent) {
        if event.execution_context.run_id == self.run_id {
            let hard_stopped = || self.hard_stopped.load(std::sync::atomic::Ordering::Acquire);
            match event.event_type.as_str() {
                "run:start" if hard_stopped() => return,
                "run:stop" | "run:cancel" | "run:fail" => {
                    let mut program_recorded = self.stopped.program_recorded();
                    if hard_stopped() {
                        return;
                    }
                    *program_recorded = true;
                    match self.stopped.settle() {
                        None => self.inner.emit(event),
                        Some(stop) if stop.records_end() => {
                            let end = self.stopped.end_event(stop, &event.execution_context);
                            self.inner.emit(end);
                        }
                        Some(_) => {}
                    }
                    return;
                }
                _ => {}
            }
        }
        self.inner.emit(event);
    }

    fn flush(&self) -> Result<(), String> {
        self.inner.flush()
    }

    fn flush_async(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        self.inner.flush_async()
    }

    fn flush_run(
        &self,
        run_id: Uuid,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        self.inner.flush_run(run_id)
    }

    fn wait_run_start_published(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        self.inner.wait_run_start_published()
    }

    fn call_cap(&self, run_id: Uuid) -> Option<Arc<CallCap>> {
        self.inner.call_cap(run_id)
    }

    fn shutdown(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        self.inner.shutdown()
    }
}

/// Notes when a run's `run:start` passes its emitter: until then a failure is
/// a setup failure, with no run row and none of the run's code executed, so
/// the event can be delivered again (see `run_never_started`).
struct RunStartWatch {
    inner: Arc<dyn EngineEventEmitter>,
    run_id: Uuid,
    started: Arc<std::sync::atomic::AtomicBool>,
}

impl RunStartWatch {
    fn wrap(
        inner: Arc<dyn EngineEventEmitter>,
        run_id: Uuid,
        started: Arc<std::sync::atomic::AtomicBool>,
    ) -> Arc<dyn EngineEventEmitter> {
        Arc::new(Self {
            inner,
            run_id,
            started,
        })
    }
}

impl EngineEventEmitter for RunStartWatch {
    fn emit(&self, event: hot::lang::emitter::EngineEvent) {
        if event.event_type == "run:start" && event.execution_context.run_id == self.run_id {
            self.started
                .store(true, std::sync::atomic::Ordering::Release);
        }
        self.inner.emit(event);
    }

    fn flush(&self) -> Result<(), String> {
        self.inner.flush()
    }

    fn flush_async(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        self.inner.flush_async()
    }

    fn flush_run(
        &self,
        run_id: Uuid,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        self.inner.flush_run(run_id)
    }

    fn wait_run_start_published(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        self.inner.wait_run_start_published()
    }

    fn call_cap(&self, run_id: Uuid) -> Option<Arc<CallCap>> {
        self.inner.call_cap(run_id)
    }

    fn shutdown(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        self.inner.shutdown()
    }
}

/// Runs the deliveries a stopped worker left alone. Such a delivery may be
/// what stopped that worker, and every delivery in flight with it was
/// redelivered too, so each executes with no other event of this process,
/// and the queue records that it did (see `SqliteQueue::with_crash_quarantine`).
/// If it stops this worker as well, nothing else stops with it, and only its
/// own retry limit counts the stop. A retry of a delivery this process
/// failed with an ordinary error is not such a delivery (see `OwnRetries`).
#[derive(Clone, Default)]
struct CrashQuarantine(Arc<tokio::sync::RwLock<()>>, OwnRetries);

/// Held while a delivery executes (see `CrashQuarantine::enter`).
struct QuarantinePass {
    _shared: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
    _alone: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
}

/// The Redis deliveries this process left pending when their processing
/// failed with an ordinary error, by stream entry id. Redis redelivers such
/// a retry from the consumer's own pending list, which is also where the
/// deliveries reclaimed from stopped workers arrive, and its lease can't
/// tell the two apart (`RedisQueueLease::reclaimed`). The worker that failed
/// the delivery can: a retry of its own handler error stopped nobody, and
/// must not make every other event wait for it to run alone.
#[derive(Clone, Default)]
struct OwnRetries(Arc<std::sync::Mutex<std::collections::HashSet<String>>>);

impl OwnRetries {
    /// More ids than a worker has retries pending mean deliveries that never
    /// came back here (another worker reclaimed them): forget them all. The
    /// retries still pending then run alone, as they did before.
    const MAX_TRACKED: usize = 4096;

    fn note(&self, delivery_id: &str) {
        if let Ok(mut retries) = self.0.lock() {
            if retries.len() >= Self::MAX_TRACKED {
                retries.clear();
            }
            retries.insert(delivery_id.to_string());
        }
    }

    fn take(&self, delivery_id: &str) -> bool {
        self.0
            .lock()
            .is_ok_and(|mut retries| retries.remove(delivery_id))
    }

    /// The retries noted and not started again since.
    fn pending(&self) -> Vec<String> {
        self.0
            .lock()
            .map(|retries| retries.iter().cloned().collect())
            .unwrap_or_default()
    }
}

impl CrashQuarantine {
    /// Record that this process left the Redis delivery `delivery_id`
    /// pending for a retry after an ordinary processing error.
    fn note_own_retry(&self, delivery_id: &str) {
        self.1.note(delivery_id);
    }

    /// Stop treating `delivery_id` as this process's own retry: another
    /// worker took the delivery over.
    fn forget_own_retry(&self, delivery_id: &str) {
        self.1.take(delivery_id);
    }

    /// The Redis deliveries this process failed with an ordinary error and
    /// has not started again: its own retries, still pending for its
    /// consumer. A shutdown hands these to another worker (see
    /// `ShutdownHandBack`). A retry an executor picked up is no longer one
    /// of them (`recovers` spends the note), so a delivery that is running,
    /// or was interrupted, is never listed.
    fn own_retries_pending(&self) -> Vec<String> {
        self.1.pending()
    }

    /// Whether a delivery its queue reports as recovered was left by a
    /// stopped worker, rather than being this process's own retry of a
    /// delivery it failed (`delivery_id`: the Redis stream entry id).
    fn recovers(&self, lease_recovered: bool, delivery_id: Option<&str>) -> bool {
        lease_recovered && !delivery_id.is_some_and(|id| self.1.take(id))
    }

    /// Wait until the delivery may execute: a recovered delivery once no
    /// other delivery executes, the others while no recovered one does.
    async fn enter(
        &self,
        recovered: bool,
        sole_delivery: Option<&hot::queue::SoleDeliveryMarker>,
        worker_id: usize,
    ) -> QuarantinePass {
        if !recovered {
            return QuarantinePass {
                _shared: Some(Arc::clone(&self.0).read_owned().await),
                _alone: None,
            };
        }
        let alone = Arc::clone(&self.0).write_owned().await;
        info!(
            "hot.dev: WORKER {} runs a delivery recovered from a stopped worker alone",
            worker_id
        );
        if let Some(marker) = sole_delivery
            && let Err(error) = marker.mark().await
        {
            warn!(
                "hot.dev: WORKER {} could not record that a recovered delivery runs alone: {}",
                worker_id, error
            );
        }
        QuarantinePass {
            _shared: None,
            _alone: Some(alone),
        }
    }
}

/// On the blocking thread, once a run's program has loaded: resolve the run's
/// budget, stamp the deadline the VM caps its waits to, and hand the budget to
/// `run_budget_reached` and `stopped`. A program that took longer than the default
/// budget to load has already been timed out by then.
fn arm_run_budget(
    program: &hot::lang::ast::Program,
    function: &str,
    worker_conf: &Val,
    run_started_at: chrono::DateTime<chrono::Utc>,
    context: &mut ExecutionContext,
    stopped: &RunStopNote,
    budget_tx: tokio::sync::oneshot::Sender<RunBudget>,
) {
    let budget = RunBudget::for_function(program, function, worker_conf);
    context.deadline_at = chrono::Duration::from_std(budget.timeout)
        .ok()
        .and_then(|timeout| run_started_at.checked_add_signed(timeout))
        .map(RunDeadline::from);
    if let Some(deadline) = &context.deadline_at {
        let _ = stopped.limit.set((budget, deadline.clone()));
    }
    let _ = budget_tx.send(budget);
}

/// Wait, for a bounded time, until a stopped run's failure is stored, so that
/// whoever hears of the failure can read it.
async fn flush_stopped_run(emitter: &dyn EngineEventEmitter, run_id: Uuid) {
    let started = std::time::Instant::now();
    match bounded_run_result_write(RUN_RESULT_FLUSH_TIMEOUT, emitter.flush_run(run_id)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            error!("Failed to flush timeout failure for run {}: {}", run_id, e);
        }
        Err(_) => {
            error!(
                run_id = %run_id,
                timeout_secs = RUN_RESULT_FLUSH_TIMEOUT.as_secs(),
                "Flushing timeout failure timed out; releasing executor slot"
            );
        }
    }
    debug!(
        "TIMING [{}]: timeout_flush_run: {:?}",
        run_id.as_simple(),
        started.elapsed()
    );
}

/// How long a run start waits for its row before it is published anyway.
const RUN_START_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// The run type stream and dashboard events carry for an event type.
fn run_type_name(event_type: &str) -> String {
    match event_type {
        "hot:call" => "call",
        "hot:schedule" => "schedule",
        _ => "event",
    }
    .to_string()
}

/// Signals `RunStartPublisher` waiters on drop so callers of
/// `wait_published()` can never hang even if emitting, spawning, flushing,
/// or publishing panics or is cancelled.
struct ReadyOnDrop(Arc<tokio::sync::watch::Sender<bool>>);

impl Drop for ReadyOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

/// Wraps a run's emitter to publish `run:start` to the run's stream and its
/// environment asynchronously once the VM has recorded the run.
///
/// The VM emits `run:start` on its blocking thread before the run's first
/// instruction. Instead of stalling the VM thread on `flush_run` and two
/// pub/sub publishes, this wrapper spawns the flush + parallel stream/env
/// publishes onto the Tokio runtime and returns immediately. Any site that
/// publishes a subsequent `stream:data` chunk or terminal `run:stop` /
/// `run:fail` / `run:cancel` awaits `wait_run_start_published()` /
/// `wait_published()` first, preserving strict `run:start`-first ordering for
/// subscribers while removing the flush + pub/sub round-trips from the
/// first-instruction critical path. The run row is still flushed before
/// `run:start` is published because SSE handlers read it to describe the run.
struct RunStartPublisher {
    inner: Arc<dyn EngineEventEmitter>,
    publisher: Arc<StreamPubSub>,
    run_id: Uuid,
    env_id: Uuid,
    stream_id: Uuid,
    event_id: Option<Uuid>,
    project_id: Option<Uuid>,
    fn_name: String,
    run_type: String,
    published: std::sync::atomic::AtomicBool,
    ready_tx: Arc<tokio::sync::watch::Sender<bool>>,
    ready_rx: tokio::sync::watch::Receiver<bool>,
}

impl RunStartPublisher {
    #[allow(clippy::too_many_arguments)]
    fn new(
        inner: Arc<dyn EngineEventEmitter>,
        publisher: Arc<StreamPubSub>,
        run_id: Uuid,
        env_id: Uuid,
        stream_id: Uuid,
        event_id: Option<Uuid>,
        project_id: Option<Uuid>,
        fn_name: String,
        run_type: String,
    ) -> Self {
        let (ready_tx, ready_rx) = tokio::sync::watch::channel(false);
        Self {
            inner,
            publisher,
            run_id,
            env_id,
            stream_id,
            event_id,
            project_id,
            fn_name,
            run_type,
            published: std::sync::atomic::AtomicBool::new(false),
            ready_tx: Arc::new(ready_tx),
            ready_rx,
        }
    }

    fn spawn_publish_start(&self, ready_guard: ReadyOnDrop) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let inner = Arc::clone(&self.inner);
        let publisher = Arc::clone(&self.publisher);
        let run_id = self.run_id;
        let env_id = self.env_id;
        let stream_id = self.stream_id;
        let event_id = self.event_id;
        let project_id = self.project_id;
        let fn_name = self.fn_name.clone();
        let run_type = self.run_type.clone();
        let publish_started = std::time::Instant::now();
        handle.spawn(async move {
            let _ready = ready_guard;
            match tokio::time::timeout(RUN_START_FLUSH_TIMEOUT, inner.flush_run(run_id)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => warn!(
                    run_id = %run_id,
                    "Failed to flush run start before publishing it: {}",
                    e
                ),
                Err(_) => warn!(
                    run_id = %run_id,
                    "Flushing run start timed out; publishing it anyway"
                ),
            }
            debug!(
                "TIMING [{}]: run_start_flush: {:?}",
                run_id.as_simple(),
                publish_started.elapsed()
            );
            let stream_event = StreamEvent::RunStart {
                run_id,
                env_id,
                stream_id,
                event_id,
            };
            let env_event = EnvEvent::RunStart {
                run_id,
                env_id,
                stream_id,
                event_id,
                project_id,
                fn_name: Some(fn_name),
                run_type,
            };
            let (stream_res, env_res) = tokio::join!(
                publisher.publish(stream_event),
                publisher.publish_env(env_event),
            );
            if let Err(e) = stream_res {
                warn!(run_id = %run_id, "Failed to publish run start: {}", e);
            }
            if let Err(e) = env_res {
                warn!(run_id = %run_id, "Failed to publish run start env event: {}", e);
            }
            debug!(
                "TIMING [{}]: run_start_publish: {:?} (async flush and both publishes)",
                run_id.as_simple(),
                publish_started.elapsed()
            );
        });
    }

    async fn wait_published(&self) {
        if !self.published.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let mut rx = self.ready_rx.clone();
        let _ = rx.wait_for(|done| *done).await;
    }
}

impl EngineEventEmitter for RunStartPublisher {
    fn emit(&self, event: hot::lang::emitter::EngineEvent) {
        let starts_run =
            event.event_type == "run:start" && event.execution_context.run_id == self.run_id;
        // Mark `published` before forwarding to `inner` (which wraps
        // `RunStartWatch`), so any timeout/panic path that observes
        // `run_has_started` is guaranteed to also wait on `wait_published()`.
        // Holding `ReadyOnDrop` across `inner.emit` ensures waiters still
        // unblock if `inner.emit` panics.
        let ready_guard = if starts_run
            && !self
                .published
                .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            Some(ReadyOnDrop(Arc::clone(&self.ready_tx)))
        } else {
            None
        };
        self.inner.emit(event);
        if let Some(ready_guard) = ready_guard {
            self.spawn_publish_start(ready_guard);
        }
    }

    fn flush(&self) -> Result<(), String> {
        self.inner.flush()
    }

    fn flush_async(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        self.inner.flush_async()
    }

    fn flush_run(
        &self,
        run_id: Uuid,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        self.inner.flush_run(run_id)
    }

    fn wait_run_start_published(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.wait_published())
    }

    fn call_cap(&self, run_id: Uuid) -> Option<Arc<CallCap>> {
        self.inner.call_cap(run_id)
    }

    fn shutdown(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        self.inner.shutdown()
    }
}

pub async fn run(
    queue_type: QueueType,
    redis_uri: Option<String>,
    redis_cluster: bool,
    serialization: Serialization,
    threads: Option<usize>,
    worker_conf: Val,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    run_with_components(
        queue_type,
        redis_uri,
        redis_cluster,
        serialization,
        threads,
        worker_conf,
        None, // No pre-created emitter
        None, // No pre-created event publisher
        None, // No dev context storage
        None, // No pre-created stream publisher
    )
    .await
}

/// Run the worker with optional pre-created emitter and event publisher components
/// This allows the CLI to create and pass configured components
#[allow(clippy::too_many_arguments)]
pub async fn run_with_components(
    queue_type: QueueType,
    redis_uri: Option<String>,
    redis_cluster: bool,
    serialization: Serialization,
    threads: Option<usize>,
    worker_conf: Val,
    emitter: Option<std::sync::Arc<dyn EngineEventEmitter>>,
    event_publisher: Option<std::sync::Arc<dyn EventPublisher>>,
    dev_context_storage: Option<AHashMap<String, hot::val::Val>>,
    stream_publisher: Option<Arc<StreamPubSub>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let dev_context_storage =
        dev_context_storage.map(|ctx| Arc::new(RwLock::new(Some(ctx))) as DevContextStorage);

    run_with_components_shared_context(
        queue_type,
        redis_uri,
        redis_cluster,
        serialization,
        threads,
        worker_conf,
        emitter,
        event_publisher,
        dev_context_storage,
        stream_publisher,
    )
    .await
}

/// Run the worker with reloadable dev context storage.
///
/// `hot dev` uses this so local `ctx.hot` values can be refreshed after `.env`
/// changes without restarting the worker.
#[allow(clippy::too_many_arguments)]
pub async fn run_with_components_shared_context(
    queue_type: QueueType,
    redis_uri: Option<String>,
    redis_cluster: bool,
    serialization: Serialization,
    threads: Option<usize>,
    worker_conf: Val,
    emitter: Option<std::sync::Arc<dyn EngineEventEmitter>>,
    event_publisher: Option<std::sync::Arc<dyn EventPublisher>>,
    dev_context_storage: Option<DevContextStorage>,
    stream_publisher: Option<Arc<StreamPubSub>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    run_with_components_shared_context_and_db(
        queue_type,
        redis_uri,
        redis_cluster,
        serialization,
        threads,
        worker_conf,
        emitter,
        event_publisher,
        dev_context_storage,
        stream_publisher,
        None,
    )
    .await
}

/// Run the worker with reloadable dev context storage and an optional
/// pre-created database pool. The CLI uses this to share the same PostgreSQL
/// pool with the emitter and event publisher instead of opening a second pool.
#[allow(clippy::too_many_arguments)]
pub async fn run_with_components_shared_context_and_db(
    queue_type: QueueType,
    redis_uri: Option<String>,
    redis_cluster: bool,
    serialization: Serialization,
    threads: Option<usize>,
    worker_conf: Val,
    emitter: Option<std::sync::Arc<dyn EngineEventEmitter>>,
    event_publisher: Option<std::sync::Arc<dyn EventPublisher>>,
    dev_context_storage: Option<DevContextStorage>,
    stream_publisher: Option<Arc<StreamPubSub>>,
    precreated_db: Option<Arc<DatabasePool>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    debug!(
        allocator = hot::lang::runtime::oom_logger::allocator_name(),
        "hot.dev: WORKER starting"
    );
    validate_worker_semantics_conf(&worker_conf)?;
    // Read from the arguments as given, before any default replaces them.
    let standalone_process = standalone_worker_process(
        &worker_conf.get_str("runtime.profile"),
        dev_context_storage.is_some(),
        stream_publisher.is_some(),
    );
    // Before the executors' blocking threads start allocating.
    hot::lang::runtime::oom_logger::limit_malloc_arenas(
        hot::lang::runtime::oom_logger::DEFAULT_MALLOC_ARENAS,
    );
    let queue_metrics_enabled = worker_conf.get_bool_or_default("queue.metrics-enabled", true);
    let queue_wait_target_p99_ms = worker_conf
        .get_int_or_default("queue.wait-target-p99-ms", 1_000)
        .max(1) as u64;
    hot::queue::set_metrics_enabled(queue_metrics_enabled);
    hot::queue::set_wait_target_p99_ms(queue_wait_target_p99_ms);
    info!(
        "hot.dev: WORKER queue metrics configured (metrics_enabled={}, wait_target_p99_ms={})",
        queue_metrics_enabled, queue_wait_target_p99_ms,
    );
    let queue_orphan_idle_ms = worker_conf
        .get_int_or_default("queue.event-orphan-idle-ms", 60_000)
        .max(1) as u64;
    // Invariant: reclaim idle must exceed the longest an un-ACKed
    // single-handler event can legally be alive on a healthy worker —
    // source retrieval plus post-retrieval setup (including blocking-slot
    // admission) plus run budget plus hard grace. Events whose serial
    // multi-handler execution, or whose function's own `timeout`, outlives
    // this window stay reclaim-safe via the PEL-touch keepalive
    // (`spawn_event_lease_keepalive`), for which this floor is the crash
    // backstop, and the claim fence; see `min_event_orphan_idle_floor_ms`.
    let min_event_orphan_idle_ms = min_event_orphan_idle_floor_ms(get_run_timeout(&worker_conf));
    let event_orphan_idle_ms = queue_orphan_idle_ms.max(min_event_orphan_idle_ms);
    if event_orphan_idle_ms != queue_orphan_idle_ms {
        tracing::warn!(
            configured_ms = queue_orphan_idle_ms,
            effective_ms = event_orphan_idle_ms,
            "Raising hot:event orphan reclaim idle to stay beyond blocking-slot admission plus worker.run-timeout and avoid duplicate live handler execution"
        );
    }

    // Create database connection for event handler processing FIRST
    // This is needed by the emitter and event publisher
    let db = match precreated_db {
        Some(pool) => {
            debug!("hot.dev: WORKER reusing pre-created database pool");
            hot::db::test_connection(pool.as_ref()).await.map_err(|e| {
                error!(
                    "hot.dev: WORKER failed to verify pre-created database connection: {}",
                    e
                );
                format!("Database connection test failed: {}", e)
            })?;
            Some(pool)
        }
        None => match hot::db::create_db_pool(&worker_conf).await {
            Ok(pool) => {
                // Test the database connection
                debug!("hot.dev: WORKER verifying database connectivity");
                match hot::db::test_connection(&pool).await {
                    Ok(_) => {
                        debug!("hot.dev: WORKER successfully connected to database");
                        Some(Arc::new(pool))
                    }
                    Err(e) => {
                        error!(
                            "hot.dev: WORKER failed to verify database connection: {}",
                            e
                        );
                        return Err(format!("Database connection test failed: {}", e).into());
                    }
                }
            }
            Err(e) => {
                error!("hot.dev: WORKER failed to create database pool: {}", e);
                return Err(format!("Database pool creation failed: {}", e).into());
            }
        },
    };

    // The worker coordinator discovers durable queue work globally. Execution
    // receives a fresh exact-environment handle after hydration below.
    let db = db.map(|db| {
        Arc::new(db.with_scope(DatabaseScope::Maintenance {
            operation: MaintenanceOperation::Queue,
            org_id: None,
        }))
    });

    // Shared blob store for spilling large payloads on write (emitter/event
    // publisher) and rehydrating BlobRefs when events are loaded for execution.
    // None when blob spill is disabled or storage init fails.
    let blob_store = if let Some(ref db_pool) = db {
        hot::blob::blob_store_from_conf(db_pool.clone(), &worker_conf).await
    } else {
        None
    };

    // Use provided emitter and event publisher, or create them from configuration
    // NOTE: These need the database pool to be created first
    let emitter = if emitter.is_some() {
        emitter
    } else {
        // emitter requires database pool, so only create if db is available
        if let Some(ref db_pool) = db {
            match create_emitter(&worker_conf, db_pool.as_ref(), blob_store.clone()).await {
                Ok(emitter) => emitter,
                Err(e) => {
                    error!("Failed to create emitter: {}", e);
                    None
                }
            }
        } else {
            error!("Cannot create emitter without database connection");
            None
        }
    };

    let event_publisher = if event_publisher.is_some() {
        event_publisher
    } else {
        // event_publisher requires database pool, so only create if db is available
        if let Some(ref db_pool) = db {
            match create_event_publisher(&worker_conf, db_pool.as_ref(), blob_store.clone()).await {
                Ok(publisher) => publisher,
                Err(e) => {
                    error!("Failed to create event publisher: {}", e);
                    None
                }
            }
        } else {
            error!("Cannot create event publisher without database connection");
            None
        }
    };

    // Load context variable encryption key
    // For local development, auto-generate key if not configured
    let profile = worker_conf.get_str("runtime.profile");
    let encryption = match ContextEncryption::from_env_or_generate_for_dev(&profile) {
        Ok(enc) => {
            debug!("hot.dev: WORKER loaded context encryption key");
            Some(Arc::new(enc))
        }
        Err(e) => {
            tracing::warn!(
                "hot.dev: WORKER context encryption key not available: {}. Context variables will not be loaded.",
                e
            );
            None
        }
    };

    // Executors to spawn, each of which holds one run, and how many of those
    // runs execute at once: a run gives its slot up while it waits.
    let requested_worker_count = threads.unwrap_or(DEFAULT_WORKER_THREADS);
    let vm_budget =
        hot::runtime_budget::derive_worker_vm_concurrency(&worker_conf, requested_worker_count);
    let worker_count = vm_budget.resolved;
    let run_slots = hot::run_slots::RunSlots::new(vm_budget.slots);

    let execution_services = Arc::new(
        WorkerExecutionServices::new(
            db.as_ref()
                .cloned()
                .ok_or_else(|| worker_error("Worker database pool is unavailable"))?,
            &worker_conf,
        )
        .await
        .with_run_slots(run_slots.clone()),
    );

    if let Some(ref ctx_storage) = dev_context_storage
        && let Ok(ctx_guard) = ctx_storage.read()
        && let Some(ref ctx) = *ctx_guard
    {
        debug!(
            "hot.dev: WORKER using dev context storage with {} variables",
            ctx.len()
        );
    }

    // Create or use provided stream publisher for real-time SSE updates
    let stream_publisher: Option<Arc<StreamPubSub>> = if let Some(publisher) = stream_publisher {
        Some(Arc::new(
            publisher
                .as_ref()
                .clone()
                .with_run_timeout(get_max_run_timeout(&worker_conf)),
        ))
    } else {
        // SQLite queues use process-local pub/sub for live UI updates; Redis
        // retains distributed pub/sub.
        let pubsub_type = match queue_type {
            QueueType::Memory | QueueType::Sqlite => StreamPubSubType::Memory,
            QueueType::Redis => StreamPubSubType::Redis,
        };

        match StreamPubSub::new(pubsub_type, redis_uri.clone(), redis_cluster) {
            Ok(pubsub) => {
                debug!(
                    "hot.dev: WORKER created stream publisher (type: {:?})",
                    pubsub_type
                );
                Some(Arc::new(
                    pubsub.with_run_timeout(get_max_run_timeout(&worker_conf)),
                ))
            }
            // A Redis queue means API and app replicas subscribe through
            // Redis. Publishing nowhere would silently stall their streams.
            Err(e) if matches!(pubsub_type, StreamPubSubType::Redis) => {
                return Err(worker_error(format!(
                    "Failed to create Redis stream publisher: {e}"
                )));
            }
            Err(e) => {
                tracing::warn!(
                    "hot.dev: WORKER failed to create stream publisher: {}. SSE will fall back to polling.",
                    e
                );
                None
            }
        }
    };

    // Create the request, response, and event queues based on queue_type
    let request_queue_name = "hot:request".to_string();
    let response_queue_name = "hot:response".to_string();
    let event_queue_name = "hot:event".to_string();

    // Per-queue startup retention windows. When a brand-new consumer group is
    // created, it starts at `<now - window>-0` instead of `0`; an existing
    // group whose last-delivered-id is older than `now - window` is fast-
    // forwarded past the stale backlog at startup. This prevents workers
    // coming back from outages (or new deploys against streams with retained
    // history) from draining a multi-day flood of late events.
    //
    // Picked per queue:
    //   - request/response: 5m; RPC-shaped, callers have almost certainly
    //     already timed out for anything older than this.
    //   - event: 4h; covers Redis maintenance windows, deploy + rollback
    //     cycles, and most off-hours recovery timelines. Beyond
    //     that you're in manual ops-recovery territory and the DB-backed
    //     scheduler/backfill paths take over.
    //   - alert/email: 1h. Notifications are not user *jobs* — they're
    //     side effects of jobs that already ran and persisted to the DB.
    //     Freshness is part of the payload here: a 4h-late "high error
    //     rate" alert misleads operators (the issue may be long resolved,
    //     and a fresh alert will have fired in the meantime); a 4h-late
    //     password-reset email confuses users who already hit "resend"
    //     and possibly received a newer code. Replaying a multi-hour
    //     burst of stale notifications after a queue outage is the
    //     worst-case UX we want to avoid. The 4h preservation rule we
    //     apply elsewhere is for runs/tasks (the user's own code
    //     executing); here, dropping > 1h late is the kinder default.
    //   - task: 24h; tasks legitimately run for hours, after a day the user
    //     has moved on.
    let request_window = std::time::Duration::from_secs(5 * 60); // 5m
    let response_window = std::time::Duration::from_secs(5 * 60); // 5m
    let event_window = std::time::Duration::from_secs(4 * 60 * 60); // 4h
    let alert_window = std::time::Duration::from_secs(60 * 60); // 1h
    let email_window = std::time::Duration::from_secs(60 * 60); // 1h
    // Stable consumer-name prefix for this worker process. Computed early so we
    // can pin admin-path consumer names (startup recovery, janitor, daily
    // queue_cleanup) to the same identity as worker_id=0. Without that pinning
    // any XAUTOCLAIM done from an admin path lands in a *fresh UUID consumer*
    // (RedisStreamQueue::clone regenerates the name), and because no real
    // worker dequeues under that UUID identity the reclaimed PEL entries sit
    // there forever — the next janitor tick re-claims them into yet another
    // UUID, etc. Pinning the admin path to w0 prevents that orphaned-consumer
    // loop and lets the live worker drain reclaimed entries.
    //
    // Uses $HOSTNAME (set by Kubernetes/Docker/most shells) and the OS PID to
    // disambiguate multiple worker processes on the same host.
    let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "host".to_string());
    let pid = std::process::id();
    let consumer_prefix = format!("{}-{}", host, pid);
    // Admin consumer names == worker_id=0's identity, so anything reclaimed by
    // an admin path lands in w0's PEL and gets drained by w0's normal dequeue
    // loop (which reads its own PEL via `XREADGROUP ... 0` before pulling new
    // entries with `>`). Sharing a Redis consumer name across multiple
    // connections is safe: it just means they share PEL ownership.
    let admin_request_name = format!("{}-w0-request", consumer_prefix);
    let admin_response_name = format!("{}-w0-response", consumer_prefix);
    let admin_event_name = format!("{}-w0-event", consumer_prefix);
    let admin_alert_name = format!("{}-w0-alert", consumer_prefix);
    let admin_email_name = format!("{}-w0-email", consumer_prefix);

    // Read a small batch per Redis XREADGROUP round-trip. Claimer/executor
    // handoff still bounds local concurrency, but batching avoids one Redis
    // round-trip per event when backlog is already present.
    let worker_read_batch_size = worker_conf
        .get_int_or_default("worker.read-batch-size", 8)
        .max(1) as usize;

    // Create processing queues with dequeue_and_work support - all using unified Message type
    let request_queue = ProcessingQueue::<Message>::new_with_cluster(
        queue_type,
        request_queue_name,
        redis_uri.clone(),
        redis_cluster,
        serialization,
    )?
    .with_startup_window(request_window)
    .with_orphan_idle_ms(queue_orphan_idle_ms)
    .with_read_batch_size(worker_read_batch_size)
    .with_consumer_name(admin_request_name.clone());

    let response_queue = ProcessingQueue::<Message>::new_with_cluster(
        queue_type,
        response_queue_name,
        redis_uri.clone(),
        redis_cluster,
        serialization,
    )?
    .with_startup_window(response_window)
    .with_orphan_idle_ms(queue_orphan_idle_ms)
    .with_read_batch_size(worker_read_batch_size)
    .with_consumer_name(admin_response_name.clone());

    let event_queue = ProcessingQueue::<Message>::new_with_cluster(
        queue_type,
        event_queue_name,
        redis_uri.clone(),
        redis_cluster,
        serialization,
    )?
    .with_startup_window(event_window)
    .with_orphan_idle_ms(event_orphan_idle_ms)
    .with_read_batch_size(worker_read_batch_size)
    .with_consumer_name(admin_event_name.clone())
    // Executors run recovered deliveries alone (see `CrashQuarantine`).
    .with_crash_quarantine();

    // Create alert and email notification queues
    let alert_queue_name = "hot:alert".to_string();
    let email_queue_name = "hot:email".to_string();

    let alert_queue = ProcessingQueue::<Message>::new_with_cluster(
        queue_type,
        alert_queue_name,
        redis_uri.clone(),
        redis_cluster,
        serialization,
    )?
    .with_startup_window(alert_window)
    .with_orphan_idle_ms(queue_orphan_idle_ms)
    .with_read_batch_size(worker_read_batch_size)
    .with_consumer_name(admin_alert_name.clone());

    let email_queue = ProcessingQueue::<Message>::new_with_cluster(
        queue_type,
        email_queue_name,
        redis_uri.clone(),
        redis_cluster,
        serialization,
    )?
    .with_startup_window(email_window)
    .with_orphan_idle_ms(queue_orphan_idle_ms)
    .with_read_batch_size(worker_read_batch_size)
    .with_consumer_name(admin_email_name.clone());

    // hot:task queue is owned by hot_task_worker; hot_worker only ENQUEUEs to
    // it (event handlers can spawn tasks). We deliberately do NOT participate
    // in PEL ownership for {hot:task}: no startup recovery, no janitor reclaim,
    // no daily cleanup. hot_task_worker has its own janitor that uses its
    // stable `{host}-{pid}-task` consumer name and is the rightful drain
    // target for orphaned task PEL entries. If hot_worker reclaimed task
    // orphans into its own consumer it would be a dead end (we don't run
    // process_blocking on this queue here).
    let task_queue = Arc::new(ProcessingQueue::<TaskRequest>::new_with_cluster(
        queue_type,
        "hot:task".to_string(),
        redis_uri.clone(),
        redis_cluster,
        serialization,
    )?);

    // Initialize global notification queue registry so publish_alert() can enqueue
    hot::notification_queue::init_alert_queue(std::sync::Arc::new(alert_queue.clone()));
    hot::notification_queue::init_email_queue(std::sync::Arc::new(email_queue.clone()));

    // Verify queue connectivity with a quick health check
    debug!("hot.dev: WORKER verifying queue connectivity");
    match queue_type {
        QueueType::Memory => {
            debug!("hot.dev: WORKER using in-memory queue (no connectivity check needed)");
        }
        QueueType::Sqlite | QueueType::Redis => {
            // Force SQLite bootstrap or Redis connectivity before worker startup.
            match event_queue.is_empty().await {
                Ok(_) => {
                    debug!(
                        "hot.dev: WORKER successfully connected to {} queue",
                        queue_type
                    );
                }
                Err(e) => {
                    error!(
                        "hot.dev: WORKER failed to connect to {} queue: {}",
                        queue_type, e
                    );
                    return Err(
                        format!("{} queue connectivity check failed: {}", queue_type, e).into(),
                    );
                }
            }
        }
    }

    // CRITICAL: Recover orphaned items from previous crashes/shutdowns
    // When a worker is terminated mid-processing, events get stuck in processing keys
    // and would be lost forever without this recovery mechanism
    debug!("hot.dev: WORKER checking for orphaned items from previous runs");

    // In local dev, purge messages older than 1 hour before recovery.
    // Old messages (from previous sessions hours/days ago) cause a "catch-up flood"
    // that bogs down the worker — they're not useful in local dev.
    // This purges both pending (delivered but un-ACKed) and undelivered stream entries.
    if hot::env::is_local_dev() {
        const LOCAL_DEV_MAX_AGE_MS: u64 = 60 * 60 * 1000; // 1 hour
        for queue in [&alert_queue, &email_queue] {
            if let Err(error) = queue.purge_old_pending(LOCAL_DEV_MAX_AGE_MS).await {
                warn!(%error,"Could not purge stale local notifications");
            }
        }
        if let Err(e) = event_queue.purge_old_pending(LOCAL_DEV_MAX_AGE_MS).await {
            warn!(
                "hot.dev: WORKER failed to purge old pending messages: {}",
                e
            );
        }
    }

    // Add timeout to prevent hanging on slow Redis operations
    // Also respect Ctrl-C during recovery (otherwise shutdown is blocked for 30s)
    let recovery_timeout = std::time::Duration::from_secs(30);
    // Settle the recovered events' runs before their messages can be
    // claimed again: a redelivery that started first would have its running
    // runs held under it.
    let recovery_db = db.clone();
    let recovery_result = tokio::select! {
        result = tokio::time::timeout(
            recovery_timeout,
            event_queue.recover_orphaned_items_then(|recovery| {
                let requeued = recovery.requeued_messages.clone();
                let dead_lettered = recovery.dead_lettered_messages.clone();
                async move {
                    if let Some(ref db_pool) = recovery_db {
                        reconcile_orphaned_event_runs(
                            db_pool,
                            &requeued,
                            "Worker crashed during event processing - event will be retried",
                            OrphanedEvents::Requeued,
                        )
                        .await;
                        reconcile_orphaned_event_runs(
                            db_pool,
                            &dead_lettered,
                            CRASHED_EVENT_DEAD_LETTERED,
                            OrphanedEvents::DeadLettered,
                        )
                        .await;
                    }
                }
            }),
        ) => result,
        _ = hot::signal::shutdown_signal() => {
            info!("hot.dev: WORKER received shutdown signal during orphaned item recovery");
            return Ok(());
        }
    };
    match recovery_result {
        Ok(Ok(recovery)) if recovery.total_count() > 0 => {
            if recovery.requeued_count > 0 {
                info!(
                    "hot.dev: WORKER recovered {} orphaned items - these will be reprocessed",
                    recovery.requeued_count
                );
            }
            if !recovery.dead_lettered_messages.is_empty() {
                warn!(
                    "hot.dev: WORKER moved {} expired orphaned item(s) to the dead-letter queue",
                    recovery.dead_lettered_messages.len()
                );
            }
        }
        Ok(Ok(_)) => {
            debug!("hot.dev: WORKER no orphaned items found");
        }
        Ok(Err(e)) => {
            error!("hot.dev: WORKER failed to recover orphaned items: {}", e);
            // Don't fail startup - we can continue without recovery
        }
        Err(_) => {
            error!(
                "hot.dev: WORKER orphaned item recovery timed out after {}s - continuing without recovery",
                recovery_timeout.as_secs()
            );
            // Don't fail startup - we can continue without recovery
        }
    }

    // Fast-forward consumer groups past any stale backlog older than each
    // queue's startup window. Critical for workers coming back from a long
    // outage: without this, `XREADGROUP > ` would happily drain the entire
    // multi-day backlog as soon as the worker reconnects, replaying stale work
    // long after callers have moved on.
    //
    // Only matters for Redis queues; Memory queues no-op. Failures are
    // logged and swallowed — fast-forwarding is best-effort and shouldn't
    // block worker startup.
    debug!("hot.dev: WORKER fast-forwarding stale consumer groups past startup window");
    {
        let ff_timeout = std::time::Duration::from_secs(10);
        // Tuples of (queue name, fast-forward future). We can't store these
        // as `&dyn` because the method isn't on a trait — so we just spell
        // out the calls inline.
        let ff_fut = async {
            for (name, result) in [
                (
                    "hot:event",
                    tokio::time::timeout(ff_timeout, event_queue.fast_forward_if_stale()).await,
                ),
                (
                    "hot:request",
                    tokio::time::timeout(ff_timeout, request_queue.fast_forward_if_stale()).await,
                ),
                (
                    "hot:response",
                    tokio::time::timeout(ff_timeout, response_queue.fast_forward_if_stale()).await,
                ),
                (
                    "hot:alert",
                    tokio::time::timeout(ff_timeout, alert_queue.fast_forward_if_stale()).await,
                ),
                (
                    "hot:email",
                    tokio::time::timeout(ff_timeout, email_queue.fast_forward_if_stale()).await,
                ),
            ] {
                match result {
                    Ok(Ok(skipped)) if skipped > 0 => {
                        info!(
                            "hot.dev: WORKER fast-forwarded {} past {} stale entr{}",
                            name,
                            skipped,
                            if skipped == 1 { "y" } else { "ies" },
                        );
                    }
                    Ok(Ok(_)) => {
                        debug!(
                            "hot.dev: WORKER {} consumer group within startup window (no fast-forward needed)",
                            name
                        );
                    }
                    Ok(Err(e)) => {
                        warn!(
                            "hot.dev: WORKER fast-forward failed for {}: {} (continuing)",
                            name, e
                        );
                    }
                    Err(_) => {
                        warn!(
                            "hot.dev: WORKER fast-forward timed out for {} after {}s (continuing)",
                            name,
                            ff_timeout.as_secs()
                        );
                    }
                }
            }
        };

        tokio::select! {
            _ = ff_fut => {}
            _ = hot::signal::shutdown_signal() => {
                info!("hot.dev: WORKER received shutdown signal during fast-forward");
                return Ok(());
            }
        }
    }

    // Purge stuck PEL entries older than each queue's startup window. This is
    // the complement to fast-forward: fast-forward advances the *read cursor*
    // past undelivered backlog, while purge_old_pending ACKs *delivered-but-
    // stuck* PEL entries that no fast-forward can touch.
    //
    // This catches consumers that hold entries in PEL while refreshing their
    // idle timer faster than ORPHAN_IDLE_MS, so XAUTOCLAIM never reclaims
    // them. Purging by age (rather than delivery count) fully releases such
    // entries.
    //
    // Only matters for Redis queues; Memory queues no-op. Failures are
    // logged and swallowed — purge is best-effort and shouldn't block worker
    // startup.
    debug!("hot.dev: WORKER purging stuck PEL entries older than per-queue windows");
    {
        let purge_timeout = std::time::Duration::from_secs(30);
        let purge_fut = async {
            for (name, window, result) in [
                (
                    "hot:event",
                    event_window,
                    tokio::time::timeout(
                        purge_timeout,
                        event_queue.purge_old_pending(event_window.as_millis() as u64),
                    )
                    .await,
                ),
                (
                    "hot:request",
                    request_window,
                    tokio::time::timeout(
                        purge_timeout,
                        request_queue.purge_old_pending(request_window.as_millis() as u64),
                    )
                    .await,
                ),
                (
                    "hot:response",
                    response_window,
                    tokio::time::timeout(
                        purge_timeout,
                        response_queue.purge_old_pending(response_window.as_millis() as u64),
                    )
                    .await,
                ),
                (
                    "hot:alert",
                    alert_window,
                    tokio::time::timeout(
                        purge_timeout,
                        alert_queue.purge_old_pending(alert_window.as_millis() as u64),
                    )
                    .await,
                ),
                (
                    "hot:email",
                    email_window,
                    tokio::time::timeout(
                        purge_timeout,
                        email_queue.purge_old_pending(email_window.as_millis() as u64),
                    )
                    .await,
                ),
            ] {
                match result {
                    Ok(Ok(purged)) if purged > 0 => {
                        info!(
                            "hot.dev: WORKER purged {} stuck PEL entr{} on {} (window: {}s)",
                            purged,
                            if purged == 1 { "y" } else { "ies" },
                            name,
                            window.as_secs()
                        );
                    }
                    Ok(Ok(_)) => {
                        debug!(
                            "hot.dev: WORKER no stuck PEL entries to purge on {} (window: {}s)",
                            name,
                            window.as_secs()
                        );
                    }
                    Ok(Err(e)) => {
                        warn!(
                            "hot.dev: WORKER purge_old_pending failed for {}: {} (continuing)",
                            name, e
                        );
                    }
                    Err(_) => {
                        warn!(
                            "hot.dev: WORKER purge_old_pending timed out for {} after {}s (continuing)",
                            name,
                            purge_timeout.as_secs()
                        );
                    }
                }
            }
        };

        tokio::select! {
            _ = purge_fut => {}
            _ = hot::signal::shutdown_signal() => {
                info!("hot.dev: WORKER received shutdown signal during PEL purge");
                return Ok(());
            }
        }
    }

    // Clean up stale consumers and trim old stream entries
    debug!("hot.dev: WORKER cleaning up stale consumers and trimming streams");
    {
        use hot::queue::StreamCleanup;
        let cleanup_timeout = std::time::Duration::from_secs(30);
        let queues: Vec<(&str, &dyn StreamCleanup)> = vec![
            ("hot:event", &event_queue),
            ("hot:request", &request_queue),
            ("hot:response", &response_queue),
            ("hot:alert", &alert_queue),
            ("hot:email", &email_queue),
        ];

        let cleanup_fut = async {
            for (name, queue) in &queues {
                match tokio::time::timeout(cleanup_timeout, queue.cleanup_streams()).await {
                    Ok(Ok((consumers, trimmed))) => {
                        if consumers > 0 || trimmed > 0 {
                            info!(
                                "hot.dev: WORKER stream cleanup on {}: removed {} stale consumers, trimmed {} entries",
                                name, consumers, trimmed
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        warn!("hot.dev: WORKER stream cleanup failed for {}: {}", name, e);
                    }
                    Err(_) => {
                        warn!(
                            "hot.dev: WORKER stream cleanup timed out for {} after {}s",
                            name,
                            cleanup_timeout.as_secs()
                        );
                    }
                }
            }
        };

        tokio::select! {
            _ = cleanup_fut => {}
            _ = hot::signal::shutdown_signal() => {
                info!("hot.dev: WORKER received shutdown signal during stream cleanup");
                return Ok(());
            }
        }
    }

    let notification_senders = Arc::new(NotificationSenders::from_conf(&worker_conf));

    // A setting retention refuses leaves calls piling up with nothing else to
    // show for it, so say so now, not only at the next daily maintenance.
    if let Err(problem) = hot::db::call_retention_setting(&worker_conf) {
        error!("hot.dev: WORKER {}", problem);
    }

    // In local dev, run call retention cleanup on startup (runs in background so it
    // doesn't block worker startup — the delete batches yield between iterations).
    if hot::env::is_local_dev()
        && let Some(ref db) = db
    {
        let cleanup_db = db.clone();
        let cleanup_conf = worker_conf.clone();
        tokio::spawn(async move {
            let days = hot::db::get_local_call_retention_days(&cleanup_conf);
            if days >= 0 {
                match hot::db::call::Call::apply_local_retention(&cleanup_db, days, 10_000).await {
                    Ok(removed) if removed.calls > 0 || removed.blob_refs > 0 => {
                        info!(
                            "hot.dev: WORKER startup call retention cleanup deleted {} rows and deactivated {} call blob ref(s) (>{} days)",
                            removed.calls, removed.blob_refs, days
                        );
                    }
                    Ok(_) => {}
                    Err(e) => {
                        error!(
                            "hot.dev: WORKER startup call retention cleanup failed: {}",
                            e
                        );
                    }
                }
            }
            if let hot::db::DatabasePool::Sqlite(pool) = cleanup_db.as_ref() {
                match hot::db::sqlite::run_maintenance(pool, &cleanup_conf).await {
                    Ok(stats) if stats.wal_checkpointed_pages > 0 => {
                        info!(
                            "hot.dev: WORKER startup sqlite maintenance checkpointed {} WAL page(s)",
                            stats.wal_checkpointed_pages
                        );
                    }
                    Ok(_) => {}
                    Err(e) => {
                        error!("hot.dev: WORKER startup sqlite maintenance failed: {}", e);
                    }
                }
            }
        });
    }

    let configured_max_blocking_executions =
        worker_conf.get_int_or_default("worker.max-blocking-executions", -1);
    let max_blocking_executions =
        blocking_execution_capacity(worker_count, configured_max_blocking_executions);
    let blocking_execution_slots = Arc::new(Semaphore::new(max_blocking_executions));
    hot::execution_watchdog::events().configure(max_blocking_executions);
    let crash_quarantine = CrashQuarantine::default();

    info!(
        "hot.dev: WORKER starting with {} concurrent workers (execution_slots={}, requested={}, cpu_limit={}, memory_limit={:?}, memory_limit_mb={:?}, explicit_vm_concurrency={}, shared_process={})",
        worker_count,
        vm_budget.slots,
        vm_budget.requested,
        vm_budget.cpu_limit,
        vm_budget.memory_limit,
        vm_budget.memory_limit_mb,
        vm_budget.explicit,
        vm_budget.shared_process,
    );
    info!(
        max_blocking_executions,
        configured_max = configured_max_blocking_executions,
        "hot.dev: WORKER bounded blocking VM executions"
    );

    // Create shared bytecode cache for all workers (in-memory LRU cache)
    // This allows workers to share cached bytecode in memory, avoiding disk I/O
    let shared_cache =
        Arc::new(hot::lang::cache::bytecode_cache::BytecodeCache::default_location());
    debug!("hot.dev: WORKER initialized shared bytecode cache");

    // Create shared build path cache for all workers
    // This maps build_id -> extracted directory path for deployed builds
    let build_path_cache = Arc::new(BuildPathCache::new());
    debug!("hot.dev: WORKER initialized build path cache");

    // Create shutdown coordinator for graceful shutdown
    // Config: hot.worker.shutdown-timeout / HOT_WORKER_SHUTDOWN_TIMEOUT (default 60s)
    let shutdown_timeout_secs = worker_conf.get_int_or_default(
        "worker.shutdown-timeout",
        DEFAULT_SHUTDOWN_TIMEOUT_SECONDS as i64,
    );
    let shutdown_timeout = if shutdown_timeout_secs > 0 {
        shutdown_timeout_secs as u64
    } else {
        DEFAULT_SHUTDOWN_TIMEOUT_SECONDS
    };
    let shutdown_coordinator = Arc::new(ShutdownCoordinator::new(shutdown_timeout));
    debug!(
        "hot.dev: WORKER graceful shutdown enabled (timeout: {}s)",
        shutdown_timeout
    );

    // Channel to signal workers to shutdown
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    // Republish events parked while their environment or project was inactive.
    // The coordinator pool already runs under the Queue operation.
    if let Some(parked_db) = db.clone() {
        let parked_queue = event_queue.clone();
        let mut parked_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(std::time::Duration::from_secs(30));
            loop {
                tokio::select! {
                    changed = parked_shutdown.changed() => {
                        if changed.is_err() || *parked_shutdown.borrow() { break; }
                    }
                    _ = ticks.tick() => {
                        if let Err(error) = replay_parked_events(&parked_db, &parked_queue).await {
                            warn!(%error, "Could not replay parked events; retrying on the next tick");
                        }
                    }
                }
            }
        });
    }

    if let Some(cancel_db) = db.clone() {
        let coordinator = Arc::clone(&shutdown_coordinator);
        let mut cancel_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = watch_cancel_requests(&cancel_db, &coordinator) => {}
                _ = cancel_shutdown.wait_for(|stopping| *stopping) => {}
            }
        });
    }

    if let Some(ref db_pool) = db
        && worker_conf.get_bool_or_default("worker.startup-runtime-repair", true)
    {
        let startup_db = db_pool.clone();
        let startup_worker_conf = worker_conf.clone();
        let startup_build_path_cache = build_path_cache.clone();
        let startup_shutdown_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            startup_repair_and_warm_bundle_runtimes(
                &startup_db,
                &startup_worker_conf,
                &startup_build_path_cache,
                startup_shutdown_rx,
            )
            .await;
        });
    }

    // Remove extracted bundles no deployment needs, at startup and then
    // periodically. Each redeploy adds one, and a long-lived worker would
    // otherwise fill the disk with them.
    if let Some(eviction_db) = db.clone() {
        let eviction_cache = build_path_cache.clone();
        let mut eviction_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(hot::bundle_extractions::EVICTION_INTERVAL);
            loop {
                tokio::select! {
                    changed = eviction_shutdown.changed() => {
                        if changed.is_err() || *eviction_shutdown.borrow() { break; }
                    }
                    _ = ticks.tick() => {
                        eviction_cache.evict_unneeded_extractions(&eviction_db).await;
                    }
                }
            }
        });
    }

    // Spawn a single per-process janitor task that performs two periodic
    // maintenance jobs against all queues:
    //
    //   1. Every tick: reclaim_orphans (XAUTOCLAIM) — picks up entries
    //      delivered to a now-dead consumer that are past ORPHAN_IDLE_MS.
    //   2. Every CLEANUP_EVERY_N_TICKS: cleanup_streams — reaps stale
    //      consumers (XGROUP DELCONSUMER) and trims old entries (XTRIM).
    //
    // This replaces the old per-worker, per-call autoclaim that ran on every
    // dequeue thread (N_threads × N_queues background scans every 30s); one
    // task here serves the whole process. The cleanup_streams piece closes a
    // gap where stale UUID-named consumers from previous deploys would only
    // be reaped by the daily scheduler maintenance run (and even then, only
    // for hot:event and hot:task — see the queue_cleanup handler below).
    //
    // Tick interval rationale: 60s aligns with ORPHAN_IDLE_MS=60s. Polling
    // faster would do guaranteed-empty XAUTOCLAIM calls (an entry can't
    // possibly have crossed the idle threshold in less than ORPHAN_IDLE_MS).
    // Worst-case orphan recovery latency = ORPHAN_IDLE_MS + interval = 120s,
    // which is well under any user-visible threshold.
    let claimer_request_queue = Arc::new(
        request_queue
            .clone()
            .with_consumer_name(admin_request_name.clone()),
    );
    let claimer_event_queue = Arc::new(
        event_queue
            .clone()
            .with_consumer_name(admin_event_name.clone()),
    );
    let claimer_alert_queue = Arc::new(
        alert_queue
            .clone()
            .with_read_batch_size(1)
            .with_consumer_name(admin_alert_name.clone()),
    );
    let claimer_email_queue = Arc::new(
        email_queue
            .clone()
            .with_read_batch_size(1)
            .with_consumer_name(admin_email_name.clone()),
    );

    let mut janitor_handle: Option<tokio::task::JoinHandle<()>> = None;
    if matches!(queue_type, QueueType::Redis) {
        use hot::queue::StreamCleanup;
        let event_q = event_queue
            .clone()
            .with_consumer_name(admin_event_name.clone());
        let request_q = request_queue
            .clone()
            .with_consumer_name(admin_request_name.clone());
        let response_q = response_queue
            .clone()
            .with_consumer_name(admin_response_name.clone());
        let alert_q = alert_queue
            .clone()
            .with_consumer_name(admin_alert_name.clone());
        let email_q = email_queue
            .clone()
            .with_consumer_name(admin_email_name.clone());
        let live_event_q = Arc::clone(&claimer_event_queue);
        let live_request_q = Arc::clone(&claimer_request_queue);
        let live_alert_q = Arc::clone(&claimer_alert_queue);
        let live_email_q = Arc::clone(&claimer_email_queue);
        let mut janitor_shutdown_rx = shutdown_rx.clone();
        janitor_handle = Some(tokio::spawn(async move {
            const TICK: std::time::Duration = std::time::Duration::from_secs(60);
            const CLEANUP_EVERY_N_TICKS: u64 = 5;
            let mut tick: u64 = 0;
            loop {
                tokio::select! {
                    biased;
                    changed = janitor_shutdown_rx.changed() => {
                        if changed.is_err() || *janitor_shutdown_rx.borrow() {
                            debug!("hot.dev: WORKER janitor shutting down");
                            break;
                        }
                    }
                    _ = tokio::time::sleep(TICK) => {
                        if *janitor_shutdown_rx.borrow() {
                            debug!("hot.dev: WORKER janitor shutting down");
                            break;
                        }
                        tick = tick.wrapping_add(1);
                        let queues: [(&str, &dyn StreamCleanup, Option<&ProcessingQueue<Message>>); 5] = [
                            ("hot:event", &event_q, Some(live_event_q.as_ref())),
                            ("hot:request", &request_q, Some(live_request_q.as_ref())),
                            ("hot:response", &response_q, None),
                            ("hot:alert", &alert_q, Some(live_alert_q.as_ref())),
                            ("hot:email", &email_q, Some(live_email_q.as_ref())),
                        ];

                        // Phase 1: reclaim orphaned PEL entries across all 5
                        // queues concurrently, waking the live claimer's own-PEL
                        // check immediately whenever orphans are reclaimed.
                        join_all(queues.iter().map(|(name, q, live)| async move {
                            match q.reclaim_orphans().await {
                                Ok(0) => {}
                                Ok(n) => {
                                    if let Some(live_q) = live {
                                        live_q.mark_own_pending_dirty();
                                    }
                                    info!(
                                        "hot.dev: WORKER janitor reclaimed {} orphaned messages on {}",
                                        n, name
                                    );
                                }
                                Err(e) => {
                                    debug!(
                                        "hot.dev: WORKER janitor reclaim failed on {}: {}",
                                        name, e
                                    );
                                }
                            }
                        }))
                        .await;

                        // Phase 2: reap stale consumers + trim streams
                        // (every CLEANUP_EVERY_N_TICKS).
                        if !*janitor_shutdown_rx.borrow()
                            && tick.is_multiple_of(CLEANUP_EVERY_N_TICKS)
                        {
                            join_all(queues.iter().map(|(name, q, _)| async move {
                                match q.cleanup_streams().await {
                                    Ok((0, 0)) => {}
                                    Ok((consumers, trimmed)) => {
                                        info!(
                                            "hot.dev: WORKER janitor cleanup on {}: removed {} stale consumers, trimmed {} entries",
                                            name, consumers, trimmed
                                        );
                                    }
                                    Err(e) => {
                                        debug!(
                                            "hot.dev: WORKER janitor cleanup failed on {}: {}",
                                            name, e
                                        );
                                    }
                                }
                            }))
                            .await;
                        }
                    }
                }
            }
        }));
    } else if matches!(queue_type, QueueType::Sqlite) {
        let event_q = event_queue.clone();
        let other_queues = [
            ("hot:request", request_queue.clone()),
            ("hot:response", response_queue.clone()),
            ("hot:alert", alert_queue.clone()),
            ("hot:email", email_queue.clone()),
        ];
        let janitor_db = db.clone();
        let mut janitor_shutdown_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            const TICK: std::time::Duration = std::time::Duration::from_secs(60);
            loop {
                tokio::select! {
                    biased;
                    changed = janitor_shutdown_rx.changed() => {
                        if changed.is_err() || *janitor_shutdown_rx.borrow() {
                            debug!("hot.dev: WORKER SQLite queue janitor shutting down");
                            break;
                        }
                    }
                    _ = tokio::time::sleep(TICK) => {
                        let settle = |recovery: &hot::queue::OrphanRecovery| {
                            let requeued = recovery.requeued_messages.clone();
                            let dead_lettered = recovery.dead_lettered_messages.clone();
                            let janitor_db = janitor_db.clone();
                            async move {
                                if let Some(ref db) = janitor_db {
                                    reconcile_orphaned_event_runs(
                                        db,
                                        &requeued,
                                        "Worker lease expired during event processing - event will be retried",
                                        OrphanedEvents::Requeued,
                                    )
                                    .await;
                                    reconcile_orphaned_event_runs(
                                        db,
                                        &dead_lettered,
                                        CRASHED_EVENT_DEAD_LETTERED,
                                        OrphanedEvents::DeadLettered,
                                    )
                                    .await;
                                }
                            }
                        };
                        match event_q.recover_orphaned_items_then(settle).await {
                            Ok(recovery) => {
                                if recovery.total_count() > 0 {
                                    info!(
                                        "hot.dev: WORKER SQLite janitor handled {} orphaned message(s) on hot:event",
                                        recovery.total_count()
                                    );
                                }
                            }
                            Err(error) => debug!(
                                "hot.dev: WORKER SQLite janitor recovery failed on hot:event: {}",
                                error
                            ),
                        }

                        for (name, queue) in &other_queues {
                            match queue.recover_orphaned_items().await {
                                Ok(0) => {}
                                Ok(count) => info!(
                                    "hot.dev: WORKER SQLite janitor handled {} orphaned message(s) on {}",
                                    count, name
                                ),
                                Err(error) => debug!(
                                    "hot.dev: WORKER SQLite janitor recovery failed on {}: {}",
                                    name, error
                                ),
                            }
                        }
                    }
                }
            }
        });
    }

    // Spawn one claimer per queue. Each claimer blocks on exactly one Redis
    // stream key (cluster-safe) and hands off at most one claimed lease at a
    // time into this bounded channel. Executors below provide the VM/run
    // concurrency bound.
    let claimer_count = worker_queue_claimer_count(db.is_some());
    let handoff_capacity = worker_handoff_capacity(worker_count);
    let redis_blocking_claim_connections = if matches!(queue_type, QueueType::Redis) {
        claimer_count
    } else {
        0
    };
    info!(
        "hot.dev: WORKER queue claimers enabled (claimers={}, executors={}, handoff_capacity={}, redis_blocking_claim_connections={})",
        claimer_count, worker_count, handoff_capacity, redis_blocking_claim_connections,
    );
    let (request_claimed_tx, request_claimed_rx) =
        mpsc::channel::<ClaimedWorkerQueue>(worker_handoff_capacity(1));
    let request_claimed_rx = Arc::new(Mutex::new(request_claimed_rx));
    let (event_claimed_tx, event_claimed_rx) =
        mpsc::channel::<ClaimedWorkerQueue>(handoff_capacity);
    let event_claimed_rx = Arc::new(Mutex::new(event_claimed_rx));
    let (notification_claimed_tx, notification_claimed_rx) =
        mpsc::channel::<ClaimedWorkerQueue>(worker_handoff_capacity(1));
    let notification_claimed_rx = Arc::new(Mutex::new(notification_claimed_rx));
    let mut worker_handles = Vec::new();
    // These queues reclaim at the configured orphan idle, unraised.
    let request_watch = DeliveryWatch::new(
        "hot:request",
        queue_orphan_idle_ms,
        UNBOUNDED_DELIVERY_KEEPALIVE_CAP,
    );
    let alert_watch = DeliveryWatch::new(
        "hot:alert",
        queue_orphan_idle_ms,
        UNBOUNDED_DELIVERY_KEEPALIVE_CAP,
    );
    let email_watch = DeliveryWatch::new("hot:email", queue_orphan_idle_ms, EMAIL_KEEPALIVE_CAP);
    let running_event_deliveries = RunningDeliveries::default();

    let request_free_slots = Arc::new(Semaphore::new(1));
    let event_free_slots = Arc::new(Semaphore::new(worker_count.max(1)));

    worker_handles.push(spawn_worker_queue_claimer_with_slots(
        "hot:request",
        Arc::clone(&claimer_request_queue),
        request_claimed_tx.clone(),
        shutdown_rx.clone(),
        ClaimedWorkerQueue::Request,
        queue_metrics_enabled,
        None,
        Some(Arc::clone(&request_free_slots)),
        None,
    ));
    worker_handles.push(spawn_worker_queue_claimer_with_slots(
        "hot:event",
        Arc::clone(&claimer_event_queue),
        event_claimed_tx.clone(),
        shutdown_rx.clone(),
        ClaimedWorkerQueue::Event,
        queue_metrics_enabled,
        // The event's held runs, as when an executor's delivery is
        // dead-lettered.
        db.clone().map(|db| -> ClaimDeadLetterSettler {
            Arc::new(move |message| {
                let db = Arc::clone(&db);
                Box::pin(
                    async move { settle_dead_lettered_event_runs(&db, message.payload()).await },
                )
            })
        }),
        Some(Arc::clone(&event_free_slots)),
        Some(run_slots.clone()),
    ));
    if db.is_some() {
        worker_handles.push(spawn_worker_queue_claimer_with_slots(
            "hot:alert",
            Arc::clone(&claimer_alert_queue),
            notification_claimed_tx.clone(),
            shutdown_rx.clone(),
            ClaimedWorkerQueue::Alert,
            queue_metrics_enabled,
            None,
            None,
            None,
        ));
        worker_handles.push(spawn_worker_queue_claimer_with_slots(
            "hot:email",
            Arc::clone(&claimer_email_queue),
            notification_claimed_tx.clone(),
            shutdown_rx.clone(),
            ClaimedWorkerQueue::Email,
            queue_metrics_enabled,
            // The email's row, as `process_email_lease` does. No delivery
            // holds its send claim here.
            db.clone().map(|db| -> ClaimDeadLetterSettler {
                Arc::new(move |message| {
                    let db = Arc::clone(&db);
                    Box::pin(async move {
                        settle_dead_lettered_email(
                            worker_count,
                            &db,
                            message.decode::<Message>(),
                            false,
                        )
                        .await
                    })
                })
            }),
            None,
            None,
        ));
    }
    drop(request_claimed_tx);
    drop(event_claimed_tx);
    drop(notification_claimed_tx);

    if let Some(db_for_notifications) = db.clone() {
        let notification_rx = notification_claimed_rx.clone();
        let notification_senders_ref = Arc::clone(&notification_senders);
        let notification_shutdown_rx = shutdown_rx.clone();
        let alert_watch = alert_watch.clone();
        let email_watch = email_watch.clone();
        let handle: JoinHandle<Result<(), Box<dyn std::error::Error + Send + Sync>>> = tokio::spawn(
            async move {
                let worker_id = worker_count;
                debug!("hot.dev: WORKER notification executor started");

                loop {
                    let claimed_queue = {
                        let mut claimed_rx = notification_rx.lock().await;
                        claimed_rx.recv().await
                    };

                    let Some(claimed_queue) = claimed_queue else {
                        debug!("hot.dev: WORKER notification executor stopping");
                        break;
                    };

                    if *notification_shutdown_rx.borrow() {
                        // As the event executors do: hand it back, and keep
                        // receiving until the claimers are gone.
                        hand_back_lease_on_shutdown(
                            "notification executor",
                            claimed_queue.into_lease(),
                        )
                        .await;
                        continue;
                    }

                    // A panic stays in the delivery (see `contain_delivery_panic`).
                    let delivery = async {
                        match claimed_queue {
                            ClaimedWorkerQueue::Alert(lease) => {
                                let db = db_for_notifications.clone();
                                let senders = Arc::clone(&notification_senders_ref);
                                let watched = alert_watch.begin(&lease);
                                let result = lease
                                    .process(|message| async move {
                                        process_alert_delivery_message(
                                            worker_id, db, senders, message,
                                        )
                                        .await
                                    })
                                    .await;
                                watched.end(&result);
                                if let Err(e) = result {
                                    tracing::debug!(
                                        "hot.dev: WORKER notification alert queue error: {}",
                                        e
                                    );
                                }
                            }
                            ClaimedWorkerQueue::Email(lease) => {
                                let db = db_for_notifications.clone();
                                let senders = Arc::clone(&notification_senders_ref);
                                // Kept alive for the send. A failed send
                                // is a delayed requeue, which any worker
                                // promotes: no retry of it stays pending.
                                let _watched = email_watch.begin(&lease);
                                process_email_lease(worker_id, db, senders, lease).await;
                            }
                            other => {
                                drop(other);
                                tracing::warn!(
                                    "hot.dev: WORKER notification executor received non-notification lease"
                                );
                            }
                        }
                    };
                    contain_delivery_panic("notification executor", delivery).await;
                }

                Ok(())
            },
        );
        worker_handles.push(handle);
    }

    {
        let request_rx = request_claimed_rx.clone();
        let request_shutdown_rx = shutdown_rx.clone();
        let request_free_slots = Arc::clone(&request_free_slots);
        let response_queue_for_requests = response_queue
            .clone()
            .with_consumer_name(admin_response_name.clone());
        let request_watch = request_watch.clone();
        let handle: JoinHandle<Result<(), Box<dyn std::error::Error + Send + Sync>>> = tokio::spawn(
            async move {
                let worker_id = 0usize;
                debug!("hot.dev: WORKER request executor started");

                loop {
                    let claimed_queue = {
                        let mut claimed_rx = request_rx.lock().await;
                        claimed_rx.recv().await
                    };

                    let Some(claimed_queue) = claimed_queue else {
                        debug!("hot.dev: WORKER request executor stopping");
                        break;
                    };
                    let _executor_slot = ExecutorSlotGuard(Arc::clone(&request_free_slots));

                    if *request_shutdown_rx.borrow() {
                        // As the event executors do: hand it back, and keep
                        // receiving until the claimer is gone.
                        hand_back_lease_on_shutdown("request executor", claimed_queue.into_lease())
                            .await;
                        continue;
                    }

                    let ClaimedWorkerQueue::Request(lease) = claimed_queue else {
                        tracing::warn!(
                            "hot.dev: WORKER request executor received non-request lease"
                        );
                        continue;
                    };

                    let response_queue = response_queue_for_requests.clone();
                    // A panic stays in the delivery (see `contain_delivery_panic`).
                    let delivery = async {
                        let watched = request_watch.begin(&lease);
                        let result = lease
                        .process(|message| async move {
                            let msg_type = message.head.get_str("__type");
                            match msg_type.as_str() {
                                "RequestMessage" => {
                                    let request_msg: RequestMessage = message.try_into().map_err(
                                        |e| {
                                            Box::new(std::io::Error::other(e))
                                                as Box<dyn std::error::Error + Send + Sync>
                                        },
                                    )?;

                                    debug!(
                                        "hot.dev: WORKER {} received request from hot:request queue: id={} head={:?} body={}",
                                        worker_id,
                                        request_msg.id,
                                        request_msg.head,
                                        request_msg.body.to_string()
                                    );

                                    let response_msg = ResponseMessage {
                                        id: request_msg.id,
                                        head: request_msg.head.clone(),
                                        body: request_msg.body.clone(),
                                    };

                                    let response_message: Message = response_msg.into();
                                    response_queue.enqueue(response_message).await.map_err(|e| {
                                        let error_msg =
                                            format!("Failed to send response message: {}", e);
                                        warn!("hot.dev: WORKER {} {}", worker_id, error_msg);
                                        Box::new(std::io::Error::other(error_msg))
                                            as Box<dyn std::error::Error + Send + Sync>
                                    })?;

                                    debug!(
                                        "hot.dev: WORKER {} sent response to hot:response queue",
                                        worker_id
                                    );
                                }
                                _ => {
                                    warn!(
                                        "hot.dev: WORKER {} received unknown message type '{}' on request queue",
                                        worker_id, msg_type
                                    );
                                }
                            }

                            Ok(()) as Result<(), Box<dyn std::error::Error + Send + Sync>>
                        })
                        .await;
                        watched.end(&result);
                        if let Err(e) = result {
                            warn!(
                                "hot.dev: WORKER {} error processing request message: {}",
                                worker_id, e
                            );
                        }
                    };
                    contain_delivery_panic("request executor", delivery).await;
                }

                Ok(())
            },
        );
        worker_handles.push(handle);
    }

    // Spawn bounded event executor tasks. Queue consumers live in the claimers
    // above; these handles are only for event execution plus enqueue/admin
    // maintenance paths.
    for worker_id in 0..worker_count {
        let request_queue_clone = request_queue
            .clone()
            .with_consumer_name(admin_request_name.clone());
        let response_queue_clone = response_queue
            .clone()
            .with_consumer_name(admin_response_name.clone());
        let event_queue_clone = event_queue
            .clone()
            .with_consumer_name(admin_event_name.clone());
        let alert_queue_clone = alert_queue
            .clone()
            .with_consumer_name(admin_alert_name.clone());
        let email_queue_clone = email_queue
            .clone()
            .with_consumer_name(admin_email_name.clone());
        let claimed_rx_clone = event_claimed_rx.clone();
        let event_free_slots_clone = Arc::clone(&event_free_slots);
        let db_clone = db.clone();
        let blob_store_clone = blob_store.clone();
        let worker_conf_clone = worker_conf.clone();
        let notification_senders_clone = Arc::clone(&notification_senders);
        let emitter_clone = emitter.clone();
        let event_publisher_clone = event_publisher.clone();
        let encryption_clone = encryption.clone();
        let cache_clone = shared_cache.clone();
        let build_path_cache_clone = build_path_cache.clone();
        let shutdown_coordinator_clone = shutdown_coordinator.clone();
        let shutdown_rx_clone = shutdown_rx.clone();
        let dev_context_storage_clone = dev_context_storage.clone();
        let stream_publisher_clone = stream_publisher.clone();
        let task_queue_clone = task_queue.clone();
        let execution_services_clone = execution_services.clone();
        let blocking_execution_slots_clone = blocking_execution_slots.clone();
        let crash_quarantine_clone = crash_quarantine.clone();
        let running_event_deliveries_clone = running_event_deliveries.clone();
        let alert_watch_clone = alert_watch.clone();
        let email_watch_clone = email_watch.clone();
        // Per-worker captures of the admin consumer names so the daily
        // queue_cleanup handler (built inside the worker spawn) can pin its
        // queue handles to w0's identity. See comment on `admin_*_name`
        // declarations above for the rationale.
        let admin_event_name_for_worker = admin_event_name.clone();
        let admin_request_name_for_worker = admin_request_name.clone();
        let admin_response_name_for_worker = admin_response_name.clone();
        let admin_alert_name_for_worker = admin_alert_name.clone();
        let admin_email_name_for_worker = admin_email_name.clone();

        let handle: JoinHandle<Result<(), Box<dyn std::error::Error + Send + Sync>>> = tokio::spawn(
            async move {
                debug!("hot.dev: WORKER {} started", worker_id);

                loop {
                    let claimed_queue = {
                        let mut claimed_rx = claimed_rx_clone.lock().await;
                        claimed_rx.recv().await
                    };

                    let Some(claimed_queue) = claimed_queue else {
                        debug!("hot.dev: WORKER {} executor stopping", worker_id);
                        break;
                    };
                    let _executor_slot = ExecutorSlotGuard(Arc::clone(&event_free_slots_clone));

                    if *shutdown_rx_clone.borrow() {
                        // Claimed but not started: another worker gets it
                        // now. Keep receiving until the claimers are gone, so
                        // nothing they handed off stays behind in the channel.
                        hand_back_lease_on_shutdown(
                            &format!("{worker_id} executor"),
                            claimed_queue.into_lease(),
                        )
                        .await;
                        continue;
                    }

                    // A panic stays in the delivery (see `contain_delivery_panic`).
                    let delivery = async {
                        match claimed_queue {
                            ClaimedWorkerQueue::Request(lease) => {
                                drop(lease);
                                tracing::warn!(
                                    "hot.dev: WORKER {} event executor received request lease",
                                    worker_id
                                );
                            }
                            ClaimedWorkerQueue::Event(lease) => {
                                let mut queue_lease_timing = lease.timing();
                                let queue_backend = match &lease {
                                    ProcessingQueueLease::Memory(_) => "memory",
                                    ProcessingQueueLease::Sqlite(_) => "sqlite",
                                    ProcessingQueueLease::Redis(_) => "redis",
                                };
                                let sole_delivery_marker = lease.sole_delivery_marker();
                                let prior_delivery_attempts = lease.prior_attempts();
                                let last_delivery_attempt = event_last_delivery_attempt(
                                    prior_delivery_attempts,
                                    lease.last_attempt(),
                                );
                                // Keep this delivery's PEL idle clock refreshed while
                                // (possibly many) handlers execute serially, so orphan
                                // reclaim never duplicates a live multi-handler event.
                                // The guard aborts the touch task on every exit path
                                // (ACK, error, panic); see spawn_event_lease_keepalive.
                                let mut _keepalive_guard = spawn_event_lease_keepalive(
                                    &lease,
                                    event_orphan_idle_ms,
                                    worker_id,
                                );
                                // The claim fence's verdict, for the delivery's
                                // runs to stop on (see `ClaimFence`).
                                let claim =
                                    _keepalive_guard.as_ref().map(EventKeepaliveGuard::claim);
                                let redis_delivery_id = _keepalive_guard
                                    .as_ref()
                                    .map(|guard| guard.delivery_id.clone());
                                let delivery_settling =
                                    _keepalive_guard.as_ref().map(EventKeepaliveGuard::settling);
                                // The delivery waited for this executor with no
                                // keepalive: start it only once the first touch
                                // says it is still this worker's to run.
                                if let Some(guard) = _keepalive_guard.as_mut() {
                                    match pickup_verdict(guard.pickup_touch().await) {
                                        PickupVerdict::Run => {}
                                        PickupVerdict::RunAsRedelivery => {
                                            queue_lease_timing.redelivered = true;
                                        }
                                        PickupVerdict::Drop(why) => {
                                            warn!(
                                                "hot.dev: WORKER {} drops its stale copy of event delivery {} unstarted: {}",
                                                worker_id, guard.delivery_id, why
                                            );
                                            // Another worker has it now, so it is
                                            // no longer this worker's own retry:
                                            // if it comes back here, it comes back
                                            // as a recovered delivery.
                                            crash_quarantine_clone
                                                .forget_own_retry(&guard.delivery_id);
                                            // Dropping a Redis lease settles
                                            // nothing and counts no attempt.
                                            drop(lease);
                                            return;
                                        }
                                    }
                                }
                                // A delivery its stopped worker left runs alone
                                // (see `CrashQuarantine`); this worker's own
                                // retry of a failed delivery does not.
                                let recovered_delivery = crash_quarantine_clone
                                    .recovers(lease.recovered(), redis_delivery_id.as_deref());
                                // Listed as running from here to the end of
                                // its processing, for a drain timeout (see
                                // `hands_back_interrupted`).
                                let _running = redis_delivery_id
                                    .as_deref()
                                    .map(|id| running_event_deliveries_clone.enter(id));
                                // Process ONE event message (atomic operation)
                                match lease.process(settling_delivery(delivery_settling, |message| {
                                let db_ref = db_clone.clone();
                                let blob_store_ref = blob_store_clone.clone();
                                let worker_conf_ref = worker_conf_clone.clone();
                                let _emitter_ref = emitter_clone.clone();
                                let _event_publisher_ref = event_publisher_clone.clone();
                                let encryption_ref = encryption_clone.clone();
                                let cache_ref = cache_clone.clone();
                                let build_path_cache_ref = build_path_cache_clone.clone();
                                let shutdown_coord_ref = shutdown_coordinator_clone.clone();
                                let dev_context_storage_ref = dev_context_storage_clone.clone();
                                let stream_publisher_ref = stream_publisher_clone.clone();
                                let task_queue_ref = task_queue_clone.clone();
                                let claim_ref = claim.clone();
                                let execution_services_ref = execution_services_clone.clone();
                                let blocking_execution_slots_ref = blocking_execution_slots_clone.clone();
                                let crash_quarantine_ref = crash_quarantine_clone.clone();
                                // Daily queue_cleanup admin handles. Each is pinned to w0's
                                // stable consumer name so any XAUTOCLAIM done by
                                // cleanup_stale_consumers (when draining a stale consumer that
                                // still has PEL) lands in w0's PEL — drained by the live worker.
                                // Without the pin, RedisStreamQueue::clone regenerates a UUID
                                // consumer name and reclaimed entries become unreachable.
                                // Note: hot:task is intentionally NOT in the cleanup list here;
                                // hot_task_worker's janitor owns that queue.
                                let event_queue_ref = event_queue_clone
                                    .clone()
                                    .with_consumer_name(admin_event_name_for_worker.clone());
                                let request_queue_ref = request_queue_clone
                                    .clone()
                                    .with_consumer_name(admin_request_name_for_worker.clone());
                                let response_queue_ref = response_queue_clone
                                    .clone()
                                    .with_consumer_name(admin_response_name_for_worker.clone());
                                let alert_queue_ref = alert_queue_clone
                                    .clone()
                                    .with_consumer_name(admin_alert_name_for_worker.clone());
                                let email_queue_ref = email_queue_clone
                                    .clone()
                                    .with_consumer_name(admin_email_name_for_worker.clone());
                                async move {
                                    let _quarantine_pass = crash_quarantine_ref
                                        .enter(recovered_delivery, sole_delivery_marker.as_ref(), worker_id)
                                        .await;
                                    // Check message type and process accordingly
                                    let msg_type = message.head.get_str("__type");

                                    match msg_type.as_str() {
                                        "EventMessage" => {
                                            // TIMING: Start timing from dequeue
                                            let event_dequeue_time = std::time::Instant::now();
                                            let executor_started_at = chrono::Utc::now();

                                            // Convert to EventMessage and process
                                            let event_message: EventMessage = message.try_into()
                                                .map_err(|e| Box::new(std::io::Error::other(e)) as Box<dyn std::error::Error + Send + Sync>)?;
                                            let received_event_type =
                                                event_message.body.event.event_type.clone();

                                            // Log the received event message (keep run_id/event_id/fn visible, hide event_data)
                                            debug!("hot.dev: WORKER {} received event: id={} type={} (event.created_at={})",
                                                worker_id,
                                                event_message.id,
                                                event_message.body.event.event_type,
                                                event_message.body.event.event_time);

                                            // Process the event with multi-project support
                                            // Uses `once: true` metadata to determine which handlers run once vs all
                                            if let Some(ref db) = db_ref {
                                                let env_id = event_message.body.event.env_id;
                                                let infra_retry_backoff_ms = worker_conf_ref
                                                    .get_int_or_default(
                                                        "queue.infra-retry-backoff-ms",
                                                        1_000,
                                                    )
                                                    .max(0) as u64;

                                                debug!("TIMING: event {} dequeued, starting processing", event_message.id);

                                                let mut event_message = match
                                                    hydrate_event_message_from_db(
                                                        worker_id,
                                                        db,
                                                        blob_store_ref.as_ref(),
                                                        event_message,
                                                        infra_retry_backoff_ms,
                                                    )
                                                    .await {
                                                        Ok(message) => message,
                                                        Err(error) if error.downcast_ref::<ParkedEvent>().is_some() => return Ok(()),
                                                        Err(error) => return Err(error),
                                                    };
                                                let hydrated_at = chrono::Utc::now();
                                                let scoped_db = Arc::new(db.with_scope(DatabaseScope::Environment {
                                                    org_id: event_message.body.execution_context.org_id.ok_or_else(|| worker_error("Hydrated event has no org scope"))?,
                                                    env_id: event_message.body.event.env_id,
                                                }));
                                                let db = &scoped_db;
                                                event_message.body.execution_context.queue_timing =
                                                    Some(hot::lang::event::QueueExecutionTiming {
                                                        backend: queue_backend.to_string(),
                                                        enqueued_at: queue_lease_timing.enqueued_at,
                                                        claimed_at: queue_lease_timing.claimed_at,
                                                        queue_wait_us: queue_lease_timing
                                                            .queue_wait
                                                            .as_micros()
                                                            .min(u128::from(u64::MAX))
                                                            as u64,
                                                        redelivered: queue_lease_timing.redelivered,
                                                        handler_dispatched_at: None,
                                                        stages: hot::lang::event::QueueStageTiming {
                                                            prefetch_wait_us: queue_lease_timing
                                                                .buffered
                                                                .map(|buffered| buffered.as_micros().min(u128::from(u64::MAX)) as u64),
                                                            executor_started_at: Some(executor_started_at),
                                                            hydrated_at: Some(hydrated_at),
                                                            ..Default::default()
                                                        },
                                                    });

                                                debug!("TIMING: event {} security check done: {:?}", event_message.id, event_dequeue_time.elapsed());

                                                // Exact build targets bypass the environment
                                                // revision query and use immutable build-scoped
                                                // handler metadata. General events retain
                                                // environment-wide multi-handler routing.
                                                let exact_target_build = exact_target_build(
                                                    &event_message.body.event.event_type,
                                                    event_message.body.execution_context.build_id,
                                                );
                                                let handlers_result = event_handlers_for(
                                                    db,
                                                    &env_id,
                                                    &event_message.body.event.event_type,
                                                    &event_message.body.event.event_data,
                                                    exact_target_build,
                                                )
                                                .await;

                                                match handlers_result {
                                                    Ok((target_build_id, mut all_handlers)) => {
                                                        let found: Vec<Uuid> = all_handlers.iter().map(|handler| handler.event_handler_id).collect();
                                                        // A retry belongs to the handler whose run failed, not to
                                                        // the whole event. If a redeploy removed that handler,
                                                        // nothing is left to retry. When `target_project_id` is
                                                        // set (e.g. two projects expose the same `ns/var` name),
                                                        // also restrict to handlers from that project before
                                                        // `once_handlers[0]` picks a single handler.
                                                        if let Some(retried) = event_message.retried_handler() {
                                                            all_handlers.retain(|handler| handler.function_name() == retried);
                                                            if let Some(target_project_id) = event_message.body.event.target_project_id {
                                                                let mut scoped_handlers = Vec::with_capacity(all_handlers.len());
                                                                for handler in all_handlers {
                                                                    match Build::get_build(db, &handler.build_id).await {
                                                                        Ok(build) if build.project_id == target_project_id => {
                                                                            scoped_handlers.push(handler);
                                                                        }
                                                                        Ok(_) => {}
                                                                        Err(e) => {
                                                                            let err_msg = format!(
                                                                                "Failed to load build {} while scoping retried handler: {}",
                                                                                handler.build_id, e
                                                                            );
                                                                            error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                            return Err(worker_infrastructure_retry_error(
                                                                                err_msg,
                                                                                infra_retry_backoff_ms,
                                                                            ));
                                                                        }
                                                                    }
                                                                }
                                                                all_handlers = scoped_handlers;
                                                            }
                                                        }
                                                        if all_handlers.is_empty() {
                                                            let err_msg = format!("No event handlers found for event type '{}'", event_message.body.event.event_type);
                                                            if exact_target_build.is_some() {
                                                                // A build-scoped event was published while its deployment
                                                                // was changing. Keep it in the backend retry/DLQ path rather
                                                                // than acknowledging it as permanently unhandled, and back
                                                                // off between its deliveries: back to back they would all
                                                                // fail before the deployment settles.
                                                                warn!("hot.dev: WORKER {} {} (exact build target); the event is delivered again after a backoff unless this was its last attempt", worker_id, err_msg);
                                                                return Err(exact_target_retry_error(err_msg, infra_retry_backoff_ms, prior_delivery_attempts, last_delivery_attempt));
                                                            }
                                                            acknowledge_unhandled_event_if_stable(
                                                                worker_id,
                                                                db,
                                                                &env_id,
                                                                &event_message.body.event.event_type,
                                                                &found,
                                                                err_msg,
                                                                infra_retry_backoff_ms,
                                                            ).await?;
                                                            return Ok(());
                                                        }

                                                        // Step 2: Partition handlers by `once` flag
                                                        let (once_handlers, multi_handlers) = partition_handlers_by_once_flag(all_handlers);

                                                        debug!("hot.dev: WORKER {} found {} once-handler(s) and {} multi-handler(s) for event type '{}'",
                                                            worker_id, once_handlers.len(), multi_handlers.len(), event_message.body.event.event_type);

                                                        // Step 3: Determine which handlers to execute
                                                        // - For once handlers: pick the appropriate one (for hot:call/schedule, route by function)
                                                        // - For multi handlers: execute all of them
                                                        let mut handlers_to_execute: Vec<EventHandler> = Vec::new();

                                                        // Handle `once: true` handlers - pick ONE to execute
                                                        // Track routing info for warning in run.info
                                                        let mut routing_warning: Option<serde_json::Value> = None;

                                                        if !once_handlers.is_empty() {
                                                            // For hot:call and hot:schedule, use function-based routing
                                                            if event_message.body.event.event_type == "hot:call"
                                                                || event_message.body.event.event_type == "hot:schedule"
                                                            {
                                                                if let Some(target_fn) = extract_target_function_from_event(&event_message.body.event.event_data) {
                                                                    debug!("hot.dev: WORKER {} routing {} to build with function '{}'",
                                                                        worker_id, event_message.body.event.event_type, target_fn);

                                                                    // Get target_project_id from event for tie-breaking
                                                                    let target_project_id = event_message.body.event.target_project_id;

                                                                    // Exact build targets were already verified during DB hydration to
                                                                    // belong to this environment/project. Route directly to that build's
                                                                    // once-handler instead of scanning every project/build and reopening
                                                                    // bytecode just to rediscover the authoritative target.
                                                                    if let Some(target_build_id) = target_build_id {
                                                                        if let Some(handler) = once_handlers.iter().find(|h| h.build_id == target_build_id) {
                                                                            handlers_to_execute.push(handler.clone());
                                                                        } else {
                                                                            let err_msg = format!(
                                                                                "Function '{}' targeted build {} but no event handler is registered for that build",
                                                                                target_fn, target_build_id
                                                                            );
                                                                            error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                            return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                                                        }
                                                                    // Legacy events without an immutable build target retain function
                                                                    // discovery and project tie-breaking behavior.
                                                                    } else {
                                                                        match find_build_for_function(db, &env_id, &target_fn, &cache_ref, &worker_conf_ref, (None, target_project_id), &build_path_cache_ref).await {
                                                                        Ok(Some(routing_result)) => {
                                                                            // Find the once handler from that build
                                                                            if let Some(handler) = once_handlers.iter().find(|h| h.build_id == routing_result.build.build_id) {
                                                                                handlers_to_execute.push(handler.clone());

                                                                                // If tie-breaker was used, record warning info
                                                                                if routing_result.tie_breaker_used {
                                                                                    routing_warning = Some(serde_json::json!({
                                                                                        "warning": "route:dup",
                                                                                        "matched_projects": routing_result.matched_project_names,
                                                                                        "selected_project": routing_result.project_name,
                                                                                        "function": target_fn
                                                                                    }));
                                                                                }
                                                                            } else {
                                                                                // Build found but no handler for that build - this shouldn't happen
                                                                                let err_msg = format!(
                                                                                    "Function '{}' found in build {} but no event handler registered for that build",
                                                                                    target_fn, routing_result.build.build_id
                                                                                );
                                                                                error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                                return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                                                            }
                                                                        }
                                                                        Ok(None) => {
                                                                            // A deployment this runtime can't run may have it:
                                                                            // the call waits for its redeploy.
                                                                            if env_awaits_redeploy(db, &env_id).await.map_err(|e| worker_infrastructure_retry_error(e, infra_retry_backoff_ms.max(5_000)))? {
                                                                                return Err(worker_infrastructure_retry_error(
                                                                                    format!("Function '{}' waits for a deployment to be redeployed for this version of Hot", target_fn),
                                                                                    infra_retry_backoff_ms.max(AWAITING_REDEPLOY_BACKOFF_MS),
                                                                                ));
                                                                            }
                                                                            // Function not in any active build — expected during deploy transitions
                                                                            // when previously enqueued events/schedules reference old code
                                                                            let err_msg = format!(
                                                                                "Function '{}' not found in any deployed build. This may be due to cache issues - try redeploying the build.",
                                                                                target_fn
                                                                            );
                                                                            let deploying = should_defer_missing_event_handlers(worker_id, db, &env_id, &event_message.body.event.event_type, &found, infra_retry_backoff_ms).await?;
                                                                            let call_handler = if event_message.body.event.event_type == "hot:call" && !deploying {
                                                                                handler_for_missing_function(db, &once_handlers, target_project_id).await
                                                                                    .map_err(|e| worker_infrastructure_retry_error(e, infra_retry_backoff_ms.max(5_000)))?
                                                                            } else {
                                                                                None
                                                                            };
                                                                            let Some(handler) = call_handler else {
                                                                                warn!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                                return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                                                            };
                                                                            // With no deployment under way the function is gone, and
                                                                            // retrying only makes its caller wait for nothing. The call
                                                                            // handler's run fails resolving it, which records the
                                                                            // failure and publishes run:fail.
                                                                            warn!("hot.dev: WORKER {} {}; failing the call", worker_id, err_msg);
                                                                            handlers_to_execute.push(handler);
                                                                            routing_warning = Some(serde_json::json!({
                                                                                "warning": "route:missing",
                                                                                "function": target_fn
                                                                            }));
                                                                        }
                                                                        Err(e) => {
                                                                            let err_msg = format!(
                                                                                "Failed to route function '{}': {}",
                                                                                target_fn, e
                                                                            );
                                                                            error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                            return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                                                        }
                                                                        }
                                                                    }
                                                                } else {
                                                                    // Can't extract function from event data - fail explicitly
                                                                    let err_msg = format!(
                                                                        "Cannot extract target function from {} event data",
                                                                        event_message.body.event.event_type
                                                                    );
                                                                    error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                    return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                                                }
                                                            } else {
                                                                // For other event types with once handlers, just pick the
                                                                // first one. An exact build target (a schedule created or
                                                                // cancelled from Hot code) loaded only its own build's
                                                                // handlers, so the first is the sender's.
                                                                handlers_to_execute.push(once_handlers[0].clone());
                                                            }
                                                        }

                                                        // Add all multi handlers (no `once` flag)
                                                        handlers_to_execute.extend(multi_handlers);

                                                        if handlers_to_execute.is_empty() {
                                                            let err_msg = format!("No handlers to execute for event type '{}'", event_message.body.event.event_type);
                                                            acknowledge_unhandled_event_if_stable(
                                                                worker_id,
                                                                db,
                                                                &env_id,
                                                                &event_message.body.event.event_type,
                                                                &found,
                                                                err_msg,
                                                                infra_retry_backoff_ms,
                                                            ).await?;
                                                            return Ok(());
                                                        }

                                                        debug!("hot.dev: WORKER {} executing {} handler(s) for event type '{}'",
                                                            worker_id, handlers_to_execute.len(), event_message.body.event.event_type);

                                                        // A redelivered event derives the same handler run ids, so
                                                        // the runs of its earlier deliveries say what is left:
                                                        // handlers that finished don't run again, and runs crash
                                                        // recovery held are reopened before their handlers execute.
                                                        // A first delivery has no earlier runs to read, but the queue
                                                        // can't tell that some messages repeat a delivery.
                                                        let earlier_runs = if queue_lease_timing.redelivered || event_message.may_repeat() {
                                                            hot::db::run::Run::earlier_deliveries(db, &event_message.body.event.event_id).await
                                                                .map_err(|e| worker_infrastructure_retry_error(format!("Cannot read the event's earlier runs: {e}"), infra_retry_backoff_ms.max(5_000)))?
                                                        } else {
                                                            Default::default()
                                                        };
                                                        let mut finished_earlier = 0usize;
                                                        let mut held_runs = Vec::new();

                                                        // Resolve and reserve the entire event fan-out before any
                                                        // handler can execute. Durable IDs prevent infra redelivery
                                                        // from consuming additional monthly run slots.
                                                        let mut admitted_handlers = Vec::new();
                                                        // Handlers of a deployment this runtime can't run.
                                                        let mut awaiting_redeploy = Vec::new();
                                                        for mut event_handler in handlers_to_execute {
                                                            let (mut handler_build, mut handler_project) = Build::get_build_with_project_including_inactive(db, &event_handler.build_id).await
                                                                .map_err(|e| worker_infrastructure_retry_error(format!("Cannot resolve handler build: {e}"), infra_retry_backoff_ms.max(5_000)))?;
                                                            if !handler_build.deployed || !handler_build.active || handler_build.runtime_status != Build::RUNTIME_STATUS_READY {
                                                                // If a deploy superseded a schedule-mutation sender build
                                                                // between handler lookup and admission, fall back to the
                                                                // project's currently deployed active build.
                                                                if exact_target_build.is_some()
                                                                    && is_schedule_mutation_event(&event_message.body.event.event_type)
                                                                {
                                                                    let deployed = Build::get_deployed_build_by_project(db, &handler_build.project_id)
                                                                        .await
                                                                        .map_err(|e| worker_infrastructure_retry_error(format!("Cannot resolve deployed build for schedule mutation: {e}"), infra_retry_backoff_ms.max(5_000)))?;
                                                                    if let Some(deployed) = deployed
                                                                        && deployed.active
                                                                        && deployed.build_id != handler_build.build_id
                                                                    {
                                                                        let replacement_handlers = EventHandler::get_event_handlers_by_build_and_event_type_cached(
                                                                            db,
                                                                            &deployed.build_id,
                                                                            &event_message.body.event.event_type,
                                                                        )
                                                                        .await
                                                                        .map_err(|e| worker_infrastructure_retry_error(format!("Cannot resolve replacement schedule handler: {e}"), infra_retry_backoff_ms.max(5_000)))?;
                                                                        if let Some(replacement) = replacement_handlers.into_iter().next() {
                                                                            event_handler = replacement;
                                                                            handler_build = deployed;
                                                                            // Replacement belongs to the same project_id; keep `handler_project`.
                                                                        } else {
                                                                            continue;
                                                                        }
                                                                    } else {
                                                                        continue;
                                                                    }
                                                                } else {
                                                                    continue;
                                                                }
                                                            }
                                                            // Preserve `Project::get_project` active-project filter cleanly.
                                                            if handler_project.as_ref().is_some_and(|p| !p.active) {
                                                                handler_project = None;
                                                            }
                                                            // Another project's handler can share the retried handler's name.
                                                            if event_message.retried_handler().is_some()
                                                                && event_message.body.event.target_project_id.is_some_and(|project_id| project_id != handler_build.project_id)
                                                            {
                                                                continue;
                                                            }
                                                            if let Some(reason) = handler_build.runtime_version_error_message() {
                                                                // A newer worker, as a rolling deploy starts, can run
                                                                // the build's work.
                                                                if exact_target_build.is_some() && build_needs_newer_runtime(&handler_build) {
                                                                    if wait_log_due(handler_build.build_id) {
                                                                        warn!(
                                                                            event_id = %event_message.body.event.event_id,
                                                                            build_id = %handler_build.build_id,
                                                                            "hot.dev: WORKER {} leaves event '{}' to a newer worker: {}",
                                                                            worker_id,
                                                                            event_message.body.event.event_type,
                                                                            reason
                                                                        );
                                                                    }
                                                                    return Err(worker_infrastructure_retry_error(
                                                                        format!("{reason}; the event waits for a newer worker"),
                                                                        infra_retry_backoff_ms.max(NEWER_BUILD_RETRY_BACKOFF_MS),
                                                                    ));
                                                                }
                                                                // Other work bound to the build can never run here.
                                                                if exact_target_build.is_some() {
                                                                    return Err(worker_error(format!(
                                                                        "{reason}. Redeploy the project, and send its work again"
                                                                    )));
                                                                }
                                                                awaiting_redeploy.push((handler_build.build_id, reason, build_needs_newer_runtime(&handler_build)));
                                                                continue;
                                                            }
                                                            let run_id = hot::db::run::event_handler_run_id(
                                                                event_message.body.event.event_id,
                                                                handler_build.project_id,
                                                                &event_message.body.event.event_type,
                                                                &event_handler.function_name(),
                                                                event_message.body.execution_context.retry_attempt,
                                                            );
                                                            match earlier_runs.get(&run_id) {
                                                                Some(hot::db::run::EarlierDelivery::Finished) => {
                                                                    finished_earlier += 1;
                                                                    continue;
                                                                }
                                                                Some(hot::db::run::EarlierDelivery::Held) => held_runs.push(run_id),
                                                                Some(hot::db::run::EarlierDelivery::Running) | None => {}
                                                            }
                                                            admitted_handlers.push((event_handler, handler_build, handler_project, run_id));
                                                        }
                                                        if let Some((build_id, reason, _)) = awaiting_redeploy.first() {
                                                            // An event only such deployments handle waits for
                                                            // their redeploy. Others run their handlers without it.
                                                            let waits = admitted_handlers.is_empty();
                                                            if wait_log_due(*build_id) {
                                                                warn!(
                                                                    event_id = %event_message.body.event.event_id,
                                                                    %build_id,
                                                                    "hot.dev: WORKER {} {} the handlers of {} deployment(s) waiting for a redeploy for event '{}': {}",
                                                                    worker_id,
                                                                    if waits { "holds the event for" } else { "skips" },
                                                                    awaiting_redeploy.len(),
                                                                    event_message.body.event.event_type,
                                                                    reason
                                                                );
                                                            }
                                                            if waits {
                                                                // A newer worker may come soon; a redeploy, later.
                                                                let backoff_ms = if awaiting_redeploy.iter().all(|(_, _, newer)| *newer) {
                                                                    NEWER_BUILD_RETRY_BACKOFF_MS
                                                                } else {
                                                                    AWAITING_REDEPLOY_BACKOFF_MS
                                                                };
                                                                return Err(worker_infrastructure_retry_error(
                                                                    format!("{reason}; the event waits for a redeploy"),
                                                                    infra_retry_backoff_ms.max(backoff_ms),
                                                                ));
                                                            }
                                                        }
                                                        // Runs an earlier delivery left running or held for
                                                        // handlers a delivery that settles the event doesn't run,
                                                        // after a redeploy removed them, would never end.
                                                        let unrun_earlier: Vec<Uuid> = earlier_runs
                                                            .iter()
                                                            .filter(|(run_id, state)| {
                                                                **state != hot::db::run::EarlierDelivery::Finished
                                                                    && !admitted_handlers.iter().any(|(_, _, _, admitted)| admitted == *run_id)
                                                            })
                                                            .map(|(run_id, _)| *run_id)
                                                            .collect();
                                                        if admitted_handlers.is_empty() && finished_earlier > 0 {
                                                            debug!(
                                                                "hot.dev: WORKER {} acknowledges redelivered event {}: its {} handler run(s) finished in an earlier delivery",
                                                                worker_id, event_message.body.event.event_id, finished_earlier
                                                            );
                                                            fail_unrun_earlier_deliveries(db, &unrun_earlier).await;
                                                            return Ok(());
                                                        }
                                                        let run_ids: Vec<Uuid> = admitted_handlers.iter().map(|(_, _, _, id)| *id).collect();
                                                        let org_id = event_message.body.execution_context.org_id.ok_or_else(|| worker_error("Hydrated event has no organization"))?;
                                                        let mut admitted = hot::db::run::Run::admit_executions_with_replay_flag(db, &org_id, &env_id, &run_ids).await;
                                                        // The epoch read after a quota refusal may already belong to
                                                        // a new period or plan. Retry admission once under it: a
                                                        // refusal then was made no later than the epoch, so a change
                                                        // after it still wakes the parked event.
                                                        let mut epoch = None;
                                                        if matches!(admitted, Err(hot::db::run::RunError::QuotaExceeded(_))) {
                                                            epoch = Some(hot::db::Run::admission_epoch(db, org_id).await?);
                                                            admitted = hot::db::run::Run::admit_executions_with_replay_flag(db, &org_id, &env_id, &run_ids).await;
                                                        }
                                                        let already_admitted_in_ledger = match admitted {
                                                            Ok(already_existed) => already_existed,
                                                            Err(error) => {
                                                                match error {
                                                                    hot::db::run::RunError::Suspended(_) | hot::db::run::RunError::QuotaExceeded(_) => {
                                                                        if wait_log_due(org_id) { warn!(%org_id, %error, "Events parked until account admission changes"); }
                                                                        let epoch = if matches!(error, hot::db::run::RunError::QuotaExceeded(_)) { epoch } else { None };
                                                                        park_event_with_epoch(db, &event_message, epoch.as_deref()).await?;
                                                                        return Ok(());
                                                                    }
                                                                    hot::db::run::RunError::Database(_) => return Err(worker_infrastructure_retry_error(error.to_string(), infra_retry_backoff_ms.max(5_000))),
                                                                    _ => return Err(worker_error(error.to_string())),
                                                                }
                                                            }
                                                        };
                                                        // Race-safe backstop for fresh deliveries that skipped
                                                        // `earlier_deliveries` before admission: if any `run_id`
                                                        // was already in `run_admission` (e.g., an out-of-order
                                                        // concurrent retry finished first), inspect earlier
                                                        // deliveries now and skip already-finished handlers.
                                                        if already_admitted_in_ledger && !queue_lease_timing.redelivered && !event_message.may_repeat() {
                                                            let late_earlier = hot::db::run::Run::earlier_deliveries(db, &event_message.body.event.event_id)
                                                                .await
                                                                .map_err(|e| worker_infrastructure_retry_error(format!("Cannot read the event's earlier runs: {e}"), infra_retry_backoff_ms.max(5_000)))?;
                                                            admitted_handlers.retain(|(_, _, _, rid)| match late_earlier.get(rid) {
                                                                Some(hot::db::run::EarlierDelivery::Finished) => {
                                                                    finished_earlier += 1;
                                                                    false
                                                                }
                                                                Some(hot::db::run::EarlierDelivery::Held) => {
                                                                    held_runs.push(*rid);
                                                                    true
                                                                }
                                                                Some(hot::db::run::EarlierDelivery::Running) | None => true,
                                                            });
                                                            if admitted_handlers.is_empty() && finished_earlier > 0 {
                                                                return Ok(());
                                                            }
                                                        }
                                                        // No handler has started yet, so a failure here can still
                                                        // leave the whole event for redelivery.
                                                        hot::db::run::Run::reopen_held_runs(db, &held_runs).await
                                                            .map_err(|e| worker_infrastructure_retry_error(format!("Cannot reopen the event's held runs: {e}"), infra_retry_backoff_ms.max(5_000)))?;
                                                        // With no handler to run, the event is delivered again.
                                                        if !admitted_handlers.is_empty() {
                                                            fail_unrun_earlier_deliveries(db, &unrun_earlier).await;
                                                        }
                                                        // A recovered delivery may stop this worker before its
                                                        // runs record themselves: write their rows first, so
                                                        // dead-letter settlement can fail them.
                                                        if recovered_delivery {
                                                            for (event_handler, handler_build, _, run_id) in &admitted_handlers {
                                                                let row = event_handler_run_row(&event_message, handler_build, event_handler, *run_id);
                                                                if let Err(error) = hot::db::run::Run::open_event_run(db, &row).await {
                                                                    warn!("hot.dev: WORKER {} could not write run {} before running its recovered event: {}", worker_id, run_id, error);
                                                                }
                                                            }
                                                        }

                                                        // Runs this delivery executed, and handlers after the
                                                        // first whose setup failed before their run started: each
                                                        // held (handler, build, run, failure) is settled after the
                                                        // loop, where the event's redelivery is decided.
                                                        let mut executed_runs: Vec<Uuid> = Vec::new();
                                                        let mut held_setup_failures: Vec<(EventHandler, Build, Uuid, String)> = Vec::new();

                                                        // Step 4: Execute the selected handlers
                                                        let execution_result: (Result<(), String>, bool) = {
                                                            let mut all_success = true;
                                                            let mut started_any_handler = false;
                                                            let mut is_first_handler = true;
                                                            for (event_handler, handler_build, handler_project, run_id) in admitted_handlers {
                                                                // A delivery whose claim is gone starts no more
                                                                // runs, and is not ACKed: the worker that has the
                                                                // event, or this one's next delivery of it, runs
                                                                // the rest (finished handlers are skipped).
                                                                if let Some(loss) = claim_stops_new_runs(claim_ref.as_ref(), tokio::time::Instant::now()) {
                                                                    warn!("hot.dev: WORKER {} starts no more handlers for event {}: {:?}", worker_id, event_message.body.event.event_id, loss);
                                                                    return Err(worker_error(format!("Event handlers not started: {}", RunStop::ClaimLost(loss).error())));
                                                                }
                                                                shutdown_coord_ref.register_run(run_id);
                                                                // A worker that is shutting down starts no more handlers:
                                                                // a run started now would be cut off when the drain ends.
                                                                // The event goes back to the queue for another worker,
                                                                // with no attempt spent, and its redelivery skips the
                                                                // handlers that finished. The run is registered before
                                                                // the check, so a shutdown that begins meanwhile either
                                                                // waits for it or stops it here. A memory queue ends
                                                                // with the process: its events keep running instead.
                                                                if queue_backend != "memory" && shutdown_coord_ref.is_shutting_down() {
                                                                    let nothing_started = !started_any_handler && held_setup_failures.is_empty();
                                                                    if can_hand_back(db, &event_message.body.event.event_id, nothing_started, &executed_runs).await {
                                                                        shutdown_coord_ref.unregister_run(&run_id);
                                                                        info!("hot.dev: WORKER {} hands event {} back to the queue: shutting down before its next handler started", worker_id, event_message.body.event.event_id);
                                                                        return Err(worker_infrastructure_retry_error("Worker shutting down before the event's next handler started", 0));
                                                                    }
                                                                }

                                                                debug!("hot.dev: WORKER {} executing {}/{} (event_id={}, run_id={}, event_handler_id={}, build_id={})",
                                                                    worker_id,
                                                                    event_handler.ns,
                                                                    event_handler.var,
                                                                    event_message.body.event.event_id,
                                                                    run_id,
                                                                    event_handler.event_handler_id,
                                                                    handler_build.build_id);

                                                                debug!("TIMING: event {} handler lookup done, calling execute_single_event_handler: {:?}", event_message.id, event_dequeue_time.elapsed());

                                                                let mut handler_event_message = event_message.clone();
                                                                if let Some(timing) = handler_event_message
                                                                    .body
                                                                    .execution_context
                                                                    .queue_timing
                                                                    .as_mut()
                                                                {
                                                                    timing.handler_dispatched_at = Some(chrono::Utc::now());
                                                                }
                                                                // A memory queue ends with the process: its events wait on.
                                                                let hand_back = (queue_backend != "memory").then(|| HandBack {
                                                                    db,
                                                                    event_id: event_message.body.event.event_id,
                                                                    nothing_started: !started_any_handler && held_setup_failures.is_empty(),
                                                                    executed_runs: &executed_runs,
                                                                });
                                                                let execution_future = execute_single_event_handler_with_opts(db, &handler_build, handler_project, true, event_message.body.execution_context.origin_run_id, &env_id, &worker_conf_ref, &event_handler, &handler_event_message, _emitter_ref.clone(), _event_publisher_ref.clone(), encryption_ref.clone(), cache_ref.clone(), shutdown_coord_ref.clone(), run_id, build_path_cache_ref.clone(), dev_context_storage_ref.clone(), stream_publisher_ref.clone(), task_queue_ref.clone(), execution_services_ref.clone(), blocking_execution_slots_ref.clone(), claim_ref.clone(), hand_back);

                                                                                            let outcome = execution_future.await;
                                                                                            if let Some(reason) = outcome.as_ref().err().and_then(|error| run_never_started(error)) {
                                                                                                // Once another worker has the event, it runs this handler and records it.
                                                                                                if let Some(loss) = claim_stops_new_runs(claim_ref.as_ref(), tokio::time::Instant::now()) {
                                                                                                    warn!("hot.dev: WORKER {} did not start event handler {}: {:?}", worker_id, event_handler.event_handler_id, loss);
                                                                                                    return Err(worker_error(format!("Event handlers not started: {}", RunStop::ClaimLost(loss).error())));
                                                                                                }
                                                                                                // Given up only once the event could go back (see `HandBack`).
                                                                                                if reason == WORKER_STOPPING_ERROR {
                                                                                                    info!("hot.dev: WORKER {} hands event {} back to the queue: shutting down before its next handler started", worker_id, event_message.body.event.event_id);
                                                                                                    return Err(worker_infrastructure_retry_error(reason, 0));
                                                                                                }
                                                                                            }
                                                                                            match outcome {
                                                                                                Ok(()) => {
                                                                                                    started_any_handler = true;
                                                                                                    executed_runs.push(run_id);
                                                                                                    debug!("Successfully executed event handler: {}", event_handler.event_handler_id);
                                                                                                    // Run is unregistered by execute_single_event_handler's RAII guard on every exit path

                                                                                                    // Update run info with routing warning if this is the first handler
                                                                                                    // and a tie-breaker was used (routing_warning is set)
                                                                                                    if is_first_handler
                                                                                                        && let Some(ref warning_info) = routing_warning
                                                                                                            && let Err(e) = hot::db::run::Run::update_info(db, &run_id, Some(warning_info)).await {
                                                                                                                warn!("hot.dev: WORKER {} failed to update run {} info with routing warning: {}", worker_id, run_id, e);
                                                                                                            }
                                                                                                }
                                                                                                Err(e) if should_defer_run_admission(&e, started_any_handler) => {
                                                                                                    // No bytecode or run:start was emitted. A suspension
                                                                                                    // or transient quota lookup must leave accepted work
                                                                                                    // pending without exhausting its delivery budget.
                                                                                                    return Err(worker_infrastructure_retry_error(e, infra_retry_backoff_ms.max(5_000)));
                                                                                                }
                                                                                                Err(e) if should_retry_context_load(&e, started_any_handler) => {
                                                                                                    // The database could not serve the run's context
                                                                                                    // variables, and the run did not start without them.
                                                                                                    // Like the event's other database reads, this waits
                                                                                                    // for the database without spending a delivery.
                                                                                                    warn!("hot.dev: WORKER {} deferring event '{}' for redelivery: {}", worker_id, event_message.body.event.event_type, e);
                                                                                                    return Err(worker_infrastructure_retry_error(e, infra_retry_backoff_ms.max(SETUP_FAILURE_BACKOFF_MS)));
                                                                                                }
                                                                                                Err(e) if run_never_started(&e).is_some() => {
                                                                                                    let reason = run_never_started(&e).unwrap_or(&e);
                                                                                                    // The handler's setup failed before its run started:
                                                                                                    // nothing ran, and no run records it. Before any handler
                                                                                                    // started, the event is delivered again, counted toward
                                                                                                    // its retry limit, and the run is held with the failure
                                                                                                    // for the redelivery to reopen. After one started, the
                                                                                                    // run is held the same way and the other handlers go on:
                                                                                                    // whether the event is delivered again for it is decided
                                                                                                    // after the loop. On the event's last attempt, or when no
                                                                                                    // redelivery can get past the failure, it is the run's.
                                                                                                    let failure = format!("Handler setup failed before the run started: {reason}");
                                                                                                    let retry = !last_delivery_attempt && !is_permanent_setup_failure(reason);
                                                                                                    if retry && !started_any_handler {
                                                                                                        warn!("hot.dev: WORKER {} deferring event '{}' for redelivery: {}", worker_id, event_message.body.event.event_type, failure);
                                                                                                        record_unstarted_run(db, &event_message, &handler_build, &event_handler, run_id, &failure, true).await;
                                                                                                        return Err(worker_counted_redelivery_error(failure, infra_retry_backoff_ms.max(SETUP_FAILURE_BACKOFF_MS)));
                                                                                                    }
                                                                                                    if retry {
                                                                                                        warn!("hot.dev: WORKER {} holds event handler {} for the redelivery of event '{}': {}", worker_id, event_handler.event_handler_id, event_message.body.event.event_type, failure);
                                                                                                        record_unstarted_run(db, &event_message, &handler_build, &event_handler, run_id, &failure, true).await;
                                                                                                        held_setup_failures.push((event_handler, handler_build, run_id, failure));
                                                                                                        continue;
                                                                                                    }
                                                                                                    error!("hot.dev: WORKER {} failed event handler {}: {}", worker_id, event_handler.event_handler_id, failure);
                                                                                                    record_unstarted_run(db, &event_message, &handler_build, &event_handler, run_id, &failure, false).await;
                                                                                                    started_any_handler = true;
                                                                                                    all_success = false;
                                                                                                }
                                                                                                Err(e) => {
                                                                                                    started_any_handler = true;
                                                                                                    executed_runs.push(run_id);
                                                                                                    error!("Failed to execute event handler {}: {}", event_handler.event_handler_id, e);
                                                                                                    all_success = false;
                                                                                                    // Run is unregistered by execute_single_event_handler's RAII guard on every exit path

                                                                                                    // Still update run info with routing warning even on failure
                                                                                                    if is_first_handler
                                                                                                        && let Some(ref warning_info) = routing_warning
                                                                                                            && let Err(e) = hot::db::run::Run::update_info(db, &run_id, Some(warning_info)).await {
                                                                                                                warn!("hot.dev: WORKER {} failed to update run {} info with routing warning: {}", worker_id, run_id, e);
                                                                                                            }
                                                                                                    // Continue with other handlers even if one fails
                                                                                                }
                                                                                            }
                                                                                            is_first_handler = false;
                                                                                        }
                                                                                        if started_any_handler {
                                                                                            // At least one run was created. Do not retry the whole
                                                                                            // event and duplicate already-started side effects.
                                                                                            (Ok(()), all_success)
                                                                                        } else {
                                                                                            (
                                                                                                Err("No runtime-visible event handler could be started".to_string()),
                                                                                                false,
                                                                                            )
                                                                                        }
                                                                                    };

                                                                                    // The ACK is group-wide: once another worker has the
                                                                                    // event, or an unconfirmed claim has passed its stop
                                                                                    // deadline, ACKing would settle another worker's delivery.
                                                                                    if let Some(loss) = claim_stops_new_runs(claim_ref.as_ref(), tokio::time::Instant::now()) {
                                                                                        return Err(worker_error(RunStop::ClaimLost(loss).error()));
                                                                                    }

                                                                                    // Handlers after the first whose setup failed are held
                                                                                    // for a redelivery, counted toward the event's retry
                                                                                    // limit like the first handler's. That is safe only if
                                                                                    // every run this delivery executed has recorded its
                                                                                    // end: the redelivery skips those and reopens the held
                                                                                    // ones. A run without its end recorded would execute
                                                                                    // again, so then the failures are the held runs'.
                                                                                    if let Some((_, _, _, failure)) = held_setup_failures.first() {
                                                                                        let redeliver = match hot::db::run::Run::earlier_deliveries(db, &event_message.body.event.event_id).await {
                                                                                            Ok(recorded) => all_runs_finished(&recorded, &executed_runs),
                                                                                            Err(error) => {
                                                                                                warn!("hot.dev: WORKER {} cannot read the runs of event {} to redeliver it: {}", worker_id, event_message.body.event.event_id, error);
                                                                                                false
                                                                                            }
                                                                                        };
                                                                                        if redeliver {
                                                                                            warn!("hot.dev: WORKER {} deferring event '{}' for redelivery: {}", worker_id, event_message.body.event.event_type, failure);
                                                                                            return Err(worker_counted_redelivery_error(failure.clone(), infra_retry_backoff_ms.max(SETUP_FAILURE_BACKOFF_MS)));
                                                                                        }
                                                                                        for (event_handler, handler_build, run_id, failure) in &held_setup_failures {
                                                                                            error!("hot.dev: WORKER {} failed event handler {}: {}", worker_id, event_handler.event_handler_id, failure);
                                                                                            record_unstarted_run(db, &event_message, handler_build, event_handler, *run_id, failure, false).await;
                                                                                        }
                                                                                    }

                                                                                    match execution_result {
                                                                                        (Ok(()), success) => {
                                                                                            if success {
                                                                                                debug!("hot.dev: WORKER {} successfully executed all event handlers for event type '{}'",
                                                                                                      worker_id, event_message.body.event.event_type);
                                                                                            } else {
                                                                                                debug!("hot.dev: WORKER {} completed event handlers for event type '{}' with some failures (run was created)",
                                                                                                      worker_id, event_message.body.event.event_type);
                                                                                            }
                                                                                        }
                                                                                        (Err(e), _) => {
                                                                                            let err_msg = format!("Failed to execute event handlers for event type '{}': {}", event_message.body.event.event_type, e);
                                                                                            error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                                            if exact_target_build.is_some() {
                                                                                                // The event's exact build has no deployed, ready
                                                                                                // handler here: its deployment is changing, or the
                                                                                                // build was superseded. Back off between deliveries
                                                                                                // so a deployment can settle before the event is
                                                                                                // dead-lettered. The next delivery resolves its
                                                                                                // target again; a call keeps its own build.
                                                                                                return Err(exact_target_retry_error(err_msg, infra_retry_backoff_ms, prior_delivery_attempts, last_delivery_attempt));
                                                                                            }
                                                                                            return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                                                                        }
                                                                                    }
                                                                    }
                                                                    Err(e) => {
                                                                        let err_msg = format!("Failed to get event handlers: {}", e);
                                                                        error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                        return Err(worker_infrastructure_retry_error(
                                                                            err_msg,
                                                                            infra_retry_backoff_ms,
                                                                        ));
                                                                    }
                                                                }
                                                            } else {
                                                                let err_msg = "Cannot process events: no database connection".to_string();
                                                                error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                                            }

                                            debug!("hot.dev: WORKER {} processed event '{}' successfully",
                                                worker_id,
                                                received_event_type);
                                        },
                                        "DeploymentMessage" => {
                                            // Convert to DeploymentMessage and process
                                            let deployment_message: hot::lang::event::DeploymentMessage = message.try_into()
                                                .map_err(|e| Box::new(std::io::Error::other(e)) as Box<dyn std::error::Error + Send + Sync>)?;

                                            debug!("hot.dev: WORKER {} received deployment from hot:event queue: id={} build_id={}",
                                                worker_id,
                                                deployment_message.id,
                                                deployment_message.body.build_id);

                                            // Process the deployment
                                            if let Some(ref db) = db_ref {
                                                // Get the build from database to derive env_id and org_id
                                                match Build::get_build(db, &deployment_message.body.build_id).await {
                                                    Ok(build) => {
                                                        // Get project to derive env_id
                                                        match Project::get_project(db, &build.project_id).await {
                                                            Ok(project) => {
                                                                // Get environment to derive org_id
                                                                match hot::db::Env::get_env(db, &project.env_id).await {
                                                                    Ok(env) => {
                                                                        if !hot::db::Org::is_environment_admitted(db, &env.env_id).await.map_err(|error| worker_infrastructure_retry_error(error.to_string(), 5_000))? {
                                                                            return Err(worker_infrastructure_retry_error("environment is suspended; deployment remains pending", 5_000));
                                                                        }
                                                                        let scoped_db = Arc::new(db.with_scope(DatabaseScope::Environment { org_id: env.org_id, env_id: env.env_id }));
                                                                        let db = &scoped_db;
                                                                        debug!("hot.dev: WORKER {} processing deployment for build {} (env: {}, org: {})",
                                                                            worker_id,
                                                                            build.build_id,
                                                                            project.env_id,
                                                                            env.org_id);

                                                                        let already_ready = build.deployed
                                                                            && build.runtime_status == Build::RUNTIME_STATUS_READY;
                                                                        if already_ready {
                                                                            debug!("hot.dev: WORKER {} deployment for build {} is already ready and active",
                                                                                worker_id,
                                                                                build.build_id);
                                                                        } else if let Err(e) = Build::mark_runtime_loading(db, &build.build_id).await {
                                                                            warn!("hot.dev: WORKER {} failed to mark build {} loading: {}",
                                                                                worker_id,
                                                                                build.build_id,
                                                                                e);
                                                                        }

                                                                        // Download the build from storage
                                                                        match hot::storage::build_storage_from_config(&worker_conf_ref).await {
                                                                            Ok(storage) => {
                                                                                match storage.retrieve_build(
                                                                                    &build.build_id,
                                                                                    &env.org_id,
                                                                                    &project.env_id,
                                                                                ).await {
                                                                                    Ok(build_data) => {
                                                                                        debug!("hot.dev: WORKER {} retrieved build {} from storage ({} bytes)",
                                                                                            worker_id,
                                                                                            build.build_id,
                                                                                            build_data.len());

                                                                                        // A build of a newer Hot of this major version waits a
                                                                                        // while for a newer worker of a rolling deploy instead
                                                                                        // of failing here.
                                                                                        if let Ok(Some(reason)) = hot::build::newer_runtime_requirement(&build_data) {
                                                                                            let waited = deployment_wait(deployment_message.id, build.updated_at);
                                                                                            if waited < NEWER_RUNTIME_DEPLOY_GRACE {
                                                                                                if wait_log_due(build.build_id) {
                                                                                                    warn!(
                                                                                                        build_id = %build.build_id,
                                                                                                        "hot.dev: WORKER {} leaves deployment of build {} to a newer worker: {}",
                                                                                                        worker_id,
                                                                                                        build.build_id,
                                                                                                        reason
                                                                                                    );
                                                                                                }
                                                                                                return Err(worker_infrastructure_retry_error(
                                                                                                    format!("{reason}; the deployment waits for a newer worker"),
                                                                                                    NEWER_BUILD_RETRY_BACKOFF_MS,
                                                                                                ));
                                                                                            }
                                                                                            let err_msg = format!(
                                                                                                "{reason}. No worker of a newer Hot took the deployment within {} minutes; deploy with this Hot version or upgrade the workers",
                                                                                                NEWER_RUNTIME_DEPLOY_GRACE.as_secs() / 60
                                                                                            );
                                                                                            error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                                            if let Err(status_err) = Build::mark_runtime_failed(db, &build.build_id, &err_msg).await {
                                                                                                warn!("hot.dev: WORKER {} failed to mark build {} failed: {}",
                                                                                                    worker_id,
                                                                                                    build.build_id,
                                                                                                    status_err);
                                                                                            }
                                                                                            hot::db::alert::publish_deploy_failed_alert(
                                                                                                db,
                                                                                                &env.org_id,
                                                                                                &project.env_id,
                                                                                                &build.build_id,
                                                                                                &project.name,
                                                                                                &err_msg,
                                                                                            ).await;
                                                                                            return Err(worker_error(err_msg));
                                                                                        }

                                                                                        // Hold a bundle lease across extraction and activation so
                                                                                        // background eviction cannot sweep this directory mid-deploy.
                                                                                        let _bundle_lease = build_path_cache_ref.lease(build.build_id);

                                                                                        // Extract the build with locking to prevent race conditions
                                                                                        // In-process lock (thread safety)
                                                                                        let extraction_lock = build_path_cache_ref.get_extraction_lock(&build.build_id);
                                                                                        let _lock_guard = extraction_lock.lock().await;

                                                                                        // Double-check in-memory cache after acquiring lock
                                                                                        if build_path_cache_ref.get(&build.build_id).is_some() {
                                                                                            debug!("hot.dev: WORKER {} build {} already extracted by another thread",
                                                                                                worker_id,
                                                                                                build.build_id);
                                                                                        } else {
                                                                                            let extract_dir = build_path_cache_ref.extractions.extract_dir(&build.build_id);

                                                                                            // Cross-process file lock is required before mutating
                                                                                            // the shared extraction directory.
                                                                                            let Some(_file_lock_guard) = build_path_cache_ref
                                                                                                .acquire_file_write_lock_async(
                                                                                                    &build.build_id,
                                                                                                    FILE_LOCK_WAIT_TIMEOUT,
                                                                                                )
                                                                                                .await
                                                                                            else {
                                                                                                let err_msg = format!(
                                                                                                    "Timed out waiting for cross-process extraction lock for build {}",
                                                                                                    build.build_id
                                                                                                );
                                                                                                warn!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                                                return Err(worker_infrastructure_retry_error(
                                                                                                    err_msg,
                                                                                                    5_000,
                                                                                                ));
                                                                                            };

                                                                                            // Check if another process already extracted
                                                                                            if BuildPathCache::is_extraction_complete(&extract_dir) {
                                                                                                debug!("hot.dev: WORKER {} build {} already extracted by another process",
                                                                                                    worker_id,
                                                                                                    build.build_id);
                                                                                                build_path_cache_ref.insert(build.build_id, extract_dir);
                                                                                            } else {
                                                                                                // Run synchronous extraction and pre-compilation on the
                                                                                                // blocking pool inside `run_user_code` so a compiler
                                                                                                // panic marks the build failed instead of leaving it
                                                                                                // stuck in `loading` and blocking tokio worker threads.
                                                                                                let extract_dir_for_blocking = extract_dir.clone();
                                                                                                let build_data_for_blocking = build_data.clone();
                                                                                                let project_name_for_blocking = project.name.clone();
                                                                                                let build_id_for_blocking = build.build_id;
                                                                                                let panic_label = format!("deploy:{build_id_for_blocking}");
                                                                                                let compile_outcome = tokio::task::spawn_blocking(move || {
                                                                                                    hot::lang::user_code::run_user_code(&panic_label, move || {
                                                                                                        let extracted = clear_partial_bundle_extraction(
                                                                                                            &extract_dir_for_blocking,
                                                                                                            true,
                                                                                                        )
                                                                                                        .and_then(|()| {
                                                                                                            hot::bundle::extract_bundle_from_bytes(
                                                                                                                &build_data_for_blocking,
                                                                                                                &extract_dir_for_blocking,
                                                                                                            )
                                                                                                        });
                                                                                                        if let Err(e) = extracted {
                                                                                                            let _ = std::fs::remove_dir_all(&extract_dir_for_blocking);
                                                                                                            return Err(format!(
                                                                                                                "Failed to extract build {}: {}",
                                                                                                                build_id_for_blocking, e
                                                                                                            ));
                                                                                                        }

                                                                                                        let manifest = hot::bundle::read_bundle_manifest(&extract_dir_for_blocking);
                                                                                                        let (proj_name, cache_key, file_hashes) = match &manifest {
                                                                                                            Ok(m) => (
                                                                                                                m.bundle_name.clone(),
                                                                                                                m.cache_key.clone(),
                                                                                                                Some(m.file_hashes.clone()),
                                                                                                            ),
                                                                                                            Err(_) => (project_name_for_blocking, None, None),
                                                                                                        };

                                                                                                        let build_src_path = extract_dir_for_blocking.join("hot/src");
                                                                                                        let build_pkg_path = extract_dir_for_blocking.join("hot/pkg");
                                                                                                        let mut paths = vec![build_src_path.to_string_lossy().to_string()];
                                                                                                        if build_pkg_path.exists() {
                                                                                                            paths.push(build_pkg_path.to_string_lossy().to_string());
                                                                                                        }

                                                                                                        let bundle_cache_dir = extract_dir_for_blocking.join(".hot").join("cache");
                                                                                                        if bundle_cache_dir.exists()
                                                                                                            && let Ok(entries) = std::fs::read_dir(&bundle_cache_dir)
                                                                                                        {
                                                                                                            for entry in entries.flatten() {
                                                                                                                let path = entry.path();
                                                                                                                if path.to_string_lossy().ends_with(".bc.zst") {
                                                                                                                    if let Err(e) = std::fs::remove_file(&path) {
                                                                                                                        tracing::warn!("Failed to remove stale cache file {:?}: {}", path, e);
                                                                                                                    } else {
                                                                                                                        tracing::debug!("Removed stale embedded cache file {:?}", path);
                                                                                                                    }
                                                                                                                }
                                                                                                            }
                                                                                                        }

                                                                                                        let bundle_cache = hot::lang::cache::bytecode_cache::BytecodeCache::new(bundle_cache_dir);
                                                                                                        if let Err(e) = compile_event_bundle_to_cache(
                                                                                                            &extract_dir_for_blocking,
                                                                                                            &paths,
                                                                                                            &bundle_cache,
                                                                                                            &proj_name,
                                                                                                            cache_key.as_deref(),
                                                                                                            file_hashes,
                                                                                                        ) {
                                                                                                            let _ = std::fs::remove_dir_all(&extract_dir_for_blocking);
                                                                                                            return Err(format!(
                                                                                                                "Failed to pre-compile bundle {}: {}",
                                                                                                                build_id_for_blocking, e
                                                                                                            ));
                                                                                                        }

                                                                                                        BuildPathCache::mark_extraction_complete(&extract_dir_for_blocking);
                                                                                                        Ok(())
                                                                                                    })
                                                                                                })
                                                                                                .await;

                                                                                                let prepare_result = match compile_outcome {
                                                                                                    Ok(Ok(res)) => res,
                                                                                                    Ok(Err(panic)) => {
                                                                                                        let _ = std::fs::remove_dir_all(&extract_dir);
                                                                                                        Err(format!(
                                                                                                            "Bundle {} preparation panicked: {}",
                                                                                                            build.build_id,
                                                                                                            panic.summary()
                                                                                                        ))
                                                                                                    }
                                                                                                    Err(e) => {
                                                                                                        let _ = std::fs::remove_dir_all(&extract_dir);
                                                                                                        Err(format!(
                                                                                                            "Bundle {} preparation task failed: {}",
                                                                                                            build.build_id, e
                                                                                                        ))
                                                                                                    }
                                                                                                };

                                                                                                match prepare_result {
                                                                                                    Ok(()) => {
                                                                                                        debug!("hot.dev: WORKER {} extracted and pre-compiled build {} to {}",
                                                                                                            worker_id,
                                                                                                            build.build_id,
                                                                                                            extract_dir.display());
                                                                                                        build_path_cache_ref.insert(build.build_id, extract_dir);
                                                                                                    }
                                                                                                    Err(err_msg) => {
                                                                                                        error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                                                        if let Err(status_err) = Build::mark_runtime_failed(db, &build.build_id, &err_msg).await {
                                                                                                            warn!("hot.dev: WORKER {} failed to mark build {} failed: {}",
                                                                                                                worker_id,
                                                                                                                build.build_id,
                                                                                                                status_err);
                                                                                                        }
                                                                                                        hot::db::alert::publish_deploy_failed_alert(
                                                                                                            db,
                                                                                                            &env.org_id,
                                                                                                            &project.env_id,
                                                                                                            &build.build_id,
                                                                                                            &project.name,
                                                                                                            &err_msg,
                                                                                                        ).await;
                                                                                                        return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                                                                                    }
                                                                                                }
                                                                                            }
                                                                                        }

                                                                                        // Load handlers, schedules, and agents from the build and make it live,
                                                                                        // unless startup recovery already did. The extraction lock taken above is
                                                                                        // still held, which `activate_prepared_bundle` relies on.
                                                                                        match activate_prepared_bundle(db, &build.build_id, &project.env_id, &build_data).await {
                                                                                            Ok(BundleActivation::Activated) => {
                                                                                                // Publish deploy:succeeded alert only after the atomic activation flip succeeds.
                                                                                                hot::db::alert::publish_deploy_succeeded_alert(
                                                                                                    db,
                                                                                                    &env.org_id,
                                                                                                    &project.env_id,
                                                                                                    &build.build_id,
                                                                                                    &project.name,
                                                                                                ).await;
                                                                                            }
                                                                                            Ok(BundleActivation::AlreadyLive) => {
                                                                                                debug!("hot.dev: WORKER {} found build {} already live",
                                                                                                    worker_id,
                                                                                                    build.build_id);
                                                                                            }
                                                                                            Ok(BundleActivation::Stale) => {
                                                                                                debug!("hot.dev: WORKER {} skipped activation for stale or inactive build {}",
                                                                                                    worker_id,
                                                                                                    build.build_id);
                                                                                                if let Err(status_err) = Build::mark_runtime_superseded(db, &build.build_id, "superseded by newer deployment or inactive environment").await {
                                                                                                    warn!("hot.dev: WORKER {} failed to mark build {} superseded: {}",
                                                                                                        worker_id,
                                                                                                        build.build_id,
                                                                                                        status_err);
                                                                                                }
                                                                                            }
                                                                                            Ok(BundleActivation::Busy) => return Err(worker_infrastructure_retry_error(format!("Build {} is being activated by another worker", build.build_id), 5_000)),
                                                                                            Err(BundleActivationError::Activate(hot::db::build::BuildError::Database(error))) => return Err(worker_infrastructure_retry_error(format!("Build activation is waiting for its database: {error}"), 5_000)),
                                                                                            Err(BundleActivationError::Activate(e)) => {
                                                                                                let err_msg = format!("Failed to activate build {}: {}", build.build_id, e);
                                                                                                error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                                                if let Err(status_err) = Build::mark_runtime_failed(db, &build.build_id, &err_msg).await {
                                                                                                    warn!("hot.dev: WORKER {} failed to mark build {} failed: {}",
                                                                                                        worker_id,
                                                                                                        build.build_id,
                                                                                                        status_err);
                                                                                                }
                                                                                                hot::db::alert::publish_deploy_failed_alert(
                                                                                                    db,
                                                                                                    &env.org_id,
                                                                                                    &project.env_id,
                                                                                                    &build.build_id,
                                                                                                    &project.name,
                                                                                                    &err_msg,
                                                                                                ).await;
                                                                                                return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                                                                            }
                                                                                            Err(BundleActivationError::Load(e)) => {
                                                                                                let err_msg = format!("Failed to load handlers and schedules for build {}: {}", build.build_id, e);
                                                                                                error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                                                if let Err(status_err) = Build::mark_runtime_failed(db, &build.build_id, &err_msg).await {
                                                                                                    warn!("hot.dev: WORKER {} failed to mark build {} failed: {}",
                                                                                                        worker_id,
                                                                                                        build.build_id,
                                                                                                        status_err);
                                                                                                }
                                                                                                hot::db::alert::publish_deploy_failed_alert(
                                                                                                    db,
                                                                                                    &env.org_id,
                                                                                                    &project.env_id,
                                                                                                    &build.build_id,
                                                                                                    &project.name,
                                                                                                    &err_msg,
                                                                                                ).await;
                                                                                                return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                                                                            }
                                                                                        }
                                                                                    }
                                                                                    Err(e) => {
                                                                                        let err_msg = format!("Failed to retrieve build {} from storage: {}", build.build_id, e);
                                                                                        error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                                        if let Err(status_err) = Build::mark_runtime_failed(db, &build.build_id, &err_msg).await {
                                                                                            warn!("hot.dev: WORKER {} failed to mark build {} failed: {}",
                                                                                                worker_id,
                                                                                                build.build_id,
                                                                                                status_err);
                                                                                        }
                                                                                        hot::db::alert::publish_deploy_failed_alert(
                                                                                            db,
                                                                                            &env.org_id,
                                                                                            &project.env_id,
                                                                                            &build.build_id,
                                                                                            &project.name,
                                                                                            &err_msg,
                                                                                        ).await;
                                                                                        return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                                                                    }
                                                                                }
                                                                            }
                                                                            Err(e) => {
                                                                                let err_msg = format!("Failed to create build storage: {}", e);
                                                                                error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                                if let Err(status_err) = Build::mark_runtime_failed(db, &build.build_id, &err_msg).await {
                                                                                    warn!("hot.dev: WORKER {} failed to mark build {} failed: {}",
                                                                                        worker_id,
                                                                                        build.build_id,
                                                                                        status_err);
                                                                                }
                                                                                hot::db::alert::publish_deploy_failed_alert(
                                                                                    db,
                                                                                    &env.org_id,
                                                                                    &project.env_id,
                                                                                    &build.build_id,
                                                                                    &project.name,
                                                                                    &err_msg,
                                                                                ).await;
                                                                                return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                                                            }
                                                                        }
                                                                    }
                                                                    Err(e) => {
                                                                        let err_msg = format!("Failed to get environment for project {}: {}", project.project_id, e);
                                                                        error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                        return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                                                    }
                                                                }
                                                            }
                                                            Err(e) => {
                                                                let err_msg = format!("Failed to get project for build {}: {}", build.build_id, e);
                                                                error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                                return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                                            }
                                                        }
                                                    }
                                                    Err(e) => {
                                                        let err_msg = format!("Failed to get build {}: {}", deployment_message.body.build_id, e);
                                                        error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                        return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                                    }
                                                }
                                            } else {
                                                let err_msg = "Cannot process deployment: no database connection".to_string();
                                                error!("hot.dev: WORKER {} {}", worker_id, err_msg);
                                                return Err(Box::new(std::io::Error::other(err_msg)) as Box<dyn std::error::Error + Send + Sync>);
                                            }

                                            debug!("hot.dev: WORKER {} processed deployment for build {} successfully",
                                                worker_id,
                                                deployment_message.body.build_id);
                                        },
                                        "MaintenanceMessage" => {
                                            let maint_message: hot::lang::event::MaintenanceMessage = message.try_into()
                                                .map_err(|e| Box::new(std::io::Error::other(e)) as Box<dyn std::error::Error + Send + Sync>)?;

                                            debug!("hot.dev: WORKER {} received maintenance task: id={} tasks={:?}",
                                                worker_id,
                                                maint_message.id,
                                                maint_message.body.tasks);

                                            if let Some(ref db) = db_ref {
                                                for task in &maint_message.body.tasks {
                                                    let operation = match task.as_str() {
                                                        "session_cleanup" | "inactive_schedule_cleanup" | "upload_cleanup" | "file_object_cleanup" | "call_retention_cleanup" | "run_admission_cleanup" => MaintenanceOperation::Retention,
                                                        "blob_cleanup" => MaintenanceOperation::BlobGc,
                                                        _ => MaintenanceOperation::Queue,
                                                    };
                                                    let scoped_db = Arc::new(db.with_scope(DatabaseScope::Maintenance { operation, org_id: None }));
                                                    let db = &scoped_db;
                                                    match task.as_str() {
                                                        "session_cleanup" => {
                                                            match hot::db::session::Session::cleanup_expired(db).await {
                                                                Ok(count) => {
                                                                    if count > 0 {
                                                                        debug!("hot.dev: WORKER {} maintenance: cleaned up {} expired sessions", worker_id, count);
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    error!("hot.dev: WORKER {} maintenance: session cleanup failed: {}", worker_id, e);
                                                                }
                                                            }
                                                            match hot::db::oauth::OAuthGrant::cleanup(db).await {
                                                                Ok(count) => {
                                                                    if count > 0 {
                                                                        debug!("hot.dev: WORKER {} maintenance: cleaned up {} ended sign-ins of apps", worker_id, count);
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    error!("hot.dev: WORKER {} maintenance: sign-in cleanup failed: {}", worker_id, e);
                                                                }
                                                            }
                                                            if let Err(e) = hot::db::CancelRequest::cleanup(db).await {
                                                                error!("hot.dev: WORKER {} maintenance: cancel request cleanup failed: {}", worker_id, e);
                                                            }
                                                            if let Err(e) = hot::db::McpTask::cleanup(db).await {
                                                                error!("hot.dev: WORKER {} maintenance: MCP task cleanup failed: {}", worker_id, e);
                                                            }
                                                        }
                                                        "run_admission_cleanup" => {
                                                            match hot::db::Run::delete_admissions_older_than(db, hot::db::run::ADMISSION_RETENTION_DAYS, 10_000).await {
                                                                Ok(count) => {
                                                                    if count > 0 {
                                                                        debug!("hot.dev: WORKER {} maintenance: pruned {} run admission(s)", worker_id, count);
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    error!("hot.dev: WORKER {} maintenance: run admission cleanup failed: {}", worker_id, e);
                                                                }
                                                            }
                                                        }
                                                        "inactive_schedule_cleanup" => {
                                                            match hot::db::Schedule::delete_old_inactive_schedules(db, 30).await {
                                                                Ok(count) => {
                                                                    if count > 0 {
                                                                        debug!("hot.dev: WORKER {} maintenance: cleaned up {} inactive schedules", worker_id, count);
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    error!("hot.dev: WORKER {} maintenance: inactive schedule cleanup failed: {}", worker_id, e);
                                                                }
                                                            }
                                                        }
                                                        "domain_verification" => {
                                                            if !hot::domain::custom_domains_enabled(&worker_conf_ref) {
                                                                tracing::debug!("hot.dev: WORKER {} maintenance: domain verification skipped because domain provisioning is disabled", worker_id);
                                                                continue;
                                                            }

                                                            // Check unverified domains — poll provider certificate status
                                                            match hot::db::domain::Domain::list_unverified(db).await {
                                                                Ok(domains) => {
                                                                    if !domains.is_empty() {
                                                                        debug!("hot.dev: WORKER {} maintenance: checking {} unverified domains", worker_id, domains.len());
                                                                    }
                                                                    for domain in &domains {
                                                                        if let Some(arn) = &domain.certificate_ref {
                                                                            match hot::domain_provider::domain_provider().certificate_status(&worker_conf_ref, domain, arn).await {
                                                                                Ok(hot::domain_provider::DomainCertificateStatus::Issued) => {
                                                                                    match hot::db::domain::Domain::mark_verified(db, &domain.domain_id).await {
                                                                                        Ok(()) => {
                                                                                            info!("hot.dev: WORKER {} maintenance: domain '{}' certificate issued, marked verified", worker_id, domain.domain);
                                                                                            let prov_msg: hot::data::msg::Message = hot::lang::event::MaintenanceMessage::single_task("domain_provisioning").into();
                                                                                            if let Err(e) = event_queue_ref.enqueue(prov_msg).await {
                                                                                                error!("hot.dev: WORKER {} maintenance: failed to enqueue domain_provisioning after verification: {}", worker_id, e);
                                                                                            }
                                                                                        }
                                                                                        Err(e) => {
                                                                                            error!("hot.dev: WORKER {} maintenance: failed to mark domain '{}' as verified: {}", worker_id, domain.domain, e);
                                                                                        }
                                                                                    }
                                                                                }
                                                                                Ok(hot::domain_provider::DomainCertificateStatus::Failed(reason)) => {
                                                                                    error!("hot.dev: WORKER {} maintenance: certificate failed for '{}': {}", worker_id, domain.domain, reason);
                                                                                }
                                                                                Ok(_) => {
                                                                                    tracing::debug!("hot.dev: WORKER {} maintenance: domain '{}' certificate validation pending", worker_id, domain.domain);
                                                                                }
                                                                                Err(e) => {
                                                                                    error!("hot.dev: WORKER {} maintenance: certificate status check failed for '{}': {}", worker_id, domain.domain, e);
                                                                                }
                                                                            }
                                                                        } else {
                                                                            tracing::debug!("hot.dev: WORKER {} maintenance: domain '{}' has no certificate, skipping", worker_id, domain.domain);
                                                                        }
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    error!("hot.dev: WORKER {} maintenance: domain verification query failed: {}", worker_id, e);
                                                                }
                                                            }
                                                        }
                                                        "domain_provisioning" => {
                                                            if !hot::domain::custom_domains_enabled(&worker_conf_ref) {
                                                                tracing::debug!("hot.dev: WORKER {} maintenance: domain provisioning skipped because domain provisioning is disabled", worker_id);
                                                                continue;
                                                            }

                                                            // Step 0: Request certificates for domains that don't have one yet
                                                            match hot::db::domain::Domain::list_pending_certificate(db).await {
                                                                Ok(domains) => {
                                                                    for domain in &domains {
                                                                        info!("hot.dev: WORKER {} provisioning: requesting certificate for '{}'", worker_id, domain.domain);
                                                                        if let Err(e) = hot::domain_provider::domain_provider().request_certificate(&worker_conf_ref, db, domain).await {
                                                                            error!("hot.dev: WORKER {} provisioning: certificate request failed for '{}': {}", worker_id, domain.domain, e);
                                                                        }
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    error!("hot.dev: WORKER {} provisioning: list_pending_certificate failed: {}", worker_id, e);
                                                                }
                                                            }

                                                            // Step 1: Create provider distributions for verified domains without one
                                                            match hot::db::domain::Domain::list_pending_routing(db).await {
                                                                Ok(domains) => {
                                                                    for domain in &domains {
                                                                        if let Some(arn) = &domain.certificate_ref {
                                                                            info!("hot.dev: WORKER {} provisioning: creating distribution for '{}'", worker_id, domain.domain);
                                                                            match hot::domain_provider::domain_provider().create_distribution(&worker_conf_ref, db, domain, arn).await {
                                                                                Ok(()) => {
                                                                                    let _ = hot::db::domain::Domain::clear_provisioning_error(db, &domain.domain_id).await;
                                                                                }
                                                                                Err(e) if e.cname_already_exists => {
                                                                                    error!("hot.dev: WORKER {} provisioning: domain '{}' has a DNS CNAME that already points to another distribution. The user must remove the stale DNS record before this domain can be provisioned.", worker_id, domain.domain);
                                                                                    let user_msg = format!(
                                                                                        "Your domain '{}' has a DNS CNAME record that already points to another distribution. Please remove or update the existing CNAME record for this domain in your DNS provider, then click Check Status to retry.",
                                                                                        domain.domain
                                                                                    );
                                                                                    if let Err(err) = hot::db::domain::Domain::set_provisioning_error(db, &domain.domain_id, &user_msg).await {
                                                                                        error!("hot.dev: WORKER {} provisioning: failed to save provisioning error for '{}': {}", worker_id, domain.domain, err);
                                                                                    }
                                                                                }
                                                                                Err(e) => {
                                                                                    error!("hot.dev: WORKER {} provisioning: distribution creation failed for '{}': {}", worker_id, domain.domain, e);
                                                                                }
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    error!("hot.dev: WORKER {} provisioning: list_pending_routing failed: {}", worker_id, e);
                                                                }
                                                            }

                                                            // Step 2: Check deploying distributions
                                                            match hot::db::domain::Domain::list_deploying(db).await {
                                                                Ok(domains) => {
                                                                    for domain in &domains {
                                                                        if let Some(dist_id) = &domain.routing_ref {
                                                                            match hot::domain_provider::domain_provider().distribution_status(&worker_conf_ref, dist_id).await {
                                                                                Ok(hot::domain_provider::DomainDistributionStatus::Deployed) => {
                                                                                    match hot::db::domain::Domain::mark_tls_provisioned(db, &domain.domain_id).await {
                                                                                        Ok(()) => {
                                                                                            info!("hot.dev: WORKER {} provisioning: distribution deployed for '{}', domain is now active", worker_id, domain.domain);
                                                                                        }
                                                                                        Err(e) => {
                                                                                            error!("hot.dev: WORKER {} provisioning: failed to mark TLS provisioned for '{}': {}", worker_id, domain.domain, e);
                                                                                        }
                                                                                    }
                                                                                }
                                                                                Ok(hot::domain_provider::DomainDistributionStatus::InProgress) => {
                                                                                    tracing::debug!("hot.dev: WORKER {} provisioning: distribution still deploying for '{}'", worker_id, domain.domain);
                                                                                }
                                                                                Ok(hot::domain_provider::DomainDistributionStatus::Unknown(s)) => {
                                                                                    warn!("hot.dev: WORKER {} provisioning: distribution unknown status '{}' for '{}'", worker_id, s, domain.domain);
                                                                                }
                                                                                Err(e) => {
                                                                                    error!("hot.dev: WORKER {} provisioning: distribution status check failed for '{}': {}", worker_id, domain.domain, e);
                                                                                }
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    error!("hot.dev: WORKER {} provisioning: list_deploying failed: {}", worker_id, e);
                                                                }
                                                            }
                                                        }
                                                        "domain_cleanup" => {
                                                            // Clean up provider resources for soft-deleted domains, then hard-delete.
                                                            match hot::db::domain::Domain::list_pending_deletion(db).await {
                                                                Ok(domains) => {
                                                                    for domain in &domains {
                                                                        info!("hot.dev: WORKER {} cleanup: processing deletion for '{}'", worker_id, domain.domain);

                                                                        if let Err(e) = hot::domain_provider::domain_provider().cleanup_domain(&worker_conf_ref, domain).await {
                                                                            error!("hot.dev: WORKER {} cleanup: provider cleanup failed for '{}': {}", worker_id, domain.domain, e);
                                                                            continue;
                                                                        }

                                                                        // Step 2: Hard-delete the DB record
                                                                        match hot::db::domain::Domain::hard_delete(db, &domain.domain_id).await {
                                                                            Ok(()) => {
                                                                                info!("hot.dev: WORKER {} cleanup: domain '{}' fully removed", worker_id, domain.domain);
                                                                            }
                                                                            Err(e) => {
                                                                                error!("hot.dev: WORKER {} cleanup: hard_delete failed for '{}': {}", worker_id, domain.domain, e);
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    error!("hot.dev: WORKER {} cleanup: list_pending_deletion failed: {}", worker_id, e);
                                                                }
                                                            }
                                                        }
                                                        "file_object_cleanup" => {
                                                            // Objects retired by overwrites, deletes and interrupted
                                                            // writes, once their grace period has passed.
                                                            match hot::file_storage::file_storage_from_config(&worker_conf_ref).await {
                                                                Ok(storage) => {
                                                                    const BATCH: usize = 1_000;
                                                                    // Batches until the backlog is cleared, within a
                                                                    // budget well inside the 5-minute schedule.
                                                                    let budget = std::time::Instant::now() + std::time::Duration::from_secs(60);
                                                                    let retired_before = chrono::Utc::now()
                                                                        - hot::file_storage::RETIRED_OBJECT_GRACE;
                                                                    let mut deleted = 0;
                                                                    loop {
                                                                        match hot::file_storage::collect_retired_objects(db, storage.as_ref(), retired_before, BATCH as i64).await {
                                                                            Ok(n) => {
                                                                                deleted += n;
                                                                                if n < BATCH || std::time::Instant::now() >= budget {
                                                                                    break;
                                                                                }
                                                                            }
                                                                            Err(e) => {
                                                                                error!("hot.dev: WORKER {} file_object_cleanup: failed: {}", worker_id, e);
                                                                                break;
                                                                            }
                                                                        }
                                                                    }
                                                                    if deleted > 0 {
                                                                        info!("hot.dev: WORKER {} file_object_cleanup: deleted {} retired file object(s)", worker_id, deleted);
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    error!("hot.dev: WORKER {} file_object_cleanup: storage unavailable: {}", worker_id, e);
                                                                }
                                                            }
                                                        }
                                                        "upload_cleanup" => {
                                                            match hot::db::file_upload::cleanup_expired_uploads(db).await {
                                                                Ok(expired) => {
                                                                    if !expired.is_empty() {
                                                                        info!("hot.dev: WORKER {} upload_cleanup: aborting {} expired uploads", worker_id, expired.len());
                                                                        let cleanup_storage = hot::file_storage::file_storage_from_config(&worker_conf_ref).await;
                                                                        for upload in &expired {
                                                                            let Some(env_id) = upload.env_id else {
                                                                                error!("hot.dev: WORKER {} upload_cleanup: upload {} has no environment; refusing unscoped cleanup", worker_id, upload.upload_id);
                                                                                continue;
                                                                            };
                                                                            let Ok(storage) = &cleanup_storage else {
                                                                                error!("hot.dev: WORKER {} upload_cleanup: storage unavailable for upload {}", worker_id, upload.upload_id);
                                                                                if let Err(e) = hot::db::file_upload::release_cleanup_claim(db, upload.upload_id, upload.org_id, env_id).await {
                                                                                    error!("hot.dev: WORKER {} upload_cleanup: failed to release claim for upload {}: {}", worker_id, upload.upload_id, e);
                                                                                }
                                                                                continue;
                                                                            };
                                                                            if upload.storage_backend != storage.storage_type() {
                                                                                // Never route an upload through a backend that did not
                                                                                // create it; its staged bytes need the migration's cleanup.
                                                                                error!("hot.dev: WORKER {} upload_cleanup: upload {} belongs to the '{}' backend but '{}' is configured; marking aborted without deleting staged bytes", worker_id, upload.upload_id, upload.storage_backend, storage.storage_type());
                                                                            } else if let Some(backend_upload_id) = upload.backend_upload_id.as_deref() {
                                                                                let ctx = hot::file_storage::FileStorageContext::minimal(
                                                                                    db.clone(),
                                                                                    upload.org_id,
                                                                                    Some(env_id),
                                                                                    upload.created_by_user_id,
                                                                                );
                                                                                if let Err(e) = storage.abort_multipart_upload(backend_upload_id, &upload.path, &ctx).await {
                                                                                    error!("hot.dev: WORKER {} upload_cleanup: backend abort failed for upload {}: {}", worker_id, upload.upload_id, e);
                                                                                    if let Err(release_error) = hot::db::file_upload::release_cleanup_claim(db, upload.upload_id, upload.org_id, env_id).await {
                                                                                        error!("hot.dev: WORKER {} upload_cleanup: failed to release claim for upload {}: {}", worker_id, upload.upload_id, release_error);
                                                                                    }
                                                                                    continue;
                                                                                }
                                                                            }
                                                                            if let Err(e) = hot::db::file_upload::abort_upload(db, upload.upload_id, upload.org_id, env_id).await {
                                                                                error!("hot.dev: WORKER {} upload_cleanup: failed to abort upload {}: {}", worker_id, upload.upload_id, e);
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    error!("hot.dev: WORKER {} upload_cleanup: failed: {}", worker_id, e);
                                                                }
                                                            }
                                                        }
                                                        "queue_cleanup" => {
                                                            use hot::queue::StreamCleanup;
                                                            // 5 of the 6 production queues. The per-process janitor
                                                            // (server.rs ~3653) handles this every 5min too, but
                                                            // running it from the daily maintenance path is cheap
                                                            // defense-in-depth and survives a janitor that's stuck
                                                            // or crashed. hot:task is intentionally excluded —
                                                            // hot_task_worker owns it and runs its own janitor under
                                                            // the correct consumer identity.
                                                            for (qname, result) in [
                                                                ("hot:event", event_queue_ref.cleanup_streams().await),
                                                                ("hot:request", request_queue_ref.cleanup_streams().await),
                                                                ("hot:response", response_queue_ref.cleanup_streams().await),
                                                                ("hot:alert", alert_queue_ref.cleanup_streams().await),
                                                                ("hot:email", email_queue_ref.cleanup_streams().await),
                                                            ] {
                                                                match result {
                                                                    Ok((consumers, trimmed)) => {
                                                                        if consumers > 0 || trimmed > 0 {
                                                                            info!(
                                                                                "hot.dev: WORKER {} maintenance: {} cleanup removed {} stale consumers, trimmed {} entries",
                                                                                worker_id, qname, consumers, trimmed
                                                                            );
                                                                        }
                                                                    }
                                                                    Err(e) => {
                                                                        error!("hot.dev: WORKER {} maintenance: {} cleanup failed: {}", worker_id, qname, e);
                                                                    }
                                                                }
                                                            }
                                                        }
                                                        "zombie_run_cleanup" => {
                                                            // Reap runs left in `running` for longer than any
                                                            // possible legitimate execution. Max code-task timeout
                                                            // is 24h (`MAX_TIMEOUT_MS` in lang/hot/task.rs); event
                                                            // handlers are capped at 5 minutes. A 25h cutoff is
                                                            // safely past both. We process in chunks so a large
                                                            // backlog doesn't pin the maintenance worker.
                                                            let cutoff = chrono::Utc::now() - chrono::Duration::hours(25);
                                                            const ZOMBIE_BATCH_LIMIT: i64 = 5_000;
                                                            match hot::db::Run::fail_stale_runs(
                                                                db,
                                                                cutoff,
                                                                "Run abandoned: unfinished past max timeout (likely worker crash)",
                                                                ZOMBIE_BATCH_LIMIT,
                                                            )
                                                            .await
                                                            {
                                                                Ok(n) if n > 0 => {
                                                                    info!(
                                                                        "hot.dev: WORKER {} maintenance: zombie_run_cleanup reaped {} stale run(s) (cutoff={})",
                                                                        worker_id, n, cutoff
                                                                    );
                                                                }
                                                                Ok(_) => {}
                                                                Err(e) => {
                                                                    error!("hot.dev: WORKER {} maintenance: zombie_run_cleanup failed: {}", worker_id, e);
                                                                }
                                                            }
                                                        }
                                                        "call_retention_cleanup" => {
                                                            // Blob refs sourced from calls follow the same retention:
                                                            // when call rows age out, their call_* refs deactivate so
                                                            // blob GC can reclaim the backing objects.
                                                            if hot::env::is_local_dev() {
                                                                let days = hot::db::get_local_call_retention_days(&worker_conf_ref);
                                                                if days >= 0 {
                                                                    match hot::db::call::Call::apply_local_retention(db, days, 10_000).await {
                                                                        Ok(removed) if removed.calls > 0 || removed.blob_refs > 0 => {
                                                                            info!("hot.dev: WORKER {} maintenance: call retention cleanup deleted {} rows and deactivated {} call blob ref(s) (>{} days)", worker_id, removed.calls, removed.blob_refs, days);
                                                                        }
                                                                        Ok(_) => {}
                                                                        Err(e) => {
                                                                            error!("hot.dev: WORKER {} maintenance: call retention cleanup failed: {}", worker_id, e);
                                                                        }
                                                                    }
                                                                }
                                                            } else {
                                                                // Organizations without a plan (self-hosted) follow db.retention.call.days.
                                                                let no_plan_days = hot::db::call_retention_setting(&worker_conf_ref).unwrap_or_else(|problem| {
                                                                    error!("hot.dev: WORKER {} maintenance: {}", worker_id, problem);
                                                                    -1
                                                                });
                                                                let mut org_ids = match hot::db::subscription::OrgPlan::get_all_root_org_ids(db).await {
                                                                    Ok(ids) => ids,
                                                                    Err(e) => {
                                                                        error!(
                                                                            "hot.dev: WORKER {} maintenance: call_retention_cleanup failed to list root orgs: {}",
                                                                            worker_id, e
                                                                        );
                                                                        Vec::new()
                                                                    }
                                                                };
                                                                for root_id in org_ids.clone() {
                                                                    match hot::db::Org::list_children(db, &root_id).await {
                                                                        Ok(children) => {
                                                                            org_ids.extend(children.into_iter().map(|child| child.org_id));
                                                                        }
                                                                        Err(e) => {
                                                                            error!(
                                                                                "hot.dev: WORKER {} maintenance: call_retention_cleanup failed to list children for org {}: {}",
                                                                                worker_id, root_id, e
                                                                            );
                                                                        }
                                                                    }
                                                                }
                                                                org_ids.sort_unstable();
                                                                org_ids.dedup();
                                                                for org_id in &org_ids {
                                                                    let days = hot::db::subscription::call_deletion_days_for_org_or(db, org_id, no_plan_days).await;
                                                                    apply_org_call_retention(db, worker_id, org_id, days, 10_000).await;
                                                                }
                                                            }
                                                        }
                                                        "blob_cleanup" => {
                                                            // TTL-expired refs (expires_at) across all sources.
                                                            match hot::db::blob::deactivate_expired_refs(db).await {
                                                                Ok(n) if n > 0 => {
                                                                    info!("hot.dev: WORKER {} maintenance: blob_cleanup deactivated {} TTL-expired ref(s)", worker_id, n);
                                                                }
                                                                Ok(_) => {}
                                                                Err(e) => {
                                                                    error!("hot.dev: WORKER {} maintenance: blob_cleanup ref expiry failed: {}", worker_id, e);
                                                                }
                                                            }
                                                            // Physical GC needs the blob store (storage byte deletion).
                                                            // 24h grace after last reference closes the dedupe-vs-GC race.
                                                            if let Some(store) = &blob_store_ref {
                                                                let grace_cutoff = chrono::Utc::now() - chrono::Duration::hours(24);
                                                                match store.gc_objects(grace_cutoff, 1_000).await {
                                                                    Ok(n) if n > 0 => {
                                                                        info!("hot.dev: WORKER {} maintenance: blob_cleanup deleted {} unreferenced blob object(s)", worker_id, n);
                                                                    }
                                                                    Ok(_) => {}
                                                                    Err(e) => {
                                                                        error!("hot.dev: WORKER {} maintenance: blob_cleanup object GC failed: {}", worker_id, e);
                                                                    }
                                                                }
                                                            }
                                                        }
                                                        "sqlite_maintenance" => {
                                                            if let hot::db::DatabasePool::Sqlite(pool) = db.as_ref() {
                                                                match hot::db::sqlite::run_maintenance(
                                                                    pool,
                                                                    &worker_conf_ref,
                                                                )
                                                                .await
                                                                {
                                                                    Ok(stats) => {
                                                                        if stats.wal_checkpointed_pages > 0
                                                                            || stats.incremental_vacuum_pages_freed
                                                                                > 0
                                                                        {
                                                                            info!(
                                                                                "hot.dev: WORKER {} maintenance: sqlite checkpointed {} WAL page(s), incremental_vacuum {} page(s)",
                                                                                worker_id,
                                                                                stats.wal_checkpointed_pages,
                                                                                stats.incremental_vacuum_pages_freed
                                                                            );
                                                                        }
                                                                    }
                                                                    Err(e) => {
                                                                        error!(
                                                                            "hot.dev: WORKER {} maintenance: sqlite_maintenance failed: {}",
                                                                            worker_id, e
                                                                        );
                                                                    }
                                                                }
                                                            }
                                                        }
                                                        other => {
                                                            warn!("hot.dev: WORKER {} maintenance: unknown task '{}'", worker_id, other);
                                                        }
                                                    }
                                                }
                                            } else {
                                                error!("hot.dev: WORKER {} cannot process maintenance: no database connection", worker_id);
                                            }
                                        },
                                        _ => {
                                            warn!("hot.dev: WORKER {} received unknown message type '{}' on event queue", worker_id, msg_type);
                                        }
                                    }

                                    // Return some value as the processing result
                                    Ok(()) as Result<(), Box<dyn std::error::Error + Send + Sync>>
                                }
                            })).await {
                                Ok(Some(_)) => {
                                },
                                Ok(None) => {
                                    // No events in queue - continue to next iteration
                                },
                                Err(e) => {
                                    // An ordinary processing error leaves the
                                    // Redis entry pending for this consumer's
                                    // retry, which is no recovered delivery
                                    // (see `OwnRetries`). Noted before any
                                    // await: the retry can be read at once.
                                    // Not when another worker has the entry:
                                    // it comes back only if that one stops.
                                    let claim_lost = matches!(
                                        claim.as_ref().map(|claim| *claim.borrow()),
                                        Some(Some(ClaimLoss::Lost))
                                    );
                                    if let (Some(hot::queue::QueueProcessingError::WorkerError(_)), Some(delivery_id), false) =
                                        (e.downcast_ref::<hot::queue::QueueProcessingError>(), redis_delivery_id.as_deref(), claim_lost)
                                    {
                                        crash_quarantine_clone.note_own_retry(delivery_id);
                                    }
                                    debug!("hot.dev: WORKER {} error processing event: {}", worker_id, e);
                                    if let (Some(hot::queue::QueueProcessingError::DeadLettered(message)), Some(db)) =
                                        (e.downcast_ref::<hot::queue::QueueProcessingError>(), db_clone.as_ref())
                                    {
                                        settle_dead_lettered_event_runs(db, message.payload()).await;
                                    }
                                }
                            }
                            }
                            ClaimedWorkerQueue::Alert(lease) => {
                                // Process ONE alert delivery from hot:alert queue (if any)
                                // This allows main workers to help with alert processing when idle
                                if let Some(ref db_ref) = db_clone {
                                    let watched = alert_watch_clone.begin(&lease);
                                    let result = lease
                                        .process(|message| {
                                            let db = db_ref.clone();
                                            let senders = Arc::clone(&notification_senders_clone);
                                            async move {
                                                process_alert_delivery_message(
                                                    worker_id, db, senders, message,
                                                )
                                                .await
                                            }
                                        })
                                        .await;
                                    watched.end(&result);
                                    if let Err(e) = result {
                                        tracing::debug!(
                                            "hot.dev: WORKER {} alert queue error: {}",
                                            worker_id,
                                            e
                                        );
                                    }
                                }
                            }
                            ClaimedWorkerQueue::Email(lease) => {
                                // Process ONE app email from hot:email queue (if any)
                                if let Some(ref db_ref) = db_clone {
                                    let db = db_ref.clone();
                                    let senders = Arc::clone(&notification_senders_clone);
                                    let _watched = email_watch_clone.begin(&lease);
                                    process_email_lease(worker_id, db, senders, lease).await;
                                }
                            }
                        }
                    };
                    contain_delivery_panic("event executor", delivery).await;
                }

                Ok(())
            },
        );

        worker_handles.push(handle);
    }

    // Wait for SIGINT or SIGTERM
    if let Some(db) = &db {
        crate::alert_worker::spawn_alert_worker(
            db.clone(),
            worker_conf.clone(),
            crate::alert_worker::AlertWorkerConfig::default(),
            shutdown_rx.clone(),
        );
    }

    let restart_reason = tokio::select! {
        _ = hot::signal::shutdown_signal() => None,
        _ = hot::execution_watchdog::events().restart_requested() => Some("Blocking execution ceiling exhausted"),
        // A supervised task (see `spawn_supervised_worker_task`) stayed down.
        _ = worker_task_gave_up().notified() => Some("A worker task kept panicking"),
    };
    let worker_shutdown_timeout = worker_shutdown_drain_timeout(hot::env::is_local_dev());
    let restarting = restart_reason.is_some();
    if let Some(reason) = restart_reason {
        let restart_watchdog_timeout = std::time::Duration::from_secs(shutdown_timeout)
            .saturating_add(worker_shutdown_timeout)
            .saturating_add(UNSTARTED_HAND_BACK_TIMEOUT.saturating_mul(2))
            .saturating_add(CONSUMER_UNREGISTER_TOTAL_TIMEOUT)
            .saturating_add(SHUTDOWN_FLUSH_TIMEOUT.saturating_mul(2))
            .saturating_add(std::time::Duration::from_secs(30));
        error!(
            "{reason}; draining before supervisor restart (watchdog: {}s)",
            restart_watchdog_timeout.as_secs()
        );
        tokio::spawn(async move {
            tokio::time::sleep(restart_watchdog_timeout).await;
            std::process::exit(75);
        });
    }
    info!("hot.dev: WORKER received shutdown signal");

    // Phase 1: Stop claimers first so the graceful drain only waits on work
    // that had already started executing before shutdown.
    let _ = shutdown_tx.send(true);

    // Phase 2: Initiate graceful shutdown and wait for active runs to complete
    if let Err(e) = shutdown_coordinator
        .initiate_shutdown(
            db.as_ref().map(|d| d.as_ref()),
            matches!(queue_type, QueueType::Memory),
        )
        .await
    {
        error!("hot.dev: WORKER graceful shutdown error: {}", e);
    }
    debug!(
        "hot.dev: WORKER graceful shutdown flag set: {}",
        shutdown_coordinator.is_shutting_down()
    );

    info!(
        "hot.dev: WORKER waiting for workers to complete (timeout: {}s)",
        worker_shutdown_timeout.as_secs()
    );
    // The hot:event deliveries still running when the drain timed out.
    let mut interrupted_event_deliveries = Vec::new();
    let workers_drained =
        match tokio::time::timeout(worker_shutdown_timeout, join_all(&mut worker_handles)).await {
            Ok(results) => {
                info!("hot.dev: WORKER all workers completed gracefully");
                for (i, result) in results.into_iter().enumerate() {
                    if let Err(e) = result {
                        error!("hot.dev: WORKER {} task error: {}", i, e);
                    }
                }
                true
            }
            Err(_) => {
                warn!(
                    "hot.dev: WORKER shutdown timeout ({}s), aborting remaining worker tasks",
                    worker_shutdown_timeout.as_secs()
                );
                // Read before the abort, which ends each delivery's listing
                // with its executor.
                interrupted_event_deliveries = running_event_deliveries.snapshot();
                for handle in &worker_handles {
                    handle.abort();
                }
                false
            }
        };
    let tasks_stopped =
        workers_drained || worker_tasks_stopped(&worker_handles, WORKER_ABORT_SETTLE).await;
    drop(worker_handles);

    // Ensure the Redis janitor is stopped before handing back pending
    // deliveries or unregistering consumers so it cannot XAUTOCLAIM entries
    // onto our consumer while shutdown is draining it.
    if let Some(mut handle) = janitor_handle.take()
        && tokio::time::timeout(std::time::Duration::from_secs(2), &mut handle)
            .await
            .is_err()
    {
        handle.abort();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), handle).await;
    }

    if !workers_drained {
        warn!("hot.dev: WORKER workers were aborted; only idle consumers will be unregistered");
    }
    let hand_back = shutdown_hand_back(tasks_stopped, restarting);
    if !hand_back.unstarted {
        warn!(
            "hot.dev: WORKER tasks still running after the abort; claimed deliveries stay pending until reclaimed"
        );
    }
    const PER_QUEUE_HAND_BACK_CAP: std::time::Duration = std::time::Duration::from_secs(3);
    // One budget for the whole pass: a queue that is down must not hold the
    // exit for each delivery in turn, and queues run concurrently so one
    // stalled stream cannot starve the others.
    let final_hand_back = async {
        if hand_back.unstarted {
            // No claimer or executor is left, so nothing this consumer
            // holds unstarted will be started here. After an abort that
            // includes the leases the executors never received. A delivery
            // whose handlers started is not among them: its queue refuses
            // it (see `ShutdownHandBack` for why it stays pending).
            let handoff_futures = [
                ("hot:request handoff", &request_claimed_rx),
                ("hot:event handoff", &event_claimed_rx),
                ("notification handoff", &notification_claimed_rx),
            ]
            .into_iter()
            .map(|(channel, claimed_rx)| async move {
                let leftovers = hand_back_channel_leftovers(channel, claimed_rx).await;
                if leftovers > 0 {
                    info!(
                        "hot.dev: WORKER gave up {} claimed deliveries left in the {}",
                        leftovers, channel
                    );
                }
            });
            join_all(handoff_futures).await;

            // Then what the consumers hold without a lease: a prefetch
            // buffer its claimer did not get to release, and first
            // deliveries a dropped lease left pending.
            let mut drained_queues = vec![
                ("hot:event", &event_queue, &admin_event_name),
                ("hot:request", &request_queue, &admin_request_name),
            ];
            if db.is_some() {
                drained_queues.push(("hot:alert", &alert_queue, &admin_alert_name));
                drained_queues.push(("hot:email", &email_queue, &admin_email_name));
            }
            let release_futures = drained_queues
                .into_iter()
                .map(|(queue_name, queue, consumer_name)| async move {
                    let q = queue.clone().with_consumer_name(consumer_name.clone());
                    if tokio::time::timeout(
                        PER_QUEUE_HAND_BACK_CAP,
                        release_unstarted_deliveries(queue_name, &q),
                    )
                    .await
                    .is_err()
                    {
                        warn!(
                            "hot.dev: WORKER timed out releasing unstarted deliveries on {} after {}s",
                            queue_name,
                            PER_QUEUE_HAND_BACK_CAP.as_secs()
                        );
                    }
                });
            join_all(release_futures).await;
        }
        if hand_back.own_retries {
            let mut retry_queues: Vec<(&str, _, Vec<String>)> = vec![
                (
                    "hot:event",
                    event_queue
                        .clone()
                        .with_consumer_name(admin_event_name.clone()),
                    crash_quarantine.own_retries_pending(),
                ),
                // The other queues' retries wait out an orphan idle too. Not
                // hot:email: its retries are delayed requeues (see the
                // executors), which any worker promotes.
                (
                    "hot:request",
                    request_queue
                        .clone()
                        .with_consumer_name(admin_request_name.clone()),
                    request_watch.own_retries.pending(),
                ),
            ];
            if db.is_some() {
                retry_queues.push((
                    "hot:alert",
                    alert_queue
                        .clone()
                        .with_consumer_name(admin_alert_name.clone()),
                    alert_watch.own_retries.pending(),
                ));
            }
            let retry_futures =
                retry_queues
                    .into_iter()
                    .map(|(queue_name, queue, pending)| async move {
                        if tokio::time::timeout(
                            PER_QUEUE_HAND_BACK_CAP,
                            hand_back_own_retries(queue_name, &queue, &pending),
                        )
                        .await
                        .is_err()
                        {
                            warn!(
                                "hot.dev: WORKER timed out handing back retries on {} after {}s",
                                queue_name,
                                PER_QUEUE_HAND_BACK_CAP.as_secs()
                            );
                        }
                    });
            join_all(retry_futures).await;
        }
    };
    if tokio::time::timeout(UNSTARTED_HAND_BACK_TIMEOUT, final_hand_back)
        .await
        .is_err()
    {
        warn!(
            "hot.dev: WORKER ran out of time handing deliveries back; the rest stay pending until reclaimed"
        );
    }
    let unregister_all = async {
        let mut queues = vec![
            (
                "hot:event",
                event_queue
                    .clone()
                    .with_consumer_name(admin_event_name.clone()),
            ),
            (
                "hot:request",
                request_queue
                    .clone()
                    .with_consumer_name(admin_request_name.clone()),
            ),
            (
                "hot:response",
                response_queue
                    .clone()
                    .with_consumer_name(admin_response_name.clone()),
            ),
        ];
        if db.is_some() {
            queues.push((
                "hot:alert",
                alert_queue
                    .clone()
                    .with_consumer_name(admin_alert_name.clone()),
            ));
            queues.push((
                "hot:email",
                email_queue
                    .clone()
                    .with_consumer_name(admin_email_name.clone()),
            ));
        }
        join_all(queues.into_iter().map(|(queue_name, queue)| async move {
            let _ = tokio::time::timeout(
                PER_QUEUE_HAND_BACK_CAP,
                unregister_idle_consumer(queue_name, &queue),
            )
            .await;
        }))
        .await;
    };
    if tokio::time::timeout(CONSUMER_UNREGISTER_TOTAL_TIMEOUT, unregister_all)
        .await
        .is_err()
    {
        warn!(
            "hot.dev: WORKER timed out unregistering idle consumers after {}s",
            CONSUMER_UNREGISTER_TOTAL_TIMEOUT.as_secs()
        );
    }

    // Phase 3: Flush emitter/publisher after workers have stopped
    if let Some(emitter) = &emitter {
        debug!("hot.dev: WORKER shutting down emitter to flush remaining events");
        match tokio::time::timeout(SHUTDOWN_FLUSH_TIMEOUT, emitter.shutdown()).await {
            Ok(Ok(())) => debug!("hot.dev: WORKER emitter shutdown complete"),
            Ok(Err(e)) => error!("hot.dev: WORKER emitter shutdown error: {}", e),
            Err(_) => warn!(
                "hot.dev: WORKER emitter shutdown timed out after {}s",
                SHUTDOWN_FLUSH_TIMEOUT.as_secs()
            ),
        }
    }

    if let Some(publisher) = &event_publisher {
        debug!("hot.dev: WORKER shutting down event publisher");
        match tokio::time::timeout(SHUTDOWN_FLUSH_TIMEOUT, publisher.shutdown()).await {
            Ok(Ok(())) => debug!("hot.dev: WORKER event publisher shutdown complete"),
            Ok(Err(e)) => error!("hot.dev: WORKER event publisher shutdown error: {}", e),
            Err(_) => warn!(
                "hot.dev: WORKER event publisher shutdown timed out after {}s",
                SHUTDOWN_FLUSH_TIMEOUT.as_secs()
            ),
        }
    }

    // The last act: it bounds the life of this process, so everything that
    // may take its time (the consumers above, the flushes) is done. The
    // deliveries stay this consumer's pending entries until another worker
    // takes them over, which is why its consumer stayed registered.
    if hands_back_interrupted(hand_back, workers_drained, standalone_process)
        && tokio::time::timeout(
            UNSTARTED_HAND_BACK_TIMEOUT,
            hand_back_interrupted_deliveries(
                &event_queue
                    .clone()
                    .with_consumer_name(admin_event_name.clone()),
                &interrupted_event_deliveries,
            ),
        )
        .await
        .is_err()
    {
        warn!(
            "hot.dev: WORKER timed out handing back interrupted deliveries after {}s",
            UNSTARTED_HAND_BACK_TIMEOUT.as_secs()
        );
    }

    info!("hot.dev: WORKER shutdown complete");
    if restarting {
        std::process::exit(75);
    }

    Ok(())
}

/// Apply call retention and corresponding blob-ref deactivation for one org.
///
/// Guards `days <= 0`, captures the retention cutoff *before* deleting calls
/// (so calls created while deletion runs never lose their blob refs), and skips
/// blob-ref deactivation if env lookup or call deletion fails.
async fn apply_org_call_retention(
    db: &DatabasePool,
    worker_id: usize,
    org_id: &Uuid,
    days: i32,
    batch_size: i64,
) {
    if days <= 0 {
        return;
    }

    let env_ids = match hot::db::Env::get_ids_for_org(db, org_id).await {
        Ok(env_ids) => env_ids,
        Err(e) => {
            error!(
                "hot.dev: WORKER {} maintenance: failed to list envs for org {} during call retention: {}",
                worker_id, org_id, e
            );
            return;
        }
    };

    // Capture cutoff *before* deleting calls so a call written after deletion
    // starts is never left pointing at a deactivated blob ref.
    let cutoff = chrono::Utc::now() - chrono::Duration::days(days as i64);

    match hot::db::call::Call::delete_older_than_for_org(db, &env_ids, days, batch_size).await {
        Ok(count) if count > 0 => {
            info!(
                "hot.dev: WORKER {} maintenance: call retention cleanup for org {} deleted {} rows (>{} days)",
                worker_id, org_id, count, days
            );
        }
        Ok(_) => {}
        Err(e) => {
            error!(
                "hot.dev: WORKER {} maintenance: call retention cleanup for org {} failed: {}",
                worker_id, org_id, e
            );
            // Do NOT deactivate call blob refs when call deletion failed;
            // surviving call rows still reference those blobs.
            return;
        }
    }

    match hot::db::blob::deactivate_call_refs_older_than(
        &db.with_scope(DatabaseScope::Maintenance {
            operation: MaintenanceOperation::BlobGc,
            org_id: None,
        }),
        *org_id,
        cutoff,
        batch_size,
    )
    .await
    {
        Ok(n) if n > 0 => {
            info!(
                "hot.dev: WORKER {} maintenance: deactivated {} expired call blob ref(s) for org {}",
                worker_id, n, org_id
            );
        }
        Ok(_) => {}
        Err(e) => {
            error!(
                "hot.dev: WORKER {} maintenance: call blob ref deactivation for org {} failed: {}",
                worker_id, org_id, e
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hot::val;

    #[tokio::test]
    async fn quota_parked_events_wait_for_limit_change_without_queue_churn() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let ctx = hot::lang::event::ExecutionContext::new(
            data.run_id,
            data.stream_id,
            4,
            Some(data.env_id),
            Some(data.org_id),
            Some(data.user_id),
            Some(data.build_id),
        );
        let event = hot::lang::event::Event::new(
            data.env_id,
            data.stream_id,
            "quota-test".into(),
            Val::Null,
        );
        let message = EventMessage {
            id: event.event_id,
            head: AHashMap::new(),
            body: hot::lang::event::EventMessageBody {
                event,
                execution_context: ctx,
            },
        };
        let epoch = hot::db::Run::admission_epoch(&db, data.org_id)
            .await
            .unwrap();
        park_event_with_epoch(&db, &message, Some(&epoch))
            .await
            .unwrap();
        let queue = ProcessingQueue::<Message>::new(
            QueueType::Memory,
            format!("quota-park-{}", Uuid::now_v7()),
            None,
            Serialization::Json,
        )
        .unwrap();
        for _ in 0..3 {
            replay_parked_events(&db, &queue).await.unwrap();
            assert!(queue.is_empty().await.unwrap());
        }
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE org SET features=? WHERE org_id=?")
            .bind("{\"runs_per_month\":1000}")
            .bind(data.org_id)
            .execute(pool)
            .await
            .unwrap();
        replay_parked_events(&db, &queue).await.unwrap();
        assert_eq!(queue.dequeue().await.unwrap().unwrap().id, message.id);
        assert!(queue.is_empty().await.unwrap());
    }

    #[tokio::test]
    async fn reparking_during_replay_lease_survives_trailing_delete() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let ctx = hot::lang::event::ExecutionContext::new(
            data.run_id,
            data.stream_id,
            4,
            Some(data.env_id),
            Some(data.org_id),
            Some(data.user_id),
            Some(data.build_id),
        );
        let event = hot::lang::event::Event::new(
            data.env_id,
            data.stream_id,
            "quota-race-test".into(),
            Val::Null,
        );
        let message = EventMessage {
            id: event.event_id,
            head: AHashMap::new(),
            body: hot::lang::event::EventMessageBody {
                event,
                execution_context: ctx,
            },
        };
        park_event_with_epoch(&db, &message, Some("epoch-1"))
            .await
            .unwrap();

        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };

        // Simulate `replay_parked_events` leasing the row (now + 90s) before
        // enqueueing and running its trailing guarded DELETE.
        let replay_lease = chrono::Utc::now() + chrono::Duration::seconds(90);
        sqlx::query("UPDATE parked_event SET leased_until = ? WHERE message_id = ?")
            .bind(replay_lease)
            .bind(message.id)
            .execute(pool)
            .await
            .unwrap();

        // Worker claims the replayed message and re-parks it under a new epoch
        // before the replay's trailing DELETE executes.
        park_event_with_epoch(&db, &message, Some("epoch-2"))
            .await
            .unwrap();

        // Replay's trailing guarded DELETE must not delete the re-parked row.
        let deleted =
            sqlx::query("DELETE FROM parked_event WHERE message_id = $1 AND leased_until = $2")
                .bind(message.id)
                .bind(replay_lease)
                .execute(pool)
                .await
                .unwrap()
                .rows_affected();
        assert_eq!(
            deleted, 0,
            "trailing replay delete must not drop re-parked row"
        );

        let (count, stored_epoch): (i64, Option<String>) = sqlx::query_as(
            "SELECT COUNT(*), MAX(quota_epoch) FROM parked_event WHERE message_id = ?",
        )
        .bind(message.id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
        assert_eq!(stored_epoch.as_deref(), Some("epoch-2"));
    }

    #[tokio::test]
    async fn find_all_deployed_builds_for_env_returns_over_ten_active_and_propagates_errors() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();

        // Seed 12 active projects with ready deployed builds, plus 1 inactive
        // project whose build was left deployed=1.
        let mut expected_build_ids = std::collections::HashSet::new();
        // `insert_test_data` may have created a project/build; inspect what's deployed first.
        for existing in find_all_deployed_builds_for_env(&db, &data.env_id)
            .await
            .unwrap()
        {
            expected_build_ids.insert(existing.build_id);
        }

        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };

        for i in 0..12 {
            let project_id = Uuid::now_v7();
            let build_id = Uuid::now_v7();
            Project::insert_project(
                &db,
                &project_id,
                &data.env_id,
                &format!("proj-{i}"),
                &data.user_id,
            )
            .await
            .unwrap();
            Build::insert_build(
                &db,
                &build_id,
                &project_id,
                &format!("hash-{i}"),
                100,
                1,
                &data.user_id,
            )
            .await
            .unwrap();
            sqlx::query(
                "UPDATE build SET deployed = 1, runtime_status = 'ready' WHERE build_id = ?",
            )
            .bind(build_id)
            .execute(pool)
            .await
            .unwrap();
            expected_build_ids.insert(build_id);
        }

        // Inactive project with deployed build must be excluded.
        let inactive_project_id = Uuid::now_v7();
        let inactive_build_id = Uuid::now_v7();
        Project::insert_project(
            &db,
            &inactive_project_id,
            &data.env_id,
            "proj-inactive",
            &data.user_id,
        )
        .await
        .unwrap();
        Build::insert_build(
            &db,
            &inactive_build_id,
            &inactive_project_id,
            "hash-inactive",
            100,
            1,
            &data.user_id,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE build SET deployed = 1, runtime_status = 'ready' WHERE build_id = ?")
            .bind(inactive_build_id)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("UPDATE project SET active = 0 WHERE project_id = ?")
            .bind(inactive_project_id)
            .execute(pool)
            .await
            .unwrap();

        let builds = find_all_deployed_builds_for_env(&db, &data.env_id)
            .await
            .unwrap();
        let actual_build_ids: std::collections::HashSet<Uuid> =
            builds.iter().map(|b| b.build_id).collect();
        assert!(actual_build_ids.len() >= 12);
        assert_eq!(actual_build_ids, expected_build_ids);
        assert!(!actual_build_ids.contains(&inactive_build_id));

        // Closing the pool must surface an Err instead of silently returning empty.
        pool.close().await;
        assert!(
            find_all_deployed_builds_for_env(&db, &data.env_id)
                .await
                .is_err()
        );
    }

    #[test]
    fn dev_context_secrets_are_masked_in_runs() {
        let credential = val!({"registry": "ghcr.io", "username": "bot", "token": "ghp_tok"});
        let mut dev_ctx = AHashMap::new();
        dev_ctx.insert("regpull".to_string(), credential.clone());
        dev_ctx.insert("greeting".to_string(), Val::from("hello"));
        dev_ctx.insert(
            hot::lang::hot::ctx::LOADED_SECRET_KEYS.to_string(),
            Val::from(vec![Val::from("regpull")]),
        );

        let mut storage = AHashMap::new();
        let secret_values = hot::lang::masking::SecretValues::default();
        merge_dev_context(&dev_ctx, &mut storage, &secret_values);

        assert_eq!(storage.get("regpull"), Some(&credential));
        assert_eq!(storage.get("greeting"), Some(&Val::from("hello")));
        assert!(!storage.contains_key(hot::lang::hot::ctx::LOADED_SECRET_KEYS));
        let no_hashes = ahash::AHashSet::new();
        let mask = hot::lang::masking::RecordMask::new(&secret_values, &no_hashes);
        assert_eq!(mask.mask_val(credential), Val::from("<secret>"));
        assert_eq!(
            mask.mask_val(Val::from("ghp_tok")),
            Val::from("<secret>"),
            "fields read from the secret are masked too"
        );
        assert_eq!(
            mask.mask_val(Val::from("hello")),
            Val::from("hello"),
            "only the secret's values are masked"
        );
    }

    #[tokio::test]
    async fn run_result_write_timeout_bounds_a_stuck_flush() {
        let started = std::time::Instant::now();
        let result = bounded_run_result_write(
            std::time::Duration::from_millis(20),
            std::future::pending::<Result<(), String>>(),
        )
        .await;

        assert!(result.is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(
            bounded_run_result_write(
                std::time::Duration::from_secs(1),
                std::future::ready(Ok::<_, String>(())),
            )
            .await
            .unwrap(),
            Ok(())
        );
    }

    #[test]
    fn duplicate_function_routing_honors_exact_endpoint_build() {
        let first = Uuid::now_v7();
        let second = Uuid::now_v7();

        assert!(!build_matches_exact_target(first, Some(second)));
        assert!(build_matches_exact_target(second, Some(second)));
        assert!(build_matches_exact_target(first, None));
    }

    #[test]
    fn execution_service_keys_do_not_cross_tenant_scopes() {
        let org_a = Uuid::now_v7();
        let org_b = Uuid::now_v7();
        let env_a = Uuid::now_v7();
        let env_b = Uuid::now_v7();
        let project_a = Uuid::now_v7();
        let project_b = Uuid::now_v7();

        assert_ne!(
            TenantStoreKey {
                org_id: org_a,
                env_id: env_a,
            },
            TenantStoreKey {
                org_id: org_b,
                env_id: env_a,
            }
        );
        assert_ne!(
            TenantStoreKey {
                org_id: org_a,
                env_id: env_a,
            },
            TenantStoreKey {
                org_id: org_a,
                env_id: env_b,
            }
        );
        assert_ne!(
            TenantContextKey {
                org_id: org_a,
                env_id: env_a,
                project_id: project_a,
            },
            TenantContextKey {
                org_id: org_a,
                env_id: env_a,
                project_id: project_b,
            }
        );
    }

    #[test]
    fn tenant_context_cache_expires_and_evicts_decrypted_values() {
        let org_id = Uuid::now_v7();
        let env_id = Uuid::now_v7();
        let oldest_key = TenantContextKey {
            org_id,
            env_id,
            project_id: Uuid::now_v7(),
        };
        let current_key = TenantContextKey {
            org_id,
            env_id,
            project_id: Uuid::now_v7(),
        };
        let mut contexts = AHashMap::new();
        contexts.insert(
            oldest_key,
            CachedTenantContext {
                values: AHashMap::new(),
                loaded_at: std::time::Instant::now() - std::time::Duration::from_secs(2),
            },
        );
        contexts.insert(
            current_key,
            CachedTenantContext {
                values: AHashMap::new(),
                loaded_at: std::time::Instant::now(),
            },
        );

        WorkerExecutionServices::purge_expired_contexts(
            &mut contexts,
            std::time::Duration::from_secs(1),
        );
        assert!(!contexts.contains_key(&oldest_key));
        assert!(contexts.contains_key(&current_key));

        let next_key = TenantContextKey {
            org_id,
            env_id,
            project_id: Uuid::now_v7(),
        };
        WorkerExecutionServices::evict_oldest_context_if_full(&mut contexts, 1);
        contexts.insert(
            next_key,
            CachedTenantContext {
                values: AHashMap::new(),
                loaded_at: std::time::Instant::now(),
            },
        );
        assert_eq!(contexts.len(), 1);
        assert!(contexts.contains_key(&next_key));
    }

    async fn migrated_sqlite_file_db() -> (DatabasePool, PathBuf) {
        let db_path =
            std::env::temp_dir().join(format!("hot-worker-test-{}.sqlite", Uuid::new_v4()));
        let db_uri = format!("sqlite:{}", db_path.display());
        let conf = val!({
            "db": {
                "uri": db_uri,
                "schema": "hot",
            },
        });

        hot::db::run_migrations(&conf)
            .await
            .expect("migrations should run");
        let db = hot::db::create_db_pool(&conf)
            .await
            .expect("db pool should open");

        (db, db_path)
    }

    fn test_message() -> Message {
        Message {
            id: Uuid::now_v7(),
            head: val!({
                "__type": "RequestMessage",
            }),
            body: val!({
                "ok": true,
            }),
        }
    }

    #[tokio::test]
    async fn requeued_orphans_keep_their_handler_runs_for_the_redelivery() {
        use hot::db::run::{Run, RunStatus, RunType};

        let (db, db_path) = migrated_sqlite_file_db().await;
        let data = hot::db::insert_test_data(&db)
            .await
            .expect("test data should insert");
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        // Two orphaned events in one stream, each with the handler run it was
        // executing, beside another run of the stream.
        let mut handler_runs = Vec::new();
        for _ in 0..2 {
            let event_id = Uuid::now_v7();
            hot::db::Event::insert_event(
                &db,
                &event_id,
                &data.env_id,
                &data.stream_id,
                "demo:event",
                &serde_json::json!({}),
                chrono::Utc::now(),
                &data.user_id,
                None,
            )
            .await
            .unwrap();
            let run_id = Uuid::now_v7();
            Run::insert_run(
                &db,
                &run_id,
                &data.env_id,
                &data.stream_id,
                Some(&data.build_id),
                RunType::Event.as_id(),
                None,
                &data.user_id,
                None,
                None,
            )
            .await
            .unwrap();
            sqlx::query("UPDATE run SET event_id = ? WHERE run_id = ?")
                .bind(event_id)
                .bind(run_id)
                .execute(pool)
                .await
                .unwrap();
            handler_runs.push((event_id, run_id));
        }
        sqlx::query("UPDATE run SET status_id = 1 WHERE run_id = ?")
            .bind(data.run_id)
            .execute(pool)
            .await
            .unwrap();
        let status = async |run_id: Uuid| Run::get_run(&db, &run_id).await.unwrap().status_id;
        let orphan = |event_id: Uuid| OrphanedMessageIds {
            event_id,
            stream_id: Some(data.stream_id),
        };

        settle_orphaned_event_runs(
            &db,
            handler_runs.iter().map(|(event_id, _)| orphan(*event_id)),
            "requeued",
            OrphanedEvents::Requeued,
        )
        .await;
        for (_, run_id) in &handler_runs {
            assert_eq!(status(*run_id).await, RunStatus::PendingRetry.as_id());
        }
        // Nothing redelivers the rest of the stream.
        assert_eq!(status(data.run_id).await, RunStatus::Failed.as_id());

        // A dead-lettered event is never redelivered: its held run fails.
        let (dead_event, dead_run) = handler_runs[0];
        settle_orphaned_event_runs(
            &db,
            [orphan(dead_event)],
            "dead-lettered",
            OrphanedEvents::DeadLettered,
        )
        .await;
        assert_eq!(status(dead_run).await, RunStatus::Failed.as_id());
        assert_eq!(
            status(handler_runs[1].1).await,
            RunStatus::PendingRetry.as_id()
        );

        pool.close().await;
        let _ = std::fs::remove_file(db_path);
    }

    /// The Redis queue hands back the payload of an event it dead-letters:
    /// the event's own runs fail, one left running by a worker that died and
    /// one held for a redelivery that will not come; the stream's other runs,
    /// such as the one that sent the event, go on.
    #[tokio::test]
    async fn dead_lettered_event_fails_only_its_own_runs() {
        use hot::db::run::{Run, RunStatus, RunType};

        let (db, db_path) = migrated_sqlite_file_db().await;
        let data = hot::db::insert_test_data(&db)
            .await
            .expect("test data should insert");
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let event_id = Uuid::now_v7();
        hot::db::Event::insert_event(
            &db,
            &event_id,
            &data.env_id,
            &data.stream_id,
            "demo:event",
            &serde_json::json!({}),
            chrono::Utc::now(),
            &data.user_id,
            None,
        )
        .await
        .unwrap();
        // A running run and a held one (pending retry with no retry time).
        let mut event_runs = Vec::new();
        for status_id in [RunStatus::Running.as_id(), RunStatus::PendingRetry.as_id()] {
            let run_id = Uuid::now_v7();
            Run::insert_run(
                &db,
                &run_id,
                &data.env_id,
                &data.stream_id,
                Some(&data.build_id),
                RunType::Event.as_id(),
                None,
                &data.user_id,
                None,
                None,
            )
            .await
            .unwrap();
            sqlx::query(
                "UPDATE run SET event_id = ?, status_id = ?, next_retry_at = NULL WHERE run_id = ?",
            )
            .bind(event_id)
            .bind(status_id)
            .bind(run_id)
            .execute(pool)
            .await
            .unwrap();
            event_runs.push(run_id);
        }
        sqlx::query("UPDATE run SET status_id = 1 WHERE run_id = ?")
            .bind(data.run_id)
            .execute(pool)
            .await
            .unwrap();

        let message = Message {
            id: event_id,
            head: val!({}),
            body: val!({"execution_context": {"stream_id": data.stream_id.to_string()}}),
        };
        let payload = zstd::encode_all(
            std::io::Cursor::new(serde_json::to_vec(&message).unwrap()),
            1,
        )
        .unwrap();

        settle_dead_lettered_event_runs(&db, &payload).await;
        let status = async |run_id: Uuid| Run::get_run(&db, &run_id).await.unwrap().status_id;
        for run_id in event_runs {
            assert_eq!(status(run_id).await, RunStatus::Failed.as_id());
        }
        assert_eq!(status(data.run_id).await, RunStatus::Running.as_id());

        pool.close().await;
        let _ = std::fs::remove_file(db_path);
    }

    #[test]
    fn orphaned_message_decompression_is_bounded() {
        let oversized = vec![b'x'; 8 * 1024 * 1024 + 1];
        let compressed = zstd::encode_all(std::io::Cursor::new(oversized), 1).unwrap();
        assert!(extract_ids_from_orphaned_data(&compressed).is_none());
    }

    #[test]
    fn agent_type_from_meta_uses_namespace_for_short_agent_names() {
        let meta = serde_json::json!({"agent": "TeamAgent"});
        assert_eq!(
            agent_type_from_meta(&meta, "team-agent/agent").as_deref(),
            Some("team-agent/agent/TeamAgent")
        );
    }

    #[test]
    fn agent_type_from_meta_preserves_qualified_agent_names() {
        let meta = serde_json::json!({"agent": "demo/agents/LeadQualifier"});
        assert_eq!(
            agent_type_from_meta(&meta, "demo/agents").as_deref(),
            Some("demo/agents/LeadQualifier")
        );
    }

    #[test]
    fn extract_schedule_id_from_event_data_reads_first_arg() {
        let schedule_id = Uuid::now_v7();
        let event_data = val!({
            "fn": "demo/agents/tick",
            "args": [{
                "type": "hot:schedule",
                "schedule_id": schedule_id.to_string(),
            }],
        });

        assert_eq!(
            extract_schedule_id_from_event_data(&event_data),
            Some(schedule_id)
        );

        // A dynamic schedule's event carries the user's args and the id
        // beside them.
        let dynamic = val!({
            "fn": "demo/steps/check-due",
            "args": [{"schedule_id": "not-this-one"}],
            "schedule_id": schedule_id.to_string(),
        });
        assert_eq!(
            extract_schedule_id_from_event_data(&dynamic),
            Some(schedule_id)
        );
    }

    #[tokio::test]
    async fn scheduled_event_agent_type_uses_schedule_id_meta() {
        let (db, _db_path) = migrated_sqlite_file_db().await;
        let test_data = hot::db::insert_test_data(&db)
            .await
            .expect("test data should insert");
        let schedule_id = Uuid::now_v7();
        let meta = serde_json::json!({"agent": "LeadQualifier"});

        Schedule::insert_dynamic_schedule(
            &db,
            &schedule_id,
            &test_data.build_id,
            &hot::db::ScheduleType::Cron("0 * * * * *".to_string()),
            hot::db::SchedulePolicy::self_hosted_default(),
            "demo/agents",
            "tick",
            Some(&meta),
            None,
        )
        .await
        .expect("schedule should insert");

        let event_data = val!({
            "fn": "demo/agents/tick",
            "args": [{
                "type": "hot:schedule",
                "schedule_id": schedule_id.to_string(),
            }],
        });

        assert_eq!(
            extract_agent_type_from_scheduled_event(&db, &test_data.build_id, &event_data).await,
            Some("demo/agents/LeadQualifier".to_string())
        );
    }

    #[tokio::test]
    async fn scheduled_event_agent_type_falls_back_to_target_fn_meta() {
        let (db, _db_path) = migrated_sqlite_file_db().await;
        let test_data = hot::db::insert_test_data(&db)
            .await
            .expect("test data should insert");
        let schedule_id = Uuid::now_v7();
        let meta = serde_json::json!({"agent": "LeadQualifier"});

        Schedule::insert_dynamic_schedule(
            &db,
            &schedule_id,
            &test_data.build_id,
            &hot::db::ScheduleType::Cron("0 * * * * *".to_string()),
            hot::db::SchedulePolicy::self_hosted_default(),
            "demo/agents",
            "tick",
            Some(&meta),
            None,
        )
        .await
        .expect("schedule should insert");

        let event_data = val!({
            "fn": "demo/agents/tick",
            "args": [],
        });

        assert_eq!(
            extract_agent_type_from_scheduled_event(&db, &test_data.build_id, &event_data).await,
            Some("demo/agents/LeadQualifier".to_string())
        );
    }

    #[test]
    fn worker_queue_claimer_count_tracks_notification_queues() {
        assert_eq!(worker_queue_claimer_count(false), 2);
        assert_eq!(worker_queue_claimer_count(true), 4);
    }

    #[test]
    fn worker_handoff_capacity_never_drops_to_zero() {
        assert_eq!(worker_handoff_capacity(0), 1);
        assert_eq!(worker_handoff_capacity(4), 4);
    }

    #[test]
    fn blocking_execution_capacity_bounds_detached_work() {
        assert_eq!(blocking_execution_capacity(0, -1), 2);
        assert_eq!(blocking_execution_capacity(4, -1), 8);
        assert_eq!(blocking_execution_capacity(4, 0), 4);
        assert_eq!(blocking_execution_capacity(4, 2), 4);
        assert_eq!(blocking_execution_capacity(4, 6), 6);
    }

    #[test]
    fn blocking_execution_capacity_clamps_to_semaphore_limit() {
        // Semaphore::new panics above MAX_PERMITS; oversized config must
        // degrade to the largest legal ceiling instead of crashing startup.
        assert_eq!(
            blocking_execution_capacity(4, i64::MAX),
            Semaphore::MAX_PERMITS
        );
        let _ = Semaphore::new(blocking_execution_capacity(4, i64::MAX));
    }

    #[tokio::test]
    async fn blocking_slot_admission_times_out_instead_of_pinning_executor() {
        let slots = Arc::new(Semaphore::new(1));
        // Simulate a detached timed-out VM thread that still holds its permit.
        let held = Arc::clone(&slots)
            .acquire_owned()
            .await
            .expect("permit should be available");

        let err = acquire_blocking_execution_slot(
            Arc::clone(&slots),
            Uuid::now_v7(),
            std::time::Duration::from_millis(20),
        )
        .await
        .expect_err("admission must time out while all permits are held");
        assert!(
            err.contains(BLOCKING_SLOT_TIMEOUT_ERROR),
            "unexpected admission error: {err}"
        );

        drop(held);
        let permit = acquire_blocking_execution_slot(
            slots,
            Uuid::now_v7(),
            std::time::Duration::from_millis(20),
        )
        .await
        .expect("freed capacity must admit immediately");
        drop(permit);
    }

    #[test]
    fn admission_wait_logs_once_a_minute_per_account() {
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        assert!(wait_log_due(a));
        assert!(!wait_log_due(a));
        assert!(wait_log_due(b));
    }

    #[test]
    fn run_admission_defers_only_before_any_handler_side_effects() {
        assert!(should_defer_run_admission(
            "[run-admission] Account suspended",
            false
        ));
        assert!(!should_defer_run_admission(
            "[run-admission] Account suspended",
            true
        ));
        assert!(!should_defer_run_admission("User handler failed", false));
        // User code can put the tag in its own error text; only the engine's
        // admission step may begin an error with it.
        assert!(!should_defer_run_admission(
            "Failed to call function 'handler': Runtime error: Function '[run-admission] x' not found",
            false
        ));
        let admission = hot::lang::runtime::vm::admission_failure(
            hot::lang::runtime::vm::VmError::runtime("[run-admission] Account suspended".into()),
        );
        assert!(should_defer_run_admission(&admission, false));
        let quota = hot::lang::runtime::vm::admission_failure(
            hot::lang::runtime::vm::VmError::runtime("[run-quota] Monthly limit".into()),
        );
        assert!(!should_defer_run_admission(&quota, false));
    }

    /// Pins the escalation contract: the redeliveries after a setup timeout or
    /// failure opt INTO cumulative delivery counting
    /// (their infra requeues would otherwise reset the delivery counter and
    /// loop forever on a deterministic failure), while ordinary
    /// infrastructure retries — the shape used by healthy running-task
    /// deferrals — stay opted out.
    #[test]
    fn setup_and_admission_timeout_redeliveries_opt_into_delivery_counting() {
        for timeout_error in [
            format!("{} after 30s", EVENT_SETUP_TIMEOUT_ERROR),
            format!(
                "{} after 120s resolving handler sources",
                EVENT_SETUP_TIMEOUT_ERROR
            ),
            format!("{} after 30s", BLOCKING_SLOT_TIMEOUT_ERROR),
        ] {
            // They come from before the run started, which the event executor
            // redelivers and, on the last attempt, records as a failed run.
            let error = format!("{timeout_error} {RUN_NOT_STARTED_TOKEN}");
            assert_eq!(run_never_started(&error), Some(timeout_error.as_str()));
            assert!(!is_permanent_setup_failure(&timeout_error));

            let err = worker_counted_redelivery_error(timeout_error.clone(), 0);
            let infra = err
                .downcast_ref::<QueueInfrastructureError>()
                .expect("counted redelivery must remain an infrastructure retry");
            assert!(
                hot::queue::streams::infrastructure_requeue_preserves_delivery_count(
                    &infra.to_string()
                ),
                "redelivery for '{timeout_error}' must opt into delivery counting"
            );
        }

        // The default constructor — used by every other infra retry,
        // including running-task deferrals — must NOT carry the counter.
        let err = worker_infrastructure_retry_error("transient database error", 0);
        let infra = err
            .downcast_ref::<QueueInfrastructureError>()
            .expect("plain infrastructure retry");
        assert!(
            !hot::queue::streams::infrastructure_requeue_preserves_delivery_count(
                &infra.to_string()
            ),
            "plain infrastructure retries must keep the reset-on-requeue behavior"
        );
    }

    #[tokio::test]
    async fn event_setup_watchdog_bounds_pending_preparation() {
        let (setup_tx, setup_rx) = tokio::sync::oneshot::channel();
        let (source_tx, source_rx) = tokio::sync::oneshot::channel();
        let execution = async move {
            let _keep_senders_alive = (setup_tx, source_tx);
            std::future::pending::<Result<(), String>>().await
        };

        // Neither checkpoint fires: the source-resolution window bounds the
        // whole preparation.
        let err = await_event_handler_setup(
            execution,
            setup_rx,
            source_rx,
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(3600),
        )
        .await
        .expect_err("pending setup must hit its wall-clock ceiling");
        assert!(err.contains(EVENT_SETUP_TIMEOUT_ERROR));
        assert!(
            err.contains("resolving handler sources"),
            "a pre-checkpoint hang must be attributed to source resolution: {err}"
        );
    }

    #[tokio::test]
    async fn event_setup_watchdog_rearms_after_source_resolution() {
        let (setup_tx, setup_rx) = tokio::sync::oneshot::channel();
        let (source_tx, source_rx) = tokio::sync::oneshot::channel();
        let execution = async move {
            let _keep_sender_alive = setup_tx;
            source_tx.send(()).unwrap();
            std::future::pending::<Result<(), String>>().await
        };

        // The checkpoint fires immediately, so the post-retrieval window is
        // the binding one even though the retrieval window is enormous.
        let err = await_event_handler_setup(
            execution,
            setup_rx,
            source_rx,
            std::time::Duration::from_secs(3600),
            std::time::Duration::from_millis(20),
        )
        .await
        .expect_err("post-retrieval setup must hit its own wall-clock ceiling");
        assert!(err.contains(EVENT_SETUP_TIMEOUT_ERROR));
        assert!(
            !err.contains("resolving handler sources"),
            "a post-checkpoint hang must not be attributed to source resolution: {err}"
        );
    }

    #[tokio::test]
    async fn event_setup_watchdog_gives_source_retrieval_its_own_budget() {
        let (setup_tx, setup_rx) = tokio::sync::oneshot::channel();
        let (source_tx, source_rx) = tokio::sync::oneshot::channel();
        let execution = async move {
            // Simulate a storage retrieval that legitimately outlives the
            // post-retrieval setup window.
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            source_tx.send(()).unwrap();
            setup_tx.send(()).unwrap();
            Ok(())
        };

        await_event_handler_setup(
            execution,
            setup_rx,
            source_rx,
            std::time::Duration::from_millis(500),
            std::time::Duration::from_millis(20),
        )
        .await
        .expect("a slow retrieval within its own budget must not trip the setup watchdog");
    }

    #[tokio::test]
    async fn event_setup_watchdog_disarms_for_vm_execution() {
        let (setup_tx, setup_rx) = tokio::sync::oneshot::channel();
        let (source_tx, source_rx) = tokio::sync::oneshot::channel();
        let execution = async move {
            source_tx.send(()).unwrap();
            setup_tx.send(()).unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            Ok(())
        };

        await_event_handler_setup(
            execution,
            setup_rx,
            source_rx,
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(10),
        )
        .await
        .expect("the setup ceiling must be disabled once VM execution starts");
    }

    #[test]
    fn event_orphan_reclaim_floor_covers_slot_admission_wait() {
        let run_timeout = std::time::Duration::from_secs(DEFAULT_RUN_TIMEOUT_SECONDS);
        let legal_lifetime_ms = run_timeout
            .saturating_add(EVENT_SOURCE_RETRIEVAL_TIMEOUT)
            .saturating_add(EVENT_SETUP_TIMEOUT)
            .saturating_add(RUN_TIMEOUT_HARD_GRACE)
            .as_millis() as u64;

        // The floor must exceed the longest an un-ACKed SINGLE-handler event
        // can legally be alive on a healthy worker (source retrieval +
        // post-retrieval setup + run budget + hard
        // grace), or reclaim would start a duplicate live execution.
        // Multi-handler events and runs with a longer `timeout` of their own
        // can legally exceed the floor; the PEL-touch keepalive keeps those
        // visibly alive, with this floor as its crash backstop and the claim
        // fence to stop them if the claim lapses — see
        // `min_event_orphan_idle_floor_ms` docs.
        assert!(min_event_orphan_idle_floor_ms(run_timeout) > legal_lifetime_ms);
        assert!(min_event_orphan_idle_floor_ms(std::time::Duration::MAX) > 0);
    }

    #[test]
    fn max_run_timeout_defaults_and_stays_between_the_default_and_the_ceiling() {
        let secs = std::time::Duration::from_secs;
        assert_eq!(get_max_run_timeout(&val!({})), secs(3_600));
        assert_eq!(
            get_max_run_timeout(&val!({"worker": {"max-run-timeout": 1800}})),
            secs(1_800)
        );
        assert_eq!(
            get_max_run_timeout(&val!({"worker": {"max-run-timeout": 0}})),
            secs(3_600)
        );
        // A function may always ask for the default.
        assert_eq!(
            get_max_run_timeout(&val!({"worker": {"run-timeout": 600, "max-run-timeout": 60}})),
            secs(600)
        );
        // A run ends before the maintenance reaper's 25-hour cutoff.
        assert_eq!(
            get_max_run_timeout(&val!({"worker": {"max-run-timeout": 200_000}})),
            secs(86_400)
        );
        assert_eq!(
            get_max_run_timeout(&val!({"worker": {"run-timeout": 100_000}})),
            secs(86_400)
        );
    }

    #[test]
    fn run_budget_takes_the_function_timeout_up_to_the_cap() {
        let secs = std::time::Duration::from_secs;
        let (default, cap) = (secs(300), secs(3_600));

        let none = RunBudget::new(None, default, cap);
        assert_eq!(none.timeout, default);
        assert_eq!(none.timeout_error(), "Run timed out after 300 seconds");
        assert_eq!(RunBudget::new(Some(2), default, cap).timeout, secs(2));
        assert_eq!(
            RunBudget::new(Some(1_800), default, cap).timeout,
            secs(1_800)
        );
        assert_eq!(RunBudget::new(Some(3_600), default, cap).capped_from, None);

        let capped = RunBudget::new(Some(7_200), default, cap);
        assert_eq!(capped.timeout, cap);
        assert_eq!(capped.capped_from, Some(7_200));
        assert_eq!(
            capped.timeout_error(),
            "Run timed out after 3600 seconds (its timeout of 7200 seconds is capped by worker.max-run-timeout)"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn run_stops_at_the_function_budget_then_grants_the_grace() {
        let secs = std::time::Duration::from_secs;
        let default = RunBudget::new(None, secs(300), secs(3_600));
        let started = tokio::time::Instant::now();
        let (budget_tx, budget_rx) = tokio::sync::oneshot::channel();
        let stopped = Arc::new(RunStopNote::default());
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = tokio::spawn(run_must_stop(
            started,
            default,
            budget_rx,
            None,
            std::future::pending(),
            Arc::clone(&stopped),
            Some(Arc::clone(&cancel)),
        ));
        let budget = RunBudget::new(Some(1_800), secs(300), secs(3_600));
        budget_tx.send(budget).unwrap();

        // Past the default, short of the function's own budget.
        tokio::time::sleep(secs(1_799)).await;
        assert!(!cancel.load(std::sync::atomic::Ordering::Relaxed));
        tokio::time::sleep(secs(2)).await;
        assert!(
            cancel.load(std::sync::atomic::Ordering::Relaxed),
            "the cooperative cancel fires at the function's own budget"
        );
        assert_eq!(stopped.reason(), Some(RunStop::TimedOut(budget)));
        assert!(!stop.is_finished(), "the hard grace follows the cancel");

        assert_eq!(stop.await.unwrap(), RunStop::TimedOut(budget));
        assert_eq!(started.elapsed(), secs(1_800) + RUN_TIMEOUT_HARD_GRACE);
    }

    /// A request names a run, or the event whose runs should stop. It may
    /// come before the run does.
    #[tokio::test(start_paused = true)]
    async fn a_cancel_request_stops_a_run_and_gives_the_reason() {
        let secs = std::time::Duration::from_secs;
        let coordinator = ShutdownCoordinator::new(1);
        let request = |target: Uuid, reason: &str, age: chrono::Duration| {
            let requested = (reason.to_string(), chrono::Utc::now() - age);
            coordinator.add_cancel_requests(AHashMap::from_iter([(target, requested)]));
        };
        let (run_id, event_id) = (Uuid::now_v7(), Uuid::now_v7());
        let stopped = Arc::new(RunStopNote::default());
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (_budget_tx, budget_rx) = tokio::sync::oneshot::channel();
        let waiting = coordinator.clone();
        let stop = tokio::spawn(run_must_stop(
            tokio::time::Instant::now(),
            RunBudget::new(None, secs(300), secs(3_600)),
            budget_rx,
            None,
            async move { waiting.cancel_requested(run_id, event_id).await },
            Arc::clone(&stopped),
            Some(Arc::clone(&cancel)),
        ));
        request(Uuid::now_v7(), "Another run", chrono::Duration::zero());
        tokio::time::sleep(secs(1)).await;
        assert_eq!(stopped.reason(), None);
        request(run_id, "Not needed", chrono::Duration::zero());
        assert_eq!(stop.await.unwrap(), RunStop::Cancelled);
        assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(stopped.message(RunStop::Cancelled), "Not needed");

        let of_event = coordinator.cancel_requested(Uuid::now_v7(), event_id);
        request(event_id, "The whole event", chrono::Duration::zero());
        assert_eq!(of_event.await, "The whole event");

        // One from long ago stops nothing, not even a run that waited.
        let late = Uuid::now_v7();
        request(late, "Long ago", chrono::Duration::hours(25));
        request(Uuid::now_v7(), "Now", chrono::Duration::zero());
        let none = coordinator.cancel_requested(late, Uuid::now_v7());
        assert!(tokio::time::timeout(secs(5), none).await.is_err());
    }

    /// What the API writes reaches the runs of a worker.
    #[tokio::test]
    async fn a_worker_finds_new_cancel_requests() {
        let db = hot::db::test_db().await;
        let env_id = hot::db::insert_test_data(&db).await.unwrap().env_id;
        let coordinator = ShutdownCoordinator::new(1);
        let (earlier, later) = (Uuid::now_v7(), Uuid::now_v7());
        let ask = async |run_id: Uuid, reason: &str| {
            hot::db::CancelRequest::create(&db, &env_id, &run_id, reason)
                .await
                .unwrap();
        };
        ask(earlier, "Before the worker").await;
        let found = async {
            let first = coordinator.cancel_requested(earlier, Uuid::nil()).await;
            ask(later, "While it runs").await;
            // The first reason stands.
            ask(later, "Asked again").await;
            (
                first,
                coordinator.cancel_requested(later, Uuid::nil()).await,
            )
        };
        tokio::select! {
            _ = watch_cancel_requests(&db, &coordinator) => unreachable!(),
            found = tokio::time::timeout(std::time::Duration::from_secs(20), found) => {
                let (first, second) = found.expect("the worker reads the requests");
                assert_eq!(first, "Before the worker");
                assert_eq!(second, "While it runs");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn run_budget_keeps_the_default_until_a_budget_arrives() {
        let secs = std::time::Duration::from_secs;
        let default = RunBudget::new(None, secs(300), secs(3_600));
        let started = tokio::time::Instant::now();
        // A program still loading at the default deadline gets the default.
        let (_budget_tx, budget_rx) = tokio::sync::oneshot::channel();
        assert_eq!(
            run_budget_reached(started, default, budget_rx).await,
            default
        );
        assert_eq!(started.elapsed(), secs(300));

        // So does a run whose load failed before it could send one.
        let started = tokio::time::Instant::now();
        let (budget_tx, budget_rx) = tokio::sync::oneshot::channel();
        drop(budget_tx);
        assert_eq!(
            run_budget_reached(started, default, budget_rx).await,
            default
        );
        assert_eq!(started.elapsed(), secs(300));
    }

    #[test]
    fn claim_fence_trips_when_the_claim_is_lost_or_long_unconfirmed() {
        use hot::queue::streams::PendingTouch;
        let secs = std::time::Duration::from_secs;
        let idle_ms = min_event_orphan_idle_floor_ms(secs(DEFAULT_RUN_TIMEOUT_SECONDS));
        let fence_after = event_claim_fence_after(idle_ms);
        // A tripped fence leaves time to unwind and record the failure
        // before another worker could reclaim the event.
        assert!(
            std::time::Duration::from_millis(idle_ms) - fence_after
                > RUN_TIMEOUT_HARD_GRACE + RUN_RESULT_FLUSH_TIMEOUT
        );

        let reclaim_after = std::time::Duration::from_millis(idle_ms);
        let start = tokio::time::Instant::now();
        let (mut fence, claim) = ClaimFence::new(fence_after, reclaim_after, start);
        // Failed touches short of the fence leave the run alone, and a
        // confirmed touch restarts the clock.
        assert_eq!(fence.observe(None, start + fence_after - secs(1)), None);
        assert_eq!(
            fence.observe(Some(PendingTouch::Touched), start + fence_after),
            None
        );
        assert_eq!(fence.observe(None, start + fence_after * 2 - secs(1)), None);
        assert_eq!(*claim.borrow(), None);
        // Failing for the whole fence window trips it, once.
        let unconfirmed = ClaimLoss::Unconfirmed {
            unconfirmed: fence_after,
            reclaimable_at: start + fence_after + reclaim_after,
        };
        assert_eq!(
            fence.observe(None, start + fence_after * 2),
            Some(unconfirmed)
        );
        assert_eq!(fence.observe(None, start + fence_after * 2 + secs(5)), None);
        assert_eq!(*claim.borrow(), Some(unconfirmed));
        // A confirmation clears an unconfirmed claim, and the next outage is
        // measured from it.
        let confirmed_at = start + fence_after * 2 + secs(10);
        assert_eq!(
            fence.observe(Some(PendingTouch::Touched), confirmed_at),
            None
        );
        assert_eq!(*claim.borrow(), None);
        assert_eq!(
            fence.observe(None, confirmed_at + fence_after),
            Some(ClaimLoss::Unconfirmed {
                unconfirmed: fence_after,
                reclaimable_at: confirmed_at + reclaim_after,
            })
        );
        // A reclaimed delivery is lost, for good.
        let later = confirmed_at + fence_after + secs(1);
        assert_eq!(
            fence.observe(Some(PendingTouch::Reclaimed), later),
            Some(ClaimLoss::Lost)
        );
        assert_eq!(fence.observe(Some(PendingTouch::Touched), later), None);
        assert_eq!(fence.observe(Some(PendingTouch::Trimmed), later), None);
        assert_eq!(*claim.borrow(), Some(ClaimLoss::Lost));

        // A touch that finds the delivery reclaimed trips it at once.
        let (mut fence, claim) = ClaimFence::new(fence_after, reclaim_after, start);
        assert_eq!(
            fence.observe(Some(PendingTouch::Reclaimed), start),
            Some(ClaimLoss::Lost)
        );
        assert_eq!(*claim.borrow(), Some(ClaimLoss::Lost));

        // One that finds it trimmed does not: nobody else can be handed the
        // event, so its runs go on. That also settles an unconfirmed claim.
        let (mut fence, claim) = ClaimFence::new(fence_after, reclaim_after, start);
        assert!(fence.observe(None, start + fence_after).is_some());
        assert_eq!(
            fence.observe(Some(PendingTouch::Trimmed), start + fence_after),
            None
        );
        assert_eq!(*claim.borrow(), None);

        // One that finds it acknowledged while our keepalive is still active
        // means another worker already reclaimed and settled the delivery:
        // claim is lost for good.
        let (mut fence, claim) = ClaimFence::new(fence_after, reclaim_after, start);
        assert!(fence.observe(None, start + fence_after).is_some());
        assert_eq!(
            fence.observe(Some(PendingTouch::Acked), start + fence_after),
            Some(ClaimLoss::Lost)
        );
        assert_eq!(*claim.borrow(), Some(ClaimLoss::Lost));
    }

    /// The delivery is marked as settling only once its handlers are done,
    /// whatever they returned, so the touch loop tells this worker's own ACK
    /// from another worker's.
    #[tokio::test]
    async fn settling_delivery_marks_the_delivery_after_its_handlers() {
        for fails in [false, true] {
            let settling = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let seen = Arc::clone(&settling);
            let worker =
                settling_delivery(Some(Arc::clone(&settling)), move |_message: Message| {
                    let seen = Arc::clone(&seen);
                    async move {
                        assert!(!seen.load(std::sync::atomic::Ordering::Acquire));
                        if fails {
                            Err(worker_error("handler failed".to_string()))
                        } else {
                            Ok(())
                        }
                    }
                });
            let message: Message = hot::lang::event::MaintenanceMessage::single_task("test").into();
            assert_eq!(worker(message).await.is_err(), fails);
            assert!(settling.load(std::sync::atomic::Ordering::Acquire));
        }
    }

    /// A delivery acknowledged while this worker's keepalive is still active
    /// (whether on the first touch or a later one) means another worker has
    /// already reclaimed and settled it: the claim is lost.
    #[test]
    fn claim_fence_loses_a_delivery_acknowledged_before_its_first_touch() {
        use hot::queue::streams::PendingTouch;
        let secs = std::time::Duration::from_secs;
        let start = tokio::time::Instant::now();

        let (mut fence, claim) = ClaimFence::new(secs(300), secs(450), start);
        assert_eq!(
            fence.observe(Some(PendingTouch::Acked), start),
            Some(ClaimLoss::Lost)
        );
        assert_eq!(*claim.borrow(), Some(ClaimLoss::Lost));
        assert_eq!(
            claim_stops_new_runs(Some(&claim), start),
            Some(ClaimLoss::Lost)
        );

        // Acknowledged after an earlier touch also marks the claim lost,
        // because this worker never ACKs while its keepalive is still alive.
        for earlier in [Some(PendingTouch::Touched), None] {
            let (mut fence, claim) = ClaimFence::new(secs(300), secs(450), start);
            assert_eq!(fence.observe(earlier, start), None);
            assert_eq!(
                fence.observe(Some(PendingTouch::Acked), start + secs(5)),
                Some(ClaimLoss::Lost)
            );
            assert_eq!(*claim.borrow(), Some(ClaimLoss::Lost), "{earlier:?}");
        }

        // Pre-RPC confirmation time (`observe_at`) prevents a slow Redis touch
        // response from overstating when Redis actually reset the idle timer.
        let (mut fence, _claim) = ClaimFence::new(secs(10), secs(20), start);
        assert_eq!(
            fence.observe_at(
                Some(PendingTouch::Touched),
                start + secs(1),
                start + secs(9)
            ),
            None
        );
        assert_eq!(
            fence.observe(None, start + secs(11)),
            Some(ClaimLoss::Unconfirmed {
                unconfirmed: secs(10),
                reclaimable_at: start + secs(21),
            })
        );

        // A first touch that finds the entry trimmed loses nothing: nobody
        // else can run it, and this may be the last copy.
        let (mut fence, claim) = ClaimFence::new(secs(300), secs(450), start);
        assert_eq!(fence.observe(Some(PendingTouch::Trimmed), start), None);
        assert_eq!(*claim.borrow(), None);
    }

    #[test]
    fn pickup_verdict_drops_only_deliveries_another_worker_has_or_settled() {
        use hot::queue::streams::PendingTouch;
        assert_eq!(
            pickup_verdict(Some(PendingTouch::Touched)),
            PickupVerdict::Run
        );
        // A touch that failed decides nothing.
        assert_eq!(pickup_verdict(None), PickupVerdict::Run);
        assert!(matches!(
            pickup_verdict(Some(PendingTouch::Acked)),
            PickupVerdict::Drop(_)
        ));
        assert!(matches!(
            pickup_verdict(Some(PendingTouch::Reclaimed)),
            PickupVerdict::Drop(_)
        ));
        // Gone from the stream: it runs, and looks for earlier runs first.
        assert_eq!(
            pickup_verdict(Some(PendingTouch::Trimmed)),
            PickupVerdict::RunAsRedelivery
        );
    }

    /// The executor starts a delivery only once the keepalive's first touch
    /// has answered.
    #[tokio::test]
    async fn keepalive_guard_reports_the_first_touch_once() {
        use hot::queue::streams::PendingTouch;
        let guard_with = |pickup| EventKeepaliveGuard {
            touch_loop: tokio::spawn(std::future::pending::<()>()),
            claim: tokio::sync::watch::channel(None).1,
            pickup,
            delivery_id: "1-0".to_string(),
            settling: Default::default(),
        };

        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut guard = guard_with(Some(rx));
        tx.send(Some(PendingTouch::Acked)).unwrap();
        assert_eq!(guard.pickup_touch().await, Some(PendingTouch::Acked));
        assert_eq!(guard.pickup_touch().await, None);

        // A touch that failed, and a touch loop that ended without an
        // answer, both leave the claim unknown.
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut guard = guard_with(Some(rx));
        tx.send(None).unwrap();
        assert_eq!(guard.pickup_touch().await, None);
        let (tx, rx) = tokio::sync::oneshot::channel::<Option<PendingTouch>>();
        let mut guard = guard_with(Some(rx));
        drop(tx);
        assert_eq!(guard.pickup_touch().await, None);
    }

    #[test]
    fn claim_errors_back_off_and_warn_at_a_bounded_rate() {
        let millis = std::time::Duration::from_millis;
        assert_eq!(claim_error_backoff(1), millis(250));
        assert_eq!(claim_error_backoff(2), millis(500));
        assert_eq!(claim_error_backoff(3), millis(1_000));
        assert_eq!(claim_error_backoff(5), CLAIM_ERROR_BACKOFF_MAX);
        assert_eq!(claim_error_backoff(u32::MAX), CLAIM_ERROR_BACKOFF_MAX);

        let start = std::time::Instant::now();
        let mut errors = ClaimErrors::default();
        assert_eq!(errors.failed(start), (millis(250), true));
        assert_eq!(errors.failed(start + millis(250)), (millis(500), false));
        // A claim that answers starts the backoff over, not the warnings.
        errors.recovered("test:queue");
        assert_eq!(errors.failed(start + millis(800)), (millis(250), false));
        assert_eq!(
            errors.failed(start + CLAIM_ERROR_LOG_INTERVAL),
            (millis(500), true)
        );
    }

    /// The pause after a failed claim ends as soon as shutdown begins.
    #[tokio::test(start_paused = true)]
    async fn claim_error_pause_ends_on_shutdown() {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let mut errors = ClaimErrors {
            consecutive: 10,
            ..ClaimErrors::default()
        };
        let error = worker_error("connection refused");
        let started = tokio::time::Instant::now();
        let pause = errors.pause("test:queue", error.as_ref(), &mut shutdown_rx);
        tokio::pin!(pause);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), &mut pause)
                .await
                .is_err()
        );
        shutdown_tx.send(true).unwrap();
        pause.await;
        assert!(started.elapsed() < CLAIM_ERROR_BACKOFF_MAX);
    }

    /// A Redis retry of a delivery this process failed comes from the same
    /// pending list as a delivery reclaimed from a stopped worker, but it
    /// must not take the quarantine's exclusive lock.
    #[tokio::test]
    async fn crash_quarantine_leaves_this_workers_own_retries_shared() {
        let quarantine = CrashQuarantine::default();
        // A stopped worker's delivery, on any backend, is recovered.
        assert!(quarantine.recovers(true, None));
        assert!(quarantine.recovers(true, Some("7-0")));
        assert!(!quarantine.recovers(false, Some("7-0")));

        // This process fails 7-0 with an ordinary error: its retry is not.
        quarantine.note_own_retry("7-0");
        assert!(quarantine.recovers(true, Some("8-0")));
        let retry = quarantine.recovers(true, Some("7-0"));
        assert!(!retry);
        // So it runs beside a delivery in flight instead of waiting for it.
        let in_flight = quarantine.enter(false, None, 0).await;
        let _retry_pass = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            quarantine.enter(retry, None, 1),
        )
        .await
        .expect("an ordinary retry must not wait for the deliveries in flight");
        drop(in_flight);
        // The note is spent: the id coming back again without a failure
        // here (its lease was dropped, or it was reclaimed) is recovered.
        assert!(quarantine.recovers(true, Some("7-0")));
    }

    /// On shutdown a claimed delivery goes back to its queue unstarted, and
    /// the handover spends none of the message's attempts.
    #[tokio::test]
    async fn unstarted_lease_is_handed_back_without_spending_an_attempt() {
        let queue = ProcessingQueue::<Message>::new(
            QueueType::Memory,
            format!("worker-hand-back-test-{}", Uuid::new_v4()),
            None,
            Serialization::Json,
        )
        .unwrap();
        let message = test_message();
        let message_id = message.id;
        queue.enqueue(message).await.unwrap();

        // More handovers than the message has attempts.
        for _ in 0..6 {
            let lease = queue.claim_blocking().await.unwrap().unwrap();
            assert!(!lease.recovered());
            assert!(hand_back_unstarted_lease(lease).await.unwrap());
        }
        let lease = queue.claim_blocking().await.unwrap().unwrap();
        assert!(lease.timing().redelivered);
        let processed = lease
            .process(|message| async move { Ok::<Uuid, WorkerError>(message.id) })
            .await
            .unwrap();
        assert_eq!(processed, Some(message_id));
        assert_eq!(queue.release_unstarted().await.unwrap(), 0);
    }

    /// The deliveries still running at a drain timeout are handed back only
    /// when every task ended, the worker is not restarting itself, and the
    /// process is the worker's alone, so that its exit may be bounded.
    #[test]
    fn interrupted_deliveries_are_handed_back_only_with_a_bounded_exit() {
        let stopped = shutdown_hand_back(true, false);
        assert!(hands_back_interrupted(stopped, false, true));
        // Drained: nothing was running.
        assert!(!hands_back_interrupted(stopped, true, true));
        // A process shared with other services is never cut short.
        assert!(!hands_back_interrupted(stopped, false, false));
        // A self-restart leaves them for the next worker's reclaim.
        assert!(!hands_back_interrupted(
            shutdown_hand_back(true, true),
            false,
            true
        ));
        // A task that outlived the abort might still start something.
        for restarting in [false, true] {
            assert!(!hands_back_interrupted(
                shutdown_hand_back(false, restarting),
                false,
                true
            ));
        }

        // Only `hot worker` has its process to itself: the production
        // profile with nothing shared in-process. `hot dev` and `hot test`
        // run under "local-dev" and share the stream pub/sub (and context),
        // whatever HOT_ENV says, and no profile at all decides nothing.
        assert!(standalone_worker_process("production", false, false));
        assert!(!standalone_worker_process("local-dev", true, true));
        assert!(!standalone_worker_process("local-dev", false, true));
        assert!(!standalone_worker_process("local-dev", false, false));
        assert!(!standalone_worker_process("production", false, true));
        assert!(!standalone_worker_process("production", true, false));
        for unset in ["", "null", "staging"] {
            assert!(!standalone_worker_process(unset, false, false));
        }
        // No worker may take one over until a whole bound past the exit.
        assert!(INTERRUPTED_HAND_BACK_DELAY >= INTERRUPTED_HAND_BACK_EXIT_BOUND * 2);
    }

    /// The exit bound fires on its own thread once its time is up, and not
    /// at all once disarmed.
    #[test]
    fn exit_bound_fires_unless_disarmed() {
        let bound = std::time::Duration::from_millis(20);
        let (fired_tx, fired_rx) = std::sync::mpsc::channel();
        let _armed = arm_exit_bound_with(bound, move || {
            let _ = fired_tx.send(());
        })
        .unwrap();
        fired_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the bound should fire");

        let (fired_tx, fired_rx) = std::sync::mpsc::channel::<()>();
        arm_exit_bound_with(bound, move || {
            let _ = fired_tx.send(());
        })
        .unwrap()
        .disarm();
        // The thread ends without firing: the sender is dropped unused.
        assert_eq!(
            fired_rx.recv_timeout(std::time::Duration::from_secs(5)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
    }

    /// The registry a drain timeout reads lists a delivery from the start
    /// of its processing until its executor lets go of it, however.
    #[test]
    fn running_deliveries_are_listed_until_their_processing_ends() {
        let running = RunningDeliveries::default();
        let first = running.enter("1-0");
        let second = running.clone().enter("2-0");
        let mut listed = running.snapshot();
        listed.sort();
        assert_eq!(listed, vec!["1-0".to_string(), "2-0".to_string()]);
        drop(first);
        assert_eq!(running.snapshot(), vec!["2-0".to_string()]);
        drop(second);
        assert!(running.snapshot().is_empty());
    }

    /// A short delivery is never touched; one that waited an interval for
    /// its executor is touched at once.
    #[test]
    fn delivery_keepalive_first_touch_is_due_an_interval_after_delivery() {
        let secs = std::time::Duration::from_secs;
        assert_eq!(delivery_keepalive_first_touch(secs(20), secs(0)), secs(20));
        assert_eq!(delivery_keepalive_first_touch(secs(20), secs(3)), secs(17));
        assert_eq!(delivery_keepalive_first_touch(secs(20), secs(20)), secs(0));
        assert_eq!(delivery_keepalive_first_touch(secs(20), secs(95)), secs(0));
        // The default one-minute orphan idle is touched three times over.
        assert_eq!(event_keepalive_interval_ms(60_000), 20_000);
    }

    /// A delivery is touched until its queue's cap after delivery and no
    /// longer: one still held then is left to the orphan reclaim.
    #[test]
    fn delivery_keepalive_stops_at_its_queues_cap() {
        let secs = std::time::Duration::from_secs;
        let cap = secs(360);
        assert_eq!(
            delivery_keepalive_next_touch(secs(20), secs(0), cap),
            Some(secs(20))
        );
        assert_eq!(
            delivery_keepalive_next_touch(secs(20), secs(340), cap),
            Some(secs(20))
        );
        assert_eq!(
            delivery_keepalive_next_touch(secs(20), secs(341), cap),
            None
        );
        assert_eq!(delivery_keepalive_next_touch(secs(0), secs(900), cap), None);
        // A retry after a failed touch is held to the cap too.
        assert_eq!(
            delivery_keepalive_next_touch(secs(10), secs(355), cap),
            None
        );

        // An email is covered through its send and the writes around it;
        // the queues with no bound of their own, generously.
        assert!(EMAIL_KEEPALIVE_CAP > hot::db::email_queue::SEND_DEADLINE);
        assert_eq!(
            EMAIL_KEEPALIVE_CAP,
            hot::db::email_queue::SEND_DEADLINE + DELIVERY_KEEPALIVE_MARGIN
        );
        assert!(UNBOUNDED_DELIVERY_KEEPALIVE_CAP >= EMAIL_KEEPALIVE_CAP);
    }

    /// Only an ordinary processing error leaves a Redis delivery pending
    /// for its consumer's own retry.
    #[test]
    fn only_an_ordinary_processing_error_leaves_an_own_retry_pending() {
        use hot::queue::QueueProcessingError;
        let failed: WorkerError = Box::new(QueueProcessingError::WorkerError("boom".into()));
        assert!(leaves_own_retry_pending(&failed));
        let requeued: WorkerError = Box::new(QueueProcessingError::QueueError("later".into()));
        assert!(!leaves_own_retry_pending(&requeued));
        let exhausted: WorkerError = Box::new(QueueProcessingError::RetryLimitExceeded);
        assert!(!leaves_own_retry_pending(&exhausted));
        assert!(!leaves_own_retry_pending(&worker_error("not from a queue")));
    }

    /// A queue's watch lists a delivery as this worker's own retry from its
    /// ordinary failure until it is started again, and never one that was
    /// acknowledged, requeued, or has no pending entry (memory, SQLite).
    #[tokio::test]
    async fn delivery_watch_tracks_own_retries_per_queue() {
        use hot::queue::QueueProcessingError;
        let cap = UNBOUNDED_DELIVERY_KEEPALIVE_CAP;
        let watch = DeliveryWatch::new("hot:alert", 60_000, cap);
        let other_queue = DeliveryWatch::new("hot:request", 60_000, cap);
        let watched = |watch: &'static DeliveryWatch, delivery_id: Option<&str>| WatchedDelivery {
            watch,
            keepalive: delivery_id.map(|delivery_id| DeliveryKeepalive {
                touch_loop: tokio::spawn(async {}),
                delivery_id: delivery_id.to_string(),
            }),
        };
        let watch: &'static DeliveryWatch = Box::leak(Box::new(watch));
        let failed = || -> Result<Option<()>, WorkerError> {
            Err(Box::new(QueueProcessingError::WorkerError("boom".into())))
        };
        let requeued = || -> Result<Option<()>, WorkerError> {
            Err(Box::new(QueueProcessingError::QueueError("later".into())))
        };

        watched(watch, Some("1-0")).end(&Ok(Some(())));
        watched(watch, Some("2-0")).end(&requeued());
        watched(watch, None).end(&failed());
        assert!(watch.own_retries.pending().is_empty());

        watched(watch, Some("3-0")).end(&failed());
        assert_eq!(watch.own_retries.pending(), vec!["3-0".to_string()]);
        assert!(other_queue.own_retries.pending().is_empty());
        // Clones share the list: every executor of the queue sees it.
        assert_eq!(watch.clone().own_retries.pending(), vec!["3-0".to_string()]);

        // A memory lease has no pending entry: no keepalive, nothing spent.
        let queue = ProcessingQueue::<Message>::new(
            QueueType::Memory,
            format!("worker-delivery-watch-test-{}", Uuid::new_v4()),
            None,
            Serialization::Json,
        )
        .unwrap();
        queue.enqueue(test_message()).await.unwrap();
        let lease = queue.claim_blocking().await.unwrap().expect("a lease");
        let memory = watch.begin(&lease);
        assert!(memory.keepalive.is_none());
        let result = lease.process(|_| async { Ok::<(), WorkerError>(()) }).await;
        memory.end(&result);
        assert_eq!(watch.own_retries.pending(), vec!["3-0".to_string()]);

        // Picked up again (`begin` on its Redis lease): no longer pending.
        assert!(watch.own_retries.take("3-0"));
        assert!(watch.own_retries.pending().is_empty());
    }

    /// A claim that only reports its message dead-lettered is no failed
    /// claim; any other error is.
    #[test]
    fn claim_dead_letter_tells_a_dead_letter_from_a_failed_claim() {
        use hot::queue::QueueProcessingError;
        assert!(matches!(
            claim_dead_letter(Box::new(QueueProcessingError::RetryLimitExceeded)),
            Ok(None)
        ));
        let failed = claim_dead_letter(Box::new(QueueProcessingError::QueueError(
            "connection refused".into(),
        )))
        .unwrap_err();
        assert!(failed.to_string().contains("connection refused"));
        let failed = claim_dead_letter(worker_error("READONLY")).unwrap_err();
        assert_eq!(failed.to_string(), "READONLY");
    }

    /// The memory queue dead-letters at its claim gate a message whose
    /// deliveries were all dropped. The claimer settles what the message
    /// stood for and claims on, without the pause of a failed claim.
    #[tokio::test]
    async fn claimer_settles_a_message_dead_lettered_at_claim() {
        let queue = ProcessingQueue::<Message>::new(
            QueueType::Memory,
            format!("worker-claimer-dead-letter-test-{}", Uuid::new_v4()),
            None,
            Serialization::Json,
        )
        .unwrap();
        let doomed = test_message();
        let doomed_id = doomed.id;
        queue.enqueue(doomed).await.unwrap();

        let (settled_tx, mut settled_rx) = mpsc::unbounded_channel::<Uuid>();
        let settle: ClaimDeadLetterSettler = Arc::new(move |message| {
            let settled_tx = settled_tx.clone();
            Box::pin(async move {
                let message = message
                    .decode::<Message>()
                    .expect("the dead letter decodes");
                let _ = settled_tx.send(message.id);
            })
        });
        let (claimed_tx, mut claimed_rx) = mpsc::channel::<ClaimedWorkerQueue>(1);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = spawn_worker_queue_claimer(
            "test:event",
            queue.clone(),
            claimed_tx,
            shutdown_rx,
            ClaimedWorkerQueue::Event,
            false,
            Some(settle),
        );

        // Each dropped lease spends one of the message's deliveries.
        let second = tokio::time::Duration::from_secs(1);
        let mut dropped = 0;
        let settled = loop {
            tokio::select! {
                settled = settled_rx.recv() => break settled.expect("the settler is alive"),
                claimed = tokio::time::timeout(second, claimed_rx.recv()) => {
                    drop(claimed.expect("a claim or the dead letter").expect("a lease"));
                    dropped += 1;
                    assert!(dropped <= 8, "the message should have been dead-lettered");
                }
            }
        };
        assert_eq!(settled, doomed_id);
        assert!(dropped >= 1);

        // No pause: the next message is claimed well inside the shortest
        // failed-claim backoff.
        let next = test_message();
        let next_id = next.id;
        queue.enqueue(next).await.unwrap();
        let claimed = tokio::time::timeout(CLAIM_ERROR_BACKOFF_MIN / 2, claimed_rx.recv())
            .await
            .expect("the claimer should not pause after a dead letter")
            .expect("a lease");
        let processed = claimed
            .into_lease()
            .process(|message| async move { Ok::<Uuid, WorkerError>(message.id) })
            .await
            .unwrap();
        assert_eq!(processed, Some(next_id));

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(second, handle)
            .await
            .expect("claimer should stop on shutdown")
            .unwrap()
            .unwrap();
    }

    /// A shutdown hands deliveries back only once no task of the process can
    /// still start them, and its own retries only when it is not stopping
    /// itself over executions that may be theirs.
    #[test]
    fn shutdown_hands_back_only_what_no_task_can_still_start() {
        // Drained, or aborted with every task ended, on an ordinary signal.
        assert_eq!(
            shutdown_hand_back(true, false),
            ShutdownHandBack {
                unstarted: true,
                own_retries: true
            }
        );
        // The worker restarts itself: its own retries stay crash-suspect.
        assert_eq!(
            shutdown_hand_back(true, true),
            ShutdownHandBack {
                unstarted: true,
                own_retries: false
            }
        );
        // A task outlived the abort: it may still start what it holds.
        for restarting in [false, true] {
            assert_eq!(
                shutdown_hand_back(false, restarting),
                ShutdownHandBack {
                    unstarted: false,
                    own_retries: false
                }
            );
        }
    }

    /// Only a retry nobody started again is handed over on shutdown: not a
    /// retry an executor picked up (running, or interrupted by the abort),
    /// and never a delivery recovered from a stopped worker.
    #[test]
    fn own_retries_pending_lists_only_retries_not_started_again() {
        let quarantine = CrashQuarantine::default();
        assert!(quarantine.own_retries_pending().is_empty());

        quarantine.note_own_retry("7-0");
        quarantine.note_own_retry("8-0");
        // An executor picks 7-0 up again.
        assert!(!quarantine.recovers(true, Some("7-0")));
        assert_eq!(quarantine.own_retries_pending(), vec!["8-0".to_string()]);
        // A delivery reclaimed from a stopped worker was never noted.
        assert!(quarantine.recovers(true, Some("9-0")));
        assert_eq!(quarantine.own_retries_pending(), vec!["8-0".to_string()]);
        // Listing spends nothing: the retry still runs shared if it comes back.
        assert!(!quarantine.recovers(true, Some("8-0")));
        assert!(quarantine.own_retries_pending().is_empty());
    }

    /// After a drain timeout aborted the executors, the leases they never
    /// received go back to the queue, with no attempt spent.
    #[tokio::test]
    async fn leases_left_in_the_handoff_channel_are_handed_back() {
        let queue = ProcessingQueue::<Message>::new(
            QueueType::Memory,
            format!("worker-channel-leftovers-test-{}", Uuid::new_v4()),
            None,
            Serialization::Json,
        )
        .unwrap();
        let (claimed_tx, claimed_rx) = mpsc::channel::<ClaimedWorkerQueue>(4);
        let claimed_rx = Mutex::new(claimed_rx);
        for _ in 0..2 {
            queue.enqueue(test_message()).await.unwrap();
        }
        for _ in 0..2 {
            let lease = queue.claim_blocking().await.unwrap().unwrap();
            assert!(
                claimed_tx
                    .send(ClaimedWorkerQueue::Event(lease))
                    .await
                    .is_ok()
            );
        }
        drop(claimed_tx);

        // An executor that still holds the receiver may still start them.
        {
            let _receiving = claimed_rx.lock().await;
            assert_eq!(hand_back_channel_leftovers("test", &claimed_rx).await, 0);
        }
        assert_eq!(hand_back_channel_leftovers("test", &claimed_rx).await, 2);
        assert_eq!(hand_back_channel_leftovers("test", &claimed_rx).await, 0);

        for _ in 0..2 {
            let lease = queue.claim_blocking().await.unwrap().unwrap();
            assert!(lease.timing().redelivered);
            assert!(!lease.recovered());
            let processed = lease
                .process(|message| async move { Ok::<Uuid, WorkerError>(message.id) })
                .await
                .unwrap();
            assert!(processed.is_some());
        }
    }

    /// The final hand-back waits for the tasks a drain timeout aborted, and
    /// tells when one of them did not end.
    #[tokio::test]
    async fn worker_tasks_stopped_waits_for_aborted_tasks() {
        let aborted = tokio::spawn(std::future::pending::<()>());
        let finished = tokio::spawn(async {});
        aborted.abort();
        assert!(
            worker_tasks_stopped(&[aborted, finished], std::time::Duration::from_secs(2)).await
        );

        let running = tokio::spawn(std::future::pending::<()>());
        assert!(
            !worker_tasks_stopped(
                std::slice::from_ref(&running),
                std::time::Duration::from_millis(60)
            )
            .await
        );
        running.abort();
    }

    /// A delivery that takes over from one that never settled is not handed
    /// back on shutdown: it stays claimed for the queue's orphan recovery,
    /// so it comes back recovered again instead of as an ordinary delivery.
    #[tokio::test]
    async fn recovered_lease_is_not_handed_back_on_shutdown() {
        use hot::queue::sqlite::SqliteQueue;

        let temp = tempfile::tempdir().unwrap();
        let lease_duration = std::time::Duration::from_secs(1);
        let queue = SqliteQueue::<Message>::new_at(
            format!("worker-recovered-hand-back-test-{}", Uuid::new_v4()),
            temp.path().to_path_buf(),
        )
        .unwrap()
        .with_orphan_idle_ms(lease_duration.as_millis() as u64);
        let message = test_message();
        let message_id = message.id;
        queue.enqueue(message).await.unwrap();

        // A first delivery goes back at once, and comes back as an ordinary
        // redelivery.
        let lease = queue.claim_now().await.unwrap().unwrap();
        assert!(!lease.recovered());
        assert!(
            hand_back_unstarted_lease(ProcessingQueueLease::Sqlite(lease))
                .await
                .unwrap()
        );
        let lease = queue.claim_now().await.unwrap().unwrap();
        assert!(!lease.recovered());
        assert_eq!(lease.prior_attempts(), 0);

        // Its worker stops while holding it: the next delivery is recovered.
        lease.abandon();
        tokio::time::sleep(lease_duration + std::time::Duration::from_millis(500)).await;
        assert_eq!(queue.recover_orphaned_items().await.unwrap(), 1);
        let lease = queue.claim_now().await.unwrap().unwrap();
        assert!(lease.recovered());

        // Shutdown before it starts: not handed back, nobody else claims it.
        assert!(
            !hand_back_unstarted_lease(ProcessingQueueLease::Sqlite(lease))
                .await
                .unwrap()
        );
        assert!(queue.claim_now().await.unwrap().is_none());

        // The orphan recovery delivers it, recovered still.
        tokio::time::sleep(lease_duration + std::time::Duration::from_millis(500)).await;
        assert_eq!(queue.recover_orphaned_items().await.unwrap(), 1);
        let lease = queue.claim_now().await.unwrap().unwrap();
        assert!(lease.recovered());
        let processed = ProcessingQueueLease::Sqlite(lease)
            .process(|message| async move { Ok::<Uuid, WorkerError>(message.id) })
            .await
            .unwrap();
        assert_eq!(processed, Some(message_id));
    }

    /// The fence's clock starts when Redis handed the delivery over, not at
    /// executor pickup: a delivery that waited in the prefetch buffer is
    /// that much closer to being reclaimable.
    #[test]
    fn claim_fence_clock_starts_at_delivery() {
        let secs = std::time::Duration::from_secs;
        let delivered_at = tokio::time::Instant::now();
        let (mut fence, _claim) = ClaimFence::new(secs(300), secs(450), delivered_at);
        // The first touch, at pickup 300 s later, fails.
        assert_eq!(
            fence.observe(None, delivered_at + secs(300)),
            Some(ClaimLoss::Unconfirmed {
                unconfirmed: secs(300),
                reclaimable_at: delivered_at + secs(450),
            })
        );
    }

    /// A run waits for its slot as long as the runs ahead of it take, far past
    /// the setup watchdog, and stops waiting once it may not start here.
    #[tokio::test]
    async fn a_run_waits_for_its_slot_until_it_may_not_start() {
        let secs = std::time::Duration::from_secs;
        let db = hot::db::test_db().await;
        tokio::time::pause();
        let slots = hot::run_slots::RunSlots::new(1);
        let busy = slots.acquire().await;
        let running = ShutdownCoordinator::new(1);
        let (claim_tx, claim) = watch::channel(None);
        let hand_back = HandBack {
            db: &db,
            event_id: Uuid::now_v7(),
            nothing_started: true,
            executed_runs: &[],
        };

        {
            let mut wait = std::pin::pin!(acquire_run_slot(
                &slots,
                Some(&claim),
                &running,
                Some(&hand_back)
            ));
            assert!(
                tokio::time::timeout(EVENT_SETUP_TIMEOUT * 10, &mut wait)
                    .await
                    .is_err()
            );
            drop(busy);
            let slot = wait.await.expect("the slot is free");
            assert_eq!(slots.available(), 0);
            drop(slot);
        }

        let _busy = slots.acquire().await;
        let stopping = ShutdownCoordinator::new(1);
        stopping.begin_shutdown_for_test();
        assert_eq!(
            acquire_run_slot(&slots, None, &stopping, Some(&hand_back))
                .await
                .err(),
            Some(WORKER_STOPPING_ERROR.to_string())
        );
        // A memory queue's event would be lost.
        assert!(
            tokio::time::timeout(secs(60), acquire_run_slot(&slots, None, &stopping, None))
                .await
                .is_err()
        );
        claim_tx.send_replace(Some(ClaimLoss::Lost));
        assert_eq!(
            acquire_run_slot(&slots, Some(&claim), &running, Some(&hand_back))
                .await
                .err(),
            Some(RunStop::ClaimLost(ClaimLoss::Lost).error())
        );
    }

    /// At shutdown, a handler that waits for its slot gives its event back only
    /// once the event's earlier handlers have recorded their end. Until then it
    /// keeps its place: giving up would count as a failed setup.
    #[tokio::test]
    async fn a_waiting_handler_gives_its_event_back_once_the_earlier_runs_ended() {
        use hot::db::run::{Run, RunStatus};

        let (db, db_path) = migrated_sqlite_file_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let (event_message, build, earlier) = event_with_run(&db, &data).await;
        let handler = test_handler("demo", "on-event");
        Run::open_event_run(
            &db,
            &event_handler_run_row(&event_message, &build, &handler, earlier),
        )
        .await
        .unwrap();

        let slots = hot::run_slots::RunSlots::new(1);
        let busy = slots.acquire().await;
        let stopping = ShutdownCoordinator::new(1);
        stopping.begin_shutdown_for_test();
        let hand_back = HandBack {
            db: &db,
            event_id: event_message.body.event.event_id,
            nothing_started: false,
            executed_runs: &[earlier],
        };
        {
            let mut wait =
                std::pin::pin!(acquire_run_slot(&slots, None, &stopping, Some(&hand_back)));
            assert!(
                tokio::time::timeout(RUN_SLOT_POLL * 4, &mut wait)
                    .await
                    .is_err()
            );
            // A slot that frees up meanwhile is the handler's.
            drop(busy);
            drop(wait.await.expect("the slot is free"));
        }

        let _busy = slots.acquire().await;
        Run::update_stop_time_and_status(&db, &earlier, None, &RunStatus::Succeeded)
            .await
            .unwrap();
        assert_eq!(
            acquire_run_slot(&slots, None, &stopping, Some(&hand_back))
                .await
                .err(),
            Some(WORKER_STOPPING_ERROR.to_string())
        );

        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
    }

    /// A handler that waits for its execution slot holds no blocking permit,
    /// and one that waits for a permit holds no slot: the detached run that has
    /// the permit may need the slot to finish.
    #[tokio::test(start_paused = true)]
    async fn a_waiting_handler_holds_neither_a_slot_nor_a_permit() {
        let slots = hot::run_slots::RunSlots::new(1);
        let permits = Arc::new(Semaphore::new(1));
        let running = ShutdownCoordinator::new(1);
        let capacity = |timeout| {
            acquire_run_capacity(
                Some(&slots),
                None,
                &running,
                None,
                &permits,
                Uuid::now_v7(),
                timeout,
            )
        };
        let limit = BLOCKING_SLOT_ACQUIRE_TIMEOUT;

        let busy = slots.acquire().await;
        {
            // Far longer than the permit's limit, which has not begun.
            let mut wait = std::pin::pin!(capacity(limit));
            assert!(tokio::time::timeout(limit * 10, &mut wait).await.is_err());
            assert_eq!(permits.available_permits(), 1);
            drop(busy);
            let (slot, permit) = wait.await.expect("both are free");
            assert!(slot.is_some());
            assert_eq!((slots.available(), permits.available_permits()), (0, 0));
            drop((slot, permit));
        }

        let detached = Arc::clone(&permits).acquire_owned().await.unwrap();
        {
            let mut wait = std::pin::pin!(capacity(limit));
            assert!(tokio::time::timeout(limit / 2, &mut wait).await.is_err());
            assert_eq!(slots.available(), 1);
            drop(detached);
            drop(wait.await.expect("the permit is free"));
        }

        let _detached = Arc::clone(&permits).acquire_owned().await.unwrap();
        let error = capacity(limit).await.expect_err("no permit in time");
        assert!(error.contains(BLOCKING_SLOT_TIMEOUT_ERROR), "{error}");
        assert_eq!(slots.available(), 1);
    }

    /// Before each handler, a delivery checks its claim: none starts once
    /// another worker has the event, or once an unconfirmed claim's stop time
    /// has passed; one still in time starts.
    #[test]
    fn handlers_do_not_start_after_the_claim_is_gone() {
        let secs = std::time::Duration::from_secs;
        let now = tokio::time::Instant::now();
        assert_eq!(claim_stops_new_runs(None, now), None);
        let (tx, claim) = tokio::sync::watch::channel(None);
        assert_eq!(claim_stops_new_runs(Some(&claim), now), None);
        tx.send_replace(Some(ClaimLoss::Lost));
        assert_eq!(
            claim_stops_new_runs(Some(&claim), now),
            Some(ClaimLoss::Lost)
        );
        let unwind = RUN_TIMEOUT_HARD_GRACE + RUN_RESULT_FLUSH_TIMEOUT;
        let in_time = ClaimLoss::Unconfirmed {
            unconfirmed: secs(300),
            reclaimable_at: now + unwind + secs(1),
        };
        tx.send_replace(Some(in_time));
        assert_eq!(claim_stops_new_runs(Some(&claim), now), None);
        assert_eq!(
            claim_stops_new_runs(Some(&claim), now + secs(1)),
            Some(in_time)
        );
    }

    /// Regression for #157's invariant: a claim confirmed again after a
    /// Redis outage stops nothing, even past the outage's reclaim time, and
    /// a later outage stops the run only at its own stop time.
    #[tokio::test(start_paused = true)]
    async fn reconfirmed_claim_does_not_stop_runs() {
        use hot::queue::streams::PendingTouch;
        let secs = std::time::Duration::from_secs;
        let started = tokio::time::Instant::now();
        let budget = RunBudget::new(Some(3_600), secs(300), secs(7_200));
        let (budget_tx, budget_rx) = tokio::sync::oneshot::channel();
        budget_tx.send(budget).unwrap();
        let (mut fence, claim) = ClaimFence::new(secs(300), secs(450), started);
        let stop = tokio::spawn(run_must_stop(
            started,
            budget,
            budget_rx,
            Some(claim),
            std::future::pending(),
            Arc::new(RunStopNote::default()),
            None,
        ));

        // Touches fail for 300 s: the run would stop at 450 s minus unwind.
        tokio::time::sleep(secs(300)).await;
        assert!(fence.observe(None, tokio::time::Instant::now()).is_some());
        // Redis is back at 333 s.
        tokio::time::sleep(secs(33)).await;
        assert_eq!(
            fence.observe(Some(PendingTouch::Touched), tokio::time::Instant::now()),
            None
        );
        tokio::time::sleep(secs(600)).await;
        assert!(!stop.is_finished(), "a confirmed claim stops nothing");

        // The next outage stops the run 450 s after the last confirmation.
        let confirmed = tokio::time::Instant::now();
        fence.observe(Some(PendingTouch::Touched), confirmed);
        tokio::time::sleep(secs(300)).await;
        assert!(fence.observe(None, tokio::time::Instant::now()).is_some());
        let RunStop::ClaimLost(ClaimLoss::Unconfirmed { reclaimable_at, .. }) = stop.await.unwrap()
        else {
            panic!("expected the second outage to stop the run");
        };
        assert_eq!(reclaimable_at, confirmed + secs(450));
        assert_eq!(
            tokio::time::Instant::now(),
            confirmed + secs(450) - RUN_TIMEOUT_HARD_GRACE - RUN_RESULT_FLUSH_TIMEOUT
        );
    }

    #[tokio::test(start_paused = true)]
    async fn run_stops_when_its_claim_is_lost_before_its_budget() {
        let secs = std::time::Duration::from_secs;
        let budget = RunBudget::new(Some(1_800), secs(300), secs(3_600));
        let started = tokio::time::Instant::now();
        let (budget_tx, budget_rx) = tokio::sync::oneshot::channel();
        budget_tx.send(budget).unwrap();
        let (mut fence, claim) = ClaimFence::new(secs(300), secs(450), started);
        let stopped = Arc::new(RunStopNote::default());
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = tokio::spawn(run_must_stop(
            started,
            budget,
            budget_rx,
            Some(claim),
            std::future::pending(),
            Arc::clone(&stopped),
            Some(Arc::clone(&cancel)),
        ));

        tokio::time::sleep(secs(600)).await;
        assert!(!cancel.load(std::sync::atomic::Ordering::Relaxed));
        fence.observe(
            Some(hot::queue::streams::PendingTouch::Reclaimed),
            tokio::time::Instant::now(),
        );
        tokio::task::yield_now().await;
        assert!(
            cancel.load(std::sync::atomic::Ordering::Relaxed),
            "a lost claim cancels the run long before its budget"
        );
        assert_eq!(stop.await.unwrap(), RunStop::ClaimLost(ClaimLoss::Lost));
        assert_eq!(started.elapsed(), secs(600) + RUN_TIMEOUT_HARD_GRACE);
        assert_eq!(stopped.reason(), Some(RunStop::ClaimLost(ClaimLoss::Lost)));
        assert_eq!(
            RunStop::ClaimLost(ClaimLoss::Lost).error(),
            "Run stopped: another worker took over its event"
        );
        assert_eq!(
            RunStop::ClaimLost(ClaimLoss::Unconfirmed {
                unconfirmed: secs(307),
                reclaimable_at: started,
            })
            .error(),
            "Run stopped: its worker could not refresh its claim on the event for 307 seconds"
        );
    }

    /// An unconfirmed claim stops a run only once it could still be running
    /// when another worker reclaims the event; a run whose budget ends first
    /// stops at its budget instead. With an hour's `run-timeout` the fence
    /// trips at about 42 minutes, well inside a default run's budget.
    #[tokio::test(start_paused = true)]
    async fn unconfirmed_claim_stops_only_runs_that_could_outlast_it() {
        let secs = std::time::Duration::from_secs;
        let run_timeout = secs(3_600);
        let idle_ms = min_event_orphan_idle_floor_ms(run_timeout);
        let reclaim_after = std::time::Duration::from_millis(idle_ms);
        let fence_after = event_claim_fence_after(idle_ms);
        assert!(fence_after < run_timeout);
        let unwind = RUN_TIMEOUT_HARD_GRACE + RUN_RESULT_FLUSH_TIMEOUT;
        let must_stop = |budget: RunBudget| {
            let started = tokio::time::Instant::now();
            let (budget_tx, budget_rx) = tokio::sync::oneshot::channel();
            budget_tx.send(budget).unwrap();
            let (mut fence, claim) = ClaimFence::new(fence_after, reclaim_after, started);
            let trip = tokio::spawn(async move {
                tokio::time::sleep(fence_after).await;
                fence.observe(None, tokio::time::Instant::now())
            });
            let stop = run_must_stop(
                started,
                budget,
                budget_rx,
                Some(claim),
                std::future::pending(),
                Arc::new(RunStopNote::default()),
                None,
            );
            (started, trip, stop)
        };

        // A default-budget run ends before anyone could reclaim its event.
        let default = RunBudget::new(None, run_timeout, secs(86_400));
        let (started, trip, stop) = must_stop(default);
        assert_eq!(stop.await, RunStop::TimedOut(default));
        assert_eq!(started.elapsed(), run_timeout);
        assert!(trip.await.unwrap().is_some(), "the fence tripped first");

        // A longer run is stopped with just enough time left to unwind.
        let long = RunBudget::new(Some(7_200), run_timeout, secs(86_400));
        let (started, trip, stop) = must_stop(long);
        let RunStop::ClaimLost(ClaimLoss::Unconfirmed { reclaimable_at, .. }) = stop.await else {
            panic!("expected an unconfirmed claim to stop the run");
        };
        assert_eq!(reclaimable_at, started + reclaim_after);
        assert_eq!(started.elapsed(), reclaim_after - unwind);
        assert!(trip.await.unwrap().is_some());
    }

    /// `emit(run:start)` returns immediately without waiting for `flush_run`,
    /// while `wait_run_start_published()` orders subsequent `stream:data` and
    /// terminal events strictly after the flushed `run:start` reaches both the
    /// stream and environment channels once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_start_publisher_publishes_once_after_the_row_is_flushed() {
        use hot::lang::emitter::EngineEvent;
        use hot::stream::{EnvSubscriberFactory, StreamNext, StreamSubscriberFactory};

        struct GatedRecord {
            log: std::sync::Mutex<Vec<String>>,
            flush_entered: Arc<tokio::sync::Notify>,
            allow_flush: Arc<tokio::sync::Notify>,
        }
        impl EngineEventEmitter for GatedRecord {
            fn emit(&self, event: EngineEvent) {
                self.log.lock().unwrap().push(event.event_type);
            }
            fn flush_run(
                &self,
                _run_id: Uuid,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>>
            {
                let flush_entered = Arc::clone(&self.flush_entered);
                let allow_flush = Arc::clone(&self.allow_flush);
                Box::pin(async move {
                    self.log.lock().unwrap().push("flush".to_string());
                    flush_entered.notify_one();
                    allow_flush.notified().await;
                    Ok(())
                })
            }
        }

        let flush_entered = Arc::new(tokio::sync::Notify::new());
        let allow_flush = Arc::new(tokio::sync::Notify::new());
        let record = Arc::new(GatedRecord {
            log: std::sync::Mutex::new(Vec::new()),
            flush_entered: Arc::clone(&flush_entered),
            allow_flush: Arc::clone(&allow_flush),
        });
        let pubsub = Arc::new(StreamPubSub::new(StreamPubSubType::Memory, None, false).unwrap());
        let (run_id, env_id, stream_id) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let mut stream_sub = pubsub.subscribe_in_env(env_id, stream_id).await.unwrap();
        let mut env_sub = pubsub.subscribe_env(env_id).await.unwrap();
        let emitter = Arc::new(RunStartPublisher::new(
            record.clone(),
            Arc::clone(&pubsub),
            run_id,
            env_id,
            stream_id,
            None,
            None,
            "::app/f".to_string(),
            run_type_name("hot:call"),
        ));
        let context = move |run_id| {
            ExecutionContext::new(
                run_id,
                stream_id,
                hot::db::run::RunType::Call.as_id(),
                Some(env_id),
                None,
                None,
                None,
            )
        };

        // `emit(run:start)` must return promptly on the blocking VM thread even
        // though `flush_run` has not been allowed to complete yet.
        let emit_emitter = Arc::clone(&emitter);
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            tokio::task::spawn_blocking(move || {
                emit_emitter.emit(EngineEvent::run_start(&context(run_id)));
                // A repeated start, or another run's, publishes nothing more.
                emit_emitter.emit(EngineEvent::run_start(&context(run_id)));
                emit_emitter.emit(EngineEvent::run_start(&context(Uuid::now_v7())));
            }),
        )
        .await
        .expect("emit(run:start) must not block the VM thread on flush_run")
        .unwrap();

        // Background task enters flush_run, but nothing has been published yet.
        tokio::time::timeout(std::time::Duration::from_secs(1), flush_entered.notified())
            .await
            .expect("background run:start flush should start promptly");
        let early =
            tokio::time::timeout(std::time::Duration::from_millis(30), stream_sub.next()).await;
        assert!(
            early.is_err(),
            "run:start must wait for flush_run: {early:?}"
        );

        // A streaming chunk waiting on `wait_run_start_published()` stays behind
        // `run:start` until the flush finishes and `run:start` is published.
        let chunk_emitter = Arc::clone(&emitter);
        let chunk_pubsub = Arc::clone(&pubsub);
        let chunk_task = tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(async {
                chunk_emitter.wait_run_start_published().await;
                chunk_pubsub
                    .publish(StreamEvent::StreamData {
                        stream_data_id: Uuid::now_v7(),
                        run_id,
                        env_id: Some(env_id),
                        stream_id,
                        data_type: "chunk".to_string(),
                        payload: serde_json::json!(1),
                    })
                    .await
                    .unwrap();
            });
        });

        allow_flush.notify_one();
        chunk_task.await.unwrap();

        assert_eq!(
            record
                .log
                .lock()
                .unwrap()
                .iter()
                .filter(|e| *e == "flush")
                .count(),
            1
        );
        assert_eq!(record.log.lock().unwrap()[0], "run:start".to_string());
        let first = stream_sub.next().await;
        assert!(
            matches!(first, StreamNext::Event(StreamEvent::RunStart { run_id: got, .. }) if got == run_id),
            "{first:?}"
        );
        let second = stream_sub.next().await;
        assert!(
            matches!(second, StreamNext::Event(StreamEvent::StreamData { .. })),
            "{second:?}"
        );
        let env_event = env_sub.next().await;
        assert!(
            matches!(
                &env_event,
                Some(EnvEvent::RunStart { run_id: got, run_type, .. }) if *got == run_id && run_type == "call"
            ),
            "{env_event:?}"
        );
        let more =
            tokio::time::timeout(std::time::Duration::from_millis(50), stream_sub.next()).await;
        assert!(more.is_err(), "{more:?}");
    }

    #[tokio::test]
    async fn run_start_publisher_wait_returns_immediately_when_run_never_started() {
        #[derive(Default)]
        struct Noop;
        impl EngineEventEmitter for Noop {
            fn emit(&self, _event: hot::lang::emitter::EngineEvent) {}
        }

        let pubsub = Arc::new(StreamPubSub::new(StreamPubSubType::Memory, None, false).unwrap());
        let emitter = Arc::new(RunStartPublisher::new(
            Arc::new(Noop),
            pubsub,
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
            None,
            None,
            "::app/f".to_string(),
            run_type_name("hot:call"),
        ));

        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            emitter.wait_run_start_published(),
        )
        .await
        .expect("unstarted run must not stall waiters");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopped_run_emitter_forwards_wait_and_blocks_late_run_start_publish() {
        use hot::lang::emitter::EngineEvent;
        use hot::stream::{StreamNext, StreamSubscriberFactory};

        struct GatedFlush {
            entered: Arc<tokio::sync::Notify>,
            allow: Arc<tokio::sync::Notify>,
        }
        impl EngineEventEmitter for GatedFlush {
            fn emit(&self, _event: EngineEvent) {}
            fn call_cap(&self, _run_id: Uuid) -> Option<Arc<CallCap>> {
                Some(Arc::default())
            }
            fn flush_run(
                &self,
                _run_id: Uuid,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>>
            {
                let entered = Arc::clone(&self.entered);
                let allow = Arc::clone(&self.allow);
                Box::pin(async move {
                    entered.notify_one();
                    allow.notified().await;
                    Ok(())
                })
            }
        }

        let pubsub = Arc::new(StreamPubSub::new(StreamPubSubType::Memory, None, false).unwrap());
        let (run_id, env_id, stream_id) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let mut stream_sub = pubsub.subscribe_in_env(env_id, stream_id).await.unwrap();

        let ctx = ExecutionContext::new(
            run_id,
            stream_id,
            hot::db::run::RunType::Call.as_id(),
            Some(env_id),
            None,
            None,
            None,
        );

        // 1. Hard-stopped run drops run:start before RunStartPublisher or RunStartWatch.
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hard_stopped = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let inner = RunStartWatch::wrap(
            Arc::new(GatedFlush {
                entered: Arc::new(tokio::sync::Notify::new()),
                allow: Arc::new(tokio::sync::Notify::new()),
            }),
            run_id,
            Arc::clone(&started),
        );
        let start_pub = Arc::new(RunStartPublisher::new(
            inner,
            Arc::clone(&pubsub),
            run_id,
            env_id,
            stream_id,
            None,
            None,
            "::app/f".to_string(),
            run_type_name("hot:call"),
        ));
        let stopped_emitter: Arc<dyn EngineEventEmitter> = Arc::new(StoppedRunEmitter {
            inner: start_pub as Arc<dyn EngineEventEmitter>,
            run_id,
            stopped: Arc::new(RunStopNote::default()),
            hard_stopped,
        });
        stopped_emitter.emit(EngineEvent::run_start(&ctx));

        assert!(!started.load(std::sync::atomic::Ordering::Acquire));
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            stopped_emitter.wait_run_start_published(),
        )
        .await
        .expect("hard-stopped run must not wait for a dropped run:start");
        let published =
            tokio::time::timeout(std::time::Duration::from_millis(50), stream_sub.next()).await;
        assert!(
            published.is_err(),
            "no RunStart should be published: {published:?}"
        );

        // 2. Active run forwards wait_run_start_published() through StoppedRunEmitter
        // and records run_has_started through RunStartWatch.
        let entered = Arc::new(tokio::sync::Notify::new());
        let allow = Arc::new(tokio::sync::Notify::new());
        let started2 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let inner2 = RunStartWatch::wrap(
            Arc::new(GatedFlush {
                entered: Arc::clone(&entered),
                allow: Arc::clone(&allow),
            }),
            run_id,
            Arc::clone(&started2),
        );
        let start_pub2 = Arc::new(RunStartPublisher::new(
            inner2,
            Arc::clone(&pubsub),
            run_id,
            env_id,
            stream_id,
            None,
            None,
            "::app/f".to_string(),
            run_type_name("hot:call"),
        ));
        let active_emitter: Arc<dyn EngineEventEmitter> = Arc::new(StoppedRunEmitter {
            inner: start_pub2 as Arc<dyn EngineEventEmitter>,
            run_id,
            stopped: Arc::new(RunStopNote::default()),
            hard_stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
        assert!(
            active_emitter.call_cap(run_id).is_some(),
            "a run's cap reaches its VMs through every wrapper"
        );
        active_emitter.emit(EngineEvent::run_start(&ctx));
        assert!(started2.load(std::sync::atomic::Ordering::Acquire));

        tokio::time::timeout(std::time::Duration::from_secs(1), entered.notified())
            .await
            .expect("background flush should start");

        let wait_emitter = Arc::clone(&active_emitter);
        let waiter = tokio::spawn(async move {
            wait_emitter.wait_run_start_published().await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(
            !waiter.is_finished(),
            "StoppedRunEmitter must forward wait_run_start_published() while flush is pending"
        );

        allow.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("waiter should complete once flush and publish finish")
            .unwrap();
        let next = stream_sub.next().await;
        assert!(
            matches!(next, StreamNext::Event(StreamEvent::RunStart { run_id: got, .. }) if got == run_id),
            "{next:?}"
        );
    }

    #[test]
    fn stopped_run_emitter_records_the_worker_reason_for_its_run() {
        use hot::lang::emitter::EngineEvent;

        #[derive(Default)]
        struct Collect(std::sync::Mutex<Vec<(String, String)>>);
        impl EngineEventEmitter for Collect {
            fn emit(&self, event: EngineEvent) {
                let message = event
                    .event_data
                    .get("msg")
                    .map(|_| event.event_data.get_str("msg"));
                self.0
                    .lock()
                    .unwrap()
                    .push((event.event_type.clone(), message.unwrap_or_default()));
            }
        }
        let run_id = Uuid::now_v7();
        let context = |run_id| {
            ExecutionContext::new(
                run_id,
                Uuid::now_v7(),
                hot::db::run::RunType::Event.as_id(),
                None,
                None,
                None,
                None,
            )
        };
        let cancelled =
            |run_id| EngineEvent::run_fail(&context(run_id), Val::from("Execution cancelled"));
        let original = cancelled(run_id).event_data.get_str("msg");
        // The events of `run_id` that reach the inner emitter, for a run with
        // this note whose program ends as `ends` say.
        let recorded = |stopped: &Arc<RunStopNote>, hard_stopped: bool, ends: &[EngineEvent]| {
            let collected = Arc::new(Collect::default());
            let emitter = StoppedRunEmitter {
                inner: collected.clone(),
                run_id,
                stopped: Arc::clone(stopped),
                hard_stopped: Arc::new(std::sync::atomic::AtomicBool::new(hard_stopped)),
            };
            for event in ends {
                emitter.emit(event.clone());
            }
            std::mem::take(&mut *collected.0.lock().unwrap())
        };
        let fail = |message: &str| ("run:fail".to_string(), message.to_string());
        let secs = std::time::Duration::from_secs;
        let budget = RunBudget::new(Some(2), secs(300), secs(3_600));
        let timed_out = RunStop::TimedOut(budget);
        let stop = EngineEvent::run_stop(&context(run_id), Val::Null);
        let cancel = EngineEvent::run_cancel(&context(run_id), Val::from("no answer"));

        // A run nobody stopped ends as its program says, and a stop that
        // comes after that end doesn't change it.
        let note = Arc::new(RunStopNote::default());
        assert_eq!(
            recorded(&note, false, &[cancelled(run_id)]),
            [fail(&original)]
        );
        note.stop(timed_out);
        assert_eq!(note.settle(), None);

        // A stopped run records the worker's reason, whatever its program
        // made of it. The worker noticed the deadline first...
        for end in [cancelled(run_id), stop.clone(), cancel.clone()] {
            let note = Arc::new(RunStopNote::default());
            note.stop(timed_out);
            assert_eq!(
                recorded(&note, false, &[end]),
                [fail("Run timed out after 2 seconds")]
            );
            assert_eq!(note.settle(), Some(timed_out));
        }
        // ...or the program's own wait did, and the worker hasn't yet.
        for end in [cancelled(run_id), stop.clone(), cancel.clone()] {
            let note = Arc::new(RunStopNote::default());
            let deadline = RunDeadline::from(chrono::Utc::now());
            note.limit.set((budget, deadline.clone())).unwrap();
            assert_eq!(note.reason(), None, "no wait was cut off yet");
            deadline.note_cut_off(CutOff::TimedOut);
            assert_eq!(
                recorded(&note, false, &[end]),
                [fail("Run timed out after 2 seconds")]
            );
            assert_eq!(note.settle(), Some(timed_out));
        }

        // Other runs' events, and other events, pass through untouched.
        let note = Arc::new(RunStopNote::default());
        note.stop(timed_out);
        assert_eq!(
            recorded(
                &note,
                false,
                &[
                    cancelled(Uuid::now_v7()),
                    EngineEvent::run_start(&context(run_id))
                ]
            ),
            [fail(&original), ("run:start".to_string(), String::new())]
        );

        // Once `hard_stopped` is set (after the worker backstop finalized the
        // run and detached the VM thread), all lifecycle events for `run_id`
        // are suppressed while other runs still pass through.
        assert_eq!(
            recorded(
                &note,
                true,
                &[
                    EngineEvent::run_start(&context(run_id)),
                    stop.clone(),
                    cancelled(run_id),
                    cancelled(Uuid::now_v7()),
                ]
            ),
            [fail(&original)]
        );

        // The program and the worker's hard stop can reach the deadline in the
        // same instant. Whichever records the failure first, it is recorded once.
        for program_first in [true, false] {
            let note = Arc::new(RunStopNote::default());
            note.stop(timed_out);
            let collected = Arc::new(Collect::default());
            let hard_stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let program = StoppedRunEmitter {
                inner: collected.clone(),
                run_id,
                stopped: Arc::clone(&note),
                hard_stopped: Arc::clone(&hard_stopped),
            };
            if program_first {
                program.emit(cancelled(run_id));
            }
            hard_stopped.store(true, std::sync::atomic::Ordering::Release);
            note.record_unless_program_did(|| collected.emit(timed_out.failure(&context(run_id))));
            if !program_first {
                program.emit(cancelled(run_id));
            }
            assert_eq!(
                *collected.0.lock().unwrap(),
                [fail("Run timed out after 2 seconds")],
                "program first: {program_first}"
            );
        }

        // A run whose event another worker took over records no end here.
        let note = Arc::new(RunStopNote::default());
        note.stop(RunStop::ClaimLost(ClaimLoss::Lost));
        assert_eq!(
            recorded(
                &note,
                false,
                &[
                    cancelled(run_id),
                    stop,
                    EngineEvent::run_start(&context(run_id))
                ]
            ),
            [("run:start".to_string(), String::new())]
        );
    }

    /// The program recorded its end in time, and only its thread's handover
    /// is still due when the deadline passes: the run is not timed out, and
    /// the thread gets the hard grace to hand over before its slot is freed.
    #[tokio::test(start_paused = true)]
    async fn a_run_that_ended_in_time_is_not_stopped_during_its_handover() {
        let secs = std::time::Duration::from_secs;
        for (cancel, freed_after) in [
            (None, secs(2) + RUN_TIMEOUT_HARD_GRACE),
            (Some(Arc::default()), secs(2) + 2 * RUN_TIMEOUT_HARD_GRACE),
        ] {
            let budget = RunBudget::new(Some(2), secs(300), secs(3_600));
            let (budget_tx, budget_rx) = tokio::sync::oneshot::channel();
            budget_tx.send(budget).unwrap();
            let stopped = Arc::new(RunStopNote::default());
            assert_eq!(stopped.settle(), None);
            let started = tokio::time::Instant::now();
            let stop = run_must_stop(
                started,
                budget,
                budget_rx,
                None,
                std::future::pending(),
                Arc::clone(&stopped),
                cancel,
            );
            assert_eq!(stop.await, RunStop::TimedOut(budget));
            assert_eq!(started.elapsed(), freed_after);
            assert_eq!(stopped.settle(), None, "it still ended by itself");
        }
    }

    #[test]
    fn event_keepalive_cadence_gives_multiple_touches_per_reclaim_window() {
        // Exactly one third of the effective reclaim idle once above the floor.
        assert_eq!(event_keepalive_interval_ms(3 * 340_000), 340_000);
        // Tiny (test-sized) configurations are floored so the touch loop
        // cannot become a Redis-hammering busy loop.
        assert_eq!(
            event_keepalive_interval_ms(0),
            EVENT_KEEPALIVE_MIN_INTERVAL_MS
        );
        assert_eq!(
            event_keepalive_interval_ms(EVENT_KEEPALIVE_MIN_INTERVAL_MS),
            EVENT_KEEPALIVE_MIN_INTERVAL_MS
        );
        // At the default effective orphan idle (>= the floor), a delivery
        // gets at least two touch opportunities per reclaim window, so one
        // missed/failed touch cannot orphan it.
        let floor = min_event_orphan_idle_floor_ms(std::time::Duration::from_secs(
            DEFAULT_RUN_TIMEOUT_SECONDS,
        ));
        assert!(event_keepalive_interval_ms(floor) * 3 <= floor);
    }

    #[tokio::test]
    async fn event_keepalive_guard_aborts_touch_task_on_drop() {
        struct SignalOnDrop(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for SignalOnDrop {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
        // Construct the drop signal OUTSIDE the async block so it is owned by
        // the future itself: whether the abort lands before or after the
        // task's first poll, dropping the future runs the destructor.
        let signal = SignalOnDrop(Some(dropped_tx));
        let guard = EventKeepaliveGuard {
            touch_loop: tokio::spawn(async move {
                let _signal = signal;
                std::future::pending::<()>().await;
            }),
            claim: tokio::sync::watch::channel(None).1,
            pickup: None,
            delivery_id: String::new(),
            settling: Default::default(),
        };
        drop(guard);

        tokio::time::timeout(std::time::Duration::from_secs(5), dropped_rx)
            .await
            .expect("dropping the guard must abort the keepalive task")
            .expect("the aborted task must run its destructors");
    }

    #[tokio::test]
    async fn memory_event_lease_spawns_no_keepalive() {
        let queue = ProcessingQueue::<Message>::new(
            QueueType::Memory,
            "hot:event-keepalive-test".to_string(),
            None,
            Serialization::Json,
        )
        .expect("memory queue should build");
        queue
            .enqueue(Message {
                id: Uuid::now_v7(),
                head: Val::map_empty(),
                body: Val::map_empty(),
            })
            .await
            .expect("enqueue should succeed");
        let lease = queue
            .claim_blocking()
            .await
            .expect("claim should succeed")
            .expect("memory claim always yields a lease");

        assert!(
            spawn_event_lease_keepalive(&lease, 60_000, 0).is_none(),
            "memory backend has no PEL / orphan reclaim: keepalive must be a no-op"
        );

        // Drain the lease so the memory queue does not re-enqueue on drop.
        lease
            .process(|_message| async move { Ok::<(), WorkerError>(()) })
            .await
            .expect("processing the drained lease should succeed");
    }

    #[test]
    fn run_registration_guard_unregisters_run_on_drop() {
        let coordinator = Arc::new(ShutdownCoordinator::new(1));
        let run_id = Uuid::now_v7();
        coordinator.register_run(run_id);
        coordinator
            .register_cancel_token(run_id, Arc::new(std::sync::atomic::AtomicBool::new(false)));

        let guard = RunRegistration::new(Arc::clone(&coordinator), run_id);
        assert_eq!(coordinator.active_run_count(), 1);
        drop(guard);
        assert_eq!(coordinator.active_run_count(), 0);

        // unregister_run is idempotent, so explicit cleanup racing the guard
        // (e.g. fail_active_runs during shutdown) stays harmless.
        coordinator.unregister_run(&run_id);
        assert_eq!(coordinator.active_run_count(), 0);
    }

    #[tokio::test]
    async fn error_exit_from_event_handler_unregisters_active_run() {
        let (db, db_path) = migrated_sqlite_file_db().await;
        let test_data = hot::db::insert_test_data(&db)
            .await
            .expect("test data should insert");
        let build = Build::get_build(&db, &test_data.build_id)
            .await
            .expect("test build should exist");

        // An event env that differs from the build's project env forces the
        // early error exit in execute_single_event_handler, before any VM
        // execution or run side effects.
        let mismatched_env_id = Uuid::now_v7();
        let event_id = Uuid::now_v7();
        let stream_id = Uuid::now_v7();
        let event_message = EventMessage {
            id: event_id,
            head: AHashMap::new(),
            body: hot::lang::event::queue::EventMessageBody {
                event: hot::lang::event::Event {
                    event_id,
                    env_id: mismatched_env_id,
                    stream_id,
                    event_type: "hot:call".to_string(),
                    event_data: val!({
                        "fn": "demo/handler",
                        "args": [],
                    }),
                    event_time: chrono::Utc::now(),
                    target_project_id: None,
                    target_project_name: None,
                },
                execution_context: ExecutionContext::new(
                    Uuid::now_v7(),
                    stream_id,
                    hot::db::run::RunType::Call.as_id(),
                    Some(mismatched_env_id),
                    Some(test_data.user_id),
                    Some(test_data.org_id),
                    None,
                ),
            },
        };
        let event_handler = EventHandler {
            event_handler_id: Uuid::now_v7(),
            build_id: build.build_id,
            event_type: "hot:call".to_string(),
            ns: "demo".to_string(),
            var: "handler".to_string(),
            meta: None,
            value: None,
            file: None,
            line: None,
            column: None,
            position: None,
        };

        let worker_conf = get_resolved_conf(val!({}));
        let cache_dir =
            std::env::temp_dir().join(format!("hot-worker-test-cache-{}", Uuid::new_v4()));
        let cache = Arc::new(hot::lang::cache::bytecode_cache::BytecodeCache::new(
            cache_dir.clone(),
        ));
        let task_queue = Arc::new(
            ProcessingQueue::<TaskRequest>::new(
                QueueType::Memory,
                format!("worker-run-unregister-test-{}", Uuid::new_v4()),
                None,
                Serialization::Json,
            )
            .expect("task queue should build"),
        );
        let execution_services =
            Arc::new(WorkerExecutionServices::new(Arc::new(db.clone()), &worker_conf).await);

        // Mirror the event executor: the caller registers the run, then hands
        // unregistration responsibility to execute_single_event_handler.
        let shutdown_coordinator = Arc::new(ShutdownCoordinator::new(1));
        let run_id = Uuid::now_v7();
        shutdown_coordinator.register_run(run_id);
        assert_eq!(shutdown_coordinator.active_run_count(), 1);

        let result = execute_single_event_handler(
            &db,
            &build,
            &mismatched_env_id,
            &worker_conf,
            &event_handler,
            &event_message,
            None,
            None,
            None,
            cache,
            Arc::clone(&shutdown_coordinator),
            run_id,
            Arc::new(BuildPathCache::new()),
            None,
            None,
            task_queue,
            execution_services,
            Arc::new(Semaphore::new(1)),
            None,
        )
        .await;

        assert!(result.is_err(), "env mismatch must fail the handler");
        assert_eq!(
            shutdown_coordinator.active_run_count(),
            0,
            "an error exit must unregister the run so shutdown does not hang"
        );

        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
        let _ = std::fs::remove_dir_all(cache_dir);
    }

    /// A hot:call to a function no build has runs a deployed call handler,
    /// the target project's when it has one, so the call fails visibly.
    #[tokio::test]
    async fn missing_function_calls_run_a_deployed_call_handler() {
        let (db, db_path) = migrated_sqlite_file_db().await;
        let test_data = hot::db::insert_test_data(&db)
            .await
            .expect("test data should insert");
        let other_project_id = Uuid::now_v7();
        hot::db::Project::insert_project(
            &db,
            &other_project_id,
            &test_data.env_id,
            "other-project",
            &test_data.user_id,
        )
        .await
        .unwrap();
        let other_build_id = Uuid::now_v7();
        Build::insert_build(
            &db,
            &other_build_id,
            &other_project_id,
            "other-hash",
            0,
            Build::BUILD_TYPE_LIVE,
            &test_data.user_id,
        )
        .await
        .unwrap();
        Build::activate_build_directly(&db, &other_build_id, &test_data.user_id)
            .await
            .unwrap();
        let handler = |build_id| EventHandler {
            event_handler_id: Uuid::now_v7(),
            build_id,
            event_type: "hot:call".to_string(),
            ns: "::hot::lang".to_string(),
            var: "call-event-handler".to_string(),
            meta: None,
            value: None,
            file: None,
            line: None,
            column: None,
            position: None,
        };
        let handlers = [handler(test_data.build_id), handler(other_build_id)];
        let picked = |target| {
            let db = &db;
            let handlers = &handlers;
            async move {
                handler_for_missing_function(db, handlers, target)
                    .await
                    .unwrap()
                    .map(|h| h.build_id)
            }
        };

        // Only deployed, runnable builds qualify.
        assert_eq!(
            picked(Some(test_data.project_id)).await,
            Some(other_build_id)
        );

        Build::activate_build_directly(&db, &test_data.build_id, &test_data.user_id)
            .await
            .unwrap();
        assert_eq!(
            picked(Some(test_data.project_id)).await,
            Some(test_data.build_id)
        );
        assert_eq!(picked(Some(other_project_id)).await, Some(other_build_id));
        assert_eq!(picked(None).await, Some(test_data.build_id));
        let none: [EventHandler; 0] = [];
        assert!(
            handler_for_missing_function(&db, &none, None)
                .await
                .unwrap()
                .is_none()
        );

        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
    }

    /// Projects deployed as real bundles into one environment, with
    /// hot-std's schedule handlers registered as a deploy registers them, and
    /// the worker's routing and execution of their events.
    struct ScheduledProjects {
        db: DatabasePool,
        db_path: PathBuf,
        test_data: hot::db::TestData,
        workspace: tempfile::TempDir,
        build_path_cache: Arc<BuildPathCache>,
        cache: Arc<hot::lang::cache::bytecode_cache::BytecodeCache>,
        task_queue: Arc<ProcessingQueue<TaskRequest>>,
        execution_services: Arc<WorkerExecutionServices>,
    }

    impl ScheduledProjects {
        async fn new() -> Self {
            let (db, db_path) = migrated_sqlite_file_db().await;
            let test_data = hot::db::insert_test_data(&db).await.unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let cache = Arc::new(hot::lang::cache::bytecode_cache::BytecodeCache::new(
                workspace.path().join("cache"),
            ));
            let task_queue = Arc::new(
                ProcessingQueue::<TaskRequest>::new(
                    QueueType::Memory,
                    format!("worker-schedule-test-{}", Uuid::new_v4()),
                    None,
                    Serialization::Json,
                )
                .unwrap(),
            );
            let execution_services =
                Arc::new(WorkerExecutionServices::new(Arc::new(db.clone()), &val!({})).await);
            Self {
                db,
                db_path,
                test_data,
                workspace,
                build_path_cache: Arc::new(BuildPathCache::new()),
                cache,
                task_queue,
                execution_services,
            }
        }

        async fn add_project(&self, name: &str) -> Uuid {
            let project = Uuid::now_v7();
            hot::db::Project::insert_project(
                &self.db,
                &project,
                &self.test_data.env_id,
                name,
                &self.test_data.user_id,
            )
            .await
            .unwrap();
            project
        }

        /// Deploy `source` as `project`'s new build.
        async fn deploy(&self, project: Uuid, name: &str, source: &str) -> Uuid {
            let (db, user_id) = (&self.db, self.test_data.user_id);
            let build_id = Uuid::now_v7();
            let dir = self.workspace.path().join(build_id.to_string());
            let src_dir = dir.join("src");
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::write(src_dir.join(format!("{name}.hot")), source).unwrap();
            let bundle = hot::bundle::create_bundle(
                name,
                &[src_dir.to_string_lossy().to_string()],
                &[],
                &[],
                true,
                &[],
            )
            .unwrap();
            let zip_path = hot::bundle::write_bundle_zip(&bundle, &dir.join("build")).unwrap();
            Build::insert_build(
                db,
                &build_id,
                &project,
                name,
                0,
                Build::BUILD_TYPE_BUNDLE,
                &user_id,
            )
            .await
            .unwrap();
            let prepared = extract_and_precompile_event_bundle(
                std::fs::read(&zip_path).unwrap(),
                dir.join("extracted"),
                build_id,
                name.to_string(),
                true,
            )
            .unwrap();
            self.build_path_cache.insert(build_id, prepared.extract_dir);
            for (event_type, var) in [
                ("hot:schedule", "schedule-event-handler"),
                ("hot:schedule:new", "schedule-new-event-handler"),
                ("hot:schedule:cancel", "schedule-cancel-event-handler"),
            ] {
                EventHandler::insert_event_handler(
                    db,
                    &Uuid::now_v7(),
                    &build_id,
                    event_type,
                    "::hot::lang",
                    var,
                    Some(&serde_json::json!({"on-event": event_type, "once": true})),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
            }
            Build::activate_build_directly(db, &build_id, &user_id)
                .await
                .unwrap();
            build_id
        }

        /// An event as `send()` from a run of `build_id` publishes it, or as
        /// the API does with no build.
        fn event(&self, event_type: &str, event_data: Val, build_id: Option<Uuid>) -> EventMessage {
            let (event_id, stream_id) = (Uuid::now_v7(), Uuid::now_v7());
            let mut execution_context = ExecutionContext::new(
                Uuid::now_v7(),
                stream_id,
                hot::db::run::RunType::Event.as_id(),
                Some(self.test_data.env_id),
                Some(self.test_data.user_id),
                Some(self.test_data.org_id),
                None,
            );
            execution_context.build_id = build_id;
            EventMessage {
                id: event_id,
                head: AHashMap::new(),
                body: hot::lang::event::queue::EventMessageBody {
                    event: hot::lang::event::Event {
                        event_id,
                        env_id: self.test_data.env_id,
                        stream_id,
                        event_type: event_type.to_string(),
                        event_data,
                        event_time: chrono::Utc::now(),
                        target_project_id: None,
                        target_project_name: None,
                    },
                    execution_context,
                },
            }
        }

        /// The event the scheduler sends when `schedule` fires, pinned to its
        /// build.
        async fn fired(&self, schedule: &Uuid) -> EventMessage {
            let schedule = Schedule::get_schedule(&self.db, schedule).await.unwrap();
            let build = Build::get_build(&self.db, &schedule.build_id)
                .await
                .unwrap();
            let mut fired = self.event(
                "hot:schedule",
                val!({
                    "fn": format!("{}/{}", schedule.ns, schedule.var),
                    "args": match schedule.value {
                        Some(args) => serde_json::from_value::<Val>(args).unwrap(),
                        None => val!([{"schedule_id": schedule.schedule_id.to_string()}]),
                    },
                    "schedule_id": schedule.schedule_id.to_string(),
                }),
                Some(schedule.build_id),
            );
            fired.body.event.target_project_id = Some(build.project_id);
            fired.body.execution_context.run_type_id = hot::db::run::RunType::Schedule.as_id();
            fired
        }

        /// The once handlers the worker may run for an event, as it routes it.
        async fn routed(&self, event_message: &EventMessage) -> Vec<EventHandler> {
            let event_type = &event_message.body.event.event_type;
            let target =
                exact_target_build(event_type, event_message.body.execution_context.build_id);
            let (target, handlers) = event_handlers_for(
                &self.db,
                &self.test_data.env_id,
                event_type,
                &event_message.body.event.event_data,
                target,
            )
            .await
            .unwrap();
            assert!(
                target.is_none_or(|target| handlers.iter().all(|h| h.build_id == target)),
                "an exact target's handlers are its own"
            );
            partition_handlers_by_once_flag(handlers).0
        }

        /// Run the once handler the worker picks, the first one routed, and
        /// name the build it ran in, or say why the run failed.
        async fn execute(&self, event_message: EventMessage) -> Result<Uuid, String> {
            #[derive(Default)]
            struct Collect(std::sync::Mutex<Vec<hot::lang::emitter::EngineEvent>>);
            impl EngineEventEmitter for Collect {
                fn emit(&self, event: hot::lang::emitter::EngineEvent) {
                    self.0.lock().unwrap().push(event);
                }
            }
            let collect = Arc::new(Collect::default());
            let handler = self
                .routed(&event_message)
                .await
                .into_iter()
                .next()
                .expect("a once handler");
            let build = Build::get_build(&self.db, &handler.build_id).await.unwrap();
            let shutdown_coordinator = Arc::new(ShutdownCoordinator::new(1));
            let run_id = Uuid::now_v7();
            shutdown_coordinator.register_run(run_id);
            execute_single_event_handler(
                &self.db,
                &build,
                &self.test_data.env_id,
                &val!({}),
                &handler,
                &event_message,
                Some(Arc::clone(&collect) as Arc<dyn EngineEventEmitter>),
                None,
                None,
                Arc::clone(&self.cache),
                shutdown_coordinator,
                run_id,
                Arc::clone(&self.build_path_cache),
                None,
                None,
                Arc::clone(&self.task_queue),
                Arc::clone(&self.execution_services),
                Arc::new(Semaphore::new(4)),
                None,
            )
            .await?;
            let events = collect.0.lock().unwrap();
            match events.iter().find(|event| event.event_type == "run:fail") {
                Some(failed) => Err(format!("{:?}", failed.event_data.get("failure"))),
                None => Ok(handler.build_id),
            }
        }

        /// Arm a schedule from a run of `build_id`, and return its ID.
        async fn arm(&self, build_id: Uuid, function: &str, args: Val, timing: &str) -> Uuid {
            let ran_in = self
                .execute(self.event(
                    "hot:schedule:new",
                    val!({"fn": function, "args": args, "schedule": timing}),
                    Some(build_id),
                ))
                .await
                .unwrap();
            assert_eq!(
                ran_in, build_id,
                "the schedule is armed in the sender's build"
            );
            let (ns, var) = function.rsplit_once('/').unwrap();
            let armed: Vec<_> = Schedule::get_schedules_by_build(&self.db, &build_id, None, None)
                .await
                .unwrap()
                .into_iter()
                .filter(|schedule| schedule.ns == ns && schedule.var == var && schedule.active)
                .collect();
            assert_eq!(armed.len(), 1, "one {function} schedule on its build");
            armed[0].schedule_id
        }

        async fn close(self) {
            if let DatabasePool::Sqlite(pool) = &self.db {
                pool.close().await;
            }
            let _ = std::fs::remove_file(&self.db_path);
        }
    }

    /// A handler's setup is over before its run waits for an execution slot.
    /// As part of the setup, the wait ran into the setup watchdog on a worker
    /// whose slots were all busy, and three of those dead-lettered the event.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_handlers_setup_ends_before_its_run_waits_for_a_slot() {
        let projects = ScheduledProjects::new().await;
        let build_id = projects
            .deploy(
                projects.test_data.project_id,
                "program",
                "::program::slot ns\n\non-go meta {on-event: \"program:go\"} fn (event) { \"ran\" }\n",
            )
            .await;
        EventHandler::insert_event_handler(
            &projects.db,
            &Uuid::now_v7(),
            &build_id,
            "program:go",
            "::program::slot",
            "on-go",
            Some(&serde_json::json!({"on-event": "program:go"})),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let handler = EventHandler::get_event_handlers_by_build_and_event_type(
            &projects.db,
            &build_id,
            "program:go",
            None,
            None,
        )
        .await
        .unwrap()
        .remove(0);
        let event_message = projects.event("program:go", val!({}), Some(build_id));
        let build = Build::get_build(&projects.db, &build_id).await.unwrap();
        let slots = hot::run_slots::RunSlots::new(1);
        let services = WorkerExecutionServices::new(Arc::new(projects.db.clone()), &val!({}))
            .await
            .with_run_slots(slots.clone());
        let busy = slots.acquire().await;
        let shutdown_coordinator = Arc::new(ShutdownCoordinator::new(1));
        let run_id = Uuid::now_v7();
        shutdown_coordinator.register_run(run_id);
        let (source_tx, _source_rx) = tokio::sync::oneshot::channel();
        let (setup_tx, setup_rx) = tokio::sync::oneshot::channel();
        let run_started = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let conf = val!({});
        let run = execute_single_event_handler_inner(
            &projects.db,
            &build,
            None,
            false,
            None,
            &projects.test_data.env_id,
            &conf,
            &handler,
            &event_message,
            None,
            None,
            None,
            Arc::clone(&projects.cache),
            shutdown_coordinator,
            run_id,
            Arc::clone(&projects.build_path_cache),
            None,
            None,
            Arc::clone(&projects.task_queue),
            Arc::new(services),
            Arc::new(Semaphore::new(4)),
            None,
            None,
            source_tx,
            setup_tx,
            Arc::clone(&run_started),
        );
        let release = async {
            setup_rx.await.expect("the setup ends");
            assert!(!run_started.load(std::sync::atomic::Ordering::Acquire));
            drop(busy);
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            tokio::join!(run, release)
        })
        .await
        .expect("the setup must not wait for the slot");
        result.unwrap();
        assert!(run_started.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(slots.available(), 1);

        projects.close().await;
    }

    /// Two projects in one environment: a one-shot that one project arms with
    /// `send("hot:schedule:new", ...)` is bound to that project's build, so
    /// the other project's deployment leaves it alone and it fires where its
    /// function is. A schedule cancelled by function from Hot code is the
    /// sender's own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_one_shot_armed_from_hot_code_stays_with_its_project() {
        let projects = ScheduledProjects::new().await;
        let program = projects.test_data.project_id;
        let platform = projects.add_project("platform").await;
        const PLATFORM: &str = "::platform::core ns\n\nping fn (): Str { \"pong\" }\n";
        // The platform deploys first, so its handlers are first in the
        // environment.
        let platform_build = projects.deploy(platform, "platform", PLATFORM).await;
        let program_build = projects
            .deploy(
                program,
                "program",
                "::program::deadline ns\n\ndue fn (who: Str): Str { `due ${who}` }\n",
            )
            .await;

        // The program arms a one-shot of its own function from Hot code: it
        // is bound to the program's build.
        let schedule_id = projects
            .arm(
                program_build,
                "::program::deadline/due",
                val!(["a"]),
                "in 1 hour",
            )
            .await;
        assert!(
            Schedule::get_schedules_by_build(&projects.db, &platform_build, None, None)
                .await
                .unwrap()
                .is_empty()
        );

        // The platform deploys again, and the program's one-shot stays.
        let platform_redeploy = projects.deploy(platform, "platform", PLATFORM).await;
        let schedule = Schedule::get_schedule(&projects.db, &schedule_id)
            .await
            .unwrap();
        assert!(
            schedule.active,
            "another project's deployment leaves it armed"
        );
        assert_eq!(schedule.build_id, program_build);

        // It fires as the scheduler sends it, pinned to its build, and runs
        // the program's function there.
        let fired = projects.fired(&schedule_id).await;
        assert_eq!(projects.execute(fired).await.unwrap(), program_build);

        // Cancelled by function from the program, it is the program's own
        // schedule that goes.
        let cancelled_in = projects
            .execute(projects.event(
                "hot:schedule:cancel",
                val!({"fn": "::program::deadline/due"}),
                Some(program_build),
            ))
            .await
            .unwrap();
        assert_eq!(cancelled_in, program_build);
        assert!(
            !Schedule::get_schedule(&projects.db, &schedule_id)
                .await
                .unwrap()
                .active
        );

        // An event the API publishes names no build, and may run in any
        // project's build, as before.
        let mut published = projects
            .routed(&projects.event(
                "hot:schedule:new",
                val!({"fn": "::program::deadline/due", "args": ["a"], "schedule": "in 1 hour"}),
                None,
            ))
            .await
            .into_iter()
            .map(|handler| handler.build_id)
            .collect::<Vec<_>>();
        published.sort();
        let mut deployed = vec![platform_redeploy, program_build];
        deployed.sort();
        assert_eq!(published, deployed);

        projects.close().await;
    }

    /// A project's own deployment carries its dynamic schedules to the new
    /// build. One whose function the new build still defines fires there; one
    /// whose function it dropped fails as it fires, and is cancelled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_projects_deploy_carries_its_dynamic_schedules() {
        let projects = ScheduledProjects::new().await;
        let program = projects.test_data.project_id;
        let first = projects
            .deploy(
                program,
                "program",
                "::program::deadline ns\n\n\
                 due fn (who: Str): Str { `due ${who}` }\n\n\
                 tick fn (n: Int): Int { n }\n",
            )
            .await;
        let deadline = projects
            .arm(first, "::program::deadline/due", val!(["a"]), "in 1 hour")
            .await;
        let ticking = projects
            .arm(
                first,
                "::program::deadline/tick",
                val!([1]),
                "every day at 9am",
            )
            .await;

        // The program deploys a build that still defines `due`, and no
        // longer `tick`.
        let second = projects
            .deploy(
                program,
                "program",
                "::program::deadline ns\n\ndue fn (who: Str): Str { `still due ${who}` }\n",
            )
            .await;
        for carried in [deadline, ticking] {
            let carried = Schedule::get_schedule(&projects.db, &carried)
                .await
                .unwrap();
            assert!(carried.active, "the deployment carries it");
            assert_eq!(carried.build_id, second);
        }

        // The one-shot fires in the new build.
        let fired = projects.fired(&deadline).await;
        assert_eq!(projects.execute(fired).await.unwrap(), second);

        // The recurring schedule's function is gone: its run fails, and the
        // schedule is cancelled with the reason, so it doesn't fail again.
        let fired = projects.fired(&ticking).await;
        let error = projects.execute(fired).await.unwrap_err();
        assert!(
            error.contains("isn't defined in this build, so its schedule is cancelled"),
            "{error}"
        );
        let retired = Schedule::get_schedule(&projects.db, &ticking)
            .await
            .unwrap();
        assert!(!retired.active);
        assert_eq!(
            retired.meta.unwrap()["deactivation-reason"],
            hot::db::schedule::UNDEFINED_FUNCTION_REASON
        );

        projects.close().await;
    }

    #[tokio::test]
    async fn missing_deployed_bundle_never_falls_back_to_host_sources() {
        let (db, db_path) = migrated_sqlite_file_db().await;
        let test_data = hot::db::insert_test_data(&db)
            .await
            .expect("test data should insert");
        let bundle_id = Uuid::now_v7();
        Build::insert_build(
            &db,
            &bundle_id,
            &test_data.project_id,
            "missing-bundle",
            0,
            Build::BUILD_TYPE_BUNDLE,
            &test_data.user_id,
        )
        .await
        .unwrap();
        let build = Build::get_build(&db, &bundle_id)
            .await
            .expect("test build should exist");

        // A matching project name on the host is never a fallback for a deployed bundle.
        let event_env_id = test_data.env_id;
        let event_id = Uuid::now_v7();
        let stream_id = Uuid::now_v7();
        let event_message = EventMessage {
            id: event_id,
            head: AHashMap::new(),
            body: hot::lang::event::queue::EventMessageBody {
                event: hot::lang::event::Event {
                    event_id,
                    env_id: event_env_id,
                    stream_id,
                    event_type: "hot:call".to_string(),
                    event_data: val!({
                        "fn": "demo/handler",
                        "args": [],
                    }),
                    event_time: chrono::Utc::now(),
                    target_project_id: None,
                    target_project_name: None,
                },
                execution_context: ExecutionContext::new(
                    Uuid::now_v7(),
                    stream_id,
                    hot::db::run::RunType::Call.as_id(),
                    Some(event_env_id),
                    Some(test_data.user_id),
                    Some(test_data.org_id),
                    None,
                ),
            },
        };
        let event_handler = EventHandler {
            event_handler_id: Uuid::now_v7(),
            build_id: build.build_id,
            event_type: "hot:call".to_string(),
            ns: "demo".to_string(),
            var: "handler".to_string(),
            meta: None,
            value: None,
            file: None,
            line: None,
            column: None,
            position: None,
        };

        let worker_conf = get_resolved_conf(val!({
            "project": {"test-project": {"src": {"paths": ["hot/src"]}}}
        }));
        let cache_dir =
            std::env::temp_dir().join(format!("hot-worker-test-cache-{}", Uuid::new_v4()));
        let cache = Arc::new(hot::lang::cache::bytecode_cache::BytecodeCache::new(
            cache_dir.clone(),
        ));
        let task_queue = Arc::new(
            ProcessingQueue::<TaskRequest>::new(
                QueueType::Memory,
                format!("worker-run-unregister-test-{}", Uuid::new_v4()),
                None,
                Serialization::Json,
            )
            .expect("task queue should build"),
        );
        let execution_services =
            Arc::new(WorkerExecutionServices::new(Arc::new(db.clone()), &worker_conf).await);

        // Mirror the event executor: the caller registers the run, then hands
        // unregistration responsibility to execute_single_event_handler.
        let shutdown_coordinator = Arc::new(ShutdownCoordinator::new(1));
        let run_id = Uuid::now_v7();
        shutdown_coordinator.register_run(run_id);
        assert_eq!(shutdown_coordinator.active_run_count(), 1);

        let result = execute_single_event_handler(
            &db,
            &build,
            &event_env_id,
            &worker_conf,
            &event_handler,
            &event_message,
            None,
            None,
            None,
            cache,
            Arc::clone(&shutdown_coordinator),
            run_id,
            Arc::new(BuildPathCache::new()),
            None,
            None,
            task_queue,
            execution_services,
            Arc::new(Semaphore::new(1)),
            None,
        )
        .await;

        let error = result.unwrap_err();
        assert!(
            error.contains("Failed to retrieve build"),
            "missing bundle must stop source resolution before host source compilation"
        );
        // Nothing ran: the event is delivered again rather than acknowledged.
        assert!(run_never_started(&error).is_some(), "{error}");
        assert_eq!(
            shutdown_coordinator.active_run_count(),
            0,
            "an error exit must unregister the run so shutdown does not hang"
        );

        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
        let _ = std::fs::remove_dir_all(cache_dir);
    }

    /// Answer `GET /<ms>` after that many milliseconds, so a handler can wait
    /// on a real call for as long as a test needs.
    async fn spawn_slow_http_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 1024];
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        match socket.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => request.extend_from_slice(&buffer[..read]),
                        }
                    }
                    let delay_ms = String::from_utf8_lossy(&request)
                        .split_whitespace()
                        .nth(1)
                        .and_then(|path| path.trim_start_matches('/').parse().ok())
                        .unwrap_or(0);
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        });
        format!("http://{address}")
    }

    /// A run that fails before its worker sees the request to cancel it is
    /// recorded as cancelled if it would be tried again, and is published to its
    /// stream and its environment as that. Nothing here polls for requests, so
    /// the worker never sees one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failure_recorded_as_cancelled_is_published_as_cancelled() {
        use hot::stream::{EnvSubscriberFactory, StreamNext, StreamSubscriberFactory};
        let projects = ScheduledProjects::new().await;
        let (db, data) = (&projects.db, &projects.test_data);
        let source = r#"::jobs ns

::http ::hot::http

failing fn (event) { fail("no luck") }

slow meta {timeout: 1}
fn (event) { ::http/get(event.data.url).status }
"#;
        let build_id = projects.deploy(data.project_id, "jobs", source).await;
        let build = Build::get_build(db, &build_id).await.unwrap();
        for var in ["failing", "slow"] {
            let event_type = format!("jobs:{var}");
            let meta = serde_json::json!({
                "on-event": event_type,
                "retry": {"attempts": 1, "delay": 60_000},
            });
            EventHandler::insert_event_handler(
                db,
                &Uuid::now_v7(),
                &build_id,
                &event_type,
                "::jobs",
                var,
                Some(&meta),
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        }
        let url = format!("{}/3000", spawn_slow_http_server().await);
        let emitter: Arc<dyn EngineEventEmitter> = Arc::new(
            DatabaseEngineEventEmitter::new_with_pool_and_blob_store(db.clone(), None),
        );
        let pubsub = Arc::new(StreamPubSub::new(StreamPubSubType::Memory, None, false).unwrap());
        let mut env_events = pubsub.subscribe_env(data.env_id).await.unwrap();

        for (var, cancel, expected) in [
            ("failing", true, ("run:cancel", "not needed any more")),
            ("failing", false, ("run:fail", "no luck")),
            ("slow", true, ("run:cancel", "not needed any more")),
            ("slow", false, ("run:fail", "Run timed out after 1 second")),
        ] {
            let event_type = format!("jobs:{var}");
            let message = projects.event(&event_type, val!({"url": url.clone()}), None);
            let event = &message.body.event;
            hot::db::Event::insert_event(
                db,
                &event.event_id,
                &data.env_id,
                &event.stream_id,
                &event_type,
                &serde_json::json!({"url": url}),
                event.event_time,
                &data.user_id,
                None,
            )
            .await
            .unwrap();
            if cancel {
                hot::db::CancelRequest::create(db, &data.env_id, &event.event_id, expected.1)
                    .await
                    .unwrap();
            }
            let mut stream_events = pubsub
                .subscribe_in_env(data.env_id, event.stream_id)
                .await
                .unwrap();
            let handler = EventHandler::get_event_handlers_by_build(db, &build_id, None, None)
                .await
                .unwrap()
                .into_iter()
                .find(|handler| handler.var == var)
                .unwrap();
            let run_id = Uuid::now_v7();
            let coordinator = Arc::new(ShutdownCoordinator::new(1));
            coordinator.register_run(run_id);
            let _ = execute_single_event_handler(
                db,
                &build,
                &data.env_id,
                &val!({"worker": {"cancel-on-timeout": false}}),
                &handler,
                &message,
                Some(Arc::clone(&emitter)),
                None,
                None,
                Arc::clone(&projects.cache),
                coordinator,
                run_id,
                Arc::clone(&projects.build_path_cache),
                None,
                Some(Arc::clone(&pubsub)),
                Arc::clone(&projects.task_queue),
                Arc::clone(&projects.execution_services),
                Arc::new(Semaphore::new(4)),
                None,
            )
            .await;

            let wait = std::time::Duration::from_secs(10);
            let published = tokio::time::timeout(wait, async {
                let env_end = loop {
                    match env_events.next().await.unwrap() {
                        EnvEvent::RunCancel { reason, .. } => break ("run:cancel", reason),
                        EnvEvent::RunFail { error, .. } => break ("run:fail", error),
                        _ => {}
                    }
                };
                let stream_end = loop {
                    match stream_events.next().await {
                        StreamNext::Event(StreamEvent::RunCancel { reason, .. }) => {
                            break ("run:cancel", reason);
                        }
                        StreamNext::Event(StreamEvent::RunFail { error, .. }) => {
                            break ("run:fail", error);
                        }
                        StreamNext::Event(_) => {}
                        other => panic!("{other:?}"),
                    }
                };
                [("environment", env_end), ("stream", stream_end)]
            });
            for (listener, (event, text)) in published.await.expect("the run's end is published") {
                let text = text.unwrap_or_default();
                assert!(
                    event == expected.0 && text.contains(expected.1),
                    "{var}, cancel {cancel}: the {listener} heard {event} {text:?}"
                );
            }
        }
        projects.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn function_timeout_meta_sets_the_run_budget_up_to_the_cap() {
        /// How a run ended, as recorded: its lifecycle event and failure text.
        #[derive(Default)]
        struct RunEnds(std::sync::Mutex<Vec<(String, String)>>);
        impl EngineEventEmitter for RunEnds {
            fn emit(&self, event: hot::lang::emitter::EngineEvent) {
                if ["run:stop", "run:fail", "run:cancel"].contains(&event.event_type.as_str()) {
                    let message = event
                        .event_data
                        .get("msg")
                        .map(|_| event.event_data.get_str("msg"));
                    self.0
                        .lock()
                        .unwrap()
                        .push((event.event_type.clone(), message.unwrap_or_default()));
                }
            }
        }

        let (db, db_path) = migrated_sqlite_file_db().await;
        let test_data = hot::db::insert_test_data(&db).await.unwrap();
        let slow_server = spawn_slow_http_server().await;

        // A deployed bundle of handlers that wait on the slow server.
        let workspace = tempfile::tempdir().unwrap();
        let src_dir = workspace.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(
            src_dir.join("timeout_test.hot"),
            r#"::timeout-test ns

::http ::hot::http

quick meta {on-event: "timeout-test:quick", timeout: 2}
fn (event) {
    ::http/get(`${event.data.url}/${event.data.wait}`).status
}

patient meta {on-event: "timeout-test:patient", timeout: 10}
fn (event) {
    ::http/get(`${event.data.url}/${event.data.wait}`).status
}

greedy meta {on-event: "timeout-test:greedy", timeout: 60}
fn (event) {
    ::http/get(`${event.data.url}/${event.data.wait}`).status
}

forgiving meta {on-event: "timeout-test:forgiving", timeout: 2}
fn (event) {
    if(is-err(::http/get(`${event.data.url}/${event.data.wait}`)), "no answer", "answered")
}

called meta {timeout: 10}
fn (url: Str, wait: Int): Int {
    ::http/get(`${url}/${wait}`).status
}
"#,
        )
        .unwrap();
        // Like a deploy, the bundle leaves hot-std to the runtime.
        let bundle = hot::bundle::create_bundle(
            "timeout-test",
            &[src_dir.to_string_lossy().to_string()],
            &[],
            &[],
            true,
            &[],
        )
        .unwrap();
        let zip_path =
            hot::bundle::write_bundle_zip(&bundle, &workspace.path().join("build")).unwrap();
        let build_id = Uuid::now_v7();
        Build::insert_build(
            &db,
            &build_id,
            &test_data.project_id,
            "timeout-test",
            0,
            Build::BUILD_TYPE_BUNDLE,
            &test_data.user_id,
        )
        .await
        .unwrap();
        let build = Build::get_build(&db, &build_id).await.unwrap();
        let prepared = extract_and_precompile_event_bundle(
            std::fs::read(&zip_path).unwrap(),
            workspace.path().join("extracted"),
            build_id,
            "timeout-test".to_string(),
            true,
        )
        .unwrap();
        let build_path_cache = Arc::new(BuildPathCache::new());
        build_path_cache.insert(build_id, prepared.extract_dir);

        let execution_services =
            Arc::new(WorkerExecutionServices::new(Arc::new(db.clone()), &val!({})).await);
        let cache = Arc::new(hot::lang::cache::bytecode_cache::BytecodeCache::new(
            workspace.path().join("cache"),
        ));
        let task_queue = Arc::new(
            ProcessingQueue::<TaskRequest>::new(
                QueueType::Memory,
                format!("worker-timeout-meta-test-{}", Uuid::new_v4()),
                None,
                Serialization::Json,
            )
            .unwrap(),
        );
        let coordinator = Arc::new(ShutdownCoordinator::new(1));
        let newest_event = std::cell::Cell::new(Uuid::nil());
        // Run one event through the worker, timing it from the moment the
        // handler is handed over.
        let run = |event_type: &str,
                   handler: (&str, &str),
                   event_data: Val,
                   worker_conf: Val,
                   claim: Option<watch::Receiver<Option<ClaimLoss>>>| {
            let event_id = Uuid::now_v7();
            newest_event.set(event_id);
            let shutdown_coordinator = Arc::clone(&coordinator);
            let stream_id = Uuid::now_v7();
            let event_message = EventMessage {
                id: event_id,
                head: AHashMap::new(),
                body: hot::lang::event::queue::EventMessageBody {
                    event: hot::lang::event::Event {
                        event_id,
                        env_id: test_data.env_id,
                        stream_id,
                        event_type: event_type.to_string(),
                        event_data,
                        event_time: chrono::Utc::now(),
                        target_project_id: None,
                        target_project_name: None,
                    },
                    execution_context: ExecutionContext::new(
                        Uuid::now_v7(),
                        stream_id,
                        hot::db::run::RunType::Event.as_id(),
                        Some(test_data.env_id),
                        Some(test_data.user_id),
                        Some(test_data.org_id),
                        None,
                    ),
                },
            };
            let event_handler = EventHandler {
                event_handler_id: Uuid::now_v7(),
                build_id,
                event_type: event_type.to_string(),
                ns: handler.0.to_string(),
                var: handler.1.to_string(),
                meta: None,
                value: None,
                file: None,
                line: None,
                column: None,
                position: None,
            };
            let (db, build, cache, build_path_cache, task_queue, execution_services) = (
                db.clone(),
                build.clone(),
                Arc::clone(&cache),
                Arc::clone(&build_path_cache),
                Arc::clone(&task_queue),
                Arc::clone(&execution_services),
            );
            let env_id = test_data.env_id;
            let ends = Arc::new(RunEnds::default());
            async move {
                let run_id = Uuid::now_v7();
                shutdown_coordinator.register_run(run_id);
                let started = std::time::Instant::now();
                let result = execute_single_event_handler(
                    &db,
                    &build,
                    &env_id,
                    &worker_conf,
                    &event_handler,
                    &event_message,
                    Some(ends.clone() as Arc<dyn EngineEventEmitter>),
                    None,
                    None,
                    cache,
                    shutdown_coordinator,
                    run_id,
                    build_path_cache,
                    None,
                    None,
                    task_queue,
                    execution_services,
                    Arc::new(Semaphore::new(4)),
                    claim,
                )
                .await;
                let elapsed = started.elapsed();
                let ends = std::mem::take(&mut *ends.0.lock().unwrap());
                (result, elapsed, ends)
            }
        };
        let secs = std::time::Duration::from_secs_f64;
        // A detached VM keeps waiting on its call after a hard timeout, so
        // the hard timeout lands exactly at the budget without the grace.
        let no_cancel = |run_timeout: i64, max_run_timeout: i64| {
            val!({"worker": {
                "run-timeout": run_timeout,
                "max-run-timeout": max_run_timeout,
                "cancel-on-timeout": false,
            }})
        };

        // `timeout: 2` ends the run at 2 seconds, well short of the default.
        let (result, elapsed, ends) = run(
            "timeout-test:quick",
            ("::timeout-test", "quick"),
            val!({"url": slow_server.clone(), "wait": 30_000}),
            no_cancel(30, 3_600),
            None,
        )
        .await;
        assert_eq!(result.unwrap_err(), "Run timed out after 2 seconds");
        assert!(elapsed >= secs(2.0) && elapsed < secs(10.0), "{elapsed:?}");

        let failed = |error: &str| vec![("run:fail".to_string(), error.to_string())];
        let timed_out = |seconds: u64| failed(&format!("Run timed out after {seconds} seconds"));
        let succeeded = || vec![("run:stop".to_string(), String::new())];
        assert_eq!(ends, timed_out(2));

        // A program that handles a failed request can't turn its own timeout
        // into a success, whether or not the worker asks it to stop.
        for cancel_on_timeout in [true, false] {
            let (result, elapsed, ends) = run(
                "timeout-test:forgiving",
                ("::timeout-test", "forgiving"),
                val!({"url": slow_server.clone(), "wait": 30_000}),
                val!({"worker": {
                    "run-timeout": 30,
                    "max-run-timeout": 3_600,
                    "cancel-on-timeout": cancel_on_timeout,
                }}),
                None,
            )
            .await;
            assert_eq!(ends, timed_out(2), "cancel-on-timeout {cancel_on_timeout}");
            assert_eq!(result.unwrap_err(), "Run timed out after 2 seconds");
            assert!(elapsed >= secs(2.0) && elapsed < secs(10.0), "{elapsed:?}");
        }

        // `timeout: 10` outlives a 2-second default.
        let (result, elapsed, ends) = run(
            "timeout-test:patient",
            ("::timeout-test", "patient"),
            val!({"url": slow_server.clone(), "wait": 3_500}),
            no_cancel(2, 3_600),
            None,
        )
        .await;
        result.unwrap();
        assert_eq!(ends, succeeded());
        assert!(elapsed >= secs(3.5), "{elapsed:?}");

        // `timeout: 60` above a 3-second cap ends at the cap, and says so.
        let (result, elapsed, ends) = run(
            "timeout-test:greedy",
            ("::timeout-test", "greedy"),
            val!({"url": slow_server.clone(), "wait": 30_000}),
            no_cancel(2, 3),
            None,
        )
        .await;
        let capped = "Run timed out after 3 seconds (its timeout of 60 seconds is capped by worker.max-run-timeout)";
        assert_eq!(result.unwrap_err(), capped);
        assert_eq!(ends, failed(capped));
        assert!(elapsed >= secs(3.0) && elapsed < secs(10.0), "{elapsed:?}");

        // A call takes the called function's timeout, not the generic
        // call handler's default.
        let (result, elapsed, ends) = run(
            "hot:call",
            ("::hot::lang", "call-event-handler"),
            val!({"fn": "::timeout-test/called", "args": [slow_server.clone(), 3_500]}),
            no_cancel(2, 3_600),
            None,
        )
        .await;
        result.unwrap();
        assert_eq!(ends, succeeded());
        assert!(elapsed >= secs(3.5), "{elapsed:?}");

        // A run somebody cancels stops long before its own timeout. It ends
        // as cancelled with their reason, also when its program handles the
        // failed request, and its event is done.
        for (event_type, var) in [
            ("timeout-test:patient", "patient"),
            ("timeout-test:forgiving", "forgiving"),
        ] {
            let running = run(
                event_type,
                ("::timeout-test", var),
                val!({"url": slow_server.clone(), "wait": 30_000}),
                val!({"worker": {"run-timeout": 30, "max-run-timeout": 3_600}}),
                None,
            );
            let request = ("Not needed".to_string(), chrono::Utc::now());
            let requests = AHashMap::from_iter([(newest_event.get(), request)]);
            let coordinator = Arc::clone(&coordinator);
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                coordinator.add_cancel_requests(requests);
            });
            let (result, elapsed, ends) = running.await;
            result.unwrap();
            assert_eq!(
                ends,
                [("run:cancel".to_string(), "Not needed".to_string())],
                "{var}"
            );
            assert!(elapsed < secs(1.9), "{var}: {elapsed:?}");
        }

        // A run whose worker loses its claim on the event stops at once,
        // long before its own timeout.
        let (mut fence, claim) = ClaimFence::new(
            std::time::Duration::from_secs(300),
            std::time::Duration::from_secs(450),
            tokio::time::Instant::now(),
        );
        let lose_claim = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            fence.observe(
                Some(hot::queue::streams::PendingTouch::Reclaimed),
                tokio::time::Instant::now(),
            )
        });
        let (result, elapsed, ends) = run(
            "timeout-test:patient",
            ("::timeout-test", "patient"),
            val!({"url": slow_server.clone(), "wait": 30_000}),
            no_cancel(2, 3_600),
            Some(claim),
        )
        .await;
        assert_eq!(
            result.unwrap_err(),
            "Run stopped: another worker took over its event"
        );
        assert_eq!(ends, vec![], "the other worker records its end");
        assert!(elapsed >= secs(1.0) && elapsed < secs(10.0), "{elapsed:?}");
        assert_eq!(lose_claim.await.unwrap(), Some(ClaimLoss::Lost));

        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_info_names_the_retries_of_its_handler_or_schedule() {
        #[derive(Default)]
        struct Collect(std::sync::Mutex<Vec<hot::lang::emitter::EngineEvent>>);
        impl EngineEventEmitter for Collect {
            fn emit(&self, event: hot::lang::emitter::EngineEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let (db, db_path) = migrated_sqlite_file_db().await;
        let test_data = hot::db::insert_test_data(&db).await.unwrap();

        // A deployed bundle whose functions answer with what `info()` reads.
        let workspace = tempfile::tempdir().unwrap();
        let src_dir = workspace.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(
            src_dir.join("retry_info_test.hot"),
            r#"::retry-info-test ns

retries fn (): Map {
    run info().run
    {attempt: run.retry-attempt, max: run.max-retries, delay: run.retry-delay}
}

simple meta {on-event: "retry-info:simple", retry: 3}
fn (event) { retries() }

full meta {on-event: "retry-info:full", retry: {attempts: 5, delay: 10000}}
fn (event) { retries() }

bare meta {on-event: "retry-info:bare"}
fn (event) { retries() }

off meta {on-event: "retry-info:off", retry: {attempts: 0, delay: 10000}}
fn (event) { retries() }

background fn (): Int { 1 }

starter meta {on-event: "retry-info:starter", retry: 3}
fn (event) {
    run ::hot::task/start(background).origin-run
    {attempt: run.retry-attempt, max: run.max-retries, delay: run.retry-delay}
}

nightly meta {schedule: "0 2 * * *", retry: 2}
fn (event) { retries() }

hourly meta {schedule: "0 * * * *", retry: {attempts: 4, delay: 30000}}
fn (event) { retries() }

weekly meta {schedule: "0 3 * * 1"}
fn (event) { retries() }

called meta {retry: 3}
fn (): Map { retries() }
"#,
        )
        .unwrap();
        let src_paths = [src_dir.to_string_lossy().to_string()];
        let bundle =
            hot::bundle::create_bundle("retry-info-test", &src_paths, &[], &[], true, &[]).unwrap();
        let zip_path =
            hot::bundle::write_bundle_zip(&bundle, &workspace.path().join("build")).unwrap();
        let build_id = Uuid::now_v7();
        Build::insert_build(
            &db,
            &build_id,
            &test_data.project_id,
            "retry-info-test",
            0,
            Build::BUILD_TYPE_BUNDLE,
            &test_data.user_id,
        )
        .await
        .unwrap();
        let build = Build::get_build(&db, &build_id).await.unwrap();
        // As a deploy does, store the meta the compiler extracts.
        let extracted = hot::lang::engine::Engine::extract_handlers_and_scheduled_functions(
            &src_paths, None, None, false,
        )
        .unwrap();
        EventHandler::insert_event_handlers_for_build(
            &db,
            &build_id,
            &extracted.event_handlers,
            &extracted.send_targets,
        )
        .await
        .unwrap();
        Schedule::insert_schedules_for_build(
            &db,
            &build_id,
            &extracted.scheduled_functions,
            &extracted.send_targets,
        )
        .await
        .unwrap();
        let prepared = extract_and_precompile_event_bundle(
            std::fs::read(&zip_path).unwrap(),
            workspace.path().join("extracted"),
            build_id,
            "retry-info-test".to_string(),
            true,
        )
        .unwrap();
        let build_path_cache = Arc::new(BuildPathCache::new());
        build_path_cache.insert(build_id, prepared.extract_dir);
        let execution_services =
            Arc::new(WorkerExecutionServices::new(Arc::new(db.clone()), &val!({})).await);
        let cache = Arc::new(hot::lang::cache::bytecode_cache::BytecodeCache::new(
            workspace.path().join("cache"),
        ));
        let task_queue = Arc::new(
            ProcessingQueue::<TaskRequest>::new(
                QueueType::Memory,
                format!("worker-retry-info-test-{}", Uuid::new_v4()),
                None,
                Serialization::Json,
            )
            .unwrap(),
        );

        // Run one event through the worker and return what its run reported.
        let run = |event_type: String, handler: EventHandler, event_data: Val, attempt: i16| {
            let event_id = Uuid::now_v7();
            let stream_id = Uuid::now_v7();
            let event_message = EventMessage {
                id: event_id,
                head: AHashMap::new(),
                body: hot::lang::event::queue::EventMessageBody {
                    event: hot::lang::event::Event {
                        event_id,
                        env_id: test_data.env_id,
                        stream_id,
                        event_type,
                        event_data,
                        event_time: chrono::Utc::now(),
                        target_project_id: None,
                        target_project_name: None,
                    },
                    execution_context: ExecutionContext::new(
                        Uuid::now_v7(),
                        stream_id,
                        hot::db::run::RunType::Event.as_id(),
                        Some(test_data.env_id),
                        Some(test_data.user_id),
                        Some(test_data.org_id),
                        None,
                    )
                    .with_retry_attempt(attempt),
                },
            };
            let (db, build, cache, build_path_cache, task_queue, execution_services) = (
                db.clone(),
                build.clone(),
                Arc::clone(&cache),
                Arc::clone(&build_path_cache),
                Arc::clone(&task_queue),
                Arc::clone(&execution_services),
            );
            let env_id = test_data.env_id;
            async move {
                let events = Arc::new(Collect::default());
                let shutdown_coordinator = Arc::new(ShutdownCoordinator::new(1));
                let run_id = Uuid::now_v7();
                shutdown_coordinator.register_run(run_id);
                execute_single_event_handler(
                    &db,
                    &build,
                    &env_id,
                    &val!({}),
                    &handler,
                    &event_message,
                    Some(events.clone()),
                    None,
                    None,
                    cache,
                    shutdown_coordinator,
                    run_id,
                    build_path_cache,
                    None,
                    None,
                    task_queue,
                    execution_services,
                    Arc::new(Semaphore::new(4)),
                    None,
                )
                .await
                .unwrap();
                let events = events.0.lock().unwrap();
                let stop = events.iter().find(|e| e.event_type == "run:stop");
                stop.and_then(|e| e.event_data.get("result"))
                    .unwrap_or_else(|| panic!("no run:stop result in {events:?}"))
            }
        };
        // The handler a deploy stored for an event.
        let stored = |event_type: &'static str| {
            let db = db.clone();
            async move {
                EventHandler::get_event_handlers_by_build_and_event_type(
                    &db, &build_id, event_type, None, None,
                )
                .await
                .unwrap()
                .remove(0)
            }
        };
        let on_event = |event_type: &'static str, event_data: Val, attempt: i16| {
            let stored = stored(event_type);
            let run = &run;
            async move { run(event_type.to_string(), stored.await, event_data, attempt).await }
        };
        // Calls and schedules run through hot-std's generic handlers, whose
        // own meta has no `retry`.
        let generic = |event_type: &str, var: &str| EventHandler {
            event_handler_id: Uuid::now_v7(),
            build_id,
            event_type: event_type.to_string(),
            ns: "::hot::lang".to_string(),
            var: var.to_string(),
            meta: Some(serde_json::json!({"on-event": event_type, "once": true})),
            value: None,
            file: None,
            line: None,
            column: None,
            position: None,
        };
        let on_schedule = |var: &'static str, attempt: i16| {
            let event_data = val!({
                "fn": format!("::retry-info-test/{var}"),
                "args": [{"type": "hot:schedule"}],
            });
            run(
                "hot:schedule".to_string(),
                generic("hot:schedule", "schedule-event-handler"),
                event_data,
                attempt,
            )
        };
        let report = |attempt: i64, max: i64, delay: i64| val!({"attempt": attempt, "max": max, "delay": delay});

        // `retry: 3` takes the default delay, on the first try and on a retry.
        assert_eq!(
            on_event("retry-info:simple", val!({}), 0).await,
            report(0, 3, 1_000)
        );
        assert_eq!(
            on_event("retry-info:simple", val!({}), 2).await,
            report(2, 3, 1_000)
        );
        // A retry started from the app carries its attempt in the event.
        let manual_retry = val!({"retry": {
            "origin-run-id": test_data.run_id.to_string(),
            "attempt": 1,
        }});
        assert_eq!(
            on_event("retry-info:simple", manual_retry, 0).await,
            report(1, 3, 1_000)
        );

        // The full form names its own delay.
        assert_eq!(
            on_event("retry-info:full", val!({}), 0).await,
            report(0, 5, 10_000)
        );
        assert_eq!(
            on_event("retry-info:full", val!({}), 4).await,
            report(4, 5, 10_000)
        );

        // A task's `origin-run` is the same run.
        assert_eq!(
            on_event("retry-info:starter", val!({}), 1).await,
            report(1, 3, 1_000)
        );

        // No `retry`, or none to make: 0 for both, never null or the default
        // delay of retries that won't happen.
        assert_eq!(
            on_event("retry-info:bare", val!({}), 0).await,
            report(0, 0, 0)
        );
        assert_eq!(
            on_event("retry-info:off", val!({}), 0).await,
            report(0, 0, 0)
        );

        // A schedule's `retry` is on its own meta, in either form.
        assert_eq!(on_schedule("nightly", 0).await, report(0, 2, 1_000));
        assert_eq!(on_schedule("nightly", 1).await, report(1, 2, 1_000));
        assert_eq!(on_schedule("hourly", 0).await, report(0, 4, 30_000));
        assert_eq!(on_schedule("hourly", 3).await, report(3, 4, 30_000));
        assert_eq!(on_schedule("weekly", 0).await, report(0, 0, 0));

        // A redeploy deactivates the schedule, but its retries still run.
        Schedule::deactivate_schedules_by_build(&db, &build_id)
            .await
            .unwrap();
        assert_eq!(on_schedule("hourly", 2).await, report(2, 4, 30_000));

        // Hot doesn't retry a call, whatever its function's meta says.
        assert_eq!(
            run(
                "hot:call".to_string(),
                generic("hot:call", "call-event-handler"),
                val!({"fn": "::retry-info-test/called", "args": []}),
                0,
            )
            .await,
            report(0, 0, 0)
        );

        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn payload_retry_origin_cannot_cross_environment_scope() {
        let db = hot::db::test_db().await;
        let fixture = hot::db::insert_test_data(&db).await.unwrap();
        let retry = hot::env::retry::RetryContext::from_event_data(
            &val!({"retry": {"origin-run-id": fixture.run_id.to_string(), "attempt": 1}}),
            &val!({}),
        )
        .unwrap();
        validate_event_origin_scope(&db, fixture.env_id, retry.origin_run_id, None)
            .await
            .unwrap();
        let other_env = Uuid::now_v7();
        Env::insert_env(&db, &other_env, &fixture.org_id, "other", &fixture.user_id)
            .await
            .unwrap();
        assert!(
            validate_event_origin_scope(&db, other_env, retry.origin_run_id, Some(Uuid::now_v7()))
                .await
                .unwrap_err()
                .contains("another environment")
        );
        assert!(
            validate_event_origin_scope(&db, fixture.env_id, Some(Uuid::now_v7()), None)
                .await
                .is_err()
        );
        validate_event_origin_scope(&db, other_env, None, None)
            .await
            .unwrap();
    }

    #[test]
    fn event_bundles_never_inherit_host_resources() {
        use hot::lang::hot::resource::{self, ThreadRegistryGuard};
        let host = tempfile::tempdir().unwrap();
        std::fs::write(host.path().join("host-secret.txt"), "host-only").unwrap();
        let _host = ThreadRegistryGuard::install(Arc::new(resource::build_registry(
            &[host.path().to_path_buf()],
            false,
            &[],
        )));
        assert!(
            resource::get_registry()
                .entries
                .contains_key("host-secret.txt")
        );
        let bundle = tempfile::tempdir().unwrap();
        {
            let _bundle = install_event_resource_scope(true, Some(bundle.path()));
            assert!(resource::get_registry().entries.is_empty());
        }
        assert!(
            resource::get_registry()
                .entries
                .contains_key("host-secret.txt")
        );
        std::fs::create_dir_all(bundle.path().join("resources")).unwrap();
        std::fs::write(bundle.path().join("resources/bundle.txt"), "bundle-only").unwrap();
        std::fs::write(
            bundle.path().join("manifest.hot"),
            r#"{"hot.bundle.test":{"resources":[{"path":"bundle.txt","hash":"","size":11}]}}"#,
        )
        .unwrap();
        let _bundle = install_event_resource_scope(true, Some(bundle.path()));
        let registry = resource::get_registry();
        assert!(registry.entries.contains_key("bundle.txt"));
        assert!(!registry.entries.contains_key("host-secret.txt"));
    }

    #[tokio::test]
    async fn event_bundle_initializers_use_bundle_resources_on_every_cache_path() {
        use hot::lang::cache::bytecode_cache::BytecodeCache;
        use hot::lang::hot::resource::{self, ThreadRegistryGuard};

        fn invoke_initializer(
            extract_dir: &std::path::Path,
            manifest: &hot::bundle::BundleManifest,
            host_registry: Arc<resource::ResourceRegistry>,
            expected: &str,
        ) {
            let _host = ThreadRegistryGuard::install(host_registry);
            let _bundle = install_event_resource_scope(true, Some(extract_dir));
            let cache = BytecodeCache::new(extract_dir.join(".hot/cache"));
            let cached = cache.load(manifest.cache_key.as_deref().unwrap()).unwrap();
            let result = hot::lang::engine::Engine::call_function_with_cached_bytecode(
                "::bundle_scope/handler",
                &[],
                cached,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            assert_eq!(result.unwrap_ok().unwrap_or(&result), &Val::from(expected));
        }

        let directory = tempfile::tempdir().unwrap();
        let host = directory.path().join("host");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("scope.txt"), "host-only-secret").unwrap();
        let host_registry = Arc::new(resource::build_registry(&[host], false, &[]));
        let source = directory.path().join("src");
        let resources = directory.path().join("resources");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&resources).unwrap();
        std::fs::write(resources.join("scope.txt"), "bundle-only").unwrap();
        std::fs::write(
            source.join("scope.hot"),
            r#"::bundle_scope ns
initialized ::hot::resource/load-str("scope.txt") |> if-err("missing")
handler fn () { initialized }
"#,
        )
        .unwrap();

        for include_resources in [true, false] {
            let resource_roots = if include_resources {
                vec![resources.clone()]
            } else {
                Vec::new()
            };
            let bundle = hot::bundle::create_bundle(
                "scope-project",
                &[source.to_string_lossy().into_owned()],
                &[],
                &resource_roots,
                false,
                &[],
            )
            .unwrap();
            let zip = hot::bundle::write_bundle_zip(&bundle, directory.path()).unwrap();
            let extract_dir = directory.path().join(format!("build-{include_resources}"));
            let prepared = {
                let _host = ThreadRegistryGuard::install(host_registry.clone());
                extract_and_precompile_event_bundle(
                    std::fs::read(zip).unwrap(),
                    extract_dir.clone(),
                    Uuid::now_v7(),
                    "scope-project".into(),
                    true,
                )
                .unwrap()
            };
            let manifest = prepared.manifest.unwrap();
            let expected = if include_resources {
                "bundle-only"
            } else {
                "missing"
            };
            invoke_initializer(&extract_dir, &manifest, host_registry.clone(), expected);

            // Older bundles can have no resources manifest. Recompilation and
            // warmup must preserve an explicit empty scope for those too.
            if !include_resources {
                std::fs::remove_file(extract_dir.join("manifest.hot")).unwrap();
            }
            {
                let _host = ThreadRegistryGuard::install(host_registry.clone());
                assert!(recompile_bundle_cache(&extract_dir, &manifest));
            }
            invoke_initializer(&extract_dir, &manifest, host_registry.clone(), expected);
            compile_bundle_cache(extract_dir.clone(), manifest.clone())
                .await
                .unwrap();
            invoke_initializer(&extract_dir, &manifest, host_registry.clone(), expected);
        }
    }

    #[test]
    fn local_dev_shutdown_still_gets_a_drain_window() {
        assert_eq!(
            worker_shutdown_drain_timeout(true),
            tokio::time::Duration::from_secs(LOCAL_DEV_WORKER_SHUTDOWN_DRAIN_SECONDS)
        );
        assert!(worker_shutdown_drain_timeout(true) > tokio::time::Duration::ZERO);
        assert_eq!(
            worker_shutdown_drain_timeout(false),
            tokio::time::Duration::from_secs(WORKER_SHUTDOWN_DRAIN_SECONDS)
        );
    }

    #[test]
    fn worker_semantics_config_accepts_current_serial_contract() {
        let conf = val!({
            "worker": {
                "event-ordering": "current",
                "handler-concurrency": "serial",
            },
        });

        assert!(validate_worker_semantics_conf(&conf).is_ok());
    }

    #[test]
    fn worker_semantics_config_rejects_unimplemented_modes() {
        let ordering_conf = val!({
            "worker": {
                "event-ordering": "strict",
                "handler-concurrency": "serial",
            },
        });
        let ordering_err = validate_worker_semantics_conf(&ordering_conf)
            .unwrap_err()
            .to_string();
        assert!(ordering_err.contains("Unsupported worker.event-ordering"));

        let concurrency_conf = val!({
            "worker": {
                "event-ordering": "current",
                "handler-concurrency": "parallel",
            },
        });
        let concurrency_err = validate_worker_semantics_conf(&concurrency_conf)
            .unwrap_err()
            .to_string();
        assert!(concurrency_err.contains("Unsupported worker.handler-concurrency"));
    }

    #[tokio::test]
    async fn thin_event_message_hydrates_event_data_from_db_before_routing() {
        let (db, db_path) = migrated_sqlite_file_db().await;
        let test_data = hot::db::insert_test_data(&db)
            .await
            .expect("test data should insert");
        let event_id = Uuid::now_v7();
        let stream_id = Uuid::now_v7();
        let target_fn = "::demo::run-all/run-all-demos";
        let event_time = chrono::Utc::now();
        let db_event_data = serde_json::json!({
            "fn": target_fn,
            "args": [],
        });

        hot::db::event::Event::insert_event(
            &db,
            &event_id,
            &test_data.env_id,
            &stream_id,
            "hot:call",
            &db_event_data,
            event_time,
            &test_data.user_id,
            None,
        )
        .await
        .expect("event should insert");

        let thin_message = EventMessage {
            id: event_id,
            head: AHashMap::new(),
            body: hot::lang::event::queue::EventMessageBody {
                event: hot::lang::event::Event {
                    event_id,
                    env_id: test_data.env_id,
                    stream_id,
                    event_type: "hot:call".to_string(),
                    event_data: val!({
                        "event_id": event_id.to_string(),
                    }),
                    event_time,
                    target_project_id: None,
                    target_project_name: None,
                },
                execution_context: ExecutionContext::new(
                    Uuid::now_v7(),
                    stream_id,
                    hot::db::run::RunType::Call.as_id(),
                    Some(test_data.env_id),
                    Some(Uuid::now_v7()),
                    Some(test_data.org_id),
                    None,
                ),
            },
        };

        let mut wrong_org = thin_message.clone();
        wrong_org.body.execution_context.org_id = Some(Uuid::now_v7());
        assert!(
            hydrate_event_message_from_db(0, &db, None, wrong_org, 0)
                .await
                .is_err()
        );
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE org SET lifecycle_state = 'suspended' WHERE org_id = ?")
            .bind(test_data.org_id)
            .execute(pool)
            .await
            .unwrap();
        let held = hydrate_event_message_from_db(0, &db, None, thin_message.clone(), 0)
            .await
            .unwrap_err();
        assert!(
            held.downcast_ref::<ParkedEvent>().is_some(),
            "Suspension must park work without consuming the queue retry budget"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM parked_event WHERE message_id=?")
                .bind(thin_message.id)
                .fetch_one(pool)
                .await
                .unwrap(),
            1
        );
        let replay_queue = ProcessingQueue::<Message>::new(
            QueueType::Memory,
            "hot:event-parked-test".to_string(),
            None,
            Serialization::Json,
        )
        .expect("memory queue should build");
        // While the account is suspended, replay leaves its events parked.
        replay_parked_events(&db, &replay_queue)
            .await
            .expect("parked events should replay");
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM parked_event WHERE message_id=?")
                .bind(thin_message.id)
                .fetch_one(pool)
                .await
                .unwrap(),
            1
        );
        sqlx::query("UPDATE org SET lifecycle_state = 'active' WHERE org_id = ?")
            .bind(test_data.org_id)
            .execute(pool)
            .await
            .unwrap();
        // Reactivation republishes the parked event and releases its row.
        replay_parked_events(&db, &replay_queue)
            .await
            .expect("parked events should replay");
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM parked_event WHERE message_id=?")
                .bind(thin_message.id)
                .fetch_one(pool)
                .await
                .unwrap(),
            0
        );

        // What the API handler hashed must reach the run the worker starts.
        let mut thin_message = thin_message;
        thin_message
            .body
            .execution_context
            .secret_value_hashes
            .insert(42);
        let hydrated = hydrate_event_message_from_db(0, &db, None, thin_message, 0)
            .await
            .expect("thin event should hydrate");

        assert_eq!(hydrated.body.event.event_data.get_str("fn"), target_fn);
        assert_eq!(
            extract_target_function_from_event(&hydrated.body.event.event_data).as_deref(),
            Some(target_fn)
        );
        assert!(
            hydrated
                .body
                .execution_context
                .secret_value_hashes
                .contains(&42)
        );
        assert_eq!(
            hydrated.body.execution_context.user_id,
            Some(test_data.user_id)
        );
        assert_eq!(
            hydrated.body.execution_context.org_id,
            Some(test_data.org_id)
        );
        assert_eq!(hydrated.body.execution_context.build_id, None);

        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
    }

    /// An event that names an inactive project waits for it instead of
    /// failing as if the project were missing, and waits out the project
    /// back-off: replay cannot tell its project is inactive without a build.
    #[tokio::test]
    async fn event_for_an_inactive_target_project_is_parked_with_a_backoff() {
        let (db, db_path) = migrated_sqlite_file_db().await;
        let test_data = hot::db::insert_test_data(&db)
            .await
            .expect("test data should insert");
        let event_id = Uuid::now_v7();
        let stream_id = Uuid::now_v7();
        let event_time = chrono::Utc::now();
        hot::db::event::Event::insert_event(
            &db,
            &event_id,
            &test_data.env_id,
            &stream_id,
            "order:created",
            &serde_json::json!({"order": 1}),
            event_time,
            &test_data.user_id,
            None,
        )
        .await
        .expect("event should insert");
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE project SET active = 0 WHERE project_id = ?")
            .bind(test_data.project_id)
            .execute(pool)
            .await
            .unwrap();

        let message = EventMessage {
            id: event_id,
            head: AHashMap::new(),
            body: hot::lang::event::queue::EventMessageBody {
                event: hot::lang::event::Event {
                    event_id,
                    env_id: test_data.env_id,
                    stream_id,
                    event_type: "order:created".to_string(),
                    event_data: val!({"event_id": event_id.to_string()}),
                    event_time,
                    target_project_id: Some(test_data.project_id),
                    target_project_name: None,
                },
                execution_context: ExecutionContext::new(
                    Uuid::now_v7(),
                    stream_id,
                    hot::db::run::RunType::Event.as_id(),
                    Some(test_data.env_id),
                    Some(Uuid::now_v7()),
                    Some(test_data.org_id),
                    None,
                ),
            },
        };
        let before = chrono::Utc::now();
        let held = hydrate_event_message_from_db(0, &db, None, message.clone(), 0)
            .await
            .unwrap_err();
        assert!(
            held.downcast_ref::<ParkedEvent>().is_some(),
            "an inactive project parks its events: {held}"
        );
        let leased_until: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT leased_until FROM parked_event WHERE message_id = ?")
                .bind(message.id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert!(
            leased_until >= before + chrono::Duration::seconds(PARKED_PROJECT_BACKOFF_SECS),
            "{leased_until}"
        );

        pool.close().await;
        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn webhook_url_hints_restore_after_real_queue_roundtrip_and_db_hydration() {
        let (db, db_path) = migrated_sqlite_file_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let event_id = Uuid::now_v7();
        let stream_id = Uuid::now_v7();
        let raw_url = "https://hooks.example.test/webhook/svc/path/abcdef123456?x=1";
        let request = val!({"original-url":raw_url,"body":"authoritative body"});
        let original = val!({
            "fn":"::durable/handler",
            "args": Val::vec(vec![request.clone()]),
            "caller":request
        });
        let stored = hot::webhook_url::redact_event_data_original_urls(&original);
        let stored_json = serde_json::to_value(stored.to_hot_data_repr()).unwrap();
        assert!(!stored_json.to_string().contains("abcdef123456"));
        hot::db::Event::insert_event(
            &db,
            &event_id,
            &data.env_id,
            &stream_id,
            "hot:call",
            &stored_json,
            chrono::Utc::now(),
            &data.user_id,
            None,
        )
        .await
        .unwrap();

        for (hint_url, accepted) in [
            (raw_url, true),
            (
                "https://sibling.example.test/webhook/svc/path/abcdef123456?x=1",
                false,
            ),
        ] {
            let hint_request = val!({"original-url":hint_url,"body":"untrusted body"});
            let envelope = EventMessage {
                id: event_id,
                head: AHashMap::new(),
                body: hot::lang::event::EventMessageBody {
                    event: hot::lang::event::Event {
                        event_id,
                        env_id: data.env_id,
                        stream_id,
                        event_type: "hot:call".into(),
                        event_data: val!({
                            "fn":"::untrusted/handler",
                            "args":Val::vec(vec![hint_request.clone()]),
                            "caller":hint_request
                        }),
                        event_time: chrono::Utc::now(),
                        target_project_id: None,
                        target_project_name: None,
                    },
                    execution_context: ExecutionContext::new(
                        Uuid::now_v7(),
                        stream_id,
                        hot::db::run::RunType::Call.as_id(),
                        Some(data.env_id),
                        Some(data.user_id),
                        Some(data.org_id),
                        None,
                    ),
                },
            };
            let serialized: hot::data::msg::Message = envelope.into();
            let parsed = EventMessage::try_from(serialized).unwrap();
            let hydrated = hydrate_event_message_from_db(0, &db, None, parsed, 0)
                .await
                .unwrap();
            assert_eq!(
                hydrated.body.event.event_data.get_str("fn"),
                "::durable/handler"
            );
            let caller = hydrated.body.event.event_data.get("caller").unwrap();
            assert_eq!(caller.get_str("body"), "authoritative body");
            if accepted {
                assert_eq!(hydrated.body.event.event_data, original);
            } else {
                assert!(caller.get("original-url").is_none());
                let Val::Vec(args) = hydrated.body.event.event_data.get("args").unwrap() else {
                    panic!("hydrated arguments must remain intact");
                };
                assert!(args[0].get("original-url").is_none());
            }
            assert_eq!(
                hot::db::Event::get_event(&db, &event_id)
                    .await
                    .unwrap()
                    .event_data,
                stored_json
            );
        }
        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn hydrate_rehydrates_spilled_event_data_blob_refs() {
        hydrates_spilled_event_data(false).await;
    }

    #[tokio::test]
    async fn hydrate_rehydrates_event_data_stored_whole() {
        hydrates_spilled_event_data(true).await;
    }

    async fn hydrates_spilled_event_data(whole: bool) {
        use hot::blob::{BlobConfig, BlobScope, BlobStore, SpillSource};

        let (db, db_path) = migrated_sqlite_file_db().await;
        let test_data = hot::db::insert_test_data(&db)
            .await
            .expect("test data should insert");
        let temp_dir = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(hot::file_storage::LocalFileStorage::new(
            temp_dir.path().to_path_buf(),
        ));
        let blob_store = Arc::new(BlobStore::new(
            Arc::new(db.clone()),
            storage,
            BlobConfig {
                mode: hot::blob::BlobMode::Service,
                spill_threshold_bytes: 1024,
                ..BlobConfig::default()
            },
        ));

        let event_id = Uuid::now_v7();
        let stream_id = Uuid::now_v7();
        let event_time = chrono::Utc::now();
        let large_payload: String = "x".repeat(8192);
        let original_event_data = val!({
            "fn": "::demo/big",
            "payload": large_payload.clone(),
        });

        let scope = BlobScope {
            org_id: test_data.org_id,
            env_id: Some(test_data.env_id),
            run_id: None,
        };
        let spilled = if whole {
            blob_store
                .spill_readable_json(
                    &serde_json::to_string(&original_event_data).unwrap(),
                    scope,
                    SpillSource::EventData,
                    Some(&event_id.to_string()),
                )
                .await
        } else {
            blob_store
                .spill_large_val(
                    original_event_data.clone(),
                    scope,
                    SpillSource::EventData,
                    Some(&event_id.to_string()),
                )
                .await
        }
        .expect("spill should succeed");
        assert!(hot::blob::contains_blob_ref(&spilled));
        assert_eq!(hot::blob::is_blob_ref_val(&spilled), whole);

        hot::db::event::Event::insert_event(
            &db,
            &event_id,
            &test_data.env_id,
            &stream_id,
            "hot:call",
            &serde_json::to_value(&spilled).unwrap(),
            event_time,
            &test_data.user_id,
            None,
        )
        .await
        .expect("event should insert");

        let thin_message = EventMessage {
            id: event_id,
            head: AHashMap::new(),
            body: hot::lang::event::queue::EventMessageBody {
                event: hot::lang::event::Event {
                    event_id,
                    env_id: test_data.env_id,
                    stream_id,
                    event_type: "hot:call".to_string(),
                    event_data: val!({
                        "event_id": event_id.to_string(),
                    }),
                    event_time,
                    target_project_id: None,
                    target_project_name: None,
                },
                execution_context: ExecutionContext::new(
                    Uuid::now_v7(),
                    stream_id,
                    hot::db::run::RunType::Call.as_id(),
                    Some(test_data.env_id),
                    Some(test_data.user_id),
                    Some(test_data.org_id),
                    None,
                ),
            },
        };

        // Without a blob store, executable payloads with BlobRefs fail closed.
        let no_store = hydrate_event_message_from_db(0, &db, None, thin_message.clone(), 0).await;
        assert!(no_store.is_err());

        let hydrated = hydrate_event_message_from_db(0, &db, Some(&blob_store), thin_message, 0)
            .await
            .expect("spilled event should rehydrate");

        assert_eq!(hydrated.body.event.event_data, original_event_data);
        assert_eq!(
            hydrated.body.event.event_data.get_str("payload"),
            large_payload
        );

        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn missing_event_handlers_acknowledge_unhandled_event_when_stable() {
        let (db, db_path) = migrated_sqlite_file_db().await;
        let test_data = hot::db::insert_test_data(&db)
            .await
            .expect("test data should insert");
        let event_id = Uuid::now_v7();
        let stream_id = Uuid::now_v7();
        let event_time = chrono::Utc::now();

        hot::db::event::Event::insert_event(
            &db,
            &event_id,
            &test_data.env_id,
            &stream_id,
            "slack:post",
            &serde_json::json!({
                "channel": "#sales",
                "text": "hello",
            }),
            event_time,
            &test_data.user_id,
            None,
        )
        .await
        .expect("event should insert");

        let result = acknowledge_unhandled_event_if_stable(
            0,
            &db,
            &test_data.env_id,
            "slack:post",
            &[],
            "No event handlers found for event type 'slack:post'".to_string(),
            0,
        )
        .await;

        assert!(result.is_ok());
        let event = hot::db::event::Event::get_event(&db, &event_id)
            .await
            .expect("event should still exist");
        assert!(!event.handled);

        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn missing_event_handlers_still_defer_during_bundle_deployment() {
        let (db, db_path) = migrated_sqlite_file_db().await;
        let test_data = hot::db::insert_test_data(&db)
            .await
            .expect("test data should insert");
        let bundle_build_id = Uuid::now_v7();

        Build::insert_build(
            &db,
            &bundle_build_id,
            &test_data.project_id,
            "pending-bundle-hash",
            0,
            Build::BUILD_TYPE_BUNDLE,
            &test_data.user_id,
        )
        .await
        .expect("bundle build should insert");
        Build::request_bundle_deployment(&db, &bundle_build_id, &test_data.user_id)
            .await
            .expect("bundle deployment should be requested");

        let err = acknowledge_unhandled_event_if_stable(
            0,
            &db,
            &test_data.env_id,
            "slack:post",
            &[],
            "No event handlers found for event type 'slack:post'".to_string(),
            250,
        )
        .await
        .expect_err("deployment in progress should defer missing handlers");

        assert!(err.downcast_ref::<QueueInfrastructureError>().is_some());

        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
    }

    /// A real build of the project `demo`, with a handler and a metadata
    /// schedule, requested for deployment, and its stored bundle.
    async fn requested_bundle(
        db: &DatabasePool,
        data: &hot::db::TestData,
        work: &std::path::Path,
        name: &str,
    ) -> (Uuid, Vec<u8>) {
        let src = work.join(name).join("hot/src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("main.hot"),
            format!(
                r#"::app ns

on-ping meta {{on-event: "ping"}}
fn (event) {{ "{name}" }}

nightly meta {{schedule: "0 2 * * *"}}
fn (event) {{ "{name}" }}
"#
            ),
        )
        .unwrap();
        let context = hot::build::BuildContext::new(
            Some(data.user_id),
            Some(data.env_id),
            Some(data.org_id),
            None,
            "demo".to_string(),
            vec![src.to_string_lossy().into_owned()],
            Vec::new(),
        );
        let build_dir = work.join(name).join("build");
        let result =
            hot::build::build_create(db, Some(&build_dir.to_string_lossy()), context, None)
                .await
                .unwrap();
        let build_id = result.build.build_id;
        Build::request_bundle_deployment(db, &build_id, &data.user_id)
            .await
            .unwrap();
        (build_id, std::fs::read(&result.zip_path).unwrap())
    }

    /// Startup recovery activates a build, a run arms a one-time schedule, and
    /// then the deployment's message, late behind a backlog, gets there too.
    #[tokio::test]
    async fn a_second_activation_leaves_the_live_build_alone() {
        let workspace = tempfile::tempdir().unwrap();
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let (build_id, bundle) = requested_bundle(&db, &data, workspace.path(), "demo").await;
        let handlers = async || {
            EventHandler::get_event_handlers_by_env_and_event_type(&db, &data.env_id, "ping")
                .await
                .unwrap()
                .iter()
                .map(|handler| handler.event_handler_id)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            activate_prepared_bundle(&db, &build_id, &data.env_id, &bundle)
                .await
                .unwrap(),
            BundleActivation::Activated
        );
        let live_handlers = handlers().await;
        assert_eq!(live_handlers.len(), 1);
        let armed = Uuid::now_v7();
        Schedule::insert_dynamic_schedule(
            &db,
            &armed,
            &build_id,
            &hot::db::ScheduleType::At(chrono::Utc::now() + chrono::Duration::hours(1)),
            hot::db::SchedulePolicy::self_hosted_default(),
            "::app",
            "nightly",
            None,
            Some(&serde_json::json!(["step-1"])),
        )
        .await
        .unwrap();

        assert_eq!(
            activate_prepared_bundle(&db, &build_id, &data.env_id, &bundle)
                .await
                .unwrap(),
            BundleActivation::AlreadyLive
        );

        assert_eq!(
            handlers().await,
            live_handlers,
            "the handlers were never deleted and inserted again"
        );
        assert!(
            Schedule::get_schedule(&db, &armed).await.unwrap().active,
            "the schedule armed since activation is still armed"
        );
        let build = Build::get_build(&db, &build_id).await.unwrap();
        assert!(build.deployed);
        assert_eq!(build.runtime_status, Build::RUNTIME_STATUS_READY);
    }

    #[tokio::test]
    async fn a_replaced_deployment_stays_out() {
        let workspace = tempfile::tempdir().unwrap();
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let (replaced, bundle) = requested_bundle(&db, &data, workspace.path(), "first").await;
        let (latest, _) = requested_bundle(&db, &data, workspace.path(), "second").await;

        assert_eq!(
            activate_prepared_bundle(&db, &replaced, &data.env_id, &bundle)
                .await
                .unwrap(),
            BundleActivation::Stale
        );
        assert!(!Build::get_build(&db, &replaced).await.unwrap().deployed);
        assert_eq!(
            Build::get_build(&db, &latest).await.unwrap().runtime_status,
            Build::RUNTIME_STATUS_PENDING
        );
    }

    #[tokio::test]
    async fn postgres_a_build_activating_elsewhere_is_busy() {
        let Ok(uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
            eprintln!("skipping: HOT_TEST_POSTGRES_URI not set");
            return;
        };
        let conf = val!({"uri": uri, "schema": "hot", "rls": {"enforce": false}});
        hot::db::run_migrations(&conf).await.unwrap();
        let db = hot::db::create_db_pool(&conf).await.unwrap();
        let build_id = Uuid::now_v7();
        let held = hot::db::try_acquire_advisory_lock(&db, bundle_activation_lock_id(&build_id))
            .await
            .unwrap()
            .expect("no one else holds this build's lock");

        assert_eq!(
            activate_prepared_bundle(&db, &build_id, &Uuid::now_v7(), &[])
                .await
                .unwrap(),
            BundleActivation::Busy
        );
        held.release().await;
    }

    /// A build that goes live after the lookup, and before the check for a
    /// deployment, leaves neither: the event has to be looked up again.
    #[tokio::test]
    async fn missing_event_handlers_defer_when_a_build_just_went_live() {
        let (db, db_path) = migrated_sqlite_file_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let look = || {
            EventHandler::get_event_handlers_by_env_and_event_type(&db, &data.env_id, "slack:post")
        };
        let missing = async |found: &[Uuid]| {
            acknowledge_unhandled_event_if_stable(
                0,
                &db,
                &data.env_id,
                "slack:post",
                found,
                "No event handlers found for event type 'slack:post'".to_string(),
                250,
            )
            .await
        };
        let go_live = async |hash: &str| {
            let build = Uuid::now_v7();
            Build::insert_build(
                &db,
                &build,
                &data.project_id,
                hash,
                0,
                Build::BUILD_TYPE_BUNDLE,
                &data.user_id,
            )
            .await
            .unwrap();
            let handler = Uuid::now_v7();
            EventHandler::insert_event_handler(
                &db,
                &handler,
                &build,
                "slack:post",
                "::app::slack",
                "posted",
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            Build::activate_build_directly(&db, &build, &data.user_id)
                .await
                .unwrap();
            handler
        };
        let is_deferred = |result: Result<(), WorkerError>| {
            result.is_err_and(|e| e.downcast_ref::<QueueInfrastructureError>().is_some())
        };

        assert!(look().await.unwrap().is_empty());
        let first = go_live("first").await;
        assert!(is_deferred(missing(&[]).await));

        // An event whose own handler is gone, such as a retry's, isn't held up
        // by the handlers it saw, only by ones that came since.
        assert!(missing(&[first]).await.is_ok());
        let second = go_live("second").await;
        assert!(is_deferred(missing(&[first]).await));
        assert!(missing(&[second]).await.is_ok());

        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
    }

    /// Deployed builds sort first in the environment's build list, so one
    /// pending behind them must still count, however many there are.
    #[tokio::test]
    async fn missing_event_handlers_defer_behind_many_deployed_builds() {
        let (db, db_path) = migrated_sqlite_file_db().await;
        let test_data = hot::db::insert_test_data(&db)
            .await
            .expect("test data should insert");
        for index in 0..9 {
            let project_id = Uuid::now_v7();
            let build_id = Uuid::now_v7();
            Project::insert_project(
                &db,
                &project_id,
                &test_data.env_id,
                &format!("deployed-{index}"),
                &test_data.user_id,
            )
            .await
            .unwrap();
            Build::insert_build(
                &db,
                &build_id,
                &project_id,
                "deployed-hash",
                0,
                Build::BUILD_TYPE_BUNDLE,
                &test_data.user_id,
            )
            .await
            .unwrap();
            Build::activate_build_directly(&db, &build_id, &test_data.user_id)
                .await
                .unwrap();
        }
        let pending_build_id = Uuid::now_v7();
        Build::insert_build(
            &db,
            &pending_build_id,
            &test_data.project_id,
            "pending-bundle-hash",
            0,
            Build::BUILD_TYPE_BUNDLE,
            &test_data.user_id,
        )
        .await
        .unwrap();
        Build::request_bundle_deployment(&db, &pending_build_id, &test_data.user_id)
            .await
            .unwrap();

        let err = acknowledge_unhandled_event_if_stable(
            0,
            &db,
            &test_data.env_id,
            "slack:post",
            &[],
            "No event handlers found for event type 'slack:post'".to_string(),
            250,
        )
        .await
        .expect_err("a deployment in progress should defer missing handlers");
        assert!(err.downcast_ref::<QueueInfrastructureError>().is_some());

        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn memory_claimer_hands_off_one_lease_and_stops_on_shutdown() {
        let queue_name = format!("worker-claimer-test-{}", Uuid::new_v4());
        let queue = ProcessingQueue::<Message>::new(
            QueueType::Memory,
            queue_name,
            None,
            Serialization::Json,
        )
        .unwrap();
        queue.enqueue(test_message()).await.unwrap();

        let (claimed_tx, mut claimed_rx) = mpsc::channel::<ClaimedWorkerQueue>(1);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = spawn_worker_queue_claimer(
            "test:request",
            queue,
            claimed_tx,
            shutdown_rx,
            ClaimedWorkerQueue::Request,
            false,
            None,
        );

        let claimed = tokio::time::timeout(tokio::time::Duration::from_secs(1), claimed_rx.recv())
            .await
            .expect("claimer should hand off promptly")
            .expect("claimer should send a lease");
        let ClaimedWorkerQueue::Request(lease) = claimed else {
            panic!("expected request lease");
        };
        let processed = lease
            .process(|message| async move {
                Ok::<Uuid, Box<dyn std::error::Error + Send + Sync>>(message.id)
            })
            .await
            .unwrap();
        assert!(processed.is_some());

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(tokio::time::Duration::from_secs(1), handle)
            .await
            .expect("claimer should stop on shutdown")
            .unwrap()
            .unwrap();
    }

    /// With every slot executing, an event stays in the queue for a sibling,
    /// however many executors are free.
    #[tokio::test]
    async fn claimer_waits_for_an_execution_slot() {
        let queue = ProcessingQueue::<Message>::new(
            QueueType::Memory,
            format!("worker-claimer-slot-test-{}", Uuid::new_v4()),
            None,
            Serialization::Json,
        )
        .unwrap();
        queue.enqueue(test_message()).await.unwrap();
        let run_slots = hot::run_slots::RunSlots::new(1);
        let executing = run_slots.acquire().await;

        let (claimed_tx, mut claimed_rx) = mpsc::channel::<ClaimedWorkerQueue>(4);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = spawn_worker_queue_claimer_with_slots(
            "test:event",
            Arc::new(queue),
            claimed_tx,
            shutdown_rx,
            ClaimedWorkerQueue::Event,
            false,
            None,
            Some(Arc::new(Semaphore::new(4))),
            Some(run_slots.clone()),
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), claimed_rx.recv())
                .await
                .is_err(),
            "nothing is claimed while the only slot executes"
        );

        // The run waits: its slot is free, and so is the claimer.
        let parked = executing.handle().park(None);
        let claimed = tokio::time::timeout(std::time::Duration::from_secs(5), claimed_rx.recv())
            .await
            .expect("a free slot lets the claimer claim")
            .expect("the claimer hands the event off");
        assert!(matches!(claimed, ClaimedWorkerQueue::Event(_)));
        assert_eq!(run_slots.available(), 1, "the claimer takes no slot");
        drop(executing);
        drop(parked);

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("claimer should stop on shutdown")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn memory_claimer_backpressure_leaves_backlog_visible() {
        let queue_name = format!("worker-claimer-backpressure-test-{}", Uuid::new_v4());
        let queue = ProcessingQueue::<Message>::new(
            QueueType::Memory,
            queue_name,
            None,
            Serialization::Json,
        )
        .unwrap();
        for _ in 0..3 {
            queue.enqueue(test_message()).await.unwrap();
        }

        let (claimed_tx, mut claimed_rx) = mpsc::channel::<ClaimedWorkerQueue>(1);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = spawn_worker_queue_claimer(
            "test:request",
            queue.clone(),
            claimed_tx,
            shutdown_rx,
            ClaimedWorkerQueue::Request,
            false,
            None,
        );

        // With a channel capacity of 1 and no executor draining, the claimer
        // may hold one extra lease while blocked on send, but it must not drain
        // the entire queue into local memory.
        tokio::time::timeout(tokio::time::Duration::from_secs(1), async {
            loop {
                if queue.len().await.unwrap() == 1 {
                    break;
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("backpressure should leave one queued item visible");

        let first = claimed_rx
            .recv()
            .await
            .expect("first lease should be buffered");
        drop(first);
        let second = claimed_rx
            .recv()
            .await
            .expect("second lease should send after space opens");
        drop(second);

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(tokio::time::Duration::from_secs(1), handle)
            .await
            .expect("claimer should stop on shutdown")
            .unwrap()
            .unwrap();
    }

    fn test_handler(ns: &str, var: &str) -> EventHandler {
        EventHandler {
            event_handler_id: Uuid::now_v7(),
            build_id: Uuid::now_v7(),
            event_type: "demo:event".to_string(),
            ns: ns.to_string(),
            var: var.to_string(),
            meta: None,
            value: None,
            file: None,
            line: None,
            column: None,
            position: None,
        }
    }

    #[test]
    fn handler_run_ids_survive_redeploys() {
        let event_id = Uuid::now_v7();
        let project_id = Uuid::now_v7();
        let run_id = |handler: &EventHandler, project_id: Uuid, retry: i16| {
            hot::db::run::event_handler_run_id(
                event_id,
                project_id,
                "demo:event",
                &handler.function_name(),
                retry,
            )
        };
        let deployed = test_handler("demo", "on-event");
        // A redeploy gives the handler a new id in a new build.
        let redeployed = test_handler("demo", "on-event");
        assert_eq!(
            run_id(&deployed, project_id, 0),
            run_id(&redeployed, project_id, 0)
        );
        assert_ne!(
            run_id(&deployed, project_id, 0),
            run_id(&deployed, project_id, 1)
        );
        assert_ne!(
            run_id(&deployed, project_id, 0),
            run_id(&deployed, Uuid::now_v7(), 0)
        );
        assert_ne!(
            run_id(&deployed, project_id, 0),
            run_id(&test_handler("demo", "other"), project_id, 0)
        );
    }

    #[test]
    fn errors_from_before_the_run_started_are_recognized() {
        assert_eq!(
            run_never_started(&format!("Parse errors {RUN_NOT_STARTED_TOKEN}")),
            Some("Parse errors")
        );
        assert_eq!(run_never_started("Parse errors"), None);
        let deferred = format!(
            "{} account suspended {RUN_NOT_STARTED_TOKEN}",
            hot::lang::runtime::vm::RUN_ADMISSION_DEFERRED
        );
        assert!(should_defer_run_admission(&deferred, false));
        let stopping = format!("{WORKER_STOPPING_ERROR} {RUN_NOT_STARTED_TOKEN}");
        assert_eq!(run_never_started(&stopping), Some(WORKER_STOPPING_ERROR));
    }

    /// An event of `data`'s environment with one handler run of `build`.
    async fn event_with_run(
        db: &DatabasePool,
        data: &hot::db::TestData,
    ) -> (EventMessage, Build, Uuid) {
        let event_id = Uuid::now_v7();
        hot::db::Event::insert_event(
            db,
            &event_id,
            &data.env_id,
            &data.stream_id,
            "demo:event",
            &serde_json::json!({}),
            chrono::Utc::now(),
            &data.user_id,
            None,
        )
        .await
        .unwrap();
        let event_message = EventMessage {
            id: event_id,
            head: AHashMap::new(),
            body: hot::lang::event::queue::EventMessageBody {
                event: hot::lang::event::Event {
                    event_id,
                    env_id: data.env_id,
                    stream_id: data.stream_id,
                    event_type: "demo:event".to_string(),
                    event_data: val!({}),
                    event_time: chrono::Utc::now(),
                    target_project_id: None,
                    target_project_name: None,
                },
                execution_context: ExecutionContext::new(
                    Uuid::now_v7(),
                    data.stream_id,
                    hot::db::run::RunType::Event.as_id(),
                    Some(data.env_id),
                    Some(data.user_id),
                    Some(data.org_id),
                    None,
                ),
            },
        };
        let build = Build::get_build(db, &data.build_id).await.unwrap();
        let handler = test_handler("demo", "on-event");
        let run_id = hot::db::run::event_handler_run_id(
            event_id,
            build.project_id,
            "demo:event",
            &handler.function_name(),
            0,
        );
        (event_message, build, run_id)
    }

    #[tokio::test]
    async fn setup_failures_hold_their_run_for_the_redelivery_then_fail_it() {
        use hot::db::run::{EarlierDelivery, Run, RunStatus};

        let (db, db_path) = migrated_sqlite_file_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let (event_message, build, run_id) = event_with_run(&db, &data).await;
        let event_id = event_message.body.event.event_id;

        let handler = test_handler("demo", "on-event");
        record_unstarted_run(
            &db,
            &event_message,
            &build,
            &handler,
            run_id,
            "Parse errors",
            true,
        )
        .await;
        let run = Run::get_run(&db, &run_id).await.unwrap();
        assert_eq!(run.status_id, RunStatus::PendingRetry.as_id());
        assert_eq!(run.event_id, Some(event_id));
        assert!(run.result.unwrap().to_string().contains("Parse errors"));
        let earlier = Run::earlier_deliveries(&db, &event_id).await.unwrap();
        assert_eq!(earlier.get(&run_id), Some(&EarlierDelivery::Held));

        // The redelivery reopens it; when its setup fails for good, so does the run.
        Run::reopen_held_runs(&db, &[run_id]).await.unwrap();
        assert_eq!(
            Run::get_run(&db, &run_id).await.unwrap().status_id,
            RunStatus::Running.as_id()
        );
        record_unstarted_run(
            &db,
            &event_message,
            &build,
            &handler,
            run_id,
            "Still broken",
            false,
        )
        .await;
        let run = Run::get_run(&db, &run_id).await.unwrap();
        assert_eq!(run.status_id, RunStatus::Failed.as_id());
        assert!(run.stop_time.is_some());

        // A finished run stays as it finished.
        record_unstarted_run(&db, &event_message, &build, &handler, run_id, "Late", true).await;
        let run = Run::get_run(&db, &run_id).await.unwrap();
        assert_eq!(run.status_id, RunStatus::Failed.as_id());
        assert!(run.result.unwrap().to_string().contains("Still broken"));

        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn redeliveries_settle_earlier_runs_they_no_longer_run() {
        use hot::db::run::{Run, RunStatus};

        let (db, db_path) = migrated_sqlite_file_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let (event_message, build, running) = event_with_run(&db, &data).await;
        let handler = test_handler("demo", "on-event");
        let row = |run_id| event_handler_run_row(&event_message, &build, &handler, run_id);
        let held = Uuid::now_v7();
        let finished = Uuid::now_v7();
        for run_id in [running, held, finished] {
            Run::open_event_run(&db, &row(run_id)).await.unwrap();
        }
        Run::hold_orphaned_runs_for_redelivery(&db, &event_message.body.event.event_id)
            .await
            .unwrap();
        Run::reopen_held_runs(&db, &[running]).await.unwrap();
        Run::update_stop_time_and_status(&db, &finished, None, &RunStatus::Succeeded)
            .await
            .unwrap();

        fail_unrun_earlier_deliveries(&db, &[running, held, finished]).await;
        let status = async |run_id| Run::get_run(&db, &run_id).await.unwrap().status_id;
        assert_eq!(status(running).await, RunStatus::Failed.as_id());
        assert_eq!(status(held).await, RunStatus::Failed.as_id());
        assert_eq!(status(finished).await, RunStatus::Succeeded.as_id());

        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn recovered_runs_written_first_fail_when_their_event_is_dead_lettered() {
        use hot::db::run::{Run, RunStatus};

        let (db, db_path) = migrated_sqlite_file_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let (event_message, build, run_id) = event_with_run(&db, &data).await;
        let event_id = event_message.body.event.event_id;

        Run::open_event_run(
            &db,
            &event_handler_run_row(
                &event_message,
                &build,
                &test_handler("demo", "on-event"),
                run_id,
            ),
        )
        .await
        .unwrap();
        settle_orphaned_event_runs(
            &db,
            [OrphanedMessageIds {
                event_id,
                stream_id: None,
            }],
            CRASHED_EVENT_DEAD_LETTERED,
            OrphanedEvents::DeadLettered,
        )
        .await;
        let run = Run::get_run(&db, &run_id).await.unwrap();
        assert_eq!(run.status_id, RunStatus::Failed.as_id());
        assert!(
            run.result
                .unwrap()
                .to_string()
                .contains("each time it ran alone")
        );

        if let DatabasePool::Sqlite(pool) = &db {
            pool.close().await;
        }
        let _ = std::fs::remove_file(db_path);
    }

    #[test]
    fn partial_bundle_extractions_are_cleared_only_by_the_lock_holder() {
        let temp = tempfile::tempdir().unwrap();
        let extract_dir = temp.path().join("build");
        assert!(clear_partial_bundle_extraction(&extract_dir, false).is_ok());

        std::fs::create_dir_all(extract_dir.join("hot/src")).unwrap();
        std::fs::write(extract_dir.join("manifest.hot"), "{}").unwrap();
        assert!(clear_partial_bundle_extraction(&extract_dir, false).is_err());
        assert!(extract_dir.exists());
        clear_partial_bundle_extraction(&extract_dir, true).unwrap();
        assert!(!extract_dir.exists());

        std::fs::create_dir_all(&extract_dir).unwrap();
        BuildPathCache::mark_extraction_complete(&extract_dir);
        clear_partial_bundle_extraction(&extract_dir, true).unwrap();
        assert!(BuildPathCache::is_extraction_complete(&extract_dir));
    }

    /// A relay that counts the connections it accepts and the messages it takes
    /// on them.
    async fn counting_smtp_relay() -> (
        u16,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let messages = Arc::new(AtomicUsize::new(0));
        let (accepted, taken) = (Arc::clone(&connections), Arc::clone(&messages));
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                accepted.fetch_add(1, Ordering::SeqCst);
                let taken = Arc::clone(&taken);
                tokio::spawn(async move {
                    let (read, mut write) = socket.into_split();
                    let mut lines = BufReader::new(read).lines();
                    let mut reply: &[u8] = b"220 test ESMTP\r\n";
                    while write.write_all(reply).await.is_ok() {
                        let Ok(Some(line)) = lines.next_line().await else {
                            break;
                        };
                        let command = line.to_ascii_uppercase();
                        reply = if command.starts_with("DATA") {
                            write.write_all(b"354 send it\r\n").await.unwrap();
                            while let Ok(Some(line)) = lines.next_line().await {
                                if line == "." {
                                    break;
                                }
                            }
                            taken.fetch_add(1, Ordering::SeqCst);
                            b"250 queued\r\n"
                        } else if command.starts_with("QUIT") {
                            let _ = write.write_all(b"221 bye\r\n").await;
                            break;
                        } else {
                            b"250 ok\r\n"
                        };
                    }
                });
            }
        });
        (port, connections, messages)
    }

    /// An app email on the `email_queue` table and a queue message for it.
    async fn queued_app_email(db: &DatabasePool, to_address: &str) -> (Uuid, Message) {
        let from_address = "Hot <hot@example.test>";
        let email_queue_id = hot::db::email_queue::EmailQueueEntry::enqueue(
            db,
            to_address,
            "Hello",
            None,
            Some("body"),
            from_address,
        )
        .await
        .unwrap();
        let message: Message = hot::lang::event::queue::EmailMessage {
            id: Uuid::now_v7(),
            head: ahash::AHashMap::new(),
            body: hot::lang::event::queue::EmailMessageBody {
                email_queue_id,
                to_address: to_address.to_string(),
                subject: "Hello".to_string(),
                html_body: None,
                text_body: Some("body".to_string()),
                from_address: from_address.to_string(),
            },
        }
        .into();
        (email_queue_id, message)
    }

    /// One delivery of an app email's message. Also says whether it ended
    /// still holding the email's send claim.
    async fn deliver_app_email(
        db: &Arc<DatabasePool>,
        senders: &Arc<NotificationSenders>,
        message: Message,
        attempt: EmailAttempt,
    ) -> (Result<(), WorkerError>, bool) {
        let holds_claim = std::sync::atomic::AtomicBool::new(false);
        let delivered = process_email_message(
            0,
            Arc::clone(db),
            Arc::clone(senders),
            message,
            attempt,
            &holds_claim,
        )
        .await;
        (delivered, holds_claim.into_inner())
    }

    fn smtp_senders(port: u16) -> Arc<NotificationSenders> {
        Arc::new(NotificationSenders::from_conf(&val!({
            "email": {
                "provider": "smtp",
                "from": "hot@example.test",
                "smtp": {"host": "127.0.0.1", "port": i64::from(port), "security": "none"}
            }
        })))
    }

    async fn email_status(db: &DatabasePool, email_queue_id: &Uuid) -> i16 {
        hot::db::email_queue::EmailQueueEntry::get_by_id(db, email_queue_id)
            .await
            .unwrap()
            .status_id
    }

    #[tokio::test]
    async fn app_emails_share_one_smtp_connection() {
        use hot::db::email_queue::EmailQueueStatus;
        use std::sync::atomic::Ordering;

        let (port, connections, messages) = counting_smtp_relay().await;
        let senders = smtp_senders(port);
        let db = Arc::new(hot::db::test_db().await);

        let mut last = None;
        for _ in 0..2 {
            // Only an email whose pending `email_queue` row the delivery
            // claims is sent.
            let (email_queue_id, message) = queued_app_email(&db, "ops@example.test").await;
            last = Some((email_queue_id, message.clone()));
            let (delivered, holds_claim) =
                deliver_app_email(&db, &senders, message, EmailAttempt::after(0, false)).await;
            delivered.unwrap();
            assert!(!holds_claim);
            assert_eq!(
                email_status(&db, &email_queue_id).await,
                EmailQueueStatus::Sent as i16
            );
            // lettre returns a connection to its pool from a spawned task, so
            // a send that starts first would open a second connection.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        assert_eq!(messages.load(Ordering::SeqCst), 2);
        assert_eq!(connections.load(Ordering::SeqCst), 1);

        // A second message for an email already sent, as the recovery sweep
        // can enqueue, is acknowledged without sending it again.
        let (email_queue_id, duplicate) = last.unwrap();
        let (delivered, holds_claim) =
            deliver_app_email(&db, &senders, duplicate, EmailAttempt::after(0, false)).await;
        delivered.unwrap();
        assert!(!holds_claim);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(messages.load(Ordering::SeqCst), 2);
        assert_eq!(
            email_status(&db, &email_queue_id).await,
            EmailQueueStatus::Sent as i16
        );
    }

    #[tokio::test]
    async fn deliveries_of_one_app_email_that_race_send_it_once() {
        use hot::db::email_queue::EmailQueueStatus;
        use std::sync::atomic::Ordering;

        let (port, _, messages) = counting_smtp_relay().await;
        let senders = smtp_senders(port);
        let db = Arc::new(hot::db::test_db().await);
        // Three messages for one email, as after a backlog the recovery
        // sweep enqueued it through, taken by three executors together.
        let (email_queue_id, message) = queued_app_email(&db, "ops@example.test").await;
        let attempt = EmailAttempt::after(0, false);

        let deliveries = tokio::join!(
            deliver_app_email(&db, &senders, message.clone(), attempt),
            deliver_app_email(&db, &senders, message.clone(), attempt),
            deliver_app_email(&db, &senders, message, attempt),
        );
        for (delivered, holds_claim) in [deliveries.0, deliveries.1, deliveries.2] {
            delivered.expect("the winner sent it, and the others are acknowledged");
            assert!(!holds_claim);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(messages.load(Ordering::SeqCst), 1);
        assert_eq!(
            email_status(&db, &email_queue_id).await,
            EmailQueueStatus::Sent as i16
        );
    }

    #[tokio::test]
    async fn a_delivery_sends_nothing_while_another_holds_the_send_claim() {
        use hot::db::email_queue::{EmailQueueEntry, EmailQueueStatus};
        use std::sync::atomic::Ordering;

        let (port, _, messages) = counting_smtp_relay().await;
        let senders = smtp_senders(port);
        let db = Arc::new(hot::db::test_db().await);
        let (email_queue_id, message) = queued_app_email(&db, "ops@example.test").await;
        // Another delivery is sending it, or died sending it.
        assert!(
            EmailQueueEntry::claim_send(&db, &email_queue_id)
                .await
                .unwrap()
        );

        let (delivered, holds_claim) =
            deliver_app_email(&db, &senders, message, EmailAttempt::after(0, false)).await;
        delivered.expect("the message is acknowledged");
        assert!(!holds_claim);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(messages.load(Ordering::SeqCst), 0);
        assert_eq!(
            email_status(&db, &email_queue_id).await,
            EmailQueueStatus::Sending as i16
        );
    }

    #[test]
    fn only_the_delivery_that_wins_the_send_claim_sends() {
        use hot::db::email_queue::{EmailQueueError, EmailQueueStatus};

        assert_eq!(email_delivery_for_claim(Ok(true)), EmailDelivery::Send);
        // Being sent, sent or failed already, or no row at all: acknowledged.
        assert_eq!(email_delivery_for_claim(Ok(false)), EmailDelivery::Skip);
        // A claim that could not be tried is neither: the message is
        // delivered again.
        assert!(matches!(
            email_delivery_for_claim(Err(EmailQueueError::Database(sqlx::Error::PoolTimedOut))),
            EmailDelivery::RetryClaim(_)
        ));

        let reasons = [
            Ok(EmailQueueStatus::Sending as i16),
            Ok(EmailQueueStatus::Sent as i16),
            Ok(EmailQueueStatus::Failed as i16),
            Err(EmailQueueError::NotFound),
            Ok(EmailQueueStatus::Pending as i16),
        ]
        .map(lost_email_claim_reason);
        assert!(reasons[0].contains("is sending it"));
        assert!(reasons[1].contains("already sent"));
        assert!(reasons[2].contains("failed"));
        assert!(reasons[3].contains("gone"));
        assert!(reasons[4].contains("claimed it"));
    }

    #[tokio::test]
    async fn recording_an_email_outcome_is_retried_a_bounded_number_of_times() {
        use hot::db::email_queue::EmailQueueError;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let refused = || EmailQueueError::Database(sqlx::Error::PoolTimedOut);
        let tries = AtomicUsize::new(0);
        // The database comes back on the third try.
        let written = settle_email_row(&[1, 1, 1], || async {
            if tries.fetch_add(1, Ordering::SeqCst) < 2 {
                Err(refused())
            } else {
                Ok("written")
            }
        })
        .await;
        assert_eq!(written.unwrap(), "written");
        assert_eq!(tries.load(Ordering::SeqCst), 3);

        // It stays down: one try, one more after each delay, then the error.
        tries.store(0, Ordering::SeqCst);
        let written: Result<(), _> = settle_email_row(&[1, 1], || async {
            tries.fetch_add(1, Ordering::SeqCst);
            Err(refused())
        })
        .await;
        assert!(written.is_err());
        assert_eq!(tries.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn an_app_email_this_worker_cannot_send_records_why() {
        use hot::db::email_queue::{EmailQueueEntry, EmailQueueStatus};

        let senders = Arc::new(NotificationSenders::from_conf(&val!({
            "email": {"provider": "mystery", "from": "hot@example.test"}
        })));
        let db = Arc::new(hot::db::test_db().await);
        let (email_queue_id, message) = queued_app_email(&db, "ops@example.test").await;

        let (delivered, holds_claim) =
            deliver_app_email(&db, &senders, message, EmailAttempt::after(0, false)).await;
        delivered.unwrap();
        assert!(!holds_claim);

        let entry = EmailQueueEntry::get_by_id(&db, &email_queue_id)
            .await
            .unwrap();
        assert_eq!(entry.status_id, EmailQueueStatus::Failed as i16);
        assert_eq!(
            entry.error_message.as_deref(),
            Some("email provider 'mystery' is not registered")
        );
    }

    /// An app email on the `email_queue` table and its queue message, sent
    /// through an SMTP relay nothing listens on.
    async fn undeliverable_app_email(
        db: &DatabasePool,
        to_address: &str,
    ) -> (Arc<NotificationSenders>, Uuid, Message) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let (email_queue_id, message) = queued_app_email(db, to_address).await;
        (smtp_senders(port), email_queue_id, message)
    }

    #[tokio::test]
    async fn a_failed_app_email_send_backs_off_then_is_left_to_the_sweep() {
        use hot::db::email_queue::{EmailQueueEntry, EmailQueueStatus};

        let db = Arc::new(hot::db::test_db().await);
        let (senders, email_queue_id, message) =
            undeliverable_app_email(&db, "ops@example.test").await;

        // An early attempt: a counted infrastructure retry whose backoff
        // grows. The claim is given back, so the row is pending again for
        // the retry delivery to claim, with the reason on it.
        let mut backoffs = Vec::new();
        for prior_attempts in 0..EMAIL_SEND_ATTEMPTS - 1 {
            let (delivered, holds_claim) = deliver_app_email(
                &db,
                &senders,
                message.clone(),
                EmailAttempt::after(prior_attempts, false),
            )
            .await;
            let err = delivered.unwrap_err();
            let infra = err
                .downcast_ref::<QueueInfrastructureError>()
                .expect("a send failure with attempts left is an infrastructure retry");
            assert!(infra.to_string().contains(PRESERVE_DELIVERY_COUNT_TOKEN));
            backoffs.push(infra.backoff());
            assert!(!holds_claim);
            let entry = EmailQueueEntry::get_by_id(&db, &email_queue_id)
                .await
                .unwrap();
            assert_eq!(entry.status_id, EmailQueueStatus::Pending as i16);
            assert!(
                entry
                    .error_message
                    .unwrap()
                    .contains("SMTP delivery failed")
            );
        }
        assert!(backoffs[0] >= std::time::Duration::from_secs(30));
        assert!(backoffs.windows(2).all(|pair| pair[0] < pair[1]));

        // The message's last attempt: it is acknowledged, not dead-lettered,
        // and the row is pending with the reason, for the recovery sweep to
        // enqueue again once it is overdue.
        let (delivered, holds_claim) = deliver_app_email(
            &db,
            &senders,
            message,
            EmailAttempt::after(EMAIL_SEND_ATTEMPTS - 1, false),
        )
        .await;
        delivered.expect("a message out of attempts is acknowledged");
        assert!(!holds_claim);
        let entry = EmailQueueEntry::get_by_id(&db, &email_queue_id)
            .await
            .unwrap();
        assert_eq!(entry.status_id, EmailQueueStatus::Pending as i16);
        assert!(
            entry
                .error_message
                .unwrap()
                .contains("SMTP delivery failed")
        );
        let sweep = |after: chrono::Duration| {
            let db = Arc::clone(&db);
            async move {
                EmailQueueEntry::claim_overdue(&db, chrono::Utc::now() + after, 10)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|entry| entry.email_queue_id)
                    .collect::<Vec<_>>()
            }
        };
        let grace = hot::db::email_queue::RECOVERY_GRACE;
        assert!(sweep(grace - chrono::Duration::minutes(1)).await.is_empty());
        assert_eq!(
            sweep(grace + chrono::Duration::minutes(1)).await,
            vec![email_queue_id]
        );
    }

    #[tokio::test]
    async fn a_rejected_app_email_fails_its_row_without_a_retry() {
        use hot::db::email_queue::{EmailQueueEntry, EmailQueueStatus};

        let db = Arc::new(hot::db::test_db().await);
        let (senders, email_queue_id, message) =
            undeliverable_app_email(&db, "not an address").await;

        let (delivered, holds_claim) =
            deliver_app_email(&db, &senders, message, EmailAttempt::after(0, false)).await;
        delivered.expect("a rejected email is acknowledged, not retried");
        assert!(!holds_claim);

        let entry = EmailQueueEntry::get_by_id(&db, &email_queue_id)
            .await
            .unwrap();
        assert_eq!(entry.status_id, EmailQueueStatus::Failed as i16);
        assert!(
            entry
                .error_message
                .unwrap()
                .contains("Invalid recipient address")
        );
    }

    #[tokio::test]
    async fn a_dead_lettered_app_email_fails_only_the_row_its_delivery_holds() {
        use hot::db::email_queue::{EmailQueueEntry, EmailQueueStatus};
        use std::sync::atomic::Ordering;

        let (port, _, messages) = counting_smtp_relay().await;
        let senders = smtp_senders(port);
        let db = Arc::new(hot::db::test_db().await);
        let (pending_id, pending) = queued_app_email(&db, "ops@example.test").await;
        let (sent_id, sent) = queued_app_email(&db, "dev@example.test").await;
        EmailQueueEntry::mark_sent(&db, &sent_id).await.unwrap();
        // Left in sending by the dead-lettered delivery itself, and held by
        // another delivery that is still sending.
        let (own_id, own) = queued_app_email(&db, "own@example.test").await;
        let (other_id, other) = queued_app_email(&db, "other@example.test").await;
        for id in [&own_id, &other_id] {
            assert!(EmailQueueEntry::claim_send(&db, id).await.unwrap());
        }

        let duplicate = pending.clone();
        for (message, claimed) in [
            (duplicate, false),
            (sent, false),
            (own, true),
            (other, false),
        ] {
            settle_dead_lettered_email(0, &db, Ok(message), claimed).await;
        }

        let entry = EmailQueueEntry::get_by_id(&db, &own_id).await.unwrap();
        assert_eq!(entry.status_id, EmailQueueStatus::Failed as i16);
        assert!(entry.error_message.unwrap().contains("dead-letter queue"));
        assert_eq!(
            email_status(&db, &sent_id).await,
            EmailQueueStatus::Sent as i16
        );
        assert_eq!(
            email_status(&db, &other_id).await,
            EmailQueueStatus::Sending as i16
        );

        // The pending email is not failed by its duplicate's dead-letter:
        // the original message's retry still claims and sends it.
        assert_eq!(
            email_status(&db, &pending_id).await,
            EmailQueueStatus::Pending as i16
        );
        let (delivered, holds_claim) =
            deliver_app_email(&db, &senders, pending, EmailAttempt::after(1, false)).await;
        delivered.unwrap();
        assert!(!holds_claim);
        assert_eq!(messages.load(Ordering::SeqCst), 1);
        assert_eq!(
            email_status(&db, &pending_id).await,
            EmailQueueStatus::Sent as i16
        );
    }

    #[test]
    fn email_send_failures_retry_with_growing_backoff_until_the_last_attempt() {
        use hot::email::EmailError;

        let transient = EmailError::SendFailed("connection refused".into());
        assert_eq!(
            email_send_failure(&transient, EmailAttempt::after(0, false)),
            EmailSendFailure::Retry { backoff_ms: 30_000 }
        );
        assert_eq!(
            email_send_failure(&transient, EmailAttempt::after(1, false)),
            EmailSendFailure::Retry {
                backoff_ms: 120_000
            }
        );
        // The retry limit, or the queue saying so, ends the message's
        // retries; the email is the sweep's from there.
        for last in [EmailAttempt::after(2, false), EmailAttempt::after(0, true)] {
            assert_eq!(
                email_send_failure(&transient, last),
                EmailSendFailure::LeaveToSweep
            );
        }
        // A rejection is never retried.
        assert_eq!(
            email_send_failure(
                &EmailError::Rejected("no such user".into()),
                EmailAttempt::after(0, false)
            ),
            EmailSendFailure::Failed
        );
        assert_eq!(growing_backoff_ms(30_000, 600_000, 9), 600_000);
        assert_eq!(growing_backoff_ms(u64::MAX, u64::MAX, usize::MAX), u64::MAX);
    }

    #[test]
    fn exact_target_retries_are_counted_and_back_off_longer_each_time() {
        let backoff_secs = |prior_attempts| {
            let err =
                exact_target_retry_error("No event handlers found", 1_000, prior_attempts, false);
            let infra = err
                .downcast_ref::<QueueInfrastructureError>()
                .expect("an exact-target retry is an infrastructure retry");
            // Counted: an event whose build never comes back is dead-lettered.
            assert!(infra.to_string().contains(PRESERVE_DELIVERY_COUNT_TOKEN));
            infra.backoff().as_secs()
        };
        assert_eq!([backoff_secs(0), backoff_secs(1)], [15, 60]);
        // The worker's own retry backoff is the floor.
        let err = exact_target_retry_error("No event handlers found", 20_000, 0, false);
        let infra = err.downcast_ref::<QueueInfrastructureError>().unwrap();
        assert_eq!(infra.backoff().as_secs(), 20);
        assert_eq!(growing_backoff_ms(15_000, 300_000, 2), 240_000);
        assert_eq!(growing_backoff_ms(15_000, 300_000, 10), 300_000);
    }

    /// A setup failure's counted redeliveries end on every queue: the last
    /// delivery inside the retry limit is recognized by the count Redis
    /// carries, where the lease itself never says so.
    #[test]
    fn setup_failure_last_attempt_is_recognized_on_every_queue() {
        // Redis: `last_attempt()` is always false; the carried count tells.
        assert!(!event_last_delivery_attempt(0, false));
        assert!(!event_last_delivery_attempt(1, false));
        assert!(event_last_delivery_attempt(2, false));
        assert!(event_last_delivery_attempt(3, false));
        // SQLite and memory say so themselves.
        assert!(event_last_delivery_attempt(0, true));
        assert!(event_last_delivery_attempt(2, true));
    }

    /// The delivery after the last attempt runs nothing, so the last attempt
    /// fails without a backoff: an ordinary error, which the queue answers
    /// with the dead letter on its next pickup, or at once.
    #[test]
    fn exact_target_last_attempt_dead_letters_without_a_backoff() {
        // Redis and memory never say "last attempt": the count decides.
        assert!(!exact_target_last_attempt(0, false));
        assert!(!exact_target_last_attempt(1, false));
        assert!(exact_target_last_attempt(2, false));
        assert!(exact_target_last_attempt(7, false));
        // SQLite does.
        assert!(exact_target_last_attempt(0, true));

        for (prior_attempts, queue_last_attempt) in [(2, false), (1, true)] {
            let err = exact_target_retry_error(
                "No event handlers found",
                1_000,
                prior_attempts,
                queue_last_attempt,
            );
            assert!(
                err.downcast_ref::<QueueInfrastructureError>().is_none(),
                "the last attempt must not ask for another delivery"
            );
            assert!(err.to_string().contains("No event handlers found"));
        }
    }

    #[test]
    fn context_values_merge_whole_or_not_at_all() {
        let ok = |key: &str, value: i64| (key.to_string(), Ok(Val::from(value)));
        let bad = |key: &str| (key.to_string(), Err("wrong key".to_string()));

        // No context configured is not a failure.
        assert_eq!(merge_context_values(vec![], vec![]), Ok(AHashMap::new()));
        // A project variable overrides the environment's.
        let merged = merge_context_values(vec![ok("a", 1), ok("b", 2)], vec![ok("b", 3)]).unwrap();
        assert_eq!(merged.get("a"), Some(&Val::from(1i64)));
        assert_eq!(merged.get("b"), Some(&Val::from(3i64)));
        // Also an undecryptable one, which the run never sees.
        assert!(merge_context_values(vec![bad("a")], vec![ok("a", 1)]).is_ok());
        // One undecryptable variable fails the load, by name: no partial map.
        for (env_vars, project_vars) in [
            (vec![ok("a", 1), bad("secret")], vec![]),
            (vec![ok("secret", 1)], vec![bad("secret")]),
        ] {
            let err = merge_context_values(env_vars, project_vars).unwrap_err();
            assert!(
                matches!(&err, ContextLoadError::Unreadable(reason) if reason.contains("'secret'")),
                "{err}"
            );
        }
    }

    #[test]
    fn context_load_failures_are_classified_before_the_run_starts() {
        use hot::db::context::ContextError;

        // What `execute_single_event_handler` returns for each.
        let unavailable = format!(
            "{} {RUN_NOT_STARTED_TOKEN}",
            ContextLoadError::from_read(
                "environment",
                &ContextError::Database(sqlx::Error::PoolTimedOut)
            )
        );
        let unreadable = format!(
            "{} {RUN_NOT_STARTED_TOKEN}",
            ContextLoadError::Unreadable(
                "environment context variable 'k' can't be decrypted".into()
            )
        );

        // A database failure is retried without spending a delivery, unless
        // an earlier handler ran: then it is held and counted like any other
        // setup failure.
        assert!(should_retry_context_load(&unavailable, false));
        assert!(!should_retry_context_load(&unavailable, true));
        assert!(!is_permanent_setup_failure(
            run_never_started(&unavailable).unwrap()
        ));
        // An undecryptable value is never retried: the run fails.
        assert!(!should_retry_context_load(&unreadable, false));
        assert!(is_permanent_setup_failure(
            run_never_started(&unreadable).unwrap()
        ));
        // Rows that don't decode are not a database outage.
        assert!(matches!(
            ContextLoadError::from_read(
                "project",
                &ContextError::Database(sqlx::Error::ColumnNotFound("value".into()))
            ),
            ContextLoadError::Unreadable(_)
        ));
        // Only the leading token classifies: other errors may quote it.
        let quoted =
            format!("Parse errors near {CONTEXT_LOAD_UNAVAILABLE_ERROR} {RUN_NOT_STARTED_TOKEN}");
        assert!(!should_retry_context_load(&quoted, false));
        assert!(!is_permanent_setup_failure(
            "Parse errors near [context-unreadable]"
        ));
    }

    #[tokio::test]
    async fn project_context_overrides_environment_defaults() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let services = WorkerExecutionServices::new(Arc::new(db.clone()), &val!({})).await;
        let key = TenantContextKey {
            org_id: data.org_id,
            env_id: data.env_id,
            project_id: data.project_id,
        };
        let cipher = ContextEncryption::from_master_key([7u8; 32]);
        let default = cipher.encrypt(r#""default""#, &data.org_id).unwrap();
        Context::insert_env(
            &db,
            &Uuid::now_v7(),
            &data.env_id,
            "API_KEY",
            &default,
            None,
            &data.user_id,
        )
        .await
        .unwrap();
        let secret = cipher.encrypt(r#""override""#, &data.org_id).unwrap();
        Context::insert_project(
            &db,
            &Uuid::now_v7(),
            &data.project_id,
            "API_KEY",
            &secret,
            None,
            &data.user_id,
        )
        .await
        .unwrap();
        let loaded = services.context_for(&cipher, key).await.unwrap();
        assert_eq!(loaded.get("API_KEY"), Some(&Val::from("override")));
        let (_, unrelated) =
            Context::get_by_env_and_project(&db, &Uuid::now_v7(), &data.project_id)
                .await
                .unwrap();
        assert!(unrelated.is_empty());
    }

    #[tokio::test]
    async fn a_context_load_failure_is_an_error_and_is_never_cached() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let services = WorkerExecutionServices::new(Arc::new(db.clone()), &val!({})).await;
        let key = TenantContextKey {
            org_id: data.org_id,
            env_id: data.env_id,
            project_id: data.project_id,
        };
        let stored_with = ContextEncryption::from_master_key([7u8; 32]);
        let other_key = ContextEncryption::from_master_key([9u8; 32]);
        let secret = stored_with.encrypt("\"s3cret\"", &data.org_id).unwrap();
        Context::insert_env(
            &db,
            &Uuid::now_v7(),
            &data.env_id,
            "API_KEY",
            &secret,
            None,
            &data.user_id,
        )
        .await
        .unwrap();

        // A value that can't be decrypted fails the load: the run must not
        // see null for it.
        let err = services.context_for(&other_key, key).await.unwrap_err();
        assert!(
            matches!(&err, ContextLoadError::Unreadable(reason) if reason.contains("'API_KEY'")),
            "{err}"
        );
        // The failure was not cached: the next load reads the value.
        let loaded = services.context_for(&stored_with, key).await.unwrap();
        assert_eq!(loaded.get("API_KEY"), Some(&Val::from("s3cret")));

        // A database that can't be read is an error, not an empty context.
        let hot::db::DatabasePool::Sqlite(pool) = &db else {
            panic!("the test database is SQLite");
        };
        pool.close().await;
        let uncached = TenantContextKey {
            project_id: Uuid::now_v7(),
            ..key
        };
        let err = services
            .context_for(&stored_with, uncached)
            .await
            .unwrap_err();
        assert!(matches!(err, ContextLoadError::Unavailable(_)), "{err}");
    }

    #[test]
    fn an_event_is_redelivered_for_a_later_handler_only_once_its_executed_runs_finished() {
        use hot::db::run::EarlierDelivery;

        let (done, running, held) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let recorded: AHashMap<Uuid, EarlierDelivery> = [
            (done, EarlierDelivery::Finished),
            (running, EarlierDelivery::Running),
            (held, EarlierDelivery::Held),
        ]
        .into_iter()
        .collect();

        // Finished runs are skipped by the redelivery, so it is safe.
        assert!(all_runs_finished(&recorded, &[]));
        assert!(all_runs_finished(&recorded, &[done]));
        // A run that would execute again is not: its side effects would repeat.
        assert!(!all_runs_finished(&recorded, &[done, running]));
        assert!(!all_runs_finished(&recorded, &[held]));
        assert!(!all_runs_finished(&recorded, &[Uuid::now_v7()]));
    }

    async fn always_panics() -> Result<(), WorkerError> {
        panic!("supervised task panic (expected in this test)")
    }

    #[tokio::test(start_paused = true)]
    async fn a_supervised_worker_task_restarts_after_a_panic() {
        use std::sync::atomic::{AtomicU32, Ordering};

        let runs = Arc::new(AtomicU32::new(0));
        let gave_up = Arc::new(tokio::sync::Notify::new());
        let counter = Arc::clone(&runs);
        let handle = spawn_supervised_worker_task(
            "test task".to_string(),
            Arc::clone(&gave_up),
            move || {
                let run = counter.fetch_add(1, Ordering::SeqCst);
                async move {
                    if run < 2 {
                        return always_panics().await;
                    }
                    Ok(())
                }
            },
        );

        handle.await.unwrap().unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 3);
        let gave_up = tokio::time::timeout(std::time::Duration::from_millis(1), gave_up.notified());
        assert!(
            gave_up.await.is_err(),
            "a task that recovered must not restart the worker"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_supervised_worker_task_that_keeps_panicking_asks_for_a_worker_restart() {
        use std::sync::atomic::{AtomicU32, Ordering};

        let runs = Arc::new(AtomicU32::new(0));
        let gave_up = Arc::new(tokio::sync::Notify::new());
        let counter = Arc::clone(&runs);
        let handle = spawn_supervised_worker_task(
            "test task".to_string(),
            Arc::clone(&gave_up),
            move || {
                counter.fetch_add(1, Ordering::SeqCst);
                always_panics()
            },
        );

        assert!(handle.await.unwrap().is_err());
        assert_eq!(runs.load(Ordering::SeqCst), WORKER_TASK_MAX_QUICK_PANICS);
        gave_up.notified().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_delivery_that_panics_every_time_is_dead_lettered_and_its_executor_goes_on() {
        let queue = ProcessingQueue::<Message>::new(
            QueueType::Memory,
            format!("worker-poison-test-{}", Uuid::new_v4()),
            None,
            Serialization::Json,
        )
        .unwrap();
        queue.enqueue(test_message()).await.unwrap();

        assert!(!contain_delivery_panic("test executor", async {}).await);
        let mut panics = 0;
        loop {
            let claim =
                tokio::time::timeout(std::time::Duration::from_secs(5), queue.claim_blocking());
            // Dead-lettered: nothing is delivered any more.
            let Ok(Ok(Some(lease))) = claim.await else {
                break;
            };
            let panicked = contain_delivery_panic("test executor", async {
                let _ = lease.process(|_message| always_panics()).await;
            })
            .await;
            assert!(panicked, "the panic stays in the delivery");
            panics += 1;
            assert!(
                panics <= 10,
                "a poison message must not be delivered forever"
            );
        }
        // Each panic spent one of the message's attempts.
        assert_eq!(panics, 3);
    }

    #[test]
    fn extractions_live_where_the_worker_extracts() {
        let build_id = Uuid::now_v7();
        assert_eq!(
            BuildPathCache::new().extractions.extract_dir(&build_id),
            bundle_extract_dir(&build_id)
        );
        // Eviction skips a build whose extraction lock is held; it must find
        // the same file the worker locks.
        drop(BuildPathCache::acquire_file_lock(&build_id).unwrap());
        let lock_path = bundle_extract_dir(&build_id).with_extension("lock");
        assert!(lock_path.exists());
        std::fs::remove_file(lock_path).unwrap();
    }

    #[tokio::test]
    async fn only_a_global_sweep_removes_extractions() {
        let temp = tempfile::tempdir().unwrap();
        let cache = BuildPathCache::with_extractions(
            hot::bundle_extractions::BundleExtractions::new(temp.path()),
        );
        let other_env_build = Uuid::now_v7();
        let extract_dir = cache.extractions.extract_dir(&other_env_build);
        std::fs::create_dir_all(&extract_dir).unwrap();
        BuildPathCache::mark_extraction_complete(&extract_dir);
        cache.insert(other_env_build, extract_dir.clone());
        let _ = cache.get_extraction_lock(&other_env_build);

        // Routing prunes by one environment's builds, which says nothing about
        // a build deployed in another.
        cache.retain_only(&ahash::AHashSet::new());
        assert!(cache.get(&other_env_build).is_none());
        assert!(extract_dir.exists());

        cache.insert(other_env_build, extract_dir.clone());
        let _ = cache.get_extraction_lock(&other_env_build);
        let db = hot::db::test_db().await;
        let lease = cache.lease(other_env_build);
        cache.evict_unneeded_extractions(&db).await;
        assert!(extract_dir.exists());
        assert!(cache.get(&other_env_build).is_some());

        drop(lease);
        cache.evict_unneeded_extractions(&db).await;
        assert!(!extract_dir.exists());
        assert!(cache.get(&other_env_build).is_none());
        assert!(cache.extraction_locks.lock().is_empty());
    }

    #[test]
    fn deployment_wait_counts_from_the_deployment_message() {
        let published = chrono::Utc::now() - chrono::Duration::minutes(20);
        let timestamp = uuid::Timestamp::from_unix(
            uuid::NoContext,
            published.timestamp() as u64,
            published.timestamp_subsec_nanos(),
        );
        let waited = deployment_wait(Uuid::new_v7(timestamp), chrono::Utc::now());
        assert!(
            waited >= std::time::Duration::from_secs(19 * 60),
            "{waited:?}"
        );
        assert!(waited > NEWER_RUNTIME_DEPLOY_GRACE);

        let waited = deployment_wait(Uuid::new_v4(), chrono::Utc::now());
        assert!(waited < NEWER_RUNTIME_DEPLOY_GRACE);
    }

    #[tokio::test]
    async fn crash_quarantine_runs_recovered_deliveries_alone() {
        let quarantine = CrashQuarantine::default();
        let short = tokio::time::Duration::from_millis(50);

        let shared = quarantine.enter(false, None, 0).await;
        let also_shared = quarantine.enter(false, None, 1).await;
        // A recovered delivery waits for the others to finish.
        let alone = tokio::spawn({
            let quarantine = quarantine.clone();
            async move {
                let _alone = quarantine.enter(true, None, 2).await;
                tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
            }
        });
        tokio::time::sleep(short).await;
        assert!(!alone.is_finished());
        drop(shared);
        drop(also_shared);
        // While it runs, no other delivery starts.
        tokio::time::sleep(short).await;
        assert!(
            tokio::time::timeout(short / 5, quarantine.enter(false, None, 0))
                .await
                .is_err()
        );
        alone.await.unwrap();
        let _shared = tokio::time::timeout(short, quarantine.enter(false, None, 0))
            .await
            .expect("deliveries run again once the recovered one is done");
    }

    #[test]
    fn build_path_cache_retain_only_preserves_actively_held_extraction_locks() {
        let cache = BuildPathCache::new();
        let active_build = Uuid::now_v7();
        let idle_build = Uuid::now_v7();

        let held_lock = cache.get_extraction_lock(&active_build);
        let _idle_lock_dropped = cache.get_extraction_lock(&idle_build);
        drop(_idle_lock_dropped);

        // Pruning with an empty valid set must evict idle locks but NEVER
        // evict a lock still held by an active extractor (strong_count > 1).
        cache.retain_only(&ahash::AHashSet::new());

        assert!(
            cache.extraction_locks.lock().contains_key(&active_build),
            "active extraction lock must be preserved"
        );
        assert!(
            !cache.extraction_locks.lock().contains_key(&idle_build),
            "idle extraction lock should be pruned"
        );

        // A second extractor looking up the same build must get the SAME Arc.
        let second_ref = cache.get_extraction_lock(&active_build);
        assert!(
            Arc::ptr_eq(&held_lock, &second_ref),
            "second extractor must share the exact same extraction mutex"
        );

        // Once all external references drop, retain_only prunes it.
        drop(second_ref);
        drop(held_lock);
        cache.retain_only(&ahash::AHashSet::new());
        assert!(cache.extraction_locks.lock().is_empty());
    }

    #[test]
    fn build_path_cache_caches_loaded_bundle_meta_and_invalidates_on_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let extract_dir = dir.path().join("build-meta");
        std::fs::create_dir_all(extract_dir.join("hot/src")).unwrap();
        std::fs::create_dir_all(extract_dir.join("resources")).unwrap();
        std::fs::create_dir_all(extract_dir.join(".hot/cache")).unwrap();
        std::fs::write(extract_dir.join("resources/note.txt"), "hello").unwrap();
        let runtime_ver = hot::version::current_runtime_version();
        std::fs::write(
            extract_dir.join("manifest.hot"),
            format!(
                r#"{{"hot.bundle.demo":{{"engine_version":"{runtime_ver}","hot_std_version":"{runtime_ver}","files":[{{"path":"hot/src/app.hot","hash":"abc123"}}],"resources":[{{"path":"note.txt","hash":"h1","size":5}}]}}}}"#
            ),
        )
        .unwrap();
        BuildPathCache::mark_extraction_complete(&extract_dir);

        let cache = BuildPathCache::new();
        let build_id = Uuid::now_v7();
        cache.insert(build_id, extract_dir.clone());

        let meta1 = cache.get_or_load_meta(&build_id, &extract_dir);
        let meta2 = cache.get_or_load_meta(&build_id, &extract_dir);
        assert!(
            Arc::ptr_eq(&meta1, &meta2),
            "repeated calls must reuse cached LoadedBundleMeta"
        );
        assert!(
            Arc::ptr_eq(&meta1.resource_registry, &meta2.resource_registry),
            "resource registry must be shared across warm runs"
        );
        assert!(meta1.resource_registry.entries.contains_key("note.txt"));
        assert!(
            meta1
                .manifest
                .as_ref()
                .and_then(|m| m.cache_key.as_deref())
                .is_some_and(|k| !k.is_empty()),
            "manifest cache_key should be derived from files"
        );

        // Removing the build from the cache drops LoadedBundleMeta too.
        cache.remove(&build_id);
        assert!(cache.get_meta(&build_id).is_none());

        // If a sibling process evicts `.extraction_complete`, get_completed_bundle_meta
        // invalidates the stale cached entry instead of returning it.
        cache.insert_meta(build_id, Arc::clone(&meta1));
        std::fs::remove_file(extract_dir.join(".extraction_complete")).unwrap();
        let now = chrono::Utc::now();
        let build = Build {
            build_id,
            project_id: Uuid::now_v7(),
            hash: "abc123def456".to_string(),
            size: 128,
            build_type_id: 2,
            build_type: "bundle".to_string(),
            deployed: true,
            active: true,
            created_by_user_id: Uuid::now_v7(),
            created_at: now,
            updated_at: now,
            updated_by_user_id: None,
            active_toggle_at: None,
            active_toggle_by_user_id: None,
            storage_path: None,
            storage_backend: None,
            runtime_status: Build::RUNTIME_STATUS_READY.to_string(),
            runtime_ready_at: None,
            runtime_error: None,
            deployment_sequence: 1,
            engine_version: None,
            hot_std_version: None,
        };
        let shared = Arc::new(cache);
        assert!(get_completed_bundle_meta(&build, &shared).is_none());
        assert!(shared.get_meta(&build_id).is_none());
    }

    #[test]
    fn build_path_cache_does_not_cache_failed_manifest_or_resources_read() {
        let dir = tempfile::tempdir().unwrap();
        let extract_dir = dir.path().join("build-bad-manifest");
        std::fs::create_dir_all(extract_dir.join("hot/src")).unwrap();
        std::fs::create_dir_all(extract_dir.join("resources")).unwrap();
        std::fs::create_dir_all(extract_dir.join(".hot/cache")).unwrap();
        std::fs::write(extract_dir.join("resources/note.txt"), "hello").unwrap();
        // Start with a corrupt manifest.hot (simulates transient read/parse failure).
        std::fs::write(extract_dir.join("manifest.hot"), "{not valid json").unwrap();

        let cache = BuildPathCache::new();
        let build_id = Uuid::now_v7();
        cache.insert(build_id, extract_dir.clone());

        let fallback = cache.get_or_load_meta(&build_id, &extract_dir);
        assert!(fallback.manifest.is_none());
        assert!(
            cache.get_meta(&build_id).is_none(),
            "failed manifest read must not poison BuildPathCache"
        );

        // Even when a caller supplies `manifest: Some(...)` via `from_parts`,
        // a `read_bundle_resources` error must prevent caching.
        let synthetic_manifest = Arc::new(hot::bundle::BundleManifest {
            bundle_name: "demo".to_string(),
            bundle_id: build_id.to_string(),
            bundle_hash: "abc123".to_string(),
            engine_version: hot::version::current_runtime_version().to_string(),
            hot_std_version: hot::version::current_runtime_version().to_string(),
            file_hashes: Vec::new(),
            cache_key: Some("k".to_string()),
        });
        let (bad_res_meta, cacheable) = LoadedBundleMeta::from_parts(
            extract_dir.clone(),
            vec![extract_dir.join("hot/src").to_string_lossy().to_string()],
            Some(synthetic_manifest),
        );
        assert!(bad_res_meta.resource_registry.entries.is_empty());
        assert!(
            !cacheable,
            "failed resources read must mark LoadedBundleMeta uncacheable"
        );

        // Once manifest.hot is valid, the next lookup succeeds and populates the cache.
        let runtime_ver = hot::version::current_runtime_version();
        std::fs::write(
            extract_dir.join("manifest.hot"),
            format!(
                r#"{{"hot.bundle.demo":{{"engine_version":"{runtime_ver}","hot_std_version":"{runtime_ver}","files":[{{"path":"hot/src/app.hot","hash":"abc123"}}],"resources":[{{"path":"note.txt","hash":"h1","size":5}}]}}}}"#
            ),
        )
        .unwrap();

        let healthy1 = cache.get_or_load_meta(&build_id, &extract_dir);
        assert!(healthy1.manifest.is_some());
        assert!(healthy1.resource_registry.entries.contains_key("note.txt"));
        assert!(cache.get_meta(&build_id).is_some());
        let healthy2 = cache.get_or_load_meta(&build_id, &extract_dir);
        assert!(Arc::ptr_eq(&healthy1, &healthy2));
    }

    #[tokio::test]
    async fn acquire_file_write_lock_waits_for_contended_fd_lock() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("test.lock");
        let f1 = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        let f2 = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        // Acquire and hold the fd_lock::RwLock in a background thread, then
        // release it after 60ms so the async waiter must wait for it.
        let release_handle = std::thread::spawn(move || {
            let mut holder = fd_lock::RwLock::new(f1);
            let holder_guard = holder.write().unwrap();
            tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(60));
            drop(holder_guard);
        });
        rx.recv().unwrap();

        let started = std::time::Instant::now();
        let acquired = acquire_file_write_lock_async(
            fd_lock::RwLock::new(f2),
            std::time::Duration::from_secs(2),
        )
        .await;
        assert!(
            acquired.is_some(),
            "should acquire cross-process lock once holder releases"
        );
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(40),
            "should have waited instead of proceeding unlocked immediately"
        );

        // While we hold CrossProcessFileLock, another fd_lock::try_write must see WouldBlock.
        let f3 = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        let mut contender = fd_lock::RwLock::new(f3);
        assert!(
            contender.try_write().is_err(),
            "CrossProcessFileLock must exclude fd_lock::RwLock::try_write"
        );

        drop(acquired);
        assert!(
            contender.try_write().is_ok(),
            "lock must be released on drop"
        );
        release_handle.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn schedule_mutations_fall_back_to_deployed_build_when_sender_build_superseded() {
        let projects = ScheduledProjects::new().await;
        let program = projects.test_data.project_id;
        let platform = projects.add_project("platform").await;

        let _platform_build = projects
            .deploy(
                platform,
                "platform",
                "::platform::core ns\n\nping fn (): Str { \"pong\" }\n",
            )
            .await;

        const PROGRAM_SRC: &str =
            "::program::deadline ns\n\ndue fn (who: Str): Str { `due ${who}` }\n";
        let superseded_build = projects.deploy(program, "program", PROGRAM_SRC).await;
        let current_build = projects.deploy(program, "program", PROGRAM_SRC).await;

        // A queued `hot:schedule:new` carrying the superseded sender build must
        // fall back to `current_build` (the project's currently deployed build)
        // instead of dropping into the DLQ or crossing to `platform`.
        let armed_in = projects
            .execute(projects.event(
                "hot:schedule:new",
                val!({
                    "fn": "::program::deadline/due",
                    "args": ["late-event"],
                    "schedule": "in 1 hour",
                }),
                Some(superseded_build),
            ))
            .await
            .expect("superseded sender build should fall back to current deployed build");
        assert_eq!(armed_in, current_build);

        let schedules = Schedule::get_schedules_by_build(&projects.db, &current_build, None, None)
            .await
            .unwrap();
        let armed: Vec<_> = schedules
            .into_iter()
            .filter(|s| s.ns == "::program::deadline" && s.var == "due" && s.active)
            .collect();
        assert_eq!(
            armed.len(),
            1,
            "schedule must be armed on the current build"
        );

        // A queued `hot:schedule:cancel` carrying the superseded sender build
        // must likewise fall back to `current_build` and cancel the schedule.
        let cancelled_in = projects
            .execute(projects.event(
                "hot:schedule:cancel",
                val!({"fn": "::program::deadline/due"}),
                Some(superseded_build),
            ))
            .await
            .expect("superseded cancel should fall back to current deployed build");
        assert_eq!(cancelled_in, current_build);
        assert!(
            !Schedule::get_schedule(&projects.db, &armed[0].schedule_id)
                .await
                .unwrap()
                .active,
            "schedule on current build must be cancelled"
        );

        projects.close().await;
    }

    /// A scheduled run queued as its build was replaced runs in the new build,
    /// where the new build still schedules it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queued_schedule_fire_follows_its_projects_redeploy() {
        let projects = ScheduledProjects::new().await;
        let program = projects.test_data.project_id;
        const SOURCE: &str = "::program::jobs ns\n\n\
             report fn (event: Map): Str { \"sent\" }\n\n\
             due fn (who: Str): Str { `due ${who}` }\n";
        let schedule = async |build_id: &Uuid, cron: &str, var: &str| {
            Schedule::upsert_schedule(
                &projects.db,
                build_id,
                cron,
                "::program::jobs",
                var,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            Schedule::get_active_schedule_by_build_fn(
                &projects.db,
                build_id,
                "::program::jobs",
                var,
            )
            .await
            .unwrap()
            .schedule_id
        };

        let first = projects.deploy(program, "program", SOURCE).await;
        let kept = schedule(&first, "0 0 9 * * *", "report").await;
        let moved = schedule(&first, "0 0 9 * * *", "moved").await;
        let one_time = projects
            .arm(first, "::program::jobs/due", val!(["a"]), "in 1 hour")
            .await;
        let kept = projects.fired(&kept).await;
        let moved = projects.fired(&moved).await;
        let one_time_fired = projects.fired(&one_time).await;
        // The scheduler spends a one-time schedule as it fires.
        Schedule::cancel_schedule(&projects.db, &one_time)
            .await
            .unwrap();
        let call = projects.event(
            "hot:call",
            val!({"fn": "::program::jobs/due", "args": ["a"]}),
            Some(first),
        );

        let second = projects.deploy(program, "program", SOURCE).await;
        schedule(&second, "0 0 9 * * *", "report").await;
        schedule(&second, "0 0 17 * * *", "moved").await;

        assert_eq!(projects.execute(kept).await.unwrap(), second);
        assert_eq!(projects.execute(one_time_fired).await.unwrap(), second);
        assert!(
            projects.routed(&moved).await.is_empty(),
            "the new build schedules it at another time"
        );
        assert!(
            projects.routed(&call).await.is_empty(),
            "a call stays with its own build"
        );

        projects.close().await;
    }

    #[tokio::test]
    async fn apply_org_call_retention_guards_zero_days_and_skips_refs_on_delete_error() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            return;
        };

        let call_id = Uuid::now_v7();
        let old_time = chrono::Utc::now() - chrono::Duration::days(30);
        sqlx::query(
            "INSERT INTO call(call_id, run_id, env_id, function_name, static_scope, runtime_path, call_depth, start_time, size) \
             VALUES (?, ?, ?, '::ret/test', 'root', 'root', 0, ?, 1)",
        )
        .bind(call_id)
        .bind(data.run_id)
        .bind(data.env_id)
        .bind(old_time)
        .execute(pool)
        .await
        .unwrap();
        let object = hot::db::blob::insert_pending_object(
            &db,
            data.org_id,
            Some(data.env_id),
            "blake3",
            &call_id.to_string(),
            1,
            None,
            "local",
            &call_id.to_string(),
        )
        .await
        .unwrap();
        let blob_ref = hot::db::blob::insert_ref(
            &db,
            object.blob_object_id,
            data.org_id,
            Some(data.env_id),
            "call_args",
            Some(&call_id.to_string()),
            None,
            Some(data.run_id),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE blob_ref SET created_at = ? WHERE blob_ref_id = ?")
            .bind(old_time)
            .bind(blob_ref.blob_ref_id)
            .execute(pool)
            .await
            .unwrap();

        // 1) days == 0 must be a complete no-op.
        apply_org_call_retention(&db, 0, &data.org_id, 0, 100).await;
        let active: i64 = sqlx::query_scalar("SELECT active FROM blob_ref WHERE blob_ref_id = ?")
            .bind(blob_ref.blob_ref_id)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(active, 1, "days == 0 must not deactivate blob refs");

        // 2) If call deletion errors (simulated with a BEFORE DELETE trigger),
        // blob ref deactivation must NOT run.
        sqlx::query(
            "CREATE TRIGGER fail_call_delete BEFORE DELETE ON call \
             BEGIN SELECT RAISE(ABORT, 'simulated delete failure'); END;",
        )
        .execute(pool)
        .await
        .unwrap();

        apply_org_call_retention(&db, 0, &data.org_id, 7, 100).await;
        let active: i64 = sqlx::query_scalar("SELECT active FROM blob_ref WHERE blob_ref_id = ?")
            .bind(blob_ref.blob_ref_id)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(
            active, 1,
            "blob_ref must remain active when Call::delete_older_than_for_org fails"
        );

        // 3) Once deletion succeeds, both call and blob_ref are cleaned up.
        sqlx::query("DROP TRIGGER fail_call_delete")
            .execute(pool)
            .await
            .unwrap();
        apply_org_call_retention(&db, 0, &data.org_id, 7, 100).await;
        let active: i64 = sqlx::query_scalar("SELECT active FROM blob_ref WHERE blob_ref_id = ?")
            .bind(blob_ref.blob_ref_id)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(
            active, 0,
            "blob_ref should be deactivated after successful delete"
        );
    }
}
