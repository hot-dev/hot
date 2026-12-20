//! Billing-account request limits and connection admission.
//!
//! Request RPS uses one atomic counter per account in fixed one-second windows,
//! shared by sibling organizations and API replicas. All enforced routes use
//! Redis when configured and the database otherwise. Redis failures return 503
//! so a second counter cannot grant an additional budget. Immutable env ownership
//! and root entitlement caches avoid repeated feature reads. In-flight and SSE
//! connection counters are additionally enforced per process and credential.
//! Those limits protect each replica's own sockets and memory, so they stay
//! process-local: with N API replicas behind a load balancer, an account can
//! hold up to N times the per-org and per-credential limits. Size them per
//! replica. A shared counter would need leases to recover from crashed
//! replicas and would add a Valkey round trip to every admission.
//! In enforce mode, accounting lookup failures deny admission rather than
//! bypassing the quota. Observe mode (public ingress default) only estimates
//! per process: it never consumes the shared counter and never rejects.

use ahash::AHashMap;
use axum::{
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use hot::db::env::Env;
use hot::db::features::Features;
use hot::val::Val;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::ApiStateData;
use crate::auth::{AuthContext, BillingRootOrg};
use crate::models::ApiErrorResponse;

// ============================================================================
// Env → Org cache (rarely changes, no TTL)
// ============================================================================

const MAX_ENV_TO_ORG_ENTRIES: usize = 50_000;
const MAX_FEATURES_CACHE_ENTRIES: usize = 10_000;

struct EnvToOrgCache {
    cache: Mutex<AHashMap<Uuid, Uuid>>,
}

impl EnvToOrgCache {
    fn new() -> Self {
        Self {
            cache: Mutex::new(AHashMap::new()),
        }
    }

    fn get(&self, env_id: &Uuid) -> Option<Uuid> {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(env_id)
            .copied()
    }

    fn insert(&self, env_id: Uuid, org_id: Uuid) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= MAX_ENV_TO_ORG_ENTRIES && !cache.contains_key(&env_id) {
            let drop_count = (cache.len() / 4).max(1);
            let keys: Vec<Uuid> = cache.keys().take(drop_count).copied().collect();
            for key in keys {
                cache.remove(&key);
            }
        }
        cache.insert(env_id, org_id);
    }
}

// ============================================================================
// Features cache (with TTL)
// ============================================================================

struct FeaturesEntry {
    rate_limit_rps: i64,
    fetched_at: Instant,
}

struct FeaturesCache {
    cache: Mutex<AHashMap<Uuid, FeaturesEntry>>,
    ttl: Duration,
}

impl FeaturesCache {
    fn new(ttl: Duration) -> Self {
        Self {
            cache: Mutex::new(AHashMap::new()),
            ttl,
        }
    }

    fn get(&self, org_id: &Uuid) -> Option<i64> {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.get(org_id).and_then(|entry| {
            if entry.fetched_at.elapsed() < self.ttl {
                Some(entry.rate_limit_rps)
            } else {
                None
            }
        })
    }

    fn insert(&self, org_id: Uuid, rate_limit_rps: i64) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= MAX_FEATURES_CACHE_ENTRIES && !cache.contains_key(&org_id) {
            let ttl = self.ttl;
            cache.retain(|_, entry| entry.fetched_at.elapsed() < ttl);
            if cache.len() >= MAX_FEATURES_CACHE_ENTRIES {
                let mut timestamps: Vec<Instant> = cache.values().map(|e| e.fetched_at).collect();
                let evict_idx = (timestamps.len() / 4).max(1).min(timestamps.len() - 1);
                let (_, cutoff, _) = timestamps.select_nth_unstable(evict_idx);
                let cutoff = *cutoff;
                cache.retain(|_, entry| entry.fetched_at > cutoff);
            }
        }
        cache.insert(
            org_id,
            FeaturesEntry {
                rate_limit_rps,
                fetched_at: Instant::now(),
            },
        );
    }
}

// ============================================================================
// Sliding window rate limiter (per org, 1-second window)
// ============================================================================

struct SlidingWindowLimiter {
    windows: Mutex<AHashMap<Uuid, VecDeque<Instant>>>,
    window_duration: Duration,
    last_sweep: Mutex<Instant>,
}

/// How often to sweep stale entries from the windows map.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Remove org entries whose newest request is older than this.
const STALE_THRESHOLD: Duration = Duration::from_secs(300); // 5 minutes

