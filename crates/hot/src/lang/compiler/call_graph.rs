// Call Graph Builder
//
// Builds a function call graph from a Hot Program AST and resolves transitive
// context (ctx) requirements. This enables the compiler to determine exactly
// which ctx variables are needed based on what user code actually calls,
// rather than requiring all ctx vars from every included package namespace.
//
// The call graph is built after `resolve_all_variable_references` (Phase 1.5),
// so imported variables are already resolved from Ref::Var to Ref::Ns.
// Namespace aliases are resolved using each namespace's `aliases` map.

use crate::lang::ast::{AstNode, Meta, Namespace, NsPath, Program, Value};
use crate::lang::compiler::box_checker::{
    BoxRequirement, FnBoxRequirement, ProgramBoxRequirements,
};
use crate::lang::compiler::ctx_checker::{
    CtxKeyConfig, NamespaceCtxRequirements, PackageKeys, ProgramCtxRequirements,
};
use crate::lang::compiler::reads::{Read, free_reads, type_names};
use crate::val::Val;
use ahash::{AHashMap, AHashSet};
use std::collections::BTreeMap;

/// A call graph mapping top-level bindings to their callees and ctx/box
/// requirements.
///
/// Every binding is in it, not only functions: a Map of functions leads to
/// the functions it holds, and a type to what building one of its values
/// runs (see [`binding_reads`]).
pub struct CallGraph {
    /// Maps fully-qualified binding name -> set of the FQNs it refers to
    edges: AHashMap<String, AHashSet<String>>,
    /// Maps fully-qualified function name -> direct ctx requirements from meta
    fn_ctx_requirements: AHashMap<String, Vec<CtxKeyConfig>>,
    /// Maps fully-qualified function name -> box resource requirements from meta
    fn_box_requirements: AHashMap<String, BoxRequirement>,
    /// Maps fully-qualified function name -> source file path
    fn_source_files: AHashMap<String, String>,
    /// The files of `fn_source_files` that are packages'. Told apart once
    /// per file: finding the package caches reads the environment and disk.
    package_files: AHashSet<String>,
}

impl CallGraph {
    /// Build a call graph from a Program AST.
    ///
    /// This must be called AFTER `resolve_all_variable_references` so that
    /// imported vars are already resolved to Ref::Ns.
    pub fn build(program: &Program) -> Self {
        let mut graph = CallGraph {
            edges: AHashMap::new(),
            fn_ctx_requirements: AHashMap::new(),
            fn_box_requirements: AHashMap::new(),
            fn_source_files: AHashMap::new(),
            package_files: AHashSet::new(),
        };

        for (ns_path, namespace) in &program.namespaces {
            let ns_str = ns_path.to_string();
            let own_names = own_names(namespace);
            let source_file = namespace
                .source_file
                .as_ref()
                .map(|p| p.display().to_string());

            for (var, value) in &namespace.scope.vars {
                let var_name = var.sym.to_string();
                let fqn = format!("{}/{}", ns_str, var_name);

                // Record the function's own file: `Namespace::source_file`
                // names only the first file merged into the namespace.
                if let Some(sf) = var
                    .src
                    .as_ref()
                    .or(match value {
                        // An arrow's binding has no name of its own to point at.
                        Value::TypeImplementation(arrow) => arrow.src.as_ref(),
                        _ => None,
                    })
                    .and_then(|src| src.file.clone())
                    .or_else(|| source_file.clone())
                {
                    graph.fn_source_files.insert(fqn.clone(), sf);
                }

                // Extract function-level ctx requirements from var.meta
                // A function whose arities are separate declarations appears
                // here once per declaration. Their requirements and callees
                // add up: replacing them kept only the last declaration's,
                // so a context key needed through an earlier arity was lost.
                if let Some(ctx_keys) = extract_fn_ctx_from_meta(&var.meta) {
                    graph
                        .fn_ctx_requirements
                        .entry(fqn.clone())
                        .or_default()
                        .extend(ctx_keys);
                }

                // Extract function-level box requirements from var.meta
                if let Some(box_req) = extract_fn_box_from_meta(&var.meta) {
                    graph.fn_box_requirements.insert(fqn.clone(), box_req);
                }

                let callees = graph.edges.entry(fqn.clone()).or_default();
                binding_reads(value, &ns_str, namespace, &own_names, &mut |read, _| {
                    callees.insert(read);
                });
                for of_type in arrow_types(value, &ns_str, namespace, &own_names) {
                    graph.edges.entry(of_type).or_default().insert(fqn.clone());
                }
            }
        }

        let files: AHashSet<&String> = graph.fn_source_files.values().collect();
        graph.package_files = files
            .into_iter()
            .filter(|file| is_package_path(file))
            .cloned()
            .collect();
        graph
    }

    /// Every binding the roots get to, the roots included.
    fn reachable(&self, roots: &[String]) -> AHashSet<String> {
        let mut visited = AHashSet::new();
        let mut queue: Vec<String> = roots.to_vec();
        while let Some(fqn) = queue.pop() {
            if !visited.insert(fqn.clone()) {
                continue;
            }
            if let Some(callees) = self.edges.get(&fqn) {
                queue.extend(callees.iter().filter(|c| !visited.contains(*c)).cloned());
            }
        }
        visited
    }

    /// Resolve all ctx requirements reachable from a set of root function FQNs.
    ///
    /// Performs a BFS from the roots through the call graph edges, collecting
    /// the union of all ctx requirements from reachable functions.
    ///
    /// The result doesn't depend on traversal order: a key several reachable
    /// functions require is attributed to the one whose FQN sorts first, and
    /// requirements come back sorted by function FQN, then key. Diagnostics
    /// built from them (`missing-context`) are therefore the same every run.
    pub fn resolve_ctx_requirements(&self, roots: &[String]) -> ProgramCtxRequirements {
        // key -> (requiring function, its source file, the key's config)
        let mut all_keys: BTreeMap<String, (String, Option<String>, CtxKeyConfig)> =
            BTreeMap::new();

        for fqn in self.reachable(roots) {
            // Collect ctx requirements from this function
            if let Some(keys) = self.fn_ctx_requirements.get(&fqn) {
                let source_file = self.fn_source_files.get(&fqn).cloned();
                // Declarations of one key merge: it is required if any
                // reachable function requires it (attributed to the first
                // such function), secret if any says so, and its default
                // applies only while no declaration requires it.
                for key in keys {
                    let replace = match all_keys.get(&key.key) {
                        None => true,
                        Some((owner, _, existing)) => {
                            (key.required && !existing.required)
                                || (key.required == existing.required && fqn < *owner)
                        }
                    };
                    let secret = key.secret
                        || all_keys
                            .get(&key.key)
                            .is_some_and(|(_, _, existing)| existing.secret);
                    if replace {
                        all_keys.insert(
                            key.key.clone(),
                            (fqn.clone(), source_file.clone(), key.clone()),
                        );
                    }
                    if let Some((_, _, merged)) = all_keys.get_mut(&key.key) {
                        merged.secret = secret;
                        if merged.required {
                            merged.default = None;
                        }
                    }
                }
            }
        }

        // Build ProgramCtxRequirements grouped by source namespace/function
        let mut ns_map: BTreeMap<String, NamespaceCtxRequirements> = BTreeMap::new();
        for (fqn, source_file, key_config) in all_keys.into_values() {
            let entry = ns_map
                .entry(fqn.clone())
                .or_insert_with(|| NamespaceCtxRequirements {
                    namespace: fqn,
                    keys: Vec::new(),
                    source_file,
                });
            entry.keys.push(key_config);
        }

        ProgramCtxRequirements {
            namespaces: ns_map.into_values().collect(),
            declared_secrets: self
                .fn_ctx_requirements
                .values()
                .flatten()
                .filter(|key| key.secret)
                .map(|key| key.key.clone())
                .collect(),
        }
    }

