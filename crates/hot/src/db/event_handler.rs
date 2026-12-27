use ahash::AHashMap;
use serde_json::Value as JsonValue;
use sqlx::{FromRow, Pool, Sqlite};
use std::sync::{Arc, LazyLock, Mutex};
use thiserror::Error;
use uuid::Uuid;

/// Type alias for the event handler cache
type EventHandlerCache = Arc<Mutex<AHashMap<(Uuid, String), CachedEventHandlers>>>;

/// Global cache for event handlers by (env_id, event_type).
/// Invalidated when builds are deployed or projects are toggled.
static EVENT_HANDLER_CACHE: LazyLock<EventHandlerCache> =
    LazyLock::new(|| Arc::new(Mutex::new(AHashMap::new())));

/// Exact build targets are tenant-verified by the worker before lookup. Most
/// builds are immutable, but live builds reuse an ID while their handlers are
/// replaced, so these entries use the same short freshness bound as env-wide
/// routing.
static BUILD_EVENT_HANDLER_CACHE: LazyLock<EventHandlerCache> =
    LazyLock::new(|| Arc::new(Mutex::new(AHashMap::new())));

/// Cached event handlers with timestamp for optional TTL
#[derive(Clone)]
struct CachedEventHandlers {
    handlers: Vec<EventHandler>,
    runtime_revision: i64,
    cached_at: std::time::Instant,
}

/// Maximum cache entries (one per env_id + event_type combination)
const MAX_EVENT_HANDLER_CACHE_ENTRIES: usize = 100;

/// Cross-process deployments are detected through `runtime_revision`. Avoid
/// paying for that PostgreSQL read on every event in a burst while keeping the
/// stale window tightly bounded when another process deploys a build.
const EVENT_HANDLER_REVISION_RECHECK_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(500);

#[derive(Error, Debug)]
pub enum EventHandlerError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Event handler not found")]
    NotFound,
    #[error("Serialization error: {0}")]
    SerializationError(String),
    #[error("Runtime revision error: {0}")]
    RuntimeRevision(String),
}

#[derive(Debug, Clone, FromRow)]
pub struct EventHandler {
    pub event_handler_id: Uuid,
    pub build_id: Uuid,
    pub event_type: String,
    pub ns: String,
    pub var: String,
    pub meta: Option<JsonValue>,
    pub value: Option<JsonValue>,
    pub file: Option<String>,
    pub line: Option<i32>,
    pub column: Option<i32>,
    pub position: Option<i32>,
}

/// EventHandler with project information for display purposes
#[derive(Debug, FromRow)]
pub struct EventHandlerWithProject {
    pub event_handler_id: Uuid,
    pub build_id: Uuid,
    pub event_type: String,
    pub ns: String,
    pub var: String,
    pub meta: Option<JsonValue>,
    pub value: Option<JsonValue>,
    pub file: Option<String>,
    pub line: Option<i32>,
    pub column: Option<i32>,
    pub position: Option<i32>,
    pub project_id: Uuid,
    pub project_name: String,
}

/// One `event_handler` row, built from a compiled handler and not yet stored.
struct NewHandlerRow {
    event_handler_id: Uuid,
    event_type: String,
    ns: String,
    var: String,
    meta: Option<JsonValue>,
    file: Option<String>,
    line: Option<i32>,
    column: Option<i32>,
    position: Option<i32>,
}

impl NewHandlerRow {
    /// Read a handler's Val map, resolve its meta and merge the send targets
    /// found for its function into `meta.sends`.
    fn from_val(
        event_type: &str,
        handler_val: &crate::val::Val,
        send_targets: &crate::lang::compiler::SendTargets,
    ) -> Result<Self, EventHandlerError> {
        use crate::val::Val;

        let handler_map = match handler_val {
            Val::Map(map) => map,
            _ => {
                return Err(EventHandlerError::SerializationError(
                    "Event handler is not a map".to_string(),
                ));
            }
        };

        let fn_name = handler_map
            .get(&Val::from("fn"))
            .and_then(|v| match v {
                Val::Str(s) => Some((**s).to_owned()),
                _ => None,
            })
            .unwrap_or_default();

        let (ns, var) = fn_name
            .rsplit_once('/')
            .map(|(ns, var)| (ns.to_string(), var.to_string()))
            .unwrap_or_default();

        let meta = handler_map
            .get(&Val::from("meta"))
            .map(crate::db::resolve_meta_val)
            .and_then(|v| serde_json::to_value(&v).ok());

        let file = handler_map.get(&Val::from("file")).and_then(|v| match v {
            Val::Str(s) => Some((**s).to_owned()),
            Val::Null => None,
            _ => None,
        });

        let line = handler_map.get(&Val::from("line")).and_then(|v| match v {
            Val::Int(i) => Some(*i as i32),
            Val::Null => None,
            _ => None,
        });

        let column = handler_map.get(&Val::from("column")).and_then(|v| match v {
            Val::Int(i) => Some(*i as i32),
            Val::Null => None,
            _ => None,
        });

        let position = handler_map
            .get(&Val::from("position"))
            .and_then(|v| match v {
                Val::Int(i) => Some(*i as i32),
                Val::Null => None,
                _ => None,
            });

        let fn_key = format!("{}/{}", ns, var);
        let static_sends: Vec<String> = send_targets
            .get(&fn_key)
            .map(|targets| targets.iter().map(|t| t.event_name.clone()).collect())
            .unwrap_or_default();
        let merged_meta = crate::db::merge_sends_into_meta(meta, &static_sends);

        Ok(Self {
            event_handler_id: Uuid::now_v7(),
            event_type: event_type.to_string(),
            ns,
            var,
            meta: merged_meta,
            file,
            line,
            column,
            position,
        })
    }
}

