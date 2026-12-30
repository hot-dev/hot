//! Run / eval / check pipeline implementations.
//!
//! This is the bulk of what makes the engine "drive" Hot programs:
//!
//!   * `extract_handlers_and_scheduled_functions` — post-compile harvest
//!     of handlers, schedules, MCP tools, webhooks, agent definitions,
//!     send targets, context requirements, and box requirements.
//!   * `run_file_pipeline_with_deps` and the family of
//!     `eval_code_pipeline_with_*` variants — increasingly feature-rich
//!     wrappers around the unified pipeline (emitter, event publisher,
//!     execution context, artifact collection).
//!   * `check_sources_pipeline_*` — typecheck-only pipelines (with
//!     diagnostics, dependencies, or context).
//!   * `run_unified_pipeline[_with_artifacts]` —
//!     the actual unified pipeline that all of the above delegate to.
//!   * `call_test_runner[_with_pattern]` — invokes the in-language
//!     `::hot::test::run-tests` entry point.

use super::discover::{
    DiscoveredUnit, LoadedUnit, Namespaces, NsMergePolicy, SourceText, SourceTexts,
    declares_anything, discover_compilation_units, load_units, loaded_unit_namespaces,
    merge_namespace, merge_units, parse_files_of, parse_files_parallel, parse_text,
    parse_units_with_cache, remember_loaded_unit,
};
use super::{
    CompilationArtifacts, ContextValidationPolicy, Engine, ExecutionWithArtifacts,
    ExtractedHandlers, PipelineMode,
};
use crate::lang::cache::bytecode_cache::{CachedBytecode, CachedBytecodeArtifacts};
use ahash::{AHashMap, AHashSet};
use rayon::prelude::*;
use std::sync::Arc;

/// Editor state for an overlay check
/// (`Engine::check_sources_pipeline_diagnostics_with_overlays`).
#[derive(Debug, Clone, Default)]
pub struct SourceOverlays {
    /// Buffer text of open files that differ from disk, keyed by canonical
    /// path (or the absolute path, for a file not saved yet).
    pub files: AHashMap<std::path::PathBuf, String>,
    /// Files to check with the project although no source path includes
    /// them, such as an open file outside the project. Their text comes from
    /// `files`, or from disk.
    pub extra_files: Vec<std::path::PathBuf>,
}

impl SourceOverlays {
    /// The key a discovered path has in `files`. Discovery walks from a
    /// canonical root and follows no links to directories, so only a path
    /// that is itself a link names another file.
    fn key(path: &str) -> std::path::PathBuf {
        let path = std::path::Path::new(path);
        if std::fs::symlink_metadata(path).is_ok_and(|found| !found.file_type().is_symlink())
            && path.is_absolute()
        {
            return path.to_path_buf();
        }
        Self::canonical_key(path)
    }

    /// The key any other path has, such as an extra file's.
    fn canonical_key(path: &std::path::Path) -> std::path::PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| {
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(path))
                    .unwrap_or_else(|_| path.to_path_buf())
            }
        })
    }
}

/// The files one check covers, each read once: what the check reports, and
/// the [`fingerprint`](Self::fingerprint) that says whether another check
/// would report the same, come from the same bytes.
pub struct CheckSources {
    units: Vec<DiscoveredUnit>,
    /// The project's source files (source paths, test paths and the extra
    /// files), as discovered.
    project_files: Vec<String>,
    /// The canonical path of each of `project_files`.
    canonical_files: Vec<std::path::PathBuf>,
    texts: SourceTexts,
    /// Files whose text is an editor's buffer, as discovered.
    overlaid: AHashSet<String>,
    /// Files that are links to another file: its path, and the path as
    /// discovered.
    links: Vec<(std::path::PathBuf, String)>,
}

impl CheckSources {
    /// The canonical paths of the project's source files.
    pub fn canonical_files(&self) -> &[std::path::PathBuf] {
        &self.canonical_files
    }

    /// The text the check has for a file, by its path as discovered or its
    /// canonical path.
    pub fn text(&self, path: &std::path::Path) -> Option<&str> {
        let found = path.to_str().and_then(|path| self.texts.get(path));
        let linked = || self.links.iter().find(|(target, _)| target == path);
        let text = found.or_else(|| self.texts.get(&linked()?.1))?;
        text.as_ref().ok().map(|text| text.content.as_str())
    }

    /// Identifies the units, their files and every file's text. `None` when
    /// a file couldn't be read.
    pub fn fingerprint(&self) -> Option<String> {
        use crate::lang::cache::unit_cache::CompilationUnit;

        let mut hasher = crate::hasher::HotHasher::new();
        let mut add = |part: &str| {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part.as_bytes());
        };
        for DiscoveredUnit { unit, files } in &self.units {
            let (kind, name) = match unit {
                CompilationUnit::Package { name, .. } => ("package", name),
                CompilationUnit::SourcePath { name, .. } => ("source", name),
            };
            add(kind);
            add(name);
            add(&unit.path().to_string_lossy());
            add(&files.len().to_string());
            for file in files {
                add(file);
                add(&self.texts.get(file)?.as_ref().ok()?.hash);
            }
        }
        for (target, file) in &self.links {
            add(&target.to_string_lossy());
            add(file);
        }
        Some(hasher.finalize())
    }
}

/// A recurring schedule a check validated, and the problem it found with it
/// (its diagnostic's code and message). The next runs of a schedule are
/// counted from the time of the check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedSchedule {
    cron: String,
    problem: Option<(&'static str, String)>,
}

impl CheckedSchedule {
    fn new(cron: &str, min_interval_secs: i64) -> Self {
        use crate::db::ScheduleIntervalValidation;

        let problem = crate::db::validate_recurring_schedule_interval(cron, min_interval_secs)
            .err()
            .map(|problem| {
                let code = match problem {
                    ScheduleIntervalValidation::TooFrequent { .. } => "schedule-policy",
                    ScheduleIntervalValidation::Unparseable { .. }
                    | ScheduleIntervalValidation::NoOccurrence { .. } => "invalid-schedule",
                };
                (
                    code,
                    format!("Schedule policy error: {}", problem.message()),
                )
            });
        Self {
            cron: cron.to_string(),
            problem,
        }
    }

    /// Whether a check now would find the same.
    pub fn is_current(&self, conf: &crate::val::Val) -> bool {
        let policy = crate::db::SchedulePolicy::from_conf(conf);
        *self == Self::new(&self.cron, policy.min_interval_secs)
    }
}

/// What an overlay check found.
#[derive(Debug)]
pub struct OverlayCheck {
    /// Errors and warnings, as `check_sources_pipeline_diagnostics_with_ctx`
    /// returns them, rendered against the overlaid text.
    pub diagnostics: crate::lang::errors::CompilerErrors,
    /// The parsed program with references resolved, before compilation.
    /// `None` when the check stopped before compiling.
    pub program: Option<crate::lang::ast::Program>,
    /// Whether the check stopped at parse errors (or conflicting
    /// definitions), so it did not type-check anything.
    pub parse_failed: bool,
    /// The project's source files (source paths, test paths and the extra
    /// files), as discovered.
    pub project_files: Vec<String>,
    /// The recurring schedules the check validated.
    pub schedules: Vec<CheckedSchedule>,
}

impl OverlayCheck {
    /// A check that stopped before compiling.
    fn stopped(
        diagnostics: crate::lang::errors::CompilerErrors,
        parse_failed: bool,
        project_files: Vec<String>,
    ) -> Self {
        Self {
            diagnostics,
            program: None,
            parse_failed,
            project_files,
            schedules: Vec::new(),
        }
    }
}

/// The configuration extraction resolves dependencies with when it is given
/// none: the project's name, which brings in hot-std.
fn conf_of_name_only(project_name: &str) -> crate::val::Val {
    crate::val::val!({
        "project": {
            "name": project_name
        }
    })
}

/// What a run is given besides its program.
struct RunServices {
    emitter: Option<Arc<dyn crate::lang::emitter::EngineEventEmitter>>,
    execution_context: Option<crate::lang::event::ExecutionContext>,
    event_publisher: Option<Arc<dyn crate::lang::event::EventPublisher>>,
    context_storage: Option<AHashMap<String, crate::val::Val>>,
    database_pool: Option<Arc<crate::db::DatabasePool>>,
    file_storage: Option<Arc<dyn crate::file_storage::FileStorage>>,
    store: Option<Arc<dyn crate::store::Store>>,
    embedding_provider: Option<Arc<dyn crate::store::embedding::EmbeddingProvider>>,
}

impl RunServices {
    /// Hand them to the `vm` that will run the program, with what the program
    /// declares about its context variables.
    fn give_to(
        self,
        vm: &mut crate::lang::VirtualMachine,
        ctx_defaults: AHashMap<String, crate::val::Val>,
        secret_keys: AHashSet<String>,
    ) {
        if let Some(emitter) = self.emitter {
            vm.set_emitter(emitter);
        }
        if let Some(execution_context) = self.execution_context {
            vm.set_execution_context(execution_context);
        }
        if let Some(event_publisher) = self.event_publisher {
            vm.set_event_publisher(event_publisher);
        }
        // Pre-loaded context variables, then the defaults of those not set
        if let Some(context_storage) = self.context_storage {
            vm.context_storage = context_storage;
        }
        vm.apply_ctx_defaults(ctx_defaults);
        // Set secret keys (all keys that are not marked visible)
        vm.secret_keys = secret_keys;
        vm.sync_secret_keys_to_execution_context();

        if let Some(db_pool) = self.database_pool {
            vm.set_database_pool(db_pool);
        }
        if let Some(storage) = self.file_storage {
            vm.set_file_storage(storage);
        }
        if let Some(store) = self.store {
            vm.set_store(store);
        }
        if let Some(provider) = self.embedding_provider {
            vm.set_embedding_provider(provider);
        }
    }

    /// Run the program `vm` holds.
    fn run(
        self,
        mut vm: crate::lang::VirtualMachine,
        ctx_defaults: AHashMap<String, crate::val::Val>,
        secret_keys: AHashSet<String>,
        saved_run: Option<super::saved::SavedRun>,
    ) -> Result<crate::val::Val, String> {
        self.give_to(&mut vm, ctx_defaults, secret_keys);
        let program = Arc::clone(&vm.program);
        let executed = {
            let _phase = crate::lang::phase_timing::phase("vm-execute");
            vm.execute()
        };
        if let Some(saved_run) = saved_run
            && program.whole.is_compiled()
        {
            saved_run.note_needs_all();
        }
        // The VM tracks the destination of the final value-producing
        // instruction. That is the program's value even when it is Null: the
        // namespace's last binding could be a preceding key variable.
        executed.map_err(|e| {
            tracing::error!(" Unified Pipeline execution failed: {}", e);
            format!("Execution failed: {}", e)
        })
    }

    /// Run a program that was saved, or was just built to be.
    fn run_cached(
        self,
        cached: Arc<CachedBytecode>,
        conf: Option<&crate::val::Val>,
        saved_run: Option<super::saved::SavedRun>,
    ) -> Result<crate::val::Val, String> {
        super::leave_to_exit(&cached);
        let _registry_scopes = (
            crate::lang::hot::internal_mcp::ThreadRegistryGuard::install(cached.tool_specs.clone()),
            crate::lang::hot::internal_skill::ThreadRegistryGuard::install(Arc::clone(
                &cached.skill_specs,
            )),
        );
        let vm = crate::lang::VirtualMachine::new(
            Arc::clone(&cached.program),
            Some(Arc::clone(&cached.hot_ast)),
            Arc::clone(&cached.function_mapping),
            Arc::clone(&cached.core_functions),
            Arc::clone(&cached.type_implementations),
            Arc::clone(&cached.runtime_core_variables),
            conf.cloned(),
        );
        self.run(
            vm,
            (*cached.runtime_ctx_defaults).clone(),
            (*cached.runtime_secret_keys).clone(),
            saved_run,
        )
    }
}

/// The units of a run, merged and compiled.
struct CompiledUnits {
    compiler: crate::lang::Compiler,
    program: crate::lang::ast::Program,
    /// The namespaces of the target file and the eval input, last to run.
    run_namespaces: Vec<String>,
}

/// The namespaces that hot-std has and no other unit adds to.
fn namespaces_of_hot_std_alone(
    units: &[DiscoveredUnit],
    loaded: &[LoadedUnit],
) -> AHashSet<crate::lang::ast::NsPath> {
    let is_hot_std = |unit: &DiscoveredUnit| {
        use crate::lang::cache::unit_cache::CompilationUnit;
        matches!(&unit.unit, CompilationUnit::Package { name, .. } if name == "hot-std")
    };
    let (of_hot_std, of_others): (Vec<_>, Vec<_>) = units
        .iter()
        .zip(loaded)
        .partition(|(unit, _)| is_hot_std(unit));
    let names = |units: Vec<(&DiscoveredUnit, &LoadedUnit)>| {
        let names = units
            .into_iter()
            .flat_map(|(_, loaded)| loaded.namespaces.keys().cloned());
        names.collect::<AHashSet<_>>()
    };
    let of_others = names(of_others);
    let mut library = names(of_hot_std);
    library.retain(|path| !of_others.contains(path));
    library
}

impl Engine {
    /// Extract event handlers, scheduled functions, MCP tools, webhook endpoints, agent definitions, and context requirements from a compiled project
    pub fn extract_handlers_and_scheduled_functions(
        src_paths: &[String],
        project_name: Option<&str>,
        conf: Option<&crate::val::Val>,
        color: bool,
    ) -> Result<ExtractedHandlers, String> {
        // A live build, which every `hot run` in a project refreshes
        if let (Some(project_name), None) = (project_name, conf)
            && let Some(extracted) = Self::extract_for_live_build(
                crate::lang::cache::paths::get_live_build_cache_dir(),
                src_paths,
                project_name,
            )
        {
            return Ok(extracted);
        }
        Self::extract_by_parsing(src_paths, project_name, conf, color)
    }

    /// What [`Self::extract_by_parsing`] finds with no configuration, from
    /// the caches: what the last live build found, if no file has changed,
    /// or else from the parsed files that running the project uses too.
    /// `None` for sources with something wrong, which it reports.
    fn extract_for_live_build(
        saved_in: std::path::PathBuf,
        src_paths: &[String],
        project_name: &str,
    ) -> Option<ExtractedHandlers> {
        let conf = conf_of_name_only(project_name);
        let units =
            discover_compilation_units(Some(&conf), Some(project_name), src_paths, &[]).ok()?;
        let texts = super::saved::read_units(&units);
        let saved =
            super::saved::SavedExtraction::of(saved_in, project_name, src_paths, &units, &texts)?;
        if let Some(extracted) = saved.find() {
            return Some(extracted);
        }
        let loaded: Vec<LoadedUnit> = load_units(&units, &texts, false)
            .into_iter()
            .collect::<Result<_, String>>()
            .ok()?;
        let (namespaces, _) = merge_units(loaded).ok()?;
        let program = crate::lang::ast::Program {
            namespaces,
            current_namespace: crate::lang::ast::NsPath(vec![]),
        };
        let extracted = Self::new().extract_from(program, None, false).ok()?;
        saved.save(&extracted);
        Some(extracted)
    }

    fn extract_by_parsing(
        src_paths: &[String],
        project_name: Option<&str>,
        conf: Option<&crate::val::Val>,
        color: bool,
    ) -> Result<ExtractedHandlers, String> {
        tracing::debug!(
            "Starting event handler extraction from {} source paths",
            src_paths.len()
        );

        // Create a new engine for compilation
        let mut engine = Self::new();

        // Collect all .hot files in the correct loading order:
        // 1. hot-std package, 2. project deps packages, 3. src_paths
        let mut all_hot_files = Vec::new();

        // First, load project dependencies (including hot-std) if project name is provided
        if let Some(project_name) = project_name {
            // Use the provided config if available, otherwise create a minimal one
            let owned_conf;
            let effective_conf = if let Some(c) = conf {
                c
            } else {
                owned_conf = conf_of_name_only(project_name);
                &owned_conf
            };

            match crate::project::get_resolved_project_dependencies(effective_conf, project_name) {
                Ok(resolved_deps) => {
                    tracing::debug!(
                        "Loading {} project dependencies for event handler extraction...",
                        resolved_deps.len()
                    );
                    for dep in &resolved_deps {
                        tracing::debug!("Dependency {}: {}", dep.name, dep.resolved_path.display());
                        // Use discover_dependency_source_files to only load src_paths, not test_paths
                        let files = Self::discover_dependency_source_files(&dep.resolved_path)?;
                        tracing::debug!(
                            "Found {} dependency files in {}",
                            files.len(),
                            dep.resolved_path.display()
                        );
                        all_hot_files.extend(files);
                    }
                }
                Err(e) => {
                    tracing::warn!("Warning: Failed to load project dependencies: {}", e);
                }
            }
        }

        // Then, load source files
        for src_path in src_paths {
            tracing::debug!("Discovering files in: {}", src_path);
            let files = Self::discover_hot_files(src_path)?;
            tracing::debug!("Found {} files in {}", files.len(), src_path);
            all_hot_files.extend(files);
        }

        // Remove duplicates while preserving order
        let mut seen = AHashSet::new();
        all_hot_files.retain(|file| seen.insert(file.clone()));

        tracing::debug!("Total files to process: {}", all_hot_files.len());

        // Parse all files and build the program
        let mut program = crate::lang::ast::Program {
            namespaces: indexmap::IndexMap::new(),
            current_namespace: crate::lang::ast::NsPath(vec![]),
        };

        for file_path in all_hot_files {
            let content = std::fs::read_to_string(&file_path)
                .map_err(|e| format!("Failed to read file {}: {}", file_path, e))?;

            // Store file contents for error reporting
            engine
                .compiler
                .add_file_content(std::path::PathBuf::from(&file_path), content.clone());

            let parsed_program = crate::lang::parser::parse_hot_file(&content, &file_path)
                .map_err(|e| {
                    if let Some(formatted) = e.format_error(&content, color) {
                        format!("Parse errors:\n{}", formatted)
                    } else {
                        format!("Failed to parse {}: {}", file_path, e)
                    }
                })?;

            // Member-merge namespaces; duplicate definitions across files
            // are compile errors.
            for (ns_path, namespace) in parsed_program.namespaces {
                merge_namespace(
                    &mut program.namespaces,
                    ns_path,
                    namespace,
                    NsMergePolicy::Strict,
                )?;
            }
        }

        engine.extract_from(program, conf, color)
    }

    /// Extract from a project's parsed files. This engine's compiler has their
    /// texts, if errors are to quote them.
    fn extract_from(
        self,
        mut program: crate::lang::ast::Program,
        conf: Option<&crate::val::Val>,
        color: bool,
    ) -> Result<ExtractedHandlers, String> {
        let mut engine = self;

        // Extract core variables first (needed for send target detection of bare send() calls)
        engine
            .compiler
            .extract_core_variables_from_program(&program)
            .map_err(|e| e.format_error(color))?;

        // The artifacts below copy each var's meta, and this program is never
        // compiled, so write the names in it as full names first.
        engine.compiler.resolve_meta_names(&mut program);

        // Extract event handlers, scheduled functions, and MCP tools
        tracing::debug!(
            "About to extract from program with {} namespaces",
            program.namespaces.len()
        );
        engine
            .compiler
            .extract_event_handlers(&program)
            .map_err(|e| e.format_error(color))?;
        engine
            .compiler
            .extract_scheduled_functions(&program)
            .map_err(|e| e.format_error(color))?;
        if let Some(conf) = conf {
            let policy = crate::db::SchedulePolicy::from_conf(conf);
            for cron_expression in engine.compiler.get_scheduled_functions().keys() {
                crate::db::validate_recurring_schedule_interval(
                    cron_expression,
                    policy.min_interval_secs,
                )
                .map_err(|e| e.message())?;
            }
        }
        engine
            .compiler
            .extract_mcp_tools(&program)
            .map_err(|e| e.format_error(color))?;
        // Artifact extraction does not install runtime metadata. Execution
        // entry points derive their own exact registries from the AST or cache.
        engine
            .compiler
            .extract_webhooks(&program)
            .map_err(|e| e.format_error(color))?;
        engine
            .compiler
            .extract_agents(&program)
            .map_err(|e| e.format_error(color))?;
        engine
            .compiler
            .extract_workflows(&program)
            .map_err(|e| e.format_error(color))?;
        engine
            .compiler
            .extract_send_targets(&program)
            .map_err(|e| e.format_error(color))?;
        let call_graph = crate::lang::compiler::call_graph::CallGraph::build(&program);
        engine
            .compiler
            .attribute_helper_send_targets(&program, &call_graph);

        let event_handlers = engine.compiler.get_event_handlers().clone();
        let scheduled_functions = engine.compiler.get_scheduled_functions().clone();
        let mcp_tools = engine.compiler.get_mcp_tools().clone();
        let webhooks = engine.compiler.get_webhooks().clone();
        let agents = engine.compiler.get_agents().clone();
        let workflows = engine.compiler.get_workflows().clone();
        let send_targets = engine.compiler.get_send_targets().clone();

        // Extract context and box requirements using call graph resolution.
        // This only includes requirements reachable from user code,
        // avoiding unnecessary requirements from unused package functions.
        let ctx_requirements = call_graph.resolve_user_ctx_requirements(&program);
        let startup_ctx_requirements = call_graph.resolve_run_ctx_requirements(&program, &[]);
        let package_keys = call_graph.resolve_user_package_keys(&program);
        let box_requirements = call_graph.resolve_user_box_requirements(&program);

        tracing::debug!(
            "Extracted {} event handler types, {} scheduled function types, {} MCP services, {} webhook services, {} agent types, {} workflow types, {} send target fns, {} ctx requirement keys, {} box requirements",
            event_handlers.len(),
            scheduled_functions.len(),
            mcp_tools.len(),
            webhooks.len(),
            agents.len(),
            workflows.len(),
            send_targets.len(),
            ctx_requirements.all_required_keys().len(),
            box_requirements.requirements.len()
        );

        Ok(ExtractedHandlers {
            event_handlers,
            scheduled_functions,
            mcp_tools,
            webhooks,
            agents,
            workflows,
            send_targets,
            ctx_requirements,
            startup_ctx_requirements,
            package_keys,
            box_requirements,
        })
    }