    /// Identify the roots: all bindings defined in user source files (not packages).
    ///
    /// User source files are identified by their path NOT containing common package
    /// directory patterns (e.g., `/pkg/` or `hot-std`). This is a heuristic. Each
    /// binding's own file decides, not its namespace's: every file without an `ns`
    /// declaration shares the root namespace, which a hot-std file creates first.
    pub fn identify_user_roots(&self, program: &Program) -> Vec<String> {
        self.user_roots(program, |_, _| true)
    }

    /// The user bindings `include` takes, by their namespace and value.
    fn user_roots(&self, program: &Program, include: impl Fn(&str, &Value) -> bool) -> Vec<String> {
        let mut roots = Vec::new();

        // Values too: they run when the program starts. An import only
        // names something, so what it names counts where it is used, unless
        // its meta makes it a tool or a handler of its own.
        for (ns_path, namespace) in &program.namespaces {
            let ns_str = ns_path.to_string();

            for (var, value) in &namespace.scope.vars {
                if matches!(value, Value::Ref(crate::lang::ast::Ref::Ns(_))) && var.meta.is_none() {
                    continue;
                }
                let fqn = format!("{}/{}", ns_str, var.sym);
                if self.is_user_code(&fqn) && include(&ns_str, value) {
                    roots.push(fqn);
                }
            }
        }

        roots
    }

    /// The project's bindings that refer to each of the project's bindings.
    ///
    /// Both sides are the project's own: what a package function does inside
    /// is not looked into, and a package can't refer to project code.
    pub fn project_callers(&self, program: &Program) -> AHashMap<String, Vec<String>> {
        let project: AHashSet<String> = program
            .namespaces
            .iter()
            .flat_map(|(ns_path, namespace)| {
                let ns_str = ns_path.to_string();
                namespace
                    .scope
                    .vars
                    .keys()
                    .map(move |var| format!("{}/{}", ns_str, var.sym))
            })
            .filter(|fqn| self.is_user_code(fqn))
            .collect();

        let mut callers: AHashMap<String, Vec<String>> = AHashMap::new();
        for caller in &project {
            for callee in self.edges.get(caller).into_iter().flatten() {
                if project.contains(callee) {
                    callers
                        .entry(callee.clone())
                        .or_default()
                        .push(caller.clone());
                }
            }
        }
        callers
    }

    fn is_user_code(&self, fqn: &str) -> bool {
        !self
            .fn_source_files
            .get(fqn)
            .is_some_and(|file| self.package_files.contains(file))
    }

    /// The ctx requirements of one run (`hot run`, `hot eval`), as opposed to
    /// everything the project deploys: what `run_namespaces`, the file or
    /// expression being run, can reach, and the project's top-level values
    /// that call something, which run when any program of the project starts.
    /// An event handler the run never calls doesn't count.
    pub fn resolve_run_ctx_requirements(
        &self,
        program: &Program,
        run_namespaces: &[String],
    ) -> ProgramCtxRequirements {
        let roots = self.user_roots(program, |ns, value| {
            run_namespaces.iter().any(|run| run == ns) || runs_at_start(value)
        });
        self.resolve_ctx_requirements(&roots)
    }

    /// The secret keys that package functions reachable from user code read
    /// without requiring them. Packages declare a credential this way since
    /// a call can pass its own, so nothing else reports one that isn't set.
    ///
    /// A user function that declares one of the keys itself settles it, as
    /// required or as `{required: false}`, and it isn't listed.
    pub fn resolve_user_package_keys(&self, program: &Program) -> Vec<PackageKeys> {
        let reachable = self.reachable(&self.identify_user_roots(program));
        let declared_by_user: AHashSet<&str> = reachable
            .iter()
            .filter(|fqn| self.is_user_code(fqn))
            .filter_map(|fqn| self.fn_ctx_requirements.get(fqn))
            .flatten()
            .map(|key| key.key.as_str())
            .collect();

        // keys -> the reachable package function that sorts first
        let mut by_keys: BTreeMap<Vec<String>, &String> = BTreeMap::new();
        for fqn in reachable.iter().filter(|fqn| !self.is_user_code(fqn)) {
            let mut keys: Vec<String> = self
                .fn_ctx_requirements
                .get(fqn)
                .into_iter()
                .flatten()
                .filter(|key| !key.required && key.default.is_none() && key.secret)
                .map(|key| key.key.clone())
                .collect();
            keys.sort();
            keys.dedup();
            if keys.is_empty() || keys.iter().any(|k| declared_by_user.contains(k.as_str())) {
                continue;
            }
            by_keys
                .entry(keys)
                .and_modify(|first| *first = (*first).min(fqn))
                .or_insert(fqn);
        }
        by_keys
            .into_iter()
            .map(|(keys, used_by)| PackageKeys {
                used_by: used_by.clone(),
                keys,
            })
            .collect()
    }

