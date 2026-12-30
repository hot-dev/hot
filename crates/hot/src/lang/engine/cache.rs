//! Bytecode-cache aware execution paths.
//!
//! Two complementary surfaces:
//!
//!   * `prewarm_package_cache` — discovers and parses every project
//!     dependency up front so REPL/test/eval first-input latency goes
//!     away.
//!
//!   * `eval_code_with_cached_bytecode`,
//!     `call_function_with_cached_bytecode[_and_task]` — fast path that
//!     skips parse/compile by reusing a `CachedBytecode` blob produced by
//!     `compile_project_for_cache` / `compile_to_cache` /
//!     `artifacts_to_cached_bytecode`. Used by the worker pool when the
//!     bytecode cache hits.

use super::discover::{
    NsMergePolicy, discover_compilation_units, merge_namespace, parse_units_with_cache,
};
use super::{CompilationArtifacts, Engine, PipelineMode};
use ahash::AHashMap;
use std::sync::Arc;

// Only generated private fixtures are eligible for cleanup. Configured integration
// databases and user file storage never pass through this owner.
struct PrivateTestArtifacts {
    db: std::path::PathBuf,
    files: std::path::PathBuf,
}

impl PrivateTestArtifacts {
    fn sweep(directory: &std::path::Path) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let id = name.strip_prefix("test-files-").or_else(|| {
                name.strip_prefix("test-")?
                    .trim_end_matches(".migrate.lock")
                    .strip_suffix(".db")
            });
            if !id.is_some_and(|id| {
                uuid::Uuid::parse_str(id).is_ok_and(|id| id.get_version_num() == 7)
            }) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata
                .modified()
                .ok()
                .and_then(|at| at.elapsed().ok())
                .is_some_and(|age| age > std::time::Duration::from_secs(7 * 24 * 3600))
            {
                continue;
            }
            let path = entry.path();
            if metadata.is_dir() {
                let _ = std::fs::remove_dir_all(path);
            } else if metadata.is_file() {
                let _ = std::fs::remove_file(&path);
                let _ = std::fs::remove_file(format!("{}-wal", path.display()));
                let _ = std::fs::remove_file(format!("{}-shm", path.display()));
            }
        }
    }
}

impl Drop for PrivateTestArtifacts {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.db);
        let _ = std::fs::remove_file(format!("{}-wal", self.db.display()));
        let _ = std::fs::remove_file(format!("{}-shm", self.db.display()));
        // No other process migrates a private database, so none waits on this.
        let _ = std::fs::remove_file(format!("{}.migrate.lock", self.db.display()));
        let _ = std::fs::remove_dir_all(&self.files);
    }
}

pub(super) struct EvalRuntimeOptions<'a> {
    pub(super) conf: Option<&'a crate::val::Val>,
    pub(super) emitter: Option<Arc<dyn crate::lang::emitter::EngineEventEmitter>>,
    pub(super) execution_context: Option<crate::lang::event::ExecutionContext>,
    pub(super) event_publisher: Option<Arc<dyn crate::lang::event::EventPublisher>>,
    pub(super) context_storage: Option<AHashMap<String, crate::val::Val>>,
    pub(super) database_pool: Option<Arc<crate::db::DatabasePool>>,
    pub(super) file_storage: Option<Arc<dyn crate::file_storage::FileStorage>>,
    pub(super) store: Option<Arc<dyn crate::store::Store>>,
    pub(super) embedding_provider: Option<Arc<dyn crate::store::embedding::EmbeddingProvider>>,
    pub(super) task_queue:
        Option<Arc<crate::queue::ProcessingQueue<crate::lang::hot::task::TaskRequest>>>,
    pub(super) stream_publisher: Option<Arc<crate::stream::StreamPubSub>>,
    pub(super) color: bool,
    pub(super) warnings_out: Option<&'a mut crate::lang::errors::CompilerErrors>,
}

impl Engine {
    /// Admit the run, then initialize module state. The run is recorded from
    /// admission on, so a module whose initialization fails leaves a failed
    /// run instead of an admitted one with no record.
    fn initialize_cached_run(
        vm: &mut crate::lang::runtime::vm::VirtualMachine,
        init_plan: &crate::lang::runtime::static_init::StaticInitPlan,
        emitter: Option<&Arc<dyn crate::lang::emitter::EngineEventEmitter>>,
    ) -> Result<(), String> {
        vm.admit_execution()
            .map_err(crate::lang::runtime::vm::admission_failure)?;
        vm.sync_secret_keys_to_execution_context();
        if let (Some(emitter), Some(context)) = (emitter, vm.get_execution_context()) {
            emitter.emit(crate::lang::emitter::EngineEvent::run_start(context));
        }
        if !init_plan.steps.is_empty()
            && let Err(error) = vm.execute_static_init_plan(init_plan)
        {
            if let (Some(emitter), Some(context)) = (emitter, vm.get_execution_context()) {
                emitter.emit(crate::lang::emitter::EngineEvent::run_fail(
                    context,
                    crate::val::Val::from(error.to_string()),
                ));
            }
            return Err(format!("Failed to initialize program: {error}"));
        }
        Ok(())
    }

    /// Convert VM terminal states into the same value shape as explicit Hot
    /// terminal results. The emitter has already recorded run:fail/run:cancel;
    /// callers should not treat these as worker/runtime infrastructure errors.
    fn terminal_value_from_vm_state(
        vm: &crate::lang::runtime::vm::VirtualMachine,
    ) -> Option<crate::val::Val> {
        if let Some(failure_state) = vm.get_failure() {
            Some(crate::val::Val::err(failure_state.data))
        } else {
            vm.get_cancellation().map(|cancellation| cancellation.data)
        }
    }

    /// Pre-warm the package cache by discovering and parsing all project dependencies.
    /// This is useful for REPL initialization to avoid parsing delays on first input.
    /// Returns the number of units cached.
    pub fn prewarm_package_cache(
        src_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
    ) -> Result<usize, String> {
        tracing::debug!(
            "Pre-warming package cache: src_paths={:?}, project_name={:?}",
            src_paths,
            project_name
        );

        // Discover all compilation units (dependencies + source paths)
        let units = discover_compilation_units(conf, project_name, src_paths, &[])?;
        tracing::debug!("Pre-warm: discovered {} units", units.len());

        if units.is_empty() {
            return Ok(0);
        }

        // Parse all units with caching - this populates the cache
        let (namespaces, _) = parse_units_with_cache(&units, false)?;
        tracing::debug!(
            "Pre-warm: cached {} namespaces from {} units",
            namespaces.len(),
            units.len()
        );

        Ok(units.len())
    }

