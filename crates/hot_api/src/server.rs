use axum::{
    Extension, Router, extract::DefaultBodyLimit, handler::Handler, middleware, routing::get,
};
use hot::storage::build_storage_from_config;
use hot::stream::{StreamPubSub, StreamPubSubType};
use hot::val;
use hot::val::Val;
use std::net::SocketAddr;
use std::sync::Arc;
use tower::limit::GlobalConcurrencyLimitLayer;
use tower_http::trace::{self, TraceLayer};
use tracing::{debug, info};
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

use crate::access_log::access_log_middleware;
use crate::auth::authentication_middleware;
use crate::client_ip::{ClientIpPolicy, client_ip_middleware};
use crate::domain_resolver::{DomainCache, domain_resolution_middleware};
use crate::handlers::{
    // File handlers
    abort_upload,
    activate_project,
    cancel_run,
    complete_upload,
    create_context_variable,
    create_domain,
    create_project,
    create_service_key,
    create_session,
    deactivate_project,
    delete_context_variable,
    delete_domain,
    delete_file,
    delete_project,
    deploy_build,
    download_blob,
    download_build,
    download_file,
    get_build,
    get_deployed_build,
    get_domain,
    get_env_info,
    get_event,
    get_event_runs,
    get_file,
    get_live_build,
    get_org_usage,
    get_project,
    get_run,
    get_run_stats,
    get_service_key,
    get_task,
    initiate_upload,
    list_builds,
    list_builds_by_env,
    list_context_variables,
    list_domains,
    list_events,
    list_files,
    list_project_event_handlers,
    list_project_schedules,
    list_projects,
    list_runs,
    list_service_keys,
    list_sessions,
    mcp_handler_domain_route,
    mcp_handler_route,
    mcp_http_sse_messages_handler_domain_route,
    mcp_http_sse_messages_handler_route,
    mcp_sse_handler_domain_route,
    mcp_sse_handler_route,
    publish_event,
    purge_env_calls,
    purge_run_calls,
    purge_stream_calls,
    revoke_all_service_keys,
    revoke_all_sessions,
    revoke_service_key,
    revoke_session,
    root_handler,
    status_handler,
    subscribe_to_env,
    subscribe_to_run,
    subscribe_to_stream,
    subscribe_to_stream_post,
    subscribe_to_task,
    subscribe_with_event,
    update_context_variable,
    update_project,
    update_service_key,
    upload_build,
    upload_file,
    upload_part_handler,
    verify_domain,
    webhook_catch_all_handler,
};
use crate::openapi::ApiDoc;
use crate::rate_limit::rate_limit_middleware;

pub const DEFAULT_API_HOST: &str = "localhost";
pub const DEFAULT_API_PORT: u16 = 4681;
const MIN_PUBLIC_CONCURRENCY_LIMIT: usize = 128;
const PUBLIC_CONCURRENCY_PER_CPU: usize = 32;

pub fn get_resolved_conf(conf: Val) -> Val {
    // Create API defaults
    let api_defaults = val!({
        "host": DEFAULT_API_HOST,
        "port": DEFAULT_API_PORT as i64
    });

    // Extract API-specific configuration from the full config
    let api_section = conf.get("api").unwrap_or(Val::map_empty());

    // Merge defaults with API-specific config (config overrides defaults)
    api_defaults.merge(&api_section)
}

fn default_public_concurrency_limit() -> usize {
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4);
    std::cmp::max(
        MIN_PUBLIC_CONCURRENCY_LIMIT,
        cpus.saturating_mul(PUBLIC_CONCURRENCY_PER_CPU),
    )
}

pub async fn run(conf: Val) {
    run_with_stream_pubsub(conf, None).await
}

