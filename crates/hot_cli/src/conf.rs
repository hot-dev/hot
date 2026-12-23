//! Configuration pipeline: defaults, env-var overlay, file loading,
//! command-specific overrides, ctx loading, src/test path merging, and the
//! emitter/event-publisher constructors used during runtime startup.

use std::env;
use std::fs;
use std::path::Path;
use std::str::FromStr;

use hot::data::serialization::Serialization;
use hot::lang::emitter::EngineEventEmitter;
use hot::queue::QueueType;
use hot::val;
use hot::val::Val;

use crate::cli::{
    Command, EmitterOptions, GlobalOptions, NetworkOptions, QueueOptions, SchedulerOptions,
    ServerOptions, ShowConfOptions, TestOptions, WorkerOptions,
};

/// Tuple returned by [`extract_options_from_command`] containing every
/// per-subcommand option group used downstream by the dispatch logic.
pub(crate) type ExtractedOptions = (
    GlobalOptions,
    Option<ServerOptions>,
    Option<NetworkOptions>,
    Option<QueueOptions>,
    Option<WorkerOptions>,
    Option<SchedulerOptions>,
    Option<TestOptions>,
    Option<ShowConfOptions>,
);

fn get_engine_resolved_conf(conf: Val) -> Val {
    // Start with defaults
    let default_conf = hot::val!({
        "threads": 4i64
    });

    // Merge with provided conf (the provided conf will override defaults)
    default_conf.merge(&conf)
}

/// Emitter configuration with defaults - delegates to core function
pub(crate) fn get_emitter_resolved_conf(conf: Val, in_project: bool) -> Val {
    hot::lang::emitter::get_resolved_conf(conf, in_project)
}

pub(crate) fn get_file_resolved_conf(
    conf: Val,
    in_project_runtime: bool,
    managed_runtime: bool,
) -> Val {
    let mode = conf.get_str("mode");
    let resolved_mode = if managed_runtime {
        "service"
    } else if mode.is_empty() {
        if in_project_runtime {
            "service"
        } else {
            "direct"
        }
    } else {
        mode.as_str()
    };

    conf.set_str("mode", Some(resolved_mode.to_string()), "")
}

/// Resolve `blob.mode` ("service" | "disabled"), mirroring `file.mode`.
///
/// Unlike emitter/queue resolution, this keys off plain `in_project` rather
/// than `in_project_runtime`: read-side servers (`hot api`, `hot app`) are not
/// runtime commands but still need service mode to rehydrate BlobRefs and
/// serve blob downloads, and they only construct a BlobStore when a database
/// is actually configured.
///
/// - Managed/cloud runtimes default to "service" (blob spill matters most
///   there), but an explicit user value is honored since disabling blobs is a
///   feature toggle, not an isolation boundary like `file.mode`.
/// - Local in-project defaults to "service"; ad hoc out-of-project runs
///   default to "disabled" (no project database to track blob objects).
pub(crate) fn get_blob_resolved_conf(conf: Val, in_project: bool, managed_runtime: bool) -> Val {
    let mode = conf.get_str_or_default("mode", "");
    let resolved_mode = if !mode.is_empty() {
        mode.as_str()
    } else if managed_runtime || in_project {
        "service"
    } else {
        "disabled"
    };

    conf.set_str("mode", Some(resolved_mode.to_string()), "")
}

/// Settings Hot reads that have no default in `create_default_conf`, so the
/// overlay can't tell them from a script's own `HOT_*` names. Together with
/// `HYPHENATED_ENV_KEYS`, a broken `<NAME>_FILE` for one of them stops the
/// command.
const SETTINGS_WITHOUT_DEFAULTS: &[&str] = &[
    "HOT_APP_SIGNUP",
    "HOT_DB_RETENTION_CALL_DAYS",
    "HOT_EMAIL_ALERTS_FROM",
    "HOT_EMAIL_ALERTS_PROVIDER",
    "HOT_EMAIL_FROM",
    "HOT_EMAIL_PROVIDER",
    "HOT_EMAIL_SMTP_HOST",
    "HOT_EMAIL_SMTP_PASSWORD",
    "HOT_EMAIL_SMTP_PORT",
    "HOT_EMAIL_SMTP_SECURITY",
    "HOT_EMAIL_SMTP_USERNAME",
    "HOT_REDIS_AUTH",
];

/// Hyphenated keys that deployments commonly set from the environment;
/// underscores alone cannot spell them. `HOT_JIT`, the name the init templates
/// use, is here because alone it would replace the whole `jit` map.
const HYPHENATED_ENV_KEYS: &[(&str, &str)] = &[
    ("HOT_JIT", "jit.mode"),
    ("HOT_DB_MIGRATION_URI", "db.migration-uri"),
    ("HOT_DB_MIN_CONNECTIONS", "db.min-connections"),
    ("HOT_DB_MAX_CONNECTIONS", "db.max-connections"),
    ("HOT_DB_RESERVED_CONNECTIONS", "db.reserved-connections"),
    ("HOT_BUILD_AWS_ACCESS_KEY_ID", "build.aws.access-key-id"),
    (
        "HOT_BUILD_AWS_SECRET_ACCESS_KEY",
        "build.aws.secret-access-key",
    ),
    ("HOT_BUILD_AWS_SESSION_TOKEN", "build.aws.session-token"),
    ("HOT_FILE_AWS_ACCESS_KEY_ID", "file.aws.access-key-id"),
    (
        "HOT_FILE_AWS_SECRET_ACCESS_KEY",
        "file.aws.secret-access-key",
    ),
    ("HOT_FILE_AWS_SESSION_TOKEN", "file.aws.session-token"),
    ("HOT_EMAIL_FROM_NAME", "email.from-name"),
    ("HOT_EMAIL_ALERTS_FROM_NAME", "email.alerts.from-name"),
    ("HOT_EMAIL_APP_URL", "email.app-url"),
    ("HOT_EMAIL_WEB_URL", "email.web-url"),
    ("HOT_EMAIL_DOCS_URL", "email.docs-url"),
    ("HOT_EMAIL_LOGO_URL", "email.logo-url"),
    ("HOT_EMAIL_SMTP_CA_CERT", "email.smtp.ca-cert"),
    (
        "HOT_EMAIL_SMTP_TIMEOUT_SECONDS",
        "email.smtp.timeout-seconds",
    ),
    ("HOT_NETWORK_ALLOW_PRIVATE", "network.allow-private"),
    ("HOT_NETWORK_ALLOW_CIDRS", "network.allow-cidrs"),
    ("HOT_NETWORK_ALLOW_HOSTS", "network.allow-hosts"),
    ("HOT_NETWORK_DENY_CIDRS", "network.deny-cidrs"),
    ("HOT_NETWORK_EGRESS_PROXY", "network.egress-proxy"),
    (
        "HOT_NETWORK_CLIENT_IP_TRUSTED_PROXY",
        "network.client-ip.trusted-proxy",
    ),
    (
        "HOT_NETWORK_CLIENT_IP_TRUSTED_PROXIES",
        "network.client-ip.trusted-proxies",
    ),
    ("HOT_NETWORK_CLIENT_IP_HEADER", "network.client-ip.header"),
    ("HOT_BOX_GUEST_DNS", "box.guest-dns"),
    ("HOT_SCHEDULER_HEARTBEAT_PATH", "scheduler.heartbeat-path"),
    ("HOT_TASK_STATUS_PATH", "task.status-path"),
    ("HOT_REDIS_CA_CERT", "redis.ca-cert"),
    ("HOT_TASK_MAX_CONCURRENT", "task.max-concurrent"),
    ("HOT_TASK_CODE_MAX_CONCURRENT", "task.code-max-concurrent"),
    (
        "HOT_TASK_CONTAINER_MAX_CONCURRENT",
        "task.container-max-concurrent",
    ),
    ("HOT_TASK_WORKER_MEMORY_MB", "task.worker-memory-mb"),
    ("HOT_TASK_WORKER_DISK_MB", "task.worker-disk-mb"),
    ("HOT_TASK_DATA_VOLUME_DIR", "task.data-volume-dir"),
    (
        "HOT_TASK_BOX_DEFAULT_MEMORY_MB",
        "task.box-default-memory-mb",
    ),
    ("HOT_TASK_BOX_DEFAULT_DISK_MB", "task.box-default-disk-mb"),
    ("HOT_TASK_BOX_DEFAULT_TMP_MB", "task.box-default-tmp-mb"),
    (
        "HOT_TASK_BOX_DEFAULT_TIMEOUT_SECS",
        "task.box-default-timeout-secs",
    ),
    (
        "HOT_TASK_BOX_DEFAULT_CPU_QUOTA",
        "task.box-default-cpu-quota",
    ),
    ("HOT_WORKER_RUN_TIMEOUT", "worker.run-timeout"),
    ("HOT_WORKER_MAX_RUN_TIMEOUT", "worker.max-run-timeout"),
    ("HOT_WORKER_CANCEL_ON_TIMEOUT", "worker.cancel-on-timeout"),
    (
        "HOT_QUEUE_EVENT_ORPHAN_IDLE_MS",
        "queue.event-orphan-idle-ms",
    ),
    (
        "HOT_API_SSE_PER_CREDENTIAL_CONNECTION_LIMIT",
        "api.sse-per-credential-connection-limit",
    ),
    (
        "HOT_API_SSE_PER_ORG_CONNECTION_LIMIT",
        "api.sse-per-org-connection-limit",
    ),
    (
        "HOT_API_SSE_GLOBAL_CONNECTION_LIMIT",
        "api.sse-global-connection-limit",
    ),
    (
        "HOT_API_SSE_CONNECTION_LIMIT_MODE",
        "api.sse-connection-limit-mode",
    ),
];

/// The configuration key an environment variable sets, given the
/// configuration it overlays: the known hyphenated names first, then a key
/// the configuration already has (so `HOT_WORKER_RUN_TIMEOUT` finds a
/// `worker.run-timeout` that hot.hot sets), then the dotted spelling.
fn env_var_to_conf_key_in(conf: &Val, env_var: &str) -> String {
    let dotted = env_var_to_conf_key(env_var);
    if HYPHENATED_ENV_KEYS.iter().any(|(name, _)| *name == env_var) || conf.get(&dotted).is_some() {
        return dotted;
    }
    let segments: Vec<&str> = dotted.split('.').collect();
    existing_conf_path(conf, "", &segments).unwrap_or(dotted)
}

/// A path in `conf` that spells `segments`, joining neighbours with `-` or
/// `.`; neighbours joined by `.` are tried first.
fn existing_conf_path(conf: &Val, prefix: &str, segments: &[&str]) -> Option<String> {
    for take in 1..=segments.len() {
        let key = segments[..take].join("-");
        let path = if prefix.is_empty() {
            key
        } else {
            format!("{}.{}", prefix, key)
        };
        if conf.get(&path).is_some() {
            if take == segments.len() {
                return Some(path);
            }
            if let Some(found) = existing_conf_path(conf, &path, &segments[take..]) {
                return Some(found);
            }
        }
    }
    None
}

// Helper function to convert environment variable name to dot notation conf key
fn env_var_to_conf_key(env_var: &str) -> String {
    if let Some((_, key)) = HYPHENATED_ENV_KEYS
        .iter()
        .find(|(name, _)| *name == env_var)
    {
        return (*key).to_string();
    }
    env_var
        .strip_prefix("HOT_")
        .unwrap_or(env_var)
        .to_lowercase()
        .replace('_', ".")
}

/// Preserve the configuration schema's scalar/container type when an
/// environment variable replaces an existing value. Environment variables
/// arrive as strings, but storing every override as `Str` makes numeric and
/// boolean settings render differently and forces each consumer to compensate.
fn coerce_env_value(existing: Option<Val>, value: String) -> Val {
    match existing {
        Some(Val::Int(_)) => value
            .parse::<i64>()
            .map(Val::Int)
            .unwrap_or_else(|_| Val::from(value)),
        Some(Val::Dec(_)) => match serde_json::from_str::<Val>(&value) {
            Ok(parsed @ (Val::Int(_) | Val::Dec(_))) => parsed,
            _ => Val::from(value),
        },
        Some(Val::Bool(_)) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "yes" => Val::Bool(true),
            "0" | "false" | "off" | "no" => Val::Bool(false),
            _ => Val::from(value),
        },
        Some(Val::Vec(_)) => match serde_json::from_str::<Val>(&value) {
            Ok(parsed @ Val::Vec(_)) => parsed,
            _ => Val::from(value),
        },
        Some(Val::Map(_)) => match serde_json::from_str::<Val>(&value) {
            Ok(parsed @ Val::Map(_)) => parsed,
            _ => Val::from(value),
        },
        _ => Val::from(value),
    }
}