    /// Structurally validate a single file with full dependency loading.
    ///
    /// This is the build/compile entry point: it parses and compiles the
    /// project, validates handlers, schedules, and box metadata, and collects
    /// context requirements without requiring runtime context values or
    /// executing module code.
    pub fn run_file_pipeline_with_deps(
        target_file: &str,
        src_paths: &[String],
        test_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
        color: bool,
    ) -> Result<crate::val::Val, String> {
        // Use the unified pipeline with target file
        Self::run_unified_pipeline(
            src_paths,
            test_paths,
            conf,
            project_name,
            Some(target_file),
            None,
            PipelineMode::StructuralValidation,
            None,
            None,
            None, // No event publisher
            None, // No context storage
            None, // No database pool
            None, // No file storage
            None, // No store
            None, // No embedding provider
            None, // No task queue
            None, // No stream publisher
            color,
            None, // No warnings out
        )
    }

    /// Evaluate Hot code using the pipeline with full dependency loading
    pub fn eval_code_pipeline_with_deps(
        code: &str,
        src_paths: &[String],
        test_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
    ) -> Result<crate::val::Val, String> {
        // Use the unified pipeline with eval code
        Self::run_unified_pipeline(
            src_paths,
            test_paths,
            conf,
            project_name,
            None,
            Some(code),
            PipelineMode::Execute,
            None,
            None,
            None, // No event publisher
            None, // No context storage
            None, // No database pool
            None, // No file storage
            None, // No store
            None, // No embedding provider
            None, // No task queue
            None, // No stream publisher
            false,
            None, // No warnings out
        )
    }

    /// Evaluate Hot code using the pipeline with full dependency loading, emitter, and event publisher
    #[allow(clippy::too_many_arguments)]
    pub(super) fn eval_code_pipeline_with_deps_emitter_and_event_publisher(
        code: &str,
        src_paths: &[String],
        test_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
        emitter: Option<Arc<dyn crate::lang::emitter::EngineEventEmitter>>,
        execution_context: Option<crate::lang::event::ExecutionContext>,
        event_publisher: Option<Arc<dyn crate::lang::event::EventPublisher>>,
    ) -> Result<crate::val::Val, String> {
        // Use the unified pipeline with eval code, emitter, and event publisher
        Self::run_unified_pipeline(
            src_paths,
            test_paths,
            conf,
            project_name,
            None,
            Some(code),
            PipelineMode::Execute,
            emitter,
            execution_context,
            event_publisher,
            None, // No context storage
            None, // No database pool
            None, // No file storage
            None, // No store
            None, // No embedding provider
            None, // No task queue
            None, // No stream publisher
            false,
            None, // No warnings out
        )
    }

    /// Evaluate Hot code using the pipeline with full dependency loading, emitter, event publisher, and context storage
    #[allow(clippy::too_many_arguments)]
    pub fn eval_code_pipeline_with_all_features(
        code: &str,
        src_paths: &[String],
        test_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
        emitter: Option<Arc<dyn crate::lang::emitter::EngineEventEmitter>>,
        execution_context: Option<crate::lang::event::ExecutionContext>,
        event_publisher: Option<Arc<dyn crate::lang::event::EventPublisher>>,
        context_storage: Option<AHashMap<String, crate::val::Val>>,
    ) -> Result<crate::val::Val, String> {
        // Use the unified pipeline with eval code, emitter, event publisher, and context storage
        Self::run_unified_pipeline(
            src_paths,
            test_paths,
            conf,
            project_name,
            None,
            Some(code),
            PipelineMode::Execute,
            emitter,
            execution_context,
            event_publisher,
            context_storage,
            None, // No database pool
            None, // No file storage
            None, // No store
            None, // No embedding provider
            None, // No task queue
            None, // No stream publisher
            false,
            None, // No warnings out
        )
    }

    /// Structured-error variant of `check_sources_pipeline_with_deps`.
    ///
    /// Runs the same discover → parse → resolve → compile-with-validation
    /// pipeline as `check_sources_pipeline_with_deps`, but returns the raw
    /// `CompilerErrors` collection (with sources cached) instead of a
    /// pre-formatted string. Empty `errors` means the project type-checks.
    ///
    /// Parse errors are converted to `InvalidFunctionCall` diagnostics with
    /// `func_name = "<parse>"` carrying the file path, line, column, and
    /// length so editors can highlight the offending span. Errors that
    /// don't have any source location (e.g. dependency discovery failures)
    /// are surfaced as a single `InvalidFunctionCall` with `func_name =
    /// "<pipeline>"` and `location: None`.
    /// Collect the set of project-owned source file paths (i.e. files from
    /// `SourcePath` units, not dependency `Package` units). Used to scope
    /// deprecation warnings to first-party code so a deprecated call buried in
    /// a dependency or in `hot-std` never produces noise the user can't fix.
    fn project_source_files(units: &[DiscoveredUnit]) -> AHashSet<String> {
        use crate::lang::cache::unit_cache::CompilationUnit;
        let mut set = AHashSet::new();
        for u in units {
            if matches!(u.unit, CompilationUnit::SourcePath { .. }) {
                for f in &u.files {
                    // Store both the raw and canonicalized path. The discovered
                    // path (often relative, e.g. `./hot/src/app.hot`) may differ
                    // from the path stored in the cached AST (absolute /
                    // canonicalized), so we match against either form.
                    set.insert(f.clone());
                    if let Ok(canon) = std::fs::canonicalize(f) {
                        set.insert(canon.display().to_string());
                    }
                }
            }
        }
        set
    }

    /// Keep only warnings whose call site lives in a project-owned file.
    /// Preserves the source cache so the retained warnings can still render
    /// rich ariadne snippets.
    fn scope_warnings_to_project(
        diagnostics: crate::lang::errors::CompilerErrors,
        project_files: &AHashSet<String>,
    ) -> crate::lang::errors::CompilerErrors {
        let mut out = crate::lang::errors::CompilerErrors::new();
        out.source_cache = diagnostics.source_cache;
        for w in diagnostics.warnings {
            let file = w.location().and_then(|l| l.file.as_ref()).cloned();
            let keep = file
                .as_ref()
                .map(|f| {
                    let raw = f.display().to_string();
                    if project_files.contains(&raw) {
                        return true;
                    }
                    match std::fs::canonicalize(f) {
                        Ok(canon) => project_files.contains(&canon.display().to_string()),
                        Err(_) => false,
                    }
                })
                .unwrap_or(false);
            if keep {
                // Ensure the warning's source is cached so it renders with a
                // rich ariadne snippet rather than the plain Display fallback.
                if let Some(f) = &file {
                    let key = f.display().to_string();
                    if !out.source_cache.contains_key(&key)
                        && let Ok(content) = std::fs::read_to_string(f)
                    {
                        out.add_source(key, content);
                    }
                }
                out.warnings.push(w);
            }
        }
        out
    }

    /// A check names its project to say whose sources and dependencies it
    /// covers. One the conf doesn't define has neither, so the check would
    /// pass on no project files.
    fn check_selected_project(
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
    ) -> Result<(), String> {
        match (conf, project_name) {
            (Some(conf), Some(project_name)) => {
                crate::project::check_project_defined(conf, project_name)
            }
            _ => Ok(()),
        }
    }

    pub fn check_sources_pipeline_diagnostics(
        src_paths: &[String],
        test_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
    ) -> crate::lang::errors::CompilerErrors {
        Self::check_sources_pipeline_diagnostics_with_ctx(
            src_paths,
            test_paths,
            conf,
            project_name,
            None,
        )
    }

    /// Like `check_sources_pipeline_diagnostics`, but also emits diagnostics
    /// for missing context variables when `available_ctx_keys` is provided.
    /// Each missing key becomes a `missing-context` warning with a file-level
    /// location pointing at the namespace's source file (the call graph
    /// doesn't currently track per-`meta` line/column, so the location is
    /// best-effort).
    pub fn check_sources_pipeline_diagnostics_with_ctx(
        src_paths: &[String],
        test_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
        available_ctx_keys: Option<&AHashSet<String>>,
    ) -> crate::lang::errors::CompilerErrors {
        match Self::read_check_sources(
            src_paths,
            test_paths,
            conf,
            project_name,
            &SourceOverlays::default(),
        ) {
            Ok(sources) => {
                Self::check_diagnostics_internal(&sources, conf, available_ctx_keys, false)
                    .diagnostics
            }
            Err(check) => check.diagnostics,
        }
    }

    /// The diagnostics check (`check_sources_pipeline_diagnostics_with_ctx`)
    /// for an editor: files open with unsaved changes are checked as their
    /// buffers read, files outside every source path can join the check, and
    /// the parsed program comes back for navigation.
    pub fn check_sources_pipeline_diagnostics_with_overlays(
        src_paths: &[String],
        test_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
        available_ctx_keys: Option<&AHashSet<String>>,
        overlays: &SourceOverlays,
    ) -> OverlayCheck {
        match Self::read_check_sources(src_paths, test_paths, conf, project_name, overlays) {
            Ok(sources) => Self::check_read_sources(&sources, conf, available_ctx_keys),
            Err(check) => check,
        }
    }

    /// The second half of
    /// [`Self::check_sources_pipeline_diagnostics_with_overlays`]: check what
    /// [`Self::read_check_sources`] read, with the same `conf`.
    pub fn check_read_sources(
        sources: &CheckSources,
        conf: Option<&crate::val::Val>,
        available_ctx_keys: Option<&AHashSet<String>>,
    ) -> OverlayCheck {
        Self::check_diagnostics_internal(sources, conf, available_ctx_keys, true)
    }

    /// Discover and read what a diagnostics check covers. `Err` is the
    /// check's result when there is nothing it could check: the project isn't
    /// defined, or a dependency can't be loaded.
    #[allow(clippy::result_large_err)]
    pub fn read_check_sources(
        src_paths: &[String],
        test_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
        overlays: &SourceOverlays,
    ) -> Result<CheckSources, OverlayCheck> {
        let failed =
            |msg: String| OverlayCheck::stopped(Self::pipeline_error(msg), false, Vec::new());

        Self::check_selected_project(conf, project_name).map_err(failed)?;

        // Phase 1: Discover compilation units
        let mut units = discover_compilation_units(conf, project_name, src_paths, test_paths)
            .map_err(failed)?;
        // Files to check that no source path includes join as one more
        // project unit.
        let mut keys: AHashMap<String, std::path::PathBuf> = AHashMap::new();
        for file in units.iter().flat_map(|u| u.files.iter()) {
            if !keys.contains_key(file) {
                keys.insert(file.clone(), SourceOverlays::key(file));
            }
        }
        let extra: Vec<(String, std::path::PathBuf)> = {
            let known: AHashSet<&std::path::PathBuf> = keys.values().collect();
            overlays
                .extra_files
                .iter()
                .map(|file| (file, SourceOverlays::canonical_key(file)))
                .filter(|(_, key)| !known.contains(key))
                .map(|(file, key)| (file.to_string_lossy().to_string(), key))
                .collect()
        };
        keys.extend(extra.iter().cloned());
        let extra: Vec<String> = extra.into_iter().map(|(file, _)| file).collect();
        if let Some(first) = extra.first() {
            let dir = std::path::Path::new(first)
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_default();
            units.push(DiscoveredUnit {
                unit: crate::lang::cache::unit_cache::CompilationUnit::SourcePath {
                    name: "open-files".to_string(),
                    path: dir,
                },
                files: extra,
            });
        }
        let project_files: Vec<String> = units
            .iter()
            .filter(|u| {
                matches!(
                    u.unit,
                    crate::lang::cache::unit_cache::CompilationUnit::SourcePath { .. }
                )
            })
            .flat_map(|u| u.files.iter().cloned())
            .collect();
        let canonical_files = project_files
            .iter()
            .filter_map(|file| keys.get(file).cloned())
            .collect();

        // Read every file, an overlaid one from its buffer.
        let buffer = |file: &String| {
            overlays
                .files
                .get(std::path::Path::new(file))
                .or_else(|| overlays.files.get(keys.get(file)?))
        };
        let overlaid = keys
            .keys()
            .filter(|file| buffer(file).is_some())
            .cloned()
            .collect();
        let texts: Vec<_> = keys
            .par_iter()
            .map(|(file, _)| {
                let text = match buffer(file) {
                    Some(text) => Ok(SourceText::new(text.clone())),
                    None => SourceText::read(file).map_err(|e| e.to_string()),
                };
                (file.clone(), text)
            })
            .collect();
        let mut links: Vec<(std::path::PathBuf, String)> = keys
            .into_iter()
            .filter(|(file, key)| std::path::Path::new(file) != key)
            .map(|(file, key)| (key, file))
            .collect();
        links.sort();
        Ok(CheckSources {
            units,
            project_files,
            canonical_files,
            texts: texts.into_iter().collect(),
            overlaid,
            links,
        })
    }

    fn check_diagnostics_internal(
        check_sources: &CheckSources,
        conf: Option<&crate::val::Val>,
        available_ctx_keys: Option<&AHashSet<String>>,
        keep_program: bool,
    ) -> OverlayCheck {
        use crate::lang::errors::CompilerErrors;

        let units = &check_sources.units;
        let project_files = check_sources.project_files.clone();

        // Phase 2: Parse units (cached), reading overlaid files from their
        // buffers. A parse failure comes back as located errors per file.
        let (namespaces, sources) = match Self::parse_units_for_check(check_sources) {
            Ok(parsed) => parsed,
            Err(errors) => return OverlayCheck::stopped(errors, true, project_files),
        };

        // Phase 1.5: Resolve variable references
        let mut combined_program = crate::lang::ast::Program {
            namespaces,
            current_namespace: crate::lang::ast::NsPath::hot_main(),
        };
        crate::lang::compiler::resolver::resolve_all_variable_references(&mut combined_program);
        let program = keep_program.then(|| combined_program.clone());

        // Phase 2: Compile + validate
        let mut compiler = crate::lang::Compiler::new();
        for (path, content) in &sources {
            compiler.add_source_file(std::path::PathBuf::from(path), content.clone());
        }

        let compile_result = compiler.compile_program(&mut combined_program);
        // Capture non-fatal warnings (deprecated-API usage), scoped to
        // project-owned files so dependency/stdlib code never adds noise.
        let scoped_warnings = {
            let project_files = Self::project_source_files(units);
            Self::scope_warnings_to_project(compiler.take_diagnostics(), &project_files)
        };
        // The same handler, schedule, schedule-policy and box-size
        // validations the text check runs in `validate_compiled_program`,
        // collected as located diagnostics.
        // Unlike the text check, which stops at the first failing step,
        // report every validation that can run.
        let mut schedules = Vec::new();
        let compile_result = compile_result.and_then(|()| {
            let mut found = CompilerErrors::new();
            let mut take = |result: Result<(), CompilerErrors>| {
                if let Err(errors) = result {
                    found.errors.extend(errors.errors);
                    found.source_cache.extend(errors.source_cache);
                }
            };
            take(compiler.extract_event_handlers(&combined_program));
            take(compiler.extract_scheduled_functions(&combined_program));
            let schedule_errors;
            (schedules, schedule_errors) =
                Self::schedule_policy_errors(&compiler, &combined_program, conf);
            found.errors.extend(schedule_errors.errors);
            let call_graph = crate::lang::compiler::call_graph::CallGraph::build(&combined_program);
            let box_requirements = call_graph.resolve_user_box_requirements(&combined_program);
            found
                .errors
                .extend(Self::box_size_errors(&combined_program, &box_requirements).errors);
            if found.errors.is_empty() {
                Ok(())
            } else {
                Err(found)
            }
        });
        let mut errors = match compile_result {
            Ok(()) => CompilerErrors::new(),
            Err(mut errors) => {
                // Make sure source content is attached so diagnostics can
                // render rich messages via ariadne in `to_diagnostics()`.
                for (path, content) in &sources {
                    errors.add_source(path.clone(), content.clone());
                }
                errors
            }
        };

        // Optional ctx-requirements check. Each missing key becomes a
        // `missing-context` warning at the function that declares it.
        if let Some(available) = available_ctx_keys {
            let call_graph = crate::lang::compiler::call_graph::CallGraph::build(&combined_program);
            let ctx_requirements = call_graph.resolve_user_ctx_requirements(&combined_program);
            if ctx_requirements.has_requirements() {
                let result = crate::lang::compiler::ctx_checker::check_ctx_requirements(
                    &ctx_requirements,
                    available,
                );
                for missing in &result.missing {
                    let location = Self::function_location(&combined_program, &missing.namespace);
                    errors.add_warning(missing.to_compiler_error(location));
                }
            }
            errors.package_keys = call_graph.resolve_user_package_keys(&combined_program);
            errors.drop_missing_context(|key| available.contains(key));
        }

        // Merge in the deprecation warnings. They ride alongside errors so
        // `to_diagnostics()` emits them (severity 2), but never affect
        // `is_empty()` / the success exit code.
        errors.warnings.extend(scoped_warnings.warnings);
        for (path, content) in scoped_warnings.source_cache {
            errors.add_source(path, content);
        }
        // `sources` only contains freshly parsed files, so attach any other
        // file an error or a warning points into: as the check read it, an
        // overlaid file from its buffer, not from disk.
        let referenced: AHashSet<String> = errors
            .errors
            .iter()
            .chain(&errors.warnings)
            .filter_map(|e| Some(e.location()?.file.as_ref()?.display().to_string()))
            .collect();
        for path in referenced {
            if let Some(text) = check_sources.text(std::path::Path::new(&path)) {
                let text = text.to_string();
                errors.add_source(path, text);
            }
        }

        OverlayCheck {
            diagnostics: errors,
            program,
            parse_failed: false,
            project_files,
            schedules,
        }
    }

    /// Parse every unit for a check: cached units through the unit cache,
    /// and any unit holding an overlaid file file by file, with that file's
    /// buffer text. Returns the merged namespaces and the (path, text) of
    /// every file parsed fresh, or the located parse errors.
    #[allow(clippy::type_complexity)]
    fn parse_units_for_check(
        sources: &CheckSources,
    ) -> Result<(Namespaces, Vec<(String, String)>), crate::lang::errors::CompilerErrors> {
        let CheckSources { units, texts, .. } = sources;
        let is_overlaid =
            |unit: &DiscoveredUnit| unit.files.iter().any(|f| sources.overlaid.contains(f));
        let load = |units: &[DiscoveredUnit]| -> Result<Vec<LoadedUnit>, String> {
            let loaded = load_units(units, texts, false);
            for (discovered, loaded) in units.iter().zip(&loaded) {
                if let Ok(loaded) = loaded {
                    remember_loaded_unit(discovered, loaded);
                }
            }
            loaded.into_iter().collect()
        };
        let fresh = |parsed: super::discover::ParsedFile| (parsed.path, parsed.content);
        if !units.iter().any(is_overlaid) {
            return match load(units).and_then(merge_units) {
                Ok((namespaces, parsed_files)) => {
                    Ok((namespaces, parsed_files.into_iter().map(fresh).collect()))
                }
                Err(msg) => Err(Self::located_parse_errors(units, texts, msg)),
            };
        }
        if let Some(errors) = Self::overlay_parse_errors(sources, is_overlaid, load) {
            return Err(errors);
        }

        /// A unit from the unit cache, or the files of one with an overlay.
        enum Part<'a> {
            Unit(Result<Vec<LoadedUnit>, String>),
            Files(
                Vec<(
                    &'a String,
                    Result<Arc<Namespaces>, crate::lang::parser::ParseError>,
                )>,
            ),
        }
        let parts: Vec<Part> = units
            .par_iter()
            .map(|unit| {
                if is_overlaid(unit) {
                    Part::Files(Self::parse_unit_files(unit, texts))
                } else {
                    Part::Unit(load(std::slice::from_ref(unit)))
                }
            })
            .collect();

