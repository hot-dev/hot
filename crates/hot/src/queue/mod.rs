use crate::data::serialization::Serialization;
use crate::val::{Val, val};
use async_trait::async_trait;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io::Read;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

pub mod admin;
pub mod mem;
pub mod sqlite;
pub mod streams;

pub use admin::QueueAdmin;

static QUEUE_METRICS_ENABLED: AtomicBool = AtomicBool::new(true);
static QUEUE_WAIT_TARGET_P99_MS: AtomicU64 = AtomicU64::new(1_000);

pub fn set_metrics_enabled(enabled: bool) {
    QUEUE_METRICS_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn set_wait_target_p99_ms(target_ms: u64) {
    QUEUE_WAIT_TARGET_P99_MS.store(target_ms, Ordering::Relaxed);
}

pub(crate) fn queue_timing_enabled() -> bool {
    QUEUE_METRICS_ENABLED.load(Ordering::Relaxed)
}

pub(crate) fn queue_wait_target_p99_ms() -> u64 {
    QUEUE_WAIT_TARGET_P99_MS.load(Ordering::Relaxed)
}

#[derive(Debug, PartialEq, Clone, Copy, Default)]
pub enum QueueType {
    Memory, // In-process channel-backed queue (single process only)
    #[default]
    Sqlite, // Project-local durable queue with in-process fast notifications
    Redis,  // Redis-backed queue (multi-process / production)
}

/// A persisted queue message returned while recovering expired leases.
#[derive(Debug, Clone)]
pub struct RecoveredQueueMessage {
    payload: Vec<u8>,
    serialization: Serialization,
}

impl RecoveredQueueMessage {
    pub(crate) fn new(payload: Vec<u8>, serialization: Serialization) -> Self {
        Self {
            payload,
            serialization,
        }
    }

    pub fn decode<T: serde::de::DeserializeOwned>(&self) -> Result<T, String> {
        match self.serialization {
            Serialization::Json => {
                serde_json::from_slice(&self.payload).map_err(|error| error.to_string())
            }
            Serialization::ZstdJson => {
                let mut json = Vec::new();
                zstd::Decoder::new(self.payload.as_slice())
                    .map_err(|error| error.to_string())?
                    .read_to_end(&mut json)
                    .map_err(|error| error.to_string())?;
                serde_json::from_slice(&json).map_err(|error| error.to_string())
            }
        }
    }

    pub fn payload(&self) -> &[u8] {
        &self.payload
    }
}

/// Result of recovering queue messages whose processing leases expired.
#[derive(Debug, Default)]
pub struct OrphanRecovery {
    /// Number of messages made available for another processing attempt.
    pub requeued_count: usize,
    /// Requeued messages available to backends that can return their payloads.
    pub requeued_messages: Vec<RecoveredQueueMessage>,
    /// Messages moved to the durable dead-letter state during this recovery.
    pub dead_lettered_messages: Vec<RecoveredQueueMessage>,
}

impl OrphanRecovery {
    pub fn total_count(&self) -> usize {
        self.requeued_count + self.dead_lettered_messages.len()
    }
}

impl fmt::Display for QueueType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QueueType::Memory => write!(f, "memory"),
            QueueType::Sqlite => write!(f, "sqlite"),
            QueueType::Redis => write!(f, "redis"),
        }
    }
}

impl FromStr for QueueType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "memory" | "mem" => Ok(QueueType::Memory),
            "sqlite" => Ok(QueueType::Sqlite),
            "redis" => Ok(QueueType::Redis),
            _ => Err(format!("Invalid queue type: {}", s)),
        }
    }
}

#[derive(Debug)]
pub enum QueueProcessingError {
    QueueError(Box<dyn Error + Send + Sync>),
    WorkerError(Box<dyn Error + Send + Sync>),
    RetryLimitExceeded,
    /// The item exhausted its retries and was moved to the dead-letter
    /// queue. Carries the payload for callers that must settle what earlier
    /// deliveries left behind, such as runs a crashed worker left running.
    DeadLettered(RecoveredQueueMessage),
}

impl std::fmt::Display for QueueProcessingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::QueueError(e) => write!(f, "Queue error: {}", e),
            Self::WorkerError(e) => write!(f, "Worker error: {}", e),
            Self::RetryLimitExceeded => write!(f, "Retry limit exceeded"),
            Self::DeadLettered(_) => {
                write!(f, "Retry limit exceeded; moved to the dead-letter queue")
            }
        }
    }
}

impl std::error::Error for QueueProcessingError {}

#[derive(Debug)]
pub struct QueueInfrastructureError {
    message: String,
    backoff: Duration,
    wake_key: Option<String>,
}

impl QueueInfrastructureError {
    pub fn new(message: impl Into<String>, backoff: Duration) -> Self {
        Self {
            message: message.into(),
            backoff,
            wake_key: None,
        }
    }

    /// Name the message, so [`ProcessingQueue::wake_deferred`] can end its
    /// backoff early.
    pub fn with_wake_key(mut self, key: impl Into<String>) -> Self {
        self.wake_key = Some(key.into());
        self
    }

    pub fn backoff(&self) -> Duration {
        self.backoff
    }

    pub fn wake_key(&self) -> Option<&str> {
        self.wake_key.as_deref()
    }
}

impl std::fmt::Display for QueueInfrastructureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for QueueInfrastructureError {}

/// Trait for stream-level cleanup operations (consumer pruning, stream trimming).
/// Not parameterised on item type so callers can clean up heterogeneous queues uniformly.
#[async_trait]
pub trait StreamCleanup: Send + Sync {
    /// Remove stale consumers and trim old entries.
    /// Returns (consumers_removed, entries_trimmed).
    async fn cleanup_streams(&self) -> Result<(usize, usize), Box<dyn Error + Send + Sync>>;

    /// Reclaim orphaned messages (delivered to a now-dead consumer but never
    /// ACKed) into this consumer. Returns the number of messages reclaimed.
    /// For Memory queues this is a no-op returning 0.
    async fn reclaim_orphans(&self) -> Result<usize, Box<dyn Error + Send + Sync>>;
}

/// Trait for consumer lifecycle management (graceful unregistration).
#[async_trait]
pub trait ConsumerLifecycle: Send + Sync {
    /// Unregister this consumer from the group on graceful shutdown.
    async fn unregister_consumer(&self) -> Result<(), Box<dyn Error + Send + Sync>>;
}

#[async_trait]
pub trait Queue<T>: Send + Sync {
    async fn enqueue(&self, item: T) -> Result<(), Box<dyn Error + Send + Sync>>;
    async fn dequeue(&self) -> Result<Option<T>, Box<dyn Error + Send + Sync>>;
    async fn len(&self) -> Result<usize, Box<dyn Error + Send + Sync>>;
    async fn is_empty(&self) -> Result<bool, Box<dyn Error + Send + Sync>> {
        Ok(self.len().await? == 0)
    }

    /// Move an item to a dead letter queue after it has failed processing too many times
    async fn move_to_dead_letter_queue(
        &self,
        item: T,
        reason: String,
    ) -> Result<(), Box<dyn Error + Send + Sync>>;
}

/// Delays between enqueue attempts of a handler's `send()` or an API publish
/// (see `enqueue_with_retries`). They fit the 5 s a one-shot CLI command waits
/// for its pending enqueues on shutdown.
pub const PUBLISH_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(3),
];

/// Enqueue `item`, trying again after each of `delays` while it fails. For
/// producers whose enqueue is the only copy of the work, such as a handler's
/// `send()` or an API publish (the event row is already written) or a
/// scheduled run: a Redis restart or failover otherwise loses it. The Redis
/// queue already resends once on a fresh connection when its cached one was
/// dropped; these retries cover a server that takes a moment to come back.
pub async fn enqueue_with_retries<T, Q>(
    queue: &Q,
    item: T,
    delays: &[Duration],
) -> Result<(), Box<dyn Error + Send + Sync>>
where
    T: Clone,
    Q: Queue<T> + ?Sized,
{
    enqueue_with_retries_mut(queue, item, delays, |_| {}).await
}

/// Like [`enqueue_with_retries`], invoking `on_retry` before each retry attempt
/// (attempt >= 2) so callers can annotate retried messages (for example stamping
/// `may_repeat` only when an earlier attempt may already have landed).
pub async fn enqueue_with_retries_mut<T, Q, F>(
    queue: &Q,
    mut item: T,
    delays: &[Duration],
    mut on_retry: F,
) -> Result<(), Box<dyn Error + Send + Sync>>
where
    T: Clone,
    Q: Queue<T> + ?Sized,
    F: FnMut(&mut T),
{
    let mut delays = delays.iter();
    loop {
        match queue.enqueue(item.clone()).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                let Some(delay) = delays.next() else {
                    return Err(error);
                };
                on_retry(&mut item);
                tracing::warn!(
                    "Enqueue failed, retrying in {} ms: {}",
                    delay.as_millis(),
                    error
                );
                tokio::time::sleep(*delay).await;
            }
        }
    }
}

/// A queue whose `enqueue` retries after each of its delays (see
/// `enqueue_with_retries`); everything else goes straight to the inner queue.
pub struct RetryingEnqueue<T> {
    inner: Arc<dyn Queue<T>>,
    delays: Vec<Duration>,
}

impl<T> RetryingEnqueue<T> {
    pub fn new(inner: Arc<dyn Queue<T>>, delays: Vec<Duration>) -> Self {
        Self { inner, delays }
    }
}

#[async_trait]
impl<T: Clone + Send + Sync + 'static> Queue<T> for RetryingEnqueue<T> {
    async fn enqueue(&self, item: T) -> Result<(), Box<dyn Error + Send + Sync>> {
        enqueue_with_retries(&*self.inner, item, &self.delays).await
    }

    async fn dequeue(&self) -> Result<Option<T>, Box<dyn Error + Send + Sync>> {
        self.inner.dequeue().await
    }

    async fn len(&self) -> Result<usize, Box<dyn Error + Send + Sync>> {
        self.inner.len().await
    }

    async fn move_to_dead_letter_queue(
        &self,
        item: T,
        reason: String,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.inner.move_to_dead_letter_queue(item, reason).await
    }
}

