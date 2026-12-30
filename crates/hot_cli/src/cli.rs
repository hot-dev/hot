//! Command-line interface definitions: clap structs/enums for `hot`'s
//! commands, options, and subcommands. Field visibility is `pub(crate)` so
//! the dispatch logic in `main.rs` and the per-command handler modules can
//! destructure `Command` variants and read option fields directly.

use clap::builder::BoolishValueParser;
use clap::{Args, Parser as ClapParser, Subcommand, ValueHint};
use clap_complete::Shell;

// Global options that apply to all commands
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct GlobalOptions {
    #[arg(
        short = 'c',
        long = "conf",
        value_name = "FILE",
        help = "Configuration file(s) (can be used multiple times)",
        action = clap::ArgAction::Append,
        value_hint = ValueHint::FilePath,
        global = true,
    )]
    pub(crate) conf_files: Vec<String>,

    #[arg(
        long = "ctx",
        value_name = "FILE",
        help = "Context file(s) for setting context variables (can be used multiple times)",
        action = clap::ArgAction::Append,
        value_hint = ValueHint::FilePath,
        global = true,
    )]
    pub(crate) ctx_files: Vec<String>,

    #[arg(
        short = 'p',
        long = "project",
        value_name = "NAME",
        help = "Project name to use (defaults to configured default project)",
        global = true
    )]
    pub(crate) project: Option<String>,

    #[arg(
        long = "profile",
        value_name = "NAME",
        help = "Configured user/org/environment profile",
        global = true
    )]
    pub(crate) profile: Option<String>,

    #[arg(
        short = 's',
        long = "src.path",
        value_name = "DIRECTORY",
        help = "Source directory for current project (can be used multiple times)",
        action = clap::ArgAction::Append,
        value_hint = ValueHint::DirPath,
        global = true,
    )]
    pub(crate) src_paths: Vec<String>,

    #[arg(
        short = 't',
        long = "test.path",
        value_name = "DIRECTORY",
        help = "Test directory for current project (can be used multiple times)",
        action = clap::ArgAction::Append,
        value_hint = ValueHint::DirPath,
        global = true,
    )]
    pub(crate) test_paths: Vec<String>,

    #[arg(
        short = 'r',
        long = "resource.path",
        value_name = "DIRECTORY",
        help = "Resource directory to expose to ::hot::resource (can be used multiple times)",
        action = clap::ArgAction::Append,
        value_hint = ValueHint::DirPath,
        global = true,
    )]
    pub(crate) resource_paths: Vec<String>,

    #[arg(
        long = "no-gitignore",
        help = "Do not honor .gitignore / .hotignore when discovering files and resources",
        global = true
    )]
    pub(crate) no_gitignore: bool,

    // Cache options removed - will be reimplemented with  bytecode caching
    #[arg(
        long = "engine.threads",
        value_name = "COUNT",
        help = "Engine threads for parallel execution (default: 4)",
        global = true
    )]
    pub(crate) engine_threads: Option<usize>,

    #[arg(
        long = "jit.mode",
        value_name = "MODE",
        help = "JIT compilation: enabled, disabled (default: enabled on supported platforms)",
        global = true
    )]
    pub(crate) jit_mode: Option<String>,

    #[arg(
        long = "jit.threshold",
        value_name = "COUNT",
        help = "JIT compilation threshold — calls before compiling, more for a large function (default: 100)",
        global = true
    )]
    pub(crate) jit_threshold: Option<u32>,

    #[arg(
        long = "jit.hof.fusion",
        value_name = "BOOL",
        help = "JIT higher-order-function pipeline fusion (default: true)",
        global = true
    )]
    pub(crate) jit_hof_fusion: Option<bool>,

    #[arg(
        long = "jit.share",
        value_name = "BOOL",
        help = "Share JIT-compiled code between the runs of one build (default: true)",
        global = true
    )]
    pub(crate) jit_share: Option<bool>,

    #[arg(
        long = "db.uri",
        value_name = "URI",
        help = "Database connection URI",
        global = true
    )]
    pub(crate) db_uri: Option<String>,

    #[arg(
        long = "db.migration-uri",
        value_name = "URI",
        help = "Separate schema-owner URI for migration commands",
        global = true
    )]
    pub(crate) db_migration_uri: Option<String>,

    #[arg(
        long = "log.level",
        value_name = "LEVEL",
        help = "Log level: off, trace, debug, error, warn, info",
        global = true
    )]
    pub(crate) log_level: Option<String>,

    #[arg(
        long = "log.target",
        value_name = "TARGET",
        help = "Log output: stdout, file, none",
        global = true
    )]
    pub(crate) log_target: Option<String>,

    #[arg(
        long = "log.dir",
        value_name = "DIRECTORY",
        help = "Directory for log files",
        value_hint = ValueHint::DirPath,
        global = true,
    )]
    pub(crate) log_dir: Option<String>,

    #[arg(
        long = "log.rotation",
        value_name = "ROTATION",
        help = "Log rotation: hourly, daily, none",
        global = true
    )]
    pub(crate) log_rotation: Option<String>,

    #[arg(
        long = "log.retention",
        value_name = "COUNT",
        help = "Number of log files to keep (0 = keep all)",
        global = true
    )]
    pub(crate) log_retention: Option<i64>,

    #[arg(
        long = "log.format",
        value_name = "FORMAT",
        help = "Log output format: full (timestamp+level+target+message), simple (message only), json (one object per line)",
        global = true
    )]
    pub(crate) log_format: Option<String>,

    #[arg(
        long = "deploy.auto",
        help = "Automatically deploy live builds when running CLI commands [default: true]",
        value_name = "ENABLED",
        value_parser = BoolishValueParser::new(),
        action = clap::ArgAction::Set,
        global = true,
    )]
    pub(crate) deploy_auto: Option<bool>,

    #[command(flatten)]
    pub(crate) emitter: EmitterOptions,

    #[arg(
        long = "with-tests",
        help = "Include test files in compile/check/watch (conf: check.with-tests [default: true], watch.with-tests [default: false])",
        value_name = "ENABLED",
        value_parser = BoolishValueParser::new(),
        action = clap::ArgAction::Set,
        global = true,
    )]
    pub(crate) with_tests: Option<bool>,
}

