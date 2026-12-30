// Bytecode compiler for Hot.
//
// This compiler converts the parsed Hot AST into bytecode instructions.
//
// Submodules under `compiler/` host the discrete passes the orchestrator
// invokes (see `Compiler::compile_program`):
//   * `core_registry`        — registry of core-tagged variables (Phase 0)
//   * `placeholder_lowering` — rewrites `%` shorthand into explicit lambdas (Phase 0.5)
//   * `resolver`             — compile-time name resolution (Phase 1)
//   * `type_checker`         — full program type-check (Phase 2)
//   * `box_checker`          — extracts `meta { box: ... }` requirements
//   * `ctx_checker`          — extracts/validates `ctx.*` requirements
//   * `call_graph`           — builds the function call graph used by
//                              the ctx/box requirement aggregator
// Runtime-side name resolution lives separately in `crate::lang::runtime::resolution`.

pub mod artifact_extraction;
pub mod artifacts;
pub mod box_checker;
pub mod call_graph;
mod constraint_checks;
mod constraint_proofs;
mod constraint_specs;
pub mod core_registry;
pub mod ctx_checker;
pub mod dependency_graph;
pub mod local_names;
mod named_args;
mod namespace_order;
pub mod placeholder_lowering;
pub(crate) mod reach;
mod reads;
pub mod refinements;
pub mod resolver;
mod type_aliases;
pub mod type_checker;
mod variant_payloads;

#[cfg(test)]
mod tests;

// Re-export the artifact types at the `compiler` module level so existing
// callers (`crate::lang::compiler::EventHandler`, etc.) keep working.
pub use artifacts::*;

use crate::lang::ast::{
    BuiltinType, Flow, FlowType, FnCall, FnDef, Namespace, Program, Ref, TypeExpr, Value, Var,
};
use crate::lang::bytecode::{
    BytecodeProgram, CompilationStats, Constant, ConstantId, FunctionId, FunctionInfo, Instruction,
    RegisterId,
};
use crate::lang::compiler::core_registry::{CoreVariableRegistry, CoreVariableType};
use crate::lang::compiler::resolver::Resolver;
use crate::lang::compiler::type_checker::TypeChecker;
use crate::lang::errors::{CompilerErrors, CompilerResult};
use crate::val::Val;
use crate::val::ValIndexMap;
use ahash::{AHashMap, AHashSet};
use indexmap::IndexMap;
use serde_json;
use std::time::Instant;

/// The variables a deep path indexes by, as `i` in `items[i]`.
fn collect_dynamic_index_vars<'a>(path: &'a crate::lang::ast::DeepPath, out: &mut Vec<&'a str>) {
    match path {
        crate::lang::ast::DeepPath::DynamicIndex(name) => out.push(name),
        crate::lang::ast::DeepPath::Chain(left, right) => {
            collect_dynamic_index_vars(left, out);
            collect_dynamic_index_vars(right, out);
        }
        _ => {}
    }
}

/// Where `extension` reads a name that the program it extends doesn't bind.
/// `merged` holds the declarations of both.
fn reads_of_new_names(merged: &Program, extension: &Program) -> Vec<crate::lang::ast::Source> {
    let mut found = Vec::new();
    for (ns_path, namespace) in &extension.namespaces {
        let bound_before: AHashSet<&str> = merged
            .namespaces
            .get(ns_path)
            .into_iter()
            .flat_map(|merged| merged.scope.vars.keys())
            .filter(|var| !namespace.scope.vars.contains_key(*var))
            .map(|var| var.sym.name())
            .collect();
        for value in namespace.scope.vars.values() {
            reads::free_reads(value, &mut |read| {
                if let reads::Read::Name(name, Some(source)) = read
                    && !bound_before.contains(name)
                {
                    found.push(source.clone());
                }
            });
        }
    }
    found
}

/// How many names were bound when a branch started (see
/// `Compiler::enter_branch_scope`).
struct BranchScope {
    local_names: usize,
    enclosing_bindings: usize,
}

/// The variables that index `path`: `i` in `f(x)[i]`.
fn path_index_vars(path: &Option<crate::lang::ast::DeepPath>) -> impl Iterator<Item = &str> {
    let mut names = Vec::new();
    if let Some(path) = path {
        collect_dynamic_index_vars(path, &mut names);
    }
    names.into_iter()
}

/// The variables that index `var`'s path, whichever side of a binding it is
/// on: a write target can hold it as `deep_set` or as `deep_path`.
fn var_path_index_vars(var: &Var) -> impl Iterator<Item = &str> {
    path_index_vars(&var.deep_path).chain(path_index_vars(&var.deep_set))
}

/// Which of `args` are declared `Result`, if any is: such a parameter
/// receives its argument as it is, an Err included.
fn result_param_flags(args: &crate::lang::ast::FnArgs) -> Option<Vec<bool>> {
    let flags: Vec<bool> = args
        .args
        .iter()
        .map(|arg| {
            arg.type_annotation
                .as_deref()
                .is_some_and(crate::lang::bytecode::is_result_annotation)
        })
        .collect();
    flags.iter().any(|&flag| flag).then_some(flags)
}

/// What a VM runs: a compiled program and the registries that go with it.
/// See [`Compiler::into_runtime_parts`].
pub struct RuntimeParts {
    pub program: std::sync::Arc<BytecodeProgram>,
    pub function_mapping: std::sync::Arc<IndexMap<String, FunctionId>>,
    pub core_functions: std::sync::Arc<IndexMap<String, FunctionId>>,
    pub type_implementations: std::sync::Arc<IndexMap<(String, String), String>>,
    pub core_variables: std::sync::Arc<CoreVariableRegistry>,
}

/// Owned compiler outputs returned when consuming a finished [`Compiler`]
/// (e.g. for caching without cloning bytecode or mapping tables).
pub struct CompiledParts {
    pub program: BytecodeProgram,
    pub function_mapping: IndexMap<String, FunctionId>,
    pub core_functions: IndexMap<String, FunctionId>,
    pub type_implementations: IndexMap<(String, String), String>,
}

/// Bytecode compiler for Hot programs.
pub struct Compiler {
    /// Generated bytecode program
    program: BytecodeProgram,
    /// Register allocation counter
    next_register: RegisterId,
    /// Function ID counter
    /// Compilation statistics
    stats: CompilationStats,
    /// Function name mapping for lookups (ordered for consistent resolution)
    function_mapping: IndexMap<String, FunctionId>,
    /// Type implementations registry (ordered for consistent resolution)
    type_implementations: IndexMap<(String, String), String>,
    /// Core functions registry (function_name -> function_id, ordered)
    core_functions: IndexMap<String, FunctionId>,
    /// Registry of core variables (functions, types, constants) with metadata
    core_variables: CoreVariableRegistry,
    /// Current namespace for compilation
    current_namespace: String,
    /// Current function parameter names (for parameter resolution during function body compilation)
    current_function_params: Vec<String>,
    /// Set by `compile_match_flow` for the `compile_match_expression` call it
    /// makes: per arm, whether its binding is the implicit `fn match`
    /// parameter rather than one the arm names.
    implicit_arm_bindings: Option<Vec<bool>>,
    /// The run's own namespaces (`hot run`'s target file, eval input), in
    /// the order they run after every other namespace. The run's result is
    /// the last value they compute.
    run_namespaces: Vec<String>,
    /// Functions defined in the bodies being compiled, innermost last. A
    /// reference to one by name loads its closure, which keeps its
    /// definer's locals; the function registered under its name doesn't.
    local_function_names: Vec<String>,
    /// Names bound by the bodies being compiled (parameters, lambda
    /// parameters and locals), innermost last. A lambda captures one of
    /// these even when a core function has the same name.
    enclosing_bindings: Vec<String>,
    /// Names that shadow functions where code is being compiled: the
    /// non-lazy parameters, lambda parameters and locals of the bodies being
    /// compiled, innermost last, but not the functions and types they define
    /// (block scopes are not tracked, so a name stays listed after its block
    /// ends). A call or reference by such a name resolves at runtime, where
    /// the lexical scope is checked before any function of the same name.
    local_names: Vec<String>,
    /// True while a top-level binding's value compiles, outside any
    /// function body: the names its blocks bind are locals too.
    compiling_top_level_value: bool,
    /// Current file being compiled (for error reporting)
    current_file: Option<std::path::PathBuf>,
    /// Phase 1: Symbol table for function aliases (alias_name -> target_function_name)
    /// This is populated during the first pass and used during code generation
    symbol_table: IndexMap<String, String>,
    /// File contents mapping for error reporting
    file_contents: AHashMap<std::path::PathBuf, String>,
    /// Mapping from namespace to source file path
    namespace_to_file: AHashMap<String, std::path::PathBuf>,
    /// Current source location for instruction tracking
    current_source_location: Option<crate::lang::bytecode::SourceLocation>,
    /// The code and place of the emission error being returned, if what
    /// raised it knew them (see `error_at`).
    error_location: Option<(&'static str, crate::lang::errors::ErrorLocation)>,
    /// Collected call-lib validation errors
    call_lib_errors: Vec<String>,
    /// Extracted event handlers from compiled code
    event_handlers: EventHandlers,
    /// Extracted scheduled functions from compiled code
    scheduled_functions: ScheduledFunctions,
    /// Extracted MCP tools from compiled code
    mcp_tools: McpTools,
    /// Extracted webhooks from compiled code
    webhooks: Webhooks,
    /// Extracted agent definitions from compiled code
    agents: AgentDefs,
    /// Extracted named workflow definitions from compiled code
    workflows: WorkflowDefs,
    /// Extracted send targets from compiled code (static `send()` detection)
    send_targets: SendTargets,
    /// Current namespace's aliases (::alias -> ::source::path)
    current_aliases: crate::lang::ast::NamespaceAliases,
    /// Validation errors collected during extraction
    validation_errors: Vec<crate::lang::errors::CompilerError>,
    /// TCO: Current function name being compiled (for self-recursive tail call detection)
    current_function_name: Option<String>,
    /// TCO: Current function ID being compiled (for TailCall instruction generation)
    current_function_id: Option<FunctionId>,
    /// TCO: Whether we're currently in tail position (for TailCall optimization)
    in_tail_position: bool,
    /// Function and lambda bodies temporarily use `program.entry_point` as a
    /// scratch buffer. Their relative indexes must not overwrite absolute
    /// entry-point source-map locations.
    emitting_function_body: bool,
    /// Set while a lambda's body is compiled (see `in_function_body`).
    lambda_body: bool,
    /// Pre-extracted lazy parameter info for all functions (populated before bytecode compilation)
    /// Maps qualified function name -> (lazy_params, is_variadic)
    lazy_params_registry: IndexMap<String, (Vec<bool>, bool)>,
    /// Maps unqualified core function names to their qualified names (for lazy param resolution)
    /// e.g. "is-err" -> "::hot::type/is-err"
    core_lazy_function_names: IndexMap<String, String>,
    /// `namespace/name` of each namespace-level value, such as a lambda or a
    /// record: a call by that name reaches the value, not a function.
    namespace_values: AHashSet<String>,
    /// Pre-extracted set of all known function names (populated before bytecode compilation)
    /// Used to distinguish function references from type/variable references at compile time
    known_functions: AHashSet<String>,
    /// `namespace/name` of each function a namespace defines under the name
    /// of a core function, hot-std's own core functions aside. A bare
    /// `name` in that namespace is this function at every argument count
    /// and wherever in the namespace it is defined (see
    /// [`Self::shadows_core_function`]).
    core_named_functions: AHashSet<String>,
    /// The known functions that construct a unit enum variant (`::ns/Type.Variant`
    /// with no payload). A reference to one is the variant's value.
    unit_variants: AHashSet<String>,
    /// Enum variants (`::ns/Type.Variant`) whose payload is not a record
    /// (`Open(Vec)`, `NotOwed(Str)`). A `match` arm on one binds the payload
    /// (see `variant_payloads`).
    plain_payload_variants: AHashSet<String>,
    /// Monotonic counter used to give every emitted cond/match flow a globally
    /// unique branch-name suffix. This is critical because `BytecodeProgram::add_constant`
    /// interns string constants — without a unique suffix, branch names like
    /// `cond_branch_0` and `cond_default` from nested or sibling cond flows would
    /// share the same `ConstantId`, causing the VM's `skip_until_branch_end`
    /// short-circuit logic to terminate at the wrong `CondBranchEnd`.
    next_cond_id: u64,
    /// Non-fatal diagnostics (warnings) collected during the last
    /// `compile_program`, available on both the success and failure paths.
    /// Errors are returned via `Result`; warnings live here so consumers
    /// (`hot check`, LSP) can surface them without failing compilation.
    diagnostics: crate::lang::errors::CompilerErrors,
    /// Type declarations by qualified name, for building `where` constraint
    /// specs (see `constraint_specs`).
    constraint_type_defs: AHashMap<String, crate::lang::ast::TypeDef>,
    /// Whether each named type carries a constraint (memo).
    constrained_types: AHashMap<String, bool>,
    /// Aliases built only of literals, base types and constrained aliases,
    /// with a constraint among them (`Ext type Weekday | "holiday"`). Their
    /// values stay plain, as a literal union's do.
    composed_aliases: AHashSet<String>,
    /// Types over a built-in one whose constructor builds what they hold
    /// (see `declared_contents_info`), each worked out in the namespace
    /// that declares it.
    contents_builders: AHashSet<String>,
    /// What each parameter annotation asks of a call, by its text: worked
    /// out once, as hot-std alone writes `Str` on thousands of parameters.
    param_annotation_reads: AHashMap<String, constraint_specs::ParamAnnotation>,
    /// Constant ids of registered constraint specs, by qualified type name.
    constraint_spec_ids: AHashMap<String, ConstantId>,
    /// `where` predicate functions by qualified name: parameter and body.
    constraint_predicates: AHashMap<String, (String, Value)>,
    /// Namespaces that define a function named like a canonical predicate
    /// function (`gt`, `between`, ...), whose predicates get no fast form.
    shadowing_namespaces: AHashSet<String>,
    /// `where` predicates that call a lookalike of a standard predicate
    /// function (`gt`, `length`, `is-match`, ...), which get no fast form.
    non_canonical_predicates: AHashSet<String>,
    /// Each namespace's aliases, so `::alias/Type` in a constraint resolves
    /// against the namespace that wrote it.
    constraint_ns_aliases: AHashMap<String, crate::lang::ast::NamespaceAliases>,
    /// Var imports of types (`P ::lib/Pos`): `namespace/name` to the target's
    /// qualified name, with its namespace alias resolved.
    constraint_var_imports: AHashMap<String, String>,
    /// The names given to functions and types declared in bodies (see
    /// `local_names`).
    local_declarations: Vec<String>,
    /// Whether any namespace has nested function or type declarations
    /// (including top-level `{ ... }` blocks).
    has_nested_declarations: bool,
    /// The definitions of the functions (and custom type constructors)
    /// declared in bodies, by qualified name: what a function declared above
    /// one of them captures for it (see `local_function_captures`).
    local_function_defs: AHashMap<String, Vec<FnDef>>,
    /// The types declared in bodies that the fields, or the base, of a type
    /// declared in a body name, by the qualified name of that type.
    local_type_fields: AHashMap<String, Vec<String>>,
    /// The enums declared in bodies, by qualified name, each with its
    /// variants that take a payload. An enum has no closure, so what its
    /// payloads need is brought by what names it.
    local_enums: AHashMap<String, Vec<String>>,
    /// The names the parallel blocks being compiled bind. Each is in scope
    /// of the block's declarations wherever in the block it is written.
    parallel_bindings: Vec<String>,
    /// Set when `type_is_constrained` met a type it was still checking.
    constraint_cycle_seen: bool,
    /// Parameters of the function body being compiled that stay proven, with
    /// their specs (see `constraint_proofs`).
    proven_params: AHashMap<String, Val>,
    /// Every function's parameter annotations, by qualified name.
    param_annotations: AHashMap<String, constraint_proofs::ParamAnnotations>,
    /// Parameter specs by callee (memo); `None` when its calls can't be proven.
    callee_param_specs: AHashMap<FunctionId, Option<Vec<Option<Val>>>>,
    /// Local functions whose bodies are being compiled, before they join
    /// `program.local_functions`: a call to one takes no proofs.
    compiling_local_functions: AHashSet<FunctionId>,
    /// Functions declared in bodies that read their definer's locals, by
    /// name. A call of one goes through its closure, which holds those
    /// locals as they were at its declaration (see `calls_closure`).
    capturing_local_functions: AHashSet<String>,
    /// The function declared in a body whose own body is being compiled,
    /// outside any lambda in it.
    own_local_body: Option<String>,
    /// Whether the binding about to be compiled is one its flow collects
    /// (`All<Map>`). Taken by `compile_body_binding`.
    in_collecting_flow: bool,
    /// How many functions of each name blocks at the top of a namespace
    /// declare, by the name as written (see `block_function_name`). `None`
    /// until the first is compiled.
    block_function_counts: Option<AHashMap<String, usize>>,
}

/// Complete append-only compiler state for compiling code against an already
/// compiled program. Unlike a bytecode linker, a seed lets the normal emitter
/// append functions, lambdas, constants, namespace data, source maps, and
/// variable metadata directly to the original [`BytecodeProgram`].
#[derive(Clone)]
pub struct CompilerSeed {
    program: BytecodeProgram,
    next_register: RegisterId,
    function_mapping: IndexMap<String, FunctionId>,
    type_implementations: IndexMap<(String, String), String>,
    core_functions: IndexMap<String, FunctionId>,
    core_variables: CoreVariableRegistry,
    symbol_table: IndexMap<String, String>,
    file_contents: AHashMap<std::path::PathBuf, String>,
    namespace_to_file: AHashMap<String, std::path::PathBuf>,
    lazy_params_registry: IndexMap<String, (Vec<bool>, bool)>,
    core_lazy_function_names: IndexMap<String, String>,
    /// `namespace/name` of each namespace-level value, such as a lambda or a
    /// record: a call by that name reaches the value, not a function.
    namespace_values: AHashSet<String>,
    known_functions: AHashSet<String>,
    core_named_functions: AHashSet<String>,
    unit_variants: AHashSet<String>,
    plain_payload_variants: AHashSet<String>,
    next_cond_id: u64,
    constraint_type_defs: AHashMap<String, crate::lang::ast::TypeDef>,
    constraint_ns_aliases: AHashMap<String, crate::lang::ast::NamespaceAliases>,
    constraint_var_imports: AHashMap<String, String>,
}

impl CompilerSeed {
    /// The compiled program represented by this seed.
    pub fn program(&self) -> &BytecodeProgram {
        &self.program
    }
}

/// The registers a match tests its arms against.
#[derive(Clone, Copy)]
struct MatchSubject {
    /// The subject: a Result when the arms name `Result`.
    value: RegisterId,
    /// The type path of `value`.
    type_path: RegisterId,
    /// When the arms name `Result`, what the subject holds, which the arms
    /// that don't test the Result itself test instead.
    ok: Option<MatchOkPayload>,
}

/// What a match subject holds, when the arms name `Result`.
#[derive(Clone, Copy)]
struct MatchOkPayload {
    /// True when the subject is an `Ok`.
    is_ok: RegisterId,
    /// The value it holds.
    value: RegisterId,
    /// The type path of `value`.
    type_path: RegisterId,
}

/// The types declared in bodies that the fields, the base or the variant
/// payloads of `type_def` name.
fn local_types_named(type_def: &crate::lang::ast::TypeDef) -> Vec<String> {
    fn names(type_expr: &TypeExpr, found: &mut Vec<String>) {
        match type_expr {
            TypeExpr::Simple(name) | TypeExpr::Named(name) => found.push(name.clone()),
            TypeExpr::Generic(name, params) => {
                found.push(name.clone());
                params.iter().for_each(|p| names(p, found));
            }
            TypeExpr::Union(members) => members.iter().for_each(|m| names(m, found)),
            TypeExpr::Optional(inner) => names(inner, found),
            TypeExpr::Builtin(_) | TypeExpr::Literal(_) | TypeExpr::Any => {}
        }
    }
    let mut found = Vec::new();
    for field in type_def.fields.iter().flatten() {
        names(&field.type_expr, &mut found);
    }
    if let Some(base) = &type_def.type_alias {
        names(base, &mut found);
    }
    for variant in type_def.variants.iter().flatten() {
        if let Some(payload) = variant
            .type_ref
            .as_deref()
            .and_then(crate::lang::parser::parse_type_annotation)
        {
            names(&payload, &mut found);
        }
    }
    found.retain(|name| local_names::is_local_name(name));
    found
}

impl Compiler {
    /// Normalize type annotation strings to match VM's get_val_type_name format
    /// Converts "Builtin(Str)" -> "Str", "Named("PlainDateTime")" -> "PlainDateTime", etc.
    fn normalize_type_annotation(type_annotation: &str) -> String {
        // Handle Builtin(Type) format
        if type_annotation.starts_with("Builtin(") && type_annotation.ends_with(')') {
            let inner = &type_annotation[8..type_annotation.len() - 1]; // Remove "Builtin(" and ")"
            return inner.to_string();
        }

        // Handle Named("Type") format
        if type_annotation.starts_with("Named(\"") && type_annotation.ends_with("\")") {
            let inner = &type_annotation[7..type_annotation.len() - 2]; // Remove "Named("" and "")"
            return inner.to_string();
        }

        // Handle union types like "PlainTime | PlainDateTime"
        if type_annotation.contains(" | ") {
            // For union types, we'll use the first type for now
            // This is a simplification - proper union type handling would be more complex
            let first_type = type_annotation.split(" | ").next().unwrap_or("Any");
            return Self::normalize_type_annotation(first_type);
        }

        // Return as-is for other formats
        type_annotation.to_string()
    }

    /// Get compile-time type from a Value AST node when available.
    /// Uses the type annotation populated by the parser for literals and typed values.
    /// This enables type-based function dispatch at compile time.
    fn infer_compile_time_type(value: &crate::lang::ast::Value) -> Option<String> {
        use crate::lang::ast::Value;
        match value {
            Value::Val(_, type_info) => type_info
                .as_ref()
                .map(|t| Self::normalize_type_annotation(t)),
            Value::TemplateLiteral(_) => Some("Str".to_string()),
            // For refs, function calls, etc., type would need full type inference
            _ => None,
        }
    }

    /// Create a new bytecode compiler.
    pub fn new() -> Self {
        Self {
            program: BytecodeProgram::new(),
            next_register: 0,
            stats: CompilationStats::default(),
            function_mapping: IndexMap::new(),
            type_implementations: IndexMap::new(),
            core_functions: IndexMap::new(),
            core_variables: CoreVariableRegistry::new(),
            current_namespace: "hot::main".to_string(),
            current_function_params: Vec::new(),
            implicit_arm_bindings: None,
            run_namespaces: Vec::new(),
            local_function_names: Vec::new(),
            enclosing_bindings: Vec::new(),
            local_names: Vec::new(),
            compiling_top_level_value: false,
            current_file: None,
            symbol_table: IndexMap::new(),
            file_contents: AHashMap::new(),
            namespace_to_file: AHashMap::new(),
            current_source_location: None,
            error_location: None,
            call_lib_errors: Vec::new(),
            event_handlers: EventHandlers::new(),
            scheduled_functions: ScheduledFunctions::new(),
            mcp_tools: McpTools::new(),
            webhooks: Webhooks::new(),
            agents: AgentDefs::new(),
            workflows: WorkflowDefs::new(),
            send_targets: SendTargets::new(),
            current_aliases: crate::lang::ast::NamespaceAliases::new(),
            validation_errors: Vec::new(),
            current_function_name: None,
            current_function_id: None,
            in_tail_position: false,
            emitting_function_body: false,
            lambda_body: false,
            lazy_params_registry: IndexMap::new(),
            core_lazy_function_names: IndexMap::new(),
            namespace_values: AHashSet::new(),
            known_functions: AHashSet::new(),
            core_named_functions: AHashSet::new(),
            unit_variants: AHashSet::new(),
            plain_payload_variants: AHashSet::new(),
            next_cond_id: 0,
            diagnostics: crate::lang::errors::CompilerErrors::new(),
            constraint_type_defs: AHashMap::new(),
            constrained_types: AHashMap::new(),
            composed_aliases: AHashSet::new(),
            contents_builders: AHashSet::new(),
            param_annotation_reads: AHashMap::new(),
            constraint_spec_ids: AHashMap::new(),
            constraint_predicates: AHashMap::new(),
            shadowing_namespaces: AHashSet::new(),
            non_canonical_predicates: AHashSet::new(),
            constraint_ns_aliases: AHashMap::new(),
            constraint_var_imports: AHashMap::new(),
            local_declarations: Vec::new(),
            has_nested_declarations: false,
            local_function_defs: AHashMap::new(),
            local_type_fields: AHashMap::new(),
            local_enums: AHashMap::new(),
            parallel_bindings: Vec::new(),
            constraint_cycle_seen: false,
            proven_params: AHashMap::new(),
            param_annotations: AHashMap::new(),
            callee_param_specs: AHashMap::new(),
            compiling_local_functions: AHashSet::new(),
            capturing_local_functions: AHashSet::new(),
            own_local_body: None,
            in_collecting_flow: false,
            block_function_counts: None,
        }
    }

    /// Snapshot all state needed to append another compilation unit without
    /// changing any already-emitted bytecode.
    pub fn seed(&self) -> CompilerSeed {
        CompilerSeed {
            program: self.program.clone(),
            next_register: self.next_register,
            function_mapping: self.function_mapping.clone(),
            type_implementations: self.type_implementations.clone(),
            core_functions: self.core_functions.clone(),
            core_variables: self.core_variables.clone(),
            symbol_table: self.symbol_table.clone(),
            file_contents: self.file_contents.clone(),
            namespace_to_file: self.namespace_to_file.clone(),
            lazy_params_registry: self.lazy_params_registry.clone(),
            core_lazy_function_names: self.core_lazy_function_names.clone(),
            namespace_values: self.namespace_values.clone(),
            known_functions: self.known_functions.clone(),
            core_named_functions: self.core_named_functions.clone(),
            unit_variants: self.unit_variants.clone(),
            plain_payload_variants: self.plain_payload_variants.clone(),
            next_cond_id: self.next_cond_id,
            constraint_type_defs: self.constraint_type_defs.clone(),
            constraint_ns_aliases: self.constraint_ns_aliases.clone(),
            constraint_var_imports: self.constraint_var_imports.clone(),
        }
    }

    /// Restore a compiler from an append-only extension seed.
    pub fn from_seed(seed: CompilerSeed) -> Self {
        let mut compiler = Self::new();
        compiler.program = seed.program;
        compiler.next_register = seed.next_register;
        compiler.function_mapping = seed.function_mapping;
        compiler.type_implementations = seed.type_implementations;
        compiler.core_functions = seed.core_functions;
        compiler.core_variables = seed.core_variables;
        compiler.symbol_table = seed.symbol_table;
        compiler.file_contents = seed.file_contents;
        compiler.namespace_to_file = seed.namespace_to_file;
        compiler.lazy_params_registry = seed.lazy_params_registry;
        compiler.core_lazy_function_names = seed.core_lazy_function_names;
        compiler.namespace_values = seed.namespace_values;
        compiler.known_functions = seed.known_functions;
        compiler.core_named_functions = seed.core_named_functions;
        compiler.unit_variants = seed.unit_variants;
        compiler.plain_payload_variants = seed.plain_payload_variants;
        compiler.next_cond_id = seed.next_cond_id;
        compiler.constraint_type_defs = seed.constraint_type_defs;
        compiler.constraint_ns_aliases = seed.constraint_ns_aliases;
        compiler.constraint_var_imports = seed.constraint_var_imports;
        compiler
    }

    /// Build an extension seed from persisted compilation artifacts.
    ///
    /// Lazy-call and known-function metadata are reconstructed from the base
    /// AST because those compiler-only indexes are intentionally not part of
    /// the bytecode cache format. The conditional-flow counter is recovered
    /// from the globally unique branch constants already in the program.
    pub fn seed_from_compiled(
        program: BytecodeProgram,
        function_mapping: IndexMap<String, FunctionId>,
        core_functions: IndexMap<String, FunctionId>,
        type_implementations: IndexMap<(String, String), String>,
        core_variables: CoreVariableRegistry,
        base_program: &Program,
    ) -> CompilerSeed {
        let next_register = program.entry_register_count;
        let next_cond_id = Self::infer_next_cond_id(&program);
        let mut compiler = Self::new();
        compiler.program = program;
        compiler.next_register = next_register;
        compiler.function_mapping = function_mapping;
        compiler.core_functions = core_functions;
        compiler.type_implementations = type_implementations;
        compiler.core_variables = core_variables;
        compiler.next_cond_id = next_cond_id;
        compiler.extract_lazy_params(base_program);
        compiler.extract_known_functions(base_program);
        compiler.collect_constraint_types(base_program);
        compiler.collect_plain_payload_variants(base_program);
        compiler.seed()
    }

    fn infer_next_cond_id(program: &BytecodeProgram) -> u64 {
        program
            .constants
            .iter()
            .filter_map(|constant| match constant {
                Constant::StringRef(value) => Some(value.as_ref()),
                Constant::Val(Val::Str(value)) => Some(value.as_ref()),
                _ => None,
            })
            .filter_map(|value| value.rsplit_once("\0c").map(|(_, suffix)| suffix))
            .filter_map(|suffix| suffix.parse::<u64>().ok())
            .max()
            .map_or(0, |id| id.saturating_add(1))
    }

    /// Non-fatal diagnostics (warnings) collected during the last
    /// `compile_program` call. Available regardless of whether compilation
    /// succeeded or failed.
    pub fn diagnostics(&self) -> &crate::lang::errors::CompilerErrors {
        &self.diagnostics
    }

    /// Move out the collected warning diagnostics, leaving the compiler's
    /// diagnostics empty.
    pub fn take_diagnostics(&mut self) -> crate::lang::errors::CompilerErrors {
        std::mem::take(&mut self.diagnostics)
    }

    /// Add file content for error reporting
    pub fn add_file_content(&mut self, path: std::path::PathBuf, content: String) {
        self.file_contents.insert(path, content);
    }

    /// Resolve a namespace path through aliases
    /// If the namespace path starts with an alias, replace it with the source path
    /// Example: ::http with alias (::http -> ::hot::http) becomes ::hot::http
    fn resolve_namespace_alias(
        &self,
        ns_path: &crate::lang::ast::NsPath,
    ) -> crate::lang::ast::NsPath {
        // Check if the entire path matches an alias
        if let Some(source_path) = self.current_aliases.get(ns_path) {
            tracing::trace!(
                "Compiler: Resolved namespace alias {} -> {}",
                ns_path,
                source_path
            );
            return source_path.clone();
        }

        // No alias found, return original
        ns_path.clone()
    }

    /// Resolve a namespace reference through aliases
    /// Returns a new NsRef with the namespace path resolved through aliases
    fn resolve_ns_ref_alias(&self, ns_ref: &crate::lang::ast::NsRef) -> crate::lang::ast::NsRef {
        let resolved_ns = self.resolve_namespace_alias(&ns_ref.ns);
        let (ns, function_name) = match &ns_ref.function_name {
            Some(name) => {
                let (ns, name) = self.follow_reexports(resolved_ns, name);
                (ns, Some(name))
            }
            None => (resolved_ns, None),
        };
        crate::lang::ast::NsRef {
            ns,
            src: ns_ref.src.clone(),
            function_name,
        }
    }

    /// The namespace and name that `name` in `ns` comes from: a namespace that
    /// imports a type or function offers it to callers under its own name.
    fn follow_reexports(
        &self,
        mut ns: crate::lang::ast::NsPath,
        name: &str,
    ) -> (crate::lang::ast::NsPath, String) {
        // The cap only bounds imports that form a cycle.
        const MAX_REEXPORTS: usize = 16;
        let mut name = name.to_string();
        for _ in 0..MAX_REEXPORTS {
            let ns_path = ns.to_string();
            let (base, variant) = match name.split_once('.') {
                Some((base, variant)) => (base, Some(variant)),
                None => (name.as_str(), None),
            };
            let Some(info) = self.program.namespaces.namespaces.get(&ns_path) else {
                break;
            };
            if info.variables.contains_key(&format!("{ns_path}/{base}")) {
                break;
            }
            let Some((target_ns, target)) = info
                .variables
                .get(base)
                .filter(|var| var.name.starts_with("::"))
                .and_then(|var| var.name.rsplit_once('/'))
            else {
                break;
            };
            if target_ns == ns_path && target == base {
                break;
            }
            let followed = match variant {
                Some(variant) => format!("{target}.{variant}"),
                None => target.to_string(),
            };
            ns = crate::lang::ast::NsPath::from_string(target_ns);
            name = followed;
        }
        (ns, name)
    }

    /// Resolve a type name to its full path, returning whether it was found
    /// Resolution order (matching UnifiedResolver):
    /// 1. Fully qualified names (::namespace/Type) -> Direct lookup
    /// 2. Local namespace (current_namespace/Type)
    /// 3. Imports/aliases in current namespace
    /// 4. Core variables (auto-imported types like Result)
    fn resolve_type_path(&self, type_name: &str) -> (String, bool) {
        // 1. If already fully qualified, return it with any namespace alias
        //    (`::alias/Type`) resolved
        if type_name.starts_with("::") {
            if let Some((ns, name)) = type_name.rsplit_once('/') {
                let ns = self.resolve_namespace_alias(&crate::lang::ast::NsPath::from_string(ns));
                return (format!("{ns}/{name}"), true);
            }
            return (type_name.to_string(), true);
        }

        // 2. Check local namespace
        let local_path = format!("{}/{}", self.current_namespace, type_name);
        if let Some(ns_info) = self
            .program
            .namespaces
            .namespaces
            .get(&self.current_namespace)
        {
            // Check if it exists in the current namespace with full path as key
            if ns_info.variables.contains_key(&local_path) {
                return (local_path, true);
            }

            // 3. Check imports/aliases (stored with short name as key)
            if let Some(var_info) = ns_info.variables.get(type_name) {
                // Use the variable's full name (which is the original path if imported)
                return (var_info.name.clone(), true);
            }
        }

        // 4. Check core variables (auto-imported types like Result, Option, etc.)
        if let Some(core_info) = self.core_variables.get(type_name) {
            let core_path = format!("{}/{}", core_info.namespace_path, type_name);
            return (core_path, true);
        }

        // A type declared in a function body, under the name the compiler
        // gave it.
        if self.constraint_type_defs.contains_key(&local_path) {
            return (local_path, true);
        }

        // Not found - assume local (for function-scoped types)
        (local_path, false)
    }

    /// Register an existing function (for cached bytecode compilation)
    pub fn register_existing_function(&mut self, name: String, id: FunctionId) {
        self.function_mapping.insert(name, id);
    }

    /// Register an existing core function (for cached bytecode compilation)
    pub fn register_existing_core_function(&mut self, name: String, id: FunctionId) {
        self.core_functions.insert(name, id);
    }

    /// Register an existing type implementation (for cached bytecode compilation)
    pub fn register_existing_type_implementation(
        &mut self,
        type_name: String,
        method_name: String,
        impl_name: String,
    ) {
        self.type_implementations
            .insert((type_name, method_name), impl_name);
    }

    /// Add a source file for error reporting (without setting it as current)
    /// Set the run's own namespaces: they run last, in this order.
    pub fn set_run_namespaces(&mut self, namespaces: Vec<String>) {
        self.run_namespaces = namespaces;
    }

    pub fn add_source_file(&mut self, file_path: std::path::PathBuf, content: String) {
        self.file_contents
            .insert(file_path.clone(), content.clone());

        // Extract namespace from file path and create mapping
        // e.g., "demo/schedule.hot" -> "::demo::schedule"
        if let Some(file_str) = file_path.to_str() {
            // Add file content to source map for pretty error reporting
            self.program
                .source_map
                .add_file_content(file_str.to_string(), content.clone());

            // Extract namespace from file path
            let namespace = format!(
                "::{}",
                file_str.trim_end_matches(".hot").replace(['/', '\\'], "::")
            );

            tracing::trace!(
                "Compiler: Mapping namespace '{}' to file '{}'",
                namespace,
                file_str
            );
            self.namespace_to_file.insert(namespace, file_path.clone());
        }
    }

    /// Set the current file being compiled for error reporting
    pub fn set_current_file(&mut self, file_path: std::path::PathBuf, content: String) {
        self.current_file = Some(file_path.clone());
        self.add_source_file(file_path, content);
    }

    /// Set the current source location for instruction tracking
    pub fn set_source_location(
        &mut self,
        line: usize,
        column: usize,
        position: usize,
        length: usize,
    ) {
        self.current_source_location = Some(crate::lang::bytecode::SourceLocation {
            file: self
                .current_file
                .as_ref()
                .and_then(|p| p.to_str())
                .map(|s| s.to_string()),
            line,
            column,
            position,
            length,
        });
    }

    /// Note where `message`, the emission error about to be returned, is.
    fn error_at(
        &mut self,
        code: &'static str,
        source: Option<&crate::lang::ast::Source>,
        message: String,
    ) -> String {
        self.error_location = source.map(|source| {
            let location = crate::lang::errors::ErrorLocation {
                line: source.line,
                column: source.column,
                position: source.position,
                length: source.length,
                file: source
                    .file
                    .as_ref()
                    .map(std::path::PathBuf::from)
                    .or_else(|| self.current_file.clone()),
            };
            (code, location)
        });
        message
    }

    /// The compile error for an emission error, with its place if known.
    fn emission_error(&mut self, stage: &str, message: String) -> CompilerErrors {
        use crate::lang::errors::CompilerError;
        let Some((code, location)) = self.error_location.take() else {
            return CompilerErrors::with_error(CompilerError::CallLibError {
                func_name: stage.to_string(),
                message,
                location: None,
            });
        };
        let mut errors = CompilerErrors::with_error(CompilerError::Constraint {
            code,
            message,
            help: None,
            warning: false,
            location: Some(location),
        });
        for (path, content) in &self.file_contents {
            errors.add_source(path.display().to_string(), content.clone());
        }
        errors
    }

    /// Clear the current source location
    pub fn clear_source_location(&mut self) {
        self.current_source_location = None;
    }

    /// Set source location from a Var's source info
    fn set_source_location_from_var(&mut self, var: &crate::lang::ast::Var) {
        if let Some(ref src) = var.src {
            self.set_source_location(src.line, src.column, src.position, src.length);
        } else {
            // Fallback: use a minimal source location with just the variable name length
            self.set_source_location(1, 1, 0, var.sym.name().len());
        }
    }

    /// Convert an AST Source to a bytecode SourceLocation
    fn source_to_location(
        &self,
        src: &Option<crate::lang::ast::Source>,
    ) -> Option<crate::lang::bytecode::SourceLocation> {
        src.as_ref().map(|s| crate::lang::bytecode::SourceLocation {
            file: s.file.clone().or_else(|| {
                self.current_file
                    .as_ref()
                    .and_then(|p| p.to_str())
                    .map(|s| s.to_string())
            }),
            line: s.line,
            column: s.column,
            position: s.position,
            length: s.length,
        })
    }

    /// Handle ns declarations: switch namespace and set ns variable
    fn handle_ns_declaration(&mut self, value: &Value) -> Result<RegisterId, String> {
        // Extract the namespace reference from the value
        if let Value::Ref(Ref::Ns(ns_ref)) = value {
            // Construct the new namespace path
            let namespace_parts: Vec<String> = ns_ref
                .ns
                .0
                .iter()
                .map(|ns_part| match ns_part {
                    crate::lang::ast::NsPathPart::Sym(sym) => match sym {
                        crate::lang::ast::Sym::String(s) => s.clone(),
                    },
                })
                .collect();

            let new_namespace = format!("::{}", namespace_parts.join("::"));

            tracing::trace!(
                "Compiler: ns declaration switching namespace from '{}' to '{}'",
                self.current_namespace,
                new_namespace
            );

            // Switch the current namespace
            self.current_namespace = new_namespace.clone();

            // Add namespace to registry if not already present
            self.program
                .namespaces
                .add_namespace(self.current_namespace.clone());

            // Generate SetNamespace instruction to switch VM's namespace at runtime
            let namespace_constant = self
                .program
                .add_constant(Constant::Val(Val::from(new_namespace.clone())));

            self.emit_instruction(Instruction::SetNamespace {
                namespace: namespace_constant,
            });

            // Create the ns variable in the new namespace with a proper NamespaceRef as its value
            // This creates a boxed NamespaceRef that Hot code can access as a proper Namespace type
            let reg = self.allocate_register();
            let namespace_ref = crate::lang::refs::namespace_ref(new_namespace.clone());
            let ns_value_constant = self.program.add_constant(Constant::Val(namespace_ref));

            self.emit_instruction(Instruction::LoadConst {
                dest: reg,
                constant: ns_value_constant,
            });

            // Store this in the namespace variables so Hot code can access it via ns
            let ns_var_name_constant = self.program.add_constant(Constant::Val(Val::from("ns")));

            self.emit_instruction(Instruction::StoreVar {
                var_name: ns_var_name_constant,
                value: reg,
            });

            tracing::trace!(
                "Compiler: Set ns variable in namespace '{}' to '{}'",
                self.current_namespace,
                new_namespace
            );

            Ok(reg)
        } else {
            Err(format!(
                "ns declaration must be a namespace reference, got: {:?}",
                value
            ))
        }
    }

    /// Extract lazy parameter info from all function definitions before bytecode compilation.
    /// This allows call sites to determine which arguments should be wrapped as lazy thunks
    /// even when the target function hasn't been compiled yet.
    fn extract_lazy_params(&mut self, program: &Program) {
        for (ns_path, namespace) in &program.namespaces {
            let namespace_str = ns_path.to_string();

            for (var, value) in &namespace.scope.vars {
                // A `Ref` is an import, which still names its target.
                if !matches!(value, Value::Fn(_) | Value::Ref(_)) {
                    self.namespace_values
                        .insert(format!("{}/{}", namespace_str, var.sym.name()));
                }
                // The function, and those declared in bodies inside it: a
                // call can come before the declaration it reaches.
                let mut functions: Vec<(&str, &[FnDef], bool)> = Vec::new();
                if let Value::Fn(fn_defs) = value
                    && var.deep_set.is_none()
                {
                    functions.push((var.sym.name(), fn_defs, Self::is_core_var(var)));
                }
                local_names::for_each_local(value, &mut |name, bound| {
                    if let Value::Fn(fn_defs) = bound {
                        functions.push((name, fn_defs, false));
                    }
                });
                for (func_name, fn_defs, is_core) in functions {
                    let qualified_name = format!("{}/{}", namespace_str, func_name);

                    // Process each arity variant of the function
                    for fn_def in fn_defs {
                        // Extract lazy params and variadic info from the function definition
                        let mut lazy_params: Vec<bool> =
                            fn_def.args.args.iter().map(|a| a.lazy).collect();
                        let is_variadic = fn_def.args.variadic;

                        // For `fn match` with Result patterns, mark the first param as lazy
                        // so Result.Err values survive auto-unwrapping at call time.
                        if let Value::Flow(flow) = &fn_def.body {
                            let is_match_flow = matches!(
                                flow.flow_type,
                                crate::lang::ast::FlowType::Match
                                    | crate::lang::ast::FlowType::MatchShort
                                    | crate::lang::ast::FlowType::MatchAll
                                    | crate::lang::ast::FlowType::MatchAllShort
                            );
                            if is_match_flow && !lazy_params.is_empty() {
                                let has_result_arms = flow.expressions.iter().any(|expr| {
                                    if let Value::MatchArm(arm) = expr {
                                        arm.type_name.as_deref() == Some("Result")
                                            || arm.alternatives.iter().any(|alt| {
                                                alt.type_name.as_deref() == Some("Result")
                                            })
                                    } else {
                                        false
                                    }
                                });
                                if has_result_arms {
                                    lazy_params[0] = true;
                                }
                            }
                        }

                        // An overload with no lazy parameter is recorded under
                        // its arity alone, so a call of that arity doesn't
                        // borrow the laziness of a different overload stored
                        // under the bare name. It never replaces a lazy
                        // overload of the same arity.
                        if !lazy_params.iter().any(|&is_lazy| is_lazy) {
                            self.lazy_params_registry
                                .entry(format!("{}/{}", qualified_name, fn_def.args.args.len()))
                                .or_insert((lazy_params, is_variadic));
                        } else {
                            tracing::trace!(
                                "Compiler: Pre-extracted lazy params for '{}': {:?}, variadic={}",
                                qualified_name,
                                lazy_params,
                                is_variadic
                            );
                            self.lazy_params_registry
                                .insert(qualified_name.clone(), (lazy_params.clone(), is_variadic));

                            // Also store with arity suffix for arity-based lookup
                            let arity_name =
                                format!("{}/{}", qualified_name, fn_def.args.args.len());
                            self.lazy_params_registry
                                .insert(arity_name, (lazy_params, is_variadic));

                            // For core functions, record the unqualified -> qualified mapping
                            // so get_function_lazy_params can resolve unqualified names
                            if is_core {
                                self.core_lazy_function_names
                                    .insert(func_name.to_string(), qualified_name.clone());
                                tracing::trace!(
                                    "Compiler: Mapped core lazy function '{}' -> '{}'",
                                    func_name,
                                    qualified_name
                                );
                            }
                        }
                    }
                }
            }
        }
        tracing::debug!(
            "Compiler: Extracted lazy params for {} functions",
            self.lazy_params_registry.len()
        );
    }

    /// Extract all known function names from the program before bytecode compilation.
    /// This allows the compiler to distinguish between function references (which should
    /// create FunctionAlias structures) and type/variable references at compile time,
    /// regardless of compilation order.
    ///
    /// This extracts:
    /// - Built-in (hotlib) functions like `::hot::coll/map`
    /// - User-defined functions using `fn`
    /// - Type constructor functions using `type fn` like `::hot::type/Str`
    /// - Enum variant constructors like `::hot::type/Result.Ok`
    fn extract_known_functions(&mut self, program: &Program) {
        // First, add all built-in (hotlib) functions
        let hotlib_map = crate::lang::hot::get_hotlib_map();
        for func_name in hotlib_map.keys() {
            self.known_functions.insert(func_name.clone());
        }

        let mut user_fn_count = 0;
        let mut type_constructor_count = 0;
        let mut variant_count = 0;

        // Then scan all namespaces for user-defined functions and type constructors
        for (ns_path, namespace) in &program.namespaces {
            let namespace_str = ns_path.to_string();

            for (var, value) in &namespace.scope.vars {
                // `cfg.f fn (…)` writes into `cfg`, which stays a value.
                if var.deep_set.is_some() {
                    continue;
                }
                match value {
                    // Regular function definitions using `fn`
                    Value::Fn(fn_defs) => {
                        let func_name = var.sym.name();
                        let qualified_name = format!("{}/{}", namespace_str, func_name);

                        // Add the qualified function name
                        self.known_functions.insert(qualified_name.clone());
                        user_fn_count += 1;

                        // hot-std's own core functions are what the bare
                        // name reaches everywhere already, on the direct
                        // paths the runtime has for them.
                        let std_core = Self::is_core_var(var)
                            && crate::lang::runtime::native_core::is_hot_std_namespace(
                                &namespace_str,
                            );
                        if !std_core && self.core_variables.contains(func_name) {
                            self.core_named_functions.insert(qualified_name.clone());
                        }

                        // Also add arity-specific variants for each overload
                        for fn_def in fn_defs {
                            let arity_name =
                                format!("{}/{}", qualified_name, fn_def.args.args.len());
                            self.known_functions.insert(arity_name);
                        }
                    }

                    // Type definitions - may contain constructor functions, enum variants,
                    // or just fields (record types with implicit default constructors)
                    Value::TypeDef(type_def) => {
                        let type_name = var.sym.name();
                        let qualified_type_name = format!("{}/{}", namespace_str, type_name);

                        // Type constructor functions (defined with `type fn`)
                        if let Some(constructor_fns) = &type_def.constructor_functions {
                            // The type name itself acts as a function when it has constructors
                            self.known_functions.insert(qualified_type_name.clone());
                            type_constructor_count += 1;

                            // Also add arity-specific variants
                            for fn_def in constructor_fns {
                                let arity_name =
                                    format!("{}/{}", qualified_type_name, fn_def.args.args.len());
                                self.known_functions.insert(arity_name);
                            }
                        } else if type_def.fields.is_some() {
                            // Record types with fields have implicit default constructors
                            // These can be used as functions: map(items, MyRecordType)
                            self.known_functions.insert(qualified_type_name.clone());
                            type_constructor_count += 1;

                            // Default constructor takes 1 argument (the map/value to construct from)
                            let arity_name = format!("{}/1", qualified_type_name);
                            self.known_functions.insert(arity_name);
                        } else if type_def.variants.is_none() {
                            // A type with neither fields nor constructors (a
                            // `where` type, a literal union, a marker) compiles a
                            // default constructor too, so `::ns/Port` from another
                            // namespace is its function, as `Port` is in its own.
                            self.known_functions.insert(qualified_type_name.clone());
                            type_constructor_count += 1;
                            let arity_name = format!("{}/1", qualified_type_name);
                            self.known_functions.insert(arity_name);
                        }

                        // Enum variant constructors (defined with `enum { Ok(Any), Err(Any) }`)
                        if let Some(variants) = &type_def.variants {
                            for variant in variants {
                                // Variant constructors are named like `Type.Variant`
                                let variant_name = match &variant.name {
                                    crate::lang::ast::Sym::String(s) => s.clone(),
                                };
                                let qualified_variant =
                                    format!("{}.{}", qualified_type_name, variant_name);
                                if variant.type_ref.is_none() {
                                    self.unit_variants.insert(qualified_variant.clone());
                                }
                                self.known_functions.insert(qualified_variant);
                                variant_count += 1;
                            }
                        }
                    }

                    _ => {}
                }
            }
        }

        tracing::debug!(
            "Compiler: Extracted {} known function names ({} built-ins, {} user fns, {} type constructors, {} enum variants)",
            self.known_functions.len(),
            hotlib_map.len(),
            user_fn_count,
            type_constructor_count,
            variant_count
        );
    }

    /// Check if a qualified name is a known function (either built-in or user-defined)
    fn is_known_function(&self, qualified_name: &str) -> bool {
        self.known_functions.contains(qualified_name)
    }

    /// Compile a complete Hot program to bytecode.
    ///
    /// This is the canonical compile entry point. It runs the full mandatory
    /// pipeline:
    ///
    /// * Phase 0   — core variable extraction
    /// * Phase 0.5 — placeholder (`%`) lowering into lambdas
    /// * Phase 1   — name resolution
    /// * Phase 2   — type checking
    /// * Phase 3   — bytecode generation
    ///
    /// Takes the program by `&mut Program` because Phase 0.5 rewrites the AST
    /// in place, replacing bare `Value::Placeholder` nodes with proper
    /// lambdas at the appropriate `Fn`-typed parameter slots.
    ///
    /// All production callers should use this. The narrow escape hatch
    /// [`Self::compile_program_unchecked`] is reserved for internal tests
    /// that exercise the bytecode emitter against synthetic AST fragments
    /// which cannot satisfy resolution.
    pub fn compile_program(&mut self, program: &mut Program) -> CompilerResult<()> {
        let result = self.check_and_compile_program(program);
        self.show_written_names(result)
    }

    /// Give each function and type declared in a body a name of its own.
    fn rename_local_declarations(&mut self, program: &mut Program) {
        let core_variables = &self.core_variables;
        self.local_declarations =
            local_names::rename(program, &|name| core_variables.contains(name));
        self.has_nested_declarations = !self.local_declarations.is_empty();
        self.local_function_defs.clear();
        self.local_type_fields.clear();
        self.local_enums.clear();
        // A compilation that failed inside a parallel block left its names.
        self.parallel_bindings.clear();
        for (ns_path, namespace) in &program.namespaces {
            for value in namespace.scope.vars.values() {
                local_names::for_each_local(value, &mut |name, bound| {
                    self.has_nested_declarations = true;
                    match bound {
                        Value::Fn(function_defs) => {
                            self.local_function_defs
                                .insert(format!("{ns_path}/{name}"), function_defs.clone());
                        }
                        Value::TypeDef(type_def) => {
                            if let Some(ctors) = &type_def.constructor_functions {
                                self.local_function_defs
                                    .entry(format!("{ns_path}/{name}"))
                                    .or_default()
                                    .extend(ctors.iter().cloned());
                            }
                            if let Some(variants) = &type_def.variants {
                                self.local_enums.insert(
                                    format!("{ns_path}/{name}"),
                                    variants
                                        .iter()
                                        .filter(|variant| variant.type_ref.is_some())
                                        .map(|variant| variant.name.name().to_string())
                                        .collect(),
                                );
                            }
                            let held = local_types_named(type_def);
                            if !held.is_empty() {
                                self.local_type_fields
                                    .entry(format!("{ns_path}/{name}"))
                                    .or_default()
                                    .extend(held);
                            }
                        }
                        _ => {}
                    }
                });
            }
        }
    }

    /// Show local declarations by the names they are written with in what a
    /// compilation reports.
    fn show_written_names(&mut self, result: CompilerResult<()>) -> CompilerResult<()> {
        if self.local_declarations.is_empty() {
            return result;
        }
        let names = &self.local_declarations;
        let show = |error: &mut crate::lang::errors::CompilerError| {
            error.for_each_text(|text| local_names::display(text, names));
        };
        self.diagnostics.errors.iter_mut().for_each(show);
        self.diagnostics.warnings.iter_mut().for_each(show);
        result.map_err(|mut errors| {
            errors.errors.iter_mut().for_each(show);
            errors.warnings.iter_mut().for_each(show);
            errors
        })
    }

    fn check_and_compile_program(&mut self, program: &mut Program) -> CompilerResult<()> {
        tracing::debug!("Compiler: Starting compilation with validation");

        // Phase 0: Core variable extraction
        tracing::debug!("Compiler: Phase 0 - Core variable extraction");
        {
            let _phase = crate::lang::phase_timing::phase("  core-variables");
            self.extract_core_variables(program)?;
        }

        // Functions and types declared in a body get names of their own, so
        // that every later phase tells them from a namespace's.
        {
            let _phase = crate::lang::phase_timing::phase("  local-names");
            self.rename_local_declarations(program);
        }

        // Phase 0.5: Lower `%` placeholders into lambdas at the nearest
        // enclosing `Fn`-typed parameter slot (using project-wide signatures).
        // This must run before resolution so the resolver sees real lambdas
        // rather than bare `Value::Placeholder` nodes.
        tracing::debug!("Compiler: Phase 0.5 - Placeholder lowering");
        {
            let _phase = crate::lang::phase_timing::phase("  placeholder-lowering");
            crate::lang::compiler::placeholder_lowering::lower_program(
                program,
                self.has_nested_declarations,
            )?;
        }

        // `where` constraints: purity, Bool results, lazy parameters, and
        // literals that provably fail.
        let constraint_warnings = {
            let _phase = crate::lang::phase_timing::phase("  check-constraints");
            self.check_constraints(program)?
        };

        // Phase 1: Variable resolution pass
        tracing::debug!("Compiler: Phase 1 - Variable resolution");
        // Pass both the NamespaceRegistry and CoreVariableRegistry to the resolver
        let _resolve_phase = crate::lang::phase_timing::phase("  resolve");
        let mut resolver =
            Resolver::with_registries(self.program.namespaces.clone(), self.core_variables.clone());
        resolver.set_source_info(self.current_file.clone(), self.get_source_content());
        // Add all source files for comprehensive error reporting
        for (file_path, content) in &self.file_contents {
            resolver.add_source_file(file_path.clone(), content.clone());
        }
        let resolve_result = resolver.resolve_program(program);
        drop(_resolve_phase);
        let mut early_warnings = constraint_warnings;
        early_warnings.extend(resolver.take_warnings());
        if let Err(errors) = resolve_result {
            self.diagnostics = crate::lang::errors::CompilerErrors::new();
            self.diagnostics.warnings = early_warnings;
            return Err(errors);
        }

        // Phase 2: Type checking pass
        tracing::debug!("Compiler: Phase 2 - Type checking");
        let _check_phase = crate::lang::phase_timing::phase("  type-check");
        let mut type_checker = TypeChecker::new();
        type_checker.set_source_info(self.current_file.clone(), self.get_source_content());
        // Add all source files for comprehensive error reporting
        for (file_path, content) in &self.file_contents {
            type_checker.add_source_file(file_path.clone(), content.clone());
        }
        let check_result = type_checker.check_program(program);
        drop(_check_phase);
        // Capture non-fatal warnings (e.g. deprecated-API usage) on both the
        // success and failure paths. Warnings live on the compiler, not in the
        // returned error, so they never count toward compilation failure.
        self.diagnostics = type_checker.take_warnings();
        self.diagnostics.warnings.extend(early_warnings);
        if let Err(mut errors) = check_result {
            errors.warnings.clear();
            return Err(errors);
        }

        // Phase 3: Bytecode compilation
        tracing::debug!("Compiler: Phase 3 - Bytecode compilation");
        let _emit_phase = crate::lang::phase_timing::phase("  emit-bytecode");
        self.compile_program_two_pass_internal(program)
            .map_err(|message| self.emission_error("compilation", message))?;

        // Phase 3.5: Surface var aliases (`alias ::lib/fn`,
        // optionally meta-bearing) in `function_mapping` so the
        // worker's routing table — which uses `function_mapping` as
        // its sole source of truth for "does this build contain this
        // function?" — can find an alias by its own qualified name.
        // Without this, scheduled/event/MCP/webhook artifacts that
        // were registered under the alias's name (because that's
        // where the agentic meta lives) come up empty at routing
        // time and the worker logs "Function ... not found in any
        // deployed build" even though the underlying callable is
        // perfectly compiled.
        drop(_emit_phase);
        let _phase = crate::lang::phase_timing::phase("  alias-mappings");
        self.register_alias_function_mappings(program);

        Ok(())
    }

    /// Validate and type-check `validation_program`, then append bytecode for
    /// only the declarations originating in `extension_program`.
    ///
    /// `validation_program` must contain the base AST plus the extension AST.
    /// This gives resolution, placeholder lowering, and type checking complete
    /// project context while preserving the seeded bytecode as an exact prefix.
    pub fn compile_extension(
        &mut self,
        validation_program: &mut Program,
        extension_program: &Program,
    ) -> CompilerResult<()> {
        let result = self.check_and_compile_extension(validation_program, extension_program);
        self.show_written_names(result)
    }

    fn check_and_compile_extension(
        &mut self,
        validation_program: &mut Program,
        extension_program: &Program,
    ) -> CompilerResult<()> {
        tracing::debug!("Compiler: Starting seeded extension compilation");

        let reads_of_new_names = reads_of_new_names(validation_program, extension_program);

        // Shadow merges append for execution ordering, but the validation AST
        // must expose only the newest ordinary binding. Normalize before any
        // lowering, resolution, or type checking can interpret old and new
        // signatures as overloads.
        crate::lang::engine::discover::normalize_shadow_bindings(
            validation_program,
            extension_program,
        );

        // Keep the seeded core registry, adding any new core declarations from
        // the merged AST before resolution.
        self.extract_core_variables(validation_program)?;

        self.rename_local_declarations(validation_program);
        crate::lang::compiler::placeholder_lowering::lower_program(
            validation_program,
            self.has_nested_declarations,
        )?;
        let constraint_warnings = self.check_constraints(validation_program)?;

        let mut resolver =
            Resolver::with_registries(self.program.namespaces.clone(), self.core_variables.clone());
        resolver.set_source_info(self.current_file.clone(), self.get_source_content());
        for (file_path, content) in &self.file_contents {
            resolver.add_source_file(file_path.clone(), content.clone());
        }
        let resolve_result = resolver.resolve_program(validation_program);
        let mut early_warnings = constraint_warnings;
        early_warnings.extend(resolver.take_warnings());
        if let Err(errors) = resolve_result {
            self.diagnostics = crate::lang::errors::CompilerErrors::new();
            self.diagnostics.warnings = early_warnings;
            return Err(errors);
        }

        let mut type_checker = TypeChecker::new();
        type_checker.set_source_info(self.current_file.clone(), self.get_source_content());
        for (file_path, content) in &self.file_contents {
            type_checker.add_source_file(file_path.clone(), content.clone());
        }
        let check_result = type_checker.check_program(validation_program);
        self.diagnostics = type_checker.take_warnings();
        self.diagnostics.warnings.extend(early_warnings);
        if let Err(mut errors) = check_result {
            // The base has run, and a name it bound keeps that value until
            // the extension binds it again: `x add(x, 1)` reads the old `x`,
            // as does a base statement read here next to the new one.
            errors.errors.retain(|error| match error {
                crate::lang::errors::CompilerError::Constraint {
                    code: "use-before-definition",
                    location: Some(location),
                    ..
                } => reads_of_new_names.iter().any(|read| {
                    read.position == location.position
                        && read.line == location.line
                        && (read.file.is_none()
                            || read.file.as_deref().map(std::path::Path::new)
                                == location.file.as_deref())
                }),
                _ => true,
            });
            if !errors.errors.is_empty() {
                errors.warnings.clear();
                return Err(errors);
            }
        }

        // Select the resolved/lowered copies of extension declarations out of
        // the merged AST. Exact Var identity includes source spans, so this
        // selects a shadowing declaration without re-emitting the base one.
        // Resolution rewrites the names in meta, so match without it.
        let without_meta = |var: &Var| Var {
            meta: None,
            ..var.clone()
        };
        let mut emission_program = Program {
            namespaces: IndexMap::new(),
            current_namespace: extension_program.current_namespace.clone(),
        };
        for (ns_path, extension_namespace) in &extension_program.namespaces {
            let Some(validation_namespace) = validation_program.namespaces.get(ns_path) else {
                continue;
            };
            let mut emission_namespace = extension_namespace.clone();
            emission_namespace.aliases = validation_namespace.aliases.clone();
            emission_namespace.scope.vars.clear();
            let resolved_by_declaration: AHashMap<Var, (&Var, &Value)> = validation_namespace
                .scope
                .vars
                .iter()
                .map(|(var, value)| (without_meta(var), (var, value)))
                .collect();
            for (var, _) in &extension_namespace.scope.vars {
                if let Some((resolved_var, resolved_value)) =
                    resolved_by_declaration.get(&without_meta(var))
                {
                    emission_namespace
                        .scope
                        .vars
                        .insert((*resolved_var).clone(), (*resolved_value).clone());
                }
            }
            if !emission_namespace.scope.vars.is_empty() {
                emission_program
                    .namespaces
                    .insert(ns_path.clone(), emission_namespace);
            }
        }

        // A shadowing declaration replaces the callable surface of the prior
        // binding even though its immutable function bytecode stays in the
        // program. Remove stale overload/laziness indexes before the normal
        // emitter registers the extension's current shape.
        for (ns_path, namespace) in &emission_program.namespaces {
            for (var, _) in &namespace.scope.vars {
                if var.deep_set.is_some() || var.deep_path.is_some() {
                    continue;
                }
                let qualified_name = format!("{}/{}", ns_path, var.sym.name());
                let arity_prefix = format!("{}/", qualified_name);
                let ns_prefix = format!("{}/", ns_path);
                // Its local functions and types go with it.
                let local = |name: &str| {
                    name.strip_prefix(&ns_prefix).is_some_and(|rest| {
                        let name = rest.split('/').next().unwrap_or(rest);
                        local_names::is_declared_in(name, var.sym.name())
                    })
                };
                self.function_mapping.retain(|name, _| {
                    name != &qualified_name && !name.starts_with(&arity_prefix) && !local(name)
                });
                self.lazy_params_registry.retain(|name, _| {
                    name != &qualified_name && !name.starts_with(&arity_prefix) && !local(name)
                });
                self.known_functions.retain(|name| {
                    name != &qualified_name && !name.starts_with(&arity_prefix) && !local(name)
                });
                self.program
                    .direct_locals
                    .retain(|name, _| name != &qualified_name && !local(name));
                self.capturing_local_functions
                    .retain(|name| name != &qualified_name && !local(name));
                self.namespace_values.remove(&qualified_name);
                self.core_lazy_function_names
                    .retain(|_, name| name != &qualified_name);
            }
        }

        // Alias mapping entries mirror their targets. Rebuild every live alias
        // after extension emission so target shadowing, arity changes, and
        // alias retargeting cannot leave stale callable signatures behind.
        self.clear_alias_function_mappings(validation_program);
        self.compile_program_two_pass_internal(&emission_program)
            .map_err(|message| self.emission_error("extension compilation", message))?;
        self.register_alias_function_mappings(validation_program);

        self.stats.function_count = self.function_mapping.len();
        self.stats.constant_count = self.program.constants.len();
        self.stats.instruction_count = self.program.entry_point.len();

        Ok(())
    }

    fn clear_alias_function_mappings(&mut self, program: &crate::lang::ast::Program) {
        use crate::lang::ast::{Ref, Value};

        let alias_prefixes: AHashSet<String> = program
            .namespaces
            .iter()
            .flat_map(|(ns_path, namespace)| {
                namespace.scope.vars.iter().filter_map(move |(var, value)| {
                    if matches!(value, Value::Ref(Ref::Ns(_)) | Value::Ref(Ref::Var(_))) {
                        Some(format!("{}/{}/", ns_path, var.sym.name()))
                    } else {
                        None
                    }
                })
            })
            .collect();

        self.function_mapping.retain(|name, _| {
            !name
                .match_indices('/')
                .any(|(slash, _)| alias_prefixes.contains(&name[..=slash]))
        });
    }

    /// Internal two-pass compilation method
    fn compile_program_two_pass_internal(&mut self, program: &Program) -> Result<(), String> {
        tracing::debug!("Compiler: Starting two-pass compilation");

        // Pass 0: Extract lazy parameter info and known function names from all function definitions
        // This must happen before bytecode compilation so:
        // - Call sites can determine laziness
        // - Alias creation can distinguish functions from types/variables
        tracing::debug!("Compiler: Pass 0 - Extracting lazy parameter info and known functions");
        self.extract_lazy_params(program);
        self.extract_known_functions(program);
        self.collect_constraint_types(program);
        self.collect_plain_payload_variants(program);

        // Pass 0.5: Register namespace imports (type aliases) before type definitions
        // This ensures imports like `FileMeta ::hot::file/FileMeta` are available
        // when resolving field types in type definitions
        tracing::debug!("Compiler: Pass 0.5 - Registering namespace imports");
        for (ns_path, namespace) in &program.namespaces {
            self.current_namespace = ns_path.to_string();
            self.current_aliases = namespace.aliases.clone();

            // Add namespace to registry
            self.program
                .namespaces
                .add_namespace(self.current_namespace.clone());

            // Register namespace imports (references to other namespaces/types)
            for (var, value) in &namespace.scope.vars {
                if let Value::Ref(Ref::Ns(ns_ref)) = value {
                    // Build the full path including function_name if present
                    // e.g., for `FileMeta ::hot::file/FileMeta`:
                    //   ns_ref.ns = "::hot::file", ns_ref.function_name = Some("FileMeta")
                    //   full path = "::hot::file/FileMeta"
                    let resolved_ns_ref = self.resolve_ns_ref_alias(ns_ref);
                    let original_path = if let Some(ref func_name) = resolved_ns_ref.function_name {
                        format!("{}/{}", resolved_ns_ref.ns, func_name)
                    } else {
                        resolved_ns_ref.ns.to_string()
                    };

                    let var_info = crate::lang::bytecode::VariableInfo {
                        name: original_path.clone(),
                        var_type: crate::lang::bytecode::VariableType::Value,
                        metadata: var.meta.as_ref().map(|m| m.val.clone()),
                        function_id: None,
                    };
                    self.program.namespaces.add_variable_with_key(
                        &self.current_namespace,
                        var.sym.name(),
                        var_info,
                    );
                    tracing::trace!(
                        "Compiler: Registered import '{}' -> '{}' in namespace '{}'",
                        var.sym.name(),
                        original_path,
                        self.current_namespace
                    );
                }
            }
        }

        // Seed namespace -> source file mappings from AST metadata so cached
        // units (which skip `add_source_file` on UnitCache hits) retain accurate
        // file paths without reading files back from disk.
        for (ns_path, namespace) in &program.namespaces {
            if let Some(ref source_file) = namespace.source_file {
                self.namespace_to_file
                    .entry(ns_path.to_string())
                    .or_insert_with(|| source_file.clone());
            }
        }

        // Pass 1: Compile only type definitions.
        // Track the high-water mark of scratch registers across top-level
        // entry_point declarations so each independent declaration reuses low
        // scratch registers instead of inflating `entry_register_count`.
        let mut max_entry_register = self.program.entry_register_count;
        tracing::debug!("Compiler: Pass 1 - Compiling type definitions");
        for (ns_path, namespace) in &program.namespaces {
            self.current_namespace = ns_path.to_string();
            // Load namespace aliases for alias resolution during compilation
            self.current_aliases = namespace.aliases.clone();
            tracing::trace!(
                "Compiler: Processing namespace {:?} for type definitions ({} aliases)",
                ns_path,
                self.current_aliases.len()
            );

            // Update current_file from namespace-to-file mapping
            let ns_str = ns_path.to_string();
            if let Some(file_path) = self.namespace_to_file.get(&ns_str) {
                self.current_file = Some(file_path.clone());
                tracing::trace!(
                    "Compiler: Updated current_file to {:?} for namespace {}",
                    file_path,
                    ns_str
                );
            }

            // Only compile type definitions in this pass
            for (var, value) in &namespace.scope.vars {
                if matches!(value, Value::TypeDef(_)) {
                    tracing::trace!(
                        "Compiler: Compiling type definition for '{}'",
                        var.sym.name()
                    );

                    // Set source location from AST node
                    self.set_source_location_from_var(var);

                    self.next_register = 0;
                    self.compile_variable_declaration(var, value)?;
                    max_entry_register = max_entry_register.max(self.next_register);
                }
            }
        }

        // Pass 1.5: Bind the aliases of those types, so no namespace's block
        // has to run before a function can use one.
        tracing::debug!("Compiler: Pass 1.5 - Binding type aliases");
        self.bind_type_aliases(program, &mut max_entry_register)?;

        // Pass 2: Compile everything else (with sub-passes for proper ordering)
        tracing::debug!("Compiler: Pass 2 - Compiling all other declarations");
        tracing::trace!("Total namespaces to compile: {}", program.namespaces.len());

        // Namespaces run after the namespaces whose values they read, and
        // ::hot::main (target file namespace) runs last.
        let mut namespace_order = namespace_order::initialization_order(program);

        // Find ::hot::main namespace and move it to the end if it exists
        if let Some(main_pos) = namespace_order
            .iter()
            .position(|(ns_path, _)| ns_path.to_string() == "::hot::main")
        {
            let main_entry = namespace_order.remove(main_pos);
            namespace_order.push(main_entry);
            tracing::trace!("Compiler: Moved ::hot::main namespace to end of compilation order");
        }
        // Then the run's own namespaces, whose last value is the run's result.
        for run_ns in &self.run_namespaces {
            if let Some(pos) = namespace_order
                .iter()
                .position(|(ns_path, _)| ns_path.to_string() == *run_ns)
            {
                let entry = namespace_order.remove(pos);
                namespace_order.push(entry);
            }
        }

        for (ns_path, namespace) in namespace_order {
            self.current_namespace = ns_path.to_string();
            // Load namespace aliases for alias resolution during compilation
            self.current_aliases = namespace.aliases.clone();
            tracing::trace!(
                "Processing namespace '{}' with {} variables ({} aliases)",
                ns_path,
                namespace.scope.vars.len(),
                self.current_aliases.len()
            );
            tracing::trace!(
                "Compiler: Processing namespace {:?} for non-type declarations",
                ns_path
            );

            // Update current_file from namespace-to-file mapping
            let ns_str = ns_path.to_string();
            if let Some(file_path) = self.namespace_to_file.get(&ns_str) {
                self.current_file = Some(file_path.clone());
                tracing::trace!(
                    "Compiler: Updated current_file to {:?} for namespace {}",
                    file_path,
                    ns_str
                );
            }

            // Compile all variable declarations in source order (preserved by IndexMap)
            // This ensures that variables are available when referenced by later variables
            // TypeDefs are skipped here as they are handled in pass 1
            let mut last_value = None;
            for (var, value) in &namespace.scope.vars {
                if matches!(value, Value::TypeDef(_)) {
                    continue; // TypeDefs already handled in pass 1
                }

                let value_type = match value {
                    Value::FnCall(_) => "FnCall",
                    _ => "Other",
                };
                tracing::trace!(
                    "Compiler: Compiling variable '{}' (type: {})",
                    var.sym.name(),
                    value_type
                );

                // Set source location from AST node
                self.set_source_location_from_var(var);

                // Preserve `last_value` across hidden `where` predicates so
                // `track_last_value` can re-surface the previous declaration's
                // register; all other top-level declarations start from r0.
                self.next_register = if crate::lang::ast::is_where_predicate(var.sym.name()) {
                    last_value.map_or(0, |prev| prev + 1)
                } else {
                    0
                };
                let reg = self.compile_variable_declaration(var, value)?;
                self.track_last_value(var, reg, &mut last_value);
                max_entry_register = max_entry_register.max(self.next_register);
            }
        }

        tracing::debug!("Compiler: Two-pass compilation completed");

        // Set entry_register_count to the peak scratch register count needed by entry_point
        self.program.entry_register_count = max_entry_register;
        self.next_register = max_entry_register;
        tracing::trace!(
            "Compiler: Set entry_register_count to {} (peak entry registers)",
            max_entry_register
        );

        Ok(())
    }

    /// Compile a Hot program to bytecode, **skipping name resolution, type
    /// checking, and box/ctx checks**.
    ///
    /// This is a narrow escape hatch for tests that exercise the bytecode
    /// emitter against synthetic AST fragments which cannot satisfy
    /// resolution (no `hot-std`, missing namespaces, etc.). It still runs
    /// placeholder lowering (Phase 0.5) so that `%` shorthand compiles
    /// correctly.
    ///
    /// **Production code must use [`Self::compile_program`].** Skipping
    /// validation in production silently allows ill-typed code, unresolved
    /// references, and missing-context bugs to reach bytecode generation —
    /// where they manifest as confusing runtime errors instead of clear
    /// compile-time diagnostics.
    pub fn compile_program_unchecked(&mut self, program: &mut Program) -> Result<(), String> {
        let start_time = Instant::now();

        self.rename_local_declarations(program);
        crate::lang::compiler::placeholder_lowering::lower_program(
            program,
            self.has_nested_declarations,
        )
        .map_err(|e| format!("Placeholder lowering failed: {:?}", e))?;

        // Extract lazy parameter info and known functions before bytecode compilation
        self.extract_lazy_params(program);
        self.extract_known_functions(program);
        self.collect_plain_payload_variants(program);

        // Compile each namespace
        let mut max_entry_register = self.program.entry_register_count;
        for (ns_path, namespace) in &program.namespaces {
            self.current_namespace = ns_path.to_unprefixed_string();
            self.compile_namespace(namespace, &mut max_entry_register)?;
        }

        // Surface var aliases in `function_mapping`. Same rationale as
        // in `compile_program` — the worker's routing table looks up
        // alias qualified names directly. We also run it here so
        // direct callers of `compile_program_unchecked` (tests, the
        // additional-code path) see the same behavior.
        self.register_alias_function_mappings(program);

        // Update compilation statistics
        self.stats.compile_time_ms = start_time.elapsed().as_millis() as u64;
        self.stats.function_count = self.function_mapping.len();
        self.stats.constant_count = self.program.constants.len();

        // Set entry_register_count to the peak scratch register count needed by entry_point
        self.program.entry_register_count = max_entry_register;
        self.next_register = max_entry_register;

        Ok(())
    }

    /// Compile additional Hot code (like test invocation) into the existing program
    pub fn compile_additional_code(&mut self, code: &str) -> Result<(), String> {
        // Parse the additional code
        let mut additional_program = crate::lang::parser::parse_hot(code)
            .map_err(|e| format!("Parser error in additional code: {}", e))?;
        self.rename_local_declarations(&mut additional_program);

        // Compile the additional program into the existing bytecode
        let mut max_entry_register = self.program.entry_register_count;
        for (ns_path, namespace) in &additional_program.namespaces {
            self.current_namespace = ns_path.to_unprefixed_string();
            self.compile_namespace(namespace, &mut max_entry_register)?;
        }
        self.program.entry_register_count = max_entry_register;
        self.next_register = max_entry_register;

        Ok(())
    }

    /// Get the compiled program
    pub fn get_program(&self) -> &BytecodeProgram {
        &self.program
    }

    /// Get the compiled program as Arc (for efficient sharing)
    pub fn get_program_arc(&self) -> std::sync::Arc<BytecodeProgram> {
        std::sync::Arc::new(self.program.clone())
    }

    /// Get the core functions registry
    pub fn get_core_functions(&self) -> &IndexMap<String, FunctionId> {
        &self.core_functions
    }

    /// Get the core functions registry as Arc (for efficient sharing)
    pub fn get_core_functions_arc(&self) -> std::sync::Arc<IndexMap<String, FunctionId>> {
        std::sync::Arc::new(self.core_functions.clone())
    }

    /// Get the core variables registry
    pub fn get_core_variables(&self) -> &CoreVariableRegistry {
        &self.core_variables
    }

    /// Seed the core-variable registry before compilation. Used when
    /// compiling a snippet against a precompiled base (cached bytecode /
    /// hot-std artifact): `compile_program` only extracts core variables
    /// from the program it is given, and the snippet does not contain the
    /// base's namespaces.
    pub fn set_core_variables(&mut self, registry: CoreVariableRegistry) {
        self.core_variables = registry;
    }

    /// Get the core variables registry as Arc (for efficient sharing)
    pub fn get_core_variables_arc(&self) -> std::sync::Arc<CoreVariableRegistry> {
        std::sync::Arc::new(self.core_variables.clone())
    }

    /// Get function mapping
    pub fn get_function_mapping(&self) -> &IndexMap<String, FunctionId> {
        &self.function_mapping
    }

    /// Walk the program for var aliases (`alias-name ::ns/target`,
    /// `alias-name local-target`, optionally meta-bearing) and copy
    /// the target's `function_mapping` entries (arity keys + typed
    /// signatures) under the alias's qualified name.
    ///
    /// Why this is needed: the worker's routing path
    /// (`bytecode_has_function`) decides which build contains a
    /// scheduled / event-handler / MCP / webhook function purely by
    /// looking the alias's qualified name up in `function_mapping`.
    /// Aliases compile to a `FunctionAlias` value (not a `Function`),
    /// so without this pass they never appear in the mapping and the
    /// worker reports "Function ... not found in any deployed build"
    /// for any artifact registered through an alias.
    ///
    /// Aliases that don't resolve to a known function (e.g. type
    /// aliases or refs to non-function values) are skipped silently —
    /// they don't belong in `function_mapping`.
    fn register_alias_function_mappings(&mut self, program: &crate::lang::ast::Program) {
        use crate::lang::ast::Value;

        // Each alias and its target, as the prefixes their mapping keys share.
        let mut aliases: Vec<(String, String)> = Vec::new();
        for (ns_path, namespace) in &program.namespaces {
            let ns_str = ns_path.to_string();
            for (var, value) in &namespace.scope.vars {
                if !matches!(value, Value::Ref(_)) || var.deep_set.is_some() {
                    continue;
                }

                // Only a `Value::Fn`/`Value::Lambda` target can be in our
                // mapping.
                let Some(target_qualified) =
                    crate::lang::compiler::artifact_extraction::resolve_alias_target_qualified_name(
                        program, &ns_str, value,
                    )
                else {
                    continue;
                };

                aliases.push((
                    format!("{}/{}/", ns_str, var.sym.name()),
                    format!("{}/", target_qualified),
                ));
            }
        }

        // Every arity / signature entry each target owns, in mapping order.
        // Mapping keys look like:
        //   ::ns/fn/N             (arity-only)
        //   ::ns/fn/N:T1,T2,...   (typed signature)
        // Gathered in one pass: a program has thousands of aliases, and each
        // scanning the mapping for its target is quadratic.
        let mut target_entries: AHashMap<&str, Vec<(&str, FunctionId)>> = aliases
            .iter()
            .map(|(_, target_prefix)| (target_prefix.as_str(), Vec::new()))
            .collect();
        for (key, fn_id) in &self.function_mapping {
            for (slash, _) in key.match_indices('/') {
                let (prefix, suffix) = key.split_at(slash + 1);
                if let Some(entries) = target_entries.get_mut(prefix) {
                    entries.push((suffix, *fn_id));
                }
            }
        }

        // Splice the alias prefix in place of the target's so routing can
        // match either name. Collected first: the entries borrow the mapping.
        let mut new_entries: Vec<(String, FunctionId)> = Vec::new();
        for (alias_prefix, target_prefix) in &aliases {
            for (suffix, fn_id) in &target_entries[target_prefix.as_str()] {
                let new_key = format!("{}{}", alias_prefix, suffix);
                if !self.function_mapping.contains_key(&new_key) {
                    new_entries.push((new_key, *fn_id));
                }
            }
        }

        for (key, fn_id) in new_entries {
            tracing::trace!("Compiler: Registering alias mapping '{}'", key);
            self.function_mapping.insert(key, fn_id);
        }
    }

    /// Get function mapping as Arc (for efficient sharing)
    pub fn get_function_mapping_arc(&self) -> std::sync::Arc<IndexMap<String, FunctionId>> {
        std::sync::Arc::new(self.function_mapping.clone())
    }

    /// Hand the compiled program and its registries to a VM, consuming the
    /// compiler. The `get_*_arc` accessors each copy what they return (the
    /// program carries every source file's text); a caller that is done
    /// compiling moves them instead.
    pub fn into_runtime_parts(self) -> RuntimeParts {
        RuntimeParts {
            program: std::sync::Arc::new(self.program),
            function_mapping: std::sync::Arc::new(self.function_mapping),
            core_functions: std::sync::Arc::new(self.core_functions),
            type_implementations: std::sync::Arc::new(self.type_implementations),
            core_variables: std::sync::Arc::new(self.core_variables),
        }
    }

    /// The program was compiled without the hot-std functions of these names
    /// (see [`reach`]).
    pub(crate) fn set_left_out(&mut self, names: AHashSet<String>) {
        self.program.left_out = names;
    }

    /// Move compiled bytecode and lookup tables out of the compiler without
    /// cloning them.
    pub fn into_compiled_parts(self) -> CompiledParts {
        CompiledParts {
            program: self.program,
            function_mapping: self.function_mapping,
            core_functions: self.core_functions,
            type_implementations: self.type_implementations,
        }
    }

    /// Get type implementations as Arc (for efficient sharing)
    pub fn get_type_implementations_arc(
        &self,
    ) -> std::sync::Arc<IndexMap<(String, String), String>> {
        std::sync::Arc::new(self.type_implementations.clone())
    }

    /// Get compilation statistics
    pub fn get_stats(&self) -> &CompilationStats {
        &self.stats
    }

    /// Get type implementations
    pub fn get_type_implementations(&self) -> &IndexMap<(String, String), String> {
        &self.type_implementations
    }

    /// Compile a namespace
    fn compile_namespace(
        &mut self,
        namespace: &Namespace,
        max_entry_register: &mut RegisterId,
    ) -> Result<(), String> {
        // Set the current namespace's aliases for resolution during compilation
        self.current_aliases = namespace.aliases.clone();
        tracing::trace!(
            "Compiler: Compiling namespace {} with {} aliases",
            namespace.path,
            self.current_aliases.len()
        );

        // Compile each variable in the namespace
        let mut last_value = None;
        for (var, value) in &namespace.scope.vars {
            self.next_register = if crate::lang::ast::is_where_predicate(var.sym.name()) {
                last_value.map_or(0, |prev| prev + 1)
            } else {
                0
            };
            let reg = self.compile_variable_declaration(var, value)?;
            self.track_last_value(var, reg, &mut last_value);
            *max_entry_register = (*max_entry_register).max(self.next_register);
        }
        Ok(())
    }

    /// A hidden `where` predicate only defines a function, so it must not
    /// become the namespace's last value: a file's or REPL input's result.
    /// After one, the previous declaration's value is made the last again.
    /// The predicates stay in source order, where the names they call resolve.
    fn track_last_value(
        &mut self,
        var: &Var,
        reg: RegisterId,
        last_value: &mut Option<RegisterId>,
    ) {
        if !crate::lang::ast::is_where_predicate(var.sym.name()) {
            *last_value = Some(reg);
        } else if let Some(previous) = *last_value {
            self.emit_instruction(Instruction::Move {
                dest: previous,
                src: previous,
            });
        }
    }

    /// Run the static `where` constraint checks. Errors fail compilation;
    /// warnings are returned for the diagnostics.
    fn check_constraints(
        &self,
        program: &Program,
    ) -> CompilerResult<Vec<crate::lang::errors::CompilerError>> {
        let found = constraint_checks::check_constraints(program, &self.core_variables);
        if found.errors.is_empty() {
            return Ok(found.warnings);
        }
        let mut errors = CompilerErrors::new();
        for error in found.errors {
            errors.add(error);
        }
        Err(errors)
    }

    /// Compile a variable declaration
    fn compile_variable_declaration(
        &mut self,
        var: &Var,
        value: &Value,
    ) -> Result<RegisterId, String> {
        if self.emitting_function_body {
            return self.compile_variable_declaration_inner(var, value);
        }
        // A top-level binding's value may hold a block that binds names of
        // its own (`r { inc (s) {...} inc("a") }`). A call by such a name
        // reaches that local at runtime, as in a function body, so it is
        // recorded as shadowing while the binding compiles (see
        // `local_names`), and forgotten after it: the block's scope ends
        // with it.
        let local_names_len = self.local_names.len();
        let enclosing_bindings_len = self.enclosing_bindings.len();
        let saved = std::mem::replace(&mut self.compiling_top_level_value, true);
        let result = self.compile_variable_declaration_inner(var, value);
        self.compiling_top_level_value = saved;
        self.local_names.truncate(local_names_len);
        self.enclosing_bindings.truncate(enclosing_bindings_len);
        result
    }

    fn compile_variable_declaration_inner(
        &mut self,
        var: &Var,
        value: &Value,
    ) -> Result<RegisterId, String> {
        tracing::trace!(
            "Compiler: Compiling variable '{}' in namespace '{}' with value type: {:?}",
            var.sym.name(),
            self.current_namespace,
            std::mem::discriminant(value)
        );

        // Special handling for ns declarations
        if var.sym.name() == "ns" {
            return self.handle_ns_declaration(value);
        }

        // `cfg.port value` writes into `cfg`, whatever kind of value it is:
        // no name is bound, so a function or type isn't registered as `cfg`.
        if let Some(path) = &var.deep_set {
            let reg = self.compile_value(value)?;
            let name = var.sym.name();
            let bound = self
                .program
                .namespaces
                .namespaces
                .get(&self.current_namespace)
                .is_some_and(|namespace| namespace.variables.contains_key(name));
            if !bound {
                // The write creates the Map when nothing else binds it.
                let var_info = crate::lang::bytecode::VariableInfo {
                    name: name.to_string(),
                    var_type: crate::lang::bytecode::VariableType::Value,
                    metadata: var.meta.as_ref().map(|m| m.val.clone()),
                    function_id: None,
                };
                self.program
                    .namespaces
                    .add_variable(&self.current_namespace, var_info);
            }
            self.compile_deep_set_assignment(name, path, reg)?;
            return Ok(reg);
        }

        // A typed binding whose type carries `where` constraints: check the
        // value before binding it.
        if !matches!(
            value,
            Value::Fn(_) | Value::TypeDef(_) | Value::TypeImplementation(_) | Value::Lambda(_)
        ) && let Some(annotation) = var.type_annotation.as_deref()
            && let Some(spec) = self.constraint_spec_for_annotation(annotation)
        {
            let reg = self.compile_value(value)?;
            let var_info = crate::lang::bytecode::VariableInfo {
                name: var.sym.name().to_string(),
                var_type: if Self::is_core_var(var) {
                    crate::lang::bytecode::VariableType::CoreFunction
                } else {
                    crate::lang::bytecode::VariableType::Value
                },
                metadata: var.meta.as_ref().map(|m| m.val.clone()),
                function_id: None,
            };
            self.program
                .namespaces
                .add_variable(&self.current_namespace, var_info);
            let declared_type = self.display_annotation(annotation);
            let boundary = constraint_specs::Boundary {
                binding: Some(var.sym.name()),
                declared_type: Some(&declared_type),
                ..constraint_specs::Boundary::new("binding")
            };
            let checked = self.emit_constraint_check(reg, spec, &boundary, false);
            self.store_variable(var.sym.name(), checked);
            return Ok(checked);
        }

        match value {
            Value::Val(val, _metadata) => {
                // Compile literal value
                let reg = self.allocate_register();
                self.compile_literal_value(val, reg)?;

                // Add variable to namespace registry (for core variable support)
                let var_type = if Self::is_core_var(var) {
                    crate::lang::bytecode::VariableType::CoreFunction
                } else {
                    crate::lang::bytecode::VariableType::Value
                };

                let var_info = crate::lang::bytecode::VariableInfo {
                    name: var.sym.name().to_string(),
                    var_type,
                    metadata: var.meta.as_ref().map(|m| m.val.clone()),
                    function_id: None,
                };
                self.program
                    .namespaces
                    .add_variable(&self.current_namespace, var_info);

                self.store_variable(var.sym.name(), reg);
                Ok(reg)
            }
            Value::Fn(function_defs) => {
                // Compile function definitions
                let function_name = format!("{}/{}", self.current_namespace, var.sym.name());

                tracing::trace!(
                    "Compiler: Compiling function '{}' in namespace '{}'",
                    var.sym.name(),
                    self.current_namespace
                );

                // Add function to namespace registry
                let var_info = crate::lang::bytecode::VariableInfo {
                    name: var.sym.name().to_string(),
                    var_type: crate::lang::bytecode::VariableType::Function,
                    metadata: var.meta.as_ref().map(|m| m.val.clone()),
                    function_id: None, // Will be set later when we have the actual function ID
                };
                self.program
                    .namespaces
                    .add_variable(&self.current_namespace, var_info);

                // Check if this is a core function by examining metadata
                let is_core_function = Self::is_core_var(var);
                if is_core_function {
                    tracing::trace!("Compiler: Detected core function: '{}'", function_name);
                    // Register both qualified and unqualified names for core functions
                    self.core_functions.insert(var.sym.name().to_string(), 0); // Will be updated with actual ID
                    self.core_functions.insert(function_name.clone(), 0); // Will be updated with actual ID
                }

                // We'll get the actual function ID from add_function, but we need to compile
                // all function definitions first to get the correct function info
                let mut actual_function_id = None;

                // Convert Var.src to SourceLocation for function info
                let source = var
                    .src
                    .as_ref()
                    .map(|s| crate::lang::bytecode::SourceLocation {
                        file: s.file.clone(),
                        line: s.line,
                        column: s.column,
                        position: s.position,
                        length: s.length,
                    });

                // Two-pass compilation for multi-arity functions:
                // Pass 1: Pre-register ALL arities in function_mapping so that
                //         any arity can call any sibling arity during body compilation.
                // Pass 2: Compile ALL function bodies.

                // An untyped (all-`Any`) overload's signature key is the arity
                // key itself, so a typed overload of the same arity must not
                // take that key over: the untyped overload is the fallback for
                // arguments that no typed overload declares.
                let untyped_arities: Vec<usize> = function_defs
                    .iter()
                    .filter(|fn_def| {
                        self.create_function_signature(&function_name, fn_def)
                            == format!("{}/{}", function_name, fn_def.args.args.len())
                    })
                    .map(|fn_def| fn_def.args.args.len())
                    .collect();

                // Pass 1: Pre-register all arities with placeholder IDs
                let mut arity_registrations: Vec<(String, String, FunctionId, bool)> = Vec::new();
                for fn_def in function_defs.iter() {
                    let arity = fn_def.args.args.len();
                    let arity_key = format!("{}/{}", function_name, arity);
                    let signature = self.create_function_signature(&function_name, fn_def);
                    let owns_arity_key =
                        signature == arity_key || !untyped_arities.contains(&arity);

                    // Reserve a slot in program.functions with a placeholder FunctionInfo.
                    // This ensures the ID is stable even if sibling body compilation
                    // adds nested functions (lambdas) that consume intermediate IDs.
                    let reserved_id =
                        self.reserve_function_slot(&function_name, fn_def, source.clone());

                    if owns_arity_key {
                        self.function_mapping.insert(arity_key.clone(), reserved_id);
                    }
                    self.function_mapping.insert(signature.clone(), reserved_id);

                    tracing::trace!(
                        "Compiler: Pass 1 - Pre-registered arity {} of '{}' with reserved ID {} (signature: {})",
                        arity,
                        function_name,
                        reserved_id,
                        signature
                    );

                    arity_registrations.push((arity_key, signature, reserved_id, owns_arity_key));
                }

                // Pass 2: Compile all function bodies using pre-reserved IDs
                for (i, fn_def) in function_defs.iter().enumerate() {
                    let (ref arity_key, ref signature, reserved_id, owns_arity_key) =
                        arity_registrations[i];

                    let function_id = self.compile_function_definition_with_reserved_id(
                        &function_name,
                        fn_def,
                        source.clone(),
                        reserved_id,
                    )?;

                    if actual_function_id.is_none() {
                        actual_function_id = Some(function_id);
                    }

                    // Update function mapping if the actual ID differs from reserved
                    // (should not happen with pre-reserved IDs, but safety check)
                    if function_id != reserved_id {
                        self.function_mapping.insert(signature.clone(), function_id);
                        if owns_arity_key {
                            self.function_mapping.insert(arity_key.clone(), function_id);
                        }
                    }

                    // If this is a core function, also register it in core_functions
                    if is_core_function {
                        self.core_functions
                            .insert(function_name.clone(), function_id);
                        // Also register unqualified name for auto-import
                        self.core_functions
                            .insert(var.sym.name().to_string(), function_id);
                        tracing::trace!(
                            "Compiler: Registered core function '{}' (unqualified: '{}') with ID {} (signature: {})",
                            function_name,
                            var.sym.name(),
                            function_id,
                            signature
                        );
                    }

                    tracing::trace!(
                        "Compiler: Pass 2 - Compiled function '{}' with signature '{}' (ID: {})",
                        function_name,
                        signature,
                        function_id
                    );
                }

                let _function_id = actual_function_id.unwrap_or(0);

                // Return a register containing the function reference
                let reg = self.allocate_register();
                let fn_name_id = self.program.add_string_ref(function_name.clone());
                self.emit_instruction(Instruction::LoadFunctionRef {
                    dest: reg,
                    function_name: fn_name_id,
                });

                // Store the function variable
                tracing::trace!(
                    "Compiler: About to store function variable '{}'",
                    var.sym.name()
                );
                if crate::lang::ast::is_where_predicate(var.sym.name()) {
                    // A hidden `where` predicate is stored without a variable
                    // event: it isn't a declaration the user wrote.
                    let namespace = self
                        .program
                        .add_constant(Constant::Val(Val::from(self.current_namespace.clone())));
                    let name = self
                        .program
                        .add_constant(Constant::Val(Val::from(var.sym.name().to_string())));
                    self.emit_instruction(Instruction::StoreGlobal {
                        namespace,
                        var_name: name,
                        value: reg,
                    });
                } else {
                    self.store_definition(var.sym.name(), reg);
                }
                Ok(reg)
            }
            Value::FnCall(fn_call) => {
                // Compile function call and store result in variable
                tracing::trace!(
                    "Compiler: Compiling function call for variable '{}'",
                    var.sym.name()
                );
                let result_reg = self.compile_function_call(fn_call)?;

                self.store_variable(var.sym.name(), result_reg);
                Ok(result_reg)
            }
            Value::Lambda(lambda) => {
                // Compile lambda and store result in variable
                tracing::trace!(
                    "Compiler: Compiling lambda for variable '{}'",
                    var.sym.name()
                );
                let lambda_reg = self.compile_lambda(lambda)?;

                // Store the lambda in the variable
                tracing::trace!(
                    "Compiler: About to store variable '{}' (lambda)",
                    var.sym.name()
                );
                self.store_variable(var.sym.name(), lambda_reg);
                Ok(lambda_reg)
            }
            Value::TypeDef(type_def) => {
                // Compile type definition as a callable constructor function
                tracing::trace!(
                    "Compiler: Compiling type definition for '{}'",
                    var.sym.name()
                );

                // Check if this is a core type with constructor functions
                let is_core_type = Self::is_core_var(var);
                tracing::trace!(
                    "Compiler: Processing type definition '{}' in namespace '{}', is_core_type: {}, has_constructor_functions: {}, metadata: {:?}",
                    var.sym.name(),
                    self.current_namespace,
                    is_core_type,
                    type_def.constructor_functions.is_some(),
                    var.meta.as_ref().map(|m| &m.val)
                );

                // Pre-register core types (but not variant unions, which use TypeRef instead of functions)
                if is_core_type && type_def.variants.is_none() {
                    let base_function_name =
                        format!("{}/{}", self.current_namespace, var.sym.name());
                    tracing::trace!(
                        "Compiler: Detected core type: '{}' (has explicit constructors: {})",
                        base_function_name,
                        type_def.constructor_functions.is_some()
                    );

                    // Register both qualified and unqualified names for ALL core type constructors
                    // This includes both types with explicit constructor functions AND types with just fields (default constructors)
                    // Use base names (without __compiled suffix) for core function lookups
                    // Will be updated with actual function ID after compilation
                    self.core_functions.insert(var.sym.name().to_string(), 0);
                    self.core_functions.insert(base_function_name.clone(), 0);
                    tracing::trace!(
                        "Compiler: Pre-registered core type constructor '{}' and '{}' in core_functions",
                        var.sym.name(),
                        base_function_name
                    );
                }

                // Create a constructor function for the type
                let type_constructor_reg =
                    self.compile_type_constructor(var.sym.name(), type_def, is_core_type)?;

                // If this was a core type, update the core_functions registry with actual IDs
                // This applies to both explicit constructor functions AND default constructors for types with fields
                // NOTE: Variant union types don't create a single constructor function, so skip this for them
                if is_core_type && type_def.variants.is_none() {
                    let base_function_name =
                        format!("{}/{}", self.current_namespace, var.sym.name());
                    let compiled_function_name = format!("{}__compiled", base_function_name);

                    tracing::trace!(
                        "Compiler: Looking for compiled function '{}' in function_mapping",
                        compiled_function_name
                    );

                    // Find the function ID that was created for this type constructor: under the
                    // __compiled suffix for a type with a hotlib function, else under its own name
                    if let Some(&function_id) = self
                        .function_mapping
                        .get(&compiled_function_name)
                        .or_else(|| self.function_mapping.get(&base_function_name))
                    {
                        // Register using base names (without suffix) so resolve() can find them
                        // BUT store the compiled function name as the VALUE so VM can find the actual function
                        self.core_functions
                            .insert(base_function_name.clone(), function_id);
                        self.core_functions
                            .insert(var.sym.name().to_string(), function_id);
                        tracing::trace!(
                            "Compiler: Successfully registered core type constructor '{}' (unqualified: '{}') with compiled ID {} from '{}'",
                            base_function_name,
                            var.sym.name(),
                            function_id,
                            compiled_function_name
                        );
                    } else {
                        tracing::error!(
                            "Compiler: Failed to find compiled function '{}' in function_mapping for core type '{}'",
                            compiled_function_name,
                            var.sym.name()
                        );
                    }
                }

                // Store the constructor function in the variable
                // For variant unions, use store_variable_global to ensure they're stored
                // in the correct namespace, since they're looked up during test execution
                // when the VM's current_namespace may differ from the defining namespace
                if type_def.variants.is_some() {
                    self.store_variable_global(
                        &self.current_namespace.clone(),
                        var.sym.name(),
                        type_constructor_reg,
                    );
                } else {
                    self.store_definition(var.sym.name(), type_constructor_reg);

                    // Also add to the namespace registry for compile-time type resolution
                    // (store_variable_global does this automatically, but store_variable doesn't)
                    let full_name = format!("{}/{}", self.current_namespace, var.sym.name());
                    let var_info = crate::lang::bytecode::VariableInfo {
                        name: full_name.clone(),
                        var_type: crate::lang::bytecode::VariableType::TypeConstructor,
                        metadata: var.meta.as_ref().map(|m| m.val.clone()),
                        function_id: None,
                    };
                    self.program
                        .namespaces
                        .add_variable(&self.current_namespace, var_info);
                }
                Ok(type_constructor_reg)
            }
            Value::MultipleValues(values) => {
                // Handle multiple values in variable declaration context
                // This shouldn't normally happen in variable declarations, but handle it gracefully
                if !values.is_empty() {
                    let value_reg = self.compile_value(&values[values.len() - 1])?;
                    tracing::trace!(
                        "Compiler: About to store variable '{}' (MultipleValues)",
                        var.sym.name()
                    );
                    self.store_variable(var.sym.name(), value_reg);
                    Ok(value_reg)
                } else {
                    let reg = self.allocate_register();
                    let constant_id = self.program.add_constant(Constant::Val(Val::Null));
                    self.emit_instruction(Instruction::LoadConst {
                        dest: reg,
                        constant: constant_id,
                    });
                    self.store_variable(var.sym.name(), reg);
                    Ok(reg)
                }
            }
            Value::TypeImplementation(type_impl) => {
                // Compile type implementation but DO NOT store under the variable name.
                // Only register the impl function and keep the original type binding intact.
                let _ = self.compile_type_implementation(type_impl)?;
                // Return a null register (no binding change)
                let reg = self.allocate_register();
                let null_c = self.program.add_constant(Constant::Val(Val::Null));
                self.emit_instruction(Instruction::LoadConst {
                    dest: reg,
                    constant: null_c,
                });
                Ok(reg)
            }
            Value::Ref(hot_ref) => {
                // Check if this is a function alias (reference to a namespace function)
                // A function alias is like: my_fn ::some::namespace/function
                // But NOT a type/variable reference like: Media ::hot::media/Media
                if let Ref::Ns(ns_ref) = hot_ref
                    && let Some(func_name) = &ns_ref.function_name
                {
                    // Resolve namespace aliases first
                    let resolved_ns_ref = self.resolve_ns_ref_alias(ns_ref);
                    let target_qualified = format!("{}/{}", resolved_ns_ref.ns, func_name);

                    // Use the pre-extracted known_functions registry to determine if this
                    // is a function reference. This is populated during Pass 0 and includes
                    // both built-in (hotlib) functions and user-defined functions from all
                    // namespaces, so it's independent of compilation order. A unit variant
                    // (`Nothing ::ns/Shape.Dot`) binds its value instead.
                    if self.is_known_function(&target_qualified)
                        && !self.unit_variants.contains(&target_qualified)
                    {
                        // This is a function alias - create the FunctionAlias structure
                        tracing::trace!(
                            "Compiler: Creating function alias '{}' -> '{}'",
                            var.sym.name(),
                            target_qualified
                        );

                        // Register the alias in the symbol table for lazy parameter detection
                        let alias_key = format!("{}/{}", self.current_namespace, var.sym.name());
                        self.symbol_table
                            .insert(alias_key, target_qualified.clone());

                        // Store the target function name as a string variable
                        // This allows the alias to follow proper lexical scoping rules
                        let target_reg = self.allocate_register();
                        let target_constant = self
                            .program
                            .add_constant(Constant::Val(Val::from(target_qualified.clone())));
                        self.emit_instruction(Instruction::LoadConst {
                            dest: target_reg,
                            constant: target_constant,
                        });

                        // Store as a variable with special metadata to indicate it's a function alias
                        let alias_value_reg = self.load_function_alias(&target_qualified);

                        // Also add to namespace registry for type resolution in match expressions
                        // This allows patterns like `MyOk` to resolve to `::hot::type/Result.Ok`
                        let var_info = crate::lang::bytecode::VariableInfo {
                            name: target_qualified, // Store the target path for type resolution
                            var_type: crate::lang::bytecode::VariableType::Value,
                            metadata: var.meta.as_ref().map(|m| m.val.clone()),
                            function_id: None,
                        };
                        self.program.namespaces.add_variable_with_key(
                            &self.current_namespace,
                            var.sym.name(),
                            var_info,
                        );

                        self.store_variable(var.sym.name(), alias_value_reg);
                        return Ok(alias_value_reg);
                    }
                    // If not a known function, fall through to compile as type/variable reference
                }

                // Handle reference in variable declaration context (e.g., namespace references, variable references)
                tracing::trace!(
                    "Compiler: Compiling reference for variable '{}'",
                    var.sym.name()
                );
                let ref_reg = self.compile_reference(hot_ref)?;

                // Get the original path for namespace references (for type resolution in match expressions)
                // This allows imports like `Media ::hot::media/Media` to be resolved correctly
                let original_path = match hot_ref {
                    Ref::Ns(ns_ref) => {
                        let resolved_ns_ref = self.resolve_ns_ref_alias(ns_ref);
                        if let Some(func_name) = &resolved_ns_ref.function_name {
                            format!("{}/{}", resolved_ns_ref.ns, func_name)
                        } else {
                            resolved_ns_ref.ns.to_string()
                        }
                    }
                    _ => var.sym.name().to_string(),
                };

                // Add variable to namespace registry for type resolution
                // The short name (var.sym.name()) is the lookup key
                // The full path (original_path) is stored in var_info.name for type resolution
                let var_info = crate::lang::bytecode::VariableInfo {
                    name: original_path, // Store the full path for type resolution
                    var_type: crate::lang::bytecode::VariableType::Value,
                    metadata: var.meta.as_ref().map(|m| m.val.clone()),
                    function_id: None,
                };
                self.program.namespaces.add_variable_with_key(
                    &self.current_namespace,
                    var.sym.name(),
                    var_info,
                );

                self.store_variable(var.sym.name(), ref_reg);
                Ok(ref_reg)
            }
            Value::Flow(flow) => {
                // Handle flow in variable declaration context
                let flow_reg = self.compile_flow(flow)?;
                tracing::trace!(
                    "Compiler: About to store variable '{}' (flow)",
                    var.sym.name()
                );
                self.store_variable(var.sym.name(), flow_reg);
                Ok(flow_reg)
            }
            Value::TemplateLiteral(template) => {
                // Handle template literal in variable declaration context
                let template_reg = self.compile_template_literal(template)?;
                tracing::trace!(
                    "Compiler: About to store variable '{}' (template)",
                    var.sym.name()
                );
                self.store_variable(var.sym.name(), template_reg);
                Ok(template_reg)
            }
            Value::Raw(raw_value) => {
                // Emit BeginErrorCapture, compile inner, then EndErrorCapture
                self.emit_instruction(Instruction::BeginErrorCapture);
                let dest = self.compile_value(raw_value.as_ref())?;
                self.emit_instruction(Instruction::EndErrorCapture);
                // Wrap the compiled result value into {"ok": value}
                let wrap_dest = self.allocate_register();
                self.emit_instruction(Instruction::WrapOk {
                    dest: wrap_dest,
                    src: dest,
                });
                Ok(wrap_dest)
            }
            Value::Do(inner) => {
                // Handle do construct in variable declaration context
                let do_reg = self.compile_value(inner)?;
                tracing::trace!(
                    "Compiler: About to store variable '{}' (do)",
                    var.sym.name()
                );
                self.store_variable(var.sym.name(), do_reg);
                Ok(do_reg)
            }
            Value::Unbound(unbound) => {
                // Unbound reference in variable declaration - this is an error
                Err(format!(
                    "Cannot declare variable '{}' with unbound reference: {}",
                    var.sym.name(),
                    unbound.name
                ))
            }
            Value::Cond(_label, condition, flow) => {
                // Compile the condition, then the flow result (condition register unused)
                let _ = self.compile_value(condition)?;
                let result_reg = self.compile_flow(flow)?;
                Ok(result_reg)
            }
            Value::CondDefault(flow) => {
                let result_reg = self.compile_flow(flow)?;
                Ok(result_reg)
            }
            Value::Match(match_expr) => {
                // Like the Flow arm above: compile AND store, or the binding
                // silently vanishes — top-level `out match x { ... }` bound
                // nothing, and standalone top-level matches lost their
                // auto-named $var result (the run result then fell back to
                // whatever variable preceded them in the namespace).
                let match_reg = self.compile_match_expression(match_expr)?;
                tracing::trace!(
                    "Compiler: About to store variable '{}' (match)",
                    var.sym.name()
                );
                self.store_variable(var.sym.name(), match_reg);
                Ok(match_reg)
            }
            Value::MatchArm(_) => {
                // MatchArm should only appear inside match flow function bodies
                Err(format!(
                    "Cannot declare variable '{}' with standalone match arm",
                    var.sym.name()
                ))
            }
            Value::VariadicExpansion(identifier) => {
                // Variadic expansion in variable declaration - this is an error
                Err(format!(
                    "Cannot declare variable '{}' with variadic expansion: {}",
                    var.sym.name(),
                    identifier
                ))
            }
            Value::Spread(inner) => Err(format!(
                "Cannot declare variable '{}' with a spread: ...{}",
                var.sym.name(),
                inner
            )),
            Value::MapWithSpread {
                base_entries,
                spread_entries,
            } => {
                let reg = self.compile_map_with_spread(base_entries, spread_entries)?;

                let var_info = crate::lang::bytecode::VariableInfo {
                    name: var.sym.name().to_string(),
                    var_type: crate::lang::bytecode::VariableType::Value,
                    metadata: var.meta.as_ref().map(|m| m.val.clone()),
                    function_id: None,
                };
                self.program
                    .namespaces
                    .add_variable(&self.current_namespace, var_info);

                self.store_variable(var.sym.name(), reg);
                Ok(reg)
            }
            Value::Placeholder(_) => {
                Err("Placeholder `%` used outside of a function call argument".to_string())
            }
        }
    }

    /// Create a function signature for overload resolution
    /// Format: "function_name/arity:type1,type2,type3"
    /// Examples:
    /// - "assert-eq/2:Any,Any"
    /// - "assert-eq/3:Any,Any,Str"
    /// - "convert/1:Str" (for convert(value: Str): Int)
    /// - "convert/1:Int" (for convert(value: Int): Str)
    fn create_function_signature(&self, function_name: &str, fn_def: &FnDef) -> String {
        let arity = fn_def.args.args.len();

        // Extract parameter types
        let param_types: Vec<String> = fn_def
            .args
            .args
            .iter()
            .map(|arg| {
                arg.type_annotation
                    .as_deref()
                    .map_or_else(|| "Any".to_string(), |t| self.signature_param_type(t))
            })
            .collect();

        if param_types.iter().all(|t| t == "Any") {
            // If all types are Any, use arity-only signature for simplicity
            format!("{}/{}", function_name, arity)
        } else {
            // Include type information for precise overload resolution
            format!("{}/{}:{}", function_name, arity, param_types.join(","))
        }
    }

    /// A parameter's type as a signature key carries it. Namespace aliases
    /// exist only while compiling, so each `::alias/Type` of a type, union or
    /// nullable is recorded as the type it names, which is how the runtime tells
    /// the parameter's type apart. Generic arguments stay as written.
    fn signature_param_type(&self, written: &str) -> String {
        written
            .split('|')
            .map(|member| {
                let path = member.trim();
                let path = path.strip_suffix('?').unwrap_or(path);
                if path.starts_with("::") && !path.contains(['<', '>', ' ']) {
                    member.replace(path, &self.resolve_type_path(path).0)
                } else {
                    member.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("|")
    }

    /// Compile a function definition and return the actual function ID
    fn compile_function_definition_and_get_id(
        &mut self,
        function_name: &str,
        fn_def: &FnDef,
        source: Option<crate::lang::bytecode::SourceLocation>,
    ) -> Result<FunctionId, String> {
        // Extract parameter names
        let param_names: Vec<String> = fn_def
            .args
            .args
            .iter()
            .map(|arg| arg.var.sym.name().to_string())
            .collect();

        // Extract flow type from function body if it's a flow function (cond, parallel, etc.)
        // Skip serial as it's the default
        let flow_type = match &fn_def.body {
            crate::lang::ast::Value::Flow(flow) => match flow.flow_type {
                crate::lang::ast::FlowType::Serial | crate::lang::ast::FlowType::SerialShort => {
                    None
                }
                crate::lang::ast::FlowType::Parallel
                | crate::lang::ast::FlowType::ParallelShort => {
                    Some(crate::lang::bytecode::FlowType::Parallel)
                }
                crate::lang::ast::FlowType::Cond | crate::lang::ast::FlowType::CondShort => {
                    Some(crate::lang::bytecode::FlowType::Cond)
                }
                crate::lang::ast::FlowType::CondAll | crate::lang::ast::FlowType::CondAllShort => {
                    Some(crate::lang::bytecode::FlowType::CondAll)
                }
                crate::lang::ast::FlowType::Pipe => Some(crate::lang::bytecode::FlowType::Pipe),
                crate::lang::ast::FlowType::Match | crate::lang::ast::FlowType::MatchShort => {
                    Some(crate::lang::bytecode::FlowType::Match)
                }
                crate::lang::ast::FlowType::MatchAll
                | crate::lang::ast::FlowType::MatchAllShort => {
                    Some(crate::lang::bytecode::FlowType::MatchAll)
                }
            },
            _ => None,
        };

        // Build lazy_params from AST flags
        let mut lazy_params: Vec<bool> = fn_def.args.args.iter().map(|a| a.lazy).collect();

        // For `fn match` with Result patterns (Result.Ok / Result.Err),
        // mark the first parameter as lazy so Result.Err values survive
        // auto-unwrapping at call time and can be matched in the flow.
        if matches!(
            flow_type,
            Some(crate::lang::bytecode::FlowType::Match)
                | Some(crate::lang::bytecode::FlowType::MatchAll)
        ) && let crate::lang::ast::Value::Flow(flow) = &fn_def.body
        {
            let has_result_arms = flow.expressions.iter().any(|expr| {
                if let crate::lang::ast::Value::MatchArm(arm) = expr {
                    let atom_is_result = |type_name: &Option<String>| {
                        type_name.as_ref().is_some_and(|type_name| {
                            let (resolved, _) = self.resolve_type_path(type_name);
                            resolved == "::hot::type/Result"
                        })
                    };
                    atom_is_result(&arm.type_name)
                        || arm
                            .alternatives
                            .iter()
                            .any(|alt| atom_is_result(&alt.type_name))
                } else {
                    false
                }
            });

            if has_result_arms && !lazy_params.is_empty() {
                lazy_params[0] = true;
            }
        }
        let keeps_result = lazy_params.first().copied().unwrap_or(false);

        // Create function info with empty instructions (will be filled after compilation)
        let function_info = FunctionInfo {
            name: function_name.to_string(),
            namespace: self.current_namespace.clone(),
            arity: fn_def.args.args.len() as u8,
            is_variadic: fn_def.args.variadic,
            param_names: param_names.clone(),
            param_types: self.declared_param_types(&fn_def.args),
            return_type: 0, // Default return type
            lazy_params,
            flow_type,
            instructions: Vec::new(),
            register_count: 10, // Default register count, will be updated
            moves: Vec::new(),
            source,
        };

        // Add function to program and get the actual function ID
        let actual_function_id = self.program.add_function(function_info.clone());
        if let Some(flags) = result_param_flags(&fn_def.args) {
            self.program.result_params.insert(actual_function_id, flags);
        }

        // Set current function parameters for compilation context
        let saved_params = std::mem::take(&mut self.current_function_params);
        let saved_bindings = self.enclosing_bindings.len();
        self.enclosing_bindings.extend(param_names.iter().cloned());
        self.current_function_params = param_names;
        // Local functions defined in this body stay local to it.
        let saved_local_functions = self.local_function_names.len();
        let saved_local_names = self.local_names.len();
        let local_params = self.non_lazy_param_names(actual_function_id);
        self.local_names.extend(local_params);

        // TCO: Set current function context for tail call detection
        let saved_function_name = self.current_function_name.take();
        let saved_function_id = self.current_function_id.take();
        self.current_function_name = Some(function_name.to_string());
        self.current_function_id = Some(actual_function_id);

        // Compile function body into separate instruction context. A
        // check names a block function as it is written.
        let checks = self.signature_checks(
            local_names::block_function_written(function_name).unwrap_or(function_name),
            &fn_def.args,
            fn_def.return_type.as_deref(),
            fn_def.precondition.as_ref(),
            keeps_result,
        );
        let (function_instructions, register_count) =
            self.compile_checked_function_body(&fn_def.body, checks.as_ref())?;

        // TCO: Restore previous function context
        self.current_function_name = saved_function_name;
        self.current_function_id = saved_function_id;

        // Restore previous function parameters
        self.current_function_params = saved_params;
        self.local_function_names.truncate(saved_local_functions);
        self.enclosing_bindings.truncate(saved_bindings);
        self.local_names.truncate(saved_local_names);

        // Update the function info with the compiled instructions
        let moves = self.plan_function_moves(actual_function_id, &function_instructions);
        if let Some(func_info) = self.program.functions.get_mut(actual_function_id as usize) {
            func_info.register_count = register_count;
            func_info.moves = moves;
            func_info.instructions = function_instructions;
            tracing::trace!(
                "Compiler: Compiled {} instructions for function '{}'",
                func_info.instructions.len(),
                function_name
            );
        }

        Ok(actual_function_id)
    }

    /// Compile a function definition into a pre-reserved slot in program.functions.
    /// Used by the two-pass multi-arity compilation: pass 1 reserves slots for all
    /// arities (so sibling arities are visible during compilation), and pass 2 calls
    /// this method to compile each body and update the reserved slot in-place.
    fn compile_function_definition_with_reserved_id(
        &mut self,
        function_name: &str,
        fn_def: &FnDef,
        source: Option<crate::lang::bytecode::SourceLocation>,
        reserved_id: FunctionId,
    ) -> Result<FunctionId, String> {
        // Extract parameter names
        let param_names: Vec<String> = fn_def
            .args
            .args
            .iter()
            .map(|arg| arg.var.sym.name().to_string())
            .collect();

        // Extract flow type from function body if it's a flow function (cond, parallel, etc.)
        let flow_type = match &fn_def.body {
            crate::lang::ast::Value::Flow(flow) => match flow.flow_type {
                crate::lang::ast::FlowType::Serial | crate::lang::ast::FlowType::SerialShort => {
                    None
                }
                crate::lang::ast::FlowType::Parallel
                | crate::lang::ast::FlowType::ParallelShort => {
                    Some(crate::lang::bytecode::FlowType::Parallel)
                }
                crate::lang::ast::FlowType::Cond | crate::lang::ast::FlowType::CondShort => {
                    Some(crate::lang::bytecode::FlowType::Cond)
                }
                crate::lang::ast::FlowType::CondAll | crate::lang::ast::FlowType::CondAllShort => {
                    Some(crate::lang::bytecode::FlowType::CondAll)
                }
                crate::lang::ast::FlowType::Pipe => Some(crate::lang::bytecode::FlowType::Pipe),
                crate::lang::ast::FlowType::Match | crate::lang::ast::FlowType::MatchShort => {
                    Some(crate::lang::bytecode::FlowType::Match)
                }
                crate::lang::ast::FlowType::MatchAll
                | crate::lang::ast::FlowType::MatchAllShort => {
                    Some(crate::lang::bytecode::FlowType::MatchAll)
                }
            },
            _ => None,
        };

        // Build lazy_params from AST flags
        let mut lazy_params: Vec<bool> = fn_def.args.args.iter().map(|a| a.lazy).collect();

        // For `fn match` with Result patterns (Result.Ok / Result.Err),
        // mark the first parameter as lazy so Result.Err values survive
        // auto-unwrapping at call time and can be matched in the flow.
        if matches!(
            flow_type,
            Some(crate::lang::bytecode::FlowType::Match)
                | Some(crate::lang::bytecode::FlowType::MatchAll)
        ) && let crate::lang::ast::Value::Flow(flow) = &fn_def.body
        {
            let has_result_arms = flow.expressions.iter().any(|expr| {
                if let crate::lang::ast::Value::MatchArm(arm) = expr {
                    let atom_is_result = |type_name: &Option<String>| {
                        type_name.as_ref().is_some_and(|type_name| {
                            let (resolved, _) = self.resolve_type_path(type_name);
                            resolved == "::hot::type/Result"
                        })
                    };
                    atom_is_result(&arm.type_name)
                        || arm
                            .alternatives
                            .iter()
                            .any(|alt| atom_is_result(&alt.type_name))
                } else {
                    false
                }
            });

            if has_result_arms && !lazy_params.is_empty() {
                lazy_params[0] = true;
            }
        }
        let keeps_result = lazy_params.first().copied().unwrap_or(false);

        // Update the pre-reserved FunctionInfo slot with full metadata
        let param_types = self.declared_param_types(&fn_def.args);
        if let Some(func_info) = self.program.functions.get_mut(reserved_id as usize) {
            func_info.name = function_name.to_string();
            func_info.namespace = self.current_namespace.clone();
            func_info.arity = fn_def.args.args.len() as u8;
            func_info.is_variadic = fn_def.args.variadic;
            func_info.param_names = param_names.clone();
            func_info.param_types = param_types;
            func_info.return_type = 0;
            func_info.lazy_params = lazy_params;
            func_info.flow_type = flow_type;
            func_info.source = source;
        }
        if let Some(flags) = result_param_flags(&fn_def.args) {
            self.program.result_params.insert(reserved_id, flags);
        }

        // Set current function parameters for compilation context
        let saved_params = std::mem::take(&mut self.current_function_params);
        let saved_bindings = self.enclosing_bindings.len();
        self.enclosing_bindings.extend(param_names.iter().cloned());
        self.current_function_params = param_names;
        // Local functions defined in this body stay local to it.
        let saved_local_functions = self.local_function_names.len();
        let saved_local_names = self.local_names.len();
        let local_params = self.non_lazy_param_names(reserved_id);
        self.local_names.extend(local_params);

        // TCO: Set current function context for tail call detection
        let saved_function_name = self.current_function_name.take();
        let saved_function_id = self.current_function_id.take();
        self.current_function_name = Some(function_name.to_string());
        self.current_function_id = Some(reserved_id);

        // Compile function body into separate instruction context. A
        // check names a block function as it is written.
        let checks = self.signature_checks(
            local_names::block_function_written(function_name).unwrap_or(function_name),
            &fn_def.args,
            fn_def.return_type.as_deref(),
            fn_def.precondition.as_ref(),
            keeps_result,
        );
        let (function_instructions, register_count) =
            self.compile_checked_function_body(&fn_def.body, checks.as_ref())?;

        // TCO: Restore previous function context
        self.current_function_name = saved_function_name;
        self.current_function_id = saved_function_id;

        // Restore previous function parameters
        self.current_function_params = saved_params;
        self.local_function_names.truncate(saved_local_functions);
        self.enclosing_bindings.truncate(saved_bindings);
        self.local_names.truncate(saved_local_names);

        // Update the reserved slot with the compiled instructions
        let moves = self.plan_function_moves(reserved_id, &function_instructions);
        if let Some(func_info) = self.program.functions.get_mut(reserved_id as usize) {
            func_info.register_count = register_count;
            func_info.moves = moves;
            func_info.instructions = function_instructions;
            tracing::trace!(
                "Compiler: Compiled {} instructions for function '{}' (reserved ID: {})",
                func_info.instructions.len(),
                function_name,
                reserved_id
            );
        }

        Ok(reserved_id)
    }

    /// Compile a function body into a separate instruction sequence, with
    /// the `where` checks of its signature, when it has any: a
    /// prologue for refined parameters and the argument-list precondition,
    /// and an epilogue for a refined return type. A self tail call restarts
    /// the body, so the prologue checks every iteration's arguments; the
    /// epilogue checks the value the last iteration returns.
    ///
    /// Each function compiles with its own 0-based register frame; the VM
    /// allocates a disjoint slice of its register stack per call.
    fn compile_checked_function_body(
        &mut self,
        body: &Value,
        checks: Option<&constraint_specs::SignatureChecks>,
    ) -> Result<(Vec<Instruction>, u32), String> {
        tracing::trace!("Compiler: compile_function_body called");
        // Save the current instruction context (entry point instructions)
        let saved_instructions = std::mem::take(&mut self.program.entry_point);
        let saved_next_register = self.next_register;
        let saved_tail_position = self.in_tail_position;
        let saved_emitting_function_body = self.emitting_function_body;
        self.next_register = 0;
        self.in_tail_position = true;
        self.emitting_function_body = true;
        let saved_proven =
            std::mem::replace(&mut self.proven_params, Self::proven_params(checks, body));

        let result = (|| {
            // Compile the function body into the scratch entry point. The VM
            // creates the scope containing function parameters at call time.
            if let Some(checks) = checks {
                self.emit_signature_prologue(checks)?;
            }
            let result_reg = self.compile_value(body)?;
            let result_reg = match checks {
                // Returning a parameter proven against the same spec.
                Some(constraint_specs::SignatureChecks {
                    ret: Some((spec, _)),
                    ..
                }) if self.returns_proven(body, spec) => result_reg,
                Some(checks) => self.emit_return_check(checks, result_reg),
                None => result_reg,
            };
            // If a TailCall was emitted this Return is dead code.
            self.emit_instruction(Instruction::Return { value: result_reg });
            Ok((
                std::mem::take(&mut self.program.entry_point),
                self.next_register,
            ))
        })();

        self.program.entry_point = saved_instructions;
        self.next_register = saved_next_register;
        self.in_tail_position = saved_tail_position;
        self.emitting_function_body = saved_emitting_function_body;
        self.proven_params = saved_proven;
        result
    }

    /// Most arguments one call can pass: instructions count them in a byte.
    const MAX_CALL_ARGS: usize = u8::MAX as usize;
    /// Most elements a literal or call with a `...spread` can hold: spread
    /// positions are one bit each of a 64-bit mask.
    const MAX_SPREAD_ELEMENTS: usize = u64::BITS as usize;
    /// Most computed elements one vector literal can hold.
    const MAX_VEC_LITERAL_ELEMENTS: usize = u16::MAX as usize;

    /// The mask bit of the spread at `index`. Past the mask's width the
    /// shift wrapped, marking some other element as the spread.
    fn spread_bit(index: usize) -> Result<u64, String> {
        if index >= Self::MAX_SPREAD_ELEMENTS {
            return Err(Self::spread_limit_error());
        }
        Ok(1 << index)
    }

    fn spread_limit_error() -> String {
        format!(
            "A literal or call that uses `...` can have at most {} elements. \
             Build the rest separately and join the parts with `concat`.",
            Self::MAX_SPREAD_ELEMENTS
        )
    }

    /// Refuse a vector literal too long for its instruction's operands.
    /// The count was truncated before, silently dropping elements.
    fn check_literal_len(len: usize, spread_mask: u64) -> Result<(), String> {
        if spread_mask != 0 && len > Self::MAX_SPREAD_ELEMENTS {
            return Err(Self::spread_limit_error());
        }
        if len > Self::MAX_VEC_LITERAL_ELEMENTS {
            return Err(format!(
                "A vector literal can hold at most {} computed elements; this one has {}. \
                 Build it in parts and join them with `concat`.",
                Self::MAX_VEC_LITERAL_ELEMENTS,
                len
            ));
        }
        Ok(())
    }

    /// Refuse a call with more arguments than a call instruction can count.
    /// The count was truncated before, silently dropping arguments.
    fn check_arg_count(count: usize, has_spread: bool) -> Result<(), String> {
        if has_spread && count > Self::MAX_SPREAD_ELEMENTS {
            return Err(Self::spread_limit_error());
        }
        if count > Self::MAX_CALL_ARGS {
            return Err(format!(
                "A call can pass at most {} arguments; this one passes {}. \
                 Pass the values in a Vec, or spread one with `...`.",
                Self::MAX_CALL_ARGS,
                count
            ));
        }
        Ok(())
    }

    /// Join the template parts in `part_registers` into one string.
    ///
    /// `TemplateInterpolate` counts its parts in a byte. A longer template
    /// is joined in groups, and the groups joined again: a string part
    /// interpolates as itself, so the result is the same text. (The count
    /// was truncated before, dropping the template's leading parts.)
    fn emit_template_interpolate(&mut self, part_registers: &[RegisterId]) -> RegisterId {
        const MAX_PARTS: usize = u8::MAX as usize;
        if part_registers.len() > MAX_PARTS {
            let group_count = part_registers.len().div_ceil(MAX_PARTS);
            // Allocated together so the groups' results are consecutive.
            let group_registers: Vec<RegisterId> =
                (0..group_count).map(|_| self.allocate_register()).collect();
            for (group, &dest) in part_registers.chunks(MAX_PARTS).zip(&group_registers) {
                self.emit_template_group(group, dest);
            }
            return self.emit_template_interpolate(&group_registers);
        }
        let dest_reg = self.allocate_register();
        self.emit_template_group(part_registers, dest_reg);
        dest_reg
    }

    /// One `TemplateInterpolate` over `parts` (at most 255) into `dest`.
    fn emit_template_group(&mut self, parts: &[RegisterId], dest: RegisterId) {
        // Ensure parts are in consecutive registers
        let parts_start = parts[0];
        for (i, &part_reg) in parts.iter().enumerate() {
            let target_reg = parts_start + i as RegisterId;
            if part_reg != target_reg {
                self.emit_instruction(Instruction::Move {
                    dest: target_reg,
                    src: part_reg,
                });
            }
        }
        self.emit_instruction(Instruction::TemplateInterpolate {
            dest,
            parts_start,
            parts_count: parts.len() as u8,
        });
    }

    /// Compile a value expression
    ///
    /// Tail position is opt-in. Only a call or flow that *is* the value of
    /// the enclosing body can end it; an operand of anything else (a literal
    /// element, a template part, a spread, a `do`) still has work after it.
    /// Emitting `TailCall` for such an operand abandoned the enclosing
    /// expression: `[f(sub(n, 1))]` returned the base case's value.
    fn compile_value(&mut self, value: &Value) -> Result<RegisterId, String> {
        let saved_tail_position = self.in_tail_position;
        let keeps_tail_position = match value {
            Value::FnCall(_) | Value::Flow(_) | Value::CondDefault(_) | Value::Match(_) => true,
            // A final `name value` binding ends the body with its value,
            // unless a deep-path write or a typed binding's check follows.
            Value::MultipleValues(values) => matches!(
                values.as_slice(),
                [Value::Ref(Ref::Var(target)), _]
                    if target.var.deep_set.is_none()
                        && target.var.deep_path.is_none()
                        && target.var.type_annotation.is_none()
                        && target.var.meta.is_none()
            ),
            _ => false,
        };
        if !keeps_tail_position {
            self.in_tail_position = false;
        }
        let result = self.compile_value_inner(value);
        self.in_tail_position = saved_tail_position;
        result
    }

    fn compile_value_inner(&mut self, value: &Value) -> Result<RegisterId, String> {
        match value {
            Value::Val(val, _metadata) => {
                let reg = self.allocate_register();
                self.compile_literal_value(val, reg)?;
                Ok(reg)
            }
            Value::FnCall(fn_call) => self.compile_function_call(fn_call),
            Value::Flow(flow) => self.compile_flow(flow),
            Value::Ref(hot_ref) => {
                // Bare namespace references (function_name=None) should be compiled as Namespace objects,
                // not as NULL. The ns declarations are handled separately in compile_variable_declaration.
                self.compile_reference(hot_ref)
            }
            Value::Lambda(lambda) => self.compile_lambda(lambda),
            Value::TypeDef(type_def) => {
                // Compile type definition as a constructor function
                self.compile_type_constructor("anonymous_type", type_def, false)
            }
            Value::MultipleValues(values) => {
                tracing::trace!(
                    "Compiler: Processing MultipleValues with {} elements: {:?}",
                    values.len(),
                    values
                        .iter()
                        .map(|v| format!("{:?}", v))
                        .collect::<Vec<_>>()
                );

                // Check if this MultipleValues represents a vector with complex elements
                // This happens when the parser encounters vectors with FnCall nodes or variable references
                // If we have exactly 2 values and the first is a variable reference, it's likely a variable assignment
                // If we have more than 2 values, it's likely a vector
                let is_variable_assignment =
                    values.len() == 2 && matches!(values.first(), Some(Value::Ref(Ref::Var(_))));

                let is_vector_elements = !is_variable_assignment;

                tracing::trace!(
                    "Compiler: MultipleValues analysis - is_variable_assignment: {}, is_vector_elements: {}",
                    is_variable_assignment,
                    is_vector_elements
                );

                if is_vector_elements {
                    // This is a vector with complex elements (FnCall nodes)
                    // Compile each element and create a vector at runtime
                    tracing::trace!(
                        "Compiler: Compiling vector with {} complex elements: {:?}",
                        values.len(),
                        values
                            .iter()
                            .map(|v| format!("{:?}", v))
                            .collect::<Vec<_>>()
                    );

                    let dest_reg = self.allocate_register();

                    // Track which elements are spread (VariadicExpansion)
                    let mut spread_mask: u64 = 0;
                    let mut compiled_elements = Vec::new();

                    for (i, element) in values.iter().enumerate() {
                        // Check if this element is a VariadicExpansion
                        if matches!(element, Value::VariadicExpansion(_) | Value::Spread(_)) {
                            spread_mask |= Self::spread_bit(i)?;
                        }
                        let element_reg = self.compile_value(element)?;
                        compiled_elements.push(element_reg);
                    }

                    // Use MakeVec instruction to create vector from consecutive registers
                    if compiled_elements.is_empty() {
                        // Empty vector
                        let empty_vector_constant =
                            self.program.add_constant(Constant::Val(Val::vec(vec![])));
                        self.emit_instruction(Instruction::LoadConst {
                            dest: dest_reg,
                            constant: empty_vector_constant,
                        });
                    } else {
                        // Ensure elements are in consecutive registers
                        let elements_start = compiled_elements[0];

                        // Move all elements to consecutive registers starting from elements_start
                        for (i, &element_reg) in compiled_elements.iter().enumerate() {
                            let target_reg = elements_start + i as RegisterId;
                            if element_reg != target_reg {
                                self.emit_instruction(Instruction::Move {
                                    dest: target_reg,
                                    src: element_reg,
                                });
                            }
                        }

                        // Create vector from consecutive registers
                        // Use MakeVecWithSpread if any elements need spreading
                        Self::check_literal_len(compiled_elements.len(), spread_mask)?;
                        if spread_mask != 0 {
                            self.emit_instruction(Instruction::MakeVecWithSpread {
                                dest: dest_reg,
                                elements_start,
                                count: compiled_elements.len() as u16,
                                spread_mask,
                            });
                            tracing::trace!(
                                "Compiler: Created vector with spread (spread_mask: {:b})",
                                spread_mask
                            );
                        } else {
                            self.emit_instruction(Instruction::MakeVec {
                                dest: dest_reg,
                                elements_start,
                                count: compiled_elements.len() as u16,
                            });
                        }
                    }

                    tracing::trace!(
                        "Compiler: Created vector with {} compiled elements",
                        values.len()
                    );
                    return Ok(dest_reg);
                }

                // Multiple values represent variable assignments like: var_name value
                // The first value should be a variable reference, the second is the value to assign
                tracing::trace!("MultipleValues assignment check - {} values", values.len());
                if values.len() >= 2 {
                    tracing::trace!("Checking if first value is Var reference: {:?}", &values[0]);
                    if let Value::Ref(Ref::Var(var_ref)) = &values[0] {
                        tracing::trace!(
                            "First value IS a Var reference: {}",
                            var_ref.var.sym.name()
                        );

                        let var_name = var_ref.var.sym.name();
                        let collected = self.in_collecting_flow;
                        let value_reg = self.compile_body_binding(&var_ref.var, &values[1])?;

                        // If the variable has metadata in the AST, also store a hidden
                        // metadata variable so VM-aware meta() can retrieve it for locals.
                        if let Some(meta) = &var_ref.var.meta {
                            let meta_hidden_name = format!("__meta__{}", var_name);
                            // Load metadata literal into a temp register
                            let meta_reg = self.allocate_register();
                            let meta_const =
                                self.program.add_constant(Constant::Val(meta.val.clone()));
                            self.emit_instruction(Instruction::LoadConst {
                                dest: meta_reg,
                                constant: meta_const,
                            });
                            // Store hidden metadata variable
                            self.compile_apart(collected, |compiler| {
                                compiler.store_variable(&meta_hidden_name, meta_reg);
                                Ok(meta_reg)
                            })?;
                            tracing::trace!(
                                "Stored hidden metadata variable '{}'",
                                meta_hidden_name
                            );
                        }

                        tracing::trace!(
                            "Compiler: Compiled MultipleValues assignment for '{}'",
                            var_name
                        );

                        Ok(value_reg)
                    } else {
                        tracing::trace!("First value is NOT a Var reference: {:?}", &values[0]);
                        // First value is not a variable reference, treat as expression sequence
                        let mut last_reg = self.allocate_register();
                        for value in values {
                            last_reg = self.compile_value(value)?;
                        }
                        Ok(last_reg)
                    }
                } else {
                    tracing::trace!(
                        "MultipleValues has less than 2 values, treating as expression"
                    );
                    // Empty or single value, just compile the first value if any
                    if let Some(value) = values.first() {
                        self.compile_value(value)
                    } else {
                        let reg = self.allocate_register();
                        let constant_id = self.program.add_constant(Constant::Val(Val::Null));
                        self.emit_instruction(Instruction::LoadConst {
                            dest: reg,
                            constant: constant_id,
                        });
                        Ok(reg)
                    }
                }
            }
            Value::TemplateLiteral(template) => {
                // Compile template literal like `"Hello ${name}"`
                self.compile_template_literal(template)
            }
            Value::Raw(raw_value) => {
                // Emit BeginErrorCapture, compile inner, then EndErrorCapture
                self.emit_instruction(Instruction::BeginErrorCapture);
                let dest = self.compile_value(raw_value.as_ref())?;
                self.emit_instruction(Instruction::EndErrorCapture);
                // Wrap the compiled result value into {"ok": value}
                let wrap_dest = self.allocate_register();
                self.emit_instruction(Instruction::WrapOk {
                    dest: wrap_dest,
                    src: dest,
                });
                Ok(wrap_dest)
            }
            Value::TypeImplementation(type_impl) => {
                // Compile type implementation but don't return the lambda register
                // Only register the implementation in the type registry
                let _ = self.compile_type_implementation(type_impl)?;
                // Return a null register to avoid storing anything under the source type name
                let reg = self.allocate_register();
                let null_constant = self.program.add_constant(Constant::Val(Val::Null));
                self.emit_instruction(Instruction::LoadConst {
                    dest: reg,
                    constant: null_constant,
                });
                Ok(reg)
            }
            Value::Fn(function_defs)
                if function_defs.len() > 1
                    || function_defs.first().is_some_and(|def| def.args.variadic) =>
            {
                // A function value with more than one signature, or a
                // variadic one: its signatures are registered under a name
                // no source name can be, as a local function's are.
                let function_name = format!(
                    "{}/<lambda>@{}",
                    self.current_namespace,
                    self.program.functions.len()
                );
                let mut capture_vars = self.free_variables_of(function_defs);
                for name in self.forward_function_captures(&capture_vars) {
                    let bound_in_every_sig = function_defs.iter().all(|def| {
                        def.args
                            .args
                            .iter()
                            .any(|arg| arg.var.sym.name() == name.as_str())
                    });
                    if !capture_vars.contains(&name) && !bound_in_every_sig {
                        capture_vars.push(name);
                    }
                }
                capture_vars.sort();
                let saved_own_local_body = self.own_local_body.take();
                let ids = self.compile_local_signatures(&function_name, None, function_defs);
                self.own_local_body = saved_own_local_body;
                let ids = ids?;
                self.load_overloaded_lambda(&function_name, function_defs, ids[0], capture_vars)
            }
            Value::Fn(function_defs) => {
                // Compile anonymous function into a LambdaInfo and return it boxed
                if let Some(first_fn_def) = function_defs.first() {
                    // Extract parameter names for free variable analysis
                    let parameters: Vec<String> = first_fn_def
                        .args
                        .args
                        .iter()
                        .map(|arg| arg.var.sym.name().to_string())
                        .collect();

                    // Analyze free variables in the function body for closure capture
                    let mut capture_vars =
                        self.analyze_free_variables(&first_fn_def.body, &parameters);
                    for name in self.forward_function_captures(&capture_vars) {
                        if !capture_vars.contains(&name) && !parameters.contains(&name) {
                            capture_vars.push(name);
                        }
                    }

                    // Compile body to instructions using existing mechanism
                    // Lambdas don't have a named variable, so no source location from Var
                    let saved_own_local_body = self.own_local_body.take();
                    let function_id =
                        self.compile_function_definition_and_get_id("<lambda>", first_fn_def, None);
                    self.own_local_body = saved_own_local_body;
                    let function_id = function_id?;
                    self.program.local_functions.insert(function_id);

                    // Extract compiled function instructions to build a LambdaInfo-like value
                    let func_info = self
                        .program
                        .functions
                        .get(function_id as usize)
                        .cloned()
                        .ok_or_else(|| "Missing compiled function info".to_string())?;

                    let lambda_info = crate::lang::bytecode::LambdaInfo::from(
                        crate::lang::bytecode::LambdaParts {
                            parameters: func_info.param_names.clone(),
                            instructions: func_info.instructions.clone(),
                            register_count: func_info.register_count,
                            moves: func_info.moves.clone(),
                            capture_vars,
                            closure_env: AHashMap::new(),
                            defining_namespace: func_info.namespace.clone(),
                            is_lazy_param: false,
                            structural_hash_cache: Default::default(),
                            defining_frame: None,
                            result_params: result_param_flags(&first_fn_def.args)
                                .unwrap_or_default(),
                            overloads: None,
                        },
                    );

                    // Add boxed LambdaInfo as a constant and load it
                    let reg = self.allocate_register();
                    let constant_id = self
                        .program
                        .add_constant(Constant::Val(Val::Box(Box::new(lambda_info))));
                    self.emit_instruction(Instruction::LoadConst {
                        dest: reg,
                        constant: constant_id,
                    });
                    Ok(reg)
                } else {
                    let reg = self.allocate_register();
                    let constant_id = self.program.add_constant(Constant::Val(Val::Null));
                    self.emit_instruction(Instruction::LoadConst {
                        dest: reg,
                        constant: constant_id,
                    });
                    Ok(reg)
                }
            }
            Value::Do(inner) => {
                // Do construct for lazy evaluation - compile inner value and force thunk evaluation
                tracing::trace!(
                    "Compiler: Processing do construct (forcing lazy thunk evaluation)"
                );
                let inner_reg = self.compile_value(inner)?;

                // Generate call to ::hot::core/do to evaluate lazy thunks
                // If the value is not a thunk, it will be returned as-is
                let dest_reg = self.allocate_register();

                // Load the do function reference
                let do_fn_reg = self.allocate_register();
                let do_fn_name_id = self.program.add_string_ref("::hot::core/do".to_string());
                self.emit_instruction(Instruction::LoadFunctionRef {
                    dest: do_fn_reg,
                    function_name: do_fn_name_id,
                });

                // Call the do function with the inner value as argument
                self.emit_instruction(Instruction::Call {
                    dest: dest_reg,
                    function: do_fn_reg,
                    args_start: inner_reg,
                    args_count: 1,
                });
                Ok(dest_reg)
            }
            Value::Unbound(unbound) => {
                // Unbound reference - this should be an error in most cases
                Err(format!("Unbound reference: {}", unbound.name))
            }
            Value::Cond(_label, condition, flow) => {
                // For conditional expressions, compile the condition then the flow
                let _ = self.compile_value(condition)?;
                self.compile_flow(flow)
            }
            Value::CondDefault(flow) => self.compile_flow(flow),
            Value::Match(match_expr) => self.compile_match_expression(match_expr),
            Value::MatchArm(_) => {
                // MatchArm should only appear inside match flow function bodies
                Err("Standalone match arm is not valid outside a match flow".to_string())
            }
            // The vector literal that holds it marks the element as spread;
            // the value itself compiles as the expression it wraps.
            Value::Spread(inner) => self.compile_value(inner),
            Value::VariadicExpansion(identifier) => {
                // Variadic expansion - create a reference to the variadic parameter
                // This will be resolved at runtime when the function is called
                tracing::trace!("Compiler: Processing variadic expansion: {}", identifier);

                // Create a variable reference to the variadic parameter
                let reg = self.allocate_register();
                let var_name_constant =
                    self.program
                        .add_constant(crate::lang::bytecode::Constant::Val(Val::from(
                            identifier.clone(),
                        )));

                self.emit_instruction(Instruction::LoadVar {
                    dest: reg,
                    var_name: var_name_constant,
                });

                tracing::trace!(
                    "Compiler: Created variable reference for variadic expansion '{}'",
                    identifier
                );
                Ok(reg)
            }
            Value::MapWithSpread {
                base_entries,
                spread_entries,
            } => self.compile_map_with_spread(base_entries, spread_entries),
            Value::Placeholder(_) => {
                Err("Placeholder `%` used outside of a function call argument".to_string())
            }
        }
    }

    /// Validate call-lib function reference at compile time and collect errors
    fn validate_call_lib_function(&mut self, fn_call: &FnCall) {
        // Check if we have at least one argument (the function reference)
        if fn_call.args.is_empty() {
            self.call_lib_errors
                .push("call-lib requires at least one argument (function reference)".to_string());
            return;
        }

        // Try to extract the function name from the first argument if it's a static reference
        let first_arg = &fn_call.args[0].value;
        let function_name = match first_arg {
            Value::Ref(Ref::Var(var_ref)) => var_ref.var.sym.name().to_string(),
            Value::Ref(Ref::Ns(ns_ref)) => {
                // Resolve namespace aliases first
                let resolved_ns_ref = self.resolve_ns_ref_alias(ns_ref);

                // Construct the full function name from namespace and function
                let ns_parts: Vec<String> = resolved_ns_ref
                    .ns
                    .0
                    .iter()
                    .map(|ns_part| match ns_part {
                        crate::lang::ast::NsPathPart::Sym(sym) => sym.name().to_string(),
                    })
                    .collect();
                let ns_path = ns_parts.join("::");

                if let Some(function_name) = &resolved_ns_ref.function_name {
                    format!("::{}/{}", ns_path, function_name)
                } else {
                    return; // No function name, can't validate
                }
            }
            _ => {
                // Not a static reference, can't validate at compile time
                tracing::trace!(
                    "Compiler: call-lib with dynamic function reference - skipping compile-time validation"
                );
                return;
            }
        };

        // Check if this function exists in the Hot library map.
        let hotlib_map = crate::lang::hot::get_hotlib_map();

        // Try exact match first
        if hotlib_map.contains_key(&function_name) {
            tracing::trace!(
                "Compiler: call-lib function '{}' found in Hot library map",
                function_name
            );
            return;
        }

        // Try with different namespace prefixes if not already present
        let namespaced_name = if !function_name.starts_with("::") {
            if function_name.contains("/") {
                format!("::{}", function_name)
            } else {
                format!("::hot::{}", function_name)
            }
        } else {
            function_name.clone()
        };

        if hotlib_map.contains_key(&namespaced_name) {
            tracing::trace!(
                "Compiler: call-lib function '{}' found as '{}' in Hot library map",
                function_name,
                namespaced_name
            );
            return;
        }

        // Function not found - collect this as a compile-time error
        self.call_lib_errors.push(format!(
            "Unknown hotlib function '{}'. Available functions must be registered in lang/hot/libmap.rs",
            function_name
        ));
    }

    /// Check if there are any collected call-lib errors and return them
    pub fn get_call_lib_errors(&self) -> Vec<String> {
        self.call_lib_errors.clone()
    }

    /// Clear collected call-lib errors
    pub fn clear_call_lib_errors(&mut self) {
        self.call_lib_errors.clear();
    }

    /// Get source content for the current file
    fn get_source_content(&self) -> Option<String> {
        self.current_file
            .as_ref()
            .and_then(|file| self.file_contents.get(file))
            .cloned()
    }

    /// The overload a call's argument types select at compile time: the
    /// function registered as `name/N:T1,T2` when every argument's type is
    /// known (literals). A plain name is tried in the current namespace
    /// first, and a local of that name shadows functions. Returns the key and
    /// the function.
    fn typed_overload(&self, fn_call: &FnCall) -> Option<(String, FunctionId)> {
        if fn_call.args.iter().any(|arg| arg.spread) {
            return None;
        }
        let names = match fn_call.function.as_ref() {
            Value::Ref(Ref::Var(var_ref)) if var_ref.var.deep_path.is_none() => {
                let name = var_ref.var.sym.name();
                if self.is_local_name(name) {
                    return None;
                }
                let qualified = format!("{}/{}", self.current_namespace, name);
                if self.shadows_core_function(name) {
                    vec![qualified]
                } else {
                    vec![qualified, name.to_string()]
                }
            }
            Value::Ref(Ref::Ns(ns_ref)) => {
                let resolved_ns_ref = self.resolve_ns_ref_alias(ns_ref);
                let function_name = resolved_ns_ref.function_name.as_ref()?;
                vec![format!("{}/{}", resolved_ns_ref.ns, function_name)]
            }
            _ => return None,
        };
        let types = fn_call
            .args
            .iter()
            .map(|arg| Self::infer_compile_time_type(&arg.value))
            .collect::<Option<Vec<_>>>()?
            .join(",");
        names.into_iter().find_map(|name| {
            let key = format!("{}/{}:{}", name, fn_call.args.len(), types);
            let function_id = *self.function_mapping.get(&key)?;
            Some((key, function_id))
        })
    }

    /// Whether a call by name reaches a value rather than a function, so no
    /// function's lazy parameters apply: a field of a variable (`source.list(x)`),
    /// a local that shadows the name, or this namespace's own value of that
    /// name. A function defined in the body keeps its own lazy parameters.
    fn calls_a_value(&self, fn_call: &FnCall) -> bool {
        let Value::Ref(Ref::Var(var_ref)) = fn_call.function.as_ref() else {
            return false;
        };
        let name = var_ref.var.sym.name();
        if var_ref.var.deep_path.is_some() {
            return true;
        }
        if self.is_local_name(name) {
            return !self.local_function_names.iter().any(|f| f == name);
        }
        let qualified = format!("{}/{}", self.current_namespace, name);
        self.namespace_values.contains(&qualified)
            && !self.function_mapping.contains_key(&qualified)
    }

    /// The lazy parameters a call defers arguments for, and whether a
    /// variadic rest parameter is lazy: those of the overload its argument
    /// types select, else of the function its name finds.
    fn call_lazy_params(&self, fn_call: &FnCall) -> (Vec<bool>, bool) {
        if self.calls_a_value(fn_call) {
            return (vec![], false);
        }
        let typed = self
            .typed_overload(fn_call)
            .and_then(|(_, function_id)| self.program.functions.get(function_id as usize));
        match typed {
            Some(function_info) => (
                function_info.lazy_params.clone(),
                function_info.is_variadic
                    && function_info.lazy_params.last().copied().unwrap_or(false),
            ),
            None => self.get_function_lazy_params(fn_call),
        }
    }

    /// Get lazy parameter information for a function call
    /// Returns (lazy_params, is_variadic_with_lazy_rest)
    /// If the function is variadic and the last (variadic) param is lazy,
    /// all overflow arguments should be wrapped as lazy thunks.
    fn get_function_lazy_params(&self, fn_call: &FnCall) -> (Vec<bool>, bool) {
        self.lazy_params_for_arity(fn_call, fn_call.args.len())
    }

    /// As [`Self::get_function_lazy_params`], for a call that passes `arity`
    /// arguments: a piped call passes its written arguments and the piped
    /// value.
    fn lazy_params_for_arity(&self, fn_call: &FnCall, arity: usize) -> (Vec<bool>, bool) {
        if self.calls_a_value(fn_call) {
            return (vec![], false);
        }
        // Try to determine the target function name
        let function_name = match fn_call.function.as_ref() {
            Value::Ref(Ref::Var(var_ref)) => {
                let name = var_ref.var.sym.name();

                // Check if this is an alias to another function
                // Look up the variable in the current namespace to see if it's an alias
                // This namespace's own function comes before a core function of
                // the same name, as the call itself resolves. The overload of
                // the call's arity comes before the bare name, which records
                // whichever overload is lazy.
                let mut candidates = vec![
                    format!("{}/{}/{}", self.current_namespace, name, arity),
                    format!("{}/{}", self.current_namespace, name),
                ];
                // The namespace's own function of a core function's name
                // is the only one the call can reach.
                if self.shadows_core_function(name) && !self.is_local_name(name) {
                    return self.lazy_params_of(&candidates);
                }
                candidates.push(format!("{}/{}", name, arity)); // arity-based
                candidates.push(name.to_string());

                // Check symbol table for function aliases
                let alias_key = format!("{}/{}", self.current_namespace, name);
                if let Some(target_function) = self.symbol_table.get(&alias_key) {
                    tracing::trace!(
                        "Compiler: Found function alias '{}' -> '{}' in symbol table",
                        alias_key,
                        target_function
                    );
                    candidates.push(target_function.clone());
                }

                // Resolve unqualified core function names to their qualified form
                // e.g. "is-err" -> "::hot::type/is-err" so lazy params can be found
                if let Some(qualified) = self.core_lazy_function_names.get(name) {
                    candidates.push(format!("{}/{}", qualified, arity));
                    candidates.push(qualified.clone());
                }

                candidates
            }
            Value::Ref(Ref::Ns(ns_ref)) => {
                // Resolve namespace aliases
                let resolved_ns_ref = self.resolve_ns_ref_alias(ns_ref);
                if let Some(func_name) = &resolved_ns_ref.function_name {
                    let qualified = format!("{}/{}", resolved_ns_ref.ns, func_name);
                    vec![format!("{}/{}", qualified, arity), qualified]
                } else {
                    vec![]
                }
            }
            _ => vec![],
        };

        self.lazy_params_of(&function_name)
    }

    /// The lazy parameters of the first of `names` that has any recorded.
    fn lazy_params_of(&self, names: &[String]) -> (Vec<bool>, bool) {
        // Look up function ID and get lazy params from function info
        // We check both function_mapping and core_functions because they store different key spaces:
        // - function_mapping: signature keys and arity keys (e.g., "::hot::meta/get/1")
        // - core_functions: qualified and unqualified names (e.g., "::hot::meta/get", "get")
        for name in names {
            // Check compiled functions for lazy parameter info
            if let Some(&function_id) = self.function_mapping.get(name)
                && let Some(function_info) = self.program.functions.get(function_id as usize)
            {
                tracing::trace!(
                    "Compiler: Found function '{}' with lazy_params: {:?}, is_variadic: {}",
                    name,
                    function_info.lazy_params,
                    function_info.is_variadic
                );
                if !function_info.lazy_params.is_empty() {
                    // Check if variadic with lazy last param
                    let is_variadic_with_lazy_rest = function_info.is_variadic
                        && function_info.lazy_params.last().copied().unwrap_or(false);
                    return (
                        function_info.lazy_params.clone(),
                        is_variadic_with_lazy_rest,
                    );
                }
            }

            // Also check core_functions registry (contains unqualified names not in function_mapping)
            if let Some(&function_id) = self.core_functions.get(name)
                && let Some(function_info) = self.program.functions.get(function_id as usize)
            {
                tracing::trace!(
                    "Compiler: Found core function '{}' with lazy_params: {:?}, is_variadic: {}",
                    name,
                    function_info.lazy_params,
                    function_info.is_variadic
                );
                if !function_info.lazy_params.is_empty() {
                    // Check if variadic with lazy last param
                    let is_variadic_with_lazy_rest = function_info.is_variadic
                        && function_info.lazy_params.last().copied().unwrap_or(false);
                    return (
                        function_info.lazy_params.clone(),
                        is_variadic_with_lazy_rest,
                    );
                }
            }

            // Check pre-extracted lazy params registry (for functions not yet compiled)
            if let Some((lazy_params, is_variadic)) = self.lazy_params_registry.get(name) {
                tracing::trace!(
                    "Compiler: Found pre-extracted lazy params for '{}': {:?}, is_variadic: {}",
                    name,
                    lazy_params,
                    is_variadic
                );
                // Check if variadic with lazy last param
                let is_variadic_with_lazy_rest =
                    *is_variadic && lazy_params.last().copied().unwrap_or(false);
                return (lazy_params.clone(), is_variadic_with_lazy_rest);
            }
        }

        (vec![], false) // No lazy parameter info found
    }

    /// The qualified name of the core lazy `if` (`::hot::bool/if`) when that
    /// is what the call statically resolves to.
    fn core_if_called(&self, fn_call: &FnCall) -> Option<String> {
        match fn_call.function.as_ref() {
            Value::Ref(Ref::Var(var_ref)) => {
                let name = var_ref.var.sym.name();
                if name == "if"
                    && var_ref.var.deep_path.is_none()
                    // The core registry must map the bare name to a bool/if...
                    && self
                        .core_lazy_function_names
                        .get(name)
                        .is_some_and(|q| q.ends_with("::bool/if"))
                    // ...and nothing user-defined may shadow it in this namespace.
                    && !self.shadows_core_function(name)
                    && !self
                        .function_mapping
                        .contains_key(&format!("{}/if", self.current_namespace))
                    && !self.function_mapping.contains_key(&format!(
                        "{}/if/{}",
                        self.current_namespace,
                        fn_call.args.len()
                    ))
                    && !self
                        .symbol_table
                        .contains_key(&format!("{}/if", self.current_namespace))
                {
                    self.core_lazy_function_names.get(name).cloned()
                } else {
                    None
                }
            }
            Value::Ref(Ref::Ns(ns_ref)) => {
                let resolved = self.resolve_ns_ref_alias(ns_ref);
                if resolved.function_name.as_deref() == Some("if")
                    && self
                        .core_lazy_function_names
                        .get("if")
                        .is_some_and(|q| *q == format!("{}/if", resolved.ns))
                {
                    self.core_lazy_function_names.get("if").cloned()
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Compile `if(pred, then[, else])` calls that statically resolve to the
    /// core `::hot::bool/if` as an inline cond flow instead of a lazy-thunk
    /// call. `if` is defined in hot-std as exactly this cond, so semantics are
    /// preserved, but the inline form:
    /// - avoids allocating two thunk lambdas and a full call frame per `if`,
    /// - keeps branch bodies in the enclosing function, so `in_tail_position`
    ///   propagates and self-recursive tail calls through `if` emit `TailCall`
    ///   (interpreter TCO loop; native loop in the JIT). Without this, deep
    ///   `if`-based tail recursion overflows the native stack.
    /// - matches the JIT's existing lazy-branch inlining, which also evaluates
    ///   the condition by truthiness in the caller's frame.
    ///
    /// Returns Ok(None) when the call doesn't match (shadowed `if`, spread or
    /// explicitly-lazy args, result path, wrong arity) so the caller falls
    /// back to the normal call path.
    fn try_compile_inline_if(&mut self, fn_call: &FnCall) -> Result<Option<RegisterId>, String> {
        if !(fn_call.args.len() == 2 || fn_call.args.len() == 3)
            || fn_call.result_path.is_some()
            || fn_call.args.iter().any(|a| a.spread || a.lazy)
            || self.calls_a_value(fn_call)
        {
            return Ok(None);
        }

        // The traced call name, so call-trace search for "if" still finds
        // these calls after inlining.
        let core_if_name = self.core_if_called(fn_call);
        let Some(core_if_name) = core_if_name else {
            return Ok(None);
        };

        let result_reg = self.allocate_register();
        // See `next_cond_id` doc on `Compiler`: unique suffix keeps branch
        // names from colliding across sibling/nested conds.
        let cond_id = self.next_cond_id;
        self.next_cond_id += 1;

        let origin_name_id = self.program.add_string_ref(core_if_name);
        self.emit_instruction(Instruction::BeginFlow {
            flow_type: crate::lang::bytecode::FlowType::Cond,
            result_modifier: crate::lang::bytecode::FlowResultModifier::One,
            source: self.source_to_location(&fn_call.src).map(Box::new),
            origin_name: Some(origin_name_id),
        });

        // Initialize result register with null only for the 2-arg form (a
        // falsy 2-arg `if` yields null). With an else branch some branch
        // always produces the result, and pre-tainting the result register
        // with a Null kind makes the JIT bail out of arithmetic on the
        // flow's (otherwise uniformly typed) result.
        if fn_call.args.len() == 2 {
            let null_constant = self.program.add_constant(Constant::Val(Val::Null));
            self.emit_instruction(Instruction::LoadConst {
                dest: result_reg,
                constant: null_constant,
            });
        }

        let saved_tail_position = self.in_tail_position;

        // then-branch: `pred => then`
        self.in_tail_position = false;
        let condition_reg = self.compile_value(&fn_call.args[0].value)?;
        let then_name = format!("if_then\0c{}", cond_id);
        let then_name_id = self.program.add_string_ref(then_name);
        self.emit_instruction(Instruction::CondBranchStart {
            branch_name: then_name_id,
            condition: condition_reg,
            skip_target: 0,
        });
        let scope = self.enter_branch_scope();
        self.in_tail_position = saved_tail_position;
        let then_reg = self.compile_value(&fn_call.args[1].value)?;
        self.exit_branch_scope(scope);
        self.emit_instruction(Instruction::CondBranchEnd {
            branch_name: then_name_id,
            result: then_reg,
        });

        // else-branch: `=> else` (default arm with always-true condition)
        if let Some(else_arg) = fn_call.args.get(2) {
            let else_name = format!("if_else\0c{}", cond_id);
            let else_name_id = self.program.add_string_ref(else_name);
            let true_const = self.program.add_constant(Constant::Val(Val::Bool(true)));
            let true_reg = self.allocate_register();
            self.emit_instruction(Instruction::LoadConst {
                dest: true_reg,
                constant: true_const,
            });
            self.emit_instruction(Instruction::CondBranchStart {
                branch_name: else_name_id,
                condition: true_reg,
                skip_target: 0,
            });
            let scope = self.enter_branch_scope();
            self.in_tail_position = saved_tail_position;
            let else_reg = self.compile_value(&else_arg.value)?;
            self.exit_branch_scope(scope);
            self.emit_instruction(Instruction::CondBranchEnd {
                branch_name: else_name_id,
                result: else_reg,
            });
        }

        self.in_tail_position = saved_tail_position;
        self.emit_instruction(Instruction::EndFlow { dest: result_reg });

        Ok(Some(result_reg))
    }

    /// Start a branch: an `if` or `cond` branch, a `match` arm, or the rest
    /// of an `and`/`or`. What it binds ends with it, so a later call by one
    /// of those names is a call of the function again.
    fn enter_branch_scope(&mut self) -> BranchScope {
        self.emit_instruction(Instruction::EnterScope {
            scope_type: crate::lang::bytecode::ScopeType::Flow,
        });
        BranchScope {
            local_names: self.local_names.len(),
            enclosing_bindings: self.enclosing_bindings.len(),
        }
    }

    fn exit_branch_scope(&mut self, scope: BranchScope) {
        self.emit_instruction(Instruction::ExitScope);
        self.local_names.truncate(scope.local_names);
        self.enclosing_bindings.truncate(scope.enclosing_bindings);
    }

    /// Inline direct `and(...)` / `or(...)` calls as short-circuiting
    /// conditional flows, mirroring `try_compile_inline_if`. The value
    /// semantics of the eager `::hot::bool` natives are preserved — `and`
    /// returns the first falsy argument's value (or the last value), `or`
    /// the first truthy argument's value (or the last value), with Err
    /// counting as falsy — but arguments after the deciding one are never
    /// evaluated. Desugars right-associatively:
    ///   and(a, ...rest) => if(a, and(...rest), a)
    ///   or(a, ...rest)  => if(a, a, or(...rest))
    ///
    /// Returns Ok(None) when the call doesn't match (shadowed name, spread
    /// or explicitly-lazy args, result path, fewer than 2 args) so the
    /// caller falls back to the normal call path — dynamic/higher-order and
    /// spread calls keep the eager natives.
    fn try_compile_inline_and_or(
        &mut self,
        fn_call: &FnCall,
    ) -> Result<Option<RegisterId>, String> {
        if fn_call.args.len() < 2
            || fn_call.result_path.is_some()
            || fn_call.args.iter().any(|a| a.spread || a.lazy)
            || self.calls_a_value(fn_call)
        {
            return Ok(None);
        }

        // The callee must statically resolve to the core `and`/`or` (same
        // shadowing rules as inline `if`). On success this holds the
        // qualified name, used as the traced call name so call-trace search
        // still finds these calls after inlining.
        let core_name: Option<String> = match fn_call.function.as_ref() {
            Value::Ref(Ref::Var(var_ref)) => {
                let name = var_ref.var.sym.name();
                if (name == "and" || name == "or")
                    && var_ref.var.deep_path.is_none()
                    && self
                        .core_lazy_function_names
                        .get(name)
                        .is_some_and(|q| q.ends_with(&format!("::bool/{}", name)))
                    && !self.shadows_core_function(name)
                    && !self
                        .function_mapping
                        .contains_key(&format!("{}/{}", self.current_namespace, name))
                    && !self.function_mapping.contains_key(&format!(
                        "{}/{}/{}",
                        self.current_namespace,
                        name,
                        fn_call.args.len()
                    ))
                    && !self
                        .symbol_table
                        .contains_key(&format!("{}/{}", self.current_namespace, name))
                {
                    self.core_lazy_function_names.get(name).cloned()
                } else {
                    None
                }
            }
            Value::Ref(Ref::Ns(ns_ref)) => {
                let resolved = self.resolve_ns_ref_alias(ns_ref);
                match resolved.function_name.as_deref() {
                    Some(name @ ("and" | "or"))
                        if self
                            .core_lazy_function_names
                            .get(name)
                            .is_some_and(|q| *q == format!("{}/{}", resolved.ns, name)) =>
                    {
                        self.core_lazy_function_names.get(name).cloned()
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let Some(core_name) = core_name else {
            return Ok(None);
        };
        let is_and = core_name.ends_with("/and");

        // The whole chain compiles as nested value-producing flows; nothing
        // in it is a tail call.
        let saved_tail_position = self.in_tail_position;
        self.in_tail_position = false;
        let result = self.emit_short_circuit_chain(&fn_call.args, is_and, &core_name, &fn_call.src);
        self.in_tail_position = saved_tail_position;
        result.map(Some)
    }

    /// Emit one level of the and/or short-circuit chain (see
    /// `try_compile_inline_and_or`): evaluate the head argument, then branch
    /// on its truthiness — one arm reuses the head's register as the flow
    /// result, the other recurses into the remaining arguments. The VM's
    /// cond machinery skips the untaken arm entirely, so the recursion's
    /// argument evaluation never runs when the head decides.
    fn emit_short_circuit_chain(
        &mut self,
        args: &[crate::lang::ast::FnCallArg],
        is_and: bool,
        origin_name: &str,
        src: &Option<crate::lang::ast::Source>,
    ) -> Result<RegisterId, String> {
        let head_reg = self.compile_value(&args[0].value)?;
        if args.len() == 1 {
            return Ok(head_reg);
        }

        let op = if is_and { "and" } else { "or" };
        let result_reg = self.allocate_register();
        let cond_id = self.next_cond_id;
        self.next_cond_id += 1;

        let origin_name_id = self.program.add_string_ref(origin_name.to_string());
        self.emit_instruction(Instruction::BeginFlow {
            flow_type: crate::lang::bytecode::FlowType::Cond,
            result_modifier: crate::lang::bytecode::FlowResultModifier::One,
            source: self.source_to_location(src).map(Box::new),
            origin_name: Some(origin_name_id),
        });

        // then-branch (head truthy): `and` continues down the chain, `or`
        // yields the head value itself.
        let then_name = format!("{}_then\0c{}", op, cond_id);
        let then_name_id = self.program.add_string_ref(then_name);
        self.emit_instruction(Instruction::CondBranchStart {
            branch_name: then_name_id,
            condition: head_reg,
            skip_target: 0,
        });
        let scope = self.enter_branch_scope();
        let then_reg = if is_and {
            self.emit_short_circuit_chain(&args[1..], is_and, origin_name, src)?
        } else {
            head_reg
        };
        self.exit_branch_scope(scope);
        self.emit_instruction(Instruction::CondBranchEnd {
            branch_name: then_name_id,
            result: then_reg,
        });

        // else-branch (head falsy, always-true arm): `and` yields the head
        // value (first falsy wins), `or` continues down the chain.
        let else_name = format!("{}_else\0c{}", op, cond_id);
        let else_name_id = self.program.add_string_ref(else_name);
        let true_const = self.program.add_constant(Constant::Val(Val::Bool(true)));
        let true_reg = self.allocate_register();
        self.emit_instruction(Instruction::LoadConst {
            dest: true_reg,
            constant: true_const,
        });
        self.emit_instruction(Instruction::CondBranchStart {
            branch_name: else_name_id,
            condition: true_reg,
            skip_target: 0,
        });
        let scope = self.enter_branch_scope();
        let else_reg = if is_and {
            head_reg
        } else {
            self.emit_short_circuit_chain(&args[1..], is_and, origin_name, src)?
        };
        self.exit_branch_scope(scope);
        self.emit_instruction(Instruction::CondBranchEnd {
            branch_name: else_name_id,
            result: else_reg,
        });

        self.emit_instruction(Instruction::EndFlow { dest: result_reg });
        Ok(result_reg)
    }

    /// Compile a function call
    fn compile_function_call(&mut self, fn_call: &FnCall) -> Result<RegisterId, String> {
        Self::check_arg_count(
            fn_call.args.len(),
            fn_call.args.iter().any(|arg| arg.spread),
        )?;
        if let Some(result_reg) = self.try_compile_inline_if(fn_call)? {
            return Ok(result_reg);
        }
        if let Some(result_reg) = self.try_compile_inline_and_or(fn_call)? {
            return Ok(result_reg);
        }
        let dest_reg = self.allocate_register();

        // Track which arguments are spread (bitmask)
        let mut spread_mask: u64 = 0;

        // Compile arguments into consecutive registers.
        // TCO: arguments are never in tail position — only the call itself is.
        // Without this reset, a self-recursive call appearing as an argument
        // (e.g. `add(fib(sub(n, 1)), fib(sub(n, 2)))` in tail position) would
        // wrongly emit TailCall and abandon the enclosing expression.
        // Historically this was masked because such shapes only occurred
        // inside lazy thunks, which reset the flag; inline `if` compilation
        // exposes them directly.
        let saved_tail_position_for_args = self.in_tail_position;
        self.in_tail_position = false;
        let computed_callee = self.compile_computed_callee(fn_call)?;
        // `call-lib` compiles its own arguments (below); compiling them here
        // as well ran every side effect in them twice.
        let is_call_lib = matches!(
            fn_call.function.as_ref(),
            Value::Ref(Ref::Var(var_ref))
                if var_ref.var.deep_path.is_none() && var_ref.var.sym.name() == "call-lib"
        );
        let args_start = if fn_call.args.is_empty() || is_call_lib {
            0 // No arguments, or call-lib's
        } else {
            let first_arg_reg = self.allocate_register();

            // Try to determine if the target function has lazy parameters
            let (target_function_lazy_params, is_variadic_with_lazy_rest) =
                self.call_lazy_params(fn_call);

            for (i, arg) in fn_call.args.iter().enumerate() {
                let target_reg = first_arg_reg + i as RegisterId;

                // Check for fn syntax used as argument - should use lambda syntax instead
                if let Value::Fn(_) = &arg.value {
                    // Get function name for better error message
                    let fn_name = match fn_call.function.as_ref() {
                        Value::Ref(Ref::Var(var_ref)) => var_ref.var.sym.name().to_string(),
                        Value::Ref(Ref::Ns(ns_ref)) => {
                            if let Some(func_name) = &ns_ref.function_name {
                                format!("{}/{}", ns_ref.ns, func_name)
                            } else {
                                format!("{}", ns_ref.ns)
                            }
                        }
                        _ => "<unknown>".to_string(),
                    };

                    // Build source location info for error message
                    let src_info = arg
                        .src
                        .as_ref()
                        .map(|src| {
                            format!(
                                " at {}:{}",
                                src.file.as_deref().unwrap_or("<unknown>"),
                                src.line
                            )
                        })
                        .unwrap_or_default();

                    return Err(format!(
                        "Use lambda syntax `(args) {{ body }}` instead of `fn (args) {{ body }}` when passing functions as arguments (argument {} in call to `{}` in namespace `{}`{})",
                        i + 1,
                        fn_name,
                        self.current_namespace,
                        src_info
                    ));
                }

                // Track spread arguments
                if arg.spread {
                    spread_mask |= Self::spread_bit(i)?;
                    tracing::trace!("Compiler: Argument {} is a spread argument", i);
                }

                // Check if this argument should be lazy based on the target function's parameter info
                // For variadic functions with lazy rest params, all overflow args are lazy
                let from_target = if i < target_function_lazy_params.len() {
                    target_function_lazy_params[i]
                } else {
                    // Overflow argument - lazy if variadic with lazy rest
                    is_variadic_with_lazy_rest
                };
                let should_be_lazy = from_target || arg.lazy;

                tracing::trace!(
                    "Compiler: Argument {} - should_be_lazy={} (from_target={}, from_arg={}, is_variadic_lazy_rest={})",
                    i,
                    should_be_lazy,
                    from_target,
                    arg.lazy,
                    is_variadic_with_lazy_rest
                );

                if should_be_lazy {
                    // For lazy arg: compile it as a zero-argument lambda function
                    // This allows it to be evaluated later via a function call
                    tracing::trace!(
                        "Compiler: Creating zero-argument lambda for lazy argument {}",
                        i
                    );

                    let lambda_reg = self.compile_lazy_argument(&arg.value)?;

                    // Move lambda to target register
                    self.emit_instruction(Instruction::Move {
                        dest: target_reg,
                        src: lambda_reg,
                    });
                } else {
                    let arg_reg = self.compile_value(&arg.value)?;
                    // Move argument to the target consecutive register
                    self.emit_instruction(Instruction::Move {
                        dest: target_reg,
                        src: arg_reg,
                    });
                }
            }
            first_arg_reg
        };
        // TCO: restore tail-position state for the call emission itself.
        self.in_tail_position = saved_tail_position_for_args;

        // Helper: check if we need spread call
        let has_spread = spread_mask != 0;

        // Generate function call instruction based on the function type
        match fn_call.function.as_ref() {
            Value::Ref(Ref::Var(var_ref)) if var_ref.var.deep_path.is_some() => {
                // Method call on a deep path (e.g., Shape.Circle({...}))
                // First, compile the reference to get the function value (e.g., FunctionRef)
                let function_value_reg =
                    self.compile_reference_as(&Ref::Var(var_ref.clone()), true)?;

                // Now use this as a dynamic function call
                if has_spread {
                    self.emit_instruction(Instruction::CallWithSpread {
                        dest: dest_reg,
                        function: function_value_reg,
                        args_start,
                        args_count: fn_call.args.len() as u8,
                        spread_mask,
                    });
                } else {
                    self.emit_instruction(Instruction::Call {
                        dest: dest_reg,
                        function: function_value_reg,
                        args_start,
                        args_count: fn_call.args.len() as u8,
                    });
                }

                tracing::trace!(
                    "Compiler: Generated dynamic method call for '{}.{:?}'",
                    var_ref.var.sym.name(),
                    var_ref.var.deep_path
                );

                // Apply result_path if present
                if let Some(ref result_path) = fn_call.result_path {
                    return self.compile_deep_path_access(dest_reg, result_path);
                }
                return Ok(dest_reg);
            }
            Value::Ref(Ref::Var(var_ref)) => {
                // Variable function call (e.g., local variable)
                let function_name = var_ref.var.sym.name();

                // Handle built-in functions specially
                if function_name == "call-lib" {
                    // Validate call-lib function reference at compile time
                    self.validate_call_lib_function(fn_call);

                    // call-lib should preserve lazy arguments from the calling context
                    // This allows call-lib to inspect its arguments dynamically
                    tracing::trace!(
                        "Compiler: call-lib detected - preserving lazy arguments from calling context"
                    );

                    // Compile arguments using the normal lazy detection logic
                    // This will preserve lazy thunks if they come from lazy parameters
                    let first_arg_reg = self.allocate_register();
                    for (i, arg) in fn_call.args.iter().enumerate() {
                        let target_reg = first_arg_reg + i as RegisterId;

                        // For call-lib arguments, don't double-wrap lazy parameters
                        // If arg.lazy is true, the argument value is already a lazy parameter (thunk)
                        // from the calling function, so we should just pass it through without
                        // creating another lambda wrapper
                        tracing::trace!(
                            "Compiler: Processing call-lib argument {} (lazy={})",
                            i,
                            arg.lazy
                        );

                        // Just compile and pass the argument value directly
                        // If it's a lazy parameter variable reference, it will be the thunk itself
                        let arg_reg = self.compile_value(&arg.value)?;
                        self.emit_instruction(Instruction::Move {
                            dest: target_reg,
                            src: arg_reg,
                        });
                    }

                    let function_reg = first_arg_reg;
                    let args_reg = if fn_call.args.len() >= 2 {
                        first_arg_reg + 1
                    } else {
                        first_arg_reg
                    };

                    self.emit_instruction(Instruction::CallLibBuiltin {
                        dest: dest_reg,
                        function: function_reg,
                        args: args_reg,
                    });

                    tracing::trace!(
                        "Compiler: Generated CallLibBuiltin for 'call-lib' with normal arguments"
                    );

                    // Apply result_path if present
                    if let Some(ref result_path) = fn_call.result_path {
                        return self.compile_deep_path_access(dest_reg, result_path);
                    }
                    return Ok(dest_reg);
                }

                // Look up function ID by name with arity and type-based resolution
                let arity = fn_call.args.len();
                let qualified_function_name =
                    format!("{}/{}", self.current_namespace, function_name);

                let mut function_id: Option<FunctionId> = None;
                let mut lookup_key = String::new();

                // A parameter or local of the same name shadows functions: the
                // call goes by name, and the runtime lookup checks the lexical
                // scope before any function.
                let shadowed_by_local = self.is_local_name(function_name);

                // FIX #2: Try type-based lookup first when we can infer argument types at compile time
                // This allows distinguishing TypeName({...}) from TypeName(int_value) at compile time
                if let Some((key, id)) = self.typed_overload(fn_call) {
                    function_id = Some(id);
                    lookup_key = key;
                }

                // The namespace's own function of a core function's name:
                // the only function this call can reach.
                let shadows_core = !shadowed_by_local && self.shadows_core_function(function_name);

                // Fallback to arity-based lookup (qualified first for correct scoping)
                if !shadowed_by_local && function_id.is_none() {
                    let arity_key = format!("{}/{}", function_name, arity);
                    let qualified_arity_key = format!("{}/{}", qualified_function_name, arity);

                    if let Some(&id) = self.function_mapping.get(&qualified_arity_key) {
                        function_id = Some(id);
                        lookup_key = qualified_arity_key;
                    } else if let Some(&id) = self.function_mapping.get(&qualified_function_name) {
                        function_id = Some(id);
                        lookup_key = qualified_function_name.clone();
                    } else if !shadows_core {
                        if let Some(&id) = self.function_mapping.get(&arity_key) {
                            function_id = Some(id);
                            lookup_key = arity_key;
                        } else if let Some(&id) = self.function_mapping.get(function_name) {
                            function_id = Some(id);
                            lookup_key = function_name.to_string();
                        }
                    }
                }

                let call_local_value = self.should_call_local_value(function_name, function_id);
                if call_local_value {
                    function_id = None;
                }

                let is_in_local_function_names = self
                    .local_function_names
                    .iter()
                    .any(|name| name == function_name);

                // The name a call by name carries. A bare name is looked up
                // when the call runs, core functions first. The namespace's
                // own function of a core function's name goes by its
                // qualified name, which is that function or nothing.
                let called_name = || {
                    if shadows_core
                        && !call_local_value
                        && !(has_spread && is_in_local_function_names)
                    {
                        qualified_function_name.clone()
                    } else {
                        function_name.to_string()
                    }
                };

                if has_spread {
                    // For spread calls, use the simple function name in a register
                    // This allows runtime to resolve core functions like Vec correctly
                    // (qualified names like ::test/Vec won't resolve for core types)
                    let function_name_reg = self.allocate_register();
                    let function_name_constant = self
                        .program
                        .add_constant(Constant::Val(called_name().into()));

                    // Load function name into register, or the local value.
                    // A local that shadows the name is loaded too: compiled
                    // code keeps locals where a lookup by name can't see.
                    if call_local_value || shadowed_by_local || is_in_local_function_names {
                        self.emit_instruction(Instruction::LoadVar {
                            dest: function_name_reg,
                            var_name: function_name_constant,
                        });
                    } else {
                        self.emit_instruction(Instruction::LoadConst {
                            dest: function_name_reg,
                            constant: function_name_constant,
                        });
                    }

                    self.emit_instruction(Instruction::CallWithSpread {
                        dest: dest_reg,
                        function: function_name_reg,
                        args_start,
                        args_count: fn_call.args.len() as u8,
                        spread_mask,
                    });

                    tracing::trace!(
                        "Compiler: Generated CallWithSpread for '{}' with function name in register {} (spread_mask: {:b})",
                        qualified_function_name,
                        function_name_reg,
                        spread_mask
                    );
                } else if shadowed_by_local {
                    // Call the local's value. A call by name would also reach
                    // it, but the VM's by-name fast paths for core functions
                    // (`first`, `length`, ...) run before the scope lookup.
                    // If the local's block has ended, LoadVar falls back to
                    // the function of that name.
                    let function_reg = self.allocate_register();
                    let name_constant = self
                        .program
                        .add_constant(Constant::Val(Val::from(function_name.to_string())));
                    self.emit_instruction(Instruction::LoadVar {
                        dest: function_reg,
                        var_name: name_constant,
                    });
                    self.emit_instruction(Instruction::Call {
                        dest: dest_reg,
                        function: function_reg,
                        args_start,
                        args_count: fn_call.args.len() as u8,
                    });

                    tracing::trace!(
                        "Compiler: Generated Call of local '{}', which shadows functions of that name",
                        function_name
                    );
                } else if let Some(function_id) = function_id {
                    // Arguments that already satisfy the callee's parameter
                    // constraints skip their checks.
                    let mask = self.proven_args_mask(function_id, &fn_call.args);
                    if mask != 0 {
                        self.emit_instruction(Instruction::ProvenArgs { function_id, mask });
                    }

                    // TCO: Check if this is a self-recursive tail call
                    let is_self_recursive = self.current_function_id == Some(function_id);
                    // `f(x).field` still has the path to read after the call.
                    let is_tail_call =
                        self.in_tail_position && is_self_recursive && fn_call.result_path.is_none();

                    if is_tail_call {
                        // Emit TailCall for self-recursive call in tail position
                        self.emit_instruction(Instruction::TailCall {
                            function_id,
                            args_start,
                            args_count: fn_call.args.len() as u8,
                        });

                        tracing::debug!(
                            "Compiler: Generated TailCall for self-recursive '{}' (ID: {})",
                            function_name,
                            function_id
                        );
                    } else {
                        self.emit_instruction(Instruction::CallUserFunction {
                            dest: dest_reg,
                            function_id,
                            args_start,
                            args_count: fn_call.args.len() as u8,
                        });

                        tracing::trace!(
                            "Compiler: Generated CallUserFunction for '{}' using key '{}' (ID: {})",
                            function_name,
                            lookup_key,
                            function_id
                        );
                    }
                } else {
                    // Function not found in mapping, store function name in a register and call it
                    let function_name_reg = self.allocate_register();
                    let function_name_constant = self
                        .program
                        .add_constant(Constant::Val(called_name().into()));

                    // Load function name into register, or the local value
                    if call_local_value {
                        self.emit_instruction(Instruction::LoadVar {
                            dest: function_name_reg,
                            var_name: function_name_constant,
                        });
                    } else {
                        self.emit_instruction(Instruction::LoadConst {
                            dest: function_name_reg,
                            constant: function_name_constant,
                        });
                    }

                    // Generate call with function name register
                    self.emit_instruction(Instruction::Call {
                        dest: dest_reg,
                        function: function_name_reg,
                        args_start,
                        args_count: fn_call.args.len() as u8,
                    });

                    tracing::trace!(
                        "Compiler: Function '{}' not found in mapping, generated Call with function name in register {}",
                        function_name,
                        function_name_reg
                    );
                }
            }
            Value::Ref(Ref::Ns(ns_ref)) => {
                // Namespace function call (e.g., ::hot::test/run-tests or ::http/get with alias)
                // First, resolve any namespace aliases
                let resolved_ns_ref = self.resolve_ns_ref_alias(ns_ref);

                // Construct the full function name from namespace path and function name
                let namespace_parts: Vec<String> = resolved_ns_ref
                    .ns
                    .0
                    .iter()
                    .map(|ns_part| match ns_part {
                        crate::lang::ast::NsPathPart::Sym(sym) => match sym {
                            crate::lang::ast::Sym::String(s) => s.clone(),
                        },
                    })
                    .collect();
                let namespace_str = namespace_parts.join("::");

                // Include the function name from the function_name field if present
                let full_function_name = if let Some(func_name) = &resolved_ns_ref.function_name {
                    format!("::{}/{}", namespace_str, func_name)
                } else {
                    format!("::{}", namespace_str)
                };

                let function_id = self
                    .typed_overload(fn_call)
                    .map(|(_, function_id)| function_id)
                    // Functions are registered by `name/arity`. The bare name
                    // holds a type's first constructor, whatever its arity, and
                    // runtime dispatch only picks among overloads of the compiled
                    // one's arity: look the arity up first.
                    .or_else(|| {
                        let arity_key = format!("{}/{}", full_function_name, fn_call.args.len());
                        self.function_mapping.get(&arity_key).copied()
                    })
                    .or_else(|| self.function_mapping.get(&full_function_name).copied());

                if !has_spread && let Some(function_id) = function_id {
                    self.emit_instruction(Instruction::CallUserFunction {
                        dest: dest_reg,
                        function_id,
                        args_start,
                        args_count: fn_call.args.len() as u8,
                    });

                    tracing::trace!(
                        "Compiler: Generated CallUserFunction for namespace function '{}' (ID: {})",
                        full_function_name,
                        function_id
                    );
                } else {
                    // A function goes by its name, which the runtime looks up:
                    // it may not be compiled yet, and a spread call's arity is
                    // known only then. Any other name holds a value to call.
                    let names_function =
                        function_id.is_some() || self.is_known_function(&full_function_name);
                    let function_reg = if names_function {
                        let function_name_reg = self.allocate_register();
                        let function_name_constant = self
                            .program
                            .add_constant(Constant::Val(full_function_name.clone().into()));
                        self.emit_instruction(Instruction::LoadConst {
                            dest: function_name_reg,
                            constant: function_name_constant,
                        });
                        function_name_reg
                    } else {
                        self.compile_reference_as(&Ref::Ns(ns_ref.clone()), true)?
                    };

                    if has_spread {
                        self.emit_instruction(Instruction::CallWithSpread {
                            dest: dest_reg,
                            function: function_reg,
                            args_start,
                            args_count: fn_call.args.len() as u8,
                            spread_mask,
                        });
                    } else {
                        self.emit_instruction(Instruction::Call {
                            dest: dest_reg,
                            function: function_reg,
                            args_start,
                            args_count: fn_call.args.len() as u8,
                        });
                    }

                    tracing::trace!(
                        "Compiler: Generated Call for '{}' with the function in register {}",
                        full_function_name,
                        function_reg
                    );
                }
            }
            _ => {
                // The result of a call, as in `make-adder(1)(5)`
                let function_reg =
                    computed_callee.ok_or_else(|| "This value can't be called".to_string())?;

                if has_spread {
                    self.emit_instruction(Instruction::CallWithSpread {
                        dest: dest_reg,
                        function: function_reg,
                        args_start,
                        args_count: fn_call.args.len() as u8,
                        spread_mask,
                    });
                } else {
                    self.emit_instruction(Instruction::Call {
                        dest: dest_reg,
                        function: function_reg,
                        args_start,
                        args_count: fn_call.args.len() as u8,
                    });
                }
            }
        }

        // Apply result_path if present (e.g., fn()[0] or fn().prop)
        if let Some(ref result_path) = fn_call.result_path {
            return self.compile_deep_path_access(dest_reg, result_path);
        }

        Ok(dest_reg)
    }

    /// Compile the callee of `make-adder(1)(5)`, which is a call itself.
    /// Returns `None` for a callee that is a name: how it is called depends on
    /// what it names. Runs before the arguments are compiled, so side effects
    /// happen in reading order. The callee is never in tail position.
    fn compile_computed_callee(
        &mut self,
        fn_call: &crate::lang::ast::FnCall,
    ) -> Result<Option<RegisterId>, String> {
        if matches!(fn_call.function.as_ref(), Value::Ref(_)) {
            return Ok(None);
        }
        let saved_tail_position = self.in_tail_position;
        self.in_tail_position = false;
        let callee = self.compile_value(fn_call.function.as_ref());
        self.in_tail_position = saved_tail_position;
        callee.map(Some)
    }

    /// Compile a function call with a piped value as the first argument
    fn compile_piped_function_call(
        &mut self,
        fn_call: &crate::lang::ast::FnCall,
        piped_value_reg: RegisterId,
    ) -> Result<RegisterId, String> {
        tracing::trace!(
            "Compiler: Compiling piped function call with {} original args",
            fn_call.args.len()
        );

        let dest_reg = self.allocate_register();

        // Check if the target function has lazy parameters
        let (target_function_lazy_params, is_variadic_with_lazy_rest) =
            self.lazy_params_for_arity(fn_call, fn_call.args.len() + 1);

        // Check if the first parameter (which receives the piped value) should be lazy
        let first_param_is_lazy = target_function_lazy_params
            .first()
            .copied()
            .unwrap_or(false);

        let computed_callee = self.compile_computed_callee(fn_call)?;

        // Compile all the original arguments first
        let args_start = self.allocate_register();
        let mut current_arg_reg = args_start;

        // First argument is the piped value
        if first_param_is_lazy {
            // Wrap the piped value in a lazy thunk to prevent auto-unwrapping
            // The piped value is already evaluated and in a register.
            // We create a zero-arg lambda that returns this register value when called.
            tracing::trace!("Compiler: Wrapping piped value in lazy thunk (first param is lazy)");

            // Generate a unique variable name to capture the piped value
            let capture_name = format!(
                "$piped_lazy_{}_{}",
                self.program.entry_point.len(),
                self.next_register
            );

            // Store the piped value in a variable that the lambda will capture
            let capture_name_id = self.program.add_string_ref(capture_name.clone());
            self.emit_instruction(Instruction::StoreVar {
                var_name: capture_name_id,
                value: piped_value_reg,
            });

            // Create lambda instructions that load the captured variable and return it
            let load_name_id = self.program.add_string_ref(capture_name.clone());
            let lambda_instructions = vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: load_name_id,
                },
                Instruction::Return { value: 0 },
            ];

            let moves = self.plan_moves(&lambda_instructions, &[]);

            // Create the lambda info
            let lambda_info =
                crate::lang::bytecode::LambdaInfo::from(crate::lang::bytecode::LambdaParts {
                    parameters: vec![],
                    instructions: lambda_instructions,
                    register_count: 1,
                    moves,
                    capture_vars: vec![capture_name],
                    closure_env: AHashMap::new(),
                    defining_namespace: self.current_namespace.clone(),
                    is_lazy_param: true,
                    structural_hash_cache: Default::default(),
                    defining_frame: None,
                    result_params: Vec::new(),
                    overloads: None,
                });

            // Store lambda as constant and load it
            let lambda_val = Val::Box(Box::new(lambda_info));
            let constant_id = self
                .program
                .add_constant(crate::lang::bytecode::Constant::Val(lambda_val));
            let lambda_reg = self.allocate_register();
            self.emit_instruction(Instruction::LoadConst {
                dest: lambda_reg,
                constant: constant_id,
            });

            self.emit_instruction(Instruction::Move {
                dest: current_arg_reg,
                src: lambda_reg,
            });
        } else {
            // Non-lazy first param: just move the piped value directly
            self.emit_instruction(Instruction::Move {
                dest: current_arg_reg,
                src: piped_value_reg,
            });
        }
        current_arg_reg += 1;

        // Then compile the rest of the original arguments (with lazy handling)
        for (i, arg) in fn_call.args.iter().enumerate() {
            // The argument index in the target function is i+1 (since piped value is index 0)
            let param_index = i + 1;
            let from_target = if param_index < target_function_lazy_params.len() {
                target_function_lazy_params[param_index]
            } else {
                is_variadic_with_lazy_rest
            };
            let should_be_lazy = from_target || arg.lazy;

            if should_be_lazy {
                let lambda_reg = self.compile_lazy_argument(&arg.value)?;
                self.emit_instruction(Instruction::Move {
                    dest: current_arg_reg,
                    src: lambda_reg,
                });
            } else {
                let arg_reg = self.compile_value(&arg.value)?;
                self.emit_instruction(Instruction::Move {
                    dest: current_arg_reg,
                    src: arg_reg,
                });
            }
            current_arg_reg += 1;
        }

        // Total argument count is original args + 1 (for the piped value)
        let total_args = fn_call.args.len() + 1;
        Self::check_arg_count(total_args, false)?;
        if fn_call.args.iter().any(|arg| arg.spread) {
            return Err(
                "A piped call can't spread an argument with `...`: the Vec would be passed \
                 as one argument. Call the function directly, or pipe into `apply`."
                    .to_string(),
            );
        }

        // Generate function call instruction based on the function type
        match fn_call.function.as_ref() {
            // A path (`x |> m.f(2)`, `x |> Shape.Circle`) holds the function
            // to call, as in a direct call.
            Value::Ref(path @ Ref::Var(var_ref)) if var_ref.var.deep_path.is_some() => {
                let function_reg = self.compile_reference_as(path, true)?;
                self.emit_instruction(Instruction::Call {
                    dest: dest_reg,
                    function: function_reg,
                    args_start,
                    args_count: total_args as u8,
                });
            }
            Value::Ref(Ref::Var(var_ref)) => {
                // Variable function call (e.g., local variable)
                let function_name = var_ref.var.sym.name();

                // Handle built-in functions specially
                if function_name == "call-lib" {
                    // call-lib is a built-in function, generate CallLibBuiltin instruction
                    // For CallLibBuiltin, we need function and args registers
                    let function_reg = args_start; // First arg is the function name
                    let args_reg = args_start + 1; // Second arg is the args array

                    self.emit_instruction(Instruction::CallLibBuiltin {
                        dest: dest_reg,
                        function: function_reg,
                        args: args_reg,
                    });

                    tracing::trace!("Compiler: Generated CallLibBuiltin for piped 'call-lib'");
                    return Ok(dest_reg);
                }

                // Resolve the name as a direct call does: a local of that
                // name first, then this namespace's function of the call's
                // arity, then a core one. A piped call used to look the bare
                // name up alone, so `xs |> length()` reached the core
                // `length` past a namespace's own, and past a local.
                let shadowed_by_local = self.is_local_name(function_name);
                let qualified_name = format!("{}/{}", self.current_namespace, function_name);
                // The namespace's own function of a core function's name
                // (see `compile_function_call`).
                let shadows_core = !shadowed_by_local && self.shadows_core_function(function_name);
                let function_id = if shadowed_by_local {
                    None
                } else {
                    self.function_mapping
                        .get(&format!("{}/{}", qualified_name, total_args))
                        .or_else(|| self.function_mapping.get(&qualified_name))
                        .or_else(|| {
                            if shadows_core {
                                return None;
                            }
                            self.function_mapping
                                .get(&format!("{}/{}", function_name, total_args))
                                .or_else(|| self.function_mapping.get(function_name))
                        })
                        .copied()
                        // A function defined in a block at the top of a
                        // namespace is callable by id only from inside that
                        // block (see `call_local_value`).
                        .filter(|id| {
                            !self.program.local_functions.contains(id)
                                || self
                                    .local_function_names
                                    .iter()
                                    .any(|name| name == function_name)
                        })
                };

                if shadowed_by_local || self.should_call_local_value(function_name, function_id) {
                    // Call the local's value (see `compile_function_call`).
                    let function_reg = self.allocate_register();
                    let name_constant = self
                        .program
                        .add_constant(Constant::Val(Val::from(function_name.to_string())));
                    self.emit_instruction(Instruction::LoadVar {
                        dest: function_reg,
                        var_name: name_constant,
                    });
                    self.emit_instruction(Instruction::Call {
                        dest: dest_reg,
                        function: function_reg,
                        args_start,
                        args_count: total_args as u8,
                    });
                } else if let Some(function_id) = function_id {
                    self.emit_instruction(Instruction::CallUserFunction {
                        dest: dest_reg,
                        function_id,
                        args_start,
                        args_count: total_args as u8,
                    });

                    tracing::trace!(
                        "Compiler: Generated piped CallUserFunction for '{}' (ID: {}) with {} args",
                        function_name,
                        function_id,
                        total_args
                    );
                } else {
                    // Function not found in mapping, store function name in a register and call it
                    let called_name = if shadows_core {
                        qualified_name
                    } else {
                        function_name.to_string()
                    };
                    let function_name_reg = self.allocate_register();
                    let function_name_constant =
                        self.program.add_constant(Constant::Val(called_name.into()));

                    self.emit_instruction(Instruction::LoadConst {
                        dest: function_name_reg,
                        constant: function_name_constant,
                    });

                    self.emit_instruction(Instruction::Call {
                        dest: dest_reg,
                        function: function_name_reg,
                        args_start,
                        args_count: total_args as u8,
                    });

                    tracing::trace!(
                        "Compiler: Generated piped Call for '{}' with {} args (not found in mapping)",
                        function_name,
                        total_args
                    );
                }
            }
            _ => {
                // A qualified name, or the result of a call, as in
                // `x |> make-adder(1)(5)`
                let function_reg = match computed_callee {
                    Some(callee) => callee,
                    None => self.compile_value(fn_call.function.as_ref())?,
                };

                self.emit_instruction(Instruction::Call {
                    dest: dest_reg,
                    function: function_reg,
                    args_start,
                    args_count: total_args as u8,
                });

                tracing::trace!("Compiler: Generated piped Call with {} args", total_args);
            }
        }

        // Apply result_path if present (e.g., fn()[0] or fn().prop)
        if let Some(ref result_path) = fn_call.result_path {
            return self.compile_deep_path_access(dest_reg, result_path);
        }

        Ok(dest_reg)
    }

    /// Compile a lambda call with a piped value as the first argument
    fn compile_piped_lambda_call(
        &mut self,
        lambda: &crate::lang::ast::Lambda,
        piped_value_reg: RegisterId,
    ) -> Result<RegisterId, String> {
        tracing::trace!("Compiler: Compiling piped lambda call");

        // First compile the lambda to get a function reference
        let lambda_reg = self.compile_lambda(lambda)?;

        let dest_reg = self.allocate_register();

        // Set up arguments: piped value as first argument
        let args_start = self.allocate_register();
        self.emit_instruction(Instruction::Move {
            dest: args_start,
            src: piped_value_reg,
        });

        // Call the lambda with the piped value
        self.emit_instruction(Instruction::CallLambda {
            dest: dest_reg,
            lambda: lambda_reg,
            args_start,
            args_count: 1,
        });

        tracing::trace!("Compiler: Generated piped lambda call");
        Ok(dest_reg)
    }

    /// Compile the argument of a lazy parameter: a lambda of no parameters
    /// whose body is the argument, which `do` runs. An argument that is a
    /// function is wrapped as any other: `do` gives that function.
    fn compile_lazy_argument(&mut self, value: &Value) -> Result<RegisterId, String> {
        let thunk = crate::lang::ast::Lambda {
            args: crate::lang::ast::FnArgs {
                args: vec![],
                variadic: false,
            },
            body: Box::new(value.clone()),
            flow_type: None,
            return_type: None,
        };
        self.compile_lambda_internal(&thunk, true)
    }

    /// Compile a lambda function
    fn compile_lambda_internal(
        &mut self,
        lambda: &crate::lang::ast::Lambda,
        is_lazy_param: bool,
    ) -> Result<RegisterId, String> {
        // Extract parameter names from lambda arguments
        let parameters: Vec<String> = lambda
            .args
            .args
            .iter()
            .map(|arg| arg.var.sym.name().to_string())
            .collect();

        // Analyze lambda body for free variables (closure capture). A
        // function declared further down the enclosing body has no closure
        // yet: the lambda captures what it reads, as a function declared
        // here would (see `local_function_captures`).
        let mut capture_vars = self.analyze_free_variables(&lambda.body, &parameters);
        for name in self.forward_function_captures(&capture_vars) {
            if !capture_vars.contains(&name) && !parameters.contains(&name) {
                capture_vars.push(name);
            }
        }

        tracing::trace!(
            "Compiler: Lambda parameters: {:?}, captured variables: {:?}",
            parameters,
            capture_vars
        );

        // Save current entry point instructions
        let saved_instructions = std::mem::take(&mut self.program.entry_point);
        let saved_next_register = self.next_register;
        let saved_function_name = self.current_function_name.take();
        let saved_function_id = self.current_function_id.take();
        let saved_tail_position = self.in_tail_position;
        let saved_emitting_function_body = self.emitting_function_body;
        // The enclosing body's proofs don't reach into a lambda.
        let saved_proven = std::mem::take(&mut self.proven_params);
        let saved_bindings = self.enclosing_bindings.len();
        let saved_lambda_body = std::mem::replace(&mut self.lambda_body, true);
        let saved_own_local_body = self.own_local_body.take();
        self.next_register = 0;
        self.enclosing_bindings.extend(parameters.iter().cloned());
        self.in_tail_position = false;
        self.emitting_function_body = true;
        // The lambda's parameters are locals in its body; names of the
        // enclosing body stay listed (they are captured).
        let saved_local_names_len = self.local_names.len();
        self.local_names.extend(parameters.iter().cloned());

        // `where` checks on the lambda's parameters and return type.
        let label = match &saved_function_name {
            Some(name) if name.starts_with("::") => format!("{name}/lambda"),
            Some(name) => format!("{}/{}/lambda", self.current_namespace, name),
            None => format!("{}/lambda", self.current_namespace),
        };
        let checks = self.signature_checks(
            &label,
            &lambda.args,
            lambda.return_type.as_deref(),
            None,
            false,
        );

        let lambda_instructions: Result<Vec<Instruction>, String> = (|| {
            if let Some(checks) = &checks {
                self.emit_signature_prologue(checks)?;
            }
            let body_reg = self.compile_value(&lambda.body)?;
            let body_reg = match &checks {
                Some(checks) => self.emit_return_check(checks, body_reg),
                None => body_reg,
            };
            self.emit_instruction(Instruction::Return { value: body_reg });
            Ok(std::mem::take(&mut self.program.entry_point))
        })();

        let body_next_register = self.next_register;
        self.program.entry_point = saved_instructions;
        self.next_register = saved_next_register;
        self.current_function_name = saved_function_name;
        self.current_function_id = saved_function_id;
        self.in_tail_position = saved_tail_position;
        self.emitting_function_body = saved_emitting_function_body;
        self.proven_params = saved_proven;
        self.enclosing_bindings.truncate(saved_bindings);
        self.local_names.truncate(saved_local_names_len);
        self.lambda_body = saved_lambda_body;
        self.own_local_body = saved_own_local_body;
        let lambda_instructions = lambda_instructions?;

        // Create LambdaInfo structure with proper closure capture
        // register_count must be >= highest register used in instructions + 1
        let max_reg_in_instructions = lambda_instructions
            .iter()
            .filter_map(|i| match i {
                Instruction::LoadConst { dest, .. }
                | Instruction::CheckConstraint { dest, .. }
                | Instruction::Move { dest, .. }
                | Instruction::LoadVar { dest, .. }
                | Instruction::LoadVarOrDefault { dest, .. }
                | Instruction::Call { dest, .. }
                | Instruction::CallNative { dest, .. }
                | Instruction::Add { dest, .. }
                | Instruction::DotAccess { dest, .. }
                | Instruction::LoadFunctionRef { dest, .. }
                | Instruction::EndFlow { dest, .. }
                | Instruction::Pipe { dest, .. }
                | Instruction::CaptureVar { dest, .. }
                | Instruction::LoadScoped { dest, .. }
                | Instruction::DefineFunction { dest, .. } => Some(*dest),
                Instruction::Return { value } => Some(*value),
                _ => None,
            })
            .max()
            .unwrap_or(0);

        // Use the higher of body_next_register or max_reg + 1 to ensure we have enough capacity
        let register_count = std::cmp::max(body_next_register, max_reg_in_instructions + 1);

        let moves = self.plan_moves(&lambda_instructions, &parameters);

        let lambda_info =
            crate::lang::bytecode::LambdaInfo::from(crate::lang::bytecode::LambdaParts {
                parameters: parameters.clone(),
                instructions: lambda_instructions,
                register_count,
                moves,
                capture_vars,
                closure_env: AHashMap::new(),
                defining_namespace: self.current_namespace.clone(),
                is_lazy_param,
                structural_hash_cache: Default::default(),
                defining_frame: None,
                result_params: result_param_flags(&lambda.args).unwrap_or_default(),
                overloads: None,
            });

        // Create a boxed LambdaInfo value
        let lambda_val = Val::Box(Box::new(lambda_info));

        // Add the lambda value as a constant
        let constant_id = self
            .program
            .add_constant(crate::lang::bytecode::Constant::Val(lambda_val));

        // Load the lambda constant into a register
        let reg = self.allocate_register();
        self.emit_instruction(Instruction::LoadConst {
            dest: reg,
            constant: constant_id,
        });

        tracing::trace!(
            "Compiler: Compiled lambda with {} parameters",
            parameters.len()
        );
        Ok(reg)
    }

    /// Compile a lambda function (regular, non-lazy)
    fn compile_lambda(&mut self, lambda: &crate::lang::ast::Lambda) -> Result<RegisterId, String> {
        self.compile_lambda_internal(lambda, false)
    }

    /// Compile the value of a binding as a zero-arg thunk for parallel
    /// execution. Returns a register containing the LambdaInfo thunk. A
    /// typed binding (`a: Pos …`) checks its value as it would outside it.
    fn compile_binding_as_thunk(
        &mut self,
        expr: &Value,
        binding: Option<&crate::lang::ast::Var>,
    ) -> Result<RegisterId, String> {
        // Analyze expression for free variables that need to be captured
        let mut capture_vars = self.analyze_free_variables_in_value(expr);
        // The closure of a type declared in a body takes what its
        // constructors read, and the types its fields name, where it is
        // made, which is where the thunk runs: the thunk brings them.
        if let (Value::TypeDef(type_def), Some(var)) = (expr, binding)
            && (self.in_function_body() || local_names::is_local_name(var.sym.name()))
        {
            let type_name = var.sym.name();
            let constructors = self
                .local_function_defs
                .get(&self.qualify_in_current_namespace(type_name))
                .or(type_def.constructor_functions.as_ref());
            let mut reads = match constructors {
                Some(constructors) => self.local_function_captures(type_name, constructors),
                None => Vec::new(),
            };
            reads.extend(self.through_local_enums(local_types_named(type_def)));
            for name in reads {
                if name != type_name && !capture_vars.contains(&name) {
                    capture_vars.push(name);
                }
            }
        }
        for name in self.forward_function_captures(&capture_vars) {
            if !capture_vars.contains(&name) {
                capture_vars.push(name);
            }
        }

        tracing::trace!(
            "Compiler: Creating thunk for expression, captured variables: {:?}",
            capture_vars
        );

        // Save current entry point instructions
        let saved_instructions = std::mem::take(&mut self.program.entry_point);
        let saved_next_register = self.next_register;
        // A branch of a function body's flow is still in that body: a type
        // it declares is local, as in a lambda.
        let in_body = self.in_function_body();
        let saved_lambda_body = std::mem::replace(&mut self.lambda_body, in_body);
        let saved_own_local_body = self.own_local_body.take();
        let saved_function_name = self.current_function_name.take();
        let saved_function_id = self.current_function_id.take();
        let saved_tail_position = self.in_tail_position;
        let saved_emitting_function_body = self.emitting_function_body;
        let saved_proven = std::mem::take(&mut self.proven_params);
        let saved_bindings = self.enclosing_bindings.len();
        self.next_register = 0;
        self.in_tail_position = false;
        self.emitting_function_body = true;

        // Each thunk runs in its own register frame window on the VM, so its
        // registers are 0-based and cannot collide with caller or callee frames.
        // Bindings inside the thunk are its own locals.
        let saved_local_names_len = self.local_names.len();

        let thunk_instructions: Result<Vec<Instruction>, String> = (|| {
            // A function or type a branch declares is compiled as in a serial
            // flow, so one declared above reaches it from a branch that runs
            // before this one has bound it.
            let body_reg = match binding {
                Some(var) => self.compile_bound_value(var.sym.name(), expr)?,
                None => self.compile_value(expr)?,
            };
            let body_reg = match binding {
                Some(var) => self.constrain_binding(var, expr, body_reg),
                None => body_reg,
            };
            self.emit_instruction(Instruction::Return { value: body_reg });
            Ok(std::mem::take(&mut self.program.entry_point))
        })();

        let body_next_register = self.next_register;
        self.local_names.truncate(saved_local_names_len);
        self.program.entry_point = saved_instructions;
        self.next_register = saved_next_register;
        self.current_function_name = saved_function_name;
        self.current_function_id = saved_function_id;
        self.in_tail_position = saved_tail_position;
        self.emitting_function_body = saved_emitting_function_body;
        self.proven_params = saved_proven;
        self.enclosing_bindings.truncate(saved_bindings);
        self.lambda_body = saved_lambda_body;
        self.own_local_body = saved_own_local_body;
        let thunk_instructions = thunk_instructions?;

        // Calculate register count for the thunk
        let max_reg_in_instructions = thunk_instructions
            .iter()
            .filter_map(|i| match i {
                Instruction::LoadConst { dest, .. }
                | Instruction::CheckConstraint { dest, .. }
                | Instruction::Move { dest, .. }
                | Instruction::LoadVar { dest, .. }
                | Instruction::LoadVarOrDefault { dest, .. }
                | Instruction::Call { dest, .. }
                | Instruction::CallNative { dest, .. }
                | Instruction::Add { dest, .. }
                | Instruction::DotAccess { dest, .. }
                | Instruction::LoadFunctionRef { dest, .. }
                | Instruction::EndFlow { dest, .. }
                | Instruction::Pipe { dest, .. }
                | Instruction::CaptureVar { dest, .. }
                | Instruction::LoadScoped { dest, .. }
                | Instruction::DefineFunction { dest, .. } => Some(*dest),
                Instruction::Return { value } => Some(*value),
                _ => None,
            })
            .max()
            .unwrap_or(0);

        // The scan above lists only some instructions' destinations; the
        // counter covers every register the thunk allocated.
        let thunk_register_count = std::cmp::max(body_next_register, max_reg_in_instructions + 1);

        let moves = self.plan_moves(&thunk_instructions, &[]);

        // Create LambdaInfo structure (zero parameters = thunk)
        let thunk_info =
            crate::lang::bytecode::LambdaInfo::from(crate::lang::bytecode::LambdaParts {
                parameters: Vec::new(), // Zero args - this is a thunk
                instructions: thunk_instructions,
                register_count: thunk_register_count,
                moves,
                capture_vars,
                closure_env: AHashMap::new(),
                defining_namespace: self.current_namespace.clone(),
                is_lazy_param: false,
                structural_hash_cache: Default::default(),
                defining_frame: None,
                result_params: Vec::new(),
                overloads: None,
            });

        // Create a boxed LambdaInfo value
        let thunk_val = Val::Box(Box::new(thunk_info));

        // Add the thunk value as a constant
        let constant_id = self
            .program
            .add_constant(crate::lang::bytecode::Constant::Val(thunk_val));

        // Load the thunk constant into a register
        let reg = self.allocate_register();
        self.emit_instruction(Instruction::LoadConst {
            dest: reg,
            constant: constant_id,
        });

        tracing::trace!("Compiler: Compiled expression as thunk");
        Ok(reg)
    }

    /// Analyze free variables in a Value expression (for thunk capture)
    fn analyze_free_variables_in_value(&self, expr: &Value) -> Vec<String> {
        let mut free_vars = Vec::new();
        self.collect_free_variables_from_value(expr, &mut free_vars);
        // Deduplicate
        free_vars.sort();
        free_vars.dedup();
        free_vars
    }

    /// Recursively collect free variable references from a Value
    fn collect_free_variables_from_value(&self, expr: &Value, free_vars: &mut Vec<String>) {
        match expr {
            Value::Ref(hot_ref) => {
                if let Ref::Var(var_ref) = hot_ref {
                    self.push_thunk_capture(var_ref.var.sym.name(), free_vars);
                    // A dynamic index, as in `items[i]`, reads `i` too, in a
                    // write (`m[k] 1`) as in a read.
                    for index_var in var_path_index_vars(&var_ref.var) {
                        self.push_thunk_capture(index_var, free_vars);
                    }
                }
            }
            Value::FnCall(call) => self.collect_free_variables_from_call(call, free_vars),
            Value::Flow(flow) => {
                for expr in &flow.expressions {
                    self.collect_free_variables_from_value(expr, free_vars);
                }
            }
            Value::Lambda(lambda) => {
                // Lambda parameters shadow outer variables
                let params: AHashSet<_> = lambda
                    .args
                    .args
                    .iter()
                    .map(|a| a.var.sym.name().to_string())
                    .collect();
                let mut inner_vars = Vec::new();
                self.collect_free_variables_from_value(&lambda.body, &mut inner_vars);
                for var in inner_vars {
                    if !params.contains(&var) {
                        free_vars.push(var);
                    }
                }
            }
            Value::TemplateLiteral(tl) => {
                for part in &tl.parts {
                    if let crate::lang::ast::TemplatePart::Expression(expr) = part {
                        self.collect_free_variables_from_value(expr, free_vars);
                    }
                }
            }
            Value::Cond(_, condition, flow) => {
                self.collect_free_variables_from_value(condition, free_vars);
                for expr in &flow.expressions {
                    self.collect_free_variables_from_value(expr, free_vars);
                }
            }
            Value::CondDefault(flow) => {
                for expr in &flow.expressions {
                    self.collect_free_variables_from_value(expr, free_vars);
                }
            }
            Value::Raw(inner) | Value::Do(inner) | Value::Spread(inner) => {
                self.collect_free_variables_from_value(inner, free_vars);
            }
            Value::Match(match_expr) => {
                self.collect_free_variables_from_value(&match_expr.value, free_vars);
                for arm in &match_expr.arms {
                    self.collect_free_variables_from_value(&arm.body, free_vars);
                }
            }
            Value::MatchArm(arm) => {
                self.collect_free_variables_from_value(&arm.body, free_vars);
            }
            Value::MultipleValues(values) => {
                for v in values {
                    self.collect_free_variables_from_value(v, free_vars);
                }
            }
            Value::MapWithSpread {
                base_entries,
                spread_entries,
            } => {
                for v in base_entries.values() {
                    self.collect_free_variables_in_val_for_value(v, free_vars);
                }
                for (_, spread_val) in spread_entries {
                    self.collect_free_variables_from_value(spread_val, free_vars);
                }
            }
            // Map / Vec literals: parser embeds non-literal entry values as
            // `Val::Box(AstNode(inner_value))`. Recurse through these so refs
            // inside literals are visible to thunk free-variable analysis.
            Value::Val(val, _) => {
                self.collect_free_variables_in_val_for_value(val, free_vars);
            }
            // A function value captures its free variables where it is
            // made, which is where the thunk runs: the thunk brings them.
            Value::Fn(function_defs) => {
                free_vars.extend(self.free_variables_of(function_defs));
            }
            // `...xs` reads `xs`.
            Value::VariadicExpansion(name) => self.push_thunk_capture(name, free_vars),
            // These don't contain free variables
            Value::TypeDef(_)
            | Value::TypeImplementation(_)
            | Value::Unbound(_)
            | Value::Placeholder(_) => {}
        }
    }

    fn collect_free_variables_from_call(&self, call: &FnCall, free_vars: &mut Vec<String>) {
        // Check callee (function expression)
        self.collect_free_variables_from_value(&call.function, free_vars);
        // Check arguments
        for arg in &call.args {
            self.collect_free_variables_from_value(&arg.value, free_vars);
        }
        // `f(x)[i]` reads `i`.
        for index_var in path_index_vars(&call.result_path) {
            self.push_thunk_capture(index_var, free_vars);
        }
    }

    /// Add `name`, which a thunk reads, to its captures. A qualified name and
    /// a known global resolve where they are read, unless an enclosing body
    /// binds the name. So does another branch of the flow named like a core
    /// function: a capture would take the function.
    fn push_thunk_capture(&self, name: &str, free_vars: &mut Vec<String>) {
        if !name.contains("::") && (!self.is_known_global(name) || self.is_enclosing_binding(name))
        {
            free_vars.push(name.to_string());
        }
    }

    /// Walk a `Val` looking for embedded `AstNode` boxes (used inside Map/Vec
    /// literals for non-literal entry values) and recurse back into the
    /// thunk-side AST walker.
    fn collect_free_variables_in_val_for_value(&self, val: &Val, free_vars: &mut Vec<String>) {
        match val {
            Val::Box(boxed) => {
                if let Some(ast_node) = boxed.as_any().downcast_ref::<crate::lang::ast::AstNode>() {
                    self.collect_free_variables_from_value(&ast_node.0, free_vars);
                } else if let Some(call) = boxed.as_any().downcast_ref::<FnCall>() {
                    self.collect_free_variables_from_call(call, free_vars);
                }
            }
            Val::Map(map) => {
                for v in map.values() {
                    self.collect_free_variables_in_val_for_value(v, free_vars);
                }
            }
            Val::Vec(vec) => {
                for v in vec.iter() {
                    self.collect_free_variables_in_val_for_value(v, free_vars);
                }
            }
            _ => {}
        }
    }

    /// Whether a body being compiled binds `name`.
    fn is_enclosing_binding(&self, name: &str) -> bool {
        self.enclosing_bindings.iter().any(|bound| bound == name)
    }

    /// What each instruction of a finished body may move instead of copy
    /// (see `lang::moves`). `parameters` are the names its frame binds on
    /// entry.
    fn plan_moves(&self, instructions: &[Instruction], parameters: &[String]) -> Vec<u8> {
        let program = &self.program;
        let moves = crate::lang::moves::plan_with_functions(
            instructions,
            parameters,
            &program.constants,
            &program.functions,
            &|id| program.local_functions.contains(&id),
        );
        // The compiler writes an argument register for one call, so a plan
        // moves every call's arguments. A call it leaves copying them
        // means a register is read where this compiler never read one.
        debug_assert!(
            crate::lang::moves::calls_keeping_arguments(instructions, &moves).is_empty(),
            "an argument register is read after its call, at instructions {:?}",
            crate::lang::moves::calls_keeping_arguments(instructions, &moves)
        );
        moves
    }

    /// [`Self::plan_moves`] for the body of function `function_id`.
    fn plan_function_moves(
        &self,
        function_id: FunctionId,
        instructions: &[Instruction],
    ) -> Vec<u8> {
        match self.program.functions.get(function_id as usize) {
            Some(function) => self.plan_moves(instructions, &function.param_names),
            None => Vec::new(),
        }
    }

    /// Check if a variable name is a known function (not a variable that needs capturing)
    fn is_known_global(&self, name: &str) -> bool {
        // Check if it's in the function mapping (namespace-prefixed functions)
        // or core functions - these are resolved by name at runtime
        self.function_mapping.contains_key(name) || self.core_functions.contains_key(name)
    }

    /// Reserve a slot in `program.functions` for a function to compile.
    fn reserve_function_slot(
        &mut self,
        function_name: &str,
        fn_def: &FnDef,
        source: Option<crate::lang::bytecode::SourceLocation>,
    ) -> FunctionId {
        let placeholder_info = FunctionInfo {
            name: function_name.to_string(),
            namespace: self.current_namespace.clone(),
            arity: fn_def.args.args.len() as u8,
            is_variadic: fn_def.args.variadic,
            param_names: fn_def
                .args
                .args
                .iter()
                .map(|a| a.var.sym.name().to_string())
                .collect(),
            param_types: self.declared_param_types(&fn_def.args),
            return_type: 0,
            lazy_params: vec![false; fn_def.args.args.len()],
            flow_type: None,
            instructions: Vec::new(),
            register_count: 10,
            moves: Vec::new(),
            source,
        };
        self.program.add_function(placeholder_info)
    }

    /// Whether a call of the function `name` goes through its closure
    /// rather than to the function registered under its name.
    ///
    /// A function declared in a body reads its definer's locals. Its
    /// closure holds them as they were at its declaration. The registered
    /// function finds them by name in whatever is running when it is
    /// called: a parameter of a lambda that calls it would stand in for
    /// one, and none are left once the definer has returned. Only a call
    /// in its own body goes to the registered function, where the running
    /// call already has them.
    fn qualify_in_current_namespace(&self, name: &str) -> String {
        if self.current_namespace.starts_with("::") {
            format!("{}/{}", self.current_namespace, name)
        } else {
            format!("::{}/{}", self.current_namespace, name)
        }
    }

    fn calls_closure(&self, name: &str) -> bool {
        let qualified = self.qualify_in_current_namespace(name);
        self.capturing_local_functions.contains(&qualified)
            && self.own_local_body.as_deref() != Some(name)
    }

    /// Whether a call to `function_name` (when `function_id` was looked up in
    /// `function_mapping`) must load `function_name` from scope via `LoadVar`
    /// rather than calling by ID or bare-name `LoadConst`.
    fn should_call_local_value(
        &self,
        function_name: &str,
        function_id: Option<FunctionId>,
    ) -> bool {
        if function_id.is_some_and(|id| self.program.local_functions.contains(&id))
            && !self
                .local_function_names
                .iter()
                .any(|name| name == function_name)
        {
            return true;
        }
        if function_id.is_some() && self.calls_closure(function_name) {
            return true;
        }
        if local_names::is_local_name(function_name)
            && !function_name.contains('.')
            && self.own_local_body.as_deref() != Some(function_name)
        {
            let qualified = self.qualify_in_current_namespace(function_name);
            if self.local_function_defs.contains_key(&qualified)
                && (function_id.is_none()
                    || self.capturing_local_functions.contains(&qualified)
                    || !self
                        .local_function_names
                        .iter()
                        .any(|name| name == function_name))
            {
                return true;
            }
        }
        false
    }

    /// The free variables of a function's definitions together.
    fn free_variables_of(&self, function_defs: &[FnDef]) -> Vec<String> {
        let mut free: Vec<String> = Vec::new();
        for fn_def in function_defs {
            let parameters: Vec<String> = fn_def
                .args
                .args
                .iter()
                .map(|arg| arg.var.sym.name().to_string())
                .collect();
            for name in self.analyze_free_variables(&fn_def.body, &parameters) {
                if !free.contains(&name) {
                    free.push(name);
                }
            }
        }
        free
    }

    /// What the closure of the function `var_name` declared in a body
    /// captures: its free variables, and those of the functions it reaches
    /// through one declared further down the body.
    ///
    /// A function declared above it is captured as a closure, which holds
    /// what that function reads. One declared below has no closure yet
    /// when this one is created. While the body's call is live the name
    /// is found there. Afterwards the function registered under the name
    /// stands in (see the VM's `load_variable`), and reads its variables
    /// from this closure.
    fn local_function_captures(&self, var_name: &str, function_defs: &[FnDef]) -> Vec<String> {
        let mut captures = self.free_variables_of(function_defs);
        let is_declared =
            |name: &str| name == var_name || self.local_function_names.iter().any(|f| f == name);
        let mut reached: Vec<String> = Vec::new();
        let mut pending: Vec<String> = captures
            .iter()
            .filter(|name| !is_declared(name))
            .cloned()
            .collect();
        while let Some(name) = pending.pop() {
            if name == var_name || reached.contains(&name) {
                continue;
            }
            let qualified = self.qualify_in_current_namespace(&name);
            let Some(defs) = self.local_function_defs.get(&qualified) else {
                continue;
            };
            for free in self.free_variables_of(defs) {
                if local_names::is_local_name(&free) {
                    pending.push(free.clone());
                }
                if !captures.contains(&free) {
                    captures.push(free);
                }
            }
            reached.push(name);
        }
        captures.sort();
        captures
    }

    /// What the functions among `free` that are declared further down the
    /// enclosing body read, and those they reach in turn.
    fn forward_function_captures(&self, free: &[String]) -> Vec<String> {
        let mut captures: Vec<String> = Vec::new();
        let mut reached: Vec<String> = Vec::new();
        let mut pending: Vec<String> = free
            .iter()
            .filter(|name| {
                local_names::is_local_name(name)
                    && !self.local_function_names.iter().any(|f| f == *name)
            })
            .cloned()
            .collect();
        while let Some(name) = pending.pop() {
            if reached.contains(&name) {
                continue;
            }
            let qualified = self.qualify_in_current_namespace(&name);
            if let Some(defs) = self.local_function_defs.get(&qualified) {
                for read in self.free_variables_of(defs) {
                    if local_names::is_local_name(&read) {
                        pending.push(read.clone());
                    }
                    if !captures.contains(&read) {
                        captures.push(read);
                    }
                }
            }
            reached.push(name);
        }
        captures
    }

    /// Record whether the function `var_name` declared in a body reads a
    /// local of that body (see `calls_closure`): a parameter, a variable,
    /// or another function declared there that does.
    fn note_local_captures(&mut self, var_name: &str, captures: &[String]) {
        let reads_definer = captures.iter().any(|name| {
            if name == var_name {
                return false;
            }
            if self.local_function_names.contains(name) {
                let dep_qualified = self.qualify_in_current_namespace(name);
                return self.capturing_local_functions.contains(&dep_qualified);
            }
            // A declaration further down the body: unknown yet.
            self.is_enclosing_binding(name)
                || self.is_local_name(name)
                || local_names::is_local_name(name)
        });
        if reads_definer {
            let qualified = self.qualify_in_current_namespace(var_name);
            self.capturing_local_functions.insert(qualified);
        }
    }

    /// A name of its own for the signatures of a function declared, as
    /// `written` (`::ns/h`), in a block at the top of a namespace: `::ns/h@1`
    /// for the first such declaration the program holds, `::ns/h@2` for the
    /// next. It reads as a local declaration's name does, so messages show
    /// the function as it is written (see `local_names`), and no function
    /// declared in a body has it: an owner there is a function's name.
    fn block_function_name(&mut self, written: &str) -> String {
        let function_mapping = &self.function_mapping;
        // Counted once: a program can declare thousands of these.
        let counts = self.block_function_counts.get_or_insert_with(|| {
            let mut counts: AHashMap<String, usize> = AHashMap::new();
            for key in function_mapping.keys() {
                if let Some((written, count)) = local_names::block_function_count(key) {
                    let highest = counts.entry(written.to_string()).or_default();
                    *highest = count.max(*highest);
                }
            }
            counts
        });
        let count = counts.entry(written.to_string()).or_default();
        *count += 1;
        let given = local_names::block_function_name(written, *count);
        if let Some(short) = given.rsplit('/').next() {
            self.local_declarations.push(short.to_string());
        }
        given
    }

    /// Compile the signatures of a function declared in a body that has
    /// more than one, or a variadic one, as a top-level function's are:
    /// each registered under its arity and its signature before any body
    /// is compiled. Returns their IDs in declaration order.
    ///
    /// `written` is the name a block function is written with, when
    /// `function_name` is another (see `block_function_name`): a call by it
    /// reaches these signatures from here on.
    fn compile_local_signatures(
        &mut self,
        function_name: &str,
        written: Option<&str>,
        function_defs: &[FnDef],
    ) -> Result<Vec<FunctionId>, String> {
        // An untyped overload owns its arity's key (see the top-level case).
        let untyped_arities: Vec<usize> = function_defs
            .iter()
            .filter(|fn_def| {
                self.create_function_signature(function_name, fn_def)
                    == format!("{}/{}", function_name, fn_def.args.args.len())
            })
            .map(|fn_def| fn_def.args.args.len())
            .collect();
        let mut ids = Vec::with_capacity(function_defs.len());
        for fn_def in function_defs {
            let arity = fn_def.args.args.len();
            let arity_key = format!("{}/{}", function_name, arity);
            let signature = self.create_function_signature(function_name, fn_def);
            let owns_arity_key = signature == arity_key || !untyped_arities.contains(&arity);
            let reserved_id = self.reserve_function_slot(function_name, fn_def, None);
            if let Some(written) = written {
                if owns_arity_key {
                    self.function_mapping
                        .insert(format!("{written}/{arity}"), reserved_id);
                }
                self.function_mapping
                    .insert(self.create_function_signature(written, fn_def), reserved_id);
            }
            if owns_arity_key {
                self.function_mapping.insert(arity_key, reserved_id);
            }
            self.function_mapping.insert(signature, reserved_id);
            self.program.local_functions.insert(reserved_id);
            ids.push(reserved_id);
        }
        for (fn_def, &reserved_id) in function_defs.iter().zip(&ids) {
            self.compiling_local_functions.insert(reserved_id);
            let compiled = self.compile_function_definition_with_reserved_id(
                function_name,
                fn_def,
                None,
                reserved_id,
            );
            self.compiling_local_functions.remove(&reserved_id);
            compiled?;
        }
        Ok(ids)
    }

    /// The types a call's arguments must already have for the closure of
    /// the function `var_name`, declared in a body, to run its code itself
    /// (see `BytecodeProgram::direct_locals`): one per parameter, empty for
    /// any type.
    ///
    /// `None` when every call needs what the function's dispatch does: a
    /// choice of signature, a lazy or `Result` parameter, an arrow to a
    /// declared type, or a frame apart from the closure's captures for a
    /// call back to itself.
    fn direct_parameters(&self, var_name: &str, function_defs: &[FnDef]) -> Option<Vec<String>> {
        const PLAIN: [&str; 4] = ["Int", "Dec", "Str", "Bool"];
        let [fn_def] = function_defs else {
            return None;
        };
        let plain_return = match fn_def.return_type.as_deref() {
            None | Some("Any") => true,
            Some(declared) => PLAIN.contains(&declared),
        };
        if fn_def.args.variadic
            || !plain_return
            || result_param_flags(&fn_def.args).is_some()
            || self
                .free_variables_of(function_defs)
                .iter()
                .any(|name| name == var_name || local_names::is_local_name(name))
        {
            return None;
        }
        fn_def
            .args
            .args
            .iter()
            .map(|arg| match arg.type_annotation.as_deref() {
                _ if arg.lazy => None,
                None | Some("Any") => Some(String::new()),
                Some(declared) => PLAIN.contains(&declared).then(|| declared.to_string()),
            })
            .collect()
    }

    /// Load the closure of a function declared in a body that a lambda's
    /// executor can't run as it is (see `LambdaInfo::overloads`): a call of
    /// it goes to the signature a call of `function_name` would.
    fn load_overloaded_lambda(
        &mut self,
        function_name: &str,
        function_defs: &[FnDef],
        first_id: FunctionId,
        capture_vars: Vec<String>,
    ) -> Result<RegisterId, String> {
        let func_info = self
            .program
            .functions
            .get(first_id as usize)
            .cloned()
            .ok_or_else(|| "Missing compiled function info".to_string())?;
        let lambda_info =
            crate::lang::bytecode::LambdaInfo::from(crate::lang::bytecode::LambdaParts {
                parameters: func_info.param_names,
                instructions: func_info.instructions,
                register_count: func_info.register_count,
                moves: func_info.moves,
                capture_vars,
                closure_env: AHashMap::new(),
                defining_namespace: func_info.namespace,
                is_lazy_param: false,
                structural_hash_cache: Default::default(),
                defining_frame: None,
                result_params: function_defs
                    .first()
                    .and_then(|fn_def| result_param_flags(&fn_def.args))
                    .unwrap_or_default(),
                overloads: Some(function_name.to_string()),
            });
        let reg = self.allocate_register();
        let constant_id = self
            .program
            .add_constant(Constant::Val(Val::Box(Box::new(lambda_info))));
        self.emit_instruction(Instruction::LoadConst {
            dest: reg,
            constant: constant_id,
        });
        Ok(reg)
    }

    /// Compile a named function definition inside a flow (local function)
    /// This registers the function properly for TCO support
    fn compile_named_function_in_flow(
        &mut self,
        var_name: &str,
        function_defs: &[crate::lang::ast::FnDef],
    ) -> Result<RegisterId, String> {
        if let Some(first_fn_def) = function_defs.first() {
            // The name its signatures are registered under. A function
            // declared in a block at the top of a namespace is a variable
            // of the namespace under the name it is written with, which a
            // later block, or a later compilation of the session, may bind
            // again. Its signatures get a name of their own, so its value
            // reaches them whatever the written name means by then; a call
            // by the written name finds them through keys of that name.
            let written = format!("{}/{}", self.current_namespace, var_name);
            let block_function = !local_names::is_local_name(var_name);
            let function_name = if block_function {
                self.block_function_name(&written)
            } else {
                written.clone()
            };
            let written = block_function.then_some(written.as_str());
            // What its closure captures (before its name joins
            // `local_function_names`: it is not declared above itself).
            let capture_vars = self.local_function_captures(var_name, function_defs);
            self.note_local_captures(var_name, &capture_vars);
            if function_defs.len() > 1 || first_fn_def.args.variadic {
                // References to it by name load its closure (see
                // `local_function_names`).
                self.local_function_names.push(var_name.to_string());
                let enclosing_body = self.own_local_body.replace(var_name.to_string());
                let ids = self.compile_local_signatures(&function_name, written, function_defs);
                self.own_local_body = enclosing_body;
                let ids = ids?;
                return self.load_overloaded_lambda(
                    &function_name,
                    function_defs,
                    ids[0],
                    capture_vars,
                );
            }
            let arity = first_fn_def.args.args.len();
            let arity_key = format!("{}/{}", function_name, arity);
            let signature = self.create_function_signature(&function_name, first_fn_def);

            // References to it by name, in this body and in its own, load its
            // closure (see `local_function_names`).
            self.local_function_names.push(var_name.to_string());

            // Pre-register the function ID for TCO (before compiling the body)
            let placeholder_id = self.program.functions.len() as FunctionId;
            let mut keys = vec![arity_key, signature];
            if let Some(written) = written {
                keys.push(format!("{written}/{arity}"));
                keys.push(self.create_function_signature(written, first_fn_def));
            }
            for key in &keys {
                self.function_mapping.insert(key.clone(), placeholder_id);
            }

            tracing::trace!(
                "Compiler: Pre-registering local function '{}' for TCO with ID {}",
                function_name,
                placeholder_id
            );

            // Compile body to instructions with proper function context. Its
            // calls to itself take no proofs from a top-level function of
            // its name.
            self.compiling_local_functions.insert(placeholder_id);
            let enclosing_body = self.own_local_body.replace(var_name.to_string());
            let function_id =
                self.compile_function_definition_and_get_id(&function_name, first_fn_def, None);
            self.own_local_body = enclosing_body;
            self.compiling_local_functions.remove(&placeholder_id);
            let function_id = function_id?;

            // Update function mapping if the ID changed
            if function_id != placeholder_id {
                for key in keys {
                    self.function_mapping.insert(key, function_id);
                }
            }
            self.program.local_functions.insert(function_id);

            // A body that calls itself in tail position runs as a function
            // does, which its TailCall needs, also through its value.
            let calls_itself_last = self
                .program
                .functions
                .get(function_id as usize)
                .is_some_and(|info| {
                    info.instructions
                        .iter()
                        .any(|instruction| matches!(instruction, Instruction::TailCall { .. }))
                });
            // Its value carries `overloads: Some(function_name)` so
            // wrong-arity calls, implicit arrows, and `fn match` Result
            // parameters dispatch through `execute_overloaded_lambda`, while
            // leaf functions admitted into `direct_locals` run directly.
            if !calls_itself_last
                && let Some(types) = self.direct_parameters(var_name, function_defs)
            {
                self.program
                    .direct_locals
                    .insert(function_name.clone(), types);
            }
            self.load_overloaded_lambda(&function_name, function_defs, function_id, capture_vars)
        } else {
            let reg = self.allocate_register();
            let constant_id = self.program.add_constant(Constant::Val(Val::Null));
            self.emit_instruction(Instruction::LoadConst {
                dest: reg,
                constant: constant_id,
            });
            Ok(reg)
        }
    }

    /// How a constructor parameter of type `annotation` takes a Map argument
    /// from the default constructor: `Some(0)` for `Map` or `Map<K, V>`,
    /// `Some(1)` for a nullable type or a union with a `Map` member in any
    /// position, and `None` when it doesn't. `Any` and untyped parameters
    /// leave Maps to the default constructor.
    fn map_param_rank(annotation: &str) -> Option<u8> {
        let members = crate::lang::ast::split_top_level(annotation, '|');
        let exact = members.len() == 1 && !annotation.trim_end().ends_with('?');
        named_args::takes_map(annotation).then_some(if exact { 0 } else { 1 })
    }

    /// Compile a type definition as a callable constructor function
    /// Whether a hotlib function is registered under a type's qualified name,
    /// under any arity or signature key.
    fn has_native_constructor(qualified_name: &str) -> bool {
        let natives = crate::lang::hot::get_hotlib_map();
        natives.contains_key(qualified_name)
            || natives.keys().any(|key| {
                key.strip_prefix(qualified_name)
                    .is_some_and(|rest| rest.starts_with('/'))
            })
    }

    fn compile_type_constructor(
        &mut self,
        type_name: &str,
        type_def: &crate::lang::ast::TypeDef,
        is_core_type: bool,
    ) -> Result<RegisterId, String> {
        tracing::trace!("Compiler: Creating type constructor for '{}'", type_name);
        tracing::trace!("Compiler: Type def: {:?}", type_def);

        let qualified = format!("{}/{}", self.current_namespace, type_name);
        if let Some(meta) = self.type_meta_of(&qualified, type_def) {
            self.record_type_meta(qualified.clone(), meta);
        }

        // Handle variant union types specially
        if let Some(variants) = &type_def.variants {
            return self.compile_variant_union_type(type_name, variants);
        }

        // Create a unique function name for the type constructor with namespace
        let base_constructor_name = format!("{}/{}", self.current_namespace, type_name);

        // A core type backed by a hotlib function of its own name (`Str`,
        // `Int`, ...) compiles its constructors under a suffix, so the two
        // don't collide. A core type declared outside hot-std has no such
        // function: its constructors keep the type's name, or a call to the
        // type would reach nothing.
        let constructor_name =
            if is_core_type && Self::has_native_constructor(&base_constructor_name) {
                format!("{}__compiled", base_constructor_name)
            } else {
                base_constructor_name
            };

        // All types should be compiled normally - core metadata just means auto-import
        // The function body determines whether it calls call-lib to link to hotlib functions

        // FIX #1: For types with struct fields, ALWAYS create a default Map-based constructor.
        // This must be registered BEFORE explicit constructors so that calls to TypeName({...})
        // inside explicit constructor bodies can resolve to the default Map constructor.
        // Field-less `Name type fn ...` types get one too, or `Name({...})` inside their
        // own constructors resolves back to a custom overload and recurses forever. Core
        // types (`Str`, `Int`, `Uuid`, ...) are excluded: their constructors are
        // conversions, so a Map argument must keep reaching them.
        let has_struct_fields = type_def.fields.is_some();
        let map_typed_key = format!("{}/1:Map", constructor_name);
        // A type declared as `Name type { ... }` and again as `Name type fn ...`
        // compiles each declaration. The custom constructors keep the default
        // constructor of the declaration with the fields.
        let custom_with_default = type_def.constructor_functions.is_some() && !is_core_type;
        // A newtype with custom constructors (`Lbl type Str` with `Lbl type
        // fn (n: Int)`) keeps its default constructor for its base, under
        // the key of a constructor taking the base: `Lbl("a")` reaches it
        // unless a custom constructor takes a `Str` itself. Its declarations
        // may come in either order, so the default is built from both.
        let newtype_def = if is_core_type || has_struct_fields || type_def.variants.is_some() {
            None
        } else {
            // A type declared in a block at the top of a namespace is known
            // by this declaration alone.
            self.constraint_type_defs
                .get(&qualified)
                .or_else(|| self.in_function_body().then_some(type_def))
                .filter(|def| {
                    def.constructor_functions.is_some()
                        && def.type_alias.is_some()
                        && def.fields.is_none()
                        && def.variants.is_none()
                })
                .cloned()
        };
        let newtype_base_key = newtype_def.as_ref().and_then(|def| {
            def.type_alias.as_ref().map(|base| {
                format!(
                    "{}/1:{}",
                    constructor_name,
                    self.signature_param_type(&base.to_string())
                )
            })
        });
        let declared_default = if has_struct_fields || !custom_with_default {
            None
        } else {
            newtype_base_key
                .as_ref()
                .and_then(|key| self.function_mapping.get(key))
                .or_else(|| self.function_mapping.get(&map_typed_key))
                .copied()
        };
        let mut default_map_constructor = declared_default;

        if has_struct_fields || (custom_with_default && declared_default.is_none()) {
            tracing::trace!(
                "Compiler: Creating default Map constructor for type '{}'",
                constructor_name
            );
            let default_fn_id = self.create_default_type_constructor(
                &constructor_name,
                newtype_def.as_ref().unwrap_or(type_def),
            )?;
            if let Some(key) = &newtype_base_key {
                self.function_mapping
                    .entry(key.clone())
                    .or_insert(default_fn_id);
            }
            default_map_constructor = Some(default_fn_id);

            // Register with type-specific key so it can be found when arg is
            // a Map. A newtype's default takes its base instead.
            if newtype_base_key.is_none() {
                self.function_mapping
                    .insert(map_typed_key.clone(), default_fn_id);
            }

            // Only register at arity key if no explicit constructors will claim it
            if type_def.constructor_functions.is_none() {
                let arity_key = format!("{}/1", constructor_name);
                self.function_mapping.insert(arity_key, default_fn_id);
                self.function_mapping
                    .insert(constructor_name.clone(), default_fn_id);
            }

            // For core types, also register base name variants
            if constructor_name.ends_with("__compiled") {
                let base_name = constructor_name.trim_end_matches("__compiled");
                let base_map_key = format!("{}/1:Map", base_name);
                self.function_mapping.insert(base_map_key, default_fn_id);
                if type_def.constructor_functions.is_none() {
                    self.function_mapping
                        .insert(base_name.to_string(), default_fn_id);
                    let base_arity_key = format!("{}/1", base_name);
                    self.function_mapping.insert(base_arity_key, default_fn_id);
                }
            }

            tracing::trace!(
                "Compiler: Registered default Map constructor '{}' with function ID {}",
                map_typed_key,
                default_fn_id
            );
        }

        // `Name(data)` in a custom constructor's body calls the default
        // constructor directly, as runtime dispatch chooses it for a Map
        // unless a constructor takes Maps. A 1-argument custom constructor
        // takes the key below.
        if custom_with_default && let Some(default_fn_id) = default_map_constructor {
            self.function_mapping
                .insert(format!("{}/1", constructor_name), default_fn_id);
        }

        let is_local_type = self.in_function_body() || local_names::is_local_name(type_name);
        let all_ctor_defs = if is_local_type {
            self.local_function_defs
                .get(&self.qualify_in_current_namespace(type_name))
                .cloned()
                .or_else(|| type_def.constructor_functions.clone())
        } else {
            None
        };
        // Constructing a value of the type constructs its fields: the
        // closure of a type declared in a body holds the types its fields
        // name whose own closures hold something, so it reaches them
        // wherever it goes.
        let field_types = if is_local_type {
            self.capturing_field_types(type_name, type_def)
        } else {
            Vec::new()
        };
        let capture_vars = if all_ctor_defs.is_some() || !field_types.is_empty() {
            let mut captures = match &all_ctor_defs {
                Some(ctor_defs) => self.local_function_captures(type_name, ctor_defs),
                None => Vec::new(),
            };
            for name in field_types {
                if !captures.contains(&name) {
                    captures.push(name);
                }
            }
            captures.sort();
            self.note_local_captures(type_name, &captures);
            // A constructor that reads a binding of the parallel block the
            // type is declared in reads the body, also when the binding is
            // written further down the block.
            if captures
                .iter()
                .any(|name| name != type_name && self.parallel_bindings.contains(name))
            {
                let qualified = self.qualify_in_current_namespace(type_name);
                self.capturing_local_functions.insert(qualified);
            }
            captures
        } else {
            Vec::new()
        };
        let mut first_ctor_id: Option<FunctionId> = None;

        // If the type has explicit constructor functions defined, compile ALL overloads
        if let Some(constructor_functions) = &type_def.constructor_functions {
            if is_local_type {
                self.local_function_names.push(type_name.to_string());
            }
            // As for plain functions, an untyped constructor overload keeps the
            // arity key even when a typed overload of the same arity follows.
            let untyped_arities: Vec<usize> = constructor_functions
                .iter()
                .filter(|fn_def| {
                    self.create_function_signature(&constructor_name, fn_def)
                        == format!("{}/{}", constructor_name, fn_def.args.args.len())
                })
                .map(|fn_def| fn_def.args.args.len())
                .collect();
            // A Map argument goes to the default constructor unless a
            // one-parameter constructor's type takes a Map (`map_param_rank`).
            // That constructor gets the `Name/1:Map` key: of several, one
            // typed `Map` or `Map<K, V>` before a union or nullable type, then
            // the one declared last. The key is registered once every body is
            // compiled, so `Name({...})` in a custom constructor still calls
            // the default constructor.
            let map_owner = constructor_functions
                .iter()
                .enumerate()
                .filter_map(|(index, fn_def)| {
                    named_args::map_parameter(fn_def)
                        .filter(|_| custom_with_default)?
                        .type_annotation
                        .as_deref()
                        .and_then(Self::map_param_rank)
                        .map(|rank| (rank, std::cmp::Reverse(index)))
                })
                .min()
                .map(|(_, std::cmp::Reverse(index))| index);
            let leaves_map_key = |key: &str| map_owner.is_some() && key == map_typed_key;
            let mut map_owner_id = None;
            let arity_one_key = format!("{}/1", constructor_name);
            let enclosing_body = if is_local_type {
                Some(self.own_local_body.replace(type_name.to_string()))
            } else {
                None
            };
            // Every constructor is registered before a body is compiled, so
            // one can call another that is declared after it. A key the type
            // has already keeps its function until that constructor's turn.
            let ctor_keys: Vec<Vec<String>> = constructor_functions
                .iter()
                .map(|fn_def| {
                    let arity = fn_def.args.args.len();
                    let signature = self.create_function_signature(&constructor_name, fn_def);
                    // The parameter types as the VM names an argument's type.
                    let param_types: Vec<String> = fn_def
                        .args
                        .args
                        .iter()
                        .map(|arg| {
                            let annotation = arg.type_annotation.as_deref().unwrap_or("Any");
                            self.signature_param_type(&Self::normalize_type_annotation(annotation))
                        })
                        .collect();
                    let typed_key =
                        format!("{}/{}:{}", constructor_name, arity, param_types.join(","));
                    let arity_key = format!("{}/{}", constructor_name, arity);
                    let mut keys = Vec::new();
                    // May override the default for non-Map types.
                    if signature == arity_key || !untyped_arities.contains(&arity) {
                        keys.push(arity_key);
                    }
                    keys.push(signature);
                    keys.push(typed_key);
                    keys.retain(|key| !leaves_map_key(key));
                    keys
                })
                .collect();
            let mut ctor_ids = Vec::with_capacity(constructor_functions.len());
            for (fn_def, keys) in constructor_functions.iter().zip(&ctor_keys) {
                // Type constructors don't have Var source, use None
                let function_id = self.reserve_function_slot(&constructor_name, fn_def, None);
                if is_local_type {
                    self.program.local_functions.insert(function_id);
                }
                for key in keys {
                    self.function_mapping
                        .entry(key.clone())
                        .or_insert(function_id);
                }
                ctor_ids.push(function_id);
            }
            let compile_ctors: Result<(), String> = (|| {
                for (index, fn_def) in constructor_functions.iter().enumerate() {
                    // The constructor that takes the Map passes it on with
                    // `Name(map)`, so `Name(x)` in its body calls the default
                    // constructor, whichever constructors were declared before it.
                    let is_map_owner = map_owner == Some(index);
                    let displaced = match default_map_constructor {
                        Some(default_fn_id) if is_map_owner => self
                            .function_mapping
                            .insert(arity_one_key.clone(), default_fn_id),
                        _ => None,
                    };
                    let function_id = self.compile_function_definition_with_reserved_id(
                        &constructor_name,
                        fn_def,
                        None,
                        ctor_ids[index],
                    )?;
                    if first_ctor_id.is_none() {
                        first_ctor_id = Some(function_id);
                    }
                    if let Some(previous) = displaced {
                        self.function_mapping
                            .insert(arity_one_key.clone(), previous);
                    }
                    if is_map_owner {
                        map_owner_id = Some(function_id);
                    }

                    for key in &ctor_keys[index] {
                        self.function_mapping.insert(key.clone(), function_id);
                    }

                    // Also store bare name mapping as a convenience (will be disambiguated by arity later)
                    self.function_mapping
                        .entry(constructor_name.clone())
                        .or_insert(function_id);

                    tracing::trace!(
                        "Compiler: Registered type constructor overload '{}' as {:?} with function ID {}",
                        constructor_name,
                        ctor_keys[index],
                        function_id
                    );
                }
                Ok(())
            })();
            if let Some(saved) = enclosing_body {
                self.own_local_body = saved;
            }
            compile_ctors?;
            if let Some(owner_id) = map_owner_id {
                self.function_mapping
                    .insert(map_typed_key.clone(), owner_id);
            }
        } else if let Some(base_key) = &newtype_base_key {
            // The base declaration of a newtype whose custom constructors
            // are declared apart: they keep the name and arity keys.
            let function_id = match self.function_mapping.get(base_key) {
                Some(id) => *id,
                None => {
                    let id = self.create_default_type_constructor(&constructor_name, type_def)?;
                    self.function_mapping.insert(base_key.clone(), id);
                    id
                }
            };
            self.function_mapping
                .entry(constructor_name.clone())
                .or_insert(function_id);
            self.function_mapping
                .entry(format!("{}/1", constructor_name))
                .or_insert(function_id);
        } else if !has_struct_fields {
            // No struct fields and no explicit constructors (e.g., empty marker types)
            // Create a simple default constructor
            tracing::trace!(
                "Compiler: Creating default constructor for marker type '{}'",
                constructor_name
            );
            let function_id = self.create_default_type_constructor(&constructor_name, type_def)?;

            self.function_mapping
                .insert(constructor_name.clone(), function_id);
            let arity_key = format!("{}/1", constructor_name);
            self.function_mapping.insert(arity_key, function_id);

            if constructor_name.ends_with("__compiled") {
                let base_name = constructor_name.trim_end_matches("__compiled");
                self.function_mapping
                    .insert(base_name.to_string(), function_id);
                let base_arity_key = format!("{}/1", base_name);
                self.function_mapping.insert(base_arity_key, function_id);
            }

            tracing::trace!(
                "Compiler: Registered default type constructor '{}' with function ID {}",
                constructor_name,
                function_id
            );
        }

        // The default constructor of a local type with constructors of its
        // own is one of the type's signatures as they are, whichever is
        // declared first: dispatch chooses among functions of one kind (see
        // the VM's `build_overload_set`).
        if is_local_type
            && let Some(default_fn_id) = default_map_constructor
            && self
                .local_function_names
                .iter()
                .any(|name| name == type_name)
        {
            self.program.local_functions.insert(default_fn_id);
        }

        if is_local_type
            && (all_ctor_defs.is_some() || !capture_vars.is_empty())
            && self
                .capturing_local_functions
                .contains(&self.qualify_in_current_namespace(type_name))
            && let Some(first_id) = first_ctor_id
                .or(default_map_constructor)
                .or_else(|| self.function_mapping.get(&constructor_name).copied())
        {
            // A constructor the compiler wrote runs in a frame that reads
            // the closure's captures, as a declared one does.
            if all_ctor_defs.is_none() {
                self.program.local_functions.insert(first_id);
            }
            return self.load_overloaded_lambda(
                &constructor_name,
                all_ctor_defs.as_deref().unwrap_or_default(),
                first_id,
                capture_vars,
            );
        }

        // Return a register containing the function reference
        let reg = self.allocate_register();
        let fn_name_id = self.program.add_string_ref(constructor_name);
        self.emit_instruction(Instruction::LoadFunctionRef {
            dest: reg,
            function_name: fn_name_id,
        });

        Ok(reg)
    }

    /// The types declared in a body that the fields, or the base, of the
    /// type `type_name` declared there name, when their closures hold
    /// something: a type declared above whose constructors read the body
    /// or which holds such a type in turn, or one declared further down,
    /// of which that isn't known yet.
    fn capturing_field_types(
        &self,
        type_name: &str,
        type_def: &crate::lang::ast::TypeDef,
    ) -> Vec<String> {
        let mut found = self.through_local_enums(local_types_named(type_def));
        found.retain(|name| name != type_name && self.local_type_holds_something(name));
        found.sort();
        found.dedup();
        found
    }

    /// Whether the closure of the type `name` declared in a body holds
    /// something, or may: its constructors read the body, it holds a type
    /// whose closure does, or it is declared further down, of which that
    /// isn't known yet.
    fn local_type_holds_something(&self, name: &str) -> bool {
        let qualified = self.qualify_in_current_namespace(name);
        self.capturing_local_functions.contains(&qualified)
            || !self.function_mapping.keys().any(|key| {
                key.strip_prefix(qualified.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
    }

    /// `names` and, for each enum declared in a body among them, the types
    /// declared in bodies that its payloads name, through any enum among
    /// those in turn. An enum is no closure: a value of it is built by a
    /// function registered under the variant's name, which finds the
    /// payload's type where its caller has it.
    fn through_local_enums(&self, names: Vec<String>) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        let mut pending = names;
        while let Some(name) = pending.pop() {
            if found.contains(&name) {
                continue;
            }
            let qualified = self.qualify_in_current_namespace(&name);
            if self.local_enums.contains_key(&qualified)
                && let Some(payloads) = self.local_type_fields.get(&qualified)
            {
                pending.extend(payloads.iter().cloned());
            }
            found.push(name);
        }
        found
    }

    /// The lambda that `E.A` named as a value stands for, when `E` is an
    /// enum declared in a body and `A` takes a payload whose type, declared
    /// there too, has a closure that holds something. The function
    /// registered for the variant finds that type where its caller has it,
    /// and what the value is handed to (`map`) doesn't have it: the lambda
    /// brings it, as code that calls `E.A` does.
    fn variant_constructor_closure(
        &self,
        named: &crate::lang::ast::VarRef,
    ) -> Option<crate::lang::ast::Lambda> {
        use crate::lang::ast::{FnArg, FnArgs, FnCall, FnCallArg, Lambda, Var, VarRef};
        const PAYLOAD: &str = "variant-payload";
        let enum_name = named.var.sym.name();
        let crate::lang::ast::DeepPath::Key(variant) = named.var.deep_path.as_ref()? else {
            return None;
        };
        let qualified = self.qualify_in_current_namespace(enum_name);
        if !self
            .local_enums
            .get(&qualified)?
            .iter()
            .any(|takes_payload| takes_payload == variant)
            || self
                .current_function_params
                .iter()
                .any(|param| param == enum_name)
        {
            return None;
        }
        self.through_local_enums(vec![enum_name.to_string()])
            .iter()
            .find(|name| {
                !self
                    .local_enums
                    .contains_key(&self.qualify_in_current_namespace(name))
                    && self.local_type_holds_something(name)
            })?;
        let payload = Var {
            sym: PAYLOAD.into(),
            deep_set: None,
            deep_path: None,
            meta: None,
            type_annotation: None,
            src: named.var.src.clone(),
        };
        Some(Lambda {
            args: FnArgs {
                args: vec![FnArg {
                    var: payload.clone(),
                    lazy: false,
                    type_annotation: None,
                }],
                variadic: false,
            },
            body: Box::new(Value::FnCall(FnCall {
                function: Box::new(Value::Ref(Ref::Var(named.clone()))),
                args: vec![FnCallArg {
                    value: Value::Ref(Ref::Var(VarRef {
                        var: payload,
                        src: named.src.clone(),
                    })),
                    lazy: false,
                    spread: false,
                    name: None,
                    src: named.src.clone(),
                }],
                result_path: None,
                src: named.src.clone(),
            })),
            flow_type: None,
            return_type: None,
        })
    }

    /// Whether the code being compiled is in a function or lambda body,
    /// where a declared type is local to it. A lambda's body clears
    /// `current_function_name`, which names the function for tail calls
    /// only.
    fn in_function_body(&self) -> bool {
        self.current_function_name.is_some() || self.lambda_body
    }

    /// Whether the type `qualified` being declared has no declaration of
    /// its own among the program's types. One declared in a function body
    /// has, under the name the compiler gave it (`::ns/Pt@f`).
    fn shares_namespace_name(&self, qualified: &str) -> bool {
        self.in_function_body() && !self.constraint_type_defs.contains_key(qualified)
    }

    /// Record a type's kind.
    fn record_type_meta(&mut self, qualified: String, meta: crate::lang::bytecode::TypeMeta) {
        self.program.type_meta.insert(qualified, meta);
    }

    /// Compile a variant union type (tagged union)
    fn compile_variant_union_type(
        &mut self,
        type_name: &str,
        variants: &[crate::lang::ast::VariantDef],
    ) -> Result<RegisterId, String> {
        use crate::lang::refs::TypeRef;
        use indexmap::IndexMap;

        tracing::trace!(
            "Compiler: Creating variant union type for '{}' with {} variants",
            type_name,
            variants.len()
        );

        // Build the fully qualified type name
        let full_type_name = format!("{}/{}", self.current_namespace, type_name);

        // Build variant map: name -> optional type reference
        let variant_map: IndexMap<String, Option<String>> = variants
            .iter()
            .map(|v| (v.name.name().to_string(), v.type_ref.clone()))
            .collect();

        // Create TypeRef
        let type_ref = TypeRef::new(full_type_name.clone(), variant_map);

        // Add to constant pool as VariantTypeRef
        let type_ref_constant = self
            .program
            .add_constant(Constant::VariantTypeRef(type_ref));

        // Return a register containing the TypeRef
        let reg = self.allocate_register();
        self.emit_instruction(Instruction::LoadTypeRef {
            dest: reg,
            type_ref: type_ref_constant,
        });

        // Also create variant constructor functions for each variant
        for variant in variants {
            self.compile_variant_constructor(&full_type_name, variant)?;
        }

        tracing::trace!(
            "Compiler: Compiled variant union type '{}' with {} variants",
            full_type_name,
            variants.len()
        );

        Ok(reg)
    }

    /// The type to build a payload written as the name `payload` with, and
    /// whether what it builds stays as it is. A record or newtype payload is
    /// held as its contents. An enum's variant says which one it is, so a
    /// payload of an enum keeps it (`Msg.Do(Op.Set(3))`), and so does one of
    /// an alias of an enum or a union (`Cmd type Op`, `Fig type Circle | Square`).
    fn variant_payload_type(&self, payload: &str) -> (String, bool) {
        // The cap only bounds aliases that form a cycle.
        const MAX_ALIASES: usize = 16;
        let as_written = |keeps_tag| (payload.to_string(), keeps_tag);
        let Some(mut qualified) = self.resolve_constraint_type(payload.trim()) else {
            return as_written(false);
        };
        let mut checks_itself = false;
        for _ in 0..MAX_ALIASES {
            let Some(def) = self.constraint_type_defs.get(&qualified) else {
                break;
            };
            if def.variants.is_some() {
                // The alias's own check, if it has one, still has to run.
                return if checks_itself {
                    as_written(true)
                } else {
                    (qualified, true)
                };
            }
            checks_itself |= def.refinement.is_some() || def.constructor_functions.is_some();
            let namespace = constraint_specs::namespace_of(&qualified);
            match &def.type_alias {
                Some(TypeExpr::Union(_) | TypeExpr::Optional(_)) => return as_written(true),
                Some(TypeExpr::Simple(name) | TypeExpr::Named(name)) => {
                    match self.resolve_constraint_type_in(name, namespace) {
                        Some(base) => qualified = base,
                        None => break,
                    }
                }
                _ => break,
            }
        }
        as_written(false)
    }

    /// Compile a constructor function for a single variant
    fn compile_variant_constructor(
        &mut self,
        type_name: &str,
        variant: &crate::lang::ast::VariantDef,
    ) -> Result<FunctionId, String> {
        let variant_name = variant.name.name();
        let constructor_name = format!("{}.{}", type_name, variant_name);
        self.record_type_meta(
            constructor_name.clone(),
            crate::lang::bytecode::TypeMeta {
                kind: crate::lang::bytecode::TypeKind::Variant {
                    enum_name: type_name.to_string(),
                    // A declared type by its qualified name, so an update of
                    // the variant finds the record a var import names.
                    payload: variant.type_ref.as_ref().map(|payload| {
                        self.resolve_constraint_type(payload.trim())
                            .unwrap_or_else(|| payload.clone())
                    }),
                },
                refined: false,
                open: false,
            },
        );

        // An update of the variant checks its payload and enum; building it
        // checks the enum's `where`. An enum declared in a block of a
        // lambda at the top of a namespace has the qualified name of one
        // declared at the top, whose specs aren't its own.
        let enum_check = if self.shares_namespace_name(type_name) {
            None
        } else {
            self.register_variant_spec(type_name, &constructor_name, variant.type_ref.as_deref())
        };

        tracing::trace!(
            "Compiler: Creating variant constructor '{}' (type_ref: {:?})",
            constructor_name,
            variant.type_ref
        );

        let function_id = self.program.functions.len() as FunctionId;

        // Create full type name constant (e.g., "::hot::type/Result.Ok")
        let full_variant_type = format!("{}.{}", type_name, variant_name);
        let type_name_constant = self
            .program
            .add_constant(Constant::Val(Val::from(full_variant_type)));

        // Create $type key constant
        let type_key_constant = self.program.add_constant(Constant::Val(Val::from("$type")));

        let function_info = if let Some(ref type_ref) = variant.type_ref {
            // Type-reference variant: takes one argument (the data)
            // First validates data through the associated type's constructor using ConstructTyped,
            // then wraps with {$type: "::namespace/Type.Variant", $val: typed_data}

            // A payload written as a type expression (`Vec<Ask>`, `Ask?`,
            // `Ask | Bid`) checks its data as a record field of that type
            // would, and takes the data as given, tags included.
            let parsed_payload = crate::lang::parser::parse_type_annotation(type_ref);
            // An `Any` payload holds what it's given, an Err included, as an
            // `Any` field does.
            let any_payload = parsed_payload.as_ref().is_some_and(Self::holds_a_result);
            let payload_expr = parsed_payload.clone().filter(|expr| {
                !any_payload
                    && !matches!(
                        expr,
                        TypeExpr::Named(_) | TypeExpr::Simple(_) | TypeExpr::Builtin(_)
                    )
            });
            // A built-in payload holds what its check gives: the value a
            // newtype holds, exactly converted numbers.
            let builtin_payload = matches!(parsed_payload, Some(TypeExpr::Builtin(_)))
                || matches!(&parsed_payload, Some(TypeExpr::Simple(name) | TypeExpr::Named(name))
                    if constraint_specs::is_base_type_name(name));
            // The data goes to the payload's check and constructor with its
            // tag: a variant of another enum is no value of a newtype.
            let data_reg = 1;

            let (payload_type, keeps_tag) = match &payload_expr {
                Some(_) => (type_ref.clone(), true),
                None => self.variant_payload_type(type_ref),
            };
            let associated_type_info = match &payload_expr {
                Some(expr) => self.build_checked_type_info(expr),
                // Type_info for the associated type (for ConstructTyped
                // instruction). It has no $all_fields, so the VM calls the
                // type's constructor.
                None => self.build_custom_type_info(&payload_type),
            };
            let associated_type_info_constant = self
                .program
                .add_constant(Constant::Val(associated_type_info));

            // A payload whose values stay plain (a refinement or literal
            // union, alone or inside a type expression such as `Vec<Port>`)
            // is checked here, as a record's constructor checks such fields.
            // A record payload's own constructor checks it.
            let constrained_payload =
                if payload_expr.is_some() || self.names_constrained_alias(type_ref) {
                    self.constraint_spec_for_annotation(type_ref)
                } else {
                    None
                };
            // A built-in payload is checked the same way, as a field of that
            // type is at a record's constructor; `Fn` isn't in `plain_field_spec`,
            // so it gets its own base check here.
            let payload_check = constrained_payload
                .or_else(|| {
                    parsed_payload
                        .as_ref()
                        .and_then(constraint_specs::plain_field_spec)
                })
                .or_else(|| {
                    matches!(
                        &parsed_payload,
                        Some(TypeExpr::Simple(name) | TypeExpr::Named(name)) if name == "Fn"
                    )
                    .then(constraint_specs::fn_field_spec)
                })
                .map(|spec| {
                    let boundary = constraint_specs::Boundary {
                        declared_type: Some(&constructor_name),
                        ..constraint_specs::Boundary::new("constructor")
                    };
                    self.constraint_boundary_constant(spec, &boundary)
                });

            let empty_map_constant = self.program.add_constant(Constant::Val(Val::map_empty()));
            let data_var_constant = self.program.add_constant(Constant::Val(Val::from("data")));
            let val_key_constant = self.program.add_constant(Constant::Val(Val::from("$val")));

            let mut instructions = vec![
                // R1 = input data (from parameter)
                Instruction::LoadVar {
                    dest: 1,
                    var_name: data_var_constant,
                },
                // R6 = extracted inner value (if input is typed, extract $val; otherwise use as-is)
            ];
            // R9 = the payload, checked against its constraints
            let construct_src = match payload_check {
                Some(spec) => {
                    instructions.push(Instruction::CheckConstraint {
                        dest: 9,
                        src: data_reg,
                        spec,
                        test: false,
                    });
                    instructions.push(Instruction::ReturnIfErr { src: 9 });
                    9
                }
                None => data_reg,
            };
            if any_payload || builtin_payload {
                // R8 = the payload as given, or as its check converted it
                instructions.push(Instruction::Move {
                    dest: 8,
                    src: construct_src,
                });
            } else {
                instructions.extend([
                    // R7 = validate through associated type's constructor using ConstructTyped
                    // This calls e.g. EnumTestCircle({radius: 5.0}) to validate the data
                    // Returns {$type: "Circle", $val: {radius: 5.0}} on success, or error on failure
                    Instruction::ConstructTyped {
                        dest: 7,
                        src: construct_src,
                        type_info: associated_type_info_constant,
                    },
                    // If validation failed (error), return the error immediately
                    Instruction::ReturnIfErr { src: 7 },
                ]);
                instructions.push(if keeps_tag {
                    // The value is kept as it's built.
                    Instruction::Move { dest: 8, src: 7 }
                } else {
                    // R8 = extract just the raw data from the typed result
                    // We want $val to contain raw data like {radius: 5.0}, not {$type: "Circle", $val: {radius: 5.0}}
                    Instruction::ExtractInnerVal { dest: 8, src: 7 }
                });
            }
            instructions.extend([
                // R2 = empty map for result
                Instruction::LoadConst {
                    dest: 2,
                    constant: empty_map_constant,
                },
                // R3 = $type key
                Instruction::LoadConst {
                    dest: 3,
                    constant: type_key_constant,
                },
                // R4 = full type name (variant type like "Shape.Circle")
                Instruction::LoadConst {
                    dest: 4,
                    constant: type_name_constant,
                },
                // Set $type field on result map
                Instruction::SetElement {
                    collection: 2,
                    index: 3, // $type key
                    value: 4, // full type name
                },
                // R5 = $val key
                Instruction::LoadConst {
                    dest: 5,
                    constant: val_key_constant,
                },
                // Set $val field on result map using just the raw validated data
                Instruction::SetElement {
                    collection: 2,
                    index: 5, // $val key
                    value: 8, // raw data extracted from typed result
                },
            ]);
            match enum_check {
                Some(spec) => instructions.extend([
                    Instruction::CheckConstraint {
                        dest: 10,
                        src: 2,
                        spec,
                        test: false,
                    },
                    Instruction::Return { value: 10 },
                ]),
                // Return the result map
                None => instructions.push(Instruction::Return { value: 2 }),
            }

            FunctionInfo {
                name: constructor_name.clone(),
                namespace: self.current_namespace.clone(),
                arity: 1,
                is_variadic: false,
                param_names: vec!["data".to_string()],
                param_types: vec![0],
                return_type: 0,
                lazy_params: vec![false],
                flow_type: None,
                instructions,
                register_count: 11,
                moves: Vec::new(),
                source: None,
            }
        } else {
            // Unit variant: takes no arguments, returns {$type: "::namespace/Type.Variant"}
            let empty_map_constant = self.program.add_constant(Constant::Val(Val::map_empty()));
            let mut instructions = vec![
                // R0 = empty map for result
                Instruction::LoadConst {
                    dest: 0,
                    constant: empty_map_constant,
                },
                // R1 = $type key
                Instruction::LoadConst {
                    dest: 1,
                    constant: type_key_constant,
                },
                // R2 = full type name
                Instruction::LoadConst {
                    dest: 2,
                    constant: type_name_constant,
                },
                // Set $type field on result map
                Instruction::SetElement {
                    collection: 0,
                    index: 1, // $type key
                    value: 2, // full type name
                },
            ];
            match enum_check {
                Some(spec) => instructions.extend([
                    Instruction::CheckConstraint {
                        dest: 3,
                        src: 0,
                        spec,
                        test: false,
                    },
                    Instruction::Return { value: 3 },
                ]),
                // Return the result map
                None => instructions.push(Instruction::Return { value: 0 }),
            }

            FunctionInfo {
                name: constructor_name.clone(),
                namespace: self.current_namespace.clone(),
                arity: 0,
                is_variadic: false,
                param_names: vec![],
                param_types: vec![],
                return_type: 0,
                lazy_params: vec![],
                flow_type: None,
                instructions,
                register_count: 4,
                moves: Vec::new(),
                source: None,
            }
        };

        self.program.functions.push(function_info);
        // An `Any` payload receives an Err as it is (see `any_payload`).
        if variant
            .type_ref
            .as_deref()
            .and_then(crate::lang::parser::parse_type_annotation)
            .as_ref()
            .is_some_and(Self::holds_a_result)
        {
            self.program.result_params.insert(function_id, vec![true]);
        }

        // Register function in mapping
        self.function_mapping
            .insert(constructor_name.clone(), function_id);
        let arity = if variant.type_ref.is_some() { 1 } else { 0 };
        let arity_key = format!("{}/{}", constructor_name, arity);
        self.function_mapping.insert(arity_key, function_id);

        tracing::trace!(
            "Compiler: Registered variant constructor '{}' with function ID {}",
            constructor_name,
            function_id
        );

        Ok(function_id)
    }

    /// Create a default type constructor for types without explicit constructors
    /// This constructor recursively constructs nested custom types.
    fn create_default_type_constructor(
        &mut self,
        constructor_name: &str,
        type_def: &crate::lang::ast::TypeDef,
    ) -> Result<FunctionId, String> {
        // Create a constructor function that takes a Val::Map and creates a typed object
        let function_id = self.program.functions.len() as FunctionId;

        // For core types, the constructor_name has __compiled suffix, but the type tag should be the base name
        let type_tag_name = if constructor_name.ends_with("__compiled") {
            constructor_name.trim_end_matches("__compiled").to_string()
        } else {
            constructor_name.to_string()
        };

        tracing::trace!(
            "Compiler: Creating default constructor '{}' with type tag '{}' (fields: {:?})",
            constructor_name,
            type_tag_name,
            type_def.fields.as_ref().map(|f| f.len())
        );

        // `where` constraints: a constrained alias checks the value and keeps
        // it a plain base value; a constrained struct checks the value it
        // built, as an alias does whose contents need building. A type
        // declared in a block of a lambda at the top of a namespace has the
        // qualified name of one declared at the top, whose constraints
        // aren't its own.
        let local = self.shares_namespace_name(&type_tag_name);
        let check = if local {
            None
        } else {
            self.constructor_check_constant(&type_tag_name)
        };
        if let Some(check) = check
            && self.is_plain_alias(&type_tag_name)
            && self
                .declared_contents_info(constraint_specs::namespace_of(&type_tag_name), type_def)
                .is_none()
        {
            let data = self.program.add_constant(Constant::Val(Val::from("data")));
            let function_info = FunctionInfo {
                name: constructor_name.to_string(),
                namespace: self.current_namespace.clone(),
                arity: 1,
                is_variadic: false,
                param_names: vec!["data".to_string()],
                param_types: vec![0],
                return_type: 0,
                lazy_params: vec![false],
                flow_type: None,
                instructions: vec![
                    Instruction::LoadVar {
                        dest: 1,
                        var_name: data,
                    },
                    Instruction::CheckConstraint {
                        dest: 0,
                        src: 1,
                        spec: check,
                        test: false,
                    },
                    Instruction::Return { value: 0 },
                ],
                register_count: 2,
                moves: Vec::new(),
                source: None,
            };
            self.program.functions.push(function_info);
            return Ok(function_id);
        }

        // Build type_info constant for ConstructTyped instruction
        // Format: {$type: "TypeName", $fields: {field_name: {$type: "FieldType", ...}, ...}}
        let type_info = self.build_type_info(&type_tag_name, type_def);
        let type_info_constant = self.program.add_constant(Constant::Val(type_info));
        // A type declared in a function body keeps the info of the one of
        // its name declared at the top of the namespace (see
        // `record_type_meta`).
        if type_def.fields.is_some()
            && let Some(crate::lang::bytecode::TypeMeta {
                kind: crate::lang::bytecode::TypeKind::Struct { info },
                ..
            }) = self.program.type_meta.get_mut(&type_tag_name)
            && (!local || info.is_none())
        {
            *info = Some(type_info_constant);
        }

        let function_info = FunctionInfo {
            name: constructor_name.to_string(),
            namespace: self.current_namespace.clone(),
            arity: 1, // Type constructors take one argument (the data map)
            is_variadic: false,
            param_names: vec!["data".to_string()],
            param_types: vec![0], // TypeId 0 as placeholder
            return_type: 0,       // TypeId 0 as placeholder
            lazy_params: vec![false],
            flow_type: None, // Type constructors are not flow functions
            instructions: match check {
                // Construct first, so an arrow from another type fires and
                // a missing field reports as missing, then check the built
                // value.
                Some(check) => vec![
                    Instruction::LoadVar {
                        dest: 1,
                        var_name: self.program.add_constant(Constant::Val(Val::from("data"))),
                    },
                    Instruction::ConstructTyped {
                        dest: 2,
                        src: 1,
                        type_info: type_info_constant,
                    },
                    Instruction::ReturnIfErr { src: 2 },
                    Instruction::CheckConstraint {
                        dest: 0,
                        src: 2,
                        spec: check,
                        test: false,
                    },
                    Instruction::Return { value: 0 },
                ],
                None => vec![
                    // Load the input data (parameter 0) into register 1
                    Instruction::LoadVar {
                        dest: 1,
                        var_name: self.program.add_constant(Constant::Val(Val::from("data"))),
                    },
                    // Use ConstructTyped to recursively construct nested types
                    Instruction::ConstructTyped {
                        dest: 0,
                        src: 1,
                        type_info: type_info_constant,
                    },
                    // Return the typed object
                    Instruction::Return { value: 0 },
                ],
            },
            register_count: 3, // Registers 0 (return), 1 (data), 2 (checked data)
            moves: Vec::new(),
            source: None, // Type constructor without custom fn definitions
        };

        self.program.functions.push(function_info);
        Ok(function_id)
    }

    /// Build type_info Val for ConstructTyped instruction
    /// Format: {
    ///   $type: "TypeName",
    ///   $fields: {field_name: {$type: "FieldType", ...}, ...},
    ///   $checks: {field_name: [kinds, item_kinds, spec], ...},  // Built-in annotations; see `field_check`
    ///   $base: [kinds, item_kinds, spec],  // What a type over a built-in one holds
    ///   $required: ["field1", "field2", ...],
    ///   $all_fields: ["field1", "field2", ...]  // All expected field names for validation
    /// }
    fn build_type_info(&self, type_name: &str, type_def: &crate::lang::ast::TypeDef) -> Val {
        let mut type_info = ValIndexMap::default();
        type_info.insert(Val::from("$type"), Val::from(type_name));

        // Build field type info if this type has fields
        if let Some(ref fields) = type_def.fields {
            let mut fields_info = ValIndexMap::default();
            let mut field_checks = ValIndexMap::default();
            let mut required_fields = Vec::new();
            let mut all_fields = Vec::new();

            for field in fields {
                let field_name = field.name.to_string();

                // Track all field names
                all_fields.push(Val::from(field_name.clone()));

                // Track required fields (non-optional)
                if !Self::type_expr_allows_null(&field.type_expr) {
                    required_fields.push(Val::from(field_name.clone()));
                }

                if let Some(spec) = constraint_specs::plain_field_spec(&field.type_expr) {
                    field_checks.insert(
                        Val::from(field_name.clone()),
                        constraint_specs::field_check(spec),
                    );
                }

                // Check if this field has a custom (non-builtin) type that needs construction
                let field_type_info = self.build_field_type_info_from_expr(&field.type_expr, false);
                if !Self::is_empty_map(&field_type_info) {
                    fields_info.insert(Val::from(field_name), field_type_info);
                }
            }

            if !fields_info.is_empty() {
                type_info.insert(Val::from("$fields"), Val::map(fields_info));
            }

            if !field_checks.is_empty() {
                type_info.insert(Val::from("$checks"), Val::map(field_checks));
            }

            if !required_fields.is_empty() {
                type_info.insert(Val::from("$required"), Val::vec(required_fields));
            }

            // Always set $all_fields (even if empty) to distinguish top-level type_info
            // from nested type references which only have $type
            type_info.insert(Val::from("$all_fields"), Val::vec(all_fields));
        } else {
            // No fields defined - still mark as top-level type_info with empty $all_fields
            type_info.insert(Val::from("$all_fields"), Val::vec(vec![]));
        }

        let namespace = constraint_specs::namespace_of(type_name);
        if let Some(spec) = self.declared_base_spec(namespace, type_def) {
            type_info.insert(Val::from("$base"), constraint_specs::field_check(spec));
            if let Some(contents) = self.declared_contents_info(namespace, type_def) {
                type_info.insert(Val::from("$contents"), contents);
                if self.is_plain_alias(type_name) {
                    type_info.insert(Val::from("$plain"), Val::Bool(true));
                }
            }
        }

        Val::map(type_info)
    }

    fn build_field_type_info_from_expr(&self, type_expr: &TypeExpr, include_builtin: bool) -> Val {
        match type_expr {
            TypeExpr::Union(parts) => {
                let members = parts
                    .iter()
                    .map(|part| self.build_checked_type_info(part))
                    .filter(|info| !Self::is_empty_map(info))
                    .collect::<Vec<_>>();

                if members.is_empty() {
                    return Val::map_empty();
                }

                let mut union_info = ValIndexMap::default();
                union_info.insert(Val::from("$union"), Val::vec(members));
                Val::map(union_info)
            }
            TypeExpr::Optional(inner) => {
                let mut info = self.build_field_type_info_from_expr(inner, true);
                if let Val::Map(map) = &mut info {
                    std::sync::Arc::make_mut(map).insert(Val::from("$optional"), Val::Bool(true));
                }
                info
            }
            TypeExpr::Generic(name, params) if name == "Vec" && params.len() == 1 => {
                let item_type_info = self.build_field_type_info_from_expr(&params[0], false);
                if !Self::is_empty_map(&item_type_info) || include_builtin {
                    let mut vec_info = ValIndexMap::default();
                    vec_info.insert(Val::from("$type"), Val::from("Vec"));
                    if !Self::is_empty_map(&item_type_info) {
                        vec_info.insert(Val::from("$item_type"), item_type_info);
                    }
                    Val::map(vec_info)
                } else {
                    Val::map_empty()
                }
            }
            TypeExpr::Generic(name, params) if name == "Map" => {
                let value_type_info = match params.as_slice() {
                    [_, value] => self.build_field_type_info_from_expr(value, false),
                    _ => Val::map_empty(),
                };
                let builds_values = !Self::is_empty_map(&value_type_info);
                if builds_values || include_builtin {
                    let mut map_info = Self::simple_type_info("Map");
                    if let Val::Map(entries) = &mut map_info {
                        let entries = std::sync::Arc::make_mut(entries);
                        entries.insert(Val::from("$after_records"), Val::Bool(true));
                        if builds_values {
                            entries.insert(Val::from("$value_type"), value_type_info);
                        }
                    }
                    map_info
                } else {
                    Val::map_empty()
                }
            }
            TypeExpr::Builtin(builtin) => self.build_builtin_type_info(builtin, include_builtin),
            TypeExpr::Any => {
                if include_builtin {
                    Self::simple_type_info("Any")
                } else {
                    Val::map_empty()
                }
            }
            TypeExpr::Simple(name) | TypeExpr::Named(name) => {
                if Self::is_builtin_type_name(name) {
                    if include_builtin {
                        // A `Result` holds any value: an Ok, an Err, or a
                        // plain one, which reads as an Ok.
                        Self::simple_type_info(if name == "Result" { "Any" } else { name })
                    } else {
                        Val::map_empty()
                    }
                } else if self.names_constrained_alias(name) {
                    // A refinement of a record, an enum or a type over a
                    // built-in one (`d: Draft where …`) builds a value of
                    // that type; its constraint is checked once it's built.
                    if let Some(target) = self.refinement_target(name) {
                        return self.build_field_type_info_from_expr(&target, include_builtin);
                    }
                    // A constrained alias's values stay plain base values; the
                    // constructor's constraint check already validated them.
                    // Its constructor is still what builds their contents.
                    if self.builds_declared_contents(name) {
                        let mut info = self.build_custom_type_info(name);
                        if let Val::Map(entries) = &mut info {
                            std::sync::Arc::make_mut(entries)
                                .insert(Val::from("$plain"), Val::Bool(true));
                        }
                        info
                    } else if include_builtin {
                        Self::simple_type_info("Any")
                    } else {
                        Val::map_empty()
                    }
                } else {
                    self.build_custom_type_info(name)
                }
            }
            TypeExpr::Literal(lit) => {
                let mut type_info = ValIndexMap::default();
                type_info.insert(Val::from("$literal"), Val::from(lit.to_string()));
                Val::map(type_info)
            }
            // `Result<T, E>` holds what a `Result` does.
            TypeExpr::Generic(name, _) => self
                .build_field_type_info_from_expr(&TypeExpr::Named(name.clone()), include_builtin),
        }
    }

    /// Type info for a value no field's `$checks` entry describes: a union
    /// member or an enum payload. A union may mix built-in and constructed
    /// members, so its checks must follow the member selected by construction.
    fn build_checked_type_info(&self, type_expr: &TypeExpr) -> Val {
        let mut info = self.build_field_type_info_from_expr(type_expr, true);
        if let Some(spec) = constraint_specs::plain_field_spec(type_expr)
            && let Val::Map(entries) = &mut info
            && let Some(Val::Str(type_name)) = entries.get(&Val::from("$type"))
        {
            let check = crate::val!({
                "boundary": "constructor",
                "declared-type": type_name.as_ref(),
                "type": spec
            });
            std::sync::Arc::make_mut(entries).insert(Val::from("$check"), check);
        }
        info
    }

    fn build_builtin_type_info(&self, builtin: &BuiltinType, include_builtin: bool) -> Val {
        if !include_builtin {
            return Val::map_empty();
        }

        Self::simple_type_info(&builtin.to_string())
    }

    fn build_custom_type_info(&self, type_name: &str) -> Val {
        let (qualified_name, _found) = self.resolve_type_path(type_name);

        let mut type_info = ValIndexMap::default();
        if self.is_constructed_type(&qualified_name) {
            type_info.insert(Val::from("$constructed"), Val::Bool(true));
        }
        if self.is_closed_enum(&qualified_name) {
            type_info.insert(Val::from("$closed"), Val::Bool(true));
        }
        type_info.insert(Val::from("$type"), Val::from(qualified_name));
        Val::map(type_info)
    }

    fn simple_type_info(type_name: &str) -> Val {
        let mut type_info = ValIndexMap::default();
        type_info.insert(Val::from("$type"), Val::from(type_name));
        Val::map(type_info)
    }

    pub(super) fn type_expr_allows_null(type_expr: &TypeExpr) -> bool {
        match type_expr {
            TypeExpr::Optional(_) => true,
            TypeExpr::Union(parts) => parts.iter().any(Self::type_expr_allows_null),
            TypeExpr::Literal(crate::lang::ast::LiteralType::Null) => true,
            TypeExpr::Builtin(BuiltinType::Null) => true,
            TypeExpr::Simple(name) | TypeExpr::Named(name) => name == "Null",
            _ => false,
        }
    }

    /// Check if a type name is a builtin type
    fn is_builtin_type_name(type_name: &str) -> bool {
        matches!(
            type_name,
            "Str"
                | "String"
                | "Int"
                | "Integer"
                | "Dec"
                | "Number"
                | "Bool"
                | "Boolean"
                | "Null"
                | "Vec"
                | "Map"
                | "Byte"
                | "Bytes"
                | "Any"
                | "Result"
        )
    }

    /// Whether a field or payload of this type keeps a Result it's given: one
    /// that is `Any`, `Result`, `Result<T, E>`, or may be one of them. Each of
    /// them holds any value.
    fn holds_a_result(type_expr: &TypeExpr) -> bool {
        match type_expr {
            TypeExpr::Any => true,
            TypeExpr::Simple(name) | TypeExpr::Named(name) | TypeExpr::Generic(name, _) => {
                matches!(name.as_str(), "Any" | "Result")
            }
            TypeExpr::Optional(inner) => Self::holds_a_result(inner),
            TypeExpr::Union(members) => members.iter().any(Self::holds_a_result),
            TypeExpr::Builtin(_) | TypeExpr::Literal(_) => false,
        }
    }

    /// Check if a Val is an empty map
    fn is_empty_map(val: &Val) -> bool {
        matches!(val, Val::Map(m) if m.is_empty())
    }

    /// Compile a MapWithSpread value: start with an empty map, merge spreads and
    /// assoc base entries in insertion order.
    /// Compile the value of a map literal's entry into a register: an
    /// expression, a call, a literal holding either, or a constant.
    fn compile_map_entry_value(&mut self, value: &Val) -> Result<RegisterId, String> {
        if let Val::Box(b) = value {
            if let Some(ast_node) = b.as_any().downcast_ref::<crate::lang::ast::AstNode>() {
                return self.compile_value(&ast_node.0);
            }
            if let Some(fn_call) = b.as_any().downcast_ref::<crate::lang::ast::FnCall>() {
                return self.compile_function_call(fn_call);
            }
        } else if Self::val_contains_boxed_nodes(value) {
            let val_reg = self.allocate_register();
            self.compile_literal_value(value, val_reg)?;
            return Ok(val_reg);
        }
        let val_reg = self.allocate_register();
        let val_constant = self.program.add_constant(Constant::Val(value.clone()));
        self.emit_instruction(Instruction::LoadConst {
            dest: val_reg,
            constant: val_constant,
        });
        Ok(val_reg)
    }

    /// Whether a map literal of `entries` builds with one `MakeMap`.
    fn builds_with_make_map(entries: &ValIndexMap) -> bool {
        !entries.is_empty() && entries.len() <= usize::from(u16::MAX)
    }

    /// Build the map literal `entries` in `dest_reg`, which the caller
    /// allocated first: each key and value compiled in order, as the
    /// literal reads, then moved into consecutive registers for one
    /// `MakeMap`, which builds the map at its full size.
    fn compile_map_entries(
        &mut self,
        dest_reg: RegisterId,
        entries: &ValIndexMap,
    ) -> Result<(), String> {
        let count = u16::try_from(entries.len())
            .map_err(|_| format!("Map literal has too many entries: {}", entries.len()))?;
        let mut regs = Vec::with_capacity(2 * entries.len());
        for (key, value) in entries.iter() {
            let key_reg = self.allocate_register();
            let key_constant = self.program.add_constant(Constant::Val(key.clone()));
            self.emit_instruction(Instruction::LoadConst {
                dest: key_reg,
                constant: key_constant,
            });
            regs.push(key_reg);
            regs.push(self.compile_map_entry_value(value)?);
        }
        // Moving each register down to its place, in order, overwrites only
        // registers already read when every one is at or above its place;
        // otherwise the entries go to registers of their own.
        let first = regs[0];
        let in_order = regs
            .iter()
            .enumerate()
            .all(|(i, &reg)| reg >= first + i as RegisterId);
        let entries_start = if in_order {
            first
        } else {
            let start = self.allocate_register();
            for _ in 1..regs.len() {
                self.allocate_register();
            }
            start
        };
        for (i, &reg) in regs.iter().enumerate() {
            let target = entries_start + i as RegisterId;
            if reg != target {
                self.emit_instruction(Instruction::Move {
                    dest: target,
                    src: reg,
                });
            }
        }
        self.emit_instruction(Instruction::MakeMap {
            dest: dest_reg,
            entries_start,
            count,
        });
        Ok(())
    }

    fn compile_map_with_spread(
        &mut self,
        base_entries: &ValIndexMap,
        spread_entries: &[(usize, Value)],
    ) -> Result<RegisterId, String> {
        let dest_reg = self.allocate_register();

        if spread_entries.is_empty() && Self::builds_with_make_map(base_entries) {
            self.compile_map_entries(dest_reg, base_entries)?;
            return Ok(dest_reg);
        }

        // Start with an empty map
        let empty_map_constant = self.program.add_constant(Constant::Val(Val::map_empty()));
        self.emit_instruction(Instruction::LoadConst {
            dest: dest_reg,
            constant: empty_map_constant,
        });

        if let [(0, source)] = spread_entries
            && self.replaces_what_it_reads(source, base_entries)
        {
            self.compile_replacing_spread(dest_reg, empty_map_constant, source, base_entries)?;
            return Ok(dest_reg);
        }

        // Build a combined sequence of operations ordered by insertion index.
        // spread_entries carry their original insertion index; base_entries are
        // interleaved at the positions *not* occupied by spreads.
        let total = base_entries.len() + spread_entries.len();
        let spread_positions: std::collections::BTreeMap<usize, &Value> = spread_entries
            .iter()
            .map(|(idx, val)| (*idx, val))
            .collect();

        let mut base_iter = base_entries.iter();

        for i in 0..total {
            if let Some(spread_val) = spread_positions.get(&i) {
                // Evaluate spread value and merge into dest
                let spread_reg = self.compile_value(spread_val)?;
                self.emit_instruction(Instruction::MergeMaps {
                    dest: dest_reg,
                    source: spread_reg,
                });
            } else if let Some((key, value)) = base_iter.next() {
                // Compile key
                let key_reg = self.allocate_register();
                let key_constant = self.program.add_constant(Constant::Val(key.clone()));
                self.emit_instruction(Instruction::LoadConst {
                    dest: key_reg,
                    constant: key_constant,
                });

                // Compile value (may contain boxed AST nodes)
                let value_reg = if let Val::Box(b) = value {
                    if let Some(ast_node) = b.as_any().downcast_ref::<crate::lang::ast::AstNode>() {
                        self.compile_value(&ast_node.0)?
                    } else if let Some(fn_call) =
                        b.as_any().downcast_ref::<crate::lang::ast::FnCall>()
                    {
                        self.compile_function_call(fn_call)?
                    } else {
                        let val_reg = self.allocate_register();
                        let val_constant = self.program.add_constant(Constant::Val(value.clone()));
                        self.emit_instruction(Instruction::LoadConst {
                            dest: val_reg,
                            constant: val_constant,
                        });
                        val_reg
                    }
                } else if Self::val_contains_boxed_nodes(value) {
                    let val_reg = self.allocate_register();
                    self.compile_literal_value(value, val_reg)?;
                    val_reg
                } else {
                    let val_reg = self.allocate_register();
                    let val_constant = self.program.add_constant(Constant::Val(value.clone()));
                    self.emit_instruction(Instruction::LoadConst {
                        dest: val_reg,
                        constant: val_constant,
                    });
                    val_reg
                };

                self.emit_instruction(Instruction::SetElement {
                    collection: dest_reg,
                    index: key_reg,
                    value: value_reg,
                });
            }
        }

        Ok(dest_reg)
    }

    /// Whether an entry of `{...source, entries}` is computed from the one it
    /// replaces (`{...a, items: concat(a.items, [x])}`), where `source` is a
    /// variable that is the same value after the entries as before them.
    fn replaces_what_it_reads(&self, source: &Value, entries: &ValIndexMap) -> bool {
        use crate::lang::ast::DeepPath;
        let Value::Ref(Ref::Var(source)) = source else {
            return false;
        };
        let name = source.var.sym.name();
        if source.var.deep_path.is_some()
            || source.var.deep_set.is_some()
            || !self.is_local_name(name)
        {
            return false;
        }
        let mut replaces = false;
        let mut rebinds = false;
        for (key, value) in entries.iter() {
            constraint_checks::walk_val(value, &mut |value| {
                local_names::bindings(value, &mut |target, _| {
                    rebinds |= target.var.sym.name() == name;
                });
                let Value::Ref(Ref::Var(read)) = value else {
                    return;
                };
                let mut path = read.var.deep_path.as_ref();
                while let Some(DeepPath::Chain(first, _)) = path {
                    path = Some(first);
                }
                replaces |= read.var.sym.name() == name
                    && matches!((path, key),
                        (Some(DeepPath::Key(read)), Val::Str(key)) if **read == **key);
            });
        }
        replaces && !rebinds
    }

    /// Build `{...source, entries}` in `dest_reg`, which holds the empty map
    /// `empty_map_constant`, with the entries computed before the spread. The
    /// map would otherwise hold the source's `items` while the new one is
    /// made from it, and so have it copied (`replaces_what_it_reads`).
    fn compile_replacing_spread(
        &mut self,
        dest_reg: RegisterId,
        empty_map_constant: ConstantId,
        source: &Value,
        entries: &ValIndexMap,
    ) -> Result<(), String> {
        // A source that can't be spread fails before the entries run.
        let checked_reg = self.compile_value(source)?;
        self.emit_instruction(Instruction::MergeMaps {
            dest: dest_reg,
            source: checked_reg,
        });
        self.emit_instruction(Instruction::LoadConst {
            dest: dest_reg,
            constant: empty_map_constant,
        });
        let mut value_regs = Vec::with_capacity(entries.len());
        for value in entries.values() {
            value_regs.push(self.compile_map_entry_value(value)?);
        }
        // `moves::part_replaced` relies on the order from here on.
        let source_reg = self.compile_value(source)?;
        self.emit_instruction(Instruction::MergeMaps {
            dest: dest_reg,
            source: source_reg,
        });
        for (key, value_reg) in entries.keys().zip(value_regs) {
            let key_reg = self.allocate_register();
            let key_constant = self.program.add_constant(Constant::Val(key.clone()));
            self.emit_instruction(Instruction::LoadConst {
                dest: key_reg,
                constant: key_constant,
            });
            self.emit_instruction(Instruction::SetElement {
                collection: dest_reg,
                index: key_reg,
                value: value_reg,
            });
        }
        Ok(())
    }

    /// Compile a template literal like `"Hello ${name}"`
    fn compile_template_literal(
        &mut self,
        template: &crate::lang::ast::TemplateLiteral,
    ) -> Result<RegisterId, String> {
        tracing::trace!(
            "Compiler: Compiling template literal with {} parts",
            template.parts.len()
        );

        // Compile each part into a register
        let mut part_registers = Vec::new();

        for part in &template.parts {
            match part {
                crate::lang::ast::TemplatePart::Text(text) => {
                    // Compile text as a string constant
                    let reg = self.allocate_register();
                    let constant_id = self
                        .program
                        .add_constant(Constant::Val(Val::from(text.clone())));
                    self.emit_instruction(Instruction::LoadConst {
                        dest: reg,
                        constant: constant_id,
                    });
                    part_registers.push(reg);
                }
                crate::lang::ast::TemplatePart::Expression(expr) => {
                    // Compile the expression and add it to the parts
                    let expr_reg = self.compile_value(expr.as_ref())?;
                    part_registers.push(expr_reg);
                }
            }
        }

        // Use TemplateInterpolate instruction to combine all parts
        let dest_reg = if part_registers.is_empty() {
            // Empty template literal
            let dest_reg = self.allocate_register();
            let constant_id = self.program.add_constant(Constant::Val(Val::from("")));
            self.emit_instruction(Instruction::LoadConst {
                dest: dest_reg,
                constant: constant_id,
            });
            dest_reg
        } else {
            self.emit_template_interpolate(&part_registers)
        };

        tracing::trace!(
            "Compiler: Compiled template literal with {} parts",
            part_registers.len()
        );

        Ok(dest_reg)
    }

    /// Compile a type implementation
    /// When a type implementation arrow targets a dotted variant
    /// (e.g. `Bird -> Animal.Bird`), the parent enum's `TypeRef`
    /// constant probably does not yet know about that variant, and
    /// no `Animal.Bird` constructor function has been emitted. This
    /// helper extends the existing `TypeRef` constant in place and
    /// emits a variant constructor so the synthesized wrap function
    /// body — `Animal.Bird($src)` — resolves and dispatches at
    /// runtime exactly like a declared variant.
    fn ensure_arrow_variant_registered(
        &mut self,
        target_type: &str,
        source_type: &str,
    ) -> Result<(), String> {
        let Some((enum_path, variant_name)) = target_type.rsplit_once('.') else {
            return Ok(());
        };

        // A qualified enum may name its namespace by an alias
        // (`Extra -> ::k/Kind.Extra`).
        let enum_full = if enum_path.starts_with("::") {
            self.resolve_type_path(enum_path).0
        } else {
            format!("{}/{}", self.current_namespace, enum_path)
        };

        let named = |tr: &crate::lang::refs::TypeRef| tr.name == enum_full;
        let suffixed =
            |tr: &crate::lang::refs::TypeRef| tr.name.ends_with(&format!("/{}", enum_path));
        let find = |matches: &dyn Fn(&crate::lang::refs::TypeRef) -> bool| {
            self.program.constants.iter().find_map(|c| match c {
                Constant::VariantTypeRef(tr) if matches(tr) => Some(tr.name.clone()),
                _ => None,
            })
        };
        let Some(existing_name) = find(&named).or_else(|| find(&suffixed)) else {
            return Ok(());
        };

        // Every TypeRef constant for the enum learns the variant: besides
        // the declaration's, a core enum gets one wherever another namespace
        // names it (those already list the variants arrows enroll).
        let (resolved_source, _) = self.resolve_type_path(source_type);
        for c in self.program.constants.iter_mut() {
            if let Constant::VariantTypeRef(tr) = c
                && tr.name == existing_name
                && !tr.variants.contains_key(variant_name)
            {
                // In place: copying the table for each arrow took time
                // quadratic in the enum's variants.
                std::sync::Arc::make_mut(&mut tr.variants)
                    .insert(variant_name.to_string(), Some(resolved_source.clone()));
            }
        }

        if self
            .function_mapping
            .contains_key(&format!("{}.{}", existing_name, variant_name))
        {
            return Ok(());
        }

        let synthesized_variant = crate::lang::ast::VariantDef {
            name: crate::lang::ast::Sym::String(variant_name.to_string()),
            type_ref: Some(source_type.to_string()),
        };
        self.compile_variant_constructor(&existing_name, &synthesized_variant)?;

        Ok(())
    }

    /// The qualified path an arrow's target registers under. A dotted target
    /// (`Animal.Bird`) resolves its enum and keeps the variant.
    fn resolve_arrow_target(&self, target_type: &str) -> String {
        match target_type.rsplit_once('.') {
            Some((enum_path, variant)) if !target_type.starts_with("::") => {
                format!("{}.{}", self.resolve_type_path(enum_path).0, variant)
            }
            _ => self.resolve_type_path(target_type).0,
        }
    }

    fn compile_type_implementation(
        &mut self,
        type_impl: &crate::lang::ast::TypeImplementation,
    ) -> Result<RegisterId, String> {
        tracing::trace!(
            "Compiler: Compiling type implementation {} -> {}",
            type_impl.source_type,
            type_impl.target_type
        );

        // For dotted targets like `Animal.Bird`, ensure the parent
        // enum's TypeRef knows about the variant and a constructor
        // function exists *before* we compile the (possibly
        // synthesized) wrap function body that calls `Animal.Bird($src)`.
        self.ensure_arrow_variant_registered(&type_impl.target_type, &type_impl.source_type)?;

        // Type implementations define how one type converts to another
        // For now, compile the implementation function and store it
        let impl_reg = self.compile_value(&type_impl.implementation)?;

        // Register the type implementation in the appropriate scope.
        // Resolve both ends of the arrow through declaration-site scope (local
        // declaration, import/alias, core auto-import). Registering the
        // resolved qualified names is what keeps two namespaces'
        // same-short-named types from colliding in the global registry: a
        // short name only means something in the scope that declared the
        // arrow, so the registry must not be keyed by it.
        let (qualified_source, _source_found) = self.resolve_type_path(&type_impl.source_type);
        let qualified_target = self.resolve_arrow_target(&type_impl.target_type);
        let key_resolved = (qualified_source.clone(), qualified_target.clone());
        let impl_name = format!(
            "impl_{}_{}",
            type_impl.source_type,
            type_impl.target_type.replace("/", "_").replace("::", "_")
        );
        // Register the implementation under its namespace-qualified name.
        // The impl function is compiled into the declaring namespace, so a
        // bare name only resolves for callers in that namespace (or via the
        // bare function_mapping entries, which do not survive bytecode-cache
        // restoration across compilation units). Dispatch calls
        // execute_function_call_by_qualified_name, which handles qualified
        // names in every unit.
        let qualified_impl_name = format!("{}/{}", self.current_namespace, impl_name);

        // Handle type implementations based on scope
        // Use current_function_name instead of params - a zero-arg function is still a function scope!
        let is_function_scope = self.in_function_body();

        if is_function_scope {
            tracing::trace!(
                "Compiler: Registering function-scoped type implementation: {:?} -> {}",
                key_resolved,
                impl_name
            );

            // For function-scoped implementations, we need to emit bytecode instructions
            // that will register the implementation in the VM's current scope when executed
            let source_type_id = self.program.add_string_ref(qualified_source.clone());
            let target_type_id = self.program.add_string_ref(qualified_target.clone());
            let impl_name_id = self.program.add_string_ref(qualified_impl_name.clone());
            self.emit_instruction(
                crate::lang::bytecode::Instruction::RegisterLocalImplementation {
                    source_type: source_type_id,
                    target_type: target_type_id,
                    implementation_function_name: impl_name_id,
                },
            );
        } else {
            tracing::trace!(
                "Compiler: Registering namespace-scoped type implementation: {:?} -> {}",
                key_resolved,
                impl_name
            );

            // Register under the scope-resolved qualified names only. No
            // short-name key: the runtime registry is global, and a bare type
            // name is only meaningful in the declaring scope.
            self.type_implementations
                .insert(key_resolved.clone(), qualified_impl_name.clone());
        }

        // Also register as a function mapping in the current namespace so VM can call it by name
        // Compile the implementation under a qualified name
        let qualified_name = qualified_impl_name;
        if let crate::lang::ast::Value::Fn(fn_defs_vec) = &type_impl.implementation {
            // Value::Fn can contain multiple arities; compile each
            for fn_def in fn_defs_vec {
                // Type implementations don't have Var source, use None
                let function_id =
                    self.compile_function_definition_and_get_id(&qualified_name, fn_def, None)?;
                // Map name and arity
                self.function_mapping
                    .insert(qualified_name.clone(), function_id);
                let arity = fn_def.args.args.len();
                self.function_mapping
                    .insert(format!("{}/{}", qualified_name, arity), function_id);
                // Also map the unqualified impl name to help local resolution
                self.function_mapping
                    .entry(impl_name.clone())
                    .or_insert(function_id);
                self.function_mapping
                    .entry(format!("{}/{}", impl_name, arity))
                    .or_insert(function_id);
            }
        }

        // Store the implementation as a variable so VM can find it via unified lookup
        tracing::trace!(
            "Compiler: Storing implementation variable '{}' in namespace '{}'",
            impl_name,
            self.current_namespace
        );
        self.store_variable(&impl_name, impl_reg);

        tracing::trace!(
            "Compiler: Registered type implementation {} -> {}",
            type_impl.source_type,
            type_impl.target_type
        );

        Ok(impl_reg)
    }

    /// Recursively check if a Val contains any boxed AstNodes or FnCalls that need compilation
    fn val_contains_boxed_nodes(val: &Val) -> bool {
        match val {
            Val::Box(b) => {
                b.as_any()
                    .downcast_ref::<crate::lang::ast::AstNode>()
                    .is_some()
                    || b.as_any()
                        .downcast_ref::<crate::lang::ast::FnCall>()
                        .is_some()
            }
            Val::Map(map) => map.values().any(Self::val_contains_boxed_nodes),
            Val::Vec(vec) => vec.iter().any(Self::val_contains_boxed_nodes),
            _ => false,
        }
    }

    /// Compile a literal value
    fn compile_literal_value(&mut self, val: &Val, dest_reg: RegisterId) -> Result<(), String> {
        // Check if this value contains boxed AstNodes that need to be compiled
        match val {
            Val::Map(map) => {
                // Recursively check if the map contains any boxed AstNodes or FnCalls
                let has_boxed_nodes = map.values().any(Self::val_contains_boxed_nodes);

                if has_boxed_nodes && Self::builds_with_make_map(map) {
                    return self.compile_map_entries(dest_reg, map);
                }
                if has_boxed_nodes {
                    // This map has boxed AST nodes - compile dynamically
                    tracing::trace!(
                        "Compiler: Map literal contains boxed AST nodes, compiling dynamically"
                    );

                    // Create an empty map
                    let empty_map_constant =
                        self.program.add_constant(Constant::Val(Val::map_empty()));
                    self.emit_instruction(Instruction::LoadConst {
                        dest: dest_reg,
                        constant: empty_map_constant,
                    });

                    // For each key-value pair, compile the value and set it in the map
                    for (key, value) in map.iter() {
                        let key_reg = self.allocate_register();
                        let key_constant = self.program.add_constant(Constant::Val(key.clone()));
                        self.emit_instruction(Instruction::LoadConst {
                            dest: key_reg,
                            constant: key_constant,
                        });

                        let value_reg = if let Val::Box(b) = value {
                            if let Some(ast_node) =
                                b.as_any().downcast_ref::<crate::lang::ast::AstNode>()
                            {
                                // Compile the AST node
                                self.compile_value(&ast_node.0)?
                            } else if let Some(fn_call) =
                                b.as_any().downcast_ref::<crate::lang::ast::FnCall>()
                            {
                                // Compile the function call
                                self.compile_function_call(fn_call)?
                            } else {
                                // Other boxed value - store as constant
                                let val_reg = self.allocate_register();
                                let val_constant =
                                    self.program.add_constant(Constant::Val(value.clone()));
                                self.emit_instruction(Instruction::LoadConst {
                                    dest: val_reg,
                                    constant: val_constant,
                                });
                                val_reg
                            }
                        } else if Self::val_contains_boxed_nodes(value) {
                            // Nested map/vec with boxed nodes - compile recursively
                            let val_reg = self.allocate_register();
                            self.compile_literal_value(value, val_reg)?;
                            val_reg
                        } else {
                            // Regular value - store as constant
                            let val_reg = self.allocate_register();
                            let val_constant =
                                self.program.add_constant(Constant::Val(value.clone()));
                            self.emit_instruction(Instruction::LoadConst {
                                dest: val_reg,
                                constant: val_constant,
                            });
                            val_reg
                        };

                        // Set the element in the map
                        self.emit_instruction(Instruction::SetElement {
                            collection: dest_reg,
                            index: key_reg,
                            value: value_reg,
                        });
                    }

                    return Ok(());
                }

                // No boxed nodes - store as constant
                let constant_id = self.program.add_constant(Constant::Val(val.clone()));
                self.emit_instruction(Instruction::LoadConst {
                    dest: dest_reg,
                    constant: constant_id,
                });
                Ok(())
            }
            Val::Vec(vec) => {
                // Recursively check if the vector contains any boxed AstNodes or FnCalls
                let has_boxed_nodes = vec.iter().any(Self::val_contains_boxed_nodes);

                if has_boxed_nodes {
                    // This vector has boxed AST nodes - compile dynamically
                    tracing::trace!(
                        "Compiler: Vector literal contains boxed AST nodes, compiling dynamically"
                    );

                    // Compile all elements into consecutive registers
                    // Track which elements are spread (VariadicExpansion)
                    let elements_start = self.allocate_register();
                    let mut element_regs = Vec::new();
                    let mut spread_mask: u64 = 0;

                    for (i, value) in vec.iter().enumerate() {
                        let (value_reg, is_spread) = if let Val::Box(b) = value {
                            if let Some(ast_node) =
                                b.as_any().downcast_ref::<crate::lang::ast::AstNode>()
                            {
                                // Check if the AST node is a VariadicExpansion
                                let is_spread = matches!(
                                    &ast_node.0,
                                    Value::VariadicExpansion(_) | Value::Spread(_)
                                );
                                // Compile the AST node
                                (self.compile_value(&ast_node.0)?, is_spread)
                            } else if let Some(fn_call) =
                                b.as_any().downcast_ref::<crate::lang::ast::FnCall>()
                            {
                                // Compile the function call
                                (self.compile_function_call(fn_call)?, false)
                            } else {
                                // Other boxed value - store as constant
                                let val_reg = self.allocate_register();
                                let val_constant =
                                    self.program.add_constant(Constant::Val(value.clone()));
                                self.emit_instruction(Instruction::LoadConst {
                                    dest: val_reg,
                                    constant: val_constant,
                                });
                                (val_reg, false)
                            }
                        } else if Self::val_contains_boxed_nodes(value) {
                            // Nested map/vec with boxed nodes - compile recursively
                            let val_reg = self.allocate_register();
                            self.compile_literal_value(value, val_reg)?;
                            (val_reg, false)
                        } else {
                            // Regular value - store as constant
                            let val_reg = self.allocate_register();
                            let val_constant =
                                self.program.add_constant(Constant::Val(value.clone()));
                            self.emit_instruction(Instruction::LoadConst {
                                dest: val_reg,
                                constant: val_constant,
                            });
                            (val_reg, false)
                        };
                        if is_spread {
                            spread_mask |= Self::spread_bit(i)?;
                        }
                        element_regs.push(value_reg);
                    }

                    // Move elements to consecutive registers starting at elements_start
                    for (i, elem_reg) in element_regs.iter().enumerate() {
                        let target_reg = elements_start + i as RegisterId;
                        if *elem_reg != target_reg {
                            self.emit_instruction(Instruction::Move {
                                dest: target_reg,
                                src: *elem_reg,
                            });
                        }
                    }

                    // Create vector from elements
                    // Use MakeVecWithSpread if any elements need spreading
                    Self::check_literal_len(vec.len(), spread_mask)?;
                    if spread_mask != 0 {
                        self.emit_instruction(Instruction::MakeVecWithSpread {
                            dest: dest_reg,
                            elements_start,
                            count: vec.len() as u16,
                            spread_mask,
                        });
                        tracing::trace!(
                            "Compiler: Created Vec with spread (spread_mask: {:b})",
                            spread_mask
                        );
                    } else {
                        self.emit_instruction(Instruction::MakeVec {
                            dest: dest_reg,
                            elements_start,
                            count: vec.len() as u16,
                        });
                    }

                    return Ok(());
                }

                // No boxed nodes - store as constant
                let constant_id = self.program.add_constant(Constant::Val(val.clone()));
                self.emit_instruction(Instruction::LoadConst {
                    dest: dest_reg,
                    constant: constant_id,
                });
                Ok(())
            }
            _ => {
                // For other value types, store as constant
                // Strings are just strings, even if they look like "::namespace/function" or "$variable"
                let constant_id = self.program.add_constant(Constant::Val(val.clone()));
                self.emit_instruction(Instruction::LoadConst {
                    dest: dest_reg,
                    constant: constant_id,
                });
                Ok(())
            }
        }
    }

    /// Compile deep path access (like colors.red or data.users[0].name)
    fn compile_deep_path_access(
        &mut self,
        base_reg: RegisterId,
        deep_path: &crate::lang::ast::DeepPath,
    ) -> Result<RegisterId, String> {
        self.compile_deep_path_recursive(base_reg, deep_path)
    }

    /// Recursively compile deep path access
    fn compile_deep_path_recursive(
        &mut self,
        current_reg: RegisterId,
        deep_path: &crate::lang::ast::DeepPath,
    ) -> Result<RegisterId, String> {
        match deep_path {
            crate::lang::ast::DeepPath::Key(key) => {
                // Map key access: obj.key
                let result_reg = self.allocate_register();
                let key_constant = self
                    .program
                    .add_constant(Constant::Val(Val::from(key.clone())));

                self.emit_instruction(Instruction::DotAccess {
                    dest: result_reg,
                    object: current_reg,
                    property: key_constant,
                });

                Ok(result_reg)
            }
            crate::lang::ast::DeepPath::Index(index) => {
                // Vector index access: obj[index], or a Map's Int key
                let result_reg = self.allocate_register();
                let index_constant = self.index_constant(*index);

                self.emit_instruction(Instruction::DotAccess {
                    dest: result_reg,
                    object: current_reg,
                    property: index_constant,
                });

                Ok(result_reg)
            }
            crate::lang::ast::DeepPath::DynamicIndex(var_name) => {
                // Dynamic index access: obj[var] where var holds the index/key
                // First load the variable containing the index/key
                let index_reg = self.allocate_register();
                let var_constant = self
                    .program
                    .add_constant(Constant::Val(Val::from(var_name.clone())));

                self.emit_instruction(Instruction::LoadVar {
                    dest: index_reg,
                    var_name: var_constant,
                });

                // Use DynamicDotAccess instruction for runtime index resolution
                let result_reg = self.allocate_register();
                self.emit_instruction(Instruction::DynamicDotAccess {
                    dest: result_reg,
                    object: current_reg,
                    property: index_reg,
                });

                Ok(result_reg)
            }
            crate::lang::ast::DeepPath::Chain(left, right) => {
                // Chained access: obj.key1.key2 or obj[0].key
                let intermediate_reg = self.compile_deep_path_recursive(current_reg, left)?;
                self.compile_deep_path_recursive(intermediate_reg, right)
            }
            crate::lang::ast::DeepPath::Append => {
                // Append is only valid for setting, not for reading
                // Return the current register (this shouldn't normally be reached)
                Ok(current_reg)
            }
        }
    }

    /// Compile deep set assignment (e.g., hot.db.uri "value")
    fn compile_deep_set_assignment(
        &mut self,
        var_name: &str,
        deep_path: &crate::lang::ast::DeepPath,
        value_reg: RegisterId,
    ) -> Result<(), String> {
        tracing::trace!(
            "Compiler: Compiling deep set assignment for '{}' with path {:?}",
            var_name,
            deep_path
        );

        // 1. Load the existing variable (or create default if it doesn't exist)
        let base_reg = self.allocate_register();
        let var_name_constant = self
            .program
            .add_constant(Constant::Val(Val::from(var_name.to_string())));

        // A leading literal index or append establishes a Vec root. A dynamic
        // selector is ambiguous, so its collection must already exist.
        if Self::deep_path_starts_with_dynamic_index(deep_path) {
            self.emit_instruction(Instruction::LoadVar {
                dest: base_reg,
                var_name: var_name_constant,
            });
        } else {
            let default_val = if Self::deep_path_starts_with_literal_vector_selector(deep_path) {
                Val::vec_empty()
            } else {
                Val::map_empty()
            };
            let default_constant = self.program.add_constant(Constant::Val(default_val));
            self.emit_instruction(Instruction::LoadVarOrDefault {
                dest: base_reg,
                var_name: var_name_constant,
                default_value: default_constant,
            });
        }

        // 2. Set the deep property on the loaded/default variable
        self.compile_deep_set_recursive(base_reg, deep_path, value_reg)?;

        // 3. Store the modified variable back
        self.store_variable(var_name, base_reg);

        Ok(())
    }

    /// Recursively compile deep set operations
    fn compile_deep_set_recursive(
        &mut self,
        base_reg: RegisterId,
        deep_path: &crate::lang::ast::DeepPath,
        value_reg: RegisterId,
    ) -> Result<(), String> {
        tracing::trace!(
            "Compiler: compile_deep_set_recursive called with path: {:?}",
            deep_path
        );
        match deep_path {
            crate::lang::ast::DeepPath::Key(key) => {
                // Simple key assignment: obj.key = value
                let key_constant = self
                    .program
                    .add_constant(Constant::Val(Val::from(key.clone())));

                self.emit_instruction(Instruction::DotSet {
                    object: base_reg,
                    property: key_constant,
                    value: value_reg,
                    back: false,
                });

                Ok(())
            }
            crate::lang::ast::DeepPath::Index(index) => {
                // Vector index assignment: obj[index] = value
                let index_constant = self.index_constant(*index);

                self.emit_instruction(Instruction::DotSet {
                    object: base_reg,
                    property: index_constant,
                    value: value_reg,
                    back: false,
                });

                Ok(())
            }
            crate::lang::ast::DeepPath::DynamicIndex(var_name) => {
                // Dynamic index assignment: obj[var] = value
                // Load the variable containing the index
                let index_reg = self.allocate_register();
                let var_constant = self
                    .program
                    .add_constant(Constant::Val(Val::from(var_name.clone())));

                self.emit_instruction(Instruction::LoadVar {
                    dest: index_reg,
                    var_name: var_constant,
                });

                // Use DynamicDotSet for runtime index assignment
                self.emit_instruction(Instruction::DynamicDotSet {
                    object: base_reg,
                    property: index_reg,
                    value: value_reg,
                    back: false,
                });

                Ok(())
            }
            crate::lang::ast::DeepPath::Append => {
                // Vector append: obj[] = value (pushes value to the end of the vector)
                self.emit_instruction(Instruction::VecAppend {
                    vec: base_reg,
                    value: value_reg,
                });

                Ok(())
            }
            crate::lang::ast::DeepPath::Chain(left, right) => {
                // Chained assignment: obj.key1.key2 = value. Read the first
                // part, set the rest of the path in it, and write it back.
                // Reading the parent of the last part instead would read each
                // part above it again to write it back, which copies it.
                if let crate::lang::ast::DeepPath::Chain(first, second) = left.as_ref() {
                    let rest = crate::lang::ast::DeepPath::Chain(second.clone(), right.clone());
                    let path = crate::lang::ast::DeepPath::Chain(first.clone(), Box::new(rest));
                    return self.compile_deep_set_recursive(base_reg, &path, value_reg);
                }

                // Create a register to hold the intermediate object
                let intermediate_reg = self.allocate_register();

                // A following literal index or append establishes a Vec at
                // the parent path instead of a string-keyed Map.
                let right_requires_vec = Self::deep_path_starts_with_literal_vector_selector(right);
                let right_requires_existing = Self::deep_path_starts_with_dynamic_index(right);

                // First, read the part to write in
                self.compile_deep_path_access_or_create_with_default(
                    base_reg,
                    left,
                    intermediate_reg,
                    right_requires_vec,
                    right_requires_existing,
                )?;

                // Now set the property in the intermediate object
                self.compile_deep_set_recursive(intermediate_reg, right, value_reg)?;

                // Finally, store the modified intermediate object back.
                // A typed part whose update failed is now its
                // `ConstraintError`; writing it back makes the whole value
                // that error (see `Instruction::DotSet`'s `back`).
                self.compile_deep_path_set_back(base_reg, left, intermediate_reg)?;

                Ok(())
            }
        }
    }

    /// Access a deep path, creating empty maps/vecs as needed
    /// `next_requires_vec` indicates that the following path segment is a
    /// literal index or append, so the missing value must be created as a Vec.
    fn compile_deep_path_access_or_create_with_default(
        &mut self,
        base_reg: RegisterId,
        deep_path: &crate::lang::ast::DeepPath,
        dest_reg: RegisterId,
        next_requires_vec: bool,
        next_requires_existing: bool,
    ) -> Result<(), String> {
        match deep_path {
            crate::lang::ast::DeepPath::Key(key) => {
                // Simple key access with default based on what comes next
                let key_constant = self
                    .program
                    .add_constant(Constant::Val(Val::from(key.clone())));
                if next_requires_existing {
                    self.emit_instruction(Instruction::DotAccess {
                        dest: dest_reg,
                        object: base_reg,
                        property: key_constant,
                    });
                } else {
                    let default_constant = if next_requires_vec {
                        self.program.add_constant(Constant::Val(Val::vec_empty()))
                    } else {
                        self.program.add_constant(Constant::Val(Val::map_empty()))
                    };

                    self.emit_instruction(Instruction::DotAccessOrDefault {
                        dest: dest_reg,
                        object: base_reg,
                        property: key_constant,
                        default_value: default_constant,
                    });
                }

                Ok(())
            }
            crate::lang::ast::DeepPath::Chain(left, right) => {
                // Navigate to left first, then to right
                let right_requires_vec = Self::deep_path_starts_with_literal_vector_selector(right);
                let right_requires_existing = Self::deep_path_starts_with_dynamic_index(right);
                let intermediate_reg = self.allocate_register();
                self.compile_deep_path_access_or_create_with_default(
                    base_reg,
                    left,
                    intermediate_reg,
                    right_requires_vec,
                    right_requires_existing,
                )?;
                self.compile_deep_path_access_or_create_with_default(
                    intermediate_reg,
                    right,
                    dest_reg,
                    next_requires_vec,
                    next_requires_existing,
                )?;
                Ok(())
            }
            crate::lang::ast::DeepPath::Index(index) => {
                // Index access with default based on what comes next
                let index_constant = self.index_constant(*index);
                if next_requires_existing {
                    self.emit_instruction(Instruction::DotAccess {
                        dest: dest_reg,
                        object: base_reg,
                        property: index_constant,
                    });
                } else {
                    let default_constant = if next_requires_vec {
                        self.program.add_constant(Constant::Val(Val::vec_empty()))
                    } else {
                        self.program.add_constant(Constant::Val(Val::map_empty()))
                    };

                    self.emit_instruction(Instruction::DotAccessOrDefault {
                        dest: dest_reg,
                        object: base_reg,
                        property: index_constant,
                        default_value: default_constant,
                    });
                }

                Ok(())
            }
            crate::lang::ast::DeepPath::DynamicIndex(var_name) => {
                // Dynamic index access with default empty map
                let index_reg = self.allocate_register();
                let var_constant = self
                    .program
                    .add_constant(Constant::Val(Val::from(var_name.clone())));

                self.emit_instruction(Instruction::LoadVar {
                    dest: index_reg,
                    var_name: var_constant,
                });

                self.emit_instruction(Instruction::DynamicDotAccess {
                    dest: dest_reg,
                    object: base_reg,
                    property: index_reg,
                });

                Ok(())
            }
            crate::lang::ast::DeepPath::Append => {
                // Append doesn't access, it's only used for setting
                // If we reach here in an access context, just load an empty vec
                let default_vec_constant =
                    self.program.add_constant(Constant::Val(Val::vec_empty()));
                self.emit_instruction(Instruction::LoadConst {
                    dest: dest_reg,
                    constant: default_vec_constant,
                });
                Ok(())
            }
        }
    }

    /// The property of `value[1]`: an Int, so it is a position in a Vec, Str or
    /// Bytes and the key `1` of a Map, as `value[k]` is when `k` holds 1.
    fn index_constant(&mut self, index: usize) -> ConstantId {
        self.program
            .add_constant(Constant::Val(Val::Int(index as i64)))
    }

    fn deep_path_starts_with_literal_vector_selector(
        deep_path: &crate::lang::ast::DeepPath,
    ) -> bool {
        match deep_path {
            crate::lang::ast::DeepPath::Index(_) | crate::lang::ast::DeepPath::Append => true,
            crate::lang::ast::DeepPath::Chain(left, _) => {
                Self::deep_path_starts_with_literal_vector_selector(left)
            }
            _ => false,
        }
    }

    fn deep_path_starts_with_dynamic_index(deep_path: &crate::lang::ast::DeepPath) -> bool {
        match deep_path {
            crate::lang::ast::DeepPath::DynamicIndex(_) => true,
            crate::lang::ast::DeepPath::Chain(left, _) => {
                Self::deep_path_starts_with_dynamic_index(left)
            }
            _ => false,
        }
    }

    /// Set a value back into a deep path
    fn compile_deep_path_set_back(
        &mut self,
        base_reg: RegisterId,
        deep_path: &crate::lang::ast::DeepPath,
        value_reg: RegisterId,
    ) -> Result<(), String> {
        match deep_path {
            crate::lang::ast::DeepPath::Key(key) => {
                // Simple key assignment
                let key_constant = self
                    .program
                    .add_constant(Constant::Val(Val::from(key.clone())));

                self.emit_instruction(Instruction::DotSet {
                    object: base_reg,
                    property: key_constant,
                    value: value_reg,
                    back: true,
                });

                Ok(())
            }
            crate::lang::ast::DeepPath::Chain(left, right) => {
                // For chains, we need to navigate to the parent and then set
                let parent_reg = self.allocate_register();
                let right_requires_vec = Self::deep_path_starts_with_literal_vector_selector(right);
                let right_requires_existing = Self::deep_path_starts_with_dynamic_index(right);
                self.compile_deep_path_access_or_create_with_default(
                    base_reg,
                    left,
                    parent_reg,
                    right_requires_vec,
                    right_requires_existing,
                )?;
                self.compile_deep_path_set_back(parent_reg, right, value_reg)?;

                // Now set the modified parent back
                self.compile_deep_path_set_back(base_reg, left, parent_reg)?;

                Ok(())
            }
            crate::lang::ast::DeepPath::Index(index) => {
                // Index assignment, or a Map's Int key
                let index_constant = self.index_constant(*index);

                self.emit_instruction(Instruction::DotSet {
                    object: base_reg,
                    property: index_constant,
                    value: value_reg,
                    back: true,
                });

                Ok(())
            }
            crate::lang::ast::DeepPath::DynamicIndex(var_name) => {
                // Dynamic index assignment
                let index_reg = self.allocate_register();
                let var_constant = self
                    .program
                    .add_constant(Constant::Val(Val::from(var_name.clone())));

                self.emit_instruction(Instruction::LoadVar {
                    dest: index_reg,
                    var_name: var_constant,
                });

                self.emit_instruction(Instruction::DynamicDotSet {
                    object: base_reg,
                    property: index_reg,
                    value: value_reg,
                    back: true,
                });

                Ok(())
            }
            crate::lang::ast::DeepPath::Append => {
                // Append to vector
                self.emit_instruction(Instruction::VecAppend {
                    vec: base_reg,
                    value: value_reg,
                });

                Ok(())
            }
        }
    }

    /// Allocate a new register
    fn allocate_register(&mut self) -> RegisterId {
        let reg = self.next_register;
        self.next_register += 1;
        reg
    }

    /// Emit an instruction to the entry point
    fn emit_instruction(&mut self, instruction: Instruction) {
        tracing::trace!("Emitting instruction: {:?}", instruction);

        // Track source location for this instruction
        let instruction_pointer = self.program.entry_point.len();
        if !self.emitting_function_body
            && let Some(ref location) = self.current_source_location
        {
            tracing::trace!(
                "Adding source location for instruction {}: {}:{}:{}",
                instruction_pointer,
                location.file.as_ref().unwrap_or(&"<unknown>".to_string()),
                location.line,
                location.column
            );
            self.program
                .source_map
                .add_location(instruction_pointer, location.clone());
        } else {
            tracing::trace!(
                "No source location set for instruction {}",
                instruction_pointer
            );
        }

        self.program.entry_point.push(instruction);
    }

    /// Compile the value a body binds to `name`. A function or type is
    /// registered under that name, so it can call itself and a `match` can
    /// test for it.
    fn compile_bound_value(&mut self, name: &str, value: &Value) -> Result<RegisterId, String> {
        match value {
            Value::Fn(function_defs) => self.compile_named_function_in_flow(name, function_defs),
            Value::TypeDef(type_def) => self.compile_type_constructor(name, type_def, false),
            Value::TypeImplementation(type_impl) => self.compile_type_implementation(type_impl),
            _ => self.compile_value(value),
        }
    }

    /// Compile one step of a flow, whose bindings the flow collects when
    /// `collected`. What `value` binds in a block of its own is then kept
    /// apart by a flow around it, whose collected value nothing reads.
    fn compile_flow_step(
        &mut self,
        value: &Value,
        collected: bool,
        compile: impl FnOnce(&mut Self) -> Result<RegisterId, String>,
    ) -> Result<RegisterId, String> {
        self.compile_apart(
            collected && local_names::binds_in_flow_around(value),
            compile,
        )
    }

    /// Compile something whose bindings the flow around it must not collect,
    /// when `apart`: they stay in scope there, in a flow of their own.
    fn compile_apart(
        &mut self,
        apart: bool,
        compile: impl FnOnce(&mut Self) -> Result<RegisterId, String>,
    ) -> Result<RegisterId, String> {
        if !apart {
            return compile(self);
        }
        self.emit_instruction(Instruction::BeginFlow {
            flow_type: crate::lang::bytecode::FlowType::Serial,
            result_modifier: crate::lang::bytecode::FlowResultModifier::One,
            source: None,
            origin_name: None,
        });
        let value_reg = compile(self)?;
        let unread = self.allocate_register();
        self.emit_instruction(Instruction::EndFlow { dest: unread });
        Ok(value_reg)
    }

    /// Compile `target value` in a body: bind the name, or write the value
    /// at the path the target carries.
    fn compile_body_binding(&mut self, var: &Var, value: &Value) -> Result<RegisterId, String> {
        let name = var.sym.name();
        // The flow around this collects `name`, not what its value binds.
        let collected = std::mem::take(&mut self.in_collecting_flow);
        // A reference parsed inside a flow carries its path as a read path.
        // In assignment position that same path is the write target.
        if let Some(path) = var.deep_set.as_ref().or(var.deep_path.as_ref()) {
            let value_reg =
                self.compile_flow_step(value, collected, |compiler| compiler.compile_value(value))?;
            self.compile_deep_set_assignment(name, path, value_reg)?;
            return Ok(value_reg);
        }
        let value_reg = self.compile_flow_step(value, collected, |compiler| {
            compiler.compile_bound_value(name, value)
        })?;
        if matches!(
            value,
            Value::Fn(_) | Value::TypeDef(_) | Value::TypeImplementation(_)
        ) {
            self.store_definition(name, value_reg);
        } else {
            let checked_reg = self.constrain_binding(var, value, value_reg);
            self.store_variable(name, checked_reg);
        }
        Ok(value_reg)
    }

    /// Store a named function, type constructor or type implementation that
    /// a body defines. Those resolve statically under their qualified names,
    /// so the name is not recorded as a shadowing local (see `local_names`).
    fn store_definition(&mut self, name: &str, register: RegisterId) {
        let local_names_len = self.local_names.len();
        self.store_variable(name, register);
        self.local_names.truncate(local_names_len);
    }

    /// Store a variable in the current scope
    fn store_variable(&mut self, name: &str, register: RegisterId) {
        tracing::trace!("Storing variable '{}' in register {}", name, register);
        if self.emitting_function_body || self.compiling_top_level_value {
            self.enclosing_bindings.push(name.to_string());
            self.local_names.push(name.to_string());
        }

        // Store the variable name as a constant
        let var_name_constant = self
            .program
            .add_constant(Constant::Val(Val::from(name.to_string())));

        // Generate a StoreVar instruction to store the variable
        self.emit_instruction(Instruction::StoreVar {
            var_name: var_name_constant,
            value: register,
        });

        tracing::trace!(
            "Compiler: Generated StoreVar instruction for '{}' with var_name_constant={}, value_register=r{}",
            name,
            var_name_constant,
            register,
        );
    }

    /// Load the value a function alias binds: `$target` names the function.
    fn load_function_alias(&mut self, target: &str) -> RegisterId {
        let mut alias_map = ValIndexMap::default();
        alias_map.insert(Val::from("$type"), Val::from("::hot::type/FunctionAlias"));
        alias_map.insert(Val::from("$target"), Val::from(target));

        let alias_value_reg = self.allocate_register();
        let alias_constant = self
            .program
            .add_constant(Constant::Val(Val::map(alias_map)));
        self.emit_instruction(Instruction::LoadConst {
            dest: alias_value_reg,
            constant: alias_constant,
        });
        alias_value_reg
    }

    /// Emit a StoreGlobal, which doesn't rely on the VM's current_namespace.
    fn emit_store_global(&mut self, namespace: &str, name: &str, register: RegisterId) {
        // Store the namespace as a constant
        let namespace_constant = self
            .program
            .add_constant(Constant::Val(Val::from(namespace.to_string())));

        // Store the variable name as a constant
        let var_name_constant = self
            .program
            .add_constant(Constant::Val(Val::from(name.to_string())));

        // Generate a StoreGlobal instruction
        self.emit_instruction(Instruction::StoreGlobal {
            namespace: namespace_constant,
            var_name: var_name_constant,
            value: register,
        });
    }

    /// Store a variable in a specific namespace (for type definitions in Pass 1)
    /// This uses StoreGlobal to avoid relying on VM's current_namespace state
    fn store_variable_global(&mut self, namespace: &str, name: &str, register: RegisterId) {
        tracing::trace!(
            "Storing global variable '{}' in namespace '{}' from register {}",
            name,
            namespace,
            register
        );

        self.emit_store_global(namespace, name, register);

        // Also register in the namespace registry so it can be looked up at compile-time
        // This is important for resolving type names in match expressions
        let full_name = format!("{}/{}", namespace, name);
        let var_info = crate::lang::bytecode::VariableInfo {
            name: full_name.clone(),
            var_type: crate::lang::bytecode::VariableType::TypeConstructor,
            metadata: None,
            function_id: None,
        };
        self.program.namespaces.add_variable(namespace, var_info);

        tracing::trace!(
            "Compiler: Generated StoreGlobal instruction for '{}' in namespace '{}'",
            name,
            namespace
        );
    }

    /// Analyze free variables in a lambda body for closure capture
    fn analyze_free_variables(&self, body: &Value, parameters: &[String]) -> Vec<String> {
        let mut free_vars = AHashSet::new();
        let mut bound_vars = AHashSet::new();

        // Parameters are bound variables
        for param in parameters {
            bound_vars.insert(param.clone());
        }

        self.collect_free_variables(body, &mut free_vars, &mut bound_vars);

        // Code that names an enum declared in a body builds its payloads:
        // it brings the types they name whose closures hold something, as
        // the closure of a record brings those of its fields.
        if !self.local_enums.is_empty() {
            let enums: Vec<String> = free_vars
                .iter()
                .filter(|name| {
                    self.local_enums
                        .contains_key(&self.qualify_in_current_namespace(name))
                })
                .cloned()
                .collect();
            for name in self.through_local_enums(enums) {
                if !bound_vars.contains(&name) && self.local_type_holds_something(&name) {
                    free_vars.insert(name);
                }
            }
        }

        // Convert to sorted vector for deterministic behavior
        let mut result: Vec<String> = free_vars.into_iter().collect();
        result.sort();
        result
    }

    /// Recursively collect free variables from AST nodes
    fn collect_free_variables(
        &self,
        value: &Value,
        free_vars: &mut AHashSet<String>,
        bound_vars: &mut AHashSet<String>,
    ) {
        match value {
            Value::Ref(Ref::Var(var_ref)) => {
                let var_name = var_ref.var.sym.name();
                // If variable is not bound and not excluded from capture, it's free
                if !bound_vars.contains(var_name) && !self.should_exclude_from_capture(var_name) {
                    free_vars.insert(var_name.to_string());
                }
                // A dynamic index, as in `items[i]`, reads `i` too, in a
                // write (`m[k] 1`) as in a read.
                for index_var in var_path_index_vars(&var_ref.var) {
                    if !bound_vars.contains(index_var) {
                        free_vars.insert(index_var.to_string());
                    }
                }
            }
            // `...xs` reads `xs`.
            Value::VariadicExpansion(name) => {
                if !bound_vars.contains(name) && !self.should_exclude_from_capture(name) {
                    free_vars.insert(name.clone());
                }
            }
            Value::FnCall(fn_call) => {
                self.collect_free_variables_in_call(fn_call, free_vars, bound_vars);
            }
            Value::Flow(flow) if flow.flow_type == crate::lang::ast::FlowType::Pipe => {
                // A pipe's elements are all expressions, its first the piped
                // value: `cited |> some(…)` reads `cited`, it doesn't bind it.
                for expr in &flow.expressions {
                    self.collect_free_variables(expr, free_vars, bound_vars);
                }
            }
            Value::Flow(flow) => {
                // Handle flow expressions, detecting variable assignment pattern.
                // Two encodings of `name expr` exist in the AST:
                //   1) Two adjacent Flow expressions: `[Ref(name), expr]`
                //   2) A single `MultipleValues([Ref(name), expr, ...])` element
                //      (this is how the parser emits same-line bindings like
                //      `s find-skill(skills, name)`).
                //
                // A block's bindings end with it: a name an arm rebinds is
                // still the outer one after the flow.
                let mut block_bound = bound_vars.clone();
                let bound_vars = &mut block_bound;
                let mut i = 0;
                while i < flow.expressions.len() {
                    // Encoding 2: MultipleValues([Ref(name), ...rhs])
                    if let Value::MultipleValues(values) = &flow.expressions[i]
                        && values.len() >= 2
                        && let Value::Ref(Ref::Var(var_ref)) = &values[0]
                    {
                        self.collect_free_variables_in_binding(
                            var_ref,
                            &values[1..],
                            free_vars,
                            bound_vars,
                        );
                        i += 1;
                        continue;
                    }

                    // Encoding 1: [Ref(name), rhs] across adjacent Flow expressions
                    if i + 1 < flow.expressions.len()
                        && let Value::Ref(Ref::Var(var_ref)) = &flow.expressions[i]
                    {
                        self.collect_free_variables_in_binding(
                            var_ref,
                            std::slice::from_ref(&flow.expressions[i + 1]),
                            free_vars,
                            bound_vars,
                        );

                        i += 2;
                        continue;
                    }

                    // Not a variable assignment, analyze normally
                    self.collect_free_variables(&flow.expressions[i], free_vars, bound_vars);
                    i += 1;
                }
            }
            Value::MultipleValues(values) => {
                for val in values {
                    self.collect_free_variables(val, free_vars, bound_vars);
                }
            }
            Value::Lambda(lambda) => {
                // Create new bound variables scope for nested lambda
                let mut nested_bound = bound_vars.clone();
                for arg in &lambda.args.args {
                    nested_bound.insert(arg.var.sym.name().to_string());
                }
                self.collect_free_variables(&lambda.body, free_vars, &mut nested_bound);
            }
            Value::Cond(_label, condition, flow) => {
                self.collect_free_variables(condition, free_vars, bound_vars);
                self.collect_free_variables(&Value::Flow(flow.clone()), free_vars, bound_vars);
            }
            Value::CondDefault(flow) => {
                self.collect_free_variables(&Value::Flow(flow.clone()), free_vars, bound_vars);
            }
            Value::Match(match_expr) => {
                self.collect_free_variables(&match_expr.value, free_vars, bound_vars);
                for arm in &match_expr.arms {
                    // An arm is a scope of its own, holding its binding if
                    // it has one.
                    let mut arm_bound = bound_vars.clone();
                    if let Some(binding) = &arm.binding {
                        arm_bound.insert(binding.clone());
                    }
                    self.collect_free_variables(&arm.body, free_vars, &mut arm_bound);
                }
            }
            Value::TemplateLiteral(template) => {
                for part in &template.parts {
                    if let crate::lang::ast::TemplatePart::Expression(expr) = part {
                        self.collect_free_variables(expr.as_ref(), free_vars, bound_vars);
                    }
                }
            }
            // Map / Vec literals: parser stores entries that are not pure literals
            // as `Val::Box(AstNode(inner_value))`. Without descending into these, any
            // refs inside (e.g. `{label: or(label, "default")}`) are invisible to
            // closure capture analysis.
            Value::Val(val, _) => {
                self.collect_free_variables_in_val(val, free_vars, bound_vars);
            }
            Value::MapWithSpread {
                base_entries,
                spread_entries,
            } => {
                for v in base_entries.values() {
                    self.collect_free_variables_in_val(v, free_vars, bound_vars);
                }
                for (_, spread_val) in spread_entries {
                    self.collect_free_variables(spread_val, free_vars, bound_vars);
                }
            }
            Value::Raw(inner) | Value::Do(inner) | Value::Spread(inner) => {
                self.collect_free_variables(inner, free_vars, bound_vars);
            }
            Value::MatchArm(arm) => {
                let mut arm_bound = bound_vars.clone();
                if let Some(binding) = &arm.binding {
                    arm_bound.insert(binding.clone());
                }
                self.collect_free_variables(&arm.body, free_vars, &mut arm_bound);
            }
            // A function defined in the body reads the enclosing names it
            // doesn't bind, by name, when it runs.
            Value::Fn(fn_defs) => {
                for fn_def in fn_defs {
                    let mut fn_bound = bound_vars.clone();
                    for arg in &fn_def.args.args {
                        fn_bound.insert(arg.var.sym.name().to_string());
                    }
                    self.collect_free_variables(&fn_def.body, free_vars, &mut fn_bound);
                }
            }
            Value::TypeDef(type_def) => {
                for ctor in type_def.constructor_functions.iter().flatten() {
                    let mut ctor_bound = bound_vars.clone();
                    for arg in &ctor.args.args {
                        ctor_bound.insert(arg.var.sym.name().to_string());
                    }
                    self.collect_free_variables(&ctor.body, free_vars, &mut ctor_bound);
                }
                for arrow in type_def.implementations.iter().flatten() {
                    self.collect_free_variables(&arrow.implementation, free_vars, bound_vars);
                }
            }
            Value::TypeImplementation(arrow) => {
                self.collect_free_variables(&arrow.implementation, free_vars, bound_vars);
            }
            // Other value types don't contain variable references
            _ => {}
        }
    }

    /// Free variables of the binding `target value...`, which then binds
    /// `target`'s name.
    ///
    /// The value is read before the name is bound, so `y add(y, x)` reads
    /// the enclosing `y`; and a deep-path target (`m.count x`) reads `m`,
    /// which it writes into. Binding the name first hid both reads, so a
    /// closure that rebound a name it closed over didn't capture it. A
    /// function or lambda is the exception: it may call itself by the name
    /// being bound.
    fn collect_free_variables_in_binding(
        &self,
        target: &crate::lang::ast::VarRef,
        values: &[Value],
        free_vars: &mut AHashSet<String>,
        bound_vars: &mut AHashSet<String>,
    ) {
        let name = target.var.sym.name();
        if target.var.deep_set.is_some() || target.var.deep_path.is_some() {
            self.collect_free_variables(
                &Value::Ref(Ref::Var(target.clone())),
                free_vars,
                bound_vars,
            );
        }
        if matches!(
            values,
            [Value::Lambda(_) | Value::Fn(_) | Value::TypeDef(_)]
        ) {
            bound_vars.insert(name.to_string());
        }
        for value in values {
            self.collect_free_variables(value, free_vars, bound_vars);
        }
        bound_vars.insert(name.to_string());
    }

    fn collect_free_variables_in_call(
        &self,
        call: &FnCall,
        free_vars: &mut AHashSet<String>,
        bound_vars: &mut AHashSet<String>,
    ) {
        self.collect_free_variables(&call.function, free_vars, bound_vars);
        for arg in &call.args {
            self.collect_free_variables(&arg.value, free_vars, bound_vars);
        }
        // `f(x)[i]` reads `i`.
        for index_var in path_index_vars(&call.result_path) {
            if !bound_vars.contains(index_var) {
                free_vars.insert(index_var.to_string());
            }
        }
    }

    /// Walk a `Val` looking for embedded `AstNode` boxes (used inside Map/Vec
    /// literals for non-literal entry values) and recurse back into the AST
    /// walker. Pure literals (Int, Str, etc.) are no-ops.
    fn collect_free_variables_in_val(
        &self,
        val: &Val,
        free_vars: &mut AHashSet<String>,
        bound_vars: &mut AHashSet<String>,
    ) {
        match val {
            Val::Box(boxed) => {
                if let Some(ast_node) = boxed.as_any().downcast_ref::<crate::lang::ast::AstNode>() {
                    self.collect_free_variables(&ast_node.0, free_vars, bound_vars);
                } else if let Some(call) = boxed.as_any().downcast_ref::<crate::lang::ast::FnCall>()
                {
                    self.collect_free_variables_in_call(call, free_vars, bound_vars);
                }
            }
            Val::Map(map) => {
                for v in map.values() {
                    self.collect_free_variables_in_val(v, free_vars, bound_vars);
                }
            }
            Val::Vec(vec) => {
                for v in vec.iter() {
                    self.collect_free_variables_in_val(v, free_vars, bound_vars);
                }
            }
            _ => {}
        }
    }

    /// Check if a variable should be excluded from closure capture
    /// Whether `name` may be bound as a local where code is being compiled
    /// (see `local_names`).
    fn is_local_name(&self, name: &str) -> bool {
        self.local_names.iter().any(|local| local == name)
    }

    /// Whether the current namespace defines a function `name` that shares
    /// its name with a core function. A bare `name` there is the namespace's
    /// function, whatever the call passes and wherever the function is
    /// defined: never the core one, which stays reachable by its qualified
    /// name.
    ///
    /// Such a call must not reach the runtime by its bare name. The lookup
    /// there tries the core function's direct paths first, so a call the
    /// compiler couldn't bind to the namespace's function (another argument
    /// count, a spread, a function defined further down) ran the core
    /// function when the arguments suited it and the namespace's otherwise.
    /// It goes by the qualified name instead.
    fn shadows_core_function(&self, name: &str) -> bool {
        !self.core_named_functions.is_empty()
            && self
                .core_named_functions
                .contains(&format!("{}/{}", self.current_namespace, name))
    }

    /// The parameter names of `function_id` that bind values: lazy
    /// parameters hold thunks, which the runtime's name lookup skips so that
    /// a function of the same name is still called.
    fn non_lazy_param_names(&self, function_id: FunctionId) -> Vec<String> {
        self.program
            .functions
            .get(function_id as usize)
            .map(|info| {
                info.param_names
                    .iter()
                    .zip(&info.lazy_params)
                    .filter(|(_, lazy)| !**lazy)
                    .map(|(name, _)| name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn should_exclude_from_capture(&self, var_name: &str) -> bool {
        // Exclude VM builtins and functions that can be resolved through normal lookup
        if var_name == "call-lib" {
            return true;
        }

        // A binding in an enclosing body shadows any global of its name.
        if self.is_enclosing_binding(var_name) {
            return false;
        }

        // Exclude core functions since they're globally available
        if self.core_functions.contains_key(var_name) {
            return true;
        }

        // Only exclude truly core functions that are available globally
        // Do NOT exclude namespace-specific imports/aliases as they may not be available
        // when the lambda executes in a different namespace context
        if self.is_truly_global_function(var_name) {
            return true;
        }

        false
    }

    /// Check if a function should be excluded from lambda capture
    /// Only VM builtins should be excluded - everything else uses proper scoping
    fn is_truly_global_function(&self, function_name: &str) -> bool {
        // Only exclude VM builtins that are handled specially by the VM
        match function_name {
            "call-lib" => true,
            // Everything else (including core functions) should be captured or resolved
            // through proper scoping and core function lookup mechanisms
            _ => false,
        }
    }

    /// Check if a TypeDef value represents a core type.
    /// Meta is always on `var`, never on `TypeDef`.
    fn is_core_type_def(var: &Var, value: &crate::lang::ast::Value) -> bool {
        if let crate::lang::ast::Value::TypeDef(type_def) = value {
            if let Some(meta) = &var.meta {
                match &meta.val {
                    crate::val::Val::Vec(tags) => tags.iter().any(|tag| {
                        if let crate::val::Val::Str(tag_str) = tag {
                            tag_str.as_ref() == "core"
                        } else {
                            false
                        }
                    }),
                    crate::val::Val::Str(tag_str) => {
                        if tag_str.as_ref() == "core" {
                            return true;
                        }
                        if tag_str.contains("\"core\"")
                            && tag_str.contains("true")
                            && let Ok(parsed) =
                                serde_json::from_str::<serde_json::Value>(tag_str.as_ref())
                            && let Some(core_val) = parsed.get("core")
                            && let Some(core_bool) = core_val.as_bool()
                        {
                            return core_bool;
                        }
                        false
                    }
                    crate::val::Val::Map(map) => {
                        if let Some(core_val) = map.get(&crate::val::Val::from("core")) {
                            matches!(core_val, crate::val::Val::Bool(true))
                        } else {
                            false
                        }
                    }
                    _ => false,
                }
            } else {
                let type_name = type_def.name.name();
                matches!(
                    type_name,
                    "Vec" | "Map" | "Str" | "Int" | "Dec" | "Bool" | "Null"
                )
            }
        } else {
            false
        }
    }

    /// Check if a variable is marked as core (static method for compiler use)
    /// Supports multiple metadata formats:
    /// - meta ["core"] - vector containing "core" string
    /// - #"core" - direct "core" string
    /// - meta {core: true} - map with core key set to true
    fn is_core_var(var: &crate::lang::ast::Var) -> bool {
        if let Some(meta) = &var.meta {
            match &meta.val {
                // Check for meta ["core"] - vector containing "core" string
                crate::val::Val::Vec(tags) => tags.iter().any(|tag| {
                    if let crate::val::Val::Str(tag_str) = tag {
                        &**tag_str == "core"
                    } else {
                        false
                    }
                }),
                // Check for #"core" - direct "core" string
                crate::val::Val::Str(tag_str) => {
                    if &**tag_str == "core" {
                        return true;
                    }
                    // Check for meta ["core"] format stored as JSON string
                    if tag_str.starts_with("[")
                        && tag_str.ends_with("]")
                        && tag_str.contains("\"core\"")
                    {
                        // Try to parse as JSON array and check for "core" element
                        if let Ok(parsed) = serde_json::from_str::<Vec<String>>(tag_str) {
                            return parsed.iter().any(|s| s == "core");
                        }
                    }
                    // Also check if it's a JSON string containing core metadata
                    if tag_str.contains("\"core\"") && tag_str.contains("true") {
                        // Try to parse as JSON and check for core: true
                        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(tag_str)
                            && let Some(core_val) = parsed.get("core")
                            && let Some(core_bool) = core_val.as_bool()
                        {
                            return core_bool;
                        }
                    }
                    false
                }
                // Check for meta {core: true} - map with core key set to true
                crate::val::Val::Map(map) => {
                    if let Some(core_val) = map.get(&crate::val::Val::from("core")) {
                        matches!(core_val, crate::val::Val::Bool(true))
                    } else {
                        false
                    }
                }
                _ => false,
            }
        } else {
            false
        }
    }

    /// Public entry point for core variable extraction (Phase 0).
    /// Must be called before extract_send_targets when not using compile_program.
    pub fn extract_core_variables_from_program(&mut self, program: &Program) -> CompilerResult<()> {
        self.extract_core_variables(program)
    }

    /// Rewrite the names in a program's meta to the definitions they name,
    /// without compiling it. Needs the program's core variables.
    pub fn resolve_meta_names(&self, program: &mut Program) {
        Resolver::with_registries(self.program.namespaces.clone(), self.core_variables.clone())
            .resolve_program_meta(program);
    }

    /// Extract all variables marked with core metadata from the program
    /// This creates a registry of core variables that can be auto-imported
    fn extract_core_variables(&mut self, program: &Program) -> CompilerResult<()> {
        tracing::trace!(
            "Extracting core variables from {} namespaces",
            program.namespaces.len()
        );

        let mut core_var_count = 0;

        // Iterate through all namespaces and collect core variables
        for (ns_path, namespace) in &program.namespaces {
            let ns_path_str = ns_path.to_string();

            // Check all variables in the namespace
            for (var, value) in &namespace.scope.vars {
                let is_core = Self::is_core_var(var) || Self::is_core_type_def(var, value);
                if is_core {
                    core_var_count += 1;
                    tracing::trace!(
                        "Found core variable: {} in namespace {}",
                        var.sym.name(),
                        ns_path_str
                    );

                    // Determine the variable type based on the value
                    let var_type = match value {
                        crate::lang::ast::Value::Fn(_) => {
                            crate::lang::bytecode::VariableType::CoreFunction
                        }
                        crate::lang::ast::Value::TypeDef(_) => {
                            crate::lang::bytecode::VariableType::TypeConstructor
                        }
                        _ => crate::lang::bytecode::VariableType::Value,
                    };

                    // Create variable info for the registry
                    let var_info = crate::lang::bytecode::VariableInfo {
                        name: var.sym.name().to_string(),
                        var_type,
                        metadata: var.meta.as_ref().map(|m| m.val.clone()),
                        function_id: None,
                    };

                    // Add to namespace registry as a core variable
                    self.program.namespaces.add_variable(&ns_path_str, var_info);

                    // Also add to the new core variables registry
                    let core_var_type = match value {
                        crate::lang::ast::Value::Fn(_) => CoreVariableType::Function,
                        crate::lang::ast::Value::TypeDef(_) => CoreVariableType::TypeConstructor,
                        _ => CoreVariableType::Constant,
                    };

                    self.core_variables.add_core_variable(
                        var.sym.name().to_string(),
                        value.clone(),
                        ns_path_str.clone(),
                        core_var_type,
                    );
                }
            }
        }

        self.enroll_core_enum_arrows(program);

        tracing::trace!("Extracted {} core variables total", core_var_count);
        Ok(())
    }

    /// Add the variants that `Source -> Enum.Variant` arrows enroll in a core
    /// enum to its registry entry. Another namespace names a core enum by
    /// building its `TypeRef` from this entry, so without them
    /// `Enum.Variant(...)` there fails with "does not have variant". An arrow
    /// enrolls a variant in the core enum when its target names the enum by
    /// its qualified path, or by its bare name in a namespace with no
    /// declaration or import of its own by that name.
    fn enroll_core_enum_arrows(&mut self, program: &Program) {
        let mut enrolled: Vec<(String, String, String)> = Vec::new();
        for (ns_path, namespace) in &program.namespaces {
            let ns = ns_path.to_string();
            let local = |name: &str| {
                namespace
                    .scope
                    .vars
                    .iter()
                    .find_map(|(var, value)| (var.sym.name() == name).then_some(value))
            };
            for value in namespace.scope.vars.values() {
                let Value::TypeImplementation(arrow) = value else {
                    continue;
                };
                let Some((enum_path, variant)) = arrow.target_type.rsplit_once('.') else {
                    continue;
                };
                let (enum_ns, enum_name) = match enum_path.rsplit_once('/') {
                    Some((path, name)) => {
                        let path = namespace
                            .aliases
                            .iter()
                            .find(|(alias, _)| alias.to_string() == path)
                            .map(|(_, target)| target.to_string())
                            .unwrap_or_else(|| path.to_string());
                        (path, name.to_string())
                    }
                    None => match local(enum_path) {
                        Some(Value::TypeDef(_)) => (ns.clone(), enum_path.to_string()),
                        Some(Value::Ref(Ref::Ns(import))) => match &import.function_name {
                            Some(name) => (import.ns.to_string(), name.clone()),
                            None => continue,
                        },
                        Some(_) => continue,
                        None => match self.core_variables.get(enum_path) {
                            Some(core) => (core.namespace_path.clone(), enum_path.to_string()),
                            None => continue,
                        },
                    },
                };
                let source = if arrow.source_type.starts_with("::") {
                    arrow.source_type.clone()
                } else if matches!(local(&arrow.source_type), Some(Value::TypeDef(_))) {
                    format!("{}/{}", ns, arrow.source_type)
                } else if let Some(core) = self.core_variables.get(&arrow.source_type) {
                    format!("{}/{}", core.namespace_path, arrow.source_type)
                } else {
                    arrow.source_type.clone()
                };
                if self
                    .core_variables
                    .get(&enum_name)
                    .is_some_and(|core| core.namespace_path == enum_ns)
                {
                    enrolled.push((enum_name, variant.to_string(), source));
                }
            }
        }
        for (enum_name, variant, source) in enrolled {
            self.core_variables
                .enroll_variant(&enum_name, variant, source);
        }
    }

    /// Compile a pipe flow with result modifier using flow context
    fn compile_pipe_flow_with_modifier(&mut self, flow: &Flow) -> Result<RegisterId, String> {
        let result_reg = self.allocate_register();

        if flow.expressions.len() < 2 {
            return Err("Pipe flow requires at least 2 expressions".to_string());
        }

        // Map AST ResultModifier to bytecode FlowResultModifier
        // Default for pipe: One (return final piped result)
        let result_modifier = match flow.result_modifier {
            Some(crate::lang::ast::ResultModifier::Map) => {
                crate::lang::bytecode::FlowResultModifier::Map
            }
            Some(crate::lang::ast::ResultModifier::Vec) => {
                crate::lang::bytecode::FlowResultModifier::Vec
            }
            Some(crate::lang::ast::ResultModifier::One) | None => {
                crate::lang::bytecode::FlowResultModifier::One
            }
        };

        // Begin flow context with source location from AST
        self.emit_instruction(Instruction::BeginFlow {
            flow_type: crate::lang::bytecode::FlowType::Pipe,
            result_modifier,
            source: self.source_to_location(&flow.src).map(Box::new),
            origin_name: None,
        });

        // Start with the first expression (the initial value)
        let mut current_reg = self.compile_value(&flow.expressions[0])?;

        // Track the initial value as step 0
        let initial_pipe_reg = self.allocate_register();
        self.emit_instruction(Instruction::Pipe {
            dest: initial_pipe_reg,
            src: current_reg,
        });

        // Apply each subsequent expression as a function to the current value
        for i in 1..flow.expressions.len() {
            let func_expr = &flow.expressions[i];

            // The function expression should be compiled as a function call
            // with the current value as the first argument
            match func_expr {
                Value::FnCall(fn_call) => {
                    // Create a new function call with current_reg as the first argument
                    current_reg = self.compile_piped_function_call(fn_call, current_reg)?;
                }
                Value::Lambda(lambda) => {
                    // Handle lambda expressions in pipe flows
                    current_reg = self.compile_piped_lambda_call(lambda, current_reg)?;
                }
                _ => {
                    // Bare references (`|> is-err`) and other function-valued
                    // expressions must prepare the piped argument exactly like
                    // the call form (`|> is-err()`) — including the lazy-thunk
                    // wrap when the target's first parameter is lazy, so
                    // Result values reach result-aware targets instead of
                    // halting at the pipe boundary. Synthesize a zero-arg
                    // call and reuse the piped-call path.
                    let synthesized = crate::lang::ast::FnCall {
                        function: Box::new(func_expr.clone()),
                        args: vec![],
                        result_path: None,
                        src: flow.src.clone(),
                    };
                    current_reg = self.compile_piped_function_call(&synthesized, current_reg)?;
                }
            }

            // Track each function result for result modifiers
            let step_pipe_reg = self.allocate_register();
            self.emit_instruction(Instruction::Pipe {
                dest: step_pipe_reg,
                src: current_reg,
            });
        }

        // End flow context and collect result
        self.emit_instruction(Instruction::EndFlow { dest: result_reg });

        Ok(result_reg)
    }

    /// Compile a serial flow with result modifier using flow context
    fn compile_serial_flow_with_modifier(&mut self, flow: &Flow) -> Result<RegisterId, String> {
        let result_reg = self.allocate_register();

        // Map AST ResultModifier to bytecode FlowResultModifier
        // Default for serial: One (return last result)
        let result_modifier = match flow.result_modifier {
            Some(crate::lang::ast::ResultModifier::Map) => {
                crate::lang::bytecode::FlowResultModifier::Map
            }
            Some(crate::lang::ast::ResultModifier::Vec) => {
                crate::lang::bytecode::FlowResultModifier::Vec
            }
            Some(crate::lang::ast::ResultModifier::One) | None => {
                crate::lang::bytecode::FlowResultModifier::One
            }
        };

        // Begin flow context with source location from AST
        self.emit_instruction(Instruction::BeginFlow {
            flow_type: crate::lang::bytecode::FlowType::Serial,
            result_modifier,
            source: self.source_to_location(&flow.src).map(Box::new),
            origin_name: None,
        });

        // Activate flow-scoped aliases, saving previous state for restore
        let saved_aliases = if !flow.aliases.is_empty() {
            Some(self.current_aliases.clone())
        } else {
            None
        };
        let mut alias_cursor = 0;

        // Compile expressions in the flow context
        if !flow.expressions.is_empty() {
            let mut i = 0;
            while i < flow.expressions.len() {
                // Activate any aliases whose position matches the current expression index
                while alias_cursor < flow.aliases.len() && flow.aliases[alias_cursor].0 <= i {
                    let (_, ref alias, ref source) = flow.aliases[alias_cursor];
                    self.current_aliases.insert(alias.clone(), source.clone());
                    alias_cursor += 1;
                }

                // Check for variable assignment pattern: Ref(Var(name)) followed by expression
                if i + 1 < flow.expressions.len()
                    && let Value::Ref(Ref::Var(var_ref)) = &flow.expressions[i]
                {
                    // This looks like a variable assignment: var_name expression
                    let var_name = var_ref.var.sym.name();
                    let value_expr = &flow.expressions[i + 1];

                    tracing::trace!(
                        "Compiler: Detected variable assignment in serial flow with modifier: '{}' = {:?}",
                        var_name,
                        value_expr
                    );

                    self.in_collecting_flow = true;
                    let compiled = self.compile_body_binding(&var_ref.var, value_expr);
                    self.in_collecting_flow = false;
                    compiled?;
                    i += 2; // Skip both expressions
                    continue;
                }

                let step = &flow.expressions[i];
                if matches!(step, Value::MultipleValues(_)) {
                    self.in_collecting_flow = true;
                    let compiled = self.compile_value(step);
                    self.in_collecting_flow = false;
                    compiled?;
                } else {
                    self.compile_flow_step(step, true, |compiler| compiler.compile_value(step))?;
                }
                i += 1;
            }
        }

        // Restore aliases to pre-flow state
        if let Some(saved) = saved_aliases {
            self.current_aliases = saved;
        }

        // End flow context and collect result
        self.emit_instruction(Instruction::EndFlow { dest: result_reg });

        Ok(result_reg)
    }

    /// Compile a parallel flow with result modifier using flow context and dependency analysis
    fn compile_parallel_flow_with_modifier(&mut self, flow: &Flow) -> Result<RegisterId, String> {
        let result_reg = self.allocate_register();

        // Map AST ResultModifier to bytecode FlowResultModifier
        // For parallel flows without explicit modifier, default to Map (return all results)
        let result_modifier = match flow.result_modifier {
            Some(crate::lang::ast::ResultModifier::Map) => {
                crate::lang::bytecode::FlowResultModifier::Map
            }
            Some(crate::lang::ast::ResultModifier::Vec) => {
                crate::lang::bytecode::FlowResultModifier::Vec
            }
            Some(crate::lang::ast::ResultModifier::One) => {
                crate::lang::bytecode::FlowResultModifier::One
            }
            None => {
                // Default for parallel flows: return map of all variable results
                crate::lang::bytecode::FlowResultModifier::Map
            }
        };

        // Build dependency graph for this flow
        let (dependency_graph, var_sources) = self.build_dependency_graph(flow)?;

        // Perform topological sort to detect circular dependencies
        let execution_order = match self.topological_sort(&dependency_graph) {
            Ok(order) => order,
            Err(message) => {
                let source = dependency_graph::names_in_cycle(&dependency_graph)
                    .first()
                    .and_then(|name| var_sources.get(*name))
                    .and_then(|source| source.as_ref())
                    .or(flow.src.as_ref());
                return Err(self.error_at("circular-dependency", source, message));
            }
        };

        // Group variables by dependency level
        let dependency_levels =
            self.group_by_dependency_levels(&dependency_graph, &execution_order);

        tracing::trace!(
            "Compiler: Parallel flow dependency analysis completed. {} variables in {} levels",
            execution_order.len(),
            dependency_levels.len()
        );
        for (level_idx, level) in dependency_levels.iter().enumerate() {
            tracing::trace!(
                "Compiler:   Level {}: {} variables ({})",
                level_idx,
                level.len(),
                level.join(", ")
            );
        }

        // Store dependency levels as metadata in a constant
        // The VM will use this to orchestrate parallel execution
        let dependency_levels_val = {
            let mut levels_vec = Vec::new();
            for level in &dependency_levels {
                let level_vec: Vec<Val> = level.iter().map(|s| Val::from(s.clone())).collect();
                levels_vec.push(Val::vec(level_vec));
            }
            Val::vec(levels_vec)
        };
        let metadata_constant = self
            .program
            .add_constant(Constant::Val(dependency_levels_val));

        // Begin parallel flow context with source location from AST
        self.emit_instruction(Instruction::BeginFlow {
            flow_type: crate::lang::bytecode::FlowType::Parallel,
            result_modifier,
            source: self.source_to_location(&flow.src).map(Box::new),
            origin_name: None,
        });

        // Store the dependency metadata in a special register that the VM can access
        // We'll use a LoadConst instruction to make it available
        let metadata_reg = self.allocate_register();
        self.emit_instruction(Instruction::LoadConst {
            dest: metadata_reg,
            constant: metadata_constant,
        });

        let enclosing_parallel_bindings = self.parallel_bindings.len();
        let mut i = 0;
        while i + 1 < flow.expressions.len() {
            if let Value::Ref(Ref::Var(var_ref)) = &flow.expressions[i] {
                self.parallel_bindings
                    .push(var_ref.var.sym.name().to_string());
                i += 2;
            } else {
                i += 1;
            }
        }

        // Compile all variable assignments as deferred thunks for parallel execution
        // Each variable expression becomes a zero-arg lambda that will be evaluated in parallel
        if !flow.expressions.is_empty() {
            let mut i = 0;
            while i < flow.expressions.len() {
                // Check for variable assignment pattern: Ref(Var(name)) followed by expression
                if i + 1 < flow.expressions.len()
                    && let Value::Ref(Ref::Var(var_ref)) = &flow.expressions[i]
                {
                    // This looks like a variable assignment: var_name expression
                    let var_name = var_ref.var.sym.name();
                    let value_expr = &flow.expressions[i + 1];

                    // A deep-path assignment is a read-modify-write of an
                    // existing binding. Parallel branches are independent
                    // slots keyed by name, so there is no coherent order for
                    // concurrent writes into the same root; previously the
                    // path was silently dropped and the root rebound to the
                    // bare value. Reject it instead of losing data.
                    if var_ref.var.deep_set.is_some() || var_ref.var.deep_path.is_some() {
                        let message = format!(
                            "Deep-path assignment ('{}...') is not supported inside a \
                             parallel flow: branches run concurrently, so writing into an \
                             existing binding has no defined order. Bind a new name in the \
                             branch and merge after the flow, or use a serial flow.",
                            var_name
                        );
                        let source = var_ref.src.as_ref().or(var_ref.var.src.as_ref());
                        return Err(self.error_at("parallel-deep-path", source, message));
                    }

                    tracing::trace!(
                        "Compiler: Creating deferred thunk for parallel variable: '{}' = {:?}",
                        var_name,
                        value_expr
                    );

                    // Compile the value expression as a thunk (zero-arg lambda)
                    let thunk_reg =
                        self.compile_binding_as_thunk(value_expr, Some(&var_ref.var))?;

                    if self.emitting_function_body || self.compiling_top_level_value {
                        self.local_names.push(var_name.to_string());
                    }

                    // Emit DeferredVarExpr instruction - VM will evaluate this in parallel
                    let var_name_constant = self
                        .program
                        .add_constant(Constant::StringRef(var_name.to_string().into()));
                    self.emit_instruction(Instruction::DeferredVarExpr {
                        var_name: var_name_constant,
                        thunk: thunk_reg,
                    });

                    i += 2; // Skip both expressions
                    continue;
                }

                // Not a variable assignment, compile normally (side effect expressions)
                self.compile_value(&flow.expressions[i])?;
                i += 1;
            }
        }
        self.parallel_bindings.truncate(enclosing_parallel_bindings);

        // End flow context and collect result
        self.emit_instruction(Instruction::EndFlow { dest: result_reg });

        Ok(result_reg)
    }

    /// Whether the last value `flow` computes is the flow's own value, so a
    /// call there can end the enclosing function. A collecting flow
    /// (`cond-all`, `match-all`, `parallel`, an `All<..>` result) builds its
    /// result from every branch, and a pipe feeds each stage to the next.
    fn flow_keeps_tail_position(flow: &Flow) -> bool {
        let single_value = matches!(
            flow.result_modifier,
            None | Some(crate::lang::ast::ResultModifier::One)
        );
        single_value
            && matches!(
                flow.flow_type,
                FlowType::Serial
                    | FlowType::SerialShort
                    | FlowType::Cond
                    | FlowType::CondShort
                    | FlowType::Match
                    | FlowType::MatchShort
            )
    }

    /// Compile a flow expression (serial, parallel, etc.)
    fn compile_flow(&mut self, flow: &Flow) -> Result<RegisterId, String> {
        let saved_tail_position = self.in_tail_position;
        if !Self::flow_keeps_tail_position(flow) {
            self.in_tail_position = false;
        }
        let result = self.compile_flow_inner(flow);
        self.in_tail_position = saved_tail_position;
        result
    }

    fn compile_flow_inner(&mut self, flow: &Flow) -> Result<RegisterId, String> {
        match flow.flow_type {
            FlowType::Serial => {
                // Check if this flow has a result modifier - if so, use flow context
                if flow.result_modifier.is_some() {
                    return self.compile_serial_flow_with_modifier(flow);
                }

                // Execute expressions sequentially, return the last result
                let mut last_reg = self.allocate_register();

                // Activate flow-scoped aliases, saving previous state for restore
                let saved_aliases = if !flow.aliases.is_empty() {
                    Some(self.current_aliases.clone())
                } else {
                    None
                };
                let mut alias_cursor = 0;

                if flow.expressions.is_empty() {
                    // Empty flow returns null
                    let constant_id = self.program.add_constant(Constant::Val(Val::Null));
                    self.emit_instruction(Instruction::LoadConst {
                        dest: last_reg,
                        constant: constant_id,
                    });
                } else {
                    // TCO: Save the tail position state - only the last expression is in tail position
                    let saved_tail_position = self.in_tail_position;

                    // Compile each expression in sequence, detecting variable assignments
                    let mut i = 0;
                    while i < flow.expressions.len() {
                        // Activate any aliases whose position matches the current expression index
                        while alias_cursor < flow.aliases.len() && flow.aliases[alias_cursor].0 <= i
                        {
                            let (_, ref alias, ref source) = flow.aliases[alias_cursor];
                            self.current_aliases.insert(alias.clone(), source.clone());
                            alias_cursor += 1;
                        }

                        // TCO: Only the last expression in a serial flow is in tail position
                        // For variable assignments (i+1 pattern), check if the value expression is last
                        // A final binding is in tail position only when
                        // binding is all it does: a deep-path write or a
                        // typed binding's check still runs after its value.
                        let is_last_expression = i + 1 >= flow.expressions.len()
                            || (i + 2 >= flow.expressions.len()
                                && matches!(
                                    &flow.expressions[i],
                                    Value::Ref(Ref::Var(var_ref))
                                        if var_ref.var.deep_set.is_none()
                                            && var_ref.var.deep_path.is_none()
                                            && var_ref.var.type_annotation.is_none()
                                ));

                        // Set tail position: only true for last expression if flow itself is in tail position
                        self.in_tail_position = saved_tail_position && is_last_expression;

                        // Check for variable assignment pattern: Ref(Var(name)) followed by expression
                        if i + 1 < flow.expressions.len()
                            && let Value::Ref(Ref::Var(var_ref)) = &flow.expressions[i]
                        {
                            // This looks like a variable assignment: var_name expression
                            let var_name = var_ref.var.sym.name();
                            let value_expr = &flow.expressions[i + 1];

                            tracing::trace!(
                                "Compiler: Detected variable assignment in serial flow: '{}' = {:?}",
                                var_name,
                                value_expr
                            );

                            last_reg = self.compile_body_binding(&var_ref.var, value_expr)?;
                            i += 2; // Skip both expressions
                            continue;
                        }

                        // Not a variable assignment, compile normally
                        last_reg = self.compile_value(&flow.expressions[i])?;
                        i += 1;
                    }

                    // TCO: Restore tail position state
                    self.in_tail_position = saved_tail_position;
                }

                // Restore aliases to pre-flow state
                if let Some(saved) = saved_aliases {
                    self.current_aliases = saved;
                }

                Ok(last_reg)
            }
            FlowType::Pipe => {
                // Check if this flow has a result modifier - if so, use flow context
                if flow.result_modifier.is_some() {
                    return self.compile_pipe_flow_with_modifier(flow);
                }

                // Pipe flow: value |> function |> function
                if flow.expressions.len() < 2 {
                    return Err("Pipe flow requires at least 2 expressions".to_string());
                }

                // Start with the first expression (the initial value)
                let mut current_reg = self.compile_value(&flow.expressions[0])?;

                // Apply each subsequent expression as a function to the current value
                for i in 1..flow.expressions.len() {
                    let func_expr = &flow.expressions[i];

                    // The function expression should be compiled as a function call
                    // with the current value as the first argument
                    match func_expr {
                        Value::FnCall(fn_call) => {
                            // Create a new function call with current_reg as the first argument
                            // We need to inject the piped value as the first argument
                            current_reg = self.compile_piped_function_call(fn_call, current_reg)?;
                        }
                        Value::Lambda(lambda) => {
                            // Handle lambda expressions in pipe flows
                            current_reg = self.compile_piped_lambda_call(lambda, current_reg)?;
                        }
                        _ => {
                            // Bare references (`|> is-err`) and other
                            // function-valued expressions must prepare the
                            // piped argument exactly like the call form
                            // (`|> is-err()`) — including the lazy-thunk wrap
                            // when the target's first parameter is lazy, so
                            // Result values reach result-aware targets instead
                            // of halting at the pipe boundary. Synthesize a
                            // zero-arg call and reuse the piped-call path.
                            let synthesized = crate::lang::ast::FnCall {
                                function: Box::new(func_expr.clone()),
                                args: vec![],
                                result_path: None,
                                src: flow.src.clone(),
                            };
                            current_reg =
                                self.compile_piped_function_call(&synthesized, current_reg)?;
                        }
                    }
                }

                Ok(current_reg)
            }
            FlowType::Cond => {
                // Conditional flow: evaluate conditions in order, return first truthy result
                self.compile_cond_flow(flow, true) // true = short-circuit on first match
            }
            FlowType::CondAll => {
                // Conditional all flow: evaluate all conditions, return all truthy results
                self.compile_cond_flow(flow, false) // false = don't short-circuit
            }
            FlowType::Parallel | FlowType::ParallelShort => {
                // Parallel flow: variables can execute concurrently with dependency resolution
                // Check if this flow has a result modifier - if so, use flow context
                if flow.result_modifier.is_some() || flow.flow_type == FlowType::Parallel {
                    return self.compile_parallel_flow_with_modifier(flow);
                }

                // For ParallelShort without result modifier, fall back to serial execution
                // (parallel execution requires result modifier for proper variable tracking)
                tracing::warn!(
                    "Compiler: ParallelShort without result modifier - falling back to serial"
                );
                let mut last_reg = self.allocate_register();
                if flow.expressions.is_empty() {
                    let constant_id = self.program.add_constant(Constant::Val(Val::Null));
                    self.emit_instruction(Instruction::LoadConst {
                        dest: last_reg,
                        constant: constant_id,
                    });
                } else {
                    let mut i = 0;
                    while i < flow.expressions.len() {
                        if i + 1 < flow.expressions.len()
                            && let Value::Ref(Ref::Var(var_ref)) = &flow.expressions[i]
                        {
                            let var_name = var_ref.var.sym.name();
                            let value_expr = &flow.expressions[i + 1];
                            let value_reg = self.compile_value(value_expr)?;
                            if let Some(deep_set_path) = var_ref
                                .var
                                .deep_set
                                .as_ref()
                                .or(var_ref.var.deep_path.as_ref())
                            {
                                self.compile_deep_set_assignment(
                                    var_name,
                                    deep_set_path,
                                    value_reg,
                                )?;
                            } else {
                                let value_reg =
                                    self.constrain_binding(&var_ref.var, value_expr, value_reg);
                                self.store_variable(var_name, value_reg);
                            }
                            last_reg = value_reg;
                            i += 2;
                            continue;
                        }
                        last_reg = self.compile_value(&flow.expressions[i])?;
                        i += 1;
                    }
                }
                Ok(last_reg)
            }
            FlowType::Match | FlowType::MatchShort => {
                // Match flow: body contains MatchArm expressions
                // This is compiled like a match expression where the value to match
                // is the first parameter of the enclosing function
                self.compile_match_flow(flow, true) // true = short-circuit on first match
            }
            FlowType::MatchAll | FlowType::MatchAllShort => {
                // Match-all flow: execute all matching arms
                self.compile_match_flow(flow, false) // false = don't short-circuit
            }
            _ => {
                // Unhandled flow type
                tracing::warn!("Compiler: Unhandled flow type: {:?}", flow.flow_type);
                let reg = self.allocate_register();
                let constant_id = self.program.add_constant(Constant::Val(Val::Null));
                self.emit_instruction(Instruction::LoadConst {
                    dest: reg,
                    constant: constant_id,
                });
                Ok(reg)
            }
        }
    }

    /// Compile a reference (variable, namespace, or deferred)
    fn compile_reference(&mut self, hot_ref: &Ref) -> Result<RegisterId, String> {
        self.compile_reference_as(hot_ref, false)
    }

    /// [`Self::compile_reference`], for a reference that is `called` there
    /// and then or one that stands as a value.
    fn compile_reference_as(&mut self, hot_ref: &Ref, called: bool) -> Result<RegisterId, String> {
        match hot_ref {
            Ref::Var(var_ref) => {
                // Variable reference - check if it has a deep path (like colors.red)
                let var_name = &var_ref.var.sym.name();

                if let Some(deep_path) = &var_ref.var.deep_path {
                    if !called && let Some(lambda) = self.variant_constructor_closure(var_ref) {
                        return self.compile_lambda_internal(&lambda, false);
                    }
                    // This is a deep path access like colors.red
                    // First load the base variable, then traverse the deep path
                    let local_type_path = format!("{}/{}", self.current_namespace, var_name);
                    let local_type_exists = self
                        .program
                        .namespaces
                        .namespaces
                        .get(&self.current_namespace)
                        .is_some_and(|ns_info| ns_info.variables.contains_key(&local_type_path));

                    if !self.current_function_params.contains(&var_name.to_string())
                        && !self.is_local_name(var_name)
                        && !local_type_exists
                        && let Some(core_info) = self.core_variables.get(var_name)
                        && let crate::lang::ast::Value::TypeDef(type_def) = &core_info.value
                        && let Some(variants) = &type_def.variants
                    {
                        let full_type_name = format!("{}/{}", core_info.namespace_path, var_name);
                        let variant_map: indexmap::IndexMap<String, Option<String>> = variants
                            .iter()
                            .map(|v| (v.name.name().to_string(), v.type_ref.clone()))
                            .collect();
                        let type_ref = crate::lang::refs::TypeRef::new(full_type_name, variant_map);
                        let type_ref_constant = self
                            .program
                            .add_constant(Constant::VariantTypeRef(type_ref));
                        let type_ref_reg = self.allocate_register();
                        self.emit_instruction(Instruction::LoadTypeRef {
                            dest: type_ref_reg,
                            type_ref: type_ref_constant,
                        });
                        return self.compile_deep_path_access(type_ref_reg, deep_path);
                    }

                    let base_reg = self.allocate_register();
                    let var_name_constant = self
                        .program
                        .add_constant(Constant::Val(Val::from(var_name.to_string())));

                    self.emit_instruction(Instruction::LoadVar {
                        dest: base_reg,
                        var_name: var_name_constant,
                    });

                    // Now traverse the deep path
                    let result_reg = self.compile_deep_path_access(base_reg, deep_path)?;

                    tracing::trace!(
                        "Compiler: Generated deep path access for '{}.{:?}'",
                        var_name,
                        deep_path
                    );

                    Ok(result_reg)
                } else {
                    // Regular variable reference without deep path
                    let reg = self.allocate_register();

                    // Check if this is a function parameter, a function defined
                    // in an enclosing body, or another local: each is a local
                    // value, which shadows a function of the same name. So is
                    // a type declared in a body whose closure holds something
                    // (the types its fields name): its value is that closure.
                    if self.current_function_params.contains(&var_name.to_string())
                        || self
                            .local_function_names
                            .iter()
                            .any(|name| name == var_name)
                        || self.is_local_name(var_name)
                        || self.calls_closure(var_name)
                    {
                        // This is a function parameter - generate LoadVar instruction for parameter
                        let var_name_constant = self
                            .program
                            .add_constant(Constant::Val(Val::from(var_name.to_string())));

                        self.emit_instruction(Instruction::LoadVar {
                            dest: reg,
                            var_name: var_name_constant,
                        });

                        tracing::trace!(
                            "Compiler: Generated LoadVar for function parameter '{}'",
                            var_name
                        );
                    } else {
                        // Check if this variable name corresponds to a function in the current namespace
                        let qualified_function_name =
                            format!("{}/{}", self.current_namespace, var_name);

                        if self.function_mapping.contains_key(&qualified_function_name) {
                            // This is a function reference in the current namespace
                            // Generate LoadFunctionRef to load the function reference
                            let fn_name_id =
                                self.program.add_string_ref(qualified_function_name.clone());
                            self.emit_instruction(Instruction::LoadFunctionRef {
                                dest: reg,
                                function_name: fn_name_id,
                            });

                            tracing::trace!(
                                "Compiler: Generated LoadFunctionRef for qualified function '{}'",
                                qualified_function_name
                            );
                        } else {
                            // This is a namespace variable - generate LoadVar instruction for namespace variable
                            let var_name_constant = self
                                .program
                                .add_constant(Constant::Val(Val::from(var_name.to_string())));

                            self.emit_instruction(Instruction::LoadVar {
                                dest: reg,
                                var_name: var_name_constant,
                            });

                            tracing::trace!(
                                "Compiler: Generated LoadVar for namespace variable '{}'",
                                var_name
                            );
                        }
                    }

                    Ok(reg)
                }
            }
            Ref::Ns(ns_ref) => {
                // Namespace reference - construct full name and load
                // First, resolve any namespace aliases
                let resolved_ns_ref = self.resolve_ns_ref_alias(ns_ref);

                // An enum variant, `::ns/Type.Variant`: load the type and take
                // the variant from it, as for `Type.Variant`.
                if let Some((type_name, variant)) = resolved_ns_ref
                    .function_name
                    .as_deref()
                    .and_then(|name| name.split_once('.'))
                {
                    let type_reg = self.allocate_register();
                    let type_name_constant = self.program.add_constant(Constant::Val(Val::from(
                        format!("{}/{}", resolved_ns_ref.ns, type_name),
                    )));
                    self.emit_instruction(Instruction::LoadVar {
                        dest: type_reg,
                        var_name: type_name_constant,
                    });
                    return self.compile_deep_path_access(
                        type_reg,
                        &crate::lang::ast::DeepPath::Key(variant.to_string()),
                    );
                }

                let reg = self.allocate_register();
                let namespace_parts: Vec<String> = resolved_ns_ref
                    .ns
                    .0
                    .iter()
                    .map(|ns_part| match ns_part {
                        crate::lang::ast::NsPathPart::Sym(sym) => match sym {
                            crate::lang::ast::Sym::String(s) => s.clone(),
                        },
                    })
                    .collect();

                tracing::trace!(
                    "Compiler: Processing namespace reference in compile_reference: {:?} -> {:?} (current namespace: {})",
                    ns_ref,
                    resolved_ns_ref,
                    self.current_namespace
                );

                // Construct full name including function name if available
                // For function references like ::hot::ctx/ctx-set, we need to include the function name
                let full_name = if let Some(func_name) = &resolved_ns_ref.function_name {
                    // If function_name is available, this is a function reference like ::openai::api/request
                    let constructed_name =
                        format!("::{}/{}", namespace_parts.join("::"), func_name);
                    tracing::trace!(
                        "Compiler: Constructed full_name '{}' from ns_parts: {:?}, function_name: {:?}",
                        constructed_name,
                        namespace_parts,
                        func_name
                    );
                    constructed_name
                } else {
                    // Just the namespace path (with leading ::)
                    let constructed_name = format!("::{}", namespace_parts.join("::"));
                    tracing::trace!(
                        "Compiler: Constructed bare namespace '{}' from ns_parts: {:?}",
                        constructed_name,
                        namespace_parts
                    );
                    constructed_name
                };

                // Check if this looks like a function reference (contains '/')
                tracing::trace!(
                    "Compiler: Checking if '{}' contains '/': {}",
                    full_name,
                    full_name.contains('/')
                );
                if full_name.contains('/') {
                    // Anything with '/' is either a function reference or variable/type reference
                    // Namespace references use '::' exclusively (e.g., ::hot::io)
                    // Use the pre-extracted known_functions registry which includes all functions
                    // regardless of compilation order
                    let is_function = self.is_known_function(&full_name)
                        || full_name.ends_with("/call-lib")
                        || full_name.ends_with("/call");

                    if is_function {
                        // This is a function reference (built-in or user-defined)
                        // Generate LoadFunctionRef to load the actual function reference
                        let fn_name_id = self.program.add_string_ref(full_name.clone());
                        self.emit_instruction(Instruction::LoadFunctionRef {
                            dest: reg,
                            function_name: fn_name_id,
                        });

                        tracing::trace!(
                            "Compiler: Generated LoadFunctionRef for function reference '{}'",
                            full_name
                        );
                    } else {
                        // This is a variable reference like "::hot::dev/a"
                        // Generate LoadVar instruction for qualified variable lookup
                        let var_name_constant = self
                            .program
                            .add_constant(Constant::Val(Val::from(full_name.clone())));

                        self.emit_instruction(Instruction::LoadVar {
                            dest: reg,
                            var_name: var_name_constant,
                        });

                        tracing::trace!(
                            "Compiler: Generated LoadVar for qualified variable reference '{}'",
                            full_name
                        );
                    }
                } else {
                    // This is a bare namespace reference like ::hot::io
                    // Create a proper Namespace type value using ::hot::type/Namespace constructor
                    tracing::trace!(
                        "Compiler: Creating Namespace type value for bare namespace reference '{}'",
                        full_name
                    );

                    // First, create the namespace string argument
                    let arg_reg = self.allocate_register();
                    let ns_constant = self
                        .program
                        .add_constant(Constant::Val(Val::from(full_name.clone())));
                    self.emit_instruction(Instruction::LoadConst {
                        dest: arg_reg,
                        constant: ns_constant,
                    });

                    // Call the Namespace constructor using CallLibBuiltin
                    // First, create a function reference for the Namespace constructor
                    let fn_ref_reg = self.allocate_register();
                    let fn_name_constant = self
                        .program
                        .add_constant(Constant::Val(Val::from("::hot::type/Namespace")));
                    self.emit_instruction(Instruction::LoadConst {
                        dest: fn_ref_reg,
                        constant: fn_name_constant,
                    });

                    // Create a vector containing the argument
                    let args_reg = self.allocate_register();
                    self.emit_instruction(Instruction::MakeVec {
                        dest: args_reg,
                        elements_start: arg_reg,
                        count: 1,
                    });

                    // Call the constructor
                    self.emit_instruction(Instruction::CallLibBuiltin {
                        dest: reg,
                        function: fn_ref_reg,
                        args: args_reg,
                    });
                }
                Ok(reg)
            }
        }
    }

    /// Compile match expression for variant unions
    /// match value { Variant1 => body1, Variant2(binding) => body2 }
    /// Uses the flow infrastructure (BeginFlow/EndFlow) for proper result modifier support
    /// Check if match arms contain Result.Ok or Result.Err patterns
    fn match_has_result_patterns(&self, arms: &[crate::lang::ast::MatchArm]) -> bool {
        let atom_is_result = |type_name: &Option<String>| {
            type_name.as_ref().is_some_and(|type_name| {
                let (resolved, _) = self.resolve_type_path(type_name);
                resolved == "::hot::type/Result"
            })
        };
        arms.iter().any(|arm| {
            atom_is_result(&arm.type_name)
                || arm
                    .alternatives
                    .iter()
                    .any(|alt| atom_is_result(&alt.type_name))
        })
    }

    /// True if the pattern atom is a `Result.Ok` / `Result.Err` variant match.
    fn is_result_ok_err_atom(&self, type_name: &Option<String>, variant: &Option<String>) -> bool {
        matches!((type_name, variant), (Some(type_name), Some(variant))
        if {
            let (resolved, _) = self.resolve_type_path(type_name);
            resolved == "::hot::type/Result" && (variant == "Ok" || variant == "Err")
        })
    }

    /// In a match whose arms name `Result`, whether the pattern atom tests the
    /// Result itself: a `Result` pattern, `Any`, or the default. Any other atom
    /// tests the value an `Ok` holds.
    fn atom_tests_result(
        &self,
        type_name: &Option<String>,
        variant: &Option<String>,
        value_literal: &Option<Box<Value>>,
    ) -> bool {
        if value_literal.is_some() {
            return false;
        }
        match type_name {
            Some(type_name) => {
                let (resolved, _) = self.resolve_type_path(type_name);
                resolved == "::hot::type/Result" || resolved == "::hot::type/Any"
            }
            None => variant.is_none(),
        }
    }

    /// Whether `arm` is a single `Enum.Variant` atom whose variant carries a
    /// payload other than a record.
    fn arm_binds_plain_payload(&self, arm: &crate::lang::ast::MatchArm) -> bool {
        let (Some(type_name), Some(variant)) = (&arm.type_name, &arm.variant) else {
            return false;
        };
        if !arm.alternatives.is_empty() {
            return false;
        }
        let (enum_name, _) = self.resolve_type_path(type_name);
        let enum_name = if enum_name.starts_with("::") {
            enum_name
        } else {
            format!("::{enum_name}")
        };
        self.plain_payload_variants
            .contains(&format!("{enum_name}.{variant}"))
    }

    /// Human-readable name for one match-arm pattern atom, used for match-all
    /// result keys and branch names (union arms join their atoms with " | ").
    fn match_atom_branch_name(
        type_name: &Option<String>,
        variant: &Option<String>,
        value_literal: &Option<Box<Value>>,
    ) -> String {
        if let Some(value_literal) = value_literal {
            // For value arms, use a string representation of the literal as the key
            match value_literal.as_ref() {
                Value::Val(val, _) => val.format(crate::val::ValFormat::Hot),
                _ => "_value".to_string(),
            }
        } else {
            // A type declared in a function body goes by the name it is
            // written with.
            let written = |type_name: &str| local_names::strip_local_owner(type_name).into_owned();
            match (type_name, variant) {
                (Some(type_name), Some(variant)) => format!("{}.{}", written(type_name), variant),
                (Some(type_name), None) => written(type_name),
                (None, Some(variant)) => variant.clone(),
                (None, None) => "_".to_string(),
            }
        }
    }

    /// Emit the test for one match-arm pattern atom into `dest`. When the arms
    /// name `Result`, an atom that doesn't test the Result itself tests the
    /// value an `Ok` holds, and never matches an `Err`.
    fn emit_match_atom_test(
        &mut self,
        dest: RegisterId,
        subject: MatchSubject,
        type_name: &Option<String>,
        variant: &Option<String>,
        value_literal: &Option<Box<Value>>,
    ) -> Result<(), String> {
        let Some(ok) = subject
            .ok
            .filter(|_| !self.atom_tests_result(type_name, variant, value_literal))
        else {
            return self.emit_match_atom_comparison(
                dest,
                subject.value,
                subject.type_path,
                type_name,
                variant,
                value_literal,
            );
        };

        // `and(is-ok, test)` through CallLibBuiltin, as union arms fold with
        // `or`. MakeVec reads consecutive registers.
        let args_start_reg = self.allocate_register();
        let held_test_reg = self.allocate_register();
        self.emit_instruction(Instruction::Move {
            dest: args_start_reg,
            src: ok.is_ok,
        });
        self.emit_match_atom_comparison(
            held_test_reg,
            ok.value,
            ok.type_path,
            type_name,
            variant,
            value_literal,
        )?;
        let args_reg = self.allocate_register();
        self.emit_instruction(Instruction::MakeVec {
            dest: args_reg,
            elements_start: args_start_reg,
            count: 2,
        });
        let and_fn_reg = self.allocate_register();
        let and_fn_constant = self
            .program
            .add_constant(Constant::Val(Val::from("::hot::bool/and")));
        self.emit_instruction(Instruction::LoadConst {
            dest: and_fn_reg,
            constant: and_fn_constant,
        });
        self.emit_instruction(Instruction::CallLibBuiltin {
            dest,
            function: and_fn_reg,
            args: args_reg,
        });
        Ok(())
    }

    /// Emit the comparison for one match-arm pattern atom into `dest`.
    fn emit_match_atom_comparison(
        &mut self,
        dest: RegisterId,
        value_reg: RegisterId,
        type_field_reg: RegisterId,
        type_name: &Option<String>,
        variant: &Option<String>,
        value_literal: &Option<Box<Value>>,
    ) -> Result<(), String> {
        if let Some(value_literal) = value_literal {
            // Value equality arm: compare subject value directly against the literal
            let literal_reg = self.compile_value(value_literal)?;
            self.emit_instruction(Instruction::Eq {
                dest,
                left: value_reg,
                right: literal_reg,
            });
            return Ok(());
        }
        match (type_name, variant) {
            (Some(type_name), Some(variant)) => {
                // Qualified variant (Type.Variant) - resolve type and do exact match
                let (full_type_path, was_found) = self.resolve_type_path(type_name);

                if !was_found {
                    return Err(format!(
                        "Type '{}' in match pattern could not be resolved. \
                     Type aliases used in match patterns must be defined at namespace level, \
                     not inside function bodies.",
                        type_name
                    ));
                }

                let full_variant_path = format!("{}.{}", full_type_path, variant);

                // Load the expected full type path
                let expected_type_reg = self.allocate_register();
                let expected_type_constant = self
                    .program
                    .add_constant(Constant::Val(Val::from(full_variant_path)));
                self.emit_instruction(Instruction::LoadConst {
                    dest: expected_type_reg,
                    constant: expected_type_constant,
                });

                // Compare: $type == expected full path (exact match)
                self.emit_instruction(Instruction::Eq {
                    dest,
                    left: type_field_reg,
                    right: expected_type_reg,
                });
            }
            (Some(type_name), None) => {
                // Type-level matching (any variant of Type)
                // For primitives like Int: exact match on "::hot::type/Int"
                // For enums like Result.Ok: prefix match on "::hot::type/Result."
                //
                // Use the IsType instruction which handles both cases correctly
                // without going through function call (avoids Result auto-unwrapping)
                let (full_type_path, was_found) = self.resolve_type_path(type_name);

                if !was_found {
                    return Err(format!(
                        "Type '{}' in match pattern could not be resolved. \
                     Type aliases used in match patterns must be defined at namespace level, \
                     not inside function bodies.",
                        type_name
                    ));
                }

                // `Any` is the top type: it matches every value, so compile the
                // check to a constant `true`. The IsType paths compare concrete
                // type paths/tokens and would never match it (the `is-type`
                // native special-cases Any the same way).
                if full_type_path == "::hot::type/Any" {
                    let true_constant = self.program.add_constant(Constant::Val(Val::Bool(true)));
                    self.emit_instruction(Instruction::LoadConst {
                        dest,
                        constant: true_constant,
                    });
                    return Ok(());
                }

                // A refinement or closed literal union, or an alias composed
                // of them (`Day type Weekday | Weekend`): its values are plain
                // base values, so the arm is a guard that checks them.
                if let Some(spec) = self.untagged_alias_spec(&full_type_path) {
                    let checked = self.emit_constraint_check(
                        value_reg,
                        spec,
                        &constraint_specs::Boundary::new("match"),
                        true,
                    );
                    self.emit_instruction(Instruction::Move { dest, src: checked });
                    return Ok(());
                }

                // Load the expected type path as a string
                let expected_type_reg = self.allocate_register();
                let expected_type_constant = self
                    .program
                    .add_constant(Constant::Val(Val::from(full_type_path.clone())));
                self.emit_instruction(Instruction::LoadConst {
                    dest: expected_type_reg,
                    constant: expected_type_constant,
                });

                // Use IsType instruction for unified type checking
                // This handles: exact match (primitives) OR prefix match (enum variants)
                self.emit_instruction(Instruction::IsType {
                    dest,
                    value: value_reg,
                    type_path: expected_type_reg,
                });
            }
            (None, Some(variant)) => {
                // Bare variant name (deprecated) - use suffix matching
                let arm_suffix_reg = self.allocate_register();
                let suffix = format!(".{}", variant);
                let arm_suffix_constant =
                    self.program.add_constant(Constant::Val(Val::from(suffix)));
                self.emit_instruction(Instruction::LoadConst {
                    dest: arm_suffix_reg,
                    constant: arm_suffix_constant,
                });

                // Compare: $type ends with ".Variant"
                self.emit_instruction(Instruction::StrEndsWith {
                    dest,
                    string: type_field_reg,
                    suffix: arm_suffix_reg,
                });
            }
            (None, None) => {
                // Default arm - always matches
                let true_reg = self.allocate_register();
                let true_constant = self.program.add_constant(Constant::Val(Val::Bool(true)));
                self.emit_instruction(Instruction::LoadConst {
                    dest: true_reg,
                    constant: true_constant,
                });
                self.emit_instruction(Instruction::Move {
                    dest,
                    src: true_reg,
                });
            }
        }
        Ok(())
    }

    fn compile_match_expression(
        &mut self,
        match_expr: &crate::lang::ast::MatchExpr,
    ) -> Result<RegisterId, String> {
        // Allocate a unique id for this match instance so its branch names don't
        // collide with sibling/nested cond/match flows after string interning.
        // See `next_cond_id` doc on `Compiler` for the original bug.
        let cond_id = self.next_cond_id;
        self.next_cond_id += 1;
        let implicit_bindings = self.implicit_arm_bindings.take();

        // Compile the value being matched. The arms still run after it, so
        // it is never in tail position; an arm body is only when the match
        // returns that one arm's value.
        let arms_tail_position = self.in_tail_position
            && !match_expr.match_all
            && matches!(
                match_expr.result_modifier,
                None | Some(crate::lang::ast::ResultModifier::One)
            );
        let saved_tail_position = self.in_tail_position;
        self.in_tail_position = false;
        let value_reg = self.compile_value(&match_expr.value);
        self.in_tail_position = saved_tail_position;
        let value_reg = value_reg?;

        // Extract the match subject variable name (if any) for auto-shadowing
        // in variant arms. When users write `match result { Result.Err => { ... } }`,
        // `result` inside the arm should refer to the unwrapped $val payload.
        // A path (`match order.status`) names a field, not a variable to shadow.
        let match_subject_var_name = match match_expr.value.as_ref() {
            crate::lang::ast::Value::Ref(crate::lang::ast::Ref::Var(var_ref))
                if var_ref.var.deep_path.is_none() && var_ref.var.deep_set.is_none() =>
            {
                Some(var_ref.var.sym.name().to_string())
            }
            _ => None,
        };

        // If match arms contain Result patterns (Result.Ok / Result.Err),
        // ensure the subject is wrapped in a Result type. This makes
        // `match fn_call_result { Result.Ok => ... }` work even when the
        // function return value is not explicitly wrapped in Result.Ok.
        let has_result_arms = self.match_has_result_patterns(&match_expr.arms);
        let value_reg = if has_result_arms {
            let wrapped_reg = self.allocate_register();
            self.emit_instruction(Instruction::EnsureResult {
                dest: wrapped_reg,
                value: value_reg,
            });
            wrapped_reg
        } else if matches!(
            match_expr.value.as_ref(),
            Value::Val(val, _) if !matches!(val, Val::Map(_) | Val::Box(_))
        ) {
            value_reg
        } else {
            // Without them the match takes its subject as a parameter takes
            // its argument: an Ok unwraps, and an Err halts.
            let subject_reg = self.allocate_register();
            self.emit_instruction(Instruction::ConsumeResult {
                dest: subject_reg,
                value: value_reg,
            });
            subject_reg
        };

        // Allocate result register
        let result_reg = self.allocate_register();

        // Determine flow type and result modifier
        // match -> Match (short-circuit), match-all -> MatchAll (execute all)
        let flow_type = if match_expr.match_all {
            crate::lang::bytecode::FlowType::MatchAll
        } else {
            crate::lang::bytecode::FlowType::Match
        };

        // Map AST ResultModifier to bytecode FlowResultModifier
        // Default: match -> One, match-all -> Map (like cond/cond-all)
        let result_modifier = match &match_expr.result_modifier {
            Some(crate::lang::ast::ResultModifier::Map) => {
                crate::lang::bytecode::FlowResultModifier::Map
            }
            Some(crate::lang::ast::ResultModifier::Vec) => {
                crate::lang::bytecode::FlowResultModifier::Vec
            }
            Some(crate::lang::ast::ResultModifier::One) => {
                crate::lang::bytecode::FlowResultModifier::One
            }
            None => {
                // Default based on flow type: match -> One, match-all -> Map
                if match_expr.match_all {
                    crate::lang::bytecode::FlowResultModifier::Map
                } else {
                    crate::lang::bytecode::FlowResultModifier::One
                }
            }
        };

        // Begin the flow context
        self.emit_instruction(Instruction::BeginFlow {
            flow_type,
            result_modifier,
            source: self.source_to_location(&match_expr.src).map(Box::new),
            origin_name: None,
        });

        // A match no arm takes is null. EndFlow keeps the register when no
        // arm ran, so without this it returned whatever an earlier call of
        // the same body had left there.
        if !match_expr.match_all {
            let null_constant = self.program.add_constant(Constant::Val(Val::Null));
            self.emit_instruction(Instruction::LoadConst {
                dest: result_reg,
                constant: null_constant,
            });
        }

        // Get the type path of the matched value (works for primitives and custom types)
        let type_field_reg = self.allocate_register();
        self.emit_instruction(Instruction::GetTypePath {
            dest: type_field_reg,
            value: value_reg,
        });

        // With arms naming `Result`, the other arms test what the subject
        // holds: `"a" =>` matches `Ok("a")`, and none of them matches an Err.
        let ok = if has_result_arms {
            let ok_type_reg = self.allocate_register();
            let ok_type_constant = self
                .program
                .add_constant(Constant::Val(Val::from("::hot::type/Result.Ok")));
            self.emit_instruction(Instruction::LoadConst {
                dest: ok_type_reg,
                constant: ok_type_constant,
            });
            let is_ok_reg = self.allocate_register();
            self.emit_instruction(Instruction::Eq {
                dest: is_ok_reg,
                left: type_field_reg,
                right: ok_type_reg,
            });
            let held_reg = self.allocate_register();
            self.emit_instruction(Instruction::ExtractInnerVal {
                dest: held_reg,
                src: value_reg,
            });
            let held_type_reg = self.allocate_register();
            self.emit_instruction(Instruction::GetTypePath {
                dest: held_type_reg,
                value: held_reg,
            });
            Some(MatchOkPayload {
                is_ok: is_ok_reg,
                value: held_reg,
                type_path: held_type_reg,
            })
        } else {
            None
        };
        let subject = MatchSubject {
            value: value_reg,
            type_path: type_field_reg,
            ok,
        };

        // For each arm, emit comparison and body using CondBranchStart/CondBranchEnd
        for (arm_index, arm) in match_expr.arms.iter().enumerate() {
            let implicit_binding = implicit_bindings
                .as_ref()
                .is_some_and(|flags| flags.get(arm_index) == Some(&true));
            let cmp_result_reg = self.allocate_register();

            // Construct the branch name for result collection (match-all keys).
            // Suffix with cond_id so branch names don't collide across sibling/
            // nested match expressions after string interning.
            let mut base_branch_name =
                Self::match_atom_branch_name(&arm.type_name, &arm.variant, &arm.value_literal);
            for alt in &arm.alternatives {
                base_branch_name.push_str(" | ");
                base_branch_name.push_str(&Self::match_atom_branch_name(
                    &alt.type_name,
                    &alt.variant,
                    &alt.value_literal,
                ));
            }
            let branch_name = format!("{}\0c{}", base_branch_name, cond_id);

            // Emit comparison instruction(s)
            if arm.alternatives.is_empty() {
                self.emit_match_atom_test(
                    cmp_result_reg,
                    subject,
                    &arm.type_name,
                    &arm.variant,
                    &arm.value_literal,
                )?;
            } else {
                // Union arm (`A | B => ...`): compute each atom's comparison,
                // then fold them with `::hot::bool/or`. There is no Or
                // instruction and the compiler never emits jumps (JumpIf
                // offsets are absolute), so the fold goes through
                // CallLibBuiltin — `or` is exempt from strict-argument
                // preparation and its result is the first truthy value.
                let atom_count = 1 + arm.alternatives.len();

                // MakeVec reads consecutive registers, so reserve all atom
                // destinations up front (the comparisons allocate scratch
                // registers of their own).
                let atoms_start_reg = self.allocate_register();
                for _ in 1..atom_count {
                    self.allocate_register();
                }

                self.emit_match_atom_test(
                    atoms_start_reg,
                    subject,
                    &arm.type_name,
                    &arm.variant,
                    &arm.value_literal,
                )?;
                for (i, alt) in arm.alternatives.iter().enumerate() {
                    self.emit_match_atom_test(
                        atoms_start_reg + 1 + i as RegisterId,
                        subject,
                        &alt.type_name,
                        &alt.variant,
                        &alt.value_literal,
                    )?;
                }

                let args_reg = self.allocate_register();
                self.emit_instruction(Instruction::MakeVec {
                    dest: args_reg,
                    elements_start: atoms_start_reg,
                    count: atom_count as u16,
                });
                let or_fn_reg = self.allocate_register();
                let or_fn_constant = self
                    .program
                    .add_constant(Constant::Val(Val::from("::hot::bool/or")));
                self.emit_instruction(Instruction::LoadConst {
                    dest: or_fn_reg,
                    constant: or_fn_constant,
                });
                self.emit_instruction(Instruction::CallLibBuiltin {
                    dest: cmp_result_reg,
                    function: or_fn_reg,
                    args: args_reg,
                });
            }

            // Emit conditional branch start
            let branch_name_id = self.program.add_string_ref(branch_name.clone());
            self.emit_instruction(Instruction::CondBranchStart {
                branch_name: branch_name_id,
                condition: cmp_result_reg,
                skip_target: 0, // Placeholder
            });

            // Enter a new lexical scope for this branch
            let scope = self.enter_branch_scope();

            // For Result.Ok/Result.Err arms, unwrap $val so the matched variable
            // refers to the payload, not the Result wrapper. This prevents
            // TemplateInterpolate from throwing on Result.Err values inside match
            // arms where the user explicitly handles the error case.
            // Union arms unwrap only when EVERY atom is a Result.Ok/Err
            // variant (e.g. `Result.Ok | Result.Err =>`); mixing a Result
            // variant with a non-Result atom keeps the full value.
            let is_result_variant = self.is_result_ok_err_atom(&arm.type_name, &arm.variant)
                && arm
                    .alternatives
                    .iter()
                    .all(|alt| self.is_result_ok_err_atom(&alt.type_name, &alt.variant));

            // An arm whose atoms all test what a Result subject holds binds
            // that value, and sees it through the subject as a `Result.Ok`
            // arm does.
            let held_reg = subject
                .ok
                .filter(|_| {
                    !self.atom_tests_result(&arm.type_name, &arm.variant, &arm.value_literal)
                        && arm.alternatives.iter().all(|alt| {
                            !self.atom_tests_result(
                                &alt.type_name,
                                &alt.variant,
                                &alt.value_literal,
                            )
                        })
                })
                .map(|ok| ok.value);
            let arm_value_reg = held_reg.unwrap_or(value_reg);

            if is_result_variant {
                let unwrapped_reg = self.allocate_register();
                self.emit_instruction(Instruction::ExtractInnerVal {
                    dest: unwrapped_reg,
                    src: value_reg,
                });

                // If there's an explicit binding, bind the unwrapped value
                if let Some(binding) = &arm.binding {
                    self.store_variable(binding, unwrapped_reg);
                }

                // If the match subject is a variable, shadow it with the unwrapped
                // value so that `${result}` in template literals uses the payload
                if let Some(ref var_name) = match_subject_var_name
                    && arm.binding.as_deref() != Some(var_name)
                {
                    self.store_variable(var_name, unwrapped_reg);
                }
            } else if self.arm_binds_plain_payload(arm) {
                // An `Enum.Variant` arm whose payload is not a record (a Vec,
                // a Str): field access can't reach it through the variant,
                // so the arm's binding is the payload. The matched variable
                // keeps the variant, so an arm can pass it on as the enum.
                // A record variant's binding keeps the variant, whose fields
                // read through to the payload.
                // A `fn match` parameter is the arm's implicit binding, so it
                // keeps the variant too.
                if let Some(binding) = &arm.binding {
                    if implicit_binding {
                        self.store_variable(binding, arm_value_reg);
                    } else {
                        let payload_reg = self.allocate_register();
                        self.emit_instruction(Instruction::ExtractInnerVal {
                            dest: payload_reg,
                            src: arm_value_reg,
                        });
                        self.store_variable(binding, payload_reg);
                    }
                }
                if let Some(held_reg) = held_reg
                    && let Some(ref var_name) = match_subject_var_name
                    && arm.binding.as_deref() != Some(var_name)
                {
                    self.store_variable(var_name, held_reg);
                }
            } else {
                // Other arms: use the full value for bindings
                if let Some(binding) = &arm.binding {
                    self.store_variable(binding, arm_value_reg);
                }
                if let Some(held_reg) = held_reg
                    && let Some(ref var_name) = match_subject_var_name
                    && arm.binding.as_deref() != Some(var_name)
                {
                    self.store_variable(var_name, held_reg);
                }
            }

            // Compile the body
            let saved_tail_position = self.in_tail_position;
            self.in_tail_position = arms_tail_position;
            let body_result = self.compile_value(&arm.body);
            self.in_tail_position = saved_tail_position;
            let body_result_reg = body_result?;

            // Exit the lexical scope
            self.exit_branch_scope(scope);

            // Store the branch result
            let branch_end_name_id = self.program.add_string_ref(branch_name.clone());
            self.emit_instruction(Instruction::CondBranchEnd {
                branch_name: branch_end_name_id,
                result: body_result_reg,
            });
        }

        // End the flow and collect results into result_reg
        self.emit_instruction(Instruction::EndFlow { dest: result_reg });

        Ok(result_reg)
    }

    /// Compile conditional flow (Cond or CondAll)
    fn compile_cond_flow(
        &mut self,
        flow: &Flow,
        short_circuit: bool,
    ) -> Result<RegisterId, String> {
        // Conditional flows work with condition => result pairs
        // Each expression should be a Value::Cond(condition, result) or a default result

        let result_reg = self.allocate_register();
        let mut has_default = false;
        let mut branch_results = Vec::new();

        // Allocate a unique id for this cond instance so its branch names don't
        // collide with sibling/nested cond flows after string interning.
        // See `next_cond_id` doc on `Compiler` for the original bug.
        let cond_id = self.next_cond_id;
        self.next_cond_id += 1;

        // Begin the flow context for proper short-circuiting
        let flow_type = if short_circuit {
            crate::lang::bytecode::FlowType::Cond
        } else {
            crate::lang::bytecode::FlowType::CondAll
        };

        // Map AST ResultModifier to bytecode FlowResultModifier
        // Default: cond -> One, cond-all -> Map
        let result_modifier = match flow.result_modifier {
            Some(crate::lang::ast::ResultModifier::Map) => {
                crate::lang::bytecode::FlowResultModifier::Map
            }
            Some(crate::lang::ast::ResultModifier::Vec) => {
                crate::lang::bytecode::FlowResultModifier::Vec
            }
            Some(crate::lang::ast::ResultModifier::One) => {
                crate::lang::bytecode::FlowResultModifier::One
            }
            None => {
                // Default based on flow type: cond -> One, cond-all -> Map
                if short_circuit {
                    crate::lang::bytecode::FlowResultModifier::One
                } else {
                    crate::lang::bytecode::FlowResultModifier::Map
                }
            }
        };

        self.emit_instruction(Instruction::BeginFlow {
            flow_type,
            result_modifier,
            source: self.source_to_location(&flow.src).map(Box::new),
            origin_name: None,
        });

        // Initialize result register with null (in case no conditions match)
        let null_constant = self.program.add_constant(Constant::Val(Val::Null));
        self.emit_instruction(Instruction::LoadConst {
            dest: result_reg,
            constant: null_constant,
        });

        // TCO: Save tail position - cond branches are in tail position if the cond itself is
        let saved_tail_position = self.in_tail_position;

        for (i, expr) in flow.expressions.iter().enumerate() {
            match expr {
                Value::Cond(branch_name_opt, condition, result_flow) => {
                    // TCO: Condition evaluation is NOT in tail position
                    self.in_tail_position = false;
                    // Compile the condition
                    let condition_reg = self.compile_value(condition)?;

                    // Use provided branch label if available, otherwise generate.
                    // Suffix every name with `\0c<cond_id>` so identical labels in
                    // sibling/nested conds don't collide via string interning
                    // (the VM short-circuit logic compares ConstantIds). The
                    // NUL byte cannot appear in a user-supplied label, so the
                    // suffix is unambiguously strippable for user-facing names
                    // (see `vm::user_facing_branch_name`).
                    let branch_name = match branch_name_opt {
                        Some(label) => format!("{}\0c{}", label, cond_id),
                        None => format!("cond_branch_{}\0c{}", i, cond_id),
                    };

                    // Emit conditional branch start (using placeholder jump offset for now)
                    let branch_name_id = self.program.add_string_ref(branch_name.clone());
                    self.emit_instruction(Instruction::CondBranchStart {
                        branch_name: branch_name_id,
                        condition: condition_reg,
                        skip_target: 0, // Placeholder - would need proper jump calculation
                    });

                    // Enter a new lexical scope for this conditional branch
                    // This is crucial because the VM always executes all branches
                    let scope = self.enter_branch_scope();

                    // TCO: Branch result IS in tail position if the cond is in tail position
                    self.in_tail_position = saved_tail_position;

                    // Compile the result flow - ensure it's treated as a serial flow for variable assignments
                    let branch_result_reg = match result_flow.flow_type {
                        FlowType::Serial => {
                            // Already a serial flow, compile normally
                            self.compile_flow(result_flow)?
                        }
                        _ => {
                            // Convert to serial flow to ensure variable assignments work
                            tracing::trace!(
                                "Compiler: Converting cond branch to serial flow for proper variable assignment handling"
                            );
                            let serial_flow = Flow {
                                flow_type: FlowType::Serial,
                                expressions: result_flow.expressions.clone(),
                                result_modifier: result_flow.result_modifier.clone(),
                                src: result_flow.src.clone(),
                                aliases: result_flow.aliases.clone(),
                            };
                            self.compile_flow(&serial_flow)?
                        }
                    };

                    // Exit the lexical scope for this conditional branch
                    self.exit_branch_scope(scope);

                    // Store the branch result
                    let branch_end_name_id = self.program.add_string_ref(branch_name.clone());
                    self.emit_instruction(Instruction::CondBranchEnd {
                        branch_name: branch_end_name_id,
                        result: branch_result_reg,
                    });

                    branch_results.push((branch_name, branch_result_reg));

                    // For short-circuit (Cond), we would emit a jump to end after first match
                    // For now, we'll handle this in the VM
                }
                _ => {
                    // This might be a default case (=> { result }) or a standalone expression
                    // TCO: Default case is in tail position if the cond is in tail position
                    self.in_tail_position = saved_tail_position;

                    // For now, treat it as a default case
                    // IMPORTANT: Wrap default branch in CondBranchStart/CondBranchEnd with
                    // always-true condition so the VM can skip it when a previous branch matched.
                    // This is critical for TCO: otherwise TailCall in default branch executes
                    // even when a conditional branch already matched!
                    if !has_default {
                        // Suffix with `\0c<cond_id>` (see note on `next_cond_id`)
                        // so default arms in nested conds don't collide via string
                        // interning. The NUL separator is stripped before any
                        // user-facing exposure (see `vm::user_facing_branch_name`).
                        let default_branch_name = format!("cond_default\0c{}", cond_id);
                        let default_branch_name_id =
                            self.program.add_string_ref(default_branch_name.clone());

                        // Create an always-true condition (true literal)
                        let true_const = self.program.add_constant(Constant::Val(Val::Bool(true)));
                        let true_reg = self.allocate_register();
                        self.emit_instruction(Instruction::LoadConst {
                            dest: true_reg,
                            constant: true_const,
                        });

                        // Emit CondBranchStart with always-true condition
                        self.emit_instruction(Instruction::CondBranchStart {
                            branch_name: default_branch_name_id,
                            condition: true_reg,
                            skip_target: 0,
                        });

                        // Enter scope for the default branch
                        let scope = self.enter_branch_scope();

                        let default_reg = self.compile_value(expr)?;

                        // Exit scope
                        self.exit_branch_scope(scope);

                        // Emit CondBranchEnd to allow VM to skip when previous branch matched
                        self.emit_instruction(Instruction::CondBranchEnd {
                            branch_name: default_branch_name_id,
                            result: default_reg,
                        });

                        has_default = true;
                    }
                }
            }
        }

        // TCO: Restore tail position state
        self.in_tail_position = saved_tail_position;

        // End the flow context and collect the result
        self.emit_instruction(Instruction::EndFlow { dest: result_reg });

        tracing::trace!(
            "Compiler: Compiled {} flow with {} branches",
            if short_circuit { "Cond" } else { "CondAll" },
            branch_results.len()
        );

        Ok(result_reg)
    }

    /// Compile a match flow (match fn body containing MatchArm expressions)
    /// The first parameter of the enclosing function is used as the value to match
    fn compile_match_flow(
        &mut self,
        flow: &Flow,
        short_circuit: bool,
    ) -> Result<RegisterId, String> {
        // For match flows, we need to construct a MatchExpr from the MatchArm expressions
        // The value to match is the first parameter of the enclosing function

        // Get the first parameter name from the current function context.
        // This is used as the match subject AND as an implicit binding for each arm,
        // so that inside the branch body, the parameter name refers to the properly
        // resolved value (e.g., after EnsureResult evaluation for Result matching).
        let first_param_name = if let Some(first_param) = self.current_function_params.first() {
            first_param.clone()
        } else {
            return Err("Match flow requires at least one function parameter".to_string());
        };

        // Extract MatchArm expressions from the flow
        let arms: Vec<&crate::lang::ast::MatchArm> = flow
            .expressions
            .iter()
            .filter_map(|expr| match expr {
                Value::MatchArm(arm) => Some(arm.as_ref()),
                _ => None,
            })
            .collect();

        if arms.is_empty() {
            // No match arms, return null
            let reg = self.allocate_register();
            let constant_id = self.program.add_constant(Constant::Val(Val::Null));
            self.emit_instruction(Instruction::LoadConst {
                dest: reg,
                constant: constant_id,
            });
            return Ok(reg);
        }

        let implicit_bindings: Vec<bool> = arms.iter().map(|arm| arm.binding.is_none()).collect();

        // Create a synthetic MatchExpr using the first parameter as the value to match
        let match_expr = crate::lang::ast::MatchExpr {
            value: Box::new(Value::Ref(Ref::Var(crate::lang::ast::VarRef {
                var: crate::lang::ast::Var {
                    sym: crate::lang::ast::Sym::String(first_param_name.clone()),
                    deep_set: None,
                    deep_path: None,
                    meta: None,
                    type_annotation: None,
                    src: None,
                },
                src: None,
            }))),
            arms: arms
                .into_iter()
                .map(|arm| crate::lang::ast::MatchArm {
                    type_name: arm.type_name.clone(),
                    variant: arm.variant.clone(),
                    value_literal: arm.value_literal.clone(),
                    alternatives: arm.alternatives.clone(),
                    // Use the first parameter name as an implicit binding for each arm
                    // so that inside the branch body, the parameter refers to the match
                    // subject value (after EnsureResult wrapping/thunk evaluation).
                    binding: arm
                        .binding
                        .clone()
                        .or_else(|| Some(first_param_name.clone())),
                    body: arm.body.clone(),
                    src: arm.src.clone(),
                })
                .collect(),
            match_all: !short_circuit,
            result_modifier: flow.result_modifier.clone(),
            src: flow.src.clone(),
        };

        self.implicit_arm_bindings = Some(implicit_bindings);
        self.compile_match_expression(&match_expr)
    }
}

impl Default for Compiler {
    fn default() -> Self {
        Self::new()
    }
}