/// A trait for safely processing queue items with automatic retry handling.
/// This is separated from the main Queue trait to maintain dyn compatibility.
#[async_trait]
pub trait QueueProcessor<T>: Queue<T> {
    /// Safely processes a queue item with the provided worker function.
    /// If the worker function fails, the item will be re-enqueued.
    ///
    /// # Arguments
    /// * `worker` - A function that takes an item and returns a future that resolves to a result
    ///
    /// # Returns
    /// * `Ok(Some(R))` - If the worker successfully processed an item
    /// * `Ok(None)` - If there was no item to process
    /// * `Err(e)` - If there was an error during processing
    async fn dequeue_and_work<F, Fut, R>(
        &self,
        worker: F,
    ) -> Result<Option<R>, Box<dyn Error + Send + Sync>>
    where
        F: FnOnce(T) -> Fut + Send,
        Fut: Future<Output = Result<R, Box<dyn Error + Send + Sync>>> + Send,
        R: Send + Sync;
}

/// Helper function to create a Queue that uses a specific queue type
///
/// # Arguments
/// * `queue_type` - The type of queue to create (Memory, SQLite, or Redis)
/// * `queue_name` - The name of the queue
/// * `redis_uri` - Optional Redis URL (only used for Redis queue type)
/// * `redis_cluster` - Whether to use Redis cluster mode (default: false)
/// * `serialization` - Serialization format to use
///
/// # Returns
/// * `Arc<dyn Queue<T>>` - A trait object that can be used for basic queue operations
pub fn create_queue<T>(
    queue_type: QueueType,
    queue_name: String,
    redis_uri: Option<String>,
    serialization: Serialization,
) -> Result<Arc<dyn Queue<T> + Send + Sync + 'static>, Box<dyn Error + Send + Sync>>
where
    T: Send + Sync + serde::Serialize + serde::de::DeserializeOwned + 'static,
{
    create_queue_with_cluster(queue_type, queue_name, redis_uri, false, serialization)
}

/// Helper function to create a Queue with optional cluster mode support
///
/// # Arguments
/// * `queue_type` - The type of queue to create (Memory, SQLite, or Redis)
/// * `queue_name` - The name of the queue
/// * `redis_uri` - Optional Redis URL (only used for Redis queue type)
/// * `redis_cluster` - Whether to use Redis cluster mode (default: false)
/// * `serialization` - Serialization format to use
///
/// # Returns
/// * `Arc<dyn Queue<T>>` - A trait object that can be used for basic queue operations
pub fn create_queue_with_cluster<T>(
    queue_type: QueueType,
    queue_name: String,
    redis_uri: Option<String>,
    redis_cluster: bool,
    serialization: Serialization,
) -> Result<Arc<dyn Queue<T> + Send + Sync + 'static>, Box<dyn Error + Send + Sync>>
where
    T: Send + Sync + serde::Serialize + serde::de::DeserializeOwned + 'static,
{
    match queue_type {
        QueueType::Memory => {
            let queue = mem::MemQueue::<T>::new(queue_name)?.with_serialization(serialization);
            Ok(Arc::new(queue))
        }
        QueueType::Sqlite => {
            let queue =
                sqlite::SqliteQueue::<T>::new(queue_name)?.with_serialization(serialization);
            Ok(Arc::new(queue))
        }
        QueueType::Redis => {
            let url = redis_uri.unwrap_or_else(|| "redis://127.0.0.1/".to_string());

            // Initialize Rustls crypto provider if using TLS (rediss://)
            if url.starts_with("rediss://") {
                crate::redis::init_crypto_provider();
            }

            // Check if cluster mode is enabled or auto-detect from URI
            let is_cluster = redis_cluster || crate::redis::is_cluster_uri(&url);

            if is_cluster {
                tracing::debug!("Creating Redis Streams cluster queue for: {}", queue_name);
                let client = ::redis::cluster::ClusterClient::new(vec![url.as_str()])?;
                let queue = streams::RedisStreamQueue::<T>::new_cluster(client, queue_name)
                    .with_serialization(serialization);
                Ok(Arc::new(queue))
            } else {
                tracing::debug!(
                    "Creating Redis Streams standalone queue for: {}",
                    queue_name
                );
                let client = crate::redis::client(url.as_str())?;
                let queue = streams::RedisStreamQueue::<T>::new(client, queue_name)
                    .with_serialization(serialization);
                Ok(Arc::new(queue))
            }
        }
    }
}

/// Helper function to create a queue implementation with processing capabilities.
/// This returns a concrete type rather than a trait object, since QueueProcessor
/// cannot be turned into a trait object due to its generic methods.
///
/// # Arguments
/// * `queue_type` - The type of queue to create (Memory, SQLite, or Redis)
/// * `queue_name` - The name of the queue
/// * `redis_uri` - Optional Redis URL (only used for Redis queue type)
/// * `serialization` - Serialization format to use
///
/// # Returns
/// * A specific queue implementation that implements QueueProcessor
pub enum ProcessingQueue<T> {
    Memory(mem::MemQueue<T>),
    Sqlite(sqlite::SqliteQueue<T>),
    Redis(Box<streams::RedisStreamQueue<T>>),
}

pub enum ProcessingQueueLease<T>
where
    T: Send + Sync + serde::Serialize + serde::de::DeserializeOwned + Clone + 'static,
{
    Memory(mem::MemQueueLease<T>),
    Sqlite(sqlite::SqliteQueueLease<T>),
    Redis(Box<streams::RedisQueueLease<T>>),
}

#[derive(Clone, Copy, Debug)]
pub struct QueueLeaseTiming {
    /// Timestamp captured when Redis/memory handed the item to the claimer.
    pub claimed_at: chrono::DateTime<chrono::Utc>,
    /// Redis XADD timestamp. Memory queues do not expose a wall-clock enqueue
    /// timestamp, so this is None for that backend.
    pub enqueued_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Backend queue residence measured at claim time.
    pub queue_wait: std::time::Duration,
    /// True when this claim came from a backend retry/reclaim path. In that
    /// case queue_wait is the item's age, not a fresh queue residence.
    pub redelivered: bool,
    /// The part of `queue_wait` the item spent in this process after the
    /// backend delivered it and before a claimer took it: the Redis prefetch
    /// buffer. `None` on backends that claim one item at a time.
    pub buffered: Option<std::time::Duration>,
}

impl<T> ProcessingQueueLease<T>
where
    T: Send + Sync + serde::Serialize + serde::de::DeserializeOwned + Clone + 'static,
{
    pub fn timing(&self) -> QueueLeaseTiming {
        match self {
            ProcessingQueueLease::Memory(lease) => lease.timing(),
            ProcessingQueueLease::Sqlite(lease) => lease.timing(),
            ProcessingQueueLease::Redis(lease) => lease.timing(),
        }
    }

    /// Whether this delivery takes over from one that never settled: the
    /// worker that held the message stopped (crashed, or lost its lease)
    /// while processing it, maybe because of it.
    pub fn recovered(&self) -> bool {
        match self {
            ProcessingQueueLease::Memory(_) => false,
            ProcessingQueueLease::Sqlite(lease) => lease.recovered(),
            ProcessingQueueLease::Redis(lease) => lease.reclaimed(),
        }
    }

    /// Whether a counted failure of this delivery exhausts the message's
    /// retries. False when the backend can't tell.
    pub fn last_attempt(&self) -> bool {
        match self {
            ProcessingQueueLease::Memory(lease) => lease.last_attempt(),
            ProcessingQueueLease::Sqlite(lease) => lease.last_attempt(),
            ProcessingQueueLease::Redis(_) => false,
        }
    }

    /// Deliveries of this message that already counted toward its retry
    /// limit: 0 for a first delivery. On Redis this is the count carried
    /// across counted infrastructure retries (a lower bound: a pending
    /// entry's own redeliveries are counted only as it is processed).
    pub fn prior_attempts(&self) -> usize {
        match self {
            ProcessingQueueLease::Memory(lease) => lease.prior_attempts(),
            ProcessingQueueLease::Sqlite(lease) => lease.prior_attempts(),
            ProcessingQueueLease::Redis(lease) => lease.prior_attempts(),
        }
    }

    /// A handle that records, in the queue's own storage, that this
    /// delivery's message is processing alone in its worker. Then, if the
    /// worker stops, the stop is the message's fault and counts toward its
    /// retry limit (see `SqliteQueue::with_crash_quarantine`). None for
    /// backends that count every stop.
    pub fn sole_delivery_marker(&self) -> Option<SoleDeliveryMarker> {
        match self {
            ProcessingQueueLease::Sqlite(lease) => lease.sole_delivery_marker(),
            ProcessingQueueLease::Memory(_) | ProcessingQueueLease::Redis(_) => None,
        }
    }

    pub async fn process<F, Fut, R>(
        self,
        worker: F,
    ) -> Result<Option<R>, Box<dyn Error + Send + Sync>>
    where
        F: FnOnce(T) -> Fut + Send,
        Fut: Future<Output = Result<R, Box<dyn Error + Send + Sync>>> + Send,
        R: Send + Sync,
    {
        match self {
            ProcessingQueueLease::Memory(lease) => lease.process(worker).await,
            ProcessingQueueLease::Sqlite(lease) => lease.process(worker).await,
            ProcessingQueueLease::Redis(lease) => lease.process(worker).await,
        }
    }

    /// On shutdown, give up this delivery without starting it. Returns
    /// whether the queue took it back for another worker to claim at once,
    /// with no attempt spent and its next delivery marked redelivered.
    ///
    /// Only a delivery that is the message's own to start is handed back.
    /// One that takes over from a delivery that never settled
    /// ([`recovered`](Self::recovered)) may be what stopped the worker that
    /// held it, and a handover would make it an ordinary delivery again. It
    /// stays claimed instead (false) until the queue's orphan recovery
    /// takes it, still recovered and with its attempts counted. The same
    /// goes for a Redis delivery this consumer no longer owns, which another
    /// worker may be running.
    ///
    /// A handover never dead-letters the message: it fails no attempt.
    pub async fn hand_back_unstarted(self) -> Result<bool, Box<dyn Error + Send + Sync>> {
        match self {
            ProcessingQueueLease::Redis(lease) => lease
                .hand_back_unstarted()
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
            ProcessingQueueLease::Sqlite(lease) if lease.recovered() => {
                lease.abandon();
                Ok(false)
            }
            // SQLite and memory take a delivery back the way they take an
            // uncounted infrastructure retry, before any handler runs.
            lease => match lease
                .process(|_message| async {
                    Err::<(), Box<dyn Error + Send + Sync>>(Box::new(
                        QueueInfrastructureError::new(
                            "worker shut down before starting the delivery",
                            Duration::ZERO,
                        ),
                    ))
                })
                .await
            {
                // The lease was lost first: the message has a new delivery.
                Ok(_) => Ok(false),
                Err(error)
                    if matches!(
                        error.downcast_ref::<QueueProcessingError>(),
                        Some(QueueProcessingError::QueueError(_))
                    ) =>
                {
                    Ok(true)
                }
                Err(error) => Err(error),
            },
        }
    }
}