// Emitter options for event tracking
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct EmitterOptions {
    #[arg(
        long = "emitter.type",
        value_name = "TYPE",
        help = "Emitter type: none, console, db [default: db in project, none otherwise]",
        global = true
    )]
    pub(crate) emitter_type: Option<String>,
}

// Server options for services (api, app, worker, task-worker, scheduler, dev)
#[derive(Args, Debug, Clone)]
pub(crate) struct ServerOptions {
    #[arg(
        short = 'd',
        long = "daemon",
        help = "Run in daemon mode",
        action = clap::ArgAction::SetTrue,
    )]
    pub(crate) daemon: bool,
}

// Dev-specific options
#[derive(Args, Debug, Clone)]
pub(crate) struct DevOptions {
    #[arg(
        long = "open",
        help = "Open browser to app URL after server starts",
        action = clap::ArgAction::SetTrue,
    )]
    pub(crate) open: bool,
}

// Network options for api and app services
#[derive(Args, Debug, Clone)]
pub(crate) struct NetworkOptions {
    #[arg(long = "api.host", value_name = "HOST", help = "API server host")]
    pub(crate) api_host: Option<String>,

    #[arg(long = "api.port", value_name = "PORT", help = "API server port")]
    pub(crate) api_port: Option<u16>,

    #[arg(long = "app.host", value_name = "HOST", help = "App server host")]
    pub(crate) app_host: Option<String>,

    #[arg(long = "app.port", value_name = "PORT", help = "App server port")]
    pub(crate) app_port: Option<u16>,
}

// Queue options for services that use queues
#[derive(Args, Debug, Clone)]
pub(crate) struct QueueOptions {
    #[arg(
        long = "queue.type",
        value_name = "TYPE",
        help = "Queue type: memory, sqlite, redis"
    )]
    pub(crate) queue_type: Option<String>,

    #[arg(long = "redis.uri", value_name = "URI", help = "Redis connection URI")]
    pub(crate) redis_uri: Option<String>,

    #[arg(
        long = "serialization.type",
        value_name = "FORMAT",
        help = "Serialization format: json, zstdjson"
    )]
    pub(crate) serialization: Option<String>,
}

// Worker-specific options
#[derive(Args, Debug, Clone)]
pub(crate) struct WorkerOptions {
    #[arg(
        long = "worker.threads",
        value_name = "COUNT",
        help = "Worker thread count (default: 2)"
    )]
    pub(crate) worker_threads: Option<usize>,
}

// Scheduler-specific options
#[derive(Args, Debug, Clone)]
pub(crate) struct SchedulerOptions {
    #[arg(
        long = "scheduler.backfill",
        help = "Enable backfilling missed scheduled events on restart",
        value_name = "ENABLED",
        value_parser = BoolishValueParser::new(),
        action = clap::ArgAction::Set,
    )]
    pub(crate) scheduler_backfill: Option<bool>,

    #[arg(
        long = "scheduler.sync-interval-seconds",
        value_name = "SECONDS",
        help = "Interval for syncing schedules from database"
    )]
    pub(crate) scheduler_sync_interval_seconds: Option<u64>,

    #[arg(
        long = "scheduler.retry-interval-seconds",
        value_name = "SECONDS",
        help = "Interval for polling due retry work"
    )]
    pub(crate) scheduler_retry_interval_seconds: Option<u64>,

    #[arg(
        long = "scheduler.at-interval-seconds",
        value_name = "SECONDS",
        help = "Interval for polling due @at one-shot schedules"
    )]
    pub(crate) scheduler_at_interval_seconds: Option<u64>,
}

// Test-specific options
#[derive(Args, Debug, Clone)]
pub(crate) struct TestOptions {
    #[arg(
        long = "test.capture",
        help = "Enable test output capture",
        action = clap::ArgAction::Set,
    )]
    pub(crate) capture: Option<bool>,

    #[arg(
        long = "integration",
        help = "Boot integration services (task worker, API, etc.) from the package's integration.hot config before running tests",
        action = clap::ArgAction::SetTrue,
    )]
    pub(crate) integration: bool,
}

// Show configuration flag
#[derive(Args, Debug, Clone)]
pub(crate) struct ShowConfOptions {
    #[arg(
        long = "show-conf",
        help = "Show configuration for this command and exit",
        action = clap::ArgAction::SetTrue,
    )]
    pub(crate) show_conf: bool,
}

