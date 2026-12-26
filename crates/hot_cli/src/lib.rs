mod build_info;
mod cli;
#[cfg(test)]
mod cli_docs;
mod command;
mod conf;
mod profile;
mod remote;
mod uninstall;
mod update;

use crate::cli::{
    AdminAction, CacheAction, Cli, Command, ConfAction, DbAction, KeyAction, find_help_command,
    print_top_level_help,
};
use crate::command::admin::{run_admin_bootstrap, run_admin_reset_password};
use crate::command::ai::run_ai;
use crate::command::api::run_api;
use crate::command::app::run_app;
use crate::command::build::run_build;
use crate::command::builds::run_builds;
use crate::command::check::{CheckFormat, CheckOptions, run_check_once, run_check_watch};
use crate::command::compile::run_compile;
use crate::command::conf::run_conf_generate;
use crate::command::context::run_context;
use crate::command::db::run_db;
use crate::command::deploy::{run_deploy, run_upload};
use crate::command::deps::run_deps;
use crate::command::dev::run_dev;
use crate::command::eval::run_eval;
use crate::command::extract::run_extract;
use crate::command::fmt::run_fmt;
use crate::command::init::run_init;
use crate::command::key::run_key_create;
use crate::command::project::{run_project_action, run_projects};
use crate::command::queue::run_queue;
use crate::command::repl::run_repl;
use crate::command::run::run_run;
use crate::command::scheduler::run_scheduler;
use crate::command::test::run_test;
use crate::command::webhooks::run_webhooks;
use crate::command::worker::{run_task_worker, run_worker};
use crate::conf::{
    ExtractedOptions, apply_command_specific_defaults, apply_configuration_options, apply_env_vars,
    create_default_conf, dependency_resources_for_command, extract_options_from_command,
    get_blob_resolved_conf, get_emitter_resolved_conf, get_file_resolved_conf,
    get_log_format_for_command, get_merged_src_paths, get_merged_test_paths, load_conf, load_ctx,
    load_dotenv_files, redact_sensitive_config, show_command_config,
};

// Log a structured OOM line to stderr before the inevitable abort. The
// custom GlobalAlloc only adds a null-check fast path on the alloc-failure
// branch, so the steady-state cost is effectively zero.
#[global_allocator]
static GLOBAL_ALLOC: hot::lang::runtime::oom_logger::LoggingAllocator =
    hot::lang::runtime::oom_logger::LoggingAllocator;

use clap::{CommandFactory, Parser as ClapParser};
use clap_complete::{generate, generate_to};

use hot::lang::cache::paths as cache_paths;
use hot::lang::emitter::EngineEventEmitter;
use hot::queue::QueueType;
use hot::val::Val;

use std::fs;
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use tracing::{error, info};

// Struct to hold all the context needed for running Hot code (excluding compiler)
pub struct RunContext {
    pub execution_context: hot::lang::event::ExecutionContext,
    pub emitter: Option<std::sync::Arc<dyn EngineEventEmitter>>,
    pub event_publisher: Option<std::sync::Arc<dyn hot::lang::event::EventPublisher>>,
}

/// Refuse to start a multi-process service when the queue backend is the
/// in-process `memory` queue. The memory queue is a single-process channel
/// (see `crates/hot/src/queue/mem.rs`) — running e.g. `hot worker` and
/// `hot scheduler` as separate processes against it silently produces a
/// split-brain where the scheduler enqueues into one process's heap and
/// the worker reads from a different, empty heap.
///
/// `hot dev` and integration-mode `hot test` legitimately use memory mode
/// because their services run in one process. Project-local multi-process
/// work should use the managed SQLite queue; distributed work should use Redis.
///
/// On violation: print an actionable message and exit with code 1 so
/// orchestrators (systemd, k8s, supervisord, foreman) treat it as a
/// configuration failure rather than a silent no-op.
fn enforce_persistent_queue_for_standalone_service(service_name: &str, conf: &Val) {
    let queue_type_str = conf.get_str_or_default("queue.type", "sqlite");
    let queue_type = QueueType::from_str(&queue_type_str).unwrap_or(QueueType::Memory);

    if matches!(queue_type, QueueType::Memory) {
        eprintln!(
            "error: `hot {service}` requires `queue.type = \"sqlite\"` or `\"redis\"` because\n\
             it is a separate process from other hot services (worker, scheduler,\n\
             api, app, task-worker). The `memory` queue is in-process only and\n\
             cannot be shared across processes — using it here would silently\n\
             drop messages between producers and consumers.\n\
             \n\
             To fix:\n\
               • Run it in the project directory (next to hot.hot), where the\n\
                 queue defaults to the project-local SQLite queue, OR\n\
               • Set `hot.queue.type \"sqlite\"` or `\"redis\"` in hot.hot, OR\n\
               • Pass `--queue.type=sqlite` (or redis) on the CLI\n\
             \n\
             SQLite queue files are managed automatically in `.hot/db/queue/`.\n\
             Redis additionally requires `hot.redis.uri` (or `HOT_REDIS_URI`).\n\
             \n\
             If you want a single-process dev setup with all services bundled,\n\
             use `hot dev` instead — it runs everything in one process.\n\
             Integration tests use an isolated in-process queue automatically.",
            service = service_name,
        );
        std::process::exit(1);
    }
}

/// `db move-storage --manifest -` keeps stdout for the manifest, and
/// `db migrate --status` for its JSON line, so logs can't share it. These
/// commands report failures on stderr themselves.
fn keep_stdout_for_command_output(conf: Val, command: &Option<Command>) -> Val {
    let output_on_stdout = match command {
        Some(Command::Db {
            action:
                DbAction::MoveStorage {
                    manifest: Some(manifest),
                    ..
                },
            ..
        }) => manifest == "-",
        Some(Command::Db {
            action: DbAction::Migrate { status },
            ..
        }) => *status,
        _ => false,
    };
    // Ask the logger: it reads an unknown target as stdout too.
    let logs_on_stdout = matches!(
        hot::log::get_log_target_from_conf(&conf),
        hot::log::LogTarget::Stdout
    );
    if !output_on_stdout || !logs_on_stdout {
        return conf;
    }
    let log_conf = conf.get("log").unwrap_or_else(Val::map_empty).set_str(
        "target",
        Some("none".to_string()),
        "",
    );
    conf.set("log", log_conf)
}

pub(crate) const PROJECT_QUEUE_SESSION_LOCK_PATH: &str = ".hot/run/queue-session.lock";

pub(crate) fn open_project_queue_session_lock(path: &Path) -> io::Result<fd_lock::RwLock<File>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    Ok(fd_lock::RwLock::new(file))
}

async fn run_standalone_service<F>(service_name: &str, conf: &Val, service: F)
where
    F: Future<Output = ()>,
{
    enforce_persistent_queue_for_standalone_service(service_name, conf);
    let queue_type = QueueType::from_str(&conf.get_str_or_default("queue.type", "sqlite"))
        .unwrap_or(QueueType::Memory);
    if queue_type != QueueType::Sqlite {
        service.await;
        return;
    }

    // Standalone SQLite services coexist under shared access. `hot dev`
    // requires exclusive access because its startup deliberately resets the
    // project queue session.
    let lock = match open_project_queue_session_lock(Path::new(PROJECT_QUEUE_SESSION_LOCK_PATH)) {
        Ok(lock) => lock,
        Err(error) => {
            eprintln!("error: failed to open the project queue-session lock: {error}");
            std::process::exit(1);
        }
    };
    let _guard = match lock.try_read() {
        Ok(guard) => guard,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            eprintln!(
                "error: cannot start `hot {service_name}` while `hot dev` owns this project's SQLite queue session"
            );
            std::process::exit(1);
        }
        Err(error) => {
            eprintln!("error: failed to acquire the project queue-session lock: {error}");
            std::process::exit(1);
        }
    };
    service.await;
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Env {
    Development,
    Production,
}

#[derive(Debug, Clone, Copy)]
pub struct ProductIdentity {
    pub display_name: &'static str,
}

impl Default for ProductIdentity {
    fn default() -> Self {
        Self {
            display_name: "hot",
        }
    }
}

pub trait DatabaseBootstrap: Send + Sync {
    fn bootstrap<'a>(
        &'a self,
        conf: &'a Val,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>;
}

#[derive(Debug, Default)]
pub struct NoopDatabaseBootstrap;