/// See [`ProcessingQueueLease::sole_delivery_marker`].
pub struct SoleDeliveryMarker(sqlite::SoleDeliveryMarker);

impl SoleDeliveryMarker {
    pub async fn mark(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.0
            .mark()
            .await
            .map_err(|error| Box::new(error) as Box<dyn Error + Send + Sync>)
    }
}

/// A Redis clone is a new consumer with its own name, connection, and
/// prefetch buffer; deliveries pending on the original stay with it. Memory
/// and SQLite clones keep the same consumer. Share one handle (an `Arc`) when
/// the same consumer must see its own dropped deliveries again.
impl<T: Clone> Clone for ProcessingQueue<T> {
    fn clone(&self) -> Self {
        match self {
            ProcessingQueue::Memory(q) => ProcessingQueue::Memory(q.clone()),
            ProcessingQueue::Sqlite(q) => ProcessingQueue::Sqlite(q.clone()),
            ProcessingQueue::Redis(q) => ProcessingQueue::Redis(Box::new((**q).clone())),
        }
    }
}

impl<T> ProcessingQueue<T> {
    /// Create a new ProcessingQueue with the specified parameters
    pub fn new(
        queue_type: QueueType,
        queue_name: String,
        redis_uri: Option<String>,
        serialization: Serialization,
    ) -> Result<Self, Box<dyn Error + Send + Sync>>
    where
        T: Clone + Send + Sync + serde::Serialize + serde::de::DeserializeOwned + 'static,
    {
        Self::new_with_cluster(queue_type, queue_name, redis_uri, false, serialization)
    }

    /// Create a new ProcessingQueue with optional cluster mode support
    pub fn new_with_cluster(
        queue_type: QueueType,
        queue_name: String,
        redis_uri: Option<String>,
        redis_cluster: bool,
        serialization: Serialization,
    ) -> Result<Self, Box<dyn Error + Send + Sync>>
    where
        T: Clone + Send + Sync + serde::Serialize + serde::de::DeserializeOwned + 'static,
    {
        match queue_type {
            QueueType::Memory => {
                let queue = mem::MemQueue::<T>::new(queue_name)?.with_serialization(serialization);
                Ok(ProcessingQueue::Memory(queue))
            }
            QueueType::Sqlite => {
                let queue =
                    sqlite::SqliteQueue::<T>::new(queue_name)?.with_serialization(serialization);
                Ok(ProcessingQueue::Sqlite(queue))
            }
            QueueType::Redis => {
                let url = redis_uri.unwrap_or_else(|| "redis://127.0.0.1/".to_string());

                // Initialize Rustls crypto provider if using TLS (rediss://)
                if url.starts_with("rediss://") {
                    crate::redis::init_crypto_provider();
                }

                // Check if cluster mode is enabled or auto-detect from URI
                let is_cluster = redis_cluster || crate::redis::is_cluster_uri(&url);

                if is_cluster {
                    tracing::debug!(
                        "Creating Redis Streams cluster processing queue for: {}",
                        queue_name
                    );
                    let client = ::redis::cluster::ClusterClient::new(vec![url.as_str()])?;
                    let queue = streams::RedisStreamQueue::<T>::new_cluster(client, queue_name)
                        .with_serialization(serialization);
                    Ok(ProcessingQueue::Redis(Box::new(queue)))
                } else {
                    tracing::debug!(
                        "Creating Redis Streams standalone processing queue for: {}",
                        queue_name
                    );
                    let client = crate::redis::client(url.as_str())?;
                    let queue = streams::RedisStreamQueue::<T>::new(client, queue_name)
                        .with_serialization(serialization);
                    Ok(ProcessingQueue::Redis(Box::new(queue)))
                }
            }
        }
    }

    /// Name this handle's consumer: the Redis consumer in its group, or the
    /// SQLite lease owner. Memory queues have no consumers and ignore it.
    /// Returns self by value to support a builder pattern after `clone()` in
    /// worker spawn loops:
    ///
    /// ```ignore
    /// let q = base_queue.clone().with_consumer_name(format!("worker-{i}"));
    /// ```
    pub fn with_consumer_name(self, name: String) -> Self {
        match self {
            ProcessingQueue::Memory(q) => ProcessingQueue::Memory(q),
            ProcessingQueue::Sqlite(q) => ProcessingQueue::Sqlite(q.with_consumer_name(name)),
            ProcessingQueue::Redis(q) => {
                ProcessingQueue::Redis(Box::new((*q).with_consumer_name(name)))
            }
        }
    }

    /// Configure the startup retention window used by `fast_forward_if_stale`.
    /// Only Redis skips backlog older than it; SQLite keeps its durable rows,
    /// and Memory queues never persist anything. See
    /// `RedisStreamQueue::with_startup_window` for full semantics.
    pub fn with_startup_window(self, window: std::time::Duration) -> Self {
        match self {
            ProcessingQueue::Memory(q) => ProcessingQueue::Memory(q),
            ProcessingQueue::Sqlite(q) => ProcessingQueue::Sqlite(q.with_startup_window(window)),
            ProcessingQueue::Redis(q) => {
                ProcessingQueue::Redis(Box::new((*q).with_startup_window(window)))
            }
        }
    }

    /// Configure how many Redis stream entries this handle may claim per read.
    /// Memory queues ignore this. Keeping this at 1 is useful when local
    /// execution capacity is 1-per-handle and we do not want to hide backlog in
    /// Redis PEL or the local prefetch buffer.
    pub fn with_read_batch_size(self, size: usize) -> Self {
        match self {
            ProcessingQueue::Memory(q) => ProcessingQueue::Memory(q),
            ProcessingQueue::Sqlite(q) => ProcessingQueue::Sqlite(q),
            ProcessingQueue::Redis(q) => {
                ProcessingQueue::Redis(Box::new((*q).with_read_batch_size(size)))
            }
        }
    }

    /// For a handle that other tasks use while one claims through it: Redis
    /// reads that wait for a message get a connection of their own from the
    /// start, not only once a delivery is in progress. On the shared one, a
    /// command would wait for such a read to end, up to five seconds. Clones
    /// start without it. SQLite and memory queues ignore this.
    pub fn with_dedicated_blocking_reads(self) -> Self {
        match self {
            ProcessingQueue::Memory(q) => ProcessingQueue::Memory(q),
            ProcessingQueue::Sqlite(q) => ProcessingQueue::Sqlite(q),
            ProcessingQueue::Redis(q) => {
                ProcessingQueue::Redis(Box::new((*q).with_dedicated_blocking_reads()))
            }
        }
    }

    /// How long a delivery may go unacknowledged before another consumer can
    /// reclaim it: the Redis `XAUTOCLAIM` idle time, or the SQLite lease
    /// duration (at least one second). Memory queues ignore it.
    pub fn with_orphan_idle_ms(self, orphan_idle_ms: u64) -> Self {
        match self {
            ProcessingQueue::Memory(q) => ProcessingQueue::Memory(q),
            ProcessingQueue::Sqlite(q) => {
                ProcessingQueue::Sqlite(q.with_orphan_idle_ms(orphan_idle_ms))
            }
            ProcessingQueue::Redis(q) => {
                ProcessingQueue::Redis(Box::new((*q).with_orphan_idle_ms(orphan_idle_ms)))
            }
        }
    }

    /// For a consumer that processes the deliveries of stopped workers alone:
    /// see `SqliteQueue::with_crash_quarantine`. No-op for the other queues.
    pub fn with_crash_quarantine(self) -> Self {
        match self {
            ProcessingQueue::Sqlite(q) => ProcessingQueue::Sqlite(q.with_crash_quarantine()),
            other => other,
        }
    }

    /// Fast-forward a Redis consumer group's last-delivered-id past backlog
    /// older than the configured startup window. SQLite deliberately no-ops:
    /// its rows are the authoritative copy and remain durable until processed.
    ///
    /// Returns the number of stream entries skipped (lower bound — capped at
    /// 10k to keep the count cheap). `Ok(0)` if no window was configured, the
    /// group is already within the window, or the queue is in-memory.
    ///
    /// Should be called once per queue at worker startup, **before** the
    /// first dequeue.
    pub async fn fast_forward_if_stale(&self) -> Result<usize, Box<dyn Error + Send + Sync>> {
        match self {
            ProcessingQueue::Memory(_) => Ok(0),
            ProcessingQueue::Sqlite(q) => q
                .fast_forward_if_stale()
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
            ProcessingQueue::Redis(q) => q
                .fast_forward_if_stale()
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
        }
    }

    pub async fn consumer_has_pending(&self) -> Result<bool, Box<dyn Error + Send + Sync>> {
        match self {
            ProcessingQueue::Memory(_) => Ok(false),
            ProcessingQueue::Sqlite(q) => q
                .consumer_has_pending()
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
            ProcessingQueue::Redis(q) => q
                .consumer_has_pending()
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
        }
    }

    /// End the backoff of the message last deferred under `key` (see
    /// [`QueueInfrastructureError::with_wake_key`]): it goes back to the end
    /// of the queue now. False if no such message is waiting out a backoff,
    /// and always for SQLite and memory, where the backoff runs its course.
    pub async fn wake_deferred(&self, key: &str) -> Result<bool, Box<dyn Error + Send + Sync>> {
        match self {
            ProcessingQueue::Memory(_) | ProcessingQueue::Sqlite(_) => Ok(false),
            ProcessingQueue::Redis(q) => q
                .wake_deferred(key)
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
        }
    }