    /// Run tests using unified AST with Hot test runner
    #[allow(clippy::too_many_arguments)]
    pub async fn run_tests_with_direct_discovery(
        pattern: Option<&str>,
        capture_output: bool,
        src_paths: &[String],
        test_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
        context_storage: Option<AHashMap<String, crate::val::Val>>,
        integration_execution: Option<(
            Arc<crate::db::DatabasePool>,
            crate::lang::event::ExecutionContext,
        )>,
        task_queue: Option<Arc<crate::queue::ProcessingQueue<crate::lang::hot::task::TaskRequest>>>,
        stream_publisher: Option<Arc<crate::stream::StreamPubSub>>,
        color: bool,
    ) -> Result<super::TestRunStatus, String> {
        // A selected, authorized context identifies integration mode, including runs
        // that do not start a task worker. Never infer shared database authority
        // from the presence of a queue or seed fixtures into a configured database.
        let is_integration = integration_execution.is_some();
        if task_queue.is_some() && !is_integration {
            return Err("Integration services require an explicit execution scope".into());
        }
        let integration_execution = match integration_execution {
            Some((db, ctx)) => {
                let ctx = Self::prepare_integration_test_context(&db, ctx, project_name).await?;
                Some((db, ctx))
            }
            None => None,
        };

        // Generate unique test ID for this test run
        let test_id = uuid::Uuid::now_v7().simple().to_string();
        let _private_artifacts = (!is_integration).then(|| {
            PrivateTestArtifacts::sweep(std::path::Path::new(".hot"));
            PrivateTestArtifacts {
                db: format!(".hot/test-{test_id}.db").into(),
                files: format!(".hot/test-files-{test_id}").into(),
            }
        });

        let (_temp_db_path, database_pool) = if let Some((db, _)) = &integration_execution {
            (None, Some(db.clone()))
        } else {
            let path = format!(".hot/test-{}.db", test_id);
            tracing::debug!("Creating temporary test database: {}", path);

            let test_conf = crate::val!({
                "db": {
                    "uri": format!("sqlite:{}", path),
                    "schema": "hot"
                }
            });

            if let Err(e) = crate::db::sqlite_template::create_migrated(
                std::path::Path::new(&path),
                &crate::lang::cache::paths::get_sqlite_template_cache_dir(),
            )
            .await
            {
                return Err(format!("Failed to run migrations on test database: {}", e));
            }

            let pool = match crate::db::create_db_pool(&test_conf).await {
                Ok(db) => Some(Arc::new(db)),
                Err(e) => {
                    return Err(format!("Failed to create test database pool: {}", e));
                }
            };
            (Some(path), pool)
        };

        // File storage: in integration mode, use the path from conf; otherwise ephemeral
        let (_temp_file_storage_path, file_storage): (
            Option<String>,
            Option<Arc<dyn crate::file_storage::FileStorage>>,
        ) = if is_integration {
            let storage = crate::file_storage::file_storage_from_config(
                conf.unwrap_or(&crate::val::Val::Null),
            )
            .await
            .map_err(|error| format!("Integration file storage initialization failed: {error}"))?;
            (None, Some(Arc::from(storage)))
        } else {
            let path = format!(".hot/test-files-{}", test_id);
            tracing::debug!("Creating temporary test file storage: {}", path);
            let storage_path = std::path::PathBuf::from(&path);
            let storage: Arc<dyn crate::file_storage::FileStorage> =
                Arc::new(crate::file_storage::LocalFileStorage::new(storage_path));
            (Some(path), Some(storage))
        };

        let test_execution_context = if let Some((_, ctx)) = &integration_execution {
            Some(ctx.clone())
        } else if let Some(db) = &database_pool {
            // Only the private ephemeral database receives standalone fixtures.
            let data = crate::db::insert_test_data(db)
                .await
                .map_err(|error| format!("Test setup failed: {error}"))?;
            Some(crate::lang::event::ExecutionContext::new(
                data.run_id,
                data.stream_id,
                crate::db::run::RunType::Run.as_id(),
                Some(data.env_id),
                Some(data.user_id),
                Some(data.org_id),
                Some(data.build_id),
            ))
        } else {
            None
        };

        let store: Option<Arc<dyn crate::store::Store>> =
            match (&database_pool, &test_execution_context) {
                (Some(pool), Some(ctx)) => {
                    let org_id = ctx
                        .org_id
                        .ok_or("Test execution requires an organization")?;
                    let env_id = ctx.env_id.ok_or("Test execution requires an environment")?;
                    let store: Arc<dyn crate::store::Store> = match pool.as_ref() {
                        crate::db::DatabasePool::Postgres(_) => Arc::new(
                            crate::store::postgres::PgStore::new(pool.clone(), org_id, env_id),
                        ),
                        crate::db::DatabasePool::Sqlite(_) => Arc::new(
                            crate::store::sqlite::SqliteStore::new(pool.clone(), org_id, env_id),
                        ),
                    };
                    Some(store)
                }
                _ => None,
            };

        // VM execution is CPU-intensive and must run on a blocking thread.
        // The runtime is configured with a 64 MB thread stack (see hot_cli
        // main) because the Hot VM is deeply recursive.
        let src_paths_clone = src_paths.to_vec();
        let test_paths_clone = test_paths.to_vec();
        let conf_clone = conf.cloned();
        let project_name_clone = project_name.map(|s| s.to_string());
        let pattern_clone = pattern.map(|s| s.to_string());

        let pipeline_result = tokio::task::spawn_blocking(move || {
            Self::run_unified_pipeline(
                &src_paths_clone,
                &test_paths_clone,
                conf_clone.as_ref(),
                project_name_clone.as_deref(),
                None,
                None,
                PipelineMode::Test {
                    pattern: pattern_clone,
                    capture_output,
                },
                None,
                test_execution_context,
                None,            // No event publisher
                context_storage, // Context storage from ctx.hot
                database_pool,
                file_storage,
                store,
                None, // No embedding provider
                task_queue,
                stream_publisher,
                color,
                None, // No warnings out
            )
        })
        .await
        .unwrap_or_else(|error| Err(format!("Task failed: {error}")));

        let result = match pipeline_result {
            Ok(crate::val::Val::Bool(true)) => Ok(super::TestRunStatus::Passed),
            Ok(crate::val::Val::Bool(false)) => Ok(super::TestRunStatus::Failed),
            Ok(crate::val::Val::Str(ref s)) if &**s == super::NO_TESTS_SENTINEL => {
                Ok(super::TestRunStatus::NoTestsDiscovered)
            }
            Ok(_) => Ok(super::TestRunStatus::Failed),
            Err(e) => Err(e),
        };

        if let Some((db, ctx)) = &integration_execution {
            let status = if matches!(result, Ok(super::TestRunStatus::Passed)) {
                crate::db::run::RunStatus::Succeeded
            } else {
                crate::db::run::RunStatus::Failed
            };
            crate::db::Run::update_stop_time_and_status(db, &ctx.run_id, None, &status)
                .await
                .map_err(|error| format!("Cannot persist integration test result: {error}"))?;
        }

        result
    }

    /// Validate the caller's selected identity against durable ownership before
    /// creating a run. SQLite needs the same explicit checks as PostgreSQL RLS.
    async fn prepare_integration_test_context(
        db: &crate::db::DatabasePool,
        mut ctx: crate::lang::event::ExecutionContext,
        project_name: Option<&str>,
    ) -> Result<crate::lang::event::ExecutionContext, String> {
        use crate::db::{Build, DatabasePool, DatabaseScope, Env, Org, Project, Run};
        let (Some(org_id), Some(env_id), Some(user_id), Some(build_id)) =
            (ctx.org_id, ctx.env_id, ctx.user_id, ctx.build_id)
        else {
            return Err("Integration execution requires an exact user, organization, environment, and build".into());
        };
        if [org_id, env_id, user_id, build_id, ctx.run_id, ctx.stream_id]
            .iter()
            .any(uuid::Uuid::is_nil)
        {
            return Err("Integration execution identifiers must be nonzero".into());
        }
        if let DatabasePool::Postgres(pool) = db
            && pool.scope().map_err(|error| error.to_string())?
                != (DatabaseScope::Environment { org_id, env_id })
        {
            return Err(
                "Integration execution requires an exact environment database scope".into(),
            );
        }
        Org::resolve_user_access(db, &org_id, &user_id)
            .await
            .map_err(|error| error.to_string())?
            .filter(|access| access.runtime_allowed)
            .ok_or("Integration user cannot execute in the selected organization")?;
        let env = Env::get_env_uncached(db, &env_id)
            .await
            .map_err(|error| error.to_string())?;
        if env.org_id != org_id || !env.active {
            return Err(
                "Integration environment is inactive or belongs to another organization".into(),
            );
        }
        let project_name = project_name.ok_or("Integration execution requires a project")?;
        let project = Project::get_project_by_env_and_name(db, &env_id, project_name)
            .await
            .map_err(|error| error.to_string())?
            .filter(|project| project.active)
            .ok_or("Integration project is not active in the selected environment")?;
        let build = Build::get_live_build_by_project(db, &project.project_id)
            .await
            .map_err(|error| error.to_string())?
            .filter(|build| build.build_id == build_id)
            .ok_or("Integration build is not the selected environment's current live build")?;
        ctx.env_name = Some(env.name);
        ctx.project_id = Some(project.project_id);
        ctx.project_name = Some(project.name);
        ctx.build_hash = Some(build.hash);
        ctx.run_type_id = crate::db::run::RunType::Run.as_id();
        Run::insert_run(
            db,
            &ctx.run_id,
            &env_id,
            &ctx.stream_id,
            Some(&build_id),
            ctx.run_type_id,
            None,
            &user_id,
            None,
            None,
        )
        .await
        .map_err(|error| format!("Cannot persist integration run before execution: {error}"))?;
        Ok(ctx)
    }

    fn eval_namespace(execution_context: Option<&crate::lang::event::ExecutionContext>) -> String {
        let id = execution_context
            .map(|ctx| ctx.run_id.to_string())
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        let compact = id.replace('-', "");
        let short_id = compact
            .get(compact.len().saturating_sub(12)..)
            .unwrap_or(&compact);
        format!("::hot::$run::run-{}", short_id)
    }