/// Run the API server with an optional pre-created stream pub/sub
/// This allows sharing a single pub/sub instance with the worker in dev mode
pub async fn run_with_stream_pubsub(conf: Val, shared_stream_pubsub: Option<Arc<StreamPubSub>>) {
    // Get resolved config with API defaults merged in
    let resolved_conf = get_resolved_conf(conf.clone());

    // Extract values from resolved config
    let host = resolved_conf.get_str_or_default("host", DEFAULT_API_HOST);
    let port = resolved_conf.get_int_or_default("port", DEFAULT_API_PORT as i64) as u16;

    let app = build_app(&conf, shared_stream_pubsub).await;

    // Bind every address the configured host resolves to: "localhost" can
    // resolve to 127.0.0.1 and ::1, and single-address clients (the JDK,
    // .NET) fail when only one loopback family is bound.
    let listeners = hot::net::bind_all(&host, port).await.unwrap();
    for listener in &listeners {
        info!(
            "hot.dev: API listening on http://{}",
            listener.local_addr().unwrap()
        );
    }

    // Graceful shutdown handler shared across listeners
    let (shutdown_tx, shutdown_watch) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        hot::signal::shutdown_signal().await;
        info!("hot.dev: API received shutdown signal");
        let _ = shutdown_tx.send(true);
    });

    let mut serve_tasks = Vec::new();
    for listener in listeners {
        let app = app.clone();
        let mut shutdown_watch = shutdown_watch.clone();
        serve_tasks.push(tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = shutdown_watch.wait_for(|shutdown| *shutdown).await;
            })
            .await
            .unwrap();
        }));
    }
    for task in serve_tasks {
        task.await.unwrap();
    }

    info!("hot.dev: API shutdown complete");
}

/// Connect the database, storage, blob store, and stream pub/sub described by
/// `conf`, then assemble the production router. Every API replica builds its
/// own; nothing here is shared between processes except through PostgreSQL,
/// Redis, and the configured storage.
pub(crate) async fn build_app(
    conf: &Val,
    shared_stream_pubsub: Option<Arc<StreamPubSub>>,
) -> Router {
    let conf = conf.clone();
    let resolved_conf = get_resolved_conf(conf.clone());
    let client_ip_policy = Arc::new(
        ClientIpPolicy::from_conf(&conf)
            .unwrap_or_else(|error| panic!("Invalid client IP configuration: {error}")),
    );

    // Max HTTP body size: 300 MB to support 256 MB multipart upload parts.
    // Handler-level checks enforce the real per-route limits (build size, plan
    // file upload caps, etc.), so this is just the outer safety net.
    let max_body_size: usize = 300 * 1024 * 1024;
    let public_concurrency_limit = resolved_conf
        .get_int_or_default(
            "public-concurrency-limit",
            default_public_concurrency_limit() as i64,
        )
        .max(1) as usize;

    // Note: Log level is configured in the full config, not API section
    // TraceLayer is configured with tracing::Level::INFO directly below

    // Initialize database pool. `db.max-connections` "auto" sizes it as the
    // PostgreSQL configuration docs describe; an API that needs more headroom
    // sets an explicit value, sized against the server's `max_connections`.
    tracing::debug!("hot.dev: API verifying database connectivity");
    let db_conf = hot::db::get_resolved_conf(conf.clone());
    let db = match hot::db::create_db_pool(&db_conf).await {
        Ok(pool) => {
            // Test the database connection
            match hot::db::test_connection(&pool).await {
                Ok(_) => {
                    tracing::debug!("hot.dev: API successfully connected to database");
                    Arc::new(pool)
                }
                Err(e) => {
                    tracing::error!("hot.dev: API failed to verify database connection: {}", e);
                    panic!("Database connection test failed: {}", e);
                }
            }
        }
        Err(e) => {
            tracing::error!("hot.dev: API failed to create database pool: {}", e);
            panic!("Failed to create database pool: {}", e);
        }
    };

    // Initialize build storage
    let storage = match build_storage_from_config(&conf).await {
        Ok(storage) => Arc::new(storage),
        Err(e) => {
            panic!("Failed to initialize build storage: {}", e);
        }
    };

    // Initialize file storage
    let file_storage: Arc<Box<dyn hot::file_storage::FileStorage>> =
        match hot::file_storage::file_storage_from_config(&conf).await {
            Ok(storage) => Arc::new(storage),
            Err(e) => {
                panic!("Failed to initialize file storage: {}", e);
            }
        };

    // Shared blob store for rehydrating spilled BlobRefs in read paths.
    // None when blob spill is disabled.
    let blob_store: Option<Arc<hot::blob::BlobStore>> =
        hot::blob::blob_store_from_conf(db.clone(), &conf).await;

    // Use provided stream pub/sub or create new one
    let stream_pubsub: Option<Arc<StreamPubSub>> = if shared_stream_pubsub.is_some() {
        debug!("hot.dev: API using shared stream pub/sub");
        shared_stream_pubsub
    } else {
        // Initialize stream pub/sub for real-time SSE updates. SQLite queue
        // mode keeps these transient notifications process-local.
        let queue_type_str = conf.get_str_or_default("queue.type", "sqlite");

        let pubsub_type = match queue_type_str.as_str() {
            "redis" => StreamPubSubType::Redis,
            _ => StreamPubSubType::Memory,
        };

        let redis_uri_str = conf.get_str_or_default("redis.uri", "");
        let redis_uri = if redis_uri_str.is_empty() {
            None
        } else {
            Some(redis_uri_str)
        };

        let redis_cluster = conf.get_bool_or_default("redis.cluster", false);

        match StreamPubSub::new(pubsub_type, redis_uri, redis_cluster) {
            Ok(pubsub) => {
                // Creating the pub/sub only parses the URI: confirm Redis
                // answers before reporting healthy.
                if matches!(pubsub_type, StreamPubSubType::Redis)
                    && let Err(e) = pubsub
                        .wait_until_reachable(
                            hot::stream::STARTUP_PING_ATTEMPTS,
                            hot::stream::STARTUP_PING_DELAY,
                        )
                        .await
                {
                    panic!("Redis stream pub/sub is not reachable: {}", e);
                }
                debug!(
                    "hot.dev: API created stream pub/sub (type: {:?})",
                    pubsub_type
                );
                Some(Arc::new(pubsub))
            }
            // A Redis queue means services may span processes or hosts, and
            // MCP HTTP+SSE delivery depends on shared pub/sub. Refuse to start
            // rather than serve with a broken cross-instance channel.
            Err(e) if matches!(pubsub_type, StreamPubSubType::Redis) => {
                panic!("Failed to create Redis stream pub/sub: {}", e);
            }
            Err(e) => {
                tracing::warn!(
                    "hot.dev: API failed to create stream pub/sub: {}. SSE will fall back to polling.",
                    e
                );
                None
            }
        }
    };

    // Create shared state tuple - include config for handlers to access limits
    let state = (
        db.clone(),
        storage.clone(),
        Arc::new(conf.clone()),
        stream_pubsub,
    );

    let app = build_router(
        state,
        file_storage,
        blob_store,
        client_ip_policy,
        max_body_size,
        public_concurrency_limit,
    );

    debug!("hot.dev: API max body size: {} bytes", max_body_size);
    debug!(
        "hot.dev: API public concurrency limit: {}",
        public_concurrency_limit
    );

    app
}

