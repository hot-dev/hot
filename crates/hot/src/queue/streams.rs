//! Redis Streams queue implementation
//!
//! Uses Redis Streams with consumer groups for reliable message processing.
//! This implementation supports both standalone and cluster mode.
//!
//! Key features:
//! - Consumer groups for distributed processing
//! - Automatic retry via delivery count tracking
//! - XAUTOCLAIM for orphan recovery
//! - Full cluster mode support
//! - Connection caching to minimize Redis connection overhead

use super::{
    OrphanRecovery, Queue, QueueInfrastructureError, QueueProcessingError, QueueProcessor,
    queue_timing_enabled, queue_wait_target_p99_ms,
};
use crate::data::serialization::Serialization;
use redis::cluster::ClusterClient;
use redis::cluster_async::ClusterConnection as AsyncClusterConnection;
use redis::{Client, aio::MultiplexedConnection};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::{HashSet, VecDeque};
use std::error::Error;
use std::future::Future;
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use uuid::Uuid;
use zstd::{Decoder, Encoder};

/// Default consumer group name for Hot queues
pub(crate) const DEFAULT_CONSUMER_GROUP: &str = "hot-workers";

/// Maximum number of retries before moving to dead letter queue
const MAX_PROCESSING_RETRIES: usize = 3;

/// Reason-token opt-in for carrying the cumulative delivery count across an
/// infrastructure requeue.
///
/// `requeue_msg_for_infrastructure_retry` XADDs a FRESH stream entry (and
/// ACKs the old one), which starts its retry count over — so by
/// default infrastructure retries never consume the
/// `MAX_PROCESSING_RETRIES` budget. That is deliberate for healthy
/// deferrals (e.g. a running task redelivered while it executes, which can
/// legitimately requeue dozens of times over hours). But a requeue loop
/// driven by a *deterministic* failure (e.g. an event-handler setup that
/// can never finish inside its watchdog) would spin forever.
///
/// Workers opt a requeue into bounded escalation by including this token in
/// the `QueueInfrastructureError` message: the fresh entry is then stamped
/// with a `prior_deliveries` field carrying `attempts + old_prior_deliveries`
/// (see `record_attempt`), and the DLQ gate compares the cumulative total
/// against `MAX_PROCESSING_RETRIES`. Entries without the field read as 0,
/// so old in-flight messages and never-counted requeues keep today's
/// behavior.
///
/// An accrued count is never lost: an opted-out requeue of a message that
/// already carries `prior_deliveries > 0` re-stamps the existing value
/// unchanged (it consumes no budget but does not reset it either), so a
/// deterministic stall that alternates counted and uncounted failure
/// reasons still escalates to the DLQ.
///
/// This lives in the reason string (same bracketed-token idiom the workers
/// already use for `[event-setup-timeout]` and friends) so the opt-in can
/// travel from worker code to both queue backends without widening
/// `QueueInfrastructureError` itself.
pub const PRESERVE_DELIVERY_COUNT_TOKEN: &str = "[preserve-delivery-count]";

/// Whether an infrastructure-retry reason opts into carrying the cumulative
/// delivery count across the requeue (see [`PRESERVE_DELIVERY_COUNT_TOKEN`]).
pub fn infrastructure_requeue_preserves_delivery_count(reason: &str) -> bool {
    reason.contains(PRESERVE_DELIVERY_COUNT_TOKEN)
}

/// DLQ gate: the message's cumulative delivery total — its current PEL
/// delivery count plus any count carried across opted-in infrastructure
/// requeues — has exceeded the retry budget.
fn exceeded_processing_retries(delivery_count: usize, prior_deliveries: usize) -> bool {
    delivery_count.saturating_add(prior_deliveries) > MAX_PROCESSING_RETRIES
}

/// Idle time in milliseconds before claiming orphaned messages
const ORPHAN_IDLE_MS: u64 = 60_000; // 1 minute

/// Consumers with 0 pending messages idle longer than this are removed.
const IDLE_CONSUMER_NO_PENDING_MS: u64 = 3_600_000; // 1 hour

/// Consumers WITH pending messages idle longer than this are removed
/// (2x the max task timeout of 24 hours from `MAX_TIMEOUT_MS` in
/// `lang/hot/task.rs`). Anything pending past this point is genuinely stuck;
/// the older 14-day grace window let UUID-named consumers from previous
/// deploys hold messages in PEL across multiple worker generations and
/// prevent the live worker from reclaiming them.
const IDLE_CONSUMER_WITH_PENDING_MS: u64 = 48 * 3_600_000; // 48 hours

/// Consumers whose last *interaction* (XREADGROUP/XAUTOCLAIM/...) was longer
/// ago than this are considered dead even if their PEL entries keep getting
/// touched by orphan reclaim (which resets `idle`). Without this guard a
/// consumer from a long-dead worker can hold PEL entries forever, because
/// `XAUTOCLAIM` keeps refreshing per-entry idle while the consumer's
/// `inactive` clock just runs.
const INACTIVE_CONSUMER_THRESHOLD_MS: u64 = 24 * 3_600_000; // 24 hours

/// Fallback stream retention when there are no pending messages at all.
const DEFAULT_STREAM_RETENTION_MS: u64 = 30 * 24 * 3_600_000; // 30 days

/// How many messages to fetch per XREADGROUP call by default. Keep direct
/// users at one-at-a-time so a single local worker does not hide backlog in
/// PEL/prefetch; high-capacity workers opt in via `with_read_batch_size`.
const READ_BATCH_SIZE: usize = 1;

/// Soft upper bound on stream length. Every XADD trims back toward it (see
/// `trim_stream_lua!`), but never past the oldest entry still pending in a
/// consumer group: trimming a delivery a worker is still running would leave
/// nothing to redeliver if that worker died.
const STREAM_MAXLEN: u64 = 100_000;

/// Hard upper bound on stream length. An entry pending for a very long time
/// (an hours-long run on a busy shared stream) pins the soft trim floor;
/// past this length the stream is trimmed to it regardless, pending entries
/// included, so Redis memory stays bounded. A worker still running a trimmed
/// entry keeps running it (see [`PendingTouch::Trimmed`]).
const STREAM_HARD_MAXLEN: u64 = 10 * STREAM_MAXLEN;

/// Soft upper bound on dead-letter stream length (`XADD MAXLEN ~`).
const DLQ_MAXLEN: u64 = 10_000;

/// Most delayed retries moved back into the stream by one promotion pass.
const DELAYED_PROMOTE_BATCH: usize = 100;

/// How long past its retry's due time, or its wake, a wake key's record is kept:
/// long enough for the retry to be delivered and deferred again, so that
/// `is_deferred` does not take a message in a worker's hands for a lost one.
const WAKE_RECORD_GRACE_MS: u64 = 5_000;

/// Lua helpers shared by every script that appends to a work stream.
///
/// `trim_stream` replaces `XADD MAXLEN ~`: once the stream is longer than
/// `maxlen` it trims with `MINID ~ <oldest pending id>` across all groups,
/// so ACKed history goes but pending deliveries stay; only past
/// `hard_maxlen` does it fall back to `MAXLEN ~ hard_maxlen`. Without
/// pending entries it trims to `maxlen` as `XADD MAXLEN ~` did. The
/// XINFO/XPENDING scan only runs once the stream is over `maxlen`.
///
/// A macro rather than a `const` so scripts can `concat!` it at compile time.
macro_rules! trim_stream_lua {
    () => {
        r#"
local function stream_id_before(a, b)
    local a_ms, a_seq = string.match(a, '^(%d+)-(%d+)$')
    local b_ms, b_seq = string.match(b, '^(%d+)-(%d+)$')
    if tonumber(a_ms) ~= tonumber(b_ms) then
        return tonumber(a_ms) < tonumber(b_ms)
    end
    return tonumber(a_seq) < tonumber(b_seq)
end

local function trim_stream(stream, maxlen, hard_maxlen)
    if redis.call('XLEN', stream) <= maxlen then
        return
    end
    local floor = nil
    for _, group in ipairs(redis.call('XINFO', 'GROUPS', stream)) do
        local name, pending = nil, 0
        for i = 1, #group, 2 do
            if group[i] == 'name' then
                name = group[i + 1]
            elseif group[i] == 'pending' then
                pending = group[i + 1]
            end
        end
        if name and pending > 0 then
            local oldest = redis.call('XPENDING', stream, name)[2]
            if oldest and (floor == nil or stream_id_before(oldest, floor)) then
                floor = oldest
            end
        end
    end
    if floor == nil then
        redis.call('XTRIM', stream, 'MAXLEN', '~', maxlen)
        return
    end
    redis.call('XTRIM', stream, 'MINID', '~', floor)
    if redis.call('XLEN', stream) > hard_maxlen then
        redis.call('XTRIM', stream, 'MAXLEN', '~', hard_maxlen)
    end
end
"#
    };
}

/// XADD one item, then trim. KEYS[1] stream; ARGV[1] payload, ARGV[2]
/// maxlen, ARGV[3] hard maxlen.
const ENQUEUE_LUA: &str = concat!(
    trim_stream_lua!(),
    r#"
local id = redis.call('XADD', KEYS[1], '*', 'payload', ARGV[1])
trim_stream(KEYS[1], tonumber(ARGV[2]), tonumber(ARGV[3]))
return id
"#
);

/// Lua helper shared by the scripts that end a delayed retry's wait: move the
/// retry `id` from the delayed set back into the stream.
macro_rules! promote_delayed_lua {
    () => {
        r#"
local function promote_delayed(stream, delayed, entries, id)
    local names = {id .. ':payload', id .. ':reason', id .. ':timestamp', id .. ':prior_deliveries'}
    local f = redis.call('HMGET', entries, unpack(names))
    if f[1] then
        local fields = {
            'payload', f[1],
            'retry_reason', f[2] or '',
            'original_id', id,
            'timestamp', f[3] or ''
        }
        if f[4] and f[4] ~= '' then
            fields[#fields + 1] = 'prior_deliveries'
            fields[#fields + 1] = f[4]
        end
        redis.call('XADD', stream, '*', unpack(fields))
    end
    redis.call('HDEL', entries, unpack(names))
    redis.call('ZREM', delayed, id)
end
"#
    };
}

/// End the wait of the delayed retry deferred under a wake key. KEYS[1]
/// stream, KEYS[2] delayed ZSET, KEYS[3] delayed entries hash, KEYS[4] the
/// wake key's record (the retry's id); ARGV[1] maxlen, ARGV[2] hard maxlen,
/// ARGV[3] how long to keep the record from now on, ms. Returns 0 if the retry
/// has already left the delayed set.
const WAKE_DEFERRED_LUA: &str = concat!(
    trim_stream_lua!(),
    promote_delayed_lua!(),
    r#"
local id = redis.call('GET', KEYS[4])
if not id or not redis.call('ZSCORE', KEYS[2], id) then
    return 0
end
promote_delayed(KEYS[1], KEYS[2], KEYS[3], id)
redis.call('PEXPIRE', KEYS[4], ARGV[3])
trim_stream(KEYS[1], tonumber(ARGV[1]), tonumber(ARGV[2]))
return 1
"#
);

/// Move due delayed retries back into the stream. KEYS[1] stream, KEYS[2]
/// delayed ZSET (member: the deferred entry's id, score: due Unix ms),
/// KEYS[3] delayed entries hash (`<id>:<field>`), KEYS[4] interrupted ZSET,
/// KEYS[5] interrupted entries hash; ARGV[1] now ms, ARGV[2] batch size,
/// ARGV[3] maxlen, ARGV[4] hard maxlen, ARGV[5] the caller's group, ARGV[6]
/// its consumer. Returns the number handled, the next due time on the
/// caller's clock (nil when nothing is left), and how many interrupted
/// deliveries are now the caller's to redeliver from its pending list.
///
/// The interrupted keys hold the deliveries a worker was still running when
/// it shut down (see `RedisStreamQueue::hand_back_interrupted_entry`). Each
/// is still that consumer's pending entry. Once its time has come by THIS
/// server's clock, the caller takes the entry into its own pending list,
/// exactly as its janitor's `XAUTOCLAIM ... JUSTID` would after the orphan
/// idle (delivery count untouched, idle clock reset): the orphan reclaim,
/// done early. Nothing is copied into the stream, so no consumer is handed
/// the delivery as a fresh message, and a worker from before these keys
/// existed, which never reads them, meets the entry only through its own
/// orphan reclaim, as it always did.
///
/// A record whose entry has since been acknowledged, reclaimed, redelivered
/// (its owner or delivery count changed) or deleted is only dropped: whoever
/// has the entry now runs it. One recorded for another group is left for a
/// claimer of that group.
const PROMOTE_DELAYED_LUA: &str = concat!(
    trim_stream_lua!(),
    promote_delayed_lua!(),
    r#"
local due = redis.call('ZRANGEBYSCORE', KEYS[2], '-inf', ARGV[1], 'LIMIT', 0, tonumber(ARGV[2]))
for _, id in ipairs(due) do
    promote_delayed(KEYS[1], KEYS[2], KEYS[3], id)
end
if #due > 0 then
    trim_stream(KEYS[1], tonumber(ARGV[3]), tonumber(ARGV[4]))
end
local handled, claimed = #due, 0
local next_due = redis.call('ZRANGE', KEYS[2], 0, 0, 'WITHSCORES')[2] or false
if redis.call('EXISTS', KEYS[4]) == 1 then
    local t = redis.call('TIME')
    local server_ms = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
    local parked = redis.call(
        'ZRANGEBYSCORE', KEYS[4], '-inf', server_ms, 'LIMIT', 0, tonumber(ARGV[2])
    )
    for _, id in ipairs(parked) do
        local names = {id .. ':group', id .. ':consumer', id .. ':deliveries'}
        local f = redis.call('HMGET', KEYS[5], unpack(names))
        if not f[1] or f[1] == ARGV[5] then
            local owned = {}
            if f[1] and f[2] then
                -- A group that is gone has no pending entry.
                owned = redis.pcall('XPENDING', KEYS[1], f[1], id, id, 1, f[2])
            end
            -- An XCLAIM of a deleted entry would drop it from the pending
            -- list: such an entry stays as it is.
            if type(owned) == 'table' and not owned.err and #owned > 0
                and tostring(owned[1][4]) == f[3]
                and #redis.call('XRANGE', KEYS[1], id, id) > 0 then
                redis.call('XCLAIM', KEYS[1], f[1], ARGV[6], 0, id, 'JUSTID')
                claimed = claimed + 1
            end
            redis.call('HDEL', KEYS[5], unpack(names))
            redis.call('ZREM', KEYS[4], id)
            handled = handled + 1
        end
    end
    -- The next one, on the caller's clock.
    local next_parked = redis.call('ZRANGEBYSCORE', KEYS[4], '(' .. server_ms, '+inf', 'WITHSCORES', 'LIMIT', 0, 1)[2]
    if next_parked then
        local at = tonumber(ARGV[1]) + (tonumber(next_parked) - server_ms)
        if not next_due or at < tonumber(next_due) then
            next_due = string.format('%d', at)
        end
    end
end
return {handled, next_due, claimed}
"#
);

/// What a keepalive touch found for a delivery this consumer claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingTouch {
    /// The idle clock was reset: this consumer still owns the delivery.
    Touched,
    /// The stream entry is gone (trimmed or deleted). No consumer can be
    /// handed it again, so the claim stands, but its idle clock can no
    /// longer be reset: an XCLAIM of a deleted entry drops it from the PEL.
    Trimmed,
    /// Another consumer owns the delivery now: it was reclaimed.
    Reclaimed,
    /// The delivery is no longer pending: it was acknowledged.
    Acked,
}

/// Delete a consumer only if, at this instant, it has nothing pending and is
/// idle past ARGV[3] ms (or, when ARGV[4] >= 0, inactive past ARGV[4] ms).
/// XGROUP DELCONSUMER discards the consumer's pending entries, so checking
/// first and deleting in a second command could discard what a consumer that
/// woke up in between had just read. Returns 1 when it deleted the consumer,
/// 0 when the consumer no longer qualifies or is already gone.
///
/// KEYS[1] = stream, ARGV[1] = group, ARGV[2] = consumer,
/// ARGV[3] = idle threshold in ms, ARGV[4] = inactive threshold in ms or -1
const DELETE_STALE_CONSUMER_LUA: &str = r#"
for _, consumer in ipairs(redis.call('XINFO', 'CONSUMERS', KEYS[1], ARGV[1])) do
    local name, pending, idle, inactive
    for i = 1, #consumer, 2 do
        local field = consumer[i]
        if field == 'name' then
            name = consumer[i + 1]
        elseif field == 'pending' then
            pending = tonumber(consumer[i + 1])
        elseif field == 'idle' then
            idle = tonumber(consumer[i + 1])
        elseif field == 'inactive' then
            inactive = tonumber(consumer[i + 1])
        end
    end
    if name == ARGV[2] then
        local min_inactive = tonumber(ARGV[4])
        local stale = (idle or 0) > tonumber(ARGV[3])
            or (min_inactive >= 0 and (inactive or -1) > min_inactive)
        if pending ~= 0 or not stale then
            return 0
        end
        redis.call('XGROUP', 'DELCONSUMER', KEYS[1], ARGV[1], ARGV[2])
        return 1
    end
end
return 0
"#;

/// Most skipped entries `fast_forward_if_stale` counts for its log line.
const FAST_FORWARD_COUNT_LIMIT: usize = 1_000;

/// `fast_forward_if_stale` as one step: move a group's last-delivered-id to
/// ARGV[2] when it is older than ARGV[3] (milliseconds), and never backwards.
/// Returns {the id it moved from, entries skipped, counted up to ARGV[4]}, or
/// nil when it moved nothing.
///
/// KEYS[1] = stream, ARGV[1] = group, ARGV[2] = new last-delivered-id,
/// ARGV[3] = stale floor in ms, ARGV[4] = count limit
const FAST_FORWARD_LUA: &str = r#"
local groups = redis.pcall('XINFO', 'GROUPS', KEYS[1])
if type(groups) ~= 'table' or groups.err then
    return false
end
local last
for _, group in ipairs(groups) do
    local name, id
    for i = 1, #group, 2 do
        if group[i] == 'name' then
            name = group[i + 1]
        elseif group[i] == 'last-delivered-id' then
            id = group[i + 1]
        end
    end
    if name == ARGV[1] then
        last = id
        break
    end
end
if not last then
    return false
end
local last_ms = tonumber(string.match(last, '^(%d+)-'))
local target_ms = tonumber(string.match(ARGV[2], '^(%d+)-'))
if not last_ms or last_ms >= tonumber(ARGV[3]) or last_ms >= target_ms then
    return false
end
local skipped = #redis.call('XRANGE', KEYS[1], '(' .. last, ARGV[2], 'COUNT', ARGV[4])
redis.call('XGROUP', 'SETID', KEYS[1], ARGV[1], ARGV[2])
return {last, skipped}
"#;

/// Block duration (ms) used by `process_blocking` for the new-message read.
/// Workers that select! over multiple queues park here so we avoid hot
/// looping while staying responsive to shutdown via the outer select.
const PROCESS_BLOCKING_MS: u64 = 5_000;
/// Client-side ceiling for all queue Redis commands. This exceeds the longest
/// server-side queue BLOCK (5s), while still bounding commands that otherwise
/// have no redis-rs response timeout.
const REDIS_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum server-side `XREADGROUP BLOCK` duration (ms) while all pending
/// entries belong to active workers. Fresh backlog still wakes immediately
/// inside Redis (no polling delay), while bounding how long a failed/dropped
/// lease's PEL entry or a newly scheduled delayed retry waits before
/// `refill_prefetch` re-checks `read_own_pending` and `promote_due_delayed`.
const IN_FLIGHT_BLOCK_MS: u64 = 250;
/// Periodic fallback interval (ms) for checking `read_own_pending` when no
/// local retry, dropped lease, or orphan reclaim has marked our PEL dirty.
/// Bounds how long an out-of-band XAUTOCLAIM into our consumer name can wait,
/// while avoiding an O(in_flight) Lua script on every steady-state refill.
const OWN_PENDING_RECHECK_MS: u64 = 5_000;
/// Fast Zstd compression level for Redis stream payloads (produces standard
/// zstd frames identical to level 6 for all readers, at ~5x lower CPU).
const ZSTD_COMPRESSION_LEVEL: i32 = 1;

static ENQUEUE_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| redis::Script::new(ENQUEUE_LUA));
static PROMOTE_DELAYED_SCRIPT: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(PROMOTE_DELAYED_LUA));
static WAKE_DEFERRED_SCRIPT: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(WAKE_DEFERRED_LUA));
static DELETE_STALE_CONSUMER_SCRIPT: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(DELETE_STALE_CONSUMER_LUA));
static FAST_FORWARD_SCRIPT: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(FAST_FORWARD_LUA));
static TOUCH_PENDING_ENTRY_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
            local function entry_exists()
                return #redis.call('XRANGE', KEYS[1], ARGV[3], ARGV[3]) > 0
            end
            local owned = redis.call(
                'XPENDING', KEYS[1], ARGV[1], ARGV[3], ARGV[3], 1, ARGV[2]
            )
            if #owned > 0 then
                if not entry_exists() then
                    return 2
                end
                redis.call('XCLAIM', KEYS[1], ARGV[1], ARGV[2], 0, ARGV[3], 'JUSTID')
                return 1
            end
            if #redis.call('XPENDING', KEYS[1], ARGV[1], ARGV[3], ARGV[3], 1) > 0 then
                return 3
            end
            if not entry_exists() then
                return 2
            end
            return 0
        "#,
    )
});
static CLAIM_CONSUMER_PENDING_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
            local entries = redis.call('XPENDING', KEYS[1], ARGV[1], '-', '+', 100, ARGV[2])
            if #entries == 0 then
                return 0
            end
            local args = {KEYS[1], ARGV[1], ARGV[3], 0}
            for _, entry in ipairs(entries) do
                args[#args + 1] = entry[1]
            end
            args[#args + 1] = 'JUSTID'
            redis.call('XCLAIM', unpack(args))
            return #entries
        "#,
    )
});
static RECORD_ATTEMPT_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
            local starts = redis.call('INCR', KEYS[1])
            redis.call('PEXPIRE', KEYS[1], ARGV[1])
            return starts
        "#,
    )
});
static READ_OWN_PENDING_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
            local want = tonumber(ARGV[3])
            local busy = {}
            for i = 4, #ARGV do
                busy[ARGV[i]] = true
            end
            local pending = redis.call(
                'XPENDING', KEYS[1], ARGV[1], '-', '+', want + #ARGV - 3, ARGV[2]
            )
            local live = {KEYS[1], ARGV[1], ARGV[2], 0}
            local redeliver = {KEYS[1], ARGV[1], ARGV[2], 0}
            local live_count, redeliver_count = 0, 0
            for _, entry in ipairs(pending) do
                if busy[entry[1]] then
                    live[#live + 1] = entry[1]
                    live_count = live_count + 1
                elseif redeliver_count < want then
                    redeliver[#redeliver + 1] = entry[1]
                    redeliver_count = redeliver_count + 1
                end
            end
            if live_count > 0 then
                live[#live + 1] = 'JUSTID'
                redis.call('XCLAIM', unpack(live))
            end
            local claimed = {}
            if redeliver_count > 0 then
                claimed = redis.call('XCLAIM', unpack(redeliver))
            end
            return {live_count, claimed}
        "#,
    )
});
static ACK_PROCESSED_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
            local acked = redis.call('XACK', KEYS[1], ARGV[1], ARGV[2])
            redis.call('DEL', KEYS[2])
            return acked
        "#,
    )
});
static DEFER_INFRA_RETRY_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
            local acked = redis.call('XACK', KEYS[1], ARGV[1], ARGV[2])
            if acked ~= 1 then
                return redis.error_reply('infra retry XACK failed for ' .. ARGV[2])
            end
            local id = ARGV[2]
            redis.call(
                'HSET', KEYS[3],
                id .. ':payload', ARGV[4],
                id .. ':reason', ARGV[5],
                id .. ':timestamp', ARGV[6],
                id .. ':prior_deliveries', ARGV[7]
            )
            redis.call('ZADD', KEYS[2], ARGV[3], id)
            redis.call('DEL', KEYS[4])
            if KEYS[5] then
                redis.call('SET', KEYS[5], id, 'PX', ARGV[8])
            end
            return 1
        "#,
    )
});
static REQUEUE_INFRA_RETRY_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(concat!(
        trim_stream_lua!(),
        r#"
            local fields = {
                'payload',
                ARGV[4],
                'retry_reason',
                ARGV[5],
                'original_id',
                ARGV[2],
                'timestamp',
                ARGV[6]
            }
            if ARGV[7] ~= '' then
                fields[#fields + 1] = 'prior_deliveries'
                fields[#fields + 1] = ARGV[7]
            end
            local new_id = redis.call('XADD', KEYS[1], '*', unpack(fields))
            local acked = redis.call('XACK', KEYS[1], ARGV[1], ARGV[2])
            if acked ~= 1 then
                redis.call('XDEL', KEYS[1], new_id)
                return redis.error_reply('infra retry XACK failed for ' .. ARGV[2])
            end
            redis.call('DEL', KEYS[2])
            trim_stream(KEYS[1], tonumber(ARGV[3]), tonumber(ARGV[8]))
            return new_id
        "#
    ))
});
static HAND_BACK_UNSTARTED_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(concat!(
        trim_stream_lua!(),
        r#"
            local owned = redis.call(
                'XPENDING', KEYS[1], ARGV[1], ARGV[3], ARGV[3], 1, ARGV[2]
            )
            if #owned == 0 or tonumber(owned[1][4]) ~= 1 then
                return 0
            end
            if redis.call('EXISTS', KEYS[2]) == 1 then
                return 0
            end
            local entry = redis.call('XRANGE', KEYS[1], ARGV[3], ARGV[3])
            if #entry == 0 then
                return 0
            end
            local payload, prior = nil, ''
            local values = entry[1][2]
            for i = 1, #values, 2 do
                if values[i] == 'payload' then
                    payload = values[i + 1]
                elseif values[i] == 'prior_deliveries' then
                    prior = values[i + 1]
                end
            end
            if not payload then
                return 0
            end
            local fields = {
                'payload',
                payload,
                'retry_reason',
                ARGV[5],
                'original_id',
                ARGV[3],
                'timestamp',
                ARGV[6]
            }
            if prior ~= '' then
                fields[#fields + 1] = 'prior_deliveries'
                fields[#fields + 1] = prior
            end
            redis.call('XADD', KEYS[1], '*', unpack(fields))
            redis.call('XACK', KEYS[1], ARGV[1], ARGV[3])
            trim_stream(KEYS[1], tonumber(ARGV[4]), tonumber(ARGV[7]))
            return 1
        "#
    ))
});
static HAND_BACK_RETRY_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(concat!(
        trim_stream_lua!(),
        r#"
            local owned = redis.call(
                'XPENDING', KEYS[1], ARGV[1], ARGV[3], ARGV[3], 1, ARGV[2]
            )
            if #owned == 0 then
                return 0
            end
            local counted = redis.call('GET', KEYS[2])
            local starts = counted and tonumber(counted)
            if not starts or starts < 1 then
                return 0
            end
            local entry = redis.call('XRANGE', KEYS[1], ARGV[3], ARGV[3])
            if #entry == 0 then
                return 0
            end
            local payload, prior = nil, 0
            local values = entry[1][2]
            for i = 1, #values, 2 do
                if values[i] == 'payload' then
                    payload = values[i + 1]
                elseif values[i] == 'prior_deliveries' then
                    prior = tonumber(values[i + 1]) or 0
                end
            end
            if not payload then
                return 0
            end
            redis.call(
                'XADD', KEYS[1], '*',
                'payload', payload,
                'retry_reason', ARGV[5],
                'original_id', ARGV[3],
                'timestamp', ARGV[6],
                'prior_deliveries', string.format('%d', starts + prior)
            )
            redis.call('XACK', KEYS[1], ARGV[1], ARGV[3])
            redis.call('DEL', KEYS[2])
            trim_stream(KEYS[1], tonumber(ARGV[4]), tonumber(ARGV[7]))
            return 1
        "#
    ))
});
static HAND_BACK_INTERRUPTED_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
            local owned = redis.call(
                'XPENDING', KEYS[1], ARGV[1], ARGV[3], ARGV[3], 1, ARGV[2]
            )
            if #owned == 0 then
                return 0
            end
            local counted = redis.call('GET', KEYS[4])
            local starts = counted and tonumber(counted)
            if not starts or starts < 1 then
                return 0
            end
            if #redis.call('XRANGE', KEYS[1], ARGV[3], ARGV[3]) == 0 then
                return 0
            end
            local t = redis.call('TIME')
            local due = string.format(
                '%d',
                tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000) + tonumber(ARGV[4])
            )
            local id = ARGV[3]
            redis.call(
                'HSET', KEYS[3],
                id .. ':group', ARGV[1],
                id .. ':consumer', ARGV[2],
                id .. ':deliveries', tostring(owned[1][4])
            )
            redis.call('ZADD', KEYS[2], due, id)
            return 1
        "#,
    )
});
static MOVE_MSG_TO_DLQ_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
            local new_id = redis.call(
                'XADD',
                KEYS[2],
                'MAXLEN',
                '~',
                ARGV[3],
                '*',
                'payload',
                ARGV[4],
                'reason',
                ARGV[5],
                'original_id',
                ARGV[2],
                'timestamp',
                ARGV[6]
            )
            local acked = redis.call('XACK', KEYS[1], ARGV[1], ARGV[2])
            if acked ~= 1 then
                redis.call('XDEL', KEYS[2], new_id)
                return redis.error_reply('DLQ move XACK failed for ' .. ARGV[2])
            end
            redis.call('DEL', KEYS[3])
            return new_id
        "#,
    )
});
/// Most PEL reads one `release_unstarted` call makes, and the fewest entries
/// each of them lists.
const RELEASE_UNSTARTED_MAX_PASSES: usize = 64;
const RELEASE_UNSTARTED_PAGE: usize = 100;

#[derive(Debug)]
pub enum StreamsQueueError {
    RedisError(String),
    SerializationError(String),
    DeserializationError(String),
    RetryLimitExceeded,
}

impl std::fmt::Display for StreamsQueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RedisError(e) => write!(f, "Redis error: {}", e),
            Self::SerializationError(e) => write!(f, "Serialization error: {}", e),
            Self::DeserializationError(e) => write!(f, "Deserialization error: {}", e),
            Self::RetryLimitExceeded => write!(f, "Retry limit exceeded"),
        }
    }
}

impl std::error::Error for StreamsQueueError {}

impl From<redis::RedisError> for StreamsQueueError {
    fn from(e: redis::RedisError) -> Self {
        Self::RedisError(e.to_string())
    }
}

impl From<redis::ParsingError> for StreamsQueueError {
    fn from(e: redis::ParsingError) -> Self {
        Self::RedisError(e.to_string())
    }
}

/// Successful worker completion is only durable once Redis confirms that the
/// exact pending entry was acknowledged. Treating `0` as success can silently
/// drop the only retry signal after a task's terminal DB write failed.
fn require_single_stream_ack(
    ack_value: &redis::Value,
    msg_id: &str,
) -> Result<(), StreamsQueueError> {
    let acked: i64 = redis::from_redis_value_ref(ack_value)?;
    if acked != 1 {
        return Err(StreamsQueueError::RedisError(format!(
            "XACK for message {} affected {} entries",
            msg_id, acked
        )));
    }
    Ok(())
}

/// Pull a named field out of a single XINFO GROUPS record.
///
/// `XINFO GROUPS <stream>` returns one entry per group as a flat array of
/// alternating name/value pairs:
///
/// ```text
/// 1) "name"
/// 2) "hot-workers"
/// 3) "consumers"
/// 4) (integer) 1
/// 5) "pending"
/// 6) (integer) 0
/// 7) "last-delivered-id"
/// 8) "1712345678901-0"
/// ...
/// ```
///
/// Returns `Some(value)` if (a) the record's `name` matches `group_name`
/// and (b) the record contains a `field_name` entry whose value can be
/// parsed as a string.
fn extract_group_field(
    group_record: &redis::Value,
    group_name: &str,
    field_name: &str,
) -> Option<String> {
    let pairs: Vec<redis::Value> = redis::from_redis_value_ref(group_record).ok()?;

    let mut name: Option<String> = None;
    let mut field: Option<String> = None;
    let mut i = 0;
    while i + 1 < pairs.len() {
        let key: String = redis::from_redis_value_ref(&pairs[i]).ok()?;
        match key.as_str() {
            "name" => name = redis::from_redis_value_ref(&pairs[i + 1]).ok(),
            k if k == field_name => field = redis::from_redis_value_ref(&pairs[i + 1]).ok(),
            _ => {}
        }
        i += 2;
    }

    match (name, field) {
        (Some(n), Some(f)) if n == group_name => Some(f),
        _ => None,
    }
}

// Serialization helper functions
fn serialize<T: Serialize>(item: &T, format: Serialization) -> Result<Vec<u8>, StreamsQueueError> {
    match format {
        Serialization::Json => serde_json::to_vec(item)
            .map_err(|e| StreamsQueueError::SerializationError(e.to_string())),
        Serialization::ZstdJson => {
            let serialized = serde_json::to_vec(item)
                .map_err(|e| StreamsQueueError::SerializationError(e.to_string()))?;

            let mut compressed = Vec::new();
            {
                let mut encoder = Encoder::new(&mut compressed, ZSTD_COMPRESSION_LEVEL)
                    .map_err(|e| StreamsQueueError::SerializationError(e.to_string()))?;
                encoder
                    .write_all(&serialized)
                    .map_err(|e| StreamsQueueError::SerializationError(e.to_string()))?;
                encoder
                    .finish()
                    .map_err(|e| StreamsQueueError::SerializationError(e.to_string()))?;
            }
            Ok(compressed)
        }
    }
}

/// How a zstd frame starts: its magic number, little-endian.
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// The format a stream payload was written in. An entry carries no format
/// tag, and a producer can be configured differently from the consumer
/// reading it, so the bytes decide: a zstd frame starts with its magic
/// number, which JSON text never does.
fn payload_format(data: &[u8]) -> Serialization {
    if data.starts_with(&ZSTD_MAGIC) {
        Serialization::ZstdJson
    } else {
        Serialization::Json
    }
}

fn deserialize<T: DeserializeOwned>(
    data: &[u8],
    format: Serialization,
) -> Result<T, StreamsQueueError> {
    match format {
        Serialization::Json => serde_json::from_slice(data)
            .map_err(|e| StreamsQueueError::DeserializationError(e.to_string())),
        Serialization::ZstdJson => {
            let mut decompressed = Vec::new();
            {
                let mut decoder = Decoder::new(data)
                    .map_err(|e| StreamsQueueError::DeserializationError(e.to_string()))?;
                decoder
                    .read_to_end(&mut decompressed)
                    .map_err(|e| StreamsQueueError::DeserializationError(e.to_string()))?;
            }
            serde_json::from_slice(&decompressed)
                .map_err(|e| StreamsQueueError::DeserializationError(e.to_string()))
        }
    }
}

/// Redis client that can be cloned cheaply (for per-worker connections)
#[derive(Clone)]
enum RedisClient {
    Standalone(Box<Client>),
    Cluster(Box<ClusterClient>),
}