const DEFAULT_PUBLIC_ORG_INFLIGHT_LIMIT: i64 = 50;
const DEFAULT_SSE_PER_CREDENTIAL_LIMIT: i64 = 128;
const DEFAULT_SSE_PER_ORG_LIMIT: i64 = 1_024;
const DEFAULT_SSE_GLOBAL_LIMIT: i64 = 10_000;

impl SlidingWindowLimiter {
    fn new() -> Self {
        Self {
            windows: Mutex::new(AHashMap::new()),
            window_duration: Duration::from_secs(1),
            last_sweep: Mutex::new(Instant::now()),
        }
    }

    /// Check if a request from the given org is allowed.
    /// Returns `Ok(())` if allowed, `Err(retry_after_secs)` if rate limited.
    ///
    /// Also performs periodic eviction of stale org entries to prevent
    /// unbounded memory growth from inactive orgs.
    fn check(&self, org_id: &Uuid, max_rps: i64) -> Result<(), f64> {
        if max_rps < 0 {
            return Ok(());
        }
        if max_rps == 0 {
            return Err(1.0);
        }
        let mut windows = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let cutoff = now.checked_sub(self.window_duration);

        // Periodic sweep: remove stale org entries to prevent unbounded memory growth
        {
            let mut last_sweep = self.last_sweep.lock().unwrap_or_else(|e| e.into_inner());
            if now.duration_since(*last_sweep) >= SWEEP_INTERVAL {
                if let Some(stale_cutoff) = now.checked_sub(STALE_THRESHOLD) {
                    windows.retain(|_, deque| {
                        // Keep entries that have recent requests or are non-empty with fresh data
                        deque.back().is_some_and(|t| *t >= stale_cutoff)
                    });
                }
                *last_sweep = now;
            }
        }

        let window = windows.entry(*org_id).or_default();

        // Evict expired entries from this org's window
        if let Some(cutoff) = cutoff {
            while window.front().is_some_and(|t| *t < cutoff) {
                window.pop_front();
            }
        }

        if window.len() >= max_rps as usize {
            let oldest = window.front().unwrap();
            let retry_after =
                self.window_duration.as_secs_f64() - now.duration_since(*oldest).as_secs_f64();
            return Err(retry_after.max(0.1));
        }

        window.push_back(now);
        Ok(())
    }
}

// ============================================================================
// Global state (lazy-initialized singleton)
// ============================================================================

struct RateLimitState {
    env_to_org: EnvToOrgCache,
    features: FeaturesCache,
    inflight: InFlightLimiter,
    sse_connections: SseConnectionLimiter,
    /// Per-process estimate for observe mode, which must not consume the
    /// shared account budget that authenticated API traffic enforces.
    observed: SlidingWindowLimiter,
}

static STATE: once_cell::sync::Lazy<RateLimitState> =
    once_cell::sync::Lazy::new(|| RateLimitState {
        env_to_org: EnvToOrgCache::new(),
        features: FeaturesCache::new(Duration::from_secs(60)),
        inflight: InFlightLimiter::new(),
        sse_connections: SseConnectionLimiter::new(),
        observed: SlidingWindowLimiter::new(),
    });

// ============================================================================
// In-flight limiter (per org)
// ============================================================================

struct InFlightLimiter {
    counts: Mutex<AHashMap<Uuid, usize>>,
}

impl InFlightLimiter {
    fn new() -> Self {
        Self {
            counts: Mutex::new(AHashMap::new()),
        }
    }

    fn try_acquire(&'static self, org_id: Uuid, max: usize) -> Result<InFlightGuard, usize> {
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        let count = counts.entry(org_id).or_default();
        if *count >= max {
            return Err(*count);
        }
        *count += 1;
        Ok(InFlightGuard {
            org_id,
            limiter: self,
        })
    }

    fn release(&self, org_id: &Uuid) {
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = counts.get_mut(org_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(org_id);
            }
        }
    }
}

/// RAII guard that releases an in-flight slot when the request completes.
pub struct InFlightGuard {
    org_id: Uuid,
    limiter: &'static InFlightLimiter,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.limiter.release(&self.org_id);
    }
}

// ============================================================================
// Active SSE connection limiter
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct SseConnectionLimits {
    per_credential: usize,
    per_org: usize,
    global: usize,
}