    /// Resolve all box requirements reachable from a set of root function FQNs.
    ///
    /// Performs a BFS from the roots through the call graph edges, collecting
    /// box requirements from all reachable functions.
    pub fn resolve_box_requirements(&self, roots: &[String]) -> ProgramBoxRequirements {
        let mut visited = AHashSet::new();
        let mut queue: Vec<String> = roots.to_vec();
        let mut requirements = Vec::new();
        let mut seen_fqns = AHashSet::new();

        while let Some(fqn) = queue.pop() {
            if !visited.insert(fqn.clone()) {
                continue;
            }

            if let Some(box_req) = self.fn_box_requirements.get(&fqn)
                && !box_req.is_empty()
                && seen_fqns.insert(fqn.clone())
            {
                requirements.push(FnBoxRequirement {
                    fqn: fqn.clone(),
                    source_file: self.fn_source_files.get(&fqn).cloned(),
                    requirement: box_req.clone(),
                });
            }

            if let Some(callees) = self.edges.get(&fqn) {
                for callee in callees {
                    if !visited.contains(callee) {
                        queue.push(callee.clone());
                    }
                }
            }
        }

        // Visit order follows hash sets; report in a stable order instead.
        requirements.sort_by(|a, b| a.fqn.cmp(&b.fqn));
        ProgramBoxRequirements { requirements }
    }

    /// Convenience: extract box requirements for all user-reachable code.
    pub fn resolve_user_box_requirements(&self, program: &Program) -> ProgramBoxRequirements {
        let roots = self.identify_user_roots(program);
        self.resolve_box_requirements(&roots)
    }

    /// Convenience: extract ctx requirements for all user-reachable code.
    pub fn resolve_user_ctx_requirements(&self, program: &Program) -> ProgramCtxRequirements {
        let roots = self.identify_user_roots(program);
        tracing::debug!(
            "Call graph: {} root bindings from user source, {} total bindings tracked",
            roots.len(),
            self.edges.len()
        );
        self.resolve_ctx_requirements(&roots)
    }

    /// Get the number of functions in the graph
    pub fn function_count(&self) -> usize {
        self.edges.len()
    }

    /// Get the number of functions with ctx requirements
    pub fn ctx_function_count(&self) -> usize {
        self.fn_ctx_requirements.len()
    }

    /// Get the number of functions with box requirements
    pub fn box_function_count(&self) -> usize {
        self.fn_box_requirements.len()
    }
}

/// Whether a top-level binding can call something when the program starts. A
/// function, a type or an arrow only defines something. A name for one, or a
/// Map of them such as an agent's tools, doesn't call it.
fn runs_at_start(value: &Value) -> bool {
    fn literal_runs(literal: &Val) -> bool {
        match literal {
            Val::Box(boxed) => match boxed.as_any().downcast_ref::<AstNode>() {
                Some(AstNode(node)) => runs_at_start(node),
                None => true,
            },
            Val::Map(entries) => entries.values().any(literal_runs),
            Val::Vec(items) => items.iter().any(literal_runs),
            _ => false,
        }
    }
    match value {
        Value::Fn(_)
        | Value::Lambda(_)
        | Value::TypeDef(_)
        | Value::TypeImplementation(_)
        | Value::Ref(_) => false,
        Value::Val(literal, _) => literal_runs(literal),
        _ => true,
    }
}

/// Check if a source file path looks like a package path (not user source)
fn is_package_path(path: &str) -> bool {
    // Package files typically live under a /pkg/ directory
    // or in hot-std paths, or in dependency resolution paths.
    // Handle both absolute paths (/foo/pkg/...) and relative (pkg/...).
    path.contains("/pkg/")
        || path.starts_with("pkg/")
        || path.contains("/hot-std/")
        || path.starts_with("hot-std/")
        || path.contains(".hot/cache/")
        || is_in_package_cache(path)
}

/// Whether `path` is inside a downloaded-package cache. With `HOT_HOME` set,
/// the caches live at `$HOT_HOME/cache/...`, which the patterns above miss.
fn is_in_package_cache(path: &str) -> bool {
    use crate::lang::cache::paths::{get_cdn_cache_dir, get_git_cache_dir};
    [get_cdn_cache_dir(), get_git_cache_dir()]
        .iter()
        .any(|dir| dir.is_absolute() && path.starts_with(&*dir.to_string_lossy()))
}

/// Extract ctx requirements from a function's variable metadata.
///
/// Looks for `meta { ctx: { "key": {required: true}, ... } }` on the Var.
fn extract_fn_ctx_from_meta(meta: &Option<Meta>) -> Option<Vec<CtxKeyConfig>> {
    let meta = meta.as_ref()?;

    let ctx_val = match &meta.val {
        Val::Map(map) => map.get(&Val::from("ctx"))?,
        _ => return None,
    };

    let mut keys = Vec::new();
    match ctx_val {
        Val::Map(ctx_map) => {
            for (key, config) in ctx_map.iter() {
                let key_str = match key {
                    Val::Str(s) => s.clone(),
                    _ => continue,
                };
                let key_config =
                    crate::lang::compiler::ctx_checker::parse_key_config(&key_str, config);
                keys.push(key_config);
            }
        }
        _ => return None,
    }

    if keys.is_empty() { None } else { Some(keys) }
}

/// Extract box requirements from a function's variable metadata.
///
/// Looks for `meta { box: { min-size: "medium", network: true } }` on the Var.
fn extract_fn_box_from_meta(meta: &Option<Meta>) -> Option<BoxRequirement> {
    let meta = meta.as_ref()?;

    let box_val = match &meta.val {
        Val::Map(map) => map.get(&Val::from("box"))?,
        _ => return None,
    };

    let box_map = match box_val {
        Val::Map(m) => m,
        _ => return None,
    };

    let min_size = box_map.get(&Val::from("min-size")).and_then(|v| match v {
        Val::Str(s) => Some(s.to_string()),
        _ => None,
    });

    let network = box_map.get(&Val::from("network")).and_then(|v| match v {
        Val::Bool(b) => Some(*b),
        _ => None,
    });

    let req = BoxRequirement { min_size, network };
    if req.is_empty() { None } else { Some(req) }
}

/// The names `namespace` binds.
pub(super) fn own_names(namespace: &Namespace) -> AHashSet<&str> {
    namespace
        .scope
        .vars
        .keys()
        .map(|var| var.sym.name())
        .collect()
}

/// Visit the qualified name of each top-level binding that `value`, bound in
/// `namespace`, can read or run: by name, as a call's function or as a value;
/// and, with `true`, through the type of an annotation or pattern, which
/// may have a `where` clause to check.
///
/// A name that goes on into a value (`::ns/Shape.Circle`, `::ns/tools.run`)
/// is the binding's.
pub(super) fn binding_reads(
    value: &Value,
    ns: &str,
    namespace: &Namespace,
    own_names: &AHashSet<&str>,
    visit: &mut dyn FnMut(String, bool),
) {
    free_reads(value, &mut |read| match read {
        // After `resolve_all_variable_references` a bare name is one of the
        // namespace's own, a core one or a local's.
        Read::Name(name, _) => {
            if own_names.contains(name) {
                visit(format!("{ns}/{name}"), false);
            }
        }
        Read::Qualified(path, name) => visit(qualified(path, name, namespace), false),
        Read::Types(annotation) => {
            for name in type_names(annotation) {
                if let Some(name) = type_binding(name, ns, namespace, own_names) {
                    visit(name, true);
                }
            }
        }
        Read::Predicate(name) => visit(name.to_string(), true),
    });
}

