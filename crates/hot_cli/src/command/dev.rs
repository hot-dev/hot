//! `hot dev` — file-watching local development server. Spins up the API,
//! worker, scheduler, and watcher in a single process.

use std::io;
use std::path::Path;
use std::str::FromStr;

use hot::data::msg::Message;
use hot::db::{DatabasePool, Run, Task, TaskError, TaskStatus};
use hot::lang::hot::task::TaskRequest;
use hot::log::LogTarget;
use hot::queue::QueueType;
use hot::queue::sqlite::{SqliteQueueAdmin, SqliteQueueMessageSnapshot, SqliteQueueMessageState};
use hot::stream::{StreamPubSub, StreamPubSubType};
use hot::val::Val;
use tracing::{Level, debug, error, info, warn};

use crate::Env;
use crate::build_info;
use crate::cli::{EmitterOptions, GlobalOptions};
use crate::command::api::run_api_with_stream_pubsub;
use crate::command::app::run_app;
use crate::command::deploy::setup_live_build_for_dev_with_color;
use crate::command::init::check_and_run_init_if_needed;
use crate::command::scheduler::{run_scheduler, wait_for_initial_sync};
use crate::command::worker::{
    run_task_worker_with_stream_pubsub, run_worker_with_stream_pubsub_shared_context,
};
use crate::conf::{
    apply_env_vars, create_default_conf, get_merged_src_paths, get_merged_test_paths, load_ctx,
    reload_conf_after_init, reload_dotenv_files,
};
use crate::{PROJECT_QUEUE_SESSION_LOCK_PATH, open_project_queue_session_lock};

const HOT_DEV_WORKER_SHUTDOWN_TIMEOUT_SECONDS: i64 = 1;
const HOT_DEV_TASK_SHUTDOWN_DRAIN_SECONDS: i64 = 5;
const DEV_RESTART_RUN_ERROR: &str = "Run abandoned when the local dev session restarted";

fn message_stream_id(message: &Message) -> Option<uuid::Uuid> {
    for path in ["execution_context", "event"] {
        if let Some(container) = message.body.get(path)
            && let Some(value) = container.get("stream_id")
            && let Ok(id) = uuid::Uuid::parse_str(&value.get_str(""))
        {
            return Some(id);
        }
    }
    None
}