#[derive(Subcommand, Debug)]
#[command(subcommand_value_name = "COMMAND")]
pub(crate) enum Command {
    // ==================== Running Code (1-9) ====================
    /// Execute a single .hot file
    #[command(display_order = 1)]
    Run {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        /// Path to the .hot file to execute
        #[arg(value_hint = ValueHint::FilePath)]
        file: String,
        /// Output format for values: "hot" (default) or "json"
        #[arg(long = "value.format", value_name = "FORMAT")]
        value_format: Option<String>,
    },
    /// Evaluate a Hot code string directly
    #[command(display_order = 2)]
    Eval {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        /// Hot code to evaluate
        code: String,
        /// Output format for values: "hot" (default) or "json"
        #[arg(long = "value.format", value_name = "FORMAT")]
        value_format: Option<String>,
    },
    /// Start the interactive Hot REPL
    #[command(display_order = 3)]
    Repl {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        /// Output format for values: "hot" (default) or "json"
        #[arg(long = "value.format", value_name = "FORMAT")]
        value_format: Option<String>,
    },

    // ==================== Services (10-19) ====================
    /// Run all services in development mode (api + app + worker + scheduler + task-worker)
    #[command(display_order = 10)]
    Dev {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        server: ServerOptions,
        #[command(flatten)]
        network: NetworkOptions,
        #[command(flatten)]
        queue: QueueOptions,
        #[command(flatten)]
        worker: WorkerOptions,
        #[command(flatten)]
        scheduler: SchedulerOptions,
        #[command(flatten)]
        dev: DevOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
    },
    /// Run the API server
    #[command(display_order = 11)]
    Api {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        server: ServerOptions,
        #[command(flatten)]
        network: NetworkOptions,
        #[command(flatten)]
        queue: QueueOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
    },
    /// Run the web application server
    #[command(display_order = 12)]
    App {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        server: ServerOptions,
        #[command(flatten)]
        network: NetworkOptions,
        #[command(flatten)]
        queue: QueueOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
    },
    /// Run the background worker
    #[command(display_order = 13)]
    Worker {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        server: ServerOptions,
        #[command(flatten)]
        queue: QueueOptions,
        #[command(flatten)]
        worker: WorkerOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
    },
    /// Run the task worker (processes ::hot::task and ::hot::box tasks)
    #[command(name = "task-worker", display_order = 14)]
    TaskWorker {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        server: ServerOptions,
        #[command(flatten)]
        queue: QueueOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
    },
    /// Run the job scheduler
    #[command(display_order = 15)]
    Scheduler {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        server: ServerOptions,
        #[command(flatten)]
        queue: QueueOptions,
        #[command(flatten)]
        scheduler: SchedulerOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
    },
    // ==================== Testing & Development (20-29) ====================
    /// Run tests (all tests or matching pattern)
    #[command(display_order = 20)]
    Test {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        test: TestOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        /// Test pattern to match
        pattern: Option<String>,
    },
    /// Check a file, a directory or the whole project for errors, without running it
    #[command(display_order = 21)]
    Check {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        /// Output format: pretty (ariadne, default), simple (one line per
        /// diagnostic), json (pretty-printed array of LSP-shaped Diagnostic
        /// objects), or json-min (single-line JSON, ideal for CI / editor
        /// tooling). Exit code is 0 when the check passes (warnings alone
        /// pass unless --check.deny-warnings is set), 1 when it reports
        /// errors, and 2 when the check cannot run (bad format, missing path,
        /// no .hot files).
        #[arg(long = "check.format", value_name = "FORMAT")]
        format: Option<String>,
        /// Raw output (pretty/simple): suppresses the "No issues found" banner
        #[arg(long = "check.raw", action = clap::ArgAction::SetTrue)]
        raw: bool,
        /// Treat warnings (e.g. deprecated-API usage) as errors: exit non-zero
        /// if any warnings are emitted. Defaults to the `check.deny-warnings`
        /// config value (false).
        #[arg(long = "check.deny-warnings", action = clap::ArgAction::SetTrue)]
        deny_warnings: bool,
        /// Skip the secret-shape scan (as `hot build --allow-secret-shape`
        /// does). For per-file exceptions prefer `hot.build.allow-secret-shape`
        /// in hot.hot.
        #[arg(long = "allow-secret-shape")]
        allow_secret_shape: bool,
        /// Optional path to a specific .hot file or directory to check (if not provided, checks all project sources)
        #[arg(value_hint = ValueHint::AnyPath)]
        path: Option<String>,
    },
    /// Watch for changes and continuously analyze the project
    #[command(display_order = 22)]
    Watch {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        /// Output format: pretty (ariadne, default), simple (one line per
        /// diagnostic), json (pretty-printed array of LSP-shaped Diagnostic
        /// objects), or json-min (single-line JSON, ideal for CI / editor
        /// tooling). Re-emitted on each file change. Watch runs until
        /// interrupted; it exits 2 only if it cannot start.
        #[arg(long = "check.format", value_name = "FORMAT")]
        format: Option<String>,
        /// Raw output (pretty/simple): suppresses the "No issues found" banner
        #[arg(long = "check.raw", action = clap::ArgAction::SetTrue)]
        raw: bool,
        /// Treat warnings (e.g. deprecated-API usage) as errors in each run's
        /// report. Defaults to the `check.deny-warnings` config value (false).
        #[arg(long = "check.deny-warnings", action = clap::ArgAction::SetTrue)]
        deny_warnings: bool,
        /// Skip the secret-shape scan (as `hot build --allow-secret-shape`
        /// does). For per-file exceptions prefer `hot.build.allow-secret-shape`
        /// in hot.hot.
        #[arg(long = "allow-secret-shape")]
        allow_secret_shape: bool,
        /// Debounce in milliseconds for watch mode
        #[arg(long = "watch.debounce", value_name = "MILLISECONDS")]
        watch_debounce_ms: Option<u64>,
    },
    /// Format Hot source files (whitespace only; refuses any change that would alter the program)
    #[command(display_order = 23)]
    Fmt {
        #[command(flatten)]
        global: GlobalOptions,
        /// Files or directories to format (default: the current directory and the project's source paths)
        #[arg(value_name = "PATH", value_hint = ValueHint::AnyPath)]
        paths: Vec<String>,
        /// Check that files are formatted without writing changes; exit 1 if a file is unformatted or cannot be formatted
        #[arg(long = "check", action = clap::ArgAction::SetTrue)]
        check: bool,
    },