/// For an arrow (`Celsius -> Str`), the qualified names of the types whose
/// values can run it. An arrow is called through its types rather than by
/// name. A core type isn't one of them: every program converts to `Str`.
pub(super) fn arrow_types(
    value: &Value,
    ns: &str,
    namespace: &Namespace,
    own_names: &AHashSet<&str>,
) -> Vec<String> {
    let Value::TypeImplementation(arrow) = value else {
        return Vec::new();
    };
    [&arrow.source_type, &arrow.target_type]
        .into_iter()
        .filter_map(|name| type_binding(name, ns, namespace, own_names))
        .filter(|name| !name.starts_with("::hot::type/"))
        .collect()
}

/// The top-level binding a type's name in `namespace` refers to. `None` for
/// a core type (`Int`) and for one declared in a body.
fn type_binding(
    name: &str,
    ns: &str,
    namespace: &Namespace,
    own_names: &AHashSet<&str>,
) -> Option<String> {
    if let Some((path, name)) = name.rsplit_once('/') {
        return Some(qualified(&NsPath::from(path), name, namespace));
    }
    let name = binding_name(name);
    own_names.contains(name).then(|| format!("{ns}/{name}"))
}

/// The qualified name of the binding `name` of `path`, which can be an alias.
fn qualified(path: &NsPath, name: &str, namespace: &Namespace) -> String {
    let path = namespace.aliases.get(path).unwrap_or(path);
    format!("{path}/{}", binding_name(name))
}