impl RedisClient {
    /// Create a new connection (lazily cached per-worker)
    async fn connect(&self) -> Result<RedisConnectionOwned, StreamsQueueError> {
        tokio::time::timeout(REDIS_COMMAND_TIMEOUT, async {
            match self {
                RedisClient::Standalone(client) => {
                    // Disable redis-rs 1.x's 500ms default response timeout: this
                    // connection issues `XREADGROUP ... BLOCK 5000` and must not
                    // abort blocking reads (or commands slowed by load) mid-flight.
                    // See `crate::redis::standalone_async_config` for the rationale.
                    let conn = client
                        .get_multiplexed_async_connection_with_config(
                            &crate::redis::standalone_async_config(),
                        )
                        .await?;
                    Ok(RedisConnectionOwned {
                        conn: RedisConnectionKind::Standalone(conn),
                        broken: false,
                    })
                }
                RedisClient::Cluster(client) => {
                    let conn = client.get_async_connection().await?;
                    Ok(RedisConnectionOwned {
                        conn: RedisConnectionKind::Cluster(conn),
                        broken: false,
                    })
                }
            }
        })
        .await
        .map_err(|_| StreamsQueueError::RedisError("connection timed out after 10s".to_string()))?
    }
}

/// Owned connection for a worker
struct RedisConnectionOwned {
    conn: RedisConnectionKind,
    /// Set when a command failed in a way that indicates the connection
    /// itself is dead (client-side timeout on a half-open socket, IO error,
    /// ...). Evicted on next `get_blocking_connection` — redis 1.x
    /// `MultiplexedConnection` never reconnects on its own.
    broken: bool,
}

#[derive(Clone)]
enum RedisConnectionKind {
    Standalone(MultiplexedConnection),
    Cluster(AsyncClusterConnection),
}

/// Cloneable handle to the shared multiplexed connection (`cached_conn`).
///
/// Both `MultiplexedConnection` and `ClusterConnection` pipeline concurrent
/// commands safely over a shared socket when cloned. Callers clone this handle
/// under a brief mutex and drop the lock before awaiting network I/O, so
/// concurrent `enqueue`, `record_attempt`, `XACK`, and `touch_pending_entry`
/// calls never serialize on a per-RTT lock.
///
/// Each established connection carries its own `broken` flag (`Arc<AtomicBool>`):
/// a failing command marks that generation broken without racing against a
/// sibling that already replaced it with a fresh connection.
#[derive(Clone)]
struct SharedRedisConn {
    conn: RedisConnectionKind,
    broken: Arc<AtomicBool>,
}

impl SharedRedisConn {
    fn from_owned(owned: RedisConnectionOwned) -> Self {
        Self {
            conn: owned.conn,
            broken: Arc::new(AtomicBool::new(owned.broken)),
        }
    }

    fn is_broken(&self) -> bool {
        self.broken.load(Ordering::Acquire)
    }

    fn mark_broken(&self) {
        self.broken.store(true, Ordering::Release);
    }

    async fn cmd_checked(
        &mut self,
        cmd: &redis::Cmd,
    ) -> (Result<redis::Value, StreamsQueueError>, bool) {
        let result = tokio::time::timeout(REDIS_COMMAND_TIMEOUT, async {
            match &mut self.conn {
                RedisConnectionKind::Standalone(conn) => cmd.query_async(conn).await,
                RedisConnectionKind::Cluster(conn) => cmd.query_async(conn).await,
            }
        })
        .await;

        match result {
            Ok(Ok(value)) => (Ok(value), false),
            Ok(Err(e)) => {
                let dropped = crate::redis::error_indicates_broken_connection(&e);
                if dropped {
                    self.mark_broken();
                }
                (Err(e.into()), dropped)
            }
            Err(_elapsed) => {
                self.mark_broken();
                (
                    Err(StreamsQueueError::RedisError(
                        "command timed out after 10s".to_string(),
                    )),
                    false,
                )
            }
        }
    }

    async fn cmd(&mut self, cmd: &redis::Cmd) -> Result<redis::Value, StreamsQueueError> {
        self.cmd_checked(cmd).await.0
    }

    async fn invoke_script_checked(
        &mut self,
        invocation: &redis::ScriptInvocation<'_>,
    ) -> (Result<redis::Value, StreamsQueueError>, bool) {
        let result = tokio::time::timeout(REDIS_COMMAND_TIMEOUT, async {
            match &mut self.conn {
                RedisConnectionKind::Standalone(conn) => invocation.invoke_async(conn).await,
                RedisConnectionKind::Cluster(conn) => invocation.invoke_async(conn).await,
            }
        })
        .await;

        match result {
            Ok(Ok(value)) => (Ok(value), false),
            Ok(Err(e)) => {
                let dropped = crate::redis::error_indicates_broken_connection(&e);
                if dropped {
                    self.mark_broken();
                }
                (Err(e.into()), dropped)
            }
            Err(_elapsed) => {
                self.mark_broken();
                (
                    Err(StreamsQueueError::RedisError(
                        "command timed out after 10s".to_string(),
                    )),
                    false,
                )
            }
        }
    }

    async fn invoke_script(
        &mut self,
        invocation: &redis::ScriptInvocation<'_>,
    ) -> Result<redis::Value, StreamsQueueError> {
        self.invoke_script_checked(invocation).await.0
    }

    fn arm_cancel_eviction(&self, armed: bool) -> SharedMarkBrokenOnDrop {
        SharedMarkBrokenOnDrop {
            broken: Arc::clone(&self.broken),
            armed,
        }
    }
}

struct SharedMarkBrokenOnDrop {
    broken: Arc<AtomicBool>,
    armed: bool,
}

impl Drop for SharedMarkBrokenOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.broken.store(true, Ordering::Release);
        }
    }
}

impl RedisConnectionOwned {
    async fn cmd(&mut self, cmd: &redis::Cmd) -> Result<redis::Value, StreamsQueueError> {
        let result = tokio::time::timeout(REDIS_COMMAND_TIMEOUT, async {
            match &mut self.conn {
                RedisConnectionKind::Standalone(conn) => cmd.query_async(conn).await,
                RedisConnectionKind::Cluster(conn) => cmd.query_async(conn).await,
            }
        })
        .await;

        match result {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(e)) => {
                if crate::redis::error_indicates_broken_connection(&e) {
                    self.broken = true;
                }
                Err(e.into())
            }
            Err(_elapsed) => {
                // A client-side timeout on a command with a bounded server
                // side (everything here is <= BLOCK 5000) means the reply is
                // never coming — typically a half-open socket after a silent
                // LB drop. Mark the connection for eviction.
                self.broken = true;
                Err(StreamsQueueError::RedisError(
                    "command timed out after 10s".to_string(),
                ))
            }
        }
    }

    /// Arm a drop guard that marks this connection broken if the in-flight
    /// command future is cancelled before completing (e.g. `tokio::select!`
    /// shutdown or a caller timeout cancelling `XREADGROUP BLOCK`). Disarm
    /// right after `cmd().await` returns so normal completions keep reusing
    /// the socket.
    fn arm_cancel_eviction(&mut self, armed: bool) -> MarkBrokenOnDrop<'_> {
        MarkBrokenOnDrop { conn: self, armed }
    }
}

struct MarkBrokenOnDrop<'a> {
    conn: &'a mut RedisConnectionOwned,
    armed: bool,
}

impl Drop for MarkBrokenOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.conn.broken = true;
        }
    }
}

/// Source of a buffered message.
#[derive(Clone, Copy, Debug)]
enum FetchSource {
    /// Fresh `>` read — first delivery, count is implicitly 1.
    Fresh,
    /// Redelivery of an entry already in the consumer's PEL: a retry after
    /// a worker error, or an orphan reclaimed from a dead consumer.
    Pending,
}

#[derive(Debug)]
struct PrefetchedMessage {
    msg_id: String,
    payload: Vec<u8>,
    source: FetchSource,
    redelivered: bool,
    /// Cumulative delivery count carried across opted-in infrastructure
    /// requeues (`prior_deliveries` entry field); 0 when absent.
    prior_deliveries: usize,
    /// When Redis handed the entry to this consumer, which starts its PEL
    /// idle clock.
    delivered_at: tokio::time::Instant,
}