    // ==================== Build & Deploy (30-39) ====================
    /// Create a build from current project's source and package files
    #[command(display_order = 30)]
    Build {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        /// Build output directory (default: .hot/build)
        #[arg(long = "build.dir", value_name = "DIRECTORY", value_hint = ValueHint::DirPath)]
        build_dir: Option<String>,
        /// Bypass the build-time secret-shape scanner (use sparingly; for
        /// per-file allowlists prefer `hot.build.allow-secret-shape` in
        /// hot.hot so the exception is reviewable).
        #[arg(long = "allow-secret-shape")]
        allow_secret_shape: bool,
    },
    /// List builds for the current environment
    #[command(display_order = 31)]
    Builds {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        /// Number of builds to show (default: 20)
        #[arg(long = "limit", value_name = "COUNT")]
        limit: Option<i64>,
        /// Number of builds to skip (default: 0)
        #[arg(long = "offset", value_name = "COUNT")]
        offset: Option<i64>,
        /// Query local database directly instead of API
        #[arg(long)]
        local: bool,
    },
    /// Compile project source and create/update live build
    #[command(display_order = 32)]
    Compile {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        /// Project name to compile (defaults to configured default project)
        project_name: Option<String>,
    },
    /// Deploy current source, or a specific build by ID
    #[command(display_order = 33)]
    Deploy {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        /// Build ID to deploy (from 'builds' command output). If not provided, creates a new bundle build from current source.
        build_id: Option<String>,
        /// Deploy locally via direct database access instead of API
        #[arg(long)]
        local: bool,
        /// Bypass the build-time secret-shape scanner (use sparingly; for
        /// per-file allowlists prefer `hot.build.allow-secret-shape` in
        /// hot.hot so the exception is reviewable).
        #[arg(long = "allow-secret-shape")]
        allow_secret_shape: bool,
        /// Block the deploy if any required context variables reachable from
        /// your code are unset. Without this flag, missing required ctx
        /// vars produce a warning but the deploy proceeds. Equivalent to
        /// setting `hot.deploy.ctx.strict: true` in `hot.hot`. Applies only
        /// with `--local`: a deploy through the API does not run this check.
        #[arg(long = "strict")]
        strict: bool,
    },
    /// Upload a local build to remote environment (internal command)
    #[command(display_order = 34, hide = true)]
    Upload {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        /// Build ID to upload (from 'builds --local' command output)
        build_id: String,
    },
    /// Extract a build to a directory (internal command)
    #[command(display_order = 35, hide = true)]
    Extract {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        /// Build filename or full path to the build zip file
        #[arg(value_hint = ValueHint::FilePath)]
        build_path: String,
        /// Directory to extract to (default: build-name + short SHA)
        #[arg(long = "extract.dir", value_name = "DIRECTORY", value_hint = ValueHint::DirPath)]
        extract_dir: Option<String>,
        /// Directory to look for build files (default: .hot/build)
        #[arg(long = "build.dir", value_name = "DIRECTORY", value_hint = ValueHint::DirPath)]
        build_dir: Option<String>,
    },

    // ==================== Project Management (40-49) ====================
    /// Initialize Hot in a directory
    ///
    /// With no argument, initializes in the current directory.
    /// With a path, creates the directory if needed and initializes there.
    /// The project name is the last segment of the path (or current dir name).
    #[command(display_order = 40)]
    Init {
        /// Directory to initialize (default: current directory)
        #[arg(value_name = "PATH", value_hint = ValueHint::DirPath)]
        path: Option<String>,
        /// Project name (lowercase letters, digits and '-'; default: derived
        /// from the directory name)
        #[arg(long = "name", value_name = "NAME")]
        name: Option<String>,
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
    },
    /// Manage a project (activate/deactivate)
    #[command(display_order = 41)]
    Project {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        #[command(subcommand)]
        action: ProjectAction,
        /// Operate on local database directly instead of API
        #[arg(long, global = true)]
        local: bool,
    },
    /// List projects in the current environment
    #[command(display_order = 42)]
    Projects {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        /// Number of projects to show (default: 20)
        #[arg(long = "limit", value_name = "COUNT")]
        limit: Option<i64>,
        /// Number of projects to skip (default: 0)
        #[arg(long = "offset", value_name = "COUNT")]
        offset: Option<i64>,
        /// Query local database directly instead of API
        #[arg(long)]
        local: bool,
    },
    /// List webhook URLs in the current environment (needs --local)
    #[command(display_order = 42)]
    Webhooks {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        /// Query local database directly instead of API
        #[arg(long)]
        local: bool,
    },
    /// Manage project dependencies
    #[command(display_order = 43)]
    Deps {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        #[command(subcommand)]
        action: DepsAction,
    },
    /// Manage project context variables (encrypted key-value storage; needs --local)
    #[command(display_order = 44, alias = "ctx")]
    Context {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        #[command(subcommand)]
        action: ContextAction,
        /// Query local database directly instead of API
        #[arg(long, global = true)]
        local: bool,
    },