pub(crate) fn create_default_conf() -> Val {
    // Create app and api default configurations using their server modules
    let profile_conf = hot::profile::get_resolved_conf(Val::map_empty());
    let app_conf = hot_app::server::get_resolved_conf(Val::map_empty());
    let api_conf = hot_api::server::get_resolved_conf(Val::map_empty());
    let worker_conf = hot_worker::server::get_resolved_conf(Val::map_empty());
    let scheduler_conf = hot_scheduler::server::get_resolved_conf(Val::map_empty());
    let log_conf = hot::log::get_resolved_conf(Val::map_empty());
    let engine_conf = get_engine_resolved_conf(Val::map_empty());
    let db_conf = hot::db::get_resolved_conf(Val::map_empty());
    let product_conf = hot::product::get_resolved_conf(Val::map_empty());
    let deploy_conf = hot::deploy::get_resolved_conf(Val::map_empty());
    // Set emitter and queue type to "" (empty string) as sentinel for "not yet set".
    // The actual type will be resolved later based on whether we're in a project.
    // Empty string allows distinguishing "not set" from user explicitly setting "none".
    let emitter_conf = val!({
        "type": "",  // Sentinel: will be resolved to "db" (in-project) or "none" (outside)
        "filter": {
            "var": {
                "ns": {
                    "exclude": [".*"],
                    "include": []
                },
                "meta": {
                    "exclude": [],
                    "include": []
                },
                "value": {
                    "exclude": [],
                    "include": []
                }
            }
        }
    });
    // Queue type "" is sentinel for "not yet set" - will be resolved later to
    // "sqlite" (in-project) or "none" (outside). The tuning defaults are here
    // so the environment overlay finds their hyphenated keys and types.
    let queue_conf =
        hot::queue::get_resolved_conf(Val::map_empty(), false).set("type", Val::from(""));
    let redis_conf = hot::redis::get_resolved_conf(Val::map_empty());
    let serialization_conf = hot::data::serialization::get_resolved_conf(Val::map_empty());
    let domain_conf = hot::domain::get_resolved_conf(Val::map_empty());
    let box_conf = val!({
        "enabled": true,
        "backend": "docker"
    });
    let task_conf = val!({
        "max-concurrent": 4i64,
        "code-max-concurrent": 500i64,
        "code-vm-memory-mb": 256i64,
        "code-memory-percent": 50i64,
        "container-max-concurrent": "auto",
        "container-reserved-memory-mb": 512i64,
        "container-reserved-disk-mb": 10_240i64,
        "recovery-reserved-slots": 1i64,
        "capacity-fairness": "none",
        "shutdown-drain-seconds": 30i64,
        "shutdown-container-timeout-seconds": 30i64,
        "reconcile-queued-after-seconds": 60i64,
        "reconcile-interval-seconds": 30i64,
        "worker-memory-mb": 8192i64,
        "worker-disk-mb": 51200i64
    });
    let schedule_conf = val!({
        "min-interval-seconds": 1i64,
        "min-delay-seconds": 0i64,
        // -1 is unlimited for self-host/local. Hot Cloud resolves this to a
        // finite hosted fallback before plan features are applied.
        "max-active-per-org": -1i64
    });
    // Cache configuration removed - will be reimplemented with  bytecode caching

    // Merge profile defaults only (project defaults will be added later)
    let mut default_conf = profile_conf.get("set").unwrap_or_else(Val::map_empty);
    // Add default remote selection
    default_conf = default_conf.set_str("remote", Some("hot-dev".to_string()), "");

    val!({
        "set": default_conf,
        "profile": profile_conf.get("profile").unwrap_or_else(Val::map_empty),
        "product": product_conf,
        // Note: project configuration will be resolved later after user config is loaded
        "api": api_conf,
        "remote": {
            // Remote API configuration for deployment
            "hot-dev": {
                "url": "https://api.hot.dev",
                "key": ""
            }
        },
        "app": app_conf,
        "box": box_conf,
        "task": task_conf,
        // "cache": Bytecode caching config can be reintroduced when needed.
        "db": db_conf,
        "dev": {
            "open": false,  // Whether to open browser on `hot dev`
            // Whether `hot dev` says when installed AI files are from another release
            "ai-check": true
        },
        "deploy": deploy_conf,
        "build": {
            "file": {
                "max-bytes": 104857600i64  // 100MB default for build file uploads
            }
        },
        "file": {
            "mode": "",  // Sentinel: service in project/managed runtimes, direct for ad hoc local CLI
            "max-bytes": -1i64  // -1 = no config ceiling, defer to plan-based limits
        },
        "emitter": emitter_conf,
        "engine": engine_conf,
        // Mirrors JitConfig::default(); platform gating still applies at runtime
        "jit": {
            "mode": "enabled",
            "threshold": 100i64,
            "hof": {
                "fusion": true
            }
        },
        "log": log_conf,
        "queue": queue_conf,
        "redis": redis_conf,
        "scheduler": scheduler_conf,
        "schedule": schedule_conf,
        "serialization": serialization_conf,
        "domain": domain_conf,
        // Output format for values printed by run/eval/repl: "hot" or "json"
        "value": {
            "format": "hot"
        },
        "worker": worker_conf,
        "daemon": false
    })
}

pub(crate) fn implicit_local_scope_allowed(
    no_config_files: bool,
    options: &GlobalOptions,
    provider_defaults: &Val,
    explicit_scope_environment: bool,
) -> bool {
    no_config_files
        && options.db_uri.is_none()
        && options.db_migration_uri.is_none()
        && options.profile.is_none()
        && provider_defaults.get("db").is_none()
        && provider_defaults.get("profile").is_none()
        && provider_defaults.get("set.profile").is_none()
        && !explicit_scope_environment
}

pub(crate) fn load_dotenv_files() {
    if Path::new(".env").exists() {
        match dotenvy::from_path(Path::new(".env")) {
            Ok(_) => tracing::debug!("Loaded environment from .env"),
            Err(e) => tracing::warn!("Failed to load .env: {}", e),
        }
    }
}

/// Whether an environment variable chooses the database or identity a command
/// runs against. Tuning variables such as `HOT_DB_LOCK_TIMEOUT_MS` don't.
pub(crate) fn environment_configures_scope(key: &str) -> bool {
    if !key.starts_with("HOT_") {
        return false;
    }
    let path = env_var_to_conf_key(key);
    matches!(
        path.as_str(),
        "db" | "db.uri" | "db.schema" | "profile" | "set" | "set.profile"
    ) || path.starts_with("profile.")
        || path.starts_with("set.profile.")
}

pub(crate) fn reload_dotenv_files() {
    if Path::new(".env").exists() {
        match dotenvy::from_path_override(Path::new(".env")) {
            Ok(_) => tracing::debug!("Reloaded environment from .env"),
            Err(e) => tracing::warn!("Failed to reload .env: {}", e),
        }
    }
}

// Function to load environment variables and apply them to the configuration
pub(crate) fn apply_env_vars(conf: Val) -> Val {
    apply_env_bindings(conf, env::vars().collect()).unwrap_or_else(|error| {
        eprintln!("Invalid environment configuration: {error}");
        std::process::exit(1);
    })
}

fn apply_env_bindings(
    conf: Val,
    mut bindings: std::collections::BTreeMap<String, String>,
) -> Result<Val, String> {
    let mut conf = conf;
    let mut secret_files = Val::map_empty();

    // `hot db move-storage` reads this name itself. Its file has one id per
    // line and adds to HOT_MOVE_STORAGE_SKIP, unlike other `<NAME>_FILE` names,
    // whose file holds the setting's value.
    bindings.remove("HOT_MOVE_STORAGE_SKIP_FILE");

    for (name, resolved) in hot::environment::resolve_hot(bindings) {
        let setting = match resolved {
            Ok(setting) => setting,
            // A broken `<NAME>_FILE` stops a command only when Hot reads that
            // setting; scripts may export other HOT_*_FILE names of their own.
            Err(error)
                if conf.get(&env_var_to_conf_key_in(&conf, &name)).is_some()
                    || hot::environment::DIRECT_SETTINGS.contains(&name.as_str())
                    || HYPHENATED_ENV_KEYS.iter().any(|(known, _)| *known == name)
                    || SETTINGS_WITHOUT_DEFAULTS.contains(&name.as_str()) =>
            {
                return Err(error);
            }
            Err(error) => {
                // The overlay runs before and after hot.hot loads; warn once.
                static WARNED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
                let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
                if !warned.contains(&name) {
                    eprintln!("warning: ignoring {name}: {error}");
                    warned.push(name);
                }
                continue;
            }
        };
        let key = setting.name;
        let value = setting.value;
        if key.starts_with("HOT_") {
            let conf_key = env_var_to_conf_key_in(&conf, &key);
            if let Some(path) = setting.source_file {
                // Retain provenance independently of key naming. Do not put
                // the resolved secret back in the process environment.
                secret_files =
                    secret_files.set(&conf_key, Val::from(path.to_string_lossy().into_owned()));
            }
            // A path that extends an existing scalar (HOT_LOG_LEVEL_EXTRA ->
            // log.level.extra while log.level is a Str) would replace that
            // scalar with a materialized map, silently destroying the
            // configured value. Skip such variables instead of clobbering.
            if env_path_extends_scalar(&conf, &conf_key) {
                if secret_files.get(&conf_key).is_some() {
                    return Err(format!(
                        "{key}_FILE cannot extend scalar configuration at {conf_key}"
                    ));
                }
                tracing::warn!(
                    "Ignoring environment variable {}: path '{}' extends an existing \
                     scalar setting",
                    key,
                    conf_key
                );
                continue;
            }
            // Environment names map to nested configuration paths. A literal
            // one-entry map would create a `"jit.threshold"` key rather than
            // the `{jit: {threshold: ...}}` shape read by the runtime.
            let value = coerce_env_value(conf.get(&conf_key), value);
            conf = conf.set(&conf_key, value);
        }
    }

    Ok(conf.set("_secret-files", secret_files))
}

/// True when setting `conf_key` would have to write *through* an existing
/// non-map value: some strict prefix of the dotted path resolves to a scalar,
/// so `set` would replace that scalar with a materialized map.
fn env_path_extends_scalar(conf: &Val, conf_key: &str) -> bool {
    let mut current = conf;
    for part in conf_key.split('.') {
        match current {
            Val::Map(map) => match map.get(&Val::from(part)) {
                Some(next) => current = next,
                // Path leaves the existing tree here; `set` only creates new
                // nested maps below this point, destroying nothing.
                None => return false,
            },
            // Path parts remain but the tree already ended in a non-map:
            // the env path extends an existing scalar.
            _ => return true,
        }
    }
    false
}