    /// Whether a message deferred under `key` is known to be in the queue: it
    /// waits out its backoff, or was woken from it or came due moments ago.
    /// Always false for SQLite and memory, which do not record it.
    pub async fn is_deferred(&self, key: &str) -> Result<bool, Box<dyn Error + Send + Sync>> {
        match self {
            ProcessingQueue::Memory(_) | ProcessingQueue::Sqlite(_) => Ok(false),
            ProcessingQueue::Redis(q) => q
                .is_deferred(key)
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
        }
    }

    /// On graceful shutdown, once this handle claims nothing more: hand the
    /// deliveries its consumer holds that no worker has started back to the
    /// queue, so another worker gets them at once and no attempt is spent
    /// (see `RedisStreamQueue::release_unstarted`). Returns how many.
    /// Redeliveries and started deliveries stay for the orphan recovery, as
    /// with [`ProcessingQueueLease::hand_back_unstarted`].
    ///
    /// Only Redis consumers hold such deliveries (a prefetch buffer and a
    /// PEL). A SQLite claim takes one row per lease, and a memory queue does
    /// not outlive its process: both return `Ok(0)`.
    pub async fn release_unstarted(&self) -> Result<usize, Box<dyn Error + Send + Sync>>
    where
        T: Send + Sync + Clone + serde::Serialize + serde::de::DeserializeOwned + 'static,
    {
        match self {
            ProcessingQueue::Memory(_) | ProcessingQueue::Sqlite(_) => Ok(0),
            ProcessingQueue::Redis(q) => q
                .release_unstarted()
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
        }
    }

    /// On graceful shutdown, once this handle claims nothing more: hand the
    /// consumer's own pending retries `delivery_ids` to another worker.
    /// These are deliveries the caller started, saw fail with an ordinary
    /// worker error and has not started again. Each keeps its counted
    /// starts, so the retry limit holds, and its next delivery is marked
    /// redelivered but not recovered (see
    /// `RedisStreamQueue::hand_back_retries`). Returns how many.
    ///
    /// Only a Redis retry stays with its consumer. SQLite and memory return
    /// a failed delivery to the queue as it fails: both return `Ok(0)`.
    pub async fn hand_back_retries(
        &self,
        delivery_ids: &[String],
    ) -> Result<usize, Box<dyn Error + Send + Sync>>
    where
        T: Send + Sync + Clone + serde::Serialize + serde::de::DeserializeOwned + 'static,
    {
        match self {
            ProcessingQueue::Memory(_) | ProcessingQueue::Sqlite(_) => Ok(0),
            ProcessingQueue::Redis(q) => q
                .hand_back_retries(delivery_ids)
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
        }
    }

    /// At the very end of a shutdown: hand the deliveries `delivery_ids`,
    /// which this consumer was still running when its drain timed out, to
    /// another worker once `not_before` has passed. The caller must be
    /// certain its process ends before that. Each keeps its counted starts,
    /// and its next delivery is [`recovered`](ProcessingQueueLease::recovered)
    /// and marked redelivered (see
    /// `RedisStreamQueue::hand_back_interrupted`). Returns how many,
    /// counting again any that an earlier call already handed back.
    ///
    /// Only Redis leaves such a delivery with its consumer for as long as
    /// the orphan idle. SQLite and memory return `Ok(0)`.
    pub async fn hand_back_interrupted(
        &self,
        delivery_ids: &[String],
        not_before: Duration,
    ) -> Result<usize, Box<dyn Error + Send + Sync>>
    where
        T: Send + Sync + Clone + serde::Serialize + serde::de::DeserializeOwned + 'static,
    {
        match self {
            ProcessingQueue::Memory(_) | ProcessingQueue::Sqlite(_) => Ok(0),
            ProcessingQueue::Redis(q) => q
                .hand_back_interrupted(delivery_ids, not_before)
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
        }
    }

    /// Recover orphaned items after a worker lease expires.
    ///
    /// This method requeues recoverable Redis/SQLite items. SQLite items that
    /// exhausted their retry allowance enter the durable DLQ; callers that own
    /// associated application state should use `recover_orphaned_items_with_data`.
    ///
    /// For Memory queues, this is a no-op (returns Ok(0)).
    pub async fn recover_orphaned_items(&self) -> Result<usize, Box<dyn Error + Send + Sync>> {
        match self {
            ProcessingQueue::Memory(_) => {
                // Memory queues don't persist across restarts, so no orphaned items
                Ok(0)
            }
            ProcessingQueue::Sqlite(q) => q
                .recover_orphaned_items()
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
            ProcessingQueue::Redis(q) => q
                .recover_orphaned_items()
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
        }
    }

    /// ACK and discard Redis messages older than `max_age_ms`.
    /// Returns the number of messages purged.
    /// Memory and authoritative SQLite queues are no-ops (return Ok(0)).
    pub async fn purge_old_pending(
        &self,
        max_age_ms: u64,
    ) -> Result<usize, Box<dyn Error + Send + Sync>> {
        match self {
            ProcessingQueue::Memory(_) => Ok(0),
            ProcessingQueue::Sqlite(q) => q
                .purge_old_pending(max_age_ms)
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
            ProcessingQueue::Redis(q) => q
                .purge_old_pending(max_age_ms)
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
        }
    }

    /// Claim one item, parking until work is available.
    ///
    /// The returned lease must be processed to completion. Dropping it is only
    /// a recovery path, and it spends one of the item's attempts: memory
    /// queues try to re-enqueue, SQLite releases the row after a short delay,
    /// and Redis queues leave the stream entry pending for redelivery to the
    /// same consumer.
    /// Mark the Redis consumer's own PEL dirty so the next refill immediately
    /// checks `read_own_pending` (e.g. after a sibling janitor handle runs
    /// `recover_orphaned_items` into this consumer's identity). No-op for
    /// Memory and SQLite backends.
    pub fn mark_own_pending_dirty(&self) {
        if let ProcessingQueue::Redis(q) = self {
            q.mark_own_pending_dirty();
        }
    }

    pub async fn claim_blocking(
        &self,
    ) -> Result<Option<ProcessingQueueLease<T>>, Box<dyn Error + Send + Sync>>
    where
        T: Send + Sync + Clone + serde::Serialize + serde::de::DeserializeOwned + 'static,
    {
        self.claim_blocking_with_limit(usize::MAX).await
    }

    /// Claim one item, capping any Redis stream refill batch to at most
    /// `max_batch` entries so workers never prefetch more unstarted messages
    /// than they have immediately free execution slots.
    pub async fn claim_blocking_with_limit(
        &self,
        max_batch: usize,
    ) -> Result<Option<ProcessingQueueLease<T>>, Box<dyn Error + Send + Sync>>
    where
        T: Send + Sync + Clone + serde::Serialize + serde::de::DeserializeOwned + 'static,
    {
        match self {
            ProcessingQueue::Memory(q) => Ok(Some(ProcessingQueueLease::Memory(
                q.claim_blocking().await?,
            ))),
            ProcessingQueue::Sqlite(q) => Ok(q
                .claim_blocking()
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)?
                .map(ProcessingQueueLease::Sqlite)),
            ProcessingQueue::Redis(q) => Ok(q
                .claim_blocking_with_limit(max_batch)
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)?
                .map(|lease| ProcessingQueueLease::Redis(Box::new(lease)))),
        }
    }

    /// Blocking variant of `dequeue_and_work`.
    ///
    /// - Memory: parks the future on the underlying channel until a message
    ///   is enqueued (or the channel closes).
    /// - SQLite: wakes on same-process enqueue notifications and polls for
    ///   other processes' messages.
    /// - Redis: delegates to `dequeue_and_work`; the internal `XREADGROUP BLOCK`
    ///   provides the natural park time.
    ///
    /// Do not race this full claim+process future as a losing branch in
    /// `tokio::select!`; use `claim_blocking` and process the winning lease
    /// explicitly if the wait must be cancellation-safe.
    pub async fn process_blocking<F, Fut, R>(
        &self,
        worker: F,
    ) -> Result<Option<R>, Box<dyn Error + Send + Sync>>
    where
        T: Send + Sync + Clone + serde::Serialize + serde::de::DeserializeOwned + 'static,
        F: FnOnce(T) -> Fut + Send,
        Fut: Future<Output = Result<R, Box<dyn Error + Send + Sync>>> + Send,
        R: Send + Sync,
    {
        match self {
            ProcessingQueue::Memory(q) => q.process_blocking(worker).await,
            ProcessingQueue::Sqlite(q) => q.process_blocking(worker).await,
            ProcessingQueue::Redis(q) => q.process_blocking(worker).await,
        }
    }

    /// Like `recover_orphaned_items_with_data`, but `settle` sees the
    /// recovery before a requeued item can be claimed again (SQLite; the other
    /// backends recover first and then settle).
    pub async fn recover_orphaned_items_then<F, Fut>(
        &self,
        settle: F,
    ) -> Result<OrphanRecovery, Box<dyn Error + Send + Sync>>
    where
        F: FnOnce(&OrphanRecovery) -> Fut,
        Fut: Future<Output = ()>,
    {
        match self {
            ProcessingQueue::Sqlite(q) => q
                .recover_orphaned_items_then(settle)
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
            _ => {
                let recovery = self.recover_orphaned_items_with_data().await?;
                settle(&recovery).await;
                Ok(recovery)
            }
        }
    }

    /// Recover orphaned items and return payloads when the backend supports it.
    ///
    /// This is useful when you need to inspect the recovered items (e.g., to extract
    /// event_ids and mark associated runs as failed due to worker crash).
    ///
    /// SQLite distinguishes messages requeued for another attempt from messages
    /// that exhausted their retry allowance and entered the durable DLQ. Redis
    /// reports only a requeue count because XAUTOCLAIM leaves payload delivery
    /// to the normal consumer flow.
    pub async fn recover_orphaned_items_with_data(
        &self,
    ) -> Result<OrphanRecovery, Box<dyn Error + Send + Sync>> {
        match self {
            ProcessingQueue::Memory(_) => {
                // Memory queues don't persist across restarts, so no orphaned items
                Ok(OrphanRecovery::default())
            }
            ProcessingQueue::Sqlite(q) => q
                .recover_orphaned_items_with_data()
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
            ProcessingQueue::Redis(q) => q
                .recover_orphaned_items_with_data()
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
        }
    }
}

