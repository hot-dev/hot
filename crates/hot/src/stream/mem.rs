//! In-memory stream pub/sub implementation using tokio broadcast channels
//!
//! This is used for single-process deployments (`hot dev`) where the worker
//! and API run in the same process.

use super::wakeup::{TaskWakeupGuard, TaskWakeupHub};
use super::{
    EnvEvent, EnvPublisher, EnvSubscriber, EnvSubscriberFactory, McpSseTransportSessionBinding,
    McpSseTransportSessionStore, Resumed, StreamEvent, StreamNext, StreamPubSubError,
    StreamPublisher, StreamSubscriber, StreamSubscriberFactory, channel_name, legacy_channel_name,
    parse_position,
};
use ahash::AHashMap;
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, broadcast};
use uuid::Uuid;

/// Channel capacity for broadcast channels
/// This determines how many events can be buffered before subscribers lag
const CHANNEL_CAPACITY: usize = 256;

/// How many events a channel keeps for subscriptions that continue, as many
/// as the Redis back end keeps.
const RECENT_EVENTS: usize = 1000;
/// How long a channel nobody uses is kept.
const CHANNEL_IDLE: Duration = Duration::from_secs(10 * 60);

/// One channel: live delivery, and the newest events for subscriptions that
/// continue. Sequence numbers count the events of all channels, so one can't
/// be mistaken for a position in a channel that was dropped and made again.
struct Channel<E> {
    state: Mutex<ChannelState<E>>,
}

struct ChannelState<E> {
    sender: broadcast::Sender<(u64, E)>,
    recent: VecDeque<(u64, E)>,
    /// Every event after this one is in `recent`.
    kept_after: u64,
    used: Instant,
}