fn duration_ms(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

fn stream_message_age_ms(msg_id: &str) -> u64 {
    let Some((millis, _sequence)) = msg_id.split_once('-') else {
        return 0;
    };
    let Ok(enqueued_at_ms) = millis.parse::<i64>() else {
        return 0;
    };
    chrono::Utc::now()
        .timestamp_millis()
        .saturating_sub(enqueued_at_ms)
        .max(0) as u64
}

fn stream_message_timestamp(msg_id: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let (millis, _sequence) = msg_id.split_once('-')?;
    chrono::DateTime::from_timestamp_millis(millis.parse().ok()?)
}

/// Parse a `<ms>-<seq>` stream ID into a pair that orders like Redis does.
fn parse_stream_id(msg_id: &str) -> Option<(u64, u64)> {
    let (millis, sequence) = msg_id.split_once('-')?;
    Some((millis.parse().ok()?, sequence.parse().ok()?))
}

struct RedisQueueDrainStats {
    last_log_at: StdMutex<Instant>,
    refill_calls: AtomicU64,
    refill_buffer_hits: AtomicU64,
    refill_lock_wait_ms: AtomicU64,
    pending_reads: AtomicU64,
    pending_read_ms: AtomicU64,
    pending_messages: AtomicU64,
    pending_buffered: AtomicU64,
    pending_filtered_inflight: AtomicU64,
    pending_all_inflight: AtomicU64,
    fresh_reads: AtomicU64,
    fresh_read_ms: AtomicU64,
    fresh_messages: AtomicU64,
    fresh_empty: AtomicU64,
    nogroup_recoveries: AtomicU64,
    claims: AtomicU64,
    claim_none: AtomicU64,
    max_prefetch_depth: AtomicU64,
    max_in_flight: AtomicU64,
}

impl RedisQueueDrainStats {
    fn new() -> Self {
        Self {
            last_log_at: StdMutex::new(Instant::now()),
            refill_calls: AtomicU64::new(0),
            refill_buffer_hits: AtomicU64::new(0),
            refill_lock_wait_ms: AtomicU64::new(0),
            pending_reads: AtomicU64::new(0),
            pending_read_ms: AtomicU64::new(0),
            pending_messages: AtomicU64::new(0),
            pending_buffered: AtomicU64::new(0),
            pending_filtered_inflight: AtomicU64::new(0),
            pending_all_inflight: AtomicU64::new(0),
            fresh_reads: AtomicU64::new(0),
            fresh_read_ms: AtomicU64::new(0),
            fresh_messages: AtomicU64::new(0),
            fresh_empty: AtomicU64::new(0),
            nogroup_recoveries: AtomicU64::new(0),
            claims: AtomicU64::new(0),
            claim_none: AtomicU64::new(0),
            max_prefetch_depth: AtomicU64::new(0),
            max_in_flight: AtomicU64::new(0),
        }
    }

    fn observe_prefetch_depth(&self, depth: usize) {
        self.max_prefetch_depth
            .fetch_max(depth as u64, Ordering::Relaxed);
    }

    fn observe_in_flight_depth(&self, depth: usize) {
        self.max_in_flight
            .fetch_max(depth as u64, Ordering::Relaxed);
    }

    fn maybe_log(&self, stream_name: &str, consumer_name: &str, read_batch_size: usize) {
        if !queue_timing_enabled() {
            return;
        }

        let Ok(mut last_log_at) = self.last_log_at.try_lock() else {
            return;
        };
        let elapsed = last_log_at.elapsed();
        if elapsed < Duration::from_secs(5) {
            return;
        }
        *last_log_at = Instant::now();

        let refill_calls = self.refill_calls.swap(0, Ordering::Relaxed);
        let refill_buffer_hits = self.refill_buffer_hits.swap(0, Ordering::Relaxed);
        let refill_lock_wait_ms = self.refill_lock_wait_ms.swap(0, Ordering::Relaxed);
        let pending_reads = self.pending_reads.swap(0, Ordering::Relaxed);
        let pending_read_ms = self.pending_read_ms.swap(0, Ordering::Relaxed);
        let pending_messages = self.pending_messages.swap(0, Ordering::Relaxed);
        let pending_buffered = self.pending_buffered.swap(0, Ordering::Relaxed);
        let pending_filtered_inflight = self.pending_filtered_inflight.swap(0, Ordering::Relaxed);
        let pending_all_inflight = self.pending_all_inflight.swap(0, Ordering::Relaxed);
        let fresh_reads = self.fresh_reads.swap(0, Ordering::Relaxed);
        let fresh_read_ms = self.fresh_read_ms.swap(0, Ordering::Relaxed);
        let fresh_messages = self.fresh_messages.swap(0, Ordering::Relaxed);
        let fresh_empty = self.fresh_empty.swap(0, Ordering::Relaxed);
        let nogroup_recoveries = self.nogroup_recoveries.swap(0, Ordering::Relaxed);
        let claims = self.claims.swap(0, Ordering::Relaxed);
        let claim_none = self.claim_none.swap(0, Ordering::Relaxed);
        let max_prefetch_depth = self.max_prefetch_depth.swap(0, Ordering::Relaxed);
        let max_in_flight = self.max_in_flight.swap(0, Ordering::Relaxed);

        if claims == 0
            && pending_messages == 0
            && fresh_messages == 0
            && pending_all_inflight == 0
            && nogroup_recoveries == 0
        {
            return;
        }

        tracing::info!(
            target: "hot::queue::drain",
            queue = %stream_name,
            consumer = %consumer_name,
            read_batch_size = read_batch_size,
            interval_ms = duration_ms(elapsed),
            refill_calls = refill_calls,
            refill_buffer_hits = refill_buffer_hits,
            refill_lock_wait_ms = refill_lock_wait_ms,
            pending_reads = pending_reads,
            pending_read_ms = pending_read_ms,
            pending_messages = pending_messages,
            pending_buffered = pending_buffered,
            pending_filtered_inflight = pending_filtered_inflight,
            pending_all_inflight = pending_all_inflight,
            fresh_reads = fresh_reads,
            fresh_read_ms = fresh_read_ms,
            fresh_messages = fresh_messages,
            fresh_empty = fresh_empty,
            nogroup_recoveries = nogroup_recoveries,
            claims = claims,
            claim_none = claim_none,
            max_prefetch_depth = max_prefetch_depth,
            max_in_flight = max_in_flight,
            "redis queue drain stats"
        );
    }
}

/// Redis Streams queue implementation.
///
/// Each clone gets its own cached connection (per-worker connection). This
/// avoids contention between workers while still caching connections to
/// avoid expensive reconnections on every operation.
///
/// Clone is manually implemented to:
///   - Generate a unique consumer_name (required for Redis Streams consumer groups).
///   - Create a fresh connection cache (per-worker connection).
pub struct RedisStreamQueue<T> {
    /// Redis client (cheap to clone, used to create per-worker connections)
    client: RedisClient,
    /// Per-worker cached control/fast-path connection (created lazily on first
    /// use). Callers clone the underlying `SharedRedisConn` and drop the mutex
    /// before awaiting network I/O, so concurrent `enqueue`, `record_attempt`,
    /// `XACK`, `touch_pending_entry`, requeues, and DLQ moves pipeline cleanly.
    cached_conn: Arc<Mutex<Option<SharedRedisConn>>>,
    /// Dedicated connection for blocking `XREADGROUP ... BLOCK ... >` fresh
    /// reads on handles that process leases concurrently (such as `hot_worker`).
    /// Created lazily once a blocking read runs while leases are in flight, so
    /// a parked claimer never stalls in-flight `record_attempt`, `XACK`,
    /// `touch_pending_entry`, or `enqueue` commands on `cached_conn`, while
    /// producers and sequential consumers keep a single Redis connection.
    blocking_read_conn: Arc<Mutex<Option<RedisConnectionOwned>>>,
    /// Latched to `true` the first time this handle performs a blocking fresh
    /// read while leases are in flight, routing subsequent blocking fresh reads
    /// through `blocking_read_conn`. Set from the start by
    /// `with_dedicated_blocking_reads`.
    use_blocking_read_conn: Arc<AtomicBool>,
    /// Set when this consumer may have unstarted/retried entries in its own
    /// PEL (startup, worker error retry, unsettled lease drop, orphan reclaim,
    /// interrupted takeover). When `false` and before `next_pending_check_ms`,
    /// `refill_prefetch` skips `read_own_pending` to avoid an O(in_flight) Lua
    /// round-trip on every steady-state batch.
    own_pending_dirty: Arc<AtomicBool>,
    /// Unix time (ms) of the next periodic fallback `read_own_pending` check
    /// when `own_pending_dirty` is `false`.
    next_pending_check_ms: Arc<AtomicU64>,
    stream_name: String,
    consumer_group: String,
    consumer_name: String,
    dlq_stream: String,
    serialization: Serialization,
    /// Set after XGROUP CREATE has succeeded (or returned BUSYGROUP) for
    /// this consumer/group pair. Eliminates the per-call XGROUP roundtrip.
    consumer_group_ensured: Arc<AtomicBool>,
    /// Prefetched messages from the last batched XREADGROUP. We pop one
    /// per `dequeue_and_work` call; refill when empty.
    prefetched: Arc<Mutex<VecDeque<PrefetchedMessage>>>,
    /// Serializes concurrent `refill_prefetch` calls against this instance
    /// and gates access to `in_flight`. See `refill_prefetch` for the full
    /// rationale; in short, without serialization multiple parallel
    /// `process_blocking` callers each issue their own `XREADGROUP ... 0`
    /// and each receive the *same* PEL entries because no XACKs have
    /// landed yet, leading to N-fold duplicate execution of every entry.
    refill_lock: Arc<Mutex<()>>,
    /// Message IDs that have been handed off to a worker (popped from
    /// `prefetched`) but not yet ACKed or moved to DLQ. The refill path
    /// filters these out of any incoming PEL batch so a `0` read that
    /// races a still-processing worker does not re-deliver the same
    /// entry into the buffer. Cleared per-entry by the success/DLQ paths
    /// in `process_inner`.
    in_flight: Arc<Mutex<HashSet<String>>>,
    /// Max entries claimed by one XREADGROUP for this queue handle.
    read_batch_size: usize,
    /// Idle time in milliseconds before XAUTOCLAIM treats a pending message as
    /// orphaned.
    orphan_idle_ms: u64,
    /// Optional retention window (ms) used when **creating** a brand-new
    /// consumer group. If set, `XGROUP CREATE` uses `<now-window>-0` as the
    /// starting position instead of `0`, so a freshly-created group only
    /// becomes eligible for entries newer than `now - window`. Protects
    /// against catastrophic replay floods when the consumer group is
    /// dropped/recreated against a stream with retained history (we keep
    /// up to `STREAM_MAXLEN ~ 100_000` entries via `XADD MAXLEN ~`).
    ///
    /// `None` preserves the historical "consume from beginning" behavior.
    startup_window_ms: Option<u64>,
    drain_stats: Arc<RedisQueueDrainStats>,
    /// Unix time (ms) at which this handle next moves due delayed retries
    /// (see `promote_due_delayed`) back into the stream: the earliest due
    /// time it knows of, else one blocking-read period after its last check.
    next_delayed_check_ms: Arc<AtomicU64>,
    _phantom: std::marker::PhantomData<T>,
}

impl<T> Clone for RedisStreamQueue<T> {
    fn clone(&self) -> Self {
        // Each clone gets:
        // 1. A NEW unique consumer_name (required for Redis Streams consumer groups)
        // 2. A FRESH connection cache (per-worker connection, no sharing)
        // 3. A FRESH prefetch buffer + ensure-group flag (per-consumer state)
        //
        // The client is cloned cheaply, connection is created lazily.
        Self {
            client: self.client.clone(),
            cached_conn: Arc::new(Mutex::new(None)), // Fresh cache for this worker
            blocking_read_conn: Arc::new(Mutex::new(None)),
            use_blocking_read_conn: Arc::new(AtomicBool::new(false)),
            own_pending_dirty: Arc::new(AtomicBool::new(true)),
            next_pending_check_ms: Arc::new(AtomicU64::new(0)),
            stream_name: self.stream_name.clone(),
            consumer_group: self.consumer_group.clone(),
            consumer_name: format!("consumer-{}", Uuid::new_v4()), // NEW unique name!
            dlq_stream: self.dlq_stream.clone(),
            serialization: self.serialization,
            consumer_group_ensured: Arc::new(AtomicBool::new(false)),
            prefetched: Arc::new(Mutex::new(VecDeque::new())),
            refill_lock: Arc::new(Mutex::new(())),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            read_batch_size: self.read_batch_size,
            orphan_idle_ms: self.orphan_idle_ms,
            startup_window_ms: self.startup_window_ms,
            drain_stats: Arc::new(RedisQueueDrainStats::new()),
            next_delayed_check_ms: Arc::new(AtomicU64::new(0)),
            _phantom: std::marker::PhantomData,
        }
    }
}

impl<T> RedisStreamQueue<T> {
    /// Create a new Redis Streams queue with a standalone client
    ///
    /// Connection is created lazily on first use.
    pub fn new(client: Client, stream_name: String) -> Self {
        // Wrap stream name in hash tags for cluster compatibility
        let stream_name = if stream_name.contains('{') {
            stream_name
        } else {
            format!("{{{}}}", stream_name)
        };

        let consumer_name = format!("consumer-{}", Uuid::new_v4());
        let dlq_stream = format!("{}:deadletter", stream_name);

        Self {
            client: RedisClient::Standalone(Box::new(client)),
            cached_conn: Arc::new(Mutex::new(None)),
            blocking_read_conn: Arc::new(Mutex::new(None)),
            use_blocking_read_conn: Arc::new(AtomicBool::new(false)),
            own_pending_dirty: Arc::new(AtomicBool::new(true)),
            next_pending_check_ms: Arc::new(AtomicU64::new(0)),
            stream_name,
            consumer_group: DEFAULT_CONSUMER_GROUP.to_string(),
            consumer_name,
            dlq_stream,
            serialization: Serialization::default(),
            consumer_group_ensured: Arc::new(AtomicBool::new(false)),
            prefetched: Arc::new(Mutex::new(VecDeque::new())),
            refill_lock: Arc::new(Mutex::new(())),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            read_batch_size: READ_BATCH_SIZE,
            orphan_idle_ms: ORPHAN_IDLE_MS,
            startup_window_ms: None,
            drain_stats: Arc::new(RedisQueueDrainStats::new()),
            next_delayed_check_ms: Arc::new(AtomicU64::new(0)),
            _phantom: std::marker::PhantomData,
        }
    }

    /// Create a new Redis Streams queue with a cluster client
    ///
    /// Connection is created lazily on first use to avoid blocking.
    pub fn new_cluster(cluster_client: ClusterClient, stream_name: String) -> Self {
        // Wrap stream name in hash tags for cluster mode
        let stream_name = if stream_name.contains('{') {
            stream_name
        } else {
            format!("{{{}}}", stream_name)
        };

        let consumer_name = format!("consumer-{}", Uuid::new_v4());
        let dlq_stream = format!("{}:deadletter", stream_name);

        Self {
            client: RedisClient::Cluster(Box::new(cluster_client)),
            cached_conn: Arc::new(Mutex::new(None)),
            blocking_read_conn: Arc::new(Mutex::new(None)),
            use_blocking_read_conn: Arc::new(AtomicBool::new(false)),
            own_pending_dirty: Arc::new(AtomicBool::new(true)),
            next_pending_check_ms: Arc::new(AtomicU64::new(0)),
            stream_name,
            consumer_group: DEFAULT_CONSUMER_GROUP.to_string(),
            consumer_name,
            dlq_stream,
            serialization: Serialization::default(),
            consumer_group_ensured: Arc::new(AtomicBool::new(false)),
            prefetched: Arc::new(Mutex::new(VecDeque::new())),
            refill_lock: Arc::new(Mutex::new(())),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            read_batch_size: READ_BATCH_SIZE,
            orphan_idle_ms: ORPHAN_IDLE_MS,
            startup_window_ms: None,
            drain_stats: Arc::new(RedisQueueDrainStats::new()),
            next_delayed_check_ms: Arc::new(AtomicU64::new(0)),
            _phantom: std::marker::PhantomData,
        }
    }

    /// Get a cloneable handle to the shared multiplexed connection, creating
    /// or replacing it if none is cached or the cached generation was marked
    /// broken. The mutex is dropped immediately before returning so callers
    /// never serialize across network I/O.
    async fn get_connection(&self) -> Result<SharedRedisConn, StreamsQueueError> {
        let mut guard = self.cached_conn.lock().await;
        if guard.as_ref().is_some_and(SharedRedisConn::is_broken) {
            *guard = None;
        }
        if let Some(conn) = guard.as_ref() {
            return Ok(conn.clone());
        }
        let owned = self.client.connect().await?;
        let shared = SharedRedisConn::from_owned(owned);
        *guard = Some(shared.clone());
        Ok(shared)
    }

    /// Get exclusive access to the dedicated blocking-read connection, creating
    /// or replacing it if none is cached or the previous read was broken or
    /// cancelled.
    async fn get_blocking_connection(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<RedisConnectionOwned>>, StreamsQueueError> {
        let mut guard = self.blocking_read_conn.lock().await;
        if guard.as_ref().is_some_and(|conn| conn.broken) {
            *guard = None;
        }
        if guard.is_none() {
            let conn = self.client.connect().await?;
            *guard = Some(conn);
        }
        Ok(guard)
    }

    /// Signal that this consumer's own PEL may hold entries ready for
    /// redelivery (e.g. after a janitor XAUTOCLAIM into this consumer name).
    pub fn mark_own_pending_dirty(&self) {
        self.own_pending_dirty.store(true, Ordering::Release);
    }

    pub fn with_serialization(mut self, format: Serialization) -> Self {
        self.serialization = format;
        self
    }

    pub fn with_read_batch_size(mut self, size: usize) -> Self {
        self.read_batch_size = size.max(1);
        self
    }

    pub fn with_orphan_idle_ms(mut self, orphan_idle_ms: u64) -> Self {
        self.orphan_idle_ms = orphan_idle_ms.max(1);
        self
    }

    /// See `ProcessingQueue::with_dedicated_blocking_reads`.
    pub fn with_dedicated_blocking_reads(self) -> Self {
        self.use_blocking_read_conn.store(true, Ordering::Release);
        self
    }

    fn clone_for_lease(&self) -> Self {
        Self {
            client: self.client.clone(),
            cached_conn: Arc::clone(&self.cached_conn),
            blocking_read_conn: Arc::clone(&self.blocking_read_conn),
            use_blocking_read_conn: Arc::clone(&self.use_blocking_read_conn),
            own_pending_dirty: Arc::clone(&self.own_pending_dirty),
            next_pending_check_ms: Arc::clone(&self.next_pending_check_ms),
            stream_name: self.stream_name.clone(),
            consumer_group: self.consumer_group.clone(),
            consumer_name: self.consumer_name.clone(),
            dlq_stream: self.dlq_stream.clone(),
            serialization: self.serialization,
            consumer_group_ensured: Arc::clone(&self.consumer_group_ensured),
            prefetched: Arc::clone(&self.prefetched),
            refill_lock: Arc::clone(&self.refill_lock),
            in_flight: Arc::clone(&self.in_flight),
            read_batch_size: self.read_batch_size,
            orphan_idle_ms: self.orphan_idle_ms,
            startup_window_ms: self.startup_window_ms,
            drain_stats: Arc::clone(&self.drain_stats),
            next_delayed_check_ms: Arc::clone(&self.next_delayed_check_ms),
            _phantom: std::marker::PhantomData,
        }
    }

    /// Number of messages currently in-flight for the consumer group.
    /// (i.e. delivered to *some* consumer but not yet ACKed). Useful for
    /// monitoring backpressure independently of total queue depth.
    pub async fn pending_len(&self) -> Result<usize, StreamsQueueError> {
        let mut conn = self.get_connection().await?;

        let result = conn
            .cmd(
                &redis::cmd("XPENDING")
                    .arg(&self.stream_name)
                    .arg(&self.consumer_group)
                    .clone(),
            )
            .await;

        match result {
            Ok(val) => {
                let parts: Vec<redis::Value> =
                    redis::from_redis_value_ref(&val).unwrap_or_default();
                if parts.is_empty() {
                    return Ok(0);
                }
                Ok(redis::from_redis_value_ref(&parts[0]).unwrap_or(0))
            }
            Err(_) => Ok(0),
        }
    }

    pub async fn consumer_has_pending(&self) -> Result<bool, StreamsQueueError> {
        let mut conn = self.get_connection().await?;

        let result = conn
            .cmd(
                &redis::cmd("XPENDING")
                    .arg(&self.stream_name)
                    .arg(&self.consumer_group)
                    .arg("-")
                    .arg("+")
                    .arg(1)
                    .arg(&self.consumer_name)
                    .clone(),
            )
            .await?;

        let entries: Vec<redis::Value> = redis::from_redis_value_ref(&result).unwrap_or_default();
        Ok(!entries.is_empty())
    }

    /// Reset the PEL idle clock of `msg_id` for THIS consumer without
    /// incrementing its delivery counter.
    ///
    /// Long-running workers call this periodically while a claimed entry is
    /// still being processed, so orphan reclaim (sibling janitors running
    /// XAUTOCLAIM) never mistakes a live delivery for an orphan and starts a
    /// duplicate execution.
    ///
    /// Implementation: a Lua-guarded `XCLAIM <stream> <group> <consumer> 0
    /// <id> JUSTID`. The XPENDING ownership guard is load-bearing — a bare
    /// `XCLAIM ... 0` *transfers* ownership from whoever currently holds the
    /// entry, so touching after a sibling legitimately reclaimed it would
    /// steal it back mid-execution. `JUSTID` both skips fetching the entry
    /// body and (per Redis XCLAIM semantics) leaves the delivery/retry
    /// counter unchanged, so touches never consume `MAX_PROCESSING_RETRIES`
    /// budget.
    ///
    /// The result tells a reclaimed delivery ([`PendingTouch::Reclaimed`])
    /// apart from one nobody else can run any more: trimmed from the stream
    /// by the length cap ([`PendingTouch::Trimmed`]; the script then skips
    /// the XCLAIM, which would drop the PEL record) or already acknowledged
    /// ([`PendingTouch::Acked`]; post-ACK touches are harmless no-ops, not
    /// errors). Bounded by `REDIS_COMMAND_TIMEOUT` like every other queue
    /// command.
    pub async fn touch_pending_entry(
        &self,
        msg_id: &str,
    ) -> Result<PendingTouch, StreamsQueueError> {
        let mut conn = self.get_connection().await?;
        let mut invocation = TOUCH_PENDING_ENTRY_SCRIPT.prepare_invoke();
        invocation
            .key(&self.stream_name)
            .arg(&self.consumer_group)
            .arg(&self.consumer_name)
            .arg(msg_id);
        let value = conn.invoke_script(&invocation).await?;
        let outcome: i64 = redis::from_redis_value_ref(&value)?;
        Ok(match outcome {
            1 => PendingTouch::Touched,
            2 => PendingTouch::Trimmed,
            3 => PendingTouch::Reclaimed,
            _ => PendingTouch::Acked,
        })
    }

    pub fn with_consumer_group(mut self, group: String) -> Self {
        self.consumer_group = group;
        self
    }

    /// Override the auto-generated consumer name. Use stable, deterministic
    /// names (e.g. `format!("{host}-{worker_id}")`) so XINFO CONSUMERS
    /// doesn't accumulate ghost UUIDs across restarts of the same logical
    /// worker, and so operational debugging is easier (you can tell which
    /// physical worker was processing what).
    pub fn with_consumer_name(mut self, name: String) -> Self {
        self.consumer_name = name;
        self
    }

    /// Read-only access to the consumer name. Useful for logging.
    pub fn consumer_name(&self) -> &str {
        &self.consumer_name
    }

    /// Configure the **startup retention window** for this queue.
    ///
    /// Affects two behaviors that together prevent "ancient backlog drain"
    /// after worker outages or stream/group recreation:
    ///
    /// 1. `ensure_consumer_group()` will create brand-new groups starting at
    ///    `<now - window>-0` instead of `0`, so a fresh group never replays
    ///    retained history older than `window`.
    /// 2. `fast_forward_if_stale()` (call once at worker startup) will
    ///    advance an existing group's last-delivered-id forward to
    ///    `<now - window>-0` if the group is currently behind that point —
    ///    so a worker coming back from a long outage skips the now-stale
    ///    backlog instead of trying to drain it.
    ///
    /// Pick a window appropriate for the queue's freshness requirements
    /// (e.g. 15min for alerts, 1h for events, 24h for tasks). `None` (the
    /// default) preserves the historical "consume from beginning" behavior.
    pub fn with_startup_window(mut self, window: std::time::Duration) -> Self {
        self.startup_window_ms = Some(window.as_millis() as u64);
        self
    }

    /// Only unregister an empty consumer. A cancelled blocking read or an
    /// in-progress reclaim can add a delivery after the last pending check.
    /// Check and delete in one Redis script so DELCONSUMER cannot discard it.
    pub async fn unregister_consumer(&self) -> Result<(), StreamsQueueError> {
        let mut conn = self.get_connection().await?;
        let mut invocation = DELETE_STALE_CONSUMER_SCRIPT.prepare_invoke();
        invocation
            .key(&self.stream_name)
            .arg(&self.consumer_group)
            .arg(&self.consumer_name)
            .arg(-1) // On shutdown any idle time qualifies, including zero.
            .arg(-1);
        let deleted: i64 = redis::from_redis_value_ref(&conn.invoke_script(&invocation).await?)?;
        tracing::debug!(
            consumer = %self.consumer_name,
            stream = %self.stream_name,
            deleted = deleted == 1,
            "Finished Redis consumer shutdown"
        );
        Ok(())
    }

    /// Ensure the consumer group exists for this stream.
    ///
    /// Idempotent and **cached per-instance**: after the first successful call
    /// (or BUSYGROUP response), subsequent calls return immediately without
    /// any Redis round-trip. This used to be invoked on every enqueue/dequeue,
    /// which doubled the command count for the hot path.
    pub async fn ensure_consumer_group(&self) -> Result<(), StreamsQueueError> {
        use std::sync::atomic::Ordering;

        if self.consumer_group_ensured.load(Ordering::Acquire) {
            return Ok(());
        }

        let mut conn = self.get_connection().await?;

        // Choose the starting position for a NEW consumer group:
        //   - With `startup_window_ms` set: `<now - window>-0`. A brand-new
        //     group becomes eligible only for entries newer than that point,
        //     which prevents catastrophic replay floods if the group was
        //     dropped/recreated against a stream with retained history (we
        //     keep up to `STREAM_MAXLEN ~ 100_000` entries via XADD MAXLEN).
        //   - Without (`None`): `0` to preserve the historical
        //     "consume from beginning" behavior for callers that haven't
        //     opted in.
        //
        // BUSYGROUP (group already exists) shortcircuits this entirely, so
        // steady-state workers across deploys never see the windowed value.
        let start_id = match self.startup_window_ms {
            Some(window_ms) => {
                let now_ms = chrono::Utc::now().timestamp_millis() as u64;
                let cutoff = now_ms.saturating_sub(window_ms);
                format!("{}-0", cutoff)
            }
            None => "0".to_string(),
        };

        // XGROUP CREATE stream group <start-id> MKSTREAM
        // MKSTREAM creates the stream if it doesn't exist.
        let result = conn
            .cmd(
                &redis::cmd("XGROUP")
                    .arg("CREATE")
                    .arg(&self.stream_name)
                    .arg(&self.consumer_group)
                    .arg(&start_id)
                    .arg("MKSTREAM")
                    .clone(),
            )
            .await;

        match result {
            Ok(_) => {
                tracing::info!(
                    "Created consumer group {} for stream {} starting at {}",
                    self.consumer_group,
                    self.stream_name,
                    start_id,
                );
                self.consumer_group_ensured.store(true, Ordering::Release);
                Ok(())
            }
            Err(StreamsQueueError::RedisError(e)) if e.contains("BUSYGROUP") => {
                // Group already exists, that's fine
                tracing::debug!(
                    "Consumer group {} already exists for stream {}",
                    self.consumer_group,
                    self.stream_name
                );
                self.consumer_group_ensured.store(true, Ordering::Release);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Recover orphaned messages using XAUTOCLAIM.
    /// Messages that have been idle for more than this handle's orphan idle
    /// threshold will be claimed by this consumer and reprocessed on the next
    /// dequeue_and_work call.
    pub async fn recover_orphaned_items(&self) -> Result<usize, StreamsQueueError> {
        // Ensure consumer group exists first (acquires and releases its own connection)
        self.ensure_consumer_group().await?;

        // Defensive guard: XAUTOCLAIM transfers PEL ownership to
        // `self.consumer_name`. If that name is the legacy `consumer-{uuid}`
        // default (e.g. a freshly-cloned queue handle whose caller forgot to
        // pin a stable name), the reclaimed entries go into a consumer that
        // probably won't ever run `dequeue_and_work` — they sit in PEL
        // forever, the next reclaim cycle re-claims them, and the consumer's
        // idle/inactive get reset every tick so cleanup_stale_consumers
        // can't reap it either. Skip rather than create an unreachable
        // consumer; the queue's real owner (a worker with a
        // stable consumer name) will reclaim on its own janitor tick.
        if self.consumer_name.starts_with("consumer-") {
            tracing::warn!(
                "Skipping XAUTOCLAIM on {}: consumer name '{}' looks like a legacy UUID-style \
                 default. Pin a stable consumer name via with_consumer_name() before calling \
                 reclaim_orphans/recover_orphaned_items, otherwise reclaimed entries become \
                 unreachable. (See hot_worker/server.rs admin_*_name pattern.)",
                self.stream_name,
                self.consumer_name
            );
            return Ok(0);
        }

        let mut conn = self.get_connection().await?;

        let mut total_claimed = 0;
        let mut cursor = "0-0".to_string();

        loop {
            // XAUTOCLAIM stream group consumer min-idle-time start [COUNT count] JUSTID
            //
            // JUSTID: the reclaim only moves the entry into this consumer's
            // PEL, no body needed. Retries are counted when a worker starts
            // the entry (see `record_attempt`), never on a reclaim.
            let result = conn
                .cmd(
                    &redis::cmd("XAUTOCLAIM")
                        .arg(&self.stream_name)
                        .arg(&self.consumer_group)
                        .arg(&self.consumer_name)
                        .arg(self.orphan_idle_ms)
                        .arg(&cursor)
                        .arg("COUNT")
                        .arg(100)
                        .arg("JUSTID")
                        .clone(),
                )
                .await?;

            // XAUTOCLAIM returns: [next-cursor, [id, ...], [deleted-ids]]
            let parts: Vec<redis::Value> = redis::from_redis_value_ref(&result)?;

            if parts.len() < 2 {
                break;
            }

            // Get next cursor
            let new_cursor: String = redis::from_redis_value_ref(&parts[0]).unwrap_or_default();

            // Get claimed messages
            let claimed: Vec<redis::Value> =
                redis::from_redis_value_ref(&parts[1]).unwrap_or_default();
            let claimed_count = claimed.len();
            total_claimed += claimed_count;

            if claimed_count > 0 {
                tracing::warn!(
                    "XAUTOCLAIM claimed {} orphaned messages from {} (consumer: {})",
                    claimed_count,
                    self.stream_name,
                    self.consumer_name
                );
            }

            // If cursor is "0-0", we've scanned everything
            if new_cursor == "0-0" {
                break;
            }
            cursor = new_cursor;
        }

        if total_claimed > 0 {
            self.mark_own_pending_dirty();
            tracing::warn!(
                "Total {} orphaned messages recovered from {}",
                total_claimed,
                self.stream_name
            );
        } else {
            tracing::debug!("No orphaned messages found in {}", self.stream_name);
        }

        Ok(total_claimed)
    }

    /// Recover orphaned items and return their raw data
    /// Note: For streams, we don't return the data since it will be reprocessed
    /// via normal dequeue_and_work flow after XAUTOCLAIM
    pub async fn recover_orphaned_items_with_data(
        &self,
    ) -> Result<OrphanRecovery, StreamsQueueError> {
        let count = self.recover_orphaned_items().await?;
        // For streams, the messages are already in the pending list after XAUTOCLAIM
        // and will be returned by the next XREADGROUP call with "0" instead of ">"
        // We don't extract the data here - it flows through normal processing
        Ok(OrphanRecovery {
            requeued_count: count,
            ..OrphanRecovery::default()
        })
    }

    /// Fast-forward the consumer group's last-delivered-id to `<now - window>-0`
    /// if (and only if) it is currently older than that point. Intended to be
    /// called once at worker startup, **before** the first dequeue.
    ///
    /// This handles the "worker came back from a long outage" failure mode:
    /// a stale consumer group that's been parked for hours/days otherwise
    /// drains its entire backlog via `XREADGROUP > ` as soon as a worker
    /// reconnects, producing a flood of late-running events. Skipping
    /// forward to a recent point lets us pick up only fresh work and let
    /// the stale entries age out via `MAXLEN ~` trimming.
    ///
    /// Returns the number of stream entries that were skipped — i.e. how
    /// many entries existed between the old last-delivered-id and the new
    /// one, **counting only entries that the group had not yet delivered**,
    /// and no further than `FAST_FORWARD_COUNT_LIMIT`.
    /// The PEL (pending-but-unacked) is not affected by `XGROUP SETID`.
    ///
    /// `Ok(0)` means either:
    ///   - no startup window is configured for this queue (no-op), OR
    ///   - the group's last-delivered-id is already within `window`.
    ///
    /// Safe to call against a stream that doesn't yet exist — it will
    /// trigger consumer-group creation via `ensure_consumer_group()`,
    /// which itself respects `startup_window_ms` for the initial position.
    pub async fn fast_forward_if_stale(&self) -> Result<usize, StreamsQueueError> {
        let window_ms = match self.startup_window_ms {
            Some(w) => w,
            None => return Ok(0),
        };

        // Make sure the group exists first (also handles MKSTREAM for empty streams).
        self.ensure_consumer_group().await?;

        let mut conn = self.get_connection().await?;

        let now_ms = chrono::Utc::now().timestamp_millis() as u64;
        let cutoff_ms = now_ms.saturating_sub(window_ms);

        // Slack: only fast-forward if the group is *meaningfully* behind the
        // cutoff. Without this, a brand-new group whose start point was
        // computed inside `ensure_consumer_group()` a few ms ago would be
        // flagged stale on the very next call (cutoff has advanced; the
        // group's last-delivered-id has not). 1% of the window, with a
        // 1-second floor, gives us ~36s of headroom on a 1h queue and ~14m
        // on a 24h queue — well under any window we actually configure.
        let slack_ms = std::cmp::max(1_000, window_ms / 100);
        let stale_floor = cutoff_ms.saturating_sub(slack_ms);

        // Read the group's last-delivered-id, decide, and XGROUP SETID in one
        // script. Done as separate commands, a sibling worker could deliver a
        // fresh entry between the read and the SETID, which would then move
        // last-delivered-id backwards and deliver that entry again. The
        // script only ever moves it forward: it acts only on an id older
        // than `stale_floor`, which is older than the cutoff it sets.
        //
        // Anything older than `cutoff_ms` is then never delivered to this
        // group via XREADGROUP > . The entries skipped are counted for the
        // log, on the server and up to a limit, so no payload leaves Redis.
        let mut invocation = FAST_FORWARD_SCRIPT.prepare_invoke();
        invocation
            .key(&self.stream_name)
            .arg(&self.consumer_group)
            .arg(format!("{}-0", cutoff_ms))
            .arg(stale_floor)
            .arg(FAST_FORWARD_COUNT_LIMIT);
        let advanced = conn.invoke_script(&invocation).await?;

        // Nil: the stream or group is gone, or already within the window.
        let Ok((last_delivered_id, skipped)) =
            redis::from_redis_value_ref::<(String, usize)>(&advanced)
        else {
            return Ok(0);
        };

        if skipped > 0 {
            tracing::warn!(
                "fast_forward_if_stale: advanced {} group {} from {} to {}-0 \
                 (skipped at least {} stale entr{}, window: {}ms)",
                self.stream_name,
                self.consumer_group,
                last_delivered_id,
                cutoff_ms,
                skipped,
                if skipped == 1 { "y" } else { "ies" },
                window_ms,
            );
        } else {
            tracing::debug!(
                "fast_forward_if_stale: advanced {} group {} from {} to {}-0 \
                 (no stale entries, window: {}ms)",
                self.stream_name,
                self.consumer_group,
                last_delivered_id,
                cutoff_ms,
                window_ms,
            );
        }

        Ok(skipped)
    }

    /// Purge old messages from the stream. This performs two operations:
    ///
    /// 1. **ACK old pending messages** — messages delivered to a consumer but not
    ///    yet acknowledged are removed from the consumer group's PEL via XACK.
    /// 2. **XDEL old undelivered messages** — messages sitting in the stream that
    ///    have never been delivered to any consumer are deleted directly. Without
    ///    this step, a fresh consumer group (e.g. after `queue clear` or restart)
    ///    would replay all historical messages via `XREADGROUP ... ">"`.
    ///
    /// Redis stream message IDs encode the creation timestamp as the prefix
    /// before the `-` separator (e.g. `1712345678901-0`).
    ///
    /// Returns how many messages were discarded: pending entries ACKed plus
    /// undelivered entries deleted. Phase 2 also deletes the old entries of
    /// messages that were already processed, and the stream entries behind
    /// the pending entries phase 1 ACKed. Those are housekeeping, so they
    /// appear in the log line but not in the count.
    pub async fn purge_old_pending(&self, max_age_ms: u64) -> Result<usize, StreamsQueueError> {
        self.ensure_consumer_group().await?;

        let mut conn = self.get_connection().await?;

        let cutoff_ms = chrono::Utc::now().timestamp_millis() as u64 - max_age_ms;
        let mut total_purged: usize = 0;

        // Phase 1: ACK old pending messages from the consumer group PEL
        let mut start = "-".to_string();
        loop {
            let result = conn
                .cmd(
                    &redis::cmd("XPENDING")
                        .arg(&self.stream_name)
                        .arg(&self.consumer_group)
                        .arg(&start)
                        .arg("+")
                        .arg(200)
                        .clone(),
                )
                .await?;

            let entries: Vec<redis::Value> =
                redis::from_redis_value_ref(&result).unwrap_or_default();
            if entries.is_empty() {
                break;
            }

            let mut ids_to_ack: Vec<String> = Vec::new();
            let mut last_id = String::new();

            for entry in &entries {
                let fields: Vec<redis::Value> =
                    redis::from_redis_value_ref(entry).unwrap_or_default();
                if fields.len() < 2 {
                    continue;
                }
                let id: String = redis::from_redis_value_ref(&fields[0]).unwrap_or_default();
                last_id = id.clone();

                if let Some(ts_str) = id.split('-').next()
                    && let Ok(ts) = ts_str.parse::<u64>()
                    && ts < cutoff_ms
                {
                    ids_to_ack.push(id);
                }
            }

            if !ids_to_ack.is_empty() {
                let mut cmd = redis::cmd("XACK");
                cmd.arg(&self.stream_name).arg(&self.consumer_group);
                for id in &ids_to_ack {
                    cmd.arg(id);
                }
                let acked: i64 = redis::from_redis_value_ref(
                    &conn.cmd(&cmd.clone()).await.unwrap_or(redis::Value::Int(0)),
                )
                .unwrap_or(0);
                total_purged += acked.max(0) as usize;
            }

            if entries.len() < 200 {
                break;
            }

            if let Some((ts, seq)) = last_id.split_once('-') {
                if let Ok(s) = seq.parse::<u64>() {
                    start = format!("{}-{}", ts, s + 1);
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        // Phase 2: XDEL old undelivered messages from the stream itself.
        // XRANGE with a ceiling ID removes messages that were never consumed
        // (e.g. enqueued by the scheduler but never read by the worker).
        let cutoff_id = format!("{}-0", cutoff_ms);
        let mut stream_deleted: usize = 0;
        let mut undelivered_deleted: usize = 0;
        let mut range_start = "-".to_string();

        // Entries after the group's last-delivered-id were never delivered,
        // so deleting them discards work. Everything at or before it was
        // either processed already or ACKed by phase 1. If the group can't
        // be read, nothing is counted as undelivered.
        let last_delivered = match conn
            .cmd(
                &redis::cmd("XINFO")
                    .arg("GROUPS")
                    .arg(&self.stream_name)
                    .clone(),
            )
            .await
        {
            Ok(info_val) => redis::from_redis_value_ref::<Vec<redis::Value>>(&info_val)
                .unwrap_or_default()
                .iter()
                .find_map(|g| extract_group_field(g, &self.consumer_group, "last-delivered-id"))
                .and_then(|id| parse_stream_id(&id)),
            Err(_) => None,
        };

        loop {
            let result = conn
                .cmd(
                    &redis::cmd("XRANGE")
                        .arg(&self.stream_name)
                        .arg(&range_start)
                        .arg(&cutoff_id)
                        .arg("COUNT")
                        .arg(200)
                        .clone(),
                )
                .await?;

            let messages: Vec<redis::Value> =
                redis::from_redis_value_ref(&result).unwrap_or_default();
            if messages.is_empty() {
                break;
            }

            let mut ids_to_del: Vec<String> = Vec::new();
            let mut undelivered_in_page: usize = 0;
            let mut last_range_id = String::new();

            for msg in &messages {
                let fields: Vec<redis::Value> =
                    redis::from_redis_value_ref(msg).unwrap_or_default();
                if fields.is_empty() {
                    continue;
                }
                let id: String = redis::from_redis_value_ref(&fields[0]).unwrap_or_default();
                if let (Some(last), Some(parsed)) = (last_delivered, parse_stream_id(&id))
                    && parsed > last
                {
                    undelivered_in_page += 1;
                }
                last_range_id = id.clone();
                ids_to_del.push(id);
            }

            if !ids_to_del.is_empty() {
                let mut cmd = redis::cmd("XDEL");
                cmd.arg(&self.stream_name);
                for id in &ids_to_del {
                    cmd.arg(id);
                }
                let deleted: i64 = redis::from_redis_value_ref(
                    &conn.cmd(&cmd.clone()).await.unwrap_or(redis::Value::Int(0)),
                )
                .unwrap_or(0);
                let deleted = deleted.max(0) as usize;
                stream_deleted += deleted;
                undelivered_deleted += undelivered_in_page.min(deleted);
            }

            if messages.len() < 200 {
                break;
            }

            // Advance past last ID for next page (exclusive start)
            if let Some((ts, seq)) = last_range_id.split_once('-') {
                if let Ok(s) = seq.parse::<u64>() {
                    range_start = format!("{}-{}", ts, s + 1);
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        let total = total_purged + undelivered_deleted;
        if total > 0 || stream_deleted > 0 {
            tracing::info!(
                "Purged {} old messages (>{:.0}s) from {} ({} pending ACKed, {} undelivered deleted, {} stream entries deleted in all)",
                total,
                max_age_ms as f64 / 1000.0,
                self.stream_name,
                total_purged,
                undelivered_deleted,
                stream_deleted,
            );
        }

        Ok(total)
    }

    /// Remove stale consumers that are no longer processing messages.
    ///
    /// Two-tier strategy to avoid killing workers on long-running tasks (up to 7 days):
    /// - Tier 1: 0 pending + idle > 1 hour → clearly dead, safe to remove
    /// - Tier 2: has pending + idle > 14 days → claim its pending entries first, then remove
    ///
    /// The removal itself rechecks the consumer and deletes it in one step
    /// (`DELETE_STALE_CONSUMER_LUA`): deleting a consumer discards its pending
    /// entries, so one that woke up and read since it was listed is kept.
    pub async fn cleanup_stale_consumers(&self) -> Result<usize, StreamsQueueError> {
        self.ensure_consumer_group().await?;

        // Same guard as recover_orphaned_items: when we find a stale consumer
        // that still has PEL entries we XAUTOCLAIM them into `self.consumer_name`
        // before deleting the source consumer. If our own name is the legacy
        // `consumer-{uuid}` default it means our caller forgot to pin a stable
        // name (so we're almost certainly an admin handle, not a real worker)
        // — draining into ourselves would just re-create the stuck-PEL ghost
        // we're trying to remove. We still allow the cleanup of *other* zero-
        // pending consumers because that's purely an XGROUP DELCONSUMER and
        // can't make entries unreachable; the loop below conditionally skips the
        // XAUTOCLAIM step when this guard is hot.
        let self_name_is_uuid = self.consumer_name.starts_with("consumer-");
        if self_name_is_uuid {
            tracing::debug!(
                "cleanup_stale_consumers on {} called with UUID-style name '{}'; will skip \
                 PEL-draining XAUTOCLAIM (would create another stuck-PEL ghost). Pin a stable \
                 consumer name via with_consumer_name() to enable full drain.",
                self.stream_name,
                self.consumer_name,
            );
        }

        let mut conn = self.get_connection().await?;

        // XINFO CONSUMERS <stream> <group>
        let result = conn
            .cmd(
                &redis::cmd("XINFO")
                    .arg("CONSUMERS")
                    .arg(&self.stream_name)
                    .arg(&self.consumer_group)
                    .clone(),
            )
            .await?;

        let consumers: Vec<redis::Value> = redis::from_redis_value_ref(&result).unwrap_or_default();

        let mut removed = 0usize;

        for consumer_val in &consumers {
            let fields: Vec<redis::Value> =
                redis::from_redis_value_ref(consumer_val).unwrap_or_default();

            let mut name: Option<String> = None;
            let mut pending: i64 = 0;
            let mut idle: u64 = 0;
            // `inactive` is Redis 7.2+; default to 0 (= treat as recent) when
            // missing so older Redis versions keep the previous behaviour.
            let mut inactive: u64 = 0;

            // XINFO CONSUMERS returns flat key-value pairs per consumer
            let mut i = 0;
            while i + 1 < fields.len() {
                let key: String = redis::from_redis_value_ref(&fields[i]).unwrap_or_default();
                match key.as_str() {
                    "name" => name = redis::from_redis_value_ref(&fields[i + 1]).ok(),
                    "pending" => pending = redis::from_redis_value_ref(&fields[i + 1]).unwrap_or(0),
                    "idle" => idle = redis::from_redis_value_ref(&fields[i + 1]).unwrap_or(0),
                    "inactive" => {
                        // Redis returns -1 if the consumer was never inactive
                        // (i.e. still active). Clamp to 0 in that case.
                        let v: i64 = redis::from_redis_value_ref(&fields[i + 1]).unwrap_or(0);
                        inactive = v.max(0) as u64;
                    }
                    _ => {}
                }
                i += 2;
            }

            let consumer_name = match name {
                Some(n) => n,
                None => continue,
            };

            // Never remove ourselves
            if consumer_name == self.consumer_name {
                continue;
            }

            let should_remove = if pending == 0 {
                idle > IDLE_CONSUMER_NO_PENDING_MS
            } else {
                // Two reasons to reap a consumer that still holds PEL entries:
                //   1. `idle` (per-consumer last activity) past the long
                //      grace window, OR
                //   2. `inactive` past the dead-worker threshold — this
                //      catches consumers whose idle kept getting reset by
                //      repeated XAUTOCLAIM passes on the same stuck PEL
                //      entries.
                idle > IDLE_CONSUMER_WITH_PENDING_MS || inactive > INACTIVE_CONSUMER_THRESHOLD_MS
            };

            if !should_remove {
                continue;
            }

            // Skip stale consumers with pending entries when our own name is
            // a UUID — the XAUTOCLAIM drain would just recreate the ghost in
            // our own PEL. Leave those for the queue's real owner (whose
            // janitor uses a stable consumer name) to clean up.
            if pending > 0 && self_name_is_uuid {
                tracing::debug!(
                    "Skipping cleanup of stale consumer {} on {} (pending={}, idle={}ms): \
                     our consumer name is UUID-style, drain would create another ghost",
                    consumer_name,
                    self.stream_name,
                    pending,
                    idle,
                );
                continue;
            }

            // If the consumer has pending messages, claim them first.
            if pending > 0 {
                tracing::info!(
                    "Reclaiming {} pending messages from stale consumer {} on {} (idle {}ms)",
                    pending,
                    consumer_name,
                    self.stream_name,
                    idle,
                );
                self.claim_consumer_pending(&mut conn, &consumer_name)
                    .await?;
            }

            // XGROUP DELCONSUMER <stream> <group> <consumer>, only if the
            // consumer still has nothing pending and is still stale by the
            // rule that selected it. -1 switches a threshold off.
            let (min_idle_ms, min_inactive_ms) = if pending == 0 {
                (IDLE_CONSUMER_NO_PENDING_MS as i64, -1)
            } else {
                (
                    IDLE_CONSUMER_WITH_PENDING_MS as i64,
                    INACTIVE_CONSUMER_THRESHOLD_MS as i64,
                )
            };
            let mut del_invocation = DELETE_STALE_CONSUMER_SCRIPT.prepare_invoke();
            del_invocation
                .key(&self.stream_name)
                .arg(&self.consumer_group)
                .arg(&consumer_name)
                .arg(min_idle_ms)
                .arg(min_inactive_ms);
            let del_result: Result<i64, _> =
                redis::from_redis_value_ref(&conn.invoke_script(&del_invocation).await?);

            match del_result {
                Ok(1) => {
                    tracing::debug!(
                        "Removed stale consumer {} from {} (was idle {}ms)",
                        consumer_name,
                        self.stream_name,
                        idle,
                    );
                    removed += 1;
                }
                Ok(_) => {
                    tracing::debug!(
                        "Kept consumer {} on {}: it is active again, or already gone",
                        consumer_name,
                        self.stream_name,
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to parse DELCONSUMER result for {} on {}: {}",
                        consumer_name,
                        self.stream_name,
                        e,
                    );
                }
            }
        }

        if removed > 0 {
            tracing::info!(
                "Cleaned up {} stale consumer(s) from {} ({})",
                removed,
                self.stream_name,
                self.consumer_group,
            );
        } else {
            tracing::debug!("No stale consumers found on {}", self.stream_name);
        }

        Ok(removed)
    }

    /// Move every entry pending for `consumer` into this consumer's PEL.
    ///
    /// Only ITS entries: XAUTOCLAIM has no consumer filter, so the min-idle-0
    /// XAUTOCLAIM this replaced took every pending entry in the group, live
    /// deliveries of healthy workers included, whose claim fences then
    /// stopped those runs as taken over. JUSTID: moving an entry is not a
    /// delivery (see `recover_orphaned_items`).
    async fn claim_consumer_pending(
        &self,
        conn: &mut SharedRedisConn,
        consumer: &str,
    ) -> Result<(), StreamsQueueError> {
        let mut invocation = CLAIM_CONSUMER_PENDING_SCRIPT.prepare_invoke();
        invocation
            .key(&self.stream_name)
            .arg(&self.consumer_group)
            .arg(consumer)
            .arg(&self.consumer_name);
        // XCLAIM drops deleted entries from the PEL instead of moving them,
        // so every pass shrinks the consumer's list.
        loop {
            let moved: i64 =
                redis::from_redis_value_ref(&conn.invoke_script(&invocation).await?).unwrap_or(0);
            if moved > 0 {
                self.mark_own_pending_dirty();
            }
            if moved < 100 {
                return Ok(());
            }
        }
    }

    /// Trim stream entries that are fully processed and no longer needed.
    ///
    /// Uses the oldest pending message as a safe floor so we never trim entries
    /// that a live (or crashed) consumer might still need for retry recovery.
    /// Falls back to 30-day retention when nothing is pending.
    pub async fn trim_stream(&self) -> Result<usize, StreamsQueueError> {
        self.ensure_consumer_group().await?;

        let mut conn = self.get_connection().await?;

        // XPENDING <stream> <group> — summary form returns:
        //   [pending-count, smallest-id, largest-id, [[consumer, count], ...]]
        let pending_result = conn
            .cmd(
                &redis::cmd("XPENDING")
                    .arg(&self.stream_name)
                    .arg(&self.consumer_group)
                    .clone(),
            )
            .await?;

        let pending_parts: Vec<redis::Value> =
            redis::from_redis_value_ref(&pending_result).unwrap_or_default();

        let pending_count: i64 = pending_parts
            .first()
            .and_then(|v| redis::from_redis_value_ref(v).ok())
            .unwrap_or(0);

        let cutoff_id = if pending_count > 0 {
            // Oldest pending message ID — everything before this is safe to trim
            let oldest_id: String = pending_parts
                .get(1)
                .and_then(|v| redis::from_redis_value_ref(v).ok())
                .unwrap_or_default();

            if oldest_id.is_empty() {
                tracing::warn!(
                    "XPENDING reports {} pending but no smallest ID on {}",
                    pending_count,
                    self.stream_name,
                );
                return Ok(0);
            }

            tracing::debug!(
                "Trim floor for {}: oldest pending message {}",
                self.stream_name,
                oldest_id,
            );
            oldest_id
        } else {
            // Nothing pending — use 30-day retention
            let cutoff_ms =
                chrono::Utc::now().timestamp_millis() as u64 - DEFAULT_STREAM_RETENTION_MS;
            let id = format!("{}-0", cutoff_ms);
            tracing::debug!(
                "No pending messages on {}; trimming entries older than {}",
                self.stream_name,
                id,
            );
            id
        };

        // XTRIM <stream> MINID ~ <cutoff_id>
        let trimmed: usize = redis::from_redis_value_ref(
            &conn
                .cmd(
                    &redis::cmd("XTRIM")
                        .arg(&self.stream_name)
                        .arg("MINID")
                        .arg("~")
                        .arg(&cutoff_id)
                        .clone(),
                )
                .await?,
        )
        .unwrap_or(0);

        if trimmed > 0 {
            tracing::info!(
                "Trimmed {} entries from {} (cutoff: {})",
                trimmed,
                self.stream_name,
                cutoff_id,
            );
        } else {
            tracing::debug!("Nothing to trim from {}", self.stream_name);
        }

        Ok(trimmed)
    }

    /// Run `cmd` on the cached connection. When that connection turns out
    /// to be dead (the first command after a server restart or failover
    /// writes to a stale socket), reconnect and send it once more instead of
    /// failing: for an enqueue the failed attempt was the only copy of the
    /// work. Timeouts are not resent; the server may have run the command.
    async fn script_resending_once(
        &self,
        invocation: &redis::ScriptInvocation<'_>,
    ) -> Result<redis::Value, StreamsQueueError> {
        let mut conn = self.get_connection().await?;
        let error = match conn.invoke_script_checked(invocation).await {
            (Ok(value), _) => return Ok(value),
            (Err(error), true) => error,
            (Err(error), false) => return Err(error),
        };
        tracing::debug!(
            "Redis connection for {} was dropped ({}); resending on a fresh connection",
            self.stream_name,
            error
        );
        let mut conn = self.get_connection().await?;
        conn.invoke_script(invocation).await
    }

    fn delayed_key(&self) -> String {
        format!("{}:delayed", self.stream_name)
    }

    fn attempts_key(&self, msg_id: &str) -> String {
        format!("{}:attempts:{}", self.stream_name, msg_id)
    }

    /// Count one start of `msg_id` by a worker; returns the starts so far,
    /// this one included, for the `MAX_PROCESSING_RETRIES` gate.
    ///
    /// Retries are counted here rather than read from the entry's Redis
    /// delivery counter, which also moves for entries no worker started:
    /// every read into a prefetch buffer counts, so a worker that crashed
    /// charged the entries buffered behind its delivery a retry each time
    /// (and the old PEL re-read and reclaim charged in-flight ones on top).
    /// The counter sits beside the entry (`<stream>:attempts:<id>`, same hash
    /// slot), goes when the entry is ACKed, dead-lettered or requeued, and
    /// otherwise expires once a pending entry would be purged anyway.
    async fn record_attempt(&self, msg_id: &str) -> Result<usize, StreamsQueueError> {
        let mut conn = self.get_connection().await?;
        let mut invocation = RECORD_ATTEMPT_SCRIPT.prepare_invoke();
        invocation
            .key(self.attempts_key(msg_id))
            .arg(IDLE_CONSUMER_WITH_PENDING_MS);
        let value = conn.invoke_script(&invocation).await?;
        Ok(redis::from_redis_value_ref::<i64>(&value)?.max(1) as usize)
    }

    fn delayed_entries_key(&self) -> String {
        format!("{}:delayed:entries", self.stream_name)
    }

    fn wake_record_key(&self, key: &str) -> String {
        format!("{}:delayed:wake:{}", self.stream_name, key)
    }

    /// Move the retry deferred under `key` back into the stream before its
    /// backoff ends (see `ProcessingQueue::wake_deferred`). The entry it
    /// becomes is the one the backoff's end would have made, so the message
    /// is never in the queue twice.
    pub async fn wake_deferred(&self, key: &str) -> Result<bool, StreamsQueueError> {
        let mut conn = self.get_connection().await?;
        let mut invocation = WAKE_DEFERRED_SCRIPT.prepare_invoke();
        invocation
            .key(&self.stream_name)
            .key(self.delayed_key())
            .key(self.delayed_entries_key())
            .key(self.wake_record_key(key))
            .arg(STREAM_MAXLEN)
            .arg(STREAM_HARD_MAXLEN)
            .arg(WAKE_RECORD_GRACE_MS);
        let value = conn.invoke_script(&invocation).await?;
        Ok(redis::from_redis_value_ref::<i64>(&value)? == 1)
    }

    /// Whether the retry last deferred under `key` is known to be in the queue
    /// (see `ProcessingQueue::is_deferred`). Its record is written with the
    /// retry, in one script, so Redis does not lose one and keep the other.
    pub async fn is_deferred(&self, key: &str) -> Result<bool, StreamsQueueError> {
        let mut conn = self.get_connection().await?;
        let mut exists = redis::cmd("EXISTS");
        exists.arg(self.wake_record_key(key));
        let value = conn.cmd(&exists).await?;
        Ok(redis::from_redis_value_ref::<i64>(&value)? == 1)
    }

    /// The deliveries handed back by `hand_back_interrupted_entry`, by
    /// stream entry id; the score is when each may be delivered, Unix ms by
    /// the Redis server's clock.
    fn interrupted_key(&self) -> String {
        format!("{}:interrupted", self.stream_name)
    }

    /// What `PROMOTE_DELAYED_LUA` needs of each (`<id>:<field>`).
    fn interrupted_entries_key(&self) -> String {
        format!("{}:interrupted:entries", self.stream_name)
    }

    /// Move delayed infrastructure retries whose time has come back into
    /// the stream (see `requeue_msg_for_infrastructure_retry`), at most once
    /// per blocking-read period unless a known retry falls due sooner, and
    /// take over the interrupted deliveries whose time has come (see
    /// `hand_back_interrupted_entry`). Returns the Unix time (ms) of the next
    /// check, and how many deliveries it took into this consumer's pending
    /// list, for the caller to read from there.
    ///
    /// Any claimer of the queue promotes, so a retry deferred by a worker
    /// that has since stopped still comes back. Failures only delay retries
    /// until the next check, so they are logged rather than returned.
    async fn promote_due_delayed(&self) -> (u64, usize) {
        let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
        // Claim this check by moving the next one a period out. A retry this
        // handle defers meanwhile lowers it again (`fetch_min`).
        let period_ms = now_ms.saturating_add(PROCESS_BLOCKING_MS);
        if let Err(next_check_ms) =
            self.next_delayed_check_ms
                .try_update(Ordering::AcqRel, Ordering::Acquire, |next| {
                    (now_ms >= next).then_some(period_ms)
                })
        {
            return (next_check_ms, 0);
        }
        let result = {
            let mut conn = match self.get_connection().await {
                Ok(conn) => conn,
                Err(error) => {
                    tracing::debug!(
                        "Could not promote delayed retries on {}: {}",
                        self.stream_name,
                        error
                    );
                    return (self.next_delayed_check_ms.load(Ordering::Acquire), 0);
                }
            };
            let mut invocation = PROMOTE_DELAYED_SCRIPT.prepare_invoke();
            invocation
                .key(&self.stream_name)
                .key(self.delayed_key())
                .key(self.delayed_entries_key())
                .key(self.interrupted_key())
                .key(self.interrupted_entries_key())
                .arg(now_ms)
                .arg(DELAYED_PROMOTE_BATCH)
                .arg(STREAM_MAXLEN)
                .arg(STREAM_HARD_MAXLEN)
                .arg(&self.consumer_group)
                .arg(&self.consumer_name);
            conn.invoke_script(&invocation).await
        };
        let mut next_check_ms = period_ms;
        let mut taken_over = 0;
        match result {
            Ok(value) => {
                let parts: Vec<redis::Value> =
                    redis::from_redis_value_ref(&value).unwrap_or_default();
                let promoted: usize = parts
                    .first()
                    .and_then(|v| redis::from_redis_value_ref(v).ok())
                    .unwrap_or(0);
                taken_over = parts
                    .get(2)
                    .and_then(|v| redis::from_redis_value_ref(v).ok())
                    .unwrap_or(0);
                if promoted > 0 {
                    tracing::debug!(
                        "Promoted {} delayed entr{} of {} ({} interrupted deliver{} taken over)",
                        promoted,
                        if promoted == 1 { "y" } else { "ies" },
                        self.stream_name,
                        taken_over,
                        if taken_over == 1 { "y" } else { "ies" },
                    );
                }
                if promoted >= DELAYED_PROMOTE_BATCH {
                    next_check_ms = now_ms;
                } else if let Some(next_due) = parts
                    .get(1)
                    .and_then(|v| redis::from_redis_value_ref::<String>(v).ok())
                    .and_then(|score| score.parse::<f64>().ok())
                {
                    next_check_ms = next_check_ms.min(next_due.max(0.0) as u64);
                }
            }
            Err(error) => tracing::debug!(
                "Could not promote delayed retries on {}: {}",
                self.stream_name,
                error
            ),
        }
        let next_check_ms = self
            .next_delayed_check_ms
            .fetch_min(next_check_ms, Ordering::AcqRel)
            .min(next_check_ms);
        (next_check_ms, taken_over)
    }
}

#[async_trait::async_trait]
impl<T: Send + Sync + Serialize + DeserializeOwned> Queue<T> for RedisStreamQueue<T> {
    async fn enqueue(&self, item: T) -> Result<(), Box<dyn Error + Send + Sync>> {
        // Serialize the item
        let data = serialize(&item, self.serialization)
            .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)?;

        // XADD, then trim toward STREAM_MAXLEN without trimming pending
        // deliveries (see `trim_stream_lua!`); with `trim_stream` in the
        // janitor this bounds memory growth, so we no longer need a
        // per-message XDEL after successful processing.
        let mut invocation = ENQUEUE_SCRIPT.prepare_invoke();
        invocation
            .key(&self.stream_name)
            .arg(&data)
            .arg(STREAM_MAXLEN)
            .arg(STREAM_HARD_MAXLEN);
        self.script_resending_once(&invocation).await?;

        Ok(())
    }

    async fn dequeue(&self) -> Result<Option<T>, Box<dyn Error + Send + Sync>> {
        // Ensure consumer group exists first
        self.ensure_consumer_group().await?;

        let mut conn = self.get_connection().await?;

        // First, try to get any pending messages (previously read but not acked)
        // XREADGROUP GROUP group consumer COUNT 1 STREAMS stream 0
        let result = conn
            .cmd(
                &redis::cmd("XREADGROUP")
                    .arg("GROUP")
                    .arg(&self.consumer_group)
                    .arg(&self.consumer_name)
                    .arg("COUNT")
                    .arg(1)
                    .arg("STREAMS")
                    .arg(&self.stream_name)
                    .arg("0") // Get pending messages first
                    .clone(),
            )
            .await?;

        // Check if we got a pending message
        if let Some((msg_id, data)) = parse_stream_message(&result) {
            let item: T = deserialize(&data, payload_format(&data))
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)?;

            // ACK the message immediately for simple dequeue
            let _ = conn
                .cmd(
                    &redis::cmd("XACK")
                        .arg(&self.stream_name)
                        .arg(&self.consumer_group)
                        .arg(&msg_id)
                        .clone(),
                )
                .await;

            return Ok(Some(item));
        }

        // No pending messages, try to get new ones
        // XREADGROUP GROUP group consumer COUNT 1 BLOCK 100 STREAMS stream >
        let result = conn
            .cmd(
                &redis::cmd("XREADGROUP")
                    .arg("GROUP")
                    .arg(&self.consumer_group)
                    .arg(&self.consumer_name)
                    .arg("COUNT")
                    .arg(1)
                    .arg("BLOCK")
                    .arg(100) // 100ms block timeout
                    .arg("STREAMS")
                    .arg(&self.stream_name)
                    .arg(">") // Only new messages
                    .clone(),
            )
            .await?;

        if let Some((msg_id, data)) = parse_stream_message(&result) {
            let item: T = deserialize(&data, payload_format(&data))
                .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)?;

            // ACK the message immediately for simple dequeue
            let _ = conn
                .cmd(
                    &redis::cmd("XACK")
                        .arg(&self.stream_name)
                        .arg(&self.consumer_group)
                        .arg(&msg_id)
                        .clone(),
                )
                .await;

            return Ok(Some(item));
        }

        Ok(None)
    }

    /// Total number of entries in the stream (XLEN).
    ///
    /// This is the *queue depth* — undelivered + delivered-but-unacked
    /// messages still resident in the stream. Use `pending_len()` to get
    /// just the in-flight (delivered but unacked) count for the consumer
    /// group. The previous behavior of returning the XPENDING count was
    /// misleading: it reported only in-flight work, not backlog.
    async fn len(&self) -> Result<usize, Box<dyn Error + Send + Sync>> {
        let mut conn = self.get_connection().await?;

        let result = conn
            .cmd(&redis::cmd("XLEN").arg(&self.stream_name).clone())
            .await;

        match result {
            Ok(val) => Ok(redis::from_redis_value_ref(&val).unwrap_or(0)),
            // Stream doesn't exist yet — treat as empty rather than error,
            // since callers rely on this for connectivity checks at startup.
            Err(_) => Ok(0),
        }
    }

    async fn move_to_dead_letter_queue(
        &self,
        item: T,
        reason: String,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let mut conn = self.get_connection().await?;

        // Serialize the item
        let data = serialize(&item, self.serialization)
            .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)?;

        // Add to dead letter stream with reason
        let _: String = conn
            .cmd(
                &redis::cmd("XADD")
                    .arg(&self.dlq_stream)
                    .arg("MAXLEN")
                    .arg("~")
                    .arg(10000) // Keep last ~10k failed messages
                    .arg("*")
                    .arg("payload")
                    .arg(&data)
                    .arg("reason")
                    .arg(&reason)
                    .arg("timestamp")
                    .arg(chrono::Utc::now().timestamp())
                    .clone(),
            )
            .await
            .map(|v| redis::from_redis_value_ref(&v).unwrap_or_default())?;

        Ok(())
    }
}

impl<T: Send + Sync + Serialize + DeserializeOwned + Clone + 'static> RedisStreamQueue<T> {
    /// Variant of `dequeue_and_work` intended for `tokio::select!` loops.
    ///
    /// Unlike `dequeue_and_work` (which performs a non-blocking new-message
    /// read so polling-based callers can fall through quickly), this variant
    /// asks Redis to BLOCK for several seconds inside `XREADGROUP`. Combined
    /// with the outer select!'s shutdown branch, this lets the worker park
    /// inside the kernel/server instead of busy-polling — drastically
    /// reducing CPU and Redis QPS at idle while still waking instantly when
    /// a message arrives.
    pub async fn process_blocking<F, Fut, R>(
        &self,
        worker: F,
    ) -> Result<Option<R>, Box<dyn Error + Send + Sync>>
    where
        F: FnOnce(T) -> Fut + Send,
        Fut: Future<Output = Result<R, Box<dyn Error + Send + Sync>>> + Send,
        R: Send + Sync,
    {
        match self
            .claim_with(PROCESS_BLOCKING_MS, self.read_batch_size)
            .await?
        {
            Some(lease) => lease.process(worker).await,
            None => Ok(None),
        }
    }

    pub async fn claim_blocking(&self) -> Result<Option<RedisQueueLease<T>>, StreamsQueueError> {
        self.claim_with(PROCESS_BLOCKING_MS, self.read_batch_size)
            .await
    }

    /// Blocking claim capped to at most `max_batch` stream entries if a refill
    /// is needed. Workers use this to avoid prefetching more unstarted entries
    /// into their PEL than they have immediately available execution slots.
    pub async fn claim_blocking_with_limit(
        &self,
        max_batch: usize,
    ) -> Result<Option<RedisQueueLease<T>>, StreamsQueueError> {
        self.claim_with(
            PROCESS_BLOCKING_MS,
            self.read_batch_size.min(max_batch.max(1)),
        )
        .await
    }

    pub async fn claim_now(&self) -> Result<Option<RedisQueueLease<T>>, StreamsQueueError> {
        self.claim_with(0, self.read_batch_size).await
    }

    /// Try to refill the prefetch buffer. Returns true if the buffer is
    /// non-empty after this call. `block_ms` controls how long the *new*
    /// (`>`) read blocks inside Redis; pending (`0`) reads are always
    /// non-blocking. The pending read happens first to keep retries snappy.
    async fn refill_prefetch(
        &self,
        block_ms: u64,
        batch_size: usize,
    ) -> Result<bool, StreamsQueueError> {
        let batch_size = batch_size.max(1);
        self.drain_stats
            .refill_calls
            .fetch_add(1, Ordering::Relaxed);
        // Serialize concurrent refills against the *same* RedisStreamQueue
        // instance. Without this lock, multiple `process_blocking` futures
        // sharing the same `Arc<RedisStreamQueue>` would each fire an
        // independent `XREADGROUP ... 0` against the shared PEL, get back
        // the *same* set of pending message IDs (no XACKs have happened
        // yet), `extend` them all into the prefetch buffer, and proceed
        // to execute every PEL entry N times in parallel. See the
        // `refill_lock` field doc for the long-form rationale.
        let refill_lock_wait_started = Instant::now();
        let _refill_guard = self.refill_lock.lock().await;
        self.drain_stats.refill_lock_wait_ms.fetch_add(
            duration_ms(refill_lock_wait_started.elapsed()),
            Ordering::Relaxed,
        );

        // Re-check the buffer under the refill lock. If a sibling refill
        // landed while we were waiting, we have nothing to do — let the
        // caller re-pop. This is what turns N losing-race waiters into
        // N no-ops instead of N redundant XREADGROUPs.
        {
            let buf = self.prefetched.lock().await;
            if !buf.is_empty() {
                self.drain_stats
                    .refill_buffer_hits
                    .fetch_add(1, Ordering::Relaxed);
                self.drain_stats.observe_prefetch_depth(buf.len());
                self.drain_stats.maybe_log(
                    &self.stream_name,
                    &self.consumer_name,
                    self.read_batch_size,
                );
                return Ok(true);
            }
        }

        // Try pending (PEL) first, non-blocking, whenever our PEL may have
        // unstarted/retried entries (startup, worker retry, dropped lease,
        // orphan reclaim) or the periodic fallback interval has elapsed.
        // Skipping `read_own_pending` on clean steady-state refills eliminates
        // an O(in_flight) Lua script + `XCLAIM JUSTID` pass on every batch.
        let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
        let check_pending = self.own_pending_dirty.swap(false, Ordering::AcqRel)
            || now_ms >= self.next_pending_check_ms.load(Ordering::Acquire);
        let (pending_all_inflight, in_flight_non_empty) = if check_pending {
            self.drain_stats
                .pending_reads
                .fetch_add(1, Ordering::Relaxed);
            let pending_read_started = Instant::now();
            let in_flight: Vec<String> = self.in_flight.lock().await.iter().cloned().collect();
            let has_local_in_flight = !in_flight.is_empty();
            self.drain_stats.observe_in_flight_depth(in_flight.len());
            let (live, pending) = match self.read_own_pending(batch_size, &in_flight).await {
                Ok(pair) => pair,
                Err(e) => {
                    self.own_pending_dirty.store(true, Ordering::Release);
                    return Err(e);
                }
            };
            self.drain_stats.pending_read_ms.fetch_add(
                duration_ms(pending_read_started.elapsed()),
                Ordering::Relaxed,
            );
            self.drain_stats
                .pending_messages
                .fetch_add((live + pending.len()) as u64, Ordering::Relaxed);
            self.drain_stats
                .pending_filtered_inflight
                .fetch_add(live as u64, Ordering::Relaxed);
            if !pending.is_empty() {
                if pending.len() >= batch_size {
                    // More pending entries may remain beyond this batch.
                    self.own_pending_dirty.store(true, Ordering::Release);
                }
                self.drain_stats
                    .pending_buffered
                    .fetch_add(pending.len() as u64, Ordering::Relaxed);
                let mut buf = self.prefetched.lock().await;
                buf.extend(pending);
                self.drain_stats.observe_prefetch_depth(buf.len());
                self.drain_stats.maybe_log(
                    &self.stream_name,
                    &self.consumer_name,
                    self.read_batch_size,
                );
                return Ok(true);
            }
            let recheck_ms = OWN_PENDING_RECHECK_MS.min((self.orphan_idle_ms / 3).max(50));
            self.next_pending_check_ms
                .store(now_ms.saturating_add(recheck_ms), Ordering::Release);
            if live > 0 {
                self.drain_stats
                    .pending_all_inflight
                    .fetch_add(1, Ordering::Relaxed);
            }
            (live > 0, has_local_in_flight)
        } else {
            let in_flight_len = self.in_flight.lock().await.len();
            self.drain_stats.observe_in_flight_depth(in_flight_len);
            (false, in_flight_len > 0)
        };

        // Delayed infrastructure retries that are due go back into the
        // stream first, where the fresh read below picks them up. A blocking
        // read must also wake for the next one, or it would wait for
        // unrelated work.
        let (next_delayed_check_ms, taken_over) = self.promote_due_delayed().await;
        if taken_over > 0 {
            // Interrupted deliveries are now in this consumer's pending
            // list: hand them out from there at once, as the reclaims they
            // are, instead of after the blocking read below.
            let in_flight: Vec<String> = self.in_flight.lock().await.iter().cloned().collect();
            let (_, pending) = self.read_own_pending(batch_size, &in_flight).await?;
            if !pending.is_empty() {
                if pending.len() >= batch_size {
                    self.own_pending_dirty.store(true, Ordering::Release);
                }
                self.drain_stats
                    .pending_buffered
                    .fetch_add(pending.len() as u64, Ordering::Relaxed);
                let mut buf = self.prefetched.lock().await;
                buf.extend(pending);
                self.drain_stats.observe_prefetch_depth(buf.len());
                return Ok(true);
            }
        }
        let block_ms = match next_delayed_check_ms
            .checked_sub(chrono::Utc::now().timestamp_millis().max(0) as u64)
        {
            Some(until_check_ms) => block_ms.min(until_check_ms.max(1)),
            None => block_ms.min(1),
        };

        // No pending → try fresh, optionally blocking. We hold the refill
        // lock across the BLOCK to serialize fresh reads as well; otherwise
        // N parallel waiters would each park inside Redis on their own
        // XREADGROUP > and wake together when *any* message arrives,
        // re-creating the original duplication on the new-message path.
        //
        // When leases are in flight, run the blocking fresh read on the
        // dedicated `blocking_read_conn` so in-flight `record_attempt`,
        // `XACK`, `touch_pending_entry`, and `enqueue` on `cached_conn` never
        // stall behind `XREADGROUP BLOCK`. Blocking inside Redis wakes new
        // arrivals immediately instead of polling every 50 ms, while capping
        // the block at `IN_FLIGHT_BLOCK_MS` bounds how long a failed/dropped
        // lease's PEL retry or a newly scheduled delayed retry waits before
        // the next `read_own_pending` / `promote_due_delayed` pass.
        let has_in_flight = pending_all_inflight || in_flight_non_empty;
        let fresh_block_ms = if has_in_flight {
            block_ms.min(IN_FLIGHT_BLOCK_MS)
        } else {
            block_ms
        };
        if has_in_flight && fresh_block_ms > 0 {
            self.use_blocking_read_conn.store(true, Ordering::Release);
        }
        self.drain_stats.fresh_reads.fetch_add(1, Ordering::Relaxed);
        let fresh_read_started = Instant::now();
        let fresh = self.read_fresh(batch_size, fresh_block_ms).await?;
        self.drain_stats
            .fresh_read_ms
            .fetch_add(duration_ms(fresh_read_started.elapsed()), Ordering::Relaxed);
        if fresh.is_empty() {
            self.drain_stats.fresh_empty.fetch_add(1, Ordering::Relaxed);
            self.drain_stats.maybe_log(
                &self.stream_name,
                &self.consumer_name,
                self.read_batch_size,
            );
            return Ok(false);
        }
        self.drain_stats
            .fresh_messages
            .fetch_add(fresh.len() as u64, Ordering::Relaxed);
        let mut buf = self.prefetched.lock().await;
        buf.extend(fresh);
        self.drain_stats.observe_prefetch_depth(buf.len());
        self.drain_stats
            .maybe_log(&self.stream_name, &self.consumer_name, self.read_batch_size);
        Ok(true)
    }

    /// Redeliver up to `count` entries of this consumer's own PEL that no
    /// worker of this handle is processing (`in_flight`): retries after a
    /// worker error, and orphans reclaimed from dead consumers. Returns how
    /// many in-flight entries the PEL still held, and the redeliveries.
    ///
    /// This replaces an `XREADGROUP ... 0` re-read, which re-delivered every
    /// pending entry, in-flight ones included, about every 50 ms while a
    /// sibling executor was busy. Here XPENDING lists the PEL, only the
    /// entries handed out are XCLAIMed with their bodies, and the in-flight
    /// ones get a JUSTID XCLAIM that resets their idle clocks, as the re-read
    /// did. Retries are counted apart from all this (see `record_attempt`).
    async fn read_own_pending(
        &self,
        count: usize,
        in_flight: &[String],
    ) -> Result<(usize, Vec<PrefetchedMessage>), StreamsQueueError> {
        let mut invocation = READ_OWN_PENDING_SCRIPT.prepare_invoke();
        invocation
            .key(&self.stream_name)
            .arg(&self.consumer_group)
            .arg(&self.consumer_name)
            .arg(count);
        for id in in_flight {
            invocation.arg(id);
        }

        let result = match self.script_on_group(&invocation).await {
            Ok(result) => result,
            // A consumer group that does not exist yet has no PEL.
            Err(StreamsQueueError::RedisError(e)) if e.contains("NOGROUP") => {
                return Ok((0, Vec::new()));
            }
            Err(e) => return Err(e),
        };
        let delivered_at = tokio::time::Instant::now();
        let parts: Vec<redis::Value> = redis::from_redis_value_ref(&result)?;
        let live: usize = parts
            .first()
            .and_then(|v| redis::from_redis_value_ref(v).ok())
            .unwrap_or(0);
        let claimed: Vec<redis::Value> = parts
            .get(1)
            .and_then(|v| redis::from_redis_value_ref(v).ok())
            .unwrap_or_default();
        let pending = claimed
            .iter()
            .filter_map(parse_stream_entry)
            .map(
                |(msg_id, payload, redelivered, prior_deliveries)| PrefetchedMessage {
                    msg_id,
                    payload,
                    source: FetchSource::Pending,
                    redelivered,
                    prior_deliveries,
                    delivered_at,
                },
            )
            .collect();
        Ok((live, pending))
    }

    /// Perform a single fresh (`>`) XREADGROUP. `block_ms == 0` means the
    /// read does not BLOCK.
    async fn read_fresh(
        &self,
        count: usize,
        block_ms: u64,
    ) -> Result<Vec<PrefetchedMessage>, StreamsQueueError> {
        let mut cmd = redis::cmd("XREADGROUP");
        cmd.arg("GROUP")
            .arg(&self.consumer_group)
            .arg(&self.consumer_name)
            .arg("COUNT")
            .arg(count);
        if block_ms > 0 {
            cmd.arg("BLOCK").arg(block_ms);
        }
        cmd.arg("STREAMS").arg(&self.stream_name).arg(">");

        let result = if block_ms > 0 && self.use_blocking_read_conn.load(Ordering::Acquire) {
            self.cmd_on_group_blocking(&cmd).await?
        } else {
            self.cmd_on_group_shared(&cmd, block_ms > 0).await?
        };
        let delivered_at = tokio::time::Instant::now();
        Ok(parse_stream_messages(&result)
            .into_iter()
            .map(
                |(msg_id, payload, redelivered, prior_deliveries)| PrefetchedMessage {
                    msg_id,
                    payload,
                    source: FetchSource::Fresh,
                    redelivered,
                    prior_deliveries,
                    delivered_at,
                },
            )
            .collect())
    }

    /// Run a consumer-group Lua script on the shared multiplexed connection,
    /// recreating the group once when it has gone missing.
    async fn script_on_group(
        &self,
        invocation: &redis::ScriptInvocation<'_>,
    ) -> Result<redis::Value, StreamsQueueError> {
        let first_attempt = {
            let mut conn = self.get_connection().await?;
            conn.invoke_script(invocation).await
        };

        match first_attempt {
            Ok(result) => Ok(result),
            Err(StreamsQueueError::RedisError(e)) if e.contains("NOGROUP") => {
                self.consumer_group_ensured
                    .store(false, std::sync::atomic::Ordering::Release);
                self.drain_stats
                    .nogroup_recoveries
                    .fetch_add(1, Ordering::Relaxed);
                self.ensure_consumer_group().await?;
                let mut conn = self.get_connection().await?;
                conn.invoke_script(invocation).await
            }
            Err(e) => Err(e),
        }
    }

    /// Run a consumer-group command on the shared multiplexed connection,
    /// recreating the group once when it has gone missing. When
    /// `evict_on_cancel` is true (pre-latch blocking `XREADGROUP BLOCK`),
    /// dropping the future mid-await marks the connection broken so the next
    /// caller opens a fresh socket instead of queuing behind the still-blocked
    /// command on Redis.
    async fn cmd_on_group_shared(
        &self,
        cmd: &redis::Cmd,
        evict_on_cancel: bool,
    ) -> Result<redis::Value, StreamsQueueError> {
        let first_attempt = {
            let mut conn = self.get_connection().await?;
            let mut cancel_guard = conn.arm_cancel_eviction(evict_on_cancel);
            let result = conn.cmd(cmd).await;
            cancel_guard.armed = false;
            result
        };

        match first_attempt {
            Ok(result) => Ok(result),
            Err(StreamsQueueError::RedisError(e)) if e.contains("NOGROUP") => {
                self.consumer_group_ensured
                    .store(false, std::sync::atomic::Ordering::Release);
                self.drain_stats
                    .nogroup_recoveries
                    .fetch_add(1, Ordering::Relaxed);
                self.ensure_consumer_group().await?;
                let mut conn = self.get_connection().await?;
                let mut cancel_guard = conn.arm_cancel_eviction(evict_on_cancel);
                let result = conn.cmd(cmd).await;
                cancel_guard.armed = false;
                result
            }
            Err(e) => Err(e),
        }
    }

    /// Run a blocking consumer-group command on the dedicated
    /// `blocking_read_conn`, recreating the group once when it has gone
    /// missing.
    async fn cmd_on_group_blocking(
        &self,
        cmd: &redis::Cmd,
    ) -> Result<redis::Value, StreamsQueueError> {
        // Release the blocking connection lock before `ensure_consumer_group()`
        // on NOGROUP so recovery never nests connection locks.
        let first_attempt = {
            let mut guard = self.get_blocking_connection().await?;
            let conn = guard.as_mut().unwrap();
            let mut cancel_guard = conn.arm_cancel_eviction(true);
            let result = cancel_guard.conn.cmd(cmd).await;
            cancel_guard.armed = false;
            result
        };

        match first_attempt {
            Ok(result) => Ok(result),
            Err(StreamsQueueError::RedisError(e)) if e.contains("NOGROUP") => {
                self.consumer_group_ensured
                    .store(false, std::sync::atomic::Ordering::Release);
                self.drain_stats
                    .nogroup_recoveries
                    .fetch_add(1, Ordering::Relaxed);
                self.ensure_consumer_group().await?;
                let mut guard = self.get_blocking_connection().await?;
                let conn = guard.as_mut().unwrap();
                let mut cancel_guard = conn.arm_cancel_eviction(true);
                let result = cancel_guard.conn.cmd(cmd).await;
                cancel_guard.armed = false;
                result
            }
            Err(e) => Err(e),
        }
    }

    /// Shared implementation behind `dequeue_and_work` and `process_blocking`.
    /// `block_ms` is the max BLOCK time on the *new* (`>`) read; pass 0 to
    /// do a non-blocking read (legacy polling behavior).
    async fn process_inner<F, Fut, R>(
        &self,
        worker: F,
        block_ms: u64,
    ) -> Result<Option<R>, Box<dyn Error + Send + Sync>>
    where
        F: FnOnce(T) -> Fut + Send,
        Fut: Future<Output = Result<R, Box<dyn Error + Send + Sync>>> + Send,
        R: Send + Sync,
    {
        match self.claim_with(block_ms, self.read_batch_size).await? {
            Some(lease) => lease.process(worker).await,
            None => Ok(None),
        }
    }

    async fn claim_with(
        &self,
        block_ms: u64,
        batch_size: usize,
    ) -> Result<Option<RedisQueueLease<T>>, StreamsQueueError> {
        // Cached after the first call — no Redis round-trip on the hot path.
        // The dedicated janitor task in `hot_worker::server` runs XAUTOCLAIM
        // periodically across all queues, so we don't pay that cost here.
        self.ensure_consumer_group().await?;

        // Pop one message from the prefetch buffer; refill if empty.
        let prefetched = match self.pop_prefetched().await {
            Some(m) => m,
            None => {
                if !self.refill_prefetch(block_ms, batch_size).await? {
                    self.drain_stats.claim_none.fetch_add(1, Ordering::Relaxed);
                    self.drain_stats.maybe_log(
                        &self.stream_name,
                        &self.consumer_name,
                        self.read_batch_size,
                    );
                    return Ok(None);
                }
                match self.pop_prefetched().await {
                    Some(m) => m,
                    None => {
                        self.drain_stats.claim_none.fetch_add(1, Ordering::Relaxed);
                        self.drain_stats.maybe_log(
                            &self.stream_name,
                            &self.consumer_name,
                            self.read_batch_size,
                        );
                        return Ok(None);
                    }
                }
            }
        };
        let PrefetchedMessage {
            msg_id,
            payload,
            source,
            redelivered,
            prior_deliveries,
            delivered_at,
        } = prefetched;
        self.drain_stats.claims.fetch_add(1, Ordering::Relaxed);
        self.drain_stats
            .maybe_log(&self.stream_name, &self.consumer_name, self.read_batch_size);

        let claimed_at = chrono::Utc::now();
        let enqueued_at = stream_message_timestamp(&msg_id);
        let queue_wait = enqueued_at
            .and_then(|enqueued_at| claimed_at.signed_duration_since(enqueued_at).to_std().ok())
            .unwrap_or_default();

        Ok(Some(RedisQueueLease {
            queue: self.clone_for_lease(),
            msg_id: Some(msg_id),
            payload: Some(payload),
            source,
            redelivered,
            prior_deliveries,
            delivered_at,
            claimed_at,
            enqueued_at,
            queue_wait,
            buffered: delivered_at.elapsed(),
            completed: false,
        }))
    }

    /// Pop one buffered message and mark it in-flight, so a concurrent
    /// refill that reads our PEL while we're still processing won't see it
    /// as a retry and buffer it for a sibling worker. The marker is set
    /// before the buffer lock is released: a refill checks the buffer, then
    /// the in-flight set, so it can never see the message in neither.
    async fn pop_prefetched(&self) -> Option<PrefetchedMessage> {
        let mut buf = self.prefetched.lock().await;
        self.drain_stats.observe_prefetch_depth(buf.len());
        let message = buf.pop_front()?;
        let mut in_flight = self.in_flight.lock().await;
        in_flight.insert(message.msg_id.clone());
        self.drain_stats.observe_in_flight_depth(in_flight.len());
        Some(message)
    }

    /// Inner half of `process_inner`: runs delivery-count check, DLQ
    /// fallout, and the worker invocation for a single popped message.
    /// Split out so `process_inner` can guarantee `in_flight` cleanup
    /// across every exit path with a single trailing `remove`.
    async fn process_one<F, Fut, R>(
        &self,
        msg_id: String,
        payload: Vec<u8>,
        source: FetchSource,
        prior_deliveries: usize,
        worker: F,
    ) -> Result<Option<R>, Box<dyn Error + Send + Sync>>
    where
        F: FnOnce(T) -> Fut + Send,
        Fut: Future<Output = Result<R, Box<dyn Error + Send + Sync>>> + Send,
        R: Send + Sync,
    {
        let delivery_count = self.record_attempt(&msg_id).await?;
        // Cumulative deliveries: this entry's starts plus what opted-in
        // infrastructure requeues carried over from its ancestors (each
        // requeue is a fresh entry, so its own count starts over).
        let effective_delivery_count = delivery_count.saturating_add(prior_deliveries);
        let queue_wait_ms = stream_message_age_ms(&msg_id);
        let wait_target_p99_ms = queue_wait_target_p99_ms();

        if exceeded_processing_retries(delivery_count, prior_deliveries) {
            tracing::warn!(
                "Message {} exceeded max retries ({}/{}), moving to DLQ",
                msg_id,
                effective_delivery_count,
                MAX_PROCESSING_RETRIES
            );
            if queue_timing_enabled() {
                tracing::info!(
                    target: "hot::queue::timing",
                    queue = %self.stream_name,
                    backend = "redis",
                    delivery_source = ?source,
                    queue_wait_ms = queue_wait_ms,
                    wait_target_p99_ms = wait_target_p99_ms,
                    processing_ms = 0u64,
                    retry_count = effective_delivery_count.saturating_sub(1),
                    outcome = "retry_exhausted",
                    message_id = %msg_id,
                    "queue item skipped"
                );
            }
            self.move_msg_to_dlq(
                &msg_id,
                &payload,
                format!(
                    "Exceeded max retries ({}/{})",
                    effective_delivery_count, MAX_PROCESSING_RETRIES
                ),
            )
            .await?;
            // The payload goes back to the caller: an earlier delivery may
            // have died mid-run, and nothing else will settle its runs.
            let format = payload_format(&payload);
            return Err(Box::new(QueueProcessingError::DeadLettered(
                super::RecoveredQueueMessage::new(payload, format),
            )));
        }

        // Deserialize the item, in the format its producer wrote it in.
        let item: T = match deserialize(&payload, payload_format(&payload)) {
            Ok(item) => item,
            Err(e) => {
                tracing::error!(
                    "Failed to deserialize message {}: {}. Moving to DLQ.",
                    msg_id,
                    e
                );
                if queue_timing_enabled() {
                    tracing::info!(
                        target: "hot::queue::timing",
                        queue = %self.stream_name,
                        backend = "redis",
                        delivery_source = ?source,
                        queue_wait_ms = queue_wait_ms,
                        wait_target_p99_ms = wait_target_p99_ms,
                        processing_ms = 0u64,
                        retry_count = effective_delivery_count.saturating_sub(1),
                        outcome = "deserialize_error",
                        message_id = %msg_id,
                        "queue item skipped"
                    );
                }
                self.move_msg_to_dlq(&msg_id, &payload, format!("Deserialization error: {}", e))
                    .await?;
                return Err(Box::new(e));
            }
        };

        tracing::debug!(
            "Processing message {} (delivery: {}, carried: {}, source: {:?})",
            msg_id,
            delivery_count,
            prior_deliveries,
            source,
        );

        let processing_started = Instant::now();
        match worker(item).await {
            Ok(result) => {
                // Success — ACK only. We no longer XDEL per message because
                // `XADD MAXLEN ~` keeps the stream bounded and `trim_stream`
                // periodically prunes below the oldest pending ID. This
                // halves the per-message Redis command count on success.
                self.ack_processed(&msg_id)
                    .await
                    .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)?;
                if queue_timing_enabled() {
                    tracing::info!(
                        target: "hot::queue::timing",
                        queue = %self.stream_name,
                        backend = "redis",
                        delivery_source = ?source,
                        queue_wait_ms = queue_wait_ms,
                        wait_target_p99_ms = wait_target_p99_ms,
                        processing_ms = duration_ms(processing_started.elapsed()),
                        retry_count = effective_delivery_count.saturating_sub(1),
                        outcome = "success",
                        message_id = %msg_id,
                        "queue item processed"
                    );
                }
                tracing::debug!("Successfully processed and ACKed message {}", msg_id);
                Ok(Some(result))
            }
            Err(e) => {
                if let Some(infra) = e.downcast_ref::<QueueInfrastructureError>() {
                    let backoff = infra.backoff();
                    let reason = infra.to_string();
                    if queue_timing_enabled() {
                        tracing::info!(
                            target: "hot::queue::timing",
                            queue = %self.stream_name,
                            backend = "redis",
                            delivery_source = ?source,
                            queue_wait_ms = queue_wait_ms,
                            wait_target_p99_ms = wait_target_p99_ms,
                            processing_ms = duration_ms(processing_started.elapsed()),
                            retry_count = effective_delivery_count.saturating_sub(1),
                            outcome = "infrastructure_retry",
                            backoff_ms = duration_ms(backoff),
                            message_id = %msg_id,
                            "queue item deferred for infrastructure retry"
                        );
                    }
                    // Requeues that opt in (via the reason token) carry the
                    // cumulative delivery count into the fresh entry so a
                    // deterministic failure escalates to the DLQ instead of
                    // requeueing forever. Everything else — notably healthy
                    // running-task deferrals — never consumes retry budget,
                    // but an accrued count is never LOST either: an opted-out
                    // requeue carries the existing `prior_deliveries` forward
                    // unchanged, so alternating counted and uncounted failure
                    // reasons cannot reset the escalation budget (the memory
                    // backend's `RetryItem.retry_count` behaves the same way).
                    let carry_prior_deliveries =
                        if infrastructure_requeue_preserves_delivery_count(&reason) {
                            effective_delivery_count
                        } else {
                            prior_deliveries
                        };
                    self.requeue_msg_for_infrastructure_retry(
                        &msg_id,
                        &payload,
                        reason,
                        carry_prior_deliveries,
                        backoff,
                        infra.wake_key(),
                    )
                    .await?;
                    return Err(Box::new(QueueProcessingError::QueueError(e)));
                }
                if queue_timing_enabled() {
                    tracing::info!(
                        target: "hot::queue::timing",
                        queue = %self.stream_name,
                        backend = "redis",
                        delivery_source = ?source,
                        queue_wait_ms = queue_wait_ms,
                        wait_target_p99_ms = wait_target_p99_ms,
                        processing_ms = duration_ms(processing_started.elapsed()),
                        retry_count = effective_delivery_count.saturating_sub(1),
                        outcome = "worker_error",
                        message_id = %msg_id,
                        "queue item processing failed"
                    );
                }
                // Worker failed — don't ACK; message stays in our PEL and
                // will be re-read with `0` on the next call. Any other
                // prefetched messages stay in the buffer and will still be
                // processed normally — they aren't tied to this failure.
                //
                // Keep this at DEBUG: an intermediate failure that gets
                // retried is not actionable, and a permanent failure already
                // surfaces as the "exceeded max retries, moving to DLQ" WARN
                // below. Promoting every retry to WARN spams the log with
                // 3 lines per genuinely-failed message.
                self.mark_own_pending_dirty();
                tracing::debug!(
                    "Worker failed for message {} (attempt {}/{}): {}. Will retry.",
                    msg_id,
                    effective_delivery_count,
                    MAX_PROCESSING_RETRIES,
                    e
                );
                Err(Box::new(QueueProcessingError::WorkerError(e)))
            }
        }
    }

    /// ACK a delivery its worker finished. An ACK that removes nothing is an
    /// error (see `require_single_stream_ack`) unless the entry is gone from
    /// the stream: a delivery trimmed while it ran loses its PEL record once
    /// any XCLAIM touches it, and there is nothing left to retry.
    async fn ack_processed(&self, msg_id: &str) -> Result<(), StreamsQueueError> {
        let mut conn = self.get_connection().await?;
        let mut invocation = ACK_PROCESSED_SCRIPT.prepare_invoke();
        invocation
            .key(&self.stream_name)
            .key(self.attempts_key(msg_id))
            .arg(&self.consumer_group)
            .arg(msg_id);
        let ack_value = conn.invoke_script(&invocation).await?;
        let Err(error) = require_single_stream_ack(&ack_value, msg_id) else {
            return Ok(());
        };
        let entry = conn
            .cmd(
                &redis::cmd("XRANGE")
                    .arg(&self.stream_name)
                    .arg(msg_id)
                    .arg(msg_id)
                    .clone(),
            )
            .await?;
        let entries: Vec<redis::Value> = redis::from_redis_value_ref(&entry).unwrap_or_default();
        if !entries.is_empty() {
            return Err(error);
        }
        tracing::warn!(
            "Message {} on {} was trimmed from the stream while it was processed; nothing to ACK",
            msg_id,
            self.stream_name
        );
        Ok(())
    }

    /// Copy the payload to a fresh stream entry and ACK the current pending
    /// entry. This is for infrastructure failures where the work item is still
    /// healthy, but the worker could not make a conclusive ownership decision.
    ///
    /// With a non-zero `backoff` the copy goes to the queue's delayed set
    /// instead and returns to the stream once the backoff has passed (see
    /// `promote_due_delayed`), the way the SQLite queue's visible-after time
    /// works. The executor is free at once: sleeping out a 5-minute
    /// awaiting-redeploy backoff inside `process_one` held one of a worker's
    /// few executors, so two held events stopped it, and a worker stopped
    /// during the sleep left the entry orphaned.
    ///
    /// The fresh entry starts its retry count over. When
    /// `carry_prior_deliveries` is non-zero, the entry is stamped with a
    /// `prior_deliveries` field carrying that value so the DLQ gate in
    /// `process_one` sees the cumulative total and a repeat offender
    /// eventually escalates instead of requeueing forever. The caller passes
    /// the running total plus this entry's deliveries for opted-in requeues
    /// (see [`PRESERVE_DELIVERY_COUNT_TOKEN`]) and the unchanged running
    /// total for opted-out ones, so an accrued count is never lost. Zero —
    /// a never-counted message — keeps the historical reset behavior.
    async fn requeue_msg_for_infrastructure_retry(
        &self,
        msg_id: &str,
        payload: &[u8],
        reason: String,
        carry_prior_deliveries: usize,
        backoff: Duration,
        wake_key: Option<&str>,
    ) -> Result<(), StreamsQueueError> {
        // An empty carry means "do not stamp the field" — requeues of
        // never-counted messages stay byte-identical to the previous format.
        // Any carried value > 0 is stamped, even for opted-out reasons, so
        // the accrued count survives the requeue.
        let carry_arg = if carry_prior_deliveries > 0 {
            carry_prior_deliveries.to_string()
        } else {
            String::new()
        };
        let timestamp = chrono::Utc::now().timestamp();

        if !backoff.is_zero() {
            let due_ms = (chrono::Utc::now().timestamp_millis().max(0) as u64)
                .saturating_add(duration_ms(backoff));
            let mut conn = self.get_connection().await?;
            let mut invocation = DEFER_INFRA_RETRY_SCRIPT.prepare_invoke();
            invocation
                .key(&self.stream_name)
                .key(self.delayed_key())
                .key(self.delayed_entries_key())
                .key(self.attempts_key(msg_id))
                .arg(&self.consumer_group)
                .arg(msg_id)
                .arg(due_ms)
                .arg(payload)
                .arg(&reason)
                .arg(timestamp)
                .arg(&carry_arg);
            if let Some(key) = wake_key {
                invocation
                    .key(self.wake_record_key(key))
                    .arg(duration_ms(backoff).saturating_add(WAKE_RECORD_GRACE_MS));
            }
            conn.invoke_script(&invocation).await?;
            // The claimer sharing this handle caps its next blocking read at
            // the due time, so the retry is not left waiting for other work.
            self.next_delayed_check_ms
                .fetch_min(due_ms, Ordering::AcqRel);
            return Ok(());
        }

        let mut conn = self.get_connection().await?;
        let mut invocation = REQUEUE_INFRA_RETRY_SCRIPT.prepare_invoke();
        invocation
            .key(&self.stream_name)
            .key(self.attempts_key(msg_id))
            .arg(&self.consumer_group)
            .arg(msg_id)
            .arg(STREAM_MAXLEN)
            .arg(payload)
            .arg(&reason)
            .arg(timestamp)
            .arg(&carry_arg)
            .arg(STREAM_HARD_MAXLEN);
        let _: String = conn
            .invoke_script(&invocation)
            .await
            .map(|v| redis::from_redis_value_ref(&v).unwrap_or_default())?;

        Ok(())
    }

    /// On graceful shutdown: hand back, to any consumer of the group, the
    /// deliveries this consumer holds that no worker has started: its
    /// prefetch buffer and the fresh entries a dropped lease left in its PEL.
    /// Otherwise they wait out the orphan idle of a consumer that is gone
    /// before another worker reclaims them.
    ///
    /// Only those: see `hand_back_unstarted_entry` for what stays pending
    /// for the orphan reclaim. Returns how many deliveries were handed back.
    /// Only for a handle that claims nothing more: deliveries its leases
    /// still hold (`in_flight`) stay where they are.
    pub async fn release_unstarted(&self) -> Result<usize, StreamsQueueError> {
        let _refill = self.refill_lock.lock().await;
        // Buffered deliveries are in the PEL too: the reads below return them.
        self.prefetched.lock().await.clear();
        // Nothing joins `in_flight` once the handle claims no more.
        let in_flight = self.in_flight.lock().await.clone();
        let page = self.read_batch_size.max(RELEASE_UNSTARTED_PAGE);
        let mut released = 0;
        let mut start = "-".to_string();
        // The cursor only moves forward, so the passes end with the PEL; the
        // cap bounds a shutdown against a very long one.
        for _ in 0..RELEASE_UNSTARTED_MAX_PASSES {
            let ids = self.own_pending_ids(&start, page).await?;
            let Some(last) = ids.last() else {
                break;
            };
            start = format!("({last}");
            for msg_id in &ids {
                if !in_flight.contains(msg_id) && self.hand_back_unstarted_entry(msg_id).await? {
                    released += 1;
                }
            }
            if ids.len() < page {
                break;
            }
        }
        Ok(released)
    }

    /// Up to `count` ids of this consumer's PEL from `start` on, oldest
    /// first. Reads only: no idle clock or delivery counter moves.
    async fn own_pending_ids(
        &self,
        start: &str,
        count: usize,
    ) -> Result<Vec<String>, StreamsQueueError> {
        let mut cmd = redis::cmd("XPENDING");
        cmd.arg(&self.stream_name)
            .arg(&self.consumer_group)
            .arg(start)
            .arg("+")
            .arg(count)
            .arg(&self.consumer_name);
        let result = {
            let mut conn = self.get_connection().await?;
            conn.cmd(&cmd).await
        };
        let result = match result {
            Ok(result) => result,
            // A consumer group that does not exist has no PEL.
            Err(StreamsQueueError::RedisError(e)) if e.contains("NOGROUP") => {
                return Ok(Vec::new());
            }
            Err(e) => return Err(e),
        };
        // Each row is [id, consumer, idle ms, deliveries].
        let rows: Vec<Vec<redis::Value>> = redis::from_redis_value_ref(&result)?;
        Ok(rows
            .iter()
            .filter_map(|row| redis::from_redis_value_ref::<String>(row.first()?).ok())
            .collect())
    }

    /// Hand one delivery of this consumer back to the group unstarted: copy
    /// it to a fresh stream entry and ACK this one, in one step. Returns
    /// false, changing nothing, unless the entry is all of:
    ///
    /// - still pending for THIS consumer. One that sat past the orphan idle
    ///   may have been reclaimed, and started, by another consumer; the ACK
    ///   is group-wide, so handing it back here would take the entry from
    ///   that consumer and run the copy beside it.
    /// - delivered once and never started (no `record_attempt` counter). A
    ///   redelivery, or a delivery some worker started, may be what stopped
    ///   that worker: it stays pending for the orphan reclaim, which keeps
    ///   it a pending-list read (`RedisQueueLease::reclaimed`) and keeps its
    ///   counted starts. A fresh copy would arrive as a first delivery.
    ///
    /// The copy keeps the entry's carried `prior_deliveries`, so the
    /// handover neither spends an attempt nor returns one.
    async fn hand_back_unstarted_entry(&self, msg_id: &str) -> Result<bool, StreamsQueueError> {
        let mut conn = self.get_connection().await?;
        let mut invocation = HAND_BACK_UNSTARTED_SCRIPT.prepare_invoke();
        invocation
            .key(&self.stream_name)
            .key(self.attempts_key(msg_id))
            .arg(&self.consumer_group)
            .arg(&self.consumer_name)
            .arg(msg_id)
            .arg(STREAM_MAXLEN)
            .arg("worker shut down before starting the delivery")
            .arg(chrono::Utc::now().timestamp())
            .arg(STREAM_HARD_MAXLEN);
        let value = conn.invoke_script(&invocation).await?;
        Ok(redis::from_redis_value_ref::<i64>(&value)? == 1)
    }

    /// On graceful shutdown: hand this consumer's own pending retries to any
    /// consumer of the group, instead of leaving them to wait out the orphan
    /// idle of a consumer that is gone. `msg_ids` are deliveries the caller
    /// started, saw fail with an ordinary worker error and has not started
    /// again: only the caller knows that, since a retry sits in the same
    /// pending list as a delivery reclaimed from a stopped worker, which
    /// must stay there (see `hand_back_unstarted_entry`).
    ///
    /// Each goes back as a fresh entry that carries its counted starts (see
    /// `hand_back_retry_entry`). Returns how many were handed back. Only for
    /// a handle that claims nothing more; deliveries its leases still hold
    /// (`in_flight`) stay where they are.
    pub async fn hand_back_retries(&self, msg_ids: &[String]) -> Result<usize, StreamsQueueError> {
        if msg_ids.is_empty() {
            return Ok(0);
        }
        let _refill = self.refill_lock.lock().await;
        // A buffered copy of an entry handed back must not be handed out.
        self.prefetched
            .lock()
            .await
            .retain(|message| !msg_ids.contains(&message.msg_id));
        let in_flight = self.in_flight.lock().await.clone();
        let mut released = 0;
        for msg_id in msg_ids {
            if !in_flight.contains(msg_id) && self.hand_back_retry_entry(msg_id).await? {
                released += 1;
            }
        }
        Ok(released)
    }

    /// Hand one started delivery of this consumer back to the group: copy
    /// it to a fresh stream entry and ACK this one, in one step. Returns
    /// false, changing nothing, unless the entry is both:
    ///
    /// - still pending for THIS consumer (as in `hand_back_unstarted_entry`:
    ///   another consumer may have reclaimed and started it);
    /// - counted as started at least once (`record_attempt`). The caller
    ///   says it started the delivery, so a missing counter means the two
    ///   disagree, and the entry stays for the orphan reclaim.
    ///
    /// The copy carries the entry's starts plus its own carried count as
    /// `prior_deliveries`, the way a counted infrastructure requeue does
    /// (see [`PRESERVE_DELIVERY_COUNT_TOKEN`]): its next start is counted
    /// exactly as this entry's next start would have been, so the handover
    /// neither spends an attempt nor returns one. It arrives as a fresh read
    /// marked redelivered (`original_id`), not as a pending-list reclaim.
    async fn hand_back_retry_entry(&self, msg_id: &str) -> Result<bool, StreamsQueueError> {
        let mut conn = self.get_connection().await?;
        let mut invocation = HAND_BACK_RETRY_SCRIPT.prepare_invoke();
        invocation
            .key(&self.stream_name)
            .key(self.attempts_key(msg_id))
            .arg(&self.consumer_group)
            .arg(&self.consumer_name)
            .arg(msg_id)
            .arg(STREAM_MAXLEN)
            .arg("worker shut down before retrying the delivery")
            .arg(chrono::Utc::now().timestamp())
            .arg(STREAM_HARD_MAXLEN);
        let value = conn.invoke_script(&invocation).await?;
        Ok(redis::from_redis_value_ref::<i64>(&value)? == 1)
    }

    /// At the very end of a shutdown: hand the deliveries `msg_ids`, which
    /// this consumer was still running when its drain timed out, to any
    /// consumer of the group once `not_before` has passed, instead of
    /// leaving them to wait out the orphan idle of a consumer that is gone.
    ///
    /// The caller must be certain that its process, with whatever still
    /// executes those deliveries in it, ends within `not_before` of this
    /// call: until then a copy must not run beside it (see
    /// `hand_back_interrupted_entry`). Returns how many were handed back,
    /// counting again any that an earlier call already had. Only for a
    /// handle that claims nothing more.
    pub async fn hand_back_interrupted(
        &self,
        msg_ids: &[String],
        not_before: Duration,
    ) -> Result<usize, StreamsQueueError> {
        if msg_ids.is_empty() {
            return Ok(0);
        }
        let _refill = self.refill_lock.lock().await;
        self.prefetched
            .lock()
            .await
            .retain(|message| !msg_ids.contains(&message.msg_id));
        let mut released = 0;
        for msg_id in msg_ids {
            if self.hand_back_interrupted_entry(msg_id, not_before).await? {
                released += 1;
            }
        }
        Ok(released)
    }

    /// Hand one delivery this consumer started and never settled back to
    /// the group, deliverable only once `not_before` has passed. Returns
    /// false, changing nothing, unless the entry is both still pending for
    /// THIS consumer and counted as started (as in `hand_back_retry_entry`).
    ///
    /// The entry itself stays this consumer's pending entry. This only
    /// records, under keys of their own, when it may be taken over and what
    /// identifies it then: its group, owner and delivery count.
    /// `PROMOTE_DELAYED_LUA`, run by any claimer of the queue, moves the
    /// entry into that claimer's pending list once the time has come and
    /// the entry is still as recorded: the orphan reclaim, done early. So
    /// nothing is lost if no worker ever promotes it (a fleet of workers
    /// from before these keys existed): the orphan reclaim takes the entry
    /// after its idle, as before.
    ///
    /// The delay is what keeps the next delivery apart from the one it
    /// takes over from, in place of the orphan idle. Both its start, here,
    /// and its end, in the promotion, are read from the Redis server's
    /// clock, so no worker's clock can shorten it.
    ///
    /// That next delivery is a pending-list read of the same entry, like
    /// any reclaim: it reports `reclaimed` and redelivered, and its start is
    /// counted on the entry's own attempts counter, so nothing is carried.
    ///
    /// Calling this again for the same entry answers true again (and moves
    /// the time out): a caller whose first reply was lost is not told that
    /// nothing was handed back.
    async fn hand_back_interrupted_entry(
        &self,
        msg_id: &str,
        not_before: Duration,
    ) -> Result<bool, StreamsQueueError> {
        let mut conn = self.get_connection().await?;
        let mut invocation = HAND_BACK_INTERRUPTED_SCRIPT.prepare_invoke();
        invocation
            .key(&self.stream_name)
            .key(self.interrupted_key())
            .key(self.interrupted_entries_key())
            .key(self.attempts_key(msg_id))
            .arg(&self.consumer_group)
            .arg(&self.consumer_name)
            .arg(msg_id)
            .arg(duration_ms(not_before));
        let value = conn.invoke_script(&invocation).await?;
        Ok(redis::from_redis_value_ref::<i64>(&value)? == 1)
    }

    /// ACK a single message and copy it into the DLQ. Used both for retry
    /// exhaustion and unrecoverable deserialization failures.
    ///
    /// The DLQ copy and the source XACK run in one Lua script (same pattern
    /// as `requeue_msg_for_infrastructure_retry`) so they are atomic: if the
    /// XACK does not remove exactly one pending entry, the fresh DLQ copy is
    /// rolled back and the script fails. On error the caller must leave the
    /// message pending — a later redelivery re-attempts the move, and the
    /// atomicity guarantees exactly one DLQ copy ever lands.
    ///
    /// The two keys share a hash slot in cluster mode because the DLQ name
    /// is derived as `<stream>:deadletter` from the hash-tagged stream name.
    async fn move_msg_to_dlq(
        &self,
        msg_id: &str,
        payload: &[u8],
        reason: String,
    ) -> Result<(), StreamsQueueError> {
        let mut conn = self.get_connection().await?;
        let mut invocation = MOVE_MSG_TO_DLQ_SCRIPT.prepare_invoke();
        invocation
            .key(&self.stream_name)
            .key(&self.dlq_stream)
            .key(self.attempts_key(msg_id))
            .arg(&self.consumer_group)
            .arg(msg_id)
            .arg(DLQ_MAXLEN)
            .arg(payload)
            .arg(&reason)
            .arg(chrono::Utc::now().timestamp());
        let _: String = conn
            .invoke_script(&invocation)
            .await
            .map(|v| redis::from_redis_value_ref(&v).unwrap_or_default())?;

        Ok(())
    }
}

pub struct RedisQueueLease<T>
where
    T: Send + Sync + Serialize + DeserializeOwned + Clone + 'static,
{
    queue: RedisStreamQueue<T>,
    msg_id: Option<String>,
    payload: Option<Vec<u8>>,
    source: FetchSource,
    redelivered: bool,
    /// Cumulative delivery count carried across opted-in infrastructure
    /// requeues (`prior_deliveries` entry field); 0 when absent.
    prior_deliveries: usize,
    /// When Redis handed the entry to this consumer (see `PrefetchedMessage`).
    delivered_at: tokio::time::Instant,
    claimed_at: chrono::DateTime<chrono::Utc>,
    enqueued_at: Option<chrono::DateTime<chrono::Utc>>,
    queue_wait: Duration,
    /// How long the entry sat in the prefetch buffer before this claim.
    buffered: Duration,
    completed: bool,
}

impl<T> RedisQueueLease<T>
where
    T: Send + Sync + Serialize + DeserializeOwned + Clone + 'static,
{
    pub fn timing(&self) -> super::QueueLeaseTiming {
        super::QueueLeaseTiming {
            claimed_at: self.claimed_at,
            enqueued_at: self.enqueued_at,
            queue_wait: self.queue_wait,
            // A carried count is an earlier delivery too, whatever wrote it.
            redelivered: self.redelivered
                || self.prior_deliveries > 0
                || matches!(self.source, FetchSource::Pending),
            buffered: Some(self.buffered),
        }
    }

    /// Whether this delivery was read from the consumer's pending list: a
    /// delivery that never settled, reclaimed from a stopped worker or left
    /// pending by a failed attempt.
    pub fn reclaimed(&self) -> bool {
        matches!(self.source, FetchSource::Pending)
    }

    /// Deliveries carried across counted infrastructure retries (see
    /// [`PRESERVE_DELIVERY_COUNT_TOKEN`]).
    pub fn prior_attempts(&self) -> usize {
        self.prior_deliveries
    }

    /// Keepalive handle for this delivery, used to refresh its PEL idle
    /// clock while `process` runs (see [`RedisLeaseKeepalive`]). Returns
    /// `None` once the lease has been consumed.
    pub fn keepalive(&self) -> Option<RedisLeaseKeepalive<T>> {
        let msg_id = self.msg_id.clone()?;
        Some(RedisLeaseKeepalive {
            queue: self.queue.clone_for_lease(),
            msg_id,
            delivered_at: self.delivered_at,
        })
    }

    /// On shutdown, give up this delivery without starting it. A first
    /// delivery this consumer still owns goes back to the group for another
    /// worker at once (true). Any other stays pending for the orphan
    /// reclaim, as a dropped lease does (false): see
    /// `RedisStreamQueue::hand_back_unstarted_entry`.
    pub async fn hand_back_unstarted(mut self) -> Result<bool, StreamsQueueError> {
        let msg_id = self
            .msg_id
            .as_ref()
            .cloned()
            .expect("redis queue lease already completed");
        let handed_back = match self.source {
            FetchSource::Fresh => self.queue.hand_back_unstarted_entry(&msg_id).await,
            FetchSource::Pending => Ok(false),
        };
        self.queue.in_flight.lock().await.remove(&msg_id);
        self.msg_id.take();
        self.completed = true;
        handed_back
    }

    pub async fn process<F, Fut, R>(
        mut self,
        worker: F,
    ) -> Result<Option<R>, Box<dyn Error + Send + Sync>>
    where
        F: FnOnce(T) -> Fut + Send,
        Fut: Future<Output = Result<R, Box<dyn Error + Send + Sync>>> + Send,
        R: Send + Sync,
    {
        // Leave the message id on the lease until processing and in-flight
        // cleanup have both completed. Cancellation then runs `Drop`, which
        // clears the local marker and leaves the stream entry pending for a
        // later redelivery.
        let msg_id = self
            .msg_id
            .as_ref()
            .cloned()
            .expect("redis queue lease already completed");
        let payload = self
            .payload
            .take()
            .expect("redis queue lease already completed");
        let result = self
            .queue
            .process_one(
                msg_id.clone(),
                payload,
                self.source,
                self.prior_deliveries,
                worker,
            )
            .await;
        self.queue.in_flight.lock().await.remove(&msg_id);
        if result.is_err() {
            // A failed delivery may still be in our PEL. Mark it only now: a
            // refill that ran while the id was in flight would have skipped
            // the entry and cleared the flag `process_one` set.
            self.queue.mark_own_pending_dirty();
        }
        self.msg_id.take();
        self.completed = true;
        result
    }
}

impl<T> Drop for RedisQueueLease<T>
where
    T: Send + Sync + Serialize + DeserializeOwned + Clone + 'static,
{
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let Some(msg_id) = self.msg_id.take() else {
            return;
        };
        // Leaving a claimed entry un-ACKed means our PEL now holds an entry
        // ready for redelivery; wake the next refill's pending check. The
        // flag is set once the in-flight marker is gone: a refill in between
        // would skip the entry as live and clear the flag.
        match self.queue.in_flight.try_lock() {
            Ok(mut in_flight) => {
                in_flight.remove(&msg_id);
                drop(in_flight);
                self.queue.mark_own_pending_dirty();
            }
            Err(_) => {
                let in_flight = Arc::clone(&self.queue.in_flight);
                let own_pending_dirty = Arc::clone(&self.queue.own_pending_dirty);
                let queue = self.queue.stream_name.clone();
                let message_id = msg_id.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        in_flight.lock().await.remove(&message_id);
                        own_pending_dirty.store(true, Ordering::Release);
                        tracing::warn!(
                            queue = queue,
                            message_id = message_id,
                            "Dropped Redis queue lease before completion; removed in-flight marker asynchronously"
                        );
                    });
                    return;
                }
                tracing::warn!(
                    queue = self.queue.stream_name,
                    message_id = msg_id,
                    "Dropped Redis queue lease before completion; message remains pending for redelivery"
                );
            }
        }
    }
}

/// Detachable keepalive handle for a claimed-but-not-yet-ACKed stream entry.
///
/// Obtained from [`RedisQueueLease::keepalive`] before the lease is consumed
/// by `process`, and typically moved into a periodic task that calls
/// [`touch`](Self::touch) while the worker executes. Holding this handle does
/// NOT extend the lease's lifecycle — it only refreshes the PEL idle clock —
/// so a keepalive whose entry has been ACKed, trimmed or reclaimed by another
/// consumer observes that outcome and should stop touching.
///
/// The handle uses the queue's control connection (`cached_conn`), while
/// concurrent blocking `XREADGROUP BLOCK` reads run on a separate
/// `blocking_read_conn`, so touches do not wait behind a parked claimer.
pub struct RedisLeaseKeepalive<T> {
    queue: RedisStreamQueue<T>,
    msg_id: String,
    delivered_at: tokio::time::Instant,
}

impl<T> RedisLeaseKeepalive<T> {
    /// Stream entry id this handle refreshes. Useful for logging.
    pub fn msg_id(&self) -> &str {
        &self.msg_id
    }

    /// When Redis handed the entry to this consumer: its PEL idle clock has
    /// run since then until the first touch.
    pub fn delivered_at(&self) -> tokio::time::Instant {
        self.delivered_at
    }

    /// Reset the entry's PEL idle clock for the owning consumer. See
    /// [`RedisStreamQueue::touch_pending_entry`] for exact semantics.
    pub async fn touch(&self) -> Result<PendingTouch, StreamsQueueError> {
        self.queue.touch_pending_entry(&self.msg_id).await
    }
}

#[async_trait::async_trait]
impl<T: Send + Sync + Serialize + DeserializeOwned + Clone + 'static> QueueProcessor<T>
    for RedisStreamQueue<T>
{
    /// Non-blocking processor used by polling-based worker loops (e.g.
    /// `hot_worker/server.rs`, which sequentially polls multiple queues
    /// and uses its own idle-backoff sleep). Returns `Ok(None)` immediately
    /// when no message is available rather than parking inside Redis. Use
    /// `process_blocking` for `tokio::select!`-based loops.
    async fn dequeue_and_work<F, Fut, R>(
        &self,
        worker: F,
    ) -> Result<Option<R>, Box<dyn Error + Send + Sync>>
    where
        F: FnOnce(T) -> Fut + Send,
        Fut: Future<Output = Result<R, Box<dyn Error + Send + Sync>>> + Send,
        R: Send + Sync,
    {
        self.process_inner(worker, 0).await
    }
}

/// Parse a single stream message from XREADGROUP result.
/// Returns the first (msg_id, payload) found, if any.
fn parse_stream_message(result: &redis::Value) -> Option<(String, Vec<u8>)> {
    parse_stream_messages(result)
        .into_iter()
        .next()
        .map(|(msg_id, payload, _, _)| (msg_id, payload))
}

/// Parse all messages from an XREADGROUP result.
///
/// Shape: `[[stream-name, [[id, [field, value, ...]], ...]]]` or nil.
/// We extract every `(id, payload, redelivered, prior_deliveries)` tuple, in
/// order (see [`parse_stream_entry`]).
fn parse_stream_messages(result: &redis::Value) -> Vec<(String, Vec<u8>, bool, usize)> {
    if matches!(result, redis::Value::Nil) {
        return Vec::new();
    }

    let streams: Vec<redis::Value> = match redis::from_redis_value_ref(result) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };

    let mut out = Vec::new();
    for stream in streams {
        let stream_data: Vec<redis::Value> = match redis::from_redis_value_ref(&stream) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if stream_data.len() < 2 {
            continue;
        }
        let messages: Vec<redis::Value> = match redis::from_redis_value_ref(&stream_data[1]) {
            Ok(v) => v,
            Err(_) => continue,
        };
        out.extend(messages.iter().filter_map(parse_stream_entry));
    }
    out
}