#[async_trait]
impl<T> StreamCleanup for ProcessingQueue<T>
where
    T: Clone + Send + Sync + serde::Serialize + serde::de::DeserializeOwned + 'static,
{
    async fn cleanup_streams(&self) -> Result<(usize, usize), Box<dyn Error + Send + Sync>> {
        match self {
            ProcessingQueue::Memory(_) => Ok((0, 0)),
            ProcessingQueue::Sqlite(_) => Ok((0, 0)),
            ProcessingQueue::Redis(q) => {
                let consumers_removed = q
                    .cleanup_stale_consumers()
                    .await
                    .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)?;
                let entries_trimmed = q
                    .trim_stream()
                    .await
                    .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)?;
                Ok((consumers_removed, entries_trimmed))
            }
        }
    }

    async fn reclaim_orphans(&self) -> Result<usize, Box<dyn Error + Send + Sync>> {
        match self {
            ProcessingQueue::Memory(_) => Ok(0),
            ProcessingQueue::Sqlite(q) => q
                .recover_orphaned_items()
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
            ProcessingQueue::Redis(q) => q
                .recover_orphaned_items()
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
        }
    }
}

#[async_trait]
impl<T> ConsumerLifecycle for ProcessingQueue<T>
where
    T: Clone + Send + Sync + serde::Serialize + serde::de::DeserializeOwned + 'static,
{
    async fn unregister_consumer(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
        match self {
            ProcessingQueue::Memory(_) => Ok(()),
            ProcessingQueue::Sqlite(q) => q
                .unregister_consumer()
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
            ProcessingQueue::Redis(q) => q
                .unregister_consumer()
                .await
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>),
        }
    }
}

#[async_trait]
impl<T: Send + Sync + serde::Serialize + serde::de::DeserializeOwned + Clone + 'static> Queue<T>
    for ProcessingQueue<T>
{
    async fn enqueue(&self, item: T) -> Result<(), Box<dyn Error + Send + Sync>> {
        match self {
            ProcessingQueue::Memory(q) => q.enqueue(item).await,
            ProcessingQueue::Sqlite(q) => q.enqueue(item).await,
            ProcessingQueue::Redis(q) => q.enqueue(item).await,
        }
    }

    async fn dequeue(&self) -> Result<Option<T>, Box<dyn Error + Send + Sync>> {
        match self {
            ProcessingQueue::Memory(q) => q.dequeue().await,
            ProcessingQueue::Sqlite(q) => q.dequeue().await,
            ProcessingQueue::Redis(q) => q.dequeue().await,
        }
    }

    async fn len(&self) -> Result<usize, Box<dyn Error + Send + Sync>> {
        match self {
            ProcessingQueue::Memory(q) => q.len().await,
            ProcessingQueue::Sqlite(q) => q.len().await,
            ProcessingQueue::Redis(q) => q.len().await,
        }
    }

    async fn move_to_dead_letter_queue(
        &self,
        item: T,
        reason: String,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        match self {
            ProcessingQueue::Memory(q) => q.move_to_dead_letter_queue(item, reason).await,
            ProcessingQueue::Sqlite(q) => q.move_to_dead_letter_queue(item, reason).await,
            ProcessingQueue::Redis(q) => q.move_to_dead_letter_queue(item, reason).await,
        }
    }
}

#[async_trait]
impl<T: Send + Sync + serde::Serialize + serde::de::DeserializeOwned + Clone + 'static>
    QueueProcessor<T> for ProcessingQueue<T>
{
    async fn dequeue_and_work<F, Fut, R>(
        &self,
        worker: F,
    ) -> Result<Option<R>, Box<dyn Error + Send + Sync>>
    where
        F: FnOnce(T) -> Fut + Send,
        Fut: Future<Output = Result<R, Box<dyn Error + Send + Sync>>> + Send,
        R: Send + Sync,
    {
        match self {
            ProcessingQueue::Memory(q) => q.dequeue_and_work(worker).await,
            ProcessingQueue::Sqlite(q) => q.dequeue_and_work(worker).await,
            ProcessingQueue::Redis(q) => q.dequeue_and_work(worker).await,
        }
    }
}

// Example usage:
//
// ```
// use crate::queue::{QueueType, ProcessingQueue, QueueProcessor};
// use crate::data::serialization::Serialization;
//
// async fn process_items<T: Clone + Send + Sync + serde::Serialize + serde::de::DeserializeOwned + 'static>() {
//     // Create a queue processor
//     let queue = ProcessingQueue::<T>::new(
//         QueueType::Memory,
//         "my_queue".to_string(),
//         None,
//         Serialization::Json
//     ).unwrap();
//
//     // Dequeue and process items with automatic retry on failure
//     let result = queue.dequeue_and_work(|item| async move {
//         // Process the item...
//         println!("Processing item...");
//
//         // Return success
//         Ok(42) // Or return an error to have the item automatically requeued
//     }).await;
//
//     match result {
//         Ok(Some(value)) => println!("Processed successfully: {}", value),
//         Ok(None) => println!("No items to process"),
//         Err(e) => println!("Error: {}", e),
//     }
// }
// ```

/// Get resolved configuration for queue settings.
///
/// Type resolution order (highest priority wins):
/// 1. User-provided type (from env var HOT_QUEUE_TYPE, hot.hot, or CLI --queue.type)
/// 2. Context default: "sqlite" when `in_project` is true, "none" otherwise
///
/// When `in_project` is true (hot.hot exists), defaults to the project-local
/// SQLite queue for durable, cross-process local delivery.
/// When `in_project` is false, defaults to "none" (queue disabled).
pub fn get_resolved_conf(conf: Val, in_project: bool) -> Val {
    let default_conf = val!({
        "event-orphan-idle-ms": 60_000i64,
        "task-orphan-idle-ms": 120_000i64,
        "infra-retry-backoff-ms": 1_000i64,
        "wait-target-p99-ms": 1_000i64,
        "metrics-enabled": true
    });
    let conf = default_conf.merge(&conf);

    // Check if user explicitly set a type (from hot.hot or CLI)
    // Empty string means not set, so use context-based default
    let user_type = conf.get_str_or_default("type", "");
    let user_explicitly_set_type = !user_type.is_empty();

    // Default type depends on context:
    // - In project: "sqlite" enables durable local event publishing
    // - Outside project: "none" disables queue
    // But if user explicitly set a type, use that
    let queue_type = if user_explicitly_set_type {
        user_type
    } else if in_project {
        "sqlite".to_string()
    } else {
        "none".to_string()
    };

    // Set the type explicitly on merged conf so it doesn't get overwritten by empty string
    conf.set_str("type", Some(queue_type), "")
}

// ============================================================================
// Queue Admin Utilities
// ============================================================================

/// Standard Hot queue names (without hash tags)
pub const QUEUE_NAMES: &[&str] = &[
    "hot:event",
    "hot:request",
    "hot:response",
    "hot:alert",
    "hot:email",
    "hot:task",
    "hot:deploy",
];

/// Convert a queue name to cluster-compatible format with hash tags.
/// In Redis Cluster, keys are distributed across slots based on a hash of the key.
/// Hash tags `{...}` allow forcing related keys to the same slot.
///
/// Example: `hot:event` becomes `{hot:event}` in cluster mode
pub fn cluster_queue_name(queue_name: &str, is_cluster: bool) -> String {
    if is_cluster && !queue_name.contains('{') {
        format!("{{{}}}", queue_name)
    } else {
        queue_name.to_string()
    }
}

/// Get the list of standard queue names, optionally with cluster hash tags
pub fn get_queue_names(is_cluster: bool) -> Vec<String> {
    QUEUE_NAMES
        .iter()
        .map(|name| cluster_queue_name(name, is_cluster))
        .collect()
}

/// Queue status information
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct QueueStatus {
    pub name: String,
    /// Messages no worker has taken yet, including retries still waiting
    /// out their backoff.
    pub pending: i64,
    /// Messages a worker has taken and not yet finished.
    pub processing: i64,
    pub deadletter: i64,
    /// How long the oldest pending message a worker could take now has
    /// waited, in seconds. A retry waits from when its backoff ends, so
    /// this is `None` when nothing is pending, and also when every pending
    /// message is a retry still backing off.
    pub oldest_pending_secs: Option<i64>,
}

/// Summary of all queue statuses
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct QueueStatusSummary {
    pub queues: Vec<QueueStatus>,
    pub total_pending: i64,
    pub total_processing: i64,
    pub total_deadletter: i64,
    /// The longest wait among every queue's oldest pending message.
    pub oldest_pending_secs: Option<i64>,
}

impl QueueStatusSummary {
    /// Add one queue's status to the totals.
    pub fn push(&mut self, queue: QueueStatus) {
        self.total_pending += queue.pending;
        self.total_processing += queue.processing;
        self.total_deadletter += queue.deadletter;
        self.oldest_pending_secs = self.oldest_pending_secs.max(queue.oldest_pending_secs);
        self.queues.push(queue);
    }
}

/// Upper bound on the entries counted one by one when a consumer group
/// cannot report its lag. Beyond it the count is reported as this bound.
const PENDING_COUNT_LIMIT: i64 = 10_000;

/// Entries one `COUNT_PAGE_SCRIPT` call counts.
const COUNT_PAGE_SIZE: i64 = 100;