impl DatabaseBootstrap for NoopDatabaseBootstrap {
    fn bootstrap<'a>(
        &'a self,
        _conf: &'a Val,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Clone)]
pub struct CliProviders {
    pub identity: ProductIdentity,
    pub default_conf: Val,
    pub database_bootstrap: std::sync::Arc<dyn DatabaseBootstrap>,
}

impl Default for CliProviders {
    fn default() -> Self {
        Self {
            identity: ProductIdentity::default(),
            default_conf: Val::map_empty(),
            database_bootstrap: std::sync::Arc::new(NoopDatabaseBootstrap),
        }
    }
}

pub fn main() {
    main_with_providers(CliProviders::default());
}

pub fn main_with_identity(identity: ProductIdentity) {
    main_with_providers(CliProviders {
        identity,
        ..CliProviders::default()
    });
}

pub fn main_with_providers(providers: CliProviders) {
    // Install the global panic hook ASAP so any panic during startup is
    // captured into structured tracing instead of being lost to stderr.
    // See `hot::lang::user_code` for the full design.
    hot::lang::user_code::install_panic_hook();

    // Pick rustls's crypto backend before anything opens a TLS connection.
    // Hot links both aws-lc-rs and ring, so a client that builds its TLS
    // settings from the process default would otherwise panic, as PostgreSQL
    // does under sslmode=verify-ca with an sslrootcert (managed Cloud SQL).
    hot::redis::init_crypto_provider();

    // Build a custom Tokio runtime with 64 MB thread stacks and cgroup-aware
    // worker thread count so containers don't oversubscribe async workers.
    // The Hot VM is deeply recursive and overflows the default ~8 MB stack on
    // complex workloads. This applies to both async worker threads and the
    // blocking thread pool used by spawn_blocking (where VM execution runs).
    let worker_threads = hot::runtime_budget::effective_cpu_parallelism(false).max(1);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .thread_stack_size(64 * 1024 * 1024)
        .build()
        .expect("Failed to build Tokio runtime");

    // Rayon's global pool parses source files and loads the AST cache, both
    // of which recurse once or more per nesting level. Its default ~2 MB
    // stacks overflow on ~150 nested lambdas, below the deepest nesting the
    // parser accepts (256 levels); 16 MB covers that with room to spare.
    // Building fails only if the pool already exists, which keeps it.
    let _ = rayon::ThreadPoolBuilder::new()
        .stack_size(16 * 1024 * 1024)
        .build_global();

    runtime.block_on(async_main(providers));
}

/// Result of a failed migration or bootstrap step. Splits the primary error from any
/// user-facing hint (such as the Hot 1.x → Hot 2 recovery hint that
/// `translate_migrate_error` attaches), so the CLI can render the two parts cleanly
/// instead of stuffing a multi-line hint into a single tracing error line.
pub(crate) struct MigrationFailure {
    pub primary: String,
    pub hint: Option<String>,
}

impl MigrationFailure {
    fn from_message(msg: String) -> Self {
        // Convention: `translate_migrate_error` separates the primary error from its
        // recovery hint with a blank line. Anything else is a single-paragraph error.
        match msg.split_once("\n\n") {
            Some((primary, hint)) => Self {
                primary: primary.trim_end().to_string(),
                hint: Some(hint.trim().to_string()),
            },
            None => Self {
                primary: msg,
                hint: None,
            },
        }
    }
}

impl std::fmt::Display for MigrationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.hint {
            Some(hint) => write!(f, "{}\n\n{}", self.primary, hint),
            None => f.write_str(&self.primary),
        }
    }
}

pub(crate) async fn run_migrations_with_bootstrap(
    conf: &Val,
    providers: &CliProviders,
) -> Result<(), MigrationFailure> {
    hot::db::run_migrations(conf)
        .await
        .map_err(|e| MigrationFailure::from_message(e.to_string()))?;
    let bootstrap_conf = hot::db::bootstrap_conf(conf);
    hot::db::with_database_scope(
        hot::db::DatabaseScope::Bootstrap(hot::db::BootstrapOperation::Onboarding),
        providers.database_bootstrap.bootstrap(&bootstrap_conf),
    )
    .await
    .map_err(MigrationFailure::from_message)
}

/// Print a database migration failure to stderr in a layered way: the primary error
/// goes through tracing's `error!` (so it picks up timestamps/log formatting), and any
/// attached hint is printed as a separate, indented "hint:" block via `eprintln!` so
/// it does not collide with single-line log formatters.
pub(crate) fn report_migration_failure(prefix: &str, failure: &MigrationFailure) {
    tracing::error!("{}: {}", prefix, failure.primary);
    if let Some(hint) = &failure.hint {
        eprintln!();
        eprintln!("hint: {}", indent_continuation(hint, "      "));
        eprintln!();
    }
}

fn print_version(providers: &CliProviders) {
    let short_sha = build_info::git_sha_short();
    println!(
        "{} {} ({})",
        providers.identity.display_name,
        build_info::VERSION,
        short_sha
    );
}

fn indent_continuation(text: &str, continuation_indent: &str) -> String {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("");
    let mut out = String::from(first);
    for line in lines {
        out.push('\n');
        out.push_str(continuation_indent);
        out.push_str(line);
    }
    out
}

/// Set on the process `-d` spawns, so it runs in the foreground of its own
/// session instead of spawning another copy.
const DAEMON_CHILD_ENV: &str = "HOT_DAEMON_CHILD";

/// `hot check`/`hot watch` settings from their flags and the `check.*` conf.
fn check_options<'a>(
    conf: &'a Val,
    global: &'a crate::cli::GlobalOptions,
    format: Option<String>,
    raw: bool,
    deny_warnings: bool,
    allow_secret_shape: bool,
) -> Result<CheckOptions<'a>, String> {
    let format = format.or_else(|| {
        let f = conf.get_str("check.format");
        if f.is_empty() { None } else { Some(f) }
    });
    Ok(CheckOptions {
        format: CheckFormat::parse(format.as_deref())?,
        raw: raw || conf.get_bool("check.raw"),
        deny_warnings: deny_warnings || conf.get_bool_or_default("check.deny-warnings", false),
        allow_secret_shape,
        conf,
        global_options: global,
    })
}

/// The project a command watches, tests, runs, compiles, builds or deploys
/// from source, for the commands that use one. `hot compile <name>` names it
/// positionally. `hot dev` always uses the default project. `hot check`
/// reports an undefined project itself, as a diagnostic in either output
/// format.
fn command_project_name(
    command: &Option<Command>,
    global_options: &crate::cli::GlobalOptions,
    conf: &Val,
) -> Option<String> {
    let selected = || {
        global_options
            .project
            .clone()
            .unwrap_or_else(|| hot::project::get_default_project_name(conf))
    };
    match command {
        Some(Command::Dev { .. }) => Some(hot::project::get_default_project_name(conf)),
        Some(Command::Compile {
            project_name: Some(name),
            ..
        }) => Some(name.clone()),
        // Deploying an existing build names a remote project, which hot.hot
        // need not define.
        Some(Command::Deploy {
            build_id: Some(_), ..
        }) => None,
        Some(
            Command::Watch { .. }
            | Command::Test { .. }
            | Command::Run { .. }
            | Command::Eval { .. }
            | Command::Repl { .. }
            | Command::Build { .. }
            | Command::Compile { .. }
            | Command::Deploy { .. },
        ) => Some(selected()),
        // Code piped on stdin runs in the selected project.
        None if !std::io::IsTerminal::is_terminal(&std::io::stdin()) => Some(selected()),
        _ => None,
    }
}

/// `hot dev` serves the default project and has no `-p`: an error for a
/// `-p` that names another project, and the error for an undefined default.
fn dev_project_error(global_options: &crate::cli::GlobalOptions, conf: &Val) -> Option<String> {
    let default = hot::project::get_default_project_name(conf);
    if let Some(project) = &global_options.project
        && project != &default
    {
        return Some(format!(
            "hot dev serves the default project ('{default}') and does not take -p. \
             Set the default in hot.hot: hot.set.project \"{project}\""
        ));
    }
    hot::project::check_project_defined(conf, &default)
        .err()
        .map(|_| {
            let names = hot::project::get_project_names(conf);
            match names.first() {
                Some(example) => format!(
                    "hot dev serves the default project, '{default}', which hot.hot doesn't \
                     define. hot.hot defines: {}.\nSet the default in hot.hot: \
                     hot.set.project \"{example}\"",
                    names.join(", ")
                ),
                None => format!(
                    "hot dev serves the default project, '{default}', which hot.hot doesn't define."
                ),
            }
        })
}