impl SseConnectionLimits {
    fn from_conf(conf: &Val) -> Self {
        fn configured_limit(conf: &Val, key: &str, default: i64) -> usize {
            conf.get_int_or_default(key, default).max(0) as usize
        }

        Self {
            per_credential: configured_limit(
                conf,
                "api.sse-per-credential-connection-limit",
                DEFAULT_SSE_PER_CREDENTIAL_LIMIT,
            ),
            per_org: configured_limit(
                conf,
                "api.sse-per-org-connection-limit",
                DEFAULT_SSE_PER_ORG_LIMIT,
            ),
            global: configured_limit(
                conf,
                "api.sse-global-connection-limit",
                DEFAULT_SSE_GLOBAL_LIMIT,
            ),
        }
    }
}

#[derive(Default)]
struct SseConnectionCounts {
    per_credential: AHashMap<Uuid, usize>,
    per_org: AHashMap<Uuid, usize>,
    global: usize,
}

struct SseConnectionLimiter {
    counts: Mutex<SseConnectionCounts>,
}

impl SseConnectionLimiter {
    fn new() -> Self {
        Self {
            counts: Mutex::new(SseConnectionCounts::default()),
        }
    }

    fn acquire(
        &'static self,
        credential_id: Uuid,
        org_id: Uuid,
        limits: SseConnectionLimits,
        mode: PublicRateLimitMode,
        context: &'static str,
    ) -> Result<SseConnectionGuard, RateLimitExceeded> {
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        let credential_count = counts
            .per_credential
            .get(&credential_id)
            .copied()
            .unwrap_or_default();
        let org_count = counts.per_org.get(&org_id).copied().unwrap_or_default();
        let exceeded = [
            (limits.per_credential, credential_count, "credential"),
            (limits.per_org, org_count, "organization"),
            (limits.global, counts.global, "global"),
        ]
        .into_iter()
        .find(|(limit, current, _)| *limit > 0 && *current >= *limit);

        if let Some((limit, current, scope)) = exceeded {
            tracing::warn!(
                context,
                credential_id = %credential_id,
                org_id = %org_id,
                scope,
                current,
                limit,
                enforced = mode == PublicRateLimitMode::Enforce,
                "Active SSE connection limit hit"
            );
            if mode == PublicRateLimitMode::Enforce {
                return Err(RateLimitExceeded::rate_limited(
                    1,
                    format!("Too many active SSE connections for this {}", scope),
                ));
            }
        }

        *counts.per_credential.entry(credential_id).or_default() += 1;
        *counts.per_org.entry(org_id).or_default() += 1;
        counts.global += 1;
        Ok(SseConnectionGuard {
            credential_id,
            org_id,
            limiter: self,
        })
    }

    fn release(&self, credential_id: &Uuid, org_id: &Uuid) {
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        decrement_and_remove(&mut counts.per_credential, credential_id);
        decrement_and_remove(&mut counts.per_org, org_id);
        counts.global = counts.global.saturating_sub(1);
    }
}

fn decrement_and_remove(counts: &mut AHashMap<Uuid, usize>, id: &Uuid) {
    if let Some(count) = counts.get_mut(id) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            counts.remove(id);
        }
    }
}

/// RAII guard held by the response body, so disconnects and cancellation
/// release all active-connection counters.
pub struct SseConnectionGuard {
    credential_id: Uuid,
    org_id: Uuid,
    limiter: &'static SseConnectionLimiter,
}