// Function to extract options from the command enum
pub(crate) fn extract_options_from_command(command: &Command) -> ExtractedOptions {
    match command {
        Command::Dev {
            global,
            server,
            network,
            queue,
            worker,
            scheduler,
            dev: _,
            show_conf,
        } => (
            global.clone(),
            Some(server.clone()),
            Some(network.clone()),
            Some(queue.clone()),
            Some(worker.clone()),
            Some(scheduler.clone()),
            None,
            Some(show_conf.clone()),
        ),
        Command::Api {
            global,
            server,
            network,
            queue,
            show_conf,
        } => (
            global.clone(),
            Some(server.clone()),
            Some(network.clone()),
            Some(queue.clone()),
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::App {
            global,
            server,
            network,
            queue,
            show_conf,
        } => (
            global.clone(),
            Some(server.clone()),
            Some(network.clone()),
            Some(queue.clone()),
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Worker {
            global,
            server,
            queue,
            worker,
            show_conf,
        } => (
            global.clone(),
            Some(server.clone()),
            None,
            Some(queue.clone()),
            Some(worker.clone()),
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::TaskWorker {
            global,
            server,
            queue,
            show_conf,
        } => (
            global.clone(),
            Some(server.clone()),
            None,
            Some(queue.clone()),
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Scheduler {
            global,
            server,
            queue,
            scheduler,
            show_conf,
        } => (
            global.clone(),
            Some(server.clone()),
            None,
            Some(queue.clone()),
            None,
            Some(scheduler.clone()),
            None,
            Some(show_conf.clone()),
        ),
        Command::Run {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Eval {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Repl {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Test {
            global,
            test,
            show_conf,
            ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            Some(test.clone()),
            Some(show_conf.clone()),
        ),
        // Cache command removed
        Command::Conf {
            global,
            server,
            network,
            queue,
            worker,
            test,
            ..
        } => (
            global.clone(),
            Some(server.clone()),
            Some(network.clone()),
            Some(queue.clone()),
            Some(worker.clone()),
            None,
            Some(test.clone()),
            None,
        ),
        Command::Db {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Key {
            global, show_conf, ..
        }
        | Command::Admin {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Cache { global, .. } => (global.clone(), None, None, None, None, None, None, None),
        Command::Init {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Ai { .. } => (
            GlobalOptions::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ),
        Command::Build {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Builds {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Webhooks {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Projects {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Project {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Extract {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Compile {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Check {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Watch {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Deploy {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Upload {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Lsp {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Completions { .. } => (
            GlobalOptions {
                conf_files: vec![],
                ctx_files: vec![],
                project: None,
                profile: None,
                src_paths: vec![],

                test_paths: vec![],
                resource_paths: vec![],
                no_gitignore: false,
                // Cache options removed
                engine_threads: None,
                jit_mode: None,
                jit_threshold: None,
                jit_hof_fusion: None,
                jit_share: None,
                db_uri: None,
                db_migration_uri: None,
                log_level: None,
                log_target: None,
                log_dir: None,
                log_rotation: None,
                log_retention: None,
                log_format: None,
                deploy_auto: None,
                emitter: EmitterOptions { emitter_type: None },
                with_tests: None,
            },
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ),
        Command::Fmt { global, .. } => (global.clone(), None, None, None, None, None, None, None),
        Command::Deps {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Context {
            global, show_conf, ..
        } => (
            global.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(show_conf.clone()),
        ),
        Command::Docs { global, .. } => (global.clone(), None, None, None, None, None, None, None),
        Command::Queue { global, queue, .. } => (
            global.clone(),
            None,
            None,
            Some(queue.clone()),
            None,
            None,
            None,
            None,
        ),
        Command::Version
        | Command::Update { .. }
        | Command::Uninstall { .. }
        | Command::Help { .. } => (
            GlobalOptions {
                conf_files: vec![],
                ctx_files: vec![],
                project: None,
                profile: None,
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
                log_level: None,
                log_target: None,
                log_dir: None,
                log_rotation: None,
                log_retention: None,
                log_format: None,
                deploy_auto: None,
                emitter: EmitterOptions { emitter_type: None },
                with_tests: None,
            },
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ),
    }
}

// Apply configuration options from different argument groups
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_configuration_options(
    mut conf: Val,
    global: &GlobalOptions,
    server: Option<&ServerOptions>,
    network: Option<&NetworkOptions>,
    queue: Option<&QueueOptions>,
    worker: Option<&WorkerOptions>,
    scheduler: Option<&SchedulerOptions>,
    test: Option<&TestOptions>,
) -> Val {
    // Apply global options
    if let Some(engine_threads) = global.engine_threads {
        conf = conf.set_int("engine.threads", Some(engine_threads as i64), 0);
    }
    if let Some(ref mode) = global.jit_mode {
        conf = conf.set_str("jit.mode", Some(mode.clone()), "");
    }
    if let Some(threshold) = global.jit_threshold {
        conf = conf.set_int("jit.threshold", Some(threshold as i64), 0);
    }
    if let Some(hof_fusion) = global.jit_hof_fusion {
        conf = conf.set_bool("jit.hof.fusion", Some(hof_fusion), true);
    }
    if let Some(share) = global.jit_share {
        conf = conf.set_bool("jit.share", Some(share), true);
    }
    if let Some(ref db_uri) = global.db_uri {
        conf = conf.set_str("db.uri", Some(db_uri.clone()), "");
    }
    if let Some(ref uri) = global.db_migration_uri {
        conf = conf.set_str("db.migration-uri", Some(uri.clone()), "");
    }
    if let Some(ref profile) = global.profile {
        conf = conf.set_str("set.profile", Some(profile.clone()), "");
    }
    // Cache configuration removed - will be reimplemented with  bytecode caching

    // Apply global logging options
    if let Some(ref level) = global.log_level {
        conf = conf.set_str("log.level", Some(level.clone()), "");
    }
    if let Some(ref target) = global.log_target {
        conf = conf.set_str("log.target", Some(target.clone()), "");
    }
    if let Some(ref dir) = global.log_dir {
        conf = conf.set_str("log.dir", Some(dir.clone()), "");
    }
    if let Some(ref rotation) = global.log_rotation {
        conf = conf.set_str("log.rotation", Some(rotation.clone()), "");
    }
    if let Some(retention) = global.log_retention {
        conf = conf.set_int("log.retention", Some(retention), 0);
    }
    if let Some(ref format) = global.log_format {
        conf = conf.set_str("log.format", Some(format.clone()), "");
    }

    // Apply global deploy options (only when explicitly passed, so hot.hot /
    // env-var values are not stomped by a CLI default)
    if let Some(deploy_auto) = global.deploy_auto {
        conf = conf.set_bool("deploy.auto", Some(deploy_auto), true);
    }

    // Apply emitter options
    if let Some(ref emitter_type) = global.emitter.emitter_type {
        conf = conf.set_str("emitter.type", Some(emitter_type.clone()), "");
    }
    // Apply server options
    if let Some(server) = server {
        conf = conf.set_bool("daemon", Some(server.daemon), false);
    }

    // Apply network options
    if let Some(network) = network {
        if let Some(ref host) = network.api_host {
            conf = conf.set_str("api.host", Some(host.clone()), "");
        }
        if let Some(port) = network.api_port {
            conf = conf.set_int("api.port", Some(port as i64), 0);
        }
        if let Some(ref host) = network.app_host {
            conf = conf.set_str("app.host", Some(host.clone()), "");
        }
        if let Some(port) = network.app_port {
            conf = conf.set_int("app.port", Some(port as i64), 0);
        }
    }

    // Apply queue options
    if let Some(queue) = queue {
        if let Some(ref queue_type) = queue.queue_type {
            conf = conf.set_str("queue.type", Some(queue_type.clone()), "");
        }
        if let Some(ref redis_uri) = queue.redis_uri {
            conf = conf.set_str("redis.uri", Some(redis_uri.clone()), "");
        }
        if let Some(ref serialization) = queue.serialization {
            conf = conf.set_str("serialization.type", Some(serialization.clone()), "");
        }
    }

    // Apply worker options
    if let Some(worker) = worker
        && let Some(threads) = worker.worker_threads
    {
        conf = conf.set_int("worker.threads", Some(threads as i64), 0);
    }

    // Apply scheduler options
    if let Some(scheduler) = scheduler {
        if let Some(backfill) = scheduler.scheduler_backfill {
            conf = conf.set_bool("scheduler.backfill", Some(backfill), false);
        }
        if let Some(seconds) = scheduler.scheduler_sync_interval_seconds {
            conf = conf.set_int("scheduler.sync-interval-seconds", Some(seconds as i64), 0);
        }
        if let Some(seconds) = scheduler.scheduler_retry_interval_seconds {
            conf = conf.set_int("scheduler.retry-interval-seconds", Some(seconds as i64), 0);
        }
        if let Some(seconds) = scheduler.scheduler_at_interval_seconds {
            conf = conf.set_int("scheduler.at-interval-seconds", Some(seconds as i64), 0);
        }
    }

    // Apply test options
    if let Some(test) = test
        && let Some(capture) = test.capture
    {
        conf = conf.set_bool("test.capture", Some(capture), true);
    }

    conf
}

// Function to load and parse configuration file using engine
pub(crate) fn load_conf(
    conf_paths: &[String],
    _src_paths: &[String],
) -> Result<hot::val::Val, String> {
    // Combine all configuration files into a single code string
    let mut combined_content = String::new();

    for conf_path in conf_paths {
        // Check if file exists
        let path = Path::new(conf_path);
        if !path.exists() {
            return Err(format!("Configuration file not found: {}", conf_path));
        }

        // Read file content
        let content = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(e) => {
                return Err(format!(
                    "Failed to read configuration file {}: {}",
                    conf_path, e
                ));
            }
        };

        // Add content with a newline separator
        if !combined_content.is_empty() {
            combined_content.push('\n');
        }
        combined_content.push_str(&content);
    }

    // Use engine with minimal dependencies for configuration loading
    // This avoids loading all packages but still provides the Hot language features
    if combined_content.trim().is_empty() {
        return Err("Configuration files are empty".to_string());
    }

    // Prepend namespace declaration if not already present
    // This allows users to omit ns declaration from their hot.hot files
    let namespaced_content = if combined_content.contains("::hot::conf ns") {
        combined_content.clone()
    } else {
        format!("::hot::conf ns\n\n{}", combined_content)
    };

    // Most configuration is literal settings, which need no hot-std or VM.
    if let Some(hot_var) = hot::lang::engine::literal_conf::literal_conf_value(&namespaced_content)
    {
        return Ok(hot_var);
    }

    eval_conf(&namespaced_content)
}

/// Run configuration code in the engine and read its `hot` variable.
fn eval_conf(namespaced_content: &str) -> Result<hot::val::Val, String> {
    // Use engine to execute the configuration code and extract the 'hot' variable
    tracing::debug!("Executing configuration content");

    // Execute the configuration code and retain the VM state for variable extraction
    // The engine will automatically load hot-std using HOT_HOME or fallback to ./hot/pkg/hot-std
    // when no project configuration is provided (see execute_code_and_retain_state)
    match hot::lang::engine::Engine::execute_eval_and_retain_state(
        namespaced_content,
        &[],  // src_paths - empty, engine will load hot-std automatically
        &[],  // test_paths - empty for config-only execution
        None, // conf - no existing config needed for this execution
        None, // project_name - not needed for config execution
        crate::command::should_use_color(),
    ) {
        Ok(executed_engine) => {
            tracing::debug!("Configuration executed successfully");

            // Try to extract the 'hot' variable from the ::hot::conf namespace
            if let Some(hot_var) = executed_engine.extract_var(Some("::hot::conf"), "hot") {
                tracing::debug!(
                    "Successfully extracted 'hot' variable from ::hot::conf namespace: {:?}",
                    hot_var
                );
                Ok(hot_var)
            } else {
                tracing::warn!("'hot' variable not found in executed configuration");

                // Debug: List all available variables
                tracing::debug!(
                    "Available namespaces: {:?}",
                    executed_engine.get_namespace_names()
                );
                if let Some(current_ns_vars) = executed_engine.extract_namespace_vars(None) {
                    tracing::debug!(
                        "Variables in current namespace: {:?}",
                        current_ns_vars.keys().collect::<Vec<_>>()
                    );
                }

                // Return empty configuration if 'hot' variable is not found
                Ok(Val::map_empty())
            }
        }
        Err(e) => {
            tracing::error!("Failed to execute configuration: {}", e);
            Err(format!("Configuration execution failed: {}", e))
        }
    }
}

/// Reload configuration after init has created a new hot.hot file
/// This is a simplified version of the main config loading that only reloads hot.hot
pub(crate) fn reload_conf_after_init(base_conf: &Val) -> Result<Val, String> {
    // Start fresh with defaults and apply env vars
    let mut conf = create_default_conf();
    conf = apply_env_vars(conf);

    // Load the newly created hot.hot file
    let conf_files = vec!["hot.hot".to_string()];
    let merged_src_paths = get_merged_src_paths(&conf, None, &[]);

    match load_conf(&conf_files, &merged_src_paths) {
        Ok(hot_config) => {
            tracing::debug!("Successfully loaded configuration from newly created hot.hot");
            conf = conf.merge(&hot_config);
            conf = apply_env_vars(conf);
        }
        Err(e) => {
            return Err(format!(
                "Failed to load newly created hot.hot configuration: {}",
                e
            ));
        }
    }

    // Apply project configuration
    let project_conf = hot::project::get_resolved_conf(conf.clone());
    let mut existing_default = conf.get("set").unwrap_or_else(Val::map_empty);
    let project_default = project_conf.get("set").unwrap_or_else(Val::map_empty);
    existing_default = existing_default.merge(&project_default);
    conf = conf.set("set", existing_default);
    conf = conf.set(
        "project",
        project_conf.get("project").unwrap_or_else(Val::map_empty),
    );

    // Apply other defaults
    conf = hot::check::get_resolved_conf(conf);
    conf = hot::lsp::get_resolved_conf(conf);

    // Apply emitter defaults (in project context since this runs after init)
    // Note: create_default_conf() doesn't set emitter.type, so the type here is only set if
    // the user explicitly provided it (via hot.hot or CLI). get_emitter_resolved_conf will
    // use "db" as the default since we're in a project (in_project=true).
    let emitter_conf_from_user = conf.get("emitter").unwrap_or_else(Val::map_empty);
    let resolved_emitter_conf = get_emitter_resolved_conf(emitter_conf_from_user, true);
    conf = conf.set("emitter", resolved_emitter_conf);

    // Apply queue defaults (in project context since this runs after init)
    // Note: Similar to emitter, create_default_conf() doesn't set queue.type, so the type
    // is only set if user explicitly provided it. get_resolved_conf will use "sqlite" as
    // the default since we're in a project (in_project=true).
    let queue_conf_from_user = conf.get("queue").unwrap_or_else(Val::map_empty);
    let resolved_queue_conf = hot::queue::get_resolved_conf(queue_conf_from_user, true);
    conf = conf.set("queue", resolved_queue_conf);

    // Apply file defaults in project context after init. This path is local
    // development, so explicit file.mode overrides remain honored.
    let file_conf_from_user = conf.get("file").unwrap_or_else(Val::map_empty);
    let resolved_file_conf = get_file_resolved_conf(file_conf_from_user, true, false);
    conf = conf.set("file", resolved_file_conf);

    // Apply blob defaults in project context after init ("service" unless the
    // user explicitly set blob.mode).
    let blob_conf_from_user = conf.get("blob").unwrap_or_else(Val::map_empty);
    let resolved_blob_conf = get_blob_resolved_conf(blob_conf_from_user, true, false);
    conf = conf.set("blob", resolved_blob_conf);

    Ok(preserve_runtime_overrides_after_init(conf, base_conf))
}

fn preserve_runtime_overrides_after_init(mut conf: Val, base_conf: &Val) -> Val {
    // Preserve runtime settings from the original conf that may have been set via
    // CLI flags. `hot dev` calls this after auto-init; losing these overrides can
    // split DB and queue backends, e.g. services reload from hot.hot and use a
    // default Redis while init/migrations used the CLI-provided database.
    if let Some(db_uri) = base_conf
        .get("db")
        .and_then(|db| db.get("uri"))
        .and_then(|uri| match uri {
            Val::Str(s) => Some((*s).to_string()),
            _ => None,
        })
    {
        // Check if it's a custom DB URI (not just the default). Compare against
        // the same resolved default used by create_default_conf so a plain
        // default doesn't masquerade as a CLI override.
        let default_db_uri = hot::db::get_resolved_conf(Val::map_empty()).get_str("uri");
        if db_uri != default_db_uri {
            // Use "db.uri" as the path, not "db" with "uri" as default!
            conf = conf.set_str("db.uri", Some(db_uri), "");
        }
    }

    // Keep identity definitions together with their selector across auto-init.
    // A generated template must not erase or retarget an external profile.
    if let Some(profiles) = base_conf.get("profile") {
        conf = conf.set("profile", profiles);
    }
    for path in [
        "set.profile",
        "db.migration-uri",
        "redis.uri",
        "queue.type",
        "serialization.type",
        "file.mode",
        "blob.mode",
        "api.host",
        "app.host",
    ] {
        let value = base_conf.get_str_or_default(path, "");
        if !value.is_empty() && value != "null" {
            conf = conf.set_str(path, Some(value), "");
        }
    }
    // Ports are numbers, so they're carried over as values.
    for path in ["api.port", "app.port"] {
        if let Some(value @ Val::Int(_)) = base_conf.get(path) {
            conf = conf.set(path, value);
        }
    }

    // This path runs after project init/reload, so we are in local project
    // context. If hot.hot (or hot.test.hot in tests) omits blob.mode, still
    // apply the same dynamic default as the main startup path: in-project local
    // dev uses service mode, while an explicit runtime override above wins.
    if conf.get_str_or_default("blob.mode", "").is_empty() {
        let blob_conf_from_user = conf.get("blob").unwrap_or_else(Val::map_empty);
        conf = conf.set(
            "blob",
            get_blob_resolved_conf(blob_conf_from_user, true, false),
        );
    }

    if let Some(redis_cluster) = base_conf
        .get("redis")
        .and_then(|redis| redis.get("cluster"))
        .and_then(|cluster| match cluster {
            Val::Bool(value) => Some(value),
            _ => None,
        })
    {
        conf = conf.set_bool("redis.cluster", Some(redis_cluster), false);
    }

    conf
}

// Function to load and parse context file(s) using engine
// Context files use ::hot::ctx/set calls to set context variables
// Example hot/ctx.hot:
//   ::hot::ctx/set("anthropic.api.key", ::hot::env/get("ANTHROPIC_API_KEY", ""))
//   ::hot::ctx/set("openai.api.key", ::hot::env/get("OPENAI_API_KEY", ""))
pub(crate) fn load_ctx(
    ctx_paths: &[String],
) -> Result<ahash::AHashMap<String, hot::val::Val>, String> {
    // Combine all context files into a single code string
    let mut combined_content = String::new();

    for ctx_path in ctx_paths {
        // Check if file exists
        let path = Path::new(ctx_path);
        if !path.exists() {
            return Err(format!("Context file not found: {}", ctx_path));
        }

        // Read file content
        let content = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(e) => {
                return Err(format!("Failed to read context file {}: {}", ctx_path, e));
            }
        };

        // Add content with a newline separator
        if !combined_content.is_empty() {
            combined_content.push('\n');
        }
        combined_content.push_str(&content);
    }

    // Use engine with minimal dependencies for context loading
    if combined_content.trim().is_empty() {
        return Err("Context files are empty".to_string());
    }

    // Prepend namespace declaration if not already present
    // This allows users to omit ns declaration from their hot/ctx.hot files
    let namespaced_content = if combined_content.contains("::hot::run::ctx ns") {
        combined_content.clone()
    } else {
        format!("::hot::run::ctx ns\n\n{}", combined_content)
    };

    tracing::debug!(
        "Executing context file content ({} bytes)",
        namespaced_content.len()
    );

    // Execute the context code - ::hot::ctx/set calls will populate vm.context_storage
    match hot::lang::engine::Engine::execute_eval_and_retain_state(
        &namespaced_content,
        &[],  // src_paths - empty, engine will load hot-std automatically
        &[],  // test_paths - empty for ctx-only execution
        None, // conf - no existing config needed for this execution
        None, // project_name - not needed for ctx execution
        crate::command::should_use_color(),
    ) {
        Ok(executed_engine) => {
            // Extract context_storage which was populated by ::hot::ctx/set calls
            let context_storage = executed_engine.extract_context_storage();
            tracing::debug!(
                "Context file executed successfully, loaded {} context variables",
                context_storage.len()
            );
            for key in context_storage.keys() {
                tracing::debug!("  Loaded ctx: {}", key);
            }
            Ok(context_storage)
        }
        Err(e) => {
            tracing::error!("Failed to execute context file: {}", e);
            Err(format!("Context file execution failed: {}", e))
        }
    }
}

// Function to get merged src paths from project configuration and CLI arguments
pub(crate) fn get_merged_src_paths(
    conf: &Val,
    project_name: Option<&str>,
    cli_src_paths: &[String],
) -> Vec<String> {
    let mut merged_paths = Vec::new();

    // Get project name (CLI specified or default)
    let resolved_project_name = project_name
        .map(|s| s.to_string())
        .unwrap_or_else(|| hot::project::get_default_project_name(conf));

    // Get paths from project configuration
    let project_paths = hot::project::get_project_src_paths(conf, &resolved_project_name);
    merged_paths.extend(project_paths);

    // Add CLI paths (they override/extend the project's paths)
    for path in cli_src_paths {
        merged_paths.push(path.clone());
    }

    merged_paths
}

// Function to get merged test paths from project configuration and CLI arguments
pub(crate) fn get_merged_test_paths(
    conf: &Val,
    project_name: Option<&str>,
    cli_test_paths: &[String],
) -> Vec<String> {
    let mut merged_paths = Vec::new();

    // Get project name (CLI specified or default)
    let resolved_project_name = project_name
        .map(|s| s.to_string())
        .unwrap_or_else(|| hot::project::get_default_project_name(conf));

    // Get paths from project configuration
    let project_paths = hot::project::get_project_test_paths(conf, &resolved_project_name);
    merged_paths.extend(project_paths);

    // Add CLI paths (they override/extend the project's paths)
    for path in cli_test_paths {
        merged_paths.push(path.clone());
    }

    merged_paths
}

pub(crate) fn show_command_config(command: &Option<Command>, conf: &Val) {
    let relevant_config = match command {
        Some(Command::Dev { .. }) => {
            // Dev command uses: api, app, worker, scheduler, log, daemon config
            let config_keys = vec![
                "api.host",
                "api.port",
                "app.host",
                "app.port",
                "worker.threads",
                "queue.type",
                "redis.uri",
                "serialization.type",
                "scheduler.backfill",
                "scheduler.sync-interval-seconds",
                "scheduler.retry-interval-seconds",
                "scheduler.at-interval-seconds",
                "scheduler.singleton",
                "scheduler.queue.type",
                "scheduler.serialization",
                "schedule.min-interval-seconds",
                "schedule.min-delay-seconds",
                "schedule.max-active-per-org",
                "log.level",
                "log.target",
                "log.dir",
                "log.rotation",
                "log.retention",
                "log.format",
                "daemon",
                "dev.open",
                "jit",
                "engine",
            ];
            filter_config(conf, &config_keys)
        }
        Some(Command::Test { .. }) => {
            let config_keys = vec![
                "project",
                "set.project",
                "db.uri",
                "db.schema",
                "file",
                "jit",
                "engine",
            ];
            filter_config(conf, &config_keys)
        }
        Some(Command::Api { .. }) => {
            // API command uses: full config - needs db, redis, build storage, queue, etc.
            conf.clone()
        }
        Some(Command::App { .. }) => {
            // App command uses: full config - needs db, redis, build/file storage, billing, etc.
            conf.clone()
        }
        Some(Command::Worker { .. }) => {
            // Worker command uses: full config - needs emitter, engine, box, build/file storage, etc.
            conf.clone()
        }
        Some(Command::TaskWorker { .. }) => {
            // TaskWorker command uses: db, redis, queue, box, task, build, file storage
            conf.clone()
        }
        Some(Command::Scheduler { .. }) => {
            // Scheduler command uses: full config - needs db, redis, queue, etc.
            conf.clone()
        }
        Some(Command::Run { .. }) => {
            let config_keys = vec!["project", "set.project", "jit", "engine"];
            filter_config(conf, &config_keys)
        }
        Some(Command::Eval { .. }) => {
            let config_keys = vec!["project", "set.project", "jit", "engine"];
            filter_config(conf, &config_keys)
        }
        Some(Command::Repl { .. }) => {
            let config_keys = vec!["project", "set.project", "jit", "engine"];
            filter_config(conf, &config_keys)
        }
        Some(Command::Cache { .. }) => {
            // Cache command just needs project name for finding .hot directory
            let config_keys = vec!["project"];
            filter_config(conf, &config_keys)
        }
        Some(Command::Queue { .. }) => {
            // Queue command uses: queue type, redis config
            let config_keys = vec!["queue.type", "redis.uri"];
            filter_config(conf, &config_keys)
        }
        Some(Command::Db { .. }) => {
            // DB command uses: db config
            let config_keys = vec!["db.uri", "db.schema"];
            filter_config(conf, &config_keys)
        }
        Some(Command::Key { .. }) | Some(Command::Admin { .. }) => {
            // Key and admin commands write the configured database directly
            let config_keys = vec!["db.uri", "db.schema"];
            filter_config(conf, &config_keys)
        }
        Some(Command::Context { .. }) => {
            // Context command uses: db, project config (for --local) and remote config (for API)
            let config_keys = vec![
                "db.uri",
                "db.schema",
                "project",
                "set.project",
                "set.remote",
                "remote",
            ];
            filter_config(conf, &config_keys)
        }
        Some(Command::Init { .. }) => {
            // Init command uses: db, log config
            let config_keys = vec![
                "db.uri",
                "db.schema",
                "log.level",
                "log.target",
                "log.dir",
                "log.rotation",
                "log.retention",
                "log.format",
            ];
            filter_config(conf, &config_keys)
        }
        Some(Command::Ai { .. }) => {
            // Ai command doesn't need any config
            Val::map_empty()
        }
        Some(Command::Build { .. }) => {
            // Build command uses: project, db config
            let config_keys = vec!["project", "set.project", "db.uri"];
            filter_config(conf, &config_keys)
        }
        Some(Command::Builds { .. }) => {
            // Builds command uses: db config (for --local) and remote config (for API)
            let config_keys = vec!["db.uri", "set.remote", "set.project", "remote", "project"];
            filter_config(conf, &config_keys)
        }
        Some(Command::Projects { .. }) => {
            // Projects command uses: db config (for --local) and remote config (for API)
            let config_keys = vec!["db.uri", "set.remote", "remote", "profile"];
            filter_config(conf, &config_keys)
        }
        Some(Command::Webhooks { .. }) => {
            // Webhooks command uses: db config, and the API's address for the URLs
            let config_keys = vec!["db.uri", "profile", "api.host", "api.port"];
            filter_config(conf, &config_keys)
        }
        Some(Command::Project { .. }) => {
            // Project command uses: db config (for --local) and remote config (for API)
            let config_keys = vec!["db.uri", "set.remote", "remote", "profile"];
            filter_config(conf, &config_keys)
        }
        Some(Command::Extract { .. }) => {
            // Extract command uses minimal config
            let config_keys = vec![];
            filter_config(conf, &config_keys)
        }
        Some(Command::Compile { .. }) => {
            // Compile command uses project config only.
            let config_keys = vec!["project", "set.project"];
            filter_config(conf, &config_keys)
        }
        Some(Command::Check { .. }) => {
            // Check command uses project config only.
            let config_keys = vec!["project", "set.project"];
            filter_config(conf, &config_keys)
        }
        Some(Command::Watch { .. }) => {
            // Watch command uses: project and watch config
            let config_keys = vec!["project", "set.project", "watch.debounce"];
            filter_config(conf, &config_keys)
        }
        _ => {
            // For other commands (like conf), show full config
            conf.clone()
        }
    };

    let relevant_config = redact_sensitive_config(&relevant_config.set(
        "_secret-files",
        conf.get("_secret-files").unwrap_or_else(Val::map_empty),
    ));

    println!(
        "{}",
        relevant_config.to_dot_separated_with_section_breaks("hot.")
    );
}

fn filter_config(conf: &Val, keys: &[&str]) -> Val {
    let mut filtered = Val::map_empty();
    for key in keys {
        if let Some(value) = conf.get(key) {
            filtered = filtered.set(key, value.clone());
        }
    }
    filtered
}

pub(crate) fn redact_sensitive_config(conf: &Val) -> Val {
    let sources = conf.get("_secret-files").unwrap_or_else(Val::map_empty);
    redact_sensitive_config_at_path(conf, "", &sources)
}

fn redact_sensitive_config_at_path(value: &Val, path: &str, sources: &Val) -> Val {
    if path == "_secret-files" {
        return value.clone();
    }
    if !path.is_empty() && matches!(sources.get(path), Some(Val::Str(_))) {
        return Val::from("***");
    }
    if is_uri_config_path(path) {
        return match value {
            Val::Str(uri) => Val::from(hot::db::redact_password(uri)),
            _ => value.clone(),
        };
    }

    if is_sensitive_config_path(path) {
        return Val::from("***");
    }

    match value {
        Val::Map(map) => {
            let entries = map.iter().map(|(key, child)| {
                let segment = config_key_segment(key);
                let child_path = if path.is_empty() {
                    segment
                } else {
                    format!("{}.{}", path, segment)
                };
                (
                    key.clone(),
                    redact_sensitive_config_at_path(child, &child_path, sources),
                )
            });
            Val::map_from_iter(entries)
        }
        Val::Vec(items) => Val::vec(
            items
                .iter()
                .map(|item| redact_sensitive_config_at_path(item, path, sources))
                .collect(),
        ),
        _ => value.clone(),
    }
}

fn config_key_segment(key: &Val) -> String {
    match key {
        Val::Str(s) => s.to_string(),
        _ => key.to_string(),
    }
}

fn is_uri_config_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "db.uri"
            | "migration-uri"
            | "db.migration-uri"
            | "redis.uri"
            | "network.egress-proxy"
            | "egress-proxy"
    ) || lower.ends_with(".db.uri")
        || lower.ends_with(".db.migration-uri")
        || lower.ends_with(".redis.uri")
        || lower.ends_with(".network.egress-proxy")
}

fn is_sensitive_config_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower == "redis.auth" || lower.ends_with(".redis.auth") {
        return true;
    }
    let last_segment = lower.rsplit('.').next().unwrap_or(lower.as_str());
    matches!(
        last_segment,
        "key" | "token" | "secret" | "password" | "client-secret" | "session-secret"
    ) || last_segment.ends_with("-key")
        || last_segment.ends_with("_key")
        || last_segment.ends_with("-token")
        || last_segment.ends_with("_token")
        || last_segment.ends_with("-secret")
        || last_segment.ends_with("_secret")
        || last_segment.ends_with("-password")
        || last_segment.ends_with("_password")
}

pub(crate) async fn create_emitter(
    conf: &Val,
    db_pool: &hot::db::DatabasePool,
) -> Result<Option<std::sync::Arc<dyn EngineEventEmitter>>, String> {
    // Get resolved emitter configuration
    let emitter_conf = conf.get("emitter").unwrap_or_else(Val::map_empty);

    // Get emitter type
    let emitter_type = emitter_conf.get_str("type");

    tracing::debug!(
        "CLI create_emitter: emitter_conf={:?}, emitter_type='{}'",
        emitter_conf,
        emitter_type
    );

    // Return None if emitter type is "none" or empty
    if emitter_type == "none" || emitter_type.is_empty() {
        tracing::warn!(
            "CLI create_emitter: returning None (type is '{}' or empty)",
            emitter_type
        );
        return Ok(None);
    }

    // Get filter configuration
    let filter_conf = emitter_conf.get("filter");

    // Debug: Log the filter configuration being used
    tracing::debug!("Emitter filter configuration: {:?}", filter_conf);

    // Create the base emitter and wrap with filtering based on type
    match emitter_type.as_str() {
        "console" => {
            let console_emitter = hot::lang::emitter::ConsoleEngineEventEmitter::new();
            let filtered_emitter =
                hot::lang::emitter::FilteredEmitter::new(console_emitter, filter_conf.as_ref())?;
            Ok(Some(std::sync::Arc::new(filtered_emitter)))
        }
        "db" => {
            // Use existing database pool instead of creating a new one
            // Note: stream_data is no longer persisted to DB - delivered via Redis Streams only
            let blob_store =
                hot::blob::blob_store_from_conf(std::sync::Arc::new(db_pool.clone()), conf).await;
            let db_emitter =
                hot::lang::emitter::DatabaseEngineEventEmitter::new_with_pool_and_blob_store(
                    db_pool.clone(),
                    blob_store,
                );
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

pub(crate) async fn create_event_publisher(
    conf: &Val,
    db_pool: &hot::db::DatabasePool,
) -> Result<Option<std::sync::Arc<dyn hot::lang::event::EventPublisher>>, String> {
    // Extract queue configuration
    let queue_type_str = conf.get_str_or_default("queue.type", "sqlite");
    let queue_type = QueueType::from_str(&queue_type_str)
        .map_err(|e| format!("Invalid configured queue type: {e}"))?;

    let redis_uri_str = conf.get_str("redis.uri");
    let redis_uri = if redis_uri_str == "null" || redis_uri_str.is_empty() {
        None
    } else {
        Some(redis_uri_str.clone())
    };

    // Get redis cluster setting
    let redis_cluster = conf.get_bool("redis.cluster");

    tracing::debug!(
        "CLI create_event_publisher: queue_type='{}', redis_uri='{}', redis_cluster={}",
        queue_type_str,
        if redis_uri.is_some() {
            "Some(...)"
        } else {
            "None"
        },
        redis_cluster
    );

    let serialization_str = conf.get_str("serialization.type");
    let serialization = Serialization::from_str(&serialization_str).unwrap_or_default();

    // Create database publisher with existing pool (ensures connection is ready)
    let blob_store =
        hot::blob::blob_store_from_conf(std::sync::Arc::new(db_pool.clone()), conf).await;
    let database_publisher = hot::lang::event::DatabaseEventPublisher::new_with_pool_and_blob_store(
        db_pool.clone(),
        blob_store,
    );

    // Create queue publisher with extracted configuration (including cluster support)
    let queue_publisher = hot::lang::event::QueueEventPublisher::new_with_cluster(
        queue_type,
        "hot:event".to_string(),
        redis_uri,
        redis_cluster,
        serialization,
    )?;

    // Create combined publisher
    let combined_publisher =
        hot::lang::event::QueueAndDatabaseEventPublisher::new(queue_publisher, database_publisher);
    Ok(Some(std::sync::Arc::new(combined_publisher)))
}

// Apply command-specific default overrides (after config files, before CLI args)
/// Determine the appropriate log format based on the command being run.
/// - Server/long-running commands use Full format (timestamp, level, target, message)
/// - CLI/one-shot commands use Simple format (just the message)
pub(crate) fn get_log_format_for_command(command: &Option<Command>) -> hot::log::LogFormat {
    match command {
        // Server/long-running commands - need full logging with timestamps
        Some(Command::Dev { .. })
        | Some(Command::Api { .. })
        | Some(Command::App { .. })
        | Some(Command::Worker { .. })
        | Some(Command::TaskWorker { .. })
        | Some(Command::Scheduler { .. })
        | Some(Command::Lsp { .. }) => hot::log::LogFormat::Full,

        // All other commands use simple format (just the message)
        _ => hot::log::LogFormat::Simple,
    }
}

/// Whether `command` needs dependency packages' resources in the resource
/// registry.
///
/// Only the commands that run project code in this process do. They resolve
/// the project's dependencies to compile it anyway; every other command
/// skips that work, so it neither evaluates each dependency's `pkg.hot` nor
/// downloads a package that is not yet in the cache. `hot build` and
/// `hot deploy` collect dependency resources themselves, from the
/// dependencies they bundle.
pub(crate) fn dependency_resources_for_command(
    command: &Option<Command>,
) -> hot::project::DependencyResources {
    match command {
        Some(Command::Run { .. })
        | Some(Command::Eval { .. })
        | Some(Command::Repl { .. })
        | Some(Command::Dev { .. })
        | Some(Command::Test { .. })
        | Some(Command::Worker { .. })
        | Some(Command::TaskWorker { .. }) => hot::project::DependencyResources::Include,
        _ => hot::project::DependencyResources::Skip,
    }
}

pub(crate) fn apply_command_specific_defaults(mut conf: Val, command: &Option<Command>) -> Val {
    if let Some(cmd) = command {
        match cmd {
            Command::Check { global, .. } => {
                if global.db_uri.is_none() {
                    conf = conf.set_str("db.uri", Some("".to_string()), "");
                }
                if global.emitter.emitter_type.is_none() {
                    conf = conf.set_str("emitter.type", Some("none".to_string()), "");
                }
            }
            Command::Test { global, test, .. } => {
                if !test.integration && global.db_uri.is_none() {
                    conf = conf.set_str("db.uri", Some("".to_string()), "");
                }
                if global.emitter.emitter_type.is_none() {
                    conf = conf.set_str("emitter.type", Some("none".to_string()), "");
                }
            }
            _ => {}
        }
    }
    conf
}

#[cfg(test)]
#[path = "conf_docs.rs"]
mod conf_docs;

#[cfg(test)]
mod tests {
    use super::*;
    use hot::val;

    #[test]
    fn migration_uri_environment_variable_maps_to_its_hyphenated_key() {
        assert_eq!(
            env_var_to_conf_key("HOT_DB_MIGRATION_URI"),
            "db.migration-uri"
        );
        assert_eq!(env_var_to_conf_key("HOT_DB_URI"), "db.uri");
        assert_eq!(
            env_var_to_conf_key("HOT_SCHEDULER_HEARTBEAT_PATH"),
            "scheduler.heartbeat-path"
        );
        assert_eq!(
            env_var_to_conf_key("HOT_TASK_STATUS_PATH"),
            "task.status-path"
        );
        assert_eq!(env_var_to_conf_key("HOT_REDIS_CA_CERT"), "redis.ca-cert");
        assert_eq!(
            env_var_to_conf_key("HOT_DB_MAX_CONNECTIONS"),
            "db.max-connections"
        );
        assert_eq!(
            env_var_to_conf_key("HOT_DB_MIN_CONNECTIONS"),
            "db.min-connections"
        );
        assert_eq!(
            env_var_to_conf_key("HOT_DB_RESERVED_CONNECTIONS"),
            "db.reserved-connections"
        );

        // Verify HOT_DB_MAX_CONNECTIONS raises pool sizing even through
        // `hot::db::get_resolved_conf`, matching `hot_api` and `hot_app`.
        let conf = apply_env_bindings(
            create_default_conf(),
            [
                ("HOT_DB_MAX_CONNECTIONS".into(), "40".into()),
                ("HOT_DB_MIN_CONNECTIONS".into(), "0".into()),
            ]
            .into(),
        )
        .unwrap();
        let db_conf = hot::db::get_resolved_conf(conf);
        let max_conns = hot::runtime_budget::derive_postgres_pool_connections(&db_conf);
        assert_eq!(max_conns, 40);
        assert_eq!(
            hot::runtime_budget::derive_postgres_pool_min_connections(&db_conf, max_conns),
            0
        );
    }

    /// The overlay reads a `HOT_*_FILE` name as a file holding a setting's value,
    /// so a setting spelled that way could never be set from the environment.
    #[test]
    fn no_environment_setting_name_ends_in_file() {
        for (name, _) in HYPHENATED_ENV_KEYS {
            assert!(
                !name.ends_with("_FILE"),
                "{name} reads as a file-backed setting"
            );
        }
    }

    #[test]
    fn runtime_status_paths_come_from_the_environment() {
        // Neither file exists until the service writes it.
        let conf = apply_env_bindings(
            create_default_conf(),
            [
                (
                    "HOT_SCHEDULER_HEARTBEAT_PATH".into(),
                    "/nonexistent/heartbeat".into(),
                ),
                (
                    "HOT_TASK_STATUS_PATH".into(),
                    "/nonexistent/status.json".into(),
                ),
            ]
            .into(),
        )
        .unwrap();
        assert_eq!(
            conf.get_str("scheduler.heartbeat-path"),
            "/nonexistent/heartbeat"
        );
        assert_eq!(conf.get_str("task.status-path"), "/nonexistent/status.json");
    }

    #[test]
    fn whole_map_environment_overrides_are_explicit_scope() {
        for key in [
            "HOT_DB",
            "HOT_DB_URI",
            "HOT_PROFILE",
            "HOT_PROFILE_CHILD_ORG_SLUG",
            "HOT_SET",
            "HOT_SET_PROFILE",
            "HOT_SET_PROFILE_EXTRA",
        ] {
            assert!(environment_configures_scope(key), "{key}");
        }
        for key in [
            "HOT_LOG_LEVEL",
            "HOT_SET_PROJECT",
            "OTHER_DB_URI",
            "HOT_DB_LOCK_TIMEOUT_MS",
            "HOT_DB_SQLITE_SYNCHRONOUS",
        ] {
            assert!(!environment_configures_scope(key), "{key}");
        }
    }

    #[test]
    fn reload_preserves_selected_profile_identity_and_validation() {
        let original = val!({"set": {"profile": "child"}, "profile": {"child": {
            "user": {"email": "root@example.com"}, "org": {"slug": "child-a"},
            "env": {"name": "prod"}
        }}});
        let template = val!({"set": {"profile": "local-dev"}, "profile": {"child": {
            "user": {"email": "other@example.com"}, "org": {"slug": "sibling"},
            "env": {"name": "other"}
        }}});
        let reloaded = preserve_runtime_overrides_after_init(template, &original);
        assert_eq!(
            hot::profile::selected_profile_identifiers(&reloaded).unwrap(),
            Some(("root@example.com".into(), "child-a".into(), "prod".into()))
        );
        let invalid = original.set_str("set.profile", Some("different".into()), "");
        let reloaded = preserve_runtime_overrides_after_init(Val::map_empty(), &invalid);
        assert!(hot::profile::selected_profile_identifiers(&reloaded).is_err());
    }

    #[test]
    fn migration_password_is_redacted_at_root_and_nested_paths() {
        let db = val!({"migration-uri": "postgres://owner:owner-secret@localhost/hot"});
        let config = val!({"migration-uri": "postgres://owner:owner-secret@localhost/hot", "db": db.clone(), "nested": {"db": db}});
        let redacted = redact_sensitive_config(&config);
        for path in [
            "migration-uri",
            "db.migration-uri",
            "nested.db.migration-uri",
        ] {
            assert!(redacted.get_str(path).contains("***"));
            assert!(!redacted.get_str(path).contains("owner-secret"));
        }
    }

    #[test]
    fn unit_tests_disable_shared_database_but_integration_preserves_it() {
        use clap::Parser;
        let base = val!({"db": {"uri": "sqlite:/tmp/selected.db"}});
        let ordinary = crate::cli::Cli::try_parse_from(["hot", "test"]).unwrap();
        assert!(
            apply_command_specific_defaults(base.clone(), &ordinary.command)
                .get_str("db.uri")
                .is_empty()
        );
        let integration =
            crate::cli::Cli::try_parse_from(["hot", "test", "--integration"]).unwrap();
        assert_eq!(
            apply_command_specific_defaults(base, &integration.command).get_str("db.uri"),
            "sqlite:/tmp/selected.db"
        );
    }

    #[test]
    fn explicit_scope_never_uses_implicit_local_fallback() {
        let defaults = GlobalOptions::default();
        let empty = Val::map_empty();
        assert!(implicit_local_scope_allowed(true, &defaults, &empty, false));
        assert!(!implicit_local_scope_allowed(
            false, &defaults, &empty, false
        ));
        assert!(!implicit_local_scope_allowed(true, &defaults, &empty, true));
        for options in [
            GlobalOptions {
                profile: Some("child".into()),
                ..Default::default()
            },
            GlobalOptions {
                db_uri: Some(hot::db::DEFAULT_DB_URI.into()),
                ..Default::default()
            },
            GlobalOptions {
                db_migration_uri: Some("postgres://owner/db".into()),
                ..Default::default()
            },
        ] {
            assert!(!implicit_local_scope_allowed(true, &options, &empty, false));
        }
        for provider in [
            val!({"db": {"uri": "sqlite:.hot/local.db"}}),
            val!({"profile": {"child": {"org": "child"}}}),
            val!({"set": {"profile": "child"}}),
        ] {
            assert!(!implicit_local_scope_allowed(
                true, &defaults, &provider, false
            ));
        }
    }

    #[test]
    fn explicit_profile_and_migration_login_override_configuration() {
        let options = GlobalOptions {
            profile: Some("child".into()),
            db_migration_uri: Some("postgres://owner/migrations".into()),
            ..Default::default()
        };
        let conf = apply_configuration_options(
            create_default_conf(),
            &options,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(conf.get_str("set.profile"), "child");
        assert_eq!(
            conf.get_str("db.migration-uri"),
            "postgres://owner/migrations"
        );
        let reloaded =
            preserve_runtime_overrides_after_init(val!({"set": {"profile": "local-dev"}}), &conf);
        assert_eq!(reloaded.get_str("set.profile"), "child");
    }

    #[test]
    fn smtp_settings_map_to_the_keys_the_provider_reads() {
        let conf = apply_env_bindings(
            create_default_conf(),
            [
                ("HOT_EMAIL_PROVIDER".into(), "smtp".into()),
                ("HOT_EMAIL_SMTP_HOST".into(), "smtp.example.com".into()),
                ("HOT_EMAIL_SMTP_TIMEOUT_SECONDS".into(), "10".into()),
            ]
            .into(),
        )
        .unwrap();
        assert_eq!(conf.get_str("email.provider"), "smtp");
        let settings = hot::email_smtp::SmtpSettings::from_conf(&conf).unwrap();
        assert_eq!(settings.host, "smtp.example.com");
        assert_eq!(settings.timeout, std::time::Duration::from_secs(10));

        // Each name reaches the hyphenated key its reader uses, and the sender
        // name does not extend `email.from`.
        let pem = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----";
        let conf = apply_env_bindings(
            create_default_conf(),
            [
                ("HOT_EMAIL_FROM".into(), "hot@acme.com".into()),
                ("HOT_EMAIL_FROM_NAME".into(), "Acme, Inc.".into()),
                ("HOT_EMAIL_ALERTS_FROM".into(), "alerts@acme.com".into()),
                ("HOT_EMAIL_ALERTS_FROM_NAME".into(), "Acme Alerts".into()),
                ("HOT_EMAIL_APP_URL".into(), "https://app.acme.com".into()),
                ("HOT_EMAIL_WEB_URL".into(), "https://acme.com".into()),
                ("HOT_EMAIL_DOCS_URL".into(), "https://docs.acme.com".into()),
                (
                    "HOT_EMAIL_LOGO_URL".into(),
                    "https://acme.com/logo.png".into(),
                ),
                ("HOT_EMAIL_SMTP_HOST".into(), "smtp.example.com".into()),
                ("HOT_EMAIL_SMTP_CA_CERT".into(), pem.into()),
            ]
            .into(),
        )
        .unwrap();
        assert_eq!(conf.get_str("email.from"), "hot@acme.com");
        assert_eq!(conf.get_str("email.from-name"), "Acme, Inc.");
        assert_eq!(conf.get_str("email.alerts.from"), "alerts@acme.com");
        assert_eq!(conf.get_str("email.alerts.from-name"), "Acme Alerts");
        assert_eq!(conf.get_str("email.app-url"), "https://app.acme.com");
        assert_eq!(conf.get_str("email.web-url"), "https://acme.com");
        assert_eq!(conf.get_str("email.docs-url"), "https://docs.acme.com");
        assert_eq!(conf.get_str("email.logo-url"), "https://acme.com/logo.png");
        let settings = hot::email_smtp::SmtpSettings::from_conf(&conf).unwrap();
        assert_eq!(settings.ca_cert.as_deref(), Some(pem));
        assert_eq!(
            hot::email::EmailConfig::from_conf(&conf).from_address(),
            "\"Acme, Inc.\" <hot@acme.com>"
        );
        assert_eq!(
            hot::email::EmailConfig::alerts_from_conf(&conf).from_address(),
            "Acme Alerts <alerts@acme.com>"
        );

        // A name alone leaves the sender address unset rather than a map.
        let conf = apply_env_bindings(
            create_default_conf(),
            [("HOT_EMAIL_FROM_NAME".into(), "Acme".into())].into(),
        )
        .unwrap();
        assert!(conf.get("email.from").is_none());
        assert_eq!(conf.get_str("email.from-name"), "Acme");
    }

    #[test]
    fn runtime_resource_limits_map_to_existing_hyphenated_keys() {
        let conf = apply_env_bindings(
            create_default_conf(),
            [
                ("HOT_TASK_CODE_MAX_CONCURRENT".into(), "2".into()),
                ("HOT_TASK_WORKER_MEMORY_MB".into(), "1536".into()),
                ("HOT_NETWORK_ALLOW_PRIVATE".into(), "false".into()),
            ]
            .into(),
        )
        .unwrap();
        assert_eq!(conf.get_int("task.code-max-concurrent"), 2);
        assert_eq!(conf.get_int("task.worker-memory-mb"), 1536);
        assert!(!conf.get_bool("network.allow-private"));
        assert!(conf.get("task.code.max.concurrent").is_none());
    }

    /// A bundle has no hot.hot, so the environment is the only way to set
    /// these, and they have no defaults for the overlay to find.
    #[test]
    fn box_settings_reach_the_keys_the_task_worker_reads() {
        let conf = apply_env_bindings(
            create_default_conf(),
            [
                (
                    "HOT_TASK_DATA_VOLUME_DIR".into(),
                    "/var/lib/hot/data/data-volumes".into(),
                ),
                ("HOT_TASK_BOX_DEFAULT_MEMORY_MB".into(), "1024".into()),
                ("HOT_TASK_BOX_DEFAULT_DISK_MB".into(), "2048".into()),
                ("HOT_TASK_BOX_DEFAULT_TMP_MB".into(), "128".into()),
                ("HOT_TASK_BOX_DEFAULT_TIMEOUT_SECS".into(), "60".into()),
                ("HOT_TASK_BOX_DEFAULT_CPU_QUOTA".into(), "50000".into()),
            ]
            .into(),
        )
        .unwrap();
        assert_eq!(
            crate::command::worker::data_volume_base_dir(&conf).as_deref(),
            Some("/var/lib/hot/data/data-volumes")
        );
        assert!(conf.get("task.data.volume.dir").is_none());
        assert_eq!(conf.get_str("task.box-default-memory-mb"), "1024");
        assert_eq!(conf.get_str("task.box-default-disk-mb"), "2048");
        assert_eq!(conf.get_str("task.box-default-tmp-mb"), "128");
        assert_eq!(conf.get_str("task.box-default-timeout-secs"), "60");
        assert_eq!(conf.get_str("task.box-default-cpu-quota"), "50000");
    }

    #[test]
    fn outbound_rules_come_from_comma_separated_variables() {
        let conf = apply_env_bindings(
            create_default_conf(),
            [
                ("HOT_NETWORK_ALLOW_CIDRS".into(), "10.20.0.0/16".into()),
                ("HOT_NETWORK_ALLOW_HOSTS".into(), "api.corp.example".into()),
                (
                    "HOT_NETWORK_DENY_CIDRS".into(),
                    "10.20.0.5/32, 10.20.0.6".into(),
                ),
            ]
            .into(),
        )
        .unwrap();
        assert!(
            hot::outbound::OutboundRules::from_conf(&conf)
                .unwrap()
                .is_some()
        );
        assert!(conf.get("network.allow.cidrs").is_none());
    }

    #[test]
    fn worker_timeouts_and_existing_hyphenated_keys_map_from_the_environment() {
        let conf = apply_env_bindings(
            val!({"custom": {"bar-baz": 1}}),
            [
                ("HOT_WORKER_RUN_TIMEOUT".into(), "17".into()),
                ("HOT_WORKER_MAX_RUN_TIMEOUT".into(), "7200".into()),
                ("HOT_WORKER_CANCEL_ON_TIMEOUT".into(), "false".into()),
                ("HOT_QUEUE_EVENT_ORPHAN_IDLE_MS".into(), "9000".into()),
                ("HOT_CUSTOM_BAR_BAZ".into(), "2".into()),
            ]
            .into(),
        )
        .unwrap();
        assert_eq!(conf.get_str("worker.run-timeout"), "17");
        assert_eq!(conf.get_str("worker.max-run-timeout"), "7200");
        assert_eq!(conf.get_str("worker.cancel-on-timeout"), "false");
        assert_eq!(conf.get_str("queue.event-orphan-idle-ms"), "9000");
        assert_eq!(conf.get_int("custom.bar-baz"), 2);
        assert!(conf.get("worker.run.timeout").is_none());
        assert!(conf.get("custom.bar.baz").is_none());
    }

    /// Every `hot.<key> ... ::env/get("HOT_NAME", ...)` line in the init
    /// templates names a variable that also sets `<key>` when no hot.hot
    /// exists, as in a self-hosted bundle.
    #[test]
    fn template_environment_variables_set_their_keys_without_a_hot_hot() {
        // Hot reads these straight from the environment, not from the key.
        let read_directly = [
            "HOT_API_URL",
            "HOT_APP_URL",
            "HOT_RETRY_DEFAULT_DELAY_MS",
            "HOT_RETRY_MAX_ATTEMPTS",
            "HOT_RETRY_MAX_DELAY_MS",
        ];
        // These mean something only with a hot.hot, or nowhere in this
        // repository: `hot deploy` runs in a project, SQLite is for local
        // projects, and the domain provider and Stripe keys belong to the
        // deployment layer above Hot.
        let needs_hot_hot = |name: &str| {
            name == "HOT_API_KEY"
                || ["HOT_DB_SQLITE_", "HOT_DOMAIN_AWS_", "HOT_STRIPE_"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
        };
        let templates =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/init");
        let conf = create_default_conf();
        let mut wrong = std::collections::BTreeSet::new();
        let mut checked = 0;
        for entry in std::fs::read_dir(&templates)
            .unwrap()
            .filter_map(Result::ok)
        {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("template") {
                continue;
            }
            for line in std::fs::read_to_string(&path).unwrap().lines() {
                let Some(setting) = line.trim().strip_prefix("hot.") else {
                    continue;
                };
                let Some((_, name)) = setting.split_once("::env/get(\"") else {
                    continue;
                };
                let key = setting.split_whitespace().next().unwrap();
                let name = name.split('"').next().unwrap();
                if read_directly.contains(&name) || needs_hot_hot(name) {
                    continue;
                }
                checked += 1;
                let mapped = env_var_to_conf_key_in(&conf, name);
                if mapped != key {
                    wrong.insert(format!("{name} sets {mapped}, not {key}"));
                }
            }
        }
        assert!(checked >= 100, "found only {checked} template settings");
        assert!(
            wrong.is_empty(),
            "{}",
            wrong.into_iter().collect::<Vec<_>>().join("\n")
        );
    }

    #[test]
    fn tuning_variables_reach_their_readers_with_their_types() {
        let bindings = [
            ("HOT_QUEUE_TASK_ORPHAN_IDLE_MS", "300000"),
            ("HOT_QUEUE_INFRA_RETRY_BACKOFF_MS", "2500"),
            ("HOT_QUEUE_WAIT_TARGET_P99_MS", "50"),
            ("HOT_QUEUE_METRICS_ENABLED", "0"),
            ("HOT_TASK_CODE_MEMORY_PERCENT", "25"),
            ("HOT_WORKER_READ_BATCH_SIZE", "16"),
            ("HOT_WORKER_TENANT_SERVICE_CACHE_MAX_ENTRIES", "64"),
            ("HOT_JIT", "disabled"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()));
        let conf = apply_env_bindings(create_default_conf(), bindings.into()).unwrap();

        // The queue's own defaults arrive later and must not undo the overlay,
        // and the sentinel still lets its type resolve from context.
        let queue = hot::queue::get_resolved_conf(conf.get("queue").unwrap(), true);
        assert_eq!(queue.get_int("task-orphan-idle-ms"), 300_000);
        assert_eq!(queue.get_int("infra-retry-backoff-ms"), 2_500);
        assert_eq!(queue.get_int("wait-target-p99-ms"), 50);
        assert!(!queue.get_bool_or_default("metrics-enabled", true));
        assert_eq!(queue.get_int("event-orphan-idle-ms"), 60_000);
        assert_eq!(queue.get_str("type"), "sqlite");

        assert_eq!(conf.get_int("task.code-memory-percent"), 25);
        assert_eq!(conf.get_int("worker.read-batch-size"), 16);

        // The small self-host size gives the box the whole budget: zero is a
        // real value here, not an unset one, and stays an Int for the budget.
        let conf_with_zeros = apply_env_bindings(
            create_default_conf(),
            [
                ("HOT_TASK_CONTAINER_RESERVED_MEMORY_MB", "0"),
                ("HOT_TASK_CODE_MEMORY_PERCENT", "0"),
            ]
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .into(),
        )
        .unwrap();
        assert_eq!(
            conf_with_zeros.get("task.container-reserved-memory-mb"),
            Some(Val::Int(0))
        );
        assert_eq!(
            conf_with_zeros.get("task.code-memory-percent"),
            Some(Val::Int(0))
        );
        assert_eq!(conf.get_int("worker.tenant-service-cache-max-entries"), 64);

        // `HOT_JIT` sets the mode and leaves the rest of the JIT settings.
        assert_eq!(conf.get_str("jit.mode"), "disabled");
        assert_eq!(conf.get_int("jit.threshold"), 100);

        // A broken file for one of these stops the command like any other.
        let broken = apply_env_bindings(
            create_default_conf(),
            [(
                "HOT_QUEUE_TASK_ORPHAN_IDLE_MS_FILE".to_string(),
                "/nonexistent/hot-setting".to_string(),
            )]
            .into(),
        );
        assert!(
            broken
                .unwrap_err()
                .contains("HOT_QUEUE_TASK_ORPHAN_IDLE_MS_FILE")
        );
    }

    /// Every `| \`setting\` | \`HOT_NAME\` |` row in the docs names the key
    /// the environment variable really sets.
    #[test]
    fn documented_environment_variables_set_their_documented_keys() {
        let docs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/docs");
        // The setting and variable of a `| `hot.a.b-c` | `HOT_A_B_C` | ...` row.
        let row = |line: &str| -> Option<(String, String)> {
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            let code = |cell: &str| {
                cell.strip_prefix('`')?
                    .strip_suffix('`')
                    .map(str::to_string)
            };
            let key = code(cells.get(1)?)?;
            let name = code(cells.get(2)?)?;
            let key = key.strip_prefix("hot.").unwrap_or(&key).to_string();
            (name.starts_with("HOT_")
                && key
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-'))
            .then_some((key, name))
        };
        let mut checked = 0;
        let mut stack = vec![docs];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().filter_map(Result::ok) {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("md") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                for (key, name) in text.lines().filter_map(row) {
                    // A key with a default is present whatever the variable
                    // sets, so compare the mapping before applying it.
                    let mapped = env_var_to_conf_key_in(&create_default_conf(), &name);
                    assert_eq!(
                        mapped,
                        key,
                        "{} documents {name} for {key}, but it sets {mapped}",
                        path.display()
                    );
                    let conf = apply_env_bindings(
                        create_default_conf(),
                        [(name.clone(), "1".to_string())].into(),
                    )
                    .unwrap();
                    assert!(
                        conf.get(&key).is_some(),
                        "{} documents {name} for {key}, but Hot ignores it",
                        path.display()
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked >= 10, "found only {checked} documented variables");
    }

    #[test]
    fn broken_file_settings_fail_closed_only_for_settings_hot_reads() {
        let missing = "/nonexistent/hot-secret".to_string();
        let unrelated = apply_env_bindings(
            create_default_conf(),
            [("HOT_PUBLIC_REF_FILE".to_string(), missing.clone())].into(),
        );
        assert!(unrelated.is_ok());
        let known = apply_env_bindings(
            create_default_conf(),
            [("HOT_DB_URI_FILE".to_string(), missing.clone())].into(),
        );
        assert!(known.unwrap_err().contains("HOT_DB_URI_FILE"));
        let direct = apply_env_bindings(
            create_default_conf(),
            [("HOT_ENCRYPTION_KEY_FILE".to_string(), missing.clone())].into(),
        );
        assert!(direct.is_err());
        // Settings with no default: a broken proxy, SMTP password, sender, or
        // CA file must not leave Hot running without them.
        for name in [
            "HOT_NETWORK_EGRESS_PROXY_FILE",
            "HOT_EMAIL_SMTP_PASSWORD_FILE",
            "HOT_EMAIL_FROM_FILE",
            "HOT_EMAIL_FROM_NAME_FILE",
            "HOT_EMAIL_ALERTS_FROM_FILE",
            "HOT_EMAIL_ALERTS_FROM_NAME_FILE",
            "HOT_EMAIL_ALERTS_PROVIDER_FILE",
            "HOT_EMAIL_APP_URL_FILE",
            "HOT_EMAIL_WEB_URL_FILE",
            "HOT_EMAIL_DOCS_URL_FILE",
            "HOT_EMAIL_LOGO_URL_FILE",
            "HOT_EMAIL_SMTP_CA_CERT_FILE",
            "HOT_REDIS_CA_CERT_FILE",
        ] {
            let undefaulted = apply_env_bindings(
                create_default_conf(),
                [(name.to_string(), missing.clone())].into(),
            );
            assert!(undefaulted.unwrap_err().contains(name), "{name}");
        }
    }

    /// `hot db move-storage` reads this variable, and its file is a list of ids
    /// that adds to `HOT_MOVE_STORAGE_SKIP`, not that setting's value. So nothing
    /// here warns, fails, or copies the list into configuration.
    #[test]
    fn the_move_skip_file_is_not_the_file_form_of_the_skip_setting() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "id-from-the-file\n").unwrap();
        let empty = tempfile::NamedTempFile::new().unwrap();
        let path = |file: &tempfile::NamedTempFile| file.path().to_string_lossy().into_owned();

        let conf = apply_env_bindings(
            create_default_conf(),
            [
                (
                    "HOT_MOVE_STORAGE_SKIP".to_string(),
                    "id-from-the-variable".to_string(),
                ),
                ("HOT_MOVE_STORAGE_SKIP_FILE".to_string(), path(&file)),
            ]
            .into(),
        )
        .unwrap();
        assert_eq!(conf.get_str("move.storage.skip"), "id-from-the-variable");
        assert_eq!(conf.get("_secret-files"), Some(Val::map_empty()));

        for variable in [
            path(&file),
            path(&empty),
            "/nonexistent/move-storage-skip".to_string(),
            String::new(),
        ] {
            let conf = apply_env_bindings(
                create_default_conf(),
                [("HOT_MOVE_STORAGE_SKIP_FILE".to_string(), variable.clone())].into(),
            )
            .unwrap_or_else(|error| panic!("{variable:?}: {error}"));
            assert_eq!(conf.get("move.storage.skip"), None, "{variable:?}");
            assert_eq!(
                conf.get("_secret-files"),
                Some(Val::map_empty()),
                "{variable:?}"
            );
        }
    }

    #[test]
    fn file_overlay_redacts_arbitrary_names_and_keeps_provenance() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "never-print-this\n").unwrap();
        let conf = apply_env_bindings(
            val!({"custom": {"value": "old"}}),
            [(
                "HOT_CUSTOM_VALUE_FILE".to_string(),
                file.path().to_string_lossy().into_owned(),
            )]
            .into(),
        )
        .unwrap();
        assert_eq!(conf.get_str("custom.value"), "never-print-this");
        let redacted = redact_sensitive_config(&conf);
        assert_eq!(redacted.get_str("custom.value"), "***");
        assert_eq!(
            redacted.get_str("_secret-files.custom.value"),
            file.path().to_string_lossy()
        );
        assert!(!redacted.to_string().contains("never-print-this"));
    }

    #[test]
    fn literal_configuration_reads_as_the_engine_does() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut checked = 0;
        for file in [
            "hot.hot",
            "hot.test.hot",
            "benchmarks/hot.hot",
            "benchmarks/startup/hot.hot",
            "hot/test/noisy-load/hot.hot",
            "hot/pkg/hot-ai/hot.test.hot",
            "hot/pkg/mcp/hot.test.hot",
        ] {
            let content = fs::read_to_string(root.join(file)).expect(file);
            let code = if content.contains("::hot::conf ns") {
                content
            } else {
                format!("::hot::conf ns\n\n{content}")
            };
            let Some(fast) = hot::lang::engine::literal_conf::literal_conf_value(&code) else {
                continue;
            };
            assert_eq!(Ok(fast), eval_conf(&code), "{file}");
            checked += 1;
        }
        assert!(checked > 0, "no configuration took the literal path");
    }

    #[test]
    fn test_redact_sensitive_config_masks_keys_and_uri_passwords() {
        let conf = val!({
            "remote": {
                "hot-dev": {
                    "url": "https://api.hot.dev",
                    "key": "hot_live_secret"
                }
            },
            "db": {
                "uri": "postgres://user:password@localhost/hot"
            },
            "redis": {
                "uri": "redis://:redis-password@localhost:6379",
                "auth": "redis-auth-secret"
            },
            "network": {
                "egress-proxy": "http://proxy-user:proxy-pass@proxy.internal:8080",
                "allow-hosts": ["api.example.com"]
            },
            "app": {
                "session-secret": "jwt-secret"
            }
        });

        let redacted = redact_sensitive_config(&conf);

        assert_eq!(redacted.get_str("remote.hot-dev.key"), "***");
        assert_eq!(redacted.get_str("app.session-secret"), "***");
        assert_eq!(redacted.get_str("redis.auth"), "***");

        let db_uri = redacted.get_str("db.uri");
        assert!(db_uri.contains("***"));
        assert!(!db_uri.contains("password"));

        let redis_uri = redacted.get_str("redis.uri");
        assert!(redis_uri.contains("***"));
        assert!(!redis_uri.contains("redis-password"));

        let egress_proxy = redacted.get_str("network.egress-proxy");
        assert!(egress_proxy.contains("***"));
        assert!(!egress_proxy.contains("proxy-pass"));
        assert!(egress_proxy.contains("proxy.internal:8080"));

        assert_eq!(
            redacted.get_str("remote.hot-dev.url"),
            "https://api.hot.dev"
        );
    }

    #[test]
    fn test_default_conf_sets_schedule_policy_defaults() {
        let conf = create_default_conf();

        assert_eq!(
            conf.get_int_or_default("schedule.min-interval-seconds", -999),
            1
        );
        assert_eq!(
            conf.get_int_or_default("schedule.min-delay-seconds", -999),
            0
        );
        assert_eq!(
            conf.get_int_or_default("schedule.max-active-per-org", -999),
            -1
        );
    }

    #[test]
    fn test_file_mode_defaults_to_direct_for_local_ad_hoc_runtime() {
        let conf = get_file_resolved_conf(val!({"mode": ""}), false, false);

        assert_eq!(conf.get_str("mode"), "direct");
    }

    #[test]
    fn test_file_mode_defaults_to_service_for_local_project_runtime() {
        let conf = get_file_resolved_conf(val!({"mode": ""}), true, false);

        assert_eq!(conf.get_str("mode"), "service");
    }

    #[test]
    fn test_file_mode_honors_explicit_direct_in_local_project_runtime() {
        let conf = get_file_resolved_conf(val!({"mode": "direct"}), true, false);

        assert_eq!(conf.get_str("mode"), "direct");
    }

    #[test]
    fn test_file_mode_forces_service_in_managed_runtime() {
        let conf = get_file_resolved_conf(val!({"mode": "direct"}), true, true);

        assert_eq!(conf.get_str("mode"), "service");
    }

    #[test]
    fn test_blob_mode_defaults_to_disabled_out_of_project() {
        let conf = get_blob_resolved_conf(val!({"mode": ""}), false, false);

        assert_eq!(conf.get_str("mode"), "disabled");
    }

    #[test]
    fn test_blob_mode_defaults_to_service_in_project() {
        let conf = get_blob_resolved_conf(val!({"mode": ""}), true, false);

        assert_eq!(conf.get_str("mode"), "service");
    }

    #[test]
    fn test_blob_mode_defaults_to_service_in_managed_runtime() {
        let conf = get_blob_resolved_conf(val!({"mode": ""}), false, true);

        assert_eq!(conf.get_str("mode"), "service");
    }

    #[test]
    fn test_blob_mode_honors_explicit_disabled_everywhere() {
        let local = get_blob_resolved_conf(val!({"mode": "disabled"}), true, false);
        let managed = get_blob_resolved_conf(val!({"mode": "disabled"}), true, true);

        assert_eq!(local.get_str("mode"), "disabled");
        assert_eq!(managed.get_str("mode"), "disabled");
    }

    #[test]
    fn test_scheduler_cli_options_override_config() {
        let conf = apply_configuration_options(
            create_default_conf(),
            &GlobalOptions::default(),
            None,
            None,
            None,
            None,
            Some(&SchedulerOptions {
                scheduler_backfill: Some(true),
                scheduler_sync_interval_seconds: Some(7),
                scheduler_retry_interval_seconds: Some(2),
                scheduler_at_interval_seconds: Some(3),
            }),
            None,
        );

        assert!(conf.get_bool_or_default("scheduler.backfill", false));
        assert_eq!(
            conf.get_int_or_default("scheduler.sync-interval-seconds", -1),
            7
        );
        assert_eq!(
            conf.get_int_or_default("scheduler.retry-interval-seconds", -1),
            2
        );
        assert_eq!(
            conf.get_int_or_default("scheduler.at-interval-seconds", -1),
            3
        );
    }

    #[test]
    fn test_deploy_auto_cli_flag_only_overrides_when_passed() {
        // A conf-file value must survive when the flag is not passed…
        let base = create_default_conf().set_bool("deploy.auto", Some(false), true);
        let unchanged = apply_configuration_options(
            base.clone(),
            &GlobalOptions::default(),
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert!(!unchanged.get_bool_or_default("deploy.auto", true));

        // …and an explicit flag must still win.
        let opts = GlobalOptions {
            deploy_auto: Some(true),
            ..GlobalOptions::default()
        };
        let overridden =
            apply_configuration_options(base, &opts, None, None, None, None, None, None);
        assert!(overridden.get_bool_or_default("deploy.auto", false));
    }

    #[test]
    fn test_reload_does_not_treat_default_db_uri_as_override() {
        // A base conf still carrying the default db.uri must not clobber the
        // uri loaded from the newly created hot.hot.
        let reloaded_from_hot_file = val!({
            "db": {
                "uri": "postgres://hot:hot@localhost/from-hot-hot",
            },
        });
        let base_conf = create_default_conf();

        let conf = preserve_runtime_overrides_after_init(reloaded_from_hot_file, &base_conf);

        assert_eq!(
            conf.get_str("db.uri"),
            "postgres://hot:hot@localhost/from-hot-hot"
        );
    }

    #[test]
    fn test_reload_preserves_runtime_queue_overrides() {
        let reloaded_from_hot_file = val!({
            "db": {
                "uri": "sqlite:./.hot/db/hot.sqlite.db",
            },
            "redis": {
                "uri": "redis://localhost:6379",
                "cluster": false,
            },
            "queue": {
                "type": "memory",
            },
            "file": {
                "mode": "service",
            },
            "serialization": {
                "type": "zstdjson",
            },
        });
        let original_with_cli_overrides = val!({
            "db": {
                "uri": "postgres://hot:hot@127.0.0.1:55432/hot",
            },
            "redis": {
                "uri": "redis://127.0.0.1:56379",
                "cluster": true,
            },
            "queue": {
                "type": "redis",
            },
            "file": {
                "mode": "direct",
            },
            "serialization": {
                "type": "json",
            },
        });

        let conf = preserve_runtime_overrides_after_init(
            reloaded_from_hot_file,
            &original_with_cli_overrides,
        );

        assert_eq!(
            conf.get_str("db.uri"),
            "postgres://hot:hot@127.0.0.1:55432/hot"
        );
        assert_eq!(conf.get_str("redis.uri"), "redis://127.0.0.1:56379");
        assert!(conf.get_bool_or_default("redis.cluster", false));
        assert_eq!(conf.get_str("queue.type"), "redis");
        assert_eq!(conf.get_str("file.mode"), "direct");
        assert_eq!(conf.get_str("blob.mode"), "service");
        assert_eq!(conf.get_str("serialization.type"), "json");
    }
}