    /// Compile and execute an eval snippet by extending a complete compiler
    /// seed. Both cached eval and compile-plus-artifacts eval use this path.
    pub(super) fn execute_eval_extension(
        code: &str,
        seed: crate::lang::compiler::CompilerSeed,
        base_ast: &crate::lang::ast::Program,
        mut options: EvalRuntimeOptions<'_>,
    ) -> Result<crate::val::Val, String> {
        let eval_ns = Self::eval_namespace(options.execution_context.as_ref());
        let eval_source = format!("{} ns\n{}", eval_ns, code);
        let eval_ast =
            crate::lang::parser::parse_hot_file(&eval_source, "<eval>").map_err(|e| {
                match e.format_error(&eval_source, options.color) {
                    Some(formatted) => format!("Parse errors:\n{}", formatted),
                    None => format!("Parse errors:\nParse error in eval code: {}", e),
                }
            })?;

        let mut merged_ast = base_ast.clone();
        for (ns_path, namespace) in eval_ast.namespaces.clone() {
            merge_namespace(
                &mut merged_ast.namespaces,
                ns_path,
                namespace,
                NsMergePolicy::Shadow,
            )?;
        }

        let mut compiler = crate::lang::compiler::Compiler::from_seed(seed);
        compiler.set_current_file(std::path::PathBuf::from("<eval>"), eval_source);
        compiler
            .compile_extension(&mut merged_ast, &eval_ast)
            .map_err(|errors| {
                format!(
                    "Compile-time errors found:\n{}",
                    errors.format_error(options.color)
                )
            })?;

        if let Some(out) = options.warnings_out.as_deref_mut() {
            *out = compiler.take_diagnostics();
        }

        let call_lib_errors = compiler.get_call_lib_errors();
        if !call_lib_errors.is_empty() {
            return Err(format!(
                "Compile-time errors found:\n{}",
                call_lib_errors.join("\n")
            ));
        }

        // Run the exact same handler/schedule/ctx/box pre-flight as the full
        // Execute pipeline, but against the merged base + eval AST.
        let (ctx_requirements, _) = Self::validate_compiled_program(
            &mut compiler,
            &merged_ast,
            options.conf,
            Self::runtime_context_validation_policy(
                options.context_storage.as_ref(),
                eval_ast
                    .namespaces
                    .keys()
                    .map(|ns| ns.to_string())
                    .collect(),
            ),
            options.color,
        )?;

        // Rebuild from the merged AST so eval-defined and shadowed functions
        // are visible without dropping cached base entries.
        let _tool_scope = crate::lang::hot::internal_mcp::ThreadRegistryGuard::install(
            compiler.build_tool_specs(&merged_ast),
        );
        let _skill_scope = crate::lang::hot::internal_skill::ThreadRegistryGuard::install(
            Arc::new(compiler.build_skill_specs(&merged_ast)),
        );

        let mut vm = crate::lang::runtime::vm::VirtualMachine::new(
            compiler.get_program_arc(),
            Some(Arc::new(crate::lang::ast::HotAst::from_program(merged_ast))),
            compiler.get_function_mapping_arc(),
            compiler.get_core_functions_arc(),
            compiler.get_type_implementations_arc(),
            compiler.get_core_variables_arc(),
            options.conf.cloned(),
        );

        if let Some(emitter) = options.emitter {
            vm.set_emitter(emitter);
        }
        if let Some(execution_context) = options.execution_context {
            vm.set_execution_context(execution_context);
        }
        if let Some(event_publisher) = options.event_publisher {
            vm.set_event_publisher(event_publisher);
        }
        if let Some(context_storage) = options.context_storage {
            vm.context_storage = context_storage;
        }
        vm.apply_ctx_defaults(ctx_requirements.all_defaults());
        vm.secret_keys = ctx_requirements.all_secret_keys();
        vm.sync_secret_keys_to_execution_context();

        if let Some(database_pool) = options.database_pool {
            vm.set_database_pool(database_pool);
        }
        if let Some(file_storage) = options.file_storage {
            vm.set_file_storage(file_storage);
        }
        if let Some(store) = options.store {
            vm.set_store(store);
        }
        if let Some(embedding_provider) = options.embedding_provider {
            vm.set_embedding_provider(embedding_provider);
        }
        if let Some(task_queue) = options.task_queue {
            vm.set_task_queue(task_queue);
        }
        if let Some(stream_publisher) = options.stream_publisher {
            vm.set_stream_publisher(stream_publisher);
        }

        let execute_result = vm
            .execute()
            .map_err(|e| format!("Failed to execute extended bytecode: {}", e))?;
        if let Some(terminal_value) = Self::terminal_value_from_vm_state(&vm) {
            return Ok(terminal_value);
        }

        // The eval namespace is known before execution. Looking it up directly
        // avoids returning a base namespace's value when module initialization
        // changes the VM's current namespace, and preserves a legitimate Null.
        Ok(vm
            .get_namespace_vars(Some(&eval_ns))
            .and_then(|vars| vars.iter().next_back().map(|(_, value)| value.clone()))
            .unwrap_or(execute_result))
    }

    /// Execute eval code using cached bytecode and its compiler registries.
    /// This compatibility wrapper keeps the original public API; engine paths
    /// that have additional runtime providers use the shared helper directly.
    #[allow(clippy::too_many_arguments)]
    pub fn eval_code_with_cached_bytecode(
        code: &str,
        cached: Arc<crate::lang::cache::bytecode_cache::CachedBytecode>,
        conf: Option<&crate::val::Val>,
        emitter: Option<Arc<dyn crate::lang::emitter::EngineEventEmitter>>,
        execution_context: Option<crate::lang::event::ExecutionContext>,
        event_publisher: Option<Arc<dyn crate::lang::event::EventPublisher>>,
        context_storage: Option<AHashMap<String, crate::val::Val>>,
        database_pool: Option<Arc<crate::db::DatabasePool>>,
        stream_publisher: Option<Arc<crate::stream::StreamPubSub>>,
    ) -> Result<crate::val::Val, String> {
        let seed = crate::lang::compiler::Compiler::seed_from_compiled(
            (*cached.program).clone(),
            (*cached.function_mapping).clone(),
            (*cached.core_functions).clone(),
            (*cached.type_implementations).clone(),
            crate::lang::compiler::core_registry::extract_core_variables_from_ast(
                &cached.ast_program,
            ),
            &cached.ast_program,
        );
        Self::execute_eval_extension(
            code,
            seed,
            &cached.ast_program,
            EvalRuntimeOptions {
                conf,
                emitter,
                execution_context,
                event_publisher,
                context_storage,
                database_pool,
                file_storage: None,
                store: None,
                embedding_provider: None,
                task_queue: None,
                stream_publisher,
                color: false,
                warnings_out: None,
            },
        )
    }