/// Default HTTP body limit for general JSON API routes (10 MB).
pub(crate) const DEFAULT_JSON_BODY_LIMIT: usize = 10 * 1024 * 1024;

/// Project, build and context routes of one environment. Environment keys call
/// them directly; org keys reach the same handlers through
/// `/v1/orgs/{org}/envs/{env}/...`, with grants projected onto that environment.
fn env_admin_routes(upload_body_limit: usize) -> Router<crate::ApiStateData> {
    Router::new()
        // Projects
        .route("/v1/projects", get(list_projects).post(create_project))
        .route(
            "/v1/projects/{project_id_or_slug}",
            get(get_project)
                .patch(update_project)
                .delete(delete_project),
        )
        .route(
            "/v1/projects/{project_id_or_slug}/activate",
            axum::routing::post(activate_project),
        )
        .route(
            "/v1/projects/{project_id_or_slug}/deactivate",
            axum::routing::post(deactivate_project),
        )
        // Builds - env-scoped endpoint for all builds across projects
        .route("/v1/builds", get(list_builds_by_env))
        // Builds - project-scoped endpoints
        .route(
            "/v1/projects/{project_id_or_slug}/builds",
            get(list_builds).post(upload_build.layer(DefaultBodyLimit::max(upload_body_limit))),
        )
        .route(
            "/v1/projects/{project_id_or_slug}/builds/deployed",
            get(get_deployed_build),
        )
        .route(
            "/v1/projects/{project_id_or_slug}/builds/live",
            get(get_live_build),
        )
        .route(
            "/v1/projects/{project_id_or_slug}/builds/{build_id}",
            get(get_build),
        )
        .route(
            "/v1/projects/{project_id_or_slug}/builds/{build_id}/download",
            get(download_build),
        )
        .route(
            "/v1/projects/{project_id_or_slug}/builds/{build_id}/deploy",
            axum::routing::post(deploy_build),
        )
        // Context Variables
        .route(
            "/v1/projects/{project_id_or_slug}/context",
            get(list_context_variables).post(create_context_variable),
        )
        .route(
            "/v1/projects/{project_id_or_slug}/context/{key}",
            axum::routing::put(update_context_variable).delete(delete_context_variable),
        )
        // Event Handlers (read-only, project-scoped)
        .route(
            "/v1/projects/{project_id_or_slug}/event-handlers",
            get(list_project_event_handlers),
        )
        // Schedules (read-only, project-scoped)
        .route(
            "/v1/projects/{project_id_or_slug}/schedules",
            get(list_project_schedules),
        )
}