fn is_queue(queue_name: &str, expected: &str) -> bool {
    queue_name == expected
        || queue_name
            .strip_prefix('{')
            .and_then(|name| name.strip_suffix('}'))
            .is_some_and(|name| name == expected)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct DevQueueReconciliation {
    failed_runs: u64,
    failed_tasks: usize,
}

/// Keep other profiles' durable work intact when restarting this local host.
/// Queue payloads are routing hints; the database row establishes ownership.
async fn selected_dev_queue_messages(
    db: &DatabasePool,
    messages: &[SqliteQueueMessageSnapshot],
    configured_task_queue: Option<&str>,
    selected_env: &uuid::Uuid,
) -> Result<Vec<SqliteQueueMessageSnapshot>, String> {
    let metadata = db.with_scope(hot::db::DatabaseScope::Maintenance {
        operation: hot::db::MaintenanceOperation::Queue,
        org_id: None,
    });
    let mut selected = Vec::new();
    for snapshot in messages {
        let owner_env = if is_queue(&snapshot.queue_name, "hot:event") {
            let message = snapshot.decode::<Message>().map_err(|e| e.to_string())?;
            match hot::db::Event::get_event(&metadata, &message.id).await {
                Ok(event) => Some(event.env_id),
                Err(hot::db::EventError::NotFound) => {
                    if let Some(stream_id) = message_stream_id(&message) {
                        match hot::db::Stream::get_stream(&metadata, &stream_id).await {
                            Ok(stream) => Some(stream.env_id),
                            Err(hot::db::StreamError::NotFound) => None,
                            Err(error) => return Err(error.to_string()),
                        }
                    } else {
                        None
                    }
                }
                Err(error) => return Err(error.to_string()),
            }
        } else if is_queue(&snapshot.queue_name, "hot:task")
            || configured_task_queue.is_some_and(|name| is_queue(&snapshot.queue_name, name))
        {
            let request = snapshot
                .decode::<TaskRequest>()
                .map_err(|e| e.to_string())?;
            let task_id = uuid::Uuid::parse_str(&request.task_id).map_err(|e| e.to_string())?;
            match Task::get(&metadata, &task_id).await {
                Ok(task) => Some(task.env_id),
                Err(TaskError::NotFound) => None,
                Err(error) => return Err(error.to_string()),
            }
        } else {
            None
        };
        if owner_env == Some(*selected_env) {
            selected.push(snapshot.clone());
        }
    }
    Ok(selected)
}

async fn reconcile_discarded_queue_messages(
    db: &DatabasePool,
    messages: &[SqliteQueueMessageSnapshot],
    configured_task_queue: Option<&str>,
    selected_env: &uuid::Uuid,
) -> Result<DevQueueReconciliation, String> {
    // Validate the entire batch before the first mutation, including SQLite
    // where a bound DatabasePool does not enforce row filtering.
    let owned =
        selected_dev_queue_messages(db, messages, configured_task_queue, selected_env).await?;
    if owned.len() != messages.len() {
        return Err("Dev recovery batch includes work outside the selected environment".into());
    }
    let mut stream_ids = ahash::AHashSet::new();
    let mut task_ids = ahash::AHashSet::new();

    for snapshot in messages {
        if is_queue(&snapshot.queue_name, "hot:event") {
            // Ready events have not started a Run. Leased and dead-lettered
            // events can both identify execution abandoned by the previous
            // process; the latter may have exhausted while recovering a lease.
            if snapshot.state == SqliteQueueMessageState::Ready {
                continue;
            }
            let message = snapshot.decode::<Message>().map_err(|error| {
                format!(
                    "could not inspect an interrupted event in queue '{}': {error}",
                    snapshot.queue_name
                )
            })?;
            match hot::db::Event::get_event(db, &message.id).await {
                Ok(event) => {
                    if event.env_id != *selected_env {
                        return Err("Interrupted event is outside the selected environment".into());
                    }
                    let stream = hot::db::Stream::get_stream(db, &event.stream_id)
                        .await
                        .map_err(|e| e.to_string())?;
                    if stream.env_id != *selected_env {
                        return Err("Interrupted event has an incompatible durable stream".into());
                    }
                    // Use the durable event's stream, never a payload's hint.
                    stream_ids.insert(stream.stream_id);
                }
                Err(hot::db::EventError::NotFound) => {
                    let stream_id = message_stream_id(&message)
                        .ok_or_else(|| "Interrupted event has no durable owner".to_string())?;
                    let stream = hot::db::Stream::get_stream(db, &stream_id)
                        .await
                        .map_err(|e| e.to_string())?;
                    if stream.env_id != *selected_env {
                        return Err("Interrupted stream is outside the selected environment".into());
                    }
                    stream_ids.insert(stream.stream_id);
                }
                Err(error) => return Err(error.to_string()),
            }
            continue;
        }

        let is_task_queue = is_queue(&snapshot.queue_name, "hot:task")
            || configured_task_queue.is_some_and(|name| is_queue(&snapshot.queue_name, name));
        if is_task_queue {
            let request = snapshot.decode::<TaskRequest>().map_err(|error| {
                format!(
                    "could not inspect an interrupted task in queue '{}': {error}",
                    snapshot.queue_name
                )
            })?;
            let task_id = uuid::Uuid::parse_str(&request.task_id).map_err(|error| {
                format!(
                    "could not parse interrupted task ID '{}' in queue '{}': {error}",
                    request.task_id, snapshot.queue_name
                )
            })?;
            task_ids.insert(task_id);
        }
    }

    let mut result = DevQueueReconciliation::default();
    for stream_id in stream_ids {
        result.failed_runs +=
            Run::fail_orphaned_runs_by_stream_id(db, &stream_id, DEV_RESTART_RUN_ERROR)
                .await
                .map_err(|error| {
                    format!("failed to reconcile runs in stream {stream_id}: {error}")
                })?;
    }
    let task_error = serde_json::json!({
        "$type": "::hot::task/Failure",
        "$val": {
            "msg": "Task abandoned when the local dev session restarted",
            "err": serde_json::Value::Null,
        }
    });
    for task_id in task_ids {
        let task = match Task::get(db, &task_id).await {
            Ok(task) => task,
            Err(TaskError::NotFound) => continue,
            Err(error) => {
                return Err(format!(
                    "failed to load interrupted task {task_id}: {error}"
                ));
            }
        };
        if task.env_id != *selected_env {
            return Err("Interrupted task is outside the selected environment".into());
        }
        let duration_override = (task.task_status_id == TaskStatus::Queued.as_id()).then_some(0);
        if Task::complete(
            db,
            &task_id,
            &TaskStatus::Failed,
            Some(&task_error),
            duration_override,
            None,
        )
        .await
        .map_err(|error| format!("failed to reconcile interrupted task {task_id}: {error}"))?
        {
            result.failed_tasks += 1;
        }
    }

    Ok(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DevDiagnosticDestination {
    Console,
    Log,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DevDiagnosticOutput {
    destination: DevDiagnosticDestination,
    color: bool,
}

impl DevDiagnosticOutput {
    fn from_conf(conf: &Val) -> Self {
        Self::for_target(
            hot::log::get_log_target_from_conf(conf),
            hot::log::console_ansi_enabled(),
        )
    }

    fn for_target(target: LogTarget, console_ansi: bool) -> Self {
        match target {
            LogTarget::Stdout => Self {
                destination: DevDiagnosticDestination::Console,
                color: console_ansi,
            },
            LogTarget::File => Self {
                destination: DevDiagnosticDestination::Log,
                color: false,
            },
            LogTarget::None => Self {
                destination: DevDiagnosticDestination::Disabled,
                color: false,
            },
        }
    }
}

fn write_console_diagnostic(diagnostic: &str) {
    use std::io::Write;

    let stdout = std::io::stdout();
    let mut stdout = stdout.lock();
    let _ = stdout.write_all(diagnostic.as_bytes());
    if !diagnostic.ends_with('\n') {
        let _ = stdout.write_all(b"\n");
    }
    let _ = stdout.flush();
}

fn report_dev_error(output: DevDiagnosticOutput, context: &str, diagnostic: &str) {
    if output.destination == DevDiagnosticDestination::Disabled || !tracing::enabled!(Level::ERROR)
    {
        return;
    }

    match output.destination {
        DevDiagnosticDestination::Console => {
            error!("{}", context);
            write_console_diagnostic(diagnostic);
        }
        DevDiagnosticDestination::Log => error!("{}: {}", context, diagnostic),
        DevDiagnosticDestination::Disabled => unreachable!(),
    }
}

fn report_dev_warning(output: DevDiagnosticOutput, context: &str, diagnostic: &str) {
    if output.destination == DevDiagnosticDestination::Disabled || !tracing::enabled!(Level::WARN) {
        return;
    }

    match output.destination {
        DevDiagnosticDestination::Console => {
            warn!("{}", context);
            write_console_diagnostic(diagnostic);
        }
        DevDiagnosticDestination::Log => warn!("{}: {}", context, diagnostic),
        DevDiagnosticDestination::Disabled => unreachable!(),
    }
}

fn report_dev_note(output: DevDiagnosticOutput, context: &str, details: &str) {
    if output.destination == DevDiagnosticDestination::Disabled || !tracing::enabled!(Level::INFO) {
        return;
    }

    match output.destination {
        DevDiagnosticDestination::Console => {
            info!("{}", context);
            write_console_diagnostic(details);
        }
        DevDiagnosticDestination::Log => info!("{}: {}", context, details),
        DevDiagnosticDestination::Disabled => unreachable!(),
    }
}

pub(crate) async fn run_dev(
    conf: Val,
    context_storage: Option<ahash::AHashMap<String, hot::val::Val>>,
    ctx_files: Vec<String>,
    conf_files: Vec<String>,
    open_browser: bool,
    providers: &crate::CliProviders,
) {
    info!(
        "hot.dev: starting development servers, version: {} ({})",
        build_info::VERSION,
        build_info::git_sha_short()
    );
    let _dev_shutdown_policy = tokio::spawn(run_hot_dev_shutdown_signal_policy());

    let dev_context_storage = std::sync::Arc::new(std::sync::RwLock::new(context_storage))
        as hot_worker::server::DevContextStorage;

    // Check if initialization is needed
    let init_ran = match check_and_run_init_if_needed(&conf, providers).await {
        Ok(ran) => ran,
        Err(e) => {
            error!("Auto-initialization failed: {}", e);
            // `hot init` can't help when the database is unreachable or refuses
            // the configured credentials.
            if !e.starts_with("Cannot connect to the database") {
                error!(
                    "Please run 'hot init' manually to set up your environment; on PostgreSQL, \
                     pass the schema owner's --db.migration-uri"
                );
            }
            std::process::exit(1);
        }
    };

    // If init was run, reload configuration to pick up correct paths
    // After init, .hot/ directory exists, so has_project_config() will return true
    // and db paths will correctly resolve to .hot/db/
    let conf = if init_ran {
        info!("hot.dev: Reloading configuration after initialization...");
        // Give SQLite time to fully checkpoint WAL and release file locks after init
        // This prevents race conditions where services connect before schema is visible
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

        if Path::new("hot.hot").exists() {
            // Full reload including hot.hot config file
            match reload_conf_after_init(&conf) {
                Ok(new_conf) => new_conf,
                Err(e) => {
                    error!("Failed to reload configuration: {}", e);
                    error!("Please restart 'hot dev' to use the new configuration");
                    std::process::exit(1);
                }
            }
        } else {
            // No hot.hot file, but .hot/ directory exists after init
            // Rebuild default config which will now use local .hot/db/ path
            let mut new_conf = create_default_conf();
            new_conf = apply_env_vars(new_conf);
            new_conf
        }
    } else {
        conf
    };
    let conf = apply_hot_dev_shutdown_defaults(conf, &conf_files);
    if conf.get_bool_or_default("dev.ai-check", true) {
        for hint in crate::command::ai::stale_ai_hints() {
            warn!("hot.dev: {hint}");
        }
    }
    let queue_type = QueueType::from_str(&conf.get_str_or_default("queue.type", "sqlite"))
        .unwrap_or(QueueType::Memory);

    // Hold this advisory lock for the entire dev session. Acquiring it before
    // any queue mutation prevents a second `hot dev` from clearing work owned
    // by the first process before it later discovers occupied service ports.
    let mut dev_instance_lock = if queue_type == QueueType::Sqlite {
        match open_project_queue_session_lock(Path::new(PROJECT_QUEUE_SESSION_LOCK_PATH)) {
            Ok(lock) => Some(lock),
            Err(error) => {
                error!("hot.dev: Failed to open project dev lock: {}", error);
                std::process::exit(1);
            }
        }
    } else {
        None
    };
    let _dev_instance_guard = match dev_instance_lock.as_mut() {
        Some(lock) => match lock.try_write() {
            Ok(guard) => Some(guard),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                error!("hot.dev: This project's SQLite queue session is already in use");
                error!("Stop the other hot dev or standalone Hot services before starting hot dev");
                std::process::exit(1);
            }
            Err(error) => {
                error!("hot.dev: Failed to acquire project dev lock: {}", error);
                std::process::exit(1);
            }
        },
        None => None,
    };
    let diagnostic_output = DevDiagnosticOutput::from_conf(&conf);

    // Create or update live build for development
    // Extract global options from conf for live build setup
    let global_options = GlobalOptions {
        conf_files: vec![],
        ctx_files,
        project: None,
        src_paths: vec![],
        test_paths: vec![],
        resource_paths: vec![],
        no_gitignore: false,
        engine_threads: None,
        jit_mode: None,
        jit_threshold: None,
        jit_hof_fusion: None,
        jit_share: None,
        db_uri: None,
        db_migration_uri: None,
        profile: None,
        log_level: None,
        log_target: None,
        log_dir: None,
        log_rotation: None,
        log_retention: None,
        log_format: None,
        deploy_auto: Some(true),
        emitter: EmitterOptions { emitter_type: None },
        with_tests: None,
    };

    let src_paths = get_merged_src_paths(&conf, None, &[]);
    let test_paths = get_merged_test_paths(&conf, None, &[]);

    // Check the sources before proceeding. Missing context variables are
    // looked at below, once the database that may hold them is migrated.
    let project_name = hot::project::get_default_project_name(&conf);
    let context_storage_snapshot = dev_context_storage
        .read()
        .ok()
        .and_then(|guard| guard.clone());
    let mut warnings = hot::lang::errors::CompilerErrors::new();
    if let Err(e) = hot::lang::engine::Engine::check_sources_pipeline_with_context_warnings(
        &src_paths,
        &test_paths,
        Some(&conf),
        Some(&project_name),
        context_storage_snapshot.as_ref(),
        diagnostic_output.color,
        Some(&mut warnings),
    ) {
        if hot::env::is_local_dev() {
            report_dev_warning(diagnostic_output, "hot.dev: Source validation failed", &e);
            warn!("hot.dev: Continuing in local dev mode");
        } else {
            report_dev_error(diagnostic_output, "hot.dev: Source validation failed", &e);
            std::process::exit(1);
        }
    }

    // Run database migrations to ensure schema is up to date
    // This is safe to run every time - migrations are idempotent
    if !conf.get_str("db.uri").is_empty() && hot::db::schema_changes_enabled(&conf) {
        info!("hot.dev: Running database migrations...");
        if let Err(e) = crate::run_migrations_with_bootstrap(&conf, providers).await {
            crate::report_migration_failure("Failed to run database migrations", &e);
            error!("Cannot start dev servers without a valid database schema");
            std::process::exit(1);
        }
    }

    crate::command::context::drop_warnings_for_keys_in_database(
        &mut warnings,
        &conf,
        &project_name,
    )
    .await;
    if let Some((summary, details)) = missing_ctx_report(&warnings) {
        if hot::env::is_local_dev() {
            report_dev_warning(diagnostic_output, &summary, &details);
        } else {
            report_dev_error(diagnostic_output, &summary, &details);
            std::process::exit(1);
        }
    }
    // `hot dev` serves the default project, so the commands need no `-p`.
    if let Some(details) =
        crate::command::context::package_keys_details(&warnings.package_keys, None)
    {
        report_dev_note(
            diagnostic_output,
            "hot.dev: your code calls packages whose keys are not set",
            &details,
        );
    }

    // `hot dev` keeps the historical session-scoped queue lifecycle even
    // when SQLite is the backend. Reset at startup (rather than shutdown) so
    // hard kills cannot leave work that unexpectedly replays next time.
    // Before deleting queue rows, use their durable payloads to mark Runs and
    // Tasks from the interrupted session terminal in the application DB.
    // Standalone SQLite services retain normal durable recovery semantics.
    if queue_type == QueueType::Sqlite {
        info!("hot.dev: Starting a new SQLite queue session");
        let admin = SqliteQueueAdmin::default();
        let mut snapshots = match admin.message_snapshots().await {
            Ok(messages) => messages,
            Err(error) => {
                error!(
                    "hot.dev: Failed to inspect managed SQLite queues before startup: {}",
                    error
                );
                error!(
                    "Cannot start a new dev session safely; inspect the queue files in .hot/db/queue/"
                );
                std::process::exit(1);
            }
        };

        if !snapshots.is_empty() && !conf.get_str("db.uri").is_empty() {
            let db = match crate::profile::create_cli_db_pool(&conf).await {
                Ok(db) => db,
                Err(error) => {
                    error!(
                        "hot.dev: Failed to connect to the database while reconciling the previous dev session: {}",
                        error
                    );
                    error!("Queue rows were preserved; fix the database error and restart");
                    std::process::exit(1);
                }
            };
            let configured_task_queue = conf.get_str_or_default("queue.name", "");
            let configured_task_queue =
                (!configured_task_queue.is_empty()).then_some(configured_task_queue.as_str());
            let (_, selected_env, _) = match crate::profile::resolve_cli_identity(&db, &conf).await
            {
                Ok(identity) => identity,
                Err(error) => {
                    error!(
                        "Cannot resolve dev recovery profile; queue rows were preserved: {error}"
                    );
                    std::process::exit(1);
                }
            };
            snapshots = match selected_dev_queue_messages(
                &db,
                &snapshots,
                configured_task_queue,
                &selected_env,
            )
            .await
            {
                Ok(selected) => selected,
                Err(error) => {
                    error!("Cannot verify dev queue ownership; queue rows were preserved: {error}");
                    std::process::exit(1);
                }
            };
            match reconcile_discarded_queue_messages(
                &db,
                &snapshots,
                configured_task_queue,
                &selected_env,
            )
            .await
            {
                Ok(reconciled) => debug!(
                    failed_runs = reconciled.failed_runs,
                    failed_tasks = reconciled.failed_tasks,
                    "hot.dev: Reconciled work interrupted in the previous dev session"
                ),
                Err(error) => {
                    error!(
                        "hot.dev: Failed to reconcile the previous dev session: {}",
                        error
                    );
                    error!("Queue rows were preserved; fix the database error and restart");
                    std::process::exit(1);
                }
            }
        } else if !snapshots.is_empty() {
            error!(
                "Cannot verify dev queue ownership without a database; queue rows were preserved"
            );
            std::process::exit(1);
        }

        match admin.clear_snapshots(&snapshots).await {
            Ok(cleared) => {
                debug!(
                    queues = ?cleared,
                    "hot.dev: Cleared managed SQLite queues from the previous dev session"
                );
            }
            Err(error) => {
                error!(
                    "hot.dev: Failed to clear managed SQLite queues before startup: {}",
                    error
                );
                error!(
                    "Cannot start a new dev session safely; inspect the queue files in .hot/db/queue/"
                );
                std::process::exit(1);
            }
        }
    }

    // CRITICAL: Wait for live build to complete before starting any services
    // This ensures event handlers and schedules are ready before worker processes events
    info!("hot.dev: Setting up live build and extracting event handlers...");
    if let Err(e) = setup_live_build_for_dev_with_color(
        &conf,
        &global_options,
        &src_paths,
        &test_paths,
        diagnostic_output.color,
    )
    .await
    {
        report_dev_error(diagnostic_output, "Failed to setup live build for dev", &e);
        error!("Cannot start dev servers without a valid build");
        std::process::exit(1);
    }
    info!("hot.dev: Live build ready, event handlers extracted and deployed");

    // Create a shared stream pub/sub for development mode
    // This ensures API and Worker share the same in-memory pub/sub
    let shared_stream_pubsub: Option<std::sync::Arc<StreamPubSub>> = if matches!(
        queue_type,
        QueueType::Memory | QueueType::Sqlite
    ) {
        // In-memory mode requires shared pub/sub instance
        match StreamPubSub::new(StreamPubSubType::Memory, None, false) {
            Ok(pubsub) => {
                debug!("hot.dev: Created shared in-memory stream pub/sub for API, APP, and Worker");
                Some(std::sync::Arc::new(pubsub))
            }
            Err(e) => {
                warn!(
                    "hot.dev: Failed to create shared stream pub/sub: {}. SSE streaming may not work.",
                    e
                );
                None
            }
        }
    } else {
        // Redis mode - each service connects to Redis independently
        None
    };

    // `hot webhooks --local` is a process of its own and can't see a port
    // given to this one on the command line.
    crate::command::webhooks::record_dev_api_url(&hot::env::api_url(&conf));

    // Now spawn services in order: API, APP, Scheduler, then Worker
    // API and APP don't depend on build, so they can start immediately
    // Both API and APP need the shared stream pub/sub for real-time SSE updates
    let api_handle = tokio::spawn(run_api_with_stream_pubsub(
        Env::Development,
        conf.clone(),
        shared_stream_pubsub.clone(),
    ));
    let app_handle = tokio::spawn(run_app(
        Env::Development,
        conf.clone(),
        shared_stream_pubsub.clone(),
    ));

    // Open browser to APP URL if requested (via --open flag or dev.open config)
    if open_browser {
        let app_host = conf
            .get("app")
            .and_then(|app| {
                let host = app.get_str("host");
                if host.is_empty() { None } else { Some(host) }
            })
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let app_port = conf
            .get("app")
            .map(|app| app.get_int("port") as u16)
            .unwrap_or(4680);

        let url = format!("http://{}:{}", app_host, app_port);
        tokio::task::spawn_blocking(move || {
            // Brief delay to ensure server is listening
            std::thread::sleep(std::time::Duration::from_millis(500));
            info!("hot.dev: Opening browser to {}", url);

            if let Err(e) = open::that(&url) {
                warn!("hot.dev: Failed to open browser: {}", e);
            }
        });
    }

    let (initial_sync_tx, initial_sync) = tokio::sync::mpsc::channel(1);
    let scheduler_handle = tokio::spawn(run_scheduler(
        Env::Development,
        conf.clone(),
        Some(initial_sync_tx),
    ));

    // Check Docker availability when the backend is Docker
    let box_enabled = conf.get_bool_or_default("box.enabled", false);
    let box_backend = conf
        .get("box")
        .and_then(|b| b.get("backend"))
        .map(|v| v.to_string().trim_matches('"').to_string())
        .unwrap_or_else(|| "docker".to_string());

    // Only a warning depends on the answer, so nothing waits for it.
    if box_enabled && box_backend == "docker" {
        tokio::spawn(async {
            match tokio::process::Command::new("docker")
                .arg("info")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await
            {
                Ok(status) if status.success() => {}
                _ => {
                    warn!(
                        "hot.dev: Docker not found or not running — \
                         ::hot::box/start tasks wait in the queue until Docker answers. \
                         Install and start Docker to enable container tasks, \
                         or set hot.box.enabled to false."
                    );
                }
            }
        });
    }

    // Start task worker for processing ::hot::task/start and ::hot::box/start tasks
    info!("hot.dev: Starting task worker...");
    let task_worker_handle = tokio::spawn(run_task_worker_with_stream_pubsub(
        Env::Development,
        conf.clone(),
        shared_stream_pubsub.clone(),
    ));

    // The worker starts last, once the scheduler has synced its schedules.
    wait_for_initial_sync(initial_sync).await;
    info!("hot.dev: Starting worker...");
    let worker_handle = tokio::spawn(run_worker_with_stream_pubsub_shared_context(
        Env::Development,
        conf.clone(),
        Some(dev_context_storage.clone()),
        shared_stream_pubsub,
    ));

    // Start file watcher for hot reload of event handlers and schedules
    // Use a shared shutdown flag so we can cleanly stop the watcher
    let watcher_shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watcher_shutdown_clone = watcher_shutdown.clone();
    let watcher_handle = spawn_dev_file_watcher(
        conf.clone(),
        global_options,
        src_paths,
        watcher_shutdown_clone,
        dev_context_storage,
    );

    // Wait for main services to complete (they will complete when Ctrl-C is pressed)
    let _ = tokio::join!(
        api_handle,
        app_handle,
        scheduler_handle,
        worker_handle,
        task_worker_handle
    );

    // Signal the file watcher to shut down and wait briefly for it
    watcher_shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
    // Give the watcher up to 200ms to notice the shutdown flag and exit cleanly
    let _ = tokio::time::timeout(tokio::time::Duration::from_millis(200), watcher_handle).await;

    crate::command::webhooks::forget_dev_api_url();
    info!("hot.dev: all services shut down");

    // Force exit to terminate any orphaned spawn_blocking tasks (e.g., VM compilation)
    // These cannot be cancelled gracefully and would otherwise block the tokio runtime
    std::process::exit(0);
}

fn apply_hot_dev_shutdown_defaults(conf: Val, conf_files: &[String]) -> Val {
    let mut conf = conf;

    if std::env::var_os("HOT_WORKER_SHUTDOWN_TIMEOUT").is_none()
        && !hot_conf_declares_key("worker.shutdown-timeout", conf_files)
    {
        let production_default = hot_worker::server::DEFAULT_SHUTDOWN_TIMEOUT_SECONDS as i64;
        let current = conf.get_int_or_default("worker.shutdown-timeout", production_default);
        if current == production_default {
            conf = conf.set_int(
                "worker.shutdown-timeout",
                Some(HOT_DEV_WORKER_SHUTDOWN_TIMEOUT_SECONDS),
                production_default,
            );
        }
    }

    if std::env::var_os("HOT_TASK_SHUTDOWN_DRAIN_SECONDS").is_none()
        && !hot_conf_declares_key("task.shutdown-drain-seconds", conf_files)
    {
        let production_default = hot_task_worker::shutdown::DEFAULT_CODE_DRAIN_SECS as i64;
        let current = conf.get_int_or_default("task.shutdown-drain-seconds", production_default);
        if current == production_default {
            conf = conf.set_int(
                "task.shutdown-drain-seconds",
                Some(HOT_DEV_TASK_SHUTDOWN_DRAIN_SECONDS),
                production_default,
            );
        }
    }

    conf
}

async fn run_hot_dev_shutdown_signal_policy() {
    let mut signals = hot::signal::shutdown_signals();
    let mut ctrl_c_seen = false;

    loop {
        match signals.recv().await {
            Ok(hot::signal::ShutdownSignal::Interrupt) if ctrl_c_seen => {
                eprintln!("\nhot: force quit");
                info!("hot.dev: force quit on repeated Ctrl+C");
                std::process::exit(130);
            }
            Ok(hot::signal::ShutdownSignal::Interrupt) => {
                ctrl_c_seen = true;
                eprintln!("\nhot: shutting down gracefully. Ctrl+C again to force quit.");
                info!("hot.dev: graceful shutdown requested by Ctrl+C");
            }
            Ok(hot::signal::ShutdownSignal::Terminate) => {
                info!("hot.dev: graceful shutdown requested by SIGTERM");
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                debug!(
                    skipped,
                    "hot.dev: shutdown signal policy skipped lagged signal event"
                );
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
    }
}

fn hot_conf_declares_key(key: &str, conf_files: &[String]) -> bool {
    let default_conf = std::iter::once("hot.hot");
    let cli_conf_files = conf_files.iter().map(String::as_str);

    default_conf.chain(cli_conf_files).any(|path| {
        std::fs::read_to_string(path)
            .map(|content| hot_conf_content_declares_key(&content, key))
            .unwrap_or(false)
    })
}

fn hot_conf_content_declares_key(content: &str, key: &str) -> bool {
    let qualified_key = format!("hot.{key}");
    content.lines().any(|line| {
        let without_comment = line.split("//").next().unwrap_or("").trim();
        without_comment.starts_with(key) || without_comment.starts_with(&qualified_key)
    })
}

/// What `hot dev` says about required context variables that aren't set: a
/// summary line, then each key with the command that sets it.
fn missing_ctx_report(warnings: &hot::lang::errors::CompilerErrors) -> Option<(String, String)> {
    let mut seen = ahash::AHashSet::new();
    let mut details = String::new();
    for warning in &warnings.warnings {
        if let hot::lang::errors::CompilerError::MissingContext {
            key, required_by, ..
        } = warning
            && seen.insert(key)
        {
            details.push_str(&format!(
                "  - {key}   (required by {required_by})\n    {}\n",
                hot::build::ctx_set_command(key, None)
            ));
        }
    }
    let summary = match seen.len() {
        0 => return None,
        1 => "hot.dev: 1 required context variable is not set".to_string(),
        n => format!("hot.dev: {n} required context variables are not set"),
    };
    details.push_str(
        "Code that reads an unset variable fails. Set it with its command above, in Hot App or in hot/ctx.hot.\n",
    );
    Some((summary, details))
}

fn collect_dev_ctx_files(cli_ctx_files: &[String]) -> Vec<String> {
    let mut ctx_files = Vec::new();

    if Path::new("hot/ctx.hot").exists() {
        ctx_files.push("hot/ctx.hot".to_string());
    }

    ctx_files.extend(cli_ctx_files.iter().cloned());
    ctx_files
}

fn reload_dev_context_storage(
    dev_context_storage: &hot_worker::server::DevContextStorage,
    cli_ctx_files: &[String],
) -> Result<Option<usize>, String> {
    let ctx_files = collect_dev_ctx_files(cli_ctx_files);
    if ctx_files.is_empty() {
        let mut guard = dev_context_storage
            .write()
            .map_err(|_| "Failed to write dev context storage".to_string())?;
        *guard = None;
        return Ok(None);
    }

    let ctx_storage = load_ctx(&ctx_files)?;
    let loaded_count = ctx_storage.len();
    let next_storage = if ctx_storage.is_empty() {
        None
    } else {
        Some(ctx_storage)
    };

    let mut guard = dev_context_storage
        .write()
        .map_err(|_| "Failed to write dev context storage".to_string())?;
    *guard = next_storage;

    Ok(Some(loaded_count))
}

/// File watcher for dev mode - watches source files and reloads event handlers/schedules on change
/// The resource roots `hot dev` reloads on change: every existing root the
/// resource registry is built from, dependency `resource-paths` included.
fn dev_resource_roots(
    conf: &Val,
    project_name: &str,
    extra_paths: &[String],
) -> Vec<std::path::PathBuf> {
    hot::project::resolve_project_resource_roots(
        conf,
        project_name,
        extra_paths,
        hot::project::DependencyResources::Include,
    )
    .into_iter()
    .filter(|p| p.exists())
    .collect()
}

/// True iff `path` lives under one of the canonical `roots`.
fn is_under_any_root(roots: &[std::path::PathBuf], path: &Path) -> bool {
    if roots.is_empty() {
        return false;
    }
    let canon = path.canonicalize().ok();
    let target = canon.as_deref().unwrap_or(path);
    roots.iter().any(|root| target.starts_with(root))
}

/// Length and modification time, which tell one version of a file from the
/// next. None for a file that isn't there.
type FileStamp = Option<(u64, Option<std::time::SystemTime>)>;

fn file_stamp(path: &Path) -> FileStamp {
    let metadata = path.metadata().ok()?;
    Some((metadata.len(), metadata.modified().ok()))
}

/// What the dev file watcher has seen change and not yet handled.
#[derive(Default)]
struct PendingChanges {
    /// The `.hot` files to rebuild for.
    hot: std::collections::HashSet<std::path::PathBuf>,
    env: bool,
    resource: bool,
}

impl PendingChanges {
    fn note(&mut self, event: notify::Event, resource_roots: &[std::path::PathBuf]) {
        use notify::EventKind;

        if !matches!(
            event.kind,
            EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_) | EventKind::Any
        ) {
            return;
        }
        if event
            .paths
            .iter()
            .any(|p| p.file_name().and_then(|n| n.to_str()) == Some(".env"))
        {
            self.env = true;
        }
        let is_hot = |p: &Path| p.extension().and_then(|e| e.to_str()) == Some("hot");
        // Resource change = any non-.hot file under a resource root.
        // We exclude .hot intentionally so a `.hot` source file that
        // also happens to live under a resource root is still
        // treated as a code change (which is the more useful
        // behaviour: it triggers handler/schedule reload).
        if !event.paths.iter().any(|p| is_hot(p))
            && event
                .paths
                .iter()
                .any(|p| is_under_any_root(resource_roots, p))
        {
            self.resource = true;
        }
        self.hot
            .extend(event.paths.into_iter().filter(|p| is_hot(p)));
    }

    /// Take the changed `.hot` files, as they are before the rebuild reads them.
    fn begin_rebuild(&mut self) -> std::collections::HashMap<std::path::PathBuf, FileStamp> {
        self.hot
            .drain()
            .map(|path| {
                let stamp = file_stamp(&path);
                (path, stamp)
            })
            .collect()
    }

    /// Note what arrived while a rebuild ran. The rest of the save that started
    /// it is usually among it, and needs no second rebuild. A file saved after
    /// `begin_rebuild` does: the rebuild may have read the version before.
    fn finish_rebuild(
        &mut self,
        rebuilt: &std::collections::HashMap<std::path::PathBuf, FileStamp>,
        events: impl Iterator<Item = notify::Event>,
        resource_roots: &[std::path::PathBuf],
    ) {
        for event in events {
            self.note(event, resource_roots);
        }
        self.hot
            .retain(|path| rebuilt.get(path) != Some(&file_stamp(path)));
    }
}

/// Run the file watcher on a thread of its own. It blocks that thread while it
/// waits for file events and while it compiles, and a runtime worker blocked
/// like that can be the one the others leave socket and timer events to.
fn spawn_dev_file_watcher(
    conf: Val,
    global_options: GlobalOptions,
    src_paths: Vec<String>,
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    dev_context_storage: hot_worker::server::DevContextStorage,
) -> tokio::task::JoinHandle<()> {
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        runtime.block_on(run_dev_file_watcher(
            conf,
            global_options,
            src_paths,
            shutdown,
            dev_context_storage,
        ))
    })
}

async fn run_dev_file_watcher(
    conf: Val,
    global_options: GlobalOptions,
    src_paths: Vec<String>,
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    dev_context_storage: hot_worker::server::DevContextStorage,
) {
    use notify::{RecommendedWatcher, RecursiveMode, Watcher};
    use std::path::PathBuf;
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};

    let diagnostic_output = DevDiagnosticOutput::from_conf(&conf);
    let (tx, rx) = channel();
    let mut watcher: RecommendedWatcher = match Watcher::new(tx, notify::Config::default()) {
        Ok(w) => w,
        Err(e) => {
            error!("hot.dev: Failed to create file watcher: {}", e);
            return;
        }
    };

    // Collect paths to watch: src_paths + local package dependency paths
    let mut watch_paths: Vec<PathBuf> = src_paths.iter().map(PathBuf::from).collect();

    // Add local package dependency paths
    let project_name = hot::project::get_default_project_name(&conf);
    if let Ok(resolved_deps) = hot::project::get_resolved_project_dependencies(&conf, &project_name)
    {
        for dep in resolved_deps {
            // Only watch local dependencies (not git-fetched ones in .hot/cache)
            // A dependency is "local" if it was resolved from a local path (not from .hot/cache)
            if dep.spec.local.is_some() && !dep.resolved_path.starts_with(".hot/cache") {
                watch_paths.push(dep.resolved_path);
            }
        }
    }

    // Resource roots — the same set the resource registry loads (project
    // paths, `--resource.path` extras and dependency `resource-paths`), so
    // that an edit to a prompt template, a JSON config or a dependency's
    // `SKILL.md` in dev refreshes what `::hot::resource` serves. We track
    // them separately from the src/dep paths because resource changes
    // refresh the in-process resource registry rather than recompiling
    // event handlers.
    let resource_roots = dev_resource_roots(&conf, &project_name, &global_options.resource_paths);
    let mut canonical_resource_roots: Vec<PathBuf> = resource_roots
        .iter()
        .filter_map(|p| p.canonicalize().ok())
        .collect();
    canonical_resource_roots.sort();
    canonical_resource_roots.dedup();

    // Set up watchers for src + dep paths.
    let mut watched_count = 0;
    for path in &watch_paths {
        if path.exists() {
            if let Err(e) = watcher.watch(path, RecursiveMode::Recursive) {
                warn!("hot.dev: Failed to watch path {}: {}", path.display(), e);
            } else {
                watched_count += 1;
            }
        }
    }

    // Set up watchers for resource roots, skipping any already covered by a
    // recursive src or dep watch: a project may list the same dir as both
    // source and resource, and a local dependency's resources sit inside its
    // watched package dir. `notify` tolerates duplicate watches but it's
    // wasteful to re-fire on them.
    let already_watched: std::collections::HashSet<PathBuf> = watch_paths
        .iter()
        .filter_map(|p| p.canonicalize().ok())
        .collect();
    let mut watched_resource_count = 0;
    for path in &resource_roots {
        let canon = path.canonicalize().ok();
        if canon
            .as_ref()
            .map(|c| already_watched.iter().any(|watched| c.starts_with(watched)))
            .unwrap_or(false)
        {
            continue;
        }
        if let Err(e) = watcher.watch(path, RecursiveMode::Recursive) {
            warn!(
                "hot.dev: Failed to watch resource path {}: {}",
                path.display(),
                e
            );
        } else {
            watched_resource_count += 1;
        }
    }

    // Watch .env files in the current directory (non-recursive)
    // We watch the current directory and filter for .env/.env.local files
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if let Err(e) = watcher.watch(&cwd, RecursiveMode::NonRecursive) {
        warn!(
            "hot.dev: Failed to watch current directory for .env files: {}",
            e
        );
    }

    if watched_count == 0 && watched_resource_count == 0 {
        warn!("hot.dev: No paths available to watch for file changes");
        return;
    }

    info!(
        "hot.dev: Watching {} path(s) for changes to reload event handlers and schedules",
        watched_count
    );
    if watched_resource_count > 0 {
        info!(
            "hot.dev: Watching {} resource path(s) for live ::hot::resource refresh",
            watched_resource_count
        );
    }
    info!("hot.dev: Watching .env for environment variable changes");

    let debounce = Duration::from_millis(500);
    let mut last_rebuild = Instant::now();
    let mut last_env_reload = Instant::now();
    let mut last_resource_reload = Instant::now();
    let mut pending = PendingChanges::default();

    loop {
        // Check if shutdown was requested
        if shutdown.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }

        // Use recv_timeout to periodically check for pending changes and shutdown flag
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(event)) => pending.note(event, &canonical_resource_roots),
            Ok(Err(_)) => {
                // Watch error - ignore and continue
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // Timeout - check if we have pending changes to process
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // Channel closed - exit
                info!("hot.dev: File watcher shutting down");
                return;
            }
        }

        // Process pending .env changes after debounce period
        if pending.env && last_env_reload.elapsed() >= debounce {
            pending.env = false;
            info!("hot.dev: .env file changed, reloading environment variables...");

            // Reload .env files
            reload_dotenv_files();

            match reload_dev_context_storage(&dev_context_storage, &global_options.ctx_files) {
                Ok(Some(loaded_count)) => {
                    info!(
                        "hot.dev: Context variables reloaded from ctx file(s): {} variable(s)",
                        loaded_count
                    );
                }
                Ok(None) => {}
                Err(e) => {
                    warn!(
                        "hot.dev: Failed to reload ctx file(s) after .env change: {}",
                        e
                    );
                }
            }

            info!("hot.dev: Environment variables reloaded");
            last_env_reload = Instant::now();
        }

        // Process pending resource changes after debounce period.
        // Rebuilds the in-process `ResourceRegistry` so subsequent
        // `::hot::resource/load`, `/list`, etc. observe the new content
        // without restarting `hot dev`. Pure data refresh — does not
        // touch event handlers / schedules.
        if pending.resource && last_resource_reload.elapsed() >= debounce {
            pending.resource = false;
            info!("hot.dev: Resource files changed, refreshing ::hot::resource registry...");
            let _ = hot::project::install_resource_registry(
                &conf,
                &project_name,
                &global_options.resource_paths,
                global_options.no_gitignore,
                hot::project::DependencyResources::Include,
            );
            // A resource edit may have touched a `*.skill.md` source —
            // regenerate the corresponding `*.skill.hot` stubs so the
            // next compile pass picks up the new metadata or body.
            // Stub writes themselves trigger the .hot watcher branch
            // above, which then reloads handlers/schedules.
            let report = hot::skill_codegen::run_skill_codegen_from_conf(
                &conf,
                &project_name,
                &global_options.resource_paths,
            );
            if report.any_changes() {
                info!("hot.dev: {}", report.summary());
                for (path, err) in &report.errors {
                    warn!(
                        "hot.dev: skill codegen skipped {} ({})",
                        path.display(),
                        err
                    );
                }
            }
            last_resource_reload = Instant::now();
        }

        // Process pending .hot changes after debounce period
        if !pending.hot.is_empty() && last_rebuild.elapsed() >= debounce {
            let rebuilt = pending.begin_rebuild();

            info!("hot.dev: Source files changed, reloading event handlers and schedules...");

            // Invalidate live docs cache so they regenerate on next request
            if let Some(cache) = hot_app::build_cache::get_build_docs_cache() {
                cache.invalidate_all_live_docs().await;
            }

            // Re-fetch paths in case they changed
            let current_src_paths = get_merged_src_paths(&conf, None, &[]);
            let current_test_paths = get_merged_test_paths(&conf, None, &[]);

            match setup_live_build_for_dev_with_color(
                &conf,
                &global_options,
                &current_src_paths,
                &current_test_paths,
                diagnostic_output.color,
            )
            .await
            {
                Ok(()) => {
                    info!("hot.dev: Event handlers and schedules reloaded successfully");
                }
                Err(e) => {
                    report_dev_error(
                        diagnostic_output,
                        "hot.dev: Failed to reload event handlers and schedules",
                        &e,
                    );
                    error!("hot.dev: Fix the error and save again to retry");
                }
            }

            pending.finish_rebuild(&rebuilt, rx.try_iter().flatten(), &canonical_resource_roots);

            // Reset timer AFTER rebuild completes and its events are read
            last_rebuild = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hot::data::serialization::Serialization;
    use hot::lang::parser::{ErrorLocation, ParseError};
    use hot::queue::Queue;
    use hot::queue::sqlite::SqliteQueue;

    // An edit to a resource inside a local dependency refreshes the registry
    // in `hot dev`, as an edit to one of the project's own resources does.
    #[test]
    fn dev_resource_roots_cover_dependency_and_extra_resources() {
        let dir = tempfile::tempdir().unwrap();
        let pkg_dir = dir.path().join("dep-skills");
        let pkg_res = pkg_dir.join("resources/dep-pack/tone");
        let proj_res = dir.path().join("proj-resources");
        let extra_res = dir.path().join("extra-resources");
        std::fs::create_dir_all(pkg_dir.join("src")).unwrap();
        std::fs::create_dir_all(&pkg_res).unwrap();
        std::fs::create_dir_all(&proj_res).unwrap();
        std::fs::create_dir_all(&extra_res).unwrap();
        std::fs::write(
            pkg_dir.join("pkg.hot"),
            "::hot::pkg ns\n\
             hot.pkg.dep-skills {\n\
               name: \"acme/dep-skills\",\n\
               version: \"0.1.0\",\n\
               src-paths: [\"src/\"],\n\
               resource-paths: [\"resources/\"]\n\
             }\n",
        )
        .unwrap();
        std::fs::write(pkg_dir.join("src/mod.hot"), "::dep::skills ns\n").unwrap();
        let dep_skill = pkg_res.join("SKILL.md");
        std::fs::write(&dep_skill, "dep skill").unwrap();

        let conf_src = format!(
            "hot.project.app.resources.paths [\"{}\"]\n\
             hot.project.app.deps {{\"acme/dep-skills\": {{\"local\": \"{}\"}}}}\n",
            proj_res.display(),
            pkg_dir.display()
        );
        let conf = hot::project::get_resolved_conf(hot::lang::data::eval_data(&conf_src).unwrap());

        let extras = vec![extra_res.to_string_lossy().to_string()];
        let roots = dev_resource_roots(&conf, "app", &extras);
        assert_eq!(
            roots,
            vec![
                proj_res.clone(),
                extra_res.clone(),
                pkg_dir.join("resources")
            ]
        );

        let canonical: Vec<std::path::PathBuf> = roots
            .iter()
            .filter_map(|root| root.canonicalize().ok())
            .collect();
        assert!(is_under_any_root(&canonical, &dep_skill));
        assert!(!is_under_any_root(&canonical, &pkg_dir.join("src/mod.hot")));
        assert!(!is_under_any_root(&[], &dep_skill));
    }

    fn modified(paths: &[&Path]) -> notify::Event {
        let mut event =
            notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Any));
        event.paths = paths.iter().map(|path| path.to_path_buf()).collect();
        event
    }

    #[test]
    fn file_events_are_sorted_into_code_env_and_resources() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let resources = root.join("resources");
        std::fs::create_dir_all(&resources).unwrap();
        let roots = [resources.clone()];
        let noted = |event| {
            let mut pending = PendingChanges::default();
            pending.note(event, &roots);
            (pending.hot.len(), pending.env, pending.resource)
        };
        assert_eq!(noted(modified(&[&root.join("a.hot")])), (1, false, false));
        assert_eq!(noted(modified(&[&root.join(".env")])), (0, true, false));
        assert_eq!(
            noted(modified(&[&resources.join("tone.md")])),
            (0, false, true)
        );
        // Code wins over the resource root it sits in.
        assert_eq!(
            noted(modified(&[&resources.join("a.hot")])),
            (1, false, false)
        );
        // An atomic save renames a temporary file over the source.
        assert_eq!(
            noted(modified(&[
                &resources.join("a.hot.tmp"),
                &resources.join("a.hot")
            ])),
            (1, false, false)
        );
        for other in [root.join("notes.md"), root.join(".hot"), root.clone()] {
            assert_eq!(noted(modified(&[&other])), (0, false, false));
        }
        let mut read = modified(&[&root.join("a.hot")]);
        read.kind = notify::EventKind::Access(notify::event::AccessKind::Read);
        assert_eq!(noted(read), (0, false, false));
    }

    // The rest of the save that started a rebuild needs no second one. A save
    // made while it ran does: the rebuild may have read the version before.
    #[test]
    fn a_save_during_a_rebuild_starts_another() {
        let dir = tempfile::tempdir().unwrap();
        let [saved, resaved, removed, removed_later, other] =
            ["saved", "resaved", "removed", "removed-later", "other"]
                .map(|name| dir.path().join(format!("{name}.hot")));
        for path in [&saved, &resaved, &removed_later] {
            std::fs::write(path, "::a ns\n").unwrap();
        }
        let mut pending = PendingChanges::default();
        for path in [&saved, &resaved, &removed, &removed_later] {
            pending.note(modified(&[path]), &[]);
        }

        let rebuilt = pending.begin_rebuild();
        assert!(pending.hot.is_empty());
        std::fs::write(&resaved, "::a ns\nmore 1\n").unwrap();
        std::fs::remove_file(&removed_later).unwrap();
        std::fs::write(&other, "::b ns\n").unwrap();
        let events = [&saved, &resaved, &removed, &removed_later, &other]
            .map(|path| modified(&[path]))
            .into_iter()
            .chain([modified(&[&dir.path().join(".env")])]);
        pending.finish_rebuild(&rebuilt, events, &[]);
        assert_eq!(
            pending.hot,
            std::collections::HashSet::from([resaved, removed_later, other])
        );
        assert!(pending.env);

        let rebuilt = pending.begin_rebuild();
        pending.finish_rebuild(&rebuilt, std::iter::empty(), &[]);
        assert!(pending.hot.is_empty());
    }

    // On a runtime with one thread, a watcher that blocked it would leave the
    // ticks no turn.
    #[tokio::test(flavor = "current_thread")]
    async fn the_file_watcher_leaves_the_runtime_free() {
        let dir = tempfile::tempdir().unwrap();
        let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watcher = spawn_dev_file_watcher(
            Val::map_empty(),
            GlobalOptions::default(),
            vec![dir.path().to_string_lossy().into_owned()],
            shutdown.clone(),
            Default::default(),
        );
        // From another thread, so that a blocked runtime fails the test and
        // does not hang it.
        let stop = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(1));
            shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let mut ticks = 0;
        while !watcher.is_finished() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            ticks += 1;
        }
        stop.join().unwrap();
        watcher.await.unwrap();
        assert!(ticks > 10, "the runtime ran {ticks} ticks in a second");
    }

    #[test]
    fn project_dev_lock_excludes_a_second_holder() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("hot-dev.lock");
        let mut first = open_project_queue_session_lock(&path).unwrap();
        let first_guard = first.try_write().unwrap();

        let mut second = open_project_queue_session_lock(&path).unwrap();
        let error = second.try_write().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);

        drop(first_guard);
        let _second_guard = second.try_write().unwrap();
    }

    #[test]
    fn interrupted_event_stream_id_is_extracted_from_both_supported_shapes() {
        let execution_context = Message {
            id: uuid::Uuid::now_v7(),
            head: Val::map_empty(),
            body: hot::val!({
                "execution_context": {
                    "stream_id": "019cf469-d4d4-7000-8000-000000000001"
                }
            }),
        };
        assert_eq!(
            message_stream_id(&execution_context).unwrap().to_string(),
            "019cf469-d4d4-7000-8000-000000000001"
        );

        let event = Message {
            id: uuid::Uuid::now_v7(),
            head: Val::map_empty(),
            body: hot::val!({
                "event": {
                    "stream_id": "019cf469-d4d4-7000-8000-000000000002"
                }
            }),
        };
        assert_eq!(
            message_stream_id(&event).unwrap().to_string(),
            "019cf469-d4d4-7000-8000-000000000002"
        );
    }

    #[tokio::test]
    async fn dev_queue_reset_reconciles_interrupted_runs_and_tasks() {
        let db = hot::db::test_db().await;
        let data = hot::db::insert_test_data(&db).await.unwrap();
        let queue_dir = tempfile::tempdir().unwrap();

        let event_queue =
            SqliteQueue::<Message>::new_at("hot:event".to_string(), queue_dir.path().to_path_buf())
                .unwrap()
                .with_serialization(Serialization::Json);
        event_queue
            .move_to_dead_letter_queue(
                Message {
                    id: uuid::Uuid::now_v7(),
                    head: Val::map_empty(),
                    body: hot::val!({
                        "execution_context": {
                            "stream_id": data.stream_id.to_string()
                        }
                    }),
                },
                "lease expired after retry limit".to_string(),
            )
            .await
            .unwrap();

        let task_id = uuid::Uuid::now_v7();
        Task::insert(
            &db,
            &task_id,
            &data.env_id,
            &data.stream_id,
            &data.build_id,
            Some(&data.run_id),
            "::app/background",
            None,
            None,
            "code",
            60_000,
            Some(&data.user_id),
        )
        .await
        .unwrap();
        let task_queue = SqliteQueue::<TaskRequest>::new_at(
            "hot:task".to_string(),
            queue_dir.path().to_path_buf(),
        )
        .unwrap()
        .with_serialization(Serialization::Json);
        task_queue
            .enqueue(TaskRequest {
                task_id: task_id.to_string(),
                function_name: "::app/background".to_string(),
                args: serde_json::Value::Null,
                stream_id: data.stream_id.to_string(),
                env_id: data.env_id.to_string(),
                build_id: data.build_id.to_string(),
                org_id: Some(data.org_id.to_string()),
                user_id: Some(data.user_id.to_string()),
                project_id: Some(data.project_id.to_string()),
                project_name: Some("test-project".to_string()),
                timeout_ms: 60_000,
                task_type: "code".to_string(),
                created_at_unix_ms: 0,
                origin_run_id: Some(data.run_id.to_string()),
            })
            .await
            .unwrap();

        let sibling_env = uuid::Uuid::new_v4();
        let sibling_stream = uuid::Uuid::new_v4();
        let sibling_run = uuid::Uuid::new_v4();
        hot::db::Env::insert_env(
            &db,
            &sibling_env,
            &data.org_id,
            "other-profile",
            &data.user_id,
        )
        .await
        .unwrap();
        let sibling_project = uuid::Uuid::new_v4();
        hot::db::Project::insert_project(
            &db,
            &sibling_project,
            &sibling_env,
            "other-profile",
            &data.user_id,
        )
        .await
        .unwrap();
        let sibling_build = hot::db::Build::insert_or_update_live_build(
            &db,
            &sibling_project,
            "sibling-build",
            0,
            &data.user_id,
        )
        .await
        .unwrap();
        Run::insert_run(
            &db,
            &sibling_run,
            &sibling_env,
            &sibling_stream,
            Some(&sibling_build.build_id),
            hot::db::run::RunType::Run.as_id(),
            None,
            &data.user_id,
            None,
            None,
        )
        .await
        .unwrap();
        event_queue.move_to_dead_letter_queue(Message {
            id: uuid::Uuid::now_v7(),
            head: Val::map_empty(),
            body: hot::val!({"execution_context": {"stream_id": sibling_stream.to_string()}}),
        }, "another profile's interrupted execution".into()).await.unwrap();

        let admin = SqliteQueueAdmin::new(queue_dir.path().to_path_buf());
        let snapshots = admin.message_snapshots().await.unwrap();
        assert_eq!(snapshots.len(), 3);
        assert!(
            reconcile_discarded_queue_messages(&db, &snapshots, None, &data.env_id)
                .await
                .is_err()
        );
        assert_eq!(
            Run::get_run(&db, &data.run_id).await.unwrap().status_id,
            hot::db::RunStatus::Running.as_id()
        );
        let selected = selected_dev_queue_messages(&db, &snapshots, None, &data.env_id)
            .await
            .unwrap();
        assert_eq!(selected.len(), 2);
        let result = reconcile_discarded_queue_messages(&db, &selected, None, &data.env_id)
            .await
            .unwrap();
        assert_eq!(
            result,
            DevQueueReconciliation {
                failed_runs: 1,
                failed_tasks: 1,
            }
        );
        assert_eq!(
            Run::get_run(&db, &data.run_id).await.unwrap().status_id,
            hot::db::RunStatus::Failed.as_id()
        );
        let task = Task::get(&db, &task_id).await.unwrap();
        assert_eq!(task.task_status_id, TaskStatus::Failed.as_id());
        assert_eq!(task.duration_ms, Some(0));

        admin.clear_snapshots(&selected).await.unwrap();
        assert_eq!(admin.message_snapshots().await.unwrap().len(), 1);
        assert_eq!(
            Run::get_run(&db, &sibling_run).await.unwrap().status_id,
            hot::db::RunStatus::Running.as_id()
        );

        admin.clear_all().await.unwrap();
        let status = admin.status().await.unwrap();
        assert_eq!(status.total_pending, 0);
        assert_eq!(status.total_processing, 0);
    }

    #[test]
    fn hot_dev_diagnostic_output_is_target_aware() {
        assert_eq!(
            DevDiagnosticOutput::for_target(LogTarget::Stdout, true),
            DevDiagnosticOutput {
                destination: DevDiagnosticDestination::Console,
                color: true,
            }
        );
        assert_eq!(
            DevDiagnosticOutput::for_target(LogTarget::Stdout, false),
            DevDiagnosticOutput {
                destination: DevDiagnosticDestination::Console,
                color: false,
            }
        );
        assert_eq!(
            DevDiagnosticOutput::for_target(LogTarget::File, true),
            DevDiagnosticOutput {
                destination: DevDiagnosticDestination::Log,
                color: false,
            }
        );
        assert_eq!(
            DevDiagnosticOutput::for_target(LogTarget::None, true),
            DevDiagnosticOutput {
                destination: DevDiagnosticDestination::Disabled,
                color: false,
            }
        );
    }

    #[test]
    fn hot_dev_ariadne_color_matches_diagnostic_target() {
        let source = "value ~ invalid";
        let error = ParseError {
            message: "Invalid character '~'".to_string(),
            location: ErrorLocation {
                line: 1,
                column: 7,
                position: 6,
                length: 1,
                file: Some("source.hot".into()),
            },
        };

        let console = DevDiagnosticOutput::for_target(LogTarget::Stdout, true);
        let colored = error
            .format_error(source, console.color)
            .expect("Ariadne report should render");
        assert!(colored.contains('\x1b'));

        let file = DevDiagnosticOutput::for_target(LogTarget::File, true);
        let plain = error
            .format_error(source, file.color)
            .expect("Ariadne report should render");
        assert!(plain.contains("source.hot"));
        assert!(plain.contains("Invalid character '~'"));
        assert!(
            !plain.contains('\x1b'),
            "file diagnostics must not contain ANSI escapes: {plain:?}"
        );
    }
}