/// Count one page of a stream from `ARGV[1]` (an `XRANGE` start), at most
/// `ARGV[2]` entries, returning the count and the page's last ID.
const COUNT_PAGE_SCRIPT: &str = r"
local page = redis.call('XRANGE', KEYS[1], ARGV[1], '+', 'COUNT', ARGV[2])
local last = page[#page]
return {#page, last and last[1] or ''}
";

/// Admin commands (`hot queue status`, which the host agent runs every
/// minute, and `hot queue clear`) give up on a server that accepts a
/// connection and then stops answering, instead of waiting on TCP. In
/// cluster mode a command is tried twice, so it can take twice this long.
const ADMIN_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const ADMIN_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// What `XINFO GROUPS` reports about one consumer group.
struct GroupInfo {
    last_delivered_id: String,
    /// Entries delivered and not yet acknowledged.
    pending: i64,
    /// Entries not yet delivered, when Redis can tell (it cannot after the
    /// group was moved with `XGROUP SETID` or entries were deleted).
    lag: Option<i64>,
}

/// Admin operations for Redis queues
pub struct RedisQueueAdmin {
    is_cluster: bool,
    uri: String,
    password: Option<String>,
    connect_timeout: Duration,
    command_timeout: Duration,
}

impl RedisQueueAdmin {
    /// Create a new RedisQueueAdmin
    pub fn new(uri: String, is_cluster: bool) -> Self {
        // Initialize TLS if needed
        if uri.starts_with("rediss://") {
            crate::redis::init_crypto_provider();
        }
        Self {
            is_cluster,
            uri,
            password: None,
            connect_timeout: ADMIN_CONNECT_TIMEOUT,
            command_timeout: ADMIN_COMMAND_TIMEOUT,
        }
    }

    /// Authenticate standalone connections with this password, as the
    /// default user; see [`crate::redis::one_off_password`].
    pub fn with_password(mut self, password: Option<String>) -> Self {
        self.password = password;
        self
    }

    fn standalone_connection(&self) -> Result<::redis::Connection, String> {
        let client = crate::redis::client(self.uri.as_str())
            .map_err(|e| format!("Failed to connect to Redis: {}", e))?;
        let mut conn = client
            .get_connection_with_timeout(self.connect_timeout)
            .map_err(|e| format!("Failed to get Redis connection: {}", e))?;
        conn.set_read_timeout(Some(self.command_timeout))
            .and_then(|()| conn.set_write_timeout(Some(self.command_timeout)))
            .map_err(|e| format!("Failed to set Redis timeouts: {}", e))?;
        if let Some(password) = &self.password {
            let _: () = ::redis::cmd("AUTH")
                .arg("default")
                .arg(password)
                .query(&mut conn)
                .map_err(|e| format!("Failed to authenticate to Redis: {}", e))?;
        }
        Ok(conn)
    }

    fn cluster_connection(&self) -> Result<::redis::cluster::ClusterConnection, String> {
        let client = ::redis::cluster::ClusterClient::builder(vec![self.uri.as_str()])
            .connection_timeout(self.connect_timeout)
            .response_timeout(self.command_timeout)
            // One retry follows a MOVED or ASK redirect. The default of 16
            // also repeats every read that timed out, which would hold a
            // command on a silent node for over eight minutes.
            .retries(1)
            .build()
            .map_err(|e| format!("Failed to create cluster client: {}", e))?;
        // redis-rs pings each node it dials before applying these timeouts,
        // so a node that goes silent right after its handshake would hold
        // get_connection forever. Wait on another thread, which at worst
        // stays stuck until this short-lived command exits.
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(client.get_connection());
        });
        let conn = receiver
            .recv_timeout(self.connect_timeout + self.command_timeout)
            .map_err(|_| "Timed out connecting to the Redis cluster".to_string())?
            .map_err(|e| format!("Failed to get cluster connection: {}", e))?;
        conn.set_write_timeout(Some(self.command_timeout))
            .map_err(|e| format!("Failed to set Redis timeouts: {}", e))?;
        Ok(conn)
    }

    /// Get queue names with hash tags matching the actual Redis Stream keys.
    ///
    /// `RedisStreamQueue` always wraps stream names in hash tags `{...}` for
    /// cluster compatibility, regardless of whether cluster mode is enabled.
    /// Admin operations must use the same key format to target the correct keys.
    pub fn queue_names(&self) -> Vec<String> {
        get_queue_names(true)
    }

    /// Clear all standard queues (main, processing, and deadletter)
    pub fn clear_all(&self) -> Result<Vec<String>, String> {
        let queue_names = self.queue_names();

        let cleared = if self.is_cluster {
            let mut conn = self.cluster_connection()?;
            self.clear_queues_impl(&mut conn, &queue_names)?
        } else {
            let mut conn = self.standalone_connection()?;
            self.clear_queues_impl(&mut conn, &queue_names)?
        };

        Ok(cleared)
    }

    fn clear_queues_impl(
        &self,
        conn: &mut dyn ::redis::ConnectionLike,
        queue_names: &[String],
    ) -> Result<Vec<String>, String> {
        let mut cleared = Vec::new();

        for queue_name in queue_names {
            let mut touched_stream = false;
            for group_name in Self::stream_groups(conn, queue_name)? {
                Self::ack_all_pending(conn, queue_name, &group_name)?;
                let _: () = ::redis::cmd("XGROUP")
                    .arg("SETID")
                    .arg(queue_name)
                    .arg(&group_name)
                    .arg("$")
                    .query(conn)
                    .map_err(|e| {
                        format!(
                            "Failed to reset consumer group {} on {}: {}",
                            group_name, queue_name, e
                        )
                    })?;
                touched_stream = true;
            }

            let trimmed: i64 = ::redis::cmd("XTRIM")
                .arg(queue_name)
                .arg("MAXLEN")
                .arg("=")
                .arg(0)
                .query(conn)
                .unwrap_or(0);
            if trimmed > 0 {
                touched_stream = true;
            }
            if touched_stream {
                cleared.push(queue_name.clone());
            }

            // Dead-letter streams have no consumer groups; deleting them is
            // safe. So are delayed retries, which have left the stream, and
            // the records of interrupted hand-backs, whose pending entries
            // were acknowledged above.
            for key in [
                format!("{}:deadletter", queue_name),
                format!("{}:delayed", queue_name),
                format!("{}:delayed:entries", queue_name),
                format!("{}:interrupted", queue_name),
                format!("{}:interrupted:entries", queue_name),
            ] {
                let deleted: i64 = ::redis::cmd("DEL")
                    .arg(&key)
                    .query(conn)
                    .map_err(|e| format!("Failed to delete {}: {}", key, e))?;
                if deleted > 0 {
                    cleared.push(key);
                }
            }
        }

        Ok(cleared)
    }

    fn stream_groups(
        conn: &mut dyn ::redis::ConnectionLike,
        queue_name: &str,
    ) -> Result<Vec<String>, String> {
        let result: ::redis::Value = match ::redis::cmd("XINFO")
            .arg("GROUPS")
            .arg(queue_name)
            .query(conn)
        {
            Ok(result) => result,
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("no such key") || msg.contains("ERR no such key") {
                    return Ok(Vec::new());
                }
                return Err(format!(
                    "Failed to list consumer groups for {}: {}",
                    queue_name, e
                ));
            }
        };

        let records: Vec<::redis::Value> = ::redis::from_redis_value_ref(&result)
            .map_err(|e| format!("Failed to parse consumer groups for {}: {}", queue_name, e))?;
        let mut groups = Vec::new();
        for record in records {
            let fields: Vec<::redis::Value> = ::redis::from_redis_value_ref(&record)
                .map_err(|e| format!("Failed to parse consumer group for {}: {}", queue_name, e))?;
            let mut iter = fields.iter();
            while let (Some(key), Some(value)) = (iter.next(), iter.next()) {
                let key: String = ::redis::from_redis_value_ref(key).unwrap_or_default();
                if key == "name" {
                    let group_name: String = ::redis::from_redis_value_ref(value).map_err(|e| {
                        format!("Failed to parse group name for {}: {}", queue_name, e)
                    })?;
                    groups.push(group_name);
                    break;
                }
            }
        }
        Ok(groups)
    }

    fn ack_all_pending(
        conn: &mut dyn ::redis::ConnectionLike,
        queue_name: &str,
        group_name: &str,
    ) -> Result<usize, String> {
        let mut total = 0usize;
        loop {
            let result: ::redis::Value = ::redis::cmd("XPENDING")
                .arg(queue_name)
                .arg(group_name)
                .arg("-")
                .arg("+")
                .arg(100)
                .query(conn)
                .map_err(|e| {
                    format!(
                        "Failed to list pending messages for {} group {}: {}",
                        queue_name, group_name, e
                    )
                })?;
            let entries: Vec<::redis::Value> =
                ::redis::from_redis_value_ref(&result).map_err(|e| {
                    format!(
                        "Failed to parse pending messages for {} group {}: {}",
                        queue_name, group_name, e
                    )
                })?;
            if entries.is_empty() {
                break;
            }

            let mut ids = Vec::with_capacity(entries.len());
            for entry in entries {
                let fields: Vec<::redis::Value> =
                    ::redis::from_redis_value_ref(&entry).map_err(|e| {
                        format!(
                            "Failed to parse pending message for {} group {}: {}",
                            queue_name, group_name, e
                        )
                    })?;
                if let Some(id) = fields.first() {
                    ids.push(::redis::from_redis_value_ref::<String>(id).map_err(|e| {
                        format!(
                            "Failed to parse pending message id for {} group {}: {}",
                            queue_name, group_name, e
                        )
                    })?);
                }
            }

            if ids.is_empty() {
                break;
            }
            let mut cmd = ::redis::cmd("XACK");
            cmd.arg(queue_name).arg(group_name);
            for id in &ids {
                cmd.arg(id);
            }
            let acked: i64 = cmd.query(conn).map_err(|e| {
                format!(
                    "Failed to ACK pending messages for {} group {}: {}",
                    queue_name, group_name, e
                )
            })?;
            total += acked.max(0) as usize;

            if ids.len() < 100 {
                break;
            }
        }

        Ok(total)
    }

    /// Get status of all standard queues
    pub fn status(&self) -> Result<QueueStatusSummary, String> {
        let queue_names = self.queue_names();

        if self.is_cluster {
            let mut conn = self.cluster_connection()?;
            self.status_impl(&mut conn, &queue_names)
        } else {
            let mut conn = self.standalone_connection()?;
            self.status_impl(&mut conn, &queue_names)
        }
    }

    fn status_impl(
        &self,
        conn: &mut dyn ::redis::ConnectionLike,
        queue_names: &[String],
    ) -> Result<QueueStatusSummary, String> {
        let mut summary = QueueStatusSummary::default();
        let now_ms = Self::server_time_ms(conn)?;

        for queue_name in queue_names {
            // Acknowledged entries stay in the stream until it is trimmed,
            // so its length is not the backlog. The group's position is:
            // entries after its last-delivered ID are waiting, and its
            // pending entries list holds those taken and not yet finished.
            let (lag, processing, after) =
                match Self::group_info(conn, queue_name, streams::DEFAULT_CONSUMER_GROUP)? {
                    Some(group) => (
                        group.lag,
                        group.pending,
                        format!("({}", group.last_delivered_id),
                    ),
                    // No worker has read this queue yet: everything waits.
                    None => {
                        let length: i64 = ::redis::cmd("XLEN")
                            .arg(queue_name.as_str())
                            .query(conn)
                            .map_err(|e| format!("Failed to count {}: {}", queue_name, e))?;
                        (Some(length), 0, "-".to_string())
                    }
                };
            // Only entries after the group's position wait. With none there,
            // nothing does, whatever the lag says: Valkey, unlike Redis 7.4,
            // keeps counting entries trimmed or deleted before delivery until
            // the group next reads.
            let oldest_ms = Self::first_entry_ms(conn, queue_name, &after)?;
            let pending = match (oldest_ms, lag) {
                (None, _) => 0,
                (Some(_), Some(lag)) => lag.max(1),
                (Some(_), None) => Self::count_entries(conn, queue_name, &after)?,
            };
            let oldest_pending_secs =
                oldest_ms.map(|enqueued_ms| (now_ms - enqueued_ms).max(0) / 1000);

            // Infrastructure retries waiting out their backoff outside the
            // stream are pending too; they have no stream entry to age.
            let delayed_key = format!("{}:delayed", queue_name);
            let delayed: i64 = ::redis::cmd("ZCARD")
                .arg(&delayed_key)
                .query(conn)
                .map_err(|e| format!("Failed to count {}: {}", delayed_key, e))?;
            let pending = pending + delayed;

            let deadletter_key = format!("{}:deadletter", queue_name);
            let deadletter: i64 = ::redis::cmd("XLEN")
                .arg(&deadletter_key)
                .query(conn)
                .map_err(|e| format!("Failed to count {}: {}", deadletter_key, e))?;

            summary.push(QueueStatus {
                name: queue_name.clone(),
                pending,
                processing,
                deadletter,
                oldest_pending_secs,
            });
        }

        Ok(summary)
    }

    /// The Redis server's clock, which stamped the stream entry IDs.
    fn server_time_ms(conn: &mut dyn ::redis::ConnectionLike) -> Result<i64, String> {
        let (seconds, micros): (i64, i64) = ::redis::cmd("TIME")
            .query(conn)
            .map_err(|e| format!("Failed to read the Redis server time: {}", e))?;
        Ok(seconds * 1000 + micros / 1000)
    }

    fn group_info(
        conn: &mut dyn ::redis::ConnectionLike,
        queue_name: &str,
        group_name: &str,
    ) -> Result<Option<GroupInfo>, String> {
        let result: ::redis::Value = match ::redis::cmd("XINFO")
            .arg("GROUPS")
            .arg(queue_name)
            .query(conn)
        {
            Ok(result) => result,
            Err(e) if e.to_string().contains("no such key") => return Ok(None),
            Err(e) => {
                return Err(format!(
                    "Failed to list consumer groups for {}: {}",
                    queue_name, e
                ));
            }
        };
        let records: Vec<Vec<::redis::Value>> = ::redis::from_redis_value_ref(&result)
            .map_err(|e| format!("Failed to parse consumer groups for {}: {}", queue_name, e))?;
        for fields in records {
            let field = |name: &str| {
                fields.chunks(2).find_map(|pair| match pair {
                    [key, value]
                        if ::redis::from_redis_value_ref::<String>(key).ok().as_deref()
                            == Some(name) =>
                    {
                        Some(value)
                    }
                    _ => None,
                })
            };
            let name: Option<String> =
                field("name").and_then(|v| ::redis::from_redis_value_ref(v).ok());
            if name.as_deref() != Some(group_name) {
                continue;
            }
            return Ok(Some(GroupInfo {
                last_delivered_id: field("last-delivered-id")
                    .and_then(|v| ::redis::from_redis_value_ref(v).ok())
                    .unwrap_or_else(|| "0-0".to_string()),
                pending: field("pending")
                    .and_then(|v| ::redis::from_redis_value_ref(v).ok())
                    .unwrap_or(0),
                lag: field("lag").and_then(|v| ::redis::from_redis_value_ref(v).ok()),
            }));
        }
        Ok(None)
    }

    /// Entries from `start` (an `XRANGE` start, such as `(<id>`) to the end
    /// of the stream, counted up to `PENDING_COUNT_LIMIT`.
    ///
    /// Redis has no command that counts a range of a stream, so each page
    /// is counted on the server, and only its size and last ID come back:
    /// the entries' payloads never cross the network. Pages stay small, so
    /// no single script holds the server for long.
    fn count_entries(
        conn: &mut dyn ::redis::ConnectionLike,
        queue_name: &str,
        start: &str,
    ) -> Result<i64, String> {
        let mut start = start.to_string();
        let mut counted = 0;
        while counted < PENDING_COUNT_LIMIT {
            let (entries, last_id): (i64, String) = ::redis::cmd("EVAL")
                .arg(COUNT_PAGE_SCRIPT)
                .arg(1)
                .arg(queue_name)
                .arg(&start)
                .arg(COUNT_PAGE_SIZE)
                .query(conn)
                .map_err(|e| format!("Failed to count entries in {}: {}", queue_name, e))?;
            counted += entries;
            if entries < COUNT_PAGE_SIZE {
                break;
            }
            start = format!("({}", last_id);
        }
        Ok(counted.min(PENDING_COUNT_LIMIT))
    }

    /// When the first entry from `start` on was added, in milliseconds
    /// since the epoch, from its ID.
    fn first_entry_ms(
        conn: &mut dyn ::redis::ConnectionLike,
        queue_name: &str,
        start: &str,
    ) -> Result<Option<i64>, String> {
        let entries: Vec<(String, ::redis::Value)> = ::redis::cmd("XRANGE")
            .arg(queue_name)
            .arg(start)
            .arg("+")
            .arg("COUNT")
            .arg(1)
            .query(conn)
            .map_err(|e| format!("Failed to read the oldest entry in {}: {}", queue_name, e))?;
        Ok(entries
            .first()
            .and_then(|(id, _)| id.split('-').next()?.parse().ok()))
    }

    /// Check if running in cluster mode
    pub fn is_cluster(&self) -> bool {
        self.is_cluster
    }

    /// Get the Redis URI
    pub fn uri(&self) -> &str {
        &self.uri
    }
}