/// Assemble the production routes independently of listener startup so runtime
/// role integration tests exercise the same middleware and routing boundaries.
pub(crate) fn build_router(
    state: crate::ApiStateData,
    file_storage: Arc<Box<dyn hot::file_storage::FileStorage>>,
    blob_store: Option<Arc<hot::blob::BlobStore>>,
    client_ip_policy: Arc<ClientIpPolicy>,
    max_body_size: usize,
    public_concurrency_limit: usize,
) -> Router {
    let db = state.0.clone();
    // Health endpoints stay outside GlobalConcurrencyLimitLayer so slow public
    // webhooks/MCP traffic cannot backpressure load-balancer health probes.
    let health_routes = Router::new()
        .route("/", get(root_handler))
        .route("/status", get(status_handler));

    // Create routes that don't require authentication
    let public_routes = Router::new()
        // Webhook endpoints — single catch-all handles both standard and custom domain routes:
        //   Standard:      /webhook/{org}/{env}/{service}/{path...}/{token}
        //   Custom domain: /webhook/{service}/{path...}/{token}
        // Per-endpoint auth is handled inside the handler based on meta.
        .route(
            "/webhook/{*full_path}",
            axum::routing::any(webhook_catch_all_handler),
        )
        // MCP (Model Context Protocol) — public route with per-tool auth
        // URL includes env_name for explicit environment targeting (like webhooks)
        // Streamable HTTP (POST) + deprecated HTTP+SSE compatibility (GET)
        .route(
            "/mcp/{org_slug}/{env_name}/{service}",
            axum::routing::post(mcp_handler_route).get(mcp_sse_handler_route),
        )
        // MCP HTTP+SSE transport — message POST endpoint
        .route(
            "/mcp/{org_slug}/{env_name}/{service}/messages",
            axum::routing::post(mcp_http_sse_messages_handler_route),
        )
        // Custom domain routes (org/env resolved from domain)
        .route(
            "/mcp/{service}",
            axum::routing::post(mcp_handler_domain_route).get(mcp_sse_handler_domain_route),
        )
        .route(
            "/mcp/{service}/messages",
            axum::routing::post(mcp_http_sse_messages_handler_domain_route),
        )
        // Which identity provider signs in the users of an MCP service (RFC 9728)
        .route(
            "/.well-known/oauth-protected-resource/mcp/{org_slug}/{env_name}/{service}",
            axum::routing::any(crate::handlers::mcp_oauth::metadata_handler),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp/{service}",
            axum::routing::any(crate::handlers::mcp_oauth::metadata_handler_domain),
        )
        // Hot 3.0.0's sub-org management API, replaced by /v1/orgs in 3.0.1.
        .route(
            "/v1/management",
            axum::routing::any(crate::handlers::orgs::management_api_gone),
        )
        .route(
            "/v1/management/{*rest}",
            axum::routing::any(crate::handlers::orgs::management_api_gone),
        )
        .merge(SwaggerUi::new("/docs/api").url("/openapi.json", ApiDoc::openapi()))
        .layer(DefaultBodyLimit::max(10 * 1024 * 1024)) // 10 MB for webhooks/MCP
        .layer(GlobalConcurrencyLimitLayer::new(public_concurrency_limit));

    let json_body_limit = DEFAULT_JSON_BODY_LIMIT.min(max_body_size);

    // Create API v1 routes that require authentication
    let api_v1_routes = Router::new()
        .merge(env_admin_routes(max_body_size))
        // Runs
        .route("/v1/runs", get(list_runs))
        .route("/v1/runs/stats", get(get_run_stats))
        .route("/v1/runs/{run_id}", get(get_run))
        .route("/v1/runs/{run_id}/subscribe", get(subscribe_to_run))
        .route("/v1/runs/{run_id}/cancel", axum::routing::post(cancel_run))
        .route(
            "/v1/runs/{run_id}/calls",
            axum::routing::delete(purge_run_calls),
        )
        // Tasks
        .route("/v1/tasks/{task_id}", get(get_task))
        .route("/v1/tasks/{task_id}/subscribe", get(subscribe_to_task))
        // Events
        .route(
            "/v1/events",
            axum::routing::post(publish_event).get(list_events),
        )
        .route("/v1/events/{event_id}", get(get_event))
        .route("/v1/events/{event_id}/runs", get(get_event_runs))
        // Sessions
        .route(
            "/v1/sessions",
            axum::routing::post(create_session)
                .get(list_sessions)
                .delete(revoke_all_sessions),
        )
        .route(
            "/v1/sessions/{session_id}",
            axum::routing::delete(revoke_session),
        )
        // Service Keys
        .route(
            "/v1/service-keys",
            axum::routing::post(create_service_key)
                .get(list_service_keys)
                .delete(revoke_all_service_keys),
        )
        .route(
            "/v1/service-keys/{service_key_id}",
            axum::routing::get(get_service_key)
                .patch(update_service_key)
                .delete(revoke_service_key),
        )
        // Custom Domains
        .route(
            "/v1/domains",
            axum::routing::post(create_domain).get(list_domains),
        )
        .route(
            "/v1/domains/{domain_id}",
            axum::routing::get(get_domain).delete(delete_domain),
        )
        .route(
            "/v1/domains/{domain_id}/verify",
            axum::routing::post(verify_domain),
        )
        // Environment info
        .route("/v1/env", get(get_env_info))
        // Environment SSE subscription (real-time dashboard updates)
        .route("/v1/env/subscribe", get(subscribe_to_env))
        // Call trace purges
        .route("/v1/env/calls", axum::routing::delete(purge_env_calls))
        .route(
            "/v1/streams/{stream_id}/calls",
            axum::routing::delete(purge_stream_calls),
        )
        // Organization usage and limits
        .route("/v1/org/usage", get(get_org_usage))
        // Stream subscription (SSE) — GET (classic) + POST (Streamable HTTP)
        .route(
            "/v1/streams/{stream_id}/subscribe",
            get(subscribe_to_stream).post(subscribe_to_stream_post),
        )
        // Atomic subscribe + publish (eliminates race conditions)
        .route(
            "/v1/streams/subscribe-with-event",
            axum::routing::post(subscribe_with_event),
        )
        // Files
        .route("/v1/files", get(list_files))
        .route("/v1/files/{file_id}", get(get_file).delete(delete_file))
        .route("/v1/files/{file_id}/download", get(download_file))
        // Blob references (spilled large payloads)
        .route("/v1/blobs/{blob_ref_id}/download", get(download_blob))
        // File upload (simple) — allows up to max_body_size (300 MB)
        .route(
            "/v1/files/upload/{*path}",
            axum::routing::put(upload_file.layer(DefaultBodyLimit::max(max_body_size))),
        )
        // Multipart uploads
        .route("/v1/files/uploads", axum::routing::post(initiate_upload))
        .route(
            "/v1/files/uploads/{upload_id}/{part_number}",
            axum::routing::put(upload_part_handler.layer(DefaultBodyLimit::max(max_body_size))),
        )
        .route(
            "/v1/files/uploads/{upload_id}/complete",
            axum::routing::post(complete_upload),
        )
        .route(
            "/v1/files/uploads/{upload_id}",
            axum::routing::delete(abort_upload),
        )
        .layer(DefaultBodyLimit::max(json_body_limit))
        .route_layer(middleware::from_fn(
            crate::auth::route_authorization_middleware,
        ))
        .route_layer(middleware::from_fn_with_state(
            db.clone(),
            access_log_middleware,
        ))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            rate_limit_middleware,
        ))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            authentication_middleware,
        ));

    let org_routes = crate::handlers::orgs::router(
        state.clone(),
        env_admin_routes(max_body_size),
        max_body_size,
    );

    // Domain resolution cache for custom domains (mcp.example.com, etc.)
    let domain_cache = DomainCache::new();

    // Combine all routes with middleware layers (outermost → innermost):
    //   Trace → BodyLimit → DomainResolution → Router →
    //   (authentication → rate_limit → access_log → route authorization → handler)
    // Route denials run inside rate limiting and the access log, so a
    // credential probing actions it lacks is throttled and audited.
    Router::new()
        .merge(health_routes)
        .merge(public_routes)
        .merge(api_v1_routes)
        .merge(org_routes)
        .layer(middleware::from_fn_with_state(
            client_ip_policy,
            client_ip_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            (db.clone(), domain_cache),
            domain_resolution_middleware,
        ))
        .layer(Extension(file_storage))
        .layer(Extension(blob_store))
        .layer(middleware::from_fn(error_envelope_middleware))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(request_span)
                .on_request(trace::DefaultOnRequest::new().level(tracing::Level::DEBUG))
                .on_response(trace::DefaultOnResponse::new().level(tracing::Level::DEBUG)),
        )
        // Outside the trace layer, so each request's span carries its ID.
        .layer(middleware::from_fn(hot::request_id::middleware))
        .with_state(state)
}

