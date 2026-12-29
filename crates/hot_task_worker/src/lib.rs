//! Hot Task Worker
//!
//! Consumes `TaskRequest` messages from the task queue and executes long-running
//! Hot functions. Each task runs in a `spawn_blocking` thread with its own VM,
//! inherits the originating Run's stream_id, and can receive inbound messages
//! via `::hot::task/receive()`.
//!
//! Container tasks support pluggable backends:
//! - **Docker** (default): Uses bollard, works everywhere Docker runs
//! - **Kata** (optional): MicroVM isolation via Kata Containers + QEMU/containerd, requires Linux + KVM

pub mod box_limits;
pub mod build_info;
mod cancellation_quota;
mod cancelled_run;
#[cfg(all(target_os = "linux", feature = "kata"))]
mod cni;
mod container_cancel;
mod data_volume;
mod executor;
pub mod file_server;
// Only the Linux Kata backend applies the policy; other builds parse and test it.
#[cfg_attr(not(all(target_os = "linux", feature = "kata")), allow(dead_code))]
pub mod guest_network;
mod log_accumulator;
mod orphan_reaper;
pub mod resource_budget;
pub mod shutdown;
pub mod slot_status;
pub mod task_lease;

pub use executor::Backend;
use executor::ExecutorError;

use base64::Engine;
use base64::engine::general_purpose;
use hot::data::serialization::Serialization;
use hot::db::usage::AccountTaskUsage;
use hot::db::{
    self, Build, DatabasePool, DatabaseScope, Env, MaintenanceOperation, Project, Task, TaskStatus,
};
use hot::env::retry::RetryConfig;
use hot::lang::cache::bytecode_cache::{BytecodeCache, CachedBytecode};
use hot::lang::emitter::EngineEventEmitter;
use hot::lang::event::{CutOff, EventPublisher, ExecutionContext, RunDeadline};
use hot::lang::hot::task::TaskRequest;
use hot::queue::{
    ConsumerLifecycle, OrphanRecovery, ProcessingQueue, Queue, QueueInfrastructureError,
    QueueLeaseTiming, QueueType, RecoveredQueueMessage,
};
use hot::stream::{
    EnvEvent, EnvPublisher, StreamEvent, StreamNext, StreamPubSub, StreamPublisher,
    StreamSubscriberFactory,
};
use hot::val::Val;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::{Mutex, Semaphore, mpsc};
use tokio::task::JoinSet;
use uuid::Uuid;

type UsageStatsCache = Arc<
    Mutex<HashMap<(Uuid, chrono::DateTime<chrono::Utc>), (std::time::Instant, AccountTaskUsage)>>,
>;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct TenantStoreKey {
    org_id: Uuid,
    env_id: Uuid,
}

struct CachedTenantStore {
    store: Arc<dyn hot::store::Store>,
    last_used: std::time::Instant,
}

/// Worker-lifetime clients and strictly tenant-keyed execution services.
///
/// Mirrors `hot_worker::WorkerExecutionServices`: `file_storage` and
/// `embedding_provider` are safe to share across tenants (every file-storage
/// call requires a `FileStorageContext` containing `org_id` + `env_id`), while
/// `stores` embed tenant identity and are cached strictly under `(org_id, env_id)`
/// with bounded LRU eviction. `blob_store_for` wraps the caller's scoped
/// `DatabasePool` around the shared `file_storage` so cloud storage SDK clients
/// are never re-initialized per task.
struct TaskExecutionServices {
    db: Arc<DatabasePool>,
    worker_conf: Val,
    /// Shared file storage client initialized at startup when available, or
    /// lazily retried on demand if startup initialization failed transiently.
    file_storage: tokio::sync::RwLock<Option<Arc<dyn hot::file_storage::FileStorage>>>,
    embedding_provider: Option<Arc<dyn hot::store::embedding::EmbeddingProvider>>,
    blob_config: hot::blob::BlobConfig,
    /// Process-wide sharded database emitter shared across all code tasks so
    /// each task does not spawn and tear down its own emitter + 8 DB writer shards.
    shared_emitter: std::sync::Mutex<SharedEmitter>,
    /// Optional concurrency gate when `code_max` is configured independently of
    /// CPU `RunSlots` (keeps `slot_status` accurate and enforces `code_max`).
    code_max_slots: Option<Arc<Semaphore>>,
    stores: Mutex<HashMap<TenantStoreKey, CachedTenantStore>>,
    cache_max_entries: usize,
}

/// The emitter code tasks share. One built while file storage was down has
/// no blob store, so it is replaced once storage is back.
struct SharedEmitter {
    current: Arc<hot::lang::emitter::DatabaseEngineEventEmitter>,
    /// False while blobs are enabled and `current` was built without storage.
    blob_store_settled: bool,
    /// Replaced emitters. Tasks that started on one still write to it, so
    /// they are shut down with the worker, not when they are replaced.
    retired: Vec<Arc<hot::lang::emitter::DatabaseEngineEventEmitter>>,
}

impl TaskExecutionServices {
    #[cfg(test)]
    async fn new(db: Arc<DatabasePool>, conf: &Val) -> Self {
        Self::new_with_code_slots(db, conf, None).await
    }

    async fn new_with_code_slots(
        db: Arc<DatabasePool>,
        conf: &Val,
        code_max_slots: Option<Arc<Semaphore>>,
    ) -> Self {
        let file_storage = match hot::file_storage::file_storage_from_config(conf).await {
            Ok(storage) => Some(Arc::from(storage)),
            Err(error) => {
                tracing::warn!(
                    "File storage failed to initialize at task worker startup (will retry on demand): {error}"
                );
                None
            }
        };
        let embedding_provider =
            hot::store::embedding::embedding_provider_from_config(conf).map(Arc::from);
        let blob_config = hot::blob::BlobConfig::from_conf(conf);
        let cache_max_entries = conf
            .get_int_or_default("worker.tenant-service-cache-max-entries", 1_024)
            .max(0) as usize;
        let emitter_blob_store = if blob_config.enabled() {
            file_storage.as_ref().map(|storage| {
                Arc::new(hot::blob::BlobStore::new(
                    Arc::clone(&db),
                    Arc::clone(storage),
                    blob_config.clone(),
                ))
            })
        } else {
            None
        };
        let shared_emitter = std::sync::Mutex::new(SharedEmitter {
            blob_store_settled: !blob_config.enabled() || emitter_blob_store.is_some(),
            current: Arc::new(
                hot::lang::emitter::DatabaseEngineEventEmitter::new_with_pool_and_blob_store(
                    (*db).clone(),
                    emitter_blob_store,
                ),
            ),
            retired: Vec::new(),
        });

        Self {
            db,
            worker_conf: conf.clone(),
            file_storage: tokio::sync::RwLock::new(file_storage),
            embedding_provider,
            blob_config,
            shared_emitter,
            code_max_slots,
            stores: Mutex::new(HashMap::new()),
            cache_max_entries,
        }
    }

    /// The shared emitter. `storage` is the caller's file storage, which is
    /// retried on demand after a failed startup: the first call that has it
    /// gives an emitter built without a blob store its replacement.
    fn shared_emitter(
        &self,
        storage: Option<&Arc<dyn hot::file_storage::FileStorage>>,
    ) -> Arc<dyn EngineEventEmitter> {
        let mut shared = self
            .shared_emitter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !shared.blob_store_settled
            && let Some(storage) = storage
        {
            let blob_store = Arc::new(hot::blob::BlobStore::new(
                Arc::clone(&self.db),
                Arc::clone(storage),
                self.blob_config.clone(),
            ));
            let emitter = Arc::new(
                hot::lang::emitter::DatabaseEngineEventEmitter::new_with_pool_and_blob_store(
                    (*self.db).clone(),
                    Some(blob_store),
                ),
            );
            let previous = std::mem::replace(&mut shared.current, emitter);
            shared.retired.push(previous);
            shared.blob_store_settled = true;
            tracing::info!(
                "Task worker call tracing uses blob storage after its lazy initialization"
            );
        }
        Arc::clone(&shared.current) as Arc<dyn EngineEventEmitter>
    }

    fn code_max_slots(&self) -> Option<&Arc<Semaphore>> {
        self.code_max_slots.as_ref()
    }

    async fn shutdown(&self) {
        let emitters: Vec<_> = {
            let shared = self
                .shared_emitter
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            shared
                .retired
                .iter()
                .chain(std::iter::once(&shared.current))
                .cloned()
                .collect()
        };
        for emitter in emitters {
            if let Err(e) = emitter.shutdown().await {
                tracing::warn!("Task worker shared emitter shutdown warning: {}", e);
            }
        }
    }

    #[cfg_attr(not(all(target_os = "linux", feature = "kata")), allow(dead_code))]
    async fn cached_file_storage(&self) -> Option<Arc<dyn hot::file_storage::FileStorage>> {
        self.file_storage.read().await.as_ref().map(Arc::clone)
    }

    #[cfg_attr(not(all(target_os = "linux", feature = "kata")), allow(dead_code))]
    async fn cache_file_storage(
        &self,
        storage: Arc<dyn hot::file_storage::FileStorage>,
    ) -> Arc<dyn hot::file_storage::FileStorage> {
        let mut guard = self.file_storage.write().await;
        if let Some(existing) = guard.as_ref() {
            return Arc::clone(existing);
        }
        *guard = Some(Arc::clone(&storage));
        storage
    }

    async fn file_storage(&self) -> Option<Arc<dyn hot::file_storage::FileStorage>> {
        if let Some(storage) = self.file_storage.read().await.as_ref() {
            return Some(Arc::clone(storage));
        }
        // Only reached when startup initialization failed transiently.
        let storage: Arc<dyn hot::file_storage::FileStorage> =
            match hot::file_storage::file_storage_from_config(&self.worker_conf).await {
                Ok(storage) => Arc::from(storage),
                Err(error) => {
                    tracing::debug!("File storage lazy retry failed for task worker: {error}");
                    return None;
                }
            };
        let mut guard = self.file_storage.write().await;
        if let Some(existing) = guard.as_ref() {
            return Some(Arc::clone(existing));
        }
        tracing::info!("File storage initialized lazily for task worker after startup failure");
        *guard = Some(Arc::clone(&storage));
        Some(storage)
    }

    fn embedding_provider(&self) -> Option<Arc<dyn hot::store::embedding::EmbeddingProvider>> {
        self.embedding_provider.clone()
    }

    fn blob_store_with_storage(
        &self,
        scoped_db: &Arc<DatabasePool>,
        storage: Option<&Arc<dyn hot::file_storage::FileStorage>>,
    ) -> Option<Arc<hot::blob::BlobStore>> {
        if !self.blob_config.enabled() {
            return None;
        }
        let storage = storage?;
        Some(Arc::new(hot::blob::BlobStore::new(
            Arc::clone(scoped_db),
            Arc::clone(storage),
            self.blob_config.clone(),
        )))
    }

    async fn blob_store_for(
        &self,
        scoped_db: &Arc<DatabasePool>,
    ) -> Option<Arc<hot::blob::BlobStore>> {
        if !self.blob_config.enabled() {
            return None;
        }
        let storage = self.file_storage().await?;
        self.blob_store_with_storage(scoped_db, Some(&storage))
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
            Err(error) => {
                tracing::debug!(
                    org_id = %org_id,
                    env_id = %env_id,
                    "Store not available for tenant-scoped task: {error}"
                );
                return None;
            }
        };

        if self.cache_max_entries == 0 {
            return Some(store);
        }

        let mut stores = self.stores.lock().await;
        if let Some(cached) = stores.get_mut(&key) {
            cached.last_used = std::time::Instant::now();
            return Some(Arc::clone(&cached.store));
        }
        if stores.len() >= self.cache_max_entries
            && let Some(oldest_key) = stores
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| *k)
        {
            stores.remove(&oldest_key);
        }
        stores.insert(
            key,
            CachedTenantStore {
                store: Arc::clone(&store),
                last_used: std::time::Instant::now(),
            },
        );
        Some(store)
    }
}

static USAGE_STATS_LOCKS: std::sync::OnceLock<Mutex<HashMap<Uuid, std::sync::Weak<Mutex<()>>>>> =
    std::sync::OnceLock::new();

async fn usage_stats_org_lock(org_id: Uuid) -> Arc<Mutex<()>> {
    let locks = USAGE_STATS_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks.lock().await;
    // The registry only coordinates currently active callers. Weak entries
    // avoid retaining one mutex forever for every org a long-lived worker has
    // ever observed.
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(&org_id).and_then(std::sync::Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(org_id, Arc::downgrade(&lock));
    lock
}

async fn fresh_cached_usage(
    cache: &UsageStatsCache,
    org_id: &Uuid,
    period_start: chrono::DateTime<chrono::Utc>,
) -> Option<AccountTaskUsage> {
    let cache = cache.lock().await;
    cache
        .get(&(*org_id, period_start))
        .filter(|(ts, _)| ts.elapsed() < USAGE_STATS_CACHE_TTL)
        .map(|(_, usage)| *usage)
}

/// The account's task usage from the counters claim admission enforces, so the
/// cost does not depend on its history. `None` when usage is unknown, including
/// while the counters are moving to a new billing period.
async fn cached_usage_stats(
    db: &DatabasePool,
    org_id: Uuid,
    period_start: chrono::DateTime<chrono::Utc>,
    cache: &UsageStatsCache,
) -> Option<AccountTaskUsage> {
    let org_id = tokio::time::timeout(
        DB_CALL_TIMEOUT,
        hot::db::Org::billing_owner_id_for(db, &org_id),
    )
    .await
    .ok()?
    .ok()?;
    let scoped_db = db.with_scope(DatabaseScope::Maintenance {
        operation: MaintenanceOperation::Billing,
        org_id: Some(org_id),
    });
    let db = &scoped_db;
    if let Some(usage) = fresh_cached_usage(cache, &org_id, period_start).await {
        return Some(usage);
    }

    let org_lock = usage_stats_org_lock(org_id).await;
    let _guard = org_lock.lock().await;
    if let Some(usage) = fresh_cached_usage(cache, &org_id, period_start).await {
        return Some(usage);
    }

    let usage = match tokio::time::timeout(
        DB_CALL_TIMEOUT,
        hot::db::usage::account_task_usage(db, &org_id, period_start),
    )
    .await
    {
        Ok(Ok(Some(usage))) => usage,
        Ok(Ok(None)) => {
            tracing::debug!(org_id = %org_id, "Usage counters are moving to a new billing period");
            return None;
        }
        Ok(Err(e)) => {
            tracing::warn!(org_id = %org_id, "Failed to read org usage: {}", e);
            return None;
        }
        Err(_) => {
            tracing::warn!(
                org_id = %org_id,
                timeout_secs = DB_CALL_TIMEOUT.as_secs(),
                "Org usage read timed out"
            );
            return None;
        }
    };
    let mut cache = cache.lock().await;
    if cache.len() >= 1_024 {
        cache.retain(|_, (ts, _)| ts.elapsed() < USAGE_STATS_CACHE_TTL);
        if cache.len() >= 1_024 {
            cache.clear();
        }
    }
    cache.insert((org_id, period_start), (std::time::Instant::now(), usage));
    Some(usage)
}

const USAGE_STATS_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// Failure for a free-plan container task whose monthly compute units or task
/// minutes are already used up. `None` when usage is unknown.
fn exhausted_free_plan_message(
    features: &hot::db::features::Features,
    usage: Option<&AccountTaskUsage>,
) -> Option<String> {
    let usage = usage?;
    let cus_limit = features.compute_units_per_month();
    if cus_limit > 0 && usage.compute_units >= cus_limit {
        return Some(format!(
            "Monthly compute unit limit reached ({}/{}). Upgrade your plan for more compute.",
            usage.compute_units, cus_limit
        ));
    }
    let minutes_limit = i64::from(features.task_minutes_per_month());
    let minutes_used = usage.duration_ms / 60_000;
    if minutes_limit > 0 && minutes_used >= minutes_limit {
        return Some(format!(
            "Monthly task minutes exhausted ({}/{}). Upgrade your plan.",
            minutes_used, minutes_limit
        ));
    }
    None
}

/// Maximum time to spend on per-task post-execution cleanup (DB writes,
/// stream publishes, retry enqueue). When this fires we log + drop the rest
/// of the cleanup so a stuck DB pool can't pin the worker on a single task.
const POST_TASK_CLEANUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Per-DB-call timeout used inside cleanup helpers. A single hung query must
/// not be allowed to consume the entire `POST_TASK_CLEANUP_TIMEOUT` budget,
/// so we apply a tighter per-call ceiling.
const DB_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Timing data is diagnostic and must never materially delay task execution
/// or completion. Keep this much tighter than ordinary state transitions.
const TASK_TIMING_DB_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Terminal state is retried briefly before the queue lease is released. The
/// postcondition check in `process_task` still prevents ACK if every attempt
/// fails.
const TASK_COMPLETION_DB_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const TASK_COMPLETION_ATTEMPTS: usize = 3;

/// Maximum time to spend tearing down a container (Docker remove or Kata
/// shim/VM kill). After this we log and move on; the executor itself or the
/// background reaper is responsible for finishing the cleanup.
const CONTAINER_KILL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const CONTAINER_LOGS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Data-volume provisioning happens before the durable task claim, but still
/// holds queue/task leases and worker admission. Bound it well below the
/// lease TTL so a wedged mount helper defers the delivery instead of pinning
/// the worker indefinitely.
const DATA_VOLUME_CREATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Outer backstop for the multi-step Kata timeout cleanup.
/// `cleanup_after_timeout` sweeps every setup-retry container id and, for
/// each one, kills the task, deletes the task/container records, removes the
/// devmapper snapshot and IO FIFOs, and tears down CNI. Bounding that whole
/// sequence with the single-step `CONTAINER_KILL_TIMEOUT` can cancel it
/// mid-way — e.g. after DeleteContainer but before RemoveSnapshot/CNI
/// teardown — and a snapshot or netns that outlives its container record then
/// holds its resources until the next worker startup, where only the
/// snapshot and CNI sweeps (`KataExecutor::remove_unrecorded`)
/// can find it, since container recovery enumerates Container records
/// (`list_orphan_containers`). Size the envelope for the sum of the per-id sweeps
/// (`MAX_SETUP_ATTEMPTS` container ids plus the final CNI teardown) rather
/// than a single step. Per-step bounding *inside* `cleanup_orphan` (so one
/// wedged containerd call cannot starve the remaining steps) belongs to the
/// executor and is flagged for the kata cross-check.
const KATA_TIMEOUT_CLEANUP_ENVELOPE: std::time::Duration = std::time::Duration::from_secs(120);

/// Worker-side heartbeat interval (the background heartbeat task ticks every
/// 15s and bumps `last_heartbeat_at` on every task this worker owns).
/// Co-located here so the reaper threshold can be expressed as a multiple of
/// it without two constants drifting apart.
const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

/// Ceiling on one heartbeat write. Shorter than `HEARTBEAT_INTERVAL`, so a
/// call hung on a stalled database is abandoned before the next tick is due
/// instead of silently swallowing several of them.
const HEARTBEAT_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Pause before re-trying a heartbeat that failed or timed out. A worker
/// coming out of a database stall refreshes its rows within this long of the
/// database answering again, not a whole `HEARTBEAT_INTERVAL` later.
const HEARTBEAT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

/// A `running` task whose `last_heartbeat_at` is older than this is
/// considered a zombie (its owning worker is dead or hung). Set to
/// 4 × `HEARTBEAT_INTERVAL`: a live worker cut off from the database for up
/// to ~40s (one interval of age before the stall, plus the stall, plus
/// `HEARTBEAT_RETRY_DELAY`) is back under it before a reaper can act, and the
/// reaper's write re-checks staleness anyway
/// (`Task::fail_stale_running_with_retry`).
/// Must stay below `QUOTA_HEARTBEAT_FRESH_SECS` (`hot::db::task`).
const ZOMBIE_HEARTBEAT_STALE_SECS: i64 = 4 * HEARTBEAT_INTERVAL.as_secs() as i64;

/// How often the background reaper re-checks for zombie tasks. Running once
/// at startup is not enough: a previous worker's last heartbeat may have been
/// fresher than `ZOMBIE_HEARTBEAT_STALE_SECS` at startup time, in which case
/// the row is leaked forever without a periodic re-check.
const ZOMBIE_REAPER_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// How long container zombies wait for the box backend's first answer, so
/// that containers a previous worker left running are adopted rather than
/// failed and run again. A backend still silent after this is not coming back
/// soon: the reaper then fails and retries them as it does code tasks, rather
/// than leave them running, with their quota reserved, for as long as it is
/// down. Recovery removes a container whose task has ended since.
const CONTAINER_RECOVERY_REAP_GRACE: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Whether the zombie reaper may fail container tasks: once the startup
/// container recovery ran, or gave the box backend
/// [`CONTAINER_RECOVERY_REAP_GRACE`] to answer.
fn container_zombies_reapable(recovery_done: bool, waited: std::time::Duration) -> bool {
    recovery_done || waited >= CONTAINER_RECOVERY_REAP_GRACE
}

/// Bounded retry budget for the DB reads/writes that container adoption
/// depends on. Adoption runs at worker startup, often against a database
/// still riding out the same fault that killed the previous worker; a single
/// transient error must not leave a LIVE container unmanaged, because the
/// zombie reaper (startup pass + every `ZOMBIE_REAPER_INTERVAL`) would then
/// fail the still-running row and enqueue a duplicate run.
const ADOPTION_DB_ATTEMPTS: usize = 3;
const ADOPTION_DB_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(150);

/// How often a container whose task could not be loaded at startup is tried
/// for adoption again (`retry_deferred_adoptions`).
const DEFERRED_ADOPTION_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
/// How long such a container is kept running, unwatched, for a database that
/// does not answer. Long enough to outlast a failover or a restart of the
/// database. This worker's reaper spares the task meanwhile; once the limit
/// passes the container is stopped and the reaper takes the task.
const DEFERRED_ADOPTION_LIMIT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Maximum time a claimed code task will park waiting for a `code_semaphore`
/// permit before releasing its queue lease and deferring the message back to the
/// queue. The outer inflight cap is `max(code_max, container_max)`, so a burst of
/// code claims can exceed `code_max`; without this bound those extra claims would
/// hold their queue leases (and shared inflight slots) while parked, head-of-line
/// blocking container claims. Kept well under the task lease orphan-idle window so
/// we defer before any sibling can reclaim the message.
const CODE_SLOT_ACQUIRE_GRACE: std::time::Duration = std::time::Duration::from_secs(30);
const CONTAINER_SLOT_ACQUIRE_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

/// Maximum time a claimed code task will wait for a blocking-execution slot
/// (the cap on TOTAL live VM threads, including detached ones whose task
/// already timed out) before deferring the message back to the queue.
/// Sequential with `CODE_SLOT_ACQUIRE_GRACE`, so the worst-case park is 60s —
/// still well under the 120s task-lease TTL / orphan-idle floor.
const BLOCKING_SLOT_ACQUIRE_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

/// Upper bound on concurrently *live* VM executions, counting detached
/// `spawn_blocking` threads whose task already timed out. A timed-out code
/// task frees its `code_semaphore` permit immediately, so that cap alone
/// cannot stop admission while wedged VM threads accumulate toward the tokio
/// blocking-pool ceiling. Mirrors hot_worker's `worker.max-blocking-executions`
/// derivation: default 2× the code-task cap, floor = the cap itself (a
/// configured value below the cap would deadlock admission), clamped to the
/// largest legal semaphore size.
fn blocking_execution_capacity(code_max: usize, configured_max: i64) -> usize {
    let floor = code_max.max(1);
    let capacity = if configured_max < 0 {
        floor.saturating_mul(2)
    } else {
        usize::try_from(configured_max)
            .unwrap_or(usize::MAX)
            .max(floor)
    };
    capacity.min(Semaphore::MAX_PERMITS)
}

/// Kill and remove a container with a wall-clock ceiling. A wedged Kata shim
/// or hung Docker daemon can otherwise pin the worker indefinitely on
/// teardown, leaving orphan runtime processes to accumulate on the host.
async fn kill_and_remove_with_timeout(
    executor: &executor::BoxExecutor,
    container_id: &str,
    task_id: Option<&Uuid>,
) {
    if tokio::time::timeout(
        CONTAINER_KILL_TIMEOUT,
        executor.kill_and_remove(container_id),
    )
    .await
    .is_err()
    {
        tracing::error!(
            task_id = ?task_id,
            container_id = %container_id,
            backend = %executor.backend(),
            timeout_secs = CONTAINER_KILL_TIMEOUT.as_secs(),
            "kill_and_remove timed out — container may be leaked, will be cleaned up by orphan reaper"
        );
    }
}

async fn remove_container_with_timeout(
    executor: &executor::BoxExecutor,
    container_id: &str,
    task_id: &Uuid,
) {
    if tokio::time::timeout(
        CONTAINER_KILL_TIMEOUT,
        executor.remove_container(container_id),
    )
    .await
    .is_err()
    {
        tracing::error!(
            task_id = %task_id,
            container_id = %container_id,
            backend = %executor.backend(),
            timeout_secs = CONTAINER_KILL_TIMEOUT.as_secs(),
            "remove_container timed out — orphan reaper will retry cleanup"
        );
    }
}

/// Run best-effort cleanup behind a hard wall-clock ceiling. Cleanup talks to
/// the same runtime services that may have caused the execution timeout, so it
/// must never become an unbounded second wait after the primary deadline.
async fn bounded_cleanup<F>(deadline: std::time::Duration, cleanup: F) -> bool
where
    F: std::future::Future<Output = ()>,
{
    tokio::time::timeout(deadline, cleanup).await.is_ok()
}

async fn await_claimed_task_deadline<F>(
    deadline: tokio::time::Instant,
    setup: F,
) -> Result<F::Output, tokio::time::error::Elapsed>
where
    F: std::future::Future,
{
    tokio::time::timeout_at(deadline, setup).await
}

/// A code task's result, or `None` when the task timed out. The program can
/// have one of its waits cut off at the deadline, and end because of it, just
/// before the wait for its thread runs out. Either way the task timed out.
fn unless_timed_out<T>(result: Option<T>, deadline: Option<&RunDeadline>) -> Option<T> {
    let cut_off = deadline.and_then(RunDeadline::cut_off);
    result.filter(|_| cut_off != Some(CutOff::TimedOut))
}

/// Tokio polls the acquisition before the timer. Both can be ready by the
/// time the worker is scheduled again, so check the clock with the slot held.
async fn acquire_code_cpu_slot(
    slots: &hot::run_slots::RunSlots,
    deadline: tokio::time::Instant,
) -> Option<hot::run_slots::RunSlot> {
    tokio::time::timeout_at(deadline, slots.acquire())
        .await
        .ok()
        .filter(|_| tokio::time::Instant::now() < deadline)
}

async fn await_data_volume_create<F>(
    timeout: std::time::Duration,
    create: F,
) -> Result<F::Output, tokio::time::error::Elapsed>
where
    F: std::future::Future,
{
    tokio::time::timeout(timeout, create).await
}

/// Bounded data-volume cleanup. When `cleanup()` completes it defuses the
/// volume's `Drop` (no double-umount); when it times out the volume is handed
/// to a detached thread instead of being dropped here, because `Drop` re-runs
/// the same umount SYNCHRONOUSLY and a hung (D-state) umount would pin this
/// tokio worker thread forever — a handful of such tasks would stall the
/// whole worker.
async fn cleanup_data_volume_with_timeout(task_id: &Uuid, volume: data_volume::DataVolume) {
    if tokio::time::timeout(CONTAINER_KILL_TIMEOUT, volume.cleanup())
        .await
        .is_err()
    {
        tracing::error!(
            task_id = %task_id,
            mount_point = %volume.mount_point().display(),
            "data volume cleanup timed out — detaching the final unmount to a background thread; the mount and backing file may leak until it completes"
        );
        let _ = volume.drop_detached();
    }
}

/// Ensure a Linux hotbox binary is available for bind-mounting into Docker
/// containers. On non-Linux local development hosts, this cross-compiles
/// `hotbox` automatically when the binary is missing or stale.
#[cfg(not(target_os = "linux"))]
pub fn ensure_hotbox_binary() {
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        other => other,
    };

    if hot::resources::get_hotbox_path(arch).is_ok() {
        return;
    }

    let binary_name = format!("hotbox-linux-{arch}");
    let target_bin = std::path::PathBuf::from("target").join(&binary_name);
    let needs_build = if target_bin.exists() {
        let bin_mtime = std::fs::metadata(&target_bin)
            .and_then(|m| m.modified())
            .ok();
        let src_dir = std::path::Path::new("crates/hotbox/src");
        if let (true, Some(bin_mtime)) = (src_dir.exists(), bin_mtime) {
            walkdir_newest_mtime(src_dir)
                .map(|src_mtime| src_mtime > bin_mtime)
                .unwrap_or(false)
        } else {
            false
        }
    } else {
        true
    };

    if !needs_build {
        return;
    }

    let script = std::path::Path::new("scripts/build-hotbox.sh");
    if !script.exists() {
        if !target_bin.exists() {
            tracing::warn!(
                "hot.dev: No hotbox Linux binary found for container tasks. \
                 Run `scripts/build-hotbox.sh` to cross-compile."
            );
        }
        return;
    }

    tracing::info!("hot.dev: Building hotbox for linux/{}...", arch);
    match std::process::Command::new("bash").arg(script).status() {
        Ok(status) if status.success() => {
            tracing::info!("hot.dev: hotbox cross-compile complete");
        }
        Ok(status) => {
            tracing::warn!(
                "hot.dev: hotbox build script exited with status {}. \
                 Container tasks may not have access to the hotbox CLI.",
                status
            );
        }
        Err(e) => {
            tracing::warn!(
                "hot.dev: Failed to run hotbox build script: {}. \
                 Container tasks may not have access to the hotbox CLI.",
                e
            );
        }
    }
}

/// Linux task-worker hosts already execute Linux binaries directly or receive
/// hotbox from deployed resources.
#[cfg(target_os = "linux")]
pub fn ensure_hotbox_binary() {}

#[cfg(not(target_os = "linux"))]
fn walkdir_newest_mtime(dir: &std::path::Path) -> Option<std::time::SystemTime> {
    let mut newest: Option<std::time::SystemTime> = None;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let mtime = if path.is_dir() {
                walkdir_newest_mtime(&path)
            } else {
                std::fs::metadata(&path).and_then(|m| m.modified()).ok()
            };
            if let Some(t) = mtime {
                newest = Some(newest.map_or(t, |n: std::time::SystemTime| n.max(t)));
            }
        }
    }
    newest
}

/// Configuration for the task worker.
#[derive(Debug, Clone)]
pub struct TaskWorkerConfig {
    pub queue_type: QueueType,
    pub redis_uri: Option<String>,
    pub redis_cluster: bool,
    pub serialization: Serialization,
    pub max_concurrent: usize,
    pub container_backend: Backend,
    pub containerd_socket: Option<String>,
    /// Kata VMM selection: "qemu" (default, works on EC2) or "firecracker" (bare metal only).
    pub kata_vmm: Option<String>,
    pub worker_conf: Val,
    /// Max concurrent code tasks (high-throughput, low-resource). Default: 500.
    pub code_max_concurrent: usize,
    /// Total memory budget for containers (MB). Default: 8192.
    pub worker_memory_mb: u64,
    /// Total disk budget for containers (MB). Default: 51200.
    pub worker_disk_mb: u64,
    /// Base directory for data volume loop mounts.
    pub data_volume_base_dir: Option<String>,
    /// Default per-container memory (MB) when BoxConf omits it. Default: 512.
    pub box_default_memory_mb: Option<u64>,
    /// Default per-container disk (MB) when BoxConf omits it. Default: 5120.
    pub box_default_disk_mb: Option<u64>,
    /// Default per-container tmp size (MB) when BoxConf omits it. Default: 500.
    pub box_default_tmp_mb: Option<u64>,
    /// Default per-container timeout (secs) when BoxConf omits it. Default: 60.
    pub box_default_timeout_secs: Option<u64>,
    /// Default per-container CPU quota when BoxConf omits it. Default: 50000.
    pub box_default_cpu_quota: Option<u64>,
    /// Task queue name. Defaults to "hot:task".
    pub queue_name: Option<String>,
}

fn validate_task_fairness_conf(conf: &Val) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let capacity_fairness = conf.get_str_or_default("task.capacity-fairness", "none");
    if capacity_fairness != "none" {
        return Err(format!(
            "Unsupported task.capacity-fairness '{}'; only 'none' is implemented",
            capacity_fairness
        )
        .into());
    }

    Ok(())
}

/// Docker box guests use plain bridge networking, so they would connect directly,
/// past an egress proxy meant to be the only way out. With Hot Box off this
/// worker runs no guests (see `container_task_refusal`), and code tasks do use the proxy.
fn validate_egress_proxy_backend(
    backend: Backend,
    conf: &Val,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    validate_box_network_backend(backend, conf, hot::env::is_local_dev())
}

/// [`validate_egress_proxy_backend`] for a known environment. Docker box
/// guests apply none of the outbound rules either. Outside local development
/// that refuses to start; in local development, where Docker is the box
/// backend and a project's rules are usually written for its deployment, it
/// only warns, so `hot dev` keeps working with the project's own config.
fn validate_box_network_backend(
    backend: Backend,
    conf: &Val,
    local_dev: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let proxy = hot::outbound::egress_proxy_setting(conf)?;
    let box_enabled = hot::lang::hot::r#box::is_box_enabled_from_conf(conf);
    if backend == Backend::Docker && box_enabled {
        if proxy.is_some() {
            return Err(
                "network.egress-proxy is set, but box tasks on the Docker backend do not apply it \
                 and would connect directly. Set HOT_BOX_BACKEND=kata, turn Hot Box off with \
                 HOT_BOX_ENABLED=false, or unset network.egress-proxy"
                    .into(),
            );
        }
        let has_cidr_policy = !hot::outbound::conf_list(conf, "network.deny-cidrs").is_empty()
            || !hot::outbound::conf_list(conf, "network.allow-cidrs").is_empty();
        let unenforced = if has_cidr_policy {
            Some(
                "network.deny-cidrs / network.allow-cidrs are set, but box tasks on the Docker \
                 backend do not enforce guest egress CIDR policies. Set HOT_BOX_BACKEND=kata, \
                 turn Hot Box off with HOT_BOX_ENABLED=false, or clear the CIDR settings",
            )
        } else if conf.get_bool_or_default("engine.isolation", false) {
            Some(
                "engine.isolation is enabled, but box tasks on the Docker backend do not apply \
                 its public-only outbound policy: a guest can reach private, link-local and \
                 metadata addresses. Set HOT_BOX_BACKEND=kata or turn Hot Box off with \
                 HOT_BOX_ENABLED=false",
            )
        } else {
            None
        };
        match unenforced {
            Some(problem) if local_dev => {
                tracing::warn!("{problem}. Continuing because this is local development");
            }
            Some(problem) => return Err(problem.into()),
            None => {}
        }
    }

    Ok(())
}

fn validate_task_orphan_idle_ms(
    queue_type: QueueType,
    task_orphan_idle_ms: u64,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if queue_type != QueueType::Redis {
        return Ok(());
    }

    let lease_ttl_ms = task_lease::DEFAULT_LEASE_TTL.as_millis() as u64;
    if task_orphan_idle_ms < lease_ttl_ms {
        return Err(format!(
            "queue.task-orphan-idle-ms={} is lower than the Redis task lease TTL ({}ms). Set HOT_QUEUE_TASK_ORPHAN_IDLE_MS to at least {} so a crashed worker's queue message is not reclaimed before its task lease can expire.",
            task_orphan_idle_ms, lease_ttl_ms, lease_ttl_ms
        )
        .into());
    }

    Ok(())
}

/// Floor for the task delivery keepalive interval, so a tiny (test-sized)
/// orphan idle doesn't turn the keepalive into a busy loop on Redis.
const TASK_KEEPALIVE_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// How often a task delivery being processed has its pending entry touched:
/// a third of the orphan idle, so a live delivery gets two touches inside
/// every reclaim window and one failed touch doesn't expose it.
fn task_keepalive_interval(task_orphan_idle_ms: u64) -> std::time::Duration {
    std::time::Duration::from_millis(task_orphan_idle_ms / 3).max(TASK_KEEPALIVE_MIN_INTERVAL)
}

/// The touch loop of [`spawn_task_delivery_keepalive`]. Dropping it aborts
/// the loop, so it stops however processing ends.
struct TaskDeliveryKeepalive(tokio::task::JoinHandle<()>);

impl Drop for TaskDeliveryKeepalive {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Keep a Redis task delivery's pending entry from going idle while this
/// worker processes it. A task may run for hours, and the janitor reclaims an
/// entry idle for `queue.task-orphan-idle-ms`: the reclaimed copy is answered
/// "task is still running" and requeued every few seconds for the rest of the
/// run, and the ACK of the original then fails. The touch does not count as a
/// delivery. The task lease and the row's heartbeat still decide who owns the
/// task, so a touch that finds the entry reclaimed only stops the loop.
///
/// None for memory and SQLite queues, which have no pending entry to reclaim
/// this way (a SQLite lease renews itself while it is processed).
fn spawn_task_delivery_keepalive(
    lease: &hot::queue::ProcessingQueueLease<TaskRequest>,
    task_orphan_idle_ms: u64,
) -> Option<TaskDeliveryKeepalive> {
    let keepalive = match lease {
        hot::queue::ProcessingQueueLease::Memory(_)
        | hot::queue::ProcessingQueueLease::Sqlite(_) => return None,
        hot::queue::ProcessingQueueLease::Redis(lease) => lease.keepalive()?,
    };
    let interval = task_keepalive_interval(task_orphan_idle_ms);
    Some(TaskDeliveryKeepalive(tokio::spawn(async move {
        use hot::queue::streams::PendingTouch;
        // The entry's idle clock has run since Redis delivered it, so the
        // first touch is due an interval after that: a short task costs
        // Redis nothing.
        let mut delay = interval.saturating_sub(keepalive.delivered_at().elapsed());
        loop {
            tokio::time::sleep(delay).await;
            match keepalive.touch().await {
                Ok(PendingTouch::Touched) => delay = interval,
                Ok(PendingTouch::Reclaimed) => {
                    tracing::warn!(
                        msg_id = keepalive.msg_id(),
                        "Task delivery was reclaimed by another consumer while it was processed"
                    );
                    break;
                }
                Ok(PendingTouch::Trimmed) => {
                    tracing::warn!(
                        msg_id = keepalive.msg_id(),
                        "Task delivery was trimmed from the stream while it was processed"
                    );
                    break;
                }
                Ok(PendingTouch::Acked) => break,
                // Try again sooner, so one failed touch doesn't add a whole
                // interval to the gap between two that succeed.
                Err(error) => {
                    tracing::debug!(
                        msg_id = keepalive.msg_id(),
                        "Task delivery keepalive touch failed: {}",
                        error
                    );
                    delay = interval / 2;
                }
            }
        }
    })))
}

/// Backoff between failed claims on one task processor. A queue that refuses
/// the claim (Redis down, or read-only during a failover) would otherwise
/// spin the processor loop and log an error on every pass.
#[derive(Debug, Default)]
struct ClaimErrorBackoff {
    /// Failed claims since the last one that succeeded.
    failures: u32,
    last_logged: Option<std::time::Instant>,
}

impl ClaimErrorBackoff {
    const INITIAL: std::time::Duration = std::time::Duration::from_millis(250);
    const MAX: std::time::Duration = std::time::Duration::from_secs(5);
    const LOG_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

    /// Record a failed claim. Returns how long to wait before the next one,
    /// and whether to log this failure: the first of a streak is logged, then
    /// one every `LOG_EVERY`.
    fn failed(&mut self, now: std::time::Instant) -> (std::time::Duration, bool) {
        let delay = Self::INITIAL
            .saturating_mul(1 << self.failures.min(8))
            .min(Self::MAX);
        self.failures = self.failures.saturating_add(1);
        let log = self
            .last_logged
            .is_none_or(|at| now.saturating_duration_since(at) >= Self::LOG_EVERY);
        if log {
            self.last_logged = Some(now);
        }
        (delay, log)
    }

    /// A claim succeeded.
    fn reset(&mut self) {
        *self = Self::default();
    }
}

async fn reconcile_dead_lettered_tasks(
    db: &DatabasePool,
    publisher: &StreamPubSub,
    messages: &[RecoveredQueueMessage],
) -> usize {
    let mut failed = 0;
    for message in messages {
        let request = match message.decode::<TaskRequest>() {
            Ok(request) => request,
            Err(error) => {
                tracing::warn!(
                    "Could not decode dead-lettered task queue message: {}",
                    error
                );
                continue;
            }
        };
        if reconcile_dead_lettered_task_request(db, publisher, &request).await {
            failed += 1;
        }
    }
    failed
}

async fn reconcile_dead_lettered_task_request(
    db: &DatabasePool,
    publisher: &StreamPubSub,
    request: &TaskRequest,
) -> bool {
    settle_dead_lettered_task_request(
        db,
        publisher,
        request,
        "Task worker lease expired and the queue retry limit was exhausted",
        false,
    )
    .await
}

/// Fail the task of a queue message a processor just saw dead-lettered, if no
/// worker has claimed it. Its deliveries failed before the claim, and without
/// this the row stays queued: the reconciler would enqueue it again, to fail
/// the same way, for as long as the cause lasts. A running task is left to
/// the worker that claimed it, or to the zombie reaper when that worker is
/// gone, and a terminal one is already settled.
async fn fail_dead_lettered_queued_task(
    db: &DatabasePool,
    publisher: &StreamPubSub,
    message: &RecoveredQueueMessage,
) -> bool {
    let request = match message.decode::<TaskRequest>() {
        Ok(request) => request,
        Err(error) => {
            tracing::warn!(
                "Could not decode dead-lettered task queue message: {}",
                error
            );
            return false;
        }
    };
    fail_dead_lettered_queued_request(db, publisher, &request).await
}

/// [`fail_dead_lettered_queued_task`], for a request already decoded.
async fn fail_dead_lettered_queued_request(
    db: &DatabasePool,
    publisher: &StreamPubSub,
    request: &TaskRequest,
) -> bool {
    let failed = settle_dead_lettered_task_request(
        db,
        publisher,
        request,
        "Task was not started: every delivery of its queue message failed before a worker \
         could claim it, and the queue retry limit was exhausted",
        true,
    )
    .await;
    if failed {
        tracing::warn!(
            task_id = request.task_id,
            "Marked queued task failed after its queue message was dead-lettered"
        );
    }
    failed
}

/// Fail the task a dead-lettered queue message names, with `reason`, and
/// publish its completion. `only_if_queued` leaves a task some worker has
/// claimed alone: the write is conditional on the row still being queued.
async fn settle_dead_lettered_task_request(
    db: &DatabasePool,
    publisher: &StreamPubSub,
    request: &TaskRequest,
    reason: &str,
    only_if_queued: bool,
) -> bool {
    let failure = task_failure_json(reason, None);
    let Ok(task_id) = Uuid::parse_str(&request.task_id) else {
        tracing::warn!(
            task_id = request.task_id,
            "Dead-lettered task message has an invalid task ID"
        );
        return false;
    };
    let Ok(env_id) = Uuid::parse_str(&request.env_id) else {
        tracing::warn!(task_id = %task_id, env_id = request.env_id, "Dead-lettered task message has an invalid env ID");
        return false;
    };
    let Ok(stream_id) = Uuid::parse_str(&request.stream_id) else {
        tracing::warn!(task_id = %task_id, stream_id = request.stream_id, "Dead-lettered task message has an invalid stream ID");
        return false;
    };
    let task = match Task::get(db, &task_id).await {
        Ok(task) => task,
        Err(error) => {
            tracing::warn!(task_id = %task_id, "Cannot inspect dead-lettered task: {error}");
            return false;
        }
    };
    if task.env_id != env_id || task.stream_id != stream_id {
        tracing::warn!(task_id = %task_id, "Rejecting dead-lettered task with forged execution scope");
        return false;
    }
    // Never fail an actively heartbeating Running task — another worker (or
    // this one) owns it and is still executing it; leave genuinely stale
    // Running tasks to dead-letter reconciliation / the zombie reaper.
    if !only_if_queued && task.task_status_id == TaskStatus::Running.as_id() {
        let stale_cutoff =
            chrono::Utc::now() - chrono::Duration::seconds(ZOMBIE_HEARTBEAT_STALE_SECS);
        if task.last_heartbeat_at.is_some_and(|hb| hb > stale_cutoff) {
            tracing::warn!(
                task_id = %task_id,
                owner = ?task.worker_id,
                "Skipping dead-letter failure for actively heartbeating running task"
            );
            return false;
        }
    }
    let env = match Env::get_env_uncached(db, &task.env_id).await {
        Ok(env) => env,
        Err(_) => return false,
    };
    let scoped_db = db.with_scope(DatabaseScope::Environment {
        org_id: env.org_id,
        env_id: task.env_id,
    });
    let db = &scoped_db;
    if only_if_queued {
        // The guarded write decides; `complete_task_with_event` below then
        // finds its own failure in the row and only publishes it.
        match tokio::time::timeout(
            DB_CALL_TIMEOUT,
            Task::fail_if_queued(db, &task_id, Some(&failure)),
        )
        .await
        {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => {
                tracing::info!(task_id = %task_id, "Dead-lettered task is no longer queued; leaving it to its owner");
                return false;
            }
            Ok(Err(error)) => {
                tracing::warn!(task_id = %task_id, "Cannot fail dead-lettered queued task: {error}");
                return false;
            }
            Err(_) => {
                tracing::warn!(task_id = %task_id, "Timed out failing dead-lettered queued task");
                return false;
            }
        }
    }
    let duration_override = (task.task_status_id == TaskStatus::Queued.as_id()).then_some(0);
    if !complete_task_with_event(
        db,
        publisher,
        &task_id,
        env_id,
        stream_id,
        &task.function_name,
        &task.task_type,
        TaskStatus::Failed,
        Some(&failure),
        duration_override,
        None,
    )
    .await
    {
        return false;
    }
    publish_task_alert(
        db,
        Some(env.org_id),
        env_id,
        &task_id,
        "task:failed",
        &failure,
    )
    .await;
    true
}

const CONTAINER_SCRIPT_PRELUDE: &str = "#!/bin/sh\nset -e\nmkdir -p /data\n";
const CONTAINER_SHELL_FLAGS: &str = "-ec";

/// Run the task worker.
pub async fn run(config: TaskWorkerConfig) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    run_with_stream_pubsub(config, None).await
}

/// Run the task worker, optionally reusing a caller-provided [`StreamPubSub`]
/// (used by `hot dev` in memory/SQLite mode so in-process services share the
/// same pub/sub hub for SSE events and `::hot::task/await` wakeups).
pub async fn run_with_stream_pubsub(
    config: TaskWorkerConfig,
    stream_pubsub: Option<Arc<StreamPubSub>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    validate_task_fairness_conf(&config.worker_conf)?;
    validate_egress_proxy_backend(config.container_backend, &config.worker_conf)?;
    guest_network::configure(guest_network::GuestNetworkPolicy::from_conf(
        &config.worker_conf,
    )?);
    let queue_metrics_enabled = config
        .worker_conf
        .get_bool_or_default("queue.metrics-enabled", true);
    let queue_wait_target_p99_ms = config
        .worker_conf
        .get_int_or_default("queue.wait-target-p99-ms", 1_000)
        .max(1) as u64;
    hot::queue::set_metrics_enabled(queue_metrics_enabled);
    hot::queue::set_wait_target_p99_ms(queue_wait_target_p99_ms);
    tracing::info!(
        "hot_task_worker queue metrics configured (metrics_enabled={}, wait_target_p99_ms={})",
        queue_metrics_enabled,
        queue_wait_target_p99_ms,
    );

    let requested_code_max = config.code_max_concurrent.max(1);
    let code_budget =
        hot::runtime_budget::derive_task_code_concurrency(&config.worker_conf, requested_code_max);
    let code_max = code_budget.resolved;
    let worker_mem = config.worker_memory_mb.max(256);
    let worker_disk = config.worker_disk_mb.max(1024);

    let box_defaults = box_limits::BoxDefaults {
        memory_mb: config.box_default_memory_mb,
        disk_size_mb: config.box_default_disk_mb,
        tmp_size_mb: config.box_default_tmp_mb,
        timeout_secs: config.box_default_timeout_secs,
        cpu_quota: config.box_default_cpu_quota,
    };
    let box_defaults = Arc::new(box_defaults);
    let default_container_memory_mb = box_defaults
        .memory_mb
        .unwrap_or(box_limits::BoxLimits::DEFAULT_MEMORY_MB);
    let default_container_disk_mb = box_defaults
        .disk_size_mb
        .unwrap_or(box_limits::BoxLimits::DEFAULT_DISK_SIZE_MB);
    let default_container_tmp_mb = box_defaults
        .tmp_size_mb
        .unwrap_or(box_limits::BoxLimits::DEFAULT_TMP_SIZE_MB);
    let container_budget = hot::runtime_budget::derive_task_container_concurrency(
        &config.worker_conf,
        config.max_concurrent,
        worker_mem,
        worker_disk,
        default_container_memory_mb,
        default_container_disk_mb,
        default_container_tmp_mb,
        config.container_backend.to_string(),
    );
    let container_max = container_budget.resolved;
    // A running task occupies its processor for its entire lifetime. Give
    // both execution pools enough processors to use their own slots.
    let queue_claim_max = blocking_execution_capacity(
        code_max,
        config
            .worker_conf
            .get_int_or_default("worker.max-blocking-executions", -1),
    ) + container_max;
    let shutdown_container_timeout_secs = config
        .worker_conf
        .get_int_or_default("task.shutdown-container-timeout-seconds", 30)
        .max(1) as u64;

    tracing::info!(
        "Starting hot_task_worker (code_max_concurrent={} requested={} cpu_limit={} memory_limit={:?} memory_limit_mb={:?}, container_max_concurrent={} requested={} explicit={} memory_limit={} disk_limit={} resource_budget={}MB mem / {}MB disk recovery_reserved_slots={} backend={}, shutdown_container_timeout={}s, box_defaults={}MB mem / {}MB disk)",
        code_max,
        code_budget.requested,
        code_budget.cpu_limit,
        code_budget.memory_limit,
        code_budget.memory_limit_mb,
        container_max,
        container_budget.requested,
        container_budget.explicit,
        container_budget.memory_limit,
        container_budget.disk_limit,
        container_budget.memory_budget_mb,
        container_budget.disk_budget_mb,
        container_budget.recovery_reserved_slots,
        container_budget.backend,
        shutdown_container_timeout_secs,
        default_container_memory_mb,
        default_container_disk_mb,
    );

    let queue_name = config
        .queue_name
        .clone()
        .unwrap_or_else(|| "hot:task".to_string());
    // Stable consumer-name prefix (host + pid) so XINFO CONSUMERS doesn't
    // grow unbounded across restarts of the same logical task worker. Each
    // processor adds a stable slot suffix.
    let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "host".to_string());
    let pid = std::process::id();
    let processor_consumer_prefix = format!("{}-{}-task", host, pid);
    let admin_task_consumer_name = format!("{}-0", processor_consumer_prefix);
    // Tasks legitimately run for hours (and we cap at ~7 days) so 24h is the
    // window beyond which any backlog entry is almost certainly stale —
    // either the run was already cancelled, the user moved on, or the task
    // would now race with whatever new state replaced it. See
    // `RedisStreamQueue::with_startup_window` for full semantics.
    let task_startup_window = std::time::Duration::from_secs(24 * 60 * 60);
    let task_orphan_idle_ms = config
        .worker_conf
        .get_int_or_default("queue.task-orphan-idle-ms", 120_000)
        .max(1) as u64;
    validate_task_orphan_idle_ms(config.queue_type, task_orphan_idle_ms)?;

    let task_queue = ProcessingQueue::<TaskRequest>::new_with_cluster(
        config.queue_type,
        queue_name,
        config.redis_uri.clone(),
        config.redis_cluster,
        config.serialization,
    )?
    // Admin/recovery paths XAUTOCLAIM into processor 0's real consumer so
    // reclaimed PEL entries are drained by a live processor.
    .with_consumer_name(admin_task_consumer_name.clone())
    .with_read_batch_size(queue_claim_max)
    .with_orphan_idle_ms(task_orphan_idle_ms)
    .with_startup_window(task_startup_window)
    // The box waker, reconciler, reaper and janitor use the claimer's handle.
    .with_dedicated_blocking_reads();

    // Verify queue connectivity with a quick health check. Mirrors hot_worker's
    // pre-startup ping — fails fast on misconfigured Redis URI / TLS / cluster
    // settings instead of letting later operations time out one by one.
    match config.queue_type {
        QueueType::Memory => {
            tracing::debug!("Task worker using in-memory queue (no connectivity check needed)");
        }
        QueueType::Sqlite | QueueType::Redis => match task_queue.is_empty().await {
            Ok(_) => {
                tracing::debug!(
                    "Task worker successfully connected to {} queue",
                    config.queue_type
                );
            }
            Err(e) => {
                tracing::error!(
                    "Task worker failed to connect to {} queue: {}",
                    config.queue_type,
                    e
                );
                return Err(format!(
                    "{} queue connectivity check failed: {}",
                    config.queue_type, e
                )
                .into());
            }
        },
    }

    // Recover orphaned items from previous crashes. Mirrors hot_worker's
    // recovery path: 30s timeout to bound startup latency on slow Redis,
    // and shutdown_signal cancellation so Ctrl-C / SIGTERM during recovery
    // doesn't have to wait the full timeout.
    let recovery_timeout = std::time::Duration::from_secs(30);
    let recovery_result = tokio::select! {
        result = tokio::time::timeout(
            recovery_timeout,
            task_queue.recover_orphaned_items_with_data(),
        ) => result,
        _ = hot::signal::shutdown_signal() => {
            tracing::info!("Task worker received shutdown signal during orphaned item recovery");
            return Ok(());
        }
    };
    let startup_orphan_recovery = match recovery_result {
        Ok(Ok(recovery)) if recovery.total_count() > 0 => {
            if recovery.requeued_count > 0 {
                tracing::info!(
                    "Task worker recovered {} orphaned item(s) — these will be reprocessed",
                    recovery.requeued_count
                );
            }
            if !recovery.dead_lettered_messages.is_empty() {
                tracing::warn!(
                    "Task worker moved {} expired orphaned item(s) to the dead-letter queue",
                    recovery.dead_lettered_messages.len()
                );
            }
            recovery
        }
        Ok(Ok(recovery)) => {
            tracing::debug!("Task worker no orphaned items found");
            recovery
        }
        Ok(Err(e)) => {
            tracing::warn!(
                "Task worker failed to recover orphaned items: {} (continuing)",
                e
            );
            OrphanRecovery::default()
        }
        Err(_) => {
            tracing::warn!(
                "Task worker orphaned item recovery timed out after {}s (continuing)",
                recovery_timeout.as_secs()
            );
            OrphanRecovery::default()
        }
    };

    // In local dev, purge messages older than 1 hour before the rest of
    // startup. Old messages from previous local sessions cause a "catch-up
    // flood" that bogs down the worker — they're not useful in local dev.
    // This purges both pending PEL entries and undelivered stream entries.
    // Mirrors hot_worker's local-dev pre-startup purge.
    if hot::env::is_local_dev() {
        const LOCAL_DEV_MAX_AGE_MS: u64 = 60 * 60 * 1000; // 1h
        if let Err(e) = task_queue.purge_old_pending(LOCAL_DEV_MAX_AGE_MS).await {
            tracing::warn!(
                "Task worker failed to purge old pending messages: {} (continuing)",
                e
            );
        }
    }

    // Skip past any backlog older than the startup window before workers spawn.
    // Critical for task workers coming back from a long outage — without this,
    // they'd happily start draining multi-day-old tasks that nobody is waiting
    // on anymore. Best-effort: failures and timeouts are logged but don't block
    // startup. Wrapped in shutdown_signal cancellation for parity with
    // hot_worker.
    let ff_timeout = std::time::Duration::from_secs(10);
    let ff_result = tokio::select! {
        result = tokio::time::timeout(ff_timeout, task_queue.fast_forward_if_stale()) => result,
        _ = hot::signal::shutdown_signal() => {
            tracing::info!("Task worker received shutdown signal during fast-forward");
            return Ok(());
        }
    };
    match ff_result {
        Ok(Ok(skipped)) if skipped > 0 => {
            tracing::info!(
                "Task queue fast-forwarded past {} stale entr{} (window: {}s)",
                skipped,
                if skipped == 1 { "y" } else { "ies" },
                task_startup_window.as_secs()
            );
        }
        Ok(Ok(_)) => {
            tracing::debug!("Task queue consumer group within startup window (no fast-forward)");
        }
        Ok(Err(e)) => {
            tracing::warn!("Task queue fast-forward failed: {} (continuing)", e);
        }
        Err(_) => {
            tracing::warn!(
                "Task queue fast-forward timed out after {}s (continuing)",
                ff_timeout.as_secs()
            );
        }
    }

    // Purge stuck PEL entries older than the startup window. Complement to
    // fast-forward: fast-forward advances the *read cursor* past undelivered
    // backlog, while purge_old_pending ACKs *delivered-but-stuck* PEL entries
    // that no fast-forward can touch. This handles stale consumers that keep
    // delivered entries in PEL without making progress.
    let purge_timeout = std::time::Duration::from_secs(30);
    let purge_result = tokio::select! {
        result = tokio::time::timeout(
            purge_timeout,
            task_queue.purge_old_pending(task_startup_window.as_millis() as u64),
        ) => result,
        _ = hot::signal::shutdown_signal() => {
            tracing::info!("Task worker received shutdown signal during PEL purge");
            return Ok(());
        }
    };
    match purge_result {
        Ok(Ok(purged)) if purged > 0 => {
            tracing::info!(
                "Task queue purged {} stuck PEL entr{} (window: {}s)",
                purged,
                if purged == 1 { "y" } else { "ies" },
                task_startup_window.as_secs()
            );
        }
        Ok(Ok(_)) => {
            tracing::debug!("Task queue had no stuck PEL entries to purge");
        }
        Ok(Err(e)) => {
            tracing::warn!("Task queue purge_old_pending failed: {} (continuing)", e);
        }
        Err(_) => {
            tracing::warn!(
                "Task queue purge_old_pending timed out after {}s (continuing)",
                purge_timeout.as_secs()
            );
        }
    }

    // Clean up stale consumers and trim old stream entries. Mirrors
    // hot_worker's startup cleanup pass — without this on the task_worker
    // path, the {hot:task} stream's consumer list and entry retention only
    // get maintained when hot_worker is also alive on the same Redis.
    {
        use hot::queue::StreamCleanup;
        let cleanup_timeout = std::time::Duration::from_secs(30);
        let cleanup_result = tokio::select! {
            result = tokio::time::timeout(cleanup_timeout, task_queue.cleanup_streams()) => result,
            _ = hot::signal::shutdown_signal() => {
                tracing::info!("Task worker received shutdown signal during stream cleanup");
                return Ok(());
            }
        };
        match cleanup_result {
            Ok(Ok((consumers, trimmed))) => {
                if consumers > 0 || trimmed > 0 {
                    tracing::info!(
                        "Task queue stream cleanup: removed {} stale consumers, trimmed {} entries",
                        consumers,
                        trimmed
                    );
                }
            }
            Ok(Err(e)) => {
                tracing::warn!("Task queue stream cleanup failed: {} (continuing)", e);
            }
            Err(_) => {
                tracing::warn!(
                    "Task queue stream cleanup timed out after {}s (continuing)",
                    cleanup_timeout.as_secs()
                );
            }
        }
    }

    let db = db::create_db_pool(&config.worker_conf).await?;
    let db = Arc::new(db.with_scope(DatabaseScope::Maintenance {
        operation: MaintenanceOperation::Queue,
        org_id: None,
    }));

    // Initialize global alert queue so publish_alert() can enqueue delivery messages
    let alert_queue = ProcessingQueue::<hot::data::msg::Message>::new_with_cluster(
        config.queue_type,
        "hot:alert".to_string(),
        config.redis_uri.clone(),
        config.redis_cluster,
        config.serialization,
    )?;
    hot::notification_queue::init_alert_queue(Arc::new(alert_queue));

    let stream_publisher = match stream_pubsub {
        Some(pubsub) => pubsub,
        None => {
            let pubsub_type = match config.queue_type {
                QueueType::Memory | QueueType::Sqlite => hot::stream::StreamPubSubType::Memory,
                QueueType::Redis => hot::stream::StreamPubSubType::Redis,
            };
            Arc::new(StreamPubSub::new(
                pubsub_type,
                config.redis_uri.clone(),
                config.redis_cluster,
            )?)
        }
    };

    if !startup_orphan_recovery.dead_lettered_messages.is_empty() {
        let failed = reconcile_dead_lettered_tasks(
            &db,
            &stream_publisher,
            &startup_orphan_recovery.dead_lettered_messages,
        )
        .await;
        if failed > 0 {
            tracing::warn!(
                "Task worker marked {} task(s) failed after queue retry exhaustion",
                failed
            );
        }
    }

    let bytecode_cache = Arc::new(BytecodeCache::default_location());

    // Split concurrency: task-count caps plus memory/disk admission for containers.
    // Total live VM executions, including detached spawn_blocking threads
    // from timed-out tasks. Each execution's owned permit rides inside its
    // blocking closure, so a wedged thread keeps consuming capacity until it
    // actually exits instead of admission continuing at full rate while
    // leaked threads pile up to the tokio blocking-pool cap.
    let configured_max_blocking = config
        .worker_conf
        .get_int_or_default("worker.max-blocking-executions", -1);
    let max_blocking_executions = blocking_execution_capacity(code_max, configured_max_blocking);
    let code_cpu_slots = code_budget.cpu_limit.min(code_max).max(1);
    let code_semaphore = Arc::new(hot::run_slots::RunSlots::new(code_cpu_slots));
    let code_max_slots = Arc::new(Semaphore::new(code_max));
    let blocking_execution_slots = Arc::new(Semaphore::new(max_blocking_executions));
    hot::execution_watchdog::tasks().configure(max_blocking_executions);
    tracing::info!(
        max_blocking_executions,
        configured_max = configured_max_blocking,
        code_max,
        code_cpu_slots,
        "Task worker blocking-execution ceiling configured"
    );
    let container_semaphore = Arc::new(Semaphore::new(container_max));
    let container_budget = resource_budget::ResourceBudget::new(
        container_budget.memory_budget_mb,
        container_budget.disk_budget_mb,
    );

    // A backend that does not answer leaves box tasks waiting in the queue, not
    // the worker stopped: code tasks need no box, and the worker tries again
    // later.
    let connect_boxes = {
        let backend = config.container_backend;
        let containerd_socket = config.containerd_socket.clone();
        let kata_vmm = config.kata_vmm.clone();
        move || {
            let containerd_socket = containerd_socket.clone();
            let kata_vmm = kata_vmm.clone();
            async move {
                executor::BoxExecutor::new(
                    backend,
                    container_max,
                    shutdown_container_timeout_secs,
                    containerd_socket.as_deref(),
                    kata_vmm.as_deref(),
                )
                .await
            }
        }
    };
    let boxes = match connect_boxes().await {
        Ok(executor) => Arc::new(BoxRuntime::ready(config.container_backend, executor)),
        Err(error) => {
            let boxes = BoxRuntime::pending(config.container_backend);
            tracing::error!(
                backend = %config.container_backend,
                %error,
                retry_secs = BOX_BACKEND_RETRY.as_secs(),
                "{}; box tasks wait in the queue until it answers, and code tasks run",
                boxes.unavailable()
            );
            Arc::new(boxes)
        }
    };

    // Each box's /data is a loop mount under this directory, whose path Kata's
    // shim resolves in the host's mounts. A task worker in a container needs
    // the directory at this same path on the host. One that shares the host's
    // PID namespace mounts in the host's mount namespace, so the host sees the
    // mounts on a plain bind too (`data_volume::mount_command`); any other
    // needs shared propagation on the bind, or the host sees an empty
    // directory and the box's writes bypass its size limit. The directory
    // belongs on a disk: on tmpfs the volumes' files are memory. The default
    // suits a worker running on the host itself.
    let data_vol_base = config
        .data_volume_base_dir
        .clone()
        .unwrap_or_else(|| "/tmp/hot-data-volumes".to_string());
    let data_vol_base = Arc::new(std::path::PathBuf::from(data_vol_base));

    let execution_services = Arc::new(
        TaskExecutionServices::new_with_code_slots(
            Arc::clone(&db),
            &config.worker_conf,
            Some(Arc::clone(&code_max_slots)),
        )
        .await,
    );

    let event_publisher: Option<Arc<dyn EventPublisher>> =
        create_event_publisher(&config, &db, execution_services.blob_store_for(&db).await)?;

    let usage_stats_cache: UsageStatsCache = Arc::new(Mutex::new(HashMap::new()));

    // Unique worker identity for heartbeat ownership
    let worker_id = format!("tw-{}", Uuid::now_v7());
    tracing::debug!("Worker ID: {}", worker_id);

    // Cross-pod task lease provider. Backed by Redis `SET NX PX` with a
    // background heartbeat per active lease. Provides mutual exclusion on
    // `task_id` across multiple worker pods, closing the structural
    // cross-worker race where `XAUTOCLAIM` redelivers a long-running
    // task's PEL entry to a sibling while the original worker is still
    // processing it. See `task_lease.rs` module docs for the full
    // rationale and failure-mode analysis.
    //
    // Memory-mode workers get a no-op lease — `MemQueue`'s atomic
    // single-delivery semantics already guarantee no in-process
    // duplication, and there is no other process to race with.
    let task_lease: Arc<dyn task_lease::TaskLease> = match config.queue_type {
        // SQLite queue leases are ownership-guarded and renewed by the queue
        // backend, so they provide the same local mutual exclusion here.
        QueueType::Memory | QueueType::Sqlite => Arc::new(task_lease::NoopTaskLease),
        QueueType::Redis => {
            let uri = config
                .redis_uri
                .clone()
                .unwrap_or_else(|| "redis://127.0.0.1/".to_string());
            match task_lease::RedisTaskLease::from_uri(
                &uri,
                config.redis_cluster,
                worker_id.clone(),
            ) {
                Ok(l) => {
                    tracing::debug!(
                        worker_id = %worker_id,
                        ttl_secs = task_lease::DEFAULT_LEASE_TTL.as_secs(),
                        "Cross-pod task lease enabled (Redis-backed)"
                    );
                    Arc::new(l)
                }
                Err(e) => {
                    tracing::error!(
                        error = %e,
                        "Failed to construct Redis task lease; refusing to start because cross-pod task dedup would be disabled"
                    );
                    return Err(format!("Redis task lease initialization failed: {}", e).into());
                }
            }
        }
    };

    // Shutdown coordinator - 30s by default, followed by cancel + infra-retry
    // re-enqueue + DELCONSUMER. End-to-end fits comfortably within ECS 120s
    // stopTimeout. See `shutdown.rs` module docs for the full timeline.
    let shutdown_drain_secs = config
        .worker_conf
        .get_int_or_default(
            "task.shutdown-drain-seconds",
            shutdown::DEFAULT_CODE_DRAIN_SECS as i64,
        )
        .max(1) as u64;
    let coordinator = Arc::new(shutdown::TaskShutdownCoordinator::with_drain_secs(
        shutdown_drain_secs,
    ));

    // Reap orphaned Kata shims/QEMU VMs from a previously killed worker so
    // they don't keep eating host memory and OOM us in turn. Safe even when
    // the backend isn't Kata: it scans /proc and only acts on processes
    // matching a small allowlist (containerd-shim-kata-v2, qemu-system-*).
    orphan_reaper::reap_orphan_kata_processes().await;

    let task_queue_arc = Arc::new(task_queue);
    // Only Redis can end a message's backoff early. Started before anything
    // below settles boxes a previous worker left.
    let box_waker = matches!(task_queue_arc.as_ref(), ProcessingQueue::Redis(_)).then(|| {
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let waker = tokio::spawn(wake_waiting_boxes(
            Arc::clone(&db),
            Arc::clone(&task_queue_arc),
            Arc::clone(&box_defaults),
            BOX_ROOM.subscribe(),
            stopped,
        ));
        (stop, waker)
    });

    // Settle cancelled executions, adopt orphaned containers from a previous
    // worker (or clean them up), and only then clean up stale data volumes
    // that are not mounted by any adopted container. Without a box executor
    // yet, this runs once the backend answers. Gate container zombie reaping
    // on initial recovery completing so a briefly unavailable daemon cannot
    // cause `reap_zombie_tasks` to fail live containers before adoption runs
    // (see `container_zombies_reapable` for how long that gate holds).
    let container_recovery_wait_started = std::time::Instant::now();
    let initial_container_recovery_done = Arc::new(AtomicBool::new(
        !hot::lang::hot::r#box::is_box_enabled_from_conf(&config.worker_conf),
    ));
    match boxes.executor() {
        Some(executor) => {
            recover_containers(
                &executor,
                &db,
                &stream_publisher,
                &task_queue_arc,
                &coordinator,
                &worker_id,
                &data_vol_base,
            )
            .await;
            initial_container_recovery_done.store(true, Ordering::Release);
        }
        None => {
            let boxes = Arc::clone(&boxes);
            let db = Arc::clone(&db);
            let stream_publisher = Arc::clone(&stream_publisher);
            let task_queue = Arc::clone(&task_queue_arc);
            let coordinator = Arc::clone(&coordinator);
            let recovery_coordinator = Arc::clone(&coordinator);
            let worker_id = worker_id.clone();
            let recovery_data_vol_base = data_vol_base.clone();
            let recovery_done = Arc::clone(&initial_container_recovery_done);
            tokio::spawn(async move {
                connect_box_backend(
                    &boxes,
                    &coordinator,
                    BOX_BACKEND_RETRY,
                    connect_boxes,
                    |executor| async move {
                        recover_containers(
                            &executor,
                            &db,
                            &stream_publisher,
                            &task_queue,
                            &recovery_coordinator,
                            &worker_id,
                            &recovery_data_vol_base,
                        )
                        .await;
                        recovery_done.store(true, Ordering::Release);
                    },
                )
                .await;
            });
        }
    }

    // Reap zombie tasks (code tasks with stale heartbeat, or container tasks with no container).
    // Runs after adoption so coordinator-registered adopted tasks are skipped
    // even when their ownership repair is still pending.
    reap_zombie_tasks(
        &db,
        &stream_publisher,
        &task_queue_arc,
        &coordinator,
        container_zombies_reapable(
            initial_container_recovery_done.load(Ordering::Acquire),
            container_recovery_wait_started.elapsed(),
        ),
    )
    .await;

    let reconcile_after_secs = config
        .worker_conf
        .get_int_or_default("task.reconcile-queued-after-seconds", 60)
        .max(1) as u64;
    let reconcile_interval_secs = config
        .worker_conf
        .get_int_or_default("task.reconcile-interval-seconds", 30)
        .max(1) as u64;
    reconcile_queued_tasks(
        &db,
        &task_queue_arc,
        reconcile_after_secs,
        reconcile_interval_secs,
    )
    .await;

    {
        let reconciler_db = Arc::clone(&db);
        let reconciler_queue = Arc::clone(&task_queue_arc);
        let reconciler_coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            let mut interval =
                tokio::time::interval(std::time::Duration::from_secs(reconcile_interval_secs));
            interval.tick().await; // first tick is immediate; startup reconcile already ran
            loop {
                interval.tick().await;
                if reconciler_coordinator.is_shutting_down() {
                    break;
                }
                reconcile_queued_tasks(
                    &reconciler_db,
                    &reconciler_queue,
                    reconcile_after_secs,
                    reconcile_interval_secs,
                )
                .await;
            }
        });
    }

    // Background zombie reaper: re-runs the same query every
    // `ZOMBIE_REAPER_INTERVAL`. Without this, the only opportunity to fail
    // a stale `running` row is during worker startup; if a previous worker's
    // last heartbeat was fresher than `ZOMBIE_HEARTBEAT_STALE_SECS` at the
    // moment startup fired, the row remains stuck and the org's
    // box-concurrency quota does not recover.
    {
        let reaper_db = Arc::clone(&db);
        let reaper_pub = Arc::clone(&stream_publisher);
        let reaper_queue = Arc::clone(&task_queue_arc);
        let reaper_coordinator = Arc::clone(&coordinator);
        let reaper_boxes = Arc::clone(&boxes);
        let reaper_worker_id = worker_id.clone();
        let reaper_recovery_done = Arc::clone(&initial_container_recovery_done);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(ZOMBIE_REAPER_INTERVAL);
            interval.tick().await; // first tick is immediate; we already reaped at startup
            loop {
                interval.tick().await;
                if reaper_coordinator.is_shutting_down() {
                    break;
                }
                reap_zombie_tasks(
                    &reaper_db,
                    &reaper_pub,
                    &reaper_queue,
                    &reaper_coordinator,
                    container_zombies_reapable(
                        reaper_recovery_done.load(Ordering::Acquire),
                        container_recovery_wait_started.elapsed(),
                    ),
                )
                .await;
                if let Some(executor) = reaper_boxes.executor() {
                    cancellation_quota::reap(
                        &reaper_db,
                        &executor,
                        &reaper_coordinator,
                        &reaper_worker_id,
                    )
                    .await;
                }
            }
        });
    }

    // Remove extracted bundles no deployment needs, at startup and then
    // periodically. Each redeploy adds one, and a long-lived worker would
    // otherwise fill the disk with them.
    // Starts after adoption, whose containers hold their leases by now.
    {
        let eviction_db = Arc::clone(&db);
        let eviction_cache = Arc::clone(&bytecode_cache);
        let eviction_coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(hot::bundle_extractions::EVICTION_INTERVAL);
            loop {
                ticks.tick().await;
                if eviction_coordinator.is_shutting_down() {
                    break;
                }
                let cache = Arc::clone(&eviction_cache);
                BUNDLE_EXTRACTIONS
                    .sweep(&eviction_db, move |build_id| {
                        forget_evicted_bundle(&cache, build_id);
                    })
                    .await;
            }
        });
    }

    // Background heartbeat: bump last_heartbeat_at on every task owned by
    // this worker, every `HEARTBEAT_INTERVAL`. The reaper threshold
    // (`ZOMBIE_HEARTBEAT_STALE_SECS`) is sized as a small multiple of this.
    let hb_db = Arc::clone(&db);
    let hb_worker_id = worker_id.clone();
    let heartbeat_handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await; // first tick is immediate, skip it
        loop {
            interval.tick().await;
            // Draining tasks still belong to this worker. Keep their leases
            // alive until shutdown has finalized them and aborts this handle.
            //
            // Each write is bounded, and a failed one is retried shortly
            // instead of at the next tick: after a database stall the rows
            // must be fresh again before a reaper pass sees them.
            loop {
                match tokio::time::timeout(
                    HEARTBEAT_CALL_TIMEOUT,
                    Task::heartbeat(&hb_db, &hb_worker_id),
                )
                .await
                {
                    Ok(Ok(count)) => {
                        if count > 0 {
                            tracing::debug!("Heartbeat updated for {} task(s)", count);
                        }
                        break;
                    }
                    Ok(Err(e)) => {
                        tracing::warn!("Heartbeat update failed: {}", e);
                    }
                    Err(_) => {
                        tracing::warn!(
                            timeout_secs = HEARTBEAT_CALL_TIMEOUT.as_secs(),
                            "Heartbeat update timed out"
                        );
                    }
                }
                tokio::time::sleep(HEARTBEAT_RETRY_DELAY).await;
            }
        }
    });

    // `task.status-path`: this worker's slots in use, for the self-host
    // agent, which scales task hosts on them and retires idle ones.
    let status_file = config
        .worker_conf
        .get_str_or_default("task.status-path", "");
    if !status_file.is_empty() {
        let path = std::path::PathBuf::from(status_file);
        let code = Arc::clone(&code_max_slots);
        let containers = Arc::clone(&container_semaphore);
        let memory = Arc::clone(&container_budget);
        let status_coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
            loop {
                interval.tick().await;
                if status_coordinator.is_shutting_down() {
                    break;
                }
                let status = slot_status::SlotStatus {
                    code_slots: code_max,
                    code_busy: code_max.saturating_sub(code.available_permits()),
                    container_slots: container_max,
                    container_busy: container_max.saturating_sub(containers.available_permits()),
                    memory_mb: memory.total_memory_mb(),
                    memory_used_mb: memory
                        .total_memory_mb()
                        .saturating_sub(memory.available_memory_mb()),
                    last_task_at: TASK_ACTIVITY.last_task_at(),
                };
                if let Err(error) = slot_status::write_async(&path, &status).await {
                    tracing::warn!(%error, path = %path.display(), "Could not write the task status file");
                }
            }
        });
    }

    // Periodic janitor for {hot:task}: every tick, run XAUTOCLAIM to reclaim
    // orphaned PEL entries from dead consumers; every CLEANUP_EVERY_N_TICKS,
    // also run cleanup_streams to reap stale consumers and trim old entries.
    // Mirrors the per-process janitor in hot_worker (server.rs). Without
    // this on the task_worker path, {hot:task} maintenance only happens when
    // hot_worker is also alive on the same Redis.
    //
    // Tick = 60s (aligned with ORPHAN_IDLE_MS so we don't poll inside a
    // guaranteed-empty window). Cleanup runs every 5 ticks (5min); see the
    // matching hot_worker rationale comment for details.
    if matches!(config.queue_type, QueueType::Redis) {
        use hot::queue::StreamCleanup;
        let janitor_queue = Arc::clone(&task_queue_arc);
        let janitor_coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            const TICK: std::time::Duration = std::time::Duration::from_secs(60);
            const CLEANUP_EVERY_N_TICKS: u64 = 5;
            let mut tick: u64 = 0;
            loop {
                tokio::time::sleep(TICK).await;
                if janitor_coordinator.is_shutting_down() {
                    tracing::debug!("Task worker janitor shutting down");
                    break;
                }
                tick = tick.wrapping_add(1);

                // Phase 1: reclaim orphaned PEL entries (every tick).
                match janitor_queue.reclaim_orphans().await {
                    Ok(0) => {}
                    Ok(n) => {
                        janitor_queue.mark_own_pending_dirty();
                        tracing::info!(
                            "Task worker janitor reclaimed {} orphaned message(s) on hot:task",
                            n
                        );
                    }
                    Err(e) => {
                        tracing::debug!("Task worker janitor reclaim failed on hot:task: {}", e);
                    }
                }

                // Phase 2: reap stale consumers + trim stream (every 5 ticks).
                if tick.is_multiple_of(CLEANUP_EVERY_N_TICKS) {
                    match janitor_queue.cleanup_streams().await {
                        Ok((0, 0)) => {}
                        Ok((consumers, trimmed)) => {
                            tracing::info!(
                                "Task worker janitor cleanup on hot:task: removed {} stale consumers, trimmed {} entries",
                                consumers,
                                trimmed
                            );
                        }
                        Err(e) => {
                            tracing::debug!(
                                "Task worker janitor cleanup failed on hot:task: {}",
                                e
                            );
                        }
                    }
                }
            }
        });
    } else if matches!(config.queue_type, QueueType::Sqlite) {
        let janitor_queue = Arc::clone(&task_queue_arc);
        let janitor_db = Arc::clone(&db);
        let janitor_publisher = Arc::clone(&stream_publisher);
        let janitor_coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move {
            const TICK: std::time::Duration = std::time::Duration::from_secs(60);
            loop {
                tokio::time::sleep(TICK).await;
                if janitor_coordinator.is_shutting_down() {
                    tracing::debug!("Task worker SQLite queue janitor shutting down");
                    break;
                }
                match janitor_queue.recover_orphaned_items_with_data().await {
                    Ok(recovery) => {
                        if recovery.total_count() > 0 {
                            tracing::info!(
                                "Task worker SQLite janitor handled {} orphaned message(s) on hot:task",
                                recovery.total_count()
                            );
                        }
                        let failed = reconcile_dead_lettered_tasks(
                            &janitor_db,
                            &janitor_publisher,
                            &recovery.dead_lettered_messages,
                        )
                        .await;
                        if failed > 0 {
                            tracing::warn!(
                                "Task worker SQLite janitor marked {} task(s) failed after queue retry exhaustion",
                                failed
                            );
                        }
                    }
                    Err(error) => tracing::debug!(
                        "Task worker SQLite janitor recovery failed on hot:task: {}",
                        error
                    ),
                }
            }
        });
    }

    let shutdown = hot::signal::shutdown_signal();
    tokio::pin!(shutdown);
    let (task_loop_shutdown_tx, task_loop_shutdown_rx) = tokio::sync::watch::channel(false);

    // Slot-gated single claimer dispatching concurrent task executions onto
    // `task_processors`. Because Redis Streams `cached_conn` is lock-free and
    // multiplexed while `blocking_read_conn` handles `XREADGROUP BLOCK`, a
    // single claimer under `{prefix}-0` avoids opening `queue_claim_max`
    // separate blocking Redis connections and consumers, eliminates PEL
    // hoarding (requesting at most `1 + available_permits()` entries), and lets
    // janitor `XAUTOCLAIM` directly wake the live consumer via
    // `mark_own_pending_dirty()`.
    let mut task_processors = JoinSet::new();
    let inflight_claim_slots = Arc::new(Semaphore::new(queue_claim_max.max(1)));
    {
        let tq = Arc::clone(&task_queue_arc);
        let inflight_slots = Arc::clone(&inflight_claim_slots);
        let db_c = Arc::clone(&db);
        let stream_pub_c = Arc::clone(&stream_publisher);
        let cache_c = Arc::clone(&bytecode_cache);
        let code_sem_c = Arc::clone(&code_semaphore);
        let blocking_slots_c = Arc::clone(&blocking_execution_slots);
        let container_sem_c = Arc::clone(&container_semaphore);
        let ctr_budget_c = Arc::clone(&container_budget);
        let conf_c = config.worker_conf.clone();
        let ep_c = event_publisher.clone();
        let boxes_c = Arc::clone(&boxes);
        let vol_base_c = Arc::clone(&data_vol_base);
        let defaults_c = Arc::clone(&box_defaults);
        let usage_cache_c = Arc::clone(&usage_stats_cache);
        let exec_services_c = Arc::clone(&execution_services);
        let coord_c = Arc::clone(&coordinator);
        let lease_c = Arc::clone(&task_lease);
        let wid_c = worker_id.clone();
        let mut task_loop_shutdown_rx = task_loop_shutdown_rx.clone();

        task_processors.spawn(async move {
            tracing::debug!(
                queue_claim_max,
                "Task queue claimer started with slot-gated shared consumer"
            );
            let mut active_tasks = JoinSet::new();
            let mut claim_backoff = ClaimErrorBackoff::default();
            loop {
                // Reap completed task handles without blocking so the JoinSet
                // stays bounded under continuous load.
                while let Some(join_result) = active_tasks.try_join_next() {
                    if let Err(e) = join_result {
                        tracing::error!("Spawned task execution panicked or was cancelled: {}", e);
                    }
                }
                if coord_c.is_shutting_down() {
                    break;
                }

                // Wait for a free in-flight claim slot BEFORE calling Redis so
                // we never hoard PEL entries beyond process capacity.
                let slot_permit = tokio::select! {
                    biased;
                    _ = task_loop_shutdown_rx.changed() => break,
                    permit = Arc::clone(&inflight_slots).acquire_owned() => match permit {
                        Ok(permit) => permit,
                        Err(_) => break,
                    },
                };
                if coord_c.is_shutting_down() {
                    drop(slot_permit);
                    break;
                }

                let max_batch = 1usize.saturating_add(inflight_slots.available_permits());
                let claim_result = tokio::select! {
                    biased;
                    _ = task_loop_shutdown_rx.changed() => {
                        drop(slot_permit);
                        break;
                    }
                    claim = tq.claim_blocking_with_limit(max_batch) => claim,
                };

                match claim_result {
                    Ok(Some(lease_handle)) => {
                        claim_backoff.reset();
                        let tq_task = Arc::clone(&tq);
                        let db_task = Arc::clone(&db_c);
                        let stream_pub_task = Arc::clone(&stream_pub_c);
                        let cache_task = Arc::clone(&cache_c);
                        let code_sem_task = Arc::clone(&code_sem_c);
                        let blocking_slots_task = Arc::clone(&blocking_slots_c);
                        let container_sem_task = Arc::clone(&container_sem_c);
                        let ctr_budget_task = Arc::clone(&ctr_budget_c);
                        let conf_task = conf_c.clone();
                        let ep_task = ep_c.clone();
                        let boxes_task = Arc::clone(&boxes_c);
                        let vol_base_task = Arc::clone(&vol_base_c);
                        let defaults_task = Arc::clone(&defaults_c);
                        let usage_cache_task = Arc::clone(&usage_cache_c);
                        let exec_services_task = Arc::clone(&exec_services_c);
                        let coord_task = Arc::clone(&coord_c);
                        let lease_task = Arc::clone(&lease_c);
                        let wid_task = wid_c.clone();

                        active_tasks.spawn(async move {
                            let _slot_permit = slot_permit;
                            let queue_timing = lease_handle.timing();
                            // Dropped, which stops it, once the delivery
                            // is settled, on every way out of this task.
                            let _keepalive = spawn_task_delivery_keepalive(
                                &lease_handle,
                                task_orphan_idle_ms,
                            );
                            // Kept for a last attempt only: the queue
                            // does not hand the request back if it fails.
                            let last_attempt = delivery_last_attempt(&lease_handle);
                            let mut last_request = None;
                            let processed = lease_handle
                                .process(|request: TaskRequest| {
                                    if last_attempt {
                                        last_request = Some(request.clone());
                                    }
                                    let db = Arc::clone(&db_task);
                                    let tq2 = Arc::clone(&tq_task);
                                    let stream_pub = Arc::clone(&stream_pub_task);
                                    let cache = Arc::clone(&cache_task);
                                    let code_sem = Arc::clone(&code_sem_task);
                                    let blocking_slots = Arc::clone(&blocking_slots_task);
                                    let container_sem = Arc::clone(&container_sem_task);
                                    let ctr_budget = Arc::clone(&ctr_budget_task);
                                    let conf = conf_task.clone();
                                    let ep = ep_task.clone();
                                    let boxes = Arc::clone(&boxes_task);
                                    let vol_base = Arc::clone(&vol_base_task);
                                    let defaults = Arc::clone(&defaults_task);
                                    let usage_cache = Arc::clone(&usage_cache_task);
                                    let exec_services = Arc::clone(&exec_services_task);
                                    let coord = Arc::clone(&coord_task);
                                    let lease = Arc::clone(&lease_task);
                                    let wid = wid_task.clone();
                                    async move {
                                        process_task(
                                            request,
                                            db,
                                            tq2,
                                            stream_pub,
                                            cache,
                                            code_sem,
                                            blocking_slots,
                                            container_sem,
                                            ctr_budget,
                                            conf,
                                            ep,
                                            boxes,
                                            vol_base,
                                            defaults,
                                            usage_cache,
                                            exec_services,
                                            coord,
                                            lease,
                                            queue_timing,
                                            wid,
                                        )
                                        .await
                                    }
                                })
                                .await;
                            // The SQLite and in-memory queues dead-letter
                            // a message on its last failed attempt without
                            // reporting `DeadLettered`, so its task is
                            // failed here.
                            if let (Err(error), Some(request)) = (&processed, &last_request)
                                && last_attempt_dead_lettered(last_attempt, error.as_ref())
                            {
                                fail_dead_lettered_queued_request(
                                    &db_task,
                                    &stream_pub_task,
                                    request,
                                )
                                .await;
                            }
                            match processed {
                                Ok(Some(())) | Ok(None) => {}
                                Err(e) if is_box_task_deferral(e.as_ref(), &boxes_task) => {
                                    tracing::debug!("Box task deferred: {}", e);
                                }
                                Err(e) if is_account_limit_deferral(e.as_ref()) => {
                                    if let Some(reason) = infrastructure_retry(e.as_ref()) {
                                        tracing::info!("Task deferred: {reason}");
                                    }
                                }
                                Err(e) => {
                                    if let Some(hot::queue::QueueProcessingError::DeadLettered(
                                        message,
                                    )) = e.downcast_ref::<hot::queue::QueueProcessingError>()
                                    {
                                        fail_dead_lettered_queued_task(
                                            &db_task,
                                            &stream_pub_task,
                                            message,
                                        )
                                        .await;
                                    }
                                    tracing::error!("Task processing error: {}", e);
                                }
                            }
                        });
                    }
                    Ok(None) => {
                        drop(slot_permit);
                        claim_backoff.reset();
                    }
                    Err(e) => {
                        drop(slot_permit);
                        let claim_failed = !matches!(
                            e.downcast_ref::<hot::queue::QueueProcessingError>(),
                            Some(hot::queue::QueueProcessingError::DeadLettered(_))
                        );
                        if !claim_failed {
                            claim_backoff.reset();
                            if let Some(hot::queue::QueueProcessingError::DeadLettered(message)) =
                                e.downcast_ref::<hot::queue::QueueProcessingError>()
                            {
                                fail_dead_lettered_queued_task(&db_c, &stream_pub_c, message).await;
                            }
                            tracing::error!("Task processing error: {}", e);
                        } else {
                            let (delay, log) = claim_backoff.failed(std::time::Instant::now());
                            if log {
                                tracing::error!(
                                    consecutive_failures = claim_backoff.failures,
                                    "Task queue claim failed, retrying with backoff: {}",
                                    e
                                );
                            }
                            tokio::select! {
                                biased;
                                _ = task_loop_shutdown_rx.changed() => break,
                                _ = tokio::time::sleep(delay) => {}
                            }
                        }
                    }
                }
            }

            // The claimer reads ahead of its free slots. Hand the deliveries no
            // task started back to the group now, so another worker gets them
            // at once instead of after this consumer's orphan idle. Deliveries
            // the running tasks hold stay where they are.
            match tokio::time::timeout(std::time::Duration::from_secs(5), tq.release_unstarted())
                .await
            {
                Ok(Ok(0)) => {}
                Ok(Ok(released)) => tracing::info!(
                    released,
                    "Task queue claimer handed unstarted deliveries back to the queue"
                ),
                Ok(Err(e)) => tracing::warn!(
                    "Task queue claimer could not hand unstarted deliveries back; they stay pending until reclaimed: {}",
                    e
                ),
                Err(_) => tracing::warn!(
                    "Task queue claimer timed out handing unstarted deliveries back; the rest stay pending until reclaimed"
                ),
            }

            // Wait for all spawned in-flight task executions to settle before
            // checking consumer pending state and unregistering.
            while let Some(join_result) = active_tasks.join_next().await {
                if let Err(e) = join_result {
                    tracing::error!(
                        "Task execution panicked or was cancelled during claimer drain: {}",
                        e
                    );
                }
            }

            match tq.consumer_has_pending().await {
                Ok(false) => {
                    if let Err(e) = tq.unregister_consumer().await {
                        tracing::warn!(
                            "Task processor failed to unregister idle consumer: {}",
                            e
                        );
                    }
                }
                Ok(true) => {
                    tracing::warn!(
                        "Task processor leaving consumer registered because it still has pending messages"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        "Task processor could not inspect consumer pending state before unregister: {}",
                        e
                    );
                }
            }

            tracing::debug!("Task queue claimer stopped");
        });
    }

    let restarting = tokio::select! {
        biased;
        _ = &mut shutdown => false,
        _ = hot::execution_watchdog::tasks().restart_requested() => true,
    };
    if restarting {
        tracing::error!("Blocking code task ceiling exhausted; draining before supervisor restart");
        tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(120)).await;
            std::process::exit(75);
        });
    }

    let _ = task_loop_shutdown_tx.send(true);
    // Use a distinct admin consumer identity inside `initiate_shutdown` so it
    // does not DELCONSUMER processor 0 (`{prefix}-0`) while processor 0 is
    // still draining active work; each processor unregisters its own consumer
    // upon exit, and we do a final best-effort cleanup of `{prefix}-0` after
    // `drain_processors` finishes.
    let shutdown_queue = task_queue_arc
        .as_ref()
        .clone()
        .with_consumer_name(format!("{}-admin", processor_consumer_prefix));
    coordinator
        .initiate_shutdown(&db, &stream_publisher, &shutdown_queue)
        .await;
    let drain_processors = async {
        while let Some(join_result) = task_processors.join_next().await {
            if let Err(e) = join_result {
                tracing::error!(
                    "Task processor panicked or was cancelled during drain: {}",
                    e
                );
            }
        }
    };
    if tokio::time::timeout(std::time::Duration::from_secs(10), drain_processors)
        .await
        .is_err()
    {
        tracing::warn!("Timed out waiting for task processors to exit; aborting remaining tasks");
        task_processors.abort_all();
        while let Some(join_result) = task_processors.join_next().await {
            if let Err(e) = join_result
                && !e.is_cancelled()
            {
                tracing::error!("Task processor failed after abort: {}", e);
            }
        }
    }
    // The boxes this worker ended as it stopped leave room other workers can
    // use now.
    if let Some((stop, mut waker)) = box_waker {
        let _ = stop.send(());
        if tokio::time::timeout(std::time::Duration::from_secs(3), &mut waker)
            .await
            .is_err()
        {
            waker.abort();
        }
    }
    if let Ok(Ok(false)) = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        task_queue_arc.consumer_has_pending(),
    )
    .await
    {
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            task_queue_arc.unregister_consumer(),
        )
        .await;
    }

    heartbeat_handle.abort();
    execution_services.shutdown().await;
    tracing::info!("Task worker stopped");
    if restarting {
        std::process::exit(75);
    }
    Ok(())
}

/// Find tasks stuck in `running` with a stale heartbeat and fail them.
///
/// Called once at worker startup *and* on a `ZOMBIE_REAPER_INTERVAL` timer
/// from a background task. A task is considered a zombie when its
/// `last_heartbeat_at` is older than `ZOMBIE_HEARTBEAT_STALE_SECS` (or when
/// it was started >5min ago and never wrote a heartbeat at all — the legacy
/// path).
async fn reap_zombie_tasks(
    db: &DatabasePool,
    stream_publisher: &StreamPubSub,
    task_queue: &ProcessingQueue<TaskRequest>,
    coordinator: &shutdown::TaskShutdownCoordinator,
    include_containers: bool,
) {
    let mut zombies = match Task::find_zombie_tasks(db, ZOMBIE_HEARTBEAT_STALE_SECS).await {
        Ok(tasks) => tasks,
        Err(e) => {
            tracing::warn!("Failed to query zombie tasks: {}", e);
            return;
        }
    };

    // Also check for legacy running tasks without any heartbeat (pre-migration)
    let mut legacy = match Task::find_running_without_heartbeat(db).await {
        Ok(tasks) => tasks,
        Err(e) => {
            tracing::warn!("Failed to query legacy running tasks: {}", e);
            Vec::new()
        }
    };

    // Tasks registered with this worker's coordinator are alive in-process
    // even when their DB row looks stale — an adopted container whose
    // `set_worker` ownership repair has not landed yet still carries the dead
    // worker's id and heartbeat. Reaping one would fail a live execution and
    // enqueue a duplicate run, so skip anything this worker actively manages.
    // Likewise, skip container tasks until initial `recover_containers` has
    // had a chance to adopt live containers from a previous worker.
    let keep_candidate = |task: &Task| {
        if !include_containers && task.task_type == "container" {
            return false;
        }
        let active = coordinator.is_task_active(&task.task_id);
        if active {
            tracing::info!(
                task_id = %task.task_id,
                "Skipping zombie candidate actively managed by this worker (adopted or in-flight)"
            );
        }
        !active
    };
    zombies.retain(keep_candidate);
    legacy.retain(keep_candidate);

    let total = zombies.len() + legacy.len();
    if total == 0 {
        tracing::debug!("Reaper pass: no zombie tasks");
        return;
    }

    tracing::warn!(
        "Reaper pass: {} zombie task(s) ({} stale heartbeat >{}s, {} no heartbeat)",
        total,
        zombies.len(),
        ZOMBIE_HEARTBEAT_STALE_SECS,
        legacy.len(),
    );

    for task in zombies.into_iter().chain(legacy) {
        let error = serde_json::json!({
            "$type": "::hot::task/Failure",
            "$val": {
                "msg": "Task interrupted by worker crash (zombie reaper)",
                "err": null
            }
        });

        // Conditional on the row STILL being the zombie listed above (same
        // owner, still stale by the database clock): the listing is a
        // snapshot, and earlier iterations of this loop await. A worker that
        // was only cut off from the database, or that adopted the task, has
        // refreshed the row by now and must keep it.
        // The retry its `retry` policy still owes is committed in the same
        // transaction, and only if this update applied.
        let retry_task_id = mint_retry_task_id(&task.task_id);
        match Task::fail_stale_running_with_retry(
            db,
            &task.task_id,
            task.worker_id.as_deref(),
            ZOMBIE_HEARTBEAT_STALE_SECS,
            Some(&error),
            &retry_task_id,
        )
        .await
        {
            Ok(write) if write.applied => {
                if task.task_type == "container" {
                    box_room_changed(task.task_id);
                }
            }
            Ok(_) => {
                discard_minted_retry_id(&task.task_id, &retry_task_id);
                tracing::info!(task_id = %task.task_id, "Zombie candidate is no longer stale, or became terminal, before the reaper update; skipping event and retry");
                continue;
            }
            Err(e) => {
                discard_minted_retry_id(&task.task_id, &retry_task_id);
                tracing::error!(task_id = %task.task_id, "Failed to reap zombie task: {}", e);
                continue;
            }
        }

        let duration_ms = task.duration_ms;
        let event = EnvEvent::TaskComplete {
            task_id: task.task_id,
            env_id: task.env_id,
            stream_id: task.stream_id,
            function_name: task.function_name.clone(),
            status: "failed".to_string(),
            duration_ms,
            error: Some(error),
        };
        if let Err(e) = stream_publisher.publish_env(event).await {
            tracing::warn!(task_id = %task.task_id, "Failed to publish zombie reap event: {}", e);
        }

        enqueue_committed_zombie_retry(db, &task, task_queue).await;
        if task.task_type == "container" {
            finish_adopted_task_run(db, &task).await;
        }

        tracing::warn!(
            task_id = %task.task_id,
            function = %task.function_name,
            worker_id = ?task.worker_id,
            "Reaped zombie task",
        );
    }
}

/// Build a `TaskRequest` from the task row alone, with no further DB reads.
/// Carries the full execution identity (function, args, env/stream/build,
/// timeout) but no org/project enrichment — `task_request_from_db_row` layers
/// that on top when the extra lookups succeed. Also the adoption fallback
/// when those lookups keep failing: org/project context is best-effort
/// (quota and feature resolution during container re-execution), while
/// refusing adoption over it leaves a live container unmanaged.
fn synthesize_task_request_from_row(task: &Task) -> TaskRequest {
    TaskRequest {
        task_id: task.task_id.to_string(),
        function_name: task.function_name.clone(),
        args: task.args.clone().unwrap_or(serde_json::Value::Null),
        stream_id: task.stream_id.to_string(),
        env_id: task.env_id.to_string(),
        build_id: task.build_id.to_string(),
        org_id: None,
        user_id: task.by_user_id.map(|id| id.to_string()),
        project_id: None,
        project_name: None,
        timeout_ms: task.timeout_ms.max(1_000) as u64,
        task_type: task.task_type.clone(),
        created_at_unix_ms: task.created_at.timestamp_millis().max(0) as u64,
        origin_run_id: task.origin_run_id.map(|id| id.to_string()),
    }
}

async fn task_request_from_db_row(
    db: &DatabasePool,
    task: &Task,
) -> Result<TaskRequest, Box<dyn std::error::Error + Send + Sync>> {
    let env = Env::get_env(db, &task.env_id).await?;
    let (project_id, project_name) = match Build::get_build(db, &task.build_id).await {
        Ok(build) => match Project::get_project(db, &build.project_id).await {
            Ok(project) => (
                Some(project.project_id.to_string()),
                Some(project.name.to_string()),
            ),
            Err(e) => {
                tracing::warn!(
                    task_id = %task.task_id,
                    build_id = %task.build_id,
                    project_id = %build.project_id,
                    "Failed to load project while reconstructing task request: {}", e,
                );
                (Some(build.project_id.to_string()), None)
            }
        },
        Err(e) => {
            tracing::warn!(
                task_id = %task.task_id,
                build_id = %task.build_id,
                "Failed to load build while reconstructing task request: {}", e,
            );
            (None, None)
        }
    };

    let mut request = synthesize_task_request_from_row(task);
    request.org_id = Some(env.org_id.to_string());
    request.project_id = project_id;
    request.project_name = project_name;
    Ok(request)
}

async fn reconcile_queued_tasks(
    db: &DatabasePool,
    task_queue: &ProcessingQueue<TaskRequest>,
    reconcile_after_secs: u64,
    reconcile_interval_secs: u64,
) {
    let now = chrono::Utc::now();
    let cutoff = now - chrono::Duration::seconds(reconcile_after_secs as i64);
    let tasks = match Task::get_stale_queued(db, cutoff, now, 100).await {
        Ok(tasks) => tasks,
        Err(e) => {
            tracing::warn!("Queued-task reconciler failed to query stale tasks: {}", e);
            return;
        }
    };

    for task in tasks {
        let task_id = task.task_id;
        // A box waiting at its account's limit still has its message, unless
        // Redis lost it: a copy would only be turned away beside it.
        if task.task_type == "container"
            && matches!(task_queue.is_deferred(&task_id.to_string()).await, Ok(true))
        {
            let next_check_at =
                chrono::Utc::now() + chrono::Duration::seconds(reconcile_interval_secs as i64);
            defer_queued_reconcile(db, &task_id, next_check_at).await;
            continue;
        }
        let request = match task_request_from_db_row(db, &task).await {
            Ok(request) => request,
            Err(e) => {
                tracing::warn!(
                    task_id = %task_id,
                    "Queued-task reconciler skipped task because request reconstruction failed: {}", e,
                );
                continue;
            }
        };

        match task_queue.enqueue(request).await {
            Ok(()) => {
                let next_check_at =
                    chrono::Utc::now() + chrono::Duration::seconds(reconcile_interval_secs as i64);
                if let Err(e) = Task::defer_queued_reconcile(db, &task_id, next_check_at).await {
                    tracing::warn!(
                        task_id = %task_id,
                        "Queued-task reconciler enqueued task but failed to defer next check: {}", e,
                    );
                }
                tracing::debug!(
                    task_id = %task_id,
                    "Queued-task reconciler re-enqueued stale queued task"
                );
            }
            Err(e) => {
                tracing::warn!(
                    task_id = %task_id,
                    "Queued-task reconciler failed to enqueue replacement message: {}", e,
                );
            }
        }
    }
}

/// Hand the retry of a reaped or orphaned task to the queue, with a
/// `TaskRequest` rebuilt from the task's row.
///
/// The retry row itself was committed with the terminal failure
/// (`Task::fail_stale_running_with_retry` in the reaper,
/// [`complete_task_with_retry_and_event`] elsewhere), which also decided
/// whether the task's `retry` policy owed one. Call this only after that
/// write applied.
async fn enqueue_committed_zombie_retry(
    db: &DatabasePool,
    task: &Task,
    task_queue: &ProcessingQueue<TaskRequest>,
) {
    let Some(retry) = committed_retry_to_enqueue(db, &task.task_id, &task.env_id).await else {
        return;
    };

    let org_id = match hot::db::Env::get_env(db, &task.env_id).await {
        Ok(env) => Some(env.org_id.to_string()),
        Err(e) => {
            tracing::warn!(
                task_id = %task.task_id,
                env_id = %task.env_id,
                "Failed to resolve org for zombie retry: {}", e,
            );
            None
        }
    };

    // Reconstruct a TaskRequest from the DB row and enqueue it.
    // project_id/project_name are not stored on the task row, but org_id is
    // needed for quota and feature resolution in container execution.
    let retry_request = TaskRequest {
        task_id: retry.task_id.to_string(),
        env_id: task.env_id.to_string(),
        stream_id: task.stream_id.to_string(),
        build_id: task.build_id.to_string(),
        function_name: task.function_name.clone(),
        args: task.args.clone().unwrap_or(serde_json::Value::Null),
        task_type: task.task_type.clone(),
        timeout_ms: task.timeout_ms as u64,
        origin_run_id: task.origin_run_id.map(|id| id.to_string()),
        org_id,
        user_id: task.by_user_id.map(|id| id.to_string()),
        project_id: None,
        project_name: None,
        created_at_unix_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
    };
    enqueue_retry_request(task_queue, &retry, retry_request).await;
}

fn validate_task_request_matches_db(
    request: &TaskRequest,
    task: &Task,
    env_id: Uuid,
    stream_id: Uuid,
    build_id: Uuid,
) -> Result<(), String> {
    if task.env_id != env_id {
        return Err(format!(
            "env_id mismatch: queue={} db={}",
            env_id, task.env_id
        ));
    }
    if task.stream_id != stream_id {
        return Err(format!(
            "stream_id mismatch: queue={} db={}",
            stream_id, task.stream_id
        ));
    }
    if task.build_id != build_id {
        return Err(format!(
            "build_id mismatch: queue={} db={}",
            build_id, task.build_id
        ));
    }
    if task.function_name != request.function_name {
        return Err(format!(
            "function_name mismatch: queue={} db={}",
            request.function_name, task.function_name
        ));
    }
    if task.task_type != request.task_type {
        return Err(format!(
            "task_type mismatch: queue={} db={}",
            request.task_type, task.task_type
        ));
    }

    Ok(())
}

/// Decide whether a queue delivery is eligible to execute. Running rows must
/// remain unacknowledged until a terminal state is durable. If this process
/// owns a running row but no longer has it in flight, release ownership so the
/// zombie reaper can reconcile it instead of letting the batch heartbeat keep
/// it alive forever.
async fn task_message_should_execute(
    db: &DatabasePool,
    task: &Task,
    coordinator: &shutdown::TaskShutdownCoordinator,
    worker_id: &str,
    infra_retry_backoff_ms: u64,
) -> Result<bool, QueueInfrastructureError> {
    if task.task_status_id == TaskStatus::Queued.as_id() {
        return Ok(true);
    }
    if task.task_status_id != TaskStatus::Running.as_id() {
        return Ok(false);
    }

    if task.worker_id.as_deref() == Some(worker_id) && !coordinator.is_task_active(&task.task_id) {
        match tokio::time::timeout(
            DB_CALL_TIMEOUT,
            Task::release_worker(db, &task.task_id, worker_id),
        )
        .await
        {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => {
                tracing::info!(task_id = %task.task_id, "Inactive task ownership changed concurrently; nothing to release");
            }
            Ok(Err(e)) => {
                tracing::warn!(task_id = %task.task_id, "Failed to release inactive task ownership: {}", e);
            }
            Err(_) => {
                tracing::warn!(task_id = %task.task_id, "Timed out releasing inactive task ownership");
            }
        }
    }

    Err(QueueInfrastructureError::new(
        "task is still running",
        std::time::Duration::from_millis(infra_retry_backoff_ms.max(5_000)),
    ))
}

/// Whether a worker error on this delivery is the one that dead-letters its
/// message. The SQLite and in-memory queues know, and move the message to
/// the DLQ themselves when it happens; Redis counts deliveries instead and
/// reports the dead-lettering at the next one.
fn delivery_last_attempt(lease: &hot::queue::ProcessingQueueLease<TaskRequest>) -> bool {
    use hot::queue::ProcessingQueueLease;
    match lease {
        ProcessingQueueLease::Memory(lease) => lease.last_attempt(),
        ProcessingQueueLease::Sqlite(_) | ProcessingQueueLease::Redis(_) => lease.last_attempt(),
    }
}

/// Whether a delivery's processing error dead-lettered its message on a
/// queue that does not say so with `QueueProcessingError::DeadLettered`.
/// `last_attempt` is the lease's own answer, taken before processing
/// ([`delivery_last_attempt`]). The SQLite and in-memory queues give one, and
/// there a worker error is the failure that counts: an infrastructure
/// deferral of a task spends no retry budget, and a lease lost before the
/// release is reported as a different error.
fn last_attempt_dead_lettered(
    last_attempt: bool,
    error: &(dyn std::error::Error + Send + Sync + 'static),
) -> bool {
    last_attempt
        && matches!(
            error.downcast_ref::<hot::queue::QueueProcessingError>(),
            Some(hot::queue::QueueProcessingError::WorkerError(_))
        )
}

/// The error for a lookup that failed before the task was claimed. A
/// `transient` one (the database did not answer, `db::is_unavailable_error`)
/// defers the delivery without spending its retry budget; any other, a
/// database error that would recur at every delivery included, is returned as
/// it is, so the budget runs out and the message is dead-lettered. How the processor loop learns
/// of that depends on the queue, and in each case it then fails the
/// still-queued task. Redis reports the dead-lettering, with the message, at
/// the next delivery. The last attempt on SQLite and on the in-memory queue
/// is recognized as it fails (`last_attempt_dead_lettered`). The in-memory
/// queue also dead-letters at the claim a message whose deliveries were
/// dropped or deferred out of retries, and reports that with the message too.
fn pre_claim_lookup_error<E>(
    what: &str,
    error: E,
    transient: bool,
    backoff: std::time::Duration,
) -> Box<dyn std::error::Error + Send + Sync>
where
    E: std::error::Error + Send + Sync + 'static,
{
    if transient {
        Box::new(QueueInfrastructureError::new(
            format!("{what}: {error}"),
            backoff,
        ))
    } else {
        Box::new(error)
    }
}

/// The queue backend recorded in a task's timing.
fn queue_backend_label(queue: &ProcessingQueue<TaskRequest>) -> &'static str {
    match queue {
        ProcessingQueue::Memory(_) => "memory",
        ProcessingQueue::Sqlite(_) => "sqlite",
        ProcessingQueue::Redis(_) => "redis",
    }
}

/// Load the task row before execution. `Ok(None)` means the row provably does
/// not exist (`TaskError::NotFound`), which is the only outcome where ACKing
/// the queue message and skipping is safe. A failure of the database to
/// answer (transport error, closed/saturated pool, timeout) leaves the row's
/// state unknown and must defer the delivery instead — a fast pool error
/// would otherwise ACK a redelivery for a row this worker keeps alive with
/// its batch heartbeat, leaving the task stuck in `running` forever. A row
/// that cannot be read at all (it does not decode) is never ACKed either, but
/// spends the delivery's retry budget like any other pre-claim failure
/// ([`pre_claim_lookup_error`]) instead of being redelivered forever.
async fn load_task_with_env_for_execution(
    db: &DatabasePool,
    task_id: &Uuid,
    infra_retry_backoff_ms: u64,
) -> Result<
    Option<(Task, Option<hot::db::org::AdmittedEnvInfo>)>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    let backoff = std::time::Duration::from_millis(infra_retry_backoff_ms);
    match tokio::time::timeout(DB_CALL_TIMEOUT, Task::get_with_admitted_env(db, task_id)).await {
        Ok(Ok(pair)) => Ok(Some(pair)),
        Ok(Err(hot::db::TaskError::NotFound)) => Ok(None),
        Ok(Err(e)) => {
            let transient =
                matches!(&e, hot::db::TaskError::Database(e) if db::is_unavailable_error(e));
            Err(pre_claim_lookup_error(
                &format!("failed to load task {task_id} before execution"),
                e,
                transient,
                backoff,
            ))
        }
        Err(_) => Err(Box::new(QueueInfrastructureError::new(
            format!("timed out loading task {} before execution", task_id),
            backoff,
        ))),
    }
}

#[allow(dead_code)]
async fn load_task_for_execution(
    db: &DatabasePool,
    task_id: &Uuid,
    infra_retry_backoff_ms: u64,
) -> Result<Option<Task>, Box<dyn std::error::Error + Send + Sync>> {
    let backoff = std::time::Duration::from_millis(infra_retry_backoff_ms);
    match tokio::time::timeout(DB_CALL_TIMEOUT, Task::get(db, task_id)).await {
        Ok(Ok(task)) => Ok(Some(task)),
        Ok(Err(hot::db::TaskError::NotFound)) => Ok(None),
        Ok(Err(e)) => {
            let transient =
                matches!(&e, hot::db::TaskError::Database(e) if db::is_unavailable_error(e));
            Err(pre_claim_lookup_error(
                &format!("failed to load task {task_id} before execution"),
                e,
                transient,
                backoff,
            ))
        }
        Err(_) => Err(Box::new(QueueInfrastructureError::new(
            format!("timed out loading task {} before execution", task_id),
            backoff,
        ))),
    }
}

/// Result of the atomic task claim.
#[derive(Debug)]
enum TaskClaim {
    Claimed,
    /// Already claimed, finished or cancelled elsewhere.
    NotClaimable,
    /// The account cannot admit this task during its billing period, so
    /// retrying would cycle it forever; the caller fails it instead.
    Refused(String),
}

/// Fail a task its account refused outright, like the free-plan pre-checks.
async fn fail_refused_task(
    db: &DatabasePool,
    stream_publisher: &StreamPubSub,
    request: &TaskRequest,
    task_id: &Uuid,
    env_id: Uuid,
    stream_id: Uuid,
    reason: &str,
) {
    let error = task_failure_json(reason, None);
    if complete_task_with_event(
        db,
        stream_publisher,
        task_id,
        env_id,
        stream_id,
        &request.function_name,
        &request.task_type,
        TaskStatus::Failed,
        Some(&error),
        None,
        None,
    )
    .await
    {
        let org_id = request
            .org_id
            .as_deref()
            .and_then(|s| Uuid::parse_str(s).ok());
        publish_task_alert(db, org_id, env_id, task_id, "task:failed", &error).await;
    }
}

/// The least a claim the account's quota turned away waits before it is
/// tried again: capacity frees when a running task finishes, not sooner.
const QUOTA_RETRY_MIN_BACKOFF: std::time::Duration = std::time::Duration::from_secs(5);

/// How the reason of a deferral for an account at its own limit begins (see
/// [`is_account_limit_deferral`]).
const ACCOUNT_LIMIT_DEFERRAL: &str = "account limit reached";

/// How far apart the timed retries of one account's waiting boxes are kept on
/// each worker, while [`BOX_WAIT_MAX`] allows it. A box that ends wakes the
/// next one (see [`box_room_changed`]), so the timed retries only cover what no
/// wake reports, and one a second is enough.
const BOX_WAIT_SPACING: std::time::Duration = std::time::Duration::from_secs(1);

/// The longest a waiting box goes without a timed retry. Room can appear with
/// no wake: Redis dropped the retry's wake record, the worker that ended a box
/// stopped before it could wake another or runs a release that does not, the
/// account's plan was raised. A box must not sit out the cause for longer than
/// about the queued-task reconciler's own interval, so with more boxes than
/// fit at [`BOX_WAIT_SPACING`] the spacing gives way, not this: a retry that
/// is turned away is one cheap read.
const BOX_WAIT_MAX: std::time::Duration = std::time::Duration::from_secs(30);

/// How many of an account's waiting boxes a wake tries. Those it passes over
/// are already on their way back to a worker.
const BOX_WAKE_CANDIDATES: i64 = 16;

/// When the last timed retry given to each account's waiting boxes is due, by
/// the organization that holds the account's limits.
static BOX_WAIT_TURNS: std::sync::LazyLock<
    parking_lot::Mutex<HashMap<Uuid, tokio::time::Instant>>,
> = std::sync::LazyLock::new(Default::default);

/// Tasks after whose change the account may have room for a waiting box, for
/// [`wake_waiting_boxes`]. Reported here, not to a queue, as the places where a
/// box ends do not all have one.
static BOX_ROOM: std::sync::LazyLock<tokio::sync::broadcast::Sender<Uuid>> =
    std::sync::LazyLock::new(|| tokio::sync::broadcast::channel(1_024).0);

/// Report that the account of the box `task_id` may have room for another
/// box. Call this wherever a box's row ends or its quota is released, after the
/// write committed, and when a box that waited is claimed: several slots freed
/// at once, or a raised limit, are then all taken up one after the other.
pub(crate) fn box_room_changed(task_id: Uuid) {
    // No receiver: the queue is not Redis, and has nothing to wake.
    let _ = BOX_ROOM.send(task_id);
}

/// How long the account's next waiting box waits for its timed retry: at
/// least `min`, and [`BOX_WAIT_SPACING`] after the one before it, up to
/// [`BOX_WAIT_MAX`].
fn next_box_wait(
    turns: &mut HashMap<Uuid, tokio::time::Instant>,
    account: Uuid,
    now: tokio::time::Instant,
    min: std::time::Duration,
) -> std::time::Duration {
    turns.retain(|_, turn| *turn > now);
    let wait = turns
        .get(&account)
        .map_or(min, |last| *last - now + BOX_WAIT_SPACING)
        .min(BOX_WAIT_MAX)
        .max(min);
    turns.insert(account, now + wait);
    wait
}

/// What a claim reserves on the account for a box with these limits.
fn box_reservation(limits: &box_limits::BoxLimits) -> hot::db::task::TaskQuotaReservation {
    let duration_ms = limits
        .timeout_secs
        .saturating_mul(1000)
        .min(i64::MAX as u64) as i64;
    hot::db::task::TaskQuotaReservation {
        compute_units: limits.size.compute_units(duration_ms),
        duration_ms,
    }
}

/// Whether the account has a limit that can make a box wait for another task
/// of the account to finish.
fn boxes_can_wait(features: &hot::db::features::Features) -> bool {
    features.box_concurrent_tasks() >= 0
        || features.compute_units_budget() > 0
        || features.compute_units_per_month() >= 0
        || features.task_minutes_per_month() >= 0
}

fn queue_scoped(db: &DatabasePool) -> DatabasePool {
    db.with_scope(DatabaseScope::Maintenance {
        operation: MaintenanceOperation::Queue,
        org_id: None,
    })
}

/// An account, and the limit it is at that its own running tasks free.
struct AccountLimit {
    account: Uuid,
    reason: String,
}

/// The limit a claim of this box would be deferred for now, if any. Read-only,
/// so a box can be sent back to the queue before it takes a slot, a budget or a
/// data volume. `None` decides nothing: the claim admits or refuses the box.
async fn box_account_limit(
    db: &DatabasePool,
    task_id: &Uuid,
    env_id: Uuid,
    reserve: impl FnOnce(&hot::db::features::Features) -> hot::db::task::TaskQuotaReservation,
) -> Option<AccountLimit> {
    let db = queue_scoped(db);
    match tokio::time::timeout(DB_CALL_TIMEOUT, Task::container_capacity(&db, &env_id)).await {
        Ok(Ok(capacity)) => match capacity.check(&reserve(&capacity.features())) {
            Err(hot::db::TaskError::AccountLimit(reason)) => Some(AccountLimit {
                account: capacity.account(),
                reason: account_limit_deferral(task_id, &reason),
            }),
            _ => None,
        },
        Ok(Err(e)) => {
            tracing::debug!(task_id = %task_id, "Box capacity check failed; leaving it to the claim: {}", e);
            None
        }
        Err(_) => None,
    }
}

fn account_limit_deferral(task_id: &Uuid, reason: &str) -> String {
    format!(
        "{ACCOUNT_LIMIT_DEFERRAL}: task {task_id} waits for a running task to finish ({reason})"
    )
}

/// Leave a queued box in the queue while its account is at a limit, without
/// the queued-task reconciler adding another copy of it. Returns the error that
/// requeues it, for [`wake_waiting_boxes`] or its timed retry.
async fn defer_at_account_limit(
    db: &DatabasePool,
    task_queue: &ProcessingQueue<TaskRequest>,
    task_id: &Uuid,
    AccountLimit { account, reason }: AccountLimit,
    held_until: Option<chrono::DateTime<chrono::Utc>>,
    worker_conf: &Val,
) -> QueueInfrastructureError {
    let min = std::time::Duration::from_millis(
        worker_conf
            .get_int_or_default("queue.infra-retry-backoff-ms", 1_000)
            .max(0) as u64,
    )
    .max(QUOTA_RETRY_MIN_BACKOFF);
    if matches!(task_queue, ProcessingQueue::Redis(_)) {
        let now = tokio::time::Instant::now();
        let backoff = next_box_wait(&mut BOX_WAIT_TURNS.lock(), account, now, min);
        return QueueInfrastructureError::new(reason, backoff).with_wake_key(task_id.to_string());
    }
    // No other queue can wake a waiting message, so its timed retries are the
    // hand-off and are not spaced out. Nor can one say that it still has the
    // message, so the row is held from the reconciler.
    hold_off_queued_reconcile(db, task_id, held_until, min, worker_conf).await;
    QueueInfrastructureError::new(reason, min)
}

/// Wake a waiting box for every change [`box_room_changed`] reports, until
/// `stop`, and then for those reported before it.
async fn wake_waiting_boxes(
    db: Arc<DatabasePool>,
    task_queue: Arc<ProcessingQueue<TaskRequest>>,
    box_defaults: Arc<box_limits::BoxDefaults>,
    mut changes: tokio::sync::broadcast::Receiver<Uuid>,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) {
    use tokio::sync::broadcast::error::RecvError;
    loop {
        tokio::select! {
            biased;
            change = changes.recv() => match change {
                Ok(task_id) => wake_waiting_box(&db, &task_queue, &box_defaults, &task_id).await,
                // The boxes woken for later changes wake more as they start.
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return,
            },
            _ = &mut stop => return,
        }
    }
}

/// Those of an account's `waiting` boxes that a claim would not send back to
/// wait. A large box does not keep a smaller one from compute units that only
/// the smaller one fits.
fn boxes_with_room(
    capacity: &hot::db::task::ContainerCapacity,
    waiting: &[hot::db::task::WaitingContainer],
    box_defaults: &box_limits::BoxDefaults,
) -> Vec<Uuid> {
    let features = capacity.features();
    let has_room = |waiting: &&hot::db::task::WaitingContainer| {
        let args = waiting.args.as_ref().unwrap_or(&serde_json::Value::Null);
        let limits = box_limits::BoxLimits::resolve_with_defaults(&features, args, box_defaults);
        !matches!(
            capacity.check(&box_reservation(&limits)),
            Err(hot::db::TaskError::AccountLimit(_))
        )
    };
    waiting
        .iter()
        .filter(has_room)
        .map(|waiting| waiting.task_id)
        .collect()
}

/// Bring back from its backoff the longest waiting box in the account of
/// `task_id` that a claim has room for. A wake that is lost, or finds the room
/// gone by the time its box is claimed, leaves that box to the next wake or its
/// timed retry.
async fn wake_waiting_box(
    db: &DatabasePool,
    task_queue: &ProcessingQueue<TaskRequest>,
    box_defaults: &box_limits::BoxDefaults,
    task_id: &Uuid,
) {
    let db = queue_scoped(db);
    let wake = async {
        let waiting = Task::waiting_containers(&db, task_id, BOX_WAKE_CANDIDATES).await?;
        let Some(oldest) = waiting.first() else {
            return Ok(());
        };
        let with_room = match Task::container_capacity(&db, &oldest.env_id).await {
            Ok(capacity) => boxes_with_room(&capacity, &waiting, box_defaults),
            // Not known, as while the usage counters are still on the account's
            // last billing period: the claim of a woken box moves them, and
            // decides.
            Err(e) => {
                tracing::debug!(task_id = %task_id, "Box capacity check failed; leaving it to a claim: {}", e);
                waiting.iter().map(|waiting| waiting.task_id).collect()
            }
        };
        for waiting_id in with_room {
            if task_queue.wake_deferred(&waiting_id.to_string()).await? {
                tracing::debug!(task_id = %waiting_id, "Woke a box waiting at its account's limit");
                break;
            }
        }
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    };
    match tokio::time::timeout(DB_CALL_TIMEOUT, wake).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!(task_id = %task_id, "Failed to wake a waiting box after this one; its timed retry takes it up: {}", e);
        }
        Err(_) => {
            tracing::warn!(task_id = %task_id, "Timed out waking a waiting box after this one; its timed retry takes it up");
        }
    }
}

async fn claim_task_for_execution(
    db: &DatabasePool,
    task_id: &Uuid,
    worker_id: &str,
    backoff: std::time::Duration,
    reservation: hot::db::task::TaskQuotaReservation,
) -> Result<TaskClaim, QueueInfrastructureError> {
    claim_task_for_execution_with_timing(db, task_id, worker_id, backoff, reservation, None).await
}

async fn claim_task_for_execution_with_timing(
    db: &DatabasePool,
    task_id: &Uuid,
    worker_id: &str,
    backoff: std::time::Duration,
    reservation: hot::db::task::TaskQuotaReservation,
    initial_timing: Option<&serde_json::Value>,
) -> Result<TaskClaim, QueueInfrastructureError> {
    match tokio::time::timeout(
        DB_CALL_TIMEOUT,
        Task::claim_for_worker_with_quota_and_timing(
            db,
            task_id,
            worker_id,
            reservation,
            initial_timing,
        ),
    )
    .await
    {
        Ok(Ok(true)) => Ok(TaskClaim::Claimed),
        Ok(Ok(false)) => Ok(TaskClaim::NotClaimable),
        Ok(Err(hot::db::TaskError::Suspended)) => Ok(TaskClaim::NotClaimable),
        Ok(Err(hot::db::TaskError::QuotaExhausted(reason))) => Ok(TaskClaim::Refused(reason)),
        Ok(Err(hot::db::TaskError::AccountLimit(reason))) => Err(QueueInfrastructureError::new(
            account_limit_deferral(task_id, &reason),
            backoff.max(QUOTA_RETRY_MIN_BACKOFF),
        )),
        Ok(Err(e)) => {
            let backoff = if matches!(e, hot::db::TaskError::QuotaExceeded(_)) {
                backoff.max(QUOTA_RETRY_MIN_BACKOFF)
            } else {
                backoff
            };
            Err(QueueInfrastructureError::new(
                format!("failed to atomically claim task {}: {}", task_id, e),
                backoff,
            ))
        }
        Err(_) => Err(QueueInfrastructureError::new(
            format!("timed out atomically claiming task {}", task_id),
            backoff,
        )),
    }
}

async fn acquire_container_slot(
    semaphore: Arc<Semaphore>,
    grace: std::time::Duration,
    backoff: std::time::Duration,
) -> Result<tokio::sync::OwnedSemaphorePermit, QueueInfrastructureError> {
    match tokio::time::timeout(grace, semaphore.acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_)) => Err(QueueInfrastructureError::new(
            "container task semaphore closed",
            backoff,
        )),
        Err(_) => Err(QueueInfrastructureError::new(
            "container task slot unavailable; deferring to free claim slot",
            backoff,
        )),
    }
}

/// Acquire a slot against the total-live-VM-executions cap. The returned
/// owned permit must be moved into the execution's `spawn_blocking` closure
/// so a detached (timed-out) thread keeps holding it until the thread itself
/// exits. Saturation defers the queue message for an infrastructure retry,
/// exactly like the container cap's admission behavior.
async fn acquire_blocking_execution_slot(
    slots: Arc<Semaphore>,
    grace: std::time::Duration,
    backoff: std::time::Duration,
) -> Result<tokio::sync::OwnedSemaphorePermit, QueueInfrastructureError> {
    match tokio::time::timeout(grace, slots.acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_)) => Err(QueueInfrastructureError::new(
            "blocking execution limiter closed",
            backoff,
        )),
        Err(_) => Err(QueueInfrastructureError::new(
            "blocking execution slot unavailable; deferring to free claim slot",
            backoff,
        )),
    }
}

fn task_status_is_terminal(status_id: i16) -> bool {
    matches!(
        TaskStatus::from_id(status_id),
        Some(
            TaskStatus::Completed
                | TaskStatus::Failed
                | TaskStatus::Cancelled
                | TaskStatus::TimedOut
        )
    )
}

/// Process a single task request. A panic anywhere in processing fails the
/// task through [`guard_task_panics`] instead of unwinding into the
/// processor loop.
#[allow(clippy::too_many_arguments)]
async fn process_task(
    request: TaskRequest,
    db: Arc<DatabasePool>,
    task_queue: Arc<ProcessingQueue<TaskRequest>>,
    stream_publisher: Arc<StreamPubSub>,
    bytecode_cache: Arc<BytecodeCache>,
    code_semaphore: Arc<hot::run_slots::RunSlots>,
    blocking_execution_slots: Arc<Semaphore>,
    container_semaphore: Arc<Semaphore>,
    container_budget: Arc<resource_budget::ResourceBudget>,
    worker_conf: Val,
    event_publisher: Option<Arc<dyn EventPublisher>>,
    boxes: Arc<BoxRuntime>,
    data_vol_base: Arc<std::path::PathBuf>,
    box_defaults: Arc<box_limits::BoxDefaults>,
    usage_stats_cache: UsageStatsCache,
    execution_services: Arc<TaskExecutionServices>,
    coordinator: Arc<shutdown::TaskShutdownCoordinator>,
    task_lease: Arc<dyn task_lease::TaskLease>,
    queue_timing: QueueLeaseTiming,
    worker_id: String,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let ownership = TaskOwnership::default();
    let recovery = PanicRecovery {
        request: request.clone(),
        db: Arc::clone(&db),
        stream_publisher: Arc::clone(&stream_publisher),
        coordinator: Arc::clone(&coordinator),
        boxes: Arc::clone(&boxes),
        worker_id: worker_id.clone(),
    };
    let processing = process_task_inner(
        request,
        db,
        task_queue,
        stream_publisher,
        bytecode_cache,
        code_semaphore,
        blocking_execution_slots,
        container_semaphore,
        container_budget,
        worker_conf,
        event_publisher,
        boxes,
        data_vol_base,
        box_defaults,
        usage_stats_cache,
        execution_services,
        coordinator,
        task_lease,
        queue_timing,
        worker_id,
        ownership.clone(),
    );
    guard_task_panics(&recovery, &ownership, processing).await
}

/// How far one delivery got toward owning its task, so a panic is recovered
/// only by the delivery that owns it.
#[derive(Clone, Default)]
struct TaskOwnership {
    /// The delivery registered the task as in flight on this worker.
    registered: Arc<AtomicBool>,
    /// The delivery also holds the task's lease: no other delivery, on any
    /// worker, is processing it.
    leased: Arc<AtomicBool>,
    /// Set once this delivery's own terminal write committed durably to the DB,
    /// allowing the postcondition check to skip a redundant `Task::is_terminal`.
    terminal_persisted: Arc<AtomicBool>,
    /// The lease itself. It lives here rather than in `process_task_inner`
    /// so a panic unwinding out of processing doesn't release it: recovery
    /// runs while the delivery still owns the task, and dropping the guard
    /// afterwards releases the lease.
    lease: Arc<parking_lot::Mutex<Option<task_lease::TaskLeaseGuard>>>,
}

/// What [`guard_task_panics`] needs to fail a task whose processing panicked.
struct PanicRecovery {
    /// The request as it came off the queue.
    request: TaskRequest,
    db: Arc<DatabasePool>,
    stream_publisher: Arc<StreamPubSub>,
    coordinator: Arc<shutdown::TaskShutdownCoordinator>,
    /// Read when recovering rather than when processing starts: the backend
    /// can connect in between, and the executor it installs, which never
    /// changes after, is the one that started any box to reap.
    boxes: Arc<BoxRuntime>,
    worker_id: String,
}

/// Run one delivery's processing and fail its task if processing panics.
///
/// Unwinding out of `process_task` would leave the task registered as in
/// flight on this worker, so every redelivery is dropped as a duplicate, and
/// its row queued or running until the worker restarts; it would also end
/// the processor loop that claimed it. The delivery that owns the task (it
/// holds the lease) instead unregisters it, reaps any container it started,
/// and fails the row with the panic's location but not its message, which
/// may carry values. A delivery that panicked before owning the task leaves
/// the row alone and returns an error, so the queue's poison-message budget
/// retries it and dead-lettering fails it.
async fn guard_task_panics<F>(
    recovery: &PanicRecovery,
    ownership: &TaskOwnership,
    processing: F,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    F: std::future::Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>>,
{
    let panic = match hot::lang::user_code::run_user_code_async("task worker", processing).await {
        Ok(result) => return result,
        Err(panic) => panic,
    };
    let request = &recovery.request;
    let location = panic.location.as_deref().unwrap_or("<unknown>");
    tracing::error!(
        task_id = %request.task_id,
        function = %request.function_name,
        task_type = %request.task_type,
        location,
        "Task processing panicked"
    );
    let Ok(task_id) = Uuid::parse_str(&request.task_id) else {
        return Err("task processing panicked".into());
    };
    if ownership.registered.load(Ordering::Acquire) {
        recovery.coordinator.unregister_task(&task_id);
    }
    if !ownership.leased.load(Ordering::Acquire) {
        return Err(format!("task processing panicked at {location}").into());
    }
    // Held until recovery returns, so no other delivery can take the task
    // over while this one reaps its containers and fails its row.
    let _lease = ownership.lease.lock().take();

    if request.task_type == "container"
        && let Some(executor) = recovery.boxes.executor()
    {
        let reap = async {
            executor.cleanup_task_containers(&request.task_id).await;
            executor.cleanup_after_timeout(&request.task_id, true).await;
        };
        if !bounded_cleanup(KATA_TIMEOUT_CLEANUP_ENVELOPE, reap).await {
            tracing::warn!(task_id = %task_id, "Container cleanup after a task panic timed out");
        }
    }

    let db = recovery.db.as_ref();
    let task = match tokio::time::timeout(DB_CALL_TIMEOUT, Task::get(db, &task_id)).await {
        Ok(Ok(task)) => task,
        Ok(Err(db::TaskError::NotFound)) => return Ok(()),
        Ok(Err(e)) => return Err(Box::new(e)),
        Err(_) => return Err("timed out reading a panicked task".into()),
    };
    let env_id = task.env_id;
    let env = match tokio::time::timeout(DB_CALL_TIMEOUT, Env::get_env_uncached(db, &env_id)).await
    {
        Ok(Ok(env)) => env,
        Ok(Err(e)) => {
            return Err(Box::new(QueueInfrastructureError::new(
                format!("could not resolve panicked task environment: {e}"),
                std::time::Duration::from_secs(5),
            )));
        }
        Err(_) => {
            return Err(Box::new(QueueInfrastructureError::new(
                "timed out resolving panicked task environment",
                std::time::Duration::from_secs(5),
            )));
        }
    };
    let scoped_db = db.with_scope(DatabaseScope::Environment {
        org_id: env.org_id,
        env_id,
    });
    let db = &scoped_db;

    let mut error = task_failure_json(
        "Task worker failed internally while processing this task",
        Some(serde_json::json!({"panic": true, "location": location})),
    );
    if let Some(map) = error.as_object_mut() {
        map.insert("compute-units".into(), serde_json::json!(0));
    }

    // Fail a row this worker claimed, or one still queued; a row another
    // worker now runs, or a terminal one, is not this delivery's to touch.
    let persisted = if task.task_status_id == TaskStatus::Queued.as_id() {
        match tokio::time::timeout(
            DB_CALL_TIMEOUT,
            Task::fail_if_queued(db, &task_id, Some(&error)),
        )
        .await
        {
            Ok(Ok(true)) => {
                complete_task_with_event(
                    db,
                    &recovery.stream_publisher,
                    &task_id,
                    env_id,
                    task.stream_id,
                    &task.function_name,
                    &task.task_type,
                    TaskStatus::Failed,
                    Some(&error),
                    Some(0),
                    None,
                )
                .await
            }
            Ok(Ok(false)) => false,
            Ok(Err(e)) => {
                tracing::warn!(task_id = %task_id, "Failed to fail panicked queued task: {}", e);
                false
            }
            Err(_) => {
                tracing::warn!(task_id = %task_id, "Timed out failing panicked queued task");
                false
            }
        }
    } else if task.task_status_id == TaskStatus::Running.as_id()
        && task.worker_id.as_deref() == Some(recovery.worker_id.as_str())
    {
        complete_task_with_event(
            db,
            &recovery.stream_publisher,
            &task_id,
            env_id,
            task.stream_id,
            &task.function_name,
            &task.task_type,
            TaskStatus::Failed,
            Some(&error),
            Some(0),
            Some(recovery.worker_id.as_str()),
        )
        .await
    } else {
        return Ok(());
    };
    if persisted {
        publish_task_alert(
            db,
            Some(env.org_id),
            env_id,
            &task_id,
            "task:failed",
            &error,
        )
        .await;
        if task.task_type == "container" {
            finish_container_task_run(db, env_id, task_id).await;
        }
        return Ok(());
    }
    let terminal = matches!(
        tokio::time::timeout(DB_CALL_TIMEOUT, Task::get(db, &task_id)).await,
        Ok(Ok(task)) if task_status_is_terminal(task.task_status_id)
    );
    if terminal {
        Ok(())
    } else {
        Err(Box::new(QueueInfrastructureError::new(
            "could not fail a panicked task",
            std::time::Duration::from_secs(5),
        )))
    }
}

/// The body of [`process_task`].
#[allow(clippy::too_many_arguments)]
async fn process_task_inner(
    request: TaskRequest,
    db: Arc<DatabasePool>,
    task_queue: Arc<ProcessingQueue<TaskRequest>>,
    stream_publisher: Arc<StreamPubSub>,
    bytecode_cache: Arc<BytecodeCache>,
    code_semaphore: Arc<hot::run_slots::RunSlots>,
    blocking_execution_slots: Arc<Semaphore>,
    container_semaphore: Arc<Semaphore>,
    container_budget: Arc<resource_budget::ResourceBudget>,
    worker_conf: Val,
    event_publisher: Option<Arc<dyn EventPublisher>>,
    boxes: Arc<BoxRuntime>,
    data_vol_base: Arc<std::path::PathBuf>,
    box_defaults: Arc<box_limits::BoxDefaults>,
    usage_stats_cache: UsageStatsCache,
    execution_services: Arc<TaskExecutionServices>,
    coordinator: Arc<shutdown::TaskShutdownCoordinator>,
    task_lease: Arc<dyn task_lease::TaskLease>,
    queue_timing: QueueLeaseTiming,
    worker_id: String,
    ownership: TaskOwnership,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let task_id = Uuid::parse_str(&request.task_id)?;
    let stream_id = Uuid::parse_str(&request.stream_id)?;
    let env_id = Uuid::parse_str(&request.env_id)?;
    let build_id = Uuid::parse_str(&request.build_id)?;
    let bundle_lease = BUNDLE_EXTRACTIONS.lease(build_id);
    let infra_retry_backoff_ms = worker_conf
        .get_int_or_default("queue.infra-retry-backoff-ms", 1_000)
        .max(0) as u64;

    let (task, joined_env_info) = match load_task_with_env_for_execution(
        &db,
        &task_id,
        infra_retry_backoff_ms,
    )
    .await
    {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            tracing::error!(
                task_id = %task_id,
                "Rejecting task queue message with no matching DB row",
            );
            return Ok(());
        }
        Err(e) => {
            tracing::warn!(
                task_id = %task_id,
                backoff_ms = infra_retry_backoff_ms,
                "Failed to load task before execution; leaving its queue message unacknowledged: {}", e,
            );
            return Err(e);
        }
    };

    match task_message_should_execute(&db, &task, &coordinator, &worker_id, infra_retry_backoff_ms)
        .await
    {
        Ok(true) => {}
        Err(e) => {
            tracing::warn!(
                task_id = %task_id,
                owner = ?task.worker_id,
                "Task is still running; withholding queue ACK until it is terminal"
            );
            return Err(Box::new(e));
        }
        Ok(false) => {
            tracing::info!(
                task_id = %task_id,
                status = %task.status,
                "Task is no longer queued, skipping duplicate queue message"
            );
            return Ok(());
        }
    }

    if let Err(e) = validate_task_request_matches_db(&request, &task, env_id, stream_id, build_id) {
        tracing::error!(
            task_id = %task_id,
            "Rejecting task queue message that does not match DB row: {}", e,
        );
        return Ok(());
    }

    // A box task waits in the queue while the box backend has not answered.
    // Decide that from the row alone, before the writes, the lease and the
    // slot below: the task comes back for as long as the backend is down,
    // perhaps hours, and so do all the box tasks queued behind it.
    if task.task_type == "container" {
        let image = task
            .args
            .as_ref()
            .and_then(|args| args.get("image"))
            .and_then(|image| image.as_str())
            .unwrap_or_default();
        if let ContainerTaskAdmission::Defer(reason) =
            admit_container_task(&task.function_name, &worker_conf, image, &boxes)
        {
            return Err(defer_box_task(&db, &task, &boxes, &worker_conf, reason).await);
        }
    }

    tracing::info!(
        task_id = %task_id,
        function = %request.function_name,
        task_type = %request.task_type,
        "Processing task"
    );

    // Queue fields are claims, never runtime authority. Rebuild the complete
    // request from durable task/build/project ownership before side effects.
    let pre_claim_backoff = std::time::Duration::from_millis(infra_retry_backoff_ms);
    let env_info = joined_env_info.ok_or_else(|| {
        // An environment that is not found defers as it always has.
        pre_claim_lookup_error(
            "Cannot resolve task environment",
            hot::db::EnvError::NotFound,
            true,
            pre_claim_backoff,
        )
    })?;
    if request
        .org_id
        .as_deref()
        .is_some_and(|id| id.parse::<Uuid>().ok() != Some(env_info.org_id))
    {
        tracing::error!(
            task_id = %task_id,
            claimed_org_id = ?request.org_id,
            actual_org_id = %env_info.org_id,
            "Dropping task queue message whose org_id does not match durable ownership"
        );
        return Ok(());
    }
    if !env_info.admitted {
        release_reconcile_hold_off(&db, &task).await;
        return Ok(()); // Durable queued task is rediscovered after reactivation.
    }
    // Timing is recorded by a delivery that got as far as trying to claim the
    // box. One that has been here before and would only be turned away again
    // goes back before the build load, the writes, the lease and the slot. A
    // first delivery takes the full path, so an error in the box itself is
    // reported at once, whatever the account is running.
    let waited = task.task_type == "container" && task.timing.is_some();
    if waited
        && let Some(limit) = box_account_limit(&db, &task_id, env_id, |features| {
            let args = task.args.as_ref().unwrap_or(&serde_json::Value::Null);
            box_reservation(&box_limits::BoxLimits::resolve_with_defaults(
                features,
                args,
                &box_defaults,
            ))
        })
        .await
    {
        return Err(Box::new(
            defer_at_account_limit(
                &db,
                &task_queue,
                &task_id,
                limit,
                task.next_retry_at,
                &worker_conf,
            )
            .await,
        ));
    }
    let db = Arc::new(db.with_scope(DatabaseScope::Environment {
        org_id: env_info.org_id,
        env_id: env_info.env_id,
    }));
    let (build, project) = Build::get_build_with_project_including_inactive(&db, &task.build_id)
        .await
        .map_err(|error| {
            let transient =
                matches!(&error, hot::db::BuildError::Database(e) if db::is_unavailable_error(e));
            pre_claim_lookup_error(
                "Cannot load task build",
                error,
                transient,
                pre_claim_backoff,
            )
        })?;
    let project = project.ok_or_else(|| {
        pre_claim_lookup_error(
            "Cannot load task project",
            hot::db::ProjectError::NotFound,
            false,
            pre_claim_backoff,
        )
    })?;
    if project.env_id != task.env_id {
        return Err("Task build does not belong to durable task environment".into());
    }
    if !project.active {
        // As for an environment that is not admitted: the row stays queued
        // and is rediscovered once the project is active again.
        release_reconcile_hold_off(&db, &task).await;
        return Ok(());
    }
    // During a rolling upgrade, a code task of a build made by a newer Hot of
    // this major version waits for a newer task worker instead of failing.
    // One no newer task worker took in time fails below, saying so.
    if task.task_type != "container"
        && build_awaits_newer_runtime(&build)
        && chrono::Utc::now() - task.created_at < NEWER_RUNTIME_WAIT
    {
        tracing::info!(
            task_id = %task_id,
            build_id = %build.build_id,
            engine_version = ?build.engine_version,
            "Task build needs a newer Hot runtime; deferring it to a newer task worker"
        );
        return Err(Box::new(QueueInfrastructureError::new(
            "task build needs a newer Hot runtime",
            std::time::Duration::from_millis(infra_retry_backoff_ms.max(5_000)),
        )));
    }
    let mut request = synthesize_task_request_from_row(&task);
    request.org_id = Some(env_info.org_id.to_string());
    request.project_id = Some(project.project_id.to_string());
    request.project_name = Some(project.name.clone());
    let timeout_ms = request.timeout_ms;

    let queue_wait_ms = queue_timing.queue_wait.as_millis().min(i64::MAX as u128) as i64;
    let publish_wait_ms = queue_timing.enqueued_at.map(|enqueued_at| {
        enqueued_at
            .signed_duration_since(task.created_at)
            .num_milliseconds()
            .max(0)
    });
    let initial_timing = serde_json::json!({
        "queue_backend": queue_backend_label(&task_queue),
        "enqueued_at": queue_timing.enqueued_at.map(|value| value.to_rfc3339()),
        "claimed_at": queue_timing.claimed_at.to_rfc3339(),
        // The row, environment, admission, build and project reads are done.
        "admitted_at": chrono::Utc::now().to_rfc3339(),
        "publish_wait_ms": publish_wait_ms,
        "queue_wait_ms": if queue_timing.redelivered { None } else { Some(queue_wait_ms) },
        "retry_queue_age_ms": if queue_timing.redelivered { Some(queue_wait_ms) } else { None },
        "redelivered": queue_timing.redelivered,
    });
    // For Postgres code tasks, `initial_timing` is folded directly into the
    // atomic claim `UPDATE task` below (saving a full PG tx + triggers); keep
    // the pre-claim write for container tasks and SQLite.
    if request.task_type == "container" || !matches!(db.as_ref(), DatabasePool::Postgres(_)) {
        match tokio::time::timeout(
            TASK_TIMING_DB_TIMEOUT,
            Task::set_timing(&db, &task_id, &initial_timing),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(task_id = %task_id, "Failed to persist task queue timing: {}", e);
            }
            Err(_) => {
                tracing::warn!(task_id = %task_id, "Task queue timing write timed out; continuing");
            }
        }
    }

    // Register with shutdown coordinator for graceful drain. We stash the
    // full original TaskRequest so the coordinator can re-enqueue an
    // identical retry copy if SIGTERM arrives mid-execution.
    //
    // `try_register_task` also serves as an in-process dedup gate: if the
    // queue redelivers a task_id that's still in flight from a previous
    // dispatch (XAUTOCLAIM reviving a stale PEL entry, a producer with a
    // stuck retry loop, etc.), the second dispatch is silently dropped
    // here. Without this guard, two concurrent runs of the same task_id
    // race on shared per-task resources — most visibly on the bind-mount
    // path of the data volume, where one run's cleanup yanks the
    // directory out from under its sibling and Docker reports
    // `failed to fulfil mount request: ... no such file or directory`.
    if coordinator.is_shutting_down() {
        return Err(Box::new(QueueInfrastructureError::new(
            "Task worker is shutting down; deferring task before registration",
            std::time::Duration::from_millis(infra_retry_backoff_ms.max(1_000)),
        )));
    }
    let container_shutdown_cancel =
        (request.task_type == "container").then(|| Arc::new(AtomicBool::new(false)));
    if !coordinator.try_register_task(shutdown::ActiveTask {
        task_id,
        env_id,
        stream_id,
        function_name: request.function_name.clone(),
        task_type: request.task_type.clone(),
        cancel_token: container_shutdown_cancel.clone(), // Updated by process_code_task after VM spawn
        original_request: request.clone(),
    }) {
        if coordinator.is_shutting_down() {
            return Err(Box::new(QueueInfrastructureError::new(
                "Task worker is shutting down; deferring task",
                std::time::Duration::from_millis(infra_retry_backoff_ms.max(1_000)),
            )));
        }
        tracing::warn!(
            task_id = %task_id,
            function = %request.function_name,
            task_type = %request.task_type,
            "Skipping duplicate dispatch — task is already in flight on this worker"
        );
        return Ok(());
    }
    ownership.registered.store(true, Ordering::Release);

    // Cross-pod mutual exclusion. The in-process `try_register_task` above
    // catches duplicate dispatches inside this worker, but cannot see across
    // pod boundaries. Without this lease, `XAUTOCLAIM` reclaiming a
    // long-running task's PEL entry to a sibling pod would let both pods
    // run the same `task_id` concurrently — both would write results to the
    // DB, both would publish completion events, and any per-task external
    // side effect would happen twice. See `task_lease.rs` module docs.
    //
    // Acquire failure modes:
    //   - `Ok(None)` (sibling owns it): ACK and walk away. We're not the
    //     rightful processor for this dispatch.
    //   - `Err(_)` (transport): do not ACK/drop and do not consume poison
    //     message retry budget. Surface a queue infrastructure retry so the
    //     queue can defer and requeue the message as fresh work.
    //
    // The guard is held in `ownership` for the rest of `process_task` — its
    // `Drop` releases the lease once processing returns, or once recovery
    // from a panic in it has finished.
    let lease_guard = match task_lease
        .try_acquire(task_id, task_lease::DEFAULT_LEASE_TTL)
        .await
    {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            tracing::warn!(
                task_id = %task_id,
                function = %request.function_name,
                task_type = %request.task_type,
                worker_id = %worker_id,
                "Skipping duplicate dispatch — task lease held by sibling worker"
            );
            coordinator.unregister_task(&task_id);
            return Ok(());
        }
        Err(e) => {
            tracing::warn!(
                task_id = %task_id,
                error = %e,
                backoff_ms = infra_retry_backoff_ms,
                "Task lease acquire failed; deferring queue message for infrastructure retry"
            );
            coordinator.unregister_task(&task_id);
            return Err(Box::new(QueueInfrastructureError::new(
                format!("task lease acquire failed: {}", e),
                std::time::Duration::from_millis(infra_retry_backoff_ms),
            )));
        }
    };
    let lease_lost_notify = lease_guard.lost_notify();
    *ownership.lease.lock() = Some(lease_guard);
    ownership.leased.store(true, Ordering::Release);
    // Counted from here, as this delivery owns its task and runs it: one
    // dropped as a duplicate or deferred above is not work, and counting it
    // would keep an idle task host from retiring (see slot_status).
    let _running = TASK_ACTIVITY.start();

    let terminal_state_db = Arc::clone(&db);
    // What the lease-loss arm below needs to stop a container task's
    // containers once it has dropped the future that watched them.
    let abandoned_container =
        (request.task_type == "container").then(|| (Arc::clone(&boxes), request.task_id.clone()));
    let execute_task = async {
        if request.task_type == "container" {
            // Keep the explicit/derived container max as a hard task count in
            // addition to the per-task memory/disk admission budget.
            let _permit = match acquire_container_slot(
                Arc::clone(&container_semaphore),
                CONTAINER_SLOT_ACQUIRE_GRACE,
                std::time::Duration::from_millis(infra_retry_backoff_ms),
            )
            .await
            {
                Ok(permit) => permit,
                Err(e) => {
                    tracing::warn!(
                        task_id = %task_id,
                        backoff_ms = infra_retry_backoff_ms,
                        "Container task slot unavailable within grace window; deferring queue message"
                    );
                    return Err(Box::new(e) as Box<dyn std::error::Error + Send + Sync>);
                }
            };
            let _bundle_lease = bundle_lease;
            let run_db = Arc::clone(&db);
            let result = process_container_task(
                request,
                task_id,
                env_id,
                stream_id,
                build_id,
                timeout_ms,
                db,
                task_queue,
                stream_publisher,
                boxes,
                container_budget,
                data_vol_base,
                worker_conf,
                box_defaults,
                usage_stats_cache,
                execution_services,
                queue_timing,
                worker_id.clone(),
                waited,
            )
            .await;
            finish_container_task_run(&run_db, env_id, task_id).await;
            result
        } else {
            // Acquire the blocking-execution slot FIRST so waiting on detached
            // timed-out VM threads never holds a code concurrency permit or CPU
            // `RunSlot`, and still runs before `claim_task_for_execution` so
            // saturation defers a queued message instead of stranding a running
            // row.
            let capacity_wait_started = std::time::Instant::now();
            let blocking_execution_permit = match acquire_blocking_execution_slot(
                Arc::clone(&blocking_execution_slots),
                BLOCKING_SLOT_ACQUIRE_GRACE,
                std::time::Duration::from_millis(infra_retry_backoff_ms),
            )
            .await
            {
                Ok(permit) => permit,
                Err(e) => {
                    tracing::warn!(
                        task_id = %task_id,
                        backoff_ms = infra_retry_backoff_ms,
                        available_permits = blocking_execution_slots.available_permits(),
                        "Blocking execution slot unavailable within grace window; detached timed-out VM threads are holding the permits — deferring queue message"
                    );
                    return Err(Box::new(e) as Box<dyn std::error::Error + Send + Sync>);
                }
            };
            // Concurrency gate enforcing `code_max` (kept separate from CPU
            // `RunSlots` so I/O-bound tasks can exceed `cpu_limit` without
            // holding CPU slots during async DB/Redis/blob setup).
            let _code_max_permit = if let Some(code_max_slots) =
                execution_services.code_max_slots().cloned()
            {
                match tokio::time::timeout(CODE_SLOT_ACQUIRE_GRACE, code_max_slots.acquire_owned())
                    .await
                {
                    Ok(Ok(permit)) => Some(permit),
                    Ok(Err(_)) | Err(_) => {
                        tracing::warn!(
                            task_id = %task_id,
                            backoff_ms = infra_retry_backoff_ms,
                            "Code task slot unavailable within grace window; deferring queue message to free claim slot"
                        );
                        return Err(Box::new(QueueInfrastructureError::new(
                            "code task slot unavailable; deferring to free claim slot",
                            std::time::Duration::from_millis(infra_retry_backoff_ms),
                        ))
                            as Box<dyn std::error::Error + Send + Sync>);
                    }
                }
            } else {
                None
            };
            let capacity_wait_ms = capacity_wait_started
                .elapsed()
                .as_millis()
                .min(i64::MAX as u128) as i64;

            match claim_task_for_execution_with_timing(
                &db,
                &task_id,
                &worker_id,
                std::time::Duration::from_millis(infra_retry_backoff_ms),
                hot::db::task::TaskQuotaReservation {
                    compute_units: 0,
                    duration_ms: timeout_ms.min(i64::MAX as u64) as i64,
                },
                matches!(db.as_ref(), DatabasePool::Postgres(_)).then_some(&initial_timing),
            )
            .await
            {
                Ok(TaskClaim::Claimed) => {}
                Ok(TaskClaim::NotClaimable) => return Ok(()),
                Ok(TaskClaim::Refused(reason)) => {
                    fail_refused_task(
                        &db,
                        &stream_publisher,
                        &request,
                        &task_id,
                        env_id,
                        stream_id,
                        &reason,
                    )
                    .await;
                    return Ok(());
                }
                Err(e) => {
                    return Err(Box::new(e) as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            // One claim-anchored wall-clock deadline covers every subsequent
            // setup step and the VM execution itself.
            let task_deadline =
                tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);

            process_code_task(
                request,
                task_id,
                stream_id,
                env_id,
                build_id,
                env_info.org_id,
                build,
                project,
                bundle_lease,
                timeout_ms,
                task.retry_attempt,
                RetryConfig::from_meta(task.options.as_ref()),
                db,
                task_queue,
                stream_publisher,
                bytecode_cache,
                worker_conf,
                event_publisher,
                execution_services,
                Arc::clone(&coordinator),
                queue_timing.claimed_at,
                capacity_wait_ms,
                worker_id.clone(),
                blocking_execution_permit,
                task_deadline,
                code_semaphore,
                Arc::clone(&ownership.terminal_persisted),
            )
            .await
        }
    };

    let wait_container_shutdown = async {
        match &container_shutdown_cancel {
            Some(token) => loop {
                if token.load(Ordering::Acquire) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            },
            None => std::future::pending::<()>().await,
        }
    };
    let result = tokio::select! {
        biased;
        () = async {
            match &lease_lost_notify {
                Some(notify) => notify.notified().await,
                None => std::future::pending::<()>().await,
            }
        } => {
            coordinator.cancel_task(&task_id);
            tracing::warn!(
                task_id = %task_id,
                backoff_ms = infra_retry_backoff_ms,
                "Task lease lost while processing; cancelling local work and deferring queue message"
            );
            // Choosing this arm dropped `execute_task`. A code task's VM
            // stops on its cancel token. A container has none: it would
            // run on, unwatched, with its slot, budget and data volume
            // already released, so stop it before the row is released.
            if let Some((boxes, trace_id)) = &abandoned_container {
                stop_abandoned_task_containers(boxes, trace_id).await;
            }
            Err(Box::new(QueueInfrastructureError::new(
                "task lease lost while processing",
                std::time::Duration::from_millis(infra_retry_backoff_ms),
            )) as Box<dyn std::error::Error + Send + Sync>)
        }
        () = wait_container_shutdown => {
            // Shutdown finalized this container's infra-retry and signalled
            // cancellation: stop the local container so a non-terminating
            // restart cannot leave it running alongside its retry.
            tracing::info!(
                task_id = %task_id,
                "Stopping local container after shutdown drain finalized infra-retry"
            );
            if let Some((boxes, trace_id)) = &abandoned_container {
                stop_abandoned_task_containers(boxes, trace_id).await;
            }
            finish_container_task_run(&terminal_state_db, env_id, task_id).await;
            Ok(())
        }
        result = execute_task => {
            if ownership
                .lease
                .lock()
                .as_ref()
                .is_some_and(task_lease::TaskLeaseGuard::is_lost)
            {
                coordinator.cancel_task(&task_id);
                tracing::warn!(
                    task_id = %task_id,
                    backoff_ms = infra_retry_backoff_ms,
                    "Task completed after lease loss; deferring queue message instead of acknowledging"
                );
                Err(Box::new(QueueInfrastructureError::new(
                    "task lease lost before completion acknowledgement",
                    std::time::Duration::from_millis(infra_retry_backoff_ms),
                )) as Box<dyn std::error::Error + Send + Sync>)
            } else {
                result
            }
        }
    };

    // The task stays registered until its row is released below. Every
    // processor of this worker shares one worker ID, and the release is keyed
    // on it: unregistered first, another processor here could register and
    // claim a redelivered copy, and the late release would then clear the
    // owner of that fresh claim, whose fenced terminal write is rejected.
    if result.is_ok() {
        let terminal_is_durable = ownership.terminal_persisted.load(Ordering::Acquire)
            || matches!(
                tokio::time::timeout(
                    DB_CALL_TIMEOUT,
                    Task::is_terminal(&terminal_state_db, &task_id)
                )
                .await,
                Ok(Ok(true))
            );
        if !terminal_is_durable {
            tracing::error!(
                task_id = %task_id,
                "Task execution ended without a durable terminal DB state; withholding queue ACK"
            );
            match tokio::time::timeout(
                DB_CALL_TIMEOUT,
                Task::release_worker(&terminal_state_db, &task_id, &worker_id),
            )
            .await
            {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    tracing::info!(task_id = %task_id, "Task worker ownership changed concurrently; nothing to release");
                }
                Ok(Err(e)) => {
                    tracing::warn!(task_id = %task_id, "Failed to release task worker ownership: {}", e);
                }
                Err(_) => {
                    tracing::warn!(task_id = %task_id, "Timed out releasing task worker ownership");
                }
            }
            coordinator.unregister_task(&task_id);
            return Err(Box::new(QueueInfrastructureError::new(
                "task terminal state was not persisted",
                std::time::Duration::from_millis(infra_retry_backoff_ms.max(5_000)),
            )));
        }
    } else {
        // An error (a lost lease, a failed setup step) can also end
        // processing with the row still running and owned by this worker.
        release_unfinished_task(&terminal_state_db, &task_id, &worker_id).await;
    }
    coordinator.unregister_task(&task_id);
    result
}

/// Release a task this worker claimed and stopped processing without a
/// terminal state. Nothing here runs it any more, but the batch heartbeat
/// would keep its row `running`, and every redelivery deferred, for as long
/// as this worker lives. Released, the zombie reaper reconciles it. A row
/// this worker never claimed, or one already terminal, is left as it is.
/// Returns whether a row was released.
async fn release_unfinished_task(db: &DatabasePool, task_id: &Uuid, worker_id: &str) -> bool {
    match tokio::time::timeout(
        DB_CALL_TIMEOUT,
        Task::release_worker(db, task_id, worker_id),
    )
    .await
    {
        Ok(Ok(true)) => {
            tracing::warn!(
                task_id = %task_id,
                "Task processing failed with the task still running; released it for the zombie reaper"
            );
            true
        }
        Ok(Ok(false)) => false,
        Ok(Err(e)) => {
            tracing::warn!(task_id = %task_id, "Failed to release task worker ownership: {}", e);
            false
        }
        Err(_) => {
            tracing::warn!(task_id = %task_id, "Timed out releasing task worker ownership");
            false
        }
    }
}

/// Stop the containers of a task whose processing future was dropped while
/// they may be running, as nothing in this worker watches them any more.
/// Dropping the future skips the executor's own cleanup. Bounded like every
/// other cleanup; what it misses is left to orphan cleanup.
async fn stop_abandoned_task_containers(boxes: &BoxRuntime, trace_id: &str) {
    let Some(executor) = boxes.executor() else {
        return;
    };
    let reap = async {
        executor.cleanup_task_containers(trace_id).await;
        executor.cleanup_after_timeout(trace_id, true).await;
    };
    if !bounded_cleanup(KATA_TIMEOUT_CLEANUP_ENVELOPE, reap).await {
        tracing::warn!(
            task_id = trace_id,
            "Container cleanup after a lost task lease timed out"
        );
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_container_setup_timeout<G: Send>(
    db: &DatabasePool,
    stream_publisher: &StreamPubSub,
    task_queue: &ProcessingQueue<TaskRequest>,
    request: &TaskRequest,
    task_id: &Uuid,
    env_id: Uuid,
    stream_id: Uuid,
    org_id: Option<Uuid>,
    function_name: &str,
    task_type: &str,
    worker_id: &str,
    phase: &str,
    file_server_handle: Option<file_server::FileServerHandle>,
    data_volume: Option<data_volume::DataVolume>,
    resource_guard: G,
) {
    // Release shared admission capacity before doing best-effort persistence
    // and cleanup so a slow dependency cannot amplify the timeout into
    // process-wide head-of-line blocking.
    drop(resource_guard);

    let error = task_failure_json(
        &format!("Container task timed out during {phase}"),
        Some(serde_json::json!({"phase": phase})),
    );
    // A setup timeout is a terminal failure of THIS attempt exactly like the
    // runtime failure/timeout arms one await later: the user's retry budget
    // is honored the same way, the retry committed with the fenced terminal
    // write and enqueued only after it persisted.
    let persisted = complete_container_setup_with_retry(
        db,
        stream_publisher,
        task_id,
        env_id,
        stream_id,
        function_name,
        task_type,
        TaskStatus::TimedOut,
        Some(&error),
        Some(worker_id),
    )
    .await;
    if persisted {
        publish_task_alert(db, org_id, env_id, task_id, "task:failed", &error).await;
        enqueue_committed_retry(db, task_queue, task_id, request).await;
    }

    if let Some(handle) = file_server_handle
        && tokio::time::timeout(CONTAINER_KILL_TIMEOUT, handle.shutdown())
            .await
            .is_err()
    {
        tracing::warn!(task_id = %task_id, "file_server shutdown timed out after setup deadline");
    }
    if let Some(volume) = data_volume {
        cleanup_data_volume_with_timeout(task_id, volume).await;
    }
}

/// Why this worker won't run a container task row, if it won't. Only
/// `::hot::box/start` creates container tasks, after checking that Hot Box
/// is enabled and the image allowed; refuse any other row, and every row
/// while this worker has Hot Box turned off.
fn container_task_refusal(function_name: &str, worker_conf: &Val, image: &str) -> Option<String> {
    if function_name != hot::lang::hot::r#box::START_FUNCTION {
        Some(format!(
            "Container tasks start only through {}",
            hot::lang::hot::r#box::START_FUNCTION
        ))
    } else if !hot::lang::hot::r#box::is_box_enabled_from_conf(worker_conf) {
        Some("Hot Box is disabled on this task worker (hot.box.enabled is false)".to_string())
    } else if image.is_empty() {
        Some("Missing 'image' in container task args".to_string())
    } else {
        None
    }
}

/// How long the worker waits between attempts to reach a box backend that did
/// not answer at startup.
const BOX_BACKEND_RETRY: std::time::Duration = std::time::Duration::from_secs(15);

/// The longest a box task waits in the queue between deliveries while the box
/// backend has not answered, and so the longest one can wait after it does.
const BOX_DEFER_MAX: std::time::Duration = std::time::Duration::from_secs(120);

/// How long a box task waits in the queue before its next delivery while the
/// backend has not answered: half as long as the task has waited so far,
/// from [`BOX_BACKEND_RETRY`] up to [`BOX_DEFER_MAX`]. A deferral spends no
/// retry, so no queue counts it; the task's age grows the wait instead, on
/// every queue backend and across worker restarts.
fn box_deferral_backoff(
    waited: chrono::Duration,
    infra_retry_backoff_ms: u64,
) -> std::time::Duration {
    let half = waited.to_std().unwrap_or_default() / 2;
    half.clamp(BOX_BACKEND_RETRY, BOX_DEFER_MAX)
        .max(std::time::Duration::from_millis(infra_retry_backoff_ms))
}

/// When the queued-task reconciler may next take up a deferred box task,
/// or `None` while the hold-off already on the row covers this deferral.
///
/// The message stays in the queue all the time the backend is down, which
/// can be hours while the box pool does not fit, and the reconciler would
/// otherwise add another copy of the task each time the hold-off lapsed.
/// Every delivery leaves the row held past the message's next delivery and a
/// reconcile interval on top, so the message comes back before the hold-off
/// lapses even when the worker restarts, or code tasks keep the queue busy,
/// in between. A write holds it for three backoffs and an interval, which
/// still covers the next delivery's own backoff while the backoff grows, so
/// about every other deferral writes the row. If the message is lost, the
/// reconciler takes the task up again once the hold-off lapses.
fn box_deferral_reconcile_hold_off(
    now: chrono::DateTime<chrono::Utc>,
    held_until: Option<chrono::DateTime<chrono::Utc>>,
    backoff: std::time::Duration,
    reconcile_interval: chrono::Duration,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let backoff = chrono::Duration::from_std(backoff).unwrap_or(chrono::Duration::zero());
    if held_until.is_some_and(|until| until >= now + backoff + reconcile_interval) {
        return None;
    }
    Some(now + backoff * 3 + reconcile_interval)
}

/// Leave a queued box task in the queue, unclaimed and with no retry spent,
/// while the box backend has not answered: for this worker once it does, or
/// another worker with a backend. Returns the error that requeues it.
async fn defer_box_task(
    db: &DatabasePool,
    task: &Task,
    boxes: &BoxRuntime,
    worker_conf: &Val,
    reason: String,
) -> Box<dyn std::error::Error + Send + Sync> {
    let infra_retry_backoff_ms = worker_conf
        .get_int_or_default("queue.infra-retry-backoff-ms", 1_000)
        .max(0) as u64;
    let now = chrono::Utc::now();
    let backoff = box_deferral_backoff(now - task.created_at, infra_retry_backoff_ms);
    boxes.deferred.fetch_add(1, Ordering::Relaxed);
    tracing::debug!(
        task_id = %task.task_id,
        backend = %boxes.backend,
        backoff_ms = backoff.as_millis() as u64,
        "{reason}; deferring queue message"
    );
    hold_off_queued_reconcile(db, &task.task_id, task.next_retry_at, backoff, worker_conf).await;
    Box::new(QueueInfrastructureError::new(reason, backoff))
}

/// Keep the queued-task reconciler from adding a copy of a box whose message
/// comes back after `backoff` (see [`box_deferral_reconcile_hold_off`]).
async fn hold_off_queued_reconcile(
    db: &DatabasePool,
    task_id: &Uuid,
    held_until: Option<chrono::DateTime<chrono::Utc>>,
    backoff: std::time::Duration,
    worker_conf: &Val,
) {
    let reconcile_interval_secs = worker_conf
        .get_int_or_default("task.reconcile-interval-seconds", 30)
        .max(1);
    if let Some(next_check_at) = box_deferral_reconcile_hold_off(
        chrono::Utc::now(),
        held_until,
        backoff,
        chrono::Duration::seconds(reconcile_interval_secs),
    ) {
        defer_queued_reconcile(db, task_id, next_check_at).await;
    }
}

/// End the hold-off of a box whose message is about to be acknowledged while
/// its row stays queued, so the reconciler takes the row up as soon as its
/// account or project is active again.
async fn release_reconcile_hold_off(db: &DatabasePool, task: &Task) {
    let now = chrono::Utc::now();
    if task.task_type == "container" && task.next_retry_at.is_some_and(|until| until > now) {
        defer_queued_reconcile(db, &task.task_id, now).await;
    }
}

async fn defer_queued_reconcile(
    db: &DatabasePool,
    task_id: &Uuid,
    next_check_at: chrono::DateTime<chrono::Utc>,
) {
    match tokio::time::timeout(
        DB_CALL_TIMEOUT,
        Task::defer_queued_reconcile(db, task_id, next_check_at),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!(task_id = %task_id, "Failed to defer queued-task reconcile: {}", e);
        }
        Err(_) => {
            tracing::warn!(task_id = %task_id, "Timed out deferring queued-task reconcile");
        }
    }
}

/// The infrastructure retry behind a delivery's error, if it is one.
fn infrastructure_retry<'a>(
    error: &'a (dyn std::error::Error + Send + Sync + 'static),
) -> Option<&'a QueueInfrastructureError> {
    match error.downcast_ref::<hot::queue::QueueProcessingError>() {
        Some(hot::queue::QueueProcessingError::QueueError(inner)) => {
            inner.downcast_ref::<QueueInfrastructureError>()
        }
        Some(_) => None,
        None => error.downcast_ref::<QueueInfrastructureError>(),
    }
}

/// Whether a delivery's error is a box task [`defer_box_task`] left queued.
fn is_box_task_deferral(
    error: &(dyn std::error::Error + Send + Sync + 'static),
    boxes: &BoxRuntime,
) -> bool {
    infrastructure_retry(error).is_some_and(|infra| infra.to_string() == boxes.unavailable())
}

/// Whether a delivery's error is a task left queued because its account is
/// at a limit its own running tasks free (`TaskError::AccountLimit`). The
/// plan working as intended, so the processor loop does not log an error.
fn is_account_limit_deferral(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    infrastructure_retry(error)
        .is_some_and(|infra| infra.to_string().starts_with(ACCOUNT_LIMIT_DEFERRAL))
}

/// This worker's box executor, which it starts without when the backend does
/// not answer: Kata's executor needs the host's containerd and its devmapper
/// snapshotter, which do not run while the box pool does not fit on the data
/// disk, say, or not yet while the host boots. Code tasks need neither, so the
/// worker runs them, defers box tasks to the queue without claiming them
/// ([`admit_container_task`]), and keeps trying the backend in the background
/// ([`connect_box_backend`]). A deferral spends no retry budget, so a box task
/// waits for this host's backend, or runs on another host that has one.
struct BoxRuntime {
    backend: executor::Backend,
    executor: std::sync::OnceLock<Arc<executor::BoxExecutor>>,
    /// Box task deliveries deferred since the last attempt to reach the
    /// backend, for that attempt's warning.
    deferred: AtomicU64,
}

impl BoxRuntime {
    fn ready(backend: executor::Backend, executor: executor::BoxExecutor) -> Self {
        let boxes = Self::pending(backend);
        let _ = boxes.executor.set(Arc::new(executor));
        boxes
    }

    fn pending(backend: executor::Backend) -> Self {
        Self {
            backend,
            executor: std::sync::OnceLock::new(),
            deferred: AtomicU64::new(0),
        }
    }

    fn executor(&self) -> Option<Arc<executor::BoxExecutor>> {
        self.executor.get().cloned()
    }

    /// Why a box task waits while the backend has not answered.
    fn unavailable(&self) -> String {
        let reason = match self.backend {
            executor::Backend::Docker => "the Docker daemon does not answer on this host",
            #[cfg(all(target_os = "linux", feature = "kata"))]
            executor::Backend::Kata => {
                "Kata's backend did not start on this host (containerd, or its guest network or DNS setup)"
            }
        };
        format!("Hot Box is unavailable on this task worker: {reason}")
    }
}

/// Try the box backend every `retry` until it answers or the worker shuts
/// down, then run `on_ready` with its executor, the container recovery startup
/// skipped without one, and only then install it. Box tasks keep waiting until
/// recovery is done, as at startup: a box started during it could be taken for
/// an orphan and killed.
async fn connect_box_backend<C, F, R, RF>(
    boxes: &BoxRuntime,
    coordinator: &shutdown::TaskShutdownCoordinator,
    retry: std::time::Duration,
    mut connect: C,
    on_ready: R,
) where
    C: FnMut() -> F,
    F: std::future::Future<Output = executor::ExecutorResult<executor::BoxExecutor>>,
    R: FnOnce(Arc<executor::BoxExecutor>) -> RF,
    RF: std::future::Future<Output = ()>,
{
    let mut attempts = 1u64;
    loop {
        tokio::time::sleep(retry).await;
        if coordinator.is_shutting_down() {
            return;
        }
        attempts += 1;
        match connect().await {
            Ok(executor) => {
                let executor = Arc::new(executor);
                tracing::info!(
                    backend = %boxes.backend,
                    attempts,
                    "Box backend connected; recovering containers before box tasks run"
                );
                on_ready(Arc::clone(&executor)).await;
                if boxes.executor.set(executor).is_ok() {
                    tracing::info!(
                        backend = %boxes.backend,
                        "Box tasks run on this task worker again"
                    );
                }
                return;
            }
            // One warning an attempt while box tasks wait, which says why:
            // each deferral logs only at debug.
            Err(error) => match boxes.deferred.swap(0, Ordering::Relaxed) {
                0 => {
                    tracing::debug!(backend = %boxes.backend, attempts, %error, "Box backend still unavailable");
                }
                deferred => {
                    tracing::warn!(
                        backend = %boxes.backend,
                        attempts,
                        %error,
                        deferred,
                        retry_secs = retry.as_secs(),
                        "{}; box tasks wait in the queue",
                        boxes.unavailable()
                    );
                }
            },
        }
    }
}

/// Startup's container recovery, which needs the box executor: settle
/// cancelled executions, adopt or clean up containers a previous worker left,
/// clean up stale data volumes not mounted by adopted containers, and watch
/// the ones adopted.
async fn recover_containers(
    executor: &Arc<executor::BoxExecutor>,
    db: &Arc<DatabasePool>,
    stream_publisher: &Arc<StreamPubSub>,
    task_queue: &Arc<ProcessingQueue<TaskRequest>>,
    coordinator: &Arc<shutdown::TaskShutdownCoordinator>,
    worker_id: &str,
    data_vol_base: &std::path::Path,
) {
    cancellation_quota::reap(db, executor, coordinator, worker_id).await;

    let adoption = adopt_orphaned_containers(
        executor,
        db,
        stream_publisher,
        task_queue,
        coordinator,
        worker_id,
    )
    .await;
    // After adoption, so a relay whose box was adopted stays.
    executor.sweep_box_relays().await;

    // Clean up orphaned data volumes only after container adoption has
    // identified all live containers and their mounted volume paths. One still
    // listed that adoption didn't keep couldn't be removed, and may still run.
    let listed = match adoption.listing_succeeded {
        true => cancellation_quota::local_containers(executor)
            .await
            .inspect_err(|error| {
                tracing::warn!(%error, "Cannot tell which data volumes are in use; leaving them to the next start");
            })
            .ok(),
        false => None,
    };
    if let Some(listed) = listed {
        let protected_task_ids: std::collections::HashSet<Uuid> = adoption
            .adopted
            .iter()
            .map(|a| a.task_id)
            .chain(adoption.deferred.iter().map(|(id, _)| *id))
            .chain(listed.into_keys())
            .collect();
        cleanup_stale_data_volumes(
            data_vol_base,
            &adoption.protected_volume_paths,
            &protected_task_ids,
        )
        .await;
    }

    // Monitor any adopted containers in background poll tasks
    for adopted in adoption.adopted {
        spawn_adopted_container_monitor(
            adopted,
            executor,
            db,
            stream_publisher,
            task_queue,
            coordinator,
            worker_id,
        );
    }

    if !adoption.deferred.is_empty() {
        let db = Arc::clone(db);
        let sp = Arc::clone(stream_publisher);
        let tq = Arc::clone(task_queue);
        let ex = Arc::clone(executor);
        let coord = Arc::clone(coordinator);
        let worker_id = worker_id.to_string();
        tokio::spawn(async move {
            retry_deferred_adoptions(adoption.deferred, &ex, &db, &sp, &tq, &coord, &worker_id)
                .await;
        });
    }
}

/// Watch an adopted container from a background poll task.
fn spawn_adopted_container_monitor(
    adopted: AdoptedContainer,
    executor: &Arc<executor::BoxExecutor>,
    db: &Arc<DatabasePool>,
    stream_publisher: &Arc<StreamPubSub>,
    task_queue: &Arc<ProcessingQueue<TaskRequest>>,
    coordinator: &Arc<shutdown::TaskShutdownCoordinator>,
    worker_id: &str,
) {
    let db = Arc::clone(db);
    let sp = Arc::clone(stream_publisher);
    let tq = Arc::clone(task_queue);
    let ex = Arc::clone(executor);
    let coord = Arc::clone(coordinator);
    let monitor_worker_id = worker_id.to_string();
    tokio::spawn(async move {
        let _running = TASK_ACTIVITY.start();
        // The container may bind-mount resources from its build's extraction.
        let _bundle_lease = adopted.bundle_lease;
        monitor_adopted_container(
            adopted.task_id,
            adopted.container_id,
            &db,
            &sp,
            &tq,
            &ex,
            &coord,
            &monitor_worker_id,
            adopted.ownership_resolved,
        )
        .await;
    });
}

/// Adopt, once the database answers, the containers startup had to leave
/// running because it could not load their tasks. Each is held as active
/// with the coordinator meanwhile (`defer_adoption`), so this worker's
/// zombie reaper does not fail a row whose container is live here.
///
/// A container still not adopted after [`DEFERRED_ADOPTION_LIMIT`] is
/// stopped and let go: nothing would ever watch it, and the reaper can then
/// fail its task and run the retry without a second copy beside it.
async fn retry_deferred_adoptions(
    deferred: Vec<(Uuid, String)>,
    executor: &Arc<executor::BoxExecutor>,
    db: &Arc<DatabasePool>,
    stream_publisher: &Arc<StreamPubSub>,
    task_queue: &Arc<ProcessingQueue<TaskRequest>>,
    coordinator: &Arc<shutdown::TaskShutdownCoordinator>,
    worker_id: &str,
) {
    drive_deferred_adoptions(
        coordinator,
        deferred,
        DEFERRED_ADOPTION_RETRY_INTERVAL,
        DEFERRED_ADOPTION_LIMIT,
        |task_id: Uuid, container_id: String| async move {
            match adopt_orphaned_container(
                executor,
                db,
                stream_publisher,
                task_queue,
                coordinator,
                worker_id,
                task_id,
                &container_id,
            )
            .await
            {
                ContainerAdoption::Deferred => true,
                ContainerAdoption::Settled => false,
                ContainerAdoption::Adopted {
                    ownership_resolved,
                    bundle_lease,
                } => {
                    tracing::info!(
                        task_id = %task_id,
                        container_id = %container_id,
                        "Adopted a container whose adoption was deferred at startup"
                    );
                    spawn_adopted_container_monitor(
                        AdoptedContainer {
                            task_id,
                            container_id,
                            ownership_resolved,
                            bundle_lease,
                        },
                        executor,
                        db,
                        stream_publisher,
                        task_queue,
                        coordinator,
                        worker_id,
                    );
                    false
                }
            }
        },
        |task_id: Uuid, container_id: String| async move {
            abandon_deferred_adoption(executor, task_id, &container_id).await;
        },
    )
    .await;
}

/// Stop a container whose adoption ran out of time.
async fn abandon_deferred_adoption(
    executor: &executor::BoxExecutor,
    task_id: Uuid,
    container_id: &str,
) {
    tracing::error!(
        task_id = %task_id,
        container_id = %container_id,
        limit_secs = DEFERRED_ADOPTION_LIMIT.as_secs(),
        "Could not load an orphaned container's task in time to adopt it; stopping the container so the zombie reaper's retry runs alone"
    );
    kill_and_remove_with_timeout(executor, container_id, Some(&task_id)).await;
    cancellation_quota::remember_here(task_id, container_id);
}

/// The loop of [`retry_deferred_adoptions`]. `attempt` tries one adoption
/// again and says whether it is still deferred; `abandon` stops a container
/// whose adoption ran out of time. Either way the task then stops being held
/// as active for its deferred adoption: `attempt` has registered an adopted
/// task by the time it returns, so the task is never unprotected in between.
/// A worker shutting down leaves the containers to the next one.
async fn drive_deferred_adoptions<Attempt, Attempting, Abandon, Abandoning>(
    coordinator: &shutdown::TaskShutdownCoordinator,
    mut deferred: Vec<(Uuid, String)>,
    interval: std::time::Duration,
    limit: std::time::Duration,
    mut attempt: Attempt,
    mut abandon: Abandon,
) where
    Attempt: FnMut(Uuid, String) -> Attempting,
    Attempting: std::future::Future<Output = bool>,
    Abandon: FnMut(Uuid, String) -> Abandoning,
    Abandoning: std::future::Future<Output = ()>,
{
    let started = tokio::time::Instant::now();
    while !deferred.is_empty() {
        tokio::time::sleep(interval).await;
        if coordinator.is_shutting_down() {
            break;
        }
        let out_of_time = started.elapsed() >= limit;
        let mut still_deferred = Vec::new();
        for (task_id, container_id) in deferred {
            if attempt(task_id, container_id.clone()).await {
                if !out_of_time {
                    still_deferred.push((task_id, container_id));
                    continue;
                }
                abandon(task_id, container_id).await;
            }
            coordinator.finish_deferred_adoption(&task_id);
        }
        deferred = still_deferred;
    }
    for (task_id, _) in &deferred {
        coordinator.finish_deferred_adoption(task_id);
    }
}

/// Whether this worker runs a container task row, before claiming it.
enum ContainerTaskAdmission {
    Run(Arc<executor::BoxExecutor>),
    /// Fail the task: no worker would run it ([`container_task_refusal`]).
    Refuse(String),
    /// Leave it queued: the box backend has not answered yet.
    Defer(String),
}

fn admit_container_task(
    function_name: &str,
    worker_conf: &Val,
    image: &str,
    boxes: &BoxRuntime,
) -> ContainerTaskAdmission {
    if let Some(refusal) = container_task_refusal(function_name, worker_conf, image) {
        return ContainerTaskAdmission::Refuse(refusal);
    }
    match boxes.executor() {
        Some(executor) => ContainerTaskAdmission::Run(executor),
        None => ContainerTaskAdmission::Defer(boxes.unavailable()),
    }
}

/// Execute a container task (task_type == "container").
/// Resolves limits, performs quota checks, acquires resources, then dispatches.
#[allow(clippy::too_many_arguments)]
async fn process_container_task(
    request: TaskRequest,
    task_id: Uuid,
    env_id: Uuid,
    stream_id: Uuid,
    build_id: Uuid,
    timeout_ms: u64,
    db: Arc<DatabasePool>,
    task_queue: Arc<ProcessingQueue<TaskRequest>>,
    stream_publisher: Arc<StreamPubSub>,
    boxes: Arc<BoxRuntime>,
    budget: Arc<resource_budget::ResourceBudget>,
    data_vol_base: Arc<std::path::PathBuf>,
    worker_conf: Val,
    box_defaults: Arc<box_limits::BoxDefaults>,
    usage_stats_cache: UsageStatsCache,
    #[cfg_attr(
        not(all(target_os = "linux", feature = "kata")),
        allow(unused_variables)
    )]
    execution_services: Arc<TaskExecutionServices>,
    queue_timing: QueueLeaseTiming,
    worker_id: String,
    // An earlier delivery already tried to claim this box.
    waited: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args = &request.args;
    let function_name = request.function_name.clone();

    // Parse org_id early so it's available for all error paths
    let org_id = request
        .org_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok());

    let image = args
        .get("image")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();

    let executor = match admit_container_task(&function_name, &worker_conf, &image, &boxes) {
        ContainerTaskAdmission::Run(executor) => executor,
        // `process_task_inner` defers a box task before its lease while the
        // backend has not answered, and a backend once installed stays.
        ContainerTaskAdmission::Defer(reason) => {
            return Err(Box::new(QueueInfrastructureError::new(
                reason,
                BOX_BACKEND_RETRY,
            )));
        }
        ContainerTaskAdmission::Refuse(refusal) => {
            let error = task_failure_json(&refusal, None);
            // Pre-claim failure: the row was never claimed by this worker, so no
            // ownership fence applies here (or at the other pre-claim sites).
            if complete_container_setup(
                &db,
                &stream_publisher,
                &task_id,
                env_id,
                stream_id,
                &function_name,
                &request.task_type,
                TaskStatus::Failed,
                Some(&error),
                None,
                None,
            )
            .await
            {
                publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
            }
            return Ok(());
        }
    };

    let cmd: Option<Vec<String>> = {
        let script = args
            .get("script")
            .and_then(|v| v.as_str())
            .map(String::from);

        if let Some(script_body) = script {
            // `script` field: write to /tmp/hot-run.sh and execute with `set -e`.
            // Do not enable xtrace: expanded command arguments may contain secrets.
            // `mkdir -p /data` ensures the disk-backed working directory exists.
            let full_script = format!("{CONTAINER_SCRIPT_PRELUDE}{}", script_body.trim());
            // Standard base64 (not URL-safe) — `base64 -d` in busybox/Alpine
            // expects this encoding.  The output is placed inside single quotes
            // in the shell command, so +/= are not interpreted by the shell.
            let encoded = general_purpose::STANDARD.encode(full_script.as_bytes());
            Some(vec![
                "sh".to_string(),
                "-c".to_string(),
                format!(
                    "echo '{}' | base64 -d > /tmp/hot-run.sh && sh /tmp/hot-run.sh",
                    encoded
                ),
            ])
        } else {
            // `cmd` field: pass through as-is but inject `-e` when the user is
            // already using `sh -c "..."`. Never inject xtrace because expanded
            // command arguments may contain secrets.
            // Prepend `mkdir -p /data` so the disk-backed working directory exists.
            args.get("cmd").and_then(|v| {
                v.as_array().map(|arr| {
                    let items: Vec<String> = arr
                        .iter()
                        .filter_map(|item| item.as_str().map(String::from))
                        .collect();
                    if items.len() == 3 && items[0] == "sh" && items[1] == "-c" {
                        vec![
                            "sh".to_string(),
                            CONTAINER_SHELL_FLAGS.to_string(),
                            format!("mkdir -p /data && {}", items[2]),
                        ]
                    } else {
                        items
                    }
                })
            })
        }
    };

    let env: Option<Vec<String>> = args.get("env").and_then(|v| {
        v.as_array().map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(String::from))
                .collect()
        })
    });

    // A private image's credential was sealed by `box/start` for this task's
    // environment; open it only for the pull. Errors name the secret, never
    // its contents.
    let registry_auth = match hot::lang::hot::r#box::registry_auth::open(
        args,
        &image,
        &env_id,
        org_id.as_ref(),
        hot::lang::hot::r#box::registry_auth::encryption_key,
    ) {
        Ok(credential) => credential.map(Arc::new),
        Err(msg) => {
            let error = task_failure_json(&format!("::hot::box/start: {msg}"), None);
            if complete_container_setup(
                &db,
                &stream_publisher,
                &task_id,
                env_id,
                stream_id,
                &function_name,
                &request.task_type,
                TaskStatus::Failed,
                Some(&error),
                None,
                None,
            )
            .await
            {
                publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
            }
            return Ok(());
        }
    };

    // -- Resolve features for limit/quota checks --
    let features = if let Some(oid) = &org_id {
        hot::db::features::Features::try_resolve_for_org(&db, oid)
            .await
            .map_err(|error| {
                QueueInfrastructureError::new(
                    format!("Cannot resolve container entitlements: {error}"),
                    std::time::Duration::from_secs(5),
                )
            })?
    } else {
        hot::db::features::Features::unlimited()
    };

    // -- Resolve 5-tier BoxLimits with worker-level defaults --
    let limits = box_limits::BoxLimits::resolve_with_defaults(&features, args, &box_defaults);

    // -- Pre-start quota checks --
    if let Some(oid) = &org_id {
        // Concurrent slots and execution reservations are admitted atomically
        // under the billing-root lock when the task is claimed below.
        // Hosted billing failures defer admission; local/self-host deployments
        // can operate without a subscription row.
        if hot::product::billing_enabled(&worker_conf) {
            let subscription = hot::db::subscription::OrgPlan::get_by_org_id(&db, oid)
                .await
                .map_err(|error| {
                    QueueInfrastructureError::new(
                        format!("Cannot verify account subscription: {error}"),
                        std::time::Duration::from_secs(5),
                    )
                })?;
            let is_free = hot::db::subscription::Plan::get_by_id(&db, &subscription.plan_uuid)
                .await
                .map_err(|error| {
                    QueueInfrastructureError::new(
                        format!("Cannot verify account plan: {error}"),
                        std::time::Duration::from_secs(5),
                    )
                })?
                .is_free_plan();
            // Claim-time admission enforces these limits atomically against the
            // usage counters. This early check only gives an exhausted free plan
            // a clear failure, so usage that cannot be read skips it.
            let usage = if is_free {
                let period_start = hot::db::subscription::monthly_usage_start(
                    chrono::Utc::now(),
                    subscription.current_period_start,
                    subscription.current_period_end,
                );
                cached_usage_stats(&db, *oid, period_start, &usage_stats_cache).await
            } else {
                None
            };
            if let Some(msg) = exhausted_free_plan_message(&features, usage.as_ref()) {
                let error = task_failure_json(&msg, None);
                if complete_container_setup(
                    &db,
                    &stream_publisher,
                    &task_id,
                    env_id,
                    stream_id,
                    &function_name,
                    &request.task_type,
                    TaskStatus::Failed,
                    Some(&error),
                    None,
                    None,
                )
                .await
                {
                    publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
                }
                return Ok(());
            }
        }
    }

    let reservation = box_reservation(&limits);
    // A box that waited passed this check on its way here.
    if !waited
        && boxes_can_wait(&features)
        && let Some(limit) = box_account_limit(&db, &task_id, env_id, |_| reservation).await
    {
        return Err(Box::new(
            defer_at_account_limit(&db, &task_queue, &task_id, limit, None, &worker_conf).await,
        ));
    }

    // -- Acquire resource budget --
    let resource_mem = limits.memory_mb + limits.tmp_size_mb;
    let resource_disk = resource_budget::disk_admission_mb(limits.disk_size_mb);
    let infra_retry_backoff_ms = worker_conf
        .get_int_or_default("queue.infra-retry-backoff-ms", 1_000)
        .max(0) as u64;
    let capacity_wait_started = std::time::Instant::now();
    let resource_guard = match budget
        .acquire(
            resource_mem,
            resource_disk,
            std::time::Duration::from_secs(30),
        )
        .await
    {
        Ok(guard) => guard,
        Err(e @ resource_budget::ResourceBudgetError::Timeout { .. }) => {
            tracing::warn!(
                task_id = %task_id,
                requested_memory_mb = resource_mem,
                requested_disk_mb = resource_disk,
                backoff_ms = infra_retry_backoff_ms,
                "Container resources unavailable within admission window; deferring queue message"
            );
            return Err(Box::new(QueueInfrastructureError::new(
                e.to_string(),
                std::time::Duration::from_millis(infra_retry_backoff_ms),
            )));
        }
        Err(e) => {
            let error = task_failure_json(&e.to_string(), None);
            if complete_container_setup(
                &db,
                &stream_publisher,
                &task_id,
                env_id,
                stream_id,
                &function_name,
                &request.task_type,
                TaskStatus::Failed,
                Some(&error),
                None,
                None,
            )
            .await
            {
                publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
            }
            return Ok(());
        }
    };
    let resource_capacity_wait_ms = capacity_wait_started
        .elapsed()
        .as_millis()
        .min(i64::MAX as u128) as i64;

    // -- Create data volume for /data/ --
    let data_volume = match await_data_volume_create(
        DATA_VOLUME_CREATE_TIMEOUT,
        data_volume::DataVolume::create(&data_vol_base, &task_id.to_string(), limits.disk_size_mb),
    )
    .await
    {
        Ok(Ok(vol)) => Some(vol),
        Ok(Err(e)) => {
            tracing::error!(task_id = %task_id, "Data volume creation failed: {}", e);
            let error = task_failure_json(
                &format!("Requested /data volume could not be provisioned: {e}"),
                None,
            );
            if complete_container_setup(
                &db,
                &stream_publisher,
                &task_id,
                env_id,
                stream_id,
                &function_name,
                &request.task_type,
                TaskStatus::Failed,
                Some(&error),
                None,
                None,
            )
            .await
            {
                publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
            }
            drop(resource_guard);
            return Ok(());
        }
        Err(_) => {
            tracing::warn!(
                task_id = %task_id,
                timeout_secs = DATA_VOLUME_CREATE_TIMEOUT.as_secs(),
                backoff_ms = infra_retry_backoff_ms,
                "Data volume creation timed out; deferring queue message"
            );
            drop(resource_guard);
            return Err(Box::new(QueueInfrastructureError::new(
                format!(
                    "data volume creation timed out after {}s",
                    DATA_VOLUME_CREATE_TIMEOUT.as_secs()
                ),
                std::time::Duration::from_millis(infra_retry_backoff_ms),
            )));
        }
    };

    match claim_task_for_execution(
        &db,
        &task_id,
        &worker_id,
        std::time::Duration::from_millis(
            worker_conf
                .get_int_or_default("queue.infra-retry-backoff-ms", 1_000)
                .max(0) as u64,
        ),
        reservation,
    )
    .await
    {
        Ok(TaskClaim::Claimed) => {
            if waited {
                box_room_changed(task_id);
            }
        }
        Ok(TaskClaim::NotClaimable) => {
            // Not ours to run: clean the just-created volume via the bounded
            // helper rather than an implicit (synchronous) Drop.
            if let Some(vol) = data_volume {
                cleanup_data_volume_with_timeout(&task_id, vol).await;
            }
            return Ok(());
        }
        Ok(TaskClaim::Refused(reason)) => {
            if let Some(vol) = data_volume {
                cleanup_data_volume_with_timeout(&task_id, vol).await;
            }
            fail_refused_task(
                &db,
                &stream_publisher,
                &request,
                &task_id,
                env_id,
                stream_id,
                &reason,
            )
            .await;
            return Ok(());
        }
        Err(e) => {
            if let Some(vol) = data_volume {
                cleanup_data_volume_with_timeout(&task_id, vol).await;
            }
            // Another box took the slot after the check above.
            if let Some(oid) = org_id
                && is_account_limit_deferral(&e)
            {
                drop(resource_guard);
                let account = tokio::time::timeout(
                    DB_CALL_TIMEOUT,
                    hot::db::Org::billing_owner_id_for(&db, &oid),
                )
                .await
                .map_or(oid, |owner| owner.unwrap_or(oid));
                let limit = AccountLimit {
                    account,
                    reason: e.to_string(),
                };
                return Err(Box::new(
                    defer_at_account_limit(&db, &task_queue, &task_id, limit, None, &worker_conf)
                        .await,
                ));
            }
            return Err(Box::new(e));
        }
    }

    // The user-visible TIMEOUT budget starts once this worker owns the task.
    // Every post-claim setup operation and the container runtime share this
    // one deadline, so storage/file-server preparation cannot pin a running
    // row outside the advertised task budget (and the plan's maximum
    // timeout). The docs say so: a slow pull uses up the timeout. Billing
    // deliberately does NOT share this anchor — see `execution_start` below.
    let total_timeout =
        std::time::Duration::from_millis(timeout_ms.min(limits.timeout_secs.saturating_mul(1000)));
    let claimed_at = tokio::time::Instant::now();
    let task_deadline = claimed_at + total_timeout;
    let retry_pull_until = executor::hub_retry_deadline(claimed_at, total_timeout);

    // From here on a cancel stops the container (see `container_cancel`).
    let cancel = container_cancel::CancelWatch::start(
        Arc::clone(&db),
        Arc::clone(&stream_publisher),
        task_id,
        env_id,
    );

    let trace_id = request.task_id.clone();

    // Match the durable run identity reserved atomically with this task claim.
    let run_id = task_id;
    let user_id = request
        .user_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok())
        .unwrap_or_else(Uuid::nil);

    let origin_run_id = request
        .origin_run_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok());

    let durable_setup = async {
        emit_task_started(
            &stream_publisher,
            task_id,
            env_id,
            stream_id,
            &function_name,
            &request.task_type,
        )
        .await;

        if let Err(e) = hot::db::run::Run::ensure_run_exists(
            &db,
            &run_id,
            &env_id,
            &stream_id,
            Some(&build_id),
            hot::db::run::RunType::Task.as_id(),
            origin_run_id.as_ref(),
            &user_id,
            None,
        )
        .await
        {
            tracing::warn!(task_id = %task_id, run_id = %run_id, "Failed to ensure container task run exists: {}", e);
        }

        if let Err(e) = Task::set_run_id(&db, &task_id, &run_id).await {
            tracing::warn!(task_id = %task_id, run_id = %run_id, "Failed to set container task run_id: {}", e);
        }
    };
    if await_claimed_task_deadline(task_deadline, durable_setup)
        .await
        .is_err()
    {
        tracing::error!(task_id = %task_id, "Container task setup timed out while creating its run record");
        finish_container_setup_timeout(
            &db,
            &stream_publisher,
            &task_queue,
            &request,
            &task_id,
            env_id,
            stream_id,
            org_id,
            &function_name,
            &request.task_type,
            &worker_id,
            "durable run setup",
            None,
            data_volume,
            resource_guard,
        )
        .await;
        return Ok(());
    }

    // -- Start per-task file server for hotbox CLI access --
    // For Kata, the file server start is deferred to a pre-start hook
    // because it needs the VM's vsock UDS path (only available after create_task).
    let is_kata = std::cfg_select! {
        all(target_os = "linux", feature = "kata") =>
            matches!(executor.backend(), executor::Backend::Kata),
        _ => false,
    };

    let file_server_handle = if !is_kata {
        match await_claimed_task_deadline(
            task_deadline,
            start_file_server_for_task(
                &task_id,
                &data_vol_base,
                org_id,
                env_id,
                user_id,
                Some(run_id),
                &db,
                &worker_conf,
                executor.backend(),
            ),
        )
        .await
        {
            Ok(Ok(handle)) => Some(handle),
            Ok(Err(e)) => {
                tracing::error!("File server start failed: {}", e);
                let error = task_failure_json(
                    "File server failed to start — container cannot access hot:// storage",
                    None,
                );
                // Post-claim: this worker owns the row, so fence the terminal
                // write with its id (likewise at the later sites below).
                if complete_container_setup(
                    &db,
                    &stream_publisher,
                    &task_id,
                    env_id,
                    stream_id,
                    &function_name,
                    &request.task_type,
                    TaskStatus::Failed,
                    Some(&error),
                    None,
                    Some(&worker_id),
                )
                .await
                {
                    publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
                }
                drop(resource_guard);
                if let Some(vol) = data_volume {
                    cleanup_data_volume_with_timeout(&task_id, vol).await;
                }
                return Ok(());
            }
            Err(_) => {
                tracing::error!(task_id = %task_id, "Container task setup timed out while starting file storage/server");
                finish_container_setup_timeout(
                    &db,
                    &stream_publisher,
                    &task_queue,
                    &request,
                    &task_id,
                    env_id,
                    stream_id,
                    org_id,
                    &function_name,
                    &request.task_type,
                    &worker_id,
                    "file-server setup",
                    None,
                    data_volume,
                    resource_guard,
                )
                .await;
                return Ok(());
            }
        }
    } else {
        None
    };

    // Build container extras (bind mounts for hotbox binary + socket)
    #[allow(unused_mut)]
    let mut extras = build_container_extras(
        file_server_handle.as_ref(),
        data_volume.as_ref(),
        executor.backend(),
    );

    extras.registry_auth = registry_auth;

    // Writable rootfs is on by default; set writable: false to disable
    extras.writable_rootfs = args
        .get("writable")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    // Override image entrypoint when specified (e.g. for images with non-shell entrypoints)
    if let Some(ep) = args.get("entrypoint").and_then(|v| v.as_array()) {
        let ep_vec: Vec<String> = ep
            .iter()
            .filter_map(|s| s.as_str().map(String::from))
            .collect();
        if !ep_vec.is_empty() {
            extras.entrypoint = Some(ep_vec);
        }
    }

    // Resource mounts (`mounts: {"/app": "node-app"}`). Each entry binds an
    // extracted bundle resource subtree into the container at the requested
    // path. Currently Docker-only — Kata uses a different OCI mount path
    // and will be wired in a follow-up.
    if let Some(mounts) = args.get("mounts").and_then(|v| v.as_array())
        && !mounts.is_empty()
    {
        let backend = executor.backend();
        if !matches!(backend, executor::Backend::Docker) {
            let error = task_failure_json(
                "container 'mounts' is currently only supported on the Docker backend; \
                 Kata support is in progress",
                None,
            );
            if complete_container_setup(
                &db,
                &stream_publisher,
                &task_id,
                env_id,
                stream_id,
                &function_name,
                &request.task_type,
                TaskStatus::Failed,
                Some(&error),
                None,
                Some(&worker_id),
            )
            .await
            {
                publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
            }
            drop(resource_guard);
            if let Some(vol) = data_volume {
                cleanup_data_volume_with_timeout(&task_id, vol).await;
            }
            return Ok(());
        }

        // We need the extracted bundle on disk to source the bind mounts
        // from. For container tasks this is the *first* code path that
        // touches the bundle on disk, so do an explicit extraction here
        // (load_bytecode_bundle's path is shared via ensure_bundle_extracted).
        let extract_dir = match org_id {
            Some(oid) => {
                match await_claimed_task_deadline(
                    task_deadline,
                    ensure_bundle_extracted(&build_id, &oid, &env_id, &worker_conf),
                )
                .await
                {
                    Ok(Ok(p)) => p,
                    Ok(Err(e)) => {
                        let error = task_failure_json(
                            &format!("failed to extract bundle for mounts: {}", e),
                            None,
                        );
                        if complete_container_setup(
                            &db,
                            &stream_publisher,
                            &task_id,
                            env_id,
                            stream_id,
                            &function_name,
                            &request.task_type,
                            TaskStatus::Failed,
                            Some(&error),
                            None,
                            Some(&worker_id),
                        )
                        .await
                        {
                            publish_task_alert(
                                &db,
                                org_id,
                                env_id,
                                &task_id,
                                "task:failed",
                                &error,
                            )
                            .await;
                        }
                        drop(resource_guard);
                        if let Some(vol) = data_volume {
                            cleanup_data_volume_with_timeout(&task_id, vol).await;
                        }
                        return Ok(());
                    }
                    Err(_) => {
                        tracing::error!(task_id = %task_id, "Container task setup timed out while retrieving/extracting mount bundle");
                        finish_container_setup_timeout(
                            &db,
                            &stream_publisher,
                            &task_queue,
                            &request,
                            &task_id,
                            env_id,
                            stream_id,
                            org_id,
                            &function_name,
                            &request.task_type,
                            &worker_id,
                            "bundle mount preparation",
                            file_server_handle,
                            data_volume,
                            resource_guard,
                        )
                        .await;
                        return Ok(());
                    }
                }
            }
            None => {
                let error = task_failure_json(
                    "container 'mounts' requires an org_id on the task request",
                    None,
                );
                if complete_container_setup(
                    &db,
                    &stream_publisher,
                    &task_id,
                    env_id,
                    stream_id,
                    &function_name,
                    &request.task_type,
                    TaskStatus::Failed,
                    Some(&error),
                    None,
                    Some(&worker_id),
                )
                .await
                {
                    publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
                }
                drop(resource_guard);
                if let Some(vol) = data_volume {
                    cleanup_data_volume_with_timeout(&task_id, vol).await;
                }
                return Ok(());
            }
        };
        let resources_root = extract_dir.join("resources");

        let mut mount_error: Option<String> = None;
        for m in mounts {
            match resolve_bundle_resource_bind(&resources_root, m) {
                Ok((bind_spec, container_path, resource_path)) => {
                    extras.binds.push(bind_spec);
                    tracing::debug!(
                        task_id = %task_id,
                        container = %container_path,
                        resource = %resource_path,
                        readonly = true,
                        "box.mount.bound"
                    );
                }
                Err(err) => {
                    mount_error = Some(err);
                    break;
                }
            }
        }

        if let Some(err_msg) = mount_error {
            let error = task_failure_json(&err_msg, None);
            if complete_container_setup(
                &db,
                &stream_publisher,
                &task_id,
                env_id,
                stream_id,
                &function_name,
                &request.task_type,
                TaskStatus::Failed,
                Some(&error),
                None,
                Some(&worker_id),
            )
            .await
            {
                publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
            }
            drop(resource_guard);
            if let Some(vol) = data_volume {
                cleanup_data_volume_with_timeout(&task_id, vol).await;
            }
            return Ok(());
        }
    }

    // For Kata, prepare the deferred file server hook.
    // The hook runs between create_task (VM ready) and start_task (process begins)
    // so the vsock UDS listener is ready before hotbox connects.
    #[cfg(all(target_os = "linux", feature = "kata"))]
    let (pre_start_hook, kata_fs_rx): (
        Option<executor::PreStartHook>,
        Option<tokio::sync::oneshot::Receiver<file_server::FileServerHandle>>,
    ) = if is_kata {
        let preferred_port = 9200u32 + (task_id.as_u128() & 0xFFFF) as u32;

        // For QEMU (AF_VSOCK): reserve the port now so we know the actual port
        // before creating the container. On collision, picks an alternative.
        let reserved_vsock = if matches!(executor.kata_vmm(), Some(executor::KataVmm::Qemu)) {
            match file_server::reserve_vsock_port(preferred_port) {
                Ok(r) => Some(r),
                Err(e) => {
                    tracing::error!("Failed to reserve vsock port: {}", e);
                    let error = task_failure_json("Failed to reserve vsock port", None);
                    complete_container_setup(
                        &db,
                        &stream_publisher,
                        &task_id,
                        env_id,
                        stream_id,
                        &function_name,
                        &request.task_type,
                        TaskStatus::Failed,
                        Some(&error),
                        None,
                        Some(&worker_id),
                    )
                    .await;
                    drop(resource_guard);
                    if let Some(vol) = data_volume {
                        cleanup_data_volume_with_timeout(&task_id, vol).await;
                    }
                    return Ok(());
                }
            }
        } else {
            None
        };

        let vsock_port = reserved_vsock.as_ref().map_or(preferred_port, |r| r.port);
        let fs_auth_token = Uuid::new_v4().as_simple().to_string();
        extras.extra_env.push("HOTBOX_TRANSPORT=vsock".to_string());
        extras
            .extra_env
            .push(format!("HOTBOX_VSOCK_PORT={}", vsock_port));
        extras
            .extra_env
            .push(format!("HOTBOX_AUTH_TOKEN={}", fs_auth_token));

        let fs_org_id = match org_id {
            Some(id) => id,
            None => {
                let error = task_failure_json("File server failed to start — no org_id", None);
                complete_container_setup(
                    &db,
                    &stream_publisher,
                    &task_id,
                    env_id,
                    stream_id,
                    &function_name,
                    &request.task_type,
                    TaskStatus::Failed,
                    Some(&error),
                    None,
                    Some(&worker_id),
                )
                .await;
                drop(resource_guard);
                if let Some(vol) = data_volume {
                    cleanup_data_volume_with_timeout(&task_id, vol).await;
                }
                return Ok(());
            }
        };
        let fs_storage = if let Some(cached) = execution_services.cached_file_storage().await {
            cached
        } else {
            match await_claimed_task_deadline(
                task_deadline,
                hot::file_storage::file_storage_from_config(&worker_conf),
            )
            .await
            {
                Ok(Ok(s)) => execution_services.cache_file_storage(Arc::from(s)).await,
                Ok(Err(e)) => {
                    tracing::error!("File server storage init failed: {}", e);
                    let error = task_failure_json(
                        "File server failed to start — storage init failed",
                        None,
                    );
                    complete_container_setup(
                        &db,
                        &stream_publisher,
                        &task_id,
                        env_id,
                        stream_id,
                        &function_name,
                        &request.task_type,
                        TaskStatus::Failed,
                        Some(&error),
                        None,
                        Some(&worker_id),
                    )
                    .await;
                    drop(resource_guard);
                    if let Some(vol) = data_volume {
                        cleanup_data_volume_with_timeout(&task_id, vol).await;
                    }
                    return Ok(());
                }
                Err(_) => {
                    tracing::error!(task_id = %task_id, "Container task setup timed out while initializing Kata file storage");
                    finish_container_setup_timeout(
                        &db,
                        &stream_publisher,
                        &task_queue,
                        &request,
                        &task_id,
                        env_id,
                        stream_id,
                        org_id,
                        &function_name,
                        &request.task_type,
                        &worker_id,
                        "Kata file-storage setup",
                        None,
                        data_volume,
                        resource_guard,
                    )
                    .await;
                    return Ok(());
                }
            }
        };
        let fs_ctx = file_server::FileServerContext {
            org_id: fs_org_id,
            env_id,
            user_id,
            run_id: Some(run_id),
            auth_token: fs_auth_token,
            db: Arc::clone(&db),
            storage: fs_storage,
            file_max_bytes_conf: hot::file_storage::FileStorageContext::conf_file_max_bytes(
                &worker_conf,
            ),
        };

        let (tx, rx) = tokio::sync::oneshot::channel();
        let hook_task_id = task_id;
        let hook: executor::PreStartHook = Box::new(move |vsock_setup: executor::VsockSetup| {
            Box::pin(async move {
                let handle = match vsock_setup {
                    executor::VsockSetup::AfVsock => {
                        let reserved =
                            reserved_vsock.expect("AF_VSOCK setup requires a pre-reserved port");
                        file_server::start_vsock_af(&hook_task_id, reserved, fs_ctx).await
                    }
                    executor::VsockSetup::HybridUds { path } => {
                        let listener_path =
                            std::path::PathBuf::from(format!("{}_{}", path.display(), vsock_port));
                        file_server::start_vsock_uds(
                            &hook_task_id,
                            &listener_path,
                            vsock_port,
                            fs_ctx,
                        )
                        .await
                        .map_err(|e| e.to_string())?
                    }
                };
                let _ = tx.send(handle);
                Ok(())
            })
        });
        (Some(hook), Some(rx))
    } else {
        (None, None)
    };
    #[cfg(not(all(target_os = "linux", feature = "kata")))]
    let pre_start_hook: Option<executor::PreStartHook> = None;

    let command_kind = if args.get("script").is_some() {
        "script"
    } else if args.get("cmd").is_some() {
        "cmd"
    } else {
        "image-default"
    };
    tracing::debug!(
        task_id = %task_id,
        image = %image,
        command_kind,
        size = %limits.size,
        timeout_secs = limits.timeout_secs,
        memory_mb = limits.memory_mb,
        disk_size_mb = limits.disk_size_mb,
        has_data_volume = data_volume.is_some(),
        has_file_server = file_server_handle.is_some() || is_kata,
        network = limits.network,
        backend = %executor.backend(),
        "Starting container command"
    );

    // Billing/duration clock: CUS and the user-visible `duration-ms` measure
    // the workload execution window only. Everything before this point (run
    // record, file server, bundle download/extract for mounts, Kata storage
    // init) is worker-side infrastructure time — it counts against the
    // claim-anchored `task_deadline` above, but must never be billed as user
    // compute or inflate the reported duration.
    let execution_start = std::time::Instant::now();

    let extras_ref = if extras.binds.is_empty()
        && extras.extra_env.is_empty()
        && !extras.writable_rootfs
        && extras.entrypoint.is_none()
        && extras.data_volume_path.is_none()
        && extras.registry_auth.is_none()
        && extras.host_file_server.is_none()
    {
        None
    } else {
        Some(&extras)
    };

    // Use phased execution for Docker: create, store container_id, poll.
    // Kata still uses atomic execute_with_extras.
    //
    // Every arm snapshots `duration_ms` at the moment execution ends —
    // before log collection and container/VM teardown — so cleanup time
    // (which runs behind its own bounded envelopes, up to
    // KATA_TIMEOUT_CLEANUP_ENVELOPE after a Kata timeout) is never billed
    // as user compute. See `bill_before_cleanup`. A cancel ends execution
    // the same way: the window stops when the cancel is seen.
    let is_docker = matches!(executor.backend(), executor::Backend::Docker);
    let (run, raw_window_ms, timings) = if is_docker {
        let mut timings = executor::ContainerTimings::default();
        let started = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            started = tokio::time::timeout_at(
                task_deadline,
                executor.create_and_start(
                    &image,
                    cmd,
                    env,
                    Some(&trace_id),
                    Some(&limits),
                    extras_ref,
                    retry_pull_until,
                    &mut timings,
                ),
            ) => Some(started),
        };
        match started {
            Some(Ok(Ok(container_id))) => {
                // Persist container_id so a new worker can adopt it
                match tokio::time::timeout_at(
                    task_deadline.min(tokio::time::Instant::now() + DB_CALL_TIMEOUT),
                    Task::set_container_id(&db, &task_id, &container_id),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        tracing::warn!(task_id = %task_id, "Failed to store container_id: {}", e);
                    }
                    Err(_) => {
                        tracing::warn!(task_id = %task_id, "Storing container_id timed out");
                    }
                }
                let workload_execution_started = std::time::Instant::now();
                let watched = watch_docker_container(
                    &executor,
                    &container_id,
                    &task_id,
                    task_deadline,
                    &cancel,
                    DOCKER_POLL_INTERVAL,
                )
                .await;
                timings.execution_ms = workload_execution_started
                    .elapsed()
                    .as_millis()
                    .min(i64::MAX as u128) as i64;

                // Execution has ended (exit observed, wall-clock deadline
                // hit, or cancel seen): everything below — log collection,
                // kill/remove — is worker teardown, so snapshot the billable
                // window first.
                let (duration_ms, run) = bill_before_cleanup(execution_start, async {
                    if watched == DockerWatch::Cancelled {
                        tracing::info!(task_id = %task_id, container_id = %container_id, "Container task cancelled; stopping its container");
                        kill_and_remove_with_timeout(&executor, &container_id, Some(&task_id))
                            .await;
                        return ContainerRun::Cancelled {
                            container_id: Some(container_id),
                        };
                    }
                    let logs_start = std::time::Instant::now();
                    let (stdout, stderr) = tokio::time::timeout(
                        CONTAINER_LOGS_TIMEOUT,
                        executor.collect_logs(&container_id),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
                    timings.logs_collect_ms = logs_start.elapsed().as_millis() as i64;
                    let output = match watched {
                        DockerWatch::Exited(code) => {
                            remove_container_with_timeout(&executor, &container_id, &task_id).await;
                            executor::ContainerOutput {
                                exit_code: code,
                                stdout,
                                stderr,
                                container_id,
                                timed_out: false,
                                oom_killed: code == 137,
                            }
                        }
                        DockerWatch::DeadlineExceeded | DockerWatch::Cancelled => {
                            kill_and_remove_with_timeout(&executor, &container_id, Some(&task_id))
                                .await;
                            executor::ContainerOutput {
                                exit_code: -1,
                                stdout,
                                stderr,
                                container_id,
                                timed_out: true,
                                oom_killed: false,
                            }
                        }
                    };
                    ContainerRun::Finished(Ok(output))
                })
                .await;

                (run, duration_ms, timings)
            }
            Some(Ok(Err(e))) => (
                ContainerRun::Finished(Err(e)),
                billable_execution_ms(execution_start),
                timings,
            ),
            setup_ended => {
                let cancelled = setup_ended.is_none();
                if cancelled {
                    tracing::info!(task_id = %task_id, image = %image, "Container task cancelled during image pull/create/start");
                } else {
                    tracing::warn!(
                        task_id = %task_id,
                        image = %image,
                        timeout_ms,
                        "Docker image pull/create/start exceeded the task wall-clock timeout"
                    );
                }
                let (duration_ms, ()) = bill_before_cleanup(execution_start, async {
                    if tokio::time::timeout(
                        CONTAINER_KILL_TIMEOUT,
                        executor.cleanup_task_containers(&trace_id),
                    )
                    .await
                    .is_err()
                    {
                        tracing::error!(
                            task_id = %task_id,
                            "Docker setup cleanup timed out; orphan cleanup will retry on restart"
                        );
                    }
                })
                .await;
                // `timings` keeps whatever create_and_start stamped before
                // the deadline or cancel dropped it (e.g. an in-flight pull
                // start), so the platform-phase deduction below still applies.
                let run = if cancelled {
                    ContainerRun::Cancelled { container_id: None }
                } else {
                    ContainerRun::DeadlineExceeded
                };
                (run, duration_ms, timings)
            }
        }
    } else {
        // Kata: use atomic execute_with_extras (phased not supported).
        // Timings are owned HERE, not inside the executor, so the phase
        // stamps made before a cancellation point (slot wait, image pull)
        // survive when the outer deadline or a cancel drops the future
        // mid-flight.
        let mut timings = executor::ContainerTimings::default();
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            result = tokio::time::timeout_at(
                task_deadline,
                executor.execute_with_extras(
                    &image,
                    cmd,
                    env,
                    limits.timeout_secs,
                    retry_pull_until,
                    &mut timings,
                    Some(&trace_id),
                    Some(&limits),
                    extras_ref,
                    pre_start_hook,
                ),
            ) => Some(result),
        };
        // Execution has ended (result returned, the outer timeout fired, or
        // a cancel arrived): determine the billable window before the
        // leaked-VM reaping below, whose bounded envelope (up to
        // KATA_TIMEOUT_CLEANUP_ENVELOPE) is infrastructure teardown, not user
        // compute. Prefer the workload-end instant the executor stamped
        // before its own internal teardown (FIFO/log finalize, kill,
        // VM/snapshot/CNI cleanup): on every path that completed inside the
        // deadline the executor tears down BEFORE returning, so a post-await
        // snapshot alone would bill that teardown. The snapshot below remains
        // the fallback for paths that never stamp it (outer-timeout
        // cancellation, setup failures).
        let workload_ended_at = timings.workload_ended_at;
        let (fallback_ms, ()) = bill_before_cleanup(execution_start, async {
            if !matches!(result, Some(Ok(_))) {
                // The executor's internal timeout starts counting only once
                // the VM is booted, so this outer wall-clock timeout (which
                // also covers slot wait, image pull, and boot) fires first —
                // dropping the execute future before its own cleanup can run.
                // A cancel drops it the same way. Reap the leaked VM,
                // snapshot, FIFOs, and netns here.
                tracing::warn!(
                    task_id = %task_id,
                    timeout_ms,
                    cancelled = result.is_none(),
                    "Kata execution stopped by the outer timeout or a cancel — cleaning up its VM state"
                );
                if !bounded_cleanup(
                    KATA_TIMEOUT_CLEANUP_ENVELOPE,
                    executor.cleanup_after_timeout(&trace_id, limits.network),
                )
                .await
                {
                    tracing::error!(
                        task_id = %task_id,
                        timeout_secs = KATA_TIMEOUT_CLEANUP_ENVELOPE.as_secs(),
                        "Kata timeout cleanup also timed out; startup orphan cleanup can only recover ids that still have containerd container records — snapshots/netns past DeleteContainer may leak"
                    );
                }
            }
        })
        .await;
        let duration_ms =
            billable_ms_preferring_executor_window(execution_start, workload_ended_at, fallback_ms);
        let run = match result {
            Some(Ok(result)) => ContainerRun::Finished(result),
            Some(Err(_)) => ContainerRun::DeadlineExceeded,
            None => ContainerRun::Cancelled { container_id: None },
        };
        (run, duration_ms, timings)
    };

    // SINGLE BILLING SEAM — deduct the platform-owned phases (slot wait +
    // image pull) from the raw execution window. Every billing consumer
    // below receives this deducted value: both CUS computations
    // (`limits.size.compute_units`), the success/error JSON `duration-ms`,
    // the `duration_ms_override` persisted through `Task::complete` (which
    // feeds the TaskComplete event and the task-minutes quota), and the
    // finish-log telemetry. The per-phase timing JSON fields
    // (`slot-wait-ms`, `image-pull-ms`, `runtime-start-ms`, ...) stay raw.
    let duration_ms = billed_ms_excluding_platform_phases(execution_start, raw_window_ms, &timings);

    // Clean up file server (Docker: direct handle; Kata: via oneshot channel).
    // A wedged listener (e.g. blocked on a stuck client connection) must not
    // pin the worker thread, so each shutdown gets its own ceiling.
    if let Some(handle) = file_server_handle
        && tokio::time::timeout(CONTAINER_KILL_TIMEOUT, handle.shutdown())
            .await
            .is_err()
    {
        tracing::warn!(task_id = %task_id, "file_server shutdown timed out");
    }
    #[cfg(all(target_os = "linux", feature = "kata"))]
    if let Some(mut rx) = kata_fs_rx
        && let Ok(handle) = rx.try_recv()
        && tokio::time::timeout(CONTAINER_KILL_TIMEOUT, handle.shutdown())
            .await
            .is_err()
    {
        tracing::warn!(task_id = %task_id, "kata file_server shutdown timed out");
    }

    // Clean up data volume (unmount + remove backing file). A hung loop
    // unmount can pin the task worker, so apply the shared wall-clock cap
    // and detached-drop fallback used by every other cleanup site.
    if let Some(vol) = data_volume {
        cleanup_data_volume_with_timeout(&task_id, vol).await;
    }

    // Release resource budget
    drop(resource_guard);
    drop(cancel);

    // The user may have cancelled while this executor was still running.
    // Preserve that terminal state, and release quota only after proven exit.
    if matches!(run, ContainerRun::Cancelled { .. })
        || Task::get(&db, &task_id)
            .await
            .is_ok_and(|task| task.task_status_id == TaskStatus::Cancelled.as_id())
    {
        let termination = match &run {
            ContainerRun::Finished(Ok(output)) if !output.timed_out => {
                cancellation_quota::Termination::AlreadyEnded
            }
            run => {
                // Kata's runtime has no status to inspect, and its executor
                // or the timeout cleanup above removed every container it ran
                // for this task, so absence is the proof there.
                let stopped = match run {
                    _ if !is_docker => {
                        cancellation_quota::no_local_container(&executor, &task_id).await
                    }
                    ContainerRun::Finished(Ok(output)) => {
                        cancellation_quota::runtime_stopped(&executor, &output.container_id).await
                    }
                    ContainerRun::Cancelled {
                        container_id: Some(id),
                    } => cancellation_quota::runtime_stopped(&executor, id).await,
                    _ => match Task::get(&db, &task_id)
                        .await
                        .ok()
                        .and_then(|task| task.container_id)
                    {
                        Some(id) => cancellation_quota::runtime_stopped(&executor, &id).await,
                        // Setup failed before a container ID was saved: exited
                        // if no container for this task exists on this
                        // worker's runtime.
                        None => cancellation_quota::no_local_container(&executor, &task_id).await,
                    },
                };
                if stopped {
                    cancellation_quota::Termination::Confirmed
                } else {
                    cancellation_quota::Termination::Unconfirmed
                }
            }
        };
        let compute_units = limits.size.compute_units(duration_ms);
        cancellation_quota::settle(
            &db,
            &task_id,
            &worker_id,
            termination,
            Some((compute_units, duration_ms)),
        )
        .await;
        return Ok(());
    }

    match run {
        ContainerRun::Finished(Ok(output)) => {
            persist_container_timings(
                &db,
                &task_id,
                queue_timing.claimed_at,
                resource_capacity_wait_ms,
                &timings,
            )
            .await;
            let status = if output.timed_out {
                TaskStatus::TimedOut
            } else if output.exit_code != 0 {
                TaskStatus::Failed
            } else {
                TaskStatus::Completed
            };

            let compute_units = limits.size.compute_units(duration_ms);

            let result_json = if status == TaskStatus::Completed {
                serde_json::json!({
                    "exit-code": output.exit_code,
                    "stdout": output.stdout,
                    "stderr": output.stderr,
                    "duration-ms": duration_ms,
                    "slot-wait-ms": timings.slot_wait_ms,
                    "image-pull-ms": timings.image_pull_ms,
                    "runtime-start-ms": timings.runtime_start_ms,
                    "execution-ms": timings.execution_ms,
                    "logs-collect-ms": timings.logs_collect_ms,
                    "container-id": output.container_id,
                    "backend": executor.backend().to_string(),
                    "size": limits.size.as_str(),
                    "compute-units": compute_units,
                    "cus-multiplier": limits.size.cus_multiplier(),
                })
            } else {
                let msg = if output.timed_out {
                    "Container task timed out".to_string()
                } else if output.oom_killed {
                    format!(
                        "Container killed: out of memory (exit code {}). Try a larger size.",
                        output.exit_code
                    )
                } else if let Some(desc) = executor::describe_exit_code(output.exit_code) {
                    format!("Container {} (exit code {})", desc, output.exit_code)
                } else {
                    format!("Container exited with code {}", output.exit_code)
                };

                let mut err_json = serde_json::json!({
                    "exit-code": output.exit_code,
                    "stdout": output.stdout,
                    "stderr": output.stderr,
                    "duration-ms": duration_ms,
                    "slot-wait-ms": timings.slot_wait_ms,
                    "image-pull-ms": timings.image_pull_ms,
                    "runtime-start-ms": timings.runtime_start_ms,
                    "execution-ms": timings.execution_ms,
                    "logs-collect-ms": timings.logs_collect_ms,
                    "container-id": output.container_id,
                    "backend": executor.backend().to_string(),
                    "size": limits.size.as_str(),
                    "compute-units": compute_units,
                    "cus-multiplier": limits.size.cus_multiplier(),
                });
                if output.oom_killed {
                    err_json["oom-killed"] = serde_json::json!(true);
                }
                if let Some(signal) = executor::describe_exit_code(output.exit_code) {
                    err_json["signal"] = serde_json::json!(signal);
                }

                task_failure_json(&msg, Some(err_json))
            };

            let persisted = complete_task_with_event(
                &db,
                &stream_publisher,
                &task_id,
                env_id,
                stream_id,
                &function_name,
                &request.task_type,
                status.clone(),
                Some(&result_json),
                Some(duration_ms),
                Some(&worker_id),
            )
            .await;

            if persisted && (status == TaskStatus::Failed || status == TaskStatus::TimedOut) {
                publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &result_json)
                    .await;
            }

            if compute_units > 0 {
                check_cus_thresholds(&db, org_id, env_id, &usage_stats_cache).await;
            }

            tracing::debug!(
                task_id = %task_id,
                image = %image,
                exit_code = output.exit_code,
                timed_out = output.timed_out,
                oom_killed = output.oom_killed,
                backend = %executor.backend(),
                duration_ms,
                "Container task finished"
            );
        }
        ContainerRun::Finished(Err(e)) => {
            // Some backend errors can occur after the container has started
            // (for example while waiting for it or collecting its result).
            // Preserve that boundary so the elapsed workload time is not
            // misreported as Waiting.
            persist_container_timings(
                &db,
                &task_id,
                queue_timing.claimed_at,
                resource_capacity_wait_ms,
                &timings,
            )
            .await;
            // Every executor error means the workload itself never ran to
            // completion, so don't charge CUS, and don't surface raw backend
            // errors to the user. Most are container infrastructure (create,
            // start, containerd/wait plumbing); `infra-failure` marks those.
            // An image the policy refuses, a pull the registry refuses, or an
            // image that can't run as a box, is the user's to fix and says how. (`Start` was previously
            // misclassified as a user failure, charging CUS and leaking
            // containerd internals when Kata setup retries were exhausted.)
            let compute_units = 0;
            let (user_message, is_infra_failure) = match &e {
                ExecutorError::ImageNotAllowed(img) => (
                    format!(
                        "Image '{}' is not allowed by the container image policy",
                        img
                    ),
                    false,
                ),
                ExecutorError::SlotTimeout(secs) => (
                    format!("Timed out waiting for execution slot ({}s)", secs),
                    true,
                ),
                ExecutorError::ImagePull(detail) => {
                    // registry-auth names the ctx entry holding the credential.
                    let auth_entry = args
                        .get("registry_auth")
                        .and_then(|auth| auth.get("secret"))
                        .and_then(|entry| entry.as_str());
                    let failure = executor::describe_pull_failure(detail, &image, auth_entry);
                    (failure.message, failure.infra)
                }
                // The image can't run as a box; the message says why.
                ExecutorError::ImageConfig(message) => (message.clone(), false),
                ExecutorError::Start(_) => ("Failed to start container".to_string(), true),
                _ => ("Container infrastructure error".to_string(), true),
            };
            let error = task_failure_json(
                &user_message,
                Some(serde_json::json!({
                    "duration-ms": duration_ms,
                    "slot-wait-ms": timings.slot_wait_ms,
                    "image-pull-ms": timings.image_pull_ms,
                    "runtime-start-ms": timings.runtime_start_ms,
                    "execution-ms": timings.execution_ms,
                    "logs-collect-ms": timings.logs_collect_ms,
                    "size": limits.size.as_str(),
                    "compute-units": compute_units,
                    "infra-failure": is_infra_failure,
                })),
            );
            let persisted = complete_task_with_retry_and_event(
                &db,
                &stream_publisher,
                &task_id,
                env_id,
                stream_id,
                &function_name,
                &request.task_type,
                TaskStatus::Failed,
                Some(&error),
                Some(duration_ms),
                Some(&worker_id),
            )
            .await;
            if persisted {
                publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
            }
            if compute_units > 0 {
                check_cus_thresholds(&db, org_id, env_id, &usage_stats_cache).await;
            }
            if persisted {
                enqueue_committed_retry(&db, &task_queue, &task_id, &request).await;
            }
            tracing::error!(
                task_id = %task_id,
                image = %image,
                backend = %executor.backend(),
                "Container task failed: {}", e
            );
        }
        ContainerRun::DeadlineExceeded => {
            let compute_units = limits.size.compute_units(duration_ms);
            let error = task_failure_json(
                "Container task timed out",
                Some(serde_json::json!({
                    "duration-ms": duration_ms,
                    "backend": executor.backend().to_string(),
                    "size": limits.size.as_str(),
                    "compute-units": compute_units,
                })),
            );
            let persisted = complete_task_with_retry_and_event(
                &db,
                &stream_publisher,
                &task_id,
                env_id,
                stream_id,
                &function_name,
                &request.task_type,
                TaskStatus::TimedOut,
                Some(&error),
                Some(duration_ms),
                Some(&worker_id),
            )
            .await;
            if persisted {
                publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
            }
            if compute_units > 0 {
                check_cus_thresholds(&db, org_id, env_id, &usage_stats_cache).await;
            }
            if persisted {
                enqueue_committed_retry(&db, &task_queue, &task_id, &request).await;
            }
            tracing::warn!(
                task_id = %task_id,
                image = %image,
                timeout_ms,
                backend = %executor.backend(),
                "Container task timed out"
            );
        }
        // Settled with its cancellation above.
        ContainerRun::Cancelled { .. } => {}
    }

    Ok(())
}

/// How a container task's workload ended.
enum ContainerRun {
    /// The backend returned: the container exited, the backend's own timeout
    /// stopped it, or the backend failed.
    Finished(executor::ExecutorResult<executor::ContainerOutput>),
    /// The claim-anchored task deadline passed before the backend returned.
    DeadlineExceeded,
    /// `::hot::task/cancel` arrived and the worker stopped the workload.
    /// `container_id` names the Docker container it killed, if one started.
    Cancelled { container_id: Option<String> },
}

/// How often a running Docker container's status is read when its exit
/// isn't reported sooner.
const DOCKER_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// The last status read, at the deadline, gets this long, so a container
/// that exited just before the deadline is not reported as timed out.
const DOCKER_FINAL_INSPECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DockerWatch {
    Exited(i64),
    DeadlineExceeded,
    Cancelled,
}

/// Watch a started Docker container until it exits, the task deadline
/// passes, or the task is cancelled. Docker's wait endpoint wakes the loop
/// as soon as the container stops; `inspect` every `poll_interval` covers a
/// wait that ended early or never answers. The status is read once more at
/// the deadline, so an exit in the last interval still counts as one.
async fn watch_docker_container(
    executor: &executor::BoxExecutor,
    container_id: &str,
    task_id: &Uuid,
    deadline: tokio::time::Instant,
    cancel: &container_cancel::CancelWatch,
    poll_interval: std::time::Duration,
) -> DockerWatch {
    use futures::future::{FusedFuture, FutureExt};

    let stopped = executor.wait_not_running(container_id).fuse();
    tokio::pin!(stopped);
    loop {
        let wake = (tokio::time::Instant::now() + poll_interval).min(deadline);
        tokio::select! {
            biased;
            () = cancel.cancelled() => return DockerWatch::Cancelled,
            () = &mut stopped, if !stopped.is_terminated() => {}
            () = tokio::time::sleep_until(wake) => {}
        }
        let at_deadline = tokio::time::Instant::now() >= deadline;
        let inspect_by = if at_deadline {
            tokio::time::Instant::now() + DOCKER_FINAL_INSPECT_TIMEOUT
        } else {
            deadline
        };
        let inspect_res = tokio::select! {
            biased;
            () = cancel.cancelled() => return DockerWatch::Cancelled,
            res = tokio::time::timeout_at(inspect_by, executor.inspect_status(container_id)) => res,
        };
        match inspect_res {
            Ok(Ok(Some(code))) => return DockerWatch::Exited(code),
            Ok(Err(executor::ExecutorError::ContainerNotFound(_))) => {
                tracing::warn!(
                    task_id = %task_id,
                    container_id = %container_id,
                    "Container disappeared during execution"
                );
                return DockerWatch::Exited(-1);
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    task_id = %task_id,
                    container_id = %container_id,
                    "Poll inspect failed: {}", e
                );
            }
            Ok(Ok(None)) | Err(_) => {}
        }
        if at_deadline {
            return DockerWatch::DeadlineExceeded;
        }
    }
}

/// A container task's run has no VM to end it, so finish it from the task's
/// terminal status. A task that isn't terminal (deferred, or still running on
/// another worker) keeps its run as it is, and one that failed before its
/// claim never had a run.
async fn finish_container_task_run(db: &DatabasePool, env_id: Uuid, task_id: Uuid) {
    let task = match tokio::time::timeout(DB_CALL_TIMEOUT, Task::get(db, &task_id)).await {
        Ok(Ok(task)) => task,
        _ => return,
    };
    let (Some(run_id), Some(status)) = (task.run_id, run_status_for_task(task.task_status_id))
    else {
        return;
    };
    match tokio::time::timeout(
        DB_CALL_TIMEOUT,
        hot::db::run::Run::finish_if_running(db, &env_id, &run_id, &status),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!(task_id = %task_id, run_id = %run_id, "Failed to finish container task run: {}", e);
        }
        Err(_) => {
            tracing::warn!(task_id = %task_id, run_id = %run_id, "Finishing container task run timed out");
        }
    }
}

/// The run status that matches a terminal task status.
fn run_status_for_task(task_status_id: i16) -> Option<hot::db::run::RunStatus> {
    use hot::db::run::RunStatus;
    match task_status_id {
        id if id == TaskStatus::Completed.as_id() => Some(RunStatus::Succeeded),
        id if id == TaskStatus::Failed.as_id() || id == TaskStatus::TimedOut.as_id() => {
            Some(RunStatus::Failed)
        }
        id if id == TaskStatus::Cancelled.as_id() => Some(RunStatus::Cancelled),
        _ => None,
    }
}

/// Elapsed billable milliseconds for a container task, measured from the
/// point the worker actually dispatched the workload (post-setup) — never
/// from claim. The task DEADLINE is anchored at claim so setup and runtime
/// share one wall-clock budget, but billing CUS = ceil(duration ×
/// multiplier) and the user-visible `duration-ms` must only cover the
/// execution window: worker-side setup (bundle download/extract,
/// file-server start) is infrastructure time, not user compute.
///
/// The same boundary applies on the way out: snapshot at the moment
/// execution ends (result returned / timeout fired / error surfaced),
/// never after teardown — see `bill_before_cleanup`.
fn billable_execution_ms(execution_start: std::time::Instant) -> i64 {
    billable_execution_ms_at(execution_start, std::time::Instant::now())
}

/// Billable window ending at an explicit instant instead of "now". Used
/// when the executor itself reports when the workload finished (see
/// `ContainerTimings::workload_ended_at`), which is always at or before
/// the caller's own post-await snapshot.
fn billable_execution_ms_at(
    execution_start: std::time::Instant,
    workload_end: std::time::Instant,
) -> i64 {
    workload_end
        .saturating_duration_since(execution_start)
        .as_millis()
        .min(i64::MAX as u128) as i64
}

/// Billable window for the atomic (Kata) arm: prefer the workload-end
/// instant the executor stamped BEFORE its internal teardown (FIFO/log
/// finalize, kill, VM/snapshot/netns cleanup) — a post-await snapshot alone
/// would bill that teardown as user compute. `fallback_ms` is the caller's
/// own pre-cleanup snapshot, used for paths that never stamp the instant
/// (outer-timeout cancellation, setup failures).
fn billable_ms_preferring_executor_window(
    execution_start: std::time::Instant,
    workload_ended_at: Option<std::time::Instant>,
    fallback_ms: i64,
) -> i64 {
    workload_ended_at.map_or(fallback_ms, |ended_at| {
        billable_execution_ms_at(execution_start, ended_at)
    })
}

/// BILLING POLICY for container tasks ("RunPod-shaped split", decided
/// after market research): the billed window EXCLUDES the two
/// platform-owned phases — execution-slot wait and container image pull —
/// while container/VM boot and runtime init REMAIN billed. Rationale:
/// slot availability and image-cache warmth are platform capacity and
/// placement concerns the user cannot influence, whereas boot/init cost
/// is a direct function of the image and size the user chose. The task
/// DEADLINE stays anchored at claim and is deliberately unaffected, and
/// the observability timing JSON keeps reporting every phase raw
/// (undeducted): `billed_ms = window_ms - in-window(slot_wait + pull)`,
/// saturating at zero.
///
/// Phase-vs-anchor layout, verified against both executors so nothing is
/// double-subtracted:
/// - Docker container tasks (phased `create_and_start`): the image pull
///   runs INSIDE the call, strictly after `execution_start`. There is no
///   in-window slot wait to subtract — the phased path has no
///   executor-internal semaphore (`execute_with_limits`' semaphore is not
///   on this path), and the worker's own concurrency gate, the resource
///   budget, is acquired in `process_container_task` BEFORE claim and
///   before `execution_start`, so its wait never overlaps the billed
///   window (it is reported separately as `capacity_wait_ms`).
/// - Kata (`execute_with_extras`): both the VM-slot semaphore wait and
///   the image pull (which also covers devmapper disk admission) run
///   inside the executor, strictly after `execution_start`.
///
/// The overlap computation additionally clamps each phase to
/// [`execution_start`, window end], so a phase that somehow began before
/// the anchor could still never be subtracted twice or beyond its
/// in-window share.
///
/// Partial phases are resolved in the user's favor: a phase that started
/// but never closed inside the window — pull failed midway, or the outer
/// deadline cancelled the executor future mid-phase — counts as
/// unbillable from its start to the end of the window, because from that
/// point until the billing snapshot the worker was doing platform work,
/// never running user code.
fn billed_ms_excluding_platform_phases(
    execution_start: std::time::Instant,
    window_ms: i64,
    timings: &executor::ContainerTimings,
) -> i64 {
    let window_end = execution_start + std::time::Duration::from_millis(window_ms.max(0) as u64);
    let unbillable_ms = platform_phase_overlap_ms(
        timings.slot_wait_started_at,
        timings.slot_wait_ended_at,
        execution_start,
        window_end,
    )
    .saturating_add(platform_phase_overlap_ms(
        timings.image_pull_started_at,
        timings.image_pull_ended_at,
        execution_start,
        window_end,
    ));
    window_ms.max(0).saturating_sub(unbillable_ms)
}

/// Overlap of one platform-owned phase with the billed window
/// [`window_start`, `window_end`], in ms. A stamped start with
/// `ended_at == None` means the phase was still in flight when the window
/// closed (failed or cancelled midway): it is treated as running to the
/// end of the window — conservative in the user's favor. A phase that
/// never started contributes zero.
fn platform_phase_overlap_ms(
    started_at: Option<std::time::Instant>,
    ended_at: Option<std::time::Instant>,
    window_start: std::time::Instant,
    window_end: std::time::Instant,
) -> i64 {
    let Some(started_at) = started_at else {
        return 0;
    };
    ended_at
        .unwrap_or(window_end)
        .min(window_end)
        .saturating_duration_since(started_at.max(window_start))
        .as_millis()
        .min(i64::MAX as u128) as i64
}

/// Snapshot the billable execution window at the moment execution ends,
/// THEN run `cleanup`. Teardown — log collection, container kill/remove,
/// leaked-VM reaping — runs behind its own bounded envelopes (up to
/// `KATA_TIMEOUT_CLEANUP_ENVELOPE` after a Kata timeout) and is worker
/// infrastructure time: letting it precede the snapshot would inflate both
/// the CUS charge and the user-visible `duration-ms`.
async fn bill_before_cleanup<F>(execution_start: std::time::Instant, cleanup: F) -> (i64, F::Output)
where
    F: std::future::Future,
{
    let duration_ms = billable_execution_ms(execution_start);
    (duration_ms, cleanup.await)
}

/// Persist the point where user workload code actually begins, plus the
/// non-overlapping Waiting subphases that precede it.
#[allow(clippy::too_many_arguments)]
async fn record_task_workload_start(
    db: &DatabasePool,
    task_id: &Uuid,
    claimed_at: chrono::DateTime<chrono::Utc>,
    workload_started_at: chrono::DateTime<chrono::Utc>,
    capacity_wait_ms: i64,
    image_pull_ms: i64,
    runtime_start_ms: i64,
    code_setup_started_at: Option<chrono::DateTime<chrono::Utc>>,
) {
    let claimed_to_workload_ms = workload_started_at
        .signed_duration_since(claimed_at)
        .num_milliseconds()
        .max(0);
    let worker_preparation_ms = claimed_to_workload_ms
        .saturating_sub(capacity_wait_ms.max(0))
        .saturating_sub(image_pull_ms.max(0))
        .saturating_sub(runtime_start_ms.max(0));
    let mut patch = serde_json::json!({
        "workload_started_at": workload_started_at.to_rfc3339(),
        "capacity_wait_ms": capacity_wait_ms.max(0),
        "image_pull_ms": image_pull_ms.max(0),
        "runtime_start_ms": runtime_start_ms.max(0),
        "worker_preparation_ms": worker_preparation_ms,
    });
    // A code task's own setup (its message channel, bytecode and context),
    // which begins once the task holds its lease and its slots.
    if let Some(code_setup_started_at) = code_setup_started_at {
        patch["code_setup_started_at"] = code_setup_started_at.to_rfc3339().into();
    }
    match tokio::time::timeout(
        TASK_TIMING_DB_TIMEOUT,
        Task::merge_timing(db, task_id, &patch),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!(task_id = %task_id, "Failed to persist task workload timing: {}", e);
        }
        Err(_) => {
            tracing::warn!(task_id = %task_id, "Task workload timing write timed out; continuing");
        }
    }
}

async fn persist_container_timings(
    db: &DatabasePool,
    task_id: &Uuid,
    claimed_at: chrono::DateTime<chrono::Utc>,
    resource_capacity_wait_ms: i64,
    timings: &executor::ContainerTimings,
) {
    let Some(workload_started_at) = timings.workload_started_at else {
        return;
    };
    let capacity_wait_ms = resource_capacity_wait_ms.saturating_add(timings.slot_wait_ms.max(0));
    record_task_workload_start(
        db,
        task_id,
        claimed_at,
        workload_started_at,
        capacity_wait_ms,
        timings.image_pull_ms,
        timings.runtime_start_ms,
        None,
    )
    .await;
    match tokio::time::timeout(
        TASK_TIMING_DB_TIMEOUT,
        Task::merge_timing(
            db,
            task_id,
            &serde_json::json!({
                "workload_execution_ms": timings.execution_ms.max(0),
                "logs_collect_ms": timings.logs_collect_ms.max(0),
            }),
        ),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!(task_id = %task_id, "Failed to persist task execution timing: {}", e);
        }
        Err(_) => {
            tracing::warn!(task_id = %task_id, "Task execution timing write timed out; continuing");
        }
    }
}

async fn finalize_task_timing(db: &DatabasePool, task_id: &Uuid) -> Option<i64> {
    match tokio::time::timeout(
        DB_CALL_TIMEOUT,
        Task::finalize_timing_and_get_duration(db, task_id),
    )
    .await
    {
        Ok(Ok(duration_ms)) => duration_ms,
        Ok(Err(e)) => {
            tracing::warn!(task_id = %task_id, "Failed to finalize task timing: {}", e);
            None
        }
        Err(_) => {
            tracing::warn!(
                task_id = %task_id,
                timeout_secs = DB_CALL_TIMEOUT.as_secs(),
                "Task timing finalization timed out"
            );
            None
        }
    }
}

/// Execute a Hot code task (task_type == "code" or default).
/// How long a code task whose build needs a newer Hot waits for a newer task
/// worker before an older one fails it. A rolling upgrade replaces every task
/// worker well within this.
const NEWER_RUNTIME_WAIT: chrono::Duration = chrono::Duration::minutes(30);

/// Whether this runtime refuses `build` only because a newer Hot of the same
/// major version made it, so a newer task worker can run it. A build of
/// another major version needs a redeploy instead.
fn build_awaits_newer_runtime(build: &Build) -> bool {
    build.runtime_version_error_message().is_some()
        && newer_runtime_of_major_runs(
            build.engine_version.as_deref(),
            build.hot_std_version.as_deref(),
            hot::version::current_runtime_version(),
        )
}

/// Whether the newest release of `runtime`'s major version can run a build
/// with these versions: it can exactly when the build's only problem on
/// `runtime` is being newer.
fn newer_runtime_of_major_runs(
    engine_version: Option<&str>,
    hot_std_version: Option<&str>,
    runtime: &str,
) -> bool {
    let major = runtime.split('.').next().unwrap_or(runtime);
    hot::version::check_runtime_version_compatibility(
        engine_version,
        hot_std_version,
        &format!("{major}.{}.{}", u64::MAX, u64::MAX),
    )
    .compatible
}

#[allow(clippy::too_many_arguments)]
async fn process_code_task(
    request: TaskRequest,
    task_id: Uuid,
    stream_id: Uuid,
    env_id: Uuid,
    build_id: Uuid,
    durable_org_id: Uuid,
    build: Build,
    project: hot::db::Project,
    bundle_lease: hot::bundle_extractions::BundleLease,
    timeout_ms: u64,
    retry_attempt: i16,
    retry_config: RetryConfig,
    db: Arc<DatabasePool>,
    task_queue: Arc<ProcessingQueue<TaskRequest>>,
    stream_publisher: Arc<StreamPubSub>,
    bytecode_cache: Arc<BytecodeCache>,
    worker_conf: Val,
    event_publisher: Option<Arc<dyn EventPublisher>>,
    execution_services: Arc<TaskExecutionServices>,
    coordinator: Arc<shutdown::TaskShutdownCoordinator>,
    claimed_at: chrono::DateTime<chrono::Utc>,
    capacity_wait_ms: i64,
    worker_id: String,
    blocking_execution_permit: tokio::sync::OwnedSemaphorePermit,
    task_deadline: tokio::time::Instant,
    code_run_slots: Arc<hot::run_slots::RunSlots>,
    terminal_persisted: Arc<AtomicBool>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let code_setup_started_at = chrono::Utc::now();
    let function_name = request.function_name.clone();
    let task_type = request.task_type.clone();
    let org_id = Some(durable_org_id);

    let setup = async {
        emit_task_started(
            &stream_publisher,
            task_id,
            env_id,
            stream_id,
            &function_name,
            &task_type,
        )
        .await;

        // A build this runtime can't run, made with another major version of
        // Hot, never runs here, even after its project is redeployed. One
        // made by a newer Hot of this major version only reaches this point
        // after waiting `NEWER_RUNTIME_WAIT` for a newer task worker.
        if let Some(reason) = build.runtime_version_error_message() {
            return Err(if build_awaits_newer_runtime(&build) {
                format!(
                    "{reason}. No task worker running a newer Hot took the task within {} \
                     minutes; upgrade the task workers, and start the task again",
                    NEWER_RUNTIME_WAIT.num_minutes()
                )
            } else {
                format!("{reason}. Redeploy the project, and start the task again")
            });
        }

        let (cached, blocking_execution_permit) = load_bytecode(
            &build_id,
            Arc::clone(&bytecode_cache),
            Some(&db),
            Some(&worker_conf),
            PreloadedBuild {
                build: &build,
                project: &project,
                org_id: durable_org_id,
            },
            &bundle_lease,
            blocking_execution_permit,
        )
        .await?;

        let store = execution_services
            .store_for(&worker_conf, durable_org_id, env_id)
            .await;
        let embedding_provider = execution_services.embedding_provider();
        let file_storage = execution_services.file_storage().await;

        let trace_calls =
            hot::db::features::Features::call_tracing_for_org_cached(&db, &durable_org_id).await;
        Ok::<_, String>((
            cached,
            blocking_execution_permit,
            store,
            embedding_provider,
            file_storage,
            trace_calls,
        ))
    };
    let (cached, blocking_execution_permit, store, embedding_provider, file_storage, trace_calls) =
        match await_claimed_task_deadline(task_deadline, setup).await {
            Ok(Ok(setup)) => setup,
            Ok(Err(error_message)) => {
                let error = task_failure_json(&format!("Build load failed: {error_message}"), None);
                if complete_task_with_event(
                    &db,
                    &stream_publisher,
                    &task_id,
                    env_id,
                    stream_id,
                    &function_name,
                    &task_type,
                    TaskStatus::Failed,
                    Some(&error),
                    None,
                    Some(&worker_id),
                )
                .await
                {
                    publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
                }
                return Ok(());
            }
            Err(_) => {
                let error = task_failure_json("Task timed out during setup", None);
                if complete_task_with_retry_and_event(
                    &db,
                    &stream_publisher,
                    &task_id,
                    env_id,
                    stream_id,
                    &function_name,
                    &task_type,
                    TaskStatus::TimedOut,
                    Some(&error),
                    None,
                    Some(&worker_id),
                )
                .await
                {
                    publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
                    enqueue_committed_retry(&db, &task_queue, &task_id, &request).await;
                }
                tracing::warn!(task_id = %task_id, timeout_ms, "Task timed out during setup");
                return Ok(());
            }
        };

    let blob_store = execution_services.blob_store_with_storage(&db, file_storage.as_ref());

    // Convert JSON args -> Val. Arguments in blob storage that can't be read
    // fail the task: it must not run on anything but what it was started with.
    let args_val: Val = serde_json::from_value(request.args.clone()).unwrap_or(Val::Null);
    let read_args = read_task_value(&db, blob_store.as_deref(), org_id, env_id, args_val);
    let args_val = match await_claimed_task_deadline(task_deadline, read_args).await {
        Ok(Ok(args_val)) => args_val,
        outcome => {
            let reason = match outcome {
                Ok(Err(error_message)) => error_message,
                _ => "timed out".to_string(),
            };
            let error =
                task_failure_json(&format!("Task arguments could not be read: {reason}"), None);
            if complete_task_with_retry_and_event(
                &db,
                &stream_publisher,
                &task_id,
                env_id,
                stream_id,
                &function_name,
                &task_type,
                TaskStatus::Failed,
                Some(&error),
                None,
                Some(&worker_id),
            )
            .await
            {
                publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
                enqueue_committed_retry(&db, &task_queue, &task_id, &request).await;
            }
            tracing::error!(task_id = %task_id, "Task arguments could not be read: {reason}");
            return Ok(());
        }
    };

    // Set up task receive channel (for ::hot::task/receive)
    let (inbox_tx, inbox_rx) = mpsc::channel::<Val>(256);
    let inbox_rx = Arc::new(parking_lot::Mutex::new(inbox_rx));

    // Cancel signal — notified when a $cancel message arrives
    let cancel_notify = Arc::new(tokio::sync::Notify::new());

    // Subscribe to inbound task messages via pub/sub and forward to the inbox channel
    let inbox_tx_clone = inbox_tx.clone();
    let task_id_for_sub = task_id;
    let task_env_id = env_id;
    let cancel_notify_fwd = Arc::clone(&cancel_notify);
    let mut sub =
        match await_claimed_task_deadline(task_deadline, stream_publisher.subscribe_task(task_id))
            .await
        {
            Ok(Ok(sub)) => sub,
            // The row is claimed, so fail it as the setup steps above do: an
            // error returned from here would leave it running.
            outcome => {
                let (status, message) = match outcome {
                    Ok(Err(e)) => (
                        TaskStatus::Failed,
                        format!("Task message channel could not be opened: {e}"),
                    ),
                    _ => (
                        TaskStatus::TimedOut,
                        "Task timed out during setup".to_string(),
                    ),
                };
                let error = task_failure_json(&message, None);
                if complete_task_with_retry_and_event(
                    &db,
                    &stream_publisher,
                    &task_id,
                    env_id,
                    stream_id,
                    &function_name,
                    &task_type,
                    status,
                    Some(&error),
                    None,
                    Some(&worker_id),
                )
                .await
                {
                    publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
                    enqueue_committed_retry(&db, &task_queue, &task_id, &request).await;
                }
                tracing::error!(task_id = %task_id, "{message}");
                return Ok(());
            }
        };
    let db_for_cancel = Arc::clone(&db);
    let cancel_poll_interval = if matches!(stream_publisher.as_ref(), StreamPubSub::Redis(_)) {
        // Redis pub/sub pushes `$cancel` immediately; keep a 5s DB fallback for
        // lost pub/sub messages without hammering Postgres on short/medium tasks.
        std::time::Duration::from_secs(5)
    } else {
        std::time::Duration::from_secs(2)
    };
    let inbox_forwarder = tokio::spawn(async move {
        // Catch cancellations that landed before the pub/sub subscription was
        // registered, or in setups where pub/sub is in-process (e.g. `hot dev`).
        if container_cancel::row_is_cancelled(&db_for_cancel, &task_id_for_sub).await {
            cancel_notify_fwd.notify_one();
            let _ = inbox_tx_clone.try_send(hot::val!({"$cancel": true}));
            return;
        }
        let mut db_poll = tokio::time::interval(cancel_poll_interval);
        db_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        db_poll.tick().await;
        loop {
            tokio::select! {
                biased;
                next = sub.next() => match next {
                    // `::hot::task/send` and `cancel` check the task's env
                    // before publishing; drop anything that doesn't name it.
                    StreamNext::Event(StreamEvent::TaskMessage {
                        env_id: sender_env, ..
                    }) if sender_env != Some(task_env_id) => {
                        tracing::warn!(
                            task_id = %task_id_for_sub,
                            sender_env = ?sender_env,
                            "Dropping task message from another environment"
                        );
                    }
                    StreamNext::Event(StreamEvent::TaskMessage { payload, .. }) => {
                        let is_cancel = payload
                            .as_object()
                            .and_then(|m| m.get("$cancel"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);

                        let val: Val = serde_json::from_value(payload).unwrap_or(Val::Null);
                        if is_cancel {
                            cancel_notify_fwd.notify_one();
                            let _ = inbox_tx_clone.try_send(val);
                            break;
                        }
                        match inbox_tx_clone.try_send(val) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(val)) => {
                                // The inbox holds 256 unread messages. Wait
                                // for room instead of dropping this one, but
                                // keep watching the row: a cancel must not
                                // wait behind an inbox the task is not
                                // reading. `Task::cancel` flips the row before
                                // it publishes `$cancel`, so the poll sees it.
                                let mut held = Some(val);
                                let mut stop = false;
                                while held.is_some() {
                                    tokio::select! {
                                        biased;
                                        permit = inbox_tx_clone.reserve() => match permit {
                                            Ok(permit) => {
                                                if let Some(val) = held.take() {
                                                    permit.send(val);
                                                }
                                            }
                                            Err(_) => {
                                                stop = true;
                                                break;
                                            }
                                        },
                                        _ = db_poll.tick() => {
                                            if container_cancel::row_is_cancelled(&db_for_cancel, &task_id_for_sub).await {
                                                cancel_notify_fwd.notify_one();
                                                stop = true;
                                                break;
                                            }
                                        }
                                    }
                                }
                                if stop {
                                    break;
                                }
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                    StreamNext::Event(_) | StreamNext::Idle => {}
                    StreamNext::Closed => {
                        if container_cancel::row_is_cancelled(&db_for_cancel, &task_id_for_sub).await {
                            cancel_notify_fwd.notify_one();
                            let _ = inbox_tx_clone.try_send(hot::val!({"$cancel": true}));
                        }
                        break;
                    }
                },
                _ = db_poll.tick() => {
                    if container_cancel::row_is_cancelled(&db_for_cancel, &task_id_for_sub).await {
                        cancel_notify_fwd.notify_one();
                        let _ = inbox_tx_clone.try_send(hot::val!({"$cancel": true}));
                        break;
                    }
                }
            }
        }
    });

    // One durable identity across queue redelivery and its atomic run reservation.
    let run_id = task_id;
    let user_id = request
        .user_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok());

    let run_deadline = chrono::Duration::from_std(
        task_deadline.saturating_duration_since(tokio::time::Instant::now()),
    )
    .ok()
    .map(|duration| RunDeadline::from(chrono::Utc::now() + duration));

    let execution_context = ExecutionContext {
        env_id: Some(env_id),
        env_name: None,
        user_id,
        org_id,
        org_slug: None,
        run_id,
        stream_id,
        run_type_id: hot::db::run::RunType::Task.as_id(),
        build_id: Some(build_id),
        build_hash: None,
        project_id: request
            .project_id
            .as_deref()
            .and_then(|s| Uuid::parse_str(s).ok()),
        project_name: request.project_name.clone(),
        event_id: None,
        origin_run_id: request
            .origin_run_id
            .as_deref()
            .and_then(|s| Uuid::parse_str(s).ok()),
        retry_attempt,
        max_retries: 0,
        retry_delay_ms: 0,
        secret_keys: Default::default(),
        secret_value_hashes: Default::default(),
        secret_values: Default::default(),
        access_id: None,
        agent_type: None,
        event_handler_fn: None,
        queue_timing: None,
        deadline_at: run_deadline.clone(),
        trace_calls,
    }
    .with_retry_config(&retry_config);

    let origin_run_id = execution_context.origin_run_id;

    let task_cancelled = Arc::new(AtomicBool::new(false));
    let emitter: Option<Arc<dyn EngineEventEmitter>> =
        Some(Arc::new(cancelled_run::CancelledRunEmitter {
            inner: execution_services.shared_emitter(file_storage.as_ref()),
            run_id,
            cancelled: Arc::clone(&task_cancelled),
        }));

    let db_exec = Arc::clone(&db);
    let sp_exec = Arc::clone(&stream_publisher);
    let fn_name_exec = function_name.clone();
    let conf_exec = worker_conf.clone();
    let vm_cancel_token = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let vm_cancel_for_task = Arc::clone(&vm_cancel_token);

    // Register the cancel token so the shutdown coordinator can signal this VM
    coordinator.set_cancel_token(&task_id, Arc::clone(&vm_cancel_token));

    // Acquire a CPU `RunSlot` right before entering `spawn_blocking` so async
    // DB/Redis/blob setup never starves active VMs.
    let run_slot_permit = match tokio::select! {
        biased;
        _ = cancel_notify.notified() => Err(true),
        permit = acquire_code_cpu_slot(&code_run_slots, task_deadline) => permit.ok_or(false),
    } {
        Ok(permit) => permit,
        Err(true) => {
            let cancellation = task_cancellation_json("Task cancelled via $cancel message", None);
            if complete_task_with_event(
                &db,
                &stream_publisher,
                &task_id,
                env_id,
                stream_id,
                &function_name,
                &task_type,
                TaskStatus::Cancelled,
                Some(&cancellation),
                None,
                Some(&worker_id),
            )
            .await
            {
                terminal_persisted.store(true, Ordering::Release);
                publish_task_alert(
                    &db,
                    org_id,
                    env_id,
                    &task_id,
                    "task:cancelled",
                    &cancellation,
                )
                .await;
            }
            drop(inbox_tx);
            inbox_forwarder.abort();
            return Ok(());
        }
        Err(false) => {
            let timeout_err = task_failure_json(
                &format!(
                    "Task timed out after {}ms waiting for CPU execution slot",
                    timeout_ms
                ),
                Some(serde_json::json!({"timeout": true, "timeout_ms": timeout_ms})),
            );
            if complete_task_with_retry_and_event(
                &db,
                &stream_publisher,
                &task_id,
                env_id,
                stream_id,
                &function_name,
                &task_type,
                // The same status as a timeout during setup or execution.
                TaskStatus::TimedOut,
                Some(&timeout_err),
                None,
                Some(&worker_id),
            )
            .await
            {
                terminal_persisted.store(true, Ordering::Release);
                publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &timeout_err)
                    .await;
                enqueue_committed_retry(&db, &task_queue, &task_id, &request).await;
            }
            drop(inbox_tx);
            inbox_forwarder.abort();
            return Ok(());
        }
    };
    let run_slot_handle = run_slot_permit.handle();

    let panic_label = format!("task_worker:{}:{}", fn_name_exec, task_id);
    let resource_registry_for_task = hot::lang::hot::resource::get_build_registry(&build_id)
        .unwrap_or_else(|| Arc::new(hot::lang::hot::resource::ResourceRegistry::default()));
    let workload_started_at = chrono::Utc::now();
    let (execution_complete, _execution_watch) =
        hot::execution_watchdog::tasks().execution(org_id, task_id);
    // The blocking thread and the async timeout/cancellation path must agree
    // on whether a run started, even if the JoinHandle is dropped first.
    let vm_started = Arc::new(std::sync::OnceLock::new());
    let start = Arc::clone(&vm_started);
    let task_handle = tokio::task::spawn_blocking(move || {
        let _execution_complete = execution_complete;
        // The blocking pool can queue the closure past the deadline even
        // after a timely slot acquisition. Never enter the VM in that case.
        if !*start.get_or_init(|| tokio::time::Instant::now() < task_deadline) {
            return None;
        }
        let _pre_admitted =
            hot::lang::runtime::vm::enter_pre_admitted_execution(durable_org_id, env_id, run_id);
        let _run_slot_scope = hot::run_slots::enter_run_slot(Some(run_slot_handle));
        // Hold the blocking-execution slot for the lifetime of the THREAD,
        // not the JoinHandle: when the timeout arm drops the handle, this
        // detached thread keeps consuming a permit until the closure returns,
        // so admission backpressure reflects wedged VM threads.
        let _blocking_pool_scope = hot::lang::hot::native_io::BlockingPoolScope::enter(Arc::clone(
            blocking_execution_permit.semaphore(),
        ));
        let _blocking_execution_permit = blocking_execution_permit;
        // Likewise the extraction: a wedged VM can still read its resources.
        let _bundle_lease = bundle_lease;
        // Scope this task's view of `::hot::resource/*` to the bundle that
        // produced its bytecode. The guard installs the per-build registry
        // as a thread-local before user code runs and restores the prior
        // value (typically `None`) on drop, so panics still leave the
        // thread in a clean state. Missing bundle metadata must never fall
        // through to another project's process-global host resources.
        let _resource_guard =
            hot::lang::hot::resource::ThreadRegistryGuard::install(resource_registry_for_task);
        // Wrap user-code execution in run_user_code so any panic from the
        // user's Hot code becomes a structured UserCodePanic that we surface
        // as a typed task failure (with location, thread, optional backtrace)
        // instead of a generic "Task panicked" string. spawn_blocking still
        // catches panics outside this boundary as defense-in-depth.
        let result = match hot::lang::user_code::run_user_code(&panic_label, || {
            hot::lang::engine::Engine::call_function_with_cached_bytecode_and_task(
                &fn_name_exec,
                std::slice::from_ref(&args_val),
                cached,
                Some(&conf_exec),
                emitter,
                Some(execution_context),
                event_publisher,
                None,
                Some(db_exec),
                Some(sp_exec),
                Some(inbox_rx),
                None,
                file_storage,
                store,
                embedding_provider,
                Some(vm_cancel_for_task),
                Some(task_id),
            )
        }) {
            Ok(result) => result,
            Err(panic) => {
                tracing::error!(
                    target: "hot::panic",
                    task_id = %task_id,
                    location = panic.location.as_deref().unwrap_or("<unknown>"),
                    thread = %panic.thread,
                    "user code panicked in task: {}",
                    panic.message,
                );
                // Render panic as a structured Hot Failure value so downstream
                // code can attach `panic: true`, location, thread, etc. via
                // normalize_val_to_task_failure.
                Ok(panic.to_failure_val())
            }
        };
        Some(result.and_then(|value| {
            value.check_shape("task result")?;
            match classify_task_terminal_result(&value) {
                Some((status, json, alert)) => Ok((Some((status, alert)), json)),
                None => value
                    .to_checked_json("task result")
                    .map(|json| (None, json)),
            }
        }))
    });
    // Timing is diagnostic; do not delay arming the claim-anchored execution
    // timeout behind its DB write. The write has its own short ceiling.
    let timing_db = Arc::clone(&db);
    tokio::spawn(async move {
        record_task_workload_start(
            &timing_db,
            &task_id,
            claimed_at,
            workload_started_at,
            capacity_wait_ms,
            0,
            0,
            Some(code_setup_started_at),
        )
        .await;
    });

    let ensure_run = async {
        // A timeout or cancellation before the blocking thread starts closes
        // the gate without creating a placeholder for a nonexistent run.
        if !*vm_started.get_or_init(|| false) {
            return false;
        }
        // The database writer may still be committing run:start.
        match hot::db::run::Run::ensure_run_exists(
            &db,
            &run_id,
            &env_id,
            &stream_id,
            Some(&build_id),
            hot::db::run::RunType::Task.as_id(),
            origin_run_id.as_ref(),
            &user_id.unwrap_or(Uuid::nil()),
            None,
        )
        .await
        {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(task_id = %task_id, run_id = %run_id, "Failed to ensure task run exists: {}", e);
                false
            }
        }
    };

    let execution_result = tokio::select! {
        // An expired wait and a blocking thread that never entered the VM
        // both use the normal timeout and retry path.
        result = await_claimed_task_deadline(task_deadline, task_handle) => result.ok().and_then(Result::transpose),
        _ = cancel_notify.notified() => {
            drop(run_slot_permit);
            tracing::info!(task_id = %task_id, "Task cancelled via $cancel message — signalling VM");
            task_cancelled.store(true, Ordering::Release);
            vm_cancel_token.store(true, std::sync::atomic::Ordering::Relaxed);
            let cancellation = task_cancellation_json("Task cancelled via $cancel message", None);
            let link_run_id = ensure_run.await.then_some(&run_id);
            if finish_task_with_event(&db, &stream_publisher, &task_id, env_id, stream_id, &function_name, &task_type, TaskStatus::Cancelled, Some(&cancellation), None, Some(&worker_id), false, link_run_id).await {
                terminal_persisted.store(true, Ordering::Release);
                publish_task_alert(&db, org_id, env_id, &task_id, "task:cancelled", &cancellation).await;
            }
            drop(inbox_tx);
            inbox_forwarder.abort();
            return Ok(());
        }
    };
    drop(run_slot_permit);

    let execution_result = unless_timed_out(execution_result, run_deadline.as_ref());

    drop(inbox_tx);
    inbox_forwarder.abort();

    if execution_result.is_none() {
        // Signal the VM before waiting on database I/O. Dropping its handle
        // alone does not stop a running blocking thread.
        vm_cancel_token.store(true, Ordering::Relaxed);
    }
    let link_run_id = ensure_run.await.then_some(&run_id);

    match execution_result {
        Some(Ok(Ok((terminal, result_json)))) => {
            if let Some((status, alert_name)) = terminal {
                if finish_task_with_event(
                    &db,
                    &stream_publisher,
                    &task_id,
                    env_id,
                    stream_id,
                    &function_name,
                    &task_type,
                    status.clone(),
                    Some(&result_json),
                    None,
                    Some(&worker_id),
                    true,
                    link_run_id,
                )
                .await
                {
                    terminal_persisted.store(true, Ordering::Release);
                    publish_task_alert(&db, org_id, env_id, &task_id, alert_name, &result_json)
                        .await;
                    if status == TaskStatus::Failed {
                        enqueue_committed_retry(&db, &task_queue, &task_id, &request).await;
                    }
                }
                tracing::info!(
                    task_id = %task_id,
                    status = status.as_str(),
                    "Task finished with terminal result"
                );
            } else {
                match store_task_result(
                    &db,
                    blob_store.as_ref(),
                    org_id,
                    env_id,
                    &task_id,
                    result_json,
                )
                .await
                {
                    Ok(result_json) => {
                        let persisted = finish_task_with_event(
                            &db,
                            &stream_publisher,
                            &task_id,
                            env_id,
                            stream_id,
                            &function_name,
                            &task_type,
                            TaskStatus::Completed,
                            Some(&result_json),
                            None,
                            Some(&worker_id),
                            false,
                            link_run_id,
                        )
                        .await;
                        if persisted {
                            terminal_persisted.store(true, Ordering::Release);
                        } else {
                            release_unstored_task_result(
                                &db,
                                blob_store.as_ref(),
                                org_id,
                                env_id,
                                &task_id,
                                &result_json,
                            )
                            .await;
                        }
                        tracing::info!(task_id = %task_id, status = "completed", "Task finished");
                    }
                    Err(e) => {
                        let error = task_failure_json(
                            &format!("Task finished, but its result could not be stored: {e}"),
                            None,
                        );
                        if finish_task_with_event(
                            &db,
                            &stream_publisher,
                            &task_id,
                            env_id,
                            stream_id,
                            &function_name,
                            &task_type,
                            TaskStatus::Failed,
                            Some(&error),
                            None,
                            Some(&worker_id),
                            true,
                            link_run_id,
                        )
                        .await
                        {
                            terminal_persisted.store(true, Ordering::Release);
                            publish_task_alert(
                                &db,
                                org_id,
                                env_id,
                                &task_id,
                                "task:failed",
                                &error,
                            )
                            .await;
                            enqueue_committed_retry(&db, &task_queue, &task_id, &request).await;
                        }
                        tracing::error!(task_id = %task_id, "Task result could not be stored: {e}");
                    }
                }
            }
        }
        Some(Ok(Err(e))) => {
            let error = task_failure_json(&e, None);
            if finish_task_with_event(
                &db,
                &stream_publisher,
                &task_id,
                env_id,
                stream_id,
                &function_name,
                &task_type,
                TaskStatus::Failed,
                Some(&error),
                None,
                Some(&worker_id),
                true,
                link_run_id,
            )
            .await
            {
                terminal_persisted.store(true, Ordering::Release);
                publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
                enqueue_committed_retry(&db, &task_queue, &task_id, &request).await;
            }
            tracing::error!(task_id = %task_id, "Task execution error: {}", e);
        }
        Some(Err(e)) => {
            let error = task_failure_json(&format!("Task panicked: {}", e), None);
            if finish_task_with_event(
                &db,
                &stream_publisher,
                &task_id,
                env_id,
                stream_id,
                &function_name,
                &task_type,
                TaskStatus::Failed,
                Some(&error),
                None,
                Some(&worker_id),
                true,
                link_run_id,
            )
            .await
            {
                terminal_persisted.store(true, Ordering::Release);
                publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
                enqueue_committed_retry(&db, &task_queue, &task_id, &request).await;
            }
            tracing::error!(task_id = %task_id, "Task panicked: {}", e);
        }
        None => {
            let error = task_failure_json("Task timed out", None);
            // Fenced with this worker's id: if the zombie reaper (or any other
            // actor) already made the row terminal, this write affects zero
            // rows, `complete_task_with_event` reports not-persisted, and the
            // alert + retry below are suppressed — the winning writer already
            // published its own event and retry.
            if finish_task_with_event(
                &db,
                &stream_publisher,
                &task_id,
                env_id,
                stream_id,
                &function_name,
                &task_type,
                TaskStatus::TimedOut,
                Some(&error),
                None,
                Some(&worker_id),
                true,
                link_run_id,
            )
            .await
            {
                terminal_persisted.store(true, Ordering::Release);
                publish_task_alert(&db, org_id, env_id, &task_id, "task:failed", &error).await;
                enqueue_committed_retry(&db, &task_queue, &task_id, &request).await;
            }
            tracing::warn!(task_id = %task_id, timeout_ms, "Task timed out — VM cancel signalled");
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Task event emission, alert publishing, and error normalization helpers
// ---------------------------------------------------------------------------

/// Build a `::hot::task/Failure` typed JSON value.
fn task_failure_json(msg: &str, err: Option<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({
        "$type": "::hot::task/Failure",
        "$val": {
            "msg": msg,
            "err": err.unwrap_or(serde_json::Value::Null)
        }
    })
}

/// Container output belongs in the task row, not every dashboard/alert frame.
/// Borrow ordinary failures so this never clones a large box result first.
fn task_notification_error(data: &serde_json::Value) -> std::borrow::Cow<'_, serde_json::Value> {
    const STDERR_TAIL_BYTES: usize = 4096;
    let Some(details) = data.pointer("/$val/err") else {
        return std::borrow::Cow::Borrowed(data);
    };
    if details
        .get("backend")
        .and_then(serde_json::Value::as_str)
        .is_none()
        || (details.get("stdout").is_none() && details.get("stderr").is_none())
    {
        return std::borrow::Cow::Borrowed(data);
    }
    let stderr = details
        .get("stderr")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let mut start = stderr.len().saturating_sub(STDERR_TAIL_BYTES);
    while !stderr.is_char_boundary(start) {
        start += 1;
    }
    let mut summary = serde_json::json!({
        "stderr": &stderr[start..],
        "output-truncated": true,
    });
    for field in [
        "exit-code",
        "backend",
        "duration-ms",
        "oom-killed",
        "signal",
    ] {
        if let Some(value) = details.get(field) {
            summary[field] = value.clone();
        }
    }
    std::borrow::Cow::Owned(task_failure_json(
        data.pointer("/$val/msg")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Container task failed"),
        Some(summary),
    ))
}

/// The organization a task's blobs belong to. A request rebuilt from its row
/// doesn't carry it.
async fn task_org_id(
    db: &DatabasePool,
    org_id: Option<Uuid>,
    env_id: Uuid,
) -> Result<Uuid, String> {
    match org_id {
        Some(org_id) => Ok(org_id),
        None => hot::db::Env::get_env(db, &env_id)
            .await
            .map(|env| env.org_id)
            .map_err(|e| format!("cannot resolve the environment's organization: {e}")),
    }
}

/// A task value as code receives it: read from blob storage if that's where it
/// was stored.
async fn read_task_value(
    db: &DatabasePool,
    blob_store: Option<&hot::blob::BlobStore>,
    org_id: Option<Uuid>,
    env_id: Uuid,
    value: Val,
) -> Result<Val, String> {
    if !hot::blob::is_blob_ref_val(&value) {
        return Ok(value);
    }
    let scope = hot::blob::BlobScope {
        org_id: task_org_id(db, org_id, env_id).await?,
        env_id: Some(env_id),
        run_id: None,
    };
    hot::blob::rehydrate_whole(blob_store, value, scope)
        .await
        .map_err(|e| e.to_string())
}

/// A task's result as it's stored: in blob storage if it's large.
async fn store_task_result(
    db: &DatabasePool,
    blob_store: Option<&Arc<hot::blob::BlobStore>>,
    org_id: Option<Uuid>,
    env_id: Uuid,
    task_id: &Uuid,
    result: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let Some(store) = blob_store else {
        return Ok(result);
    };
    let scope = hot::blob::BlobScope {
        org_id: task_org_id(db, org_id, env_id).await?,
        env_id: Some(env_id),
        run_id: None,
    };
    store
        .spill_whole_if_large(
            result,
            scope,
            hot::blob::SpillSource::TaskResult,
            Some(&task_id.to_string()),
        )
        .await
        .map_err(|e| e.to_string())
}

/// Release the blob written for a result that lost the race to end the task,
/// such as to a cancellation. Only once the row is known to hold something
/// else: a write reported as failed may still have committed.
async fn release_unstored_task_result(
    db: &DatabasePool,
    blob_store: Option<&Arc<hot::blob::BlobStore>>,
    org_id: Option<Uuid>,
    env_id: Uuid,
    task_id: &Uuid,
    result: &serde_json::Value,
) {
    let Some(store) = blob_store else {
        return;
    };
    if !hot::blob::json_contains_blob_ref(result) {
        return;
    }
    let Ok(task) = Task::get(db, task_id).await else {
        return;
    };
    if task.result.as_ref() == Some(result) {
        return;
    }
    let released = match task_org_id(db, org_id, env_id).await {
        Ok(org_id) => {
            let scope = hot::blob::BlobScope {
                org_id,
                env_id: Some(env_id),
                run_id: None,
            };
            store
                .release_source(
                    scope,
                    hot::blob::SpillSource::TaskResult,
                    &task_id.to_string(),
                )
                .await
                .map_err(|e| e.to_string())
        }
        Err(e) => Err(e),
    };
    if let Err(e) = released {
        tracing::warn!(task_id = %task_id, error = %e, "failed to release an unstored task result");
    }
}

/// Build a `::hot::task/Cancellation` typed JSON value.
fn task_cancellation_json(msg: &str, data: Option<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({
        "$type": "::hot::task/Cancellation",
        "$val": {
            "msg": msg,
            "data": data.unwrap_or(serde_json::Value::Null)
        }
    })
}

/// If the VM result is already a typed Failure/Cancellation, keep it as-is.
/// Otherwise wrap it in `::hot::task/Failure`.
fn normalize_val_to_task_failure(val: &Val) -> serde_json::Value {
    let json = match val.to_checked_json("task failure") {
        Ok(json) => json,
        Err(error) => return task_failure_json(&error, None),
    };

    // Already a typed value (::hot::run/Failure, ::hot::task/Failure, etc.) — pass through
    if json.get("$type").and_then(|t| t.as_str()).is_some() {
        return json;
    }

    // Wrap bare error value
    let msg = json.as_str().unwrap_or("Task failed").to_string();
    task_failure_json(&msg, Some(json))
}

fn typed_val_name(val: &Val) -> Option<&str> {
    if let Val::Map(map) = val
        && let Some(Val::Str(type_name)) = map.get(&Val::from("$type"))
    {
        return Some(type_name.as_ref());
    }
    None
}

fn is_failure_val(val: &Val) -> bool {
    typed_val_name(val).is_some_and(|name| {
        name == "::hot::run/Failure" || name == "::hot::task/Failure" || name.ends_with("/Failure")
    })
}

fn classify_task_terminal_result(
    result_val: &Val,
) -> Option<(TaskStatus, serde_json::Value, &'static str)> {
    let payload = result_val.unwrap_err().unwrap_or(result_val);

    if payload.is_cancelled() {
        let json = payload
            .to_checked_json("task cancellation")
            .unwrap_or_else(|error| task_cancellation_json(&error, None));
        return Some((TaskStatus::Cancelled, json, "task:cancelled"));
    }

    if result_val.is_err() || is_failure_val(payload) {
        return Some((
            TaskStatus::Failed,
            normalize_val_to_task_failure(payload),
            "task:failed",
        ));
    }

    None
}

/// Emit a `task:started` env event via pub/sub.
async fn emit_task_started(
    publisher: &StreamPubSub,
    task_id: Uuid,
    env_id: Uuid,
    stream_id: Uuid,
    function_name: &str,
    task_type: &str,
) {
    let event = EnvEvent::TaskStarted {
        task_id,
        env_id,
        stream_id,
        function_name: function_name.to_string(),
        task_type: task_type.to_string(),
    };
    if let Err(e) = publisher.publish_env(event).await {
        tracing::warn!(task_id = %task_id, "Failed to publish task:started event: {}", e);
    }
}

/// Compare two JSON trees for semantic equality, treating numbers as equal
/// whenever they denote the same numeric value regardless of serde_json's
/// internal variant (e.g. `1e16` parsed as `Number::Float` vs
/// `10000000000000000` parsed as `Number::PosInt`). Postgres jsonb
/// normalizes numeric text on storage, so a payload we wrote can round-trip
/// with a different `Number` variant than the one we hold in memory;
/// variant-sensitive `PartialEq` then yields a false negative, and the
/// payload-authorship check below would wrongly suppress a real completion
/// event. Integer-vs-integer comparisons stay exact (no precision loss for
/// values beyond 2^53); the f64 path only decides mixed-variant cases.
fn json_numeric_tolerant_eq(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    use serde_json::Value;
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            if x == y {
                return true;
            }
            if let (Some(xi), Some(yi)) = (x.as_i64(), y.as_i64()) {
                return xi == yi;
            }
            if let (Some(xu), Some(yu)) = (x.as_u64(), y.as_u64()) {
                return xu == yu;
            }
            match (x.as_f64(), y.as_f64()) {
                (Some(xf), Some(yf)) => xf == yf,
                _ => false,
            }
        }
        (Value::Array(xs), Value::Array(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys)
                    .all(|(x, y)| json_numeric_tolerant_eq(x, y))
        }
        (Value::Object(xm), Value::Object(ym)) => {
            xm.len() == ym.len()
                && xm
                    .iter()
                    .all(|(k, v)| ym.get(k).is_some_and(|w| json_numeric_tolerant_eq(v, w)))
        }
        _ => a == b,
    }
}

/// [`persist_terminal_task_with_retry`] for a write that carries no retry.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn persist_terminal_task(
    db: &DatabasePool,
    task_id: &Uuid,
    status: &TaskStatus,
    result: Option<&serde_json::Value>,
    duration_ms_override: Option<i64>,
    fence_worker: Option<&str>,
    attempt_timeout: std::time::Duration,
    max_attempts: usize,
) -> bool {
    persist_terminal_task_with_retry(
        db,
        task_id,
        status,
        result,
        duration_ms_override,
        fence_worker,
        None,
        attempt_timeout,
        max_attempts,
    )
    .await
}

/// `duration_ms_override` is threaded verbatim to [`Task::complete`]:
/// container tasks pass their billable execution-window snapshot so the
/// row's `duration_ms` doesn't degrade to the claim-to-persist stop-start
/// span (which would fold setup and teardown into billing reads); all other
/// callers pass `None` for the historical computed duration.
///
/// `retry_task_id` is `Some` where a failure may be retried under the task's
/// `retry` policy: the write then goes through [`Task::complete_with_retry`],
/// which commits the retry row (under this id) with the terminal state.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn persist_terminal_task_with_retry(
    db: &DatabasePool,
    task_id: &Uuid,
    status: &TaskStatus,
    result: Option<&serde_json::Value>,
    duration_ms_override: Option<i64>,
    fence_worker: Option<&str>,
    retry_task_id: Option<&Uuid>,
    attempt_timeout: std::time::Duration,
    max_attempts: usize,
) -> bool {
    persist_terminal_task_with_retry_and_finalize(
        db,
        task_id,
        status,
        result,
        duration_ms_override,
        fence_worker,
        retry_task_id,
        None,
        attempt_timeout,
        max_attempts,
    )
    .await
    .0
}

/// Returns `(persisted, finalized_duration)` where `finalized_duration` is
/// `Some(duration_ms)` when Postgres folded timing finalization into the
/// terminal `UPDATE task` itself (so the caller can skip `finalize_task_timing`).
#[allow(clippy::too_many_arguments)]
async fn persist_terminal_task_with_retry_and_finalize(
    db: &DatabasePool,
    task_id: &Uuid,
    status: &TaskStatus,
    result: Option<&serde_json::Value>,
    duration_ms_override: Option<i64>,
    fence_worker: Option<&str>,
    retry_task_id: Option<&Uuid>,
    link_run_id: Option<&Uuid>,
    attempt_timeout: std::time::Duration,
    max_attempts: usize,
) -> (bool, Option<Option<i64>>) {
    let mut persisted = false;
    let mut finalized_duration: Option<Option<i64>> = None;
    for attempt in 1..=max_attempts {
        let write = async {
            match retry_task_id {
                Some(retry_task_id) => Task::complete_with_retry_and_finalize(
                    db,
                    task_id,
                    status,
                    result,
                    duration_ms_override,
                    fence_worker,
                    retry_task_id,
                    link_run_id,
                    true,
                )
                .await
                .map(|(write, duration)| {
                    if let Some(retry) = &write.retry {
                        tracing::info!(
                            task_id = %task_id,
                            retry_task_id = %retry.retry_task_id,
                            attempt = retry.retry_attempt,
                            "Committed the task's retry with its terminal failure"
                        );
                    }
                    (write.applied, duration)
                }),
                None => Task::complete_and_finalize(
                    db,
                    task_id,
                    status,
                    result,
                    duration_ms_override,
                    fence_worker,
                    link_run_id,
                )
                .await
                .map(|res| match res {
                    Some(duration) => (true, duration),
                    None => (false, None),
                }),
            }
        };
        match tokio::time::timeout(attempt_timeout, write).await {
            Ok(Ok((true, duration))) => {
                persisted = true;
                finalized_duration = duration;
                break;
            }
            Ok(Ok((false, _))) => {
                // A zero-row update means another actor won the terminal-state
                // race (most commonly cancellation), or — when fenced — that
                // this worker no longer owns the row. Treat a replay of our
                // own earlier write as idempotent success, but never publish
                // our completion for a write somebody else made.
                match tokio::time::timeout(DB_CALL_TIMEOUT, Task::get(db, task_id)).await {
                    Ok(Ok(task)) => {
                        if task.task_status_id != TaskStatus::Queued.as_id()
                            && task.task_status_id != TaskStatus::Running.as_id()
                            && task.run_id.is_none()
                            && let (Some(worker), Some(run_id)) = (fence_worker, link_run_id)
                            && task.worker_id.as_deref() == Some(worker)
                        {
                            // Another actor's terminal write already won: a
                            // cancellation, or the reaper failing the row
                            // (including when this worker is reporting success
                            // or failure). Fill the missing run link for our
                            // claim without overwriting its state.
                            match tokio::time::timeout(
                                attempt_timeout,
                                Task::link_terminal_run(db, task_id, worker, run_id),
                            )
                            .await
                            {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => {
                                    tracing::warn!(
                                        task_id = %task_id,
                                        attempt,
                                        max_attempts,
                                        "Failed to link run_id on terminal task: {}",
                                        e
                                    );
                                    if attempt < max_attempts {
                                        tokio::time::sleep(std::time::Duration::from_millis(
                                            50 * attempt as u64,
                                        ))
                                        .await;
                                        continue;
                                    }
                                }
                                Err(_) => {
                                    tracing::warn!(
                                        task_id = %task_id,
                                        attempt,
                                        max_attempts,
                                        "Timed out linking run_id on terminal task"
                                    );
                                    if attempt < max_attempts {
                                        tokio::time::sleep(std::time::Duration::from_millis(
                                            50 * attempt as u64,
                                        ))
                                        .await;
                                        continue;
                                    }
                                }
                            }
                        }
                        if task.task_status_id == status.as_id() {
                            // A pre-existing Cancelled row is never a competing
                            // completion when it is still owned by our worker (or
                            // unfenced) and has not yet been settled by another
                            // actor's cancellation payload. The only writers of
                            // `cancelled` are (1) `::hot::task/cancel` (`Task::cancel`),
                            // which flips the row with a NULL result before
                            // publishing `$cancel`, and (2) worker settlement paths.
                            // Checking `fence_worker` and settlement payload keeps
                            // cooperative cancellation working while preventing
                            // duplicate completion events/alerts when two actors
                            // race on cancellation settlement.
                            if *status == TaskStatus::Cancelled {
                                if let Some(fence) = fence_worker
                                    && task.worker_id.as_deref() != Some(fence)
                                {
                                    tracing::warn!(
                                        task_id = %task_id,
                                        owner = ?task.worker_id,
                                        fence_worker = fence,
                                        "Cancelled task transition fenced out; task ownership changed"
                                    );
                                    return (false, None);
                                }
                                let unsettled_or_ours = match (task.result.as_ref(), result) {
                                    (None, _) => true,
                                    (Some(stored), Some(ours)) => {
                                        json_numeric_tolerant_eq(stored, ours)
                                    }
                                    (Some(_), None) => false,
                                };
                                if unsettled_or_ours {
                                    persisted = true;
                                    break;
                                }
                                tracing::info!(
                                    task_id = %task_id,
                                    "Cancelled task already settled by another actor; suppressing duplicate completion"
                                );
                                return (false, None);
                            }
                            // A matching terminal status is NOT proof our write
                            // landed: the zombie reaper also writes `failed`, and
                            // neither `Task::complete` nor the reaper touches
                            // `worker_id`, so ownership cannot tell the writers
                            // apart. The stored result payload can: each writer
                            // persists its own payload (the reaper its
                            // "interrupted by worker crash" failure), so only a
                            // payload equal to ours is evidence that an earlier
                            // attempt of OURS committed. Equality must be
                            // numeric-tolerant: Postgres jsonb normalizes number
                            // text, so the stored tree can differ from ours in
                            // serde_json Number variant while denoting the same
                            // payload.
                            let payload_is_ours = match (task.result.as_ref(), result) {
                                (Some(stored), Some(ours)) => {
                                    json_numeric_tolerant_eq(stored, ours)
                                }
                                (None, None) => true,
                                _ => false,
                            };
                            if payload_is_ours {
                                persisted = true;
                                break;
                            }
                            tracing::info!(
                                task_id = %task_id,
                                requested_status = status.as_id(),
                                "Terminal task transition lost a race to a same-status write by another actor; suppressing duplicate completion"
                            );
                            return (false, None);
                        }
                        if !matches!(
                            task.task_status_id,
                            id if id == TaskStatus::Queued.as_id()
                                || id == TaskStatus::Running.as_id()
                        ) {
                            tracing::info!(
                                task_id = %task_id,
                                requested_status = status.as_id(),
                                actual_status = task.task_status_id,
                                "Terminal task transition lost a race; suppressing stale completion"
                            );
                            return (false, None);
                        }
                        // Row still active. When fenced, a changed owner means
                        // the update can never apply — release/steal took the
                        // row from us — so retrying is futile and the write
                        // must be suppressed instead.
                        if let Some(fence) = fence_worker
                            && task.worker_id.as_deref() != Some(fence)
                        {
                            tracing::warn!(
                                task_id = %task_id,
                                owner = ?task.worker_id,
                                fence_worker = fence,
                                "Terminal task transition fenced out; task ownership changed while completing"
                            );
                            return (false, None);
                        }
                        tracing::warn!(
                            task_id = %task_id,
                            attempt,
                            max_attempts,
                            "Terminal task transition affected no rows while task remains active"
                        );
                    }
                    Ok(Err(e)) => {
                        tracing::warn!(
                            task_id = %task_id,
                            attempt,
                            max_attempts,
                            "Failed to inspect zero-row terminal task transition: {}",
                            e
                        );
                    }
                    Err(_) => {
                        tracing::warn!(
                            task_id = %task_id,
                            attempt,
                            max_attempts,
                            "Timed out inspecting zero-row terminal task transition"
                        );
                    }
                }
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    task_id = %task_id,
                    attempt,
                    max_attempts,
                    "Task::complete failed: {}",
                    e
                );
            }
            Err(_) => {
                tracing::error!(
                    task_id = %task_id,
                    attempt,
                    max_attempts,
                    timeout_ms = attempt_timeout.as_millis(),
                    "Task::complete timed out"
                );
            }
        }
        if attempt < max_attempts {
            tokio::time::sleep(std::time::Duration::from_millis(100 * attempt as u64)).await;
        }
    }
    (persisted, finalized_duration)
}

/// Complete a task in the DB and emit a `task:complete` env event.
///
/// `duration_ms_override`: container terminal writes pass the billable
/// execution-window snapshot so the persisted `duration_ms` (and therefore
/// the re-read event payload and the task-minutes quota) reflects the
/// window the user was billed for instead of the claim-to-persist span;
/// every other caller passes `None` for the stop-start computation.
///
/// `fence_worker` is threaded to `Task::complete`: pass this worker's id when
/// the row was claimed by this worker so a write cannot land after ownership
/// was released or taken over; pass `None` for rows this worker never claimed
/// (pre-claim failures, orphan/adopted reconciliation).
///
/// Returns whether OUR terminal state is durable. `false` means another actor
/// won the terminal race (or persistence failed outright): the caller must
/// suppress every follow-up keyed to the outcome — `publish_task_alert` and
/// `enqueue_committed_retry`/`enqueue_committed_zombie_retry` — because the
/// winning writer publishes its own, and retrying an un-persisted (or
/// cancelled) failure double-runs the task. The retry row itself can only
/// exist if our write applied: see [`complete_task_with_retry_and_event`].
#[allow(clippy::too_many_arguments)]
async fn complete_task_with_event(
    db: &DatabasePool,
    publisher: &StreamPubSub,
    task_id: &Uuid,
    env_id: Uuid,
    stream_id: Uuid,
    function_name: &str,
    task_type: &str,
    status: TaskStatus,
    result: Option<&serde_json::Value>,
    duration_ms_override: Option<i64>,
    fence_worker: Option<&str>,
) -> bool {
    finish_task_with_event(
        db,
        publisher,
        task_id,
        env_id,
        stream_id,
        function_name,
        task_type,
        status,
        result,
        duration_ms_override,
        fence_worker,
        false,
        None,
    )
    .await
}

/// [`complete_task_with_event`] for the outcomes a task's `retry` policy
/// covers. A `failed` or `timed_out` write commits the retry the policy still
/// owes in the same transaction (`Task::complete_with_retry`), so the failure
/// is never visible without it; any other status is written as usual.
///
/// Returns what `complete_task_with_event` does. On `true` the caller
/// publishes its alert and hands the committed retry to the queue with
/// [`enqueue_committed_retry`] or [`enqueue_committed_zombie_retry`].
#[allow(clippy::too_many_arguments)]
async fn complete_task_with_retry_and_event(
    db: &DatabasePool,
    publisher: &StreamPubSub,
    task_id: &Uuid,
    env_id: Uuid,
    stream_id: Uuid,
    function_name: &str,
    task_type: &str,
    status: TaskStatus,
    result: Option<&serde_json::Value>,
    duration_ms_override: Option<i64>,
    fence_worker: Option<&str>,
) -> bool {
    finish_task_with_event(
        db,
        publisher,
        task_id,
        env_id,
        stream_id,
        function_name,
        task_type,
        status,
        result,
        duration_ms_override,
        fence_worker,
        true,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finish_task_with_event(
    db: &DatabasePool,
    publisher: &StreamPubSub,
    task_id: &Uuid,
    env_id: Uuid,
    stream_id: Uuid,
    function_name: &str,
    task_type: &str,
    status: TaskStatus,
    result: Option<&serde_json::Value>,
    duration_ms_override: Option<i64>,
    fence_worker: Option<&str>,
    commit_retry: bool,
    link_run_id: Option<&Uuid>,
) -> bool {
    // Only the caller's own failure is retried: a success that has to be
    // stored as the oversized-result failure below is not. One id serves
    // every attempt of the write, so a replay cannot add a row.
    let retryable = matches!(status, TaskStatus::Failed | TaskStatus::TimedOut);
    let retry_task_id = (commit_retry && retryable).then(|| mint_retry_task_id(task_id));
    // A task:complete event is only truthful after the terminal row is
    // durable. Retry briefly, then leave the row non-terminal; process_task's
    // postcondition will withhold the queue ACK and release heartbeat ownership
    // so the zombie reaper can reconcile it.
    let result_size = result.map_or(0, serialized_json_len);
    let (persisted, finalized_duration) = persist_terminal_task_with_retry_and_finalize(
        db,
        task_id,
        &status,
        result,
        duration_ms_override,
        fence_worker,
        retry_task_id.as_ref(),
        link_run_id,
        hot::blob::timeout_for_size(TASK_COMPLETION_DB_TIMEOUT, result_size),
        TASK_COMPLETION_ATTEMPTS,
    )
    .await;
    // Retrying can't store a value the database refuses, and the reaper would
    // report the task as interrupted. Store a failure that says why instead.
    let oversized_failure = (!persisted && result_size > hot::blob::MAX_INLINE_HARD_LIMIT_BYTES)
        .then(|| {
            task_failure_json(
                &format!(
                    "Task finished, but its result of {result_size} bytes as JSON is too large \
                     to store without blob storage (blob.mode)"
                ),
                None,
            )
        });
    let (status, result, persisted, finalized_duration) = match &oversized_failure {
        Some(failure) => {
            let (persisted, duration) = persist_terminal_task_with_retry_and_finalize(
                db,
                task_id,
                &TaskStatus::Failed,
                Some(failure),
                duration_ms_override,
                fence_worker,
                retry_task_id.as_ref(),
                link_run_id,
                TASK_COMPLETION_DB_TIMEOUT,
                TASK_COMPLETION_ATTEMPTS,
            )
            .await;
            (TaskStatus::Failed, Some(failure), persisted, duration)
        }
        None => (status, result, persisted, finalized_duration),
    };
    if !persisted {
        if let Some(retry_task_id) = &retry_task_id {
            discard_minted_retry_id(task_id, retry_task_id);
        }
        tracing::error!(
            task_id = %task_id,
            "Terminal task state was not persisted; suppressing completion events, alerts, and retries"
        );
        return false;
    }
    if task_type == "container" {
        box_room_changed(*task_id);
    }

    // On PostgreSQL, `complete*_and_finalize` already merged timing and
    // returned `duration_ms` in the single terminal `UPDATE task` above.
    // Fall back to `finalize_task_timing` on SQLite or idempotent replays.
    let duration_ms = match finalized_duration {
        Some(duration_ms) => duration_ms,
        None => finalize_task_timing(db, task_id).await,
    };

    // Build error payload for the SSE event (only for non-success statuses)
    let error = match status {
        TaskStatus::Failed | TaskStatus::TimedOut | TaskStatus::Cancelled => {
            result.map(|value| task_notification_error(value).into_owned())
        }
        _ => None,
    };

    let event = EnvEvent::TaskComplete {
        task_id: *task_id,
        env_id,
        stream_id,
        function_name: function_name.to_string(),
        status: status.as_str().to_string(),
        duration_ms,
        error,
    };
    match tokio::time::timeout(DB_CALL_TIMEOUT, publisher.publish_env(event)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            tracing::warn!(task_id = %task_id, "Failed to publish task:complete event: {}", e);
        }
        Err(_) => {
            tracing::error!(task_id = %task_id, "Publishing task:complete event timed out");
        }
    }

    // Also emit on the stream channel if the task_type is "code" (the originating Run listens)
    if task_type == "code" {
        let stream_event = if matches!(status, TaskStatus::Failed | TaskStatus::TimedOut) {
            StreamEvent::RunFail {
                run_id: *task_id,
                env_id,
                stream_id,
                event_id: None,
                error: result
                    .and_then(|v| v.get("$val"))
                    .and_then(|v| v.get("msg"))
                    .and_then(|v| v.as_str())
                    .map(String::from),
            }
        } else {
            StreamEvent::RunStop {
                run_id: *task_id,
                env_id,
                stream_id,
                event_id: None,
                result: result.cloned(),
            }
        };
        match tokio::time::timeout(DB_CALL_TIMEOUT, publisher.publish(stream_event)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                tracing::warn!(task_id = %task_id, "Failed to publish stream event for code task: {}", e);
            }
            Err(_) => {
                tracing::error!(task_id = %task_id, "Publishing stream event for code task timed out");
            }
        }
    }

    true
}

/// Finish a container task that failed before any container started. It used
/// nothing, so it records zero compute units and duration, which releases its
/// reservation without charging it. If a cancellation won the terminal race,
/// that cancellation is settled at zero too instead of at the full reservation.
#[allow(clippy::too_many_arguments)]
async fn complete_container_setup(
    db: &DatabasePool,
    publisher: &StreamPubSub,
    task_id: &Uuid,
    env_id: Uuid,
    stream_id: Uuid,
    function_name: &str,
    task_type: &str,
    status: TaskStatus,
    result: Option<&serde_json::Value>,
    _duration_ms_override: Option<i64>,
    fence_worker: Option<&str>,
) -> bool {
    finish_container_setup(
        db,
        publisher,
        task_id,
        env_id,
        stream_id,
        function_name,
        task_type,
        status,
        result,
        fence_worker,
        false,
    )
    .await
}

/// [`complete_container_setup`] for a setup outcome the task's `retry` policy
/// covers; see [`complete_task_with_retry_and_event`].
#[allow(clippy::too_many_arguments)]
async fn complete_container_setup_with_retry(
    db: &DatabasePool,
    publisher: &StreamPubSub,
    task_id: &Uuid,
    env_id: Uuid,
    stream_id: Uuid,
    function_name: &str,
    task_type: &str,
    status: TaskStatus,
    result: Option<&serde_json::Value>,
    fence_worker: Option<&str>,
) -> bool {
    finish_container_setup(
        db,
        publisher,
        task_id,
        env_id,
        stream_id,
        function_name,
        task_type,
        status,
        result,
        fence_worker,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finish_container_setup(
    db: &DatabasePool,
    publisher: &StreamPubSub,
    task_id: &Uuid,
    env_id: Uuid,
    stream_id: Uuid,
    function_name: &str,
    task_type: &str,
    status: TaskStatus,
    result: Option<&serde_json::Value>,
    fence_worker: Option<&str>,
    commit_retry: bool,
) -> bool {
    let mut result = result.cloned().unwrap_or_else(|| serde_json::json!({}));
    if let Some(map) = result.as_object_mut() {
        map.insert("compute-units".into(), serde_json::json!(0));
    }
    let completed = finish_task_with_event(
        db,
        publisher,
        task_id,
        env_id,
        stream_id,
        function_name,
        task_type,
        status,
        Some(&result),
        Some(0),
        fence_worker,
        commit_retry,
        None,
    )
    .await;
    if !completed
        && fence_worker.is_some()
        && matches!(
            tokio::time::timeout(DB_CALL_TIMEOUT, Task::get(db, task_id)).await,
            Ok(Ok(task)) if task.task_status_id == TaskStatus::Cancelled.as_id()
        )
    {
        let cancellation = serde_json::json!({
            "$type": "::hot::task/Cancellation",
            "$val": {
                "msg": "Task cancelled before container started",
                "data": null,
            },
            "compute-units": 0,
            "duration-ms": 0,
            "termination-confirmed": true,
        });
        let _ = complete_task_with_event(
            db,
            publisher,
            task_id,
            env_id,
            stream_id,
            function_name,
            task_type,
            TaskStatus::Cancelled,
            Some(&cancellation),
            Some(0),
            fence_worker,
        )
        .await;
    }
    completed
}

fn serialized_json_len(value: &serde_json::Value) -> usize {
    struct CountingWriter(usize);
    impl std::io::Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = CountingWriter(0);
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

/// Publish a `task:failed` or `task:cancelled` alert.
async fn publish_task_alert(
    db: &DatabasePool,
    org_id: Option<Uuid>,
    env_id: Uuid,
    task_id: &Uuid,
    channel: &str,
    data: &serde_json::Value,
) {
    let Some(org_id) = org_id else {
        tracing::debug!(task_id = %task_id, "No org_id available, skipping {} alert", channel);
        return;
    };

    let error = task_notification_error(data);
    let alert_data = serde_json::json!({
        "task_id": task_id.to_string(),
        "env_id": env_id.to_string(),
        "error": error.as_ref(),
        "timestamp": chrono::Utc::now().to_rfc3339(),
    });

    match tokio::time::timeout(
        DB_CALL_TIMEOUT,
        hot::db::alert::publish_alert(db, &org_id, &env_id, channel, &alert_data),
    )
    .await
    {
        Ok(Ok(alert)) => {
            tracing::debug!(task_id = %task_id, "Published {} alert {}", channel, alert.alert_id);
        }
        Ok(Err(e)) => {
            tracing::error!(task_id = %task_id, "Failed to publish {} alert: {}", channel, e);
        }
        Err(_) => {
            tracing::error!(task_id = %task_id, "Publishing {} alert timed out", channel);
        }
    }
}

/// Check CUS usage thresholds and publish alerts at 80% and 100%.
async fn check_cus_thresholds(
    db: &DatabasePool,
    org_id: Option<Uuid>,
    env_id: Uuid,
    usage_stats_cache: &UsageStatsCache,
) {
    // The body issues several non-cheap DB calls (subscription, usage stats,
    // org notes). A stuck pool would otherwise pin the worker on every task.
    if let Err(_elapsed) = tokio::time::timeout(
        POST_TASK_CLEANUP_TIMEOUT,
        check_cus_thresholds_inner(db, org_id, env_id, usage_stats_cache),
    )
    .await
    {
        tracing::warn!(
            timeout_secs = POST_TASK_CLEANUP_TIMEOUT.as_secs(),
            "check_cus_thresholds timed out — skipping CUS alert pass"
        );
    }
}

async fn check_cus_thresholds_inner(
    db: &DatabasePool,
    org_id: Option<Uuid>,
    _env_id: Uuid,
    usage_stats_cache: &UsageStatsCache,
) {
    let Some(org_id) = org_id else { return };

    let root_id = match hot::db::Org::billing_owner_id_for(db, &org_id).await {
        Ok(root) => root,
        Err(_) => return,
    };
    let billing = db.with_scope(DatabaseScope::Maintenance {
        operation: MaintenanceOperation::Billing,
        org_id: Some(root_id),
    });
    let db = &billing;
    let org_id = root_id;
    let env_id = match hot::db::Env::get_envs_by_org(db, &root_id).await {
        Ok(envs) => match envs.first() {
            Some(env) => env.env_id,
            None => return,
        },
        Err(_) => return,
    };
    let features = hot::db::features::Features::resolve_for_org(db, &org_id).await;
    let cus_limit = features.compute_units_per_month();
    if cus_limit <= 0 {
        return;
    }

    let subscription = hot::db::subscription::OrgPlan::get_by_org_id(db, &org_id).await;
    let period_start = hot::db::subscription::monthly_usage_start(
        chrono::Utc::now(),
        subscription
            .as_ref()
            .ok()
            .and_then(|s| s.current_period_start),
        subscription
            .as_ref()
            .ok()
            .and_then(|s| s.current_period_end),
    );

    let Some(usage) = cached_usage_stats(db, org_id, period_start, usage_stats_cache).await else {
        return;
    };

    let pct = (usage.compute_units as f64 / cus_limit as f64) * 100.0;

    for threshold in [80.0_f64, 100.0_f64] {
        if pct >= threshold {
            let note_type = format!("cus_threshold_{}", threshold as i32);
            let existing = hot::db::OrgNote::list_by_category(db, &org_id, "billing", 50)
                .await
                .unwrap_or_default();

            let already_sent = existing.iter().any(|n| {
                n.note_type == note_type
                    && n.created_at > chrono::Utc::now() - chrono::Duration::days(30)
            });

            if !already_sent {
                let channel = if threshold >= 100.0 {
                    "usage:cus_exceeded"
                } else {
                    "usage:cus_warning"
                };
                let data = serde_json::json!({
                    "org_id": org_id.to_string(),
                    "threshold_pct": threshold,
                    "compute_units_used": usage.compute_units,
                    "compute_units_limit": cus_limit,
                    "usage_pct": format!("{:.1}", pct),
                    "timestamp": chrono::Utc::now().to_rfc3339(),
                });

                let alert_db = db.with_scope(DatabaseScope::Environment { org_id, env_id });
                if let Err(error) =
                    hot::db::alert::publish_alert(&alert_db, &org_id, &env_id, channel, &data).await
                {
                    tracing::warn!(%error,"Compute usage alert could not be published");
                    continue;
                }
                let _ = hot::db::OrgNote::create_system(
                    db,
                    &org_id,
                    "billing",
                    &note_type,
                    &format!(
                        "CUS usage reached {}% ({}/{})",
                        threshold, usage.compute_units, cus_limit
                    ),
                    Some(&data),
                )
                .await;

                tracing::info!(
                    org_id = %org_id,
                    threshold = threshold,
                    "CUS threshold alert sent"
                );
            }
        }
    }
}

/// Retry ids this process has handed to a terminal write and not yet matched
/// against the committed retry row, by failing task. See
/// [`committed_retry_to_enqueue`].
static MINTED_RETRY_IDS: std::sync::LazyLock<std::sync::Mutex<MintedRetryIds>> =
    std::sync::LazyLock::new(Default::default);

/// Failing task id to the retry ids minted for it, each with when.
type MintedRetryIds = HashMap<Uuid, Vec<(Uuid, std::time::Instant)>>;

/// How long a minted retry id waits for its enqueue. One still unmatched
/// after this belongs to a write whose caller never came to enqueue; were it
/// dropped early, the queued-task reconciler would enqueue the retry.
const MINTED_RETRY_ID_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);
/// Failing tasks tracked before expired ids are looked for.
const MINTED_RETRY_IDS_PRUNE_ABOVE: usize = 1024;

/// A new id for the retry row a terminal write of `parent_task_id` may
/// commit, remembered so that only a writer in this process whose own
/// transaction inserted that row enqueues it.
fn mint_retry_task_id(parent_task_id: &Uuid) -> Uuid {
    let retry_task_id = Uuid::now_v7();
    let now = std::time::Instant::now();
    let mut minted = MINTED_RETRY_IDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if minted.len() >= MINTED_RETRY_IDS_PRUNE_ABOVE {
        minted.retain(|_, ids| {
            ids.retain(|(_, at)| now.duration_since(*at) < MINTED_RETRY_ID_TTL);
            !ids.is_empty()
        });
    }
    minted
        .entry(*parent_task_id)
        .or_default()
        .push((retry_task_id, now));
    retry_task_id
}

/// Forget a minted id whose write did not apply: it names no row.
fn discard_minted_retry_id(parent_task_id: &Uuid, retry_task_id: &Uuid) {
    let mut minted = MINTED_RETRY_IDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(ids) = minted.get_mut(parent_task_id) {
        ids.retain(|(id, _)| id != retry_task_id);
        if ids.is_empty() {
            minted.remove(parent_task_id);
        }
    }
}

/// The ids minted here for `parent_task_id`'s retry, which are then forgotten.
fn take_minted_retry_ids(parent_task_id: &Uuid) -> Vec<Uuid> {
    MINTED_RETRY_IDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(parent_task_id)
        .unwrap_or_default()
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

/// The still-queued retry committed with `parent_task_id`'s terminal failure
/// (`Task::complete_with_retry`, `Task::fail_stale_running_with_retry`), if
/// its `retry` policy owed one and a write of this process committed it.
///
/// Read back rather than carried from the write, so a terminal write that
/// committed on an attempt whose answer was lost still gets its retry
/// enqueued. A retry that is no longer `queued` was already delivered.
///
/// A terminal write also reports success when it finds the row already
/// failed with its own payload, which two unfenced writers of the same
/// failure both do. Only one transaction inserted the retry row, under the id
/// its writer minted ([`mint_retry_task_id`]), and every attempt of one write
/// carries the same id: so the row's id tells the writer that committed it,
/// lost answer or not, from one that only found the failure in place. The
/// first enqueue here for a task takes every id minted for it, so the retry
/// is enqueued once. A row under nobody's id here was committed by another
/// process, which enqueues it; if that process died first, the queued-task
/// reconciler does, as for any writer that stops before its enqueue.
async fn committed_retry_to_enqueue(
    db: &DatabasePool,
    parent_task_id: &Uuid,
    env_id: &Uuid,
) -> Option<Task> {
    const READ_ATTEMPTS: usize = 3;
    let minted = take_minted_retry_ids(parent_task_id);
    for attempt in 1..=READ_ATTEMPTS {
        match tokio::time::timeout(
            DB_CALL_TIMEOUT,
            Task::get_retry_child(db, parent_task_id, env_id),
        )
        .await
        {
            Ok(Ok(child)) => {
                let child =
                    child.filter(|child| child.task_status_id == TaskStatus::Queued.as_id())?;
                if minted.contains(&child.task_id) {
                    return Some(child);
                }
                tracing::info!(
                    task_id = %parent_task_id,
                    retry_task_id = %child.task_id,
                    "The task's retry was committed by another writer of the same failure; leaving its enqueue to that writer"
                );
                return None;
            }
            Ok(Err(e)) => {
                tracing::warn!(task_id = %parent_task_id, attempt, "Couldn't look up the task's retry: {}", e);
            }
            Err(_) => {
                tracing::warn!(task_id = %parent_task_id, attempt, "Timed out looking up the task's retry");
            }
        }
        if attempt < READ_ATTEMPTS {
            tokio::time::sleep(std::time::Duration::from_millis(100 * attempt as u64)).await;
        }
    }
    // The retry row, if one was committed, is durable: only its queue entry
    // is late.
    tracing::error!(
        task_id = %parent_task_id,
        "Couldn't look up the task's retry after {} attempts; if one was committed, the queued-task reconciler enqueues it",
        READ_ATTEMPTS,
    );
    None
}

/// Enqueue `retry_request` for the committed retry row `retry`, once the
/// row's `next_retry_at` has come. A failed enqueue leaves the row queued for
/// `reconcile_queued_tasks`.
async fn enqueue_retry_request(
    task_queue: &ProcessingQueue<TaskRequest>,
    retry: &Task,
    retry_request: TaskRequest,
) {
    let new_task_id = retry.task_id;
    let attempt = retry.retry_attempt;
    let delay = retry
        .next_retry_at
        .and_then(|at| (at - chrono::Utc::now()).to_std().ok())
        .unwrap_or_default();
    if !delay.is_zero() {
        let tq = task_queue.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if let Err(e) = tq.enqueue(retry_request).await {
                tracing::error!(new_task_id = %new_task_id, "Failed to enqueue retry task: {}", e);
            } else {
                tracing::debug!(new_task_id = %new_task_id, attempt, "Retry task enqueued after delay");
            }
        });
    } else if let Err(e) = task_queue.enqueue(retry_request).await {
        tracing::error!(new_task_id = %new_task_id, "Failed to enqueue retry task: {}", e);
    } else {
        tracing::debug!(new_task_id = %new_task_id, attempt, "Retry task enqueued immediately");
    }
}

/// Hand the retry of a failed task to the queue.
///
/// The retry row itself was committed with the terminal failure by
/// [`complete_task_with_retry_and_event`], which also decided whether the
/// task's `retry` policy owed one. Call this only after that write reported
/// the failure persisted.
async fn enqueue_committed_retry(
    db: &DatabasePool,
    task_queue: &ProcessingQueue<TaskRequest>,
    failed_task_id: &Uuid,
    original_request: &TaskRequest,
) {
    let Ok(env_id) = Uuid::parse_str(&original_request.env_id) else {
        tracing::error!(task_id = %failed_task_id, "Task request has an invalid env ID; leaving any retry to the queued-task reconciler");
        return;
    };
    let Some(retry) = committed_retry_to_enqueue(db, failed_task_id, &env_id).await else {
        return;
    };

    let mut retry_request = original_request.clone();
    retry_request.task_id = retry.task_id.to_string();
    retry_request.created_at_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    enqueue_retry_request(task_queue, &retry, retry_request).await;
}

/// Run blocking setup while transferring ownership of the execution permit
/// into the closure. If the awaiting task is cancelled at its deadline, the
/// detached closure retains the permit until it actually exits.
async fn run_blocking_with_execution_permit<T, F>(
    permit: tokio::sync::OwnedSemaphorePermit,
    operation: F,
) -> Result<(T, tokio::sync::OwnedSemaphorePermit), String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    tokio::task::spawn_blocking(move || (operation(), permit))
        .await
        .map_err(|error| format!("Blocking setup task failed: {error}"))
}

/// Build/project metadata already fetched by `process_task_inner` so
/// `load_bytecode` does not repeat immutable DB lookups on every code task.
struct PreloadedBuild<'a> {
    build: &'a hot::db::Build,
    project: &'a hot::db::Project,
    org_id: Uuid,
}

/// Fast path for warm bundle builds.
///
/// Safe only while:
/// 1. The caller holds an active `BundleLease` for `build_id` (pinning the
///    extracted directory that `ResourceRegistry` points into).
/// 2. The in-memory `ResourceRegistry` for `build_id` is already hydrated
///    (rules out a process restart where disk bytecode survived without the
///    registry, and rules out local eviction via `forget_evicted_bundle`).
/// 3. Bytecode is hot in `GLOBAL_MEMORY_CACHE` (`load_from_memory` never
///    performs blocking disk I/O or decompression on async runtime threads).
/// 4. The extracted directory still holds `manifest.hot` (guards against a
///    sibling process sharing the extraction root having evicted it while this
///    process held zero leases).
fn try_warm_bundle_fast_path(
    build_id: &Uuid,
    cache_key: &str,
    cache: &BytecodeCache,
    bundle_lease: &hot::bundle_extractions::BundleLease,
) -> Option<Arc<CachedBytecode>> {
    if bundle_lease.build_id() != *build_id {
        return None;
    }
    hot::lang::hot::resource::get_build_registry(build_id)?;
    let cached = cache.load_from_memory(cache_key)?;
    if !bundle_extract_is_complete(&bundle_extract_dir(build_id)) {
        return None;
    }
    Some(cached)
}

async fn load_bytecode(
    build_id: &Uuid,
    cache: Arc<BytecodeCache>,
    db: Option<&DatabasePool>,
    worker_conf: Option<&Val>,
    preloaded: PreloadedBuild<'_>,
    bundle_lease: &hot::bundle_extractions::BundleLease,
    blocking_execution_permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<(Arc<CachedBytecode>, tokio::sync::OwnedSemaphorePermit), String> {
    let (db, conf) = match (db, worker_conf) {
        (Some(d), Some(c)) => (d, c),
        _ => {
            return Err(format!(
                "Bytecode not found in cache for build {} and no DB/config available for fallback",
                build_id
            ));
        }
    };

    if preloaded.build.is_live() {
        hot::profile::authorized_live_project(db, conf, preloaded.build).await?;
        // Only an authorized local live build may inherit this host's resources.
        hot::lang::hot::resource::set_build_registry(
            *build_id,
            hot::lang::hot::resource::get_registry(),
        );

        // Live builds reuse one mutable `build_id` across edits, so cache
        // lookup must key on freshly hashed source + dependency files (matching
        // `hot_worker`). Keep both hashing and `cache.load` inside the blocking
        // closure so file I/O does not run on async runtime threads.
        let build_id = *build_id;
        let cache_for_task = Arc::clone(&cache);
        let conf = conf.clone();
        let build = preloaded.build.clone();
        let project = preloaded.project.clone();
        let (loaded, permit) =
            run_blocking_with_execution_permit(blocking_execution_permit, move || {
                load_bytecode_live(&build_id, &cache_for_task, &build, &project, &conf)
            })
            .await?;
        Ok((loaded?, permit))
    } else {
        let cache_key = build_id.to_string();
        if let Some(cached) = try_warm_bundle_fast_path(build_id, &cache_key, &cache, bundle_lease)
        {
            tracing::debug!(build_id = %build_id, "Bundle bytecode fast-path cache hit");
            return Ok((cached, blocking_execution_permit));
        }
        load_bytecode_bundle(
            build_id,
            cache_key,
            cache,
            preloaded.project,
            preloaded.org_id,
            bundle_lease,
            conf,
            blocking_execution_permit,
        )
        .await
    }
}

/// Load bytecode for a live build by content-hashing its current sources and
/// dependencies, reusing the shared cache entry on hit and compiling on miss.
fn load_bytecode_live(
    build_id: &Uuid,
    cache: &BytecodeCache,
    build: &hot::db::Build,
    project: &hot::db::Project,
    conf: &Val,
) -> Result<Arc<CachedBytecode>, String> {
    load_bytecode_live_with(
        build_id,
        cache,
        build,
        project,
        conf,
        hot::project::calculate_live_build_cache_key,
    )
}

fn load_bytecode_live_with<F>(
    build_id: &Uuid,
    cache: &BytecodeCache,
    _build: &hot::db::Build,
    project: &hot::db::Project,
    conf: &Val,
    mut calculate_key: F,
) -> Result<Arc<CachedBytecode>, String>
where
    F: FnMut(&Val, &str, &[String]) -> Result<hot::project::LiveBuildCacheKey, String>,
{
    let src_paths = hot::project::get_project_src_paths(conf, &project.name);
    if src_paths.is_empty() {
        return Err(format!(
            "Live build {} has no source paths configured for project '{}'",
            build_id, project.name
        ));
    }

    let live_key = match calculate_key(conf, &project.name, &src_paths) {
        Ok(key) => Some(key),
        Err(first_error) => {
            // Atomic editor saves or git checkouts can briefly drop a file
            // between listing and reading. Retry once, then fall back to an
            // uncached compile so tasks stay as resilient as event handlers.
            tracing::debug!(
                build_id = %build_id,
                project = %project.name,
                error = %first_error,
                "Retrying live build cache key calculation after error"
            );
            match calculate_key(conf, &project.name, &src_paths) {
                Ok(key) => Some(key),
                Err(second_error) => {
                    tracing::warn!(
                        build_id = %build_id,
                        project = %project.name,
                        error = %second_error,
                        "Failed to calculate live build cache key after retry; compiling without caching"
                    );
                    None
                }
            }
        }
    };

    let Some(live_key) = live_key else {
        let (_, artifacts) = hot::lang::engine::Engine::compile_project_for_cache(
            &src_paths,
            Some(conf),
            Some(&project.name),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .map_err(|e| format!("Failed to compile live build: {}", e))?;
        return Ok(hot::lang::engine::Engine::artifacts_to_cached_bytecode(
            artifacts,
        ));
    };

    if let Ok(cached) = cache.load(&live_key.cache_key) {
        tracing::debug!(
            build_id = %build_id,
            project = %project.name,
            cache_key = %&live_key.cache_key[..live_key.cache_key.len().min(12)],
            "Bytecode cache hit"
        );
        return Ok(cached);
    }

    // Share the per-key in-process compilation lock with `hot_worker` and
    // sibling tasks so concurrent misses compile a live edit once.
    let compilation_lock = cache.get_compilation_lock(&live_key.cache_key);
    let _compilation_guard = compilation_lock.lock();
    if let Ok(cached) = cache.load(&live_key.cache_key) {
        tracing::debug!(
            build_id = %build_id,
            project = %project.name,
            cache_key = %&live_key.cache_key[..live_key.cache_key.len().min(12)],
            "Bytecode cache hit after waiting on compilation lock"
        );
        return Ok(cached);
    }

    tracing::debug!(
        build_id = %build_id,
        project = %project.name,
        cache_key = %&live_key.cache_key[..live_key.cache_key.len().min(12)],
        "Bytecode cache miss — compiling live build from source"
    );

    hot::lang::engine::Engine::compile_to_cache(
        &src_paths,
        cache,
        &project.name,
        Some(&live_key.cache_key),
        Some(live_key.file_hashes),
        Some(conf),
    )
    .map_err(|e| format!("Failed to compile live build: {}", e))?;

    cache
        .load(&live_key.cache_key)
        .map_err(|e| format!("Failed to load compiled bytecode: {}", e))
}

/// Compute the local on-disk extract directory for a given bundle build.
///
/// All worker code that needs to read files out of an extracted bundle
/// (`hot/src`, `resources/`, `manifest.hot`, …) goes through this helper so
/// the path scheme stays consistent between bytecode loading and other
/// consumers like container-task `mounts:`.
fn bundle_extract_dir(build_id: &Uuid) -> std::path::PathBuf {
    BUNDLE_EXTRACTIONS.extract_dir(build_id)
}

/// When this process last ran a task, for its status file.
static TASK_ACTIVITY: slot_status::TaskActivity = slot_status::TaskActivity::new();

/// This process's extracted bundles. Tasks hold a lease on their build's for
/// as long as they run, since a task can outlive its build's deployment.
static BUNDLE_EXTRACTIONS: std::sync::LazyLock<hot::bundle_extractions::BundleExtractions> =
    std::sync::LazyLock::new(|| {
        hot::bundle_extractions::BundleExtractions::new(".hot/task-worker")
    });

/// Drop what goes with a build's extraction: its resource registry points into
/// the directory, and its bytecode stays in the primary cache otherwise. The
/// next task on the build extracts it and brings both back (see
/// `load_bytecode`).
fn forget_evicted_bundle(cache: &BytecodeCache, build_id: Uuid) {
    hot::lang::hot::resource::remove_build_registry(&build_id);
    if let Err(error) = cache.delete(&build_id.to_string()) {
        tracing::warn!(%build_id, %error, "Failed to remove an evicted build's bytecode");
    }
}

/// Prefix of the unique per-attempt temp dirs extraction writes into before
/// atomically renaming over the final `build-{id}` path. The final directory
/// can therefore only ever be observed fully formed.
const BUNDLE_EXTRACT_TEMP_PREFIX: &str = ".tmp-";

/// Any in-flight extraction finishes well inside this window; a temp dir
/// older than it belongs to an attempt whose process died mid-extract and
/// would otherwise accumulate on disk forever.
const BUNDLE_EXTRACT_TEMP_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

static BUNDLE_EXTRACT_LOCKS: std::sync::OnceLock<Mutex<HashMap<Uuid, std::sync::Weak<Mutex<()>>>>> =
    std::sync::OnceLock::new();

/// Per-build single-flight for local bundle extraction (same weak-registry
/// pattern as `usage_stats_org_lock`): two concurrent local attempts for the
/// same build — e.g. a retry racing the detached blocking writer of a
/// cancelled attempt — must not download and extract twice, nor race each
/// other's install into the final path.
async fn bundle_extract_lock(build_id: Uuid) -> Arc<Mutex<()>> {
    let locks = BUNDLE_EXTRACT_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks.lock().await;
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(&build_id).and_then(std::sync::Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(build_id, Arc::downgrade(&lock));
    lock
}

/// A build's extract dir counts as complete only when it holds
/// `manifest.hot` — the pre-existing marker every consumer already relies
/// on. With atomic installs the final directory's existence implies
/// completeness; the marker check additionally heals directories left
/// half-written by older workers that extracted straight into the final
/// path.
fn bundle_extract_is_complete(extract_dir: &std::path::Path) -> bool {
    extract_dir.join("manifest.hot").exists()
}

/// Age-based sweep of orphaned extraction temp dirs (a process death
/// mid-extract leaves one behind; a merely cancelled attempt's detached
/// writer cleans up after itself). Runs whenever an extraction prepares its
/// own temp dir in the same parent. Best-effort.
fn sweep_stale_bundle_extract_temps(parent: &std::path::Path, max_age: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(BUNDLE_EXTRACT_TEMP_PREFIX) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= max_age);
        if stale {
            tracing::warn!(
                path = %entry.path().display(),
                "Removing stale bundle extraction temp dir left by a dead attempt"
            );
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Atomically install a fully extracted temp dir at its final path. The
/// winner renames into place; a loser (the final dir was installed first)
/// removes its own temp dir and succeeds iff the final dir is complete.
fn install_extracted_bundle(
    temp_dir: &std::path::Path,
    extract_dir: &std::path::Path,
) -> Result<(), String> {
    // Heal a partial dir left by an older worker that extracted directly
    // into the final path (pre-atomic-install layout): it would otherwise
    // both fail the rename below and poison every future attempt.
    if extract_dir.exists() && !bundle_extract_is_complete(extract_dir) {
        let _ = std::fs::remove_dir_all(extract_dir);
    }
    match std::fs::rename(temp_dir, extract_dir) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            // Another attempt (a concurrent worker process, or a cancelled
            // attempt's detached extraction) installed first. Its rename was
            // atomic, so a complete final dir means our work is done.
            let _ = std::fs::remove_dir_all(temp_dir);
            if bundle_extract_is_complete(extract_dir) {
                Ok(())
            } else {
                Err(format!(
                    "Failed to install extracted bundle at {}: {}",
                    extract_dir.display(),
                    rename_err
                ))
            }
        }
    }
}

/// Blocking half of `ensure_bundle_extracted`: sweep stale temps, extract
/// into a fresh per-attempt temp dir NEXT TO the final path (same
/// filesystem, so the install rename is atomic), then rename into place. A
/// cancelled attempt's detached blocking task keeps writing only into its
/// own temp dir, never the shared final path, so a retry can never collide
/// with it ('File exists') or observe its partial files.
fn extract_bundle_to_dir(build_data: &[u8], extract_dir: &std::path::Path) -> Result<(), String> {
    let parent = extract_dir
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    std::fs::create_dir_all(&parent).map_err(|e| {
        format!(
            "Failed to create bundle extract parent dir {}: {}",
            parent.display(),
            e
        )
    })?;
    sweep_stale_bundle_extract_temps(&parent, BUNDLE_EXTRACT_TEMP_MAX_AGE);

    let dir_name = extract_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("bundle");
    let temp_dir = parent.join(format!(
        "{}{}-{}",
        BUNDLE_EXTRACT_TEMP_PREFIX,
        dir_name,
        Uuid::new_v4().simple()
    ));
    if let Err(e) = hot::bundle::extract_bundle_from_bytes(build_data, &temp_dir) {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(format!("Failed to extract bundle: {}", e));
    }
    install_extracted_bundle(&temp_dir, extract_dir)
}

/// Ensure a bundle build is extracted to its local cache dir, downloading
/// from storage if needed. Idempotent — if the extract dir already contains
/// `manifest.hot` we assume a previous worker invocation extracted it and
/// reuse the on-disk copy. Returns the extract directory.
async fn ensure_bundle_extracted_unlocked(
    build_id: &Uuid,
    org_id: &Uuid,
    env_id: &Uuid,
    conf: &Val,
    blocking_execution_permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<(std::path::PathBuf, bool, tokio::sync::OwnedSemaphorePermit), String> {
    let extract_dir = bundle_extract_dir(build_id);
    if bundle_extract_is_complete(&extract_dir) {
        return Ok((extract_dir, false, blocking_execution_permit));
    }

    let storage = hot::storage::build_storage_from_config(conf)
        .await
        .map_err(|e| format!("Failed to create build storage: {}", e))?;
    let build_data = storage
        .retrieve_build(build_id, org_id, env_id)
        .await
        .map_err(|e| format!("Failed to retrieve build data: {}", e))?;
    let extract_dir_for_task = extract_dir.clone();
    let (extracted, blocking_execution_permit) =
        run_blocking_with_execution_permit(blocking_execution_permit, move || {
            extract_bundle_to_dir(&build_data, &extract_dir_for_task)
        })
        .await?;
    extracted?;
    Ok((extract_dir, true, blocking_execution_permit))
}

async fn ensure_bundle_extracted_with_permit(
    build_id: &Uuid,
    org_id: &Uuid,
    env_id: &Uuid,
    conf: &Val,
    blocking_execution_permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<(std::path::PathBuf, tokio::sync::OwnedSemaphorePermit), String> {
    let extract_dir = bundle_extract_dir(build_id);
    if bundle_extract_is_complete(&extract_dir) {
        return Ok((extract_dir, blocking_execution_permit));
    }

    // Per-build single-flight: concurrent local attempts download and
    // extract once, not N times. A cancelled holder releases the lock on
    // drop; its detached blocking writer below keeps to its own temp dir.
    let flight = bundle_extract_lock(*build_id).await;
    let _guard = flight.lock().await;
    let (extract_dir, _re_extracted, permit) =
        ensure_bundle_extracted_unlocked(build_id, org_id, env_id, conf, blocking_execution_permit)
            .await?;
    Ok((extract_dir, permit))
}

/// Container-task compatibility wrapper. Container admission is already
/// bounded separately; code tasks use the permit-carrying variant directly
/// so timed-out compilation/extraction remains counted as a live VM slot.
async fn ensure_bundle_extracted(
    build_id: &Uuid,
    org_id: &Uuid,
    env_id: &Uuid,
    conf: &Val,
) -> Result<std::path::PathBuf, String> {
    let permit = Arc::new(tokio::sync::Semaphore::new(1))
        .acquire_owned()
        .await
        .map_err(|error| format!("Failed to acquire extraction permit: {error}"))?;
    let (path, _permit) =
        ensure_bundle_extracted_with_permit(build_id, org_id, env_id, conf, permit).await?;
    Ok(path)
}

/// Load bytecode for a bundle build by fetching the zip from storage, extracting, and compiling.
#[allow(clippy::too_many_arguments)]
async fn load_bytecode_bundle(
    build_id: &Uuid,
    cache_key: String,
    cache: Arc<BytecodeCache>,
    project: &hot::db::Project,
    org_id: Uuid,
    bundle_lease: &hot::bundle_extractions::BundleLease,
    conf: &Val,
    blocking_execution_permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<(Arc<CachedBytecode>, tokio::sync::OwnedSemaphorePermit), String> {
    tracing::debug!(build_id = %build_id, "Bundle bytecode fast-path miss — entering single-flight loader");

    // Hold the per-build single-flight lock across both extraction and
    // compilation so a thundering herd of tasks on a fresh build compiles
    // once and subsequent waiters hit the populated bytecode cache.
    let flight = bundle_extract_lock(*build_id).await;
    let _guard = flight.lock().await;

    // A waiter that queued behind a cold compile can return immediately now
    // that the winner hydrated both the resource registry and RAM cache.
    if let Some(cached) = try_warm_bundle_fast_path(build_id, &cache_key, &cache, bundle_lease) {
        tracing::debug!(
            build_id = %build_id,
            "Bundle bytecode cache hit after waiting on single-flight lock"
        );
        return Ok((cached, blocking_execution_permit));
    }

    let extract_dir = bundle_extract_dir(build_id);
    let (extract_dir, re_extracted, blocking_execution_permit) =
        if bundle_extract_is_complete(&extract_dir) {
            (extract_dir, false, blocking_execution_permit)
        } else {
            ensure_bundle_extracted_unlocked(
                build_id,
                &org_id,
                &project.env_id,
                conf,
                blocking_execution_permit,
            )
            .await?
        };

    let build_id = *build_id;
    let project = project.clone();
    let cache_for_task = Arc::clone(&cache);
    let (loaded, permit) =
        run_blocking_with_execution_permit(blocking_execution_permit, move || {
            compile_bundle_bytecode(
                build_id,
                cache_key,
                cache_for_task,
                project,
                extract_dir,
                re_extracted,
            )
        })
        .await?;
    Ok((loaded?, permit))
}

/// Blocking resource discovery and compilation for an already-extracted
/// bundle. Kept out of async runtime threads and charged to the same permit
/// that later protects VM execution.
fn compile_bundle_bytecode(
    build_id: Uuid,
    cache_key: String,
    cache: Arc<BytecodeCache>,
    project: hot::db::Project,
    extract_dir: std::path::PathBuf,
    re_extracted: bool,
) -> Result<Arc<CachedBytecode>, String> {
    // Hydrate the resource registry when it is absent (cold start, process
    // restart where disk bytecode survived without the in-memory registry, or
    // re-extraction after eviction). Reuse the existing registry on a RAM LRU
    // miss when the extraction was untouched.
    let registry = if !re_extracted
        && let Some(existing) = hot::lang::hot::resource::get_build_registry(&build_id)
    {
        existing
    } else {
        let hydrated = match hot::bundle::read_bundle_resources(&extract_dir) {
            Ok(resources) => {
                hot::lang::hot::resource::build_registry_from_manifest(&resources, &extract_dir)
            }
            Err(error) => {
                tracing::warn!(%build_id, %error, "Invalid bundle resources; using an empty registry");
                hot::lang::hot::resource::ResourceRegistry::default()
            }
        };
        let hydrated = Arc::new(hydrated);
        hot::lang::hot::resource::set_build_registry(build_id, hydrated.clone());
        hydrated
    };
    let _resource_guard = hot::lang::hot::resource::ThreadRegistryGuard::install(registry);
    if let Ok(cached) = cache.load(&cache_key) {
        return Ok(cached);
    }

    let src_dir = extract_dir.join("hot/src");
    let pkg_dir = extract_dir.join("hot/pkg");
    let mut src_paths: Vec<String> = Vec::new();

    let opts = hot::discovery::DiscoveryOpts::for_extension("hot");
    for dir in [&src_dir, &pkg_dir] {
        if dir.exists() {
            src_paths.extend(hot::discovery::discover_paths(&[dir], &opts));
        }
    }

    if src_paths.is_empty() {
        return Err(format!("No .hot source files found for build {}", build_id));
    }

    hot::lang::engine::Engine::compile_to_cache(
        &src_paths,
        &cache,
        &project.name,
        Some(&cache_key),
        None,
        None, // Bundle dependencies are already included in hot/pkg.
    )
    .map_err(|e| format!("Failed to compile build: {}", e))?;

    cache
        .load(&cache_key)
        .map_err(|e| format!("Failed to load compiled bytecode: {}", e))
}

/// Run a fallible async operation up to `attempts` times, sleeping a
/// linearly growing backoff between attempts. Returns the first `Ok` or the
/// last `Err`. `attempts` must be at least 1.
async fn retry_with_backoff<T, E, F, Fut>(
    attempts: usize,
    backoff: std::time::Duration,
    mut op: F,
) -> Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    let mut last_err = None;
    for attempt in 1..=attempts {
        match op().await {
            Ok(value) => return Ok(value),
            Err(e) => last_err = Some(e),
        }
        if attempt < attempts {
            tokio::time::sleep(backoff * attempt as u32).await;
        }
    }
    Err(last_err.expect("retry_with_backoff requires at least one attempt"))
}

/// Attempt to (re)take DB ownership of an adopted task. Returns `true` when
/// no further attempts are needed: either the ownership UPDATE landed (so
/// the batch heartbeat now covers the row) or the row is no longer
/// `running` and can never be owned again. Returns `false` on a transport
/// error, in which case the caller must try again — an adopted row without
/// ownership has a frozen heartbeat, and once it crosses
/// `ZOMBIE_HEARTBEAT_STALE_SECS` the reaper fails the live task and
/// enqueues a duplicate run.
async fn try_adopt_task_ownership(db: &DatabasePool, task_id: &Uuid, worker_id: &str) -> bool {
    match Task::set_worker(db, task_id, worker_id).await {
        Ok(true) => {
            tracing::debug!(
                task_id = %task_id,
                "Adopted task ownership established (worker_id + heartbeat current)"
            );
            true
        }
        Ok(false) => {
            // Deliberate: the row left `running` between the adoption read
            // and this write (e.g. a user cancel raced us). Ownership can
            // never be taken now, so stop trying; the container monitor
            // still finishes the container out, and `persist_terminal_task`
            // suppresses our terminal write if another actor won the row.
            tracing::warn!(
                task_id = %task_id,
                "Adopted task row is no longer running; ownership cannot be taken. \
                 The container monitor will finish the container out and any stale terminal write will be suppressed."
            );
            true
        }
        Err(e) => {
            tracing::error!(
                task_id = %task_id,
                "Failed to take ownership of adopted task; its heartbeat stays stale and the zombie reaper will double-run it if this persists: {}",
                e
            );
            false
        }
    }
}

/// Register an adopted container task with the shutdown coordinator so it is
/// tracked exactly like a task dispatched through `process_task`. Without
/// this, the redelivery of the dead worker's un-ACKed queue message observes
/// running + owned-by-us + `!is_task_active` and releases ownership, after
/// which the zombie reaper fails the live container task and enqueues a
/// duplicate retry.
///
/// The registered request has exactly two consumers: coordinator activity
/// checks (`is_task_active` / drain accounting), which only need the task
/// identity, and the shutdown-time infra retry (`enqueue_infra_retry`),
/// which re-reads the task ROW for `Task::insert_retry` and uses the request
/// as the queue payload. A request synthesized from the row alone satisfies
/// both (org/project enrichment there is best-effort context), so when
/// reconstruction keeps failing after bounded retries we fall back to the
/// synthesized request instead of refusing adoption — refusal would leave a
/// LIVE container unmanaged and double-run via the zombie reaper.
///
/// Returns `false` (refusing adoption) only for a genuine duplicate: the
/// task is already in flight on this worker.
async fn register_adopted_task(
    coordinator: &shutdown::TaskShutdownCoordinator,
    db: &DatabasePool,
    task: &Task,
) -> bool {
    let original_request = match retry_with_backoff(
        ADOPTION_DB_ATTEMPTS,
        ADOPTION_DB_RETRY_BACKOFF,
        || task_request_from_db_row(db, task),
    )
    .await
    {
        Ok(request) => request,
        Err(e) => {
            tracing::error!(
                task_id = %task.task_id,
                "Failed to reconstruct adopted task request after {} attempts; registering with a row-synthesized request (a shutdown-time infra retry would lack org/project context): {}",
                ADOPTION_DB_ATTEMPTS,
                e,
            );
            synthesize_task_request_from_row(task)
        }
    };
    coordinator.try_register_task(shutdown::ActiveTask {
        task_id: task.task_id,
        env_id: task.env_id,
        stream_id: task.stream_id,
        function_name: task.function_name.clone(),
        task_type: task.task_type.clone(),
        cancel_token: None,
        original_request,
    })
}

/// When the runtime says an exited container started and finished, where it
/// keeps such a record. Docker reports the zero time for a moment that never
/// happened, which is not a time.
async fn exited_container_window(
    executor: &executor::BoxExecutor,
    container_id: &str,
) -> (
    Option<chrono::DateTime<chrono::Utc>>,
    Option<chrono::DateTime<chrono::Utc>>,
) {
    let state = match executor {
        executor::BoxExecutor::Docker(docker_exec) => tokio::time::timeout(
            DB_CALL_TIMEOUT,
            docker_exec.docker.inspect_container(container_id, None),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|info| info.state),
        #[cfg(all(target_os = "linux", feature = "kata"))]
        executor::BoxExecutor::Kata(_) => None,
    };
    let time = |value: Option<&String>| {
        chrono::DateTime::parse_from_rfc3339(value?)
            .ok()
            .map(|at| at.with_timezone(&chrono::Utc))
            .filter(|at| at.timestamp() > 0)
    };
    match &state {
        Some(state) => (
            time(state.started_at.as_ref()),
            time(state.finished_at.as_ref()),
        ),
        None => (None, None),
    }
}

/// Billable duration of a container found already exited at worker start.
/// The default `stop - start` span would run from the claim to this restart
/// and so charge for however long no worker was running. It ends at the
/// container's own exit (`ran_until`) instead, starts at the container's own
/// start when that falls inside the claim, and is capped at the task's
/// timeout, which also bounds the estimate when the runtime kept no exit
/// time. `None` (no claim time on the row) keeps the default computation.
fn unattended_exit_duration_ms(
    task: &Task,
    ran_from: Option<chrono::DateTime<chrono::Utc>>,
    ran_until: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<i64> {
    let claimed_at = task.start_time?;
    let from = ran_from
        .filter(|at| *at >= claimed_at)
        .unwrap_or(claimed_at);
    let until = ran_until.filter(|at| *at >= from).unwrap_or(now);
    Some(
        until
            .signed_duration_since(from)
            .num_milliseconds()
            .clamp(0, task.timeout_ms.max(0)),
    )
}

/// A container adopted from a previous worker, for its monitor.
/// `ownership_resolved` is `false` when the adoption-time `Task::set_worker`
/// kept failing on transport errors; the monitor must then repair ownership
/// from its poll loop so heartbeat coverage lands as soon as the DB
/// recovers, ahead of the reaper's staleness horizon.
struct AdoptedContainer {
    task_id: Uuid,
    container_id: String,
    ownership_resolved: bool,
    bundle_lease: hot::bundle_extractions::BundleLease,
}

/// What [`adopt_orphaned_containers`] found.
#[derive(Default)]
struct OrphanAdoption {
    adopted: Vec<AdoptedContainer>,
    /// `(task_id, container_id)` of containers left running because the
    /// database could not say what their task is.
    deferred: Vec<(Uuid, String)>,
    /// Host paths mounted by adopted or deferred containers that must not be
    /// removed by stale data volume cleanup.
    protected_volume_paths: std::collections::HashSet<std::path::PathBuf>,
    /// Whether container discovery succeeded (so stale volume cleanup can
    /// safely remove unreferenced volumes).
    listing_succeeded: bool,
}

/// What became of one container a previous worker left.
enum ContainerAdoption {
    /// Nothing is left to watch: the container was removed, or its task
    /// finished, or the task is already in flight here.
    Settled,
    /// The task is registered as active and its container needs a monitor.
    Adopted {
        ownership_resolved: bool,
        bundle_lease: hot::bundle_extractions::BundleLease,
    },
    /// The task could not be loaded, and the container was left as it is.
    Deferred,
}

/// Adopt orphaned containers from a previous worker crash.
///
/// Queries the executor's runtime for containers managed by `hot-task-worker`,
/// then:
/// - If the task is still running in DB and the container is alive: adopt it
///   (update `worker_id`).  *Docker only* — Kata containers cannot be adopted
///   live because their IO FIFOs are tied to the previous worker's process
///   handles; instead they are force-cleaned and their tasks are failed.
/// - If the task is still running but the container stopped: complete the
///   task and collect logs (Docker only — Kata FIFOs are gone, so we just
///   fail with a clear "container lost during worker restart" message).
/// - If the task is already terminal: just remove the container.
///
/// Returns the containers that were adopted and need continued monitoring,
/// and those whose task the database could not produce: the latter are held
/// as active with the coordinator (`defer_adoption`) and need
/// [`retry_deferred_adoptions`].
async fn adopt_orphaned_containers(
    executor: &executor::BoxExecutor,
    db: &DatabasePool,
    stream_publisher: &StreamPubSub,
    task_queue: &ProcessingQueue<TaskRequest>,
    coordinator: &shutdown::TaskShutdownCoordinator,
    worker_id: &str,
) -> OrphanAdoption {
    let mut adoption = OrphanAdoption::default();

    #[cfg(all(target_os = "linux", feature = "kata"))]
    if matches!(executor, executor::BoxExecutor::Kata(_)) {
        adoption.listing_succeeded =
            cleanup_kata_orphans(executor, db, stream_publisher, task_queue).await;
        // Box snapshots whose container record is already gone (a teardown
        // that failed to remove the snapshot still deletes the record), now
        // that the orphan VMs no longer hold their devices, and leftover CNI
        // netns / iptables chains / nftables tables: only AFTER orphan Kata
        // VMs have been killed, and not those of a box that still has its
        // record, so surviving VMs never lose firewall protection while still
        // alive.
        executor.remove_unrecorded().await;
        return adoption;
    }

    let containers = match executor {
        executor::BoxExecutor::Docker(docker_exec) => {
            use bollard::query_parameters::ListContainersOptionsBuilder;
            let mut filters = std::collections::HashMap::new();
            filters.insert(
                "label".to_string(),
                vec!["hot.dev/managed-by=hot-task-worker".to_string()],
            );
            let opts = ListContainersOptionsBuilder::default()
                .all(true)
                .filters(&filters)
                .build();
            match tokio::time::timeout(
                DB_CALL_TIMEOUT,
                docker_exec.docker.list_containers(Some(opts)),
            )
            .await
            {
                Ok(Ok(c)) => c,
                Ok(Err(e)) => {
                    tracing::warn!("Failed to list containers for adoption: {}", e);
                    return adoption;
                }
                Err(_) => {
                    tracing::warn!("Timed out listing containers for adoption");
                    return adoption;
                }
            }
        }
        #[cfg(all(target_os = "linux", feature = "kata"))]
        executor::BoxExecutor::Kata(_) => unreachable!("Kata handled above"),
    };

    adoption.listing_succeeded = true;

    if containers.is_empty() {
        return adoption;
    }

    tracing::info!(
        "Found {} orphaned container(s) from previous worker",
        containers.len()
    );

    for c in &containers {
        let container_id = match &c.id {
            Some(id) => id.clone(),
            None => continue,
        };

        let task_id_str = c
            .labels
            .as_ref()
            .and_then(|l| l.get("hot.dev/task-id"))
            .cloned();

        let task_id = match task_id_str.as_deref().and_then(|s| Uuid::parse_str(s).ok()) {
            Some(id) => id,
            None => {
                tracing::debug!(
                    container_id = %container_id,
                    "Orphaned container has no task-id label, removing"
                );
                kill_and_remove_with_timeout(executor, &container_id, None).await;
                continue;
            }
        };

        match adopt_orphaned_container(
            executor,
            db,
            stream_publisher,
            task_queue,
            coordinator,
            worker_id,
            task_id,
            &container_id,
        )
        .await
        {
            ContainerAdoption::Settled => {}
            ContainerAdoption::Adopted {
                ownership_resolved,
                bundle_lease,
            } => {
                record_container_mount_sources(c, &mut adoption.protected_volume_paths);
                adoption.adopted.push(AdoptedContainer {
                    task_id,
                    container_id,
                    ownership_resolved,
                    bundle_lease,
                });
            }
            ContainerAdoption::Deferred => {
                record_container_mount_sources(c, &mut adoption.protected_volume_paths);
                // Held as active from here, before the reaper's first pass.
                coordinator.defer_adoption(task_id);
                adoption.deferred.push((task_id, container_id));
            }
        }
    }

    if !adoption.adopted.is_empty() {
        tracing::info!(
            "Adopted {} container(s) from previous worker",
            adoption.adopted.len()
        );
    }

    adoption
}

/// [`adopt_orphaned_containers`] for one Docker container labelled with
/// `task_id`. Also what a deferred adoption runs again later
/// ([`retry_deferred_adoptions`]).
#[allow(clippy::too_many_arguments)]
async fn adopt_orphaned_container(
    executor: &executor::BoxExecutor,
    db: &DatabasePool,
    stream_publisher: &StreamPubSub,
    task_queue: &ProcessingQueue<TaskRequest>,
    coordinator: &shutdown::TaskShutdownCoordinator,
    worker_id: &str,
    task_id: Uuid,
    container_id: &str,
) -> ContainerAdoption {
    // Only a row that provably does not exist condemns the container. A
    // transport error says nothing about the task, which may be running
    // live in this container: retry it, then leave the container alone
    // and the adoption to a later attempt.
    let lookup = retry_with_backoff(ADOPTION_DB_ATTEMPTS, ADOPTION_DB_RETRY_BACKOFF, || async {
        match Task::get(db, &task_id).await {
            Ok(task) => Ok(Some(task)),
            Err(db::TaskError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    })
    .await;
    let task = match lookup {
        Ok(Some(t)) => t,
        Ok(None) => {
            tracing::debug!(
                task_id = %task_id,
                container_id = %container_id,
                "Orphaned container's task not found in DB, removing"
            );
            kill_and_remove_with_timeout(executor, container_id, Some(&task_id)).await;
            return ContainerAdoption::Settled;
        }
        Err(e) => {
            tracing::error!(
                task_id = %task_id,
                container_id = %container_id,
                "Failed to load an orphaned container's task after {} attempts; leaving the container untouched and its adoption for a later attempt: {}",
                ADOPTION_DB_ATTEMPTS,
                e,
            );
            return ContainerAdoption::Deferred;
        }
    };

    let is_running_in_db = task.task_status_id == TaskStatus::Running.as_id();

    if !is_running_in_db {
        tracing::debug!(
            task_id = %task_id,
            container_id = %container_id,
            status = %task.status,
            "Task already terminal, removing orphaned container"
        );
        kill_and_remove_with_timeout(executor, container_id, Some(&task_id)).await;
        if task.task_status_id == TaskStatus::Cancelled.as_id() {
            cancellation_quota::settle_left_here(db, executor, &task, container_id).await;
            finish_adopted_task_run(db, &task).await;
        }
        return ContainerAdoption::Settled;
    }

    // Task is running in DB — check if container is actually alive
    let inspect_outcome =
        tokio::time::timeout(DB_CALL_TIMEOUT, executor.inspect_status(container_id)).await;
    match inspect_outcome {
        Ok(Ok(None)) => {
            // Container is still running — adopt it. Register with the
            // shutdown coordinator BEFORE taking DB ownership: the dead
            // worker's un-ACKed queue message will be XAUTOCLAIMed and
            // redelivered, and `task_message_should_execute` must see the
            // adopted task as active (withhold ACK, defer) instead of
            // releasing ownership out from under the live container.
            if !register_adopted_task(coordinator, db, &task).await {
                tracing::warn!(
                    task_id = %task_id,
                    container_id = %container_id,
                    "Skipping container adoption; task could not be registered as active"
                );
                return ContainerAdoption::Settled;
            }
            tracing::debug!(
                task_id = %task_id,
                container_id = %container_id,
                "Adopting running container (updating worker_id)"
            );
            // Ownership (worker_id + fresh heartbeat) is required so the
            // batch heartbeat covers the adopted row, but it is
            // repairable: a transient DB fault here must not abandon the
            // live container. Retry briefly, then hand repair to the
            // monitor's poll loop (every 2s — well inside the reaper's
            // ZOMBIE_HEARTBEAT_STALE_SECS horizon once the DB recovers).
            let mut ownership_resolved = false;
            for attempt in 1..=ADOPTION_DB_ATTEMPTS {
                ownership_resolved = try_adopt_task_ownership(db, &task_id, worker_id).await;
                if ownership_resolved {
                    break;
                }
                if attempt < ADOPTION_DB_ATTEMPTS {
                    tokio::time::sleep(ADOPTION_DB_RETRY_BACKOFF * attempt as u32).await;
                }
            }
            if !ownership_resolved {
                tracing::error!(
                    task_id = %task_id,
                    container_id = %container_id,
                    "Adoption could not take DB ownership after {} attempts; keeping the container managed and repairing ownership from the monitor loop. Until repair lands, the row's heartbeat stays stale and the zombie reaper may double-run the task.",
                    ADOPTION_DB_ATTEMPTS,
                );
            }
            ContainerAdoption::Adopted {
                ownership_resolved,
                bundle_lease: BUNDLE_EXTRACTIONS.lease(task.build_id),
            }
        }
        Ok(Ok(Some(exit_code))) => {
            // Container stopped — complete the task
            tracing::debug!(
                task_id = %task_id,
                container_id = %container_id,
                exit_code,
                "Orphaned container already stopped, completing task"
            );
            // It exited while no worker was watching; bill it to its own
            // exit, not to this restart. Read before the container goes.
            let (ran_from, ran_until) = exited_container_window(executor, container_id).await;
            let unattended_duration_ms =
                unattended_exit_duration_ms(&task, ran_from, ran_until, chrono::Utc::now());
            let (stdout, stderr) =
                tokio::time::timeout(CONTAINER_LOGS_TIMEOUT, executor.collect_logs(container_id))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
            remove_container_with_timeout(executor, container_id, &task_id).await;

            let status = if exit_code == 0 {
                TaskStatus::Completed
            } else {
                TaskStatus::Failed
            };
            let result_json = serde_json::json!({
                "exit-code": exit_code,
                "stdout": stdout,
                "stderr": stderr,
                "adopted": true,
            });
            // Not fenced: the row is still owned by the dead worker at
            // this point (the container was never adopted).
            let persisted = complete_task_with_retry_and_event(
                db,
                stream_publisher,
                &task_id,
                task.env_id,
                task.stream_id,
                &task.function_name,
                &task.task_type,
                status.clone(),
                Some(&result_json),
                unattended_duration_ms,
                None,
            )
            .await;
            if persisted && status == TaskStatus::Failed {
                enqueue_committed_zombie_retry(db, &task, task_queue).await;
            }
            finish_adopted_task_run(db, &task).await;
            ContainerAdoption::Settled
        }
        Err(_) => {
            tracing::warn!(
                task_id = %task_id,
                container_id = %container_id,
                "Timed out inspecting orphaned container; deferring adoption"
            );
            ContainerAdoption::Deferred
        }
        Ok(Err(e)) => {
            // Inspect failed (container might have been removed) — fail the task
            tracing::warn!(
                task_id = %task_id,
                container_id = %container_id,
                "Failed to inspect orphaned container: {}", e
            );
            tracing::error!(task_id = %task_id, "Container lost during adoption: {}", e);
            let mut error = task_failure_json("Container lost during worker restart", None);
            if let Some(map) = error.as_object_mut() {
                map.insert("compute-units".into(), serde_json::json!(0));
            }
            if complete_task_with_retry_and_event(
                db,
                stream_publisher,
                &task_id,
                task.env_id,
                task.stream_id,
                &task.function_name,
                &task.task_type,
                TaskStatus::Failed,
                Some(&error),
                Some(0),
                None,
            )
            .await
            {
                enqueue_committed_zombie_retry(db, &task, task_queue).await;
            }
            finish_adopted_task_run(db, &task).await;
            ContainerAdoption::Settled
        }
    }
}

#[cfg(all(target_os = "linux", feature = "kata"))]
async fn cleanup_kata_orphans(
    executor: &executor::BoxExecutor,
    db: &DatabasePool,
    stream_publisher: &StreamPubSub,
    task_queue: &ProcessingQueue<TaskRequest>,
) -> bool {
    let containers =
        match tokio::time::timeout(DB_CALL_TIMEOUT, executor.list_orphan_containers()).await {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                tracing::warn!("kata.orphans.list_failed: {}", e);
                return false;
            }
            Err(_) => {
                tracing::warn!("kata.orphans.list_timeout");
                return false;
            }
        };

    if containers.is_empty() {
        return true;
    }

    tracing::warn!(
        "kata.orphans: found {} container(s) in hot-box namespace from previous worker",
        containers.len()
    );

    for (container_id, task_id_label) in containers {
        // Force-cleanup the runtime state regardless of the DB outcome — even
        // if the corresponding task can't be found in the DB, the containerd
        // record and snapshot must be reaped.
        executor
            .cleanup_orphan(&container_id, task_id_label.as_deref())
            .await;

        let task_id = match task_id_label
            .as_deref()
            .and_then(|s| Uuid::parse_str(s).ok())
        {
            Some(id) => id,
            None => {
                tracing::debug!(
                    container_id = %container_id,
                    "kata.orphans.cleanup: container had no hot.dev/task-id label"
                );
                continue;
            }
        };

        let task = match tokio::time::timeout(DB_CALL_TIMEOUT, Task::get(db, &task_id)).await {
            Ok(Ok(t)) => t,
            Ok(Err(db::TaskError::NotFound)) => {
                tracing::debug!(
                    task_id = %task_id,
                    container_id = %container_id,
                    "kata.orphans.cleanup: task not in DB"
                );
                continue;
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    task_id = %task_id,
                    container_id = %container_id,
                    "kata.orphans.cleanup: could not load task: {}", e
                );
                cancellation_quota::remember_here(task_id, &container_id);
                continue;
            }
            Err(_) => {
                tracing::warn!(
                    task_id = %task_id,
                    container_id = %container_id,
                    "kata.orphans.cleanup: timed out loading task"
                );
                cancellation_quota::remember_here(task_id, &container_id);
                continue;
            }
        };

        if task.task_status_id == TaskStatus::Cancelled.as_id() {
            cancellation_quota::settle_left_here(db, executor, &task, &container_id).await;
            finish_adopted_task_run(db, &task).await;
            continue;
        }

        if task.task_status_id != TaskStatus::Running.as_id() {
            tracing::debug!(
                task_id = %task_id,
                container_id = %container_id,
                status = %task.status,
                "kata.orphans.cleanup: container reaped, task already terminal"
            );
            continue;
        }

        tracing::info!(
            task_id = %task_id,
            container_id = %container_id,
            "kata.orphans.cleanup: failing task whose container was reaped"
        );
        let mut error = task_failure_json(
            "Container lost during worker restart (kata orphan cleanup)",
            None,
        );
        if let Some(map) = error.as_object_mut() {
            map.insert("compute-units".into(), serde_json::json!(0));
        }
        if complete_task_with_retry_and_event(
            db,
            stream_publisher,
            &task_id,
            task.env_id,
            task.stream_id,
            &task.function_name,
            &task.task_type,
            TaskStatus::Failed,
            Some(&error),
            Some(0),
            None,
        )
        .await
        {
            enqueue_committed_zombie_retry(db, &task, task_queue).await;
        }
        finish_adopted_task_run(db, &task).await;
    }
    true
}

/// Unregisters an adopted task from the shutdown coordinator when its monitor
/// exits, whatever the exit path (completion, timeout, disappearance,
/// shutdown, failed initial load, panic). A task that stayed registered after
/// its monitor died would block shutdown drain; one that was unregistered
/// while its monitor lives would be zombified by its own redelivered queue
/// message.
struct AdoptedTaskRegistration<'a> {
    coordinator: &'a shutdown::TaskShutdownCoordinator,
    task_id: Uuid,
}

impl Drop for AdoptedTaskRegistration<'_> {
    fn drop(&mut self) {
        self.coordinator.unregister_task(&self.task_id);
    }
}

/// Monitor an adopted container until completion.
/// Runs as a background task, polls container status, and completes the task when done.
///
/// `ownership_resolved` mirrors the adoption-time `try_adopt_task_ownership`
/// outcome: while `false`, the poll loop keeps re-attempting the idempotent
/// `Task::set_worker` so worker ownership and heartbeat coverage land as
/// soon as the DB recovers — ahead of the reaper's 30s staleness horizon.
#[allow(clippy::too_many_arguments)]
async fn monitor_adopted_container(
    task_id: Uuid,
    container_id: String,
    db: &DatabasePool,
    stream_publisher: &StreamPubSub,
    task_queue: &ProcessingQueue<TaskRequest>,
    executor: &executor::BoxExecutor,
    coordinator: &shutdown::TaskShutdownCoordinator,
    worker_id: &str,
    mut ownership_resolved: bool,
) {
    // Adoption registered the task (see `register_adopted_task`); this guard
    // is the matching unregister on every exit of the monitor.
    let _registration = AdoptedTaskRegistration {
        coordinator,
        task_id,
    };

    // Bounded retry: a transient DB error here would otherwise abandon the
    // monitor, unregister the task, and leave the live container unmanaged.
    let task = match retry_with_backoff(ADOPTION_DB_ATTEMPTS, ADOPTION_DB_RETRY_BACKOFF, || {
        Task::get(db, &task_id)
    })
    .await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(
                task_id = %task_id,
                container_id = %container_id,
                "Failed to load adopted task after {} attempts — abandoning monitor; the live container is now UNMANAGED and the zombie reaper will fail its task and enqueue a duplicate run: {}",
                ADOPTION_DB_ATTEMPTS,
                e,
            );
            return;
        }
    };

    let timeout_deadline = task
        .start_time
        .map(|st| st + chrono::Duration::milliseconds(task.timeout_ms))
        .unwrap_or_else(|| chrono::Utc::now() + chrono::Duration::milliseconds(task.timeout_ms));

    let poll_interval = std::time::Duration::from_secs(2);

    loop {
        // Keep monitoring through the shutdown drain window so the task stays
        // registered for natural completion or shutdown infra-retry; stop only
        // once shutdown has unregistered it (after drain timeout finalization).
        if coordinator.is_shutting_down() && !coordinator.is_task_active(&task_id) {
            tracing::debug!(
                task_id = %task_id,
                container_id = %container_id,
                "Stopping adopted container monitor after shutdown finalization"
            );
            return;
        }

        tokio::time::sleep(poll_interval).await;

        // Ownership repair: adoption may not have persisted worker_id (see
        // `adopt_orphaned_containers`). `Task::set_worker` is an idempotent
        // UPDATE, so keep re-attempting until it lands or the row provably
        // leaves `running`; without it the row's heartbeat stays frozen and
        // the zombie reaper double-runs the task once it crosses
        // ZOMBIE_HEARTBEAT_STALE_SECS.
        if !ownership_resolved {
            ownership_resolved = try_adopt_task_ownership(db, &task_id, worker_id).await;
        }

        match tokio::time::timeout(DB_CALL_TIMEOUT, executor.inspect_status(&container_id)).await {
            Ok(Ok(Some(exit_code))) => {
                // Container finished
                let (stdout, stderr) = tokio::time::timeout(
                    CONTAINER_LOGS_TIMEOUT,
                    executor.collect_logs(&container_id),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
                remove_container_with_timeout(executor, &container_id, &task_id).await;

                let status = if exit_code == 0 {
                    TaskStatus::Completed
                } else {
                    TaskStatus::Failed
                };
                let result_json = serde_json::json!({
                    "exit-code": exit_code,
                    "stdout": stdout,
                    "stderr": stderr,
                    "adopted": true,
                });
                // Not fenced: adoption-time ownership can lag (repair
                // happens in this poll loop), so the row may still carry the
                // dead worker's id; the payload comparison in
                // `persist_terminal_task` still suppresses duplicate events.
                let persisted = complete_task_with_retry_and_event(
                    db,
                    stream_publisher,
                    &task_id,
                    task.env_id,
                    task.stream_id,
                    &task.function_name,
                    &task.task_type,
                    status.clone(),
                    Some(&result_json),
                    None,
                    None,
                )
                .await;

                if persisted && status == TaskStatus::Failed {
                    enqueue_committed_zombie_retry(db, &task, task_queue).await;
                }
                finish_adopted_task_run(db, &task).await;

                tracing::debug!(
                    task_id = %task_id,
                    container_id = %container_id,
                    exit_code,
                    "Adopted container completed"
                );
                return;
            }
            Ok(Ok(None)) => {
                // A cancel has no message path to an adopted container: the
                // row is all there is. Its quota is settled by the
                // cancellation reaper once this monitor lets the task go.
                if container_cancel::row_is_cancelled(db, &task_id).await {
                    tracing::info!(
                        task_id = %task_id,
                        container_id = %container_id,
                        "Adopted container task cancelled; stopping its container"
                    );
                    kill_and_remove_with_timeout(executor, &container_id, Some(&task_id)).await;
                    finish_adopted_task_run(db, &task).await;
                    return;
                }
                // Still running — check timeout
                if chrono::Utc::now() >= timeout_deadline {
                    tracing::warn!(
                        task_id = %task_id,
                        container_id = %container_id,
                        "Adopted container timed out"
                    );
                    let (stdout, stderr) = tokio::time::timeout(
                        CONTAINER_LOGS_TIMEOUT,
                        executor.collect_logs(&container_id),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
                    kill_and_remove_with_timeout(executor, &container_id, Some(&task_id)).await;

                    let error = task_failure_json(
                        "Container task timed out",
                        Some(serde_json::json!({
                            "stdout": stdout,
                            "stderr": stderr,
                            "adopted": true,
                        })),
                    );
                    if complete_task_with_retry_and_event(
                        db,
                        stream_publisher,
                        &task_id,
                        task.env_id,
                        task.stream_id,
                        &task.function_name,
                        &task.task_type,
                        TaskStatus::TimedOut,
                        Some(&error),
                        None,
                        None,
                    )
                    .await
                    {
                        enqueue_committed_zombie_retry(db, &task, task_queue).await;
                    }
                    finish_adopted_task_run(db, &task).await;
                    return;
                }
            }
            Ok(Err(e)) => {
                if matches!(e, executor::ExecutorError::ContainerNotFound(_)) {
                    tracing::warn!(
                        task_id = %task_id,
                        container_id = %container_id,
                        "Adopted container disappeared (removed externally)"
                    );
                    let error = task_failure_json(
                        "Container was removed before completion",
                        Some(serde_json::json!({
                            "adopted": true,
                        })),
                    );
                    if complete_task_with_retry_and_event(
                        db,
                        stream_publisher,
                        &task_id,
                        task.env_id,
                        task.stream_id,
                        &task.function_name,
                        &task.task_type,
                        TaskStatus::Failed,
                        Some(&error),
                        None,
                        None,
                    )
                    .await
                    {
                        enqueue_committed_zombie_retry(db, &task, task_queue).await;
                    }
                    finish_adopted_task_run(db, &task).await;
                    return;
                }
                tracing::warn!(
                    task_id = %task_id,
                    container_id = %container_id,
                    "inspect failed during adopted monitor: {}", e
                );
            }
            Err(_) => {
                tracing::warn!(
                    task_id = %task_id,
                    container_id = %container_id,
                    "inspect timed out during adopted monitor"
                );
            }
        }
    }
}

/// [`finish_container_task_run`] for a task found through the worker-wide
/// pool: scope the pool to the task's environment first.
async fn finish_adopted_task_run(db: &DatabasePool, task: &Task) {
    let env = match tokio::time::timeout(DB_CALL_TIMEOUT, Env::get_env_uncached(db, &task.env_id))
        .await
    {
        Ok(Ok(env)) => env,
        _ => {
            tracing::warn!(task_id = %task.task_id, "Cannot resolve the environment to finish a container task run");
            return;
        }
    };
    let scoped = db.with_scope(DatabaseScope::Environment {
        org_id: env.org_id,
        env_id: task.env_id,
    });
    finish_container_task_run(&scoped, task.env_id, task.task_id).await;
}

/// Record all host mount source paths (and parent volume directories for
/// `/mnt` loop-mounts) of an adopted/deferred container so stale data volume
/// cleanup skips them.
fn record_container_mount_sources(
    container: &bollard::models::ContainerSummary,
    protected: &mut std::collections::HashSet<std::path::PathBuf>,
) {
    let Some(mounts) = container.mounts.as_ref() else {
        return;
    };
    for mount in mounts {
        let Some(source) = mount.source.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let path = std::path::PathBuf::from(source);
        if let Ok(canon) = std::fs::canonicalize(&path) {
            if canon.file_name().is_some_and(|name| name == "mnt")
                && let Some(parent) = canon.parent()
            {
                protected.insert(parent.to_path_buf());
            }
            protected.insert(canon);
        }
        if path.file_name().is_some_and(|name| name == "mnt")
            && let Some(parent) = path.parent()
        {
            protected.insert(parent.to_path_buf());
        }
        protected.insert(path);
    }
}

/// Validate a bundle resource mount's destination path inside the container.
///
/// Re-validated in `hot_task_worker` as defense in depth against malformed or
/// hand-crafted `args_json`. Rejects relative paths, NUL bytes, `:` (Docker
/// bind-spec option injection), `.` / `..` segments, `/`, and reserved mount
/// targets or any subpath beneath them.
fn validate_bundle_mount_container_path(container_path: &str) -> Result<(), String> {
    if !container_path.starts_with('/') {
        return Err(format!(
            "container mount path {:?} must be absolute (start with '/')",
            container_path
        ));
    }
    if container_path.contains('\0') || container_path.contains(':') {
        return Err(format!(
            "container mount path {:?} contains disallowed characters",
            container_path
        ));
    }

    let mut segments = Vec::new();
    for segment in container_path.split('/') {
        if segment.is_empty() {
            continue;
        }
        if segment == "." || segment == ".." {
            return Err(format!(
                "container mount path {:?} must not contain '.' or '..' segments",
                container_path
            ));
        }
        segments.push(segment);
    }
    if segments.is_empty() {
        return Err(format!(
            "container mount path {:?} clashes with a reserved mount point",
            container_path
        ));
    }

    let normalized = format!("/{}", segments.join("/"));
    const RESERVED_PREFIXES: &[&str] = &[
        "/data",
        "/tmp",
        "/hot",
        "/hot/sockets",
        "/usr/local/bin/hotbox",
        "/etc",
        "/proc",
        "/sys",
        "/dev",
    ];
    if normalized == "/usr"
        || normalized == "/usr/local"
        || normalized == "/usr/local/bin"
        || RESERVED_PREFIXES.iter().any(|reserved| {
            normalized == *reserved
                || normalized
                    .strip_prefix(reserved)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    {
        return Err(format!(
            "container mount path {:?} clashes with a reserved mount point",
            container_path
        ));
    }

    Ok(())
}

/// Lexically validate a bundle `resource_path` before touching the filesystem
/// so absolute paths, `..` traversal, NUL bytes, or `:` cannot probe host
/// files or inject Docker bind options.
fn validate_bundle_resource_path(resource_path: &str) -> Result<(), String> {
    if resource_path.is_empty()
        || resource_path.starts_with('/')
        || resource_path.contains('\0')
        || resource_path.contains(':')
        || resource_path.contains('\\')
    {
        return Err(format!(
            "resource path {:?} escapes the bundle resources/ root",
            resource_path
        ));
    }
    for segment in resource_path.split('/') {
        if segment == ".." {
            return Err(format!(
                "resource path {:?} escapes the bundle resources/ root",
                resource_path
            ));
        }
    }
    Ok(())
}

/// Validate a bundle resource mount entry and format its Docker bind spec.
/// Bundle resource mounts are ALWAYS read-only (`:ro`) so containers cannot
/// mutate shared bundle extraction directories.
fn resolve_bundle_resource_bind(
    resources_root: &std::path::Path,
    mount: &serde_json::Value,
) -> Result<(String, String, String), String> {
    let container_path = mount.get("container_path").and_then(|v| v.as_str());
    let resource_path = mount.get("resource_path").and_then(|v| v.as_str());
    let (Some(container_path), Some(resource_path)) = (container_path, resource_path) else {
        return Err(format!("invalid mount spec in args: {}", mount));
    };

    validate_bundle_mount_container_path(container_path)?;
    validate_bundle_resource_path(resource_path)?;

    if mount.get("readonly").and_then(|v| v.as_bool()) == Some(false) {
        tracing::warn!(
            container = %container_path,
            resource = %resource_path,
            "Bundle resource mount requested writable mode; forcing read-only (:ro)"
        );
    }

    let canonical_root = resources_root
        .canonicalize()
        .map_err(|_| "bundle has no resources/ directory; cannot honor mounts".to_string())?;
    let source = canonical_root.join(resource_path);
    // Re-validate after canonicalization to stop symlink escapes. Never leak
    // host filesystem paths in user-visible error messages.
    let canonical = source
        .canonicalize()
        .map_err(|_| format!("resource path {:?} not found in bundle", resource_path))?;
    if !canonical.starts_with(&canonical_root) {
        return Err(format!(
            "resource path {:?} escapes the bundle resources/ root",
            resource_path
        ));
    }
    let canonical_str = canonical.to_string_lossy();
    let Some(bind_source) = bind_mount_source(&canonical_str, cfg!(windows)) else {
        return Err(format!(
            "resource path {:?} cannot be bind-mounted safely",
            resource_path
        ));
    };

    let bind = format!("{}:{}:ro", bind_source, container_path);
    Ok((bind, container_path.to_string(), resource_path.to_string()))
}

/// The host side of a Docker `source:target:ro` bind, or None when the path
/// would be misparsed. A `:` would split the spec and a NUL would truncate it.
/// On Windows, `canonicalize` returns `\\?\C:\...`: the verbatim prefix is
/// dropped and the drive letter's colon is allowed, as Docker parses it.
fn bind_mount_source(canonical: &str, windows: bool) -> Option<&str> {
    let mut source = canonical;
    let mut rest = canonical;
    if windows {
        let disk = source.strip_prefix(r"\\?\").unwrap_or(source);
        let bytes = disk.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\'
        {
            source = disk;
            rest = &disk[2..];
        }
    }
    (!rest.contains(':') && !rest.contains('\0')).then_some(source)
}

#[cfg(target_os = "linux")]
const STALE_UMOUNT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn is_protected_data_volume_dir(
    path: &std::path::Path,
    protected_paths: &std::collections::HashSet<std::path::PathBuf>,
    protected_task_ids: &std::collections::HashSet<Uuid>,
) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name == "sockets" {
        return true;
    }
    if protected_task_ids.iter().any(|task_id| {
        let id_str = task_id.to_string();
        name == id_str || name.starts_with(&format!("{id_str}-"))
    }) {
        return true;
    }
    let mnt = path.join("mnt");
    if protected_paths.contains(path) || protected_paths.contains(&mnt) {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(path)
        && (protected_paths.contains(&canon) || protected_paths.contains(&canon.join("mnt")))
    {
        return true;
    }
    false
}

/// Clean up stale data volume mounts from a previous worker crash.
///
/// Must run *after* `adopt_orphaned_containers` so live containers' volumes
/// (passed via `protected_paths` and `protected_task_ids`) and the `sockets/`
/// directory are preserved.
async fn cleanup_stale_data_volumes(
    data_vol_base: &std::path::Path,
    protected_paths: &std::collections::HashSet<std::path::PathBuf>,
    protected_task_ids: &std::collections::HashSet<Uuid>,
) {
    if !data_vol_base.exists() {
        return;
    }
    // `sockets/` itself is kept, but not what a stopped worker left half
    // removed in it.
    file_server::remove_abandoned_socket_dirs(&data_vol_base.join("sockets")).await;
    let Ok(entries) = std::fs::read_dir(data_vol_base) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        if is_protected_data_volume_dir(&path, protected_paths, protected_task_ids) {
            tracing::debug!(
                path = %path.display(),
                "Skipping protected directory during stale data volume cleanup"
            );
            continue;
        }
        #[cfg(target_os = "linux")]
        {
            let mnt = path.join("mnt");
            if mnt.exists() {
                // Where the volume was mounted: see `data_volume::mount_command`.
                let mut cmd = data_volume::mount_command("umount");
                cmd.arg(&mnt);
                let unmounted = tokio::time::timeout(STALE_UMOUNT_TIMEOUT, cmd.output())
                    .await
                    .is_ok_and(|res| res.is_ok_and(|output| output.status.success()));
                if !unmounted {
                    let mut lazy = data_volume::mount_command("umount");
                    lazy.args(["-l"]).arg(&mnt);
                    let lazy_ok = match tokio::time::timeout(STALE_UMOUNT_TIMEOUT, lazy.output())
                        .await
                    {
                        Ok(Ok(output)) => {
                            output.status.success()
                                || String::from_utf8_lossy(&output.stderr)
                                    .to_ascii_lowercase()
                                    .contains("not mounted")
                        }
                        Ok(Err(e)) => {
                            tracing::warn!(
                                path = %path.display(),
                                error = %e,
                                "Failed running lazy umount on stale data volume; skipping directory removal"
                            );
                            false
                        }
                        Err(_) => {
                            tracing::warn!(
                                path = %path.display(),
                                "Timed out running lazy umount on stale data volume; skipping directory removal"
                            );
                            false
                        }
                    };
                    if !lazy_ok {
                        continue;
                    }
                }
            }
        }
        if let Err(e) = tokio::fs::remove_dir_all(&path).await {
            tracing::warn!("Failed to clean up stale data volume {:?}: {}", path, e);
        }
    }
}

/// Start a per-task file server for hotbox CLI access from inside Docker containers.
///
/// For Docker on Linux: listens on a unix socket that gets bind-mounted into the container.
/// For Docker on macOS: listens on TCP (VirtioFS doesn't support Unix socket bind mounts).
///
/// Kata file servers are started separately via a pre-start hook in the executor,
/// because they need the VM's vsock UDS path which is only available after task creation.
#[allow(clippy::too_many_arguments)]
async fn start_file_server_for_task(
    task_id: &Uuid,
    #[cfg_attr(not(target_os = "linux"), allow(unused))] socket_base: &std::path::Path,
    org_id: Option<Uuid>,
    env_id: Uuid,
    user_id: Uuid,
    run_id: Option<Uuid>,
    db: &Arc<DatabasePool>,
    worker_conf: &Val,
    _backend: executor::Backend,
) -> Result<file_server::FileServerHandle, String> {
    let org_id = org_id.ok_or_else(|| "No org_id for file server".to_string())?;

    let storage = hot::file_storage::file_storage_from_config(worker_conf).await?;
    let storage: Arc<dyn hot::file_storage::FileStorage> = Arc::from(storage);
    let auth_token = Uuid::new_v4().as_simple().to_string();

    let ctx = file_server::FileServerContext {
        org_id,
        env_id,
        user_id,
        run_id,
        auth_token,
        db: Arc::clone(db),
        storage,
        file_max_bytes_conf: hot::file_storage::FileStorageContext::conf_file_max_bytes(
            worker_conf,
        ),
    };

    #[cfg(not(target_os = "linux"))]
    {
        file_server::start_tcp(task_id, ctx)
            .await
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "linux")]
    {
        let socket_dir = socket_base.join("sockets");
        file_server::start(task_id, &socket_dir, ctx)
            .await
            .map_err(|e| e.to_string())
    }
}

/// Build ContainerExtras with bind mounts for the hotbox binary, socket, and data volume.
///
/// For Docker: bind-mounts the hotbox binary and unix socket into the container.
/// For Kata: sets vsock env vars only (hotbox binary comes from the host, through
/// an OCI bind mount in the Kata executor's build_spec: the deploy agent's copy of
/// the running release's hotbox, or the host image's copy when none is installed).
fn build_container_extras(
    file_server: Option<&file_server::FileServerHandle>,
    data_volume: Option<&data_volume::DataVolume>,
    backend: executor::Backend,
) -> executor::ContainerExtras {
    let mut extras = executor::ContainerExtras::default();
    let is_docker = matches!(backend, executor::Backend::Docker);
    let mut hotbox = None;

    if is_docker {
        if let Some(path) = find_hotbox_binary() {
            hotbox = Some(path.to_string_lossy().into_owned());
            extras.binds.push(format!(
                "{}:/usr/local/bin/hotbox:ro",
                path.to_string_lossy()
            ));
        } else {
            tracing::warn!(
                "hotbox binary not found — container tasks won't have access to hotbox CLI. \
                 Run `scripts/build-hotbox.sh` to cross-compile for Linux."
            );
        }
    }

    if let Some(handle) = file_server {
        extras
            .extra_env
            .push(format!("HOTBOX_AUTH_TOKEN={}", handle.auth_token()));
        if handle.is_vsock() {
            // Kata: guest connects via vsock, no bind mounts needed for the socket
            #[cfg(all(target_os = "linux", feature = "kata"))]
            if let Some(port) = handle.vsock_port() {
                extras.extra_env.push("HOTBOX_TRANSPORT=vsock".to_string());
                extras.extra_env.push(format!("HOTBOX_VSOCK_PORT={}", port));
            }
        } else if handle.is_tcp() {
            // TCP transport (Docker Desktop and OrbStack, whose bind mounts
            // carry no Unix sockets). The Docker executor decides how the box
            // reaches it, by whether the box has a network.
            if let Some(port) = handle.tcp_port() {
                extras.host_file_server = Some(executor::HostFileServer { port, hotbox });
            }
        } else {
            // Docker on Linux: bind-mount only the Unix socket file itself (not
            // the writable parent directory on `data_vol_base`) so the container
            // can connect to hotbox.sock without creating arbitrary host files
            // outside `/data`.
            let socket_path = handle.socket_path();
            let socket_filename = socket_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            if !socket_filename.is_empty() {
                extras.binds.push(format!(
                    "{}:/hot/sockets/{}:rw",
                    socket_path.to_string_lossy(),
                    socket_filename
                ));
                extras
                    .extra_env
                    .push(format!("HOTBOX_SOCKET=/hot/sockets/{}", socket_filename));
            }
        }
    }

    // Bind-mount the data volume at /data inside the container.
    // Docker: uses the binds list; Kata: uses data_volume_path for the OCI spec mount.
    if let Some(vol) = data_volume {
        let mount_str = vol.mount_point().to_string_lossy().to_string();
        if is_docker {
            extras.binds.push(format!("{}:/data:rw", mount_str));
        }
        extras.data_volume_path = Some(mount_str);
    }

    extras
}

/// Locate the hotbox Linux binary for bind-mounting into Docker containers.
///
/// Search order (first match wins):
///   1. target/hotbox-linux-{arch}    — dev cross-compile (scripts/build-hotbox.sh)
///   2. resources/bin/hotbox-linux-{arch} — installed package (brew/deb/pkg)
///   3. /opt/hot/bin/hotbox-linux-{arch} — ECS multi-arch bundle
///   4. sibling `hotbox` next to exe   — Linux hosts where native binary matches
///
/// On macOS, Docker Desktop can only bind-mount files from shared paths (typically
/// /Users, /Volumes, /private, /tmp). If the binary is outside these paths (e.g.
/// /usr/local/share/hot/), it's copied to a temp file under /tmp so Docker can
/// access it.
fn find_hotbox_binary() -> Option<std::path::PathBuf> {
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        other => other,
    };

    // 1. Dev cross-compile output
    let dev_bin = std::env::current_exe().ok().and_then(|exe| {
        // Walk up from exe (e.g. target/debug/hot) to find the workspace target/ dir
        let mut dir = exe.parent()?;
        loop {
            let candidate = dir.join(format!("hotbox-linux-{}", arch));
            if candidate.exists() {
                return Some(candidate);
            }
            dir = dir.parent()?;
        }
    });
    if dev_bin.is_some() {
        return dev_bin;
    }

    // 2. Installed package (resources/bin/)
    if let Ok(path) = hot::resources::get_hotbox_path(arch) {
        return Some(ensure_docker_accessible(path));
    }

    // 3. ECS multi-arch bundle
    let ecs_bin = std::path::PathBuf::from(format!("/opt/hot/bin/hotbox-linux-{}", arch));
    if ecs_bin.exists() {
        return Some(ecs_bin);
    }

    // 4. Sibling binary (Linux hosts where native hotbox is a Linux ELF)
    #[cfg(target_os = "linux")]
    {
        let sibling = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|p| p.join("hotbox")))
            .filter(|p| p.exists());
        if sibling.is_some() {
            return sibling;
        }
    }

    None
}

/// On macOS, Docker Desktop can only bind-mount from shared paths (/Users, /Volumes,
/// /private, /tmp). Binaries installed at /usr/local/share/hot/ are outside these
/// paths, causing Docker to silently create an empty directory mount instead of
/// mounting the file. We detect this and copy the binary to /tmp.
fn ensure_docker_accessible(path: std::path::PathBuf) -> std::path::PathBuf {
    #[cfg(target_os = "macos")]
    {
        let path_str = path.to_string_lossy();
        let is_shared = path_str.starts_with("/Users/")
            || path_str.starts_with("/Volumes/")
            || path_str.starts_with("/private/")
            || path_str.starts_with("/tmp/");
        if !is_shared {
            let filename = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            // Prefer a user-owned cache directory under $HOME (shared with
            // Docker Desktop via /Users) instead of a predictable /tmp path,
            // and update atomically via temp file + rename.
            let cache_dir = std::env::var_os("HOME")
                .map(|home| std::path::PathBuf::from(home).join(".cache/hot/bin"))
                .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
            if let Err(e) = std::fs::create_dir_all(&cache_dir) {
                tracing::warn!(
                    "Failed to create Docker-accessible hotbox cache dir {}: {}",
                    cache_dir.display(),
                    e
                );
                return path;
            }
            let cached_path = cache_dir.join(format!("hot-{}", filename));
            let needs_copy = match (std::fs::metadata(&path), std::fs::metadata(&cached_path)) {
                (Ok(src), Ok(dst)) => {
                    let src_mtime = src.modified().ok();
                    let dst_mtime = dst.modified().ok();
                    src.len() != dst.len()
                        || match (src_mtime, dst_mtime) {
                            (Some(s), Some(d)) => s > d,
                            _ => true,
                        }
                }
                _ => true,
            };
            if needs_copy {
                let staged =
                    cache_dir.join(format!(".hot-{}-{}.tmp", filename, Uuid::new_v4().simple()));
                if let Err(e) = std::fs::copy(&path, &staged) {
                    let _ = std::fs::remove_file(&staged);
                    tracing::warn!(
                        "Failed to copy hotbox binary to Docker-accessible path: {}",
                        e
                    );
                    return path;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755));
                }
                if let Err(e) = std::fs::rename(&staged, &cached_path) {
                    let _ = std::fs::remove_file(&staged);
                    tracing::warn!(
                        "Failed to install hotbox binary at Docker-accessible path: {}",
                        e
                    );
                    return path;
                }
                tracing::debug!(
                    "Copied hotbox binary to {} for Docker Desktop access",
                    cached_path.display()
                );
            }
            return cached_path;
        }
    }

    let _ = &path; // suppress unused warning on non-macOS
    path
}

fn create_event_publisher(
    config: &TaskWorkerConfig,
    db: &DatabasePool,
    blob_store: Option<Arc<hot::blob::BlobStore>>,
) -> Result<Option<Arc<dyn EventPublisher>>, Box<dyn std::error::Error + Send + Sync>> {
    let database_publisher = hot::lang::event::DatabaseEventPublisher::new_with_pool_and_blob_store(
        db.clone(),
        blob_store,
    );

    let queue_publisher = hot::lang::event::QueueEventPublisher::new_with_cluster(
        config.queue_type,
        "hot:event".to_string(),
        config.redis_uri.clone(),
        config.redis_cluster,
        config.serialization,
    )?;

    Ok(Some(Arc::new(
        hot::lang::event::QueueAndDatabaseEventPublisher::new(queue_publisher, database_publisher),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hot::stream::EnvSubscriberFactory;
    use hot::val;

    fn make_task_request_and_row() -> (TaskRequest, Task, Uuid, Uuid, Uuid) {
        let task_id = Uuid::now_v7();
        let env_id = Uuid::now_v7();
        let stream_id = Uuid::now_v7();
        let build_id = Uuid::now_v7();
        let now = chrono::Utc::now();

        let request = TaskRequest {
            task_id: task_id.to_string(),
            env_id: env_id.to_string(),
            stream_id: stream_id.to_string(),
            build_id: build_id.to_string(),
            function_name: "::app/background".to_string(),
            args: serde_json::json!({"input": "ok"}),
            task_type: "code".to_string(),
            timeout_ms: 60_000,
            origin_run_id: None,
            org_id: Some(Uuid::now_v7().to_string()),
            user_id: Some(Uuid::now_v7().to_string()),
            project_id: None,
            project_name: Some("test".to_string()),
            created_at_unix_ms: 0,
        };

        let task = Task {
            task_id,
            env_id,
            stream_id,
            build_id,
            origin_run_id: None,
            task_status_id: TaskStatus::Queued.as_id(),
            status: TaskStatus::Queued.as_str().to_string(),
            function_name: request.function_name.clone(),
            args: Some(request.args.clone()),
            options: None,
            task_type: request.task_type.clone(),
            start_time: None,
            stop_time: None,
            duration_ms: None,
            result: None,
            info: None,
            timing: None,
            timeout_ms: request.timeout_ms as i64,
            retry_attempt: 0,
            infra_retry_count: 0,
            next_retry_at: None,
            parent_task_id: None,
            created_at: now,
            by_user_id: None,
            run_id: None,
            worker_id: None,
            last_heartbeat_at: None,
            container_id: None,
            origin_run_fn: None,
        };

        (request, task, env_id, stream_id, build_id)
    }

    async fn insert_test_task(db: &DatabasePool, task: &Task) {
        Task::insert(
            db,
            &task.task_id,
            &task.env_id,
            &task.stream_id,
            &task.build_id,
            task.origin_run_id.as_ref(),
            &task.function_name,
            task.args.as_ref(),
            task.options.as_ref(),
            &task.task_type,
            task.timeout_ms,
            task.by_user_id.as_ref(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn usage_checks_read_the_counters_and_cache_them_per_account() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let finish_task = |units: i64| {
            sqlx::query("INSERT INTO task(task_id,env_id,stream_id,build_id,function_name,task_type,task_status_id,result,duration_ms,stop_time) VALUES(?,?,?,?,'::usage/task','container',3,?,60000,?)")
                .bind(Uuid::now_v7()).bind(data.env_id).bind(data.stream_id).bind(data.build_id)
                .bind(serde_json::json!({"compute-units":units}).to_string()).bind(chrono::Utc::now())
                .execute(pool)
        };
        finish_task(7).await.unwrap();
        let cache: UsageStatsCache = Arc::new(Mutex::new(HashMap::new()));
        let period = chrono::Utc::now() - chrono::Duration::days(1);
        let read = || cached_usage_stats(&db, data.org_id, period, &cache);
        let expected = AccountTaskUsage {
            compute_units: 7,
            duration_ms: 60_000,
        };
        assert_eq!(read().await, Some(expected));
        finish_task(5).await.unwrap();
        assert_eq!(read().await, Some(expected), "served from the cache");
        cache.lock().await.clear();
        assert_eq!(
            read().await,
            Some(AccountTaskUsage {
                compute_units: 12,
                duration_ms: 120_000,
            })
        );
    }

    #[tokio::test]
    async fn dead_lettered_queue_request_terminally_fails_running_task() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let (mut request, mut task, _, _, _) = make_task_request_and_row();
        task.env_id = data.env_id;
        task.build_id = data.build_id;
        request.env_id = data.env_id.to_string();
        request.build_id = data.build_id.to_string();
        request.org_id = Some(data.org_id.to_string());
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();

        let mut forged = request.clone();
        forged.env_id = Uuid::now_v7().to_string();
        assert!(!reconcile_dead_lettered_task_request(&db, &publisher, &forged).await);
        assert_eq!(
            Task::get(&db, &task.task_id).await.unwrap().task_status_id,
            TaskStatus::Running.as_id()
        );
        assert!(reconcile_dead_lettered_task_request(&db, &publisher, &request).await);
        let failed = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(failed.task_status_id, TaskStatus::Failed.as_id());
        assert!(
            failed
                .result
                .as_ref()
                .is_some_and(|result| result.to_string().contains("queue retry limit"))
        );
    }

    /// A queued task row in a test database, with a request that matches it.
    async fn queued_test_task(db: &DatabasePool) -> (TaskRequest, Task) {
        let data = hot::db::insert_test_data(db).await.unwrap();
        let (mut request, mut task, _, _, _) = make_task_request_and_row();
        task.env_id = data.env_id;
        task.build_id = data.build_id;
        request.env_id = data.env_id.to_string();
        request.build_id = data.build_id.to_string();
        request.org_id = Some(data.org_id.to_string());
        insert_test_task(db, &task).await;
        (request, task)
    }

    #[test]
    fn claim_error_backoff_doubles_to_a_cap_and_limits_its_log() {
        let mut backoff = ClaimErrorBackoff::default();
        let start = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;

        assert_eq!(backoff.failed(start), (ms(250), true), "first is logged");
        assert_eq!(backoff.failed(start), (ms(500), false));
        assert_eq!(backoff.failed(start), (ms(1_000), false));
        assert_eq!(backoff.failed(start), (ms(2_000), false));
        assert_eq!(backoff.failed(start), (ms(4_000), false));
        assert_eq!(backoff.failed(start), (ClaimErrorBackoff::MAX, false));
        for _ in 0..100 {
            assert_eq!(backoff.failed(start).0, ClaimErrorBackoff::MAX);
        }
        let later = start + ClaimErrorBackoff::LOG_EVERY;
        assert_eq!(backoff.failed(later), (ClaimErrorBackoff::MAX, true));
        assert_eq!(backoff.failed(later), (ClaimErrorBackoff::MAX, false));

        backoff.reset();
        assert_eq!(
            backoff.failed(later),
            (ms(250), true),
            "a claim that succeeded starts the next streak over"
        );
    }

    #[tokio::test]
    async fn task_delivery_keepalive_covers_only_redis_deliveries() {
        // Two touches inside every reclaim window, at the default idle and
        // at a test-sized one.
        assert_eq!(
            task_keepalive_interval(120_000),
            std::time::Duration::from_secs(40)
        );
        assert_eq!(task_keepalive_interval(300), TASK_KEEPALIVE_MIN_INTERVAL);

        let queue = ProcessingQueue::<TaskRequest>::new(
            QueueType::Memory,
            format!("{{hot:task}}-keepalive-{}", Uuid::now_v7()),
            None,
            Serialization::Json,
        )
        .unwrap();
        assert_eq!(queue_backend_label(&queue), "memory");
        let (request, _, _, _, _) = make_task_request_and_row();
        queue.enqueue(request).await.unwrap();
        let lease = queue.claim_blocking().await.unwrap().unwrap();
        assert!(spawn_task_delivery_keepalive(&lease, 120_000).is_none());
    }

    #[test]
    fn pre_claim_lookup_error_defers_only_a_database_failure() {
        let backoff = std::time::Duration::from_millis(1_000);
        let transient = pre_claim_lookup_error(
            "Cannot load task build",
            hot::db::BuildError::Database(sqlx::Error::PoolTimedOut),
            true,
            backoff,
        );
        let infra = transient
            .downcast_ref::<QueueInfrastructureError>()
            .expect("a database failure defers the delivery");
        assert_eq!(infra.backoff(), backoff);
        assert!(infra.to_string().contains("Cannot load task build"));

        let missing = pre_claim_lookup_error(
            "Cannot load task build",
            hot::db::BuildError::NotFound,
            false,
            backoff,
        );
        assert!(
            missing.downcast_ref::<QueueInfrastructureError>().is_none(),
            "a missing build spends the delivery's retry budget"
        );
        assert!(matches!(
            missing.downcast_ref::<hot::db::BuildError>(),
            Some(hot::db::BuildError::NotFound)
        ));
    }

    #[tokio::test]
    async fn dead_lettered_delivery_fails_a_queued_task_and_spares_a_claimed_one() {
        let db = hot::db::test_db().await;
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();
        let reason = "Task was not started";

        let (request, task) = queued_test_task(&db).await;
        assert!(settle_dead_lettered_task_request(&db, &publisher, &request, reason, true).await);
        let failed = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(failed.task_status_id, TaskStatus::Failed.as_id());
        assert!(
            failed
                .result
                .as_ref()
                .is_some_and(|result| result.to_string().contains(reason))
        );
        // Settled once: a second dead-lettered copy changes nothing.
        assert!(!settle_dead_lettered_task_request(&db, &publisher, &request, reason, true).await);

        let (mut running_request, mut running) = (request.clone(), task);
        running.task_id = Uuid::now_v7();
        running_request.task_id = running.task_id.to_string();
        insert_test_task(&db, &running).await;
        assert!(
            Task::claim_for_worker(&db, &running.task_id, "worker-a")
                .await
                .unwrap()
        );
        assert!(
            !settle_dead_lettered_task_request(&db, &publisher, &running_request, reason, true)
                .await
        );
        let row = Task::get(&db, &running.task_id).await.unwrap();
        assert_eq!(row.task_status_id, TaskStatus::Running.as_id());
        assert_eq!(row.worker_id.as_deref(), Some("worker-a"));
        assert_eq!(row.result, None);
    }

    /// A queued task whose project is deactivated waits, as one of an
    /// environment that is not admitted does: its delivery is acknowledged
    /// and the row stays queued. A task whose project does not exist fails
    /// each delivery, and once the SQLite queue has dead-lettered its message
    /// the task is failed.
    #[tokio::test]
    async fn a_deactivated_projects_task_stays_queued_and_a_missing_projects_fails() {
        let db = Arc::new(hot::db::test_db().await);
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let directory = std::env::temp_dir().join(format!("hot-project-wait-{}", Uuid::now_v7()));
        let queue = Arc::new(ProcessingQueue::Sqlite(
            hot::queue::sqlite::SqliteQueue::<TaskRequest>::new_at(
                "{hot:task}-project-wait".to_string(),
                directory.join("queue"),
            )
            .unwrap()
            .with_serialization(Serialization::Json),
        ));
        let publisher = Arc::new(
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap(),
        );
        let cache = Arc::new(BytecodeCache::new(directory.join("cache")));
        let boxes = Arc::new(BoxRuntime::pending(executor::Backend::Docker));
        let coordinator = Arc::new(shutdown::TaskShutdownCoordinator::new());
        let queued = |build_id: Uuid| {
            let db = Arc::clone(&db);
            async move {
                let task_id = Uuid::now_v7();
                Task::insert(
                    &db,
                    &task_id,
                    &data.env_id,
                    &data.stream_id,
                    &build_id,
                    None,
                    "::app/fn",
                    None,
                    None,
                    "code",
                    60_000,
                    None,
                )
                .await
                .unwrap();
                let mut request =
                    synthesize_task_request_from_row(&Task::get(&db, &task_id).await.unwrap());
                request.org_id = Some(data.org_id.to_string());
                (task_id, request)
            }
        };
        // One delivery, as the processor loop makes it: whether it was the
        // message's last attempt, and how processing ended.
        let execution_services =
            Arc::new(TaskExecutionServices::new(Arc::clone(&db), &val!({})).await);
        let deliver = || async {
            let lease = queue.claim_blocking().await.unwrap().unwrap();
            let (timing, last_attempt) = (lease.timing(), lease.last_attempt());
            let processed = lease
                .process(|request: TaskRequest| {
                    process_task(
                        request,
                        Arc::clone(&db),
                        Arc::clone(&queue),
                        Arc::clone(&publisher),
                        Arc::clone(&cache),
                        Arc::new(hot::run_slots::RunSlots::new(1)),
                        Arc::new(Semaphore::new(1)),
                        Arc::new(Semaphore::new(1)),
                        resource_budget::ResourceBudget::new(1_024, 10_240),
                        val!({}),
                        None,
                        Arc::clone(&boxes),
                        Arc::new(directory.join("volumes")),
                        Arc::new(box_limits::BoxDefaults::default()),
                        Arc::new(Mutex::new(HashMap::new())),
                        Arc::clone(&execution_services),
                        Arc::clone(&coordinator),
                        Arc::new(task_lease::NoopTaskLease),
                        timing,
                        "worker-test".to_string(),
                    )
                })
                .await;
            (last_attempt, processed)
        };

        // The project exists and is deactivated.
        Project::toggle_active(&db, &data.project_id, false, &data.user_id)
            .await
            .unwrap();
        assert!(matches!(
            Project::get_project(&db, &data.project_id).await,
            Err(hot::db::ProjectError::NotFound)
        ));
        let (_, project) = Build::get_build_with_project_including_inactive(&db, &data.build_id)
            .await
            .unwrap();
        assert!(!project.expect("deactivated project is loaded").active);
        let (waiting, request) = queued(data.build_id).await;
        queue.enqueue(request).await.unwrap();
        let (_, processed) = deliver().await;
        assert!(
            matches!(processed, Ok(Some(()))),
            "the delivery is acknowledged, not failed"
        );
        assert!(queue.is_empty().await.unwrap());
        let row = Task::get(&db, &waiting).await.unwrap();
        assert_eq!(row.task_status_id, TaskStatus::Queued.as_id());
        assert_eq!((row.worker_id, row.result), (None, None));
        assert!(!coordinator.is_task_active(&waiting));

        // The build names a project that does not exist.
        let missing = Uuid::now_v7();
        let orphan_build = Uuid::now_v7();
        Build::insert_build(
            &db,
            &orphan_build,
            &missing,
            "orphan",
            0,
            Build::BUILD_TYPE_BUNDLE,
            &data.user_id,
        )
        .await
        .unwrap();
        let (_, missing_project) =
            Build::get_build_with_project_including_inactive(&db, &orphan_build)
                .await
                .unwrap();
        assert!(missing_project.is_none());
        let (orphan, request) = queued(orphan_build).await;
        queue.enqueue(request.clone()).await.unwrap();
        let mut deliveries = 0;
        loop {
            let (last_attempt, processed) = deliver().await;
            deliveries += 1;
            let error = processed.unwrap_err();
            let Some(hot::queue::QueueProcessingError::WorkerError(inner)) =
                error.downcast_ref::<hot::queue::QueueProcessingError>()
            else {
                panic!("a missing project spends the retry budget: {error}");
            };
            assert!(matches!(
                inner.downcast_ref::<hot::db::ProjectError>(),
                Some(hot::db::ProjectError::NotFound)
            ));
            assert_eq!(
                last_attempt_dead_lettered(last_attempt, error.as_ref()),
                last_attempt
            );
            if last_attempt {
                break;
            }
            assert_eq!(
                Task::get(&db, &orphan).await.unwrap().task_status_id,
                TaskStatus::Queued.as_id()
            );
        }
        assert!(deliveries > 1, "the message was retried first");
        assert!(
            queue.is_empty().await.unwrap(),
            "the message is dead-lettered"
        );
        assert!(fail_dead_lettered_queued_request(&db, &publisher, &request).await);
        let failed = Task::get(&db, &orphan).await.unwrap();
        assert_eq!(failed.task_status_id, TaskStatus::Failed.as_id());
        // The waiting task is still waiting.
        assert_eq!(
            Task::get(&db, &waiting).await.unwrap().task_status_id,
            TaskStatus::Queued.as_id()
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn only_a_worker_error_on_the_last_attempt_reads_as_dead_lettered() {
        use hot::queue::QueueProcessingError;
        let worker = || -> Box<dyn std::error::Error + Send + Sync> {
            Box::new(QueueProcessingError::WorkerError("no such build".into()))
        };
        assert!(last_attempt_dead_lettered(true, worker().as_ref()));
        assert!(
            !last_attempt_dead_lettered(false, worker().as_ref()),
            "the message has attempts left, or its queue cannot tell"
        );
        let deferred: Box<dyn std::error::Error + Send + Sync> =
            Box::new(QueueProcessingError::QueueError(Box::new(
                QueueInfrastructureError::new("busy", std::time::Duration::ZERO),
            )));
        assert!(!last_attempt_dead_lettered(true, deferred.as_ref()));
        let plain: Box<dyn std::error::Error + Send + Sync> = "lease lost".into();
        assert!(!last_attempt_dead_lettered(true, plain.as_ref()));
    }

    #[tokio::test]
    async fn an_unfinished_task_is_released_only_by_the_worker_that_runs_it() {
        let db = hot::db::test_db().await;
        let (_, task) = queued_test_task(&db).await;
        assert!(
            !release_unfinished_task(&db, &task.task_id, "worker-a").await,
            "a queued row was never claimed"
        );
        assert!(
            Task::claim_for_worker(&db, &task.task_id, "worker-a")
                .await
                .unwrap()
        );
        assert!(!release_unfinished_task(&db, &task.task_id, "worker-b").await);
        assert_eq!(
            Task::get(&db, &task.task_id)
                .await
                .unwrap()
                .worker_id
                .as_deref(),
            Some("worker-a")
        );

        assert!(release_unfinished_task(&db, &task.task_id, "worker-a").await);
        let row = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(row.task_status_id, TaskStatus::Running.as_id());
        assert_eq!(row.worker_id, None, "the zombie reaper takes it from here");
        assert!(!release_unfinished_task(&db, &task.task_id, "worker-a").await);
    }

    fn panic_recovery(
        db: &DatabasePool,
        request: &TaskRequest,
        coordinator: &Arc<shutdown::TaskShutdownCoordinator>,
    ) -> PanicRecovery {
        PanicRecovery {
            request: request.clone(),
            db: Arc::new(db.clone()),
            stream_publisher: Arc::new(
                StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap(),
            ),
            coordinator: Arc::clone(coordinator),
            boxes: Arc::new(BoxRuntime::pending(executor::Backend::Docker)),
            worker_id: "worker-test".to_string(),
        }
    }

    fn active_task(request: &TaskRequest, task: &Task) -> shutdown::ActiveTask {
        shutdown::ActiveTask {
            task_id: task.task_id,
            env_id: task.env_id,
            stream_id: task.stream_id,
            function_name: request.function_name.clone(),
            task_type: request.task_type.clone(),
            cancel_token: None,
            original_request: request.clone(),
        }
    }

    const PANIC_PAYLOAD: &str = "payload-that-may-hold-a-secret";

    fn processing_panics() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        panic!("{PANIC_PAYLOAD}")
    }

    /// Processing that registers and leases the task, as `process_task`
    /// does, then panics.
    async fn owned_processing_panics(
        coordinator: Arc<shutdown::TaskShutdownCoordinator>,
        ownership: TaskOwnership,
        active: shutdown::ActiveTask,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        assert!(coordinator.try_register_task(active));
        ownership.registered.store(true, Ordering::Release);
        *ownership.lease.lock() = Some(task_lease::TaskLeaseGuard::noop());
        ownership.leased.store(true, Ordering::Release);
        processing_panics()
    }

    #[tokio::test]
    async fn panic_in_an_owned_queued_task_fails_it_and_frees_its_slot() {
        let db = hot::db::test_db().await;
        let (request, task) = queued_test_task(&db).await;
        let coordinator = Arc::new(shutdown::TaskShutdownCoordinator::new());
        let recovery = panic_recovery(&db, &request, &coordinator);
        let ownership = TaskOwnership::default();

        let processing = owned_processing_panics(
            Arc::clone(&coordinator),
            ownership.clone(),
            active_task(&request, &task),
        );
        let result = guard_task_panics(&recovery, &ownership, processing).await;

        assert!(result.is_ok(), "the delivery should be settled: {result:?}");
        assert!(!coordinator.is_task_active(&task.task_id));
        assert!(
            ownership.lease.lock().is_none(),
            "the panic left the lease for recovery, which then released it"
        );
        let failed = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(failed.task_status_id, TaskStatus::Failed.as_id());
        let result = failed.result.unwrap().to_string();
        assert!(result.contains("failed internally"), "{result}");
        assert!(result.contains("\"panic\":true"), "{result}");
        assert!(!result.contains(PANIC_PAYLOAD), "{result}");

        // A redelivery is no longer dropped as a duplicate.
        assert!(coordinator.try_register_task(active_task(&request, &task)));
    }

    #[tokio::test]
    async fn panic_fails_a_running_task_only_when_this_worker_claimed_it() {
        let db = hot::db::test_db().await;
        let reservation = hot::db::task::TaskQuotaReservation {
            compute_units: 0,
            duration_ms: 1000,
        };

        let (request, task) = queued_test_task(&db).await;
        let coordinator = Arc::new(shutdown::TaskShutdownCoordinator::new());
        assert!(matches!(
            claim_task_for_execution(
                &db,
                &task.task_id,
                "worker-test",
                std::time::Duration::ZERO,
                reservation
            )
            .await
            .unwrap(),
            TaskClaim::Claimed
        ));
        let ownership = TaskOwnership::default();
        let processing = owned_processing_panics(
            Arc::clone(&coordinator),
            ownership.clone(),
            active_task(&request, &task),
        );
        let recovery = panic_recovery(&db, &request, &coordinator);
        assert!(
            guard_task_panics(&recovery, &ownership, processing)
                .await
                .is_ok()
        );
        assert_eq!(
            Task::get(&db, &task.task_id).await.unwrap().task_status_id,
            TaskStatus::Failed.as_id()
        );

        let db = hot::db::test_db().await;
        let (request, task) = queued_test_task(&db).await;
        assert!(matches!(
            claim_task_for_execution(
                &db,
                &task.task_id,
                "worker-other",
                std::time::Duration::ZERO,
                reservation
            )
            .await
            .unwrap(),
            TaskClaim::Claimed
        ));
        let ownership = TaskOwnership::default();
        let processing = owned_processing_panics(
            Arc::clone(&coordinator),
            ownership.clone(),
            active_task(&request, &task),
        );
        let recovery = panic_recovery(&db, &request, &coordinator);
        assert!(
            guard_task_panics(&recovery, &ownership, processing)
                .await
                .is_ok()
        );
        assert_eq!(
            Task::get(&db, &task.task_id).await.unwrap().task_status_id,
            TaskStatus::Running.as_id()
        );
    }

    /// A delivery that panics before it owns the task (a duplicate, say)
    /// must not unregister or fail work another delivery owns. It returns an
    /// error so the queue's poison-message budget retries it.
    #[tokio::test]
    async fn panic_before_owning_a_task_leaves_it_to_its_owner() {
        let db = hot::db::test_db().await;
        let (request, task) = queued_test_task(&db).await;
        let coordinator = Arc::new(shutdown::TaskShutdownCoordinator::new());
        assert!(coordinator.try_register_task(active_task(&request, &task)));
        let recovery = panic_recovery(&db, &request, &coordinator);

        let result = guard_task_panics(&recovery, &TaskOwnership::default(), async {
            processing_panics()
        })
        .await;

        let error = result.expect_err("an unowned panic is retried by the queue");
        assert!(!error.to_string().contains(PANIC_PAYLOAD), "{error}");
        assert!(coordinator.is_task_active(&task.task_id));
        assert_eq!(
            Task::get(&db, &task.task_id).await.unwrap().task_status_id,
            TaskStatus::Queued.as_id()
        );
    }

    /// A box task whose account is at its concurrent limit goes back to the
    /// queue to wait for a running one, which the processor loop tells from a
    /// claim that failed.
    #[tokio::test]
    async fn account_at_its_box_limit_defers_the_claim_without_an_error() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE org SET features = ? WHERE org_id = ?")
            .bind(r#"{"runs_per_month":-1,"box_concurrent_tasks":1,"compute_units_per_month":-1}"#)
            .bind(data.org_id)
            .execute(pool)
            .await
            .unwrap();
        let reservation = hot::db::task::TaskQuotaReservation {
            compute_units: 60,
            duration_ms: 60_000,
        };
        let mut box_tasks = Vec::new();
        for _ in 0..2 {
            let (_, mut task, _, _, _) = make_task_request_and_row();
            task.env_id = data.env_id;
            task.build_id = data.build_id;
            task.task_type = "container".to_string();
            insert_test_task(&db, &task).await;
            box_tasks.push(task.task_id);
        }
        let backoff = std::time::Duration::from_secs(1);

        assert!(matches!(
            claim_task_for_execution(&db, &box_tasks[0], "worker-test", backoff, reservation)
                .await
                .unwrap(),
            TaskClaim::Claimed
        ));
        let deferral =
            claim_task_for_execution(&db, &box_tasks[1], "worker-test", backoff, reservation)
                .await
                .unwrap_err();
        assert_eq!(deferral.backoff(), QUOTA_RETRY_MIN_BACKOFF);
        let delivered: Box<dyn std::error::Error + Send + Sync> = Box::new(
            hot::queue::QueueProcessingError::QueueError(Box::new(deferral)),
        );
        assert!(is_account_limit_deferral(delivered.as_ref()), "{delivered}");
        assert_eq!(
            Task::get(&db, &box_tasks[1]).await.unwrap().task_status_id,
            TaskStatus::Queued.as_id()
        );

        // A claim that failed for any other reason is still an error.
        let failed: Box<dyn std::error::Error + Send + Sync> =
            Box::new(QueueInfrastructureError::new(
                format!(
                    "failed to atomically claim task {}: database is down",
                    box_tasks[1]
                ),
                std::time::Duration::ZERO,
            ));
        assert!(!is_account_limit_deferral(failed.as_ref()));
    }

    #[test]
    fn timed_retries_of_an_accounts_waiting_boxes_are_a_second_apart() {
        let secs = std::time::Duration::from_secs;
        let min = QUOTA_RETRY_MIN_BACKOFF;
        let mut turns = HashMap::new();
        let (account, other) = (Uuid::now_v7(), Uuid::now_v7());
        let now = tokio::time::Instant::now();
        assert_eq!(next_box_wait(&mut turns, account, now, min), secs(5));
        assert_eq!(next_box_wait(&mut turns, account, now, min), secs(6));
        assert_eq!(next_box_wait(&mut turns, account, now, min), secs(7));
        assert_eq!(
            next_box_wait(&mut turns, other, now, min),
            min,
            "accounts do not wait for each other"
        );
        // A few waiting boxes each come back as often as the least backoff.
        let later = now + secs(5);
        assert_eq!(next_box_wait(&mut turns, account, later, min), min);
        // Many stay within the cap.
        for _ in 0..500 {
            assert!(next_box_wait(&mut turns, account, later, min) <= BOX_WAIT_MAX);
        }
        assert_eq!(
            next_box_wait(&mut turns, account, later, secs(60)),
            secs(60),
            "a longer configured infrastructure backoff holds"
        );
        // Accounts with nothing waiting are forgotten.
        next_box_wait(&mut turns, other, later + secs(3_600), min);
        assert_eq!(turns.len(), 1);
    }

    /// A box refused for its account's limit goes back to the queue before a
    /// data volume is made, and from its second delivery on before anything
    /// but its row is read. Its message is acknowledged only while the account
    /// is suspended, and the reconciler can then take the row up at once.
    #[tokio::test]
    async fn a_box_waiting_at_its_accounts_limit_is_turned_away_early() {
        let Some(executor) = docker_executor_or_skip("box at its account's limit").await else {
            return;
        };
        let db = Arc::new(hot::db::test_db().await);
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = db.as_ref() else {
            unreachable!()
        };
        sqlx::query("UPDATE org SET features = ? WHERE org_id = ?")
            .bind(r#"{"runs_per_month":-1,"box_concurrent_tasks":1,"compute_units_per_month":-1}"#)
            .bind(data.org_id)
            .execute(pool)
            .await
            .unwrap();
        let directory = std::env::temp_dir().join(format!("hot-box-limit-{}", Uuid::now_v7()));
        let volumes = directory.join("volumes");
        std::fs::create_dir_all(&volumes).unwrap();
        let conf = val!({"box": {"enabled": true}, "billing": {"enabled": false}});
        let insert = || async {
            let (_, mut task, _, _, _) = make_task_request_and_row();
            task.env_id = data.env_id;
            task.stream_id = data.stream_id;
            task.build_id = data.build_id;
            task.function_name = hot::lang::hot::r#box::START_FUNCTION.to_string();
            task.args = Some(serde_json::json!({"image": "alpine:3.21", "script": "true"}));
            task.task_type = "container".to_string();
            insert_test_task(&db, &task).await;
            task.task_id
        };
        let reservation = hot::db::task::TaskQuotaReservation {
            compute_units: 60,
            duration_ms: 60_000,
        };
        let running = insert().await;
        let backoff = std::time::Duration::from_secs(1);
        assert!(matches!(
            claim_task_for_execution(&db, &running, "worker-other", backoff, reservation)
                .await
                .unwrap(),
            TaskClaim::Claimed
        ));
        let waiting = insert().await;
        let request = synthesize_task_request_from_row(&Task::get(&db, &waiting).await.unwrap());

        let queue = Arc::new(ProcessingQueue::Memory(
            hot::queue::mem::MemQueue::<TaskRequest>::new(format!("box-limit-{}", Uuid::now_v7()))
                .unwrap(),
        ));
        let publisher = Arc::new(
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap(),
        );
        let cache = Arc::new(BytecodeCache::new(directory.join("cache")));
        let usage_cache: UsageStatsCache = Arc::new(Mutex::new(HashMap::new()));
        let execution_services = Arc::new(TaskExecutionServices::new(Arc::clone(&db), &conf).await);
        let coordinator = Arc::new(shutdown::TaskShutdownCoordinator::new());
        let boxes = Arc::new(BoxRuntime::ready(executor::Backend::Docker, executor));
        let deliver = |container_slots: usize, redelivered: bool| {
            process_task(
                request.clone(),
                Arc::clone(&db),
                Arc::clone(&queue),
                Arc::clone(&publisher),
                Arc::clone(&cache),
                Arc::new(hot::run_slots::RunSlots::new(1)),
                Arc::new(Semaphore::new(1)),
                Arc::new(Semaphore::new(container_slots)),
                resource_budget::ResourceBudget::new(65_536, 1_048_576),
                conf.clone(),
                None,
                Arc::clone(&boxes),
                Arc::new(volumes.clone()),
                Arc::new(box_limits::BoxDefaults::default()),
                Arc::clone(&usage_cache),
                Arc::clone(&execution_services),
                Arc::clone(&coordinator),
                Arc::new(task_lease::NoopTaskLease),
                QueueLeaseTiming {
                    claimed_at: chrono::Utc::now(),
                    enqueued_at: None,
                    queue_wait: std::time::Duration::ZERO,
                    redelivered,
                    buffered: None,
                },
                "worker-test".to_string(),
            )
        };

        let deferred_at = chrono::Utc::now();
        let error = deliver(1, false).await.unwrap_err();
        assert!(is_account_limit_deferral(error.as_ref()), "{error}");
        assert_eq!(
            infrastructure_retry(error.as_ref()).unwrap().backoff(),
            QUOTA_RETRY_MIN_BACKOFF
        );
        assert_eq!(std::fs::read_dir(&volumes).unwrap().count(), 0);
        let row = Task::get(&db, &waiting).await.unwrap();
        assert_eq!(row.task_status_id, TaskStatus::Queued.as_id());
        assert_eq!((row.retry_attempt, row.infra_retry_count), (0, 0));
        assert!(row.timing.is_some(), "a first delivery got to the claim");
        let held_until = row.next_retry_at.expect("held from the reconciler");
        assert!(held_until >= deferred_at + chrono::Duration::seconds(35));

        // With no container slot at all, a later delivery is still refused
        // for the account's limit, at once, and writes nothing.
        let error = tokio::time::timeout(CONTAINER_SLOT_ACQUIRE_GRACE / 2, deliver(0, true))
            .await
            .expect("no wait for a container slot")
            .unwrap_err();
        assert!(is_account_limit_deferral(error.as_ref()), "{error}");
        let again = Task::get(&db, &waiting).await.unwrap();
        assert_eq!(again.timing, row.timing);
        assert_eq!(again.next_retry_at, row.next_retry_at, "still held");
        assert!(
            Task::get_stale_queued(&db, chrono::Utc::now(), chrono::Utc::now(), 10)
                .await
                .unwrap()
                .is_empty(),
            "the reconciler adds no copy of a box that is only waiting"
        );

        // Suspended: the message is dropped, and the row is no longer held.
        let set_state = |state: &'static str| {
            sqlx::query("UPDATE org SET lifecycle_state = ? WHERE org_id = ?")
                .bind(state)
                .bind(data.org_id)
                .execute(pool)
        };
        set_state("suspended").await.unwrap();
        deliver(0, true).await.unwrap();
        set_state("active").await.unwrap();
        let found = Task::get_stale_queued(&db, chrono::Utc::now(), chrono::Utc::now(), 10)
            .await
            .unwrap();
        assert_eq!(
            found.iter().map(|task| task.task_id).collect::<Vec<_>>(),
            vec![waiting]
        );

        // Once the other box ends, the check lets the box through.
        let limit = || box_account_limit(&db, &waiting, data.env_id, |_| reservation);
        assert!(limit().await.is_some());
        assert!(
            Task::complete(
                &db,
                &running,
                &TaskStatus::Completed,
                None,
                None,
                Some("worker-other")
            )
            .await
            .unwrap()
        );
        assert!(limit().await.is_none());
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// Every way a box gives its account's slot back is reported to
    /// [`wake_waiting_boxes`]: its own end, a start that failed, the zombie
    /// reaper, a cancel once its quota is settled, and this worker's shutdown.
    #[tokio::test]
    async fn every_end_of_a_box_is_reported_for_the_boxes_waiting() {
        async fn finish(
            db: &DatabasePool,
            publisher: &StreamPubSub,
            task: &Task,
            status: TaskStatus,
            fence: Option<&str>,
        ) -> bool {
            complete_task_with_event(
                db,
                publisher,
                &task.task_id,
                task.env_id,
                task.stream_id,
                &task.function_name,
                &task.task_type,
                status,
                None,
                None,
                fence,
            )
            .await
        }

        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();
        let queue = retry_test_queue("box-room");
        let mut changes = BOX_ROOM.subscribe();
        // Other tests report their own boxes meanwhile.
        let mut reported = |task_id: Uuid| {
            let mut found = 0;
            loop {
                match changes.try_recv() {
                    Ok(changed) => found += usize::from(changed == task_id),
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {}
                    Err(_) => return found,
                }
            }
        };
        let insert = |task_type: &'static str, claimed: bool| {
            let db = &db;
            async move {
                let (_, mut task, _, _, _) = make_task_request_and_row();
                task.env_id = data.env_id;
                task.stream_id = data.stream_id;
                task.build_id = data.build_id;
                task.task_type = task_type.to_string();
                insert_test_task(db, &task).await;
                if claimed {
                    let reservation = hot::db::task::TaskQuotaReservation {
                        compute_units: 60,
                        duration_ms: 60_000,
                    };
                    let backoff = std::time::Duration::ZERO;
                    assert!(matches!(
                        claim_task_for_execution(
                            db,
                            &task.task_id,
                            "worker-a",
                            backoff,
                            reservation
                        )
                        .await
                        .unwrap(),
                        TaskClaim::Claimed
                    ));
                }
                task
            }
        };

        let task = insert("container", true).await;
        assert_eq!(reported(task.task_id), 0, "a first claim frees nothing");
        assert!(
            finish(
                &db,
                &publisher,
                &task,
                TaskStatus::Completed,
                Some("worker-a")
            )
            .await
        );
        assert_eq!(reported(task.task_id), 1, "its own end");

        let task = insert("container", false).await;
        assert!(finish(&db, &publisher, &task, TaskStatus::Failed, None).await);
        assert_eq!(reported(task.task_id), 1, "a start that failed");

        let task = insert("code", true).await;
        assert!(
            finish(
                &db,
                &publisher,
                &task,
                TaskStatus::Completed,
                Some("worker-a")
            )
            .await
        );
        assert_eq!(reported(task.task_id), 0, "code tasks take no box slot");

        let task = insert("container", true).await;
        sqlx::query("UPDATE task SET last_heartbeat_at = ? WHERE task_id = ?")
            .bind(chrono::Utc::now() - chrono::Duration::seconds(ZOMBIE_HEARTBEAT_STALE_SECS + 30))
            .bind(task.task_id)
            .execute(pool)
            .await
            .unwrap();
        let coordinator = shutdown::TaskShutdownCoordinator::new();
        reap_zombie_tasks(&db, &publisher, &queue, &coordinator, true).await;
        assert_eq!(reported(task.task_id), 1, "the zombie reaper");

        let task = insert("container", true).await;
        assert!(
            Task::cancel(&db, &task.task_id, &data.env_id)
                .await
                .unwrap()
        );
        assert_eq!(
            reported(task.task_id),
            0,
            "a cancelled box holds its slot until it is known to have stopped"
        );
        assert!(
            cancellation_quota::settle(
                &db,
                &task.task_id,
                "worker-a",
                cancellation_quota::Termination::Confirmed,
                None
            )
            .await
        );
        assert_eq!(reported(task.task_id), 1, "the settled cancel");

        let task = insert("container", true).await;
        let coordinator = shutdown::TaskShutdownCoordinator::with_drain_secs(1);
        assert!(coordinator.try_register_task(shutdown::ActiveTask {
            task_id: task.task_id,
            env_id: task.env_id,
            stream_id: task.stream_id,
            function_name: task.function_name.clone(),
            task_type: task.task_type.clone(),
            cancel_token: None,
            original_request: synthesize_task_request_from_row(&task),
        }));
        coordinator.initiate_shutdown(&db, &publisher, &queue).await;
        assert_eq!(reported(task.task_id), 1, "this worker's shutdown");
    }

    /// Of the boxes waiting for compute units, the oldest that fits what is left
    /// is woken, and the oldest of all as soon as it fits.
    #[tokio::test]
    async fn a_large_waiting_box_does_not_hold_back_a_small_one() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let units = |timeout_secs: u64| {
            let args = serde_json::json!({"size": "nano", "timeout_secs": timeout_secs});
            let limits = box_limits::BoxLimits::resolve_with_defaults(
                &hot::db::features::Features::default(),
                &args,
                &box_limits::BoxDefaults::default(),
            );
            (args, box_reservation(&limits))
        };
        // With a little over, for what the running box is charged as it ends.
        let budget = units(600).1.compute_units + units(60).1.compute_units;
        sqlx::query("UPDATE org SET features = ? WHERE org_id = ?")
            .bind(
                serde_json::json!({"runs_per_month": -1, "compute_units_budget": budget})
                    .to_string(),
            )
            .bind(data.org_id)
            .execute(pool)
            .await
            .unwrap();
        let mut tasks = Vec::new();
        for timeout_secs in [300, 600, 120, 60] {
            let (_, mut task, _, _, _) = make_task_request_and_row();
            task.env_id = data.env_id;
            task.build_id = data.build_id;
            task.task_type = "container".to_string();
            task.args = Some(units(timeout_secs).0);
            insert_test_task(&db, &task).await;
            Task::set_timing(&db, &task.task_id, &serde_json::json!({}))
                .await
                .unwrap();
            tasks.push(task.task_id);
        }
        let running = tasks[0];
        let with_room = || async {
            let waiting = Task::waiting_containers(&db, &running, 10).await.unwrap();
            let capacity = Task::container_capacity(&db, &data.env_id).await.unwrap();
            boxes_with_room(&capacity, &waiting, &box_limits::BoxDefaults::default())
        };
        assert!(matches!(
            claim_task_for_execution(
                &db,
                &running,
                "worker-test",
                std::time::Duration::ZERO,
                units(300).1
            )
            .await
            .unwrap(),
            TaskClaim::Claimed
        ));
        assert_eq!(with_room().await, tasks[2..], "the oldest needs it all");
        assert!(
            Task::complete(
                &db,
                &running,
                &TaskStatus::Completed,
                None,
                None,
                Some("worker-test")
            )
            .await
            .unwrap()
        );
        assert_eq!(with_room().await.first(), Some(&tasks[1]));
    }

    async fn redis_client_or_skip() -> Option<redis::Client> {
        let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1/".to_string());
        let client = redis::Client::open(url).unwrap();
        if client.get_multiplexed_async_connection().await.is_err() {
            eprintln!("skipping: Redis not available");
            return None;
        }
        Some(client)
    }

    /// An account's organizations share its limits, so their waiting boxes
    /// share its timed retries too.
    #[tokio::test]
    async fn waiting_boxes_of_an_accounts_organizations_take_turns() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE org SET org_type = 'organization', features = ? WHERE org_id = ?")
            .bind(r#"{"runs_per_month":-1,"box_concurrent_tasks":1,"compute_units_per_month":-1}"#)
            .bind(data.org_id)
            .execute(pool)
            .await
            .unwrap();
        let (child, child_env) = (Uuid::now_v7(), Uuid::now_v7());
        sqlx::query("INSERT INTO org (org_id,parent_org_id,name,slug,org_type,created_by_user_id) VALUES (?,?,'Child',?,'organization',?)")
            .bind(child).bind(data.org_id).bind(child.to_string()).bind(data.user_id).execute(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO env (env_id,org_id,name,created_by_user_id) VALUES (?,?,'development',?)",
        )
        .bind(child_env)
        .bind(child)
        .bind(data.user_id)
        .execute(pool)
        .await
        .unwrap();
        let reservation = hot::db::task::TaskQuotaReservation {
            compute_units: 60,
            duration_ms: 60_000,
        };
        let (_, mut running, _, _, _) = make_task_request_and_row();
        running.env_id = data.env_id;
        running.build_id = data.build_id;
        running.task_type = "container".to_string();
        insert_test_task(&db, &running).await;
        assert!(matches!(
            claim_task_for_execution(
                &db,
                &running.task_id,
                "worker-test",
                std::time::Duration::ZERO,
                reservation
            )
            .await
            .unwrap(),
            TaskClaim::Claimed
        ));
        // Nothing here reaches Redis.
        let queue: ProcessingQueue<TaskRequest> =
            ProcessingQueue::Redis(Box::new(hot::queue::streams::RedisStreamQueue::new(
                redis::Client::open("redis://127.0.0.1/").unwrap(),
                "test-box-turns".to_string(),
            )));
        let mut backoffs = Vec::new();
        for env_id in [data.env_id, child_env] {
            let task_id = Uuid::now_v7();
            let limit = box_account_limit(&db, &task_id, env_id, |_| reservation)
                .await
                .expect("the account is at its limit");
            let deferred =
                defer_at_account_limit(&db, &queue, &task_id, limit, None, &val!({})).await;
            backoffs.push(deferred.backoff().as_secs_f64().round());
        }
        assert_eq!(backoffs, [5.0, 6.0]);
    }

    /// While the account's usage counters are still on its last billing period,
    /// nothing says what it has room for. A box is woken all the same: its
    /// claim moves the counters. Needs `HOT_TEST_POSTGRES_URI`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_waiting_box_is_woken_in_a_new_billing_period() {
        let Some(client) = redis_client_or_skip().await else {
            return;
        };
        let Some((db, raw, ended)) = postgres_task("hot_task_new_period").await else {
            return;
        };
        sqlx::query("UPDATE hot.org SET features = $1")
            .bind(serde_json::json!({
                "runs_per_month": -1,
                "box_concurrent_tasks": 1,
                "compute_units_per_month": -1,
            }))
            .execute(&raw)
            .await
            .unwrap();
        let (_, mut task, _, _, _) = make_task_request_and_row();
        task.env_id = ended.env_id;
        task.stream_id = ended.stream_id;
        task.build_id = ended.build_id;
        task.task_type = "container".to_string();
        insert_test_task(&db, &task).await;
        Task::set_timing(&db, &task.task_id, &serde_json::json!({}))
            .await
            .unwrap();
        let queue_name = format!("test-box-period-{}", Uuid::now_v7());
        let queue: ProcessingQueue<TaskRequest> = ProcessingQueue::Redis(Box::new(
            hot::queue::streams::RedisStreamQueue::new(client.clone(), queue_name.clone()),
        ));
        queue
            .enqueue(synthesize_task_request_from_row(&task))
            .await
            .unwrap();
        let lease = queue.claim_blocking().await.unwrap().expect("claimed");
        let _ = lease
            .process(|_| async {
                Err::<(), Box<dyn std::error::Error + Send + Sync>>(Box::new(
                    QueueInfrastructureError::new("waits", BOX_WAIT_MAX)
                        .with_wake_key(task.task_id.to_string()),
                ))
            })
            .await;

        sqlx::query(
            "INSERT INTO hot.usage_task (env_id, org_id, period_start) \
             SELECT env_id, org_id, now() - interval '60 days' FROM hot.env WHERE env_id = $1 \
             ON CONFLICT (env_id) DO UPDATE SET period_start = excluded.period_start",
        )
        .bind(task.env_id)
        .execute(&raw)
        .await
        .unwrap();
        let capacity =
            || async { Task::container_capacity(&queue_scoped(&db), &task.env_id).await };
        assert!(capacity().await.is_err());

        let defaults = box_limits::BoxDefaults::default();
        wake_waiting_box(&db, &queue, &defaults, &ended.task_id).await;
        let woken = tokio::time::timeout(std::time::Duration::from_secs(2), queue.claim_blocking())
            .await
            .ok()
            .and_then(|claim| claim.unwrap());
        assert!(woken.is_some(), "the box still waits out its backoff");
        assert!(matches!(
            claim_task_for_execution(
                &db,
                &task.task_id,
                "worker-test",
                std::time::Duration::ZERO,
                hot::db::task::TaskQuotaReservation {
                    compute_units: 60,
                    duration_ms: 60_000,
                }
            )
            .await
            .unwrap(),
            TaskClaim::Claimed
        ));
        assert!(capacity().await.is_ok());

        let key = format!("{{{queue_name}}}");
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let _: redis::RedisResult<()> = redis::cmd("DEL")
            .arg(&key)
            .arg(format!("{key}:delayed"))
            .arg(format!("{key}:delayed:entries"))
            .arg(format!("{key}:delayed:wake:{}", task.task_id))
            .query_async(&mut conn)
            .await;
    }

    /// When a box ends, the account's longest waiting box comes back from its
    /// backoff, one per freed slot, and none while the account is at its limit.
    #[tokio::test]
    async fn a_freed_slot_wakes_the_longest_waiting_box() {
        let Some(client) = redis_client_or_skip().await else {
            return;
        };
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE org SET features = ? WHERE org_id = ?")
            .bind(r#"{"runs_per_month":-1,"box_concurrent_tasks":1,"compute_units_per_month":-1}"#)
            .bind(data.org_id)
            .execute(pool)
            .await
            .unwrap();
        let queue_name = format!("test-box-wake-{}", Uuid::now_v7());
        let queue: ProcessingQueue<TaskRequest> = ProcessingQueue::Redis(Box::new(
            hot::queue::streams::RedisStreamQueue::new(client.clone(), queue_name.clone()),
        ));
        let conf = val!({});
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let (_, mut task, _, _, _) = make_task_request_and_row();
            task.env_id = data.env_id;
            task.build_id = data.build_id;
            task.task_type = "container".to_string();
            insert_test_task(&db, &task).await;
            tasks.push(task.task_id);
        }
        let (running, first, second) = (tasks[0], tasks[1], tasks[2]);
        let reservation = hot::db::task::TaskQuotaReservation {
            compute_units: 60,
            duration_ms: 60_000,
        };
        assert!(matches!(
            claim_task_for_execution(
                &db,
                &running,
                "worker-test",
                std::time::Duration::ZERO,
                reservation
            )
            .await
            .unwrap(),
            TaskClaim::Claimed
        ));
        let claim_now = || async {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Some(lease) = queue.claim_blocking().await.unwrap() {
                        return lease;
                    }
                }
            })
            .await
            .expect("a message is due")
        };
        // The younger one is deferred first: the queue's order is not theirs.
        for task_id in [second, first] {
            let row = Task::get(&db, &task_id).await.unwrap();
            Task::set_timing(&db, &task_id, &serde_json::json!({}))
                .await
                .unwrap();
            queue
                .enqueue(synthesize_task_request_from_row(&row))
                .await
                .unwrap();
            let deferred = claim_now()
                .await
                .process(|_| async {
                    Err::<(), Box<dyn std::error::Error + Send + Sync>>(Box::new(
                        defer_at_account_limit(
                            &db,
                            &queue,
                            &task_id,
                            AccountLimit {
                                account: data.org_id,
                                reason: account_limit_deferral(&task_id, "test"),
                            },
                            None,
                            &conf,
                        )
                        .await,
                    ))
                })
                .await;
            assert!(is_account_limit_deferral(deferred.unwrap_err().as_ref()));
        }
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let key = format!("{{{queue_name}}}");
        let entries = |mut conn: redis::aio::MultiplexedConnection| {
            let mut xlen = redis::cmd("XLEN");
            xlen.arg(&key);
            async move { xlen.query_async::<i64>(&mut conn).await.unwrap() }
        };
        let before = entries(conn.clone()).await;
        reconcile_queued_tasks(&db, &queue, 0, 0).await;
        assert_eq!(
            entries(conn.clone()).await,
            before,
            "the reconciler adds no copy of a box whose message waits"
        );
        let defaults = box_limits::BoxDefaults::default();
        let wake = || wake_waiting_box(&db, &queue, &defaults, &running);
        let wakeable = |task_id: Uuid| {
            let queue = &queue;
            async move { queue.wake_deferred(&task_id.to_string()).await.unwrap() }
        };

        wake().await;
        assert!(
            Task::complete(
                &db,
                &running,
                &TaskStatus::Completed,
                None,
                None,
                Some("worker-test")
            )
            .await
            .unwrap()
        );
        let woken_at = std::time::Instant::now();
        wake().await;
        let lease = claim_now().await;
        assert!(woken_at.elapsed() < QUOTA_RETRY_MIN_BACKOFF);
        assert!(lease.timing().redelivered);
        let delivered = lease
            .process(|request: TaskRequest| async move {
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(request.task_id)
            })
            .await
            .unwrap();
        assert_eq!(delivered, Some(first.to_string()));
        assert!(!wakeable(first).await);
        assert!(
            wakeable(second).await,
            "the wake at the limit, and the one for the freed slot, left it waiting"
        );

        // Redis lost all it had of the second one.
        let _: () = redis::cmd("DEL")
            .arg(&key)
            .arg(format!("{key}:delayed:wake:{second}"))
            .query_async(&mut conn)
            .await
            .unwrap();
        reconcile_queued_tasks(&db, &queue, 0, 0).await;
        assert_eq!(entries(conn.clone()).await, 1, "it is enqueued again");

        let _: redis::RedisResult<()> = redis::cmd("DEL")
            .arg(&key)
            .arg(format!("{key}:delayed"))
            .arg(format!("{key}:delayed:entries"))
            .arg(format!("{key}:delayed:wake:{first}"))
            .query_async(&mut conn)
            .await;
    }

    #[tokio::test]
    async fn suspended_account_defers_task_claim_until_resumed() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let (_, mut task, _, _, _) = make_task_request_and_row();
        task.env_id = data.env_id;
        task.build_id = data.build_id;
        insert_test_task(&db, &task).await;
        let DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE org SET lifecycle_state = 'suspended' WHERE org_id = ?")
            .bind(data.org_id)
            .execute(pool)
            .await
            .unwrap();
        let result = claim_task_for_execution(
            &db,
            &task.task_id,
            "worker-test",
            std::time::Duration::ZERO,
            hot::db::task::TaskQuotaReservation {
                compute_units: 0,
                duration_ms: 1000,
            },
        )
        .await;
        assert!(matches!(result.unwrap(), TaskClaim::NotClaimable));
        assert_eq!(
            Task::get(&db, &task.task_id).await.unwrap().task_status_id,
            TaskStatus::Queued.as_id()
        );
        sqlx::query("UPDATE org SET lifecycle_state = 'active' WHERE org_id = ?")
            .bind(data.org_id)
            .execute(pool)
            .await
            .unwrap();
        assert!(matches!(
            claim_task_for_execution(
                &db,
                &task.task_id,
                "worker-test",
                std::time::Duration::ZERO,
                hot::db::task::TaskQuotaReservation {
                    compute_units: 0,
                    duration_ms: 1000
                }
            )
            .await
            .unwrap(),
            TaskClaim::Claimed
        ));
    }

    #[tokio::test]
    async fn cached_live_bytecode_requires_current_host_profile_scope() {
        let db = hot::db::test_db().await;
        let fixture = hot::db::insert_test_data(&db).await.unwrap();
        let directory = std::env::temp_dir().join(format!("hot-live-scope-{}", Uuid::new_v4()));
        let source = directory.join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("scope.hot"), "::scope ns\nvalue 1\n").unwrap();
        let cache = Arc::new(BytecodeCache::new(directory.join("cache")));
        let conf = val!({
            "set": {"profile": "selected"},
            "profile": {"selected": {
                "user": {"email": "local@hot.dev"}, "org": {"slug": "local"},
                "env": {"name": "development"}
            }},
            "project": {"test-project": {"src": {"paths": [source.to_string_lossy().to_string()]}}}
        });
        let build = Build::get_build(&db, &fixture.build_id).await.unwrap();
        let project = hot::db::Project::get_project(&db, &build.project_id)
            .await
            .unwrap();
        let lease = BUNDLE_EXTRACTIONS.lease(fixture.build_id);
        let slots = Arc::new(Semaphore::new(1));
        let (_, permit) = load_bytecode(
            &fixture.build_id,
            cache.clone(),
            Some(&db),
            Some(&conf),
            PreloadedBuild {
                build: &build,
                project: &project,
                org_id: fixture.org_id,
            },
            &lease,
            slots.clone().acquire_owned().await.unwrap(),
        )
        .await
        .unwrap();
        drop(permit);
        let src_paths = hot::project::get_project_src_paths(&conf, "test-project");
        let live_key =
            hot::project::calculate_live_build_cache_key(&conf, "test-project", &src_paths)
                .unwrap();
        assert!(cache.load(&live_key.cache_key).is_ok());
        assert!(
            cache.load(&fixture.build_id.to_string()).is_err(),
            "live builds must key on content hash, not build_id"
        );

        let sibling_env = Uuid::now_v7();
        Env::insert_env(
            &db,
            &sibling_env,
            &fixture.org_id,
            "sibling",
            &fixture.user_id,
        )
        .await
        .unwrap();
        let sibling_conf =
            conf.merge(&val!({"profile": {"selected": {"env": {"name": "sibling"}}}}));
        let result = load_bytecode(
            &fixture.build_id,
            cache.clone(),
            Some(&db),
            Some(&sibling_conf),
            PreloadedBuild {
                build: &build,
                project: &project,
                org_id: fixture.org_id,
            },
            &lease,
            slots.clone().acquire_owned().await.unwrap(),
        )
        .await;
        assert!(result.unwrap_err().contains("selected environment"));
        let result = load_bytecode(
            &fixture.build_id,
            cache,
            None,
            None,
            PreloadedBuild {
                build: &build,
                project: &project,
                org_id: fixture.org_id,
            },
            &lease,
            slots.acquire_owned().await.unwrap(),
        )
        .await;
        assert!(
            result.is_err(),
            "a warm cache cannot replace scope authorization"
        );
        drop(lease);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn live_build_shares_content_hash_cache_and_recompiles_on_edit() {
        let db = hot::db::test_db().await;
        let fixture = hot::db::insert_test_data(&db).await.unwrap();
        let directory = std::env::temp_dir().join(format!("hot-live-edit-{}", Uuid::new_v4()));
        let source = directory.join("src");
        std::fs::create_dir_all(&source).unwrap();
        let source_file = source.join("live.hot");
        std::fs::write(&source_file, "::live ns\nanswer fn () { \"v1\" }\n").unwrap();

        let cache = Arc::new(BytecodeCache::new(directory.join("cache")));
        let conf = val!({
            "set": {"profile": "selected"},
            "profile": {"selected": {
                "user": {"email": "local@hot.dev"}, "org": {"slug": "local"},
                "env": {"name": "development"}
            }},
            "project": {"test-project": {"src": {"paths": [source.to_string_lossy().to_string()]}}}
        });
        let src_paths = hot::project::get_project_src_paths(&conf, "test-project");

        // Warm the shared cache using the same helper and path `hot_worker` uses.
        let key_v1 =
            hot::project::calculate_live_build_cache_key(&conf, "test-project", &src_paths)
                .unwrap();
        hot::lang::engine::Engine::compile_to_cache(
            &src_paths,
            &cache,
            "test-project",
            Some(&key_v1.cache_key),
            Some(key_v1.file_hashes.clone()),
            Some(&conf),
        )
        .unwrap();
        let event_v1 = cache.load(&key_v1.cache_key).unwrap();

        // Task worker hits the event worker's exact warm entry without recompiling or evicting it.
        let build = Build::get_build(&db, &fixture.build_id).await.unwrap();
        let project = hot::db::Project::get_project(&db, &build.project_id)
            .await
            .unwrap();
        let lease = BUNDLE_EXTRACTIONS.lease(fixture.build_id);
        let slots = Arc::new(Semaphore::new(1));
        let (task_v1, permit) = load_bytecode(
            &fixture.build_id,
            cache.clone(),
            Some(&db),
            Some(&conf),
            PreloadedBuild {
                build: &build,
                project: &project,
                org_id: fixture.org_id,
            },
            &lease,
            slots.clone().acquire_owned().await.unwrap(),
        )
        .await
        .unwrap();
        drop(permit);
        assert!(
            Arc::ptr_eq(&event_v1, &task_v1),
            "task worker should reuse the warm event-worker cache entry without recompiling"
        );
        let event_after_task = cache.load(&key_v1.cache_key).unwrap();
        assert!(
            Arc::ptr_eq(&event_v1, &event_after_task),
            "task worker must not evict the event worker's cache entry"
        );

        let v1_result = hot::lang::engine::Engine::call_function_with_cached_bytecode(
            "::live/answer",
            &[],
            task_v1.clone(),
            Some(&conf),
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
        assert_eq!(v1_result, Val::from("v1"));

        // Edit the live source file in place: the mutable live build_id is unchanged,
        // so the very next task load must detect the new content hash and recompile.
        std::fs::write(&source_file, "::live ns\nanswer fn () { \"v2\" }\n").unwrap();
        let key_v2 =
            hot::project::calculate_live_build_cache_key(&conf, "test-project", &src_paths)
                .unwrap();
        assert_ne!(key_v1.cache_key, key_v2.cache_key);

        let (task_v2, permit) = load_bytecode(
            &fixture.build_id,
            cache.clone(),
            Some(&db),
            Some(&conf),
            PreloadedBuild {
                build: &build,
                project: &project,
                org_id: fixture.org_id,
            },
            &lease,
            slots.clone().acquire_owned().await.unwrap(),
        )
        .await
        .unwrap();
        drop(permit);
        drop(lease);
        assert!(!Arc::ptr_eq(&task_v1, &task_v2));

        let v2_result = hot::lang::engine::Engine::call_function_with_cached_bytecode(
            "::live/answer",
            &[],
            task_v2.clone(),
            Some(&conf),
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
        assert_eq!(v2_result, Val::from("v2"));

        // Event worker's next lookup sees the updated v2 cache entry without recompiling,
        // and the superseded v1 entry was cleaned up by scope generation replacement.
        let event_v2 = cache.load(&key_v2.cache_key).unwrap();
        assert!(Arc::ptr_eq(&task_v2, &event_v2));
        assert!(cache.load(&key_v1.cache_key).is_err());

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn live_build_key_calc_retries_once_then_falls_back_to_uncached_compile() {
        let db = hot::db::test_db().await;
        let fixture = hot::db::insert_test_data(&db).await.unwrap();
        let build = Build::get_build(&db, &fixture.build_id).await.unwrap();
        let project = hot::db::Project::get_project(&db, &build.project_id)
            .await
            .unwrap();
        let directory = std::env::temp_dir().join(format!("hot-live-retry-{}", Uuid::new_v4()));
        let source = directory.join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join("retry.hot"),
            "::retry ns\nanswer fn () { \"ok\" }\n",
        )
        .unwrap();
        let conf = val!({
            "project": {"test-project": {"src": {"paths": [source.to_string_lossy().to_string()]}}}
        });

        // 1. A transient failure on the first attempt retries once and caches normally.
        let retry_cache = BytecodeCache::new(directory.join("cache-retry"));
        let mut attempts = 0usize;
        let cached = load_bytecode_live_with(
            &fixture.build_id,
            &retry_cache,
            &build,
            &project,
            &conf,
            |c, name, paths| {
                attempts += 1;
                if attempts == 1 {
                    Err("transient vanished file".to_string())
                } else {
                    hot::project::calculate_live_build_cache_key(c, name, paths)
                }
            },
        )
        .unwrap();
        assert_eq!(attempts, 2);
        let src_paths = hot::project::get_project_src_paths(&conf, "test-project");
        let expected_key =
            hot::project::calculate_live_build_cache_key(&conf, "test-project", &src_paths)
                .unwrap();
        assert!(Arc::ptr_eq(
            &cached,
            &retry_cache.load(&expected_key.cache_key).unwrap()
        ));

        // 2. If both attempts fail, compile without caching instead of failing the task.
        let uncached_dir = directory.join("cache-uncached");
        let uncached_cache = BytecodeCache::new(uncached_dir.clone());
        let mut fail_attempts = 0usize;
        let compiled = load_bytecode_live_with(
            &fixture.build_id,
            &uncached_cache,
            &build,
            &project,
            &conf,
            |_, _, _| {
                fail_attempts += 1;
                Err("persistent hash error".to_string())
            },
        )
        .unwrap();
        assert_eq!(fail_attempts, 2);
        assert!(
            !uncached_dir.exists(),
            "uncached fallback must not write a cache entry"
        );
        let val = hot::lang::engine::Engine::call_function_with_cached_bytecode(
            "::retry/answer",
            &[],
            compiled,
            Some(&conf),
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
        assert_eq!(val, Val::from("ok"));

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn cached_bundle_bytecode_rehydrates_resources_without_host_dependencies() {
        use hot::lang::hot::resource;

        let db = hot::db::test_db().await;
        let fixture = hot::db::insert_test_data(&db).await.unwrap();
        let build_id = Uuid::now_v7();
        hot::db::Build::insert_build(
            &db,
            &build_id,
            &fixture.project_id,
            "bundle",
            0,
            hot::db::Build::BUILD_TYPE_BUNDLE,
            &fixture.user_id,
        )
        .await
        .unwrap();
        let build = Build::get_build(&db, &build_id).await.unwrap();
        let project = hot::db::Project::get_project(&db, &build.project_id)
            .await
            .unwrap();
        let directory = std::env::temp_dir().join(format!("hot-bundle-scope-{build_id}"));
        let source = directory.join("src");
        let resources = directory.join("resources");
        let host_dependency = directory.join("host-dependency");
        for path in [&source, &resources, &host_dependency] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(source.join("scope.hot"), "::bundled ns\nvalue fn () {1}\n").unwrap();
        std::fs::write(resources.join("own.txt"), "bundle resource").unwrap();
        std::fs::write(
            host_dependency.join("private.hot"),
            "::privatehost ns\nsecret fn () {41}\n",
        )
        .unwrap();
        let bundle = hot::bundle::create_bundle(
            "test-project",
            &[source.to_string_lossy().to_string()],
            &[],
            &[resources],
            false,
            &[],
        )
        .unwrap();
        let zip = hot::bundle::write_bundle_zip(&bundle, &directory).unwrap();
        let extract_dir = bundle_extract_dir(&build_id);
        hot::bundle::extract_bundle_to_dir(&zip, &extract_dir).unwrap();
        let conf = val!({"project": {"test-project": {"deps": {"host-private": {
            "local": host_dependency.to_string_lossy().to_string()
        }}}}});
        assert!(
            hot::project::get_resolved_project_dependencies(&conf, "test-project")
                .unwrap()
                .iter()
                .any(
                    |dependency| dependency.resolved_path.canonicalize().unwrap()
                        == host_dependency.canonicalize().unwrap()
                )
        );
        let cache = Arc::new(BytecodeCache::new(directory.join("cache")));
        let slots = Arc::new(Semaphore::new(1));
        let lease = BUNDLE_EXTRACTIONS.lease(build_id);
        let (compiled, permit) = load_bytecode(
            &build_id,
            cache.clone(),
            Some(&db),
            Some(&conf),
            PreloadedBuild {
                build: &build,
                project: &project,
                org_id: fixture.org_id,
            },
            &lease,
            slots.clone().acquire_owned().await.unwrap(),
        )
        .await
        .unwrap();
        drop(permit);
        assert!(
            compiled
                .function_mapping
                .keys()
                .all(|name| !name.contains("privatehost")),
            "deployed code must not compile the similarly named host project's dependencies"
        );

        // Model a process restart: bytecode remains warm but the in-memory
        // resource registry is gone. Removing sources proves no recompile occurs.
        resource::remove_build_registry(&build_id);
        std::fs::remove_dir_all(extract_dir.join("hot/src")).unwrap();
        let (_, permit) = load_bytecode(
            &build_id,
            cache.clone(),
            Some(&db),
            Some(&conf),
            PreloadedBuild {
                build: &build,
                project: &project,
                org_id: fixture.org_id,
            },
            &lease,
            slots.clone().acquire_owned().await.unwrap(),
        )
        .await
        .unwrap();
        drop(permit);
        let registry = resource::get_build_registry(&build_id).unwrap();
        assert_eq!(registry.entries.len(), 1);
        {
            let _guard = resource::ThreadRegistryGuard::install(registry);
            assert!(matches!(resource::load_str(&[Val::from("own.txt")]),
                hot::lang::hot::r#type::HotResult::Ok(Val::Str(value)) if value.as_ref() == "bundle resource"));
        }
        resource::remove_build_registry(&build_id);
        std::fs::write(extract_dir.join("manifest.hot"), "invalid @@ manifest").unwrap();
        let (_, permit) = load_bytecode(
            &build_id,
            cache.clone(),
            Some(&db),
            Some(&conf),
            PreloadedBuild {
                build: &build,
                project: &project,
                org_id: fixture.org_id,
            },
            &lease,
            slots.acquire_owned().await.unwrap(),
        )
        .await
        .unwrap();
        drop(permit);
        assert!(
            resource::get_build_registry(&build_id)
                .unwrap()
                .entries
                .is_empty()
        );
        assert!(cache.exists(&build_id.to_string()));
        drop(lease);
        forget_evicted_bundle(&cache, build_id);
        assert!(resource::get_build_registry(&build_id).is_none());
        assert!(!cache.exists(&build_id.to_string()));
        std::fs::remove_dir_all(extract_dir).unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn warm_bundle_fast_path_bypasses_extract_lock_and_respects_lease_and_eviction() {
        use hot::lang::hot::resource;

        let db = hot::db::test_db().await;
        let fixture = hot::db::insert_test_data(&db).await.unwrap();
        let build_id = Uuid::now_v7();
        hot::db::Build::insert_build(
            &db,
            &build_id,
            &fixture.project_id,
            "bundle",
            0,
            hot::db::Build::BUILD_TYPE_BUNDLE,
            &fixture.user_id,
        )
        .await
        .unwrap();
        let build = Build::get_build(&db, &build_id).await.unwrap();
        let project = hot::db::Project::get_project(&db, &build.project_id)
            .await
            .unwrap();

        let directory = std::env::temp_dir().join(format!("hot-bundle-fast-{build_id}"));
        let source = directory.join("src");
        let resources = directory.join("resources");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&resources).unwrap();
        std::fs::write(source.join("fast.hot"), "::fast ns\nvalue fn () { 42 }\n").unwrap();
        std::fs::write(resources.join("asset.txt"), "hello").unwrap();

        let bundle = hot::bundle::create_bundle(
            "test-project",
            &[source.to_string_lossy().to_string()],
            &[],
            &[resources],
            false,
            &[],
        )
        .unwrap();
        let zip = hot::bundle::write_bundle_zip(&bundle, &directory).unwrap();
        let extract_dir = bundle_extract_dir(&build_id);
        hot::bundle::extract_bundle_to_dir(&zip, &extract_dir).unwrap();

        let cache = Arc::new(BytecodeCache::new(directory.join("cache")));
        let conf = val!({});
        let slots = Arc::new(Semaphore::new(2));
        let lease = BUNDLE_EXTRACTIONS.lease(build_id);

        // Cold load compiles once and populates both the RAM cache and build registry.
        let (compiled, permit) = load_bytecode(
            &build_id,
            cache.clone(),
            Some(&db),
            Some(&conf),
            PreloadedBuild {
                build: &build,
                project: &project,
                org_id: fixture.org_id,
            },
            &lease,
            slots.clone().acquire_owned().await.unwrap(),
        )
        .await
        .unwrap();
        drop(permit);
        assert_eq!(
            resource::get_build_registry(&build_id)
                .unwrap()
                .entries
                .len(),
            1
        );
        assert!(
            !extract_dir.join(".hot/cache").exists(),
            "bundle compilation should write directly to primary cache without a duplicate bundle-local cache"
        );

        // 1. Warm fast path: hold the per-build single-flight lock, remove sources,
        // and corrupt manifest.hot (leaving the marker file present). If the fast
        // path works, load_bytecode completes immediately without blocking on
        // bundle_extract_lock and without re-parsing manifest.hot.
        std::fs::remove_dir_all(extract_dir.join("hot/src")).unwrap();
        let original_manifest = std::fs::read_to_string(extract_dir.join("manifest.hot")).unwrap();
        std::fs::write(extract_dir.join("manifest.hot"), "invalid @@ manifest").unwrap();
        let flight = bundle_extract_lock(build_id).await;
        let flight_guard = flight.lock().await;
        let (fast_loaded, permit) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            load_bytecode(
                &build_id,
                cache.clone(),
                Some(&db),
                Some(&conf),
                PreloadedBuild {
                    build: &build,
                    project: &project,
                    org_id: fixture.org_id,
                },
                &lease,
                slots.clone().acquire_owned().await.unwrap(),
            ),
        )
        .await
        .expect("warm fast path must not block on bundle_extract_lock")
        .unwrap();
        drop(permit);
        assert!(Arc::ptr_eq(&compiled, &fast_loaded));
        assert_eq!(
            resource::get_build_registry(&build_id)
                .unwrap()
                .entries
                .len(),
            1,
            "warm fast path must not re-parse manifest.hot"
        );

        // 2. Without a matching BundleLease, the fast path must not be taken.
        let wrong_lease = BUNDLE_EXTRACTIONS.lease(Uuid::now_v7());
        assert!(
            try_warm_bundle_fast_path(&build_id, &build_id.to_string(), &cache, &wrong_lease)
                .is_none()
        );
        drop(wrong_lease);
        drop(flight_guard);

        // 3. A second bundle build sharing the same project name (e.g. staging/prod
        // or another org) must not evict the first build's warm bytecode.
        let peer_build_id = Uuid::now_v7();
        hot::db::Build::insert_build(
            &db,
            &peer_build_id,
            &fixture.project_id,
            "bundle-peer",
            0,
            hot::db::Build::BUILD_TYPE_BUNDLE,
            &fixture.user_id,
        )
        .await
        .unwrap();
        let peer_build = Build::get_build(&db, &peer_build_id).await.unwrap();
        let peer_extract_dir = bundle_extract_dir(&peer_build_id);
        hot::bundle::extract_bundle_to_dir(&zip, &peer_extract_dir).unwrap();
        let peer_lease = BUNDLE_EXTRACTIONS.lease(peer_build_id);
        let (_, permit) = load_bytecode(
            &peer_build_id,
            cache.clone(),
            Some(&db),
            Some(&conf),
            PreloadedBuild {
                build: &peer_build,
                project: &project,
                org_id: fixture.org_id,
            },
            &peer_lease,
            slots.clone().acquire_owned().await.unwrap(),
        )
        .await
        .unwrap();
        drop(permit);
        assert!(
            try_warm_bundle_fast_path(&build_id, &build_id.to_string(), &cache, &lease)
                .is_some_and(|hit| Arc::ptr_eq(&hit, &compiled)),
            "compiling a second build with the same project name must not evict the first build from RAM"
        );
        assert!(
            cache.exists(&build_id.to_string()),
            "compiling a second build with the same project name must not delete the first build from disk"
        );
        drop(peer_lease);
        forget_evicted_bundle(&cache, peer_build_id);
        std::fs::remove_dir_all(&peer_extract_dir).unwrap();

        // 4. RAM LRU eviction (memory cleared, disk .bc.zst intact, registry intact):
        // fast path misses (never blocks async thread on disk read), single-flight
        // blocking loader reloads from disk without recompiling or re-parsing manifest.hot.
        cache.clear_memory();
        assert!(
            try_warm_bundle_fast_path(&build_id, &build_id.to_string(), &cache, &lease).is_none()
        );
        let (reloaded, permit) = load_bytecode(
            &build_id,
            cache.clone(),
            Some(&db),
            Some(&conf),
            PreloadedBuild {
                build: &build,
                project: &project,
                org_id: fixture.org_id,
            },
            &lease,
            slots.clone().acquire_owned().await.unwrap(),
        )
        .await
        .unwrap();
        drop(permit);
        assert_eq!(
            resource::get_build_registry(&build_id)
                .unwrap()
                .entries
                .len(),
            1,
            "disk reload with an intact extraction should reuse the existing resource registry"
        );
        assert!(
            try_warm_bundle_fast_path(&build_id, &build_id.to_string(), &cache, &lease)
                .is_some_and(|hit| Arc::ptr_eq(&hit, &reloaded)),
            "disk reload must repopulate the RAM cache for subsequent fast-path hits"
        );

        // 5. Cross-process eviction detection: if the extracted directory vanished
        // while this process had no leases (leaving stale registry + RAM entry),
        // the fast path must bail out instead of returning paths into a missing dir.
        std::fs::write(extract_dir.join("manifest.hot"), &original_manifest).unwrap();
        std::fs::remove_dir_all(&extract_dir).unwrap();
        assert!(
            try_warm_bundle_fast_path(&build_id, &build_id.to_string(), &cache, &lease).is_none(),
            "fast path must refuse stale in-memory state when extracted dir is missing"
        );

        drop(lease);
        forget_evicted_bundle(&cache, build_id);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn test_validate_task_request_accepts_matching_db_row() {
        let (request, task, env_id, stream_id, build_id) = make_task_request_and_row();

        assert!(
            validate_task_request_matches_db(&request, &task, env_id, stream_id, build_id).is_ok()
        );
    }

    #[tokio::test]
    async fn running_redelivery_withholds_ack_and_releases_inactive_owner() {
        let db = hot::db::test_db().await;
        let (_request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();
        Task::set_worker(&db, &task.task_id, "worker-a")
            .await
            .unwrap();
        let running = Task::get(&db, &task.task_id).await.unwrap();
        let coordinator = shutdown::TaskShutdownCoordinator::new();

        let err = task_message_should_execute(&db, &running, &coordinator, "worker-a", 10)
            .await
            .expect_err("a running task must keep its queue delivery pending");

        assert_eq!(err.backoff(), std::time::Duration::from_secs(5));
        let released = Task::get(&db, &task.task_id).await.unwrap();
        assert!(released.worker_id.is_none());
        assert!(
            Task::find_zombie_tasks(&db, 30)
                .await
                .unwrap()
                .iter()
                .any(|candidate| candidate.task_id == task.task_id)
        );
    }

    #[tokio::test]
    async fn running_redelivery_does_not_release_an_active_owner() {
        let db = hot::db::test_db().await;
        let (request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();
        Task::set_worker(&db, &task.task_id, "worker-a")
            .await
            .unwrap();
        let running = Task::get(&db, &task.task_id).await.unwrap();
        let coordinator = shutdown::TaskShutdownCoordinator::new();
        assert!(coordinator.try_register_task(shutdown::ActiveTask {
            task_id: task.task_id,
            env_id: task.env_id,
            stream_id: task.stream_id,
            function_name: task.function_name.clone(),
            task_type: task.task_type.clone(),
            cancel_token: None,
            original_request: request,
        }));

        task_message_should_execute(&db, &running, &coordinator, "worker-a", 10)
            .await
            .expect_err("an active running task must keep its queue delivery pending");

        let still_owned = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(still_owned.worker_id.as_deref(), Some("worker-a"));
    }

    #[tokio::test]
    async fn adopted_task_redelivery_does_not_release_ownership() {
        let db = hot::db::test_db().await;
        let (_request, task, _, _, _) = make_task_request_and_row();
        // Adoption registration reconstructs the original request from the DB
        // row, which requires the env row to exist.
        Env::insert_env(
            &db,
            &task.env_id,
            &Uuid::now_v7(),
            "test-env",
            &Uuid::now_v7(),
        )
        .await
        .unwrap();
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();
        Task::set_worker(&db, &task.task_id, "worker-a")
            .await
            .unwrap();
        let running = Task::get(&db, &task.task_id).await.unwrap();
        let coordinator = shutdown::TaskShutdownCoordinator::new();

        assert!(register_adopted_task(&coordinator, &db, &running).await);
        assert!(coordinator.is_task_active(&task.task_id));

        // The dead worker's un-ACKed queue message is XAUTOCLAIMed and
        // redelivered. The adopted task is registered, so the redelivery must
        // be withheld (deferred) instead of releasing ownership out from
        // under the live container.
        task_message_should_execute(&db, &running, &coordinator, "worker-a", 10)
            .await
            .expect_err("an adopted running task must keep its queue delivery pending");

        let still_owned = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(still_owned.worker_id.as_deref(), Some("worker-a"));

        // Duplicate adoption of an in-flight task is refused.
        assert!(!register_adopted_task(&coordinator, &db, &running).await);

        coordinator.unregister_task(&task.task_id);
        assert!(!coordinator.is_task_active(&task.task_id));
    }

    #[tokio::test]
    async fn adoption_registration_falls_back_when_request_reconstruction_fails() {
        let db = hot::db::test_db().await;
        let (_request, task, _, _, _) = make_task_request_and_row();
        // No env row: `task_request_from_db_row` fails on every attempt.
        // Refusing adoption here would leave a live container unmanaged and
        // double-run via the zombie reaper, so registration must fall back
        // to a request synthesized from the task row alone.
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();
        let running = Task::get(&db, &task.task_id).await.unwrap();
        let coordinator = shutdown::TaskShutdownCoordinator::new();

        assert!(register_adopted_task(&coordinator, &db, &running).await);
        assert!(coordinator.is_task_active(&task.task_id));

        // Refusal remains only for genuine duplicates.
        assert!(!register_adopted_task(&coordinator, &db, &running).await);
    }

    #[test]
    fn row_synthesized_request_carries_the_execution_identity() {
        let (_request, mut task, env_id, stream_id, build_id) = make_task_request_and_row();
        task.args = Some(serde_json::json!({"input": "ok"}));

        let request = synthesize_task_request_from_row(&task);

        assert_eq!(request.task_id, task.task_id.to_string());
        assert_eq!(request.function_name, task.function_name);
        assert_eq!(request.args, serde_json::json!({"input": "ok"}));
        assert_eq!(request.env_id, env_id.to_string());
        assert_eq!(request.stream_id, stream_id.to_string());
        assert_eq!(request.build_id, build_id.to_string());
        assert_eq!(request.timeout_ms, task.timeout_ms as u64);
        assert_eq!(request.task_type, task.task_type);
        // Enrichment is unavailable without DB lookups — explicitly absent,
        // not fabricated.
        assert_eq!(request.org_id, None);
        assert_eq!(request.project_id, None);
        assert_eq!(request.project_name, None);
    }

    #[tokio::test]
    async fn retry_with_backoff_returns_first_success_and_last_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = AtomicUsize::new(0);
        let result = retry_with_backoff(3, std::time::Duration::from_millis(1), || {
            let attempt = calls.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                if attempt < 3 {
                    Err(format!("transient {}", attempt))
                } else {
                    Ok(attempt)
                }
            }
        })
        .await;
        assert_eq!(result, Ok(3), "a late success within budget must win");
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        let calls = AtomicUsize::new(0);
        let result: Result<usize, String> =
            retry_with_backoff(3, std::time::Duration::from_millis(1), || {
                let attempt = calls.fetch_add(1, Ordering::SeqCst) + 1;
                async move { Err(format!("persistent {}", attempt)) }
            })
            .await;
        assert_eq!(result, Err("persistent 3".to_string()));
        assert_eq!(calls.load(Ordering::SeqCst), 3, "budget must be bounded");
    }

    #[tokio::test]
    async fn adopted_ownership_repair_stops_on_success_or_unownable_row() {
        let db = hot::db::test_db().await;

        // Running row: ownership lands and repair stops.
        let (_request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();
        assert!(try_adopt_task_ownership(&db, &task.task_id, "worker-b").await);
        let owned = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(owned.worker_id.as_deref(), Some("worker-b"));
        assert!(
            owned.last_heartbeat_at.is_some(),
            "ownership must refresh the heartbeat so the reaper backs off"
        );

        // Terminal row: unownable, so repair must stop (true) without
        // rewriting ownership.
        let (_request, done, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &done).await;
        Task::mark_running(&db, &done.task_id).await.unwrap();
        assert!(
            Task::complete(&db, &done.task_id, &TaskStatus::Completed, None, None, None)
                .await
                .unwrap()
        );
        assert!(try_adopt_task_ownership(&db, &done.task_id, "worker-b").await);
        assert_eq!(
            Task::get(&db, &done.task_id).await.unwrap().worker_id,
            None,
            "a terminal row must not be re-owned"
        );

        // Transport error: repair must report not-resolved so the caller
        // (adoption retry loop / monitor poll loop) keeps trying.
        let closed_db = hot::db::test_db().await;
        if let DatabasePool::Sqlite(pool) = &closed_db {
            pool.close().await;
        }
        assert!(!try_adopt_task_ownership(&closed_db, &task.task_id, "worker-b").await);
    }

    #[tokio::test]
    async fn preflight_load_acks_only_a_genuinely_missing_task_row() {
        let db = hot::db::test_db().await;

        // A provably missing row is the only safe ACK-and-skip outcome.
        assert!(
            load_task_for_execution(&db, &Uuid::now_v7(), 25)
                .await
                .unwrap()
                .is_none()
        );

        let (_request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        let loaded = load_task_for_execution(&db, &task.task_id, 25)
            .await
            .unwrap()
            .expect("an existing row must be loaded for execution");
        assert_eq!(loaded.task_id, task.task_id);
    }

    #[tokio::test]
    async fn preflight_load_defers_on_transport_error_instead_of_acking() {
        let closed_db = hot::db::test_db().await;
        if let DatabasePool::Sqlite(pool) = &closed_db {
            pool.close().await;
        }

        // Pool errors surface fast (well under DB_CALL_TIMEOUT); they must
        // defer the delivery for an infrastructure retry, never ACK it.
        let err = load_task_for_execution(&closed_db, &Uuid::now_v7(), 25)
            .await
            .expect_err("an unknown row state must defer the queue message");
        let infra = err
            .downcast_ref::<QueueInfrastructureError>()
            .expect("a database that does not answer defers the delivery");
        assert_eq!(infra.backoff(), std::time::Duration::from_millis(25));
    }

    #[tokio::test]
    async fn preflight_load_spends_the_retry_budget_on_a_row_that_cannot_be_read() {
        let db = hot::db::test_db().await;
        let DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db should use SQLite");
        };
        let (_request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        sqlx::query("UPDATE task SET timeout_ms = 'not a number' WHERE task_id = ?")
            .bind(task.task_id)
            .execute(pool)
            .await
            .unwrap();

        // The row fails to decode at every delivery: never ACKed, and never
        // deferred without a budget either.
        let err = load_task_for_execution(&db, &task.task_id, 25)
            .await
            .expect_err("a row that cannot be read is not loaded");
        assert!(
            err.downcast_ref::<QueueInfrastructureError>().is_none(),
            "a deterministic database error must spend the delivery's retry budget: {err}"
        );
        assert!(matches!(
            err.downcast_ref::<hot::db::TaskError>(),
            Some(hot::db::TaskError::Database(_))
        ));
    }

    #[test]
    fn only_a_database_that_does_not_answer_defers_a_delivery() {
        for error in [
            sqlx::Error::PoolTimedOut,
            sqlx::Error::PoolClosed,
            sqlx::Error::WorkerCrashed,
            sqlx::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
        ] {
            assert!(db::is_unavailable_error(&error), "{error}");
        }
        for error in [
            sqlx::Error::RowNotFound,
            sqlx::Error::ColumnNotFound("timeout_ms".into()),
            sqlx::Error::ColumnDecode {
                index: "timeout_ms".into(),
                source: "mismatched types".into(),
            },
            sqlx::Error::Decode("mismatched types".into()),
        ] {
            assert!(!db::is_unavailable_error(&error), "{error}");
        }
    }

    #[test]
    fn only_terminal_task_states_are_ack_eligible() {
        for status in [
            TaskStatus::Completed,
            TaskStatus::Failed,
            TaskStatus::Cancelled,
            TaskStatus::TimedOut,
        ] {
            assert!(task_status_is_terminal(status.as_id()));
        }
        assert!(!task_status_is_terminal(TaskStatus::Queued.as_id()));
        assert!(!task_status_is_terminal(TaskStatus::Running.as_id()));
        assert!(!task_status_is_terminal(i16::MAX));
    }

    #[tokio::test]
    async fn terminal_persistence_reports_success_and_database_failure() {
        let db = hot::db::test_db().await;
        let (_request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();

        assert!(
            persist_terminal_task(
                &db,
                &task.task_id,
                &TaskStatus::Completed,
                None,
                None,
                None,
                std::time::Duration::from_secs(1),
                2,
            )
            .await
        );
        assert_eq!(
            Task::get(&db, &task.task_id).await.unwrap().task_status_id,
            TaskStatus::Completed.as_id()
        );

        let (_request, cancelled_task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &cancelled_task).await;
        assert!(
            Task::cancel(&db, &cancelled_task.task_id, &cancelled_task.env_id)
                .await
                .unwrap()
        );
        assert!(
            !persist_terminal_task(
                &db,
                &cancelled_task.task_id,
                &TaskStatus::Failed,
                None,
                None,
                None,
                std::time::Duration::from_secs(1),
                2,
            )
            .await,
            "a cancellation that wins the race must suppress stale completion"
        );
        assert_eq!(
            Task::get(&db, &cancelled_task.task_id)
                .await
                .unwrap()
                .task_status_id,
            TaskStatus::Cancelled.as_id()
        );

        let closed_db = hot::db::test_db().await;
        if let DatabasePool::Sqlite(pool) = &closed_db {
            pool.close().await;
        }
        assert!(
            !persist_terminal_task(
                &closed_db,
                &Uuid::now_v7(),
                &TaskStatus::Failed,
                None,
                None,
                None,
                std::time::Duration::from_millis(20),
                2,
            )
            .await
        );
    }

    #[tokio::test]
    async fn same_status_write_by_another_actor_is_not_mistaken_for_ours() {
        let db = hot::db::test_db().await;
        let (_request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();
        assert!(
            Task::set_worker(&db, &task.task_id, "worker-a")
                .await
                .unwrap()
        );

        // The zombie reaper wins the terminal race with the SAME status but
        // its own payload. `Task::complete` never modifies `worker_id`, so
        // the row still carries worker-a's ownership — status and ownership
        // alone cannot identify the writer.
        let reaper_error =
            task_failure_json("Task interrupted by worker crash (zombie reaper)", None);
        assert!(
            Task::complete(
                &db,
                &task.task_id,
                &TaskStatus::Failed,
                Some(&reaper_error),
                None,
                None,
            )
            .await
            .unwrap()
        );

        let our_error = task_failure_json("Task execution error: boom", None);
        assert!(
            !persist_terminal_task(
                &db,
                &task.task_id,
                &TaskStatus::Failed,
                Some(&our_error),
                None,
                Some("worker-a"),
                std::time::Duration::from_secs(1),
                2,
            )
            .await,
            "a same-status write by another actor must not count as our own persisted write"
        );
        let row = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(
            row.result,
            Some(reaper_error),
            "the winner's payload must survive"
        );
    }

    #[tokio::test]
    async fn idempotent_replay_of_our_own_terminal_write_reports_persisted() {
        let db = hot::db::test_db().await;
        let (_request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();
        assert!(
            Task::set_worker(&db, &task.task_id, "worker-a")
                .await
                .unwrap()
        );

        // First attempt committed server-side but the client saw a timeout.
        let our_error = task_failure_json("Task timed out", None);
        assert!(
            Task::complete(
                &db,
                &task.task_id,
                &TaskStatus::TimedOut,
                Some(&our_error),
                None,
                Some("worker-a"),
            )
            .await
            .unwrap()
        );

        // The replay hits zero rows but the stored payload proves the earlier
        // write was ours, so the completion must still be reported durable.
        assert!(
            persist_terminal_task(
                &db,
                &task.task_id,
                &TaskStatus::TimedOut,
                Some(&our_error),
                None,
                Some("worker-a"),
                std::time::Duration::from_secs(1),
                2,
            )
            .await,
            "a replay of our own committed write must report persisted"
        );
    }

    #[test]
    fn json_equality_is_tolerant_of_number_variants_but_not_of_values() {
        // Postgres jsonb normalizes `1e16` to `10000000000000000`: the same
        // numeric value round-trips as a different serde_json Number variant.
        let ours = serde_json::json!({
            "$type": "::hot::task/Failure",
            "$val": {"msg": "boom", "elapsed": 1e16, "codes": [1e16, 2.5, 7]}
        });
        let stored = serde_json::json!({
            "$type": "::hot::task/Failure",
            "$val": {"msg": "boom", "elapsed": 10000000000000000u64, "codes": [10000000000000000u64, 2.5, 7]}
        });
        assert_ne!(ours, stored, "PartialEq is variant-sensitive (the bug)");
        assert!(json_numeric_tolerant_eq(&ours, &stored));
        assert!(json_numeric_tolerant_eq(&stored, &ours));

        // Negative integers across variants.
        assert!(json_numeric_tolerant_eq(
            &serde_json::json!(-4.0),
            &serde_json::json!(-4)
        ));

        // Same-variant integers beyond 2^53 must stay exact: the f64 path
        // would collapse adjacent values.
        assert!(!json_numeric_tolerant_eq(
            &serde_json::json!(u64::MAX),
            &serde_json::json!(u64::MAX - 1)
        ));

        // Genuinely different payloads must still differ.
        let other = serde_json::json!({
            "$type": "::hot::task/Failure",
            "$val": {"msg": "different", "elapsed": 1e16, "codes": [1e16, 2.5, 7]}
        });
        assert!(!json_numeric_tolerant_eq(&ours, &other));
        assert!(!json_numeric_tolerant_eq(
            &serde_json::json!({"a": 1}),
            &serde_json::json!({"a": 1, "b": 2})
        ));
        assert!(!json_numeric_tolerant_eq(
            &serde_json::json!([1, 2]),
            &serde_json::json!([1, 2, 3])
        ));
        assert!(!json_numeric_tolerant_eq(
            &serde_json::json!(1),
            &serde_json::json!("1")
        ));
    }

    #[tokio::test]
    async fn idempotent_replay_matches_despite_jsonb_number_normalization() {
        let db = hot::db::test_db().await;
        let (_request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();
        assert!(
            Task::set_worker(&db, &task.task_id, "worker-a")
                .await
                .unwrap()
        );

        // The earlier committed write stored the integer form (as Postgres
        // jsonb would after normalizing `1e16` text)...
        let stored_form = serde_json::json!({
            "$type": "::hot::task/Failure",
            "$val": {"msg": "boom", "elapsed_ns": 10000000000000000u64}
        });
        assert!(
            Task::complete(
                &db,
                &task.task_id,
                &TaskStatus::Failed,
                Some(&stored_form),
                None,
                Some("worker-a"),
            )
            .await
            .unwrap()
        );

        // ...while the in-memory payload we replay with holds the float
        // variant. The variant difference must not be mistaken for another
        // actor's write — that suppresses the real completion events.
        let our_form = serde_json::json!({
            "$type": "::hot::task/Failure",
            "$val": {"msg": "boom", "elapsed_ns": 1e16}
        });
        assert!(
            persist_terminal_task(
                &db,
                &task.task_id,
                &TaskStatus::Failed,
                Some(&our_form),
                None,
                Some("worker-a"),
                std::time::Duration::from_secs(1),
                2,
            )
            .await,
            "a replay differing only in JSON number variant must count as ours"
        );
    }

    /// The reaper (or any other actor) can fail the row while the VM still
    /// runs. The owner's late terminal write loses, but its run stays linked.
    #[tokio::test]
    async fn a_terminal_write_that_loses_still_links_the_owners_run() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let task_id = data.run_id;
        Task::insert(
            &db,
            &task_id,
            &data.env_id,
            &data.stream_id,
            &data.build_id,
            None,
            "::app/work",
            None,
            None,
            "code",
            60_000,
            Some(&data.user_id),
        )
        .await
        .unwrap();
        assert!(
            Task::claim_for_worker(&db, &task_id, "owner")
                .await
                .unwrap()
        );
        let reaped = task_failure_json("interrupted by worker crash", None);
        assert!(
            Task::complete(
                &db,
                &task_id,
                &TaskStatus::Failed,
                Some(&reaped),
                None,
                None
            )
            .await
            .unwrap()
        );
        let ours = serde_json::json!({"ok": true});
        for (worker, linked) in [("stale", false), ("owner", true)] {
            let (persisted, _) = persist_terminal_task_with_retry_and_finalize(
                &db,
                &task_id,
                &TaskStatus::Completed,
                Some(&ours),
                None,
                Some(worker),
                None,
                Some(&data.run_id),
                std::time::Duration::from_secs(1),
                2,
            )
            .await;
            assert!(!persisted, "the reaper's write stands");
            let row = Task::get(&db, &task_id).await.unwrap();
            assert_eq!(row.run_id, linked.then_some(data.run_id));
            assert_eq!(row.status(), Some(TaskStatus::Failed));
            assert_eq!(row.result.as_ref(), Some(&reaped));
        }
    }

    #[tokio::test]
    async fn cancelled_run_link_is_fenced_and_preserves_cancellation() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let task_id = data.run_id;
        Task::insert(
            &db,
            &task_id,
            &data.env_id,
            &data.stream_id,
            &data.build_id,
            None,
            "::app/work",
            None,
            None,
            "code",
            60_000,
            Some(&data.user_id),
        )
        .await
        .unwrap();
        assert!(
            Task::claim_for_worker(&db, &task_id, "owner")
                .await
                .unwrap()
        );
        assert!(Task::cancel(&db, &task_id, &data.env_id).await.unwrap());
        let cancellation = task_cancellation_json("cancelled", None);
        for (worker, expected) in [("stale", false), ("owner", true)] {
            let (persisted, _) = persist_terminal_task_with_retry_and_finalize(
                &db,
                &task_id,
                &TaskStatus::Cancelled,
                Some(&cancellation),
                None,
                Some(worker),
                None,
                Some(&data.run_id),
                std::time::Duration::from_secs(1),
                2,
            )
            .await;
            assert_eq!(persisted, expected);
            let row = Task::get(&db, &task_id).await.unwrap();
            assert_eq!(row.run_id, expected.then_some(data.run_id));
            assert_eq!(row.status(), Some(TaskStatus::Cancelled));
            assert!(row.result.is_none());
        }
    }

    #[tokio::test]
    async fn cooperative_cancel_persists_over_the_row_task_cancel_left_behind() {
        let db = hot::db::test_db().await;
        let (_request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();
        assert!(
            Task::set_worker(&db, &task.task_id, "worker-a")
                .await
                .unwrap()
        );

        // ::hot::task/cancel flips the row to Cancelled (result NULL) BEFORE
        // publishing the $cancel message, so the worker's cancel branch
        // always finds the row already Cancelled.
        assert!(
            Task::cancel(&db, &task.task_id, &task.env_id)
                .await
                .unwrap()
        );
        assert!(
            Task::get(&db, &task.task_id)
                .await
                .unwrap()
                .result
                .is_none()
        );

        // The worker's cancellation persist must report durable success:
        // Task::cancel publishes no completion events, so persisted=false
        // here would suppress task:complete / RunStop / task:cancelled for
        // every cooperative cancellation.
        let cancellation = task_cancellation_json("Task cancelled via $cancel message", None);
        assert!(
            persist_terminal_task(
                &db,
                &task.task_id,
                &TaskStatus::Cancelled,
                Some(&cancellation),
                None,
                Some("worker-a"),
                std::time::Duration::from_secs(1),
                2,
            )
            .await,
            "a pre-Cancelled row is idempotent success for the worker's cancellation write"
        );

        // End to end: complete_task_with_event must publish the completion.
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();
        let mut env_events = publisher.subscribe_env(task.env_id).await.unwrap();
        assert!(
            complete_task_with_event(
                &db,
                &publisher,
                &task.task_id,
                task.env_id,
                task.stream_id,
                &task.function_name,
                &task.task_type,
                TaskStatus::Cancelled,
                Some(&cancellation),
                None,
                Some("worker-a"),
            )
            .await,
            "cooperative cancellation must emit its completion events"
        );
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), env_events.next())
            .await
            .expect("a cooperative cancellation must publish task:complete")
            .expect("subscription should stay open");
        match event {
            EnvEvent::TaskComplete {
                task_id, status, ..
            } => {
                assert_eq!(task_id, task.task_id);
                assert_eq!(status, "cancelled");
            }
            other => panic!("expected TaskComplete, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn fenced_terminal_write_is_suppressed_after_ownership_loss() {
        let db = hot::db::test_db().await;
        let (_request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();
        assert!(
            Task::set_worker(&db, &task.task_id, "worker-a")
                .await
                .unwrap()
        );
        assert!(
            Task::release_worker(&db, &task.task_id, "worker-a")
                .await
                .unwrap()
        );

        let our_error = task_failure_json("Task timed out", None);
        assert!(
            !persist_terminal_task(
                &db,
                &task.task_id,
                &TaskStatus::TimedOut,
                Some(&our_error),
                None,
                Some("worker-a"),
                std::time::Duration::from_secs(1),
                2,
            )
            .await,
            "a fenced write must not land after ownership was released"
        );
        let row = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(row.task_status_id, TaskStatus::Running.as_id());
        assert_eq!(row.result, None);
    }

    /// A running task in its own database, with a connection that bypasses
    /// scopes. `None` without `HOT_TEST_POSTGRES_URI`.
    async fn postgres_task(prefix: &str) -> Option<(DatabasePool, sqlx::PgPool, Task)> {
        let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
            eprintln!("skipping: HOT_TEST_POSTGRES_URI not set");
            return None;
        };
        let admin = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&admin_uri)
            .await
            .unwrap();
        let name = format!("{prefix}_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .unwrap();
        let (server, _) = admin_uri.rsplit_once('/').unwrap();
        let uri = format!("{server}/{name}");
        let conf = hot::val!({"uri": uri.clone(), "rls": {"enforce": false}});
        hot::db::run_migrations(&conf).await.unwrap();
        let db = hot::db::create_db_pool(&conf).await.unwrap();
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let db = db.with_scope(DatabaseScope::Environment {
            org_id: data.org_id,
            env_id: data.env_id,
        });
        let (_, mut task, _, _, _) = make_task_request_and_row();
        task.env_id = data.env_id;
        task.stream_id = data.stream_id;
        task.build_id = data.build_id;
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();
        let raw = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&uri)
            .await
            .unwrap();
        Some((db, raw, task))
    }

    /// A large result takes the database longer to take in, however fast the
    /// host is, which must not leave the task for the reaper. Needs
    /// `HOT_TEST_POSTGRES_URI`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_large_result_gets_longer_to_store() {
        let Some((db, raw, task)) = postgres_task("hot_task_slow_result").await else {
            return;
        };
        for statement in [
            "CREATE FUNCTION hot.slow_tasks() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN PERFORM pg_sleep(7); RETURN NEW; END $$",
            "CREATE TRIGGER slow_tasks BEFORE UPDATE ON hot.task \
             FOR EACH ROW EXECUTE FUNCTION hot.slow_tasks()",
        ] {
            sqlx::query(statement).execute(&raw).await.unwrap();
        }
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();
        let result = serde_json::Value::Array(vec![serde_json::json!(0); 3_000_000]);

        assert!(
            complete_task_with_event(
                &db,
                &publisher,
                &task.task_id,
                task.env_id,
                task.stream_id,
                &task.function_name,
                "code",
                TaskStatus::Completed,
                Some(&result),
                None,
                None,
            )
            .await
        );

        let task = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(task.task_status_id, TaskStatus::Completed.as_id());
    }

    /// A value the database refuses must end the task with a failure that says
    /// so, not leave it for the reaper to report as a crash. Needs
    /// `HOT_TEST_POSTGRES_URI`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_result_too_large_to_store_fails_the_task_and_says_why() {
        let Some((db, _raw, task)) = postgres_task("hot_task_oversized").await else {
            return;
        };
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();
        // Past what `jsonb` can hold: about six times the space of its text.
        let result = serde_json::Value::Array(vec![serde_json::json!(0); 24_000_000]);

        assert!(
            complete_task_with_event(
                &db,
                &publisher,
                &task.task_id,
                task.env_id,
                task.stream_id,
                &task.function_name,
                "code",
                TaskStatus::Completed,
                Some(&result),
                None,
                None,
            )
            .await
        );

        let task = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(task.task_status_id, TaskStatus::Failed.as_id());
        let stored = task.result.unwrap().to_string();
        assert!(stored.contains("too large to store"), "{stored}");
    }

    /// A result that lost the race to end its task is released, and one that's
    /// in the row isn't, however its write was reported.
    #[tokio::test]
    async fn only_a_result_the_row_doesnt_hold_is_released() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let dir = std::env::temp_dir().join(format!("hot-task-result-{}", Uuid::now_v7()));
        let store = Arc::new(hot::blob::BlobStore::new(
            Arc::new(db.clone()),
            Arc::new(hot::file_storage::LocalFileStorage::new(dir.clone())),
            hot::blob::BlobConfig {
                mode: hot::blob::BlobMode::Service,
                ..Default::default()
            },
        ));
        let scope = hot::blob::BlobScope {
            org_id: data.org_id,
            env_id: Some(data.env_id),
            run_id: None,
        };
        let large = serde_json::json!("x".repeat(2 * 1024 * 1024));
        let active = || async {
            let DatabasePool::Sqlite(pool) = &db else {
                panic!("test_db should return SQLite");
            };
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM blob_ref WHERE source_kind = 'task_result' AND active = 1",
            )
            .fetch_one(pool)
            .await
            .unwrap()
        };
        let (_, mut task, _, _, _) = make_task_request_and_row();
        task.env_id = data.env_id;
        task.stream_id = data.stream_id;
        task.build_id = data.build_id;
        insert_test_task(&db, &task).await;
        let stored = store
            .spill_whole_if_large(
                large,
                scope,
                hot::blob::SpillSource::TaskResult,
                Some(&task.task_id.to_string()),
            )
            .await
            .unwrap();
        assert!(hot::blob::json_contains_blob_ref(&stored));
        assert!(
            Task::complete(
                &db,
                &task.task_id,
                &TaskStatus::Completed,
                Some(&stored),
                None,
                None
            )
            .await
            .unwrap()
        );

        release_unstored_task_result(
            &db,
            Some(&store),
            Some(data.org_id),
            data.env_id,
            &task.task_id,
            &stored,
        )
        .await;
        assert_eq!(active().await, 1, "the row holds it");

        let other = serde_json::json!({"other": true});
        let DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db should return SQLite");
        };
        sqlx::query("UPDATE task SET result = ? WHERE task_id = ?")
            .bind(other.to_string())
            .bind(task.task_id)
            .execute(pool)
            .await
            .unwrap();
        release_unstored_task_result(
            &db,
            Some(&store),
            Some(data.org_id),
            data.env_id,
            &task.task_id,
            &stored,
        )
        .await;
        assert_eq!(active().await, 0, "nothing holds it");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn task_arguments_in_blob_storage_that_cant_be_read_are_an_error() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let reference = hot::blob::BlobRefVal {
            id: Uuid::now_v7(),
            object_id: Uuid::now_v7(),
            hash_alg: hot::blob::HASH_ALG_BLAKE3.to_string(),
            hash: "missing".to_string(),
            size: 1,
            content_type: None,
            preview: None,
            encoding: hot::blob::ENCODING_JSON.to_string(),
        }
        .to_val();
        let read = read_task_value(&db, None, Some(data.org_id), data.env_id, reference).await;
        assert!(read.is_err());

        let plain = hot::val!({"id": 1});
        let read = read_task_value(&db, None, None, data.env_id, plain.clone()).await;
        assert_eq!(read.unwrap(), plain);
    }

    #[tokio::test]
    async fn container_failure_notifications_keep_full_output_in_task_row() {
        let db = hot::db::test_db().await;
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();
        let (_request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        let mut events = publisher.subscribe_env(task.env_id).await.unwrap();
        let stderr = format!("{}final diagnostic", "🙂".repeat(300_000));
        let failure = task_failure_json(
            "Container exited with code 1",
            Some(serde_json::json!({
                "exit-code": 1,
                "backend": "kata",
                "stdout": "x".repeat(1_000_000),
                "stderr": stderr,
                "duration-ms": 100,
            })),
        );
        assert!(
            complete_task_with_event(
                &db,
                &publisher,
                &task.task_id,
                task.env_id,
                task.stream_id,
                &task.function_name,
                "container",
                TaskStatus::Failed,
                Some(&failure),
                None,
                None,
            )
            .await
        );
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.next())
            .await
            .unwrap()
            .unwrap();
        let EnvEvent::TaskComplete {
            error: Some(error), ..
        } = event
        else {
            panic!("expected task failure event");
        };
        assert!(error.to_string().len() < 8192);
        assert!(error["$val"]["err"].get("stdout").is_none());
        assert!(
            error["$val"]["err"]["stderr"]
                .as_str()
                .unwrap()
                .ends_with("final diagnostic")
        );
        assert_eq!(
            error,
            task_notification_error(&failure).into_owned(),
            "alerts use the same summary"
        );
        assert_eq!(
            Task::get(&db, &task.task_id).await.unwrap().result,
            Some(failure)
        );
        let ordinary = task_failure_json("ordinary failure", None);
        assert!(matches!(
            task_notification_error(&ordinary),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn container_notifications_also_trim_output_without_an_exit_code() {
        let failure = task_failure_json(
            "Box timed out",
            Some(
                serde_json::json!({"backend":"kata","exit-code":null,"stdout":"x".repeat(100_000),"stderr":"e".repeat(10_000)}),
            ),
        );
        let notice = task_notification_error(&failure);
        assert!(notice.pointer("/$val/err/stdout").is_none());
        assert_eq!(
            notice
                .pointer("/$val/err/stderr")
                .unwrap()
                .as_str()
                .unwrap()
                .len(),
            4096
        );
    }

    #[tokio::test]
    async fn unpersisted_completion_returns_false_so_alerts_and_retries_are_suppressed() {
        let db = hot::db::test_db().await;
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();

        // Cancellation already won the terminal race: the failure completion
        // must report not-persisted, which is the callers' signal to skip
        // publish_task_alert and enqueue_committed_retry.
        let (_request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        assert!(
            Task::cancel(&db, &task.task_id, &task.env_id)
                .await
                .unwrap()
        );
        let error = task_failure_json("boom", None);
        assert!(
            !complete_task_with_event(
                &db,
                &publisher,
                &task.task_id,
                task.env_id,
                task.stream_id,
                &task.function_name,
                &task.task_type,
                TaskStatus::Failed,
                Some(&error),
                None,
                None,
            )
            .await,
            "a lost terminal race must tell callers to suppress alerts and retries"
        );
        assert_eq!(
            Task::get(&db, &task.task_id).await.unwrap().task_status_id,
            TaskStatus::Cancelled.as_id()
        );

        // Positive control: an owned running row persists and reports true.
        let (_request, owned, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &owned).await;
        Task::mark_running(&db, &owned.task_id).await.unwrap();
        assert!(
            Task::set_worker(&db, &owned.task_id, "worker-a")
                .await
                .unwrap()
        );
        assert!(
            complete_task_with_event(
                &db,
                &publisher,
                &owned.task_id,
                owned.env_id,
                owned.stream_id,
                &owned.function_name,
                &owned.task_type,
                TaskStatus::Failed,
                Some(&error),
                None,
                Some("worker-a"),
            )
            .await
        );
    }

    #[tokio::test]
    async fn reaper_skips_zombie_candidates_actively_managed_by_this_worker() {
        let db = hot::db::test_db().await;
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();
        let queue_name = format!("{{hot:task}}-reaper-skip-{}", Uuid::now_v7());
        let queue = ProcessingQueue::<TaskRequest>::new(
            QueueType::Memory,
            queue_name,
            None,
            Serialization::Json,
        )
        .unwrap();

        // Adopted-container shape: a running row whose heartbeat is a day
        // stale (ownership repair has not landed yet) but which this worker
        // actively manages in-process.
        let (request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();
        assert!(
            Task::set_worker(&db, &task.task_id, "dead-worker")
                .await
                .unwrap()
        );
        assert!(
            Task::release_worker(&db, &task.task_id, "dead-worker")
                .await
                .unwrap()
        );
        assert!(
            Task::find_zombie_tasks(&db, ZOMBIE_HEARTBEAT_STALE_SECS)
                .await
                .unwrap()
                .iter()
                .any(|candidate| candidate.task_id == task.task_id),
            "precondition: the stale running row must be a zombie candidate"
        );

        let coordinator = shutdown::TaskShutdownCoordinator::new();
        assert!(coordinator.try_register_task(shutdown::ActiveTask {
            task_id: task.task_id,
            env_id: task.env_id,
            stream_id: task.stream_id,
            function_name: task.function_name.clone(),
            task_type: task.task_type.clone(),
            cancel_token: None,
            original_request: request,
        }));

        reap_zombie_tasks(&db, &publisher, &queue, &coordinator, true).await;
        let row = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(
            row.task_status_id,
            TaskStatus::Running.as_id(),
            "a coordinator-active task must not be reaped even with a stale heartbeat"
        );

        coordinator.unregister_task(&task.task_id);
        reap_zombie_tasks(&db, &publisher, &queue, &coordinator, true).await;
        let row = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(
            row.task_status_id,
            TaskStatus::Failed.as_id(),
            "once unmanaged, the same stale row must be reaped"
        );
    }

    #[tokio::test]
    async fn reaper_fails_only_rows_past_the_stale_threshold() {
        let db = hot::db::test_db().await;
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();
        let queue = ProcessingQueue::<TaskRequest>::new(
            QueueType::Memory,
            format!("{{hot:task}}-reaper-threshold-{}", Uuid::now_v7()),
            None,
            Serialization::Json,
        )
        .unwrap();
        let coordinator = shutdown::TaskShutdownCoordinator::new();
        let hot::db::DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db should use SQLite");
        };

        // Another worker's task, last heard from `age` ago on today's date.
        let mut rows = Vec::new();
        for age in [
            // Two missed heartbeats: a live worker riding out a database stall.
            HEARTBEAT_INTERVAL * 2 + HEARTBEAT_CALL_TIMEOUT,
            std::time::Duration::from_secs(ZOMBIE_HEARTBEAT_STALE_SECS as u64 + 30),
        ] {
            let (_, task, _, _, _) = make_task_request_and_row();
            insert_test_task(&db, &task).await;
            assert!(
                Task::claim_for_worker(&db, &task.task_id, "other-worker")
                    .await
                    .unwrap()
            );
            sqlx::query("UPDATE task SET last_heartbeat_at = ? WHERE task_id = ?")
                .bind(chrono::Utc::now() - chrono::Duration::from_std(age).unwrap())
                .bind(task.task_id)
                .execute(pool)
                .await
                .unwrap();
            rows.push(task.task_id);
        }

        reap_zombie_tasks(&db, &publisher, &queue, &coordinator, true).await;
        assert_eq!(
            Task::get(&db, &rows[0]).await.unwrap().task_status_id,
            TaskStatus::Running.as_id(),
            "a worker that missed two heartbeats is not dead"
        );
        assert_eq!(
            Task::get(&db, &rows[1]).await.unwrap().task_status_id,
            TaskStatus::Failed.as_id(),
            "a same-day stale row past the threshold must be reaped"
        );
    }

    #[test]
    fn a_container_that_exited_unattended_is_billed_to_its_own_exit() {
        let secs = chrono::Duration::seconds;
        let now = chrono::Utc::now();
        let claimed_at = now - secs(3600);
        let (_, mut task, _, _, _) = make_task_request_and_row();
        task.start_time = Some(claimed_at);
        task.timeout_ms = 600_000;
        let billed = |task: &Task, from: Option<i64>, until: Option<i64>| {
            unattended_exit_duration_ms(
                task,
                from.map(|s| claimed_at + secs(s)),
                until.map(|s| claimed_at + secs(s)),
                now,
            )
        };

        // Started 5s after the claim, exited 30s later; the worker came back
        // an hour after the claim.
        assert_eq!(billed(&task, Some(5), Some(35)), Some(30_000));
        // No start on record: from the claim. A start before the claim is
        // not this claim's start.
        assert_eq!(billed(&task, None, Some(35)), Some(35_000));
        assert_eq!(billed(&task, Some(-50), Some(35)), Some(35_000));
        // No exit on record: until now, but never past the timeout. The
        // same cap applies to a container that overran with no one to stop it.
        assert_eq!(billed(&task, Some(5), None), Some(600_000));
        assert_eq!(billed(&task, Some(5), Some(1800)), Some(600_000));
        // Without a claim time the default computation stays in charge.
        task.start_time = None;
        assert_eq!(billed(&task, Some(5), Some(35)), None);
    }

    pub(crate) fn retry_test_queue(label: &str) -> ProcessingQueue<TaskRequest> {
        ProcessingQueue::<TaskRequest>::new(
            QueueType::Memory,
            format!("{{hot:task}}-{label}-{}", Uuid::now_v7()),
            None,
            Serialization::Json,
        )
        .unwrap()
    }

    /// A running task with a `retry` policy, as its request and row.
    async fn insert_running_task_with_retry(db: &DatabasePool) -> (TaskRequest, Task) {
        let (request, mut task, _, _, _) = make_task_request_and_row();
        task.options = Some(serde_json::json!({"retry": {"attempts": 2, "delay": 0}}));
        insert_test_task(db, &task).await;
        Task::mark_running(db, &task.task_id).await.unwrap();
        (request, task)
    }

    /// Fail `task` at a call site its `retry` policy covers.
    async fn fail_with_retry(db: &DatabasePool, publisher: &StreamPubSub, task: &Task) -> bool {
        complete_task_with_retry_and_event(
            db,
            publisher,
            &task.task_id,
            task.env_id,
            task.stream_id,
            &task.function_name,
            &task.task_type,
            TaskStatus::Failed,
            Some(&task_failure_json("boom", None)),
            None,
            None,
        )
        .await
    }

    #[tokio::test]
    async fn a_failure_commits_its_retry_before_anything_is_enqueued() {
        let db = hot::db::test_db().await;
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();
        let queue = retry_test_queue("retry-atomic");

        // The retry row is there as soon as the failure is, with the queue
        // still untouched.
        let (request, task) = insert_running_task_with_retry(&db).await;
        assert!(fail_with_retry(&db, &publisher, &task).await);
        let retry = Task::get_retry_child(&db, &task.task_id, &task.env_id)
            .await
            .unwrap()
            .expect("the retry is committed with the failure");
        assert_eq!(
            (retry.retry_attempt, retry.task_status_id),
            (1, TaskStatus::Queued.as_id())
        );
        assert_eq!(queue.len().await.unwrap(), 0);

        // A replay of the same terminal write is our own: no second retry.
        assert!(fail_with_retry(&db, &publisher, &task).await);
        assert_eq!(Task::get_count_by_env(&db, &task.env_id).await.unwrap(), 2);

        enqueue_committed_retry(&db, &queue, &task.task_id, &request).await;
        tokio::time::timeout(std::time::Duration::from_secs(2), queue.claim_blocking())
            .await
            .expect("the committed retry must be enqueued")
            .unwrap()
            .expect("memory queue claim should yield the enqueued retry");
    }

    #[tokio::test]
    async fn a_lost_terminal_race_commits_no_retry() {
        let db = hot::db::test_db().await;
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();
        let queue = retry_test_queue("retry-guard");

        // Cancellation won: the failure is not ours to write, or to retry.
        let (request, task) = insert_running_task_with_retry(&db).await;
        assert!(
            Task::cancel(&db, &task.task_id, &task.env_id)
                .await
                .unwrap()
        );
        assert!(!fail_with_retry(&db, &publisher, &task).await);
        // A caller that ignored the gate still finds nothing to enqueue.
        enqueue_committed_retry(&db, &queue, &task.task_id, &request).await;
        assert_eq!(
            Task::get_count_by_env(&db, &task.env_id).await.unwrap(),
            1,
            "a cancelled row must not get a retry task"
        );

        // A failure at a call site the policy does not cover gets none either.
        let (request, task) = insert_running_task_with_retry(&db).await;
        assert!(
            complete_task_with_event(
                &db,
                &publisher,
                &task.task_id,
                task.env_id,
                task.stream_id,
                &task.function_name,
                &task.task_type,
                TaskStatus::Failed,
                Some(&task_failure_json("boom", None)),
                None,
                None,
            )
            .await
        );
        enqueue_committed_retry(&db, &queue, &task.task_id, &request).await;
        assert_eq!(Task::get_count_by_env(&db, &task.env_id).await.unwrap(), 1);

        // Retries spent: the last attempt's failure stands alone.
        let (_, mut spent, _, _, _) = make_task_request_and_row();
        spent.options = Some(serde_json::json!({"retry": 2}));
        spent.retry_attempt = 2;
        insert_test_task(&db, &spent).await;
        let hot::db::DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db should use SQLite");
        };
        sqlx::query("UPDATE task SET retry_attempt = 2 WHERE task_id = ?")
            .bind(spent.task_id)
            .execute(pool)
            .await
            .unwrap();
        Task::mark_running(&db, &spent.task_id).await.unwrap();
        assert!(fail_with_retry(&db, &publisher, &spent).await);
        assert_eq!(Task::get_count_by_env(&db, &spent.env_id).await.unwrap(), 1);

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(queue.len().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_retry_that_was_already_delivered_is_not_enqueued_again() {
        let db = hot::db::test_db().await;
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();
        let queue = retry_test_queue("retry-delivered");

        // The reconciler got to the committed retry first and a worker
        // claimed it.
        let (request, task) = insert_running_task_with_retry(&db).await;
        assert!(fail_with_retry(&db, &publisher, &task).await);
        let retry = Task::get_retry_child(&db, &task.task_id, &task.env_id)
            .await
            .unwrap()
            .unwrap();
        assert!(Task::mark_running(&db, &retry.task_id).await.unwrap());

        enqueue_committed_retry(&db, &queue, &task.task_id, &request).await;
        let row = Task::get(&db, &task.task_id).await.unwrap();
        enqueue_committed_zombie_retry(&db, &row, &queue).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(queue.len().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_second_writer_of_the_same_failure_does_not_enqueue_its_retry_again() {
        let db = hot::db::test_db().await;
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();
        let queue = retry_test_queue("retry-once");

        // The first writer commits the failure with its retry, and enqueues it.
        let (request, task) = insert_running_task_with_retry(&db).await;
        assert!(fail_with_retry(&db, &publisher, &task).await);
        enqueue_committed_retry(&db, &queue, &task.task_id, &request).await;
        let _enqueued =
            tokio::time::timeout(std::time::Duration::from_secs(2), queue.claim_blocking())
                .await
                .expect("the committed retry must be enqueued")
                .unwrap()
                .expect("memory queue claim should yield the enqueued retry");

        // A second unfenced writer with the same payload finds the failure in
        // place. Its write counts as persisted, but the retry row is not the
        // one it would have inserted, so it is not its to enqueue.
        assert!(fail_with_retry(&db, &publisher, &task).await);
        enqueue_committed_retry(&db, &queue, &task.task_id, &request).await;
        assert!(fail_with_retry(&db, &publisher, &task).await);
        let row = Task::get(&db, &task.task_id).await.unwrap();
        enqueue_committed_zombie_retry(&db, &row, &queue).await;
        let again = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            queue.claim_blocking(),
        )
        .await;
        assert!(
            !matches!(again, Ok(Ok(Some(_)))),
            "the retry must be enqueued once"
        );
        assert_eq!(Task::get_count_by_env(&db, &task.env_id).await.unwrap(), 2);
        assert!(take_minted_retry_ids(&task.task_id).is_empty());

        // An id whose write did not apply is forgotten with it.
        let (_, cancelled) = insert_running_task_with_retry(&db).await;
        assert!(
            Task::cancel(&db, &cancelled.task_id, &cancelled.env_id)
                .await
                .unwrap()
        );
        assert!(!fail_with_retry(&db, &publisher, &cancelled).await);
        assert!(take_minted_retry_ids(&cancelled.task_id).is_empty());
    }

    #[tokio::test]
    async fn reaper_spares_a_task_whose_adoption_is_deferred() {
        let db = hot::db::test_db().await;
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();
        let queue = retry_test_queue("deferred-adoption");
        let coordinator = shutdown::TaskShutdownCoordinator::new();
        let hot::db::DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db should use SQLite");
        };

        // A dead worker's task, long past the stale threshold, whose
        // container this worker found running but could not adopt yet.
        let (_, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        assert!(
            Task::claim_for_worker(&db, &task.task_id, "other-worker")
                .await
                .unwrap()
        );
        sqlx::query("UPDATE task SET last_heartbeat_at = ? WHERE task_id = ?")
            .bind(chrono::Utc::now() - chrono::Duration::seconds(ZOMBIE_HEARTBEAT_STALE_SECS + 30))
            .bind(task.task_id)
            .execute(pool)
            .await
            .unwrap();
        coordinator.defer_adoption(task.task_id);
        assert!(coordinator.is_task_active(&task.task_id));

        reap_zombie_tasks(&db, &publisher, &queue, &coordinator, true).await;
        assert_eq!(
            Task::get(&db, &task.task_id).await.unwrap().task_status_id,
            TaskStatus::Running.as_id(),
            "a container waiting to be adopted here must not get a second run"
        );

        // Adoption given up, and the container stopped: the reaper's now.
        coordinator.finish_deferred_adoption(&task.task_id);
        assert!(!coordinator.is_task_active(&task.task_id));
        reap_zombie_tasks(&db, &publisher, &queue, &coordinator, true).await;
        assert_eq!(
            Task::get(&db, &task.task_id).await.unwrap().task_status_id,
            TaskStatus::Failed.as_id()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn deferred_adoptions_are_retried_and_stopped_when_out_of_time() {
        use std::sync::Mutex as StdMutex;

        let coordinator = shutdown::TaskShutdownCoordinator::new();
        let (adoptable, unreadable) = (Uuid::now_v7(), Uuid::now_v7());
        for task_id in [adoptable, unreadable] {
            coordinator.defer_adoption(task_id);
        }
        let attempts = StdMutex::new(HashMap::<Uuid, usize>::new());
        let stopped = StdMutex::new(Vec::new());
        let (held, tried, abandoned) = (&coordinator, &attempts, &stopped);

        drive_deferred_adoptions(
            &coordinator,
            vec![
                (adoptable, "container-a".to_string()),
                (unreadable, "container-b".to_string()),
            ],
            std::time::Duration::from_millis(5),
            std::time::Duration::from_millis(40),
            |task_id: Uuid, _container_id: String| async move {
                // Held as active for as long as its adoption is still tried.
                assert!(held.is_task_active(&task_id));
                let mut attempts = tried.lock().unwrap();
                let attempt = attempts.entry(task_id).or_default();
                *attempt += 1;
                // The database answers for one task on the second attempt,
                // and never for the other.
                task_id == unreadable || *attempt < 2
            },
            |task_id: Uuid, container_id: String| async move {
                abandoned.lock().unwrap().push((task_id, container_id));
            },
        )
        .await;

        let attempts = attempts.into_inner().unwrap();
        assert_eq!(attempts[&adoptable], 2, "an adoption that settled is done");
        assert!(attempts[&unreadable] > 2);
        assert_eq!(
            stopped.into_inner().unwrap(),
            vec![(unreadable, "container-b".to_string())],
            "only a container that ran out of time is stopped"
        );
        for task_id in [adoptable, unreadable] {
            assert!(!coordinator.is_task_active(&task_id));
        }
    }

    #[tokio::test]
    async fn reaper_commits_a_zombies_retry_with_its_failure() {
        let db = hot::db::test_db().await;
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();
        let queue = retry_test_queue("zombie-retry");
        let coordinator = shutdown::TaskShutdownCoordinator::new();
        let hot::db::DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db should use SQLite");
        };

        // Two tasks of a dead worker with a `retry` policy: one past the
        // stale threshold, one that only missed a heartbeat.
        let mut rows = Vec::new();
        for age_secs in [ZOMBIE_HEARTBEAT_STALE_SECS + 30, 1] {
            let (_, mut task, _, _, _) = make_task_request_and_row();
            task.options = Some(serde_json::json!({"retry": {"attempts": 2, "delay": 0}}));
            insert_test_task(&db, &task).await;
            assert!(
                Task::claim_for_worker(&db, &task.task_id, "dead-worker")
                    .await
                    .unwrap()
            );
            sqlx::query("UPDATE task SET last_heartbeat_at = ? WHERE task_id = ?")
                .bind(chrono::Utc::now() - chrono::Duration::seconds(age_secs))
                .bind(task.task_id)
                .execute(pool)
                .await
                .unwrap();
            rows.push(task);
        }

        reap_zombie_tasks(&db, &publisher, &queue, &coordinator, true).await;

        let reaped = Task::get(&db, &rows[0].task_id).await.unwrap();
        assert_eq!(reaped.task_status_id, TaskStatus::Failed.as_id());
        let retry = Task::get_retry_child(&db, &reaped.task_id, &reaped.env_id)
            .await
            .unwrap()
            .expect("the zombie's retry is committed with its failure");
        assert_eq!(retry.retry_attempt, 1);
        tokio::time::timeout(std::time::Duration::from_secs(2), queue.claim_blocking())
            .await
            .expect("the zombie's retry must be enqueued")
            .unwrap()
            .expect("memory queue claim should yield the enqueued retry");

        // The live task keeps its row and gets no retry.
        let live = Task::get(&db, &rows[1].task_id).await.unwrap();
        assert_eq!(live.task_status_id, TaskStatus::Running.as_id());
        assert!(
            Task::get_retry_child(&db, &live.task_id, &live.env_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// Each attempt of a real task reads the attempt it is and the retry
    /// policy of its `retry` option through `info()`. The task always fails,
    /// so the worker's own retry decision produces every attempt, and each
    /// failure keeps what that attempt read.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_run_info_counts_attempts_and_names_the_retry_option() {
        let db = Arc::new(hot::db::test_db().await);
        let fixture = hot::db::insert_test_data(&db).await.unwrap();
        let build_id = Uuid::now_v7();
        Build::insert_build(
            &db,
            &build_id,
            &fixture.project_id,
            "task-retry-info",
            0,
            Build::BUILD_TYPE_BUNDLE,
            &fixture.user_id,
        )
        .await
        .unwrap();
        let directory = std::env::temp_dir().join(format!("hot-task-retry-info-{build_id}"));
        let source = directory.join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join("task_retry_info.hot"),
            r#"::task-retry-info ns

flaky fn (args: Any): Map {
    run info().run
    fail("again", {attempt: run.retry-attempt, max: run.max-retries, delay: run.retry-delay})
}
"#,
        )
        .unwrap();
        let bundle = hot::bundle::create_bundle(
            "test-project",
            &[source.to_string_lossy().to_string()],
            &[],
            &[],
            false,
            &[],
        )
        .unwrap();
        let zip = hot::bundle::write_bundle_zip(&bundle, &directory).unwrap();
        let extract_dir = bundle_extract_dir(&build_id);
        hot::bundle::extract_bundle_to_dir(&zip, &extract_dir).unwrap();

        let queue = Arc::new(
            ProcessingQueue::<TaskRequest>::new(
                QueueType::Memory,
                format!("{{hot:task}}-retry-info-{build_id}"),
                None,
                Serialization::Json,
            )
            .unwrap(),
        );
        let publisher = Arc::new(
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap(),
        );
        let cache = Arc::new(BytecodeCache::new(directory.join("cache")));
        let boxes = Arc::new(BoxRuntime::pending(executor::Backend::Docker));

        // One delivery of the task, as the worker's queue loop makes it.
        let execution_services =
            Arc::new(TaskExecutionServices::new(Arc::clone(&db), &val!({})).await);
        let deliver = |task: Task| {
            let (db, queue, publisher, cache, boxes, execution_services) = (
                Arc::clone(&db),
                Arc::clone(&queue),
                Arc::clone(&publisher),
                Arc::clone(&cache),
                Arc::clone(&boxes),
                Arc::clone(&execution_services),
            );
            let volumes = Arc::new(directory.join("volumes"));
            async move {
                process_task(
                    synthesize_task_request_from_row(&task),
                    db,
                    queue,
                    publisher,
                    cache,
                    Arc::new(hot::run_slots::RunSlots::new(1)),
                    Arc::new(Semaphore::new(1)),
                    Arc::new(Semaphore::new(1)),
                    resource_budget::ResourceBudget::new(1024, 1024),
                    val!({}),
                    None,
                    boxes,
                    volumes,
                    Arc::new(box_limits::BoxDefaults::default()),
                    Arc::new(Mutex::new(HashMap::new())),
                    execution_services,
                    Arc::new(shutdown::TaskShutdownCoordinator::new()),
                    Arc::new(task_lease::NoopTaskLease),
                    QueueLeaseTiming {
                        claimed_at: chrono::Utc::now(),
                        enqueued_at: None,
                        queue_wait: std::time::Duration::ZERO,
                        redelivered: false,
                        buffered: None,
                    },
                    "worker-a".to_string(),
                )
                .await
                .unwrap();
            }
        };

        // Run a task and each retry the worker creates for it. Retries are
        // delivered from their rows, without waiting out the delayed enqueue.
        let attempts = |options: Option<serde_json::Value>| {
            let db = Arc::clone(&db);
            let deliver = &deliver;
            let fixture = &fixture;
            async move {
                let stream_id = Uuid::now_v7();
                let task_id = Uuid::now_v7();
                Task::insert(
                    &db,
                    &task_id,
                    &fixture.env_id,
                    &stream_id,
                    &build_id,
                    None,
                    "::task-retry-info/flaky",
                    None,
                    options.as_ref(),
                    "code",
                    60_000,
                    Some(&fixture.user_id),
                )
                .await
                .unwrap();
                let mut readings = Vec::new();
                let mut next = Some(Task::get(&db, &task_id).await.unwrap());
                while let Some(task) = next {
                    let attempt = task.task_id;
                    deliver(task).await;
                    let ran = Task::get(&db, &attempt).await.unwrap();
                    assert_eq!(ran.status, "failed", "{:?}", ran.result);
                    readings.push(ran.result.unwrap()["$val"]["err"].clone());
                    next = Task::get_by_stream(&db, &stream_id, &fixture.env_id, None)
                        .await
                        .unwrap()
                        .into_iter()
                        .find(|task| task.parent_task_id == Some(attempt));
                }
                readings
            }
        };

        let reading = |attempt: i64, max: i64, delay: i64| serde_json::json!({"attempt": attempt, "max": max, "delay": delay});
        assert_eq!(
            attempts(Some(serde_json::json!({"retry": 2}))).await,
            [
                reading(0, 2, 1000),
                reading(1, 2, 1000),
                reading(2, 2, 1000)
            ],
            "the simple form, with its default delay"
        );
        assert_eq!(
            attempts(Some(
                serde_json::json!({"retry": {"attempts": 1, "delay": 5000}})
            ))
            .await,
            [reading(0, 1, 5000), reading(1, 1, 5000)],
            "the full form"
        );
        assert_eq!(
            attempts(None).await,
            [reading(0, 0, 0)],
            "a task with no `retry`"
        );
        assert_eq!(
            attempts(Some(
                serde_json::json!({"retry": {"attempts": 0, "delay": 5000}})
            ))
            .await,
            [reading(0, 0, 0)],
            "a `retry` that makes no retries has no delay"
        );

        std::fs::remove_dir_all(extract_dir).unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn container_setup_timeout_honors_user_retry_budget() {
        let db = hot::db::test_db().await;
        let publisher =
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap();
        let queue_name = format!("{{hot:task}}-setup-timeout-retry-{}", Uuid::now_v7());
        let queue = ProcessingQueue::<TaskRequest>::new(
            QueueType::Memory,
            queue_name,
            None,
            Serialization::Json,
        )
        .unwrap();

        // With retry budget: a timeout during SETUP (e.g. bundle mounts) is a
        // terminal failure of this attempt and must spawn exactly one retry
        // row, the same as a timeout one await later in the runtime arms.
        let (request, mut task, _, _, _) = make_task_request_and_row();
        task.options = Some(serde_json::json!({"retry": {"attempts": 2, "delay": 0}}));
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();
        assert!(
            Task::set_worker(&db, &task.task_id, "worker-a")
                .await
                .unwrap()
        );
        finish_container_setup_timeout(
            &db,
            &publisher,
            &queue,
            &request,
            &task.task_id,
            task.env_id,
            task.stream_id,
            None,
            &task.function_name,
            &task.task_type,
            "worker-a",
            "bundle mount preparation",
            None,
            None,
            (),
        )
        .await;
        let row = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(
            row.task_status_id,
            TaskStatus::TimedOut.as_id(),
            "the fenced TimedOut write must persist before any retry"
        );
        assert_eq!(
            Task::get_count_by_env(&db, &task.env_id).await.unwrap(),
            2,
            "a setup timeout with retry budget must insert exactly one retry row"
        );

        // Without budget: terminal TimedOut only, no retry row.
        let (request, no_budget, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &no_budget).await;
        Task::mark_running(&db, &no_budget.task_id).await.unwrap();
        assert!(
            Task::set_worker(&db, &no_budget.task_id, "worker-a")
                .await
                .unwrap()
        );
        finish_container_setup_timeout(
            &db,
            &publisher,
            &queue,
            &request,
            &no_budget.task_id,
            no_budget.env_id,
            no_budget.stream_id,
            None,
            &no_budget.function_name,
            &no_budget.task_type,
            "worker-a",
            "file-server setup",
            None,
            None,
            (),
        )
        .await;
        assert_eq!(
            Task::get_count_by_env(&db, &no_budget.env_id)
                .await
                .unwrap(),
            1,
            "a setup timeout without retry budget must not spawn retries"
        );
    }

    #[test]
    fn container_billing_measures_execution_window_not_setup_gap() {
        // A task that spent ~5s in worker-side setup (bundle download and
        // extract, file-server start) before dispatching a ~0.5s workload:
        // the billing clock must anchor at dispatch, not at claim.
        let now = std::time::Instant::now();
        let claimed_at = now
            .checked_sub(std::time::Duration::from_millis(5_500))
            .expect("monotonic clock is past process start");
        let execution_start = now
            .checked_sub(std::time::Duration::from_millis(500))
            .expect("monotonic clock is past process start");

        let billed = billable_execution_ms(execution_start);
        assert!(
            billed >= 500,
            "the workload window itself must be billed (got {billed})"
        );
        assert!(
            billed < 5_000,
            "worker-side setup before dispatch must not be billed as user compute (got {billed})"
        );
        // The DEADLINE stays anchored at claim (covered by
        // claimed_container_setup_obeys_shared_task_deadline); this only
        // pins that the two anchors are genuinely distinct clocks.
        assert!(claimed_at.elapsed() >= std::time::Duration::from_millis(5_500));
    }

    #[tokio::test]
    async fn timed_out_container_bills_pre_cleanup_window_only() {
        // A workload that ran ~200ms before its timeout fired, followed by a
        // slow infrastructure teardown (log collection, kill/remove; the Kata
        // arm's leaked-VM reaping can burn up to KATA_TIMEOUT_CLEANUP_ENVELOPE
        // = 120s): every execution arm snapshots the billable window via
        // bill_before_cleanup the moment execution ends, so teardown time is
        // never charged as user compute or reported in `duration-ms`.
        let execution_start = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(200))
            .expect("monotonic clock is past process start");

        let cleanup_ran = std::sync::atomic::AtomicBool::new(false);
        let (billed, ()) = bill_before_cleanup(execution_start, async {
            // Simulated slow teardown, strictly after the snapshot.
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            cleanup_ran.store(true, std::sync::atomic::Ordering::SeqCst);
        })
        .await;

        assert!(
            cleanup_ran.load(std::sync::atomic::Ordering::SeqCst),
            "cleanup must still run to completion after the snapshot"
        );
        assert!(
            billed >= 200,
            "the pre-timeout workload window must be billed (got {billed})"
        );
        let after_cleanup = billable_execution_ms(execution_start);
        assert!(
            after_cleanup >= billed + 150,
            "the clock kept running through the ~150ms cleanup (billed={billed}, \
             after={after_cleanup}); the snapshot preceding it is what keeps \
             teardown out of the charge"
        );
    }

    #[test]
    fn kata_billing_prefers_executor_reported_workload_end_over_fallback() {
        // The Kata executor stamps `workload_ended_at` the moment the in-VM
        // wait resolves (or its internal timeout fires), BEFORE its internal
        // teardown (log finalize, kill, VM/snapshot/CNI cleanup). The lib.rs
        // arm's own post-await snapshot only lands after that teardown, so
        // billing must prefer the executor-reported instant. The Kata
        // runtime path itself is cfg-gated (linux + kata); this exercises
        // the portable selection plumbing.
        let now = std::time::Instant::now();
        let execution_start = now
            .checked_sub(std::time::Duration::from_millis(300))
            .expect("monotonic clock is past process start");
        // Workload finished 100ms in; the remaining ~200ms up to `now` play
        // the role of executor-internal teardown.
        let workload_ended_at = execution_start + std::time::Duration::from_millis(100);
        // The fallback snapshot was taken after that teardown.
        let fallback_ms = billable_execution_ms(execution_start);
        assert!(
            fallback_ms >= 300,
            "fallback covers teardown (got {fallback_ms})"
        );

        let billed = billable_ms_preferring_executor_window(
            execution_start,
            Some(workload_ended_at),
            fallback_ms,
        );
        assert_eq!(
            billed, 100,
            "the executor-reported window must win over the post-teardown fallback"
        );

        // No executor-reported end (outer-timeout cancellation, setup
        // failure): the fallback snapshot is used verbatim.
        assert_eq!(
            billable_ms_preferring_executor_window(execution_start, None, fallback_ms),
            fallback_ms,
            "without an executor-reported end the fallback must be used unchanged"
        );

        // A (theoretical) end before the start saturates to zero rather
        // than going negative.
        let before_start = execution_start
            .checked_sub(std::time::Duration::from_millis(50))
            .expect("monotonic clock is past process start");
        assert_eq!(
            billable_ms_preferring_executor_window(execution_start, Some(before_start), 999),
            0,
            "an end before the start must saturate to zero"
        );
    }

    /// A monotonic anchor far enough in the past that phase instants can be
    /// placed freely on either side of it.
    fn billing_anchor() -> std::time::Instant {
        std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(60))
            .expect("monotonic clock is past process start")
    }

    fn ms(v: u64) -> std::time::Duration {
        std::time::Duration::from_millis(v)
    }

    #[test]
    fn container_billing_excludes_slot_wait_and_pull_kata_shape() {
        // Kata shape: both platform phases — VM-slot semaphore wait and
        // image pull — fall inside the [execution_start, snapshot] window.
        // Policy: they are platform-owned and unbillable; VM boot and
        // runtime init (the rest of the window) remain billed.
        let execution_start = billing_anchor();
        let timings = executor::ContainerTimings {
            slot_wait_ms: 100,
            image_pull_ms: 300,
            slot_wait_started_at: Some(execution_start + ms(5)),
            slot_wait_ended_at: Some(execution_start + ms(105)),
            image_pull_started_at: Some(execution_start + ms(105)),
            image_pull_ended_at: Some(execution_start + ms(405)),
            ..Default::default()
        };
        assert_eq!(
            billed_ms_excluding_platform_phases(execution_start, 2_000, &timings),
            1_600,
            "slot wait (100ms) and pull (300ms) must be deducted; boot/init/workload billed"
        );
    }

    #[test]
    fn container_billing_excludes_pull_docker_shape() {
        // Docker shape: the phased create_and_start path has no
        // executor-internal slot wait (the worker's concurrency gate is the
        // resource budget, acquired before claim and before the anchor), so
        // only the pull is deducted and the slot fields stay unset.
        let execution_start = billing_anchor();
        let timings = executor::ContainerTimings {
            image_pull_ms: 200,
            image_pull_started_at: Some(execution_start + ms(50)),
            image_pull_ended_at: Some(execution_start + ms(250)),
            ..Default::default()
        };
        assert_eq!(
            billed_ms_excluding_platform_phases(execution_start, 1_000, &timings),
            800,
            "only the in-window pull must be deducted on the Docker shape"
        );
    }

    #[test]
    fn container_billing_bills_full_window_when_phases_absent_or_zero() {
        let execution_start = billing_anchor();

        // Absent phases (never started — e.g. cached image path that
        // stamped nothing, or the code-task shape): full window billed.
        assert_eq!(
            billed_ms_excluding_platform_phases(
                execution_start,
                1_234,
                &executor::ContainerTimings::default()
            ),
            1_234,
            "absent phases must leave the window unchanged"
        );

        // Zero-length phases (instant slot grant, warm image cache).
        let instant_phases = executor::ContainerTimings {
            slot_wait_started_at: Some(execution_start + ms(1)),
            slot_wait_ended_at: Some(execution_start + ms(1)),
            image_pull_started_at: Some(execution_start + ms(2)),
            image_pull_ended_at: Some(execution_start + ms(2)),
            ..Default::default()
        };
        assert_eq!(
            billed_ms_excluding_platform_phases(execution_start, 1_234, &instant_phases),
            1_234,
            "zero-length phases must leave the window unchanged"
        );
    }

    #[test]
    fn container_billing_saturates_at_zero_when_phases_exceed_window() {
        // Clock-skew / degenerate shape: measured phases longer than the
        // window itself must clamp the bill to zero, never go negative —
        // and phase ends beyond the window must not "overdraw" it.
        let execution_start = billing_anchor();
        let timings = executor::ContainerTimings {
            slot_wait_started_at: Some(execution_start),
            slot_wait_ended_at: Some(execution_start + ms(80)),
            image_pull_started_at: Some(execution_start + ms(80)),
            image_pull_ended_at: Some(execution_start + ms(240)),
            ..Default::default()
        };
        assert_eq!(
            billed_ms_excluding_platform_phases(execution_start, 100, &timings),
            0,
            "phases exceeding the window must saturate the bill at zero"
        );
    }

    #[test]
    fn container_billing_treats_open_ended_phase_as_unbillable_to_window_end() {
        // A pull that started but never closed inside the window — it
        // failed midway or the outer deadline cancelled the executor future
        // mid-pull. The partial pull time measured so far is still
        // platform-owned: the open phase is attributed up to the end of the
        // window, in the user's favor.
        let execution_start = billing_anchor();
        let timings = executor::ContainerTimings {
            image_pull_started_at: Some(execution_start + ms(100)),
            image_pull_ended_at: None,
            ..Default::default()
        };
        assert_eq!(
            billed_ms_excluding_platform_phases(execution_start, 1_000, &timings),
            100,
            "an open-ended pull must be unbillable from its start to the window end"
        );
    }

    #[test]
    fn container_billing_clamps_phase_to_window_never_double_subtracts() {
        // Defensive clamp: on both executors the phases start strictly
        // after `execution_start` (verified at the seam's doc comment), but
        // a phase that somehow began before the anchor must only have its
        // in-window share deducted — pre-anchor time was never billed in
        // the first place.
        let execution_start = billing_anchor();
        let pre_anchor_start = execution_start
            .checked_sub(ms(200))
            .expect("anchor has headroom");
        let timings = executor::ContainerTimings {
            image_pull_started_at: Some(pre_anchor_start),
            image_pull_ended_at: Some(execution_start + ms(100)),
            ..Default::default()
        };
        assert_eq!(
            billed_ms_excluding_platform_phases(execution_start, 1_000, &timings),
            900,
            "only the in-window 100ms of the pull may be deducted, not the pre-anchor 200ms"
        );
    }

    #[tokio::test]
    async fn container_terminal_persist_stores_deducted_billable_window() {
        // End-to-end over the persistence seam: the value handed to
        // `duration_ms_override` (and thus the row, the re-read
        // TaskComplete event, and the task-minutes quota) must be the
        // PLATFORM-PHASE-DEDUCTED window, not the raw execution window.
        let db = hot::db::test_db().await;
        let (_request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();

        let execution_start = billing_anchor();
        let timings = executor::ContainerTimings {
            image_pull_ms: 200,
            image_pull_started_at: Some(execution_start + ms(100)),
            image_pull_ended_at: Some(execution_start + ms(300)),
            ..Default::default()
        };
        let billed = billed_ms_excluding_platform_phases(execution_start, 500, &timings);
        assert_eq!(billed, 300, "raw 500ms window minus the 200ms pull");

        let result = serde_json::json!({"exit-code": 0, "duration-ms": billed});
        assert!(
            persist_terminal_task(
                &db,
                &task.task_id,
                &TaskStatus::Completed,
                Some(&result),
                Some(billed),
                None,
                std::time::Duration::from_secs(1),
                1,
            )
            .await
        );

        let row = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(
            row.duration_ms,
            Some(300),
            "the persisted duration must be the deducted billable window"
        );
    }

    #[tokio::test]
    async fn container_terminal_persist_stores_billable_snapshot_not_claim_to_persist() {
        // `start_time` is stamped at CLAIM, so Task::complete's default
        // stop-start duration folds worker-side setup and teardown into the
        // row's `duration_ms` — which feeds the re-read `task:complete`
        // event and the task-minutes quota. Container terminal writes must
        // instead persist the billable execution-window snapshot verbatim.
        let db = hot::db::test_db().await;
        let (_request, task, _, _, _) = make_task_request_and_row();
        insert_test_task(&db, &task).await;
        Task::mark_running(&db, &task.task_id).await.unwrap();

        // Let a measurable claim-to-persist gap accrue so the stop-start
        // computation could not coincidentally equal the snapshot below.
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;

        let snapshot_ms = 123_456i64;
        let result = serde_json::json!({"exit-code": 0, "duration-ms": snapshot_ms});
        assert!(
            persist_terminal_task(
                &db,
                &task.task_id,
                &TaskStatus::Completed,
                Some(&result),
                Some(snapshot_ms),
                None,
                std::time::Duration::from_secs(1),
                1,
            )
            .await
        );

        let row = Task::get(&db, &task.task_id).await.unwrap();
        assert_eq!(
            row.duration_ms,
            Some(snapshot_ms),
            "the persisted duration must be the billable snapshot, not the \
             claim-to-persist stop-start span"
        );
    }

    fn bundle_test_parent(label: &str) -> std::path::PathBuf {
        let parent = std::env::temp_dir().join(format!(
            "hot-bundle-test-{}-{}",
            label,
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&parent).unwrap();
        parent
    }

    fn make_complete_temp_dir(parent: &std::path::Path, name: &str) -> std::path::PathBuf {
        let dir = parent.join(format!("{}{}", BUNDLE_EXTRACT_TEMP_PREFIX, name));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("manifest.hot"), b"{}").unwrap();
        dir
    }

    #[test]
    fn bundle_install_rename_race_leaves_exactly_one_valid_dir() {
        let parent = bundle_test_parent("race");
        let final_dir = parent.join("build-race");
        let winner = make_complete_temp_dir(&parent, "build-race-a");
        let loser = make_complete_temp_dir(&parent, "build-race-b");

        // While attempts are still writing (temp dirs exist), the final path
        // must not exist — it can only appear via the atomic rename, so a
        // partial dir is never observable at the final path.
        assert!(!final_dir.exists());

        install_extracted_bundle(&winner, &final_dir).unwrap();
        assert!(bundle_extract_is_complete(&final_dir));

        // The loser's rename hits the installed dir; it must clean up its
        // own temp dir and treat the complete final dir as success.
        install_extracted_bundle(&loser, &final_dir).unwrap();
        assert!(
            !loser.exists(),
            "the losing attempt must remove its temp dir"
        );
        assert!(bundle_extract_is_complete(&final_dir));

        let leftovers: Vec<String> = std::fs::read_dir(&parent)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            leftovers,
            vec!["build-race".to_string()],
            "exactly one valid dir must remain after the race"
        );
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn bundle_install_heals_legacy_partial_final_dir() {
        let parent = bundle_test_parent("heal");
        let final_dir = parent.join("build-poisoned");
        // Older workers extracted straight into the final path; a process
        // death mid-extract left a partial dir with no manifest.hot marker.
        std::fs::create_dir_all(final_dir.join("hot/src")).unwrap();
        std::fs::write(final_dir.join("hot/src/partial.hot"), b"x").unwrap();
        assert!(!bundle_extract_is_complete(&final_dir));

        let temp = make_complete_temp_dir(&parent, "build-poisoned-fresh");
        install_extracted_bundle(&temp, &final_dir).unwrap();
        assert!(bundle_extract_is_complete(&final_dir));
        assert!(
            !final_dir.join("hot/src/partial.hot").exists(),
            "the poisoned partial content must be replaced, not merged into"
        );
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn stale_bundle_extract_temps_swept_only_past_max_age() {
        let parent = bundle_test_parent("sweep");
        let stale = make_complete_temp_dir(&parent, "build-old");
        let installed = parent.join("build-live");
        std::fs::create_dir_all(&installed).unwrap();
        std::fs::write(installed.join("manifest.hot"), b"{}").unwrap();

        // Zero max age: every temp counts as stale; installed final dirs are
        // never swept regardless.
        sweep_stale_bundle_extract_temps(&parent, std::time::Duration::ZERO);
        assert!(!stale.exists(), "an expired temp dir must be swept");
        assert!(installed.exists(), "final build dirs must never be swept");

        // A fresh temp under the real max age survives (in-flight extract).
        let fresh = make_complete_temp_dir(&parent, "build-inflight");
        sweep_stale_bundle_extract_temps(&parent, BUNDLE_EXTRACT_TEMP_MAX_AGE);
        assert!(fresh.exists(), "an in-flight temp dir must not be swept");
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn failed_bundle_extraction_leaves_no_temp_or_final_dir() {
        let parent = bundle_test_parent("badzip");
        let final_dir = parent.join("build-bad");

        let err = extract_bundle_to_dir(b"not a zip archive", &final_dir).unwrap_err();
        assert!(err.contains("Failed to extract bundle"), "got: {err}");
        assert!(!final_dir.exists(), "a failed extraction must not install");
        let temps: Vec<String> = std::fs::read_dir(&parent)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(BUNDLE_EXTRACT_TEMP_PREFIX))
            .collect();
        assert!(
            temps.is_empty(),
            "a failed extraction must remove its temp dir, found {temps:?}"
        );
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[tokio::test]
    async fn bundle_extraction_lock_is_single_flight_per_build() {
        let build_a = Uuid::now_v7();
        let first = bundle_extract_lock(build_a).await;
        let same_build = bundle_extract_lock(build_a).await;
        let other_build = bundle_extract_lock(Uuid::now_v7()).await;

        assert!(Arc::ptr_eq(&first, &same_build));
        assert!(!Arc::ptr_eq(&first, &other_build));

        let guard = first.lock().await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), same_build.lock())
                .await
                .is_err(),
            "a second local attempt for the same build must wait for the in-flight extraction"
        );
        drop(guard);
        let follower =
            tokio::time::timeout(std::time::Duration::from_millis(100), same_build.lock())
                .await
                .expect("the follower must proceed once the first extraction completes");
        drop(follower);

        drop(first);
        drop(same_build);
        let _trigger_cleanup = bundle_extract_lock(Uuid::now_v7()).await;
        let locks = BUNDLE_EXTRACT_LOCKS.get().unwrap().lock().await;
        assert!(
            !locks.contains_key(&build_a),
            "inactive build locks must not accumulate for the worker lifetime"
        );
    }

    #[test]
    fn blocking_execution_capacity_bounds_detached_vm_threads() {
        assert_eq!(blocking_execution_capacity(0, -1), 2);
        assert_eq!(blocking_execution_capacity(4, -1), 8);
        assert_eq!(blocking_execution_capacity(4, 0), 4);
        assert_eq!(blocking_execution_capacity(4, 2), 4);
        assert_eq!(blocking_execution_capacity(4, 6), 6);
        assert_eq!(
            blocking_execution_capacity(4, i64::MAX),
            Semaphore::MAX_PERMITS
        );
        // Must never panic at startup for any configured value.
        let _ = Semaphore::new(blocking_execution_capacity(4, i64::MAX));
    }

    #[tokio::test]
    async fn timeout_cleanup_is_itself_wall_clock_bounded() {
        let cleanup = std::future::pending::<()>();
        assert!(
            !bounded_cleanup(std::time::Duration::from_millis(20), cleanup).await,
            "a wedged runtime cleanup must return control at its own deadline"
        );
    }

    #[tokio::test]
    async fn expired_cpu_slot_wait_cannot_start_a_vm_or_keep_a_permit() {
        use tokio::time::{Duration, Instant};
        let slots = hot::run_slots::RunSlots::new(1);
        let held = slots.acquire().await;
        let deadline = Instant::now() + Duration::from_millis(10);
        let waiter = acquire_code_cpu_slot(&slots, deadline);
        tokio::pin!(waiter);
        tokio::select! {
            biased;
            _ = &mut waiter => panic!("the only CPU slot is held"),
            _ = std::future::ready(()) => {}
        }
        // Do not poll the waiter until both the timer and permit are ready.
        tokio::time::sleep_until(deadline).await;
        drop(held);
        assert!(waiter.await.is_none());
        assert_eq!(slots.available(), 1);
        assert!(acquire_code_cpu_slot(&slots, deadline).await.is_none());
        assert!(
            acquire_code_cpu_slot(&slots, Instant::now() + Duration::from_secs(1))
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn claimed_task_setup_obeys_shared_task_deadline() {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(20);
        let result = await_claimed_task_deadline(deadline, std::future::pending::<()>()).await;
        assert!(
            result.is_err(),
            "post-claim setup must not outlive the task's wall-clock deadline"
        );
    }

    #[test]
    fn a_task_whose_own_wait_hit_the_deadline_timed_out() {
        let ended = Some("Execution timed out");
        let deadline = || RunDeadline::from(chrono::Utc::now());
        assert_eq!(unless_timed_out(ended, None), ended);
        assert_eq!(unless_timed_out(ended, Some(&deadline())), ended);

        let cancelled = deadline();
        cancelled.note_cut_off(CutOff::Cancelled);
        assert_eq!(unless_timed_out(ended, Some(&cancelled)), ended);

        // The program holds a clone of the worker's deadline.
        let timed_out = deadline();
        timed_out.clone().note_cut_off(CutOff::TimedOut);
        assert_eq!(unless_timed_out(ended, Some(&timed_out)), None);
    }

    #[tokio::test]
    async fn data_volume_creation_has_a_wall_clock_ceiling() {
        assert!(
            await_data_volume_create(
                std::time::Duration::from_millis(20),
                std::future::pending::<()>(),
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn blocking_slot_saturation_defers_the_queue_message() {
        let slots = Arc::new(Semaphore::new(1));
        let _held = acquire_blocking_execution_slot(
            Arc::clone(&slots),
            std::time::Duration::from_secs(1),
            std::time::Duration::from_millis(9),
        )
        .await
        .unwrap();

        let err = acquire_blocking_execution_slot(
            Arc::clone(&slots),
            std::time::Duration::from_millis(20),
            std::time::Duration::from_millis(9),
        )
        .await
        .expect_err("a saturated blocking-execution cap must defer the queue delivery");

        assert_eq!(err.backoff(), std::time::Duration::from_millis(9));
    }

    #[tokio::test]
    async fn detached_execution_holds_its_blocking_slot_until_the_thread_exits() {
        let slots = Arc::new(Semaphore::new(1));
        let permit = acquire_blocking_execution_slot(
            Arc::clone(&slots),
            std::time::Duration::from_secs(1),
            std::time::Duration::from_millis(1),
        )
        .await
        .unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (exited_tx, exited_rx) = std::sync::mpsc::channel::<()>();
        let handle = tokio::task::spawn_blocking(move || {
            // Mirrors process_code_task: the permit lives inside the blocking
            // closure, so its lifetime is the THREAD's, not the JoinHandle's.
            let blocking_execution_permit = permit;
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap(); // wedged VM standing in
            drop(blocking_execution_permit);
            exited_tx.send(()).unwrap();
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();

        // The timeout arm drops the JoinHandle; the detached thread must keep
        // the slot occupied so admission observes the wedged execution.
        drop(handle);
        assert_eq!(slots.available_permits(), 0);
        assert!(
            acquire_blocking_execution_slot(
                Arc::clone(&slots),
                std::time::Duration::from_millis(20),
                std::time::Duration::from_millis(1),
            )
            .await
            .is_err(),
            "a detached thread must still count against the execution cap"
        );

        // Once the thread actually exits, the slot frees.
        release_tx.send(()).unwrap();
        exited_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(slots.available_permits(), 1);
    }

    #[tokio::test]
    async fn cancelled_blocking_setup_retains_execution_permit_until_real_exit() {
        let slots = Arc::new(Semaphore::new(1));
        let permit = slots.clone().acquire_owned().await.unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (exited_tx, exited_rx) = tokio::sync::oneshot::channel();

        let setup = run_blocking_with_execution_permit(permit, move || {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            exited_tx.send(()).unwrap();
        });
        let timed_out = tokio::spawn(async move {
            tokio::time::timeout(std::time::Duration::from_millis(20), setup).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(timed_out.await.unwrap().is_err());
        assert_eq!(
            slots.available_permits(),
            0,
            "cancelled compilation must remain counted while its thread lives"
        );

        release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), exited_rx)
            .await
            .unwrap()
            .unwrap();
        for _ in 0..50 {
            if slots.available_permits() == 1 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("blocking setup permit was not released after the thread exited");
    }

    #[tokio::test]
    async fn container_slot_helper_enforces_configured_peak_concurrency() {
        let semaphore = Arc::new(Semaphore::new(2));
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut handles = Vec::new();

        for _ in 0..8 {
            let semaphore = Arc::clone(&semaphore);
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            handles.push(tokio::spawn(async move {
                let _permit = acquire_container_slot(
                    semaphore,
                    std::time::Duration::from_secs(1),
                    std::time::Duration::from_millis(1),
                )
                .await
                .unwrap();
                let now = active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                peak.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }

        assert_eq!(peak.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn container_slot_timeout_returns_infrastructure_retry() {
        let semaphore = Arc::new(Semaphore::new(1));
        let _held = acquire_container_slot(
            Arc::clone(&semaphore),
            std::time::Duration::from_secs(1),
            std::time::Duration::from_millis(7),
        )
        .await
        .unwrap();

        let err = acquire_container_slot(
            semaphore,
            std::time::Duration::from_millis(20),
            std::time::Duration::from_millis(7),
        )
        .await
        .expect_err("a saturated container cap must defer the queue delivery");

        assert_eq!(err.backoff(), std::time::Duration::from_millis(7));
    }

    #[tokio::test]
    async fn usage_calculation_lock_is_single_flight_per_org() {
        let org_a = Uuid::now_v7();
        let org_b = Uuid::now_v7();
        let first = usage_stats_org_lock(org_a).await;
        let same_org = usage_stats_org_lock(org_a).await;
        let other_org = usage_stats_org_lock(org_b).await;

        assert!(Arc::ptr_eq(&first, &same_org));
        assert!(!Arc::ptr_eq(&first, &other_org));

        let guard = first.lock().await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), same_org.lock())
                .await
                .is_err(),
            "a follower for the same org must wait for the in-flight calculation"
        );
        drop(guard);
        let follower_guard =
            tokio::time::timeout(std::time::Duration::from_millis(100), same_org.lock())
                .await
                .expect("follower should proceed once the first calculation completes");
        drop(follower_guard);

        drop(first);
        drop(same_org);
        let _trigger_cleanup = usage_stats_org_lock(Uuid::now_v7()).await;
        let locks = USAGE_STATS_LOCKS.get().unwrap().lock().await;
        assert!(
            !locks.contains_key(&org_a),
            "inactive org locks must not accumulate for the worker lifetime"
        );
    }

    #[tokio::test]
    async fn task_timing_uses_creation_to_workload_and_workload_to_completion() {
        let db = hot::db::test_db().await;
        let task_id = Uuid::now_v7();
        let env_id = Uuid::now_v7();
        let stream_id = Uuid::now_v7();
        let build_id = Uuid::now_v7();
        Task::insert(
            &db,
            &task_id,
            &env_id,
            &stream_id,
            &build_id,
            None,
            "::app/timed",
            None,
            None,
            "code",
            60_000,
            None,
        )
        .await
        .unwrap();

        let claimed_at = chrono::Utc::now() - chrono::Duration::milliseconds(200);
        let created_at = claimed_at - chrono::Duration::milliseconds(100);
        let workload_started_at = claimed_at + chrono::Duration::milliseconds(100);
        let hot::db::DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db should use SQLite");
        };
        sqlx::query("UPDATE task SET created_at = ? WHERE task_id = ?")
            .bind(created_at)
            .bind(task_id)
            .execute(pool)
            .await
            .unwrap();
        Task::set_timing(
            &db,
            &task_id,
            &serde_json::json!({"claimed_at": claimed_at.to_rfc3339()}),
        )
        .await
        .unwrap();
        Task::mark_running(&db, &task_id).await.unwrap();
        persist_container_timings(
            &db,
            &task_id,
            claimed_at,
            7,
            &executor::ContainerTimings {
                slot_wait_ms: 3,
                image_pull_ms: 20,
                runtime_start_ms: 10,
                execution_ms: 40,
                logs_collect_ms: 5,
                workload_started_at: Some(workload_started_at),
                ..Default::default()
            },
        )
        .await;
        Task::complete(&db, &task_id, &TaskStatus::Completed, None, None, None)
            .await
            .unwrap();
        finalize_task_timing(&db, &task_id).await;

        let task = Task::get(&db, &task_id).await.unwrap();
        let timing = task.timing.unwrap();
        assert_eq!(timing["waiting_ms"], 200);
        assert_eq!(timing["capacity_wait_ms"], 10);
        assert_eq!(timing["image_pull_ms"], 20);
        assert_eq!(timing["runtime_start_ms"], 10);
        assert_eq!(timing["worker_preparation_ms"], 60);
        assert_eq!(timing["workload_execution_ms"], 40);
        assert_eq!(timing["logs_collect_ms"], 5);
        assert!(timing["execution_ms"].as_i64().unwrap() >= 0);
        assert_eq!(
            timing["total_ms"].as_i64().unwrap(),
            timing["waiting_ms"].as_i64().unwrap() + timing["execution_ms"].as_i64().unwrap()
        );
    }

    #[test]
    fn test_validate_task_request_rejects_env_mismatch() {
        let (request, task, _env_id, stream_id, build_id) = make_task_request_and_row();

        let err =
            validate_task_request_matches_db(&request, &task, Uuid::now_v7(), stream_id, build_id)
                .unwrap_err();

        assert!(err.contains("env_id mismatch"));
    }

    #[test]
    fn test_validate_task_request_rejects_function_mismatch() {
        let (mut request, task, env_id, stream_id, build_id) = make_task_request_and_row();
        request.function_name = "::app/other".to_string();

        let err = validate_task_request_matches_db(&request, &task, env_id, stream_id, build_id)
            .unwrap_err();

        assert!(err.contains("function_name mismatch"));
    }

    #[test]
    fn test_capacity_fairness_config_accepts_supported_none_mode() {
        let conf = val!({
            "task": {
                "capacity-fairness": "none",
            },
        });

        assert!(validate_task_fairness_conf(&conf).is_ok());
    }

    #[test]
    fn test_capacity_fairness_config_rejects_unimplemented_modes() {
        let conf = val!({
            "task": {
                "capacity-fairness": "org",
            },
        });

        let err = validate_task_fairness_conf(&conf).unwrap_err().to_string();
        assert!(err.contains("Unsupported task.capacity-fairness"));
    }

    #[test]
    fn docker_backend_refuses_an_egress_proxy_it_would_not_apply() {
        let proxied = val!({
            "box": {"enabled": true},
            "network": {"egress-proxy": "http://user:hunter2@proxy.internal:3128"},
        });
        let err = validate_egress_proxy_backend(Backend::Docker, &proxied)
            .unwrap_err()
            .to_string();
        assert!(err.contains("network.egress-proxy"), "{err}");
        assert!(err.contains("Docker backend"), "{err}");
        assert!(err.contains("HOT_BOX_BACKEND=kata"), "{err}");
        assert!(err.contains("HOT_BOX_ENABLED=false"), "{err}");
        assert!(!err.contains("hunter2"), "{err}");

        // The string form counts as enabled, as it does for container tasks.
        let enabled_as_string = val!({
            "box": {"enabled": "true"},
            "network": {"egress-proxy": "http://proxy.internal:3128"},
        });
        assert!(validate_egress_proxy_backend(Backend::Docker, &enabled_as_string).is_err());

        // No proxy to ignore: the setting is absent, or blank from a template.
        for conf in [
            val!({"box": {"enabled": true}}),
            val!({"box": {"enabled": true}, "network": {"egress-proxy": " "}}),
        ] {
            assert!(validate_egress_proxy_backend(Backend::Docker, &conf).is_ok());
        }
    }

    #[test]
    fn docker_backend_refuses_outbound_rules_it_would_not_apply_except_in_local_dev() {
        for (conf, named) in [
            (
                val!({"box": {"enabled": true}, "network": {"deny-cidrs": "10.0.0.0/8"}}),
                "network.deny-cidrs",
            ),
            (
                val!({"box": {"enabled": true}, "network": {"allow-cidrs": ["10.1.0.0/16"]}}),
                "network.allow-cidrs",
            ),
            (
                val!({"box": {"enabled": true}, "engine": {"isolation": true}}),
                "public-only outbound policy",
            ),
        ] {
            let err = validate_box_network_backend(Backend::Docker, &conf, false)
                .unwrap_err()
                .to_string();
            assert!(err.contains(named), "{err}");
            assert!(err.contains("HOT_BOX_BACKEND=kata"), "{err}");
            // A project's deployment rules must not stop `hot dev`.
            assert!(validate_box_network_backend(Backend::Docker, &conf, true).is_ok());
        }

        // An egress proxy is refused in local development too, as before.
        let proxied = val!({
            "box": {"enabled": true},
            "network": {"egress-proxy": "http://proxy.internal:3128"},
        });
        assert!(validate_box_network_backend(Backend::Docker, &proxied, true).is_err());

        // With Hot Box off there are no guests to leave unrestricted.
        let no_box = val!({"box": {"enabled": false}, "engine": {"isolation": true}});
        assert!(validate_box_network_backend(Backend::Docker, &no_box, false).is_ok());
    }

    #[test]
    fn container_zombies_wait_for_recovery_only_so_long() {
        let grace = CONTAINER_RECOVERY_REAP_GRACE;
        assert!(container_zombies_reapable(true, std::time::Duration::ZERO));
        assert!(!container_zombies_reapable(
            false,
            std::time::Duration::ZERO
        ));
        assert!(!container_zombies_reapable(
            false,
            grace - std::time::Duration::from_secs(1)
        ));
        assert!(container_zombies_reapable(false, grace));
    }

    #[test]
    fn docker_backend_with_hot_box_off_accepts_an_egress_proxy() {
        // Off explicitly, or off because the conf never turns it on: this
        // worker refuses every container task, so no guest can skip the proxy.
        for conf in [
            val!({
                "box": {"enabled": false},
                "network": {"egress-proxy": "http://proxy.internal:3128"},
            }),
            val!({"network": {"egress-proxy": "http://proxy.internal:3128"}}),
        ] {
            assert!(validate_egress_proxy_backend(Backend::Docker, &conf).is_ok());
            assert!(
                container_task_refusal(hot::lang::hot::r#box::START_FUNCTION, &conf, "alpine:3.21")
                    .is_some()
            );
        }
    }

    #[test]
    fn a_malformed_egress_proxy_keeps_its_error_with_hot_box_on_or_off() {
        for enabled in [true, false] {
            let malformed = val!({
                "box": {"enabled": enabled},
                "network": {"egress-proxy": "proxy.internal:3128"},
            });
            let err = validate_egress_proxy_backend(Backend::Docker, &malformed)
                .unwrap_err()
                .to_string();
            assert!(err.contains("must be an http://"), "{err}");
        }
    }

    #[cfg(all(target_os = "linux", feature = "kata"))]
    #[test]
    fn kata_backend_accepts_an_egress_proxy() {
        let proxied = val!({
            "box": {"enabled": true},
            "network": {"egress-proxy": "http://proxy.internal:3128"},
        });
        assert!(validate_egress_proxy_backend(Backend::Kata, &proxied).is_ok());
    }

    #[test]
    fn test_task_orphan_idle_validation_accepts_memory_queue() {
        assert!(validate_task_orphan_idle_ms(QueueType::Memory, 1).is_ok());
    }

    #[test]
    fn test_task_orphan_idle_validation_rejects_redis_below_lease_ttl() {
        let err = validate_task_orphan_idle_ms(QueueType::Redis, 60_000)
            .unwrap_err()
            .to_string();

        assert!(err.contains("Redis task lease TTL"));
    }

    #[test]
    fn test_task_orphan_idle_validation_accepts_redis_at_lease_ttl() {
        let lease_ttl_ms = task_lease::DEFAULT_LEASE_TTL.as_millis() as u64;

        assert!(validate_task_orphan_idle_ms(QueueType::Redis, lease_ttl_ms).is_ok());
    }

    #[test]
    fn container_shell_defaults_stop_on_error_without_xtrace() {
        assert!(CONTAINER_SCRIPT_PRELUDE.contains("set -e"));
        assert!(!CONTAINER_SCRIPT_PRELUDE.contains("set -x"));
        assert!(!CONTAINER_SCRIPT_PRELUDE.contains("set -ex"));
        assert_eq!(CONTAINER_SHELL_FLAGS, "-ec");
        assert!(!CONTAINER_SHELL_FLAGS.contains('x'));
    }

    #[test]
    fn test_task_failure_json_simple() {
        let result = task_failure_json("something broke", None);
        assert_eq!(result["$type"], "::hot::task/Failure");
        assert_eq!(result["$val"]["msg"], "something broke");
        assert!(result["$val"]["err"].is_null());
    }

    #[test]
    fn test_task_failure_json_with_details() {
        let details = serde_json::json!({"exit-code": 1, "stderr": "segfault"});
        let result = task_failure_json("container crashed", Some(details.clone()));
        assert_eq!(result["$type"], "::hot::task/Failure");
        assert_eq!(result["$val"]["msg"], "container crashed");
        assert_eq!(result["$val"]["err"]["exit-code"], 1);
        assert_eq!(result["$val"]["err"]["stderr"], "segfault");
    }

    #[test]
    fn test_task_cancellation_json_simple() {
        let result = task_cancellation_json("user cancelled", None);
        assert_eq!(result["$type"], "::hot::task/Cancellation");
        assert_eq!(result["$val"]["msg"], "user cancelled");
        assert!(result["$val"]["data"].is_null());
    }

    #[test]
    fn test_task_cancellation_json_with_data() {
        let data = serde_json::json!({"reason": "timeout", "elapsed_ms": 30000});
        let result = task_cancellation_json("task timed out", Some(data));
        assert_eq!(result["$type"], "::hot::task/Cancellation");
        assert_eq!(result["$val"]["msg"], "task timed out");
        assert_eq!(result["$val"]["data"]["reason"], "timeout");
    }

    #[test]
    fn test_normalize_val_to_task_failure_already_typed() {
        let typed_val: Val = serde_json::from_value(serde_json::json!({
            "$type": "::hot::run/Failure",
            "$val": {"msg": "run error", "err": null}
        }))
        .unwrap();
        let result = normalize_val_to_task_failure(&typed_val);
        assert_eq!(result["$type"], "::hot::run/Failure");
        assert_eq!(result["$val"]["msg"], "run error");
    }

    #[test]
    fn test_normalize_val_to_task_failure_task_typed() {
        let typed_val: Val = serde_json::from_value(serde_json::json!({
            "$type": "::hot::task/Failure",
            "$val": {"msg": "task error", "err": {"detail": "x"}}
        }))
        .unwrap();
        let result = normalize_val_to_task_failure(&typed_val);
        assert_eq!(result["$type"], "::hot::task/Failure");
        assert_eq!(result["$val"]["err"]["detail"], "x");
    }

    #[test]
    fn test_normalize_val_to_task_failure_bare_string() {
        let bare_val = Val::from("connection refused");
        let result = normalize_val_to_task_failure(&bare_val);
        assert_eq!(result["$type"], "::hot::task/Failure");
        assert_eq!(result["$val"]["msg"], "connection refused");
    }

    #[test]
    fn test_normalize_val_to_task_failure_bare_object() {
        let bare_val: Val =
            serde_json::from_value(serde_json::json!({"code": 500, "message": "internal error"}))
                .unwrap();
        let result = normalize_val_to_task_failure(&bare_val);
        assert_eq!(result["$type"], "::hot::task/Failure");
        assert_eq!(result["$val"]["msg"], "Task failed");
        assert_eq!(result["$val"]["err"]["code"], 500);
    }

    #[test]
    fn test_normalize_val_to_task_failure_null() {
        let null_val = Val::Null;
        let result = normalize_val_to_task_failure(&null_val);
        assert_eq!(result["$type"], "::hot::task/Failure");
        assert_eq!(result["$val"]["msg"], "Task failed");
    }

    #[test]
    fn test_classify_task_terminal_result_unwraps_result_err_failure() {
        let failure_val: Val = serde_json::from_value(serde_json::json!({
            "$type": "::hot::task/Failure",
            "$val": {"msg": "task error", "err": {"detail": "x"}}
        }))
        .unwrap();
        let result_err = Val::err(failure_val);

        let (status, json, alert) = classify_task_terminal_result(&result_err)
            .expect("Result.Err(Failure) should be terminal");

        assert_eq!(status, TaskStatus::Failed);
        assert_eq!(alert, "task:failed");
        assert_eq!(json["$type"], "::hot::task/Failure");
        assert_eq!(json["$val"]["err"]["detail"], "x");
    }

    #[test]
    fn test_classify_task_terminal_result_unwraps_result_err_cancellation() {
        let cancellation_val: Val = serde_json::from_value(serde_json::json!({
            "$type": "::hot::task/Cancellation",
            "$val": {"msg": "stopped", "data": {"reason": "user"}}
        }))
        .unwrap();
        let result_err = Val::err(cancellation_val);

        let (status, json, alert) = classify_task_terminal_result(&result_err)
            .expect("Result.Err(Cancellation) should be terminal");

        assert_eq!(status, TaskStatus::Cancelled);
        assert_eq!(alert, "task:cancelled");
        assert_eq!(json["$type"], "::hot::task/Cancellation");
        assert_eq!(json["$val"]["data"]["reason"], "user");
    }

    #[test]
    fn test_classify_task_terminal_result_direct_failure() {
        let failure_val: Val = serde_json::from_value(serde_json::json!({
            "$type": "::hot::task/Failure",
            "$val": {"msg": "panic", "err": {"panic": true}}
        }))
        .unwrap();

        let (status, json, alert) =
            classify_task_terminal_result(&failure_val).expect("typed Failure should be terminal");

        assert_eq!(status, TaskStatus::Failed);
        assert_eq!(alert, "task:failed");
        assert_eq!(json["$type"], "::hot::task/Failure");
        assert_eq!(json["$val"]["err"]["panic"], true);
    }

    #[test]
    fn test_classify_task_terminal_result_success_value() {
        assert!(classify_task_terminal_result(&Val::from(42)).is_none());
    }

    #[test]
    fn test_task_failure_json_roundtrip_serde() {
        let original = task_failure_json("test error", Some(serde_json::json!(42)));
        let json_str = serde_json::to_string(&original).unwrap();
        let deserialized: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(deserialized, original);
    }

    #[test]
    fn free_plan_usage_check_skips_unknown_usage() {
        let features = hot::db::features::Features::resolve(
            Some(&serde_json::json!({
                "compute_units_per_month": 100,
                "task_minutes_per_month": 10
            })),
            None,
        );
        let usage = |compute_units, duration_ms| AccountTaskUsage {
            compute_units,
            duration_ms,
        };
        // Claim-time admission still enforces the limits against the counters.
        assert_eq!(exhausted_free_plan_message(&features, None), None);
        assert_eq!(
            exhausted_free_plan_message(&features, Some(&usage(99, 9 * 60_000))),
            None
        );
        assert!(
            exhausted_free_plan_message(&features, Some(&usage(100, 0)))
                .unwrap()
                .starts_with("Monthly compute unit limit reached (100/100)")
        );
        assert!(
            exhausted_free_plan_message(&features, Some(&usage(0, 10 * 60_000)))
                .unwrap()
                .starts_with("Monthly task minutes exhausted (10/10)")
        );
    }

    #[test]
    fn only_box_start_rows_run_as_containers_and_only_with_box_enabled() {
        let enabled = val!({"box": {"enabled": true}});
        let disabled = val!({"box": {"enabled": false}});
        let start = hot::lang::hot::r#box::START_FUNCTION;
        assert_eq!(container_task_refusal(start, &enabled, "alpine:3.21"), None);
        assert!(
            container_task_refusal("::app/work", &enabled, "alpine:3.21")
                .unwrap()
                .contains("only through ::hot::box/start")
        );
        assert!(
            container_task_refusal(start, &disabled, "alpine:3.21")
                .unwrap()
                .contains("hot.box.enabled is false")
        );
        assert!(
            container_task_refusal(start, &Val::map_empty(), "alpine:3.21").is_some(),
            "Hot Box is off unless the worker's conf turns it on"
        );
        assert!(container_task_refusal(start, &enabled, "").is_some());
    }

    #[tokio::test]
    async fn a_box_task_waits_in_the_queue_while_the_backend_has_not_answered() {
        let enabled = val!({"box": {"enabled": true}});
        let start = hot::lang::hot::r#box::START_FUNCTION;
        let pending = BoxRuntime::pending(executor::Backend::Docker);
        match admit_container_task(start, &enabled, "alpine:3.21", &pending) {
            ContainerTaskAdmission::Defer(reason) => {
                assert_eq!(reason, pending.unavailable());
            }
            ContainerTaskAdmission::Run(_) | ContainerTaskAdmission::Refuse(_) => {
                panic!("a pending backend defers a box task, neither running nor failing it")
            }
        }
        // A row no worker would run still fails, backend or not.
        assert!(matches!(
            admit_container_task("::app/work", &enabled, "alpine:3.21", &pending),
            ContainerTaskAdmission::Refuse(_)
        ));
        assert!(matches!(
            admit_container_task(
                start,
                &val!({"box": {"enabled": false}}),
                "alpine:3.21",
                &pending
            ),
            ContainerTaskAdmission::Refuse(_)
        ));

        let Some(executor) = docker_executor_or_skip("a ready backend runs a box task").await
        else {
            return;
        };
        let ready = BoxRuntime::ready(executor::Backend::Docker, executor);
        assert!(matches!(
            admit_container_task(start, &enabled, "alpine:3.21", &ready),
            ContainerTaskAdmission::Run(_)
        ));
    }

    /// A Docker box executor for the tests that need a ready one and run no
    /// box. Building it contacts no daemon, but bollard refuses a socket path
    /// that does not exist, so on a host without a Docker socket this says so
    /// and the caller skips the rest of its test.
    async fn docker_executor_or_skip(what: &str) -> Option<executor::BoxExecutor> {
        match executor::BoxExecutor::docker_unanswered() {
            Ok(executor) => Some(executor),
            Err(error) => {
                eprintln!("skipping \"{what}\": no Docker socket on this host ({error})");
                None
            }
        }
    }

    #[test]
    fn a_waiting_box_task_comes_back_less_often_the_longer_it_waits() {
        let backoff = |secs| box_deferral_backoff(chrono::Duration::seconds(secs), 1_000);
        assert_eq!(backoff(0), BOX_BACKEND_RETRY);
        assert_eq!(backoff(20), BOX_BACKEND_RETRY, "never sooner than a retry");
        assert_eq!(backoff(90), std::time::Duration::from_secs(45));
        assert_eq!(backoff(3_600), BOX_DEFER_MAX);
        assert_eq!(
            box_deferral_backoff(chrono::Duration::seconds(-5), 1_000),
            BOX_BACKEND_RETRY,
            "a clock behind the row's is no age"
        );
        assert_eq!(
            box_deferral_backoff(chrono::Duration::zero(), 30_000),
            std::time::Duration::from_secs(30),
            "a longer configured infrastructure backoff holds"
        );
    }

    #[test]
    fn the_reconciler_holds_off_a_deferred_box_task_past_its_next_delivery() {
        let interval = chrono::Duration::seconds(30);
        let from_std = |backoff: std::time::Duration| chrono::Duration::from_std(backoff).unwrap();
        // The next delivery comes a backoff and a little later than the
        // deferral, with a backoff at least as long: longer while the task's
        // age grows it, the same at the cap.
        let slack = chrono::Duration::milliseconds(5);
        for age in [60, 3_600] {
            let now = chrono::Utc::now();
            let created_at = now - chrono::Duration::seconds(age);
            let backoff_at =
                |at: chrono::DateTime<chrono::Utc>| box_deferral_backoff(at - created_at, 1_000);

            let backoff = backoff_at(now);
            let held = box_deferral_reconcile_hold_off(now, None, backoff, interval).unwrap();
            assert_eq!(held, now + from_std(backoff) * 3 + interval);

            // That delivery finds the row held past its own next delivery,
            // and writes nothing.
            let next = now + from_std(backoff) + slack;
            let next_backoff = backoff_at(next);
            assert!(next_backoff >= backoff, "age {age}");
            assert_eq!(
                box_deferral_reconcile_hold_off(next, Some(held), next_backoff, interval),
                None,
                "age {age}"
            );

            // The one after that moves the hold-off on.
            let after = next + from_std(next_backoff) + slack;
            let after_backoff = backoff_at(after);
            assert_eq!(
                box_deferral_reconcile_hold_off(after, Some(held), after_backoff, interval),
                Some(after + from_std(after_backoff) * 3 + interval),
                "age {age}"
            );
        }
    }

    /// A box task delivered while the box backend has not answered goes back
    /// to the queue as it was, and a code task on the same worker runs.
    #[tokio::test]
    async fn a_box_task_waits_in_the_queue_while_a_code_task_runs() {
        let db = Arc::new(hot::db::test_db().await);
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let directory = std::env::temp_dir().join(format!("hot-box-wait-{}", Uuid::now_v7()));
        let source = directory.join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join("boxwait.hot"),
            "::boxwait ns\nanswer fn (input) {1}\n",
        )
        .unwrap();
        let conf = val!({
            "box": {"enabled": true},
            "set": {"profile": "selected"},
            "profile": {"selected": {
                "user": {"email": "local@hot.dev"}, "org": {"slug": "local"},
                "env": {"name": "development"}
            }},
            "project": {"test-project": {"src": {"paths": [source.to_string_lossy().to_string()]}}}
        });
        let queue_directory = directory.join("queue");
        let queue = Arc::new(ProcessingQueue::Sqlite(
            hot::queue::sqlite::SqliteQueue::<TaskRequest>::new_at(
                "{hot:task}-box-wait".to_string(),
                queue_directory.clone(),
            )
            .unwrap()
            .with_serialization(Serialization::Json),
        ));
        let boxes = Arc::new(BoxRuntime::pending(executor::Backend::Docker));
        let coordinator = Arc::new(shutdown::TaskShutdownCoordinator::new());
        let publisher = Arc::new(
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap(),
        );
        let cache = Arc::new(BytecodeCache::new(directory.join("cache")));
        let usage_cache: UsageStatsCache = Arc::new(Mutex::new(HashMap::new()));
        let queued = |function: &str, args: serde_json::Value, task_type: &str| {
            let db = Arc::clone(&db);
            let function = function.to_string();
            let task_type = task_type.to_string();
            async move {
                let task_id = Uuid::now_v7();
                Task::insert(
                    &db,
                    &task_id,
                    &data.env_id,
                    &data.stream_id,
                    &data.build_id,
                    None,
                    &function,
                    Some(&args),
                    None,
                    &task_type,
                    60_000,
                    None,
                )
                .await
                .unwrap();
                let mut request =
                    synthesize_task_request_from_row(&Task::get(&db, &task_id).await.unwrap());
                request.org_id = Some(data.org_id.to_string());
                (task_id, request)
            }
        };
        let (box_task, box_request) = queued(
            hot::lang::hot::r#box::START_FUNCTION,
            serde_json::json!({"image": "alpine:3.21", "script": "true"}),
            "container",
        )
        .await;
        let (code_task, code_request) =
            queued("::boxwait/answer", serde_json::json!([]), "code").await;
        queue.enqueue(box_request).await.unwrap();
        queue.enqueue(code_request).await.unwrap();

        let execution_services = Arc::new(TaskExecutionServices::new(Arc::clone(&db), &conf).await);
        let deliver = || async {
            let lease = queue.claim_blocking().await.unwrap().unwrap();
            let timing = lease.timing();
            lease
                .process(|request: TaskRequest| {
                    process_task(
                        request,
                        Arc::clone(&db),
                        Arc::clone(&queue),
                        Arc::clone(&publisher),
                        Arc::clone(&cache),
                        Arc::new(hot::run_slots::RunSlots::new(1)),
                        Arc::new(Semaphore::new(1)),
                        Arc::new(Semaphore::new(1)),
                        resource_budget::ResourceBudget::new(1_024, 10_240),
                        conf.clone(),
                        None,
                        Arc::clone(&boxes),
                        Arc::new(directory.join("volumes")),
                        Arc::new(box_limits::BoxDefaults::default()),
                        Arc::clone(&usage_cache),
                        Arc::clone(&execution_services),
                        Arc::clone(&coordinator),
                        Arc::new(task_lease::NoopTaskLease),
                        timing,
                        "worker-test".to_string(),
                    )
                })
                .await
        };

        let activity_before = TASK_ACTIVITY.last_task_at();
        let deferred_at = chrono::Utc::now();
        let error = deliver().await.unwrap_err();
        // The processor loop logs this at debug, not as an error.
        assert!(is_box_task_deferral(error.as_ref(), &boxes), "{error}");
        let Some(hot::queue::QueueProcessingError::QueueError(inner)) =
            error.downcast_ref::<hot::queue::QueueProcessingError>()
        else {
            panic!("a deferral requeues the message: {error}");
        };
        let backoff = inner
            .downcast_ref::<QueueInfrastructureError>()
            .unwrap()
            .backoff();
        assert!(backoff >= BOX_BACKEND_RETRY, "{backoff:?}");
        assert_eq!(
            TASK_ACTIVITY.last_task_at(),
            activity_before,
            "a deferred delivery is no work on this host"
        );
        assert_eq!(boxes.deferred.load(Ordering::Relaxed), 1);

        // The row is untouched but for the reconciler's hold-off, which lasts
        // past the message's next delivery.
        let row = Task::get(&db, &box_task).await.unwrap();
        assert_eq!(row.task_status_id, TaskStatus::Queued.as_id());
        assert_eq!(row.worker_id, None);
        assert_eq!((row.retry_attempt, row.infra_retry_count), (0, 0));
        assert_eq!(row.timing, None, "nothing written before the deferral");
        let held_until = row.next_retry_at.unwrap();
        assert!(
            held_until
                >= deferred_at
                    + chrono::Duration::from_std(backoff).unwrap()
                    + chrono::Duration::seconds(30)
        );

        // The message is back in the queue, not acknowledged, with no retry
        // spent, and not due again before the backoff.
        let queue_file = std::fs::read_dir(&queue_directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "sqlite3"))
            .unwrap();
        let queue_db = sqlx::SqlitePool::connect(&format!("sqlite://{}", queue_file.display()))
            .await
            .unwrap();
        let (state, retry_count, available_at_ms): (i64, i64, i64) = sqlx::query_as(
            "SELECT state, retry_count, available_at_ms FROM queue_message \
             WHERE CAST(payload AS TEXT) LIKE ?",
        )
        .bind(format!("%{box_task}%"))
        .fetch_one(&queue_db)
        .await
        .unwrap();
        assert_eq!((state, retry_count), (0, 0), "ready, with no retry spent");
        assert!(
            available_at_ms
                >= deferred_at.timestamp_millis() + BOX_BACKEND_RETRY.as_millis() as i64
        );
        queue_db.close().await;

        // The code task, queued behind it, runs now.
        deliver().await.unwrap();
        let row = Task::get(&db, &code_task).await.unwrap();
        assert_eq!(
            row.task_status_id,
            TaskStatus::Completed.as_id(),
            "{:?}",
            row.result
        );
        assert!(TASK_ACTIVITY.last_task_at() >= deferred_at.timestamp() as u64);
        assert_eq!(
            Task::get(&db, &box_task).await.unwrap().task_status_id,
            TaskStatus::Queued.as_id()
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn box_tasks_wait_for_a_backend_that_did_not_answer_at_startup() {
        // The worker starts without an executor, and box tasks say why.
        let boxes = BoxRuntime::pending(executor::Backend::Docker);
        assert!(boxes.executor().is_none());
        assert_eq!(
            boxes.unavailable(),
            "Hot Box is unavailable on this task worker: the Docker daemon does not answer on this host"
        );

        // It keeps trying, and once the backend answers it runs the container
        // recovery startup skipped, and only then installs the executor: box
        // tasks still wait while recovery runs.
        let Some(answer) =
            docker_executor_or_skip("a backend that answers later is connected").await
        else {
            return;
        };
        let answer = std::sync::Mutex::new(Some(answer));
        let coordinator = shutdown::TaskShutdownCoordinator::new();
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let recovered = AtomicBool::new(false);
        connect_box_backend(
            &boxes,
            &coordinator,
            std::time::Duration::from_millis(1),
            || {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                let answered = if attempt < 2 {
                    None
                } else {
                    answer.lock().unwrap().take()
                };
                async move {
                    answered.ok_or_else(|| {
                        executor::ExecutorError::Connection("connection refused".to_string())
                    })
                }
            },
            |executor| {
                let recovered = &recovered;
                let boxes = &boxes;
                async move {
                    assert_eq!(executor.backend(), executor::Backend::Docker);
                    assert!(
                        boxes.executor().is_none(),
                        "box tasks wait until recovery is done"
                    );
                    recovered.store(true, Ordering::SeqCst);
                }
            },
        )
        .await;
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert!(recovered.load(Ordering::SeqCst));
        assert!(boxes.executor().is_some());

        // A backend that answers at startup needs no retry.
        let ready = BoxRuntime::ready(
            executor::Backend::Docker,
            docker_executor_or_skip("a backend that answers at startup is ready")
                .await
                .expect("the socket found above is still there"),
        );
        assert!(ready.executor().is_some());
    }

    #[test]
    fn only_same_major_newer_builds_wait_for_a_newer_runtime() {
        // Newer patch or minor of the runtime's major: a newer worker runs it.
        assert!(newer_runtime_of_major_runs(Some("3.0.2"), None, "3.0.1"));
        assert!(newer_runtime_of_major_runs(
            Some("3.1.0"),
            Some("3.1.0"),
            "3.0.1"
        ));
        // Another major: no task worker of this deployment runs it.
        assert!(!newer_runtime_of_major_runs(Some("4.0.0"), None, "3.0.1"));
        assert!(!newer_runtime_of_major_runs(Some("2.6.11"), None, "3.0.1"));
        assert!(!newer_runtime_of_major_runs(
            Some("3.0.2"),
            Some("4.0.0"),
            "3.0.1"
        ));
    }

    #[tokio::test]
    async fn container_task_runs_finish_with_their_task() {
        use hot::db::run::{Run, RunStatus, RunType};
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let db = db.with_scope(DatabaseScope::Environment {
            org_id: data.org_id,
            env_id: data.env_id,
        });
        for (status, run_status) in [
            (TaskStatus::Completed, RunStatus::Succeeded),
            (TaskStatus::Failed, RunStatus::Failed),
            (TaskStatus::TimedOut, RunStatus::Failed),
            (TaskStatus::Cancelled, RunStatus::Cancelled),
        ] {
            let task_id = Uuid::now_v7();
            Task::insert(
                &db,
                &task_id,
                &data.env_id,
                &data.stream_id,
                &data.build_id,
                Some(&data.run_id),
                hot::lang::hot::r#box::START_FUNCTION,
                None,
                None,
                "container",
                60_000,
                None,
            )
            .await
            .unwrap();
            // A task that failed before its claim has no run to finish.
            finish_container_task_run(&db, data.env_id, task_id).await;

            assert!(
                Task::claim_for_worker(&db, &task_id, "owner")
                    .await
                    .unwrap()
            );
            Run::ensure_run_exists(
                &db,
                &task_id,
                &data.env_id,
                &data.stream_id,
                Some(&data.build_id),
                RunType::Task.as_id(),
                Some(&data.run_id),
                &data.user_id,
                None,
            )
            .await
            .unwrap();
            Task::set_run_id(&db, &task_id, &task_id).await.unwrap();
            finish_container_task_run(&db, data.env_id, task_id).await;
            assert_eq!(
                Run::get_run(&db, &task_id).await.unwrap().status_id,
                RunStatus::Running.as_id(),
                "a running task keeps its run running"
            );

            if status == TaskStatus::Cancelled {
                assert!(Task::cancel(&db, &task_id, &data.env_id).await.unwrap());
            } else {
                assert!(
                    Task::complete(&db, &task_id, &status, None, None, Some("owner"))
                        .await
                        .unwrap()
                );
            }
            finish_container_task_run(&db, data.env_id, task_id).await;
            let run = Run::get_run(&db, &task_id).await.unwrap();
            assert_eq!(run.status_id, run_status.as_id(), "{}", status.as_str());
            assert!(run.stop_time.is_some());
        }
    }

    /// Run on a Docker host:
    /// `cargo test -p hot_task_worker docker_container_watch -- --ignored`
    #[tokio::test]
    #[ignore = "requires a local Docker daemon and may pull alpine:3.21"]
    async fn docker_container_watch_stops_for_a_cancel_and_sees_exits_before_the_deadline() {
        let executor = executor::BoxExecutor::new(executor::Backend::Docker, 2, 5, None, None)
            .await
            .unwrap();
        let db = Arc::new(hot::db::test_db().await);
        let publisher = Arc::new(
            StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false).unwrap(),
        );
        let env_id = Uuid::now_v7();
        let task_id = Uuid::now_v7();
        Task::insert(
            &db,
            &task_id,
            &env_id,
            &Uuid::now_v7(),
            &Uuid::now_v7(),
            None,
            hot::lang::hot::r#box::START_FUNCTION,
            None,
            None,
            "container",
            60_000,
            None,
        )
        .await
        .unwrap();
        assert!(
            Task::claim_for_worker(&db, &task_id, "owner")
                .await
                .unwrap()
        );
        let start = |script: &'static str| {
            let executor = &executor;
            let trace = task_id.to_string();
            async move {
                let mut timings = executor::ContainerTimings::default();
                executor
                    .create_and_start(
                        "alpine:3.21",
                        Some(vec!["sh".into(), "-c".into(), script.into()]),
                        None,
                        Some(&trace),
                        None,
                        None,
                        tokio::time::Instant::now() + std::time::Duration::from_secs(60),
                        &mut timings,
                    )
                    .await
                    .unwrap()
            }
        };
        let far = || tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        let cancel = container_cancel::CancelWatch::start(
            Arc::clone(&db),
            Arc::clone(&publisher),
            task_id,
            env_id,
        );

        // An exit is seen as it happens, not at the next 30 s poll.
        let container = start("sleep 1; exit 3").await;
        let watched_at = std::time::Instant::now();
        let watched = watch_docker_container(
            &executor,
            &container,
            &task_id,
            far(),
            &cancel,
            std::time::Duration::from_secs(30),
        )
        .await;
        assert_eq!(watched, DockerWatch::Exited(3));
        assert!(watched_at.elapsed() < std::time::Duration::from_secs(10));
        executor.kill_and_remove(&container).await;

        // The deadline still stops a container that runs on.
        let container = start("sleep 60").await;
        let watched = watch_docker_container(
            &executor,
            &container,
            &task_id,
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            &cancel,
            DOCKER_POLL_INTERVAL,
        )
        .await;
        assert_eq!(watched, DockerWatch::DeadlineExceeded);
        executor.kill_and_remove(&container).await;

        // `::hot::task/cancel` stops it within moments.
        let container = start("sleep 60").await;
        let canceller = {
            let db = Arc::clone(&db);
            let publisher = Arc::clone(&publisher);
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                assert!(Task::cancel(&db, &task_id, &env_id).await.unwrap());
                publisher
                    .publish(StreamEvent::TaskMessage {
                        task_id: task_id.to_string(),
                        env_id: Some(env_id),
                        payload: serde_json::json!({"$cancel": true}),
                    })
                    .await
                    .unwrap();
            })
        };
        let watched_at = std::time::Instant::now();
        let watched = watch_docker_container(
            &executor,
            &container,
            &task_id,
            far(),
            &cancel,
            DOCKER_POLL_INTERVAL,
        )
        .await;
        canceller.await.unwrap();
        assert_eq!(watched, DockerWatch::Cancelled);
        assert!(watched_at.elapsed() < std::time::Duration::from_secs(5));
        kill_and_remove_with_timeout(&executor, &container, Some(&task_id)).await;
        assert!(cancellation_quota::runtime_stopped(&executor, &container).await);
    }

    #[test]
    fn bundle_mount_container_path_validation() {
        // Valid paths
        for valid in [
            "/app",
            "/app/config.json",
            "/workspace/models/v1",
            "/opt/hot/assets",
            "/usr/local/bin/custom-tool",
            "/data-extra/file",
            "/etcetera/foo",
        ] {
            assert!(
                validate_bundle_mount_container_path(valid).is_ok(),
                "expected {valid:?} to be valid"
            );
        }

        // Rejected paths
        for invalid in [
            "",
            "app",
            "relative/path",
            "/",
            "///",
            "/app\0evil",
            "/app:rw",
            "/app/./sub",
            "/app/../etc",
            "/app/..",
            "/.",
            "/..",
            "/data",
            "/data/",
            "/data/seed",
            "/tmp",
            "/tmp/sub",
            "/hot",
            "/hot/sockets",
            "/hot/sockets/hotbox.sock",
            "/usr/local/bin",
            "/usr/local/bin/hotbox",
            "/usr/local/bin/hotbox/sub",
            "/etc",
            "/etc/passwd",
            "//etc/shadow",
            "/proc",
            "/proc/self",
            "/sys",
            "/sys/fs/cgroup",
            "/dev",
            "/dev/null",
        ] {
            assert!(
                validate_bundle_mount_container_path(invalid).is_err(),
                "expected {invalid:?} to be rejected"
            );
        }
    }

    #[test]
    fn bind_mount_source_allows_only_a_windows_drive_colon() {
        assert_eq!(
            bind_mount_source("/srv/b/resources/cfg", false),
            Some("/srv/b/resources/cfg")
        );
        assert_eq!(bind_mount_source("/srv/a:b/cfg", false), None);
        assert_eq!(bind_mount_source("/srv/a\0b", false), None);
        // A drive path on Unix is just a path with a colon.
        assert_eq!(bind_mount_source(r"C:\b\cfg", false), None);

        assert_eq!(
            bind_mount_source(r"\\?\C:\b\resources\cfg", true),
            Some(r"C:\b\resources\cfg")
        );
        assert_eq!(bind_mount_source(r"D:\b\cfg", true), Some(r"D:\b\cfg"));
        assert_eq!(bind_mount_source(r"\\?\C:\b\a:b", true), None);
        assert_eq!(bind_mount_source(r"\\?\C:", true), None);
        assert_eq!(
            bind_mount_source(r"\\?\UNC\host\share\cfg", true),
            Some(r"\\?\UNC\host\share\cfg")
        );
        assert_eq!(bind_mount_source("C:\\b\\a\0", true), None);
    }

    #[test]
    fn bundle_resource_mount_is_always_readonly_and_validated() {
        let dir_path = std::env::temp_dir().join(format!("hot-c8-{}", Uuid::new_v4().simple()));
        let resources_root = dir_path.join("resources");
        std::fs::create_dir_all(resources_root.join("cfg")).unwrap();
        std::fs::write(resources_root.join("cfg/app.toml"), "ok").unwrap();
        std::fs::write(dir_path.join("secret.txt"), "nope").unwrap();

        // Even if args_json asks for readonly: false, worker forces :ro.
        let rw_request = serde_json::json!({
            "container_path": "/app/cfg",
            "resource_path": "cfg",
            "readonly": false
        });
        let (bind, container_path, resource_path) =
            resolve_bundle_resource_bind(&resources_root, &rw_request).unwrap();
        assert_eq!(container_path, "/app/cfg");
        assert_eq!(resource_path, "cfg");
        assert!(
            bind.ends_with(":/app/cfg:ro"),
            "bundle resource mounts must always be :ro, got {bind}"
        );

        // Traversal outside resources/ is rejected.
        let escape = serde_json::json!({
            "container_path": "/app/secret",
            "resource_path": "../secret.txt",
            "readonly": true
        });
        assert!(resolve_bundle_resource_bind(&resources_root, &escape).is_err());

        // Reserved container path is rejected.
        let reserved = serde_json::json!({
            "container_path": "/etc/cfg",
            "resource_path": "cfg",
            "readonly": true
        });
        assert!(resolve_bundle_resource_bind(&resources_root, &reserved).is_err());

        // Docker bind-option injection via ':' is rejected.
        let colon_inject = serde_json::json!({
            "container_path": "/app:rw",
            "resource_path": "cfg",
            "readonly": true
        });
        assert!(resolve_bundle_resource_bind(&resources_root, &colon_inject).is_err());

        let _ = std::fs::remove_dir_all(&dir_path);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn build_container_extras_binds_only_per_task_socket_dir() {
        let task_id = Uuid::new_v4();
        let socket_base = std::path::PathBuf::from(format!("/tmp/hbx-ex-{}", task_id.simple()));
        let sockets_root = socket_base.join("sockets");
        let db = hot::db::test_db().await;
        let storage = hot::file_storage::file_storage_from_config(&hot::val!({}))
            .await
            .unwrap();
        let ctx = file_server::FileServerContext {
            org_id: Uuid::nil(),
            env_id: Uuid::nil(),
            user_id: Uuid::nil(),
            run_id: None,
            auth_token: "test-tok".to_string(),
            db: Arc::new(db),
            storage: Arc::from(storage),
            file_max_bytes_conf: None,
        };
        let handle = file_server::start(&task_id, &sockets_root, ctx)
            .await
            .unwrap();
        let extras = build_container_extras(Some(&handle), None, executor::Backend::Docker);

        let expected_socket = sockets_root.join(task_id.to_string()).join("hotbox.sock");
        let expected_bind = format!(
            "{}:/hot/sockets/hotbox.sock:rw",
            expected_socket.to_string_lossy()
        );
        assert!(
            extras.binds.contains(&expected_bind),
            "expected per-task socket bind {expected_bind}, got {:?}",
            extras.binds
        );
        assert!(
            extras
                .extra_env
                .contains(&"HOTBOX_SOCKET=/hot/sockets/hotbox.sock".to_string()),
            "expected HOTBOX_SOCKET=/hot/sockets/hotbox.sock, got {:?}",
            extras.extra_env
        );

        handle.shutdown().await;
        let _ = std::fs::remove_dir_all(&socket_base);
    }

    #[tokio::test]
    async fn cleanup_stale_data_volumes_preserves_sockets_and_adopted_volumes() {
        let base_path = std::env::temp_dir().join(format!("hot-h24-{}", Uuid::new_v4().simple()));
        let sockets_dir = base_path.join("sockets");
        let adopted_by_path = base_path.join("adopted-path-vol");
        let adopted_mnt_vol = base_path.join("adopted-mnt-vol");
        let adopted_task_id = Uuid::new_v4();
        let adopted_by_task = base_path.join(format!("{adopted_task_id}-abc123"));
        let stale_vol = base_path.join("stale-dead-vol");

        std::fs::create_dir_all(sockets_dir.join("task-1")).unwrap();
        let abandoned_socket_dir = sockets_dir.join("task-2.removing-0a1b2c");
        std::fs::create_dir_all(&abandoned_socket_dir).unwrap();
        std::fs::create_dir_all(&adopted_by_path).unwrap();
        std::fs::create_dir_all(adopted_mnt_vol.join("mnt")).unwrap();
        std::fs::create_dir_all(&adopted_by_task).unwrap();
        std::fs::create_dir_all(&stale_vol).unwrap();

        let mut protected_paths = std::collections::HashSet::new();
        protected_paths.insert(adopted_by_path.clone());
        protected_paths.insert(adopted_mnt_vol.join("mnt"));
        let mut protected_task_ids = std::collections::HashSet::new();
        protected_task_ids.insert(adopted_task_id);

        cleanup_stale_data_volumes(&base_path, &protected_paths, &protected_task_ids).await;

        assert!(sockets_dir.exists(), "sockets/ must be preserved");
        assert!(
            sockets_dir.join("task-1").exists(),
            "a task's socket directory must be preserved"
        );
        assert!(
            !abandoned_socket_dir.exists(),
            "a socket directory left half removed must be cleaned up"
        );
        assert!(
            adopted_by_path.exists(),
            "volume matching protected mount path must be preserved"
        );
        assert!(
            adopted_mnt_vol.exists(),
            "volume whose /mnt matches protected mount path must be preserved"
        );
        assert!(
            adopted_by_task.exists(),
            "volume matching adopted task_id prefix must be preserved"
        );
        assert!(
            !stale_vol.exists(),
            "unreferenced stale volume must be removed"
        );

        let _ = std::fs::remove_dir_all(&base_path);
    }

    #[tokio::test]
    async fn task_execution_services_caches_by_tenant_and_evicts_lru() {
        let db = Arc::new(hot::db::test_db().await);
        let dir = std::env::temp_dir().join(format!("hot-exec-svc-{}", Uuid::now_v7().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let conf = val!({
            "worker": {
                "tenant-service-cache-max-entries": 2i64,
            },
            "file-storage": {
                "type": "local",
                "base-dir": dir.to_string_lossy().to_string(),
            },
            "blob": {
                "mode": "service",
            },
        });
        let services = TaskExecutionServices::new(Arc::clone(&db), &conf).await;

        let fs1 = services.file_storage().await.expect("local file storage");
        let fs2 = services
            .file_storage()
            .await
            .expect("cached local file storage");
        assert!(Arc::ptr_eq(&fs1, &fs2), "file_storage must be shared");

        let (org_a, env_a) = (Uuid::now_v7(), Uuid::now_v7());
        let (org_b, env_b) = (Uuid::now_v7(), Uuid::now_v7());
        let (org_c, env_c) = (Uuid::now_v7(), Uuid::now_v7());

        let scoped_a = Arc::new(db.with_scope(DatabaseScope::Environment {
            org_id: org_a,
            env_id: env_a,
        }));
        assert!(services.blob_store_for(&scoped_a).await.is_some());

        let store_a1 = services.store_for(&conf, org_a, env_a).await.unwrap();
        let store_a2 = services.store_for(&conf, org_a, env_a).await.unwrap();
        assert!(
            Arc::ptr_eq(&store_a1, &store_a2),
            "same tenant must reuse cached store"
        );

        let store_b = services.store_for(&conf, org_b, env_b).await.unwrap();
        assert!(
            !Arc::ptr_eq(&store_a1, &store_b),
            "distinct tenants must never share a store instance"
        );

        // Touch tenant A so tenant B is oldest, then insert tenant C (cap = 2).
        let _ = services.store_for(&conf, org_a, env_a).await.unwrap();
        let _store_c = services.store_for(&conf, org_c, env_c).await.unwrap();
        assert_eq!(services.stores.lock().await.len(), 2);

        let store_a3 = services.store_for(&conf, org_a, env_a).await.unwrap();
        assert!(
            Arc::ptr_eq(&store_a1, &store_a3),
            "recently used tenant A must remain cached"
        );
        let store_b2 = services.store_for(&conf, org_b, env_b).await.unwrap();
        assert!(
            !Arc::ptr_eq(&store_b, &store_b2),
            "oldest tenant B must have been evicted by LRU cap"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn task_execution_services_lazily_recovers_after_startup_storage_failure() {
        let db = Arc::new(hot::db::test_db().await);
        let dir =
            std::env::temp_dir().join(format!("hot-exec-svc-recover-{}", Uuid::now_v7().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let conf = val!({
            "file": {
                "storage": {
                    "type": "local",
                    "path": dir.to_string_lossy().to_string(),
                }
            },
            "blob": {
                "mode": "service",
            },
        });
        let services = TaskExecutionServices::new(Arc::clone(&db), &conf).await;
        // Simulate a transient startup init failure leaving `file_storage` empty.
        *services.file_storage.write().await = None;

        let recovered1 = services
            .file_storage()
            .await
            .expect("lazy retry must recover file_storage");
        let recovered2 = services
            .file_storage()
            .await
            .expect("subsequent calls must reuse recovered file_storage");
        assert!(Arc::ptr_eq(&recovered1, &recovered2));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