async fn async_main(providers: CliProviders) {
    let cli = Cli::parse();

    // Handle shell completions generation early and exit
    if let Some(Command::Completions { shell, out_dir }) = &cli.command {
        let mut cmd = Cli::command();
        let bin_name = "hot";
        match out_dir {
            Some(dir) => {
                let _ = generate_to(*shell, &mut cmd, bin_name, dir);
            }
            None => {
                generate(*shell, &mut cmd, bin_name, &mut std::io::stdout());
            }
        }
        return;
    }

    // Handle version command / -V / --version early (before conf processing)
    if cli.version || matches!(&cli.command, Some(Command::Version)) {
        print_version(&providers);
        return;
    }

    // Handle help command early (before conf processing)
    if let Some(Command::Help { command }) = &cli.command {
        let mut cmd = Cli::command();
        if command.is_empty() {
            print_top_level_help(&mut cmd);
            return;
        }
        match find_help_command(&cmd, command) {
            Ok(sub) => {
                let mut help_cmd = sub.clone();
                help_cmd.print_help().unwrap();
                println!();
            }
            Err(unknown) => {
                eprintln!("error: Unknown command '{}'\n", unknown);
                print_top_level_help(&mut cmd);
                std::process::exit(1);
            }
        }
        return;
    }

    // `hot fmt` only reads and writes source files, so it runs before
    // hot.hot is evaluated: a project whose configuration fails to load can
    // still be formatted.
    if let Some(Command::Fmt {
        global,
        paths,
        check,
    }) = &cli.command
    {
        let exit_code = run_fmt(global, paths, *check);
        if exit_code != 0 {
            std::process::exit(exit_code);
        }
        return;
    }

    // Handle uninstall command early (before conf processing)
    if let Some(Command::Uninstall { yes, dry_run }) = &cli.command {
        if let Err(e) = uninstall::run_uninstall(*yes, *dry_run) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }

    // Handle update command early (before conf processing)
    if let Some(Command::Update { force, version }) = &cli.command {
        let force = *force;
        let target_version = version.as_deref();
        // Read before installing: on Linux the path of a replaced
        // executable reads back with " (deleted)" appended.
        let binary_before_update = std::env::current_exe().ok();
        let binary_before_update = binary_before_update.as_deref();
        match update::check_for_updates(target_version).await {
            update::UpdateCheckResult::TargetVersion {
                current_version,
                target_version: resolved_version,
                platform,
            } => {
                println!("Installing requested Hot version...");
                println!();
                println!("  Current version: {}", current_version);
                println!("  Target version:  {}", resolved_version);
                println!();
                println!("  Platform: {}", platform.description());
                println!("  Package:  {}", platform.package_name);
                println!();

                match update::run_installer(&platform, Some(&resolved_version)).await {
                    Ok(()) => {
                        println!();
                        println!("Hot updated successfully to version {}!", resolved_version);
                        update::refresh_global_ai_skills(binary_before_update, &resolved_version);
                    }
                    Err(e) => {
                        eprintln!("Installation failed: {}", e);
                        eprintln!();
                        update::print_install_failure_help(
                            &platform,
                            Some(&resolved_version),
                            None,
                        );
                        std::process::exit(1);
                    }
                }
            }
            update::UpdateCheckResult::UpdateAvailable {
                current_version,
                latest_version,
                platform,
            } => {
                println!("Update available!");
                println!();
                println!("  Current version: {}", current_version);
                println!("  Latest version:  {}", latest_version);
                println!();
                println!("  Platform: {}", platform.description());
                println!("  Package:  {}", platform.package_name);
                println!();

                if update::is_major_upgrade(&current_version, &latest_version)
                    && !update::confirm_major_upgrade(&latest_version)
                {
                    return;
                }

                match update::run_installer(&platform, None).await {
                    Ok(()) => {
                        println!();
                        println!("Hot updated successfully to version {}!", latest_version);
                        update::refresh_global_ai_skills(binary_before_update, &latest_version);
                    }
                    Err(e) => {
                        eprintln!("Installation failed: {}", e);
                        eprintln!();
                        update::print_install_failure_help(
                            &platform,
                            None,
                            Some("brew upgrade hot"),
                        );
                        std::process::exit(1);
                    }
                }
            }
            update::UpdateCheckResult::UpToDate {
                current_version,
                platform,
            } => {
                if force {
                    println!(
                        "Re-installing current version {} (--force)",
                        current_version
                    );
                    println!();
                    println!("  Platform: {}", platform.description());
                    println!("  Package:  {}", platform.package_name);
                    println!();

                    match update::run_installer(&platform, target_version).await {
                        Ok(()) => {
                            println!();
                            println!(
                                "Hot re-installed successfully (version {})!",
                                current_version
                            );
                            update::refresh_global_ai_skills(
                                binary_before_update,
                                target_version.unwrap_or(&current_version),
                            );
                        }
                        Err(e) => {
                            eprintln!("Installation failed: {}", e);
                            eprintln!();
                            update::print_install_failure_help(
                                &platform,
                                target_version,
                                target_version.is_none().then_some("brew reinstall hot"),
                            );
                            std::process::exit(1);
                        }
                    }
                } else {
                    println!("You're up to date! (version {})", current_version);
                }
            }
            update::UpdateCheckResult::UnsupportedPlatform { os, arch } => {
                eprintln!(
                    "Unable to determine download package for your platform: {} {}",
                    os, arch
                );
                eprintln!();
                eprintln!("Visit https://hot.dev/download for manual installation options.");
                std::process::exit(1);
            }
            update::UpdateCheckResult::Disabled => {
                println!("Update checks are disabled for this installation.");
            }
            update::UpdateCheckResult::CheckFailed { error } => {
                eprintln!("Failed to check for updates: {}", error);
                std::process::exit(1);
            }
        }
        return;
    }

    // 0. Load .env files FIRST (before any env var processing)
    // This populates the process environment so apply_env_vars picks them up
    load_dotenv_files();

    // 1. Start with default configuration
    let mut conf = create_default_conf();
    conf = conf.merge(&providers.default_conf);

    // 2. Apply environment variables (includes vars from .env files)
    conf = apply_env_vars(conf);

    // 3. Apply conf file values (if provided) and command line arguments (highest priority)
    let (
        mut global_options,
        server_options,
        network_options,
        queue_options,
        worker_options,
        scheduler_options,
        test_options,
        show_conf_options,
    ): ExtractedOptions = if let Some(ref command) = cli.command {
        extract_options_from_command(command)
    } else {
        // When no command is provided, use the global options from the CLI
        (cli.global.clone(), None, None, None, None, None, None, None)
    };

    // Always prioritize the main CLI's global options over subcommand global options
    // This ensures that top-level flags like --db-uri work correctly
    if cli.global.db_uri.is_some() {
        global_options.db_uri = cli.global.db_uri.clone();
    }
    if cli.global.db_migration_uri.is_some() {
        global_options.db_migration_uri = cli.global.db_migration_uri.clone();
    }
    if cli.global.profile.is_some() {
        global_options.profile = cli.global.profile.clone();
    }

    // Check for hot.hot in current directory and merge with CLI options
    let mut all_conf_files = Vec::new();
    let in_project = Path::new("hot.hot").exists();

    // Determine if this is a runtime command (run/eval/repl) that should enable queue/emitter
    // Determine if this is a runtime command that should enable queue/emitter
    // - run/eval/repl: direct code execution
    // - dev: development server that runs code
    // - test: test execution
    // - worker: executes Hot code in response to events
    let is_runtime_command = matches!(
        &cli.command,
        Some(Command::Run { .. })
            | Some(Command::Eval { .. })
            | Some(Command::Repl { .. })
            | Some(Command::Dev { .. })
            | Some(Command::Test { .. })
            | Some(Command::Worker { .. })
            | Some(Command::TaskWorker { .. })
    );
    // Only enable queue/emitter defaults for runtime commands in a project
    let in_project_runtime = in_project && is_runtime_command;
    // Standalone servers that enqueue work for the project's workers share
    // their queue default.
    let in_project_queue_user = in_project_runtime
        || (in_project
            && matches!(
                &cli.command,
                Some(Command::Api { .. })
                    | Some(Command::App { .. })
                    | Some(Command::Scheduler { .. })
            ));
    let managed_runtime = !hot::env::is_local_dev();

    // First, check if hot.hot exists in current directory
    if in_project {
        all_conf_files.push("hot.hot".to_string());
    }

    // Then add any CLI-provided conf files
    all_conf_files.extend(global_options.conf_files.iter().cloned());

    // Load configurations if any exist
    if !all_conf_files.is_empty() {
        tracing::debug!("Loading configuration from files: {:?}", all_conf_files);

        // Get merged src paths: default from config + CLI overrides
        let merged_src_paths = get_merged_src_paths(
            &conf,
            global_options.project.as_deref(),
            &global_options.src_paths,
        );

        match load_conf(&all_conf_files, &merged_src_paths) {
            Ok(hot_config) => {
                tracing::debug!("Successfully loaded configuration files");
                // The hot.hot file creates the configuration structure directly
                // Merge it with the default configuration
                conf = conf.merge(&hot_config);

                // Configuration programs materialize resolved defaults as well
                // as explicitly authored values. Reapply HOT_* overrides after
                // loading so those generated defaults cannot erase an operator
                // override such as HOT_JIT_THRESHOLD. CLI flags are still
                // applied last and remain the highest-precedence source.
                conf = apply_env_vars(conf);

                // Check minimum Hot version requirement from hot.min-version
                if let Some(min_version_val) = conf.get("min-version")
                    && let hot::val::Val::Str(min_version) = min_version_val
                {
                    if let Err(e) = hot::build_info::check_min_version(&min_version) {
                        eprintln!("Version requirement not met: {}", e);
                        eprintln!(
                            "This project requires Hot {} or later.",
                            min_version.as_ref()
                        );
                        std::process::exit(1);
                    }
                    tracing::debug!("Project hot.min-version {} satisfied", min_version.as_ref());
                }
            }
            // The language server loads the project itself and reports a
            // configuration error as a diagnostic on hot.hot, so it must
            // start even when the configuration doesn't load.
            Err(e) if matches!(cli.command, Some(Command::Lsp { .. })) => {
                tracing::warn!("Configuration error (starting the LSP anyway): {}", e);
            }
            Err(e) => {
                // Display the full error message
                eprintln!("Configuration error: {}", e);
                std::process::exit(1);
            }
        }
    } else {
        tracing::debug!("No configuration files found, using default configuration");
    }

    // 3.5. Apply command-specific default overrides (after config files, before CLI args)
    conf = apply_command_specific_defaults(conf, &cli.command);

    // 4. Apply command line arguments (highest priority)
    conf = apply_configuration_options(
        conf,
        &global_options,
        server_options.as_ref(),
        network_options.as_ref(),
        queue_options.as_ref(),
        worker_options.as_ref(),
        scheduler_options.as_ref(),
        test_options.as_ref(),
    );

    // Resolved defaults contain a local profile even for a standalone eval.
    // Preserve source provenance here: explicit scope must never become an
    // ad-hoc fallback after a database/authorization failure.
    let scope_env = std::env::vars_os()
        .any(|(key, _)| conf::environment_configures_scope(&key.to_string_lossy()));
    let ad_hoc = conf::implicit_local_scope_allowed(
        all_conf_files.is_empty(),
        &global_options,
        &providers.default_conf,
        scope_env,
    );
    conf = conf.set_bool("__host.ad-hoc-default-db", Some(ad_hoc), false);

    // 5. Resolve project configuration now that user configuration is loaded
    // This allows the project system to decide whether to create default projects
    let project_conf = hot::project::get_resolved_conf(conf.clone());

    // Merge project defaults into the existing default configuration
    let mut existing_default = conf.get("set").unwrap_or_else(Val::map_empty);
    let project_default = project_conf.get("set").unwrap_or_else(Val::map_empty);
    existing_default = existing_default.merge(&project_default);

    // Update the configuration with project data
    conf = conf.set("set", existing_default);
    conf = conf.set(
        "project",
        project_conf.get("project").unwrap_or_else(Val::map_empty),
    );

    // Propagate `--no-gitignore` to every discovery site (engine source
    // walks, bundler, formatter, LSP, docs, …) by setting it process-
    // globally. We do this *before* the resource-registry / codegen pass
    // below (which honors it directly) and before the rest of the
    // discovery-driven config resolution.
    hot::discovery::set_no_gitignore_global(global_options.no_gitignore);

    // Apply analyzer defaults (check/watch) and lsp defaults for runtime usage
    conf = hot::check::get_resolved_conf(conf);
    conf = hot::lsp::get_resolved_conf(conf);

    // Apply emitter defaults AFTER configuration files are loaded
    // This ensures the filter configuration is applied even if hot.hot doesn't specify it
    // For run/eval/repl in a project: type defaults to "db" (enables run tracking)
    //
    // Note: create_default_conf() doesn't set emitter.type, so the type here is only set if
    // the user explicitly provided it (via hot.hot or CLI). get_emitter_resolved_conf will
    // use the context-based default (db for in-project, none otherwise) if type is not set.
    let emitter_conf_from_user = conf.get("emitter").unwrap_or_else(Val::map_empty);
    let resolved_emitter_conf =
        get_emitter_resolved_conf(emitter_conf_from_user, in_project_runtime);
    conf = conf.set("emitter", resolved_emitter_conf);

    // Apply queue defaults AFTER configuration files are loaded
    // For run/eval/repl in a project: type defaults to managed SQLite (enables
    // durable send() across sibling local processes).
    //
    // Note: Similar to emitter, create_default_conf() doesn't set queue.type, so the type
    // is only set if user explicitly provided it. get_resolved_conf will use context-based
    // default (sqlite for in-project, none otherwise) if type is not set.
    let queue_conf_from_user = conf.get("queue").unwrap_or_else(Val::map_empty);
    let resolved_queue_conf =
        hot::queue::get_resolved_conf(queue_conf_from_user, in_project_queue_user);
    conf = conf.set("queue", resolved_queue_conf);

    // Apply file storage defaults AFTER configuration files are loaded.
    // - Local ad hoc CLI defaults to direct filesystem access for convenience.
    // - Local project runtimes default to service storage so hot:// paths and
    //   hotbox file handoff use the same DB-backed file records.
    // - Managed/cloud runtimes always use service storage to preserve filesystem
    //   isolation, even if user config attempted to opt into direct mode.
    let file_conf_from_user = conf.get("file").unwrap_or_else(Val::map_empty);
    let resolved_file_conf =
        get_file_resolved_conf(file_conf_from_user, in_project_runtime, managed_runtime);
    conf = conf.set("file", resolved_file_conf);

    // Apply blob storage defaults AFTER configuration files are loaded.
    // Resolves off plain `in_project` (not `in_project_runtime`) because
    // read-side servers like `hot api`/`hot app` are not runtime commands but
    // must still rehydrate BlobRefs when the project's workers spill them.
    // - In-project and managed runtimes default to "service".
    // - Ad hoc out-of-project runs default to "disabled" (no project DB).
    let blob_conf_from_user = conf.get("blob").unwrap_or_else(Val::map_empty);
    let resolved_blob_conf =
        get_blob_resolved_conf(blob_conf_from_user, in_project, managed_runtime);
    conf = conf.set("blob", resolved_blob_conf);

    // 6. Load context variables from hot/ctx.hot file(s)
    // This happens after conf loading so hot/ctx.hot can use conf settings if needed
    let mut all_ctx_files = Vec::new();

    // First, check if hot/ctx.hot exists in hot directory
    if Path::new("hot/ctx.hot").exists() {
        all_ctx_files.push("hot/ctx.hot".to_string());
    }

    // Then add any CLI-provided ctx files
    all_ctx_files.extend(global_options.ctx_files.iter().cloned());

    // Load context variables if any ctx files exist
    let context_storage: Option<ahash::AHashMap<String, hot::val::Val>> =
        if !all_ctx_files.is_empty() {
            tracing::debug!("Loading context from files: {:?}", all_ctx_files);
            match load_ctx(&all_ctx_files) {
                Ok(ctx_storage) => {
                    if !ctx_storage.is_empty() {
                        tracing::debug!("Loaded {} context variables", ctx_storage.len());
                        Some(ctx_storage)
                    } else {
                        tracing::debug!("Context file executed but no context variables were set");
                        None
                    }
                }
                Err(e) => {
                    eprintln!("Context loading error: {}", e);
                    std::process::exit(1);
                }
            }
        } else {
            None
        };

    // Note: Paths are now project-specific and handled through the project configuration system
    // Individual commands that need paths will call get_merged_*_paths() functions directly

    // If we're launching the LSP, default logging to none. The LSP uses stdio by
    // default, so stdout logging would corrupt the transport; explicit stdout/file
    // overrides are redirected to file for debuggability.
    let conf = if matches!(cli.command, Some(Command::Lsp { .. })) {
        let c = conf;
        let mut log_conf = c.get("log").unwrap_or_else(Val::map_empty);
        let requested_target = global_options.log_target.as_deref().map(str::to_lowercase);
        let target = match requested_target.as_deref() {
            Some("none") => "none",
            Some(_) => "file",
            None => "none",
        };
        if log_conf.get_str_or_default("target", "") != target {
            log_conf = log_conf.set_str("target", Some(target.to_string()), "");
        }
        c.set("log", log_conf)
    } else {
        conf
    };
    let conf = keep_stdout_for_command_output(conf, &cli.command);

    // For eval, run, and repl commands, default log level to "off" for cleaner output
    // unless the user explicitly set a log level via --log.level
    let conf = if matches!(
        cli.command,
        Some(Command::Eval { .. }) | Some(Command::Run { .. }) | Some(Command::Repl { .. })
    ) && global_options.log_level.is_none()
    {
        let mut log_conf = conf.get("log").unwrap_or_else(Val::map_empty);
        log_conf = log_conf.set_str("level", Some("off".to_string()), "off");
        conf.set("log", log_conf)
    } else {
        conf
    };

    // Setup logging with the configured level/target and command-appropriate format
    let log_format = get_log_format_for_command(&cli.command);
    hot::log::setup_tracing(&conf, log_format).unwrap();

    // Install the resource registry so that ::hot::resource/* bindings can
    // load resources declared via hot.project.<x>.resources.paths and any
    // --resource.path CLI flags, and run the skill-stub codegen against
    // any `*.skill.md` resources before the rest of the CLI proceeds to
    // compile/check/run the project. Done after `setup_tracing` so the
    // info/warn lines are visible; run before the daemon fork so the
    // daemon process inherits the same generated stubs (and re-runs the
    // same idempotent codegen anyway).
    {
        let resolved_project_name = global_options
            .project
            .clone()
            .unwrap_or_else(|| hot::project::get_default_project_name(&conf));
        let registry = hot::project::install_resource_registry(
            &conf,
            &resolved_project_name,
            &global_options.resource_paths,
            global_options.no_gitignore,
            dependency_resources_for_command(&cli.command),
        );
        if !registry.entries.is_empty() {
            tracing::debug!(
                "Loaded {} resources for project '{}'",
                registry.entries.len(),
                resolved_project_name
            );
        }

        let report = hot::skill_codegen::run_skill_codegen_from_conf(
            &conf,
            &resolved_project_name,
            &global_options.resource_paths,
        );
        if report.any_changes() {
            tracing::info!("hot.codegen: {}", report.summary());
            for (path, err) in &report.errors {
                tracing::warn!("hot.codegen: skipping {} ({})", path.display(), err);
            }
        } else if !report.unchanged.is_empty() {
            tracing::debug!(
                "hot.codegen: {} skill stub(s) up to date",
                report.unchanged.len()
            );
        }
    }

    // Every Redis connection this process opens uses redis.auth and
    // redis.ca-cert.
    if let Err(error) = hot::redis::configure(&conf) {
        error!("Invalid Redis configuration: {error}");
        std::process::exit(1);
    }

    // Ensure daemon has a default before reading it
    let conf = if conf.get("daemon").is_none() {
        conf.set_bool("daemon", Some(false), false)
    } else {
        conf
    };

    // Check if we should show configuration and exit
    if let Some(show_conf) = &show_conf_options
        && show_conf.show_conf
    {
        show_command_config(&cli.command, &conf);
        return;
    }

    // A project that isn't defined has no source or test paths, so these
    // commands would watch, test or run no project files.
    if matches!(cli.command, Some(Command::Dev { .. })) {
        if let Some(e) = dev_project_error(&global_options, &conf) {
            eprintln!("{}", e);
            std::process::exit(1);
        }
    } else if let Some(project_name) = command_project_name(&cli.command, &global_options, &conf)
        && let Err(e) = hot::project::check_project_defined(&conf, &project_name)
    {
        eprintln!("{}", e);
        std::process::exit(1);
    }

    // When services need their configuration, call their get_resolved_conf with the full merged config
    // This allows each service to apply its defaults and use dotted paths to access values

    // Only the long-running services daemonize, and only with their `-d`
    // flag (which sets `daemon`). The spawned child is marked so it never
    // daemonizes again: it re-reads the same arguments and configuration.
    let is_service = matches!(
        cli.command,
        Some(
            Command::Dev { .. }
                | Command::Api { .. }
                | Command::App { .. }
                | Command::Worker { .. }
                | Command::TaskWorker { .. }
                | Command::Scheduler { .. }
        )
    );
    let daemon =
        is_service && conf.get_bool("daemon") && std::env::var_os(DAEMON_CHILD_ENV).is_none();

    // If daemon mode is enabled, fork to the background
    if daemon {
        // On Unix platforms, fork the process to run in the background
        #[cfg(unix)]
        {
            // Get the current executable path
            let exe = std::env::current_exe().expect("Failed to get executable path");
            let mut cmd = daemon_child_command(exe, std::env::args().collect());

            match cmd.spawn() {
                Ok(_) => {
                    println!("Started in daemon mode");
                    return;
                }
                Err(e) => {
                    error!("Failed to start daemon: {}", e);
                    return;
                }
            }
        }

        // On non-Unix platforms, just show a message that daemon mode isn't supported
        #[cfg(not(unix))]
        {
            error!("Daemon mode is only supported on Unix platforms");
        }
    }

    match cli.command {
        Some(Command::Dev { dev, .. }) => {
            // CLI --open flag takes precedence, otherwise use config dev.open
            let open_browser = dev.open || conf.get_bool("dev.open");
            run_dev(
                conf.clone(),
                context_storage.clone(),
                global_options.ctx_files.clone(),
                global_options.conf_files.clone(),
                open_browser,
                &providers,
            )
            .await
        }
        Some(Command::Api { .. }) => {
            run_standalone_service("api", &conf, run_api(Env::Production, conf.clone())).await
        }
        Some(Command::App { .. }) => {
            run_standalone_service("app", &conf, run_app(Env::Production, conf.clone(), None)).await
        }
        Some(Command::Worker { .. }) => {
            run_standalone_service(
                "worker",
                &conf,
                run_worker(Env::Production, conf.clone(), None),
            )
            .await
        }
        Some(Command::TaskWorker { .. }) => {
            run_standalone_service(
                "task-worker",
                &conf,
                run_task_worker(Env::Production, conf.clone()),
            )
            .await
        }
        Some(Command::Scheduler { .. }) => {
            run_standalone_service(
                "scheduler",
                &conf,
                run_scheduler(Env::Production, conf.clone(), None),
            )
            .await
        }
        Some(Command::Completions { .. }) => unreachable!(),
        Some(Command::Run {
            file, value_format, ..
        }) => {
            if let Err(e) = run_run(
                &file,
                &conf,
                &global_options,
                context_storage.clone(),
                value_format.as_deref(),
                &providers,
            )
            .await
            {
                eprintln!("Run failed: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Eval {
            code, value_format, ..
        }) => {
            if let Err(e) = run_eval(
                &code,
                &conf,
                &global_options,
                context_storage.clone(),
                value_format.as_deref(),
                &providers,
            )
            .await
            {
                eprintln!("Eval failed: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Repl { value_format, .. }) => {
            if let Err(e) = run_repl(
                &conf,
                &global_options,
                context_storage.clone(),
                value_format.as_deref(),
                &providers,
            )
            .await
            {
                eprintln!("REPL failed: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Test { test, pattern, .. }) => {
            // Use the capture setting with proper precedence:
            // CLI option > hot.test.capture > project.<name>.test.capture > default (true)
            let capture_output = test.capture.unwrap_or_else(|| {
                if let Some(hot::val::Val::Bool(capture)) = conf.get("test.capture") {
                    return capture;
                }
                let project_name = hot::project::get_default_project_name(&conf);
                hot::project::get_project_test_capture(&conf, &project_name)
            });

            match run_test(
                pattern.as_deref(),
                capture_output,
                &conf,
                &global_options,
                context_storage.clone(),
                test.integration,
                &providers,
            )
            .await
            {
                Ok(exit_code) => {
                    std::process::exit(exit_code);
                }
                Err(e) => {
                    eprintln!("Test failed: {}", e);
                    std::process::exit(1);
                }
            }
        }
        // Cache command removed - will be reimplemented with  bytecode caching
        Some(Command::Deps { action, .. }) => {
            let project_name = global_options
                .project
                .as_deref()
                .map(|s| s.to_string())
                .unwrap_or_else(|| hot::project::get_default_project_name(&conf));

            if let Err(e) = run_deps(&action, &conf, &project_name).await {
                eprintln!("Deps command failed: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Conf { action, .. }) => {
            match action {
                Some(ConfAction::Generate { template, output }) => {
                    if let Err(e) = run_conf_generate(&template, &output, &conf) {
                        eprintln!("Config generate failed: {}", e);
                        std::process::exit(1);
                    }
                }
                None => {
                    // Default: show resolved configuration
                    // Reconstruct display configuration to preserve top-sorted + alpha-sorted sections
                    let mut display_conf = Val::map_empty();

                    // Top-sorted sections
                    display_conf =
                        display_conf.set("set", conf.get("set").unwrap_or_else(Val::map_empty));
                    display_conf = display_conf.set(
                        "profile",
                        conf.get("profile").unwrap_or_else(Val::map_empty),
                    );
                    display_conf = display_conf.set(
                        "project",
                        conf.get("project").unwrap_or_else(Val::map_empty),
                    );

                    // Keep db, log, redis next (as seen in current output)
                    display_conf =
                        display_conf.set("db", conf.get("db").unwrap_or_else(Val::map_empty));
                    display_conf =
                        display_conf.set("log", conf.get("log").unwrap_or_else(Val::map_empty));
                    display_conf =
                        display_conf.set("redis", conf.get("redis").unwrap_or_else(Val::map_empty));

                    // Alpha-sorted service/config sections
                    let alpha_keys = [
                        "api",
                        "app",
                        "billing",
                        "blob",
                        "box",
                        "build",
                        "cache",
                        "check",
                        "dev",
                        "domain",
                        "email",
                        "emitter",
                        "engine",
                        "file",
                        "jit",
                        "lsp",
                        "product",
                        "queue",
                        "remote",
                        "schedule",
                        "scheduler",
                        "serialization",
                        "task",
                        "test",
                        "value",
                        "watch",
                        "worker",
                    ];

                    // Defaults for analyzer if not present
                    let analyzer_defaults = hot::check::get_resolved_conf(Val::map_empty());

                    for key in alpha_keys.iter() {
                        let val = if let Some(v) = conf.get(key) {
                            v
                        } else if *key == "check" || *key == "watch" {
                            analyzer_defaults.get(key).unwrap_or_else(Val::map_empty)
                        } else {
                            Val::map_empty()
                        };
                        display_conf = display_conf.set(key, val);
                    }

                    // Other scalar flags that appear after services
                    // Preserve existing values
                    if let Some(v) = conf.get("daemon") {
                        display_conf = display_conf.set("daemon", v);
                    }
                    if let Some(v) = conf.get("deploy") {
                        display_conf = display_conf.set("deploy", v);
                    }

                    // Redact secrets (remote keys, session secrets, URI
                    // passwords, values from <NAME>_FILE) just like
                    // --show-conf does.
                    let display_conf = redact_sensitive_config(&display_conf.set(
                        "_secret-files",
                        conf.get("_secret-files").unwrap_or_else(Val::map_empty),
                    ));

                    println!(
                        "::hot::conf ns\n\n// Hot Configuration\n{}\n",
                        display_conf.to_dot_separated_with_section_breaks("hot.")
                    );
                }
            }
        }
        Some(Command::Db { action, .. }) => {
            let result = match action {
                DbAction::Redeploy {
                    dry_run,
                    notify,
                    org,
                } => command::db::run_db_redeploy(&conf, dry_run, notify, org).await,
                DbAction::MoveStorage {
                    role,
                    to,
                    path,
                    bucket,
                    prefix,
                    region,
                    dry_run,
                    manifest,
                    skip_file,
                } => {
                    let target = command::db::MoveStorageTarget {
                        to,
                        path,
                        bucket,
                        prefix,
                        region,
                    };
                    command::db::run_db_move_storage_with_skip_file(
                        &conf, &role, target, dry_run, manifest, skip_file,
                    )
                    .await
                }
                action => {
                    let db_cmd = match action {
                        DbAction::Status => "status",
                        DbAction::Migrate { status: false } => "migrate",
                        DbAction::Migrate { status: true } => "migrate-status",
                        DbAction::ProvisionStoreIndexes => "provision-store-indexes",
                        DbAction::PortV1ToV2 => "port-v1-to-v2",
                        DbAction::Redeploy { .. } | DbAction::MoveStorage { .. } => {
                            unreachable!("handled above")
                        }
                    };
                    run_db(db_cmd, &conf, &providers).await
                }
            };
            if let Err(e) = result {
                eprintln!("Database command failed: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Admin { action, .. }) => {
            let result = match action {
                AdminAction::Bootstrap {
                    email,
                    name,
                    password_file,
                } => run_admin_bootstrap(&email, name.as_deref(), &password_file, &conf).await,
                AdminAction::ResetPassword {
                    email,
                    password_file,
                } => run_admin_reset_password(&email, &password_file, &conf).await,
            };
            if let Err(e) = result {
                error!("Admin command failed: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Key { action, .. }) => match action {
            KeyAction::Create { description } => {
                if let Err(e) = run_key_create(&description, &conf, &providers).await {
                    // stderr, so `KEY=$(hot key create)` never captures an error.
                    eprintln!("Key command failed: {}", e);
                    std::process::exit(1);
                }
            }
        },
        Some(Command::Cache { action, .. }) => {
            // Get the cache directory (project-local .hot/ or system cache)
            let cache_base = cache_paths::get_cache_base_dir();
            let cache_root = cache_paths::get_cache_root_dir();
            let has_project = cache_paths::has_project_config();

            match action {
                CacheAction::Clear => {
                    // Clear every cache location Hot can read from, so a
                    // clear is a real clean slate. State (.hot/db) is never
                    // touched — only cache/ subtrees are removed.
                    let mut targets: Vec<PathBuf> = vec![cache_root.clone()];

                    // The system-level cache serves runs outside a project;
                    // include it even when a project cache resolved above.
                    let system_cache = cache_paths::get_system_cache_dir().join("cache");
                    if system_cache != cache_root {
                        targets.push(system_cache.clone());
                    }

                    // Legacy layouts stored package ASTs in a pkg-cache
                    // sibling; nothing writes it anymore, but stale entries
                    // there predate the current format.
                    targets.push(cache_paths::get_system_cache_dir().join("pkg-cache"));

                    // Nested projects: any directory under the CWD where hot
                    // ran gets its own .hot/cache; in a monorepo these hold
                    // stale entries the top-level clear used to miss.
                    collect_nested_hot_caches(Path::new("."), 0, &mut targets);

                    let mut cleared = 0usize;
                    for target in targets {
                        if !target.exists() {
                            continue;
                        }
                        match std::fs::remove_dir_all(&target) {
                            Ok(_) => {
                                println!("{} cleared", target.display());
                                cleared += 1;
                            }
                            Err(e) => {
                                error!("Failed to clear {}: {}", target.display(), e);
                            }
                        }
                    }
                    if cleared == 0 {
                        println!("No caches found to clear.");
                    }
                }
                CacheAction::Status => {
                    // Cache subdirectories under .hot/cache/
                    let cache_subdirs = [
                        ("bytecode", "Compiled bytecode"),
                        ("unit", "Unit AST"),
                        ("cdn", "CDN packages"),
                        ("git", "Git dependencies"),
                        ("docs", "Documentation"),
                        ("sqlite", "Migrated test database"),
                    ];
                    let mut total_size: u64 = 0;

                    // Show cache location
                    let location_type = if has_project { "Project" } else { "System" };
                    println!("{} Cache ({}):", location_type, cache_base.display());
                    println!("{:-<60}", "");
                    println!("{:20} {:>15} Description", "Directory", "Size");
                    println!("{:-<60}", "");

                    for (dir_name, description) in cache_subdirs {
                        let cache_path = match dir_name {
                            // One for the whole machine, in a project too.
                            "sqlite" => cache_paths::get_sqlite_template_cache_dir(),
                            _ => cache_root.join(dir_name),
                        };
                        if cache_path.exists() {
                            let size = dir_size(&cache_path);
                            total_size += size;
                            println!(
                                "{:20} {:>15} {}",
                                format!("cache/{}", dir_name),
                                format_size(size),
                                description
                            );
                        } else {
                            println!(
                                "{:20} {:>15} {}",
                                format!("cache/{}", dir_name),
                                "(empty)",
                                description
                            );
                        }
                    }

                    println!("{:-<60}", "");
                    println!("{:20} {:>15}", "Total", format_size(total_size));
                }
            }
        }
        Some(Command::Queue { action, .. }) => {
            if let Err(e) = run_queue(&action, &conf).await {
                eprintln!("Queue command failed: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Context {
            global,
            action,
            local,
            ..
        }) => {
            if let Err(e) = run_context(&action, &conf, &global, local).await {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Init { path, name, .. }) => {
            if let Err(e) = run_init(&conf, path.as_deref(), name.as_deref(), &providers).await {
                eprintln!("Init command failed: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Ai { action }) => {
            if let Err(e) = run_ai(&action) {
                eprintln!("AI command failed: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Build {
            build_dir,
            global,
            allow_secret_shape,
            ..
        }) => {
            // Use the project name as the bundle name
            let bundle_name = global
                .project
                .as_deref()
                .map(|s| s.to_string())
                .unwrap_or_else(|| hot::project::get_default_project_name(&conf));

            // Get paths using the merged path functions
            let cmd_src_paths =
                get_merged_src_paths(&conf, global.project.as_deref(), &global.src_paths);

            if let Err(e) = run_build(
                &bundle_name,
                &cmd_src_paths,
                build_dir.as_deref(),
                &conf,
                &global.resource_paths,
                global.no_gitignore,
                allow_secret_shape,
                &providers,
            )
            .await
            {
                eprintln!("Build command failed: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Builds {
            global,
            limit,
            offset,
            local,
            ..
        }) => {
            if let Err(e) = run_builds(global.project.as_deref(), limit, offset, &conf, local).await
            {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Projects {
            limit,
            offset,
            local,
            ..
        }) => {
            if let Err(e) = run_projects(limit, offset, &conf, local).await {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Webhooks { global, local, .. }) => {
            if let Err(e) = run_webhooks(global.project.as_deref(), &conf, local).await {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Project { action, local, .. }) => {
            if let Err(e) = run_project_action(&action, &conf, local).await {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Extract {
            build_path,
            extract_dir,
            build_dir,
            ..
        }) => {
            if let Err(e) = run_extract(&build_path, extract_dir.as_deref(), build_dir.as_deref()) {
                eprintln!("Extract command failed: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Compile {
            global,
            project_name,
            ..
        }) => {
            // One project for messages, paths and the live build: the
            // positional name, else -p, else the default project.
            if let (Some(positional), Some(flag)) = (&project_name, &global.project)
                && positional != flag
            {
                eprintln!(
                    "hot compile was given two projects: '{}' and -p '{}'",
                    positional, flag
                );
                std::process::exit(1);
            }
            let mut global = global;
            if let Some(name) = project_name {
                global.project = Some(name);
            }
            let project_name = global
                .project
                .clone()
                .unwrap_or_else(|| hot::project::get_default_project_name(&conf));

            // Get paths using the merged path functions
            let cmd_src_paths =
                get_merged_src_paths(&conf, global.project.as_deref(), &global.src_paths);
            let include_tests = global.with_tests.unwrap_or_else(|| {
                conf.get_bool("check.with-tests") || conf.get_bool("watch.with-tests")
            });
            let cmd_test_paths = if include_tests {
                get_merged_test_paths(&conf, global.project.as_deref(), &global.test_paths)
            } else {
                Vec::new()
            };

            if let Err(e) = run_compile(
                &project_name,
                &cmd_src_paths,
                &cmd_test_paths,
                &conf,
                &global,
                &providers,
            )
            .await
            {
                eprintln!("Compile command failed: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Check {
            global,
            format,
            raw,
            deny_warnings,
            allow_secret_shape,
            path,
            ..
        }) => {
            let options = match check_options(
                &conf,
                &global,
                format,
                raw,
                deny_warnings,
                allow_secret_shape,
            ) {
                Ok(options) => options,
                Err(e) => {
                    eprintln!("Check failed: {}", e);
                    std::process::exit(2);
                }
            };
            match run_check_once(&options, context_storage.as_ref(), path.as_deref()).await {
                Ok(exit_code) => std::process::exit(exit_code),
                Err(e) => {
                    eprintln!("Check failed: {}", e);
                    std::process::exit(2);
                }
            }
        }
        Some(Command::Watch {
            global,
            format,
            raw,
            deny_warnings,
            allow_secret_shape,
            watch_debounce_ms,
            ..
        }) => {
            let effective_debounce =
                watch_debounce_ms.unwrap_or_else(|| conf.get_int("watch.debounce") as u64);
            let result = match check_options(
                &conf,
                &global,
                format,
                raw,
                deny_warnings,
                allow_secret_shape,
            ) {
                Ok(options) => {
                    run_check_watch(&options, context_storage.as_ref(), effective_debounce).await
                }
                Err(e) => Err(e),
            };
            match result {
                Ok(exit_code) => std::process::exit(exit_code),
                Err(e) => {
                    eprintln!("Watch failed: {}", e);
                    std::process::exit(2);
                }
            }
        }

        Some(Command::Deploy {
            build_id,
            global,
            local,
            allow_secret_shape,
            strict,
            ..
        }) => {
            // A deploy that builds from source records the build locally first.
            if build_id.is_none()
                && let Err(e) =
                    crate::command::init::prepare_local_database(&conf, &providers).await
            {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
            if let Err(e) = run_deploy(
                build_id.as_deref(),
                &conf,
                &global,
                local,
                allow_secret_shape,
                strict,
            )
            .await
            {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Upload {
            build_id, global, ..
        }) => {
            if let Err(e) = run_upload(&build_id, &conf, &global).await {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
        }
        Some(Command::Fmt { .. }) => {
            // Handled early, before config processing
        }
        Some(Command::Lsp {
            transport, stdio, ..
        }) => {
            // If --stdio was passed, force stdio transport
            let t = if stdio {
                String::from("stdio")
            } else {
                transport.unwrap_or_else(|| conf.get_str("lsp.transport"))
            };
            match t.as_str() {
                "stdio" | "" => match hot_lsp::run_stdio().await {
                    // Exit at once: a blocking stdin read must not keep
                    // the process alive after the client said `exit`.
                    Ok(code) => std::process::exit(code),
                    Err(e) => {
                        eprintln!("LSP failed: {}", e);
                        std::process::exit(2);
                    }
                },
                other => {
                    eprintln!("Unsupported lsp.transport: {}", other);
                    std::process::exit(2);
                }
            }
        }
        Some(Command::Docs {
            packages,
            all,
            out_dir,
            ..
        }) => {
            let out_dir = out_dir.unwrap_or_else(|| "resources/pkg-docs".to_string());

            // Determine which packages to generate docs for
            let packages_to_generate: Vec<String> = if all {
                // Find all packages in hot/pkg directory
                let pkg_dir = PathBuf::from("./hot/pkg");
                if pkg_dir.exists() {
                    fs::read_dir(&pkg_dir)
                        .map(|entries| {
                            entries
                                .filter_map(|e| e.ok())
                                .filter(|e| e.path().is_dir())
                                .filter(|e| e.path().join("pkg.hot").exists())
                                .filter_map(|e| e.file_name().into_string().ok())
                                .collect()
                        })
                        .unwrap_or_else(|_| vec!["hot-std".to_string()])
                } else {
                    vec!["hot-std".to_string()]
                }
            } else if packages.is_empty() {
                // Default to hot-std if no packages specified
                vec!["hot-std".to_string()]
            } else {
                packages
            };

            let out_path = PathBuf::from(&out_dir);

            // Create output directory if it doesn't exist
            if let Err(e) = fs::create_dir_all(&out_path) {
                eprintln!("Failed to create output directory: {}", e);
                std::process::exit(1);
            }

            // Convert to &str slice for the context function (all packages being generated are served)
            let served_packages: Vec<&str> =
                packages_to_generate.iter().map(|s| s.as_str()).collect();

            // Generate docs in parallel using rayon
            use rayon::prelude::*;
            use std::sync::atomic::{AtomicUsize, Ordering};

            let success_count = AtomicUsize::new(0);
            let error_count = AtomicUsize::new(0);

            packages_to_generate.par_iter().for_each(|pkg_name| {
                info!("Generating versioned docs for {}", pkg_name);

                match hot::pkg::docs::generate_versioned_pkg_docs_with_context(
                    pkg_name,
                    &out_path,
                    &served_packages,
                ) {
                    Ok(version) => {
                        println!("✓ Generated docs for {}@{}", pkg_name, version);
                        success_count.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        error!("Failed to generate docs for {}: {}", pkg_name, e);
                        error_count.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });

            let success_count = success_count.load(Ordering::Relaxed);
            let error_count = error_count.load(Ordering::Relaxed);

            println!(
                "\nDocs generation complete: {} succeeded, {} failed",
                success_count, error_count
            );

            if error_count > 0 {
                std::process::exit(1);
            }
        }
        Some(Command::Version)
        | Some(Command::Update { .. })
        | Some(Command::Uninstall { .. })
        | Some(Command::Help { .. }) => {
            // Handled early, before config processing
        }
        None => {
            // No command provided - check if stdin is a terminal or has piped input
            use is_terminal::IsTerminal;
            use std::io::{self, Read};

            if io::stdin().is_terminal() {
                // Interactive mode - show help instead of hanging
                print_top_level_help(&mut Cli::command());
                return;
            }

            // Not a terminal (piped input) - read from stdin
            let mut stdin_input = String::new();
            if let Err(e) = io::stdin().read_to_string(&mut stdin_input) {
                eprintln!("Failed to read from stdin: {}", e);
                std::process::exit(1);
            }

            // Check if stdin is empty
            if stdin_input.trim().is_empty() {
                eprintln!("No input provided from stdin. Use 'hot help' for usage information.");
                std::process::exit(1);
            }

            if let Err(e) = run_eval(
                stdin_input.trim(),
                &conf,
                &global_options,
                context_storage.clone(),
                None, // No value_format override for stdin
                &providers,
            )
            .await
            {
                eprintln!("Eval failed: {}", e);
                std::process::exit(1);
            }
        }
    }
}

// fn find_hot_files(dir: &str) -> Result<Vec<std::path::PathBuf>, String> {
//     let mut files = Vec::new();
//     let path = std::path::Path::new(dir);
//
//     if !path.exists() {
//         return Ok(files); // Skip non-existent paths
//     }
//
//     visit_dir_for_hot_files(path, &mut files)?;
//     Ok(files)
// }
//
// fn visit_dir_for_hot_files(
//     dir: &std::path::Path,
//     files: &mut Vec<std::path::PathBuf>,
// ) -> Result<(), String> {
//     if dir.is_dir() {
//         let entries = std::fs::read_dir(dir)
//             .map_err(|e| format!("Failed to read directory {}: {}", dir.display(), e))?;
//
//         for entry in entries {
//             let entry = entry.map_err(|e| format!("Failed to read directory entry: {}", e))?;
//             let path = entry.path();
//
//             if path.is_dir() {
//                 // Skip hidden directories and common build/cache directories
//                 if let Some(name) = path.file_name().and_then(|n| n.to_str())
//                     && (name.starts_with('.') || name == "target" || name == "node_modules")
//                 {
//                     continue;
//                 }
//                 visit_dir_for_hot_files(&path, files)?;
//             } else if path.extension().and_then(|e| e.to_str()) == Some("hot") {
//                 files.push(path);
//             }
//         }
//     } else if dir.extension().and_then(|e| e.to_str()) == Some("hot") {
//         files.push(dir.to_path_buf());
//     }
//     Ok(())
// }

/// Collect `.hot/cache` directories nested under `dir`. Any directory hot
/// ran in becomes its own project with its own cache; `hot cache clear`
/// removes those too so a monorepo clear is complete. Only the `cache`
/// subtree of each `.hot` is targeted — project state like `.hot/db`
/// stays. Build/dependency trees are skipped, and depth is bounded to keep
/// the walk cheap.
fn collect_nested_hot_caches(dir: &Path, depth: usize, targets: &mut Vec<PathBuf>) {
    const MAX_DEPTH: usize = 12;
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() || path.is_symlink() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name == ".hot" {
            let cache = path.join("cache");
            if cache.exists() {
                targets.push(cache);
            }
            continue;
        }
        if name == ".git" || name == "target" || name == "node_modules" {
            continue;
        }
        collect_nested_hot_caches(&path, depth + 1, targets);
    }
}

/// Calculate the total size of a directory recursively without following symlinks
fn dir_size(path: &std::path::Path) -> u64 {
    let mut size = 0;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                size += dir_size(&entry.path());
            } else if let Ok(metadata) = entry.metadata() {
                size += metadata.len();
            }
        }
    }
    size
}

/// Format a byte size in human-readable format
fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}

/// The background process `--daemon` starts: the same arguments without the
/// daemon flag, and `HOT_DAEMON_CHILD=1` so that neither an inherited
/// `HOT_DAEMON=true` nor a configuration file makes it start another.
#[cfg(unix)]
fn daemon_child_command(exe: std::path::PathBuf, mut args: Vec<String>) -> std::process::Command {
    if let Some(pos) = args.iter().position(|arg| arg == "--daemon" || arg == "-d") {
        args.remove(pos);
    }
    args.remove(0); // Remove the program name
    let mut cmd = std::process::Command::new(exe);
    cmd.args(&args).env(DAEMON_CHILD_ENV, "1");
    cmd
}

#[cfg(all(test, unix))]
mod daemon_tests {
    use super::*;

    #[test]
    fn the_daemon_child_never_daemonizes_again() {
        let cmd = daemon_child_command(
            "/usr/local/bin/hot".into(),
            vec!["hot".into(), "--daemon".into(), "api".into()],
        );
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["api"]);
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == DAEMON_CHILD_ENV && value == Some("1".as_ref()))
        );
    }
}

#[cfg(test)]
mod migration_failure_tests {
    use super::*;

    #[test]
    fn standalone_queue_locks_coexist_and_exclude_dev_reset() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("queue-session.lock");
        let first = open_project_queue_session_lock(&path).unwrap();
        let first_guard = first.try_read().unwrap();
        let second = open_project_queue_session_lock(&path).unwrap();
        let second_guard = second.try_read().unwrap();

        let mut dev = open_project_queue_session_lock(&path).unwrap();
        assert_eq!(
            dev.try_write().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        drop(first_guard);
        drop(second_guard);
        let _dev_guard = dev.try_write().unwrap();
    }

    #[test]
    fn splits_primary_and_hint_on_blank_line() {
        let f = MigrationFailure::from_message(
            "Migration error: migration 2 was previously applied but is missing\n\n\
             Hot 2 detected a Hot 1.x SQLite database. Run `hot db port-v1-to-v2` to ..."
                .to_string(),
        );
        assert_eq!(
            f.primary,
            "Migration error: migration 2 was previously applied but is missing"
        );
        assert_eq!(
            f.hint.as_deref(),
            Some("Hot 2 detected a Hot 1.x SQLite database. Run `hot db port-v1-to-v2` to ...")
        );
    }

    #[test]
    fn no_hint_when_no_blank_line() {
        let f = MigrationFailure::from_message("connection refused".to_string());
        assert_eq!(f.primary, "connection refused");
        assert!(f.hint.is_none());
    }

    #[test]
    fn display_round_trips_with_hint() {
        let f = MigrationFailure::from_message("primary\n\nhint line".to_string());
        assert_eq!(f.to_string(), "primary\n\nhint line");
    }

    #[test]
    fn indent_continuation_pads_subsequent_lines() {
        let s = indent_continuation("first\nsecond\nthird", "  ");
        assert_eq!(s, "first\n  second\n  third");
    }

    #[test]
    fn indent_continuation_single_line_unchanged() {
        let s = indent_continuation("only", "      ");
        assert_eq!(s, "only");
    }
}

#[cfg(test)]
mod project_selection_tests {
    use super::*;

    fn project_for(args: &[&str]) -> Option<String> {
        use clap::Parser;
        let cli = Cli::try_parse_from(args).unwrap();
        let conf = hot::val!({"set": {"project": "drafting"}});
        let global_options = cli
            .command
            .as_ref()
            .map(|command| extract_options_from_command(command).0)
            .unwrap_or_default();
        command_project_name(&cli.command, &global_options, &conf)
    }

    #[test]
    fn commands_that_use_a_project_name_the_one_they_use() {
        assert_eq!(project_for(&["hot", "test"]).as_deref(), Some("drafting"));
        assert_eq!(
            project_for(&["hot", "run", "-p", "review", "main.hot"]).as_deref(),
            Some("review")
        );
        assert_eq!(
            project_for(&["hot", "watch", "-p", "review"]).as_deref(),
            Some("review")
        );
        // `hot dev` serves the default project whatever -p says.
        assert_eq!(
            project_for(&["hot", "dev", "-p", "review"]).as_deref(),
            Some("drafting")
        );
        // `hot check` reports an undefined project from the engine.
        assert_eq!(project_for(&["hot", "check", "-p", "review"]), None);
        assert_eq!(project_for(&["hot", "fmt"]), None);
    }
}

#[cfg(test)]
mod command_output_logging_tests {
    use super::*;

    fn log_after(manifest: &[&str], conf: Val) -> Val {
        use clap::Parser;
        let mut args = vec![
            "hot",
            "db",
            "move-storage",
            "--role",
            "build",
            "--to",
            "local",
        ];
        args.extend_from_slice(manifest);
        let cli = Cli::try_parse_from(args).unwrap();
        keep_stdout_for_command_output(conf, &cli.command)
    }

    fn target_after(manifest: &[&str], target: &str) -> String {
        log_after(manifest, hot::val!({"log": {"target": target}})).get_str("log.target")
    }

    #[test]
    fn a_manifest_on_stdout_turns_off_logs_that_would_write_there() {
        let on_stdout = ["--manifest", "-"];
        assert_eq!(target_after(&on_stdout, "stdout"), "none");
        assert_eq!(target_after(&on_stdout, "STDOUT"), "none");
        // The logger reads an unknown target, or none at all, as stdout.
        assert_eq!(target_after(&on_stdout, "typo"), "none");
        assert_eq!(
            log_after(&on_stdout, hot::val!({})).get_str("log.target"),
            "none"
        );
        // The rest of the log configuration stays.
        let conf = log_after(
            &on_stdout,
            hot::val!({"log": {"target": "stdout", "level": "debug"}}),
        );
        assert_eq!(conf.get_str("log.level"), "debug");
    }

    #[test]
    fn the_skip_file_is_a_flag_of_db_move_storage() {
        use clap::Parser;
        let skip_file_of = |flags: &[&str]| {
            let mut args = vec![
                "hot",
                "db",
                "move-storage",
                "--role",
                "build",
                "--to",
                "local",
            ];
            args.extend_from_slice(flags);
            match Cli::try_parse_from(args).unwrap().command {
                Some(Command::Db {
                    action: DbAction::MoveStorage { skip_file, .. },
                    ..
                }) => skip_file,
                other => panic!("not db move-storage: {other:?}"),
            }
        };
        assert_eq!(skip_file_of(&["--skip-file", "x"]).as_deref(), Some("x"));
        assert_eq!(skip_file_of(&[]), None);
    }

    #[test]
    fn other_log_targets_and_manifests_keep_their_logs() {
        assert_eq!(target_after(&["--manifest", "-"], "file"), "file");
        assert_eq!(
            target_after(&["--manifest", "move.jsonl"], "stdout"),
            "stdout"
        );
        assert_eq!(target_after(&[], "stdout"), "stdout");
    }

    fn migrate_target_after(flags: &[&str], target: &str) -> String {
        use clap::Parser;
        let mut args = vec!["hot", "db", "migrate"];
        args.extend_from_slice(flags);
        let cli = Cli::try_parse_from(args).unwrap();
        let conf = hot::val!({"log": {"target": target}});
        keep_stdout_for_command_output(conf, &cli.command).get_str("log.target")
    }

    #[test]
    fn the_migration_status_turns_off_logs_that_would_write_to_stdout() {
        assert_eq!(migrate_target_after(&["--status"], "stdout"), "none");
        assert_eq!(migrate_target_after(&["--status"], "file"), "file");
    }

    #[test]
    fn a_migration_keeps_its_logs() {
        assert_eq!(migrate_target_after(&[], "stdout"), "stdout");
    }

    #[test]
    fn the_migration_status_is_a_flag_of_db_migrate() {
        use clap::Parser;
        let status_of = |args: &[&str]| match Cli::try_parse_from(args).unwrap().command {
            Some(Command::Db {
                action: DbAction::Migrate { status },
                ..
            }) => status,
            other => panic!("not db migrate: {other:?}"),
        };
        assert!(status_of(&["hot", "db", "migrate", "--status"]));
        assert!(!status_of(&["hot", "db", "migrate"]));
    }

    #[cfg(unix)]
    #[test]
    fn dir_size_ignores_symlink_cycles() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file.bin"), b"12345").unwrap();
        symlink(dir.path(), dir.path().join("loop")).unwrap();

        assert_eq!(dir_size(dir.path()), 5);
    }
}