    /// Manage API keys in the local environment database
    #[command(display_order = 46)]
    Key {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        #[command(subcommand)]
        action: KeyAction,
    },

    /// Create the first administrator or reset a password (self-hosted installs)
    #[command(display_order = 47)]
    Admin {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        #[command(subcommand)]
        action: AdminAction,
    },

    // ==================== Database & Infrastructure (50-59) ====================
    /// Manage database
    #[command(display_order = 50, hide = true)]
    Db {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        #[command(subcommand)]
        action: DbAction,
    },
    /// Manage bytecode and package caches
    #[command(display_order = 36)]
    Cache {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(subcommand)]
        action: CacheAction,
    },
    /// Show or generate configuration
    #[command(display_order = 45)]
    Conf {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        server: ServerOptions,
        #[command(flatten)]
        network: NetworkOptions,
        #[command(flatten)]
        queue: QueueOptions,
        #[command(flatten)]
        worker: WorkerOptions,
        #[command(flatten)]
        test: TestOptions,
        #[command(subcommand)]
        action: Option<ConfAction>,
    },

    // ==================== Tooling (60-69) ====================
    /// Start the LSP server
    #[command(display_order = 60)]
    Lsp {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        show_conf: ShowConfOptions,
        /// Transport (defaults to conf hot.lsp.transport)
        #[arg(long = "lsp.transport", value_name = "TRANSPORT")]
        transport: Option<String>,
        /// Alias for --lsp.transport stdio (added for vscode-languageclient compatibility)
        #[arg(long = "stdio", help = "Alias for --lsp.transport stdio", action = clap::ArgAction::SetTrue, hide = true)]
        stdio: bool,
    },
    /// Generate shell completions
    #[command(display_order = 61)]
    Completions {
        /// Target shell (bash, zsh, fish, powershell, elvish)
        #[arg(value_enum)]
        shell: Shell,
        /// Output directory; if omitted, prints to stdout
        #[arg(long)]
        out_dir: Option<std::path::PathBuf>,
    },
    /// Setup AI coding support using AGENTS.md and SKILL.md standards
    #[command(display_order = 62)]
    Ai {
        #[command(subcommand)]
        action: AiAction,
    },
    /// Generate documentation JSON for packages (internal command)
    #[command(display_order = 63, hide = true)]
    Docs {
        #[command(flatten)]
        global: GlobalOptions,
        /// Package name(s) to generate docs for (can specify multiple: --pkg hot-std --pkg other-pkg)
        #[arg(long = "pkg", value_name = "PACKAGE")]
        packages: Vec<String>,
        /// Generate docs for all known packages
        #[arg(long = "all")]
        all: bool,
        /// Output directory for generated JSON (default: resources/pkg-docs)
        #[arg(long = "out.dir", value_name = "DIRECTORY", value_hint = ValueHint::DirPath)]
        out_dir: Option<String>,
    },

    // ==================== Info (70-79) ====================
    /// Display version information
    #[command(display_order = 70)]
    Version,
    /// Update Hot to the latest version, or install a specific version
    #[command(display_order = 71)]
    Update {
        /// Force re-download even if already on the latest version
        #[arg(long)]
        force: bool,
        /// Install a specific Hot version, for example 1.4.0
        #[arg(long = "version", short = 'v', value_name = "VERSION")]
        version: Option<String>,
    },
    /// Remove the Hot install this command runs from
    #[command(display_order = 72)]
    Uninstall {
        /// Don't ask before removing
        #[arg(long, short = 'y')]
        yes: bool,
        /// Show what would be removed, and remove nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Display help information
    #[command(display_order = 73)]
    Help {
        /// Command path to get help for (for example: deps, deps add)
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },

    // ==================== Hidden (internal/developer commands) ====================
    /// Manage event queues (internal/developer command)
    #[command(hide = true)]
    Queue {
        #[command(flatten)]
        global: GlobalOptions,
        #[command(flatten)]
        queue: QueueOptions,
        #[command(subcommand)]
        action: QueueAction,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum QueueAction {
    /// Clear all event queues
    Clear,
    /// Show queue status and lengths
    Status {
        /// Print the status as one JSON object, for monitoring
        #[arg(long)]
        json: bool,
    },
}

// CacheAction enum removed - will be reimplemented with  bytecode caching

#[derive(Subcommand, Debug)]
pub(crate) enum KeyAction {
    /// Create a full-access API key in the local environment database.
    ///
    /// API keys cannot be created through the Hot API; hot-cloud keys are
    /// created in the dashboard (https://app.hot.dev/keys). This writes
    /// directly to the database configured for the current project (hot.db.uri)
    /// and prints the key once to stdout.
    Create {
        /// Key description shown in the dashboard
        #[arg(long, default_value = "cli")]
        description: String,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum AdminAction {
    /// Let an email address sign in with a password, creating the user if needed.
    ///
    /// Use it for a self-hosted installation's first administrator, who then
    /// signs in, creates an organization, and invites everyone else. Running
    /// it again changes nothing, even with another password. Writes directly
    /// to the database configured by hot.db.uri; run migrations first.
    Bootstrap {
        /// Email address the user signs in with
        #[arg(long)]
        email: String,
        /// Display name for a newly created user
        #[arg(long)]
        name: Option<String>,
        /// File holding the password; one trailing newline is ignored
        #[arg(long)]
        password_file: std::path::PathBuf,
    },
    /// Replace the password of a user who signs in with a password
    ResetPassword {
        /// Email address the user signs in with
        #[arg(long)]
        email: String,
        /// File holding the new password; one trailing newline is ignored
        #[arg(long)]
        password_file: std::path::PathBuf,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum DbAction {
    /// Show database status
    Status,
    /// Run database migrations
    Migrate {
        /// Print how far the database has migrated as one JSON line, and change nothing
        #[arg(long)]
        status: bool,
    },
    /// Provision PostgreSQL vector indexes with separate migration credentials
    ProvisionStoreIndexes,
    /// Port a local Hot 1.x development database to the Hot 2.0 schema
    #[command(name = "port-v1-to-v2")]
    PortV1ToV2,
    /// Build and redeploy the deployments that another major version of Hot built
    Redeploy {
        /// Build and check each deployment without changing anything
        #[arg(long)]
        dry_run: bool,
        /// Email the admins of each account whose deployment fails, and alert it
        #[arg(long)]
        notify: bool,
        /// Only the deployments of this organization and its sub-organizations
        #[arg(long, value_name = "SLUG")]
        org: Option<String>,
    },
    /// Move builds, or files and internal blobs, to another storage backend while Hot is stopped
    MoveStorage {
        /// What to move: build, or file (files include internal blobs)
        #[arg(long, value_parser = ["build", "file"])]
        role: String,
        /// The backend to move to: local, s3, or gcs
        #[arg(long, value_parser = ["local", "s3", "gcs"])]
        to: String,
        /// Directory, for a local target
        #[arg(long, default_value = "")]
        path: String,
        /// Bucket, for an S3 or GCS target
        #[arg(long, default_value = "")]
        bucket: String,
        /// Key prefix in the bucket
        #[arg(long, default_value = "")]
        prefix: String,
        /// Region, for an S3 target
        #[arg(long, default_value = "")]
        region: String,
        /// List what would move without reading or writing anything
        #[arg(long)]
        dry_run: bool,
        /// Append one JSON line per object to this file ("-" for standard output, with logging off)
        #[arg(long, value_name = "FILE")]
        manifest: Option<String>,
        /// Leave behind the objects this file lists, one id per line, in addition to HOT_MOVE_STORAGE_SKIP (default: HOT_MOVE_STORAGE_SKIP_FILE)
        #[arg(long, value_name = "FILE")]
        skip_file: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum CacheAction {
    /// Clear all caches (bytecode, package, app caches)
    Clear,
    /// Show cache status and sizes
    Status,
}

#[derive(Subcommand, Debug)]
pub(crate) enum ContextAction {
    /// List all context variables for a project
    List,
    /// Get a context variable value
    Get {
        /// Context variable key
        key: String,
    },
    /// Set a context variable value
    Set {
        /// Context variable key
        key: String,
        /// Context variable value (Hot code expression)
        value: String,
        /// Description for the context variable
        #[arg(long = "description", short = 'd')]
        description: Option<String>,
    },
    /// Delete a context variable
    Delete {
        /// Context variable key
        key: String,
    },
    /// Show required context variables reachable from the project's code,
    /// and which of them are currently set vs unset.
    ///
    /// Builds the project (in-process, no DB writes) and computes the same
    /// set of required ctx keys that `hot deploy` would gate on. Useful to
    /// answer "what do I actually need to set before deploying?". Like the
    /// other `hot context` commands, it needs `--local`.
    Required {
        /// Project name (defaults to configured default project / -p flag)
        project_name: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum ProjectAction {
    /// Activate a project
    Activate {
        /// Project name
        project_name: String,
    },
    /// Deactivate a project
    Deactivate {
        /// Project name
        project_name: String,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum DepsAction {
    /// List all dependencies for the current project
    List,
    /// Show detailed information about dependencies
    Show,
    /// Not implemented yet: add dependencies to hot.project.<name>.deps in hot.hot
    Add {
        /// Package name (e.g., "hot.dev/anthropic")
        package: String,
        /// Local file system path for the package
        #[arg(long = "local")]
        local: Option<String>,
        /// Version for registry packages
        #[arg(long = "version")]
        version: Option<String>,
        /// Git repository URL
        #[arg(long = "git")]
        git: Option<String>,
        /// Git branch
        #[arg(long = "branch")]
        branch: Option<String>,
        /// Git tag or commit SHA
        #[arg(long = "tag")]
        tag: Option<String>,
        /// Path within git repository (for monorepos)
        #[arg(long = "path")]
        path: Option<String>,
    },
    /// Not implemented yet: remove dependencies from hot.project.<name>.deps in hot.hot
    Remove {
        /// Package name to remove
        package: String,
    },
    /// Resolve dependencies (fetching branch dependencies again)
    Update,
    /// Migrate from pkg.paths to deps format
    Migrate,
}

#[derive(Subcommand, Debug)]
#[command(
    after_help = "Files created:\n  AGENTS.md                      - AI agent instructions (passive context)\n  .agents/skills/hot-language/   - Hot language skill with references\n  .agents/skills/hot-ai-agents/  - Hot AI agent and SDK integration skill\n  .claude/skills/...             - The same skills, for Claude Code\n\nExamples:\n  hot ai add               # Add AGENTS.md + bundled skills to project\n  hot ai add --global      # Install bundled skills to ~/.agents/skills/ and ~/.claude/skills/\n  hot ai list              # Show installed files and whether they are current\n  hot ai update            # Update installed files to this Hot version\n  hot ai update --global   # Update only the global skills\n\nFor the public skills.sh source, use:\n  npx skills add hot-dev/hot-skills"
)]
pub(crate) enum AiAction {
    /// Add AI coding support (AGENTS.md + .agents/skills/ + .claude/skills/) to the project
    Add {
        /// Install skills to your home folder (~/.agents/skills/ and ~/.claude/skills/) instead of the project
        #[arg(long)]
        global: bool,
    },
    /// List installed AI support files, their locations, and whether they are current
    List,
    /// Update installed AI support files to this Hot version, moving copies out of the old .skills/ folder
    Update {
        /// Update only the skills in your home folder, leaving the current project alone
        #[arg(long)]
        global: bool,
    },
}

#[derive(Subcommand, Debug)]
#[command(
    after_help = "Available templates:\n  (default)   - Minimal configuration for local development\n  all         - Full configuration with all available options\n  api         - API server configuration\n  app         - App server configuration\n  worker      - Worker configuration\n  task-worker - Task worker configuration\n  scheduler   - Scheduler configuration\n\nExamples:\n  hot conf generate              # Minimal template to stdout\n  hot conf generate all          # Full template to stdout\n  hot conf generate -o hot.hot   # Write minimal template to file\n  hot conf generate api -o api.hot.hot"
)]
pub(crate) enum ConfAction {
    /// Generate a configuration template
    Generate {
        /// Template type (default: minimal for local development)
        #[arg(default_value = "minimal")]
        template: String,
        /// Output file path (default: stdout)
        #[arg(short = 'o', long = "output", value_name = "PATH")]
        output: Option<String>,
    },
}

// Custom help template with grouped command sections
pub(crate) const HELP_TEMPLATE: &str = "\
{about}

{usage-heading} {usage}

Commands:
  Services:
    dev          Run all services in development mode (api + app + worker + scheduler + task-worker)
    api          Run the API server
    app          Run the web application server
    worker       Run the background worker
    task-worker  Run the task worker (processes ::hot::task and ::hot::box tasks)
    scheduler    Run the job scheduler

  Running Code:
    run          Execute a single .hot file
    eval         Evaluate a Hot code string directly
    repl         Start the interactive Hot REPL

  Testing & Development:
    test         Run tests (all tests or matching pattern)
    check        Check a file, a directory or the whole project for errors, without running it
    watch        Watch for changes and continuously analyze the project
    fmt          Format Hot source files

  Build & Deploy:
    build        Create a build from current project's source and package files
    builds       List builds for the current environment
    compile      Compile project source and create/update live build
    deploy       Deploy current source, or a specific build by ID
    cache        Manage bytecode and package caches

  Project Management:
    init         Initialize Hot in a directory
    project      Manage a project (activate/deactivate)
    projects     List projects in the current environment
    deps         Manage project dependencies
    context      Manage project context variables (encrypted; needs --local)
    key          Manage API keys in the local environment database
    admin        Create the first administrator or reset a password (self-hosted installs)
    conf         Show or generate configuration

  Tooling:
    lsp          Start the LSP server
    completions  Generate shell completions
    ai           Setup AI coding support (AGENTS.md + skills)

  Info:
    version      Display version information
    update       Update Hot to the latest version, or install a specific version
    uninstall    Remove the Hot install this command runs from
    help         Display help information

Options:
{options}
{after-help}";

// Hidden commands section shown when HOT_FIRE env var is set
pub(crate) const HIDDEN_COMMANDS_HELP: &str = "
  Internal Commands (HOT_FIRE):
    upload       Upload a local build to remote environment
    extract      Extract a build to a directory
    docs         Generate documentation JSON for packages
    db           Manage database
    queue        Manage event queues (clear, status)
";

fn command_matches_name(cmd: &clap::Command, name: &str) -> bool {
    cmd.get_name() == name || cmd.get_all_aliases().any(|alias| alias == name)
}

/// Walk clap's subcommand tree by name or alias (for example `ctx`, `deps add`).
pub(crate) fn find_help_command<'a>(
    root: &'a clap::Command,
    path: &[String],
) -> Result<&'a clap::Command, String> {
    let mut current = root;
    for name in path {
        match current
            .get_subcommands()
            .find(|sub| command_matches_name(sub, name))
        {
            Some(sub) => current = sub,
            None => return Err(name.clone()),
        }
    }
    Ok(current)
}

pub(crate) fn print_top_level_help(cmd: &mut clap::Command) {
    cmd.print_help().unwrap();
    if std::env::var("HOT_FIRE").is_ok() {
        print!("{}", HIDDEN_COMMANDS_HELP);
    }
    println!();
}

#[derive(ClapParser, Debug)]
#[command(
    name = "hot",
    about = "Hot - A dynamic language runtime and development environment",
    long_about = "Hot is a dynamic language runtime and development environment with built-in\nserver capabilities, testing framework, and interactive REPL.\n\nUse 'hot help <COMMAND>' for command-specific help.\n\nIf no command is provided, hot will read Hot code from stdin and evaluate it.",
    after_help = "Use 'hot version' for detailed version information.",
    help_template = HELP_TEMPLATE,
    disable_version_flag = true,
    disable_help_subcommand = true
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Option<Command>,

    /// Display version information
    #[arg(short = 'V', long = "version")]
    pub(crate) version: bool,

    #[command(flatten)]
    pub(crate) global: GlobalOptions,
}

#[cfg(test)]
mod help_tests {
    use super::*;
    use clap::CommandFactory;

    fn names(path: &[&str]) -> Vec<String> {
        path.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn help_template_lists_public_commands() {
        assert!(HELP_TEMPLATE.contains("    task-worker  "));
        assert!(HELP_TEMPLATE.contains("    context      "));
        assert!(HELP_TEMPLATE.contains("    key          "));
        assert!(HELP_TEMPLATE.contains("    admin        "));
        assert!(!HELP_TEMPLATE.contains("    db           "));
        assert!(!HELP_TEMPLATE.contains("    upload       "));
    }

    #[test]
    fn hidden_help_lists_internal_commands() {
        for name in ["upload", "extract", "docs", "db", "queue"] {
            assert!(
                HIDDEN_COMMANDS_HELP.contains(name),
                "HOT_FIRE help should list {name}"
            );
        }
    }

    #[test]
    fn find_help_resolves_alias_and_nested_path() {
        let cmd = Cli::command();
        let ctx = find_help_command(&cmd, &names(&["ctx"])).unwrap();
        assert_eq!(ctx.get_name(), "context");

        let add = find_help_command(&cmd, &names(&["deps", "add"])).unwrap();
        assert_eq!(add.get_name(), "add");

        assert_eq!(
            find_help_command(&cmd, &names(&["nope"])).unwrap_err(),
            "nope"
        );
    }

    /// A service on the `memory` queue is told to pass these flags.
    #[test]
    fn every_service_that_needs_a_queue_takes_the_queue_flags() {
        for service in ["app", "api", "worker", "task-worker", "scheduler"] {
            let parsed = Cli::try_parse_from([
                "hot",
                service,
                "--queue.type",
                "redis",
                "--redis.uri",
                "redis://127.0.0.1:6379",
            ]);
            assert!(parsed.is_ok(), "hot {service}: {:?}", parsed.err());
        }
    }

    #[test]
    fn version_flag_is_root_only_and_does_not_steal_update_version() {
        let update = Cli::try_parse_from(["hot", "update", "--version", "1.4.0"]).unwrap();
        match update.command {
            Some(Command::Update { version, .. }) => {
                assert_eq!(version.as_deref(), Some("1.4.0"));
            }
            other => panic!("expected update, got {other:?}"),
        }
        assert!(!update.version);

        let update_short = Cli::try_parse_from(["hot", "update", "-v", "1.4.0"]).unwrap();
        match update_short.command {
            Some(Command::Update { version, .. }) => {
                assert_eq!(version.as_deref(), Some("1.4.0"));
            }
            other => panic!("expected update, got {other:?}"),
        }

        let root = Cli::try_parse_from(["hot", "--version"]).unwrap();
        assert!(root.version);
        assert!(root.command.is_none());

        let root_short = Cli::try_parse_from(["hot", "-V"]).unwrap();
        assert!(root_short.version);

        assert!(
            Cli::try_parse_from(["hot", "-v"]).is_err(),
            "-v is not a root version flag"
        );
    }

    #[test]
    fn migration_and_profile_flags_work_after_a_nested_command() {
        let cli = Cli::try_parse_from([
            "hot",
            "db",
            "migrate",
            "--profile",
            "child",
            "--db.migration-uri=postgres://owner/migrations",
        ])
        .unwrap();
        assert_eq!(cli.global.profile.as_deref(), Some("child"));
        assert_eq!(
            cli.global.db_migration_uri.as_deref(),
            Some("postgres://owner/migrations")
        );
    }

    #[test]
    fn public_and_hidden_visibility() {
        let cmd = Cli::command();
        let visible = ["task-worker", "context", "key"];
        for name in visible {
            let sub = cmd
                .get_subcommands()
                .find(|c| c.get_name() == name)
                .unwrap_or_else(|| panic!("missing {name}"));
            assert!(!sub.is_hide_set(), "{name} should be visible");
        }

        let hidden = ["db", "upload", "extract", "docs", "queue"];
        for name in hidden {
            let sub = cmd
                .get_subcommands()
                .find(|c| c.get_name() == name)
                .unwrap_or_else(|| panic!("missing {name}"));
            assert!(sub.is_hide_set(), "{name} should stay hidden");
        }
    }
}