#[cfg(test)]
mod admin_status_tests {
    use super::*;

    /// A local Redis (`REDIS_URL` picks it), or None to skip where none
    /// runs.
    fn connection() -> Option<::redis::Connection> {
        let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1/".to_string());
        ::redis::Client::open(url).ok()?.get_connection().ok()
    }

    fn create_group(conn: &mut ::redis::Connection, queue: &str, at: &str) {
        let _: () = ::redis::cmd("XGROUP")
            .arg("CREATE")
            .arg(queue)
            .arg(streams::DEFAULT_CONSUMER_GROUP)
            .arg(at)
            .arg("MKSTREAM")
            .query(conn)
            .unwrap();
    }

    fn read_group(conn: &mut ::redis::Connection, queue: &str, count: usize) {
        let _: ::redis::Value = ::redis::cmd("XREADGROUP")
            .arg("GROUP")
            .arg(streams::DEFAULT_CONSUMER_GROUP)
            .arg("test")
            .arg("COUNT")
            .arg(count)
            .arg("STREAMS")
            .arg(queue)
            .arg(">")
            .query(conn)
            .unwrap();
    }

    fn set_group_id(conn: &mut ::redis::Connection, queue: &str, at: &str) {
        let _: () = ::redis::cmd("XGROUP")
            .arg("SETID")
            .arg(queue)
            .arg(streams::DEFAULT_CONSUMER_GROUP)
            .arg(at)
            .query(conn)
            .unwrap();
    }

    fn add(conn: &mut ::redis::Connection, queue: &str, at_ms: i64, seq: usize) -> String {
        ::redis::cmd("XADD")
            .arg(queue)
            .arg(format!("{}-{}", at_ms, seq))
            .arg("payload")
            .arg("x")
            .query(conn)
            .unwrap()
    }

    fn status(conn: &mut ::redis::Connection, queue: &str) -> QueueStatus {
        let admin = RedisQueueAdmin::new("redis://127.0.0.1/".to_string(), false);
        let summary = admin.status_impl(conn, &[queue.to_string()]).unwrap();
        assert_eq!(
            summary.oldest_pending_secs,
            summary.queues[0].oldest_pending_secs
        );
        summary.queues[0].clone()
    }

    #[test]
    fn status_counts_only_undelivered_entries_and_how_long_the_oldest_waited() {
        let Some(mut conn) = connection() else {
            return;
        };
        let queue = format!("{{test-status-{}}}", uuid::Uuid::now_v7());
        let now_ms = RedisQueueAdmin::server_time_ms(&mut conn).unwrap();
        let ids: Vec<String> = [90_000, 60_000, 30_000]
            .iter()
            .enumerate()
            .map(|(seq, age)| add(&mut conn, &queue, now_ms - age, seq))
            .collect();

        // Before any worker reads the queue, everything waits.
        let before = status(&mut conn, &queue);
        assert_eq!((before.pending, before.processing), (3, 0));
        assert!((90..=92).contains(&before.oldest_pending_secs.unwrap()));

        // A worker takes two and finishes one. The finished entry stays in
        // the stream, but is no longer waiting.
        create_group(&mut conn, &queue, "0");
        read_group(&mut conn, &queue, 2);
        let _: i64 = ::redis::cmd("XACK")
            .arg(&queue)
            .arg(streams::DEFAULT_CONSUMER_GROUP)
            .arg(&ids[0])
            .query(&mut conn)
            .unwrap();
        let taken = status(&mut conn, &queue);
        assert_eq!((taken.pending, taken.processing), (1, 1));
        assert!((30..=32).contains(&taken.oldest_pending_secs.unwrap()));

        // Moving the group (as the startup window does) leaves Redis unable to
        // report its lag; the waiting entries are counted instead.
        set_group_id(&mut conn, &queue, &ids[0]);
        let moved = status(&mut conn, &queue);
        assert_eq!((moved.pending, moved.processing), (2, 1));
        assert!((60..=62).contains(&moved.oldest_pending_secs.unwrap()));

        // Nothing waiting: no wait to report.
        set_group_id(&mut conn, &queue, "$");
        let idle = status(&mut conn, &queue);
        assert_eq!((idle.pending, idle.oldest_pending_secs), (0, None));

        let _: i64 = ::redis::cmd("DEL").arg(&queue).query(&mut conn).unwrap();
    }