    /// Call a function directly with Val arguments using cached bytecode (no code parsing!)
    /// This is much faster than eval_code_with_cached_bytecode when you have Val arguments
    /// because it skips parsing and compilation entirely.
    /// Takes Arc<CachedBytecode> to avoid expensive clones on repeated calls.
    #[allow(clippy::too_many_arguments)]
    pub fn call_function_with_cached_bytecode(
        function_name: &str,
        args: &[crate::val::Val],
        cached: Arc<crate::lang::cache::bytecode_cache::CachedBytecode>,
        conf: Option<&crate::val::Val>,
        emitter: Option<Arc<dyn crate::lang::emitter::EngineEventEmitter>>,
        execution_context: Option<crate::lang::event::ExecutionContext>,
        event_publisher: Option<Arc<dyn crate::lang::event::EventPublisher>>,
        context_storage: Option<AHashMap<String, crate::val::Val>>,
        database_pool: Option<Arc<crate::db::DatabasePool>>,
        stream_publisher: Option<Arc<crate::stream::StreamPubSub>>,
        task_queue: Option<Arc<crate::queue::ProcessingQueue<crate::lang::hot::task::TaskRequest>>>,
        file_storage: Option<Arc<dyn crate::file_storage::FileStorage>>,
        store: Option<Arc<dyn crate::store::Store>>,
        embedding_provider: Option<Arc<dyn crate::store::embedding::EmbeddingProvider>>,
        external_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<crate::val::Val, String> {
        let timing_id = execution_context
            .as_ref()
            .map(|ctx| ctx.run_id.as_simple().to_string())
            .unwrap_or_else(|| function_name.to_string());
        let total_started = std::time::Instant::now();
        tracing::debug!(
            "Calling function '{}' directly with {} args (skipping parsing entirely!)",
            function_name,
            args.len()
        );

        let cached_artifacts_started = std::time::Instant::now();
        // Use runtime-ready shared artifacts directly (no extension needed).
        let function_mapping = Arc::clone(&cached.function_mapping);
        let core_functions = Arc::clone(&cached.core_functions);
        let type_implementations = Arc::clone(&cached.type_implementations);
        let program = Arc::clone(&cached.program);
        let instruction_count = program.entry_point.len();
        let hot_ast = Arc::clone(&cached.hot_ast);
        let core_variables = Arc::clone(&cached.runtime_core_variables);
        tracing::debug!(
            "TIMING [{}]: vm_cached_artifacts_setup: {:?}",
            timing_id,
            cached_artifacts_started.elapsed()
        );

        tracing::debug!(
            "✓ Using cached bytecode directly ({} instructions, {} core vars)",
            instruction_count,
            core_variables.len()
        );

        // Create VM with the cached program
        let vm_create_started = std::time::Instant::now();
        let mut vm = crate::lang::runtime::vm::VirtualMachine::new(
            program,
            Some(hot_ast),
            function_mapping,
            core_functions,
            type_implementations,
            core_variables,
            conf.cloned(),
        );
        if let Some(token) = external_cancel {
            vm.set_external_cancel(token);
        }
        tracing::debug!(
            "TIMING [{}]: vm_create: {:?}",
            timing_id,
            vm_create_started.elapsed()
        );

        let vm_services_started = std::time::Instant::now();
        // Set context storage, database, event publisher, and stream publisher BEFORE initialization
        // (these don't trigger run recording)
        if let Some(context_storage) = context_storage {
            vm.context_storage = context_storage;
        }

        // Extract ctx requirements via call graph and apply defaults + secret keys
        vm.apply_ctx_defaults(
            cached
                .runtime_ctx_defaults
                .iter()
                .map(|(key, default_val)| (key.clone(), default_val.clone())),
        );
        vm.secret_keys = cached.runtime_secret_keys.as_ref().clone();
        vm.sync_secret_keys_to_execution_context();

        if let Some(db_pool) = database_pool {
            vm.set_database_pool(db_pool);
        }
        if let Some(storage) = file_storage {
            vm.set_file_storage(storage);
        }
        if let Some(event_publisher) = &event_publisher {
            vm.set_event_publisher(Arc::clone(event_publisher));
        }
        if let Some(publisher) = &stream_publisher {
            vm.set_stream_publisher(Arc::clone(publisher));
        }
        if let Some(tq) = task_queue {
            vm.set_task_queue(tq);
        }
        if let Some(s) = store {
            vm.set_store(s);
        }
        if let Some(ep) = embedding_provider {
            vm.set_embedding_provider(ep);
        }
        tracing::debug!(
            "TIMING [{}]: vm_services_setup: {:?}",
            timing_id,
            vm_services_started.elapsed()
        );

        // Install tool/skill spec registries from the cached bytecode
        // BEFORE module-init runs. Module-level statements like
        // `agent-tools [::tool/from-fn(::ns/fn, ...)]` call
        // `::hot::internal::mcp/schema-from-fn` which reads the
        // execution-scoped registry; without this hydration, cache
        // hits in fresh worker processes (and zip-build deployments)
        // would error out with
        // `no schema registered for '...'`.
        let registry_started = std::time::Instant::now();
        let _tool_scope =
            crate::lang::hot::internal_mcp::ThreadRegistryGuard::install(cached.tool_specs.clone());
        let _skill_scope = crate::lang::hot::internal_skill::ThreadRegistryGuard::install(
            Arc::clone(&cached.skill_specs),
        );
        tracing::debug!(
            "TIMING [{}]: vm_registry_install: {:?}",
            timing_id,
            registry_started.elapsed()
        );

        // Canonical authority and admission apply to module initialization too;
        // leaving the emitter absent still avoids recording a separate init run.
        if let Some(ref context) = execution_context {
            vm.set_execution_context(context.clone());
        }
        let module_init_started = std::time::Instant::now();
        vm.attach_cached_dispatch_tables(
            cached.sorted_function_key_indices(),
            cached.native_core_shadows(),
        );
        let init_plan = cached.static_init_plan();
        Self::initialize_cached_run(&mut vm, init_plan, emitter.as_ref())?;
        tracing::debug!(
            "TIMING [{}]: vm_module_init_execute: {:?} (static={}, dynamic={})",
            timing_id,
            module_init_started.elapsed(),
            init_plan.static_instruction_count,
            init_plan.dynamic_instruction_count,
        );

        // NOW set up the emitter for the function call. The execution context
        // stays as module initialization left it: resetting it would drop the
        // secret hashes initialization recorded, and leave values unmasked.
        let emitter_for_run = emitter.clone();
        let run_context_started = std::time::Instant::now();
        if let Some(ref em) = emitter {
            vm.set_emitter(Arc::clone(em));
        }
        vm.sync_secret_keys_to_execution_context();
        tracing::debug!(
            "TIMING [{}]: vm_run_context_setup: {:?}",
            timing_id,
            run_context_started.elapsed()
        );

        // Call the function directly - this is the actual "run" we want to record
        tracing::debug!(
            "Calling function '{}' with Val arguments directly",
            function_name
        );

        let function_call_started = std::time::Instant::now();
        let result = vm
            .call_function_bypassing_unified_lookup(function_name, args)
            .and_then(|value| {
                vm.check_not_cut_off()?;
                value
                    .to_checked_json("run result")
                    .map_err(crate::lang::runtime::vm::VmError::runtime)?;
                Ok(value)
            });
        tracing::debug!(
            "TIMING [{}]: vm_function_call: {:?}",
            timing_id,
            function_call_started.elapsed()
        );

        // Emit run:stop, run:fail, or run:cancel manually based on result and VM state
        let terminal_emit_started = std::time::Instant::now();
        let execution_context_for_run = vm.get_execution_context().clone();
        match &result {
            Ok(result_val) => {
                if let Some(failure_state) = vm.get_failure() {
                    if let (Some(emitter), Some(execution_context)) =
                        (&emitter_for_run, &execution_context_for_run)
                    {
                        let event = crate::lang::emitter::EngineEvent::run_fail(
                            execution_context,
                            failure_state.data,
                        );
                        emitter.emit(event);
                    }
                } else if vm.has_cancelled() {
                    if let (Some(cancellation_state), Some(emitter), Some(execution_context)) = (
                        vm.get_cancellation(),
                        &emitter_for_run,
                        &execution_context_for_run,
                    ) {
                        let event = crate::lang::emitter::EngineEvent::run_cancel(
                            execution_context,
                            cancellation_state.data,
                        );
                        emitter.emit(event);
                    }
                } else if result_val.is_err() {
                    // Result is a Result.Err type - emit run:fail event
                    if let (Some(emitter), Some(execution_context)) =
                        (&emitter_for_run, &execution_context_for_run)
                    {
                        // Extract the error value from Result.Err
                        let failure = if let Some(err_val) = result_val.unwrap_err() {
                            // Check if err_val already has terminal Failure structure
                            if let crate::val::Val::Map(m) = err_val {
                                if m.contains_key(&crate::val::Val::from("msg"))
                                    || m.contains_key(&crate::val::Val::from("err"))
                                {
                                    err_val.clone()
                                } else {
                                    crate::val!({
                                        "msg": format!("{}", err_val),
                                        "err": err_val.clone()
                                    })
                                }
                            } else {
                                crate::val!({
                                    "msg": format!("{}", err_val),
                                    "err": err_val.clone()
                                })
                            }
                        } else {
                            crate::val!({
                                "msg": "Unknown error",
                                "err": result_val.clone()
                            })
                        };
                        let event =
                            crate::lang::emitter::EngineEvent::run_fail(execution_context, failure);
                        emitter.emit(event);
                        tracing::debug!(
                            "Engine: Emitting run:fail for Result.Err in direct function call run_id={}",
                            execution_context.run_id
                        );
                    }
                } else if result_val.is_cancelled() {
                    // Result is a Cancellation type - emit run:cancel event
                    if let (Some(emitter), Some(execution_context)) =
                        (&emitter_for_run, &execution_context_for_run)
                    {
                        let event = crate::lang::emitter::EngineEvent::run_cancel(
                            execution_context,
                            result_val.clone(),
                        );
                        emitter.emit(event);
                        tracing::debug!(
                            "Engine: Emitting run:cancel for Cancellation in direct function call run_id={}",
                            execution_context.run_id
                        );
                    }
                } else {
                    // Success: emit run:stop event
                    if let (Some(emitter), Some(execution_context)) =
                        (&emitter_for_run, &execution_context_for_run)
                    {
                        // Unwrap ::hot::type/Result.Ok if present
                        let unwrapped_result = if result_val.is_ok() {
                            result_val
                                .unwrap_ok()
                                .cloned()
                                .unwrap_or_else(|| result_val.clone())
                        } else {
                            result_val.clone()
                        };
                        let stop_event = crate::lang::emitter::EngineEvent::run_stop(
                            execution_context,
                            unwrapped_result,
                        );
                        emitter.emit(stop_event);
                        tracing::debug!(
                            "Engine: Emitting run:stop for direct function call run_id={}",
                            execution_context.run_id
                        );
                    }
                }
            }
            Err(e) => {
                if let Some(failure_state) = vm.get_failure() {
                    if let (Some(emitter), Some(execution_context)) =
                        (&emitter_for_run, &execution_context_for_run)
                    {
                        let fail_event = crate::lang::emitter::EngineEvent::run_fail(
                            execution_context,
                            failure_state.data,
                        );
                        emitter.emit(fail_event);
                    }
                } else if vm.has_cancelled() {
                    if let (Some(cancellation_state), Some(emitter), Some(execution_context)) = (
                        vm.get_cancellation(),
                        &emitter_for_run,
                        &execution_context_for_run,
                    ) {
                        let cancel_event = crate::lang::emitter::EngineEvent::run_cancel(
                            execution_context,
                            cancellation_state.data,
                        );
                        emitter.emit(cancel_event);
                    }
                } else if let (Some(emitter), Some(execution_context)) =
                    (&emitter_for_run, &execution_context_for_run)
                {
                    let fail_event = crate::lang::emitter::EngineEvent::run_fail(
                        execution_context,
                        crate::val::Val::from(e.to_string()),
                    );
                    emitter.emit(fail_event);
                    tracing::debug!(
                        "Engine: Emitting run:fail for direct function call run_id={}",
                        execution_context.run_id
                    );
                }
            }
        }
        tracing::debug!(
            "TIMING [{}]: vm_terminal_emit: {:?}",
            timing_id,
            terminal_emit_started.elapsed()
        );

        let final_result_started = std::time::Instant::now();
        let final_result = if let Some(terminal_value) = Self::terminal_value_from_vm_state(&vm) {
            terminal_value
        } else {
            result.map_err(|e| format!("Failed to call function '{}': {}", function_name, e))?
        };
        tracing::debug!(
            "TIMING [{}]: vm_final_result: {:?}",
            timing_id,
            final_result_started.elapsed()
        );

        tracing::debug!("Direct function call completed successfully (no parsing overhead!)");
        tracing::debug!(
            "TIMING [{}]: call_function_with_cached_bytecode_internal_total: {:?}",
            timing_id,
            total_started.elapsed()
        );
        Ok(final_result)
    }

    /// Like `call_function_with_cached_bytecode`, but also wires a task receive
    /// channel onto the VM for `::hot::task/receive()` support.
    #[allow(clippy::too_many_arguments)]
    pub fn call_function_with_cached_bytecode_and_task(
        function_name: &str,
        args: &[crate::val::Val],
        cached: Arc<crate::lang::cache::bytecode_cache::CachedBytecode>,
        conf: Option<&crate::val::Val>,
        emitter: Option<Arc<dyn crate::lang::emitter::EngineEventEmitter>>,
        execution_context: Option<crate::lang::event::ExecutionContext>,
        event_publisher: Option<Arc<dyn crate::lang::event::EventPublisher>>,
        context_storage: Option<AHashMap<String, crate::val::Val>>,
        database_pool: Option<Arc<crate::db::DatabasePool>>,
        stream_publisher: Option<Arc<crate::stream::StreamPubSub>>,
        task_receiver: Option<
            Arc<parking_lot::Mutex<tokio::sync::mpsc::Receiver<crate::val::Val>>>,
        >,
        task_queue: Option<Arc<crate::queue::ProcessingQueue<crate::lang::hot::task::TaskRequest>>>,
        file_storage: Option<Arc<dyn crate::file_storage::FileStorage>>,
        store: Option<Arc<dyn crate::store::Store>>,
        embedding_provider: Option<Arc<dyn crate::store::embedding::EmbeddingProvider>>,
        external_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
        task_id: Option<uuid::Uuid>,
    ) -> Result<crate::val::Val, String> {
        // Build VM identically to the base method
        let function_mapping = Arc::clone(&cached.function_mapping);
        let core_functions = Arc::clone(&cached.core_functions);
        let type_implementations = Arc::clone(&cached.type_implementations);
        let program = Arc::clone(&cached.program);
        let hot_ast = Arc::clone(&cached.hot_ast);
        let core_variables = Arc::clone(&cached.runtime_core_variables);

        let mut vm = crate::lang::runtime::vm::VirtualMachine::new(
            program,
            Some(hot_ast),
            function_mapping,
            core_functions,
            type_implementations,
            core_variables,
            conf.cloned(),
        );

        if let Some(context_storage) = context_storage {
            vm.context_storage = context_storage;
        }

        vm.apply_ctx_defaults(
            cached
                .runtime_ctx_defaults
                .iter()
                .map(|(key, default_val)| (key.clone(), default_val.clone())),
        );
        vm.secret_keys = cached.runtime_secret_keys.as_ref().clone();
        vm.sync_secret_keys_to_execution_context();

        if let Some(db_pool) = database_pool {
            vm.set_database_pool(db_pool);
        }
        if let Some(storage) = file_storage {
            vm.set_file_storage(storage);
        }
        if let Some(event_publisher) = &event_publisher {
            vm.set_event_publisher(Arc::clone(event_publisher));
        }
        if let Some(publisher) = &stream_publisher {
            vm.set_stream_publisher(Arc::clone(publisher));
        }

        // Wire up task receive channel
        if let Some(rx) = task_receiver {
            vm.set_task_receiver(rx);
        }
        if let Some(tq) = task_queue {
            vm.set_task_queue(tq);
        }
        if let Some(s) = store {
            vm.set_store(s);
        }
        if let Some(ep) = embedding_provider {
            vm.set_embedding_provider(ep);
        }
        if let Some(token) = external_cancel {
            vm.set_external_cancel(token);
        }
        if let Some(tid) = task_id {
            vm.set_task_id(tid);
        }

        // Install tool/skill spec registries from cached bytecode
        // before module-init runs. Same rationale as
        // `call_function_with_cached_bytecode`.
        let _tool_scope =
            crate::lang::hot::internal_mcp::ThreadRegistryGuard::install(cached.tool_specs.clone());
        let _skill_scope = crate::lang::hot::internal_skill::ThreadRegistryGuard::install(
            Arc::clone(&cached.skill_specs),
        );

        // Canonical authority and admission apply to module initialization too;
        // leaving the emitter absent still avoids recording a separate init run.
        if let Some(ref context) = execution_context {
            vm.set_execution_context(context.clone());
        }
        vm.attach_cached_dispatch_tables(
            cached.sorted_function_key_indices(),
            cached.native_core_shadows(),
        );
        let init_plan = cached.static_init_plan();
        Self::initialize_cached_run(&mut vm, init_plan, emitter.as_ref())?;

        // Set the emitter for the function call; keep the execution context
        // module initialization left, with its secret hashes.
        let emitter_for_run = emitter.clone();
        if let Some(ref em) = emitter {
            vm.set_emitter(Arc::clone(em));
        }
        vm.sync_secret_keys_to_execution_context();

        let result = vm
            .call_function_bypassing_unified_lookup(function_name, args)
            .and_then(|value| {
                vm.check_not_cut_off()?;
                value
                    .to_checked_json("run result")
                    .map_err(crate::lang::runtime::vm::VmError::runtime)?;
                Ok(value)
            });

        // Secret values can be discovered during the function itself.
        let execution_context_for_run = vm.get_execution_context().clone();
        // Emit run:stop/fail/cancel
        match &result {
            Ok(result_val) => {
                if let Some(failure_state) = vm.get_failure() {
                    if let (Some(emitter), Some(execution_context)) =
                        (&emitter_for_run, &execution_context_for_run)
                    {
                        let fail_event = crate::lang::emitter::EngineEvent::run_fail(
                            execution_context,
                            failure_state.data,
                        );
                        emitter.emit(fail_event);
                    }
                } else if vm.has_cancelled() {
                    if let (Some(cancellation_state), Some(emitter), Some(execution_context)) = (
                        vm.get_cancellation(),
                        &emitter_for_run,
                        &execution_context_for_run,
                    ) {
                        let cancel_event = crate::lang::emitter::EngineEvent::run_cancel(
                            execution_context,
                            cancellation_state.data,
                        );
                        emitter.emit(cancel_event);
                    }
                } else if result_val.is_err() {
                    if let (Some(emitter), Some(execution_context)) =
                        (&emitter_for_run, &execution_context_for_run)
                    {
                        let failure = if let Some(err_val) = result_val.unwrap_err() {
                            crate::val!({
                                "msg": format!("{}", err_val),
                                "err": err_val.clone()
                            })
                        } else {
                            crate::val!({"msg": "Unknown error"})
                        };
                        let fail_event =
                            crate::lang::emitter::EngineEvent::run_fail(execution_context, failure);
                        emitter.emit(fail_event);
                    }
                } else if let (Some(emitter), Some(execution_context)) =
                    (&emitter_for_run, &execution_context_for_run)
                {
                    let unwrapped_result = if result_val.is_ok() {
                        result_val
                            .unwrap_ok()
                            .cloned()
                            .unwrap_or_else(|| result_val.clone())
                    } else {
                        result_val.clone()
                    };
                    let stop_event = crate::lang::emitter::EngineEvent::run_stop(
                        execution_context,
                        unwrapped_result,
                    );
                    emitter.emit(stop_event);
                }
            }
            Err(e) => {
                if let Some(failure_state) = vm.get_failure() {
                    if let (Some(emitter), Some(execution_context)) =
                        (&emitter_for_run, &execution_context_for_run)
                    {
                        let fail_event = crate::lang::emitter::EngineEvent::run_fail(
                            execution_context,
                            failure_state.data,
                        );
                        emitter.emit(fail_event);
                    }
                } else if vm.has_cancelled() {
                    if let (Some(cancellation_state), Some(emitter), Some(execution_context)) = (
                        vm.get_cancellation(),
                        &emitter_for_run,
                        &execution_context_for_run,
                    ) {
                        let cancel_event = crate::lang::emitter::EngineEvent::run_cancel(
                            execution_context,
                            cancellation_state.data,
                        );
                        emitter.emit(cancel_event);
                    }
                } else if let (Some(emitter), Some(execution_context)) =
                    (&emitter_for_run, &execution_context_for_run)
                {
                    let fail_event = crate::lang::emitter::EngineEvent::run_fail(
                        execution_context,
                        crate::val::Val::from(e.to_string()),
                    );
                    emitter.emit(fail_event);
                }
            }
        }

        if let Some(terminal_value) = Self::terminal_value_from_vm_state(&vm) {
            Ok(terminal_value)
        } else {
            result.map_err(|e| format!("Failed to call function '{}': {}", function_name, e))
        }
    }

    /// Compile project sources and return artifacts without executing any code
    /// This is useful for the worker cache miss path - compile once, then call functions directly
    #[allow(clippy::too_many_arguments)]
    pub fn compile_project_for_cache(
        src_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
        emitter: Option<Arc<dyn crate::lang::emitter::EngineEventEmitter>>,
        execution_context: Option<crate::lang::event::ExecutionContext>,
        event_publisher: Option<Arc<dyn crate::lang::event::EventPublisher>>,
        context_storage: Option<AHashMap<String, crate::val::Val>>,
        database_pool: Option<Arc<crate::db::DatabasePool>>,
        stream_publisher: Option<Arc<crate::stream::StreamPubSub>>,
    ) -> Result<(crate::val::Val, CompilationArtifacts), String> {
        tracing::debug!(
            "Compiling project for cache (no eval code): {:?}",
            project_name
        );

        // Stop after compilation; module initialization requires runtime authority.
        let result = Self::run_unified_pipeline_artifacts_internal(
            src_paths,
            &[], // No test paths for event handlers
            conf,
            project_name,
            None, // No target file
            None, // NO eval code - this is the key difference!
            emitter,
            execution_context,
            event_publisher,
            context_storage,
            database_pool,
            None, // No file storage
            stream_publisher,
            None, // No store
            None, // No embedding provider
            false,
            false, // Never execute module initializers while populating a cache.
        )?;

        match result.artifacts {
            Some(artifacts) => {
                tracing::debug!(
                    "✓ Project compiled with {} functions",
                    artifacts.function_mapping.len()
                );
                Ok((result.result, artifacts))
            }
            None => Err("Failed to get compilation artifacts".to_string()),
        }
    }

    /// Compile source files and save bytecode to a specific cache location.
    /// This is used to pre-compile bundles after extraction so routing can find functions immediately.
    ///
    /// Parameters:
    /// - src_paths: Source paths to compile
    /// - cache: The BytecodeCache to save to
    /// - project_name: Project name for cache key calculation (should match bundle manifest)
    /// - manifest_cache_key: Optional cache key from manifest (if provided, use this instead of calculating)
    /// - manifest_file_hashes: Optional file hashes from manifest (if provided, use these for metadata)
    /// - conf: Optional project config for dependency resolution (needed for live builds)
    pub fn compile_to_cache(
        src_paths: &[String],
        cache: &crate::lang::cache::bytecode_cache::BytecodeCache,
        project_name: &str,
        manifest_cache_key: Option<&str>,
        manifest_file_hashes: Option<Vec<crate::lang::cache::bytecode_cache::FileHash>>,
        conf: Option<&crate::val::Val>,
    ) -> Result<(), String> {
        tracing::debug!(
            "Pre-compiling {} source paths to cache for project '{}'",
            src_paths.len(),
            project_name
        );

        // For live builds, pass conf and project_name so dependencies can be resolved.
        // For bundle builds, pass None (deps are pre-bundled in src_paths).
        let compile_project_name: Option<&str> = if conf.is_some() {
            Some(project_name)
        } else {
            None
        };

        // Compile the project
        let (_, artifacts) = Self::compile_project_for_cache(
            src_paths,
            conf,
            compile_project_name,
            None, // No emitter
            None, // No execution context
            None, // No event publisher
            None, // No context storage
            None, // No database
            None, // No stream publisher
        )?;

        // Use manifest cache key if provided, otherwise calculate
        let (cache_key, file_hashes) = if let Some(key) = manifest_cache_key {
            let hashes = manifest_file_hashes.unwrap_or_default();
            (key.to_string(), hashes)
        } else {
            // Calculate cache key from source files
            let mut all_source_files = Vec::new();
            for src_path in src_paths {
                if let Ok(files) = Self::discover_hot_files(src_path) {
                    all_source_files.extend(files);
                }
            }

            let hashes =
                crate::lang::cache::bytecode_cache::BytecodeCache::hash_files(&all_source_files)
                    .map_err(|e| format!("Failed to hash files: {}", e))?;

            let key = crate::lang::cache::bytecode_cache::BytecodeCache::calculate_cache_key(
                project_name,
                &hashes,
            )?;
            (key, hashes)
        };

        // Create metadata
        let metadata = crate::lang::cache::bytecode_cache::CacheMetadata {
            project_name: project_name.to_string(),
            hot_version: crate::build_info::VERSION.to_string(),
            git_sha: crate::build_info::GIT_SHA.to_string(),
            cache_format_version: crate::hasher::CacheType::Bytecode.format_version(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
            file_hashes,
            cache_key: cache_key.clone(),
        };

        // Build CachedBytecode (including tool/skill spec registries and
        // call-graph ctx requirements) once and persist it without cloning.
        let cached = Self::artifacts_to_cached_bytecode_with_metadata(metadata, artifacts);
        cache.save_cached(&cache_key, cached)?;

        tracing::debug!(
            "Pre-compiled bytecode saved to cache with key {}",
            &cache_key[..12.min(cache_key.len())]
        );
        Ok(())
    }

    /// Convert CompilationArtifacts plus cache metadata into a runtime-ready
    /// [`CachedBytecode`] without cloning any compiled structures.
    pub fn artifacts_to_cached_bytecode_with_metadata(
        metadata: crate::lang::cache::bytecode_cache::CacheMetadata,
        artifacts: CompilationArtifacts,
    ) -> Arc<crate::lang::cache::bytecode_cache::CachedBytecode> {
        // Bake the tool/skill spec registries onto the CachedBytecode so
        // downstream `call_function_with_cached_bytecode` calls and
        // persisted cache hits can install them without recompiling.
        let spec_compiler = crate::lang::compiler::Compiler::new();
        let tool_specs =
            crate::lang::compiler::artifact_extraction::tool_specs_of(&artifacts.hot_ast.program);
        let skill_specs = spec_compiler.build_skill_specs(&artifacts.hot_ast.program);

        Arc::new(crate::lang::cache::bytecode_cache::CachedBytecode::new(
            metadata,
            crate::lang::cache::bytecode_cache::CachedBytecodeArtifacts {
                program: artifacts.program,
                function_mapping: artifacts.function_mapping,
                core_functions: artifacts.core_functions,
                type_implementations: artifacts.type_implementations,
                hot_ast: artifacts.hot_ast,
                tool_specs,
                skill_specs,
            },
        ))
    }

    /// Convert CompilationArtifacts to CachedBytecode for use with call_function_with_cached_bytecode
    /// This creates a minimal CacheMetadata since we're not actually caching, just executing
    /// Returns Arc<CachedBytecode> to match the expected parameter type
    pub fn artifacts_to_cached_bytecode(
        artifacts: CompilationArtifacts,
    ) -> Arc<crate::lang::cache::bytecode_cache::CachedBytecode> {
        // Create minimal metadata for immediate execution (not for caching)
        let metadata = crate::lang::cache::bytecode_cache::CacheMetadata {
            project_name: String::new(),
            hot_version: crate::build_info::VERSION.to_string(),
            git_sha: crate::build_info::GIT_SHA.to_string(),
            cache_format_version: crate::hasher::CacheType::Bytecode.format_version(),
            created_at: 0,
            file_hashes: vec![],
            cache_key: String::new(),
        };

        Self::artifacts_to_cached_bytecode_with_metadata(metadata, artifacts)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn private_test_cleanup_preserves_recent_and_user_databases() {
        let directory = tempfile::tempdir().unwrap();
        let old = directory
            .path()
            .join(format!("test-{}.db", uuid::Uuid::now_v7().simple()));
        let recent = directory
            .path()
            .join(format!("test-{}.db", uuid::Uuid::now_v7().simple()));
        let configured = directory.path().join("test-my-project.db");
        let lock = |db: &std::path::Path| {
            std::path::PathBuf::from(format!("{}.migrate.lock", db.display()))
        };
        let (old_lock, recent_lock, configured_lock) =
            (lock(&old), lock(&recent), lock(&configured));
        for path in [
            &old,
            &recent,
            &configured,
            &old_lock,
            &recent_lock,
            &configured_lock,
        ] {
            std::fs::write(path, "fixture").unwrap();
        }
        let week_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 24 * 3600);
        crate::lang::cache::set_mtime(&old, week_ago).unwrap();
        crate::lang::cache::set_mtime(&configured, week_ago).unwrap();
        crate::lang::cache::set_mtime(&old_lock, week_ago).unwrap();
        crate::lang::cache::set_mtime(&configured_lock, week_ago).unwrap();
        super::PrivateTestArtifacts::sweep(directory.path());
        assert!(!old.exists());
        assert!(recent.exists());
        assert!(configured.exists());
        assert!(!old_lock.exists());
        assert!(recent_lock.exists());
        assert!(configured_lock.exists());
        let artifacts = super::PrivateTestArtifacts {
            db: recent.clone(),
            files: directory.path().join("files"),
        };
        drop(artifacts);
        assert!(!recent.exists());
        assert!(!recent_lock.exists());
    }
    use super::*;
    use crate::lang::ast::HotAst;
    use crate::lang::compiler::Compiler;
    use crate::lang::parser;
    use crate::val::Val;

    fn cached_bytecode_for(
        source: &str,
    ) -> Arc<crate::lang::cache::bytecode_cache::CachedBytecode> {
        let mut compiler = Compiler::new();
        let mut ast_program = parser::parse_hot(source).expect("test source should parse");

        compiler
            .compile_program_unchecked(&mut ast_program)
            .expect("test source should compile");

        Engine::artifacts_to_cached_bytecode(CompilationArtifacts {
            program: compiler.get_program().clone(),
            function_mapping: compiler.get_function_mapping().clone(),
            core_functions: compiler.get_core_functions().clone(),
            type_implementations: compiler.get_type_implementations().clone(),
            hot_ast: HotAst::from_program(ast_program),
        })
    }

    fn eval_cached(source: &str, code: &str) -> Result<Val, String> {
        Engine::eval_code_with_cached_bytecode(
            code,
            cached_bytecode_for(source),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    }

    #[test]
    fn cache_compilation_defers_module_side_effects_until_scoped_execution() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        let marker = directory.path().join("initializer.txt");
        let marker_literal = serde_json::to_string(&marker.to_string_lossy()).unwrap();
        std::fs::write(
            source.join("initializer.hot"),
            format!(
                "::initializer ns\nwritten ::hot::file/write-file({marker_literal}, \"initialized\")\nrun fn () {{ written }}\n"
            ),
        )
        .unwrap();
        let cache =
            crate::lang::cache::bytecode_cache::BytecodeCache::new(directory.path().join("cache"));
        Engine::compile_to_cache(
            &[source.to_string_lossy().to_string()],
            &cache,
            "initializer",
            Some("initializer-cache"),
            None,
            None,
        )
        .unwrap();
        assert!(
            !marker.exists(),
            "precompilation must not execute user code"
        );
        let cached = cache.load("initializer-cache").unwrap();
        let managed_conf = crate::val!({"file": {"mode": "service"}});
        let invoke = |conf: Option<&Val>| {
            Engine::call_function_with_cached_bytecode(
                "::initializer/run",
                &[],
                cached.clone(),
                conf,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
        };
        let managed = invoke(Some(&managed_conf));
        assert!(managed.is_err() || managed.as_ref().is_ok_and(|value| value.is_err()));
        assert!(
            !marker.exists(),
            "managed invocation must not use direct host files"
        );
        // A standalone invocation still performs normal module initialization.
        let direct = invoke(None).unwrap();
        assert!(!direct.is_err(), "{direct:?}");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "initialized");
    }

    #[test]
    fn seeded_cached_eval_defines_and_calls_function() {
        let result = eval_cached(
            r#"
                ::base ns
                identity fn (value: Int): Int { value }
            "#,
            r#"
                twice fn (value: Int): Int {
                    ::base/identity(::base/identity(value))
                }
                answer twice(42)
            "#,
        )
        .expect("seeded eval function should compile and execute");

        assert_eq!(result, Val::Int(42));
    }

    #[test]
    fn seeded_cached_eval_calls_cached_function() {
        let result = eval_cached(
            r#"
                ::base ns
                cached-value fn (): Int { 73 }
            "#,
            "answer ::base/cached-value()",
        )
        .expect("eval should call a function from cached bytecode");

        assert_eq!(result, Val::Int(73));
    }

    #[test]
    fn seeded_cached_eval_supports_cond_match_and_lambda() {
        let result = eval_cached(
            r#"
                ::base ns
                base-choice cond {
                    false => { 0 }
                    => { 1 }
                }
                apply fn (callback: Fn): Any { callback() }
            "#,
            r#"
                conditional cond {
                    false => { 10 }
                    => { ::base/base-choice }
                }
                matched match conditional {
                    1 => { 99 }
                    => { 0 }
                }
                answer ::base/apply(() { matched })
            "#,
        )
        .expect("seeded flows and lambda should compile and execute");

        assert_eq!(result, Val::Int(99));
    }

    #[test]
    fn seeded_cached_eval_returns_last_eval_namespace_value() {
        let result = eval_cached(
            r#"
                ::base ns
                base-result 1000
            "#,
            r#"
                first 1
                final-result 2
            "#,
        )
        .expect("eval should return its namespace's final binding");

        assert_eq!(result, Val::Int(2));
    }

    #[test]
    fn cached_call_returns_user_failures_as_result_err_values() {
        let source = r#"
            ::test ns

            force fn (lazy value: Any): Any {
                ::hot::core/do(value)
            }

            handler fn (): Any {
                force(::hot::exec/fail("Request failed: 503"))
            }
        "#;

        let cached = cached_bytecode_for(source);
        let result = Engine::call_function_with_cached_bytecode(
            "::test/handler",
            &[],
            cached,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let result = result.expect("user-level fail should not be a Rust execution error");
        assert!(result.is_err(), "expected Result.Err value, got {result:?}");

        let failure = result
            .unwrap_err()
            .expect("Result.Err should carry the Hot Failure payload");
        assert!(
            failure.to_string().contains("Request failed: 503"),
            "failure payload should include the user error, got {failure:?}",
        );
        assert!(
            !failure.to_string().contains("Lambda execution error"),
            "failure payload should not expose lazy-thunk implementation details: {failure:?}",
        );

        if let Val::Map(map) = failure {
            assert_eq!(
                map.get(&Val::from("$type")),
                Some(&Val::from("::hot::run/Failure"))
            );
        } else {
            panic!("expected ::hot::run/Failure payload, got {failure:?}");
        }
    }

    /// What a run recorded isn't masked until it's written, and the threads its
    /// code ran on can wait for another run's.
    #[test]
    fn a_run_leaves_nothing_it_recorded_on_its_threads() {
        use crate::lang::emitter::{EngineEvent, EngineEventEmitter, database::watch_recorded};
        use std::any::Any;
        use std::sync::{Mutex, Weak};
        use std::thread::ThreadId;
        use uuid::Uuid;

        type Watched = (ThreadId, Weak<dyn Any + Send + Sync>);
        #[derive(Default)]
        struct Recorded(Mutex<Vec<Watched>>);
        impl EngineEventEmitter for Recorded {
            fn emit(&self, event: EngineEvent) {
                let thread = std::thread::current().id();
                let parts = watch_recorded(event).into_iter();
                let mut recorded = self.0.lock().unwrap();
                recorded.extend(parts.map(|part| (thread, part)));
            }
        }

        let cached = cached_bytecode_for(
            r#"
            ::test ns

            keep fn (state: Any, i: Int): Any { state }

            quit fn (state: Any, i: Int): Any {
                kept keep(state, i)
                call-lib(::hot::exec/cancel, ["enough"])
            }

            halt fn (state: Any, i: Int): Any {
                kept keep(state, i)
                call-lib(::hot::exec/fail, ["no more"])
            }

            mapped fn (state: Any): Any {
                call-lib(::hot::coll/pmap, [[0, 1, 2, 3], (i) { keep(state, i) }])
            }

            mapped-quit fn (state: Any): Any {
                call-lib(::hot::coll/pmap, [[0, 1, 2, 3], (i) { quit(state, i) }])
            }

            mapped-halt fn (state: Any): Any {
                call-lib(::hot::coll/pmap, [[0, 1, 2, 3], (i) { halt(state, i) }])
            }

            branched fn (state: Any): Any {
                values parallel {
                    first keep(state, 1)
                    second keep(state, 2)
                }
                values
            }

            branched-halt fn (state: Any): Any {
                values parallel {
                    first halt(state, 1)
                    second halt(state, 2)
                }
                values
            }
        "#,
        );
        let conf = crate::val!({"engine": {"threads": 2}});
        for function in [
            "mapped",
            "mapped-quit",
            "mapped-halt",
            "branched",
            "branched-halt",
        ] {
            let state = crate::val!({"text": "some text ".repeat(1_000)});
            let context = crate::lang::event::ExecutionContext::new(
                Uuid::now_v7(),
                Uuid::now_v7(),
                crate::db::run::RunType::Run.as_id(),
                None,
                None,
                None,
                None,
            );
            let recorded = Arc::new(Recorded::default());
            let _ = Engine::call_function_with_cached_bytecode(
                &format!("::test/{function}"),
                &[state],
                Arc::clone(&cached),
                Some(&conf),
                Some(recorded.clone()),
                Some(context),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
            let recorded = recorded.0.lock().unwrap();
            let here = std::thread::current().id();
            assert!(
                recorded.iter().any(|(thread, _)| *thread != here),
                "{function} recorded nothing on another thread"
            );
            let left = recorded.iter().filter(|(_, part)| part.upgrade().is_some());
            assert_eq!(left.count(), 0, "{function}");
        }
    }

    /// A wait cut off by the run's deadline or by a cancel ends the run. The
    /// program can handle the wait's error, but not turn the run into a
    /// success (or its own kind of failure) with it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_whose_wait_was_cut_off_cannot_succeed() {
        use crate::lang::event::{CutOff, ExecutionContext, RunDeadline};
        use std::time::Duration;
        use uuid::Uuid;

        #[derive(Default)]
        struct Ends(std::sync::Mutex<Vec<String>>);
        impl crate::lang::emitter::EngineEventEmitter for Ends {
            fn emit(&self, event: crate::lang::emitter::EngineEvent) {
                if ["run:stop", "run:fail", "run:cancel"].contains(&event.event_type.as_str()) {
                    self.0.lock().unwrap().push(event.event_type.clone());
                }
            }
        }

        // Accepts connections and never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let _silent = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                open.push(socket);
            }
        });
        let cached = cached_bytecode_for(
            r#"
            ::test ns

            fetch fn (url: Str): Any {
                call-lib(::hot::http/request, ["GET", url, {}, null])
            }

            forgiving fn (url: Str): Str {
                cond {
                    ::hot::type/is-err(fetch(url)) => { "no answer" }
                    => { "answered" }
                }
            }

            contained fn (url: Str): Str {
                cond {
                    ::hot::type/is-err(call-lib(::hot::internal::exec/contain, [() { fetch(url) }])) => { "no answer" }
                    => { "answered" }
                }
            }

            quitting fn (url: Str): Any {
                cond {
                    ::hot::type/is-err(fetch(url)) => { call-lib(::hot::exec/cancel, ["no answer"]) }
                    => { "answered" }
                }
            }

            idle fn (url: Str): Str { url }
        "#,
        );
        let run = |function: &'static str, deadline: Duration, cancel_after: Option<Duration>| {
            let (cached, url) = (Arc::clone(&cached), url.clone());
            async move {
                let deadline = RunDeadline::from(chrono::Utc::now() + deadline);
                let mut context = ExecutionContext::new(
                    Uuid::now_v7(),
                    Uuid::now_v7(),
                    2,
                    None,
                    None,
                    None,
                    None,
                );
                context.deadline_at = Some(deadline.clone());
                let token = Arc::new(std::sync::atomic::AtomicBool::new(false));
                if let Some(after) = cancel_after {
                    let token = Arc::clone(&token);
                    tokio::spawn(async move {
                        tokio::time::sleep(after).await;
                        token.store(true, std::sync::atomic::Ordering::Relaxed);
                    });
                }
                let ends = Arc::new(Ends::default());
                let emitter = ends.clone();
                let result = tokio::task::spawn_blocking(move || {
                    Engine::call_function_with_cached_bytecode(
                        function,
                        &[Val::from(url)],
                        cached,
                        None,
                        Some(emitter),
                        Some(context),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(token),
                    )
                });
                let result = tokio::time::timeout(Duration::from_secs(20), result)
                    .await
                    .unwrap_or_else(|_| {
                        panic!("{function} (cancel after {cancel_after:?}) must end")
                    })
                    .unwrap();
                let ends = std::mem::take(&mut *ends.0.lock().unwrap());
                (result, ends, deadline.cut_off())
            }
        };

        let (soon, late) = (Duration::from_millis(100), Duration::from_secs(60));
        for function in ["::test/forgiving", "::test/contained", "::test/quitting"] {
            for (deadline, cancel_after, message, cut_off) in [
                (soon, None, "Execution timed out", CutOff::TimedOut),
                (late, Some(soon), "Execution cancelled", CutOff::Cancelled),
            ] {
                let (result, ends, noted) = run(function, deadline, cancel_after).await;
                let error = result.expect_err(function);
                assert!(error.contains(message), "{function}: {error}");
                assert_eq!(ends, ["run:fail"], "{function}: {message}");
                assert_eq!(noted, Some(cut_off), "{function}");
            }
        }

        // A deadline that no wait ran into changes nothing.
        let (result, ends, noted) = run("::test/idle", Duration::ZERO, None).await;
        assert_eq!(result.unwrap(), Val::from(url.clone()));
        assert_eq!((ends, noted), (vec!["run:stop".to_string()], None));
    }
}