/// The binding a name starts at: `Shape` for `Shape.Circle`.
fn binding_name(name: &str) -> &str {
    name.split('.').next().unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::ast::*;
    use crate::val::ValIndexMap;
    use indexmap::IndexMap;

    fn make_ns_path(name: &str) -> NsPath {
        NsPath(vec![NsPathPart::Sym(Sym::String(name.to_string()))])
    }

    fn make_var(name: &str) -> Var {
        Var {
            sym: Sym::String(name.to_string()),
            deep_set: None,
            deep_path: None,
            meta: None,
            type_annotation: None,
            src: None,
        }
    }

    fn make_var_with_ctx(name: &str, ctx_keys: Vec<(&str, bool)>) -> Var {
        let ctx_map: ValIndexMap = ctx_keys
            .into_iter()
            .map(|(k, required)| {
                let config: ValIndexMap = [(Val::from("required"), Val::Bool(required))]
                    .into_iter()
                    .collect();
                (Val::from(k), Val::map(config))
            })
            .collect();

        let meta_map: ValIndexMap = [(Val::from("ctx"), Val::map(ctx_map))]
            .into_iter()
            .collect();

        Var {
            sym: Sym::String(name.to_string()),
            deep_set: None,
            deep_path: None,
            meta: Some(Meta {
                val: Val::map(meta_map),
            }),
            type_annotation: None,
            src: None,
        }
    }

    fn make_fn_call_ns(ns: &str, fn_name: &str) -> Value {
        Value::FnCall(FnCall {
            function: Box::new(Value::Ref(Ref::Ns(NsRef {
                ns: make_ns_path(ns),
                src: None,
                function_name: Some(fn_name.to_string()),
            }))),
            args: vec![],
            result_path: None,
            src: None,
        })
    }

    fn make_fn_call_local(fn_name: &str) -> Value {
        Value::FnCall(FnCall {
            function: Box::new(Value::Ref(Ref::Var(VarRef {
                var: make_var(fn_name),
                src: None,
            }))),
            args: vec![],
            result_path: None,
            src: None,
        })
    }

    fn make_simple_fn(body: Value) -> Value {
        Value::Fn(vec![FnDef {
            args: FnArgs {
                args: vec![],
                variadic: false,
            },
            body,
            return_type: None,
            precondition: None,
            src: None,
        }])
    }

    #[test]
    fn test_direct_call_detected() {
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("app"),
        };

        // ::app namespace with a function that calls ::lib/helper
        let mut app_scope = Scope {
            vars: IndexMap::new(),
        };
        app_scope.vars.insert(
            make_var("my-fn"),
            make_simple_fn(make_fn_call_ns("lib", "helper")),
        );

        program.namespaces.insert(
            make_ns_path("app"),
            Namespace {
                path: make_ns_path("app"),
                scope: app_scope,
                meta: None,
                source_file: Some("src/app.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        let graph = CallGraph::build(&program);
        let callees = graph.edges.get("::app/my-fn").unwrap();
        assert!(callees.contains("::lib/helper"));
    }

    #[test]
    fn test_local_call_detected() {
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("app"),
        };

        let mut scope = Scope {
            vars: IndexMap::new(),
        };
        // my-fn calls local-helper (same namespace)
        scope.vars.insert(
            make_var("my-fn"),
            make_simple_fn(make_fn_call_local("local-helper")),
        );
        scope.vars.insert(
            make_var("local-helper"),
            make_simple_fn(Value::Val(Val::Null, None)),
        );

        program.namespaces.insert(
            make_ns_path("app"),
            Namespace {
                path: make_ns_path("app"),
                scope,
                meta: None,
                source_file: Some("src/app.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        let graph = CallGraph::build(&program);
        let callees = graph.edges.get("::app/my-fn").unwrap();
        assert!(callees.contains("::app/local-helper"));
    }

    #[test]
    fn arities_declared_separately_add_their_callees_and_requirements() {
        // Each declaration replaced the one before it, so a context key
        // needed through an earlier arity was never required.
        let source = r#"::lib ns
needs-key meta {ctx: {"MY_KEY": {required: true}}} fn (): Str { "k" }
plain fn (): Str { "p" }
entry fn (a: Int): Str { needs-key() }
entry fn (a: Int, b: Int): Str { plain() }
"#;
        let mut program = crate::lang::parser::parse_hot(source).expect("parses");
        crate::lang::compiler::resolver::resolve_all_variable_references(&mut program);
        let graph = CallGraph::build(&program);
        let callees = graph.edges.get("::lib/entry").expect("entry has callees");
        assert!(callees.contains("::lib/needs-key"), "{callees:?}");
        assert!(callees.contains("::lib/plain"), "{callees:?}");
    }

    #[test]
    fn test_fn_ctx_requirements_extracted() {
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("lib"),
        };

        let mut scope = Scope {
            vars: IndexMap::new(),
        };
        scope.vars.insert(
            make_var_with_ctx("get-creds", vec![("api.key", true), ("api.secret", true)]),
            make_simple_fn(Value::Val(Val::Null, None)),
        );

        program.namespaces.insert(
            make_ns_path("lib"),
            Namespace {
                path: make_ns_path("lib"),
                scope,
                meta: None,
                source_file: Some("pkg/lib/src/lib.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        let graph = CallGraph::build(&program);
        let ctx = graph.fn_ctx_requirements.get("::lib/get-creds").unwrap();
        assert_eq!(ctx.len(), 2);
        assert!(ctx.iter().any(|k| k.key == "api.key" && k.required));
        assert!(ctx.iter().any(|k| k.key == "api.secret" && k.required));
    }

    #[test]
    fn test_transitive_ctx_resolution() {
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("app"),
        };

        // ::app/my-fn calls ::lib/do-thing
        let mut app_scope = Scope {
            vars: IndexMap::new(),
        };
        app_scope.vars.insert(
            make_var("my-fn"),
            make_simple_fn(make_fn_call_ns("lib", "do-thing")),
        );
        program.namespaces.insert(
            make_ns_path("app"),
            Namespace {
                path: make_ns_path("app"),
                scope: app_scope,
                meta: None,
                source_file: Some("src/app.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        // ::lib/do-thing calls ::lib/get-creds which has ctx requirements
        let mut lib_scope = Scope {
            vars: IndexMap::new(),
        };
        lib_scope.vars.insert(
            make_var("do-thing"),
            make_simple_fn(make_fn_call_local("get-creds")),
        );
        lib_scope.vars.insert(
            make_var_with_ctx("get-creds", vec![("api.key", true)]),
            make_simple_fn(Value::Val(Val::Null, None)),
        );
        program.namespaces.insert(
            make_ns_path("lib"),
            Namespace {
                path: make_ns_path("lib"),
                scope: lib_scope,
                meta: None,
                source_file: Some("pkg/lib/src/lib.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        let graph = CallGraph::build(&program);

        // Resolve from ::app/my-fn -- should transitively find api.key
        let reqs = graph.resolve_ctx_requirements(&["::app/my-fn".to_string()]);
        let required = reqs.all_required_keys();
        assert!(required.contains("api.key"));
    }

    /// `missing-context` diagnostics follow this order, so it must not depend
    /// on hash-map iteration: sorted by requiring function, then key, with a
    /// key several functions require attributed to the first FQN.
    #[test]
    fn test_ctx_requirements_order_is_stable() {
        let mut app_scope = Scope {
            vars: IndexMap::new(),
        };
        app_scope.vars.insert(
            make_var_with_ctx(
                "zeta",
                vec![("zeta.key", true), ("gamma.key", true), ("alpha.key", true)],
            ),
            make_simple_fn(Value::Val(Val::Null, None)),
        );
        app_scope.vars.insert(
            make_var_with_ctx("alpha", vec![("beta.key", true)]),
            make_simple_fn(Value::Val(Val::Null, None)),
        );
        app_scope.vars.insert(
            make_var_with_ctx("both", vec![("alpha.key", true)]),
            make_simple_fn(Value::Val(Val::Null, None)),
        );
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("app"),
        };
        program.namespaces.insert(
            make_ns_path("app"),
            Namespace {
                path: make_ns_path("app"),
                scope: app_scope,
                meta: None,
                source_file: Some("src/app.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        let expected = vec![
            ("::app/alpha", "beta.key"),
            ("::app/both", "alpha.key"),
            ("::app/zeta", "gamma.key"),
            ("::app/zeta", "zeta.key"),
        ];
        // Each build gets fresh hash maps, so repeat to catch an order that
        // only holds by chance.
        for _ in 0..20 {
            let graph = CallGraph::build(&program);
            let reqs = graph.resolve_user_ctx_requirements(&program);
            let result =
                crate::lang::compiler::ctx_checker::check_ctx_requirements(&reqs, &AHashSet::new());
            let missing: Vec<(&str, &str)> = result
                .missing
                .iter()
                .map(|m| (m.namespace.as_str(), m.key.as_str()))
                .collect();
            assert_eq!(missing, expected);
        }
    }

    #[test]
    fn test_unreachable_ctx_not_included() {
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("app"),
        };

        // ::app/my-fn calls ::lib/safe-fn (no ctx)
        let mut app_scope = Scope {
            vars: IndexMap::new(),
        };
        app_scope.vars.insert(
            make_var("my-fn"),
            make_simple_fn(make_fn_call_ns("lib", "safe-fn")),
        );
        program.namespaces.insert(
            make_ns_path("app"),
            Namespace {
                path: make_ns_path("app"),
                scope: app_scope,
                meta: None,
                source_file: Some("src/app.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        // ::lib has safe-fn (no ctx) and dangerous-fn (has ctx)
        let mut lib_scope = Scope {
            vars: IndexMap::new(),
        };
        lib_scope.vars.insert(
            make_var("safe-fn"),
            make_simple_fn(Value::Val(Val::Null, None)),
        );
        lib_scope.vars.insert(
            make_var_with_ctx("dangerous-fn", vec![("secret.key", true)]),
            make_simple_fn(Value::Val(Val::Null, None)),
        );
        program.namespaces.insert(
            make_ns_path("lib"),
            Namespace {
                path: make_ns_path("lib"),
                scope: lib_scope,
                meta: None,
                source_file: Some("pkg/lib/src/lib.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        let graph = CallGraph::build(&program);

        // Resolve from ::app/my-fn -- should NOT include secret.key
        let reqs = graph.resolve_ctx_requirements(&["::app/my-fn".to_string()]);
        let required = reqs.all_required_keys();
        assert!(!required.contains("secret.key"));
    }

    #[test]
    fn test_alias_resolution() {
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("app"),
        };

        // ::app has alias ::s3 -> ::aws::s3
        // ::app/my-fn calls ::s3/put-object (which should resolve to ::aws::s3/put-object)
        let mut aliases = IndexMap::new();
        let s3_alias = NsPath(vec![NsPathPart::Sym(Sym::String("s3".to_string()))]);
        let s3_full = NsPath(vec![
            NsPathPart::Sym(Sym::String("aws".to_string())),
            NsPathPart::Sym(Sym::String("s3".to_string())),
        ]);
        aliases.insert(s3_alias.clone(), s3_full);

        let mut app_scope = Scope {
            vars: IndexMap::new(),
        };
        app_scope.vars.insert(
            make_var("my-fn"),
            make_simple_fn(make_fn_call_ns("s3", "put-object")),
        );

        program.namespaces.insert(
            make_ns_path("app"),
            Namespace {
                path: make_ns_path("app"),
                scope: app_scope,
                meta: None,
                source_file: Some("src/app.hot".into()),
                aliases,
            },
        );

        let graph = CallGraph::build(&program);
        let callees = graph.edges.get("::app/my-fn").unwrap();
        assert!(callees.contains("::aws::s3/put-object"));
    }

    #[test]
    fn test_cycle_handling() {
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("app"),
        };

        // ::app/fn-a calls ::app/fn-b, ::app/fn-b calls ::app/fn-a (cycle)
        let mut scope = Scope {
            vars: IndexMap::new(),
        };
        scope
            .vars
            .insert(make_var("fn-a"), make_simple_fn(make_fn_call_local("fn-b")));
        scope.vars.insert(
            make_var_with_ctx("fn-b", vec![("cycle.key", true)]),
            make_simple_fn(make_fn_call_local("fn-a")),
        );

        program.namespaces.insert(
            make_ns_path("app"),
            Namespace {
                path: make_ns_path("app"),
                scope,
                meta: None,
                source_file: Some("src/app.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        let graph = CallGraph::build(&program);

        // Should not infinite loop, and should find cycle.key
        let reqs = graph.resolve_ctx_requirements(&["::app/fn-a".to_string()]);
        let required = reqs.all_required_keys();
        assert!(required.contains("cycle.key"));
    }

    /// An optional declaration of a key in one function doesn't hide
    /// another reachable function's required declaration of it, whichever
    /// sorts first.
    #[test]
    fn test_required_declaration_wins_over_optional() {
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("app"),
        };

        // ::app/a-optional calls ::app/b-required; both declare api.key.
        let mut scope = Scope {
            vars: IndexMap::new(),
        };
        scope.vars.insert(
            make_var_with_ctx("a-optional", vec![("api.key", false)]),
            make_simple_fn(make_fn_call_local("b-required")),
        );
        scope.vars.insert(
            make_var_with_ctx("b-required", vec![("api.key", true)]),
            make_simple_fn(Value::Val(Val::Null, None)),
        );
        program.namespaces.insert(
            make_ns_path("app"),
            Namespace {
                path: make_ns_path("app"),
                scope,
                meta: None,
                source_file: Some("src/app.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        let graph = CallGraph::build(&program);
        let reqs = graph.resolve_ctx_requirements(&["::app/a-optional".to_string()]);
        assert!(reqs.all_required_keys().contains("api.key"));
    }

    #[test]
    fn test_user_roots_identification() {
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("app"),
        };

        // User source
        let mut app_scope = Scope {
            vars: IndexMap::new(),
        };
        app_scope.vars.insert(
            make_var("user-fn"),
            make_simple_fn(Value::Val(Val::Null, None)),
        );
        program.namespaces.insert(
            make_ns_path("app"),
            Namespace {
                path: make_ns_path("app"),
                scope: app_scope,
                meta: None,
                source_file: Some("src/app.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        // Package source
        let mut lib_scope = Scope {
            vars: IndexMap::new(),
        };
        lib_scope.vars.insert(
            make_var("pkg-fn"),
            make_simple_fn(Value::Val(Val::Null, None)),
        );
        program.namespaces.insert(
            make_ns_path("lib"),
            Namespace {
                path: make_ns_path("lib"),
                scope: lib_scope,
                meta: None,
                source_file: Some("pkg/lib/src/lib.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        let graph = CallGraph::build(&program);
        let roots = graph.identify_user_roots(&program);

        assert!(roots.contains(&"::app/user-fn".to_string()));
        assert!(!roots.contains(&"::lib/pkg-fn".to_string()));
    }

    #[test]
    fn test_cdn_cache_relative_path_excluded_from_roots() {
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("app"),
        };

        // User source
        let mut app_scope = Scope {
            vars: IndexMap::new(),
        };
        app_scope.vars.insert(
            make_var("user-fn"),
            make_simple_fn(make_fn_call_ns("xai::responses", "chat")),
        );
        program.namespaces.insert(
            make_ns_path("app"),
            Namespace {
                path: make_ns_path("app"),
                scope: app_scope,
                meta: None,
                source_file: Some("hot/src/myapp/bot.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        // CDN package with relative .hot/cache/ path (not starting with /)
        let mut collections_scope = Scope {
            vars: IndexMap::new(),
        };
        collections_scope.vars.insert(
            make_var_with_ctx("management-request", vec![("xai.management.api.key", true)]),
            make_simple_fn(Value::Val(Val::Null, None)),
        );
        program.namespaces.insert(
            make_ns_path("xai::collections"),
            Namespace {
                path: make_ns_path("xai::collections"),
                scope: collections_scope,
                meta: None,
                source_file: Some(
                    ".hot/cache/cdn/hot.dev/xai/1.0.3/src/xai/collections.hot".into(),
                ),
                aliases: IndexMap::new(),
            },
        );

        let graph = CallGraph::build(&program);
        let roots = graph.identify_user_roots(&program);

        // User function should be a root
        assert!(roots.contains(&"::app/user-fn".to_string()));
        // CDN package function with relative .hot/cache/ path should NOT be a root
        assert!(!roots.contains(&"::xai::collections/management-request".to_string()));

        // Resolve ctx requirements from user roots — should NOT include unreachable package ctx
        let reqs = graph.resolve_user_ctx_requirements(&program);
        let required = reqs.all_required_keys();
        assert!(
            !required.contains("xai.management.api.key"),
            "CDN package ctx should not be required when function is unreachable from user code"
        );
    }

    #[test]
    fn test_var_import_ctx_resolved_transitively() {
        // Simulates the pattern: ::slack::misc imports api-request from ::slack::api,
        // ::slack::api/request has ctx requirements. User code calls ::slack::misc/auth-test
        // which calls api-request(...). The ctx requirement should be found.
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("app"),
        };

        // User namespace: calls ::slack::misc/auth-test
        let mut app_scope = Scope {
            vars: IndexMap::new(),
        };
        app_scope.vars.insert(
            make_var("main"),
            make_simple_fn(make_fn_call_ns("slack::misc", "auth-test")),
        );
        program.namespaces.insert(
            make_ns_path("app"),
            Namespace {
                path: make_ns_path("app"),
                scope: app_scope,
                meta: None,
                source_file: Some("hot/src/app.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        // ::slack::misc namespace: has var import `api-request ::slack::api/request`
        // and auth-test calls api-request(...)
        let mut misc_scope = Scope {
            vars: IndexMap::new(),
        };
        // auth-test calls the local var "api-request"
        misc_scope.vars.insert(
            make_var("auth-test"),
            make_simple_fn(make_fn_call_local("api-request")),
        );
        // Var import: api-request = ::slack::api/request (Value::Ref, not Value::Fn)
        misc_scope.vars.insert(
            make_var("api-request"),
            Value::Ref(Ref::Ns(NsRef {
                ns: make_ns_path("slack::api"),
                src: None,
                function_name: Some("request".to_string()),
            })),
        );
        program.namespaces.insert(
            make_ns_path("slack::misc"),
            Namespace {
                path: make_ns_path("slack::misc"),
                scope: misc_scope,
                meta: None,
                source_file: Some("pkg/slack/src/slack/misc.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        // ::slack::api namespace: request has ctx requirement
        let mut api_scope = Scope {
            vars: IndexMap::new(),
        };
        api_scope.vars.insert(
            make_var_with_ctx("request", vec![("slack.api.key", true)]),
            make_simple_fn(Value::Val(Val::Null, None)),
        );
        program.namespaces.insert(
            make_ns_path("slack::api"),
            Namespace {
                path: make_ns_path("slack::api"),
                scope: api_scope,
                meta: None,
                source_file: Some("pkg/slack/src/slack/api.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        let graph = CallGraph::build(&program);

        // Verify the var import created an edge
        let import_edges = graph.edges.get("::slack::misc/api-request");
        assert!(
            import_edges.is_some(),
            "Var import should create an edge to the target function"
        );
        assert!(import_edges.unwrap().contains("::slack::api/request"));

        // Resolve from user root — should transitively find slack.api.key
        let reqs = graph.resolve_ctx_requirements(&["::app/main".to_string()]);
        let required = reqs.all_required_keys();
        assert!(
            required.contains("slack.api.key"),
            "ctx requirement should be reachable through var import chain: \
             app/main -> slack::misc/auth-test -> slack::misc/api-request -> slack::api/request"
        );
    }

    fn make_var_with_box(name: &str, min_size: Option<&str>, network: Option<bool>) -> Var {
        let mut box_map: ValIndexMap = ValIndexMap::default();
        if let Some(size) = min_size {
            box_map.insert(Val::from("min-size"), Val::from(size));
        }
        if let Some(net) = network {
            box_map.insert(Val::from("network"), Val::Bool(net));
        }

        let meta_map: ValIndexMap = [(Val::from("box"), Val::map(box_map))]
            .into_iter()
            .collect();

        Var {
            sym: Sym::String(name.to_string()),
            deep_set: None,
            deep_path: None,
            meta: Some(Meta {
                val: Val::map(meta_map),
            }),
            type_annotation: None,
            src: None,
        }
    }

    #[test]
    fn test_box_requirements_extracted() {
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("ffmpeg"),
        };

        let mut scope = Scope {
            vars: IndexMap::new(),
        };
        scope.vars.insert(
            make_var_with_box("probe", Some("nano"), None),
            make_simple_fn(Value::Val(Val::Null, None)),
        );
        scope.vars.insert(
            make_var_with_box("transcode", Some("medium"), None),
            make_simple_fn(Value::Val(Val::Null, None)),
        );

        program.namespaces.insert(
            make_ns_path("ffmpeg"),
            Namespace {
                path: make_ns_path("ffmpeg"),
                scope,
                meta: None,
                source_file: Some("pkg/ffmpeg/src/ffmpeg.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        let graph = CallGraph::build(&program);
        assert_eq!(graph.box_function_count(), 2);

        let probe_req = graph.fn_box_requirements.get("::ffmpeg/probe").unwrap();
        assert_eq!(probe_req.min_size.as_deref(), Some("nano"));
        assert_eq!(probe_req.network, None);

        let transcode_req = graph.fn_box_requirements.get("::ffmpeg/transcode").unwrap();
        assert_eq!(transcode_req.min_size.as_deref(), Some("medium"));
    }

    #[test]
    fn test_box_requirements_with_network() {
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("playwright"),
        };

        let mut scope = Scope {
            vars: IndexMap::new(),
        };
        scope.vars.insert(
            make_var_with_box("screenshot", Some("small"), Some(true)),
            make_simple_fn(Value::Val(Val::Null, None)),
        );

        program.namespaces.insert(
            make_ns_path("playwright"),
            Namespace {
                path: make_ns_path("playwright"),
                scope,
                meta: None,
                source_file: Some("pkg/playwright/src/playwright.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        let graph = CallGraph::build(&program);
        let req = graph
            .fn_box_requirements
            .get("::playwright/screenshot")
            .unwrap();
        assert_eq!(req.min_size.as_deref(), Some("small"));
        assert_eq!(req.network, Some(true));
    }

    #[test]
    fn test_transitive_box_resolution() {
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("app"),
        };

        // ::app/process-video calls ::ffmpeg/transcode
        let mut app_scope = Scope {
            vars: IndexMap::new(),
        };
        app_scope.vars.insert(
            make_var("process-video"),
            make_simple_fn(make_fn_call_ns("ffmpeg", "transcode")),
        );
        program.namespaces.insert(
            make_ns_path("app"),
            Namespace {
                path: make_ns_path("app"),
                scope: app_scope,
                meta: None,
                source_file: Some("src/app.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        // ::ffmpeg/transcode has box: {min-size: "medium"}
        let mut ffmpeg_scope = Scope {
            vars: IndexMap::new(),
        };
        ffmpeg_scope.vars.insert(
            make_var_with_box("transcode", Some("medium"), None),
            make_simple_fn(Value::Val(Val::Null, None)),
        );
        program.namespaces.insert(
            make_ns_path("ffmpeg"),
            Namespace {
                path: make_ns_path("ffmpeg"),
                scope: ffmpeg_scope,
                meta: None,
                source_file: Some("pkg/ffmpeg/src/ffmpeg.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        let graph = CallGraph::build(&program);
        let reqs = graph.resolve_box_requirements(&["::app/process-video".to_string()]);

        assert!(reqs.has_requirements());
        assert_eq!(reqs.effective_min_size(), Some("medium".to_string()));
    }

    #[test]
    fn test_unreachable_box_not_included() {
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("app"),
        };

        // ::app/my-fn calls ::ffmpeg/probe (nano)
        let mut app_scope = Scope {
            vars: IndexMap::new(),
        };
        app_scope.vars.insert(
            make_var("my-fn"),
            make_simple_fn(make_fn_call_ns("ffmpeg", "probe")),
        );
        program.namespaces.insert(
            make_ns_path("app"),
            Namespace {
                path: make_ns_path("app"),
                scope: app_scope,
                meta: None,
                source_file: Some("src/app.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        // ::ffmpeg has probe (nano) and transcode (medium)
        let mut ffmpeg_scope = Scope {
            vars: IndexMap::new(),
        };
        ffmpeg_scope.vars.insert(
            make_var_with_box("probe", Some("nano"), None),
            make_simple_fn(Value::Val(Val::Null, None)),
        );
        ffmpeg_scope.vars.insert(
            make_var_with_box("transcode", Some("medium"), None),
            make_simple_fn(Value::Val(Val::Null, None)),
        );
        program.namespaces.insert(
            make_ns_path("ffmpeg"),
            Namespace {
                path: make_ns_path("ffmpeg"),
                scope: ffmpeg_scope,
                meta: None,
                source_file: Some("pkg/ffmpeg/src/ffmpeg.hot".into()),
                aliases: IndexMap::new(),
            },
        );

        let graph = CallGraph::build(&program);

        // Only probe is reachable — medium (from transcode) should NOT be included
        let reqs = graph.resolve_box_requirements(&["::app/my-fn".to_string()]);
        assert_eq!(reqs.effective_min_size(), Some("nano".to_string()));
        assert_eq!(reqs.requirements.len(), 1);
    }

    #[test]
    fn test_is_package_path_covers_relative_cache() {
        // Absolute paths
        assert!(is_package_path(
            "/Users/me/project/.hot/cache/cdn/hot.dev/xai/1.0.3/src/xai/collections.hot"
        ));
        // Relative paths (the bug case)
        assert!(is_package_path(
            ".hot/cache/cdn/hot.dev/xai/1.0.3/src/xai/collections.hot"
        ));
        // Other package patterns
        assert!(is_package_path("pkg/lib/src/lib.hot"));
        assert!(is_package_path("/foo/pkg/lib/src/lib.hot"));
        assert!(is_package_path("hot-std/src/core.hot"));
        // User source files
        assert!(!is_package_path("src/app.hot"));
        assert!(!is_package_path("hot/src/myapp/bot.hot"));
    }

    /// A package function that declares a ctx key and box needs, and what a
    /// project can reach it through.
    const PACKAGE: &str = r#"
        ::lib ns
        needs meta {ctx: {"lib.key": {required: true}}, box: {"min-size": "medium"}}
        fn (): Str { ::hot::ctx/get("lib.key") }
        other meta {ctx: {"lib.other": {required: true}, "lib.plain": {secret: false}}}
        fn (): Str { "" }
        Named type { name: Str }
        fn (n: Int): Named { Named({name: needs()}) }
        Named -> Str fn (n: Named): Str { needs() }
        Checked type Int where eq(needs(), `${%}`)
        Held type { value: Checked }
        plain fn (): Str { "" }
    "#;

    /// A project of one namespace, `::app`, with `::lib` as its package.
    fn project(code: &str) -> Program {
        let mut program = Program {
            namespaces: IndexMap::new(),
            current_namespace: make_ns_path("app"),
        };
        let code = format!("::app ns\n{code}\n");
        for (name, file, code) in [
            ("app", "src/app.hot", code.as_str()),
            ("lib", ".hot/cache/pkg/lib/src/lib.hot", PACKAGE),
        ] {
            let path = make_ns_path(name);
            let parsed = crate::lang::parser::parse_hot_file(code, file).unwrap();
            let mut namespace = parsed.namespaces[&path].clone();
            namespace.source_file = Some(file.into());
            program.namespaces.insert(path, namespace);
        }
        program
    }

    #[test]
    fn requirements_are_reached_through_every_kind_of_value() {
        for (reached_through, code) in [
            ("a function body", "main fn (): Str { ::lib/needs() }"),
            ("a map of functions", "tools {n: ::lib/needs}"),
            ("a vec of functions", "tools [::lib/needs]"),
            ("a nested map", "tools {group: {n: [::lib/needs]}}"),
            ("a lambda", "run () { ::lib/needs() }"),
            ("a direct call", "value ::lib/needs()"),
            ("a template", "text `v: ${::lib/needs()}`"),
            ("a pipe", "value 1 |> ::lib/needs"),
            ("a constructor", "value ::lib/Named(1)"),
            (
                "a constructor in a body",
                "main fn (): Any { ::lib/Named(1) }",
            ),
            ("an arrow", "main fn (n: ::lib/Named): Str { Str(n) }"),
            ("a where clause", "value ::lib/Checked(1)"),
            ("an annotation", "main fn (n: ::lib/Checked): Int { 1 }"),
            (
                "a field with a where clause",
                "value ::lib/Held({value: 1})",
            ),
            ("an import that is used", "n ::lib/needs\ntools {n: n}"),
            ("an import with meta", "n meta {mcp: {}} ::lib/needs"),
            ("an alias in a map", "::l ::lib\ntools {n: ::l/needs}"),
            (
                "a type of the project's own",
                "Mine type { v: ::lib/Checked }",
            ),
        ] {
            let program = project(code);
            let graph = CallGraph::build(&program);
            let ctx = graph.resolve_user_ctx_requirements(&program);
            assert_eq!(
                ctx.all_required_keys(),
                ["lib.key".to_string()].into_iter().collect(),
                "ctx keys reached through {reached_through}"
            );
            let boxes = graph.resolve_box_requirements(&graph.identify_user_roots(&program));
            assert_eq!(
                boxes.effective_min_size().as_deref(),
                Some("medium"),
                "box needs reached through {reached_through}"
            );
        }
    }

    #[test]
    fn requirements_a_project_does_not_reach_are_not_required() {
        for code in [
            "main fn (): Str { ::lib/plain() }",
            "tools {p: ::lib/plain}",
            "n ::lib/needs",
            // A name of its own, not the package's.
            "needs fn (): Str { \"\" }\ntools {n: needs}",
            // A field and a parameter named like the package's function.
            "main fn (needs: Str): Str { needs }\nm {needs: 1}",
        ] {
            let program = project(code);
            let graph = CallGraph::build(&program);
            let ctx = graph.resolve_user_ctx_requirements(&program);
            assert!(ctx.all_required_keys().is_empty(), "{code}");
            assert!(
                !graph
                    .resolve_box_requirements(&graph.identify_user_roots(&program))
                    .has_requirements(),
                "{code}"
            );
        }
    }

    #[test]
    fn every_loaded_declaration_of_a_secret_key_counts() {
        let program = project("main fn (): Str { ::lib/plain() }");
        let ctx = CallGraph::build(&program).resolve_user_ctx_requirements(&program);
        let secrets = ctx.all_secret_keys();
        assert!(secrets.contains("lib.key") && secrets.contains("lib.other"));
        assert!(!secrets.contains("lib.plain"));
        assert!(!ctx.all_non_secret_keys().contains("lib.key"));
    }
}