impl Drop for SseConnectionGuard {
    fn drop(&mut self) {
        self.limiter.release(&self.credential_id, &self.org_id);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicRateLimitMode {
    Observe,
    Enforce,
}

impl PublicRateLimitMode {
    pub fn from_conf(conf: &Val) -> Self {
        match conf
            .get_str_or_default("api.public-org-rate-limit-mode", "observe")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "enforce" => Self::Enforce,
            _ => Self::Observe,
        }
    }

    fn sse_from_conf(conf: &Val) -> Self {
        match conf
            .get_str_or_default("api.sse-connection-limit-mode", "observe")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "enforce" => Self::Enforce,
            _ => Self::Observe,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RateLimitExceeded {
    pub retry_after_secs: u64,
    pub message: String,
    /// True when admission failed due to a transient backend/database error
    /// rather than an actual quota hit (served as 503 instead of 429).
    pub unavailable: bool,
}

impl RateLimitExceeded {
    pub fn rate_limited(retry_after_secs: u64, message: impl Into<String>) -> Self {
        Self {
            retry_after_secs,
            message: message.into(),
            unavailable: false,
        }
    }

    pub fn unavailable(retry_after_secs: u64, message: impl Into<String>) -> Self {
        Self {
            retry_after_secs,
            message: message.into(),
            unavailable: true,
        }
    }

    pub fn status_code(&self) -> StatusCode {
        if self.unavailable {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::TOO_MANY_REQUESTS
        }
    }
}

pub fn rate_limit_error_body(exceeded: RateLimitExceeded) -> ApiErrorResponse {
    let code = if exceeded.unavailable {
        "service_unavailable"
    } else {
        "rate_limit_exceeded"
    };
    ApiErrorResponse::new(
        code,
        format!(
            "{} Retry after {} seconds.",
            exceeded.message, exceeded.retry_after_secs
        ),
    )
    .with_retry_after(exceeded.retry_after_secs)
}

pub fn rate_limit_response(exceeded: RateLimitExceeded) -> Response {
    let status = exceeded.status_code();
    let retry_after_secs = exceeded.retry_after_secs;
    (
        status,
        [("Retry-After", retry_after_secs.to_string())],
        axum::Json(rate_limit_error_body(exceeded)),
    )
        .into_response()
}

async fn org_rate_limit_rps(
    db: &hot::db::DatabasePool,
    org_id: &Uuid,
) -> Result<i64, hot::db::subscription::PlanError> {
    if let Some(rps) = STATE.features.get(org_id) {
        return Ok(rps);
    }

    let features = Features::try_resolve_for_org(db, org_id).await?;
    let rps = features.rate_limit_rps();
    STATE.features.insert(*org_id, rps);
    Ok(rps)
}

async fn acquire_account_request_with_backend(
    db: &hot::db::DatabasePool,
    conf: &Val,
    root_id: &Uuid,
    rate_limit_rps: i64,
) -> Result<bool, RateLimitExceeded> {
    if rate_limit_rps < 0 {
        return Ok(true);
    }
    if rate_limit_rps == 0 {
        return Ok(false);
    }
    let redis_uri = conf.get_str_or_default("redis.uri", "");
    if !redis_uri.is_empty() && redis_uri != "null" {
        return hot::redis::try_acquire_account_request_redis(
            &redis_uri,
            conf.get_bool_or_default("redis.cluster", false),
            *root_id,
            rate_limit_rps,
        )
        .await
        .map_err(|_| {
            tracing::warn!(%root_id, "Redis account request counter unavailable");
            RateLimitExceeded::unavailable(
                1,
                "Account request accounting is temporarily unavailable",
            )
        });
    }
    hot::db::Org::try_acquire_account_request(db, root_id, rate_limit_rps)
        .await
        .map_err(|_| {
            RateLimitExceeded::unavailable(
                1,
                "Account request accounting is temporarily unavailable",
            )
        })
}

async fn check_root_rate_limit_enforced(
    db: &hot::db::DatabasePool,
    conf: &Val,
    root_id: &Uuid,
    context: &'static str,
) -> Result<(), RateLimitExceeded> {
    let rate_limit_rps = org_rate_limit_rps(db, root_id)
        .await
        .map_err(|_| RateLimitExceeded::unavailable(1, "Unable to load account rate limit"))?;
    let admitted = acquire_account_request_with_backend(db, conf, root_id, rate_limit_rps).await?;
    if admitted {
        return Ok(());
    }
    tracing::debug!(context, %root_id, "Account RPS limit reached");
    Err(RateLimitExceeded::rate_limited(
        1,
        "Account rate limit exceeded",
    ))
}

pub async fn check_org_rate_limit(
    db: &hot::db::DatabasePool,
    conf: &Val,
    org_id: &Uuid,
    mode: PublicRateLimitMode,
    context: &'static str,
) -> Result<(), RateLimitExceeded> {
    if mode == PublicRateLimitMode::Observe {
        // Observe mode only reports. Anonymous public traffic must not drain
        // the shared counter that enforces the API budget for the root and
        // every sibling, and an accounting failure must not reject requests.
        let Ok(root_id) = hot::db::Org::billing_owner_id_for(db, org_id).await else {
            return Ok(());
        };
        let Ok(rate_limit_rps) = org_rate_limit_rps(db, &root_id).await else {
            return Ok(());
        };
        if STATE.observed.check(&root_id, rate_limit_rps).is_err() {
            tracing::warn!(context, %org_id, %root_id, "Account RPS limit would have been hit");
        }
        return Ok(());
    }
    let root_id = hot::db::Org::billing_owner_id_for(db, org_id)
        .await
        .map_err(|_| {
            RateLimitExceeded::unavailable(1, "Unable to resolve account request budget")
        })?;
    check_root_rate_limit_enforced(db, conf, &root_id, context).await
}

pub async fn check_public_org_inflight(
    db: &hot::db::DatabasePool,
    conf: &Val,
    org_id: &Uuid,
    context: &'static str,
) -> Result<Option<InFlightGuard>, RateLimitExceeded> {
    let root_id = hot::db::Org::billing_owner_id_for(db, org_id)
        .await
        .map_err(|_| {
            RateLimitExceeded::unavailable(1, "Unable to resolve account connection budget")
        })?;
    let org_id = &root_id;
    let rate_limit_rps = org_rate_limit_rps(db, org_id).await.map_err(|_| {
        RateLimitExceeded::unavailable(1, "Unable to load account connection budget")
    })?;
    if rate_limit_rps < 0 {
        return Ok(None);
    }

    let configured = conf.get_int_or_default(
        "api.public-org-inflight-limit",
        DEFAULT_PUBLIC_ORG_INFLIGHT_LIMIT,
    );
    if configured <= 0 {
        return Ok(None);
    }

    match STATE.inflight.try_acquire(*org_id, configured as usize) {
        Ok(guard) => Ok(Some(guard)),
        Err(current) => {
            tracing::warn!(
                context,
                org_id = %org_id,
                current,
                limit = configured,
                "Public org in-flight limit hit"
            );
            Err(RateLimitExceeded::rate_limited(
                1,
                "Too many requests are currently running for this organization",
            ))
        }
    }
}

pub async fn acquire_sse_connection(
    db: &hot::db::DatabasePool,
    conf: &Val,
    auth: &AuthContext,
    context: &'static str,
) -> Result<SseConnectionGuard, RateLimitExceeded> {
    let env_id = auth.env_id();
    let mode = PublicRateLimitMode::sse_from_conf(conf);
    let org_id = if let Some(org_id) = STATE.env_to_org.get(&env_id) {
        org_id
    } else {
        match Env::get_env(db, &env_id).await {
            Ok(env) => {
                STATE.env_to_org.insert(env_id, env.org_id);
                env.org_id
            }
            Err(e) => {
                tracing::warn!(
                    context,
                    %env_id,
                    error = %e,
                    enforced = mode == PublicRateLimitMode::Enforce,
                    "Could not resolve organization for SSE connection accounting"
                );
                if mode == PublicRateLimitMode::Enforce {
                    return Err(RateLimitExceeded::unavailable(
                        1,
                        "Unable to account for this SSE connection",
                    ));
                }
                // Observe mode must preserve successful SSE behavior. The nil
                // scope still accounts global and per-credential connections.
                Uuid::nil()
            }
        }
    };

    let org_id = match hot::db::Org::billing_owner_id_for(db, &org_id).await {
        Ok(root_id) => root_id,
        // Observe mode keeps the nil account scope rather than rejecting.
        Err(_) if mode == PublicRateLimitMode::Observe => Uuid::nil(),
        Err(_) => {
            return Err(RateLimitExceeded::unavailable(
                1,
                "Unable to resolve account SSE budget",
            ));
        }
    };

    STATE.sse_connections.acquire(
        auth.credential_id(),
        org_id,
        SseConnectionLimits::from_conf(conf),
        mode,
        context,
    )
}

// ============================================================================
// Middleware
// ============================================================================

/// Per-org rate limiting middleware. Runs AFTER auth middleware (needs `AuthContext`).
///
/// Enforces per-org RPS limits from the subscription plan's `rate_limit_rps` feature.
/// Returns 429 Too Many Requests with `Retry-After` header when the limit is exceeded.
pub async fn rate_limit_middleware(
    State((db, _storage, conf, _stream_pubsub)): State<ApiStateData>,
    request: Request,
    next: Next,
) -> Response {
    // Get AuthContext (inserted by auth middleware)
    let auth_ctx = match request.extensions().get::<AuthContext>() {
        Some(ctx) => ctx,
        None => return next.run(request).await,
    };

    // Fast path: reuse `BillingRootOrg` already resolved during authentication
    // (saves both `Env::get_env` and `Org::billing_owner_id_for` PG queries).
    if let Some(BillingRootOrg(root_id)) = request.extensions().get::<BillingRootOrg>().copied() {
        if let Err(exceeded) = check_root_rate_limit_enforced(&db, &conf, &root_id, "api-v1").await
        {
            return rate_limit_response(exceeded);
        }
        return next.run(request).await;
    }

    let env_id = auth_ctx.env_id();

    // Resolve org_id from env_id (cached, essentially permanent)
    let org_id = if let Some(org_id) = STATE.env_to_org.get(&env_id) {
        org_id
    } else {
        match Env::get_env(&db, &env_id).await {
            Ok(env) => {
                STATE.env_to_org.insert(env_id, env.org_id);
                env.org_id
            }
            Err(_) => {
                return rate_limit_response(RateLimitExceeded::unavailable(
                    1,
                    "Unable to resolve account request budget",
                ));
            }
        }
    };

    let root_id = match hot::db::Org::billing_owner_id_for(&db, &org_id).await {
        Ok(root_id) => root_id,
        Err(_) => {
            return rate_limit_response(RateLimitExceeded::unavailable(
                1,
                "Unable to resolve account request budget",
            ));
        }
    };
    if let Err(exceeded) = check_root_rate_limit_enforced(&db, &conf, &root_id, "api-v1").await {
        return rate_limit_response(exceeded);
    }

    next.run(request).await
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    async fn memory_db() -> hot::db::DatabasePool {
        hot::db::test_db().await
    }

    async fn seed_org(db: &hot::db::DatabasePool, org_id: Uuid) {
        hot::db::Org::insert_org(
            db,
            &org_id,
            "Root",
            &format!("root-{org_id}"),
            "organization",
            &Uuid::new_v4(),
        )
        .await
        .unwrap();
    }

    #[test]
    fn test_sliding_window_allows_within_limit() {
        let limiter = SlidingWindowLimiter::new();
        let org_id = Uuid::new_v4();

        // Should allow up to max_rps requests
        for _ in 0..10 {
            assert!(limiter.check(&org_id, 10).is_ok());
        }
    }

    #[test]
    fn test_sliding_window_rejects_over_limit() {
        let limiter = SlidingWindowLimiter::new();
        let org_id = Uuid::new_v4();

        // Fill up the window
        for _ in 0..5 {
            assert!(limiter.check(&org_id, 5).is_ok());
        }

        // Next request should be rejected
        let result = limiter.check(&org_id, 5);
        assert!(result.is_err());
        let retry_after = result.unwrap_err();
        assert!(retry_after > 0.0);
        assert!(retry_after <= 1.0);
    }

    #[test]
    fn test_sliding_window_separate_orgs() {
        let limiter = SlidingWindowLimiter::new();
        let org_a = Uuid::new_v4();
        let org_b = Uuid::new_v4();

        // Fill up org_a
        for _ in 0..3 {
            assert!(limiter.check(&org_a, 3).is_ok());
        }
        assert!(limiter.check(&org_a, 3).is_err());

        // org_b should still be allowed
        assert!(limiter.check(&org_b, 3).is_ok());
    }

    #[test]
    fn test_env_to_org_cache() {
        let cache = EnvToOrgCache::new();
        let env_id = Uuid::new_v4();
        let org_id = Uuid::new_v4();

        assert!(cache.get(&env_id).is_none());
        cache.insert(env_id, org_id);
        assert_eq!(cache.get(&env_id), Some(org_id));
    }

    #[test]
    fn test_features_cache_with_ttl() {
        let cache = FeaturesCache::new(Duration::from_millis(50));
        let org_id = Uuid::new_v4();

        cache.insert(org_id, 100);
        assert_eq!(cache.get(&org_id), Some(100));

        // After TTL expires, entry should be stale
        std::thread::sleep(Duration::from_millis(60));
        assert!(cache.get(&org_id).is_none());
    }

    #[test]
    fn rate_limit_error_body_includes_retry_after() {
        let body = rate_limit_error_body(RateLimitExceeded::rate_limited(3, "Rate limit exceeded"));

        assert_eq!(body.error.code, "rate_limit_exceeded");
        assert_eq!(body.error.retry_after, Some(3));
        assert!(body.error.message.contains("Retry after 3 seconds."));
    }

    #[test]
    fn public_rate_limit_mode_defaults_to_observe() {
        let empty = Val::map_empty();
        assert_eq!(
            PublicRateLimitMode::from_conf(&empty),
            PublicRateLimitMode::Observe
        );

        let enforce = hot::val!({
            "api": {
                "public-org-rate-limit-mode": "enforce",
            },
        });
        assert_eq!(
            PublicRateLimitMode::from_conf(&enforce),
            PublicRateLimitMode::Enforce
        );
    }

    #[test]
    fn inflight_limiter_releases_on_drop() {
        let limiter = Box::leak(Box::new(InFlightLimiter::new()));
        let org_id = Uuid::new_v4();

        let guard = limiter.try_acquire(org_id, 1).unwrap();
        assert!(limiter.try_acquire(org_id, 1).is_err());
        drop(guard);
        assert!(limiter.try_acquire(org_id, 1).is_ok());
    }

    #[test]
    fn sse_limits_default_to_observe_with_high_caps() {
        let conf = Val::map_empty();
        let limits = SseConnectionLimits::from_conf(&conf);

        assert_eq!(
            PublicRateLimitMode::sse_from_conf(&conf),
            PublicRateLimitMode::Observe
        );
        assert_eq!(limits.per_credential, 128);
        assert_eq!(limits.per_org, 1_024);
        assert_eq!(limits.global, 10_000);
    }

    #[test]
    fn sse_enforcement_accounts_scopes_and_releases_on_drop() {
        let limiter = Box::leak(Box::new(SseConnectionLimiter::new()));
        let credential_id = Uuid::new_v4();
        let other_credential_id = Uuid::new_v4();
        let org_id = Uuid::new_v4();
        let limits = SseConnectionLimits {
            per_credential: 1,
            per_org: 2,
            global: 3,
        };

        let first = limiter
            .acquire(
                credential_id,
                org_id,
                limits,
                PublicRateLimitMode::Enforce,
                "test",
            )
            .unwrap();
        assert!(
            limiter
                .acquire(
                    credential_id,
                    org_id,
                    limits,
                    PublicRateLimitMode::Enforce,
                    "test",
                )
                .is_err()
        );
        let second = limiter
            .acquire(
                other_credential_id,
                org_id,
                limits,
                PublicRateLimitMode::Enforce,
                "test",
            )
            .unwrap();
        assert!(
            limiter
                .acquire(
                    Uuid::new_v4(),
                    org_id,
                    limits,
                    PublicRateLimitMode::Enforce,
                    "test",
                )
                .is_err()
        );

        drop(first);
        assert!(
            limiter
                .acquire(
                    credential_id,
                    Uuid::new_v4(),
                    limits,
                    PublicRateLimitMode::Enforce,
                    "test",
                )
                .is_ok()
        );
        drop(second);
    }

    #[test]
    fn sse_observe_mode_accounts_connections_above_limit() {
        let limiter = Box::leak(Box::new(SseConnectionLimiter::new()));
        let credential_id = Uuid::new_v4();
        let org_id = Uuid::new_v4();
        let limits = SseConnectionLimits {
            per_credential: 1,
            per_org: 1,
            global: 1,
        };

        let first = limiter
            .acquire(
                credential_id,
                org_id,
                limits,
                PublicRateLimitMode::Observe,
                "test",
            )
            .unwrap();
        let second = limiter
            .acquire(
                credential_id,
                org_id,
                limits,
                PublicRateLimitMode::Observe,
                "test",
            )
            .expect("observe mode must preserve successful SSE responses");

        let counts = limiter.counts.lock().unwrap();
        assert_eq!(counts.global, 2);
        assert_eq!(counts.per_credential.get(&credential_id), Some(&2));
        drop(counts);
        drop((first, second));
        assert_eq!(limiter.counts.lock().unwrap().global, 0);
    }

    #[tokio::test]
    async fn public_org_rps_observe_allows_would_block() {
        let db = memory_db().await;
        let org_id = Uuid::new_v4();
        seed_org(&db, org_id).await;
        STATE.features.insert(org_id, 1);

        assert!(
            check_org_rate_limit(
                &db,
                &Val::Null,
                &org_id,
                PublicRateLimitMode::Observe,
                "test"
            )
            .await
            .is_ok()
        );
        assert!(
            check_org_rate_limit(
                &db,
                &Val::Null,
                &org_id,
                PublicRateLimitMode::Observe,
                "test"
            )
            .await
            .is_ok(),
            "observe mode should log but allow over-limit requests"
        );
    }

    #[tokio::test]
    async fn public_org_rps_observe_does_not_consume_enforced_budget() {
        let db = memory_db().await;
        let org_id = Uuid::new_v4();
        seed_org(&db, org_id).await;
        STATE.features.insert(org_id, 1);

        for _ in 0..5 {
            check_org_rate_limit(
                &db,
                &Val::Null,
                &org_id,
                PublicRateLimitMode::Observe,
                "test",
            )
            .await
            .expect("observe mode never rejects");
        }
        assert!(
            check_org_rate_limit(
                &db,
                &Val::Null,
                &org_id,
                PublicRateLimitMode::Enforce,
                "test"
            )
            .await
            .is_ok(),
            "anonymous observed traffic must leave the account budget intact"
        );
    }

    #[tokio::test]
    async fn public_org_rps_observe_allows_unresolvable_account() {
        let db = memory_db().await;
        assert!(
            check_org_rate_limit(
                &db,
                &Val::Null,
                &Uuid::new_v4(),
                PublicRateLimitMode::Observe,
                "test"
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn enforced_routes_share_redis_failure_without_spending_database_budget() {
        let db = memory_db().await;
        let root = Uuid::new_v4();
        seed_org(&db, root).await;
        STATE.features.insert(root, 1);
        let conf = hot::val!({"redis": {"uri": "invalid://unavailable"}});

        let api = check_root_rate_limit_enforced(&db, &conf, &root, "api-v1")
            .await
            .unwrap_err();
        let org = check_org_rate_limit(&db, &conf, &root, PublicRateLimitMode::Enforce, "org-api")
            .await
            .unwrap_err();
        assert_eq!(api.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(org.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        check_org_rate_limit(&db, &conf, &root, PublicRateLimitMode::Observe, "webhook")
            .await
            .expect("observe mode must remain available");
        check_root_rate_limit_enforced(&db, &Val::Null, &root, "api-v1")
            .await
            .expect("the database budget must remain untouched");
    }

    #[tokio::test]
    async fn public_org_rps_enforce_blocks() {
        let db = memory_db().await;
        let org_id = Uuid::new_v4();
        seed_org(&db, org_id).await;
        STATE.features.insert(org_id, 1);

        assert!(
            check_org_rate_limit(
                &db,
                &Val::Null,
                &org_id,
                PublicRateLimitMode::Enforce,
                "test"
            )
            .await
            .is_ok()
        );
        let err = check_org_rate_limit(
            &db,
            &Val::Null,
            &org_id,
            PublicRateLimitMode::Enforce,
            "test",
        )
        .await
        .expect_err("enforce mode should block over-limit requests");
        assert_eq!(err.message, "Account rate limit exceeded");
        assert!(err.retry_after_secs >= 1);
    }

    #[tokio::test]
    async fn public_org_inflight_helper_blocks_and_releases() {
        let db = memory_db().await;
        let org_id = Uuid::new_v4();
        seed_org(&db, org_id).await;
        STATE.features.insert(org_id, 1);
        let conf = hot::val!({
            "api": {
                "public-org-inflight-limit": 1,
            },
        });

        let guard = check_public_org_inflight(&db, &conf, &org_id, "test")
            .await
            .expect("first acquire should not error")
            .expect("limited org should return a guard");
        assert!(
            check_public_org_inflight(&db, &conf, &org_id, "test")
                .await
                .is_err(),
            "second acquire should hit the configured in-flight cap"
        );
        drop(guard);
        assert!(
            check_public_org_inflight(&db, &conf, &org_id, "test")
                .await
                .expect("acquire after drop should not error")
                .is_some()
        );
    }
    #[tokio::test]
    async fn siblings_share_root_connection_budget() {
        let db = memory_db().await;
        let root = Uuid::new_v4();
        seed_org(&db, root).await;
        let actor = Uuid::new_v4();
        let child = hot::db::Org::create_child_authorized(
            &db,
            &root,
            &actor,
            &hot::db::org::CreateChild {
                name: "Child".into(),
                slug: "child".into(),
                external_id: None,
                idempotency_key: "child".into(),
                hosted: false,
            },
        )
        .await
        .unwrap();
        STATE.features.insert(root, 1);
        let conf = hot::val!({"api": {"public-org-inflight-limit": 1}});
        let guard = check_public_org_inflight(&db, &conf, &root, "test")
            .await
            .unwrap()
            .unwrap();
        assert!(
            check_public_org_inflight(&db, &conf, &child.org.org_id, "test")
                .await
                .is_err()
        );
        drop(guard);
        assert!(
            check_public_org_inflight(&db, &conf, &child.org.org_id, "test")
                .await
                .unwrap()
                .is_some()
        );
        STATE.features.insert(root, 0);
        assert!(
            check_org_rate_limit(
                &db,
                &Val::Null,
                &child.org.org_id,
                PublicRateLimitMode::Enforce,
                "test"
            )
            .await
            .is_err()
        );
    }
}