        let mut namespaces = Namespaces::new();
        let mut parsed_now = Vec::new();
        let mut parse_errors = crate::lang::errors::CompilerErrors::new();
        for (unit, part) in units.iter().zip(parts) {
            match part {
                Part::Unit(Ok(loaded)) => {
                    for unit in loaded {
                        for (ns_path, namespace) in unit.namespaces {
                            merge_namespace(
                                &mut namespaces,
                                ns_path,
                                namespace,
                                NsMergePolicy::Strict,
                            )
                            .map_err(Self::pipeline_error)?;
                        }
                        parsed_now.extend(unit.parsed_files.into_iter().map(fresh));
                    }
                }
                Part::Unit(Err(msg)) => {
                    let unit_errors =
                        Self::located_parse_errors(std::slice::from_ref(unit), texts, msg);
                    parse_errors.errors.extend(unit_errors.errors);
                    parse_errors.source_cache.extend(unit_errors.source_cache);
                }
                Part::Files(files) => {
                    for (file, parsed) in files {
                        match parsed {
                            Ok(parsed) => {
                                for (ns_path, namespace) in parsed.iter() {
                                    merge_namespace(
                                        &mut namespaces,
                                        ns_path.clone(),
                                        namespace.clone(),
                                        NsMergePolicy::Strict,
                                    )
                                    .map_err(Self::pipeline_error)?;
                                }
                            }
                            Err(parse_err) => {
                                Self::add_parse_error(&mut parse_errors, file, texts, &parse_err)
                            }
                        }
                        if let Some(Ok(text)) = texts.get(file) {
                            parsed_now.push((file.clone(), text.content.clone()));
                        }
                    }
                }
            }
        }
        if !parse_errors.is_empty() {
            return Err(parse_errors);
        }
        Ok((namespaces, parsed_now))
    }

    /// Parse a unit's files, in order. One that couldn't be read is left out.
    #[allow(clippy::type_complexity)]
    fn parse_unit_files<'a>(
        unit: &'a DiscoveredUnit,
        texts: &SourceTexts,
    ) -> Vec<(
        &'a String,
        Result<Arc<Namespaces>, crate::lang::parser::ParseError>,
    )> {
        unit.files
            .par_iter()
            .filter_map(|file| {
                let text = texts.get(file)?.as_ref().ok()?;
                Some((file, parse_text(file, text)))
            })
            .collect()
    }

    /// What [`Self::parse_units_for_check`] reports when a buffer has a
    /// syntax error, as most do between keystrokes, without decoding the
    /// units that parse. `None` when no buffer has one, or a unit's state
    /// isn't known yet.
    fn overlay_parse_errors(
        sources: &CheckSources,
        is_overlaid: impl Fn(&DiscoveredUnit) -> bool,
        load: impl Fn(&[DiscoveredUnit]) -> Result<Vec<LoadedUnit>, String>,
    ) -> Option<crate::lang::errors::CompilerErrors> {
        use crate::lang::ast::NsPath;

        let CheckSources { units, texts, .. } = sources;
        let broken = sources.overlaid.par_iter().any(
            |file| matches!(texts.get(file), Some(Ok(text)) if parse_text(file, text).is_err()),
        );
        if !broken {
            return None;
        }

        enum Part<'a> {
            Unit(&'a DiscoveredUnit, Arc<[NsPath]>),
            File(
                &'a String,
                Result<Arc<Namespaces>, crate::lang::parser::ParseError>,
            ),
        }
        let mut parts = Vec::new();
        for unit in units {
            if is_overlaid(unit) {
                let files = Self::parse_unit_files(unit, texts);
                parts.extend(
                    files
                        .into_iter()
                        .map(|(file, parsed)| Part::File(file, parsed)),
                );
            } else {
                parts.push(Part::Unit(unit, loaded_unit_namespaces(unit, texts)?));
            }
        }

        // Conflicting definitions are reported instead of parse errors. Only
        // a namespace that more than one part declares something in can have
        // them.
        let mut declared: AHashMap<&NsPath, usize> = AHashMap::new();
        for part in &parts {
            match part {
                Part::Unit(_, names) => names
                    .iter()
                    .for_each(|ns| *declared.entry(ns).or_default() += 1),
                Part::File(_, Ok(parsed)) => parsed
                    .iter()
                    .filter(|(_, namespace)| declares_anything(namespace))
                    .for_each(|(ns, _)| *declared.entry(ns).or_default() += 1),
                Part::File(_, Err(_)) => {}
            }
        }
        let shared = |ns: &NsPath| declared.get(ns).is_some_and(|parts| *parts > 1);
        let mut merged = Namespaces::new();
        for part in &parts {
            let loaded;
            let namespaces: Vec<(&NsPath, &crate::lang::ast::Namespace)> = match part {
                Part::Unit(unit, names) if names.iter().any(shared) => {
                    loaded = load(std::slice::from_ref(*unit)).ok()?;
                    loaded.iter().flat_map(|unit| &unit.namespaces).collect()
                }
                Part::File(_, Ok(parsed)) => parsed.iter().collect(),
                Part::Unit(..) | Part::File(_, Err(_)) => continue,
            };
            for (ns_path, namespace) in namespaces.into_iter().filter(|(ns, _)| shared(ns)) {
                if let Err(msg) = merge_namespace(
                    &mut merged,
                    ns_path.clone(),
                    namespace.clone(),
                    NsMergePolicy::Strict,
                ) {
                    return Some(Self::pipeline_error(msg));
                }
            }
        }

        let mut errors = crate::lang::errors::CompilerErrors::new();
        for part in &parts {
            if let Part::File(file, Err(parse_err)) = part {
                Self::add_parse_error(&mut errors, file, texts, parse_err);
            }
        }
        Some(errors)
    }

    /// An error of the whole check, with no location.
    fn pipeline_error(message: String) -> crate::lang::errors::CompilerErrors {
        let mut errors = crate::lang::errors::CompilerErrors::new();
        errors.add(crate::lang::errors::CompilerError::InvalidFunctionCall {
            func_name: "<pipeline>".to_string(),
            message,
            location: None,
        });
        errors
    }

    /// Parse each file directly to recover structured per-file errors with
    /// line/column information. Only runs on the failure path, and skips the
    /// units that loaded from these files before. Falls back to `fallback`
    /// (unlocated) when no file fails to parse, as when two files define the
    /// same name.
    fn located_parse_errors(
        units: &[DiscoveredUnit],
        texts: &SourceTexts,
        fallback: String,
    ) -> crate::lang::errors::CompilerErrors {
        let mut errs = crate::lang::errors::CompilerErrors::new();
        for unit in units {
            if loaded_unit_namespaces(unit, texts).is_some() {
                continue;
            }
            for (file_path, parsed) in Self::parse_unit_files(unit, texts) {
                if let Err(parse_err) = parsed {
                    Self::add_parse_error(&mut errs, file_path, texts, &parse_err);
                }
            }
        }
        if errs.is_empty() {
            // Couldn't pin down a specific file — fall back to the
            // pre-formatted aggregate string.
            return Self::pipeline_error(fallback);
        }
        errs
    }

    /// Add a file's parse error, with its text to render it from.
    fn add_parse_error(
        errors: &mut crate::lang::errors::CompilerErrors,
        file: &str,
        texts: &SourceTexts,
        parse_err: &crate::lang::parser::ParseError,
    ) {
        if let Some(Ok(text)) = texts.get(file) {
            errors.add_source(file.to_string(), text.content.clone());
        }
        errors.add(Self::parse_error_to_compiler_error(parse_err, file));
    }

    /// A parse error as a located diagnostic. Uses the raw message: the
    /// ariadne renderer in `to_diagnostics()` wraps it with the snippet at
    /// this location, so it must not embed a second pre-rendered report.
    fn parse_error_to_compiler_error(
        parse_err: &crate::lang::parser::ParseError,
        file_path: &str,
    ) -> crate::lang::errors::CompilerError {
        use crate::lang::errors::CompilerError;

        let location = crate::lang::errors::ErrorLocation {
            line: parse_err.location.line,
            column: parse_err.location.column,
            position: parse_err.location.position,
            length: parse_err.location.length.max(1),
            file: parse_err
                .location
                .file
                .clone()
                .or_else(|| Some(std::path::PathBuf::from(file_path))),
        };
        let code = parse_err.code();
        if code == "parse-error" {
            CompilerError::InvalidFunctionCall {
                func_name: "<parse>".to_string(),
                message: parse_err.message.clone(),
                location: Some(location),
            }
        } else {
            // A `where` misuse keeps its own code, as the constraint
            // diagnostics do.
            CompilerError::Constraint {
                code,
                message: parse_err.message.clone(),
                help: None,
                warning: false,
                location: Some(location),
            }
        }
    }

    /// Check project sources using the unified pipeline with full dependency loading
    /// This compiles all sources and reports any compilation errors without executing
    pub fn check_sources_pipeline_with_deps(
        src_paths: &[String],
        test_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
        color: bool,
    ) -> Result<(), String> {
        Self::check_sources_pipeline_with_context(
            src_paths,
            test_paths,
            conf,
            project_name,
            None,
            color,
        )
    }

    /// Check project sources with context requirements validation
    /// This compiles all sources, checks ctx requirements, and reports errors without executing
    pub fn check_sources_pipeline_with_context(
        src_paths: &[String],
        test_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
        context_storage: Option<&AHashMap<String, crate::val::Val>>,
        color: bool,
    ) -> Result<(), String> {
        Self::check_sources_pipeline_with_context_warnings(
            src_paths,
            test_paths,
            conf,
            project_name,
            context_storage,
            color,
            None,
        )
    }

    /// Like `check_sources_pipeline_with_context`, but additionally fills
    /// `warnings_out` with project-scoped, non-fatal warnings (e.g. deprecated
    /// API usage) collected during a successful check. Errors are still
    /// returned via `Err(String)`; warnings never affect the result.
    ///
    /// Required context values missing from `context_storage` are reported
    /// as `missing-context` warnings here rather than failing the check
    /// (`check_sources_pipeline_with_context` still fails on them).
    pub fn check_sources_pipeline_with_context_warnings(
        src_paths: &[String],
        test_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
        context_storage: Option<&AHashMap<String, crate::val::Val>>,
        color: bool,
        warnings_out: Option<&mut crate::lang::errors::CompilerErrors>,
    ) -> Result<(), String> {
        Self::check_selected_project(conf, project_name)?;

        // Delegate to unified pipeline with Check mode
        Self::run_unified_pipeline(
            src_paths,
            test_paths,
            conf,
            project_name,
            None, // target_file
            None, // eval_code
            PipelineMode::Check,
            None, // emitter
            None, // execution_context
            None, // event_publisher
            context_storage.cloned(),
            None, // database_pool
            None, // file_storage
            None, // store
            None, // embedding_provider
            None, // task_queue
            None, // stream_publisher
            color,
            warnings_out,
        )
        .map(|_| ())
    }

    pub(super) fn runtime_context_validation_policy(
        context_storage: Option<&AHashMap<String, crate::val::Val>>,
        run_namespaces: Vec<String>,
    ) -> ContextValidationPolicy {
        ContextValidationPolicy::RequireForRun {
            available: context_storage
                .map(|storage| storage.keys().cloned().collect())
                .unwrap_or_default(),
            run_namespaces,
        }
    }

    /// Where a function is defined, for diagnostics about its meta (meta
    /// values carry no spans, so they point at the function's name).
    fn function_location(
        program: &crate::lang::ast::Program,
        fqn: &str,
    ) -> Option<crate::lang::errors::ErrorLocation> {
        let (ns, name) = fqn.rsplit_once('/')?;
        let namespace = program
            .namespaces
            .iter()
            .find(|(path, _)| path.to_string() == ns)
            .map(|(_, namespace)| namespace)?;
        let src = namespace
            .scope
            .vars
            .keys()
            .filter(|var| var.deep_set.is_none() && var.sym.name() == name)
            .find_map(|var| var.src.as_ref())?;
        Some(crate::lang::errors::ErrorLocation {
            line: src.line,
            column: src.column,
            position: src.position,
            length: name.chars().count().max(1),
            file: src.file.as_ref().map(std::path::PathBuf::from),
        })
    }

    /// Recurring schedules the conf's schedule policy rejects: below the
    /// minimum interval, with no upcoming run, or not a valid cron once
    /// normalized. Each points at the scheduled function. Expects
    /// `extract_scheduled_functions` to have run; schedules it already
    /// rejects are skipped. The text check and the diagnostics check both
    /// report these. Also returns every schedule it validated.
    fn schedule_policy_errors(
        compiler: &crate::lang::Compiler,
        program: &crate::lang::ast::Program,
        conf: Option<&crate::val::Val>,
    ) -> (Vec<CheckedSchedule>, crate::lang::errors::CompilerErrors) {
        use crate::lang::errors::{CompilerError, CompilerErrors};

        let mut schedules = Vec::new();
        let mut errors = CompilerErrors::new();
        let Some(conf) = conf else {
            return (schedules, errors);
        };
        let policy = crate::db::SchedulePolicy::from_conf(conf);
        for (cron_expression, functions) in compiler.get_scheduled_functions() {
            // Extraction already reports a schedule that doesn't normalize
            // (`invalid-schedule`).
            if crate::db::normalize_recurring_schedule_expression(cron_expression).is_err() {
                continue;
            }
            let schedule = CheckedSchedule::new(cron_expression, policy.min_interval_secs);
            schedules.push(schedule.clone());
            let Some((code, message)) = schedule.problem else {
                continue;
            };
            for function in functions {
                let Some(crate::val::Val::Str(fqn)) = function.scheduled_function.get("fn") else {
                    continue;
                };
                errors.add(CompilerError::Constraint {
                    code,
                    message: format!("{message} (on {fqn})"),
                    help: None,
                    warning: false,
                    location: Self::function_location(program, &fqn),
                });
            }
        }
        (schedules, errors)
    }

    /// `meta {box: {min-size: ...}}` values that name no known size, each
    /// pointing at the function that declares it.
    fn box_size_errors(
        program: &crate::lang::ast::Program,
        box_requirements: &crate::lang::compiler::box_checker::ProgramBoxRequirements,
    ) -> crate::lang::errors::CompilerErrors {
        use crate::lang::errors::{CompilerError, CompilerErrors};

        let mut errors = CompilerErrors::new();
        for req in &box_requirements.requirements {
            if let Some(ref size) = req.requirement.min_size
                && crate::lang::compiler::box_checker::size_memory_mb(size).is_none()
            {
                errors.add(CompilerError::Constraint {
                    code: "invalid-box-size",
                    message: format!(
                        "Invalid box size '{}' in meta {{box: {{min-size: \"{}\"}}}} on {}",
                        size, size, req.fqn
                    ),
                    help: Some(
                        "Valid sizes: nano, micro, small, medium, large, xlarge, 2xlarge, 4xlarge"
                            .to_string(),
                    ),
                    warning: false,
                    location: Self::function_location(program, &req.fqn),
                });
            }
        }
        errors
    }

    /// Post-compile structural validations shared by build, check, and execute
    /// modes, with an explicit policy for runtime context satisfaction.
    ///
    /// These are cheap passes over the already-compiled program. Running them
    /// in Execute mode as well gives `run`/`eval` the same pre-flight failures
    /// `check` reports — before any user code executes — without paying for
    /// the separate check pipeline's second full compile.
    pub(super) fn validate_compiled_program(
        compiler: &mut crate::lang::Compiler,
        combined_program: &crate::lang::ast::Program,
        conf: Option<&crate::val::Val>,
        context_policy: ContextValidationPolicy,
        color: bool,
    ) -> Result<
        (
            crate::lang::compiler::ctx_checker::ProgramCtxRequirements,
            crate::lang::compiler::call_graph::CallGraph,
        ),
        String,
    > {
        // Validate event handlers (event parameter requirement) and every
        // function's `timeout` meta
        if let Err(e) = compiler.extract_event_handlers(combined_program) {
            let formatted = e.format_error(color);
            return Err(String::from("Function validation errors:\n") + &formatted);
        }

        // Validate scheduled functions (event parameter requirement)
        if let Err(e) = compiler.extract_scheduled_functions(combined_program) {
            let formatted = e.format_error(color);
            return Err(String::from("Scheduled function validation errors:\n") + &formatted);
        }
        let (_, schedule_errors) = Self::schedule_policy_errors(compiler, combined_program, conf);
        if !schedule_errors.is_empty() {
            return Err(schedule_errors.format_error(color));
        }

        // Build call graph once for both ctx and box requirement resolution
        let call_graph = crate::lang::compiler::call_graph::CallGraph::build(combined_program);

        // Check context requirements using call graph resolution
        // This only includes ctx requirements reachable from user code, and
        // for a run only those the run itself can reach.
        let ctx_requirements = call_graph.resolve_user_ctx_requirements(combined_program);

        let to_satisfy = match context_policy {
            _ if !ctx_requirements.has_requirements() => None,
            ContextValidationPolicy::CollectOnly => None,
            ContextValidationPolicy::RequireSatisfied(available) => {
                Some((ctx_requirements.clone(), available))
            }
            ContextValidationPolicy::RequireForRun {
                available,
                run_namespaces,
            } => Some((
                call_graph.resolve_run_ctx_requirements(combined_program, &run_namespaces),
                available,
            )),
        };
        if let Some((required, available_keys)) = to_satisfy {
            let ctx_result = crate::lang::compiler::ctx_checker::check_ctx_requirements(
                &required,
                &available_keys,
            );

            if !ctx_result.is_ok() {
                return Err(ctx_result.format_errors());
            }

            tracing::debug!(
                " Context requirements satisfied: {} required keys found",
                ctx_result.found_keys.len()
            );
        }

        // Check box requirements: validate size names and report
        let box_requirements = call_graph.resolve_user_box_requirements(combined_program);

        if box_requirements.has_requirements() {
            // Validate all declared size names are recognized
            let box_errors = Self::box_size_errors(combined_program, &box_requirements);
            if !box_errors.is_empty() {
                return Err(box_errors.format_error(color));
            }

            if let Some(min_size) = box_requirements.effective_min_size() {
                tracing::debug!(
                    " Box requirements: min-size={}, network={}, from {} function(s)",
                    min_size,
                    box_requirements.requires_network(),
                    box_requirements.requirements.len()
                );
            }
        }

        // Hand the resolved ctx requirements back so Execute mode can apply
        // defaults and secret keys without rebuilding the call graph, and
        // the graph for what else a check reports from it.
        Ok((ctx_requirements, call_graph))
    }

    /// Compile `units` with the target file and the eval input into one
    /// program, which the run `run_id` runs. With `leave_out`, the program is
    /// compiled without the hot-std functions it doesn't name (see
    /// `compiler::reach`).
    fn compile_units(
        units: &[DiscoveredUnit],
        texts: &SourceTexts,
        target_file: Option<&str>,
        eval_code: Option<&str>,
        run_id: Option<uuid::Uuid>,
        leave_out: bool,
        color: bool,
    ) -> Result<CompiledUnits, String> {
        // Phase 2: Parse units with per-package caching
        tracing::debug!(" Unified Pipeline: Phase 2 - Parsing with per-package cache...");
        let loaded_units: Vec<LoadedUnit> = {
            let _phase = crate::lang::phase_timing::phase("load-units");
            load_units(units, texts, color)
                .into_iter()
                .collect::<Result<_, String>>()?
        };
        // The target file alone can be a whole unit (`hot run` in a folder with
        // one Hot file): its namespaces are loaded already.
        let target_namespaces = target_file.and_then(|target| {
            let target = std::fs::canonicalize(target).ok()?;
            units
                .iter()
                .zip(&loaded_units)
                .find(|(discovered, _)| match discovered.files.as_slice() {
                    [file] => std::fs::canonicalize(file).is_ok_and(|file| file == target),
                    _ => false,
                })
                .map(|(_, loaded)| {
                    let names = loaded.namespaces.keys().map(ToString::to_string);
                    names.collect::<Vec<String>>()
                })
        });
        let mut library = match leave_out {
            true => namespaces_of_hot_std_alone(units, &loaded_units),
            false => AHashSet::new(),
        };
        let (namespaces, parsed_files) = merge_units(loaded_units)?;

        tracing::debug!(
            " Loaded {} namespaces from {} units",
            namespaces.len(),
            units.len()
        );

        // Handle target file if provided (not cached since it may be an ad-hoc file)
        let mut extra_parsed_files = Vec::new();
        if let Some(target_file) = target_file
            && target_namespaces.is_none()
        {
            let (parsed, errors) = parse_files_of(&[target_file.to_string()], texts, color);
            if !errors.is_empty() {
                return Err(format!(
                    "Parse errors in target file:\n{}",
                    errors.join("\n")
                ));
            }
            extra_parsed_files.extend(parsed);
        }

        // Create combined program by merging all namespaces
        let mut combined_program = crate::lang::ast::Program {
            namespaces,
            current_namespace: crate::lang::ast::NsPath::hot_main(),
        };

        // Add namespaces from target file. Member-merged: the target file is
        // usually also discovered as part of its source unit (run pushes the
        // file's directory onto src paths), and the same-file bindings are
        // deduplicated by merge_namespace.
        // The run's own namespaces (the target file's, then the eval
        // input's) run last, so the run's result is their last value.
        let mut run_namespaces: Vec<String> = target_namespaces.unwrap_or_default();
        for parsed in &extra_parsed_files {
            for (ns_path, namespace) in parsed.namespaces.iter() {
                run_namespaces.push(ns_path.to_string());
                tracing::debug!(
                    "  Found namespace '{}' with {} variables (from target file)",
                    ns_path,
                    namespace.scope.vars.len()
                );
                merge_namespace(
                    &mut combined_program.namespaces,
                    ns_path.clone(),
                    namespace.clone(),
                    NsMergePolicy::Strict,
                )?;
            }
        }

        // Combine all parsed files for source file tracking
        let all_parsed_files: Vec<_> = parsed_files.into_iter().chain(extra_parsed_files).collect();

        // Track if we have parse errors from eval code
        let mut has_parse_errors = false;
        let mut eval_parse_errors = Vec::new();
        // Store eval source content for pretty error reporting
        let mut eval_source_content: Option<String> = None;

        // Handle eval code if provided
        if let Some(code) = eval_code {
            // Use a unique namespace to prevent conflicts with user code
            // Format: ::hot::$run::run-<short-id> where short-id is last 12 chars of UUID without hyphens
            let eval_ns = if let Some(run_id) = run_id {
                let run_id_str = run_id.to_string();
                let run_id_no_hyphens = run_id_str.replace('-', "");
                let short_id = if run_id_no_hyphens.len() >= 12 {
                    &run_id_no_hyphens[run_id_no_hyphens.len() - 12..]
                } else {
                    &run_id_no_hyphens
                };
                format!("::hot::$run::run-{}", short_id)
            } else {
                let temp_uuid = uuid::Uuid::now_v7().to_string();
                let temp_no_hyphens = temp_uuid.replace('-', "");
                let short_id = if temp_no_hyphens.len() >= 12 {
                    &temp_no_hyphens[temp_no_hyphens.len() - 12..]
                } else {
                    &temp_no_hyphens
                };
                format!("::hot::$run::run-{}", short_id)
            };

            let eval_code_with_namespace = format!("{} ns\n{}", eval_ns, code);
            // Store eval code for pretty error reporting later
            eval_source_content = Some(eval_code_with_namespace.clone());
            tracing::debug!(" Parsing eval code with namespace: {}", eval_ns);
            match crate::lang::parser::parse_hot_file(&eval_code_with_namespace, "<eval>") {
                Ok(eval_program) => {
                    tracing::debug!(
                        "Eval program has {} namespaces",
                        eval_program.namespaces.len()
                    );
                    // Merge namespaces from eval code. Shadow policy: eval
                    // input may re-declare an existing name (REPL-style
                    // redefinition) and the newest binding wins, but other
                    // members of an existing namespace are preserved —
                    // previously an eval `::ns ns` declaration replaced the
                    // project's entire namespace.
                    for (ns_path, namespace) in eval_program.namespaces {
                        // Eval input may declare namespaces of its own; its
                        // result is the last one's last value.
                        run_namespaces.retain(|ns| *ns != ns_path.to_string());
                        run_namespaces.push(ns_path.to_string());
                        tracing::debug!(
                            "Merging eval namespace '{}' with {} variables",
                            ns_path,
                            namespace.scope.vars.len()
                        );
                        for (var, _value) in &namespace.scope.vars {
                            tracing::debug!("Eval variable: '{}'", var.sym.name());
                        }
                        merge_namespace(
                            &mut combined_program.namespaces,
                            ns_path,
                            namespace,
                            NsMergePolicy::Shadow,
                        )?;
                    }
                }
                Err(e) => {
                    has_parse_errors = true;
                    if let Some(formatted) = e.format_error(code, color) {
                        tracing::debug!("Parse error in eval code:\n{}", formatted);
                        eval_parse_errors.push(formatted);
                    } else {
                        let error_msg = format!("Parse error in eval code: {}", e);
                        eval_parse_errors.push(error_msg);
                    }
                }
            }
        }

        // Stop if ANY parse errors were found in eval code
        if has_parse_errors || !eval_parse_errors.is_empty() {
            return Err(String::from("Parse errors:\n") + &eval_parse_errors.join("\n"));
        }

        // What the run adds to a namespace of hot-std is its own.
        library.retain(|path| !run_namespaces.contains(&path.to_string()));
        let left_out = {
            let _phase = crate::lang::phase_timing::phase("leave-out-unnamed");
            crate::lang::compiler::reach::leave_out_unnamed(&mut combined_program, &library)
        };

        // Phase 1.5: Resolve variable references to namespace functions
        tracing::debug!(" Unified Pipeline: Phase 1.5 - Resolving variable references...");
        {
            let _phase = crate::lang::phase_timing::phase("resolve-var-refs");
            crate::lang::compiler::resolver::resolve_all_variable_references(&mut combined_program);
        }

        // Phase 2: Compile the combined program with two-pass approach
        tracing::debug!(" Unified Pipeline: Phase 2 - Compiling combined program...");
        let mut compiler = crate::lang::Compiler::new();

        // Set file information for all files (reuse already-parsed content for efficiency)
        for parsed in &all_parsed_files {
            compiler.add_source_file(
                std::path::PathBuf::from(&parsed.path),
                parsed.content.clone(),
            );
        }

        // Add eval source content for pretty error reporting
        if let Some(eval_content) = eval_source_content {
            compiler.add_source_file(std::path::PathBuf::from("<eval>"), eval_content);
        }

        // Set the primary file for the target file if available
        if let Some(target_file) = target_file {
            // Try to find content from already-parsed files first
            let content = all_parsed_files
                .iter()
                .find(|p| p.path == target_file)
                .map(|p| p.content.clone())
                .or_else(|| std::fs::read_to_string(target_file).ok());
            if let Some(content) = content {
                compiler.set_current_file(std::path::PathBuf::from(target_file), content);
            }
        }

        compiler.set_run_namespaces(run_namespaces.clone());

        // Try comprehensive compilation with validation first
        let compile_result = {
            let _phase = crate::lang::phase_timing::phase("compile-program (total)");
            compiler.compile_program(&mut combined_program)
        };
        if let Err(errors) = compile_result {
            let formatted = errors.format_error(color);
            return Err(String::from("Compile-time errors found:\n") + &formatted);
        }

        // Also check for call-lib validation errors (legacy support)
        let call_lib_errors = compiler.get_call_lib_errors();
        if !call_lib_errors.is_empty() {
            // Show all missing functions at once!
            let error_message = if call_lib_errors.len() == 1 {
                String::from("Compile-time error: ") + &call_lib_errors[0]
            } else {
                let formatted_errors = call_lib_errors
                    .iter()
                    .enumerate()
                    .map(|(i, err)| format!("  {}. {}", i + 1, err))
                    .collect::<Vec<_>>()
                    .join("\n");
                format!(
                    "Compile-time errors found ({} missing functions):\n{}",
                    call_lib_errors.len(),
                    formatted_errors
                )
            };
            return Err(error_message);
        }

        tracing::debug!(" Compilation successful!");
        if !left_out.is_empty() {
            compiler.set_left_out(left_out.put_back(&mut combined_program));
        }

        Ok(CompiledUnits {
            compiler,
            program: combined_program,
            run_namespaces,
        })
    }

    /// Unified pipeline for all operations (run, eval, test, repl)
    #[allow(clippy::too_many_arguments)]
    pub fn run_unified_pipeline(
        src_paths: &[String],
        test_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
        target_file: Option<&str>,
        eval_code: Option<&str>,
        mode: PipelineMode,
        emitter: Option<Arc<dyn crate::lang::emitter::EngineEventEmitter>>,
        execution_context: Option<crate::lang::event::ExecutionContext>,
        event_publisher: Option<Arc<dyn crate::lang::event::EventPublisher>>,
        context_storage: Option<AHashMap<String, crate::val::Val>>,
        database_pool: Option<Arc<crate::db::DatabasePool>>,
        file_storage: Option<Arc<dyn crate::file_storage::FileStorage>>,
        store: Option<Arc<dyn crate::store::Store>>,
        embedding_provider: Option<Arc<dyn crate::store::embedding::EmbeddingProvider>>,
        task_queue: Option<Arc<crate::queue::ProcessingQueue<crate::lang::hot::task::TaskRequest>>>,
        stream_publisher: Option<Arc<crate::stream::StreamPubSub>>,
        color: bool,
        mut warnings_out: Option<&mut crate::lang::errors::CompilerErrors>,
    ) -> Result<crate::val::Val, String> {
        tracing::debug!(" Unified Pipeline: Loading Hot dependencies...");
        tracing::debug!(" Source paths: {:?}", src_paths);
        tracing::debug!(" Test paths: {:?}", test_paths);
        tracing::debug!(" Mode: {:?}", mode);

        // Phase 1: Discover compilation units (packages and source paths)
        tracing::debug!(" Unified Pipeline: Phase 1 - Discovering compilation units...");
        let units = {
            let _phase = crate::lang::phase_timing::phase("discover-units");
            discover_compilation_units(conf, project_name, src_paths, test_paths)?
        };

        tracing::debug!(
            " Discovered {} compilation units: {}",
            units.len(),
            units
                .iter()
                .map(|u| u.unit.id())
                .collect::<Vec<_>>()
                .join(", ")
        );

        // NOTE: an ad hoc-eval fast path over the precompiled hot-std image
        // (lang::cache::std_artifact) lived here and was removed after
        // measurement: it ran ~191ms vs ~60ms for this classic path. The
        // image removes *compilation* of hot-std, but an eval snippet still
        // needs the full merged AST resolved and type-checked for
        // correctness (~110ms), so the image decode (~65ms) was pure
        // addition. Caching bytecode cannot skip semantic analysis of
        // arbitrary user code; the AST unit cache (6ms load) plus a normal
        // compile is strictly cheaper. The seeded compiler extension it used
        // (Compiler::seed_from_compiled / Engine::execute_eval_extension)
        // remains in use by the worker, where the build is already resident
        // in memory and no decode is paid.

        let services = RunServices {
            emitter,
            execution_context,
            event_publisher,
            context_storage,
            database_pool,
            file_storage,
            store,
            embedding_provider,
        };

        // A script that is run again as it was starts from its saved program.
        let mut texts = SourceTexts::default();
        let mut saved_run = None;
        if super::ends_with_its_program()
            && matches!(mode, PipelineMode::Execute)
            && eval_code.is_none()
            && let Some(target_file) = target_file
        {
            let _phase = crate::lang::phase_timing::phase("saved-program");
            texts = super::saved::read_units(&units);
            texts
                .entry(target_file.to_string())
                .or_insert_with(|| SourceText::read(target_file).map_err(|e| e.to_string()));
            saved_run = super::saved::SavedRun::of(
                crate::lang::cache::paths::get_run_cache_dir(),
                target_file,
                project_name,
                &units,
                &texts,
                services.context_storage.as_ref(),
                conf.map_or(0, |conf| {
                    crate::db::SchedulePolicy::from_conf(conf).min_interval_secs
                }),
            );
            if let Some(program) = saved_run.as_mut().and_then(|run| run.find()) {
                drop(_phase);
                return services.run_cached(program, conf, saved_run);
            }
        }

        let run_id = services.execution_context.as_ref().map(|ctx| ctx.run_id);
        let compile = |leave_out| {
            Self::compile_units(
                &units,
                &texts,
                target_file,
                eval_code,
                run_id,
                leave_out,
                color,
            )
        };
        // Only a program that runs once is compiled without what it doesn't
        // name. An error may suggest a name that was left out, so what is
        // reported is the error of the whole program.
        let compiled = match mode {
            PipelineMode::Execute if !saved_run.as_ref().is_some_and(|run| run.needs_all()) => {
                compile(true).or_else(|_| compile(false))
            }
            _ => compile(false),
        };
        let CompiledUnits {
            mut compiler,
            program: combined_program,
            run_namespaces,
        } = compiled?;
        let combined_program = crate::lang::ast::SharedProgram::new(combined_program);

        // Capture non-fatal deprecation warnings for the caller (scoped to
        // project files) without failing the check.
        if let Some(out) = warnings_out.as_deref_mut() {
            let project_files = Self::project_source_files(&units);
            *out = Self::scope_warnings_to_project(compiler.take_diagnostics(), &project_files);
        }

        // Registry authority is the complete program, never the additive
        // process-global tooling registry shared with other builds.
        // Only running code reads them, so a check doesn't build them.
        let runs_code = matches!(mode, PipelineMode::Execute | PipelineMode::Test { .. });
        let registries = runs_code.then(|| {
            let _phase = crate::lang::phase_timing::phase("tool-skill-registries");
            let tool_specs =
                crate::lang::compiler::artifact_extraction::tool_specs_of(&combined_program);
            super::leave_to_exit(&tool_specs);
            let skill_specs = Arc::new(compiler.build_skill_specs(&combined_program));
            (tool_specs, skill_specs)
        });
        let _registry_scopes = registries.as_ref().map(|(tool_specs, skill_specs)| {
            (
                crate::lang::hot::internal_mcp::ThreadRegistryGuard::install(tool_specs.clone()),
                crate::lang::hot::internal_skill::ThreadRegistryGuard::install(Arc::clone(
                    skill_specs,
                )),
            )
        });

        tracing::debug!(" Unified Pipeline: Phase 3 - Executing program...");

        // Phase 3: Execute based on mode
        match mode {
            PipelineMode::StructuralValidation => {
                Self::validate_compiled_program(
                    &mut compiler,
                    &combined_program,
                    conf,
                    ContextValidationPolicy::CollectOnly,
                    color,
                )?;

                tracing::debug!(" Unified Pipeline: structural validation completed successfully");
                Ok(crate::val::Val::Null)
            }
            PipelineMode::Check => {
                // Check mode: validate only, no VM execution
                tracing::debug!(" Unified Pipeline: Check mode - validating...");

                // A caller that collects warnings (`hot check`, `hot watch`)
                // gets unset required context values as warnings instead of a
                // failed check: values are supplied per environment, and
                // `run`/`eval` refuse to start without those they reach. Callers
                // without a warnings sink (the `hot dev` pre-check) keep the
                // strict policy.
                let context_policy = if warnings_out.is_some() {
                    ContextValidationPolicy::CollectOnly
                } else {
                    ContextValidationPolicy::RequireSatisfied(
                        services
                            .context_storage
                            .as_ref()
                            .map(|storage| storage.keys().cloned().collect())
                            .unwrap_or_default(),
                    )
                };
                let (ctx_requirements, call_graph) = Self::validate_compiled_program(
                    &mut compiler,
                    &combined_program,
                    conf,
                    context_policy,
                    color,
                )?;

                if let Some(out) = warnings_out {
                    let available: AHashSet<String> = services
                        .context_storage
                        .as_ref()
                        .map(|storage| storage.keys().cloned().collect())
                        .unwrap_or_default();
                    let ctx_result = crate::lang::compiler::ctx_checker::check_ctx_requirements(
                        &ctx_requirements,
                        &available,
                    );
                    for missing in &ctx_result.missing {
                        let location =
                            Self::function_location(&combined_program, &missing.namespace);
                        out.add_warning(missing.to_compiler_error(location));
                    }
                    out.package_keys = call_graph.resolve_user_package_keys(&combined_program);
                    out.drop_missing_context(|key| available.contains(key));
                }

                tracing::debug!(" Unified Pipeline: Check completed successfully");
                Ok(crate::val::Val::Null)
            }
            PipelineMode::Execute => {
                // Run the same post-compile validations as Check mode before
                // any user code executes. This preserves pre-flight failures
                // (e.g. missing required ctx keys) for run/eval without a
                // separate check pipeline pass. The returned ctx
                // requirements are reused below for defaults/secret keys.
                let (ctx_requirements, _) = {
                    let _phase = crate::lang::phase_timing::phase("validate-compiled");
                    Self::validate_compiled_program(
                        &mut compiler,
                        &combined_program,
                        conf,
                        Self::runtime_context_validation_policy(
                            services.context_storage.as_ref(),
                            run_namespaces,
                        ),
                        color,
                    )?
                };

                // The program is one a run may start from: it is compiled and
                // passed validation.
                if let Some(run) = &saved_run {
                    let _phase = crate::lang::phase_timing::phase("save-program");
                    if run.is_worth_saving()
                        && let Some((tool_specs, skill_specs)) = &registries
                    {
                        let parts = compiler.into_compiled_parts();
                        let program = run.save(CachedBytecodeArtifacts {
                            program: parts.program,
                            function_mapping: parts.function_mapping,
                            core_functions: parts.core_functions,
                            type_implementations: parts.type_implementations,
                            hot_ast: crate::lang::ast::HotAst::from_shared(combined_program),
                            tool_specs: tool_specs.clone(),
                            skill_specs: (**skill_specs).clone(),
                        });
                        drop(_phase);
                        return services.run_cached(program, conf, saved_run);
                    }
                    run.note();
                }

                // Compilation is over: the compiler's output and the AST move
                // into the VM rather than being copied for it.
                let _vm_phase = crate::lang::phase_timing::phase("vm-setup");
                let parts = compiler.into_runtime_parts();
                let hot_ast = Arc::new(crate::lang::ast::HotAst::from_shared(combined_program));
                super::leave_to_exit(&hot_ast);
                let vm = crate::lang::VirtualMachine::new(
                    parts.program,
                    Some(hot_ast),
                    parts.function_mapping,
                    parts.core_functions,
                    parts.type_implementations,
                    parts.core_variables,
                    conf.cloned(),
                );
                super::leave_to_exit(&vm.program);
                drop(_vm_phase);

                // The validation pass resolved the ctx requirements already
                // (call graph built once).
                services.run(
                    vm,
                    ctx_requirements.all_defaults(),
                    ctx_requirements.all_secret_keys(),
                    saved_run,
                )
            }
            PipelineMode::Test {
                pattern,
                capture_output,
            } => {
                // Execute the Hot test runner functions
                tracing::debug!(" Unified Pipeline: Running tests...");

                // Only a test run has a harness: the clock tests may fix, and
                // the events and schedules they deliver themselves.
                let _test_harness = crate::lang::hot::test::ThreadHarnessGuard::install(Arc::new(
                    crate::lang::hot::test::TestHarness::default(),
                ));

                // Create VM for test execution using Arc for efficient sharing
                let _vm_phase = crate::lang::phase_timing::phase("vm-setup");
                // Read the ctx requirements off the AST before it moves into
                // the VM; they are applied once the VM exists.
                let ctx_requirements =
                    crate::lang::compiler::ctx_checker::extract_ctx_requirements_via_call_graph(
                        &combined_program,
                    );
                let parts = compiler.into_runtime_parts();
                let hot_ast = Arc::new(crate::lang::ast::HotAst::from_shared(combined_program));
                let mut vm = crate::lang::VirtualMachine::new(
                    parts.program,
                    Some(hot_ast),
                    parts.function_mapping,
                    parts.core_functions,
                    parts.type_implementations,
                    parts.core_variables,
                    conf.cloned(),
                );

                services.give_to(
                    &mut vm,
                    ctx_requirements.all_defaults(),
                    ctx_requirements.all_secret_keys(),
                );
                if let Some(tq) = task_queue {
                    vm.set_task_queue(tq);
                }
                if let Some(sp) = stream_publisher {
                    vm.set_stream_publisher(sp);
                }
                drop(_vm_phase);

                let initialized = {
                    let _phase = crate::lang::phase_timing::phase("vm-execute (module init)");
                    vm.execute()
                };
                match initialized {
                    Ok(_) => {
                        let _phase = crate::lang::phase_timing::phase("run-tests");
                        // Call the Hot test runner once using the initialized VM
                        let test_result = if let Some(pattern) = pattern {
                            tracing::debug!(" Running tests matching pattern: {}", pattern);
                            Self::call_test_runner_with_pattern(
                                &mut vm,
                                &pattern,
                                capture_output,
                                color,
                            )
                        } else {
                            tracing::debug!(" Running all tests via Hot test runner");
                            Self::call_test_runner(&mut vm, capture_output, color)
                        };

                        match test_result {
                            Ok(val) => Ok(val),
                            Err(e) => {
                                // Fallback: if the Hot runner already set ::hot::test/test-run-success,
                                // use that value instead of failing the whole run.
                                // Debug-level only: the returned Err surfaces
                                // to the user via the CLI.
                                tracing::debug!(" Test execution failed: {}", e);
                                if let Ok(val) = vm.lookup_variable("::hot::test/test-run-success")
                                {
                                    // Accept Bool or Result.Ok variant ({$type: "::hot::type/Result.Ok", $val: ...})
                                    let success = match &val {
                                        crate::val::Val::Bool(b) => *b,
                                        crate::val::Val::Map(m) => {
                                            let v = m.get(&crate::val::Val::from("$type"));
                                            if let Some(crate::val::Val::Str(type_name)) = v
                                                && &**type_name == "::hot::type/Result.Ok"
                                            {
                                                // Extract $val field
                                                if let Some(ok_val) =
                                                    m.get(&crate::val::Val::from("$val"))
                                                {
                                                    matches!(ok_val, crate::val::Val::Bool(true))
                                                } else {
                                                    false
                                                }
                                            } else {
                                                false
                                            }
                                        }
                                        _ => false,
                                    };
                                    return Ok(crate::val::Val::Bool(success));
                                }
                                // The message already says the test runner
                                // failed; don't stack another prefix on it.
                                Err(e)
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!(" Unified Pipeline execution failed before tests: {}", e);
                        Err(format!("Execution failed before tests: {}", e))
                    }
                }
            }
        }
    }

    /// Unified pipeline that returns both execution result and compilation artifacts
    /// This eliminates double-compilation on first run in the worker
    #[allow(clippy::too_many_arguments)]
    pub fn run_unified_pipeline_with_artifacts(
        src_paths: &[String],
        test_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
        target_file: Option<&str>,
        eval_code: Option<&str>,
        emitter: Option<Arc<dyn crate::lang::emitter::EngineEventEmitter>>,
        execution_context: Option<crate::lang::event::ExecutionContext>,
        event_publisher: Option<Arc<dyn crate::lang::event::EventPublisher>>,
        context_storage: Option<AHashMap<String, crate::val::Val>>,
        database_pool: Option<Arc<crate::db::DatabasePool>>,
        file_storage: Option<Arc<dyn crate::file_storage::FileStorage>>,
        stream_publisher: Option<Arc<crate::stream::StreamPubSub>>,
        store: Option<Arc<dyn crate::store::Store>>,
        embedding_provider: Option<Arc<dyn crate::store::embedding::EmbeddingProvider>>,
        color: bool,
    ) -> Result<ExecutionWithArtifacts, String> {
        Self::run_unified_pipeline_artifacts_internal(
            src_paths,
            test_paths,
            conf,
            project_name,
            target_file,
            eval_code,
            emitter,
            execution_context,
            event_publisher,
            context_storage,
            database_pool,
            file_storage,
            stream_publisher,
            store,
            embedding_provider,
            color,
            true,
        )
    }

    /// Compilation can stop before initialization when no execution scope exists.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_unified_pipeline_artifacts_internal(
        src_paths: &[String],
        test_paths: &[String],
        conf: Option<&crate::val::Val>,
        project_name: Option<&str>,
        target_file: Option<&str>,
        eval_code: Option<&str>,
        emitter: Option<Arc<dyn crate::lang::emitter::EngineEventEmitter>>,
        execution_context: Option<crate::lang::event::ExecutionContext>,
        event_publisher: Option<Arc<dyn crate::lang::event::EventPublisher>>,
        context_storage: Option<AHashMap<String, crate::val::Val>>,
        database_pool: Option<Arc<crate::db::DatabasePool>>,
        file_storage: Option<Arc<dyn crate::file_storage::FileStorage>>,
        stream_publisher: Option<Arc<crate::stream::StreamPubSub>>,
        store: Option<Arc<dyn crate::store::Store>>,
        embedding_provider: Option<Arc<dyn crate::store::embedding::EmbeddingProvider>>,
        color: bool,
        execute_program: bool,
    ) -> Result<ExecutionWithArtifacts, String> {
        tracing::debug!(" Unified Pipeline (with artifacts): Loading Hot dependencies...");

        // Discover compilation units so stable units (`hot-std`, project
        // dependencies, and live-project source/test paths) hit `UnitCache`
        // instead of reparsing all 100+ std/package files on every cold compile.
        // For packaged bundle builds (`conf.is_none()`), `hot-std` still hits
        // the machine-scoped `UnitCache`, while ephemeral `build-<uuid>` source
        // directories parse directly via bounded `PARSE_CACHE` without writing
        // throwaway `.ast.zst` files to disk.
        let mut cached_units: Vec<super::discover::DiscoveredUnit> = Vec::new();
        let mut uncached_files: Vec<String> = Vec::new();
        let mut loaded_packages = AHashSet::new();

        // Always inject hot-std FIRST from system location
        // hot-std is tied to the Hot runtime version, so bundles don't include it
        // and both live and bundle builds use the system hot-std
        let has_sources = !src_paths.is_empty() || !test_paths.is_empty() || conf.is_some();
        tracing::debug!(
            "run_unified_pipeline: has_sources={}, src_paths={}, test_paths={}, conf={}",
            has_sources,
            src_paths.len(),
            test_paths.len(),
            conf.is_some()
        );
        if has_sources {
            let resolver = crate::lang::project::DependencyResolver::default();
            let hot_std = resolver.get_hot_std_dependency();
            let hot_std_path = hot_std.resolved_path.to_string_lossy().to_string();

            // hot-std's src-paths only, as `hot check` and `hot run` load it:
            // its test/ folder and pkg.hot are not part of the program
            match Self::discover_dependency_source_files(&hot_std.resolved_path) {
                Ok(files) if !files.is_empty() => {
                    tracing::debug!(
                        "Injecting hot-std from system: {} ({} files)",
                        hot_std_path,
                        files.len()
                    );
                    cached_units.push(super::discover::DiscoveredUnit {
                        unit: crate::lang::cache::unit_cache::CompilationUnit::Package {
                            name: "hot-std".to_string(),
                            path: hot_std.resolved_path.clone(),
                        },
                        files,
                    });
                    loaded_packages.insert("hot-std".to_string());
                }
                Ok(_) => {
                    tracing::error!(
                        "hot-std found at {} but contains no .hot files!",
                        hot_std_path
                    );
                }
                Err(e) => {
                    tracing::error!(
                        "Failed to discover hot-std files at {}: {}",
                        hot_std_path,
                        e
                    );
                }
            }
        }

        // Load project dependencies in the correct order if configuration is provided
        if let (Some(conf), Some(project_name)) = (conf, project_name) {
            match crate::project::get_resolved_project_dependencies(conf, project_name) {
                Ok(resolved_deps) => {
                    for dep in &resolved_deps {
                        // Skip hot-std since we already loaded it above
                        if loaded_packages.contains(&dep.name) {
                            continue;
                        }
                        // Use discover_dependency_source_files to only load src_paths, not test_paths
                        match Self::discover_dependency_source_files(&dep.resolved_path) {
                            Ok(files) if !files.is_empty() => {
                                cached_units.push(super::discover::DiscoveredUnit {
                                    unit:
                                        crate::lang::cache::unit_cache::CompilationUnit::Package {
                                            name: dep.name.clone(),
                                            path: dep.resolved_path.clone(),
                                        },
                                    files,
                                });
                                loaded_packages.insert(dep.name.clone());
                            }
                            Ok(_) => {
                                loaded_packages.insert(dep.name.clone());
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "Warning: Failed to discover files in dependency '{}': {}",
                                    dep.name,
                                    e
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("Warning: Failed to load project dependencies: {}", e);
                }
            }
        }

        // Only persist SourcePath units in the on-disk UnitCache for named live
        // projects (`conf.is_some() && project_name.is_some()`). Bundle builds
        // (including `hot_worker`'s compile-on-miss path, which passes
        // `Some(&worker_conf)` with `project_name = None`) extract into
        // ephemeral `build-<uuid>` directories; caching those under UnitCache
        // would leave unpruned `.ast.zst` and `.lock` files per deploy.
        let cache_source_units = conf.is_some() && project_name.is_some();

        // Load source files
        for (idx, src_path) in src_paths.iter().enumerate() {
            match Self::discover_hot_files(src_path) {
                Ok(files) if !files.is_empty() => {
                    if cache_source_units {
                        let name = std::path::Path::new(src_path)
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| format!("src-{}", idx));
                        cached_units.push(super::discover::DiscoveredUnit {
                            unit: crate::lang::cache::unit_cache::CompilationUnit::SourcePath {
                                name,
                                path: std::path::PathBuf::from(src_path),
                            },
                            files,
                        });
                    } else {
                        uncached_files.extend(files);
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!("Warning: Failed to discover files in {}: {}", src_path, e)
                }
            }
        }

        // Load test files
        for (idx, test_path) in test_paths.iter().enumerate() {
            match Self::discover_hot_files(test_path) {
                Ok(files) if !files.is_empty() => {
                    if cache_source_units {
                        let name = std::path::Path::new(test_path)
                            .file_name()
                            .map(|n| format!("test-{}", n.to_string_lossy()))
                            .unwrap_or_else(|| format!("test-{}", idx));
                        cached_units.push(super::discover::DiscoveredUnit {
                            unit: crate::lang::cache::unit_cache::CompilationUnit::SourcePath {
                                name,
                                path: std::path::PathBuf::from(test_path),
                            },
                            files,
                        });
                    } else {
                        uncached_files.extend(files);
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!("Warning: Failed to discover files in {}: {}", test_path, e)
                }
            }
        }

        // Load cached units (hot-std, project deps, and live-project sources)
        let (mut namespaces, mut parsed_files) = if cached_units.is_empty() {
            (indexmap::IndexMap::new(), Vec::new())
        } else {
            parse_units_with_cache(&cached_units, color)?
        };

        // Parse any uncached bundle source/test files in parallel (deduped)
        if !uncached_files.is_empty() {
            let mut seen = AHashSet::new();
            uncached_files.retain(|file| seen.insert(file.clone()));
            let (bundle_parsed, parse_errors) = parse_files_parallel(&uncached_files, color);
            if !parse_errors.is_empty() {
                return Err(format!("Parse errors:\n{}", parse_errors.join("\n")));
            }
            for parsed in &bundle_parsed {
                super::discover::merge_program_namespaces_strict(
                    &mut namespaces,
                    (*parsed.namespaces).clone(),
                )?;
            }
            parsed_files.extend(bundle_parsed);
        }

        let mut combined_program = crate::lang::ast::Program {
            namespaces,
            current_namespace: crate::lang::ast::NsPath::hot_main(),
        };

        // Resolve variable references on the BASE program (before eval code)
        crate::lang::compiler::resolver::resolve_all_variable_references(&mut combined_program);

        // Compile the BASE program (without eval code) for caching
        let mut compiler = crate::lang::compiler::Compiler::new();

        // Set file information for error reporting (reuse already-loaded content)
        for parsed in &parsed_files {
            compiler.add_source_file(
                std::path::PathBuf::from(&parsed.path),
                parsed.content.clone(),
            );
        }

        if let Some(target_file) = target_file
            && let Ok(content) = std::fs::read_to_string(target_file)
        {
            compiler.set_current_file(std::path::PathBuf::from(target_file), content);
        }

        // Compile base program with validation
        compiler
            .compile_program(&mut combined_program)
            .map_err(|errors| format!("Compilation errors:\n{}", errors.format_error(color)))?;

        // Cache construction has no runtime principal or service handles. Even
        // module initializers are user code: defer them until the cached program
        // is invoked with its authorized scope and configured storage services.
        // Skip building throwaway tool/skill spec registries and move all
        // compiler outputs directly into `CompilationArtifacts` without cloning.
        if !execute_program {
            tracing::debug!(" Base compilation successful, extracting artifacts for caching...");
            let hot_ast = crate::lang::ast::HotAst::from_program(combined_program);
            let parts = compiler.into_compiled_parts();
            let artifacts = CompilationArtifacts {
                program: parts.program,
                function_mapping: parts.function_mapping,
                core_functions: parts.core_functions,
                type_implementations: parts.type_implementations,
                hot_ast,
            };
            return Ok(ExecutionWithArtifacts {
                result: crate::val::Val::Null,
                artifacts: Some(artifacts),
            });
        }

        // Registry authority is the complete program, never the additive
        // process-global tooling registry shared with other builds.
        let _tool_scope = crate::lang::hot::internal_mcp::ThreadRegistryGuard::install(
            compiler.build_tool_specs(&combined_program),
        );
        let _skill_scope = crate::lang::hot::internal_skill::ThreadRegistryGuard::install(
            Arc::new(compiler.build_skill_specs(&combined_program)),
        );

        tracing::debug!(" Base compilation successful, extracting artifacts for caching...");

        let ast_program = crate::lang::ast::SharedProgram::new(combined_program);
        let hot_ast = crate::lang::ast::HotAst::from_shared(ast_program.clone());

        // Extract compilation artifacts from BASE program (without eval code)
        // This is critical: cached artifacts must NOT include eval code
        let artifacts = CompilationArtifacts {
            program: compiler.get_program().clone(),
            function_mapping: compiler.get_function_mapping().clone(),
            core_functions: compiler.get_core_functions().clone(),
            type_implementations: compiler.get_type_implementations().clone(),
            hot_ast: hot_ast.clone(),
        };

        // Eval extends the base through the same seeded compiler path used by
        // persisted bytecode cache hits. Cacheable artifacts remain base-only.
        if let Some(code) = eval_code {
            let result = Self::execute_eval_extension(
                code,
                compiler.seed(),
                &ast_program,
                super::cache::EvalRuntimeOptions {
                    conf,
                    emitter,
                    execution_context,
                    event_publisher,
                    context_storage,
                    database_pool,
                    file_storage,
                    store,
                    embedding_provider,
                    task_queue: None,
                    stream_publisher,
                    color,
                    warnings_out: None,
                },
            )?;
            return Ok(ExecutionWithArtifacts {
                result,
                artifacts: Some(artifacts),
            });
        }

        // Extract ctx requirements via call graph
        let ctx_requirements =
            crate::lang::compiler::ctx_checker::extract_ctx_requirements_via_call_graph(
                &ast_program,
            );

        // Execute the program, moving compiler parts into the VM
        let runtime_parts = compiler.into_runtime_parts();
        let mut vm = crate::lang::VirtualMachine::new(
            runtime_parts.program,
            Some(Arc::new(hot_ast)),
            runtime_parts.function_mapping,
            runtime_parts.core_functions,
            runtime_parts.type_implementations,
            runtime_parts.core_variables,
            conf.cloned(),
        );

        // Configure VM with optional features
        if let Some(emitter) = emitter {
            vm.set_emitter(emitter);
        }
        if let Some(execution_context) = execution_context {
            vm.set_execution_context(execution_context);
        }
        if let Some(event_publisher) = event_publisher {
            vm.set_event_publisher(event_publisher);
        }
        if let Some(context_storage) = context_storage {
            vm.context_storage = context_storage;
        }

        // Apply defaults + secret keys
        vm.apply_ctx_defaults(ctx_requirements.all_defaults());
        vm.secret_keys = ctx_requirements.all_secret_keys();
        vm.sync_secret_keys_to_execution_context();

        if let Some(db_pool) = database_pool {
            vm.set_database_pool(db_pool);
        }
        if let Some(storage) = file_storage {
            vm.set_file_storage(storage);
        }
        if let Some(s) = store {
            vm.set_store(s);
        }
        if let Some(ep) = embedding_provider {
            vm.set_embedding_provider(ep);
        }
        if let Some(publisher) = stream_publisher {
            vm.set_stream_publisher(publisher);
        }

        // Execute
        let result = vm
            .execute()
            .map_err(|e| format!("Execution failed: {}", e))?;

        Ok(ExecutionWithArtifacts {
            result,
            artifacts: Some(artifacts),
        })
    }

    /// Call the Hot test runner function ::hot::test/run-tests(capture-output)
    fn call_test_runner(
        vm: &mut crate::lang::VirtualMachine,
        capture_output: bool,
        color: bool,
    ) -> Result<crate::val::Val, String> {
        tracing::debug!(" Calling ::hot::test/run-tests({})", capture_output);

        // Call the Hot function ::hot::test/run-tests with capture_output parameter
        let args = vec![crate::val::Val::Bool(capture_output)];

        tracing::debug!("Starting test execution...");

        let result = vm.execute_function_call_by_name("::hot::test/run-tests", &args);

        match result {
            Ok(result) => {
                tracing::debug!("Test execution completed successfully");
                // Bool means ran-and-passed/failed; the no-tests sentinel
                // travels through unchanged so the CLI can distinguish
                // "tests failed" from "nothing ran".
                match result {
                    crate::val::Val::Bool(_) => Ok(result),
                    crate::val::Val::Str(ref s)
                        if &**s == crate::lang::engine::NO_TESTS_SENTINEL =>
                    {
                        Ok(result)
                    }
                    _ => {
                        tracing::warn!(" Test runner returned non-boolean result: {:?}", result);
                        Ok(crate::val::Val::Bool(false))
                    }
                }
            }
            Err(e) => {
                // Debug-level only: the returned Err surfaces to the user via
                // the CLI, so an error-level log here would print the same
                // failure twice (once as a raw Debug struct).
                tracing::debug!(" Failed to call test runner: {:?}", e);

                // Use the enhanced RuntimeError formatting
                if let crate::lang::runtime::vm::VmError::RuntimeError(runtime_error) = &e {
                    // Try to create a pretty ariadne report if we have source location
                    if let Some(ref location) = runtime_error.location
                        && let Some(ref file_path) = location.file
                        && let Some(file_str) = file_path.to_str()
                        && let Some(source_content) =
                            vm.program.source_map.get_file_content(file_str)
                        && let Some(pretty_report) =
                            runtime_error.format_error(source_content, color)
                    {
                        return Err(format!("Failed to call test runner:\n{}", pretty_report));
                    }

                    // Fallback to the Display implementation which includes function context
                    Err(format!("Failed to call test runner: {}", runtime_error))
                } else {
                    Err(format!("Failed to call test runner: {:?}", e))
                }
            }
        }
    }

    /// Call the Hot test runner function ::hot::test/run-matching-tests(pattern, capture-output)
    fn call_test_runner_with_pattern(
        vm: &mut crate::lang::VirtualMachine,
        pattern: &str,
        capture_output: bool,
        _color: bool,
    ) -> Result<crate::val::Val, String> {
        tracing::debug!(
            " Calling ::hot::test/run-matching-tests({}, {})",
            pattern,
            capture_output
        );

        // Call the Hot function ::hot::test/run-matching-tests with pattern and capture_output parameters
        let args = vec![
            crate::val::Val::from(pattern.to_string()),
            crate::val::Val::Bool(capture_output),
        ];
        match vm.execute_function_call_by_name("::hot::test/run-matching-tests", &args) {
            Ok(result) => {
                // Bool means ran; the no-tests sentinel travels through so a
                // pattern matching nothing is distinguishable from failures.
                match result {
                    crate::val::Val::Bool(_) => Ok(result),
                    crate::val::Val::Str(ref s)
                        if &**s == crate::lang::engine::NO_TESTS_SENTINEL =>
                    {
                        Ok(result)
                    }
                    _ => {
                        tracing::warn!(" Test runner returned non-boolean result: {:?}", result);
                        Ok(crate::val::Val::Bool(false))
                    }
                }
            }
            Err(e) => {
                // Debug-level only: the returned Err surfaces to the user via
                // the CLI, so an error-level log here would print the same
                // failure twice (once as a raw Debug struct).
                tracing::debug!(" Failed to call test runner with pattern: {:?}", e);

                // If the error is about tests-failed variable not found, fall back to direct test discovery
                if e.to_string().contains("tests-failed") {
                    tracing::warn!(
                        "Hot test runner failed with scoping issue, falling back to direct test discovery"
                    );
                    Err(format!("Hot test runner scoping issue: {}", e))
                } else {
                    Err(format!("Failed to call test runner: {}", e))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `hot check` accepts a variant whose payload is a type expression, as
    /// `hot run` builds it (`run_test::enum_variants_carry_type_expression_payloads`).
    #[test]
    fn check_accepts_type_expression_variant_payloads() {
        let temp = tempfile::tempdir().unwrap();
        let src_dir = temp.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(
            src_dir.join("status.hot"),
            r#"::status ns

Ask type { key: Str }
Status enum { One(Ask), Many(Vec<Ask>), Maybe(Ask?) }

main fn (): Status {
    Status.Many([Ask(key: "a")])
}
"#,
        )
        .unwrap();
        let diagnostics = Engine::check_sources_pipeline_diagnostics(
            &[src_dir.to_string_lossy().to_string()],
            &[],
            None,
            None,
        );
        assert!(diagnostics.is_empty(), "errors: {:?}", diagnostics.errors);
    }

    /// A source dir with one function that requires the `api.key` context value.
    fn write_required_ctx_src(root: &std::path::Path) -> Vec<String> {
        let src_dir = root.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(
            src_dir.join("required_ctx.hot"),
            r#"::required_ctx ns

needs-key
meta {ctx: {"api.key": {required: true}}}
fn (): Str { "unused" }
"#,
        )
        .unwrap();
        vec![src_dir.to_string_lossy().to_string()]
    }

    /// A function in a file with no `ns` declaration lives in the root
    /// namespace, which a hot-std file creates first. It is still project
    /// code, so its required context value warns.
    #[test]
    fn warning_check_reports_missing_ctx_in_the_root_namespace() {
        let temp = tempfile::tempdir().unwrap();
        let src_dir = temp.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(
            src_dir.join("no_ns.hot"),
            r#"needs-root-key
meta {ctx: {"root.key": {required: true}}}
fn (): Str { "unused" }
"#,
        )
        .unwrap();

        let mut warnings = crate::lang::errors::CompilerErrors::new();
        Engine::check_sources_pipeline_with_context_warnings(
            &[src_dir.to_string_lossy().to_string()],
            &[],
            None,
            None,
            Some(&AHashMap::new()),
            false,
            Some(&mut warnings),
        )
        .expect("an unset context value should not fail `hot check`");
        let reported: Vec<_> = warnings
            .warnings
            .iter()
            .filter(|w| w.code() == "missing-context")
            .map(|w| w.to_string())
            .collect();
        assert_eq!(reported.len(), 1, "warnings: {:?}", warnings.warnings);
        assert!(reported[0].contains("'root.key'"), "{reported:?}");
    }

    #[test]
    fn warning_check_reports_missing_ctx_without_failing() {
        let temp = tempfile::tempdir().unwrap();
        let src_paths = write_required_ctx_src(temp.path());
        let missing_ctx = |warnings: &crate::lang::errors::CompilerErrors| {
            warnings
                .warnings
                .iter()
                .filter(|w| w.code() == "missing-context")
                .map(|w| w.to_string())
                .collect::<Vec<_>>()
        };

        let mut warnings = crate::lang::errors::CompilerErrors::new();
        Engine::check_sources_pipeline_with_context_warnings(
            &src_paths,
            &[],
            None,
            None,
            Some(&AHashMap::new()),
            false,
            Some(&mut warnings),
        )
        .expect("an unset context value should not fail `hot check`");
        let reported = missing_ctx(&warnings);
        assert_eq!(reported.len(), 1, "warnings: {:?}", warnings.warnings);
        assert!(reported[0].contains("Missing required context variable 'api.key'"));

        let mut context = AHashMap::new();
        context.insert("api.key".to_string(), crate::val::Val::from("set"));
        let mut warnings = crate::lang::errors::CompilerErrors::new();
        Engine::check_sources_pipeline_with_context_warnings(
            &src_paths,
            &[],
            None,
            None,
            Some(&context),
            false,
            Some(&mut warnings),
        )
        .unwrap();
        assert!(missing_ctx(&warnings).is_empty());

        // `hot check --check.format json` reports it as a warning too.
        let diagnostics = Engine::check_sources_pipeline_diagnostics_with_ctx(
            &src_paths,
            &[],
            None,
            None,
            Some(&AHashSet::new()),
        );
        assert!(diagnostics.is_empty(), "errors: {:?}", diagnostics.errors);
        assert_eq!(missing_ctx(&diagnostics).len(), 1);
    }

    /// A source dir with one scheduled function, `::sched/job`, declared
    /// on line 3.
    fn write_scheduled_src(root: &std::path::Path, schedule: &str, params: &str) -> Vec<String> {
        let src_dir = root.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(
            src_dir.join("sched.hot"),
            format!("::sched ns\n\njob meta {{schedule: \"{schedule}\"}}\nfn ({params}) {{ 1 }}\n"),
        )
        .unwrap();
        vec![src_dir.to_string_lossy().to_string()]
    }

    fn check_text(src_paths: &[String], conf: &crate::val::Val) -> Result<(), String> {
        Engine::check_sources_pipeline_with_context_warnings(
            src_paths,
            &[],
            Some(conf),
            None,
            Some(&AHashMap::new()),
            false,
            Some(&mut crate::lang::errors::CompilerErrors::new()),
        )
    }

    fn check_json(
        src_paths: &[String],
        conf: &crate::val::Val,
    ) -> Vec<crate::lang::errors::Diagnostic> {
        Engine::check_sources_pipeline_diagnostics_with_ctx(
            src_paths,
            &[],
            Some(conf),
            None,
            Some(&AHashSet::new()),
        )
        .to_diagnostics()
    }

    /// A local package dependency resolves from the conf, with its `pkg.hot`
    /// read as data, and calls into it check like any other.
    #[test]
    fn check_resolves_a_local_package_dependency_from_the_conf() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: std::path::PathBuf, content: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        let lib = dir.path().join("lib");
        write(
            lib.join("pkg.hot"),
            "::hot::pkg ns\n\nhot.pkg.lib {\n  name: \"example.com/lib\",\n  version: \"0.1.0\",\n  deps: {},\n  src-paths: [\"src/\"],\n}\n",
        );
        write(
            lib.join("src/lib.hot"),
            "::lib ns\n\ngreet fn (name: Str): Str { `hello ${name}` }\n",
        );
        let src = dir.path().join("src");
        write(
            src.join("app.hot"),
            "::app ns\n\nmain fn (): Str { ::lib/greet(\"x\") }\n",
        );
        let src_paths = vec![src.display().to_string()];
        let conf = crate::lang::data::eval_data(&format!(
            "hot.project.app.deps {{\"example.com/lib\": {{local: {:?}}}}}\n",
            lib.display().to_string()
        ))
        .unwrap();

        let errors =
            Engine::check_sources_pipeline_diagnostics(&src_paths, &[], Some(&conf), Some("app"));
        assert!(errors.is_empty(), "{:?}", errors.to_diagnostics());

        // Without the dependency, the call doesn't resolve.
        let errors = Engine::check_sources_pipeline_diagnostics(&src_paths, &[], None, None);
        assert!(!errors.is_empty());
    }

    /// A check of a project the conf doesn't define fails in both formats,
    /// rather than passing on no project files.
    #[test]
    fn check_refuses_a_project_the_conf_does_not_define() {
        let conf = crate::project::get_resolved_conf(
            crate::lang::data::eval_data("hot.project.drafting.src.paths [\"./hot/src\"]\n")
                .unwrap(),
        );

        let errors =
            Engine::check_sources_pipeline_diagnostics(&[], &[], Some(&conf), Some("draftin"));
        let messages: Vec<String> = errors.errors.iter().map(|e| e.to_string()).collect();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            messages[0].contains("Project 'draftin' is not defined. hot.hot defines: drafting."),
            "{messages:?}"
        );

        let error = Engine::check_sources_pipeline_with_context_warnings(
            &[],
            &[],
            Some(&conf),
            Some("draftin"),
            None,
            false,
            None,
        )
        .unwrap_err();
        assert!(
            error.starts_with("Project 'draftin' is not defined."),
            "{error}"
        );
    }

    /// Write `content` to `path`, creating its parent folders.
    fn write_file(path: std::path::PathBuf, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    /// A project in `root/src` that builds `::lib::core/Rec` by name, and the
    /// local package `example.com/lib` at `root/lib` that defines it in
    /// `root/lib/hot/src`. Its pkg.hot declares `src_paths`. Returns the
    /// project's source paths and conf, with the project named `app`.
    fn write_project_using_a_hot_src_package(
        root: &std::path::Path,
        src_paths: &str,
    ) -> (Vec<String>, crate::val::Val) {
        let lib = root.join("lib");
        write_file(
            lib.join("pkg.hot"),
            &format!(
                "::hot::pkg ns\n\nhot.pkg.lib {{\n  name: \"example.com/lib\",\n  version: \"1.0.0\",\n  deps: {{}},\n  src-paths: {src_paths},\n  test-paths: [\"hot/test/\"],\n}}\n"
            ),
        );
        write_file(
            lib.join("hot/src/lib/core.hot"),
            "::lib::core ns\n\nRec type { a: Int, b: Str }\n",
        );
        let src = root.join("src");
        write_file(
            src.join("app.hot"),
            "::app ns\n\nRec ::lib::core/Rec\n\nx Rec(a: 1, b: \"x\")\n",
        );
        let conf = crate::lang::data::eval_data(&format!(
            "hot.project.app.deps {{\"example.com/lib\": {{local: {:?}}}}}\n",
            lib.display().to_string()
        ))
        .unwrap();
        (vec![src.display().to_string()], conf)
    }

    /// A dependency's sources load from the `src-paths` its pkg.hot
    /// declares, as a project's own `src.paths` do. Its `test-paths` stay
    /// out of the program that uses it.
    #[test]
    fn check_loads_a_dependency_from_its_declared_src_paths() {
        let dir = tempfile::tempdir().unwrap();
        let (src_paths, conf) = write_project_using_a_hot_src_package(dir.path(), "[\"hot/src/\"]");
        // This test file doesn't check, so loading it would fail the check.
        write_file(
            dir.path().join("lib/hot/test/lib/core.test.hot"),
            "::lib::core-test ns\n\nbroken fn (): Int { ::lib::missing/nothing() }\n",
        );

        let errors =
            Engine::check_sources_pipeline_diagnostics(&src_paths, &[], Some(&conf), Some("app"));
        assert!(errors.is_empty(), "{:?}", errors.to_diagnostics());
    }

    /// A dependency that contributes no `.hot` files (a resources-only or
    /// deps-only package) loads, as it did in 3.0.0.
    #[test]
    fn check_accepts_a_dependency_with_no_source_files() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("prompts");
        write_file(
            lib.join("pkg.hot"),
            "::hot::pkg ns\n\nhot.pkg.prompts {\n  name: \"example.com/prompts\",\n  version: \"1.0.0\",\n  deps: {},\n  resource-paths: [\"resources/\"],\n}\n",
        );
        write_file(lib.join("resources/greeting.txt"), "hello\n");
        let src = dir.path().join("src");
        write_file(src.join("app.hot"), "::app ns\n\nx 1\n");
        let conf = crate::lang::data::eval_data(&format!(
            "hot.project.app.deps {{\"example.com/prompts\": {{local: {:?}}}}}\n",
            lib.display().to_string()
        ))
        .unwrap();

        let errors = Engine::check_sources_pipeline_diagnostics(
            &[src.display().to_string()],
            &[],
            Some(&conf),
            Some("app"),
        );
        assert!(errors.is_empty(), "{:?}", errors.to_diagnostics());
    }

    /// A dependency whose declared `src-paths` don't exist is the first
    /// error, by name, not the unresolved references it leads to.
    #[test]
    fn check_reports_a_dependency_with_missing_src_paths() {
        let dir = tempfile::tempdir().unwrap();
        // The sources are in hot/src, but pkg.hot points at src/.
        let (src_paths, conf) = write_project_using_a_hot_src_package(dir.path(), "[\"src/\"]");

        let diagnostics =
            Engine::check_sources_pipeline_diagnostics(&src_paths, &[], Some(&conf), Some("app"))
                .to_diagnostics();
        let first = diagnostics
            .first()
            .expect("a missing src-paths folder is an error");
        assert!(
            first
                .message
                .contains("Package 'example.com/lib' declares src-paths")
                && first.message.contains("[\"src/\"]"),
            "{diagnostics:?}"
        );
        assert!(
            !diagnostics.iter().any(|d| d.code == "named-argument"),
            "{diagnostics:?}"
        );
    }

    /// A dependency whose src-paths leave its folder is an error naming
    /// them. Loaded, those files would be cached and watched as if they
    /// weren't part of it, so edits there went unseen.
    #[test]
    fn check_rejects_dependency_src_paths_outside_the_package() {
        let dir = tempfile::tempdir().unwrap();
        let (src_paths, conf) =
            write_project_using_a_hot_src_package(dir.path(), "[\"hot/src/\", \"../shared/\"]");
        write_file(
            dir.path().join("shared/lib/shared.hot"),
            "::lib::shared ns\n\nv fn (): Int { 1 }\n",
        );

        let diagnostics =
            Engine::check_sources_pipeline_diagnostics(&src_paths, &[], Some(&conf), Some("app"))
                .to_diagnostics();
        assert!(
            diagnostics.iter().any(|d| d
                .message
                .contains("src-paths entry '../shared/' leaves the package directory")),
            "{diagnostics:?}"
        );
    }

    /// Write a local package `name` at `root` with one source file, and
    /// return the dependency entry for it.
    fn write_local_package(root: &std::path::Path, name: &str, deps: &str, source: &str) -> String {
        write_file(
            root.join("pkg.hot"),
            &format!(
                "::hot::pkg ns\n\nhot.pkg.p {{\n  name: \"{name}\",\n  version: \"0.1.0\",\n  deps: {deps},\n  src-paths: [\"src/\"],\n}}\n"
            ),
        );
        write_file(root.join("src/lib.hot"), source);
        format!("{name:?}: {{local: {:?}}}", root.display().to_string())
    }

    /// `acme.com/utils` and `other.com/utils` are two dependencies; before,
    /// the second was dropped because they share the package name `utils`.
    #[test]
    fn eval_loads_two_dependencies_with_the_same_package_name() {
        let dir = tempfile::tempdir().unwrap();
        let acme = write_local_package(
            &dir.path().join("acme/utils"),
            "acme.com/utils",
            "{}",
            "::acme::utils ns\n\nwho fn (): Str { \"acme\" }\n",
        );
        let other = write_local_package(
            &dir.path().join("other/utils"),
            "other.com/utils",
            "{}",
            "::other::utils ns\n\nwho fn (): Str { \"other\" }\n",
        );
        let src = dir.path().join("src");
        write_file(
            src.join("app.hot"),
            "::app ns\n\nmain fn (): Vec<Str> { [::acme::utils/who(), ::other::utils/who()] }\n",
        );
        let conf =
            crate::lang::data::eval_data(&format!("hot.project.app.deps {{{acme}, {other}}}\n"))
                .unwrap();

        let result = Engine::eval_code_pipeline_with_deps(
            "::app/main()",
            &[src.display().to_string()],
            &[],
            Some(&conf),
            Some("app"),
        )
        .unwrap();
        assert_eq!(
            result,
            crate::val::Val::vec(vec![
                crate::val::Val::from("acme"),
                crate::val::Val::from("other")
            ])
        );
    }

    /// A package's `local: "../sibling"` dependency resolves from the
    /// package's folder, not the directory hot runs in.
    #[test]
    fn check_resolves_a_package_local_dependency_from_the_package_folder() {
        let dir = tempfile::tempdir().unwrap();
        let packages = dir.path().join("packages");
        write_local_package(
            &packages.join("pkg-core"),
            "example.com/pkg-core",
            "{}",
            "::pkgcore ns\n\ncore-val fn (): Int { 42 }\n",
        );
        let pkg_a = write_local_package(
            &packages.join("pkg-a"),
            "example.com/pkg-a",
            "{\"example.com/pkg-core\": {local: \"../pkg-core\"}}",
            "::pkga ns\n\na-val fn (): Int { add(::pkgcore/core-val(), 1) }\n",
        );
        let src = dir.path().join("app/src");
        write_file(
            src.join("app.hot"),
            "::app ns\n\nmain fn (): Int { ::pkga/a-val() }\n",
        );
        let conf =
            crate::lang::data::eval_data(&format!("hot.project.app.deps {{{pkg_a}}}\n")).unwrap();

        let errors = Engine::check_sources_pipeline_diagnostics(
            &[src.display().to_string()],
            &[],
            Some(&conf),
            Some("app"),
        );
        assert!(errors.is_empty(), "{:?}", errors.to_diagnostics());
    }

    /// The worker's compile loads hot-std from its src-paths, as `hot check`
    /// and `hot run` do: hot-std's test namespaces and pkg.hot are not part
    /// of a deployed program.
    #[test]
    fn worker_compile_leaves_out_hot_std_tests() {
        let hot_std = crate::lang::project::DependencyResolver::default()
            .get_hot_std_dependency()
            .resolved_path;
        let test_only: Vec<String> = {
            let declared = |files: Vec<String>| -> AHashSet<String> {
                let (parsed, errors) = parse_files_parallel(&files, false);
                assert!(errors.is_empty(), "{errors:?}");
                parsed
                    .iter()
                    .flat_map(|file| file.namespaces.keys().map(|ns| ns.to_string()))
                    .collect()
            };
            let sources = declared(Engine::discover_dependency_source_files(&hot_std).unwrap());
            let tests = declared(
                Engine::discover_hot_files(&hot_std.join("test").to_string_lossy()).unwrap(),
            );
            tests.difference(&sources).cloned().collect()
        };
        assert!(
            !test_only.is_empty(),
            "hot-std at {} has no test namespaces to leave out",
            hot_std.display()
        );

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        write_file(src.join("app.hot"), "::app ns\n\nmain fn (): Int { 1 }\n");
        let (_, artifacts) = Engine::compile_project_for_cache(
            &[src.display().to_string()],
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let loaded: Vec<String> = artifacts
            .hot_ast
            .program
            .namespaces
            .keys()
            .map(|ns| ns.to_string())
            .collect();
        assert!(loaded.contains(&"::app".to_string()), "{loaded:?}");
        let leaked: Vec<&String> = test_only.iter().filter(|ns| loaded.contains(ns)).collect();
        assert!(
            leaked.is_empty(),
            "hot-std test namespaces compiled: {leaked:?}"
        );
        assert!(!loaded.contains(&"::hot::pkg".to_string()), "{loaded:?}");
    }

    #[test]
    fn check_reports_unparseable_schedule_as_located_diagnostic() {
        let temp = tempfile::tempdir().unwrap();
        let src_paths = write_scheduled_src(temp.path(), "not a cron", "event");
        let conf = crate::val::Val::map_empty();

        let error = check_text(&src_paths, &conf).unwrap_err();
        assert!(error.contains("[invalid-schedule]"), "{error}");
        assert!(error.contains("sched.hot:3:1"), "{error}");
        assert!(error.contains("Could not parse 'not a cron'"), "{error}");
        assert!(error.contains("\"every 5 minutes\""), "{error}");
        assert!(!error.contains("runs every"), "{error}");

        let diagnostics = check_json(&src_paths, &conf);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        let diagnostic = &diagnostics[0];
        assert_eq!(diagnostic.code, "invalid-schedule");
        assert_eq!(diagnostic.severity, 1);
        assert!(
            diagnostic
                .file
                .as_deref()
                .is_some_and(|f| f.ends_with("sched.hot")),
            "{diagnostic:?}"
        );
        assert_eq!(diagnostic.range.start.line, 2);
        assert!(diagnostic.message.contains("Could not parse 'not a cron'"));
    }

    #[test]
    fn json_check_reports_scheduled_function_without_event_parameter() {
        let temp = tempfile::tempdir().unwrap();
        let src_paths = write_scheduled_src(temp.path(), "0 2 * * *", "");
        let diagnostics = check_json(&src_paths, &crate::val::Val::map_empty());
        let codes: Vec<_> = diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert_eq!(codes, ["invalid-scheduled-function"], "{diagnostics:?}");
        assert_eq!(diagnostics[0].range.start.line, 2);
    }

    #[test]
    fn check_keeps_minimum_interval_message_for_a_parseable_schedule() {
        let temp = tempfile::tempdir().unwrap();
        let src_paths = write_scheduled_src(temp.path(), "every second", "event");
        let conf = crate::val::val!({"schedule": {"min-interval-seconds": 300}});
        let error = check_text(&src_paths, &conf).unwrap_err();
        assert!(
            error.contains("runs every 1 second(s), below the minimum of 300"),
            "{error}"
        );
    }

    /// The text check and the diagnostics check reject the same schedule
    /// policy and box-size problems, and the diagnostics point at the
    /// function that declares them.
    #[test]
    fn json_check_reports_schedule_policy_like_the_text_check() {
        let conf = crate::val::val!({"schedule": {"min-interval-seconds": 3600}});
        let temp = tempfile::tempdir().unwrap();
        let src_paths = write_scheduled_src(temp.path(), "* * * * *", "event");

        let error = check_text(&src_paths, &conf).unwrap_err();
        assert!(error.contains("below the minimum of 3600"), "{error}");
        assert!(error.contains("sched.hot:3:1"), "{error}");

        let diagnostics = check_json(&src_paths, &conf);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].code, "schedule-policy");
        assert_eq!(diagnostics[0].severity, 1);
        assert_eq!(diagnostics[0].range.start.line, 2);
        assert!(
            diagnostics[0]
                .message
                .contains("below the minimum of 3600 second(s)"),
            "{diagnostics:?}"
        );
        assert!(diagnostics[0].message.contains("::sched/job"));

        // A schedule the policy allows passes both.
        let conf = crate::val::val!({"schedule": {"min-interval-seconds": 60}});
        check_text(&src_paths, &conf).unwrap();
        assert!(check_json(&src_paths, &conf).is_empty());
    }

    #[test]
    fn json_check_reports_a_schedule_with_no_upcoming_run() {
        let conf = crate::val::Val::map_empty();
        let temp = tempfile::tempdir().unwrap();
        let src_paths = write_scheduled_src(temp.path(), "0 0 31 2 *", "event");

        let error = check_text(&src_paths, &conf).unwrap_err();
        assert!(error.contains("has no upcoming run"), "{error}");

        let diagnostics = check_json(&src_paths, &conf);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].code, "invalid-schedule");
        assert_eq!(diagnostics[0].range.start.line, 2);
        assert!(diagnostics[0].message.contains("has no upcoming run"));
    }

    #[test]
    fn json_check_reports_an_unknown_box_size_like_the_text_check() {
        let conf = crate::val::Val::map_empty();
        let temp = tempfile::tempdir().unwrap();
        let src_dir = temp.path().join("src");
        write_file(
            src_dir.join("jobs.hot"),
            "::jobs ns\n\nbig-job\nmeta {box: {min-size: \"gigantic\"}}\nfn (x: Int): Int { x }\n",
        );
        let src_paths = vec![src_dir.to_string_lossy().to_string()];

        let error = check_text(&src_paths, &conf).unwrap_err();
        assert!(error.contains("Invalid box size 'gigantic'"), "{error}");
        assert!(error.contains("jobs.hot:3:1"), "{error}");

        let diagnostics = check_json(&src_paths, &conf);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].code, "invalid-box-size");
        assert_eq!(diagnostics[0].severity, 1);
        assert_eq!(diagnostics[0].range.start.line, 2);
        assert!(diagnostics[0].message.contains("::jobs/big-job"));
        assert!(diagnostics[0].message.contains("Valid sizes: nano"));
    }

    /// The diagnostics check reports every validation problem at once: an
    /// unparseable schedule doesn't hide another schedule's policy problem
    /// or a box size.
    #[test]
    fn json_check_reports_every_validation_problem() {
        let conf = crate::val::val!({"schedule": {"min-interval-seconds": 3600}});
        let temp = tempfile::tempdir().unwrap();
        let src_dir = temp.path().join("src");
        write_file(
            src_dir.join("ticker.hot"),
            "::ticker ns\n\ntick meta {schedule: \"* * * * *\"} fn (event: Map): Int { 1 }\n\nbad meta {schedule: \"not a cron\"} fn (event: Map): Int { 2 }\n\nbig meta {box: {min-size: \"gigantic\"}} fn (x: Int): Int { x }\n",
        );
        let src_paths = vec![src_dir.to_string_lossy().to_string()];
        let mut found: Vec<(String, u32)> = check_json(&src_paths, &conf)
            .into_iter()
            .map(|d| (d.code, d.range.start.line))
            .collect();
        found.sort();
        assert_eq!(
            found,
            [
                ("invalid-box-size".to_string(), 6),
                ("invalid-schedule".to_string(), 4),
                ("schedule-policy".to_string(), 2),
            ]
        );
    }

    /// An overlay check reads an open file from its buffer, checks an open
    /// file no source path includes, and returns the program it parsed.
    #[test]
    fn overlay_check_reads_buffers_and_extra_files() {
        let temp = tempfile::tempdir().unwrap();
        let src_dir = temp.path().join("src");
        let lib = src_dir.join("lib.hot");
        write_file(lib.clone(), "::lib ns\n\nhelper fn (x: Int): Int { x }\n");
        let src_paths = vec![src_dir.to_string_lossy().to_string()];
        let outside = temp.path().join("scratch.hot");
        let conf = crate::val::Val::map_empty();

        // On disk the project checks.
        let check = Engine::check_sources_pipeline_diagnostics_with_overlays(
            &src_paths,
            &[],
            Some(&conf),
            None,
            None,
            &SourceOverlays::default(),
        );
        assert!(
            check.diagnostics.is_empty(),
            "{:?}",
            check.diagnostics.errors
        );
        assert!(!check.parse_failed);
        let program = check.program.expect("program");
        assert!(
            program
                .namespaces
                .keys()
                .any(|ns| ns.to_string() == "::lib")
        );

        // The buffer calls a function that doesn't exist, and a file outside
        // the source paths calls one that does.
        let mut overlays = SourceOverlays::default();
        overlays.files.insert(
            std::fs::canonicalize(&lib).unwrap(),
            "::lib ns\n\nhelper fn (x: Int): Int { nope(x) }\n".to_string(),
        );
        overlays.files.insert(
            outside.clone(),
            "::scratch ns\n\nuse fn (): Int { ::lib/helper(1) }\n".to_string(),
        );
        overlays.extra_files.push(outside.clone());
        let check = Engine::check_sources_pipeline_diagnostics_with_overlays(
            &src_paths,
            &[],
            Some(&conf),
            None,
            None,
            &overlays,
        );
        let diagnostics = check.diagnostics.to_diagnostics();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0]
                .file
                .as_deref()
                .is_some_and(|f| f.ends_with("lib.hot")),
            "{diagnostics:?}"
        );
        assert!(diagnostics[0].message.contains("nope"), "{diagnostics:?}");
        assert!(
            check
                .project_files
                .iter()
                .any(|f| f.ends_with("scratch.hot"))
        );

        // A parse error in a buffer is located in that buffer.
        overlays.files.insert(
            std::fs::canonicalize(&lib).unwrap(),
            "::lib ns\n\nhelper fn (x: Int): Int { x\n".to_string(),
        );
        let check = Engine::check_sources_pipeline_diagnostics_with_overlays(
            &src_paths,
            &[],
            Some(&conf),
            None,
            None,
            &overlays,
        );
        assert!(check.parse_failed);
        assert!(check.program.is_none());
        let diagnostics = check.diagnostics.to_diagnostics();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0]
                .file
                .as_deref()
                .is_some_and(|f| f.ends_with("lib.hot")),
            "{diagnostics:?}"
        );
    }

    /// An extra file is the project's own however its path is spelled.
    #[cfg(unix)]
    #[test]
    fn an_extra_file_reached_through_a_link_is_not_read_twice() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        write_file(
            project.join("src/lib.hot"),
            "::lib ns\n\nhelper fn (x: Int): Int { x }\n",
        );
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&project, &link).unwrap();
        let overlays = SourceOverlays {
            extra_files: vec![link.join("src/lib.hot")],
            ..SourceOverlays::default()
        };
        let conf = crate::val::Val::map_empty();
        let src_paths = vec![project.join("src").to_string_lossy().to_string()];
        let sources =
            Engine::read_check_sources(&src_paths, &[], Some(&conf), None, &overlays).ok();
        assert_eq!(sources.unwrap().canonical_files().len(), 1);
    }

    /// What a check of `root`'s `src` and `test` with `buffers` open covers.
    fn read_project(root: &std::path::Path, buffers: &[(&str, &str)]) -> CheckSources {
        let paths = |name: &str| vec![root.join(name).to_string_lossy().to_string()];
        let mut overlays = SourceOverlays::default();
        for (file, text) in buffers {
            let path = root.join(file);
            let path = std::fs::canonicalize(&path).unwrap_or(path);
            overlays.files.insert(path.clone(), text.to_string());
            overlays.extra_files.push(path);
        }
        let conf = crate::val::Val::map_empty();
        match Engine::read_check_sources(
            &paths("src"),
            &paths("test"),
            Some(&conf),
            None,
            &overlays,
        ) {
            Ok(sources) => sources,
            Err(check) => panic!("{:?}", check.diagnostics.errors),
        }
    }

    /// The errors a check stops at before it compiles, each as its file name
    /// (when it has one) and message.
    fn stopping_errors(sources: &CheckSources) -> Vec<String> {
        let Err(errors) = Engine::parse_units_for_check(sources) else {
            return Vec::new();
        };
        let rendered = errors.to_diagnostics();
        rendered
            .iter()
            .map(|d| {
                let file = d.file.as_deref().map(std::path::Path::new);
                let name = file
                    .and_then(|f| f.file_name())
                    .map(|n| n.to_string_lossy());
                format!("{} {}", name.unwrap_or_default(), d.message)
            })
            .collect()
    }

    /// A buffer with a syntax error is reported without loading the units
    /// that were seen to parse. The errors, their order, and the precedence
    /// of conflicting definitions are those of the check that loads them:
    /// the first one in a process does, and the next ones don't.
    #[test]
    fn a_broken_buffer_reports_what_a_full_load_reports() {
        const BROKEN: &str = "::broken ns\n\nf fn (): Int { (\n";
        let files = [
            ("src/a.hot", "::shared ns\n\na fn (): Int { 1 }\n"),
            ("src/b.hot", "::shared ns\n\nb fn (): Int { 2 }\n"),
            ("src/c.hot", "::c ns\n\nc fn (): Int { 3 }\n"),
            ("test/d.hot", "::shared::test ns\n\nd fn (): Int { 4 }\n"),
        ];
        // Changes on disk, the buffers, and what the errors say, in order.
        type Texts<'a> = &'a [(&'a str, &'a str)];
        let cases: [(Texts, Texts, &[&str]); 11] = [
            (&[], &[("src/c.hot", BROKEN)], &["c.hot"]),
            // Two broken buffers, in the order of the files.
            (
                &[],
                &[("src/c.hot", BROKEN), ("src/a.hot", BROKEN)],
                &["a.hot", "c.hot"],
            ),
            // A broken file in the same unit, and one in another unit.
            (
                &[("src/b.hot", BROKEN)],
                &[("src/c.hot", BROKEN)],
                &["b.hot", "c.hot"],
            ),
            (
                &[("test/d.hot", BROKEN)],
                &[("src/c.hot", BROKEN)],
                &["c.hot", "d.hot"],
            ),
            // A definition two other files make: in one unit, in two, and
            // with a buffer.
            (
                &[("src/b.hot", files[0].1)],
                &[("src/c.hot", BROKEN)],
                &["Duplicate definition of 'a'"],
            ),
            (
                &[("test/d.hot", files[0].1)],
                &[("src/c.hot", BROKEN)],
                &["Duplicate definition of 'a'"],
            ),
            (
                &[],
                &[("src/c.hot", BROKEN), ("test/d.hot", files[1].1)],
                &["Duplicate definition of 'b'"],
            ),
            // A namespace of two units with no conflict.
            (
                &[("test/d.hot", "::shared ns\n\nd fn (): Int { 4 }\n")],
                &[("src/c.hot", BROKEN)],
                &["c.hot"],
            ),
            // Scripts, which share the namespace that every file has.
            (
                &[("src/b.hot", "a 1\n"), ("test/d.hot", "a 2\n")],
                &[("src/c.hot", BROKEN)],
                &["Duplicate definition of 'a' in namespace '::'"],
            ),
            (
                &[("src/b.hot", "a 1\n"), ("test/d.hot", "d 2\n")],
                &[("src/c.hot", BROKEN)],
                &["c.hot"],
            ),
            // A file outside the source paths.
            (
                &[],
                &[("other.hot", BROKEN), ("src/c.hot", BROKEN)],
                &["c.hot", "other.hot"],
            ),
        ];
        for (changes, buffers, expected) in cases {
            let temp = tempfile::tempdir().unwrap();
            for (file, text) in files.iter().chain(changes) {
                write_file(temp.path().join(file), text);
            }
            let sources = read_project(temp.path(), buffers);
            let first = stopping_errors(&sources);
            assert_eq!(first.len(), expected.len(), "{buffers:?}: {first:?}");
            for (error, expected) in first.iter().zip(expected) {
                assert!(error.contains(expected), "{buffers:?}: {first:?}");
            }
            assert_eq!(stopping_errors(&sources), first, "{buffers:?}");
        }
    }

    /// What the check above must not do for a keystroke: load a unit that
    /// has no part in the errors.
    #[test]
    fn a_broken_buffer_loads_no_unit_that_parses() {
        let temp = tempfile::tempdir().unwrap();
        write_file(temp.path().join("src/a.hot"), "::a ns\n\na 1\n");
        write_file(temp.path().join("src/b.hot"), "::b ns\n\nb 2\n");
        write_file(temp.path().join("test/t.hot"), "::t ns\n\nt 3\n");
        let sources = read_project(temp.path(), &[("src/a.hot", "::a ns\n\na (\n")]);
        assert_eq!(stopping_errors(&sources).len(), 1);

        let loaded = std::sync::atomic::AtomicUsize::new(0);
        let errors = Engine::overlay_parse_errors(
            &sources,
            |unit| unit.files.iter().any(|f| sources.overlaid.contains(f)),
            |units| {
                loaded.fetch_add(units.len(), std::sync::atomic::Ordering::SeqCst);
                load_units(units, &sources.texts, false)
                    .into_iter()
                    .collect()
            },
        );
        assert_eq!(errors.expect("a broken buffer").errors.len(), 1);
        assert_eq!(loaded.into_inner(), 0);
    }

    /// Without a buffer that differs from disk, parse errors are reported
    /// and conflicting definitions only when there are none.
    #[test]
    fn a_broken_file_on_disk_is_reported_every_time() {
        let temp = tempfile::tempdir().unwrap();
        write_file(temp.path().join("src/a.hot"), "::x ns\n\na 1\n");
        write_file(temp.path().join("src/b.hot"), "::x ns\n\na 2\n");
        write_file(temp.path().join("test/t.hot"), "::t ns\n\nt (\n");
        let sources = read_project(temp.path(), &[]);
        for _ in 0..2 {
            let errors = stopping_errors(&sources);
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(errors[0].starts_with("t.hot"), "{errors:?}");
        }
        write_file(temp.path().join("test/t.hot"), "::t ns\n\nt 3\n");
        let sources = read_project(temp.path(), &[]);
        for _ in 0..2 {
            let errors = stopping_errors(&sources);
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(errors[0].contains("Duplicate definition"), "{errors:?}");
        }
    }

    /// The fingerprint stays when a buffer is saved or opened, and changes
    /// with every file, name and text the check reads.
    #[test]
    fn a_fingerprint_covers_every_file_a_check_reads() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let fingerprint = |buffers: &[(&str, &str)]| {
            let sources = read_project(root, buffers);
            sources.fingerprint().expect("every file is readable")
        };
        write_file(root.join("src/a.hot"), "::a ns\n\na 1\n");
        write_file(root.join("src/b.hot"), "::b ns\n\nb 1\n");
        let base = fingerprint(&[]);
        let mut seen = vec![base.clone()];
        assert_eq!(fingerprint(&[("src/a.hot", "::a ns\n\na 1\n")]), base);
        let mut changed = |buffers: &[(&str, &str)]| {
            let next = fingerprint(buffers);
            assert!(!seen.contains(&next), "{buffers:?}");
            seen.push(next.clone());
            next
        };

        // Unsaved, then saved with the same size and time.
        let edited = changed(&[("src/a.hot", "::a ns\n\na 2\n")]);
        let time = std::fs::metadata(root.join("src/a.hot"))
            .and_then(|m| m.modified())
            .unwrap();
        write_file(root.join("src/a.hot"), "::a ns\n\na 2\n");
        crate::lang::cache::set_mtime(root.join("src/a.hot"), time).unwrap();
        assert_eq!(fingerprint(&[]), edited);

        // Text that moves from one file to the next, a new file, another
        // name for it, one outside the source paths.
        changed(&[
            ("src/a.hot", "::b ns\n\nb 1\n"),
            ("src/b.hot", "::a ns\n\na 2\n"),
        ]);
        write_file(root.join("src/c.hot"), "::c ns\n\nc 1\n");
        changed(&[]);
        std::fs::rename(root.join("src/c.hot"), root.join("src/d.hot")).unwrap();
        changed(&[]);
        std::fs::rename(root.join("src/d.hot"), root.join("test.hot")).unwrap();
        assert_eq!(fingerprint(&[]), edited);
        changed(&[("test.hot", "::c ns\n\nc 1\n")]);

        // An ignore file takes a file out of the project.
        write_file(root.join("src/.hotignore"), "b.hot\n");
        changed(&[]);
        std::fs::remove_file(root.join("src/.hotignore")).unwrap();
        assert_eq!(fingerprint(&[]), edited);

        // A link: to another file with the same text.
        #[cfg(unix)]
        {
            write_file(root.join("one.hot"), "::l ns\n\nl 1\n");
            write_file(root.join("two.hot"), "::l ns\n\nl 1\n");
            let link = root.join("src/l.hot");
            std::os::unix::fs::symlink(root.join("one.hot"), &link).unwrap();
            changed(&[]);
            // A buffer for the file it links to is the link's text.
            let sources = read_project(root, &[("one.hot", "::l ns\n\nl 2\n")]);
            let target = std::fs::canonicalize(root.join("one.hot")).unwrap();
            assert_eq!(sources.text(&target), Some("::l ns\n\nl 2\n"));
            assert_eq!(sources.project_files.len(), 3);
            assert!(sources.canonical_files().contains(&target));
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(root.join("two.hot"), &link).unwrap();
            changed(&[]);
            std::fs::remove_file(&link).unwrap();
        }

        // A file that can't be read has no fingerprint.
        std::fs::write(root.join("src/b.hot"), [0xff, 0xfe]).unwrap();
        assert_eq!(read_project(root, &[]).fingerprint(), None);
    }

    /// The next runs of a schedule are counted from now, so a check that
    /// validated one holds for as long as they come out the same.
    #[test]
    fn a_checked_schedule_is_current_until_its_problem_changes() {
        let conf = |min: i64| crate::val::val!({"schedule": {"min-interval-seconds": min}});
        let hourly = CheckedSchedule::new("0 * * * *", 60);
        assert_eq!(hourly.problem, None);
        assert!(hourly.is_current(&conf(60)));
        assert!(!hourly.is_current(&conf(7200)));
        let mut past = CheckedSchedule::new("0 0 30 2 *", 60);
        assert_eq!(past.problem.as_ref().unwrap().0, "invalid-schedule");
        assert!(past.is_current(&conf(60)));
        past.problem = None;
        assert!(!past.is_current(&conf(60)));
    }

    /// A source dir with one function, `::timed/job`, declared on line 3
    /// with the given meta entries.
    fn write_timed_src(root: &std::path::Path, meta: &str) -> Vec<String> {
        let src_dir = root.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(
            src_dir.join("timed.hot"),
            format!("::timed ns\n\njob meta {{{meta}}}\nfn (event: Map): Map {{ event }}\n"),
        )
        .unwrap();
        vec![src_dir.to_string_lossy().to_string()]
    }

    #[test]
    fn check_reports_a_timeout_that_is_not_a_positive_whole_number() {
        let conf = crate::val::Val::map_empty();
        for timeout in ["0", "-5", "1.5", "\"30\""] {
            let temp = tempfile::tempdir().unwrap();
            let src_paths = write_timed_src(
                temp.path(),
                &format!("on-event: \"timed:job\", timeout: {timeout}"),
            );

            let error = check_text(&src_paths, &conf).unwrap_err();
            assert!(error.contains("[invalid-timeout]"), "{error}");
            assert!(error.contains("timed.hot:3:1"), "{error}");
            assert!(
                error.contains("`timeout` must be a positive whole number of seconds"),
                "{error}"
            );

            let diagnostics = check_json(&src_paths, &conf);
            assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
            assert_eq!(diagnostics[0].code, "invalid-timeout");
            assert_eq!(diagnostics[0].severity, 1);
            assert_eq!(diagnostics[0].range.start.line, 2);
        }
    }

    #[test]
    fn check_reports_mcp_settings_that_mean_nothing() {
        let conf = crate::val::Val::map_empty();
        let codes = |setting: &str| {
            let temp = tempfile::tempdir().unwrap();
            let src_paths = write_timed_src(
                temp.path(),
                &format!("mcp: {{service: \"billing\", {setting}}}"),
            );
            check_json(&src_paths, &conf)
                .into_iter()
                .map(|d| d.code)
                .collect::<Vec<_>>()
        };
        for setting in [
            "auth: {scopes: [\"a\"]}",
            "auth: {issuer: \"http://auth.example.com\"}",
            "auth: {issuer: \"https://auth.example.com\", scope: \"a\"}",
            "task: \"always\"",
            "task: -1",
        ] {
            assert_eq!(codes(setting), ["invalid-mcp-meta"], "{setting}");
        }
        for setting in [
            "auth: \"none\"",
            "auth: {issuer: \"https://auth.example.com/\", scopes: [\"a:read\"]}",
            "task: true",
            "task: false",
            "task: 2.5",
            "task: \"required\"",
        ] {
            assert!(codes(setting).is_empty(), "{setting}");
        }
    }

    #[test]
    fn check_validates_timeout_on_any_function_and_accepts_whole_seconds() {
        let conf = crate::val::Val::map_empty();
        // A function that is not a handler can still start a run as a call.
        let temp = tempfile::tempdir().unwrap();
        let src_paths = write_timed_src(temp.path(), "timeout: 0");
        let codes: Vec<_> = check_json(&src_paths, &conf)
            .into_iter()
            .map(|d| d.code)
            .collect();
        assert_eq!(codes, ["invalid-timeout"]);

        let temp = tempfile::tempdir().unwrap();
        let src_paths = write_timed_src(temp.path(), "on-event: \"timed:job\", timeout: 1800");
        check_text(&src_paths, &conf).unwrap();
        assert!(check_json(&src_paths, &conf).is_empty());
    }

    #[test]
    fn structural_compile_allows_required_ctx_but_runtime_execute_rejects_empty_keys() {
        let temp = tempfile::tempdir().unwrap();
        let src_paths = write_required_ctx_src(temp.path());
        let target_file = temp.path().join("validation_target.hot");
        std::fs::write(
            &target_file,
            r#"::validation_target ns

value ::required_ctx/needs-key()
"#,
        )
        .unwrap();

        let target_file = target_file.to_string_lossy().to_string();

        // Structural validation collects the requirement without demanding a value.
        Engine::run_file_pipeline_with_deps(&target_file, &src_paths, &[], None, None, false)
            .expect("structural compile should collect, not require, context");

        // A check without a warnings sink (the `hot dev` pre-check) and
        // Execute both require it.
        let empty_context = AHashMap::new();
        let check_error = Engine::check_sources_pipeline_with_context(
            &src_paths,
            &[],
            None,
            None,
            Some(&empty_context),
            false,
        )
        .unwrap_err();
        assert!(check_error.contains("Missing required context variable 'api.key'"));

        let error = execute_target(&src_paths, &target_file).unwrap_err();
        assert!(error.contains("Missing required context variable 'api.key'"));
    }

    /// A run needs the keys it can reach: from its own file, and from the
    /// project's values, which are computed first. A function that only an
    /// event or a webhook would start doesn't hold it up.
    #[test]
    fn a_run_needs_only_the_keys_it_reaches() {
        let run = |project_file: &str, target: &str| {
            let temp = tempfile::tempdir().unwrap();
            let src_paths = write_required_ctx_src(temp.path());
            std::fs::write(temp.path().join("src/other.hot"), project_file).unwrap();
            let target_file = temp.path().join("target.hot");
            std::fs::write(&target_file, format!("::target ns\n\n{target}\n")).unwrap();
            execute_target(&src_paths, &target_file.to_string_lossy())
        };
        let handler = "::other ns\n\n\
             on-order meta {on-event: \"order\", ctx: {\"order.key\": {required: true}}}\n\
             fn (event: Map): Str { ::required_ctx/needs-key() }\n\n\
             tools {pay: ::required_ctx/needs-key}\n";
        run(handler, "value 1").unwrap();

        let missing = |result: Result<crate::val::Val, String>| {
            let error = result.unwrap_err();
            let keys = ["api.key", "order.key"];
            keys.map(|key| error.contains(&format!("context variable '{key}'")))
        };
        // Through a call, a function value and a Map of them.
        assert_eq!(missing(run(handler, "x ::other/on-order({})")), [true; 2]);
        assert_eq!(
            missing(run(handler, "fns [::required_ctx/needs-key]")),
            [true, false]
        );
        assert_eq!(missing(run(handler, "t [::other/tools]")), [true, false]);
        // A value the project computes before the run starts, on its own or
        // inside another.
        let call = "::required_ctx/needs-key()";
        for value in [call.to_string(), format!("{{key: [{call}]}}")] {
            let file = format!("::other ns\n\ntoken {value}\n");
            assert_eq!(missing(run(&file, "value 1")), [true, false], "{value}");
        }
    }

    /// The names an extraction has, in the order it has them (comparing two
    /// extractions leaves the order out).
    fn extracted_order(found: &super::ExtractedHandlers) -> Vec<&String> {
        found
            .event_handlers
            .keys()
            .chain(found.scheduled_functions.keys())
            .chain(found.mcp_tools.keys())
            .chain(found.webhooks.keys())
            .chain(found.agents.iter().map(|agent| &agent.type_name))
            .chain(found.workflows.iter().map(|workflow| &workflow.type_name))
            .chain(found.send_targets.keys())
            .collect()
    }

    /// Names the source doesn't have, made as it runs: a program is compiled
    /// without the functions of these names.
    const NAMES_MADE_AS_IT_RUNS: &str = r#"