    #[test]
    fn entries_without_a_lag_are_counted_across_pages() {
        let Some(mut conn) = connection() else {
            return;
        };
        let queue = format!("{{test-status-{}}}", uuid::Uuid::now_v7());
        let now_ms = RedisQueueAdmin::server_time_ms(&mut conn).unwrap();
        let ids: Vec<String> = (0..250)
            .map(|seq| add(&mut conn, &queue, now_ms, seq))
            .collect();
        create_group(&mut conn, &queue, "0");
        // In the middle of the stream, the group's lag is unknown.
        set_group_id(&mut conn, &queue, &ids[49]);
        let group = RedisQueueAdmin::group_info(&mut conn, &queue, streams::DEFAULT_CONSUMER_GROUP)
            .unwrap()
            .unwrap();
        assert_eq!(group.lag, None);
        assert_eq!(status(&mut conn, &queue).pending, 200);
        assert_eq!(
            RedisQueueAdmin::count_entries(&mut conn, &queue, &format!("({}", ids[149])).unwrap(),
            100
        );

        let _: i64 = ::redis::cmd("DEL").arg(&queue).query(&mut conn).unwrap();
    }

    #[test]
    fn trimmed_or_deleted_undelivered_entries_do_not_wait() {
        let Some(mut conn) = connection() else {
            return;
        };
        let queue = format!("{{test-status-{}}}", uuid::Uuid::now_v7());
        let now_ms = RedisQueueAdmin::server_time_ms(&mut conn).unwrap();
        create_group(&mut conn, &queue, "0");
        let ids: Vec<String> = (0..4)
            .map(|seq| add(&mut conn, &queue, now_ms, seq))
            .collect();
        read_group(&mut conn, &queue, 1);
        let _: i64 = ::redis::cmd("XACK")
            .arg(&queue)
            .arg(streams::DEFAULT_CONSUMER_GROUP)
            .arg(&ids[0])
            .query(&mut conn)
            .unwrap();
        assert_eq!(status(&mut conn, &queue).pending, 3);

        // Trimming the three no worker took leaves their lag behind on Valkey
        // (not on Redis 7.4, which reports 0); either way, none of them waits.
        let _: i64 = ::redis::cmd("XTRIM")
            .arg(&queue)
            .arg("MAXLEN")
            .arg("=")
            .arg(0)
            .query(&mut conn)
            .unwrap();
        let trimmed = status(&mut conn, &queue);
        assert_eq!((trimmed.pending, trimmed.oldest_pending_secs), (0, None));

        // As the startup purge does: delete entries no worker took (Valkey 8
        // keeps counting them too).
        let added: Vec<String> = (4..6)
            .map(|seq| add(&mut conn, &queue, now_ms, seq))
            .collect();
        let mut xdel = ::redis::cmd("XDEL");
        xdel.arg(&queue);
        for id in &added {
            xdel.arg(id);
        }
        let _: i64 = xdel.query(&mut conn).unwrap();
        let deleted = status(&mut conn, &queue);
        assert_eq!((deleted.pending, deleted.oldest_pending_secs), (0, None));

        let _: i64 = ::redis::cmd("DEL").arg(&queue).query(&mut conn).unwrap();
    }

    /// What an empty Redis answers to the commands `status` sends, and a
    /// one-node cluster's map of its slots.
    fn empty_redis_reply(command: &str, port: u16) -> String {
        match command.split(' ').next().unwrap_or_default() {
            "PING" => "+PONG\r\n".to_string(),
            "CLUSTER" => {
                format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{port}\r\n")
            }
            "TIME" => "*2\r\n$10\r\n1700000000\r\n$1\r\n0\r\n".to_string(),
            "XINFO" => "-ERR no such key\r\n".to_string(),
            "XLEN" | "ZCARD" => ":0\r\n".to_string(),
            "XRANGE" => "*0\r\n".to_string(),
            _ => "+OK\r\n".to_string(),
        }
    }

    /// A server that replies to each command with what `answer` returns, or
    /// not at all for None. Returns its address and how many commands it has
    /// left unanswered.
    fn fake_server(
        answer: impl Fn(&str, u16) -> Option<String> + Send + Sync + 'static,
    ) -> (std::net::SocketAddr, Arc<AtomicU64>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let unanswered = Arc::new(AtomicU64::new(0));
        let counter = unanswered.clone();
        let answer = Arc::new(answer);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let (answer, counter) = (answer.clone(), counter.clone());
                std::thread::spawn(move || {
                    let mut buffer = [0; 4096];
                    while let Ok(read @ 1..) = stream.read(&mut buffer) {
                        let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                        for command in parse_commands(&request) {
                            let Some(reply) = answer(&command, address.port()) else {
                                counter.fetch_add(1, Ordering::SeqCst);
                                continue;
                            };
                            if stream.write_all(reply.as_bytes()).is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        (address, unanswered)
    }

    /// The commands in a request, each as its arguments joined by spaces.
    fn parse_commands(request: &str) -> Vec<String> {
        let mut commands: Vec<Vec<&str>> = Vec::new();
        for line in request.split("\r\n") {
            if line.starts_with('*') {
                commands.push(Vec::new());
            } else if !line.is_empty() && !line.starts_with('$') {
                commands.last_mut().unwrap().push(line);
            }
        }
        commands.iter().map(|command| command.join(" ")).collect()
    }

    /// `status()` with short timeouts, failing the test should it hang.
    fn status_of_fake_server(
        address: std::net::SocketAddr,
        is_cluster: bool,
    ) -> Result<QueueStatusSummary, String> {
        let mut admin = RedisQueueAdmin::new(format!("redis://{address}/"), is_cluster);
        admin.connect_timeout = Duration::from_secs(1);
        admin.command_timeout = Duration::from_millis(500);
        let give_up_within = admin.command_timeout * 20;
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(admin.status()));
        receiver
            .recv_timeout(give_up_within)
            .expect("status should give up on a silent server")
    }

    #[test]
    fn status_gives_up_on_a_server_that_never_answers_a_connection() {
        let (address, unanswered) = fake_server(|_, _| None);
        let error = status_of_fake_server(address, false).unwrap_err();
        assert!(error.contains("Failed to get Redis connection"), "{error}");
        assert!(unanswered.load(Ordering::SeqCst) > 0);
    }

    #[test]
    fn status_gives_up_on_a_server_that_goes_silent_after_connecting() {
        let (address, unanswered) = fake_server(|command, port| {
            (command != "TIME").then(|| empty_redis_reply(command, port))
        });
        let error = status_of_fake_server(address, false).unwrap_err();
        assert!(error.contains("server time"), "{error}");
        assert_eq!(unanswered.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn status_fails_rather_than_read_an_unanswered_count_as_zero() {
        // Answered, the same server reports nothing waiting.
        let (address, _) = fake_server(|command, port| Some(empty_redis_reply(command, port)));
        let summary = status_of_fake_server(address, false).unwrap();
        assert_eq!(summary.queues.len(), QUEUE_NAMES.len());
        assert_eq!((summary.total_pending, summary.total_deadletter), (0, 0));

        // The stream's length (no worker has read it yet), its delayed
        // retries, and its dead letters.
        for stalled in ["XLEN", "ZCARD", ":deadletter"] {
            let (address, unanswered) = fake_server(move |command, port| {
                (!command.contains(stalled)).then(|| empty_redis_reply(command, port))
            });
            let error = status_of_fake_server(address, false).unwrap_err();
            assert!(error.contains("Failed to count"), "{stalled}: {error}");
            assert_eq!(unanswered.load(Ordering::SeqCst), 1, "{stalled}");
        }
    }

    #[test]
    fn cluster_status_tries_a_silent_node_only_twice() {
        let (address, unanswered) = fake_server(|command, port| {
            (command != "TIME").then(|| empty_redis_reply(command, port))
        });
        let error = status_of_fake_server(address, true).unwrap_err();
        assert!(error.contains("server time"), "{error}");
        assert_eq!(unanswered.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn cluster_status_still_follows_a_redirect() {
        let redirected = AtomicBool::new(false);
        let (address, unanswered) = fake_server(move |command, port| {
            if command == "TIME" && !redirected.swap(true, Ordering::SeqCst) {
                return Some(format!("-MOVED 0 127.0.0.1:{port}\r\n"));
            }
            Some(empty_redis_reply(command, port))
        });
        let summary = status_of_fake_server(address, true).unwrap();
        assert_eq!(summary.queues.len(), QUEUE_NAMES.len());
        assert_eq!(unanswered.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cluster_status_gives_up_on_a_node_silent_after_its_handshake() {
        // redis-rs sends this first PING without a read timeout.
        let (address, unanswered) = fake_server(|command, port| {
            (command != "PING").then(|| empty_redis_reply(command, port))
        });
        let error = status_of_fake_server(address, true).unwrap_err();
        assert!(error.contains("Timed out connecting"), "{error}");
        assert_eq!(unanswered.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    #[test]
    fn sqlite_is_default_queue_type() {
        assert_eq!(QueueType::default(), QueueType::Sqlite);
        assert_eq!(QueueType::from_str("sqlite").unwrap(), QueueType::Sqlite);
        assert!(QueueType::from_str("sqlite3").is_err());
    }

    #[test]
    fn in_project_configuration_defaults_to_sqlite() {
        let conf = get_resolved_conf(Val::map_empty(), true);
        assert_eq!(conf.get_str("type"), "sqlite");
    }

    #[test]
    fn explicit_memory_configuration_is_preserved() {
        let conf = get_resolved_conf(val!({"type": "memory"}), true);
        assert_eq!(conf.get_str("type"), "memory");
    }
}