/// Parse one stream entry, `[id, [field, value, ...]]`, as
/// `(id, payload, redelivered, prior_deliveries)`. Entries without a
/// `payload` field are skipped — the consumer group still has them in its
/// PEL until ACKed. A missing or malformed `prior_deliveries` field reads as
/// 0, so entries written before the field existed (and opted-out requeues)
/// are unaffected.
fn parse_stream_entry(msg_val: &redis::Value) -> Option<(String, Vec<u8>, bool, usize)> {
    let msg: Vec<redis::Value> = redis::from_redis_value_ref(msg_val).ok()?;
    if msg.len() < 2 {
        return None;
    }
    let msg_id: String = redis::from_redis_value_ref(&msg[0]).ok()?;
    let fields: Vec<redis::Value> = redis::from_redis_value_ref(&msg[1]).ok()?;
    let mut payload: Option<Vec<u8>> = None;
    let mut redelivered = false;
    let mut prior_deliveries = 0usize;
    let mut i = 0;
    while i + 1 < fields.len() {
        let name: String = redis::from_redis_value_ref(&fields[i]).unwrap_or_default();
        if name == "payload" {
            if let Ok(p) = redis::from_redis_value_ref::<Vec<u8>>(&fields[i + 1]) {
                payload = Some(p);
            }
        } else if name == "original_id" {
            let original_id: String =
                redis::from_redis_value_ref(&fields[i + 1]).unwrap_or_default();
            redelivered = !original_id.is_empty();
        } else if name == "prior_deliveries" {
            let raw: String = redis::from_redis_value_ref(&fields[i + 1]).unwrap_or_default();
            prior_deliveries = raw.parse().unwrap_or(0);
        }
        i += 2;
    }
    Some((msg_id, payload?, redelivered, prior_deliveries))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    /// Open a Redis client, returning None when no local Redis is reachable.
    /// Lets tests skip cleanly in environments without Redis (CI without the
    /// service, sandboxed builds) instead of failing.
    async fn try_client() -> Option<redis::Client> {
        // CI points REDIS_URL at its Redis service; locally it can select a
        // logical database on a shared server.
        let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1/".to_string());
        let client = redis::Client::open(url).ok()?;
        // Fail fast if Redis isn't actually running.
        client.get_multiplexed_async_connection().await.ok()?;
        Some(client)
    }

    async fn cleanup(client: &redis::Client, queue_name: &str) {
        if let Ok(mut conn) = client.get_multiplexed_async_connection().await {
            let stream_key = format!("{{{}}}", queue_name);
            let _: redis::RedisResult<()> = redis::cmd("DEL")
                .arg(&stream_key)
                .arg(format!("{}:deadletter", stream_key))
                .arg(format!("{}:delayed", stream_key))
                .arg(format!("{}:delayed:entries", stream_key))
                .arg(format!("{}:interrupted", stream_key))
                .arg(format!("{}:interrupted:entries", stream_key))
                .query_async(&mut conn)
                .await;
        }
    }

    /// Fields of the newest entry in `stream` as (name, value) pairs, with
    /// values lossily decoded to strings (binary payloads decode to ""; the
    /// callers only inspect metadata fields such as `prior_deliveries`).
    async fn latest_entry_fields(client: &redis::Client, stream: &str) -> Vec<(String, String)> {
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let result: redis::Value = redis::cmd("XREVRANGE")
            .arg(stream)
            .arg("+")
            .arg("-")
            .arg("COUNT")
            .arg(1)
            .query_async(&mut conn)
            .await
            .expect("XREVRANGE should succeed");
        let entries: Vec<redis::Value> = redis::from_redis_value_ref(&result).unwrap_or_default();
        let Some(first) = entries.first() else {
            return Vec::new();
        };
        let entry: Vec<redis::Value> = redis::from_redis_value_ref(first).unwrap_or_default();
        if entry.len() < 2 {
            return Vec::new();
        }
        let fields: Vec<redis::Value> = redis::from_redis_value_ref(&entry[1]).unwrap_or_default();
        let mut out = Vec::new();
        let mut i = 0;
        while i + 1 < fields.len() {
            let name: String = redis::from_redis_value_ref(&fields[i]).unwrap_or_default();
            let value: String = redis::from_redis_value_ref(&fields[i + 1]).unwrap_or_default();
            out.push((name, value));
            i += 2;
        }
        out
    }

    #[test]
    fn parser_marks_infrastructure_requeues_as_redelivered() {
        let bulk = |value: &str| redis::Value::BulkString(value.as_bytes().to_vec());
        let result = redis::Value::Array(vec![redis::Value::Array(vec![
            bulk("{test-stream}"),
            redis::Value::Array(vec![redis::Value::Array(vec![
                bulk("1712345678901-0"),
                redis::Value::Array(vec![
                    bulk("payload"),
                    redis::Value::BulkString(vec![1, 2, 3]),
                    bulk("original_id"),
                    bulk("1712345678000-0"),
                ]),
            ])]),
        ])]);

        let messages = parse_stream_messages(&result);
        assert_eq!(
            messages,
            vec![("1712345678901-0".to_string(), vec![1, 2, 3], true, 0)]
        );
    }

    #[test]
    fn parser_reads_carried_prior_deliveries_and_defaults_to_zero() {
        let bulk = |value: &str| redis::Value::BulkString(value.as_bytes().to_vec());
        let entry = |id: &str, fields: Vec<redis::Value>| {
            redis::Value::Array(vec![bulk(id), redis::Value::Array(fields)])
        };
        let result = redis::Value::Array(vec![redis::Value::Array(vec![
            bulk("{test-stream}"),
            redis::Value::Array(vec![
                // Opted-in requeue: carried count is parsed.
                entry(
                    "1712345678901-0",
                    vec![
                        bulk("payload"),
                        redis::Value::BulkString(vec![1]),
                        bulk("original_id"),
                        bulk("1712345678000-0"),
                        bulk("prior_deliveries"),
                        bulk("2"),
                    ],
                ),
                // Pre-existing entry without the field: reads as 0.
                entry(
                    "1712345678902-0",
                    vec![bulk("payload"), redis::Value::BulkString(vec![2])],
                ),
                // Malformed field value must degrade to 0, never error.
                entry(
                    "1712345678903-0",
                    vec![
                        bulk("payload"),
                        redis::Value::BulkString(vec![3]),
                        bulk("prior_deliveries"),
                        bulk("not-a-number"),
                    ],
                ),
            ]),
        ])]);

        let messages = parse_stream_messages(&result);
        assert_eq!(
            messages,
            vec![
                ("1712345678901-0".to_string(), vec![1], true, 2),
                ("1712345678902-0".to_string(), vec![2], false, 0),
                ("1712345678903-0".to_string(), vec![3], false, 0),
            ]
        );
    }

    #[test]
    fn dlq_gate_counts_deliveries_carried_across_infra_requeues() {
        // Plain deliveries: budget is consumed only past MAX_PROCESSING_RETRIES.
        assert!(!exceeded_processing_retries(1, 0));
        assert!(!exceeded_processing_retries(MAX_PROCESSING_RETRIES, 0));
        assert!(exceeded_processing_retries(MAX_PROCESSING_RETRIES + 1, 0));

        // Carried counts make fresh requeued entries (delivery_count == 1)
        // reach the gate: this is exactly the reset the opt-in closes.
        assert!(!exceeded_processing_retries(1, MAX_PROCESSING_RETRIES - 1));
        assert!(exceeded_processing_retries(1, MAX_PROCESSING_RETRIES));

        // Saturating arithmetic: absurd values must gate, not overflow.
        assert!(exceeded_processing_retries(usize::MAX, usize::MAX));
    }

    #[test]
    fn preserve_delivery_count_token_is_matched_in_reasons() {
        assert!(infrastructure_requeue_preserves_delivery_count(&format!(
            "[event-setup-timeout] Timed out after 30s {}",
            PRESERVE_DELIVERY_COUNT_TOKEN
        )));
        // Opt-out default: ordinary infrastructure reasons never carry.
        assert!(!infrastructure_requeue_preserves_delivery_count(
            "task running-redelivery deferred while the task executes"
        ));
    }

    #[test]
    fn stream_ack_requires_exactly_one_pending_entry() {
        assert!(require_single_stream_ack(&redis::Value::Int(1), "1-0").is_ok());

        for acked in [0, 2] {
            let err = require_single_stream_ack(&redis::Value::Int(acked), "1-0")
                .expect_err("an ACK count other than one must not report success");
            assert!(
                err.to_string()
                    .contains(&format!("affected {} entries", acked))
            );
        }
    }

    #[test]
    fn stream_ack_rejects_malformed_redis_response() {
        let err =
            require_single_stream_ack(&redis::Value::BulkString(b"not-an-integer".to_vec()), "1-0")
                .expect_err("a malformed ACK response must not report success");

        assert!(matches!(err, StreamsQueueError::RedisError(_)));
    }

    /// The DLQ move must be atomic: one successful call ACKs the pending
    /// entry and lands exactly one DLQ copy; a re-attempt for an entry that
    /// is no longer pending must fail AND roll back its fresh DLQ copy, so
    /// retries can never produce duplicates.
    #[tokio::test]
    async fn move_to_dlq_acks_and_copies_exactly_once() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_dlq_atomic_{}", Uuid::new_v4());
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());

        queue.enqueue("doomed".to_string()).await.unwrap();
        let lease = queue.claim_blocking().await.unwrap().unwrap();
        let msg_id = lease.msg_id.clone().unwrap();
        let payload = lease.payload.clone().unwrap();

        queue
            .move_msg_to_dlq(&msg_id, &payload, "test reason".to_string())
            .await
            .expect("DLQ move of a pending entry should succeed");

        assert_eq!(queue.pending_len().await.unwrap(), 0);

        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let dlq_len: i64 = redis::cmd("XLEN")
            .arg(&queue.dlq_stream)
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(dlq_len, 1);

        // Second attempt: entry is no longer pending, so XACK returns 0 and
        // the script must delete its fresh copy and surface an error.
        let err = queue
            .move_msg_to_dlq(&msg_id, &payload, "test reason".to_string())
            .await
            .expect_err("DLQ move of an already-acked entry must fail");
        assert!(matches!(err, StreamsQueueError::RedisError(_)));

        let dlq_len: i64 = redis::cmd("XLEN")
            .arg(&queue.dlq_stream)
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            dlq_len, 1,
            "failed DLQ move must roll back its fresh DLQ copy"
        );

        // The single DLQ record references the original entry.
        let entries: redis::Value = redis::cmd("XRANGE")
            .arg(&queue.dlq_stream)
            .arg("-")
            .arg("+")
            .query_async(&mut conn)
            .await
            .unwrap();
        assert!(
            format!("{:?}", entries).contains(&msg_id),
            "DLQ entry should record the original message id"
        );

        drop(lease);
        cleanup(&client, &queue_name).await;
    }

    /// A cached connection marked broken by a failed command must be
    /// replaced on the next `get_connection` call instead of being reused
    /// forever (redis 1.x `MultiplexedConnection` never reconnects itself).
    #[tokio::test]
    async fn broken_cached_connection_is_replaced_on_next_get() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_evict_{}", Uuid::new_v4());
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());

        {
            let conn = queue.get_connection().await.unwrap();
            conn.mark_broken();
        }

        let mut conn = queue.get_connection().await.unwrap();
        assert!(
            !conn.is_broken(),
            "evicted connection must be replaced fresh"
        );
        let pong = conn.cmd(&redis::cmd("PING")).await.unwrap();
        assert_eq!(pong, redis::Value::SimpleString("PONG".to_string()));
    }

    /// Per-command server failures (error replies, e.g. a failed DLQ-move
    /// script) must NOT evict the connection — only connection-level
    /// failures may.
    #[tokio::test]
    async fn server_error_reply_does_not_mark_connection_broken() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_srverr_{}", Uuid::new_v4());
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());

        let mut conn = queue.get_connection().await.unwrap();
        conn.cmd(
            &redis::cmd("EVAL")
                .arg("return redis.error_reply('boom')")
                .arg(0)
                .clone(),
        )
        .await
        .expect_err("script error reply must surface as Err");
        assert!(
            !conn.is_broken(),
            "a server error reply must not evict the connection"
        );
    }

    /// A connection killed out from under us (stand-in for a silent LB
    /// drop) must be marked broken by the next failing command so
    /// `get_connection` evicts it.
    #[tokio::test]
    async fn killed_connection_is_marked_broken_by_next_command() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_killed_{}", Uuid::new_v4());
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());

        let mut conn = queue.get_connection().await.unwrap();
        let client_id: i64 =
            redis::from_redis_value_ref(&conn.cmd(redis::cmd("CLIENT").arg("ID")).await.unwrap())
                .unwrap();

        let mut admin = client.get_multiplexed_async_connection().await.unwrap();
        let killed: i64 = redis::cmd("CLIENT")
            .arg("KILL")
            .arg("ID")
            .arg(client_id)
            .query_async(&mut admin)
            .await
            .unwrap();
        assert_eq!(killed, 1);

        conn.cmd(&redis::cmd("PING"))
            .await
            .expect_err("command on a killed connection must fail");
        assert!(
            conn.is_broken(),
            "a connection-level failure must mark the cached connection broken"
        );
        drop(conn);

        // The next get_connection call replaces it with a working one.
        let mut conn = queue.get_connection().await.unwrap();
        assert!(!conn.is_broken());
        conn.cmd(&redis::cmd("PING")).await.unwrap();
    }

    #[tokio::test]
    async fn dropped_redis_lease_clears_in_flight_when_lock_is_busy() {
        let client = redis::Client::open("redis://127.0.0.1/").unwrap();
        let queue_name = format!("test_stream_drop_busy_{}", Uuid::new_v4());
        let queue = RedisStreamQueue::<i64>::new(client, queue_name);
        let msg_id = "1-0".to_string();
        queue.in_flight.lock().await.insert(msg_id.clone());

        let guard = queue.in_flight.lock().await;
        let lease = RedisQueueLease {
            queue: queue.clone_for_lease(),
            msg_id: Some(msg_id.clone()),
            payload: Some(Vec::new()),
            source: FetchSource::Fresh,
            redelivered: false,
            prior_deliveries: 0,
            delivered_at: tokio::time::Instant::now(),
            claimed_at: chrono::Utc::now(),
            enqueued_at: None,
            queue_wait: Duration::ZERO,
            buffered: Duration::ZERO,
            completed: false,
        };

        drop(lease);
        assert!(guard.contains(&msg_id));
        drop(guard);

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if !queue.in_flight.lock().await.contains(&msg_id) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dropped lease should clear in-flight marker");
    }

    #[tokio::test]
    async fn cancelling_redis_lease_processing_clears_in_flight_marker() {
        // This exercises cancellation after the lease has entered the worker.
        // The only Redis command before the worker returns counts the start.
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_cancel_{}", Uuid::new_v4());
        let queue = RedisStreamQueue::<i64>::new(client.clone(), queue_name);
        let msg_id = "1-0".to_string();
        queue.in_flight.lock().await.insert(msg_id.clone());
        let lease = RedisQueueLease {
            queue: queue.clone_for_lease(),
            msg_id: Some(msg_id.clone()),
            payload: Some(serialize(&7_i64, queue.serialization).unwrap()),
            source: FetchSource::Fresh,
            redelivered: false,
            prior_deliveries: 0,
            delivered_at: tokio::time::Instant::now(),
            claimed_at: chrono::Utc::now(),
            enqueued_at: None,
            queue_wait: Duration::ZERO,
            buffered: Duration::ZERO,
            completed: false,
        };
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();

        let processing = tokio::spawn(async move {
            lease
                .process(|_| async move {
                    let _ = started_tx.send(());
                    std::future::pending::<Result<(), Box<dyn Error + Send + Sync>>>().await
                })
                .await
        });
        started_rx.await.unwrap();
        processing.abort();
        let _ = processing.await;

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if !queue.in_flight.lock().await.contains(&msg_id) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancelled lease should clear its in-flight marker");
        admin_cmd(&client, redis::cmd("DEL").arg(queue.attempts_key(&msg_id))).await;
    }

    #[tokio::test]
    async fn test_stream_queue_basic() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_{}", Uuid::new_v4());
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());

        queue.enqueue("hello".to_string()).await.unwrap();
        queue.enqueue("world".to_string()).await.unwrap();

        let item1 = queue.dequeue().await.unwrap();
        assert_eq!(item1, Some("hello".to_string()));

        let item2 = queue.dequeue().await.unwrap();
        assert_eq!(item2, Some("world".to_string()));

        cleanup(&client, &queue_name).await;
    }

    #[tokio::test]
    async fn enqueue_does_not_create_consumer_group() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_producer_only_{}", Uuid::new_v4());
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());

        queue.enqueue("hello".to_string()).await.unwrap();

        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let groups: redis::Value = redis::cmd("XINFO")
            .arg("GROUPS")
            .arg(format!("{{{}}}", queue_name))
            .query_async(&mut conn)
            .await
            .unwrap();
        let groups: Vec<redis::Value> = redis::from_redis_value_ref(&groups).unwrap_or_default();
        assert!(
            groups.is_empty(),
            "producer XADD must not create a consumer group"
        );

        cleanup(&client, &queue_name).await;
    }

    #[tokio::test]
    async fn in_flight_pending_entry_parks_refill_loop() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_inflight_park_{}", Uuid::new_v4());
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());
        queue.enqueue("slow".to_string()).await.unwrap();
        let lease = queue.claim_blocking().await.unwrap().unwrap();

        let refills_before = queue.drain_stats.refill_calls.load(Ordering::Relaxed);
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(220) {
            assert!(queue.claim_blocking().await.unwrap().is_none());
        }
        let refills = queue
            .drain_stats
            .refill_calls
            .load(Ordering::Relaxed)
            .saturating_sub(refills_before);
        assert!(
            refills <= 6,
            "in-flight PEL polling should park; observed {refills} refills in 220ms"
        );

        drop(lease);
        cleanup(&client, &queue_name).await;
    }

    /// Phase 3d: batched XREADGROUP feeds a per-instance buffer; multiple
    /// `dequeue_and_work` calls drain it before another Redis round-trip.
    #[tokio::test]
    async fn test_dequeue_and_work_batches_across_calls() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_batch_{}", Uuid::new_v4());
        let queue = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());

        for i in 0..5 {
            queue.enqueue(i).await.unwrap();
        }

        let processed = Arc::new(AtomicUsize::new(0));
        for _ in 0..5 {
            let p = processed.clone();
            let res = queue
                .dequeue_and_work(|item: i64| async move {
                    let _ = item;
                    p.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, Box<dyn Error + Send + Sync>>(())
                })
                .await
                .unwrap();
            assert!(res.is_some(), "expected each call to process one item");
        }
        assert_eq!(processed.load(Ordering::SeqCst), 5);

        // Once drained, the new-message read must return Ok(None) without
        // blocking (dequeue_and_work uses BLOCK=0).
        let res: Option<()> = queue
            .dequeue_and_work(|_: i64| async move { Ok::<_, Box<dyn Error + Send + Sync>>(()) })
            .await
            .unwrap();
        assert!(res.is_none());

        cleanup(&client, &queue_name).await;
    }

    #[tokio::test]
    async fn test_in_flight_pending_does_not_starve_fresh_claims() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_inflight_pending_fresh_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let queue = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
            .with_read_batch_size(1);

        queue.enqueue(1).await.unwrap();
        let first_lease = queue
            .claim_now()
            .await
            .unwrap()
            .expect("first message should be claimed");
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            1,
            "first lease should be pending while it remains in-flight"
        );

        queue.enqueue(2).await.unwrap();
        let second_lease = queue
            .claim_now()
            .await
            .unwrap()
            .expect("fresh message should be claimed despite in-flight pending entry");
        let got = second_lease
            .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
            .await
            .unwrap();
        assert_eq!(got, Some(2));

        drop(first_lease);
        cleanup(&client, &queue_name).await;
    }

    /// Regression test for the PEL refill race: when many `process_blocking`
    /// futures share the same `Arc<RedisStreamQueue>` and the consumer's
    /// PEL is non-empty (e.g. just after a worker restart that reclaimed
    /// orphaned entries via XAUTOCLAIM), each entry must be processed
    /// **exactly once** rather than once per concurrent caller.
    ///
    /// Pre-fix bug: each concurrent caller saw the prefetch buffer empty,
    /// raced into `refill_prefetch`, each issued `XREADGROUP ... 0`
    /// against the *same* consumer, each got back the same N PEL entries
    /// (no XACKs had happened yet), each `extend`ed them into the shared
    /// buffer, and the workers then executed every PEL entry N times.
    /// Manifested in dev as the same `task_id` being processed 18+ times
    /// with parallel container starts racing on the same data-volume
    /// bind-mount path.
    #[tokio::test]
    async fn test_concurrent_process_blocking_doesnt_duplicate_pel_entries() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        use tokio::sync::Mutex as TokioMutex;

        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_pel_refill_race_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let consumer = format!("worker-shared-{}", Uuid::new_v4());

        // Prime the PEL: enqueue N items, then deliver them all (without
        // ACKing) to a single consumer name. This mirrors the post-startup
        // state in `hot_task_worker` after `recover_orphaned_items()` has
        // claimed entries from a dead sibling consumer into the new
        // worker's PEL.
        let primer = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
            .with_consumer_name(consumer.clone());
        primer.ensure_consumer_group().await.unwrap();
        const N: i64 = 6;
        for i in 0..N {
            primer.enqueue(i).await.unwrap();
        }
        let delivered =
            xreadgroup_drain(&client, &stream_key, DEFAULT_CONSUMER_GROUP, &consumer).await;
        assert_eq!(delivered as i64, N, "all entries must be delivered to PEL");
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await as i64,
            N,
            "all entries should be in PEL before we start the workers"
        );

        // Now spin up M concurrent process_blocking workers against a
        // freshly-built handle that shares the same consumer name (so
        // `XREADGROUP 0` reads from the primed PEL). Each handler sleeps
        // briefly so multiple workers are guaranteed to be in
        // `refill_prefetch` simultaneously, maximizing the race window.
        let queue = Arc::new(
            RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
                .with_consumer_name(consumer.clone()),
        );

        let seen: Arc<TokioMutex<Vec<i64>>> = Arc::new(TokioMutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        const M: usize = 8;
        let mut handles = Vec::new();
        for _ in 0..M {
            let q = Arc::clone(&queue);
            let seen = Arc::clone(&seen);
            let calls = Arc::clone(&calls);
            handles.push(tokio::spawn(async move {
                loop {
                    let r = tokio::time::timeout(
                        std::time::Duration::from_millis(500),
                        q.process_blocking(|item: i64| {
                            let seen = Arc::clone(&seen);
                            let calls = Arc::clone(&calls);
                            async move {
                                calls.fetch_add(1, AtomicOrdering::SeqCst);
                                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                seen.lock().await.push(item);
                                Ok::<(), Box<dyn Error + Send + Sync>>(())
                            }
                        }),
                    )
                    .await;
                    match r {
                        Ok(Ok(Some(_))) => continue,
                        _ => break,
                    }
                }
            }));
        }
        for h in handles {
            let _ = h.await;
        }

        let mut got = seen.lock().await.clone();
        got.sort();
        let expected: Vec<i64> = (0..N).collect();
        assert_eq!(
            got, expected,
            "every PEL entry must be processed exactly once across all concurrent workers"
        );
        assert_eq!(
            calls.load(AtomicOrdering::SeqCst) as i64,
            N,
            "handler must be invoked exactly N times — extra invocations indicate the PEL \
             refill race re-delivered entries to multiple workers"
        );
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            0,
            "all entries should be ACKed and out of PEL"
        );

        cleanup(&client, &queue_name).await;
    }

    #[tokio::test]
    async fn test_claim_blocking_processes_and_acks_message() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_claim_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let queue = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
            .with_read_batch_size(1);

        queue.enqueue(42).await.unwrap();
        let lease = queue
            .claim_blocking()
            .await
            .unwrap()
            .expect("message should be claimed");
        let got = lease
            .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
            .await
            .unwrap();

        assert_eq!(got, Some(42));
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            0,
            "processed lease should be ACKed"
        );

        cleanup(&client, &queue_name).await;
    }

    /// Helper: `(consumer, idle_ms, delivery_count)` for one PEL entry via
    /// `XPENDING <stream> <group> <id> <id> 1` (extended form).
    async fn xpending_entry(
        client: &redis::Client,
        stream: &str,
        group: &str,
        msg_id: &str,
    ) -> Option<(String, i64, i64)> {
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let val: redis::Value = redis::cmd("XPENDING")
            .arg(stream)
            .arg(group)
            .arg(msg_id)
            .arg(msg_id)
            .arg(1)
            .query_async(&mut conn)
            .await
            .unwrap_or(redis::Value::Nil);
        // Extended shape: [[id, consumer, idle-ms, delivery-count], ...]
        let entries: Vec<redis::Value> = redis::from_redis_value_ref(&val).unwrap_or_default();
        let entry: Vec<redis::Value> = redis::from_redis_value_ref(entries.first()?).ok()?;
        if entry.len() < 4 {
            return None;
        }
        Some((
            redis::from_redis_value_ref(&entry[1]).ok()?,
            redis::from_redis_value_ref(&entry[2]).ok()?,
            redis::from_redis_value_ref(&entry[3]).ok()?,
        ))
    }

    /// The PEL-touch keepalive must reset a live delivery's idle clock
    /// WITHOUT bumping its delivery counter (`JUSTID`), and a post-ACK touch
    /// must be a harmless no-op rather than an error.
    #[tokio::test]
    async fn touch_pending_entry_resets_idle_without_bumping_delivery_count() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_touch_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let queue = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());

        queue.enqueue(7).await.unwrap();
        let lease = queue
            .claim_blocking()
            .await
            .unwrap()
            .expect("message should be claimed");
        let keepalive = lease
            .keepalive()
            .expect("unconsumed lease must expose a keepalive");
        let msg_id = keepalive.msg_id().to_string();

        // Let the un-ACKed delivery accumulate observable idle time.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let (owner, idle_before, count_before) =
            xpending_entry(&client, &stream_key, DEFAULT_CONSUMER_GROUP, &msg_id)
                .await
                .expect("claimed entry must be pending");
        assert_eq!(owner, queue.consumer_name());
        assert!(
            idle_before >= 300,
            "idle should have grown, got {idle_before}"
        );
        assert_eq!(count_before, 1);

        // Touch resets idle toward zero and leaves the delivery counter alone.
        assert_eq!(keepalive.touch().await.unwrap(), PendingTouch::Touched);
        let (owner, idle_after, count_after) =
            xpending_entry(&client, &stream_key, DEFAULT_CONSUMER_GROUP, &msg_id)
                .await
                .expect("touched entry must remain pending");
        assert_eq!(owner, queue.consumer_name());
        assert!(
            idle_after < 300,
            "touch must reset the idle clock, got {idle_after}"
        );
        assert_eq!(
            count_after, 1,
            "JUSTID touch must not bump the delivery counter"
        );

        // ACK through the normal path, then touch again: harmless no-op.
        let got = lease
            .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
            .await
            .unwrap();
        assert_eq!(got, Some(7));
        assert_eq!(
            keepalive.touch().await.unwrap(),
            PendingTouch::Acked,
            "post-ACK touch must be a no-op, not an error"
        );
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            0
        );

        cleanup(&client, &queue_name).await;
    }

    /// A touch must never move ownership: once another consumer holds the
    /// entry (e.g. a sibling janitor's XAUTOCLAIM after a real orphan
    /// verdict), touching from the original claimer is a no-op that leaves
    /// the new owner intact instead of stealing the entry back.
    #[tokio::test]
    async fn touch_pending_entry_does_not_steal_foreign_entries() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_touch_foreign_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let queue = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());

        queue.enqueue(1).await.unwrap();
        let lease = queue
            .claim_blocking()
            .await
            .unwrap()
            .expect("message should be claimed");
        let keepalive = lease
            .keepalive()
            .expect("unconsumed lease must expose a keepalive");
        let msg_id = keepalive.msg_id().to_string();

        // Simulate a sibling janitor reclaiming the delivery.
        let mut admin = client.get_multiplexed_async_connection().await.unwrap();
        let _: redis::Value = redis::cmd("XCLAIM")
            .arg(&stream_key)
            .arg(DEFAULT_CONSUMER_GROUP)
            .arg("sibling-janitor")
            .arg(0)
            .arg(&msg_id)
            .arg("JUSTID")
            .query_async(&mut admin)
            .await
            .unwrap();

        assert_eq!(
            keepalive.touch().await.unwrap(),
            PendingTouch::Reclaimed,
            "touching an entry owned by another consumer must be a no-op"
        );
        let (owner, _idle, _count) =
            xpending_entry(&client, &stream_key, DEFAULT_CONSUMER_GROUP, &msg_id)
                .await
                .expect("entry must remain pending for the reclaimer");
        assert_eq!(
            owner, "sibling-janitor",
            "touch must not steal the entry back from its new owner"
        );

        drop(lease);
        cleanup(&client, &queue_name).await;
    }

    /// Phase 3a: ensure_consumer_group is cached. The second call should
    /// flip no Redis state — hard to observe directly, but at minimum the
    /// in-memory flag should be set after the first call.
    #[tokio::test]
    async fn test_ensure_consumer_group_caches() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_egroup_{}", Uuid::new_v4());
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());

        assert!(
            !queue
                .consumer_group_ensured
                .load(std::sync::atomic::Ordering::Acquire)
        );
        queue.ensure_consumer_group().await.unwrap();
        assert!(
            queue
                .consumer_group_ensured
                .load(std::sync::atomic::Ordering::Acquire)
        );
        // Second call must succeed and remain a no-op.
        queue.ensure_consumer_group().await.unwrap();
        assert!(
            queue
                .consumer_group_ensured
                .load(std::sync::atomic::Ordering::Acquire)
        );

        cleanup(&client, &queue_name).await;
    }

    /// NOGROUP recovery must not self-deadlock: the recovery path
    /// (reset the ensured flag, recreate the group, retry the read once)
    /// re-locks the cached-connection mutex, so it must only run after the
    /// failed read's own guard has been released. Regression test for a
    /// permanent worker hang when an operator wipes the queue (e.g.
    /// `hot queue clear` deletes the stream key and with it the consumer
    /// group) while a live worker keeps its queue handle.
    #[tokio::test]
    async fn nogroup_recovery_does_not_deadlock_read_batch() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_nogroup_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());

        // Establish the group and cache the ensured flag, as a live worker
        // would have before the operator intervenes.
        queue.enqueue("first".to_string()).await.unwrap();
        let lease = queue.claim_blocking().await.unwrap().unwrap();
        lease
            .process(|item| async move { Ok::<String, Box<dyn Error + Send + Sync>>(item) })
            .await
            .unwrap();

        // Operator wipes the queue out from under the worker: deleting the
        // stream key also deletes the consumer group.
        let mut admin = client.get_multiplexed_async_connection().await.unwrap();
        let deleted: i64 = redis::cmd("DEL")
            .arg(&stream_key)
            .query_async(&mut admin)
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        // The next read hits NOGROUP and must recover (recreate the group,
        // retry once) instead of hanging forever on the connection mutex.
        let batch = tokio::time::timeout(Duration::from_secs(5), queue.read_fresh(1, 0))
            .await
            .expect("NOGROUP recovery must not deadlock read_fresh")
            .expect("recovery should recreate the group and retry the read");
        assert!(batch.is_empty(), "recreated stream has no entries yet");
        assert!(
            queue
                .consumer_group_ensured
                .load(std::sync::atomic::Ordering::Acquire),
            "recovery must re-ensure the consumer group"
        );

        // The recovered handle keeps working end-to-end.
        queue.enqueue("second".to_string()).await.unwrap();
        let got = tokio::time::timeout(
            Duration::from_secs(5),
            queue.dequeue_and_work(|item: String| async move {
                Ok::<String, Box<dyn Error + Send + Sync>>(item)
            }),
        )
        .await
        .expect("dequeue after NOGROUP recovery must not hang")
        .unwrap();
        assert_eq!(got, Some("second".to_string()));

        cleanup(&client, &queue_name).await;
    }

    /// Phase 3c: a worker that fails leaves the message in the consumer's
    /// PEL. The next call redelivers it (Pending source), counting one more
    /// delivery. After exceeding MAX_PROCESSING_RETRIES the message lands in
    /// the DLQ.
    #[tokio::test]
    async fn test_failed_message_retries_then_dlq() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_retry_{}", Uuid::new_v4());
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());

        queue.enqueue("flaky".to_string()).await.unwrap();

        // First N attempts fail (worker returns Err). We expect WorkerError
        // on each attempt up to MAX_PROCESSING_RETRIES, then RetryLimitExceeded.
        for _ in 0..MAX_PROCESSING_RETRIES {
            let res = queue
                .dequeue_and_work(|_: String| async move {
                    Err::<(), _>(Box::<dyn Error + Send + Sync>::from(
                        "intentional test failure",
                    ))
                })
                .await;
            assert!(res.is_err(), "worker failure should propagate");
            // Drain any leftover prefetched items so the next iteration
            // re-fetches from Redis (and exercises the pending PEL path).
            queue.prefetched.lock().await.clear();
        }

        // The next attempt should detect retries-exceeded and route to DLQ,
        // handing the payload back so the caller can settle its runs.
        let res = queue
            .dequeue_and_work(|_: String| async move { Ok::<(), Box<dyn Error + Send + Sync>>(()) })
            .await;
        match res {
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("Retry limit exceeded"),
                    "unexpected error: {}",
                    msg
                );
                let Some(QueueProcessingError::DeadLettered(message)) =
                    e.downcast_ref::<QueueProcessingError>()
                else {
                    panic!("expected the dead-lettered payload, got {msg}");
                };
                assert_eq!(message.decode::<String>().unwrap(), "flaky");
            }
            Ok(_) => panic!("expected RetryLimitExceeded after exhausting retries"),
        }

        // DLQ should now contain the failing message.
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let dlq_key = format!("{{{}}}:deadletter", queue_name);
        let dlq_len: i64 = redis::cmd("XLEN")
            .arg(&dlq_key)
            .query_async(&mut conn)
            .await
            .unwrap_or(0);
        assert!(
            dlq_len >= 1,
            "expected at least one message in DLQ, got {}",
            dlq_len
        );

        cleanup(&client, &queue_name).await;
    }

    #[tokio::test]
    async fn test_infrastructure_retry_requeues_without_dlq_retry_budget() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_infra_retry_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());

        queue.enqueue("flaky-infra".to_string()).await.unwrap();

        for _ in 0..(MAX_PROCESSING_RETRIES + 2) {
            let res = queue
                .dequeue_and_work(|_: String| async move {
                    Err::<(), Box<dyn Error + Send + Sync>>(Box::new(
                        QueueInfrastructureError::new(
                            "temporary infrastructure failure",
                            std::time::Duration::ZERO,
                        ),
                    ))
                })
                .await;
            assert!(res.is_err(), "infrastructure retry should be observable");
            queue.prefetched.lock().await.clear();

            // Opted-out requeues (no reason token) of a NEVER-counted
            // message must keep resetting the delivery counter: the fresh
            // entry carries no prior_deliveries and stays byte-identical to
            // the pre-field format. (A previously-counted message keeps its
            // accrued value instead — see
            // `test_opted_out_requeue_preserves_accrued_delivery_count`.)
            let fields = latest_entry_fields(&client, &stream_key).await;
            assert!(
                fields.iter().all(|(name, _)| name != "prior_deliveries"),
                "opted-out requeue of a never-counted message must not stamp prior_deliveries: {:?}",
                fields
            );
        }

        let lease = queue
            .claim_now()
            .await
            .unwrap()
            .expect("infrastructure retry should remain queued");
        assert!(
            lease.timing().redelivered,
            "infrastructure requeues must be labeled as redeliveries"
        );
        let res = lease
            .process(|item: String| async move {
                assert_eq!(item, "flaky-infra");
                Ok::<(), Box<dyn Error + Send + Sync>>(())
            })
            .await
            .unwrap();
        assert_eq!(res, Some(()));

        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let dlq_key = format!("{{{}}}:deadletter", queue_name);
        let dlq_len: i64 = redis::cmd("XLEN")
            .arg(&dlq_key)
            .query_async(&mut conn)
            .await
            .unwrap_or(0);
        assert_eq!(dlq_len, 0, "infrastructure retries must not DLQ");
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            0,
            "successful final processing should ACK the remaining delivery"
        );

        cleanup(&client, &queue_name).await;
    }

    /// An infrastructure requeue that opts in via
    /// `PRESERVE_DELIVERY_COUNT_TOKEN` stamps the cumulative delivery count
    /// into every fresh entry, so a deterministic repeat offender (e.g. an
    /// event-handler setup that can never finish inside its watchdog)
    /// escalates to the DLQ — exactly once, via the atomic mover — instead
    /// of requeueing forever on a perpetually reset counter.
    #[tokio::test]
    async fn test_counted_infrastructure_requeue_escalates_to_dlq() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_counted_infra_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());

        queue.enqueue("stuck-setup".to_string()).await.unwrap();

        for expected_carry in 1..=MAX_PROCESSING_RETRIES {
            let res = queue
                .dequeue_and_work(|_: String| async move {
                    Err::<(), Box<dyn Error + Send + Sync>>(Box::new(
                        QueueInfrastructureError::new(
                            format!(
                                "deterministic setup failure {}",
                                PRESERVE_DELIVERY_COUNT_TOKEN
                            ),
                            std::time::Duration::ZERO,
                        ),
                    ))
                })
                .await;
            assert!(res.is_err(), "counted infrastructure retry should surface");
            queue.prefetched.lock().await.clear();

            // Each opted-in requeue must carry the cumulative delivery
            // count into the fresh entry (its own count starts over).
            let fields = latest_entry_fields(&client, &stream_key).await;
            let carried = fields
                .iter()
                .find(|(name, _)| name == "prior_deliveries")
                .map(|(_, value)| value.clone());
            assert_eq!(
                carried,
                Some(expected_carry.to_string()),
                "requeue {} must stamp the cumulative delivery count",
                expected_carry
            );
        }

        // Budget exhausted: the next claim must route to the DLQ without
        // handing the item to the worker again.
        let res = queue
            .dequeue_and_work(|_: String| async move {
                Err::<(), Box<dyn Error + Send + Sync>>(
                    "retry-exhausted delivery must not reach the worker".into(),
                )
            })
            .await;
        match res {
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("Retry limit exceeded"),
                    "unexpected error: {}",
                    msg
                );
            }
            Ok(_) => panic!("expected RetryLimitExceeded after exhausting the carried budget"),
        }

        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let dlq_key = format!("{{{}}}:deadletter", queue_name);
        let dlq_len: i64 = redis::cmd("XLEN")
            .arg(&dlq_key)
            .query_async(&mut conn)
            .await
            .unwrap_or(0);
        assert_eq!(
            dlq_len, 1,
            "the repeat offender must land in the DLQ exactly once"
        );
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            0,
            "the atomic DLQ move must ACK the source entry"
        );

        // The DLQ copy is the only survivor — nothing further is delivered.
        queue.prefetched.lock().await.clear();
        let res = queue
            .dequeue_and_work(|_: String| async move {
                Err::<(), Box<dyn Error + Send + Sync>>(
                    "nothing should remain deliverable after the DLQ move".into(),
                )
            })
            .await
            .unwrap();
        assert!(res.is_none(), "no further deliveries after the DLQ move");

        cleanup(&client, &queue_name).await;
    }

    /// An opted-out requeue of a PREVIOUSLY-counted message preserves the
    /// accrued `prior_deliveries` value unchanged: it consumes no retry
    /// budget but does not reset it either. A deterministic stall that
    /// alternates counted and uncounted failure reasons therefore still
    /// exhausts the cumulative budget and escalates to the DLQ.
    #[tokio::test]
    async fn test_opted_out_requeue_preserves_accrued_delivery_count() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_alternating_infra_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());

        queue
            .enqueue("alternating-stall".to_string())
            .await
            .unwrap();

        let carried_stamp = |fields: &[(String, String)]| {
            fields
                .iter()
                .find(|(name, _)| name == "prior_deliveries")
                .map(|(_, value)| value.clone())
        };

        for accrued in 1..=MAX_PROCESSING_RETRIES {
            // Counted failure: accrual resumes from the carried value even
            // when an uncounted requeue happened in between.
            let res = queue
                .dequeue_and_work(|_: String| async move {
                    Err::<(), Box<dyn Error + Send + Sync>>(Box::new(
                        QueueInfrastructureError::new(
                            format!(
                                "deterministic setup failure {}",
                                PRESERVE_DELIVERY_COUNT_TOKEN
                            ),
                            std::time::Duration::ZERO,
                        ),
                    ))
                })
                .await;
            assert!(res.is_err(), "counted infrastructure retry should surface");
            queue.prefetched.lock().await.clear();
            let fields = latest_entry_fields(&client, &stream_key).await;
            assert_eq!(
                carried_stamp(&fields),
                Some(accrued.to_string()),
                "counted requeue {} must stamp the cumulative delivery count",
                accrued
            );

            // Interleaved opted-out failure (no reason token): must carry
            // the accrued value forward unchanged — stamping nothing here
            // would reset the escalation budget and stall forever. Skip the
            // final round: with the budget exhausted, the next claim routes
            // to the DLQ before any worker runs.
            if accrued < MAX_PROCESSING_RETRIES {
                let res = queue
                    .dequeue_and_work(|_: String| async move {
                        Err::<(), Box<dyn Error + Send + Sync>>(Box::new(
                            QueueInfrastructureError::new(
                                "transient deployment deferral",
                                std::time::Duration::ZERO,
                            ),
                        ))
                    })
                    .await;
                assert!(
                    res.is_err(),
                    "opted-out infrastructure retry should surface"
                );
                queue.prefetched.lock().await.clear();
                let fields = latest_entry_fields(&client, &stream_key).await;
                assert_eq!(
                    carried_stamp(&fields),
                    Some(accrued.to_string()),
                    "opted-out requeue must preserve the accrued value {} unchanged",
                    accrued
                );
            }
        }

        // Budget exhausted despite the alternation: the next claim must
        // route to the DLQ without handing the item to the worker again.
        let res = queue
            .dequeue_and_work(|_: String| async move {
                Err::<(), Box<dyn Error + Send + Sync>>(
                    "retry-exhausted delivery must not reach the worker".into(),
                )
            })
            .await;
        match res {
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("Retry limit exceeded"),
                    "unexpected error: {}",
                    msg
                );
            }
            Ok(_) => panic!("expected RetryLimitExceeded despite alternating failure reasons"),
        }

        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let dlq_key = format!("{{{}}}:deadletter", queue_name);
        let dlq_len: i64 = redis::cmd("XLEN")
            .arg(&dlq_key)
            .query_async(&mut conn)
            .await
            .unwrap_or(0);
        assert_eq!(
            dlq_len, 1,
            "the alternating repeat offender must land in the DLQ exactly once"
        );
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            0,
            "the atomic DLQ move must ACK the source entry"
        );

        cleanup(&client, &queue_name).await;
    }

    // -----------------------------------------------------------------
    // Startup window / fast-forward tests
    // -----------------------------------------------------------------

    /// Insert a stream entry at a chosen historical timestamp by passing an
    /// explicit `<ms>-*` ID to XADD. The `payload` bytes are stored verbatim
    /// in the entry's `payload` field — caller is responsible for matching
    /// the queue's `Serialization` if the entry is intended to be deserialized
    /// (otherwise pass any bytes; the test just needs the entry to exist).
    /// Returns the assigned ID.
    async fn xadd_at_ms(
        client: &redis::Client,
        stream: &str, // already includes hash tags
        ms: u64,
        payload: &[u8],
    ) -> String {
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let id: String = redis::cmd("XADD")
            .arg(stream)
            .arg(format!("{}-*", ms))
            .arg("payload")
            .arg(payload)
            .query_async(&mut conn)
            .await
            .expect("XADD with explicit ms");
        id
    }

    async fn xinfo_last_delivered_id(
        client: &redis::Client,
        stream: &str,
        group: &str,
    ) -> Option<String> {
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let val: redis::Value = redis::cmd("XINFO")
            .arg("GROUPS")
            .arg(stream)
            .query_async(&mut conn)
            .await
            .ok()?;
        let groups: Vec<redis::Value> = redis::from_redis_value_ref(&val).ok()?;
        groups
            .iter()
            .find_map(|g| extract_group_field(g, group, "last-delivered-id"))
    }

    /// `with_startup_window` makes `ensure_consumer_group` create a brand-new
    /// group at `<now - window>-0`. With ancient entries already in the
    /// stream, the new group must NOT see them via XREADGROUP > .
    #[tokio::test]
    async fn test_with_startup_window_skips_ancient_on_new_group() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_window_new_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);

        // Pre-seed the stream with an entry from 2 hours ago, BEFORE creating
        // the consumer group, so the group has no PEL for it. Payload bytes
        // don't need to be valid JSON — the test asserts the entry is NOT
        // delivered, so deserialization never runs.
        let two_hours_ago_ms =
            (chrono::Utc::now().timestamp_millis() as u64).saturating_sub(2 * 60 * 60 * 1000);
        let _ancient_id = xadd_at_ms(&client, &stream_key, two_hours_ago_ms, b"ancient").await;

        // Window of 30 minutes: anything older than 30m should be invisible
        // to the freshly-created group.
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone())
            .with_startup_window(std::time::Duration::from_secs(30 * 60));

        // First dequeue triggers ensure_consumer_group, then XREADGROUP > .
        // It must return None — the only entry is older than the window.
        let item = queue.dequeue().await.unwrap();
        assert_eq!(
            item, None,
            "ancient entry must NOT be delivered to a new windowed group"
        );

        // Sanity: a fresh enqueue lands inside the window and IS delivered.
        queue.enqueue("recent".to_string()).await.unwrap();
        let item = queue.dequeue().await.unwrap();
        assert_eq!(item, Some("recent".to_string()));

        cleanup(&client, &queue_name).await;
    }

    /// Without `with_startup_window`, the historical behavior is preserved:
    /// a fresh group starts at `0` and receives every retained entry.
    #[tokio::test]
    async fn test_without_startup_window_replays_history() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_window_off_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);

        // Pre-encode the payload using the queue's *actual* serialization so
        // the dequeue path can deserialize it. Default is Serialization::ZstdJson.
        let payload = serialize(&"ancient".to_string(), Serialization::default()).unwrap();
        let two_hours_ago_ms =
            (chrono::Utc::now().timestamp_millis() as u64).saturating_sub(2 * 60 * 60 * 1000);
        let _ = xadd_at_ms(&client, &stream_key, two_hours_ago_ms, &payload).await;

        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());

        // No window → group created at "0" → ancient entry is delivered.
        let item = queue.dequeue().await.unwrap();
        assert_eq!(
            item,
            Some("ancient".to_string()),
            "without a window, historical entries must still be delivered (back-compat)"
        );

        cleanup(&client, &queue_name).await;
    }

    /// `fast_forward_if_stale` advances an existing, stale group's
    /// last-delivered-id past the cutoff so a worker coming back from a
    /// long outage doesn't drain ancient backlog.
    #[tokio::test]
    async fn test_fast_forward_advances_stale_group() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_window_ff_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);

        // Step 1: simulate the "outage" — create a group at `0` (no window),
        // populate the stream with 3 ancient entries, do not consume them.
        let unwindowed = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());
        unwindowed.ensure_consumer_group().await.unwrap();
        let now_ms = chrono::Utc::now().timestamp_millis() as u64;
        for offset_ms in [3 * 60 * 60 * 1000, 2 * 60 * 60 * 1000, 90 * 60 * 1000] {
            xadd_at_ms(
                &client,
                &stream_key,
                now_ms.saturating_sub(offset_ms),
                b"ancient",
            )
            .await;
        }

        // Group's last-delivered-id is still "0-0" (nothing consumed yet).
        let initial_ldid = xinfo_last_delivered_id(&client, &stream_key, DEFAULT_CONSUMER_GROUP)
            .await
            .expect("group should exist");
        assert_eq!(initial_ldid, "0-0", "group should start at 0-0");

        // Step 2: a fresh worker comes online with a 1-hour window and runs
        // fast-forward. Two of the three ancient entries (3h, 2h) sit in the
        // (last-delivered-id, cutoff] window, so we expect at least 2 skipped.
        let windowed = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone())
            .with_startup_window(std::time::Duration::from_secs(60 * 60));
        let skipped = windowed
            .fast_forward_if_stale()
            .await
            .expect("fast_forward must succeed");
        assert!(
            skipped >= 2,
            "expected to skip at least the 2-hour and 3-hour entries, got {}",
            skipped
        );

        // Step 3: post-conditions — group last-delivered-id has moved up,
        // and only the within-window entry (90m... wait, also outside) plus
        // any later entries are deliverable. The 90-minute entry is also
        // outside the 1h window, so the group should now see nothing.
        let after_ldid = xinfo_last_delivered_id(&client, &stream_key, DEFAULT_CONSUMER_GROUP)
            .await
            .expect("group should still exist");
        assert_ne!(
            after_ldid, "0-0",
            "fast-forward should have moved last-delivered-id off 0-0"
        );

        let item = windowed.dequeue().await.unwrap();
        assert_eq!(
            item, None,
            "all three ancient entries are outside the 1h window → nothing to deliver"
        );

        // Step 4: a brand-new entry within the window IS delivered.
        windowed.enqueue("fresh".to_string()).await.unwrap();
        let item = windowed.dequeue().await.unwrap();
        assert_eq!(item, Some("fresh".to_string()));

        cleanup(&client, &queue_name).await;
    }

    /// `fast_forward_if_stale` is a no-op when the group is already within
    /// the window — must NOT move last-delivered-id forward in that case.
    #[tokio::test]
    async fn test_fast_forward_noop_when_fresh() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_window_fresh_{}", Uuid::new_v4());

        // Brand-new windowed queue: ensure_consumer_group will create the
        // group at `<now - 1h>-0`. fast_forward should report 0 skipped
        // because last-delivered-id == start point >= cutoff.
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone())
            .with_startup_window(std::time::Duration::from_secs(60 * 60));
        queue.ensure_consumer_group().await.unwrap();

        let before = xinfo_last_delivered_id(
            &client,
            &format!("{{{}}}", queue_name),
            DEFAULT_CONSUMER_GROUP,
        )
        .await;

        let skipped = queue
            .fast_forward_if_stale()
            .await
            .expect("fast_forward must succeed");
        assert_eq!(
            skipped, 0,
            "no-op expected when group is already within the window"
        );

        let after = xinfo_last_delivered_id(
            &client,
            &format!("{{{}}}", queue_name),
            DEFAULT_CONSUMER_GROUP,
        )
        .await;
        assert_eq!(
            before, after,
            "fast-forward must NOT move last-delivered-id when already fresh"
        );

        cleanup(&client, &queue_name).await;
    }

    /// `fast_forward_if_stale` is a complete no-op (no Redis call needed)
    /// when no startup window is configured, so callers that haven't opted
    /// in see exactly the historical behavior.
    #[tokio::test]
    async fn test_fast_forward_noop_without_window() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_window_none_{}", Uuid::new_v4());

        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());
        let skipped = queue
            .fast_forward_if_stale()
            .await
            .expect("fast_forward must succeed even with no window");
        assert_eq!(skipped, 0);

        // The group must not have been created as a side effect — we never
        // touched Redis. Verify by reading XINFO directly: the stream
        // shouldn't exist.
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let exists: i64 = redis::cmd("EXISTS")
            .arg(format!("{{{}}}", queue_name))
            .query_async(&mut conn)
            .await
            .unwrap_or(0);
        assert_eq!(
            exists, 0,
            "fast_forward_if_stale with no window must not touch Redis"
        );
    }

    /// Pure-Rust unit test for the XINFO GROUPS field extractor — no Redis
    /// required. Ensures we correctly parse the alternating name/value
    /// shape Redis returns.
    #[test]
    fn test_extract_group_field_parses_xinfo_record() {
        let record = redis::Value::Array(vec![
            redis::Value::BulkString(b"name".to_vec()),
            redis::Value::BulkString(b"hot-workers".to_vec()),
            redis::Value::BulkString(b"consumers".to_vec()),
            redis::Value::Int(2),
            redis::Value::BulkString(b"pending".to_vec()),
            redis::Value::Int(0),
            redis::Value::BulkString(b"last-delivered-id".to_vec()),
            redis::Value::BulkString(b"1712345678901-0".to_vec()),
        ]);
        assert_eq!(
            extract_group_field(&record, "hot-workers", "last-delivered-id"),
            Some("1712345678901-0".to_string())
        );
        // Non-matching group → None.
        assert_eq!(
            extract_group_field(&record, "other-group", "last-delivered-id"),
            None
        );
        // Missing field → None.
        assert_eq!(extract_group_field(&record, "hot-workers", "missing"), None);
    }

    // -----------------------------------------------------------------
    // purge_old_pending tests
    // -----------------------------------------------------------------

    /// Helper: deliver every undelivered entry from `stream` to `consumer`
    /// in `group` via XREADGROUP > , so they enter that consumer's PEL.
    /// Returns the number of entries delivered.
    async fn xreadgroup_drain(
        client: &redis::Client,
        stream: &str,
        group: &str,
        consumer: &str,
    ) -> usize {
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let val: redis::Value = redis::cmd("XREADGROUP")
            .arg("GROUP")
            .arg(group)
            .arg(consumer)
            .arg("COUNT")
            .arg(1000)
            .arg("STREAMS")
            .arg(stream)
            .arg(">")
            .query_async(&mut conn)
            .await
            .unwrap_or(redis::Value::Nil);
        // Response shape: [[stream_name, [[id, [field, value, ...]], ...]]]
        let streams: Vec<redis::Value> = redis::from_redis_value_ref(&val).unwrap_or_default();
        let mut total = 0usize;
        for s in &streams {
            let parts: Vec<redis::Value> = redis::from_redis_value_ref(s).unwrap_or_default();
            if parts.len() < 2 {
                continue;
            }
            let entries: Vec<redis::Value> =
                redis::from_redis_value_ref(&parts[1]).unwrap_or_default();
            total += entries.len();
        }
        total
    }

    /// Helper: count entries currently in a group's PEL via XPENDING summary.
    async fn xpending_count(client: &redis::Client, stream: &str, group: &str) -> i64 {
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let val: redis::Value = redis::cmd("XPENDING")
            .arg(stream)
            .arg(group)
            .query_async(&mut conn)
            .await
            .unwrap_or(redis::Value::Nil);
        // Summary shape: [count, min-id, max-id, [[consumer, count], ...]]
        let parts: Vec<redis::Value> = redis::from_redis_value_ref(&val).unwrap_or_default();
        if parts.is_empty() {
            return 0;
        }
        redis::from_redis_value_ref(&parts[0]).unwrap_or(0)
    }

    /// Helper: XLEN of a stream.
    async fn xlen(client: &redis::Client, stream: &str) -> i64 {
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        redis::cmd("XLEN")
            .arg(stream)
            .query_async(&mut conn)
            .await
            .unwrap_or(0)
    }

    /// A consumer can hold PEL entries spanning
    /// multiple ages. `purge_old_pending(window)` must ACK only the entries
    /// older than `window` and leave the in-window entries alone.
    #[tokio::test]
    async fn test_purge_old_pending_acks_old_pel_entries() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_purge_pel_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let consumer = "test-consumer".to_string();

        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone())
            .with_consumer_name(consumer.clone());
        queue.ensure_consumer_group().await.unwrap();

        // Insert in chronological order (Redis requires monotonic IDs):
        // 2h ago, 30m ago, 5m ago.
        let now_ms = chrono::Utc::now().timestamp_millis() as u64;
        for offset_ms in [2 * 60 * 60 * 1000, 30 * 60 * 1000, 5 * 60 * 1000] {
            xadd_at_ms(
                &client,
                &stream_key,
                now_ms.saturating_sub(offset_ms),
                b"payload",
            )
            .await;
        }

        // Deliver all 3 to the consumer's PEL.
        let delivered =
            xreadgroup_drain(&client, &stream_key, DEFAULT_CONSUMER_GROUP, &consumer).await;
        assert_eq!(delivered, 3, "all 3 entries should be delivered to PEL");
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            3,
            "PEL should have 3 entries before purge"
        );

        // Purge anything older than 1 hour. Only the 2h-old entry qualifies.
        // Phase 1 ACKs it and phase 2 XDELs its stream entry, but it is one
        // message, so it counts once.
        let purged = queue
            .purge_old_pending(60 * 60 * 1000)
            .await
            .expect("purge_old_pending must succeed");
        assert_eq!(
            purged, 1,
            "expected the one 2h-old PEL entry (got {})",
            purged
        );

        // The 30m and 5m entries should still be in PEL — they were within
        // the window so neither phase touched them.
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            2,
            "PEL should retain the 2 in-window entries"
        );
        // Stream too: 30m and 5m remain, only the 2h-old entry was XDEL'd.
        assert_eq!(
            xlen(&client, &stream_key).await,
            2,
            "stream should retain the 2 in-window entries"
        );

        cleanup(&client, &queue_name).await;
    }

    /// Phase-2 of `purge_old_pending`: undelivered entries (in the stream
    /// but never read by any consumer) older than the cutoff get XDEL'd
    /// from the stream itself. Recent undelivered entries must remain.
    #[tokio::test]
    async fn test_purge_old_pending_xdels_old_undelivered() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_purge_xdel_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);

        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());
        queue.ensure_consumer_group().await.unwrap();

        // Insert 3 entries at varying ages, none delivered (no XREADGROUP).
        let now_ms = chrono::Utc::now().timestamp_millis() as u64;
        for offset_ms in [3 * 60 * 60 * 1000, 90 * 60 * 1000, 5 * 60 * 1000] {
            xadd_at_ms(
                &client,
                &stream_key,
                now_ms.saturating_sub(offset_ms),
                b"payload",
            )
            .await;
        }
        assert_eq!(xlen(&client, &stream_key).await, 3, "3 entries pre-purge");
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            0,
            "PEL must be empty (nothing delivered)"
        );

        // Purge cutoff = 1h: the 3h and 90m entries qualify; the 5m does not.
        // PEL is empty so phase 1 contributes 0; phase 2 XDELs both stale
        // undelivered entries → 2.
        let purged = queue
            .purge_old_pending(60 * 60 * 1000)
            .await
            .expect("purge_old_pending must succeed");
        assert_eq!(
            purged, 2,
            "expected 0 PEL ACK + 2 stream XDEL = 2 (got {})",
            purged
        );

        let remaining = xlen(&client, &stream_key).await;
        assert_eq!(
            remaining, 1,
            "only the 5m-old undelivered entry should remain in stream, got {}",
            remaining
        );

        cleanup(&client, &queue_name).await;
    }

    /// Old entries of messages already processed are deleted from the
    /// stream but are not counted, since no work was discarded. Only the
    /// stuck PEL entry and the undelivered entry count.
    #[tokio::test]
    async fn test_purge_old_pending_counts_only_discarded_messages() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_purge_count_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let consumer = "test-consumer".to_string();

        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone())
            .with_consumer_name(consumer.clone());
        queue.ensure_consumer_group().await.unwrap();

        // 3h and 2h ago, both delivered; the 3h one is then processed.
        let now_ms = chrono::Utc::now().timestamp_millis() as u64;
        let processed_id = xadd_at_ms(
            &client,
            &stream_key,
            now_ms.saturating_sub(3 * 60 * 60 * 1000),
            b"processed",
        )
        .await;
        xadd_at_ms(
            &client,
            &stream_key,
            now_ms.saturating_sub(2 * 60 * 60 * 1000),
            b"stuck",
        )
        .await;
        let delivered =
            xreadgroup_drain(&client, &stream_key, DEFAULT_CONSUMER_GROUP, &consumer).await;
        assert_eq!(delivered, 2);
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let acked: i64 = redis::cmd("XACK")
            .arg(&stream_key)
            .arg(DEFAULT_CONSUMER_GROUP)
            .arg(&processed_id)
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(acked, 1);

        // 90m ago, never delivered.
        xadd_at_ms(
            &client,
            &stream_key,
            now_ms.saturating_sub(90 * 60 * 1000),
            b"undelivered",
        )
        .await;

        let purged = queue
            .purge_old_pending(60 * 60 * 1000)
            .await
            .expect("purge_old_pending must succeed");
        assert_eq!(
            purged, 2,
            "expected the stuck and undelivered entries (got {})",
            purged
        );
        assert_eq!(xlen(&client, &stream_key).await, 0, "all 3 entries deleted");
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            0
        );

        cleanup(&client, &queue_name).await;
    }

    /// `purge_old_pending` must not touch anything when every entry —
    /// pending or undelivered — is within the configured window.
    #[tokio::test]
    async fn test_purge_old_pending_noop_when_all_recent() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_purge_noop_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let consumer = "test-consumer".to_string();

        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone())
            .with_consumer_name(consumer.clone());
        queue.ensure_consumer_group().await.unwrap();

        // Two entries within the last minute. Insert in chronological order.
        let now_ms = chrono::Utc::now().timestamp_millis() as u64;
        xadd_at_ms(&client, &stream_key, now_ms.saturating_sub(45_000), b"a").await;
        xadd_at_ms(&client, &stream_key, now_ms.saturating_sub(15_000), b"b").await;

        // Deliver one to PEL, leave the other undelivered.
        let delivered =
            xreadgroup_drain(&client, &stream_key, DEFAULT_CONSUMER_GROUP, &consumer).await;
        assert_eq!(delivered, 2, "both entries should be delivered to PEL");

        let pre_xlen = xlen(&client, &stream_key).await;
        let pre_pending = xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await;
        assert_eq!(pre_xlen, 2);
        assert_eq!(pre_pending, 2);

        // Purge with a 1h window — both entries are well within it.
        let purged = queue
            .purge_old_pending(60 * 60 * 1000)
            .await
            .expect("purge_old_pending must succeed");
        assert_eq!(purged, 0, "nothing within window should be purged");

        // Stream and PEL must be unchanged.
        assert_eq!(
            xlen(&client, &stream_key).await,
            pre_xlen,
            "XLEN must not change"
        );
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            pre_pending,
            "PEL count must not change"
        );

        cleanup(&client, &queue_name).await;
    }

    /// Regression test for ghost consumers: when a queue
    /// handle has the legacy `consumer-{uuid}` default name (e.g. an admin
    /// caller forgot to pin a stable name), `recover_orphaned_items` must
    /// skip XAUTOCLAIM rather than transfer PEL entries into the ghost
    /// consumer (where they'd sit forever, refreshed each janitor tick).
    #[tokio::test]
    async fn test_recover_orphaned_items_skips_uuid_consumer() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_uuid_guard_recover_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);

        // Real worker holds an entry in PEL.
        let worker = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone())
            .with_consumer_name("worker-1".to_string());
        worker.ensure_consumer_group().await.unwrap();

        let idle_ms: u64 = 50;
        let now_ms = chrono::Utc::now().timestamp_millis() as u64;
        // Insert an entry old enough to exceed `idle_ms` so a normal
        // reclaim would pick it up.
        xadd_at_ms(
            &client,
            &stream_key,
            now_ms.saturating_sub(2 * idle_ms),
            b"payload",
        )
        .await;
        let delivered =
            xreadgroup_drain(&client, &stream_key, DEFAULT_CONSUMER_GROUP, "worker-1").await;
        assert_eq!(delivered, 1, "entry must be delivered to worker-1's PEL");

        // Wait long enough that the entry's PEL idle exceeds `idle_ms`.
        tokio::time::sleep(std::time::Duration::from_millis(idle_ms + 50)).await;

        // Admin handle with the legacy UUID-style default — calling
        // recover_orphaned_items here must NOT transfer the PEL entry to it.
        let mut admin = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());
        admin.orphan_idle_ms = idle_ms;
        assert!(
            admin.consumer_name.starts_with("consumer-"),
            "default consumer_name should be UUID-style; got {}",
            admin.consumer_name
        );
        let claimed = admin
            .recover_orphaned_items()
            .await
            .expect("recover should succeed");
        assert_eq!(
            claimed, 0,
            "UUID-style admin handle must not transfer PEL entries"
        );

        // The entry must still belong to worker-1's PEL.
        let pending_after = xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await;
        assert_eq!(pending_after, 1, "PEL must be unchanged");

        // A properly-named admin handle CAN reclaim it.
        let mut pinned_admin = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone())
            .with_consumer_name("worker-2".to_string());
        pinned_admin.orphan_idle_ms = idle_ms;
        let claimed_pinned = pinned_admin
            .recover_orphaned_items()
            .await
            .expect("recover should succeed");
        assert_eq!(
            claimed_pinned, 1,
            "stable-named admin handle should reclaim the entry"
        );

        cleanup(&client, &queue_name).await;
    }

    /// Regression test for the corresponding cleanup_stale_consumers path:
    /// when our own consumer name is UUID-style, we must skip the
    /// XAUTOCLAIM-then-DELCONSUMER drain step for stale consumers that hold
    /// PEL (because draining into ourselves recreates the same ghost). We
    /// still must perform DELCONSUMER for stale consumers with pending=0
    /// since that's pure hygiene — no PEL is in motion.
    #[tokio::test]
    async fn test_cleanup_stale_consumers_skips_pel_drain_for_uuid_caller() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_uuid_guard_cleanup_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);

        // Set up a dead consumer holding a PEL entry.
        let dead = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone())
            .with_consumer_name("dead-worker".to_string());
        dead.ensure_consumer_group().await.unwrap();
        let now_ms = chrono::Utc::now().timestamp_millis() as u64;
        xadd_at_ms(&client, &stream_key, now_ms, b"stuck").await;
        let delivered =
            xreadgroup_drain(&client, &stream_key, DEFAULT_CONSUMER_GROUP, "dead-worker").await;
        assert_eq!(delivered, 1);

        // Force `dead-worker`'s idle past IDLE_CONSUMER_WITH_PENDING_MS so it
        // qualifies for removal. We can't easily fast-forward Redis time in
        // a test, so instead we verify the *guard* triggers regardless: an
        // admin caller with a UUID name must report 0 cleanups for entries
        // with PEL > 0, even when removal would otherwise apply.
        //
        // To exercise the code path deterministically we drive the function
        // via its observable side effect: the dead consumer must still exist
        // afterwards (no DELCONSUMER) and must still own its PEL entry.
        let admin = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());
        assert!(admin.consumer_name.starts_with("consumer-"));
        // Run cleanup; whether or not the idle threshold is met, the UUID
        // guard must keep us from black-holing the PEL entry into ourselves.
        let _ = admin.cleanup_stale_consumers().await.unwrap_or(0);

        // The entry remains in dead-worker's PEL — never transferred to the
        // UUID admin consumer.
        let pending_after = xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await;
        assert_eq!(
            pending_after, 1,
            "PEL must remain on dead-worker, not transferred to UUID admin"
        );

        cleanup(&client, &queue_name).await;
    }

    /// Run `cmd` on a fresh admin connection.
    async fn admin_cmd(client: &redis::Client, cmd: &redis::Cmd) -> redis::Value {
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        cmd.query_async(&mut conn).await.unwrap()
    }

    async fn entry_exists(client: &redis::Client, stream: &str, msg_id: &str) -> bool {
        let entries = admin_cmd(
            client,
            redis::cmd("XRANGE").arg(stream).arg(msg_id).arg(msg_id),
        )
        .await;
        !redis::from_redis_value_ref::<Vec<redis::Value>>(&entries)
            .unwrap_or_default()
            .is_empty()
    }

    /// A delivery trimmed from the stream while it runs (here by a producer
    /// that still trims with `XADD MAXLEN`, as a 3.0.0 process does during a
    /// rolling upgrade) is reported as trimmed, not reclaimed, and its
    /// worker's ACK still succeeds, including after a sibling's orphan
    /// reclaim dropped its PEL record.
    #[tokio::test]
    async fn trimmed_in_flight_entry_is_not_reported_as_reclaimed() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        for (item, sibling_reclaims) in [(1, false), (2, true)] {
            let queue_name = format!("test_stream_trimmed_{}", Uuid::new_v4());
            let stream_key = format!("{{{}}}", queue_name);
            let queue = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
                .with_consumer_name("worker-trimmed".to_string());
            queue.enqueue(item).await.unwrap();
            let lease = queue.claim_now().await.unwrap().expect("claimed");
            let keepalive = lease.keepalive().unwrap();
            let msg_id = keepalive.msg_id().to_string();

            admin_cmd(
                &client,
                redis::cmd("XADD")
                    .arg(&stream_key)
                    .arg("MAXLEN")
                    .arg(1)
                    .arg("*")
                    .arg("filler")
                    .arg("x"),
            )
            .await;
            assert!(!entry_exists(&client, &stream_key, &msg_id).await);

            assert_eq!(keepalive.touch().await.unwrap(), PendingTouch::Trimmed);
            // The touch must not drop the PEL record (an XCLAIM would).
            assert!(
                xpending_entry(&client, &stream_key, DEFAULT_CONSUMER_GROUP, &msg_id)
                    .await
                    .is_some()
            );
            if sibling_reclaims {
                let sibling = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
                    .with_consumer_name("worker-sibling".to_string())
                    .with_orphan_idle_ms(1);
                tokio::time::sleep(Duration::from_millis(5)).await;
                assert_eq!(sibling.recover_orphaned_items().await.unwrap(), 0);
                assert_eq!(keepalive.touch().await.unwrap(), PendingTouch::Trimmed);
            }

            let got = lease
                .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
                .await
                .expect("a trimmed delivery's ACK succeeds");
            assert_eq!(got, Some(item));
            assert_eq!(
                xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
                0
            );
            cleanup(&client, &queue_name).await;
        }
    }

    /// The enqueue trim never removes an entry still pending in a consumer
    /// group until the hard cap, and trims as `XADD MAXLEN ~` did once
    /// nothing is pending. Small caps stand in for the real ones; Redis
    /// trims whole 100-entry nodes, hence the margins.
    #[tokio::test]
    async fn enqueue_trim_keeps_pending_entries() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_trim_pending_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let queue = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());
        let enqueue = |maxlen: u64, hard_maxlen: u64| {
            let client = client.clone();
            let stream_key = stream_key.clone();
            async move {
                admin_cmd(
                    &client,
                    redis::cmd("EVAL")
                        .arg(ENQUEUE_LUA)
                        .arg(1)
                        .arg(&stream_key)
                        .arg("x")
                        .arg(maxlen)
                        .arg(hard_maxlen),
                )
                .await
            }
        };

        queue.enqueue(0).await.unwrap();
        let lease = queue.claim_now().await.unwrap().expect("claimed");
        let pending_id = lease.keepalive().unwrap().msg_id().to_string();
        for _ in 0..300 {
            enqueue(10, 100_000).await;
        }
        assert!(entry_exists(&client, &stream_key, &pending_id).await);
        assert_eq!(xlen(&client, &stream_key).await, 301);

        // Past the hard cap the pending entry goes too.
        enqueue(10, 150).await;
        assert!(!entry_exists(&client, &stream_key, &pending_id).await);
        let len = xlen(&client, &stream_key).await;
        assert!((150..301).contains(&len), "len {len}");
        drop(lease);

        // Nothing pending: trimmed to about maxlen.
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let _: i64 = redis::cmd("XACK")
            .arg(&stream_key)
            .arg(DEFAULT_CONSUMER_GROUP)
            .arg(&pending_id)
            .query_async(&mut conn)
            .await
            .unwrap();
        enqueue(10, 100_000).await;
        assert!(xlen(&client, &stream_key).await < 110);

        cleanup(&client, &queue_name).await;
    }

    /// Simulated worker crash mid-run. Worker A starts event 7 and dies with
    /// event 8 still in its prefetch buffer. Worker B reclaims both and runs
    /// each exactly once: 7 as its second start, 8 as its first. Counting
    /// from the Redis delivery counter dead-lettered such orphans on reclaim
    /// (every PEL poll raised it) and charged buffered bystanders a retry
    /// for each crash.
    #[tokio::test]
    async fn orphan_of_a_crashed_worker_runs_again_once() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_crash_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let attempts = |msg_id: &str| format!("{stream_key}:attempts:{msg_id}");
        let worker_a = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
            .with_consumer_name("worker-a".to_string())
            .with_read_batch_size(2);

        worker_a.enqueue(7).await.unwrap();
        worker_a.enqueue(8).await.unwrap();
        let lease = worker_a.claim_now().await.unwrap().expect("claimed");
        let started_id = lease.keepalive().unwrap().msg_id().to_string();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let run = tokio::spawn(lease.process(|_| async move {
            let _ = started_tx.send(());
            std::future::pending::<Result<(), Box<dyn Error + Send + Sync>>>().await
        }));
        started_rx.await.unwrap();
        let buffered_id = worker_a.prefetched.lock().await[0].msg_id.clone();

        // Worker A dies: both deliveries stay pending under its name.
        run.abort();
        let _ = run.await;
        drop(worker_a);
        let get = |key: String| {
            let client = client.clone();
            async move {
                redis::from_redis_value_ref::<Option<i64>>(
                    &admin_cmd(&client, redis::cmd("GET").arg(key)).await,
                )
                .unwrap()
            }
        };
        assert_eq!(get(attempts(&started_id)).await, Some(1));
        assert_eq!(get(attempts(&buffered_id)).await, None);

        let worker_b = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
            .with_consumer_name("worker-b".to_string())
            .with_orphan_idle_ms(1);
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(worker_b.recover_orphaned_items().await.unwrap(), 2);

        let mut runs = Vec::new();
        while let Some(lease) = worker_b.claim_now().await.unwrap() {
            assert!(lease.timing().redelivered);
            let msg_id = lease.keepalive().unwrap().msg_id().to_string();
            let starts = get(attempts(&msg_id));
            let item = lease
                .process(|item| async move {
                    let starts = starts.await;
                    Ok::<(i64, Option<i64>), Box<dyn Error + Send + Sync>>((item, starts))
                })
                .await
                .unwrap()
                .unwrap();
            runs.push(item);
        }
        runs.sort();
        assert_eq!(runs, vec![(7, Some(2)), (8, Some(1))]);
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            0
        );
        assert_eq!(xlen(&client, &format!("{stream_key}:deadletter")).await, 0);
        assert_eq!(get(attempts(&started_id)).await, None, "the ACK clears it");

        cleanup(&client, &queue_name).await;
    }

    /// Infrastructure retries with a backoff wait outside the executor: two
    /// held events (here with a 5-minute backoff) do not keep a worker from
    /// the events behind them, and a short backoff's event comes back once
    /// it has passed.
    #[tokio::test]
    async fn held_events_do_not_block_other_events() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_held_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let queue = Arc::new(RedisStreamQueue::<i64>::new(
            client.clone(),
            queue_name.clone(),
        ));
        let hold = |item: i64, backoff: Duration| async move {
            if item < 0 {
                return Err::<i64, Box<dyn Error + Send + Sync>>(Box::new(
                    QueueInfrastructureError::new("waits for a redeploy", backoff),
                ));
            }
            Ok(item)
        };

        for item in [-1, -2, 1, 2, 3] {
            queue.enqueue(item).await.unwrap();
        }
        // Two executors drain the queue.
        let started = Instant::now();
        let executors: Vec<_> = (0..2)
            .map(|_| {
                let queue = Arc::clone(&queue);
                tokio::spawn(async move {
                    let mut done = Vec::new();
                    while let Ok(Some(lease)) = queue.claim_now().await {
                        if let Ok(Some(item)) = lease
                            .process(|item| hold(item, Duration::from_secs(300)))
                            .await
                        {
                            done.push(item);
                        }
                    }
                    done
                })
            })
            .collect();
        let mut done = Vec::new();
        for executor in executors {
            done.extend(executor.await.unwrap());
        }
        done.sort();
        assert_eq!(done, vec![1, 2, 3]);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            0
        );
        let delayed: i64 = redis::from_redis_value_ref(
            &admin_cmd(
                &client,
                redis::cmd("ZCARD").arg(format!("{stream_key}:delayed")),
            )
            .await,
        )
        .unwrap();
        assert_eq!(delayed, 2, "both held events wait in the delayed set");

        // A short backoff: the event is back, as a redelivery, once it passed.
        queue.enqueue(-3).await.unwrap();
        let lease = queue.claim_now().await.unwrap().expect("claimed");
        assert!(
            lease
                .process(|item| hold(item, Duration::from_millis(300)))
                .await
                .is_err()
        );
        let deferred = Instant::now();
        // A claimer loops over its blocking reads, as the worker's does.
        let lease = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(lease) = queue.claim_blocking().await.unwrap() {
                    return lease;
                }
            }
        })
        .await
        .expect("the claimer wakes for the due retry");
        assert!(deferred.elapsed() >= Duration::from_millis(300));
        assert!(lease.timing().redelivered);
        let got = lease
            .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
            .await
            .unwrap();
        assert_eq!(got, Some(-3));

        cleanup(&client, &queue_name).await;
    }

    /// A wake brings back the one message deferred under its key, once, as the
    /// redelivery the end of its backoff would have been.
    #[tokio::test]
    async fn a_wake_ends_the_backoff_of_the_message_with_its_key() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_wake_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let queue = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());
        let defer = |item: i64, backoff: Duration| async move {
            Err::<i64, Box<dyn Error + Send + Sync>>(Box::new(
                QueueInfrastructureError::new(
                    format!("waits {PRESERVE_DELIVERY_COUNT_TOKEN}"),
                    backoff,
                )
                .with_wake_key(format!("item-{item}")),
            ))
        };
        for item in [1, 2] {
            queue.enqueue(item).await.unwrap();
            let lease = queue.claim_now().await.unwrap().expect("claimed");
            let _ = lease
                .process(|item| defer(item, Duration::from_secs(300)))
                .await;
        }

        // Any handle can wake it. Acknowledged entries stay in the stream, so
        // a wake shows as one entry more.
        let waker = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());
        let before = xlen(&client, &stream_key).await;
        assert!(!waker.wake_deferred("item-3").await.unwrap());
        assert!(!waker.is_deferred("item-3").await.unwrap());
        assert!(waker.is_deferred("item-2").await.unwrap());
        assert!(waker.wake_deferred("item-2").await.unwrap());
        assert!(waker.is_deferred("item-2").await.unwrap(), "still queued");
        // Not for as long as the backoff would have lasted: the message may be
        // acknowledged with its work still to do, and is then queued anew.
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let kept_ms: i64 = redis::cmd("PTTL")
            .arg(format!("{stream_key}:delayed:wake:item-2"))
            .query_async(&mut conn)
            .await
            .unwrap();
        assert!(
            (1..=WAKE_RECORD_GRACE_MS as i64).contains(&kept_ms),
            "the woken message's record is kept for {kept_ms} ms"
        );
        assert!(
            !waker.wake_deferred("item-2").await.unwrap(),
            "it is already back"
        );
        assert_eq!(xlen(&client, &stream_key).await, before + 1);
        let lease = queue.claim_now().await.unwrap().expect("woken");
        assert!(lease.timing().redelivered);
        assert_eq!(lease.prior_deliveries, 1);
        // Deferred again, it can be woken again.
        let _ = lease
            .process(|item| async move {
                assert_eq!(item, 2);
                defer(item, Duration::from_secs(300)).await
            })
            .await;
        assert!(waker.wake_deferred("item-2").await.unwrap());
        let lease = queue.claim_now().await.unwrap().expect("woken again");
        assert_eq!(
            lease
                .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
                .await
                .unwrap(),
            Some(2)
        );

        // A message whose backoff ended is not brought back a second time.
        queue.enqueue(4).await.unwrap();
        let lease = queue.claim_now().await.unwrap().expect("claimed");
        let _ = lease
            .process(|item| defer(item, Duration::from_millis(50)))
            .await;
        let lease = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(lease) = queue.claim_blocking().await.unwrap() {
                    return lease;
                }
            }
        })
        .await
        .expect("its backoff ends by itself");
        assert!(!waker.wake_deferred("item-4").await.unwrap());
        drop(lease);

        let _: redis::RedisResult<()> = redis::cmd("DEL")
            .arg(format!("{stream_key}:delayed:wake:item-1"))
            .arg(format!("{stream_key}:delayed:wake:item-2"))
            .query_async(&mut conn)
            .await;
        cleanup(&client, &queue_name).await;
    }

    /// Other tasks use the handle a worker claims through. What they send must
    /// not wait for the worker's parked read to end, least of all the wake that
    /// would end it.
    #[tokio::test]
    async fn a_parked_read_does_not_hold_up_a_wake_on_the_same_handle() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_wake_parked_{}", Uuid::new_v4());
        let other = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());
        other.enqueue(7).await.unwrap();
        let lease = other.claim_now().await.unwrap().expect("claimed");
        let _ = lease
            .process(|_| async {
                Err::<i64, Box<dyn Error + Send + Sync>>(Box::new(
                    QueueInfrastructureError::new("waits", Duration::from_secs(300))
                        .with_wake_key("item-7"),
                ))
            })
            .await;

        let queue = Arc::new(
            RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
                .with_dedicated_blocking_reads(),
        );
        let claimer_queue = Arc::clone(&queue);
        let claimer = tokio::spawn(async move { claimer_queue.claim_blocking().await.unwrap() });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!claimer.is_finished(), "nothing is due yet");

        let started = Instant::now();
        assert!(queue.is_deferred("item-7").await.unwrap());
        let asked = started.elapsed();
        assert!(queue.wake_deferred("item-7").await.unwrap());
        let woken = started.elapsed();
        assert!(
            woken < Duration::from_millis(500),
            "is_deferred took {asked:?}, and with wake_deferred {woken:?}"
        );
        let lease = tokio::time::timeout(Duration::from_secs(1), claimer)
            .await
            .expect("the wake ends the parked read")
            .unwrap()
            .expect("the woken message");
        let done = lease
            .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
            .await
            .unwrap();
        assert_eq!(done, Some(7));

        cleanup(&client, &queue_name).await;
    }

    /// Delayed retries come back through any claimer, here a fresh handle
    /// of another process, and keep their carried delivery count.
    #[tokio::test]
    async fn delayed_retry_is_promoted_by_another_claimer() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_delayed_other_{}", Uuid::new_v4());
        let deferring = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());
        deferring.enqueue(5).await.unwrap();
        let lease = deferring.claim_now().await.unwrap().expect("claimed");
        let _ = lease
            .process(|_| async move {
                Err::<i64, Box<dyn Error + Send + Sync>>(Box::new(QueueInfrastructureError::new(
                    format!("setup timed out {PRESERVE_DELIVERY_COUNT_TOKEN}"),
                    Duration::from_millis(50),
                )))
            })
            .await;
        drop(deferring);

        tokio::time::sleep(Duration::from_millis(60)).await;
        let other = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());
        let lease = tokio::time::timeout(Duration::from_secs(3), other.claim_blocking())
            .await
            .unwrap()
            .unwrap()
            .expect("the first claim promotes the due retry and reads it");
        assert_eq!(lease.prior_deliveries, 1);
        assert!(lease.timing().redelivered);

        cleanup(&client, &queue_name).await;
    }

    /// The first enqueue after the server dropped the cached connection (a
    /// Valkey restart, here a CLIENT KILL) is resent on a fresh connection
    /// instead of failing.
    #[tokio::test]
    async fn enqueue_resends_after_a_dropped_connection() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_resend_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let queue = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());
        queue.enqueue(1).await.unwrap();

        let client_id: i64 = {
            let mut conn = queue.get_connection().await.unwrap();
            redis::from_redis_value_ref(&conn.cmd(redis::cmd("CLIENT").arg("ID")).await.unwrap())
                .unwrap()
        };
        let killed: i64 = redis::from_redis_value_ref(
            &admin_cmd(
                &client,
                redis::cmd("CLIENT").arg("KILL").arg("ID").arg(client_id),
            )
            .await,
        )
        .unwrap();
        assert_eq!(killed, 1);

        queue
            .enqueue(2)
            .await
            .expect("resent on a fresh connection");
        assert_eq!(xlen(&client, &stream_key).await, 2);

        cleanup(&client, &queue_name).await;
    }

    /// Draining a stale consumer moves only its own entries: a live worker's
    /// delivery stays with it.
    #[tokio::test]
    async fn stale_consumer_drain_takes_only_its_entries() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_stale_drain_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let janitor = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
            .with_consumer_name("janitor".to_string());
        janitor.ensure_consumer_group().await.unwrap();
        janitor.enqueue(1).await.unwrap();
        assert_eq!(
            xreadgroup_drain(&client, &stream_key, DEFAULT_CONSUMER_GROUP, "stale").await,
            1
        );
        janitor.enqueue(2).await.unwrap();
        assert_eq!(
            xreadgroup_drain(&client, &stream_key, DEFAULT_CONSUMER_GROUP, "live").await,
            1
        );

        {
            let mut conn = janitor.get_connection().await.unwrap();
            janitor
                .claim_consumer_pending(&mut conn, "stale")
                .await
                .unwrap();
        }
        let owners = admin_cmd(
            &client,
            redis::cmd("XPENDING")
                .arg(&stream_key)
                .arg(DEFAULT_CONSUMER_GROUP)
                .arg("-")
                .arg("+")
                .arg(10),
        )
        .await;
        let owners: Vec<(String, String, i64, i64)> = redis::from_redis_value_ref(&owners).unwrap();
        let owners: Vec<(&str, i64)> = owners
            .iter()
            .map(|(_, owner, _, count)| (owner.as_str(), *count))
            .collect();
        assert_eq!(owners, vec![("janitor", 1), ("live", 1)]);

        cleanup(&client, &queue_name).await;
    }

    /// A payload decodes in the format it was written in, whatever format
    /// the consumer is configured with: producers are configured separately.
    #[test]
    fn payload_format_is_read_from_the_payload() {
        let item = vec!["queued".to_string(), "(not zstd)".to_string()];
        for written in [Serialization::Json, Serialization::ZstdJson] {
            let payload = serialize(&item, written).unwrap();
            assert_eq!(payload_format(&payload), written);
            let decoded: Vec<String> = deserialize(&payload, payload_format(&payload)).unwrap();
            assert_eq!(decoded, item);
        }
        assert_eq!(payload_format(b""), Serialization::Json);
    }

    /// The fast-forward step never moves last-delivered-id backwards, even
    /// when asked to: a sibling may have delivered newer entries since the
    /// caller chose its target.
    #[tokio::test]
    async fn fast_forward_step_never_moves_the_group_backwards() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_window_backwards_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());
        queue.ensure_consumer_group().await.unwrap();
        queue.enqueue("fresh".to_string()).await.unwrap();
        assert_eq!(
            xreadgroup_drain(&client, &stream_key, DEFAULT_CONSUMER_GROUP, "sibling").await,
            1
        );
        let delivered = xinfo_last_delivered_id(&client, &stream_key, DEFAULT_CONSUMER_GROUP)
            .await
            .unwrap();

        let now_ms = chrono::Utc::now().timestamp_millis() as u64;
        let moved = admin_cmd(
            &client,
            redis::cmd("EVAL")
                .arg(FAST_FORWARD_LUA)
                .arg(1)
                .arg(&stream_key)
                .arg(DEFAULT_CONSUMER_GROUP)
                .arg(format!("{}-0", now_ms - 3_600_000))
                .arg(now_ms + 3_600_000)
                .arg(FAST_FORWARD_COUNT_LIMIT),
        )
        .await;
        assert_eq!(moved, redis::Value::Nil);
        assert_eq!(
            xinfo_last_delivered_id(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            Some(delivered)
        );

        cleanup(&client, &queue_name).await;
    }

    #[tokio::test]
    async fn unregister_consumer_preserves_a_delivery_after_the_last_pending_check() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_unregister_{}", Uuid::new_v4());
        let stream = format!("{{{}}}", queue_name);
        let queue = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());
        queue.ensure_consumer_group().await.unwrap();
        assert!(!queue.consumer_has_pending().await.unwrap());

        // A previously issued read completes before the shutdown command.
        queue.enqueue(7).await.unwrap();
        let lease = queue.claim_now().await.unwrap().unwrap();
        queue.unregister_consumer().await.unwrap();
        assert!(queue.consumer_has_pending().await.unwrap());
        assert_eq!(
            lease.process(|n| async move { Ok(n) }).await.unwrap(),
            Some(7)
        );

        queue.unregister_consumer().await.unwrap();
        let consumers = admin_cmd(
            &client,
            redis::cmd("XINFO")
                .arg("CONSUMERS")
                .arg(&stream)
                .arg(DEFAULT_CONSUMER_GROUP),
        )
        .await;
        assert!(
            redis::from_redis_value_ref::<Vec<redis::Value>>(&consumers)
                .unwrap()
                .is_empty()
        );
        cleanup(&client, &queue_name).await;
    }

    /// Deleting a consumer discards its pending entries, so the stale-consumer
    /// delete rechecks in the same step: a consumer that read an entry after
    /// it was listed as stale keeps it.
    #[tokio::test]
    async fn stale_consumer_delete_keeps_a_consumer_that_read_again() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_stale_delete_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let queue = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
            .with_consumer_name("janitor".to_string());
        queue.ensure_consumer_group().await.unwrap();
        queue.enqueue(1).await.unwrap();
        assert_eq!(
            xreadgroup_drain(&client, &stream_key, DEFAULT_CONSUMER_GROUP, "woke-up").await,
            1
        );
        tokio::time::sleep(Duration::from_millis(20)).await;

        let delete_if_stale = |min_idle_ms: i64| {
            let mut cmd = redis::cmd("EVAL");
            cmd.arg(DELETE_STALE_CONSUMER_LUA)
                .arg(1)
                .arg(&stream_key)
                .arg(DEFAULT_CONSUMER_GROUP)
                .arg("woke-up")
                .arg(min_idle_ms)
                .arg(-1);
            cmd
        };

        // Idle long enough, but it holds a pending entry: kept, entry too.
        let deleted = admin_cmd(&client, &delete_if_stale(0)).await;
        assert_eq!(deleted, redis::Value::Int(0));
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            1
        );

        // Nothing pending, but not idle long enough: kept.
        let pending = admin_cmd(
            &client,
            redis::cmd("XPENDING")
                .arg(&stream_key)
                .arg(DEFAULT_CONSUMER_GROUP)
                .arg("-")
                .arg("+")
                .arg(10),
        )
        .await;
        let pending: Vec<(String, String, i64, i64)> =
            redis::from_redis_value_ref(&pending).unwrap();
        admin_cmd(
            &client,
            redis::cmd("XACK")
                .arg(&stream_key)
                .arg(DEFAULT_CONSUMER_GROUP)
                .arg(&pending[0].0),
        )
        .await;
        let deleted = admin_cmd(&client, &delete_if_stale(3_600_000)).await;
        assert_eq!(deleted, redis::Value::Int(0));

        // Nothing pending and idle long enough: deleted.
        let deleted = admin_cmd(&client, &delete_if_stale(0)).await;
        assert_eq!(deleted, redis::Value::Int(1));
        let consumers = admin_cmd(
            &client,
            redis::cmd("XINFO")
                .arg("CONSUMERS")
                .arg(&stream_key)
                .arg(DEFAULT_CONSUMER_GROUP),
        )
        .await;
        let consumers: Vec<redis::Value> = redis::from_redis_value_ref(&consumers).unwrap();
        assert!(consumers.is_empty());

        cleanup(&client, &queue_name).await;
    }

    async fn failing_handler(runs: Arc<AtomicUsize>) -> Result<i64, Box<dyn Error + Send + Sync>> {
        runs.fetch_add(1, Ordering::SeqCst);
        Err("handler failed".into())
    }

    /// A shutdown hands a delivery its worker started and failed with an
    /// ordinary error to another worker, which reads it as a redelivery, not
    /// as a reclaim, and the starts counted so far still bound its retries.
    #[tokio::test]
    async fn own_retry_is_handed_back_with_its_counted_starts() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_retry_hand_back_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let runs = Arc::new(AtomicUsize::new(0));

        let first = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());
        first.enqueue(9).await.unwrap();
        let lease = first.claim_now().await.unwrap().expect("claimed");
        let msg_id = lease.msg_id.clone().unwrap();
        // Claimed but never started: no retry, whatever the caller says.
        assert!(!first.hand_back_retry_entry(&msg_id).await.unwrap());
        assert!(
            lease
                .process(|_| failing_handler(runs.clone()))
                .await
                .is_err()
        );

        // Started: no longer an unstarted delivery.
        assert!(!first.hand_back_unstarted_entry(&msg_id).await.unwrap());
        assert_eq!(first.release_unstarted().await.unwrap(), 0);
        // Another consumer does not own it.
        let other = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());
        let ids = std::slice::from_ref(&msg_id);
        assert_eq!(other.hand_back_retries(ids).await.unwrap(), 0);
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            1
        );

        // Its own consumer hands it back, once.
        assert_eq!(first.hand_back_retries(ids).await.unwrap(), 1);
        assert_eq!(first.hand_back_retries(ids).await.unwrap(), 0);
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            0
        );
        let counter = admin_cmd(
            &client,
            redis::cmd("EXISTS").arg(first.attempts_key(&msg_id)),
        )
        .await;
        assert_eq!(counter, redis::Value::Int(0));
        let fields = latest_entry_fields(&client, &stream_key).await;
        let field = |name: &str| {
            fields
                .iter()
                .find(|(field, _)| field == name)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(field("prior_deliveries").as_deref(), Some("1"));
        assert_eq!(field("original_id"), Some(msg_id.clone()));

        // Each next worker fails it and shuts down in turn: the handovers
        // spend no attempt and return none.
        let mut holder = other;
        for carried in 1..MAX_PROCESSING_RETRIES {
            let lease = holder.claim_now().await.unwrap().expect("handed back");
            assert!(!lease.reclaimed(), "a handed-back retry is no reclaim");
            assert!(lease.timing().redelivered);
            assert_eq!(lease.prior_attempts(), carried);
            let msg_id = lease.msg_id.clone().unwrap();
            assert!(
                lease
                    .process(|_| failing_handler(runs.clone()))
                    .await
                    .is_err()
            );
            assert_eq!(holder.hand_back_retries(&[msg_id]).await.unwrap(), 1);
            holder = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());
        }

        // The start past the limit dead-letters it without running it.
        let lease = holder.claim_now().await.unwrap().expect("handed back");
        assert_eq!(lease.prior_attempts(), MAX_PROCESSING_RETRIES);
        let error = lease
            .process(|_| failing_handler(runs.clone()))
            .await
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<QueueProcessingError>(),
            Some(QueueProcessingError::DeadLettered(_))
        ));
        assert_eq!(runs.load(Ordering::SeqCst), MAX_PROCESSING_RETRIES);
        assert_eq!(xlen(&client, &format!("{stream_key}:deadletter")).await, 1);
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            0
        );

        cleanup(&client, &queue_name).await;
    }

    /// After a drain timeout aborted the executors, the shutdown's final
    /// pass (another handle of the same consumer) hands back the deliveries
    /// nobody started: a lease left in the handoff channel and the prefetch
    /// buffer. The delivery whose handler was running stays pending.
    #[tokio::test]
    async fn final_pass_after_an_abort_hands_back_only_unstarted_deliveries() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_abort_hand_back_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let consumer = format!("w0-{}", Uuid::new_v4());
        let claimer = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
            .with_consumer_name(consumer.clone())
            .with_read_batch_size(8);
        for item in 1..=3 {
            claimer.enqueue(item).await.unwrap();
        }

        // One delivery runs, one waits in the handoff channel, and the
        // third is still in the prefetch buffer.
        let running = claimer.claim_now().await.unwrap().expect("claimed");
        let running_id = running.msg_id.clone().unwrap();
        let waiting = claimer.claim_now().await.unwrap().expect("claimed");
        let started = Arc::new(Notify::new());
        let handler_started = Arc::clone(&started);
        let executor = tokio::spawn(async move {
            running
                .process(|item| async move {
                    handler_started.notify_one();
                    std::future::pending::<()>().await;
                    Ok::<i64, Box<dyn Error + Send + Sync>>(item)
                })
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        });
        started.notified().await;
        executor.abort();
        let _ = executor.await;

        let final_pass = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
            .with_consumer_name(consumer);
        assert_eq!(final_pass.release_unstarted().await.unwrap(), 2);
        // The interrupted delivery is neither unstarted nor one the worker
        // names as its own retry: it waits for the orphan reclaim.
        assert_eq!(final_pass.release_unstarted().await.unwrap(), 0);
        assert_eq!(final_pass.hand_back_retries(&[]).await.unwrap(), 0);
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            1
        );
        let counter = admin_cmd(
            &client,
            redis::cmd("GET").arg(claimer.attempts_key(&running_id)),
        )
        .await;
        assert_eq!(redis::from_redis_value_ref::<i64>(&counter).unwrap(), 1);
        drop(waiting);

        let other = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());
        let mut handed_back = Vec::new();
        for _ in 0..2 {
            let lease = other.claim_now().await.unwrap().expect("handed back");
            assert!(!lease.reclaimed());
            assert!(lease.timing().redelivered);
            assert_eq!(lease.prior_attempts(), 0);
            let item = lease
                .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
                .await
                .unwrap();
            handed_back.extend(item);
        }
        handed_back.sort_unstable();
        assert_eq!(handed_back, vec![2, 3]);
        assert!(other.claim_now().await.unwrap().is_none());

        cleanup(&client, &queue_name).await;
        admin_cmd(
            &client,
            redis::cmd("DEL").arg(claimer.attempts_key(&running_id)),
        )
        .await;
    }

    /// A shutdown's last act hands the delivery it was still running to
    /// another worker, which takes the same entry into its own pending list
    /// only after the delay, by the server's clock, and reads it from there
    /// as any reclaim: recovered, redelivered, its starts counted on. Until
    /// then it stays the stopped consumer's pending entry, recorded under
    /// keys an older worker's promoter never reads, and nothing is ever
    /// copied into the stream.
    #[tokio::test]
    async fn interrupted_delivery_is_handed_back_delayed_and_recovered() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_interrupted_hand_back_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let consumer = format!("w0-{}", Uuid::new_v4());
        let not_before = Duration::from_millis(1_500);
        let soon = Duration::from_millis(50);
        let claimer = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
            .with_consumer_name(consumer.clone());
        let final_pass = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
            .with_consumer_name(consumer.clone());
        let other = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());
        let card = |command: &'static str, key: String| {
            let client = client.clone();
            async move {
                let count = admin_cmd(&client, redis::cmd(command).arg(key)).await;
                redis::from_redis_value_ref::<i64>(&count).unwrap()
            }
        };
        // One run of the promotion for `queue`'s consumer, whose clock reads
        // `now_ms`: (handled, next check, deliveries taken over).
        let promote = |queue: &RedisStreamQueue<i64>, now_ms: i64| {
            let client = client.clone();
            let mut cmd = redis::cmd("EVAL");
            cmd.arg(PROMOTE_DELAYED_LUA)
                .arg(5)
                .arg(&queue.stream_name)
                .arg(queue.delayed_key())
                .arg(queue.delayed_entries_key())
                .arg(queue.interrupted_key())
                .arg(queue.interrupted_entries_key())
                .arg(now_ms)
                .arg(DELAYED_PROMOTE_BATCH)
                .arg(STREAM_MAXLEN)
                .arg(STREAM_HARD_MAXLEN)
                .arg(&queue.consumer_group)
                .arg(&queue.consumer_name);
            async move {
                let reply = admin_cmd(&client, &cmd).await;
                redis::from_redis_value_ref::<(i64, Option<String>, i64)>(&reply).unwrap()
            }
        };
        let now_ms = || chrono::Utc::now().timestamp_millis();
        // Start a delivery of `item` on `claimer` and cut it off, as a drain
        // timeout does.
        let interrupt = |claimer: &RedisStreamQueue<i64>, item: i64| {
            let claimer = claimer.clone_for_lease();
            async move {
                claimer.enqueue(item).await.unwrap();
                let running = claimer.claim_now().await.unwrap().expect("claimed");
                let running_id = running.msg_id.clone().unwrap();
                let started = Arc::new(Notify::new());
                let handler_started = Arc::clone(&started);
                let executor = tokio::spawn(async move {
                    running
                        .process(|item| async move {
                            handler_started.notify_one();
                            std::future::pending::<()>().await;
                            Ok::<i64, Box<dyn Error + Send + Sync>>(item)
                        })
                        .await
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                });
                started.notified().await;
                executor.abort();
                let _ = executor.await;
                running_id
            }
        };

        // Claimed but never started: not an interrupted delivery.
        claimer.enqueue(4).await.unwrap();
        let unstarted = claimer.claim_now().await.unwrap().expect("claimed");
        let unstarted_id = unstarted.msg_id.clone().unwrap();
        assert_eq!(
            final_pass
                .hand_back_interrupted(std::slice::from_ref(&unstarted_id), not_before)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            unstarted
                .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
                .await
                .unwrap(),
            Some(4)
        );

        let running_id = interrupt(&claimer, 5).await;
        let ids = std::slice::from_ref(&running_id);
        // Another consumer does not own it. Its own hands it back, and says
        // so again when asked again (a resend after a lost reply).
        assert_eq!(
            other.hand_back_interrupted(ids, not_before).await.unwrap(),
            0
        );
        for _ in 0..2 {
            assert_eq!(
                final_pass
                    .hand_back_interrupted(ids, not_before)
                    .await
                    .unwrap(),
                1
            );
        }
        // The entry is still pending, with its counted start, and nothing
        // reached the ordinary delayed set, which older workers promote.
        assert_eq!(
            final_pass.own_pending_ids("-", 10).await.unwrap(),
            vec![running_id.clone()]
        );
        let starts = |msg_id: &str| {
            let (client, key) = (client.clone(), claimer.attempts_key(msg_id));
            async move {
                let counter = admin_cmd(&client, redis::cmd("GET").arg(key)).await;
                redis::from_redis_value_ref::<i64>(&counter).unwrap()
            }
        };
        assert_eq!(starts(&running_id).await, 1);
        assert_eq!(card("ZCARD", other.delayed_key()).await, 0);
        assert_eq!(card("HLEN", other.delayed_entries_key()).await, 0);
        assert_eq!(card("ZCARD", other.interrupted_key()).await, 1);
        let entries = xlen(&client, &stream_key).await;

        // Not deliverable yet, even to a worker whose clock runs an hour
        // ahead: the server's clock decides, and the caller is told when to
        // look again on its own clock.
        assert!(other.claim_now().await.unwrap().is_none());
        let ahead_ms = now_ms() + 3_600_000;
        let (handled, next_due, taken_over) = promote(&other, ahead_ms).await;
        assert_eq!((handled, taken_over), (0, 0));
        let wait_ms = next_due.unwrap().parse::<i64>().unwrap() - ahead_ms;
        assert!((1..=1_500).contains(&wait_ms), "next check in {wait_ms}ms");
        assert_eq!(card("ZCARD", other.interrupted_key()).await, 1);
        assert!(other.own_pending_ids("-", 10).await.unwrap().is_empty());

        // Once due, the promoting claimer takes the entry itself and reads
        // it from its pending list at once: a reclaim, not a new message.
        tokio::time::sleep(not_before + Duration::from_millis(300)).await;
        let receiver = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());
        let lease = receiver.claim_now().await.unwrap().expect("taken over");
        assert_eq!(lease.msg_id.as_deref(), Some(running_id.as_str()));
        assert!(
            lease.reclaimed(),
            "it takes over from an unsettled delivery"
        );
        assert!(lease.timing().redelivered);
        assert_eq!(lease.prior_attempts(), 0, "nothing is carried");
        assert_eq!(xlen(&client, &stream_key).await, entries);
        assert_eq!(
            receiver.own_pending_ids("-", 10).await.unwrap(),
            vec![running_id.clone()]
        );
        assert!(
            final_pass
                .own_pending_ids("-", 10)
                .await
                .unwrap()
                .is_empty()
        );
        // The record is gone, and a second promotion does nothing.
        assert_eq!(card("ZCARD", other.interrupted_key()).await, 0);
        assert_eq!(card("HLEN", other.interrupted_entries_key()).await, 0);
        assert_eq!(promote(&other, now_ms()).await, (0, None, 0));
        assert_eq!(
            receiver.own_pending_ids("-", 10).await.unwrap(),
            vec![running_id.clone()]
        );

        // A shutdown before it starts leaves it pending, as any reclaim, and
        // its next start is counted on from the interrupted one.
        assert!(!lease.hand_back_unstarted().await.unwrap());
        assert_eq!(receiver.release_unstarted().await.unwrap(), 0);
        let lease = receiver.claim_now().await.unwrap().expect("still its own");
        assert!(lease.reclaimed());
        let runs = Arc::new(AtomicUsize::new(0));
        assert!(
            lease
                .process(|_| failing_handler(runs.clone()))
                .await
                .is_err()
        );
        assert_eq!(starts(&running_id).await, 2);
        let lease = receiver.claim_now().await.unwrap().expect("its retry");
        let item = lease
            .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
            .await
            .unwrap();
        assert_eq!(item, Some(5));
        assert_eq!(
            xpending_count(&client, &stream_key, DEFAULT_CONSUMER_GROUP).await,
            0
        );
        assert_eq!(xlen(&client, &stream_key).await, entries);

        // An entry redelivered before its time (here to a restarted consumer
        // of the same name, from its own pending list) is that delivery's:
        // the promotion only drops the record, and claims nothing.
        let rerun_id = interrupt(&claimer, 6).await;
        assert_eq!(
            final_pass
                .hand_back_interrupted(std::slice::from_ref(&rerun_id), soon)
                .await
                .unwrap(),
            1
        );
        let restarted = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
            .with_consumer_name(consumer.clone());
        let lease = restarted.claim_now().await.unwrap().expect("its own entry");
        assert_eq!(lease.msg_id.as_deref(), Some(rerun_id.as_str()));
        tokio::time::sleep(soon + Duration::from_millis(250)).await;
        let late = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone());
        assert!(late.claim_now().await.unwrap().is_none());
        assert_eq!(card("ZCARD", other.interrupted_key()).await, 0);
        assert_eq!(card("HLEN", other.interrupted_entries_key()).await, 0);
        assert!(late.own_pending_ids("-", 10).await.unwrap().is_empty());
        let item = lease
            .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
            .await
            .unwrap();
        assert_eq!(item, Some(6));

        // So is one whose entry was acknowledged, reclaimed by another
        // consumer, or deleted from the stream since.
        let mut stopped = Vec::new();
        for item in 7..=9 {
            let stopping = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
                .with_consumer_name(format!("w{item}-{}", Uuid::new_v4()));
            let msg_id = interrupt(&stopping, item).await;
            assert_eq!(
                stopping
                    .hand_back_interrupted(std::slice::from_ref(&msg_id), soon)
                    .await
                    .unwrap(),
                1
            );
            stopped.push((stopping, msg_id));
        }
        let [acked_id, reclaimed_id, deleted_id] = [0, 1, 2].map(|at: usize| stopped[at].1.clone());
        admin_cmd(
            &client,
            redis::cmd("XACK")
                .arg(&stream_key)
                .arg(DEFAULT_CONSUMER_GROUP)
                .arg(&acked_id),
        )
        .await;
        admin_cmd(
            &client,
            redis::cmd("XCLAIM")
                .arg(&stream_key)
                .arg(DEFAULT_CONSUMER_GROUP)
                .arg("janitor-of-another-worker")
                .arg(0)
                .arg(&reclaimed_id)
                .arg("JUSTID"),
        )
        .await;
        admin_cmd(
            &client,
            redis::cmd("XDEL").arg(&stream_key).arg(&deleted_id),
        )
        .await;
        tokio::time::sleep(soon + Duration::from_millis(250)).await;
        let (handled, next_due, taken_over) = promote(&late, now_ms()).await;
        assert_eq!((handled, next_due, taken_over), (3, None, 0));
        assert_eq!(card("ZCARD", other.interrupted_key()).await, 0);
        assert_eq!(card("HLEN", other.interrupted_entries_key()).await, 0);
        assert!(late.own_pending_ids("-", 10).await.unwrap().is_empty());
        // The deleted entry is still the stopped consumer's pending entry.
        assert_eq!(
            stopped[2].0.own_pending_ids("-", 10).await.unwrap(),
            vec![deleted_id.clone()]
        );

        cleanup(&client, &queue_name).await;
        for msg_id in [
            &running_id,
            &rerun_id,
            &acked_id,
            &reclaimed_id,
            &deleted_id,
        ] {
            admin_cmd(&client, redis::cmd("DEL").arg(claimer.attempts_key(msg_id))).await;
        }
    }

    /// Regression test for the busy-queue `IN_FLIGHT_RECHECK_MS` polling delay:
    /// when leases are already in flight on a concurrent claimer handle, the
    /// next `claim_blocking()` must park inside Redis on its dedicated
    /// `blocking_read_conn` so:
    ///   1. in-flight `keepalive.touch()`, `XACK` (`lease.process()`), and
    ///      `enqueue()` on `cached_conn` never stall behind `XREADGROUP BLOCK`,
    ///   2. fresh arrivals wake the parked claimer immediately (< 40 ms) instead
    ///      of sleeping on a 50 ms recheck timer.
    #[tokio::test]
    async fn in_flight_leases_do_not_delay_fresh_claim_or_block_ack_and_touch() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_inflight_blocking_{}", Uuid::new_v4());
        let queue = Arc::new(
            RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
                .with_read_batch_size(1),
        );

        queue.enqueue(1).await.unwrap();
        queue.enqueue(2).await.unwrap();
        let lease_a = queue.claim_blocking().await.unwrap().expect("claim 1");
        let lease_b = queue.claim_blocking().await.unwrap().expect("claim 2");
        let keepalive_a = lease_a.keepalive().expect("keepalive");

        // Park a claimer while both leases are still in flight.
        let claimer_queue = Arc::clone(&queue);
        let claimer = tokio::spawn(async move {
            loop {
                if let Some(lease) = claimer_queue.claim_blocking().await.unwrap() {
                    return (Instant::now(), lease);
                }
            }
        });

        // Wait until the claimer has entered blocking read on blocking_read_conn.
        tokio::time::timeout(Duration::from_secs(1), async {
            while !queue.use_blocking_read_conn.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("concurrent claimer should activate dedicated blocking read connection");
        tokio::time::sleep(Duration::from_millis(25)).await;

        // Keepalive touch and lease ACK must complete immediately on cached_conn
        // without waiting for the 250 ms XREADGROUP BLOCK to expire.
        let touch_started = Instant::now();
        assert_eq!(keepalive_a.touch().await.unwrap(), PendingTouch::Touched);
        assert!(
            touch_started.elapsed() < Duration::from_millis(100),
            "keepalive.touch() stalled behind XREADGROUP BLOCK ({:?})",
            touch_started.elapsed()
        );

        let ack_started = Instant::now();
        let got_a = lease_a
            .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
            .await
            .unwrap();
        assert_eq!(got_a, Some(1));
        assert!(
            ack_started.elapsed() < Duration::from_millis(100),
            "lease.process() / XACK stalled behind XREADGROUP BLOCK ({:?})",
            ack_started.elapsed()
        );

        // With lease_b still in flight, enqueuing item 3 on the same queue
        // handle must neither stall on blocking_read_conn nor wait out a poll
        // interval before the parked claimer wakes up.
        let enqueued_at = Instant::now();
        queue.enqueue(3).await.unwrap();
        let (claimed_at, lease_c) = tokio::time::timeout(Duration::from_secs(1), claimer)
            .await
            .expect("parked claimer should wake on fresh enqueue")
            .unwrap();
        let wake_latency = claimed_at.saturating_duration_since(enqueued_at);
        assert!(
            wake_latency < Duration::from_millis(40),
            "fresh arrival should wake parked XREADGROUP immediately while lease is in flight; waited {wake_latency:?}"
        );
        assert!(
            queue.blocking_read_conn.lock().await.is_some(),
            "dedicated blocking read connection should be open"
        );

        let got_c = lease_c
            .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
            .await
            .unwrap();
        assert_eq!(got_c, Some(3));
        let got_b = lease_b
            .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
            .await
            .unwrap();
        assert_eq!(got_b, Some(2));

        cleanup(&client, &queue_name).await;
    }

    /// Sequential single-lease consumers (such as `hot_task_worker` processor
    /// slots) never call `claim_blocking()` while a lease is in flight and
    /// must not open a second Redis connection.
    #[tokio::test]
    async fn sequential_consumer_keeps_single_redis_connection() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_single_conn_{}", Uuid::new_v4());
        let queue = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
            .with_read_batch_size(1);

        for i in 1..=3 {
            queue.enqueue(i).await.unwrap();
            let lease = queue.claim_blocking().await.unwrap().expect("claimed");
            let got = lease
                .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
                .await
                .unwrap();
            assert_eq!(got, Some(i));
        }

        assert!(
            !queue.use_blocking_read_conn.load(Ordering::Acquire),
            "sequential consumer must not opt into a second blocking connection"
        );
        assert!(
            queue.blocking_read_conn.lock().await.is_none(),
            "sequential consumer must keep blocking_read_conn unopened"
        );

        cleanup(&client, &queue_name).await;
    }

    /// A failed lease leaves its entry in the PEL without ACKing. Even while a
    /// sibling lease remains in flight and the claimer is parked in
    /// `XREADGROUP BLOCK`, the bounded `IN_FLIGHT_BLOCK_MS` window ensures the
    /// failed entry is redelivered promptly.
    #[tokio::test]
    async fn worker_error_retry_still_redelivers_while_sibling_is_in_flight() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_inflight_retry_{}", Uuid::new_v4());
        let queue = Arc::new(
            RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
                .with_read_batch_size(1),
        );

        queue.enqueue(10).await.unwrap();
        queue.enqueue(20).await.unwrap();
        let lease_hold = queue.claim_blocking().await.unwrap().expect("claim 10");
        let lease_fail = queue.claim_blocking().await.unwrap().expect("claim 20");

        let claimer_queue = Arc::clone(&queue);
        let claimer = tokio::spawn(async move {
            loop {
                if let Some(lease) = claimer_queue.claim_blocking().await.unwrap() {
                    return lease;
                }
            }
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        let err = lease_fail
            .process(|_| async move { Err::<i64, Box<dyn Error + Send + Sync>>("boom".into()) })
            .await
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<QueueProcessingError>(),
            Some(QueueProcessingError::WorkerError(_))
        ));

        let retried = tokio::time::timeout(Duration::from_secs(1), claimer)
            .await
            .expect("failed lease must be redelivered within IN_FLIGHT_BLOCK_MS")
            .unwrap();
        assert!(retried.reclaimed(), "PEL retry must be marked reclaimed");
        let got = retried
            .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
            .await
            .unwrap();
        assert_eq!(got, Some(20));

        let got_hold = lease_hold
            .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
            .await
            .unwrap();
        assert_eq!(got_hold, Some(10));

        cleanup(&client, &queue_name).await;
    }

    /// Cancelling a parked `claim_blocking()` mid-`XREADGROUP BLOCK` must mark
    /// the connection broken so the next claim reconnects immediately rather
    /// than queuing behind the still-blocked command on Redis.
    #[tokio::test]
    async fn cancelled_blocking_read_evicts_connection() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_cancel_block_{}", Uuid::new_v4());
        let queue = RedisStreamQueue::<i64>::new(client.clone(), queue_name.clone())
            .with_read_batch_size(1);
        queue.ensure_consumer_group().await.unwrap();

        // Park inside XREADGROUP BLOCK 5000, then cancel after 40 ms.
        assert!(
            tokio::time::timeout(Duration::from_millis(40), queue.claim_blocking())
                .await
                .is_err(),
            "empty queue claim_blocking should time out"
        );
        assert!(
            queue
                .cached_conn
                .lock()
                .await
                .as_ref()
                .is_some_and(SharedRedisConn::is_broken),
            "cancelled blocking read must mark its connection broken"
        );

        // Next enqueue + claim must succeed right away instead of waiting 5s.
        queue.enqueue(99).await.unwrap();
        let lease = tokio::time::timeout(Duration::from_millis(500), queue.claim_blocking())
            .await
            .expect("next claim after cancellation must not stall behind old BLOCK")
            .unwrap()
            .expect("enqueued item should be claimed");
        let got = lease
            .process(|item| async move { Ok::<i64, Box<dyn Error + Send + Sync>>(item) })
            .await
            .unwrap();
        assert_eq!(got, Some(99));

        cleanup(&client, &queue_name).await;
    }

    /// NOGROUP recovery must also work without deadlock when `read_fresh` runs
    /// on the dedicated `blocking_read_conn`.
    #[tokio::test]
    async fn nogroup_recovery_does_not_deadlock_blocking_read_conn() {
        let Some(client) = try_client().await else {
            eprintln!("skipping: Redis not available");
            return;
        };
        let queue_name = format!("test_stream_nogroup_blocking_{}", Uuid::new_v4());
        let stream_key = format!("{{{}}}", queue_name);
        let queue = RedisStreamQueue::<String>::new(client.clone(), queue_name.clone());
        queue.use_blocking_read_conn.store(true, Ordering::Release);

        queue.enqueue("first".to_string()).await.unwrap();
        let lease = queue.claim_blocking().await.unwrap().unwrap();
        lease
            .process(|item| async move { Ok::<String, Box<dyn Error + Send + Sync>>(item) })
            .await
            .unwrap();

        admin_cmd(&client, redis::cmd("DEL").arg(&stream_key)).await;

        let batch = tokio::time::timeout(Duration::from_secs(2), queue.read_fresh(1, 50))
            .await
            .expect("NOGROUP recovery on blocking_read_conn must not deadlock")
            .expect("recovery should recreate the group and retry the blocking read");
        assert!(batch.is_empty());

        cleanup(&client, &queue_name).await;
    }
}