/// The span that gives a request's log lines its ID. At ERROR so it exists at
/// every log level: below the filter's level no line logged inside it would
/// carry the ID. A span's level only decides that; the span logs nothing itself.
fn request_span<B>(request: &axum::http::Request<B>) -> tracing::Span {
    let path = request.uri().path();
    let redacted = if path.starts_with("/webhook/") {
        hot::webhook_url::redact_url_token(path)
    } else {
        path.to_string()
    };
    tracing::error_span!(
        "http_request",
        method = %request.method(),
        uri = %redacted,
        request_id = %hot::request_id::of(request),
    )
}

pub async fn handler() -> &'static str {
    "hot.dev api server"
}

/// Give `/v1` errors that carry no JSON body the documented error envelope:
/// bare statuses (authentication, 404 for unknown routes, 405) and the plain
/// text that axum's extractor rejections send (400, 413, 415, 422). Webhook
/// and MCP bodies are left alone; webhook handlers write their own. Every 401
/// from `/v1` and MCP also gets the challenge HTTP requires.
async fn error_envelope_middleware(
    request: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
    let api = request.uri().path().starts_with("/v1/");
    let mcp = request.uri().path().starts_with("/mcp/");
    let sent_credential = crate::auth::bearer_token(request.headers()).is_some();
    let mut response = next.run(request).await;
    let events = response.headers().get(CONTENT_TYPE);
    if events.is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream")) {
        // nginx and proxies like it otherwise collect events before sending.
        response.headers_mut().insert(
            "x-accel-buffering",
            axum::http::HeaderValue::from_static("no"),
        );
    }
    if api || mcp {
        response = crate::auth::challenge_unauthorized(response, sent_credential);
    }
    let status = response.status();
    if !api || !(status.is_client_error() || status.is_server_error()) {
        return response;
    }
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let plain = content_type.starts_with("text/plain");
    if !content_type.is_empty() && !plain {
        if status == axum::http::StatusCode::TOO_MANY_REQUESTS {
            return with_retry_after_header(response).await;
        }
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let mut error = crate::models::ApiErrorResponse::for_status(status);
    if plain && let Ok(bytes) = axum::body::to_bytes(body, 8 * 1024).await {
        let message = String::from_utf8_lossy(&bytes).trim().to_string();
        if !message.is_empty() {
            error.error.message = message;
        }
    }
    parts.headers.remove(CONTENT_LENGTH);
    parts.headers.insert(
        CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    let body = serde_json::to_vec(&error).unwrap_or_default();
    axum::response::Response::from_parts(parts, axum::body::Body::from(body))
}

/// Copy a 429's `error.retry_after` into a `Retry-After` header when the
/// handler set only the body. Handlers that return `(StatusCode, Json)` have
/// no way to attach one.
async fn with_retry_after_header(response: axum::response::Response) -> axum::response::Response {
    use axum::http::header::RETRY_AFTER;
    if response.headers().contains_key(RETRY_AFTER) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 64 * 1024).await else {
        return axum::response::Response::from_parts(parts, axum::body::Body::empty());
    };
    let seconds = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|error| error.pointer("/error/retry_after")?.as_u64());
    if let Some(seconds) = seconds {
        parts
            .headers
            .insert(RETRY_AFTER, axum::http::HeaderValue::from(seconds));
    }
    axum::response::Response::from_parts(parts, axum::body::Body::from(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the error envelope middleware makes of a handler's response.
    async fn through_envelope<R>(response: R) -> axum::response::Response
    where
        R: axum::response::IntoResponse + Clone + Send + Sync + 'static,
    {
        use tower::ServiceExt;
        let app = axum::Router::new()
            .route(
                "/v1/thing",
                axum::routing::get(move || {
                    let response = response.clone();
                    async move { response }
                }),
            )
            .layer(middleware::from_fn(error_envelope_middleware));
        app.oneshot(
            axum::http::Request::get("/v1/thing")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_429_with_retry_after_in_the_body_gets_the_header() {
        use axum::http::StatusCode;
        let response = through_envelope((
            StatusCode::TOO_MANY_REQUESTS,
            axum::Json(serde_json::json!({
                "error": {"code": "rate_limit_exceeded", "message": "slow down", "retry_after": 7}
            })),
        ))
        .await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()["retry-after"], "7");
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["retry_after"], 7);

        // A handler's own header wins, and a body with no wait adds none.
        let response = through_envelope((
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", "3")],
            axum::Json(serde_json::json!({"error": {"retry_after": 7}})),
        ))
        .await;
        assert_eq!(response.headers()["retry-after"], "3");
        let response = through_envelope((
            StatusCode::TOO_MANY_REQUESTS,
            axum::Json(serde_json::json!({"error": {"code": "session_limit_exceeded"}})),
        ))
        .await;
        assert!(!response.headers().contains_key("retry-after"));
    }

    thread_local! {
        static LOG: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    }

    #[derive(Default)]
    struct ThreadLog;

    impl std::io::Write for ThreadLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            LOG.with(|log| log.borrow_mut().push_str(&String::from_utf8_lossy(bytes)));
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// What a line logged while handling a request looks like at a log level.
    fn line_inside_request(log_level: &str, path: &str) -> String {
        LOG.with(|log| log.borrow_mut().clear());
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_env_filter(tracing_subscriber::EnvFilter::new(log_level))
            .with_writer(ThreadLog::default)
            .finish();
        let mut request = axum::http::Request::get(path).body(()).unwrap();
        request
            .extensions_mut()
            .insert(hot::request_id::RequestId("request-1".into()));
        tracing::subscriber::with_default(subscriber, || {
            let _span = request_span(&request).entered();
            tracing::error!("inside the request");
        });
        LOG.with(|log| log.borrow().clone())
    }

    #[test]
    fn a_requests_lines_carry_its_id_at_every_log_level() {
        for log_level in ["trace", "debug", "info", "warn", "error"] {
            let line = line_inside_request(log_level, "/v1/org");
            assert!(
                line.contains(r#""request_id":"request-1""#),
                "{log_level}: {line}"
            );
        }
    }

    #[test]
    fn a_requests_span_hides_a_webhooks_capability_token() {
        let line = line_inside_request("info", "/webhook/hook/capability-token");
        assert!(line.contains("/webhook/hook/[redacted]"), "{line}");
        assert!(!line.contains("capability-token"), "{line}");

        let trailing = line_inside_request("info", "/webhook/hook/capability-token/");
        assert!(trailing.contains("/webhook/hook/[redacted]/"), "{trailing}");
        assert!(!trailing.contains("capability-token"), "{trailing}");
    }

    #[tokio::test]
    async fn per_route_upload_body_limit_overrides_default_json_limit() {
        use axum::body::Bytes;
        use axum::http::StatusCode;
        use tower::ServiceExt;

        async fn echo_len(body: Bytes) -> String {
            body.len().to_string()
        }

        let app: Router = Router::new()
            .route("/json", axum::routing::post(echo_len))
            .route(
                "/upload",
                axum::routing::post(echo_len.layer(DefaultBodyLimit::max(64))),
            )
            .layer(DefaultBodyLimit::max(16));

        let payload = vec![b'x'; 32];
        let json_res = app
            .clone()
            .oneshot(
                axum::http::Request::post("/json")
                    .body(axum::body::Body::from(payload.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(json_res.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let upload_res = app
            .oneshot(
                axum::http::Request::post("/upload")
                    .body(axum::body::Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(upload_res.status(), StatusCode::OK);
    }
}