impl<E: Clone> Channel<E> {
    fn new(sequence: &AtomicU64) -> Self {
        Self {
            state: Mutex::new(ChannelState {
                sender: broadcast::channel(CHANNEL_CAPACITY).0,
                recent: VecDeque::new(),
                kept_after: sequence.load(Ordering::SeqCst),
                used: Instant::now(),
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ChannelState<E>> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Returns how many subscribers there are.
    fn publish(&self, sequence: &AtomicU64, event: E) -> usize {
        // Under the lock, so the events of a channel are in order and a new
        // subscriber gets each of them either from `recent` or live.
        let mut state = self.state();
        let number = sequence.fetch_add(1, Ordering::SeqCst) + 1;
        state.used = Instant::now();
        state.recent.push_back((number, event.clone()));
        if state.recent.len() > RECENT_EVENTS
            && let Some((dropped, _)) = state.recent.pop_front()
        {
            state.kept_after = dropped;
        }
        // Without subscribers nothing is sent, which is fine.
        state.sender.send((number, event)).unwrap_or(0)
    }

    /// Subscribe after event number `after`, or after the newest one. Also
    /// says whether everything since `after` is still there.
    fn subscribe(&self, sequence: &AtomicU64, after: Option<u64>) -> (Feed<E>, bool) {
        let mut state = self.state();
        state.used = Instant::now();
        let newest = sequence.load(Ordering::SeqCst);
        let after = after.filter(|after| *after <= newest);
        let missed = |after: u64| {
            let recent = state.recent.iter();
            recent
                .filter(move |(number, _)| *number > after)
                .cloned()
                .collect()
        };
        let feed = Feed {
            replay: after.map(missed).unwrap_or_default(),
            receiver: state.sender.subscribe(),
            // Past what is gone, so the next subscription doesn't miss it again.
            position: after.map_or(newest, |after| after.max(state.kept_after)),
        };
        (feed, after.is_some_and(|after| after >= state.kept_after))
    }

    fn is_idle(&self) -> bool {
        let state = self.state();
        state.sender.receiver_count() == 0 && state.used.elapsed() > CHANNEL_IDLE
    }
}

/// A subscriber's side of a channel.
struct Feed<E> {
    replay: VecDeque<(u64, E)>,
    receiver: broadcast::Receiver<(u64, E)>,
    position: u64,
}

impl<E: Clone> Feed<E> {
    /// The next event, or `None` once the channel is gone. Cancel-safe.
    async fn next(&mut self, channel: &(dyn std::fmt::Display + Sync)) -> Option<E> {
        let (number, event) = match self.replay.pop_front() {
            Some(missed) => missed,
            None => loop {
                match self.receiver.recv().await {
                    Ok(next) => break next,
                    Err(broadcast::error::RecvError::Lagged(count)) => {
                        tracing::warn!("Subscriber of {channel} lagged, missed {count} events")
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            },
        };
        self.position = number;
        Some(event)
    }
}

type Channels<K, E> = Arc<RwLock<AHashMap<K, Arc<Channel<E>>>>>;

type TaskHistory = AHashMap<String, (VecDeque<StreamEvent>, std::time::Instant)>;

/// In-memory stream pub/sub using tokio broadcast channels
///
/// Uses a RwLock<HashMap> to store broadcast senders per stream_id.
/// When a subscriber subscribes, they get a receiver from the corresponding sender.
/// When a publisher publishes, they send to the corresponding sender.
#[derive(Clone)]
pub struct MemStreamPubSub {
    task_history: Arc<RwLock<TaskHistory>>,
    /// Map of channel key -> channel, created when first needed
    channels: Channels<String, StreamEvent>,
    /// Map of env_id -> channel for environment-level events
    env_channels: Channels<Uuid, EnvEvent>,
    /// The number of the newest event of any channel.
    sequence: Arc<AtomicU64>,
    /// When this pub/sub was made, in milliseconds. Its positions name it, so
    /// one from before a restart is not taken for one of now.
    epoch: u64,
    /// Ephemeral MCP HTTP+SSE transport session bindings.
    mcp_sse_transport_sessions: Arc<RwLock<AHashMap<Uuid, McpSseTransportSessionBinding>>>,
    /// In-process wakeup hub for `::hot::task/await`.
    task_wakeups: Arc<TaskWakeupHub>,
}

impl MemStreamPubSub {
    /// Create a new in-memory stream pub/sub
    pub fn new() -> Self {
        Self {
            task_history: Arc::new(RwLock::new(AHashMap::new())),
            channels: Arc::new(RwLock::new(AHashMap::new())),
            env_channels: Arc::new(RwLock::new(AHashMap::new())),
            sequence: Arc::new(AtomicU64::new(0)),
            epoch: chrono::Utc::now().timestamp_millis().unsigned_abs(),
            mcp_sse_transport_sessions: Arc::new(RwLock::new(AHashMap::new())),
            task_wakeups: Arc::new(TaskWakeupHub::new()),
        }
    }

    pub fn watch_task_completion(&self, task_id: Uuid) -> TaskWakeupGuard {
        self.task_wakeups.register(task_id)
    }

    pub fn notify_task_wakeup(&self, task_id: Uuid) {
        self.task_wakeups.notify(task_id);
    }

    #[cfg(test)]
    pub(crate) fn task_wakeup_waiter_count(&self) -> usize {
        self.task_wakeups.active_waiter_count()
    }

    async fn channel<K, E>(&self, channels: &Channels<K, E>, key: K) -> Arc<Channel<E>>
    where
        K: Eq + std::hash::Hash,
        E: Clone,
    {
        // Try read lock first for the common case where channel exists
        if let Some(channel) = channels.read().await.get(&key) {
            return Arc::clone(channel);
        }
        let mut channels = channels.write().await;
        if !channels.contains_key(&key) {
            channels.retain(|_, channel| Arc::strong_count(channel) > 1 || !channel.is_idle());
        }
        let channel = channels
            .entry(key)
            .or_insert_with(|| Arc::new(Channel::new(&self.sequence)));
        Arc::clone(channel)
    }

    /// The event number of a position this pub/sub gave.
    fn event_number(&self, position: &str) -> Option<u64> {
        let (epoch, number) = parse_position(position)?;
        (epoch == self.epoch).then_some(number)
    }

    async fn subscribe_stream(
        &self,
        channel_key: String,
        after: Option<u64>,
    ) -> (MemStreamSubscriber, bool) {
        let channel = self.channel(&self.channels, channel_key.clone()).await;
        let (feed, complete) = channel.subscribe(&self.sequence, after);
        let subscriber = MemStreamSubscriber {
            replay: VecDeque::new(),
            feed,
            channel_key,
            epoch: self.epoch,
        };
        (subscriber, complete)
    }

    async fn subscribe_environment(
        &self,
        env_id: Uuid,
        after: Option<u64>,
    ) -> (MemEnvSubscriber, bool) {
        let channel = self.channel(&self.env_channels, env_id).await;
        let (feed, complete) = channel.subscribe(&self.sequence, after);
        let subscriber = MemEnvSubscriber {
            feed,
            env_id,
            epoch: self.epoch,
        };
        (subscriber, complete)
    }

    /// Clean up channels with no active receivers
    /// This prevents memory leaks from accumulated channels
    pub async fn cleanup_empty_channels(&self) {
        self.task_history
            .write()
            .await
            .retain(|_, (_, updated)| updated.elapsed() < Duration::from_secs(8 * 24 * 60 * 60));
        self.channels
            .write()
            .await
            .retain(|_, channel| !channel.is_idle());
        self.env_channels
            .write()
            .await
            .retain(|_, channel| !channel.is_idle());

        let mut transport_sessions = self.mcp_sse_transport_sessions.write().await;
        transport_sessions.retain(|_, binding| !binding.is_expired());
    }
}

impl Default for MemStreamPubSub {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl StreamPublisher for MemStreamPubSub {
    async fn publish(&self, event: StreamEvent) -> Result<(), StreamPubSubError> {
        let channel_key = event.channel_name();
        // Serialize replay snapshot/subscription with publishing. Holding this
        // through send prevents both a gap and duplicate replay at handoff.
        let mut history = if matches!(event, StreamEvent::TaskMessage { .. }) {
            Some(self.task_history.write().await)
        } else {
            None
        };
        if let Some(history) = history.as_mut() {
            let (entries, updated) = history
                .entry(channel_key.clone())
                .or_insert_with(|| (VecDeque::new(), std::time::Instant::now()));
            *updated = std::time::Instant::now();
            entries.push_back(event.clone());
            while entries.len() > CHANNEL_CAPACITY {
                entries.pop_front();
            }
        }
        let channel = self.channel(&self.channels, channel_key.clone()).await;
        let receivers = channel.publish(&self.sequence, event);
        tracing::trace!("Published stream event to {receivers} receivers for stream {channel_key}");
        Ok(())
    }
}

#[async_trait]
impl StreamSubscriberFactory for MemStreamPubSub {
    async fn subscribe_task(
        &self,
        task_id: Uuid,
    ) -> Result<Box<dyn StreamSubscriber>, StreamPubSubError> {
        let history = self.task_history.write().await;
        let channel_key = legacy_channel_name(&task_id);
        let (mut subscriber, _) = self.subscribe_stream(channel_key.clone(), None).await;
        subscriber.replay = history
            .get(&channel_key)
            .map(|(entries, _)| entries.clone())
            .unwrap_or_default();
        Ok(Box::new(subscriber))
    }
    async fn subscribe(
        &self,
        stream_id: Uuid,
    ) -> Result<Box<dyn StreamSubscriber>, StreamPubSubError> {
        let (subscriber, _) = self
            .subscribe_stream(legacy_channel_name(&stream_id), None)
            .await;
        Ok(Box::new(subscriber))
    }

    async fn subscribe_in_env(
        &self,
        env_id: Uuid,
        stream_id: Uuid,
    ) -> Result<Box<dyn StreamSubscriber>, StreamPubSubError> {
        let (subscriber, _) = self
            .subscribe_stream(channel_name(&env_id, &stream_id), None)
            .await;
        Ok(Box::new(subscriber))
    }

    async fn subscribe_in_env_after(
        &self,
        env_id: Uuid,
        stream_id: Uuid,
        position: &str,
    ) -> Result<Resumed<dyn StreamSubscriber>, StreamPubSubError> {
        let after = self.event_number(position);
        let (subscriber, complete) = self
            .subscribe_stream(channel_name(&env_id, &stream_id), after)
            .await;
        Ok(Resumed {
            subscriber: Box::new(subscriber),
            complete,
        })
    }
}

/// In-memory stream subscriber
pub struct MemStreamSubscriber {
    /// Messages a task's inbox got before anyone subscribed.
    replay: VecDeque<StreamEvent>,
    feed: Feed<StreamEvent>,
    channel_key: String,
    epoch: u64,
}

#[async_trait]
impl StreamSubscriber for MemStreamSubscriber {
    async fn next(&mut self) -> StreamNext {
        if let Some(event) = self.replay.pop_front() {
            return StreamNext::Event(event);
        }
        match self.feed.next(&self.channel_key).await {
            Some(event) => StreamNext::Event(event),
            None => StreamNext::Closed,
        }
    }

    fn position(&self) -> Option<String> {
        Some(format!("{}-{}", self.epoch, self.feed.position))
    }
}

#[async_trait]
impl McpSseTransportSessionStore for MemStreamPubSub {
    async fn put_mcp_sse_transport_session(
        &self,
        binding: McpSseTransportSessionBinding,
        _ttl: Duration,
    ) -> Result<(), StreamPubSubError> {
        self.cleanup_empty_channels().await;
        self.mcp_sse_transport_sessions
            .write()
            .await
            .insert(binding.transport_session_id, binding);
        Ok(())
    }

    async fn get_mcp_sse_transport_session(
        &self,
        transport_session_id: Uuid,
    ) -> Result<Option<McpSseTransportSessionBinding>, StreamPubSubError> {
        let binding = self
            .mcp_sse_transport_sessions
            .read()
            .await
            .get(&transport_session_id)
            .cloned();

        if matches!(binding, Some(ref b) if b.is_expired()) {
            self.delete_mcp_sse_transport_session(transport_session_id)
                .await?;
            return Ok(None);
        }

        Ok(binding)
    }

    async fn delete_mcp_sse_transport_session(
        &self,
        transport_session_id: Uuid,
    ) -> Result<(), StreamPubSubError> {
        self.mcp_sse_transport_sessions
            .write()
            .await
            .remove(&transport_session_id);
        Ok(())
    }
}

// ============================================================================
// Environment-level pub/sub (for dashboard real-time updates)
// ============================================================================

#[async_trait]
impl EnvPublisher for MemStreamPubSub {
    async fn publish_env(&self, event: EnvEvent) -> Result<(), StreamPubSubError> {
        if let EnvEvent::TaskComplete { task_id, .. } = &event {
            self.task_wakeups.notify(*task_id);
        }
        let env_id = event.env_id();
        let channel = self.channel(&self.env_channels, env_id).await;
        let receivers = channel.publish(&self.sequence, event);
        tracing::trace!("Published env event to {receivers} receivers for env {env_id}");
        Ok(())
    }
}

#[async_trait]
impl EnvSubscriberFactory for MemStreamPubSub {
    async fn subscribe_env(
        &self,
        env_id: Uuid,
    ) -> Result<Box<dyn EnvSubscriber>, StreamPubSubError> {
        let (subscriber, _) = self.subscribe_environment(env_id, None).await;
        Ok(Box::new(subscriber))
    }

    async fn subscribe_env_after(
        &self,
        env_id: Uuid,
        position: &str,
    ) -> Result<Resumed<dyn EnvSubscriber>, StreamPubSubError> {
        let after = self.event_number(position);
        let (subscriber, complete) = self.subscribe_environment(env_id, after).await;
        Ok(Resumed {
            subscriber: Box::new(subscriber),
            complete,
        })
    }
}

/// In-memory environment subscriber
pub struct MemEnvSubscriber {
    feed: Feed<EnvEvent>,
    env_id: Uuid,
    epoch: u64,
}

#[async_trait]
impl EnvSubscriber for MemEnvSubscriber {
    async fn next(&mut self) -> Option<EnvEvent> {
        self.feed.next(&self.env_id).await
    }

    fn position(&self) -> Option<String> {
        Some(format!("{}-{}", self.epoch, self.feed.position))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expect_event(next: StreamNext) -> StreamEvent {
        match next {
            StreamNext::Event(event) => event,
            other => panic!("expected stream event, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn task_inbox_replays_early_messages_then_live_without_duplicates() {
        let pubsub = MemStreamPubSub::new();
        let task = Uuid::new_v4();
        let env = Uuid::new_v4();
        let packet = |n| StreamEvent::TaskMessage {
            task_id: task.to_string(),
            env_id: Some(env),
            payload: serde_json::json!(n),
        };
        pubsub.publish(packet(1)).await.unwrap();
        let mut inbox = pubsub.subscribe_task(task).await.unwrap();
        pubsub.publish(packet(2)).await.unwrap();
        for expected in [1, 2] {
            let StreamNext::Event(StreamEvent::TaskMessage { payload, .. }) =
                tokio::time::timeout(std::time::Duration::from_secs(1), inbox.next())
                    .await
                    .unwrap()
            else {
                panic!("missing inbox message");
            };
            assert_eq!(payload, serde_json::json!(expected));
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), inbox.next())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_publish_subscribe() {
        let pubsub = MemStreamPubSub::new();
        let env_id = Uuid::new_v4();
        let stream_id = Uuid::new_v4();
        let run_id = Uuid::new_v4();

        // Create subscriber first
        let mut subscriber = pubsub.subscribe_in_env(env_id, stream_id).await.unwrap();

        // Publish an event
        let event = StreamEvent::RunStop {
            run_id,
            env_id,
            stream_id,
            event_id: None,
            result: Some(serde_json::json!({"test": "value"})),
        };
        pubsub.publish(event.clone()).await.unwrap();

        // Receive the event
        let received =
            tokio::time::timeout(std::time::Duration::from_millis(100), subscriber.next())
                .await
                .expect("timeout");
        let received = expect_event(received);

        assert_eq!(received.run_id(), run_id);
        assert_eq!(received.stream_id(), stream_id);
    }

    #[tokio::test]
    async fn test_multiple_subscribers() {
        let pubsub = MemStreamPubSub::new();
        let env_id = Uuid::new_v4();
        let stream_id = Uuid::new_v4();
        let run_id = Uuid::new_v4();

        // Create multiple subscribers
        let mut sub1 = pubsub.subscribe_in_env(env_id, stream_id).await.unwrap();
        let mut sub2 = pubsub.subscribe_in_env(env_id, stream_id).await.unwrap();

        // Publish an event
        let event = StreamEvent::RunStart {
            run_id,
            env_id,
            stream_id,
            event_id: None,
        };
        pubsub.publish(event).await.unwrap();

        // Both should receive the event
        let received1 = tokio::time::timeout(std::time::Duration::from_millis(100), sub1.next())
            .await
            .expect("timeout");
        let received1 = expect_event(received1);

        let received2 = tokio::time::timeout(std::time::Duration::from_millis(100), sub2.next())
            .await
            .expect("timeout");
        let received2 = expect_event(received2);

        assert_eq!(received1.run_id(), run_id);
        assert_eq!(received2.run_id(), run_id);
    }

    #[tokio::test]
    async fn test_env_scoped_stream_subscriber_does_not_receive_other_env_event() {
        let pubsub = MemStreamPubSub::new();
        let env_a = Uuid::new_v4();
        let env_b = Uuid::new_v4();
        let stream_id = Uuid::new_v4();

        let mut sub_a = pubsub.subscribe_in_env(env_a, stream_id).await.unwrap();

        let event = StreamEvent::RunStop {
            run_id: Uuid::new_v4(),
            env_id: env_b,
            stream_id,
            event_id: None,
            result: None,
        };
        pubsub.publish(event).await.unwrap();

        let received =
            tokio::time::timeout(std::time::Duration::from_millis(50), sub_a.next()).await;
        assert!(received.is_err());
    }

    fn data(env_id: Uuid, stream_id: Uuid, n: usize) -> StreamEvent {
        StreamEvent::StreamData {
            stream_data_id: Uuid::now_v7(),
            run_id: Uuid::nil(),
            env_id: Some(env_id),
            stream_id,
            data_type: "n".to_string(),
            payload: serde_json::json!(n),
        }
    }

    async fn next_number(subscriber: &mut dyn StreamSubscriber) -> usize {
        let next = tokio::time::timeout(Duration::from_secs(1), subscriber.next());
        match expect_event(next.await.unwrap()) {
            StreamEvent::StreamData { payload, .. } => payload.as_u64().unwrap() as usize,
            other => panic!("expected data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_subscription_continues_where_an_earlier_one_was() {
        let pubsub = MemStreamPubSub::new();
        let (env, stream) = (Uuid::new_v4(), Uuid::new_v4());
        let mut first = pubsub.subscribe_in_env(env, stream).await.unwrap();
        let start = first.position().unwrap();
        for n in 0..3 {
            pubsub.publish(data(env, stream, n)).await.unwrap();
            // Another stream's events are not this one's.
            pubsub.publish(data(env, Uuid::new_v4(), 99)).await.unwrap();
        }
        assert_eq!(next_number(first.as_mut()).await, 0);
        let position = first.position().unwrap();
        drop(first);

        let mut resumed = pubsub
            .subscribe_in_env_after(env, stream, &position)
            .await
            .unwrap();
        assert!(resumed.complete);
        assert_eq!(resumed.subscriber.position().unwrap(), position);
        pubsub.publish(data(env, stream, 3)).await.unwrap();
        for n in 1..4 {
            assert_eq!(next_number(resumed.subscriber.as_mut()).await, n);
        }
        let mut again = pubsub
            .subscribe_in_env_after(env, stream, &start)
            .await
            .unwrap();
        assert!(again.complete);
        assert_eq!(next_number(again.subscriber.as_mut()).await, 0);
    }

    #[tokio::test]
    async fn a_position_with_events_gone_says_so() {
        let pubsub = MemStreamPubSub::new();
        let (env, stream) = (Uuid::new_v4(), Uuid::new_v4());
        let start = pubsub
            .subscribe_in_env(env, stream)
            .await
            .unwrap()
            .position()
            .unwrap();
        for n in 0..=RECENT_EVENTS {
            pubsub.publish(data(env, stream, n)).await.unwrap();
        }
        let mut resumed = pubsub
            .subscribe_in_env_after(env, stream, &start)
            .await
            .unwrap();
        assert!(!resumed.complete);
        // Told once: a client that reconnects before the next event has the
        // position after what is gone.
        let position = resumed.subscriber.position().unwrap();
        assert_ne!(position, start);
        let again = pubsub
            .subscribe_in_env_after(env, stream, &position)
            .await
            .unwrap();
        assert!(again.complete);
        assert_eq!(next_number(resumed.subscriber.as_mut()).await, 1);

        // Positions of another process, or of nobody, start at the newest.
        let other = format!("{}-1", pubsub.epoch - 1);
        let ahead = format!("{}-999999", pubsub.epoch);
        for position in [other.as_str(), ahead.as_str(), "", "a-b", "1", "+1-1"] {
            let resumed = pubsub
                .subscribe_in_env_after(env, stream, position)
                .await
                .unwrap();
            assert!(!resumed.complete, "{position}");
            assert!(resumed.subscriber.position() != Some(start.clone()));
        }

        // A channel dropped and made again does not know what it had.
        let quiet = pubsub
            .subscribe_in_env(env, Uuid::new_v4())
            .await
            .unwrap()
            .position()
            .unwrap();
        pubsub.publish(data(env, stream, 0)).await.unwrap();
        pubsub.channels.write().await.clear();
        let resumed = pubsub
            .subscribe_in_env_after(env, stream, &quiet)
            .await
            .unwrap();
        assert!(!resumed.complete);
    }

    #[tokio::test]
    async fn test_no_subscribers_ok() {
        let pubsub = MemStreamPubSub::new();
        let env_id = Uuid::new_v4();
        let stream_id = Uuid::new_v4();
        let run_id = Uuid::new_v4();

        // Publish without subscribers - should not error
        let event = StreamEvent::RunStop {
            run_id,
            env_id,
            stream_id,
            event_id: None,
            result: None,
        };
        let result = pubsub.publish(event).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_cleanup_empty_channels() {
        let pubsub = MemStreamPubSub::new();
        let stream_id = Uuid::new_v4();

        let age = |channel: &Channel<StreamEvent>| {
            channel.state().used = Instant::now()
                .checked_sub(CHANNEL_IDLE + Duration::from_secs(1))
                .unwrap()
        };
        let subscriber = pubsub.subscribe(stream_id).await.unwrap();
        let key = legacy_channel_name(&stream_id);
        let channel = Arc::clone(&pubsub.channels.read().await[&key]);
        age(&channel);
        pubsub.cleanup_empty_channels().await;
        assert_eq!(pubsub.channels.read().await.len(), 1);

        // A client that lost its connection may still come back.
        drop(subscriber);
        channel.state().used = Instant::now();
        pubsub.cleanup_empty_channels().await;
        assert_eq!(pubsub.channels.read().await.len(), 1);

        age(&channel);
        pubsub.cleanup_empty_channels().await;
        assert_eq!(pubsub.channels.read().await.len(), 0);
    }

    #[tokio::test]
    async fn test_task_completion_wakeup_routing_and_cleanup() {
        let pubsub = MemStreamPubSub::new();
        let cloned = pubsub.clone();
        let env_id = Uuid::now_v7();
        let task_a = Uuid::now_v7();
        let task_b = Uuid::now_v7();

        let guard_a1 = pubsub.watch_task_completion(task_a);
        let guard_a2 = cloned.watch_task_completion(task_a);
        let guard_b = pubsub.watch_task_completion(task_b);
        assert_eq!(pubsub.task_wakeup_waiter_count(), 3);

        cloned
            .publish_env(EnvEvent::TaskComplete {
                task_id: task_a,
                env_id,
                stream_id: Uuid::now_v7(),
                function_name: "::app/work".to_string(),
                status: "completed".to_string(),
                duration_ms: Some(5),
                error: None,
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_millis(50), guard_a1.notified())
            .await
            .expect("waiter 1 on task_a must wake");
        tokio::time::timeout(Duration::from_millis(50), guard_a2.notified())
            .await
            .expect("waiter 2 on task_a via clone must wake");
        assert!(
            tokio::time::timeout(Duration::from_millis(20), guard_b.notified())
                .await
                .is_err(),
            "unrelated task_b waiter must stay quiet"
        );

        drop(guard_a1);
        drop(guard_a2);
        drop(guard_b);
        assert_eq!(pubsub.task_wakeup_waiter_count(), 0);
    }
}