::meta ::hot::meta
::lang ::hot::lang

std fn (start: Str, end: Str): Any { concat("::hot::", start, end) }
upper std("str/upper", "case")
bare concat("rev", "erse")
turned std("coll/rev", "erse")
counted std("coll/freq", "uencies")

call-it fn (f: Any, x: Any): Any { f(x) }
ending fn (x: Any): Any { concat(call-it(upper, x), offset) }
offset "!"
before (x) { concat(x, offset) }

several fn parallel (x: Any): Vec<Any> {
    a call-it(upper, x)
    b call-it(turned, [x, "z"])
    [a, b]
}

results [
    call-it(before, "first"),
    is-type(upper, ::hot::type/Fn),
    call-it(upper, "a"),
    map(["a", "b"], upper),
    ::lang/call(upper, ["c"]),
    ::lang/call(bare, [["d", "c"]]),
    pmap(["e", "f"], upper),
    pmap(["g", "h"], ending),
    several("i"),
    call-it(counted, ["j", "j"]),
    call-it(before, "last"),
    is-null(::meta/get(turned).doc),
    call-it(concat("::", made), "k"),
]
"#;

    #[test]
    fn a_program_finds_the_functions_it_was_compiled_without() {
        let named_too = "in-source [\"uppercase\", \"reverse\", \"frequencies\"]\n";
        for jit in ["enabled", "off"] {
            let conf = crate::val!({"jit": {"mode": jit, "threshold": 1}});
            let run = |named: &str, made: &str| {
                let code = format!("made {made}\n{named}{NAMES_MADE_AS_IT_RUNS}");
                Engine::eval_code_pipeline_with_deps(&code, &[], &[], Some(&conf), None)
                    .map(|results| results.to_string())
            };
            let found = run("", r#"concat("hot::str/lower", "case")"#);
            assert_eq!(
                found,
                run(named_too, r#""hot::str/lowercase""#),
                "jit: {jit}"
            );
            let found = found.unwrap();
            for expected in [
                "first!",
                "[\"A\", \"B\"]",
                "[\"c\", \"d\"]",
                "\"H!\"",
                "[\"z\", \"i\"]",
            ] {
                assert!(found.contains(expected), "{expected} in {found}");
            }
            let no_such = r#""hot::str/no-such-function""#;
            let unknown = run("", no_such).unwrap_err();
            assert!(unknown.contains("no-such-function"), "{unknown}");
            assert_eq!(unknown, run(named_too, no_such).unwrap_err());
        }
    }

    #[test]
    fn a_program_compiled_without_functions_describes_all_of_them() {
        let conf = crate::val::Val::map_empty();
        let units = discover_compilation_units(Some(&conf), None, &[], &[]).unwrap();
        let compile = |leave_out| {
            Engine::compile_units(
                &units,
                &SourceTexts::default(),
                None,
                Some(&format!("made null\n{NAMES_MADE_AS_IT_RUNS}")),
                Some(uuid::Uuid::nil()),
                leave_out,
                false,
            )
            .unwrap()
        };
        let (without, whole) = (compile(true), compile(false));
        let left_out = &without.compiler.get_program().left_out;
        assert!(whole.compiler.get_program().left_out.is_empty());
        for name in ["uppercase", "reverse", "frequencies"] {
            assert!(left_out.contains(name), "{name} is named nowhere");
        }
        for name in ["concat", "map", "pmap", "call", "get"] {
            assert!(!left_out.contains(name), "{name} is named");
        }
        assert!(
            without.compiler.get_program().functions.len() * 2
                < whole.compiler.get_program().functions.len()
        );

        let declared = |units: &CompiledUnits| {
            let namespaces = units.program.namespaces.iter();
            let names = namespaces.flat_map(|(path, namespace)| {
                let vars = namespace.scope.vars.keys();
                vars.map(move |var| format!("{path}/{}", var.sym.name()))
            });
            names.collect::<Vec<_>>()
        };
        assert_eq!(declared(&without), declared(&whole));
        let tools = |units: &CompiledUnits| {
            let specs = units.compiler.build_tool_specs(&units.program);
            let mut entries: Vec<String> = specs
                .entries
                .values()
                .map(|entry| format!("{entry:?}"))
                .collect();
            entries.sort();
            entries
        };
        assert_eq!(tools(&without), tools(&whole));
    }

    #[test]
    fn a_function_that_was_left_out_is_the_value_it_is_in_the_whole_program() {
        let conf = crate::val::Val::map_empty();
        let units = discover_compilation_units(Some(&conf), None, &[], &[]).unwrap();
        let vm = |leave_out: bool, with_syntax_tree: bool| {
            let code = Some("made null\n");
            let texts = SourceTexts::default();
            let id = Some(uuid::Uuid::nil());
            let CompiledUnits {
                program, compiler, ..
            } = Engine::compile_units(&units, &texts, None, code, id, leave_out, false).unwrap();
            assert_eq!(compiler.get_program().left_out.is_empty(), !leave_out);
            let parts = compiler.into_runtime_parts();
            let hot_ast = crate::lang::ast::HotAst::from_program(program);
            crate::lang::runtime::vm::VirtualMachine::new(
                parts.program,
                with_syntax_tree.then(|| Arc::new(hot_ast)),
                parts.function_mapping,
                parts.core_functions,
                parts.type_implementations,
                parts.core_variables,
                None,
            )
        };
        let name = "::hot::str/uppercase";
        let args = [crate::val::Val::from("a")];
        let mut whole = vm(false, true);
        let expected = whole.unified_variable_lookup(name).unwrap().to_string();
        assert!(expected.contains("uppercase"), "{expected}");
        let mut without = vm(true, true);
        let found = without.unified_variable_lookup(name).unwrap();
        assert_eq!(found.to_string(), expected);
        assert!(without.takes_args(name, &args));

        // Nothing to compile it from: it isn't found.
        let mut alone = vm(true, false);
        assert!(!alone.takes_args(name, &args));
        assert!(alone.unified_variable_lookup(name).is_err());
    }

    #[test]
    fn what_was_left_out_does_not_change_an_error() {
        let conf = crate::val::Val::map_empty();
        let dir = tempfile::tempdir().unwrap();
        for (source, expected) in [
            ("::app ns\n\nuppercas(\"a\")\n", "uppercas"),
            ("::app ns\n\nadd(1, \"a\")\n", "add"),
            ("::app ns\n\n::hot::str/no-such(\"a\")\n", "no-such"),
        ] {
            let file = dir.path().join("app.hot");
            std::fs::write(&file, source).unwrap();
            let run = |mode| {
                Engine::run_unified_pipeline(
                    &[],
                    &[],
                    Some(&conf),
                    None,
                    file.to_str(),
                    None,
                    mode,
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
                    false,
                    None,
                )
            };
            let error = run(PipelineMode::Execute).unwrap_err();
            assert!(error.contains(expected), "{error}");
            assert_eq!(error, run(PipelineMode::Check).unwrap_err());
        }
    }

    #[test]
    fn a_live_build_declares_the_same_from_the_caches_as_from_its_files() {
        let project = tempfile::tempdir().unwrap();
        let saved = tempfile::tempdir().unwrap();
        let write = |name: &str, content: &str| {
            std::fs::write(project.path().join(name), content).unwrap();
        };
        write(
            "types.hot",
            "::shop ns\n\n\
             Intake meta {agent: {name: \"Intake\"}}\ntype {}\n\n\
             Orders meta {workflow: {name: \"Orders\", tags: [\"a\", 1.5, null]}}\ntype {}\n",
        );
        write(
            "handlers.hot",
            "::shop::handlers ns\n\n\
             nightly meta {schedule: \"0 2 * * *\", agent: ::shop/Intake, workflow: ::shop/Orders}\n\
             fn (event) { send(\"order:done\", {id: 1}) }\n\n\
             on-order meta {on-event: \"order:new\", ctx: {\"shop.key\": {required: true}}}\n\
             fn (event) { ::hot::ctx/get(\"shop.key\") }\n\n\
             on-done meta {on-event: \"order:done\", box: {min-size: \"small\"}}\n\
             fn (event) { nightly(event) }\n\n\
             lookup meta {mcp: {service: \"shop\"}, doc: \"Look up.\"}\n\
             fn (id: Str): Str { id }\n\n\
             hook meta {webhook: {service: \"shop\", path: \"/new\"}}\n\
             fn (request) { {status: 200} }\n",
        );
        let paths = [project.path().to_string_lossy().to_string()];
        let from_files = || Engine::extract_by_parsing(&paths, Some("shop"), None, false);
        let from_caches =
            || Engine::extract_for_live_build(saved.path().to_path_buf(), &paths, "shop");

        let mut before = None;
        for source in [
            "::late ns\n",
            "::late ns\n\nh meta {on-event: \"late\"}\nfn (event) { 1 }\n",
        ] {
            write("late.hot", source);
            let expected = from_files().unwrap();
            for name in ["order:new", "order:done"] {
                assert!(expected.event_handlers.contains_key(name));
            }
            for is_empty in [
                expected.scheduled_functions.is_empty(),
                expected.mcp_tools.is_empty(),
                expected.webhooks.is_empty(),
                expected.agents.is_empty(),
                expected.workflows.is_empty(),
                expected.send_targets.is_empty(),
                !expected.ctx_requirements.has_requirements(),
                !expected.box_requirements.has_requirements(),
            ] {
                assert!(!is_empty);
            }
            // From the parsed files, then from what that saved.
            for _ in 0..2 {
                let found = from_caches().expect("nothing is wrong with the sources");
                assert!(found == expected);
                assert_eq!(extracted_order(&found), extracted_order(&expected));
            }
            let files: Vec<_> = std::fs::read_dir(saved.path()).unwrap().collect();
            assert_eq!(files.len(), 1, "one file, whatever changed");
            // One bit of a saved name is wrong: the files are read again.
            let file = files[0].as_ref().unwrap().path();
            let mut damaged = std::fs::read(&file).unwrap();
            let middle = damaged.len() / 2;
            damaged[middle] ^= 1;
            std::fs::write(&file, damaged).unwrap();
            assert!(from_caches().unwrap() == expected);
            assert!(before.replace(expected.clone()) != Some(expected));
        }

        // What is wrong with a source is reported from the files.
        write("late.hot", "::late ns\n\nx {\n");
        assert!(from_caches().is_none());
        assert_eq!(
            Engine::extract_handlers_and_scheduled_functions(&paths, Some("shop"), None, false)
                .err(),
            Some(from_files().expect_err("a parse error"))
        );
    }

    /// The only file of its folder is loaded as a source unit and not parsed
    /// again as the target. It runs, and fails, as one with files beside it:
    /// the first time, and from the unit cache.
    #[test]
    fn a_target_file_alone_in_its_folder_runs_as_one_among_others() {
        let run = |source: &str, beside: bool, alias: bool| {
            let temp = tempfile::tempdir().unwrap();
            let folder = temp.path().join("scripts");
            std::fs::create_dir(&folder).unwrap();
            let target = folder.join("target.hot");
            std::fs::write(&target, source).unwrap();
            if beside {
                std::fs::write(folder.join("other.hot"), "::other ns\n\nunused 1\n").unwrap();
            }
            // The target can be spelled another way than discovery finds it.
            let spelled = match alias {
                true => folder.join("../scripts/target.hot"),
                false => target,
            };
            let src = [folder.to_string_lossy().to_string()];
            let runs = [(); 2].map(|()| execute_target(&src, &spelled.to_string_lossy()));
            // An error names the resolved path, which Windows can spell another
            // way than `temp.path()`. The folder's own name is in both.
            let place = temp.path().file_name().unwrap().to_string_lossy();
            runs.map(|run| run.map_err(|error| error.replace(&*place, "")))
        };

        let two = "::first ns\n\n\
             Small type Int where lt(%, 10)\n\
             half fn (n: Int where gt(%, 1)): Int { Int(div(n, 2)) }\n\
             seen half(8)\n\n\
             ::second ns\n\n\
             small ::first/Small(::first/seen)\n\
             add(small, 1)\n";
        let expected = Ok(crate::val::Val::Int(5));
        for alias in [false, true] {
            for beside in [false, true] {
                assert_eq!(
                    run(two, beside, alias),
                    [expected.clone(), expected.clone()]
                );
            }
        }

        for broken in [
            "::broken ns\n\nx missing-function(1)\n",
            "::broken ns\n\nf fn (n: Int): Int { n }\nx f(\"a\")\n",
            "::broken ns\n\nx {\n",
        ] {
            let alone = run(broken, false, false);
            assert!(alone[0].is_err(), "{broken}");
            assert_eq!(alone, run(broken, true, false));
        }
    }

    fn execute_target(src_paths: &[String], target_file: &str) -> Result<crate::val::Val, String> {
        Engine::run_unified_pipeline(
            src_paths,
            &[],
            None,
            None,
            Some(target_file),
            None,
            PipelineMode::Execute,
            None,
            None,
            None,
            Some(AHashMap::new()),
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
        )
    }

    fn run_tests(test_paths: &[String]) -> Result<crate::val::Val, String> {
        Engine::run_unified_pipeline(
            &[],
            test_paths,
            None,
            None,
            None,
            None,
            PipelineMode::Test {
                pattern: None,
                capture_output: true,
            },
            None,
            None,
            None,
            Some(AHashMap::new()),
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
        )
    }

    /// `::hot::test/deliver` counts a failing handler as a failed assertion.
    #[test]
    fn a_handler_failing_under_deliver_fails_its_test() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("delivery.hot"),
            r#"::delivery ns

on-ok meta {on-event: "delivery:ok"} fn (event: Map): Int { 1 }
on-broken meta {on-event: "delivery:broken"} fn (event: Map): Int { div(1, 0) }

delivers meta ["test"] fn () {
    assert-eq(["::delivery/on-ok"], map(::hot::test/deliver({type: "delivery:ok", data: {}}), %.fn))
}
"#,
        )
        .unwrap();
        let paths = vec![temp.path().to_string_lossy().to_string()];
        assert_eq!(run_tests(&paths).unwrap(), crate::val::Val::Bool(true));

        std::fs::write(
            temp.path().join("broken.hot"),
            r#"::delivery::broken ns

delivers-to-a-broken-handler meta ["test"] fn () {
    ::hot::test/deliver({type: "delivery:broken", data: {}})
    assert(true, "nothing in the test itself fails")
}
"#,
        )
        .unwrap();
        assert_eq!(run_tests(&paths).unwrap(), crate::val::Val::Bool(false));
    }

    /// Only `hot test` has a harness: elsewhere the clock is real and cannot
    /// be fixed, and `send` still needs a publisher.
    #[test]
    fn execute_has_no_test_clock() {
        let temp = tempfile::tempdir().unwrap();
        let src_dir = temp.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("app.hot"), "::app ns\n\nvalue 1\n").unwrap();
        let target_file = temp.path().join("clock.hot");
        std::fs::write(
            &target_file,
            r#"::clock ns

fixed ::hot::test/set-now("2001-02-03T04:05:06Z")
sent send("clock:tick", {})
[is-err(fixed), is-err(sent), gt(::hot::time/epoch-seconds(), 1700000000)]
"#,
        )
        .unwrap();
        let src_paths = vec![src_dir.to_string_lossy().to_string()];
        let result = execute_target(&src_paths, &target_file.to_string_lossy()).unwrap();
        assert_eq!(result, crate::val!([true, true, true]));
    }
}