impl EventHandler {
    /// The handler's function, `ns/var`: what a run records of its handler,
    /// which unlike `event_handler_id` outlives a redeploy.
    pub fn function_name(&self) -> String {
        format!("{}/{}", self.ns, self.var)
    }

    /// Get event handler by ID
    pub async fn get_event_handler(
        db: &crate::db::DatabasePool,
        event_handler_id: &Uuid,
    ) -> Result<EventHandler, EventHandlerError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::get_event_handler_postgres(pg_pool, event_handler_id).await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_event_handler_sqlite(sqlite_pool, event_handler_id).await
            }
        }
    }

    async fn get_event_handler_sqlite(
        db: &Pool<Sqlite>,
        event_handler_id: &Uuid,
    ) -> Result<EventHandler, EventHandlerError> {
        let event_handler = sqlx::query_as::<_, EventHandler>(
            "SELECT event_handler_id, build_id, event_type, ns, var, meta, value, file, line, \"column\", position FROM event_handler WHERE event_handler_id = ?"
        )
        .bind(event_handler_id)
        .fetch_one(db)
        .await?;
        Ok(event_handler)
    }

    async fn get_event_handler_postgres(
        db: &crate::db::ScopedPgPool,
        event_handler_id: &Uuid,
    ) -> Result<EventHandler, EventHandlerError> {
        let event_handler = sqlx::query_as::<_, EventHandler>(
            "SELECT event_handler_id, build_id, event_type, ns, var, meta, value, file, line, \"column\", position FROM event_handler WHERE event_handler_id = $1"
        )
        .bind(event_handler_id)
        .fetch_one(db)
        .await?;
        Ok(event_handler)
    }

    /// Get event handlers by build ID
    pub async fn get_event_handlers_by_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::get_event_handlers_by_build_postgres(pg_pool, build_id, limit, offset).await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_event_handlers_by_build_sqlite(sqlite_pool, build_id, limit, offset).await
            }
        }
    }

    async fn get_event_handlers_by_build_sqlite(
        db: &Pool<Sqlite>,
        build_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        let event_handlers = sqlx::query_as::<_, EventHandler>(
            "SELECT event_handler_id, build_id, event_type, ns, var, meta, value, file, line, \"column\", position FROM event_handler WHERE build_id = ? ORDER BY event_type, ns, var LIMIT ? OFFSET ?"
        )
        .bind(build_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(event_handlers)
    }

    async fn get_event_handlers_by_build_postgres(
        db: &crate::db::ScopedPgPool,
        build_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        let event_handlers = sqlx::query_as::<_, EventHandler>(
            "SELECT event_handler_id, build_id, event_type, ns, var, meta, value, file, line, \"column\", position FROM event_handler WHERE build_id = $1 ORDER BY event_type, ns, var LIMIT $2 OFFSET $3"
        )
        .bind(build_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(event_handlers)
    }

    /// Get event handlers by event type
    pub async fn get_event_handlers_by_event_type(
        db: &crate::db::DatabasePool,
        event_type: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::get_event_handlers_by_event_type_postgres(pg_pool, event_type, limit, offset)
                    .await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_event_handlers_by_event_type_sqlite(
                    sqlite_pool,
                    event_type,
                    limit,
                    offset,
                )
                .await
            }
        }
    }

    async fn get_event_handlers_by_event_type_sqlite(
        db: &Pool<Sqlite>,
        event_type: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        let event_handlers = sqlx::query_as::<_, EventHandler>(
            "SELECT event_handler_id, build_id, event_type, ns, var, meta, value, file, line, \"column\", position FROM event_handler WHERE event_type = ? ORDER BY ns, var LIMIT ? OFFSET ?"
        )
        .bind(event_type)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(event_handlers)
    }

    async fn get_event_handlers_by_event_type_postgres(
        db: &crate::db::ScopedPgPool,
        event_type: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        let event_handlers = sqlx::query_as::<_, EventHandler>(
            "SELECT event_handler_id, build_id, event_type, ns, var, meta, value, file, line, \"column\", position FROM event_handler WHERE event_type = $1 ORDER BY ns, var LIMIT $2 OFFSET $3"
        )
        .bind(event_type)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(event_handlers)
    }

    /// Get event handlers by build ID and event type
    pub async fn get_event_handlers_by_build_and_event_type(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        event_type: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::get_event_handlers_by_build_and_event_type_postgres(
                    pg_pool, build_id, event_type, limit, offset,
                )
                .await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_event_handlers_by_build_and_event_type_sqlite(
                    sqlite_pool,
                    build_id,
                    event_type,
                    limit,
                    offset,
                )
                .await
            }
        }
    }

    /// Cached exact-build lookup for runtime-visible build IDs.
    pub async fn get_event_handlers_by_build_and_event_type_cached(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        event_type: &str,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        if let crate::db::DatabasePool::Postgres(pg_pool) = db {
            return Self::get_runtime_visible_event_handlers_by_build_postgres(
                pg_pool, build_id, event_type,
            )
            .await;
        }
        let cache_key = (*build_id, event_type.to_string());
        if let Ok(cache) = BUILD_EVENT_HANDLER_CACHE.lock()
            && let Some(cached) = cache.get(&cache_key)
            && cached.cached_at.elapsed() < EVENT_HANDLER_REVISION_RECHECK_INTERVAL
        {
            return Ok(cached.handlers.clone());
        }

        let handlers = match db {
            crate::db::DatabasePool::Postgres(_) => unreachable!(),
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_runtime_visible_event_handlers_by_build_sqlite(
                    sqlite_pool,
                    build_id,
                    event_type,
                )
                .await?
            }
        };

        if let Ok(mut cache) = BUILD_EVENT_HANDLER_CACHE.lock() {
            // A missing exact handler is retryable at the worker. Do not pin a
            // transient deployment race as an empty cache entry.
            if handlers.is_empty() {
                cache.remove(&cache_key);
                return Ok(handlers);
            }
            if cache.len() >= MAX_EVENT_HANDLER_CACHE_ENTRIES
                && !cache.contains_key(&cache_key)
                && let Some(oldest_key) = cache
                    .iter()
                    .min_by_key(|(_, value)| value.cached_at)
                    .map(|(key, _)| key.clone())
            {
                cache.remove(&oldest_key);
            }
            cache.insert(
                cache_key,
                CachedEventHandlers {
                    handlers: handlers.clone(),
                    // Exact build cache does not use runtime revisions.
                    runtime_revision: 0,
                    cached_at: std::time::Instant::now(),
                },
            );
        }

        Ok(handlers)
    }

    async fn get_runtime_visible_event_handlers_by_build_sqlite(
        db: &Pool<Sqlite>,
        build_id: &Uuid,
        event_type: &str,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        let event_handlers = sqlx::query_as::<_, EventHandler>(
            r#"
            SELECT eh.event_handler_id, eh.build_id, eh.event_type, eh.ns, eh.var,
                   eh.meta, eh.value, eh.file, eh.line, eh."column", eh.position
            FROM event_handler eh
            INNER JOIN build b ON eh.build_id = b.build_id
            INNER JOIN project p ON b.project_id = p.project_id
            WHERE eh.build_id = ?
              AND eh.event_type = ?
              AND p.active = 1
              AND b.active = 1
              AND b.deployed = 1
              AND b.runtime_status = 'ready'
            ORDER BY eh.ns, eh.var
            "#,
        )
        .bind(build_id)
        .bind(event_type)
        .fetch_all(db)
        .await?;
        Ok(event_handlers)
    }

    async fn get_runtime_visible_event_handlers_by_build_postgres(
        db: &crate::db::ScopedPgPool,
        build_id: &Uuid,
        event_type: &str,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        let event_handlers = sqlx::query_as::<_, EventHandler>(
            r#"
            SELECT eh.event_handler_id, eh.build_id, eh.event_type, eh.ns, eh.var,
                   eh.meta, eh.value, eh.file, eh.line, eh."column", eh.position
            FROM event_handler eh
            INNER JOIN build b ON eh.build_id = b.build_id
            INNER JOIN project p ON b.project_id = p.project_id
            WHERE eh.build_id = $1
              AND eh.event_type = $2
              AND p.active = true
              AND b.active = true
              AND b.deployed = true
              AND b.runtime_status = 'ready'
            ORDER BY eh.ns, eh.var
            "#,
        )
        .bind(build_id)
        .bind(event_type)
        .fetch_all(db)
        .await?;
        Ok(event_handlers)
    }

    async fn get_event_handlers_by_build_and_event_type_sqlite(
        db: &Pool<Sqlite>,
        build_id: &Uuid,
        event_type: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        let event_handlers = sqlx::query_as::<_, EventHandler>(
            "SELECT event_handler_id, build_id, event_type, ns, var, meta, value, file, line, \"column\", position FROM event_handler WHERE build_id = ? AND event_type = ? ORDER BY ns, var LIMIT ? OFFSET ?"
        )
        .bind(build_id)
        .bind(event_type)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(event_handlers)
    }

    async fn get_event_handlers_by_build_and_event_type_postgres(
        db: &crate::db::ScopedPgPool,
        build_id: &Uuid,
        event_type: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        let event_handlers = sqlx::query_as::<_, EventHandler>(
            "SELECT event_handler_id, build_id, event_type, ns, var, meta, value, file, line, \"column\", position FROM event_handler WHERE build_id = $1 AND event_type = $2 ORDER BY ns, var LIMIT $3 OFFSET $4"
        )
        .bind(build_id)
        .bind(event_type)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(event_handlers)
    }

    /// Get event handlers by environment ID and event type
    /// This queries across ALL deployed builds in the environment
    /// Used for multi-project event routing
    ///
    /// Results are cached in memory - call `invalidate_event_handler_cache` when
    /// builds are deployed or projects are toggled.
    pub async fn get_event_handlers_by_env_and_event_type(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        event_type: &str,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        // PostgreSQL reads must always pass through RLS and observe live
        // project/build activation state immediately; skip the SQLite-only
        // runtime_revision lookup and cache write.
        if let crate::db::DatabasePool::Postgres(pg_pool) = db {
            return Self::get_event_handlers_by_env_and_event_type_postgres(
                pg_pool, env_id, event_type,
            )
            .await;
        }
        let cache_key = (*env_id, event_type.to_string());

        // Local deployment paths invalidate this cache synchronously. For
        // cross-process deployments, re-check the authoritative revision on a
        // short interval instead of issuing one query per event.
        if let Ok(cache) = EVENT_HANDLER_CACHE.lock()
            && let Some(cached) = cache.get(&cache_key)
            && cached.cached_at.elapsed() < EVENT_HANDLER_REVISION_RECHECK_INTERVAL
        {
            tracing::debug!(
                "✓ Event handlers cache HIT for env={}, type={} revision={} ({} handlers; revision check deferred)",
                env_id,
                event_type,
                cached.runtime_revision,
                cached.handlers.len()
            );
            return Ok(cached.handlers.clone());
        }

        let runtime_revision = crate::db::Env::get_runtime_revision(db, env_id)
            .await
            .map_err(|e| EventHandlerError::RuntimeRevision(e.to_string()))?;

        // Check cache first
        if let Ok(mut cache) = EVENT_HANDLER_CACHE.lock()
            && let Some(cached) = cache.get_mut(&cache_key)
        {
            if cached.runtime_revision == runtime_revision {
                // Defer the next revision read too. Without refreshing this
                // timestamp, every later cache hit queries the database.
                cached.cached_at = std::time::Instant::now();
                tracing::debug!(
                    "✓ Event handlers cache HIT for env={}, type={} revision={} ({} handlers)",
                    env_id,
                    event_type,
                    runtime_revision,
                    cached.handlers.len()
                );
                return Ok(cached.handlers.clone());
            }

            tracing::debug!(
                "Event handlers cache STALE for env={}, type={} cached_revision={} current_revision={}",
                env_id,
                event_type,
                cached.runtime_revision,
                runtime_revision
            );
            cache.remove(&cache_key);
        }

        tracing::debug!(
            "Event handlers cache MISS for env={}, type={} - querying DB",
            env_id,
            event_type
        );

        // Cache miss - query database
        let handlers = match db {
            crate::db::DatabasePool::Postgres(_) => unreachable!(),
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_event_handlers_by_env_and_event_type_sqlite(
                    sqlite_pool,
                    env_id,
                    event_type,
                )
                .await?
            }
        };

        // Store in cache
        if let Ok(mut cache) = EVENT_HANDLER_CACHE.lock() {
            // Simple LRU: evict oldest if at capacity
            if cache.len() >= MAX_EVENT_HANDLER_CACHE_ENTRIES
                && !cache.contains_key(&cache_key)
                && let Some((oldest_key, _)) = cache
                    .iter()
                    .min_by_key(|(_, v)| v.cached_at)
                    .map(|(k, v)| (k.clone(), v.cached_at))
            {
                cache.remove(&oldest_key);
            }

            cache.insert(
                cache_key,
                CachedEventHandlers {
                    handlers: handlers.clone(),
                    runtime_revision,
                    cached_at: std::time::Instant::now(),
                },
            );
            tracing::debug!(
                "✓ Cached {} event handlers for env={}, type={} revision={}",
                handlers.len(),
                env_id,
                event_type,
                runtime_revision
            );
        }

        Ok(handlers)
    }

    /// Invalidate all cached event handlers for an environment.
    /// Call this when builds are deployed or projects are toggled.
    pub fn invalidate_event_handler_cache_for_env(env_id: &Uuid) {
        if let Ok(mut cache) = EVENT_HANDLER_CACHE.lock() {
            let keys_to_remove: Vec<_> = cache
                .keys()
                .filter(|(eid, _)| eid == env_id)
                .cloned()
                .collect();

            let count = keys_to_remove.len();
            for key in keys_to_remove {
                cache.remove(&key);
            }

            if count > 0 {
                tracing::info!(
                    "Invalidated {} event handler cache entries for env={}",
                    count,
                    env_id
                );
            }
        }
    }

    /// Invalidate all cached event handlers (e.g., on hot reload).
    pub fn invalidate_all_event_handler_cache() {
        if let Ok(mut cache) = EVENT_HANDLER_CACHE.lock() {
            let count = cache.len();
            cache.clear();
            if count > 0 {
                tracing::info!("Invalidated all {} event handler cache entries", count);
            }
        }
        if let Ok(mut cache) = BUILD_EVENT_HANDLER_CACHE.lock() {
            cache.clear();
        }
    }

    /// The same handlers, read from the database whatever is cached.
    pub async fn read_event_handlers_by_env_and_event_type(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        event_type: &str,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        match db {
            crate::db::DatabasePool::Postgres(pool) => {
                Self::get_event_handlers_by_env_and_event_type_postgres(pool, env_id, event_type)
                    .await
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                Self::get_event_handlers_by_env_and_event_type_sqlite(pool, env_id, event_type)
                    .await
            }
        }
    }

    async fn get_event_handlers_by_env_and_event_type_sqlite(
        db: &Pool<Sqlite>,
        env_id: &Uuid,
        event_type: &str,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        // Join through project -> build to find all deployed builds in the environment
        // and get their event handlers for the given event type
        // Only include active projects - deactivated projects should not have their handlers run
        let event_handlers = sqlx::query_as::<_, EventHandler>(
            r#"
            SELECT eh.event_handler_id, eh.build_id, eh.event_type, eh.ns, eh.var,
                   eh.meta, eh.value, eh.file, eh.line, eh."column", eh.position
            FROM event_handler eh
            INNER JOIN build b ON eh.build_id = b.build_id
            INNER JOIN project p ON b.project_id = p.project_id
            WHERE p.env_id = ?
              AND p.active = 1
              AND b.active = 1
              AND b.deployed = 1
              AND b.runtime_status = 'ready'
              AND eh.event_type = ?
            ORDER BY eh.ns, eh.var
            "#,
        )
        .bind(env_id)
        .bind(event_type)
        .fetch_all(db)
        .await?;
        Ok(event_handlers)
    }

    async fn get_event_handlers_by_env_and_event_type_postgres(
        db: &crate::db::ScopedPgPool,
        env_id: &Uuid,
        event_type: &str,
    ) -> Result<Vec<EventHandler>, EventHandlerError> {
        // Join through project -> build to find all deployed builds in the environment
        // and get their event handlers for the given event type
        // Only include active projects - deactivated projects should not have their handlers run
        let event_handlers = sqlx::query_as::<_, EventHandler>(
            r#"
            SELECT eh.event_handler_id, eh.build_id, eh.event_type, eh.ns, eh.var,
                   eh.meta, eh.value, eh.file, eh.line, eh."column", eh.position
            FROM event_handler eh
            INNER JOIN build b ON eh.build_id = b.build_id
            INNER JOIN project p ON b.project_id = p.project_id
            WHERE p.env_id = $1
              AND p.active = true
              AND b.active = true
              AND b.deployed = true
              AND b.runtime_status = 'ready'
              AND eh.event_type = $2
            ORDER BY eh.ns, eh.var
            "#,
        )
        .bind(env_id)
        .bind(event_type)
        .fetch_all(db)
        .await?;
        Ok(event_handlers)
    }

    /// Get count of event handlers
    pub async fn get_count(db: &crate::db::DatabasePool) -> Result<i64, EventHandlerError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM event_handler")
                    .fetch_one(pg_pool)
                    .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM event_handler")
                    .fetch_one(sqlite_pool)
                    .await?;
                Ok(count)
            }
        }
    }

    /// Get count of event handlers by build ID
    pub async fn get_count_by_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
    ) -> Result<i64, EventHandlerError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM event_handler WHERE build_id = $1",
                )
                .bind(build_id)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM event_handler WHERE build_id = ?",
                )
                .bind(build_id)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }

    /// Get count of event handlers by event type
    pub async fn get_count_by_event_type(
        db: &crate::db::DatabasePool,
        event_type: &str,
    ) -> Result<i64, EventHandlerError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM event_handler WHERE event_type = $1",
                )
                .bind(event_type)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM event_handler WHERE event_type = ?",
                )
                .bind(event_type)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }

    /// Insert a new event handler
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_event_handler(
        db: &crate::db::DatabasePool,
        event_handler_id: &Uuid,
        build_id: &Uuid,
        event_type: &str,
        ns: &str,
        var: &str,
        meta: Option<&JsonValue>,
        value: Option<&JsonValue>,
        file: Option<&str>,
        line: Option<i32>,
        column: Option<i32>,
        position: Option<i32>,
    ) -> Result<(), EventHandlerError> {
        let result = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::insert_event_handler_postgres(
                    pg_pool,
                    event_handler_id,
                    build_id,
                    event_type,
                    ns,
                    var,
                    meta,
                    value,
                    file,
                    line,
                    column,
                    position,
                )
                .await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::insert_event_handler_sqlite(
                    sqlite_pool,
                    event_handler_id,
                    build_id,
                    event_type,
                    ns,
                    var,
                    meta,
                    value,
                    file,
                    line,
                    column,
                    position,
                )
                .await
            }
        };
        if result.is_ok()
            && let Ok(mut cache) = BUILD_EVENT_HANDLER_CACHE.lock()
        {
            cache.remove(&(*build_id, event_type.to_string()));
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_event_handler_sqlite<'e, E>(
        db: E,
        event_handler_id: &Uuid,
        build_id: &Uuid,
        event_type: &str,
        ns: &str,
        var: &str,
        meta: Option<&JsonValue>,
        value: Option<&JsonValue>,
        file: Option<&str>,
        line: Option<i32>,
        column: Option<i32>,
        position: Option<i32>,
    ) -> Result<(), EventHandlerError>
    where
        E: sqlx::Executor<'e, Database = Sqlite>,
    {
        let meta_json = meta
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| EventHandlerError::SerializationError(e.to_string()))?;
        let value_json = value
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| EventHandlerError::SerializationError(e.to_string()))?;

        // Use INSERT OR IGNORE to handle race conditions where multiple workers
        // might try to insert the same handler simultaneously
        sqlx::query(
            "INSERT INTO event_handler (event_handler_id, build_id, event_type, ns, var, meta, value, file, line, \"column\", position)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (build_id, ns, var, event_type) DO UPDATE SET
                meta = excluded.meta,
                value = excluded.value,
                file = excluded.file,
                line = excluded.line,
                \"column\" = excluded.\"column\",
                position = excluded.position"
        )
        .bind(event_handler_id)
        .bind(build_id)
        .bind(event_type)
        .bind(ns)
        .bind(var)
        .bind(meta_json)
        .bind(value_json)
        .bind(file)
        .bind(line)
        .bind(column)
        .bind(position)
        .execute(db)
        .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_event_handler_postgres<'e, E>(
        db: E,
        event_handler_id: &Uuid,
        build_id: &Uuid,
        event_type: &str,
        ns: &str,
        var: &str,
        meta: Option<&JsonValue>,
        value: Option<&JsonValue>,
        file: Option<&str>,
        line: Option<i32>,
        column: Option<i32>,
        position: Option<i32>,
    ) -> Result<(), EventHandlerError>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        // Use ON CONFLICT to handle race conditions where multiple workers
        // might try to insert the same handler simultaneously
        sqlx::query(
            "INSERT INTO event_handler (event_handler_id, build_id, event_type, ns, var, meta, value, file, line, \"column\", position)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
             ON CONFLICT (build_id, ns, var, event_type) DO UPDATE SET
                meta = EXCLUDED.meta,
                value = EXCLUDED.value,
                file = EXCLUDED.file,
                line = EXCLUDED.line,
                \"column\" = EXCLUDED.\"column\",
                position = EXCLUDED.position"
        )
        .bind(event_handler_id)
        .bind(build_id)
        .bind(event_type)
        .bind(ns)
        .bind(var)
        .bind(meta)
        .bind(value)
        .bind(file)
        .bind(line)
        .bind(column)
        .bind(position)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Insert a single event handler from a Val map, resolving meta and merging
    /// send targets.  Used by both the local batch path and the remote manifest path.
    pub async fn insert_event_handler_from_val(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        event_type: &str,
        handler_val: &crate::val::Val,
        send_targets: &crate::lang::compiler::SendTargets,
    ) -> Result<(), EventHandlerError> {
        let row = NewHandlerRow::from_val(event_type, handler_val, send_targets)?;
        Self::insert_event_handler(
            db,
            &row.event_handler_id,
            build_id,
            &row.event_type,
            &row.ns,
            &row.var,
            row.meta.as_ref(),
            None, // value field unused
            row.file.as_deref(),
            row.line,
            row.column,
            row.position,
        )
        .await
    }

    /// Insert multiple event handlers for a build, merging statically-detected
    /// send targets into each handler's meta.sends.
    pub async fn insert_event_handlers_for_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        event_handlers: &crate::lang::compiler::EventHandlers,
        send_targets: &crate::lang::compiler::SendTargets,
    ) -> Result<(), EventHandlerError> {
        for (event_type, handlers) in event_handlers {
            for handler in handlers {
                Self::insert_event_handler_from_val(
                    db,
                    build_id,
                    event_type,
                    &handler.event_handler,
                    send_targets,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Delete event handlers by build ID
    pub async fn delete_event_handlers_by_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
    ) -> Result<u64, EventHandlerError> {
        let rows_affected = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let result = sqlx::query("DELETE FROM event_handler WHERE build_id = $1")
                    .bind(build_id)
                    .execute(pg_pool)
                    .await?;
                if result.rows_affected() > 0 {
                    tracing::debug!(
                        "Deleted {} event handler(s) for build {}",
                        result.rows_affected(),
                        build_id
                    );
                }
                result.rows_affected()
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let result = sqlx::query("DELETE FROM event_handler WHERE build_id = ?")
                    .bind(build_id)
                    .execute(sqlite_pool)
                    .await?;
                if result.rows_affected() > 0 {
                    tracing::debug!(
                        "Deleted {} event handler(s) for build {}",
                        result.rows_affected(),
                        build_id
                    );
                }
                result.rows_affected()
            }
        };

        // Invalidate after the mutation commits so a concurrent lookup cannot
        // repopulate the cache with rows that are about to be deleted.
        Self::invalidate_all_event_handler_cache();
        Ok(rows_affected)
    }

    /// Replace a build's event handlers with `event_handlers` in one transaction.
    ///
    /// A live build keeps its build id across reloads, so its handlers are
    /// swapped while events are still being delivered. A lookup sees the old
    /// set or the new one. It never sees the build with no handlers, where an
    /// event would be acknowledged as unhandled and lost.
    ///
    /// Returns the number of handlers removed.
    pub async fn replace_event_handlers_for_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        event_handlers: &crate::lang::compiler::EventHandlers,
        send_targets: &crate::lang::compiler::SendTargets,
    ) -> Result<u64, EventHandlerError> {
        // Build every row first, so a handler that cannot be stored fails
        // before the old set is touched.
        let mut rows = Vec::new();
        for (event_type, handlers) in event_handlers {
            for handler in handlers {
                rows.push(NewHandlerRow::from_val(
                    event_type,
                    &handler.event_handler,
                    send_targets,
                )?);
            }
        }

        let removed = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let build_id = *build_id;
                pg_pool
                    .transaction(move |conn| {
                        Box::pin(async move {
                            let removed =
                                sqlx::query("DELETE FROM event_handler WHERE build_id = $1")
                                    .bind(build_id)
                                    .execute(&mut *conn)
                                    .await?
                                    .rows_affected();
                            for row in &rows {
                                Self::insert_event_handler_postgres(
                                    &mut *conn,
                                    &row.event_handler_id,
                                    &build_id,
                                    &row.event_type,
                                    &row.ns,
                                    &row.var,
                                    row.meta.as_ref(),
                                    None,
                                    row.file.as_deref(),
                                    row.line,
                                    row.column,
                                    row.position,
                                )
                                .await?;
                            }
                            Ok::<_, EventHandlerError>(removed)
                        })
                    })
                    .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let mut tx = sqlite_pool.begin().await?;
                let removed = sqlx::query("DELETE FROM event_handler WHERE build_id = ?")
                    .bind(build_id)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                for row in &rows {
                    Self::insert_event_handler_sqlite(
                        &mut *tx,
                        &row.event_handler_id,
                        build_id,
                        &row.event_type,
                        &row.ns,
                        &row.var,
                        row.meta.as_ref(),
                        None,
                        row.file.as_deref(),
                        row.line,
                        row.column,
                        row.position,
                    )
                    .await?;
                }
                tx.commit().await?;
                removed
            }
        };

        // Invalidate after the commit, as the delete does, so a concurrent
        // lookup cannot repopulate the cache with the rows just replaced.
        Self::invalidate_all_event_handler_cache();
        Ok(removed)
    }

    /// Delete a specific event handler
    pub async fn delete_event_handler(
        db: &crate::db::DatabasePool,
        event_handler_id: &Uuid,
    ) -> Result<(), EventHandlerError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query("DELETE FROM event_handler WHERE event_handler_id = $1")
                    .bind(event_handler_id)
                    .execute(pg_pool)
                    .await?;
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query("DELETE FROM event_handler WHERE event_handler_id = ?")
                    .bind(event_handler_id)
                    .execute(sqlite_pool)
                    .await?;
            }
        };
        Self::invalidate_all_event_handler_cache();
        Ok(())
    }

    /// Get event handlers for deployed builds in a specific environment
    pub async fn get_event_handlers_by_env_deployed(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<EventHandlerWithProject>, EventHandlerError> {
        let limit = limit.unwrap_or(100);
        let offset = offset.unwrap_or(0);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let handlers = sqlx::query_as::<_, EventHandlerWithProject>(
                    "SELECT e.event_handler_id, e.build_id, e.event_type, e.ns, e.var, e.meta, e.value, e.file, e.line, e.\"column\", e.position, p.project_id, p.name as project_name
                     FROM event_handler e
                     JOIN build b ON e.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE b.deployed = true AND b.runtime_status = 'ready' AND b.active = true AND p.env_id = $1
                     ORDER BY p.name, e.event_type, e.ns, e.var
                     LIMIT $2 OFFSET $3"
                )
                .bind(env_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(pg_pool)
                .await?;
                Ok(handlers)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let handlers = sqlx::query_as::<_, EventHandlerWithProject>(
                    "SELECT e.event_handler_id, e.build_id, e.event_type, e.ns, e.var, e.meta, e.value, e.file, e.line, e.\"column\", e.position, p.project_id, p.name as project_name
                     FROM event_handler e
                     JOIN build b ON e.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE b.deployed = 1 AND b.runtime_status = 'ready' AND b.active = 1 AND p.env_id = ?
                     ORDER BY p.name, e.event_type, e.ns, e.var
                     LIMIT ? OFFSET ?"
                )
                .bind(env_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(sqlite_pool)
                .await?;
                Ok(handlers)
            }
        }
    }

    /// Get count of event handlers for deployed builds in a specific environment
    pub async fn get_count_by_env_deployed(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
    ) -> Result<i64, EventHandlerError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM event_handler e
                     JOIN build b ON e.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE b.deployed = true AND b.runtime_status = 'ready' AND b.active = true AND p.env_id = $1",
                )
                .bind(env_id)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM event_handler e
                     JOIN build b ON e.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE b.deployed = 1 AND b.runtime_status = 'ready' AND b.active = 1 AND p.env_id = ?",
                )
                .bind(env_id)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static EVENT_HANDLER_CACHE_TEST_LOCK: tokio::sync::Mutex<()> =
        tokio::sync::Mutex::const_new(());

    fn expire_build_cache_entry(build_id: Uuid, event_type: &str) {
        let mut cache = BUILD_EVENT_HANDLER_CACHE.lock().unwrap();
        let cached = cache
            .get_mut(&(build_id, event_type.to_string()))
            .expect("build handler cache entry should exist");
        cached.cached_at = std::time::Instant::now() - EVENT_HANDLER_REVISION_RECHECK_INTERVAL;
    }

    #[tokio::test]
    async fn exact_build_cache_is_runtime_visible_bounded_and_does_not_pin_misses() {
        let _cache_guard = EVENT_HANDLER_CACHE_TEST_LOCK.lock().await;
        EventHandler::invalidate_all_event_handler_cache();
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db should return SQLite");
        };
        sqlx::query(
            "UPDATE build
             SET deployed = 1, active = 1, runtime_status = 'ready'
             WHERE build_id = ?",
        )
        .bind(data.build_id)
        .execute(pool)
        .await
        .unwrap();

        let event_type = "test:exact-cache";
        assert!(
            EventHandler::get_event_handlers_by_build_and_event_type_cached(
                &db,
                &data.build_id,
                event_type,
            )
            .await
            .unwrap()
            .is_empty()
        );

        let handler_id = Uuid::now_v7();
        EventHandler::insert_event_handler(
            &db,
            &handler_id,
            &data.build_id,
            event_type,
            "test",
            "first",
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let handlers = EventHandler::get_event_handlers_by_build_and_event_type_cached(
            &db,
            &data.build_id,
            event_type,
        )
        .await
        .unwrap();
        assert_eq!(handlers[0].var, "first");

        sqlx::query("UPDATE event_handler SET var = 'reloaded' WHERE event_handler_id = ?")
            .bind(handler_id)
            .execute(pool)
            .await
            .unwrap();
        expire_build_cache_entry(data.build_id, event_type);
        let handlers = EventHandler::get_event_handlers_by_build_and_event_type_cached(
            &db,
            &data.build_id,
            event_type,
        )
        .await
        .unwrap();
        assert_eq!(handlers[0].var, "reloaded");

        sqlx::query("UPDATE build SET deployed = 0 WHERE build_id = ?")
            .bind(data.build_id)
            .execute(pool)
            .await
            .unwrap();
        expire_build_cache_entry(data.build_id, event_type);
        assert!(
            EventHandler::get_event_handlers_by_build_and_event_type_cached(
                &db,
                &data.build_id,
                event_type,
            )
            .await
            .unwrap()
            .is_empty()
        );

        // Empty results are deliberately not cached, so visibility is restored
        // immediately rather than after another freshness window.
        sqlx::query("UPDATE build SET deployed = 1 WHERE build_id = ?")
            .bind(data.build_id)
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(
            EventHandler::get_event_handlers_by_build_and_event_type_cached(
                &db,
                &data.build_id,
                event_type,
            )
            .await
            .unwrap()
            .len(),
            1
        );
        EventHandler::invalidate_all_event_handler_cache();
    }

    fn compiled_handlers(event_type: &str, fns: &[&str]) -> crate::lang::compiler::EventHandlers {
        let handlers = fns
            .iter()
            .map(|name| crate::lang::compiler::EventHandler {
                event_type: event_type.to_string(),
                event_handler: crate::val!({ "fn": format!("::test::swap/{name}") }),
            })
            .collect();
        crate::lang::compiler::EventHandlers::from([(event_type.to_string(), handlers)])
    }

    async fn handler_vars(db: &crate::db::DatabasePool, build_id: &Uuid) -> Vec<String> {
        EventHandler::get_event_handlers_by_build(db, build_id, Some(100), None)
            .await
            .unwrap()
            .into_iter()
            .map(|handler| handler.var)
            .collect()
    }

    #[tokio::test]
    async fn replace_swaps_one_builds_handlers_and_leaves_other_builds_alone() {
        let _cache_guard = EVENT_HANDLER_CACHE_TEST_LOCK.lock().await;
        let db = crate::db::test_db().await;
        let (build_id, other_build_id) = (Uuid::now_v7(), Uuid::now_v7());
        let send_targets = crate::lang::compiler::SendTargets::new();
        let event_type = "test:swap";

        let first = compiled_handlers(event_type, &["a", "b"]);
        for build in [&build_id, &other_build_id] {
            let removed =
                EventHandler::replace_event_handlers_for_build(&db, build, &first, &send_targets)
                    .await
                    .unwrap();
            assert_eq!(removed, 0);
        }

        let second = compiled_handlers(event_type, &["c"]);
        let removed =
            EventHandler::replace_event_handlers_for_build(&db, &build_id, &second, &send_targets)
                .await
                .unwrap();
        assert_eq!(removed, 2);
        assert_eq!(handler_vars(&db, &build_id).await, ["c"]);
        assert_eq!(handler_vars(&db, &other_build_id).await, ["a", "b"]);

        // A handler that cannot be stored fails before the old set is touched.
        let mut broken = compiled_handlers(event_type, &["d"]);
        broken[event_type].push(crate::lang::compiler::EventHandler {
            event_type: event_type.to_string(),
            event_handler: crate::val::Val::Null,
        });
        assert!(
            EventHandler::replace_event_handlers_for_build(&db, &build_id, &broken, &send_targets)
                .await
                .is_err()
        );
        assert_eq!(handler_vars(&db, &build_id).await, ["c"]);

        let removed = EventHandler::replace_event_handlers_for_build(
            &db,
            &build_id,
            &crate::lang::compiler::EventHandlers::new(),
            &send_targets,
        )
        .await
        .unwrap();
        assert_eq!(removed, 1);
        assert!(handler_vars(&db, &build_id).await.is_empty());
        EventHandler::invalidate_all_event_handler_cache();
    }

    #[tokio::test]
    async fn a_lookup_during_a_replace_sees_a_whole_handler_set() {
        let _cache_guard = EVENT_HANDLER_CACHE_TEST_LOCK.lock().await;
        let db = crate::db::test_db().await;
        let build_id = Uuid::now_v7();
        let send_targets = crate::lang::compiler::SendTargets::new();
        let handlers = compiled_handlers("test:swap-live", &["a", "b", "c"]);
        EventHandler::replace_event_handlers_for_build(&db, &build_id, &handlers, &send_targets)
            .await
            .unwrap();

        // A live-build reload replaces the same handlers while events arrive.
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = tokio::spawn({
            let (db, done) = (db.clone(), done.clone());
            async move {
                let mut lookups = 0;
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    assert_eq!(handler_vars(&db, &build_id).await, ["a", "b", "c"]);
                    lookups += 1;
                    tokio::task::yield_now().await;
                }
                lookups
            }
        });
        for _ in 0..50 {
            EventHandler::replace_event_handlers_for_build(
                &db,
                &build_id,
                &handlers,
                &send_targets,
            )
            .await
            .unwrap();
            tokio::task::yield_now().await;
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(reader.await.unwrap() > 0);
        EventHandler::invalidate_all_event_handler_cache();
    }

    #[tokio::test]
    async fn matching_env_revision_defers_the_next_database_check() {
        let _cache_guard = EVENT_HANDLER_CACHE_TEST_LOCK.lock().await;
        EventHandler::invalidate_all_event_handler_cache();
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let event_type = "test:revision-cache";

        EventHandler::get_event_handlers_by_env_and_event_type(&db, &data.env_id, event_type)
            .await
            .unwrap();
        {
            let mut cache = EVENT_HANDLER_CACHE.lock().unwrap();
            cache
                .get_mut(&(data.env_id, event_type.to_string()))
                .unwrap()
                .cached_at = std::time::Instant::now() - EVENT_HANDLER_REVISION_RECHECK_INTERVAL;
        }

        EventHandler::get_event_handlers_by_env_and_event_type(&db, &data.env_id, event_type)
            .await
            .unwrap();
        let cache = EVENT_HANDLER_CACHE.lock().unwrap();
        assert!(
            cache
                .get(&(data.env_id, event_type.to_string()))
                .unwrap()
                .cached_at
                .elapsed()
                < EVENT_HANDLER_REVISION_RECHECK_INTERVAL
        );
    }
}
