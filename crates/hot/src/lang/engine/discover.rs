//! File and source discovery + parse caching for the engine.
//!
//! Splits cleanly off `mod.rs` because it has a self-contained surface:
//!   * Module-level structs (`ParsedFile`, `CachedParseResult`,
//!     `DiscoveredUnit`, `LoadedUnit`, `DiskCacheEntry`) and the in-memory `PARSE_CACHE`
//!     used by the parse pipeline.
//!   * Free fns: `discover_compilation_units`, `parse_units_with_cache`,
//!     `parse_files_parallel`, plus the disk-cache helpers and content
//!     hashing.
//!   * `Engine` impl methods that walk the filesystem to discover `.hot`
//!     files for projects and dependency packages.

use super::Engine;
use crate::lang::ast::NsPath;
use ahash::{AHashMap, AHashSet};
use indexmap::IndexMap;
use rayon::prelude::*;
use std::sync::Arc;

/// Policy for resolving a same-name binding when merging a namespace that
/// already exists in the target map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NsMergePolicy {
    /// Static source files: a name may be declared only once per namespace
    /// across files. A second declaration from a different file is an error —
    /// this keeps the merged program independent of file, unit, and
    /// cache-hit/miss ordering (a conflict errors no matter which side was
    /// merged first).
    Strict,
    /// Eval / REPL input: a later declaration shadows earlier ones. The
    /// binding is appended, so name resolution and execution order pick the
    /// newest definition — the same rule that lets accumulated REPL source
    /// redefine a function within one file.
    Shadow,
}

/// Source file a binding came from, for conflict diagnostics and same-file
/// detection. Falls back to the namespace's file when the var has no span.
fn binding_file(
    var: &crate::lang::ast::Var,
    ns_source_file: &Option<std::path::PathBuf>,
) -> Option<String> {
    var.src
        .as_ref()
        .and_then(|s| s.file.clone())
        .or_else(|| ns_source_file.as_ref().map(|p| p.display().to_string()))
}

fn file_label(file: &Option<String>) -> &str {
    file.as_deref().unwrap_or("<unknown file>")
}

/// Whether two source paths name the same file. Discovery yields canonical
/// paths, but a `hot run` target keeps the path as typed (relative, or through
/// a symlink such as macOS `/tmp`), so compare canonical forms when the strings
/// differ.
fn same_source_file(a: &str, b: &str) -> bool {
    a == b
        || matches!(
            (std::fs::canonicalize(a), std::fs::canonicalize(b)),
            (Ok(a), Ok(b)) if a == b
        )
}

fn literal_type_expr(expr: &crate::lang::ast::TypeExpr) -> bool {
    match expr {
        crate::lang::ast::TypeExpr::Literal(_) => true,
        crate::lang::ast::TypeExpr::Union(parts) => parts.iter().all(literal_type_expr),
        _ => false,
    }
}

/// Repeated open literal-union declarations are extensions, not ordinary
/// redefinitions. Keep both declarations so the type checker can compose
/// their members (and report the dedicated open/closed mismatch when needed).
fn is_open_literal_union_pair(
    prior: &crate::lang::ast::Value,
    incoming: &crate::lang::ast::Value,
) -> bool {
    let (crate::lang::ast::Value::TypeDef(prior), crate::lang::ast::Value::TypeDef(incoming)) =
        (prior, incoming)
    else {
        return false;
    };
    let (Some(prior_alias), Some(incoming_alias)) = (&prior.type_alias, &incoming.type_alias)
    else {
        return false;
    };

    (prior.is_open || incoming.is_open)
        && literal_type_expr(prior_alias)
        && literal_type_expr(incoming_alias)
}

fn static_deep_path_parts(path: &crate::lang::ast::DeepPath) -> Option<Vec<String>> {
    use crate::lang::ast::DeepPath;

    match path {
        DeepPath::Key(key) => Some(vec![format!("key:{key}")]),
        DeepPath::Index(index) => Some(vec![format!("index:{index}")]),
        DeepPath::Chain(left, right) => {
            let mut parts = static_deep_path_parts(left)?;
            parts.extend(static_deep_path_parts(right)?);
            Some(parts)
        }
        DeepPath::DynamicIndex(_) | DeepPath::Append => None,
    }
}

/// Two static deep-set assignments commute only when their paths diverge.
/// Prefix-related, dynamic, and append paths may affect the same value and
/// therefore remain conflicts across static source files.
fn disjoint_deep_sets(prior: &crate::lang::ast::Var, incoming: &crate::lang::ast::Var) -> bool {
    let (Some(prior), Some(incoming)) = (&prior.deep_set, &incoming.deep_set) else {
        return false;
    };
    let (Some(prior), Some(incoming)) = (
        static_deep_path_parts(prior),
        static_deep_path_parts(incoming),
    ) else {
        return false;
    };

    prior
        .iter()
        .zip(&incoming)
        .any(|(prior, incoming)| prior != incoming)
}

/// Normalize the merged validation view used by a seeded Shadow extension.
///
/// `merge_namespace(Shadow)` appends declarations so the bytecode emitter can
/// execute the new source in order. Validation, however, must not keep an old
/// ordinary binding visible after a later REPL/eval declaration replaces it.
/// Doing so turns old and new function signatures into apparent overloads even
/// though extension emission removes the old callable surface.
///
/// Open literal-union declarations and deep-set updates are additive rather
/// than ordinary shadows. Keep compatible prior members for those forms:
///
/// * literal unions retain prior declarations when either side is open, so
///   member accumulation and open/closed mismatch diagnostics still work;
/// * deep sets retain the root declaration and prior disjoint static updates,
///   while a conflicting prior update is superseded by the new one.
pub(crate) fn normalize_shadow_bindings(
    validation_program: &mut crate::lang::ast::Program,
    extension_program: &crate::lang::ast::Program,
) {
    use crate::lang::ast::{Value, Var};

    for (ns_path, extension_namespace) in &extension_program.namespaces {
        let Some(validation_namespace) = validation_program.namespaces.get_mut(ns_path) else {
            continue;
        };

        let mut extension_by_name: AHashMap<String, Vec<(Var, Value)>> = AHashMap::new();
        for (var, value) in &extension_namespace.scope.vars {
            if var.sym.name() == "ns" {
                continue;
            }
            extension_by_name
                .entry(var.sym.name().to_string())
                .or_default()
                .push((var.clone(), value.clone()));
        }

        for (name, extension_entries) in extension_by_name {
            let extension_vars: AHashSet<Var> = extension_entries
                .iter()
                .map(|(var, _)| var.clone())
                .collect();
            let all_deep_sets = extension_entries
                .iter()
                .all(|(var, _)| var.deep_set.is_some());
            let all_literal_types = extension_entries.iter().all(|(_, value)| {
                let Value::TypeDef(type_def) = value else {
                    return false;
                };
                type_def.type_alias.as_ref().is_some_and(literal_type_expr)
            });

            validation_namespace.scope.vars.retain(|var, value| {
                if var.sym.name() != name || extension_vars.contains(var) {
                    return true;
                }

                if all_deep_sets {
                    // A root declaration establishes the value that later
                    // deep updates mutate. Prior deep updates survive only
                    // when every new path is statically disjoint.
                    return var.deep_set.is_none()
                        || extension_entries
                            .iter()
                            .all(|(incoming, _)| disjoint_deep_sets(var, incoming));
                }

                if all_literal_types {
                    return extension_entries
                        .iter()
                        .any(|(_, incoming)| is_open_literal_union_pair(value, incoming));
                }

                // Ordinary binding: the extension's declarations are the
                // complete newest surface for this name.
                false
            });
        }
    }
}

/// Merge `incoming` into `target[ns_path]`, combining members instead of
/// replacing the whole namespace. All namespace-merge sites (unit files,
/// cross-unit, target file, eval/REPL code) go through here so duplicate
/// handling is uniform and deterministic.
///
/// Bindings whose name already exists in the target namespace:
///   * same source file — skipped (idempotent re-merge; e.g. `hot run x.hot`
///     parses `x.hot` both as part of its source unit and as the target file)
///   * different file + `Strict` — error naming both files
///   * different file + `Shadow` — appended, newest wins
pub(crate) fn merge_namespace(
    target: &mut IndexMap<crate::lang::ast::NsPath, crate::lang::ast::Namespace>,
    ns_path: crate::lang::ast::NsPath,
    incoming: crate::lang::ast::Namespace,
    policy: NsMergePolicy,
) -> Result<(), String> {
    use indexmap::map::Entry;

    let slot = match target.entry(ns_path) {
        Entry::Vacant(slot) => {
            slot.insert(incoming);
            return Ok(());
        }
        Entry::Occupied(slot) => slot,
    };
    let ns_path = slot.key().clone();
    let existing = slot.into_mut();
    let incoming_source_file = incoming.source_file.clone();

    // Namespace metadata: adopt when the existing declaration has none;
    // conflicting redeclaration is an error for static code, newest-wins
    // for eval input.
    if let Some(incoming_meta) = incoming.meta {
        match &existing.meta {
            None => existing.meta = Some(incoming_meta),
            Some(existing_meta) if *existing_meta != incoming_meta => {
                if policy == NsMergePolicy::Strict {
                    return Err(format!(
                        "Namespace '{}' declares conflicting metadata in {} and {}",
                        ns_path,
                        existing
                            .source_file
                            .as_ref()
                            .map(|p| p.display().to_string())
                            .as_deref()
                            .unwrap_or("<unknown file>"),
                        incoming_source_file
                            .as_ref()
                            .map(|p| p.display().to_string())
                            .as_deref()
                            .unwrap_or("<unknown file>"),
                    ));
                }
                existing.meta = Some(incoming_meta);
            }
            Some(_) => {}
        }
    }

    // Aliases are namespace-wide rather than lexical. Retargeting one while
    // shadowing would retroactively change previously compiled declarations,
    // so conflicting targets are errors under both policies.
    for (alias, alias_target) in incoming.aliases {
        match existing.aliases.get(&alias) {
            Some(current) if *current != alias_target => {
                return Err(format!(
                    "Namespace '{}' declares alias '{}' with conflicting targets '{}' and '{}'",
                    ns_path, alias, current, alias_target
                ));
            }
            Some(_) => {}
            None => {
                existing.aliases.insert(alias, alias_target);
            }
        }
    }

    // Bindings: compare by symbol name (Var identity includes source spans,
    // so map-key equality can't detect same-name redeclarations). The index
    // maps a name to the positions of its bindings, oldest first, so each
    // incoming binding looks its name up instead of scanning (and cloning)
    // every existing one: `hot run file.hot` merges the target file into the
    // unit that already holds it, where every binding has a namesake.
    let mut positions_by_name: AHashMap<String, Vec<usize>> = AHashMap::new();
    for (position, (var, _)) in existing.scope.vars.iter().enumerate() {
        positions_by_name
            .entry(var.sym.name().to_string())
            .or_default()
            .push(position);
    }

    let mut same_file_answers: AHashMap<(String, String), bool> = AHashMap::new();
    // The files the namespace held before this merge, found when asked for.
    let held = existing.scope.vars.len();
    let mut held_files: Option<Vec<String>> = None;

    for (var, value) in incoming.scope.vars {
        let name = var.sym.name();
        let positions = positions_by_name
            .get(name)
            .map(Vec::as_slice)
            .unwrap_or_default();

        // A `where` clause's hidden declarations are named after the file's
        // path as spelled, so a file merged twice under two spellings brings
        // them again under other names. The bindings kept from the first
        // merge refer to the first names: drop the second.
        if positions.is_empty()
            && (crate::lang::ast::is_where_predicate(name)
                || crate::lang::ast::is_inline_refinement_type(name))
            && let Some(incoming_file) = binding_file(&var, &incoming_source_file)
        {
            let files = held_files.get_or_insert_with(|| {
                let mut files: Vec<String> = Vec::new();
                for (prior, _) in existing.scope.vars.iter().take(held) {
                    if let Some(file) = binding_file(prior, &existing.source_file)
                        && !files.contains(&file)
                    {
                        files.push(file);
                    }
                }
                files
            });
            if files.iter().any(|file| {
                *same_file_answers
                    .entry((file.clone(), incoming_file.clone()))
                    .or_insert_with(|| same_source_file(file, &incoming_file))
            }) {
                continue;
            }
        }

        // Every file's `::path ns` declaration parses to a `ns` binding, so a
        // namespace assembled from several files legitimately sees one per
        // file — keep the first and skip the rest.
        if name == "ns" && !positions.is_empty() {
            continue;
        }

        if !positions.is_empty() {
            // Newest first, as a redeclaration reports its latest namesake.
            let namesakes = || {
                positions
                    .iter()
                    .rev()
                    .filter_map(|&position| existing.scope.vars.get_index(position))
            };
            let incoming_file = binding_file(&var, &incoming_source_file);
            let same_file = namesakes().any(|(prior, _)| {
                let prior_file = binding_file(prior, &existing.source_file);
                match (prior_file, &incoming_file) {
                    (Some(prior), Some(incoming)) => {
                        // Comparing two spellings of a path asks the file
                        // system; a file's bindings all ask the same question.
                        *same_file_answers
                            .entry((prior.clone(), incoming.clone()))
                            .or_insert_with(|| same_source_file(&prior, incoming))
                    }
                    _ => false,
                }
            });
            if same_file {
                // Same file merged twice — keep the existing binding.
                continue;
            }

            if policy == NsMergePolicy::Strict {
                let legal_open_extension = namesakes()
                    .all(|(_, prior_value)| is_open_literal_union_pair(prior_value, &value));
                let legal_deep_set = namesakes().all(|(prior, _)| disjoint_deep_sets(prior, &var));
                if !legal_open_extension && !legal_deep_set {
                    let prior_file = namesakes()
                        .next()
                        .and_then(|(prior, _)| binding_file(prior, &existing.source_file));
                    return Err(format!(
                        "Duplicate definition of '{}' in namespace '{}': defined in {} and {}",
                        name,
                        ns_path,
                        file_label(&prior_file),
                        file_label(&incoming_file),
                    ));
                }
            }
            // A legal extension under `Strict`, or any redeclaration under
            // `Shadow` (newest wins): the binding is added below.
        }

        let name = name.to_string();
        let (position, _) = existing.scope.vars.insert_full(var, value);
        let positions = positions_by_name.entry(name).or_default();
        if !positions.contains(&position) {
            positions.push(position);
        }
    }

    Ok(())
}

/// Merge a complete static-source program using the canonical member-level
/// policy. This is public so sibling crates such as `hot_lsp` cannot drift
/// back to whole-namespace replacement.
pub fn merge_program_namespaces_strict(
    target: &mut IndexMap<crate::lang::ast::NsPath, crate::lang::ast::Namespace>,
    incoming: IndexMap<crate::lang::ast::NsPath, crate::lang::ast::Namespace>,
) -> Result<(), String> {
    for (ns_path, namespace) in incoming {
        merge_namespace(target, ns_path, namespace, NsMergePolicy::Strict)?;
    }
    Ok(())
}

/// The namespaces of a file, a unit or a program, in declaration order.
pub(super) type Namespaces = IndexMap<crate::lang::ast::NsPath, crate::lang::ast::Namespace>;

/// A file's text and the hash the caches key it by.
#[derive(Debug, Clone)]
pub(super) struct SourceText {
    pub(super) content: String,
    pub(super) hash: String,
}

impl SourceText {
    pub(super) fn new(content: String) -> Self {
        let hash = compute_content_hash(&content);
        Self { content, hash }
    }

    pub(super) fn read(file_path: &str) -> std::io::Result<Self> {
        std::fs::read_to_string(file_path).map(Self::new)
    }
}

/// Files a caller already has the text of, by path as discovered: read from
/// disk, or an editor's buffer. `Err` is why one couldn't be read. A file
/// that isn't here is read when it is needed.
pub(super) type SourceTexts = AHashMap<String, Result<SourceText, String>>;

/// Result of parsing a single file
pub(super) struct ParsedFile {
    /// File path
    pub(super) path: String,
    /// File content
    pub(super) content: String,
    /// Hash of `content`, the bytes the namespaces were parsed from
    pub(super) content_hash: String,
    /// Parsed namespaces, shared with `PARSE_CACHE`
    pub(super) namespaces: Arc<Namespaces>,
}

/// Maximum number of parsed files retained in the process-wide `PARSE_CACHE`.
///
/// Long-lived workers unpack deployed builds into distinct `build-<uuid>` paths;
/// without a cap, `PARSE_CACHE` would grow unboundedly across deployments.
const MAX_PARSE_CACHE_ENTRIES: usize = 2048;

/// Cached parse result with content hash and LRU recency tick.
struct CachedParseResult {
    /// Monotonic access tick for LRU eviction.
    last_used: u64,
    /// Hash of the file content
    content_hash: String,
    /// Parsed namespaces
    namespaces: Arc<Namespaces>,
}

/// Bounded in-memory LRU cache keyed by file path (validated by content hash).
///
/// Keying by file path is required because parsed AST nodes embed `file_path`
/// in `Namespace::source_file` and `Var::src.file` for duplicate-definition
/// diagnostics and `same_source_file` checks. Bounding the cache prevents
/// unbounded retention of dead `build-<uuid>` deployment paths.
struct BoundedParseCache {
    entries: AHashMap<String, CachedParseResult>,
    tick: u64,
    max_entries: usize,
}

impl BoundedParseCache {
    fn with_capacity(max_entries: usize) -> Self {
        Self {
            entries: AHashMap::new(),
            tick: 0,
            max_entries: max_entries.max(1),
        }
    }

    fn get(&mut self, file_path: &str, content_hash: &str) -> Option<Arc<Namespaces>> {
        let next_tick = self.tick.wrapping_add(1);
        let entry = self.entries.get_mut(file_path)?;
        if entry.content_hash != content_hash {
            return None;
        }
        self.tick = next_tick;
        entry.last_used = next_tick;
        Some(entry.namespaces.clone())
    }

    fn insert(&mut self, file_path: String, content_hash: String, namespaces: Arc<Namespaces>) {
        self.tick = self.tick.wrapping_add(1);
        if !self.entries.contains_key(&file_path) && self.entries.len() >= self.max_entries {
            self.evict_oldest();
        }
        self.entries.insert(
            file_path,
            CachedParseResult {
                last_used: self.tick,
                content_hash,
                namespaces,
            },
        );
    }

    /// Evict the least-recently-used batch (~12.5% of capacity, at least 1)
    /// so amortized insert cost stays O(1) while keeping memory bounded.
    fn evict_oldest(&mut self) {
        let evict_count = (self.max_entries / 8).max(1).min(self.entries.len());
        let mut by_age: Vec<(u64, String)> = self
            .entries
            .iter()
            .map(|(path, entry)| (entry.last_used, path.clone()))
            .collect();
        by_age.select_nth_unstable_by_key(evict_count - 1, |(tick, _)| *tick);
        for (_, path) in by_age.into_iter().take(evict_count) {
            self.entries.remove(&path);
        }
    }
}

/// Global bounded in-memory cache for parsed files (within same process).
///
/// Uses parking_lot::Mutex (no poisoning) so a panic during parsing of one file
/// doesn't permanently disable the cache for all subsequent parses.
static PARSE_CACHE: std::sync::LazyLock<parking_lot::Mutex<BoundedParseCache>> =
    std::sync::LazyLock::new(|| {
        parking_lot::Mutex::new(BoundedParseCache::with_capacity(MAX_PARSE_CACHE_ENTRIES))
    });

/// Compute content hash using Blake3
fn compute_content_hash(content: &str) -> String {
    use crate::hasher::HotHasher;
    let mut hasher = HotHasher::new();
    hasher.update(content.as_bytes());
    hasher.finalize()
}

/// Get the unit cache instance
fn get_unit_cache() -> crate::lang::cache::unit_cache::UnitCache {
    // Project sources stay project-local; package ASTs are machine-scoped so
    // one parsed copy of a dependency serves every project on the machine.
    crate::lang::cache::unit_cache::UnitCache::with_package_dir(
        crate::lang::cache::unit_cache::UnitCache::default_cache_dir(),
        crate::lang::cache::paths::get_package_unit_cache_dir(),
    )
}

/// A discovered compilation unit with its files
pub(super) struct DiscoveredUnit {
    pub(super) unit: crate::lang::cache::unit_cache::CompilationUnit,
    pub(super) files: Vec<String>,
}

/// Discover all compilation units from configuration
pub(super) fn discover_compilation_units(
    conf: Option<&crate::val::Val>,
    project_name: Option<&str>,
    src_paths: &[String],
    test_paths: &[String],
) -> Result<Vec<DiscoveredUnit>, String> {
    let mut units = Vec::new();
    let mut loaded_packages = AHashSet::new();

    // Only load hot-std and dependencies when we have actual source/test paths to compile.
    // For eval_simple (pkg.hot parsing), we skip dependency loading since those files
    // only define simple data structures and don't need the standard library.
    let has_sources = !src_paths.is_empty() || !test_paths.is_empty() || conf.is_some();

    if has_sources {
        // Inject hot-std first using the dependency resolver (no pkg.hot parsing needed)
        // This avoids the recursive pipeline issue when parsing pkg.hot files
        let resolver = crate::lang::project::DependencyResolver::default();
        let hot_std = resolver.get_hot_std_dependency();
        let hot_std_path = hot_std.resolved_path.to_string_lossy().to_string();

        // Check hot-std's hot-min-version requirement
        let hot_std_pkg_hot = hot_std.resolved_path.join("pkg.hot");
        if hot_std_pkg_hot.exists() {
            match crate::lang::project::PackageMetadata::parse_from_file(&hot_std_pkg_hot) {
                Ok(pkg_meta) => {
                    if let Some(ref min_version) = pkg_meta.hot_min_version {
                        crate::build_info::check_min_version(min_version).map_err(|e| {
                            format!("Package 'hot-std' requires Hot {}: {}", min_version, e)
                        })?;
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to parse hot-std pkg.hot at {}: {}",
                        hot_std_pkg_hot.display(),
                        e
                    );
                }
            }
        }

        match Engine::discover_dependency_source_files(&hot_std.resolved_path) {
            Ok(files) if !files.is_empty() => {
                tracing::debug!(
                    "Injecting hot-std from: {} ({} files)",
                    hot_std_path,
                    files.len()
                );
                units.push(DiscoveredUnit {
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

        // Discover additional dependency packages (from project config)
        if let (Some(conf), Some(project_name)) = (conf, project_name) {
            tracing::debug!("Resolving dependencies for project '{}'...", project_name);
            match crate::project::get_resolved_project_dependencies(conf, project_name) {
                Ok(resolved_deps) => {
                    tracing::debug!("Found {} resolved dependencies", resolved_deps.len());
                    for dep in resolved_deps {
                        // Skip hot-std since we already loaded it
                        if loaded_packages.contains(&dep.name) {
                            continue;
                        }
                        // Use discover_dependency_source_files to only load src_paths, not test_paths
                        let files = Engine::discover_dependency_source_files(&dep.resolved_path)?;
                        if !files.is_empty() {
                            units.push(DiscoveredUnit {
                                unit: crate::lang::cache::unit_cache::CompilationUnit::Package {
                                    name: dep.name.clone(),
                                    path: dep.resolved_path.clone(),
                                },
                                files,
                            });
                            loaded_packages.insert(dep.name.clone());
                        }
                    }
                }
                Err(e) => {
                    return Err(format!(
                        "Failed to resolve dependencies for '{}': {}",
                        project_name, e
                    ));
                }
            }
        }
    }

    // Discover source paths as separate units
    for (idx, src_path) in src_paths.iter().enumerate() {
        let files = Engine::discover_hot_files(src_path)?;
        if !files.is_empty() {
            // Derive a name from the path
            let name = std::path::Path::new(src_path)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| format!("src-{}", idx));

            units.push(DiscoveredUnit {
                unit: crate::lang::cache::unit_cache::CompilationUnit::SourcePath {
                    name,
                    path: std::path::PathBuf::from(src_path),
                },
                files,
            });
        }
    }

    // Discover test paths as separate units
    for (idx, test_path) in test_paths.iter().enumerate() {
        let files = Engine::discover_hot_files(test_path)?;
        if !files.is_empty() {
            let name = std::path::Path::new(test_path)
                .file_name()
                .map(|n| format!("test-{}", n.to_string_lossy()))
                .unwrap_or_else(|| format!("test-{}", idx));

            units.push(DiscoveredUnit {
                unit: crate::lang::cache::unit_cache::CompilationUnit::SourcePath {
                    name,
                    path: std::path::PathBuf::from(test_path),
                },
                files,
            });
        }
    }

    Ok(units)
}

/// Cache key for a discovered unit's files: as `texts` has them, or as they
/// are on disk now.
fn unit_key(
    unit_cache: &crate::lang::cache::unit_cache::UnitCache,
    discovered: &DiscoveredUnit,
    texts: &SourceTexts,
) -> Result<String, String> {
    let read: Option<Vec<(String, String)>> = discovered
        .files
        .iter()
        .map(|file| match texts.get(file) {
            Some(Ok(text)) => Some((file.clone(), text.hash.clone())),
            _ => None,
        })
        .collect();
    let hashes = match read {
        Some(hashes) => hashes,
        None => crate::hasher::hash_files(&discovered.files)?,
    };
    unit_cache.compute_cache_key(&discovered.unit, &hashes)
}

/// Whether a namespace holds something another file's could conflict with.
/// Every parsed file has the namespace `::`, empty unless it is a script.
pub(super) fn declares_anything(namespace: &crate::lang::ast::Namespace) -> bool {
    !namespace.scope.vars.is_empty() || !namespace.aliases.is_empty() || namespace.meta.is_some()
}

/// Units that loaded in this process: the key of the files each last loaded
/// from, and the namespaces they declare something in. The files under that
/// key parse and don't conflict, which is all a check that stops at another
/// file's syntax error needs to know about the unit.
type LoadedUnits =
    AHashMap<crate::lang::cache::unit_cache::CompilationUnit, (String, Arc<[NsPath]>)>;
static LOADED_UNITS: std::sync::LazyLock<parking_lot::Mutex<LoadedUnits>> =
    std::sync::LazyLock::new(Default::default);

/// Record that `discovered` loaded, for [`loaded_unit_namespaces`].
pub(super) fn remember_loaded_unit(discovered: &DiscoveredUnit, loaded: &LoadedUnit) {
    let Some(key) = &loaded.key else {
        return;
    };
    let namespaces: Arc<[NsPath]> = loaded
        .namespaces
        .iter()
        .filter(|(_, namespace)| declares_anything(namespace))
        .map(|(ns_path, _)| ns_path.clone())
        .collect();
    LOADED_UNITS
        .lock()
        .insert(discovered.unit.clone(), (key.clone(), namespaces));
}

/// The namespaces a unit declares something in, when it already loaded from
/// the same files.
pub(super) fn loaded_unit_namespaces(
    discovered: &DiscoveredUnit,
    texts: &SourceTexts,
) -> Option<Arc<[NsPath]>> {
    let key = unit_key(&get_unit_cache(), discovered, texts).ok()?;
    let loaded = LOADED_UNITS.lock();
    let (loaded_key, namespaces) = loaded.get(&discovered.unit)?;
    (*loaded_key == key).then(|| namespaces.clone())
}

/// Cache key for a unit from the bytes its files were parsed from. A file
/// edited after it was read keeps the old content's key, so the entry can
/// never be served for the new content.
fn parsed_unit_key(
    unit_cache: &crate::lang::cache::unit_cache::UnitCache,
    unit: &crate::lang::cache::unit_cache::CompilationUnit,
    parsed_files: &[ParsedFile],
) -> Result<String, String> {
    let hashes: Vec<(String, String)> = parsed_files
        .iter()
        .map(|parsed| (parsed.path.clone(), parsed.content_hash.clone()))
        .collect();
    unit_cache.compute_cache_key(unit, &hashes)
}

/// Parse compilation units with caching
/// Returns merged namespaces from all units
///
/// Caching uses custom AST serialization (ast_cache module) which properly handles:
/// - Val::Map with non-string keys (serialized as [[key, value], ...] arrays)
/// - Val::Box containing AstNode (serialized using TaggedVal::AstNode)
/// - All nested Value/Val types in FnCall, Flow, Lambda, etc.
///
/// Cache files are stored with zstd compression. Location is determined by
/// `cache_paths::get_unit_cache_dir()`: project-local `.hot/cache/unit/` when
/// `hot.hot` exists, otherwise platform-specific system cache directory.
///
/// This function uses full parallelization for both cache loading and parsing:
/// 1. Load all cached units in parallel
/// 2. Parse all cache-miss units in parallel
/// 3. Save all new cache entries in parallel (background)
pub(super) fn parse_units_with_cache(
    units: &[DiscoveredUnit],
    color: bool,
) -> Result<(Namespaces, Vec<ParsedFile>), String> {
    let loaded: Result<_, String> = load_units(units, &SourceTexts::default(), color)
        .into_iter()
        .collect();
    merge_units(loaded?)
}

/// One unit's namespaces, from the unit cache or parsed now.
pub(super) struct LoadedUnit {
    /// The unit cache key of the files they come from.
    key: Option<String>,
    pub(super) namespaces: Namespaces,
    /// The files, when they were parsed now.
    pub(super) parsed_files: Vec<ParsedFile>,
}

/// The steps of [`parse_units_with_cache`] before the merge: each unit's own
/// namespaces, or why it has none, in the order given. `texts` are the files
/// already read.
pub(super) fn load_units(
    units: &[DiscoveredUnit],
    texts: &SourceTexts,
    color: bool,
) -> Vec<Result<LoadedUnit, String>> {
    use rayon::prelude::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let unit_cache = get_unit_cache();
    let cache_hits = AtomicUsize::new(0);
    let cache_misses = AtomicUsize::new(0);

    // Phase 1: Load all cached units in parallel, identify cache misses
    type CacheResult = Option<LoadedUnit>;

    let cache_results: Vec<(&DiscoveredUnit, CacheResult)> = units
        .par_iter()
        .map(|discovered| {
            match unit_key(&unit_cache, discovered, texts)
                .and_then(|key| unit_cache.load(&discovered.unit, &key))
            {
                Ok(Some(cached)) => {
                    cache_hits.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(
                        "Cache hit for {} ({} namespaces)",
                        discovered.unit.id(),
                        cached.namespaces.len()
                    );
                    let loaded = LoadedUnit {
                        key: Some(cached.source_hash),
                        namespaces: cached.namespaces,
                        parsed_files: Vec::new(),
                    };
                    (discovered, Some(loaded))
                }
                Ok(None) => {
                    cache_misses.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(
                        "Cache miss for {} ({} files to parse)",
                        discovered.unit.id(),
                        discovered.files.len()
                    );
                    (discovered, None)
                }
                Err(e) => {
                    cache_misses.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(
                        "Cache error for {}: {}, will parse",
                        discovered.unit.id(),
                        e
                    );
                    (discovered, None)
                }
            }
        })
        .collect();

    // Separate hits from misses (unit order is preserved in cache_results)
    let mut units_to_parse: Vec<&DiscoveredUnit> = Vec::new();
    for (discovered, result) in &cache_results {
        if result.is_none() {
            units_to_parse.push(discovered);
        }
    }

    // Phase 2: Parse all cache-miss units in parallel
    let parsed_results: Vec<Result<LoadedUnit, String>> = units_to_parse
        .par_iter()
        .map(|discovered| {
            let (parsed_files, parse_errors) = parse_files_of(&discovered.files, texts, color);

            if !parse_errors.is_empty() {
                return Err(format!(
                    "Parse errors in {}:\n{}",
                    discovered.unit.id(),
                    parse_errors.join("\n")
                ));
            }

            // Collect namespaces from this unit, merging members when several
            // files contribute to the same namespace. Duplicate definitions
            // across files are compile errors (previously the last file
            // silently replaced the whole namespace).
            let mut unit_namespaces = IndexMap::new();
            for parsed in &parsed_files {
                for (ns_path, namespace) in parsed.namespaces.iter() {
                    merge_namespace(
                        &mut unit_namespaces,
                        ns_path.clone(),
                        namespace.clone(),
                        NsMergePolicy::Strict,
                    )?;
                }
            }

            Ok(LoadedUnit {
                key: parsed_unit_key(&unit_cache, &discovered.unit, &parsed_files).ok(),
                namespaces: unit_namespaces,
                parsed_files,
            })
        })
        .collect();

    // Phase 3: Save all new cache entries in parallel, each keyed by the
    // bytes it was parsed from rather than the files as they are now. A
    // parse error saves none.
    if parsed_results.iter().all(Result::is_ok) {
        units_to_parse
            .par_iter()
            .zip(&parsed_results)
            .for_each(|(discovered, loaded)| {
                let Ok(LoadedUnit {
                    key, namespaces, ..
                }) = loaded
                else {
                    return;
                };
                let saved = match key {
                    Some(key) => unit_cache.save(&discovered.unit, key, namespaces),
                    None => Err("the cache key could not be computed".to_string()),
                };
                if let Err(e) = saved {
                    tracing::warn!("Failed to save cache for {}: {}", discovered.unit.id(), e);
                }
            });
    }

    // Report cache stats
    if std::env::var("DEBUG_TIMING").is_ok() {
        let hits = cache_hits.load(Ordering::Relaxed);
        let misses = cache_misses.load(Ordering::Relaxed);
        let total = hits + misses;
        if total > 0 {
            eprintln!(
                "Package cache: {} hits, {} misses ({:.1}% hit rate)",
                hits,
                misses,
                (hits as f64 / total as f64) * 100.0
            );
        }
    }

    let mut parsed_iter = parsed_results.into_iter();
    cache_results
        .into_iter()
        .map(|(_, cached)| match cached {
            Some(loaded) => Ok(loaded),
            None => parsed_iter.next().unwrap_or_else(|| {
                Err("internal error: fewer parsed units than cache misses".to_string())
            }),
        })
        .collect()
}

/// Merge loaded units into one program's namespaces.
///
/// They merge in discovery order: the same order whether a unit came from
/// cache or was freshly parsed, so the merged program is independent of cache
/// state. (Previously cached units merged before parsed ones, so the winner
/// of a namespace collision depended on which unit happened to be cached.)
/// Cross-unit duplicate definitions are strict errors, which also makes the
/// outcome order-independent.
pub(super) fn merge_units(units: Vec<LoadedUnit>) -> Result<(Namespaces, Vec<ParsedFile>), String> {
    let mut all_namespaces = IndexMap::new();
    let mut all_parsed_files = Vec::new();
    for unit in units {
        all_parsed_files.extend(unit.parsed_files);
        merge_program_namespaces_strict(&mut all_namespaces, unit.namespaces)?;
    }
    Ok((all_namespaces, all_parsed_files))
}

/// Get the disk cache path for a source file (per-file caching)
/// Returns None - per-file disk caching is disabled in favor of per-unit caching
/// (see unit_cache module) which provides better granularity and cache invalidation.
fn get_disk_cache_path(_file_path: &str) -> Option<std::path::PathBuf> {
    // Per-file disk caching disabled. Per-unit caching (unit_cache.rs) is now
    // the primary disk caching mechanism, providing namespace-level caching with
    // proper cache invalidation based on source file hashes.
    None
}

/// Disk cache entry with version and content hash
#[derive(serde::Serialize, serde::Deserialize)]
struct DiskCacheEntry {
    /// Cache format version
    version: u32,
    /// Hash of the source file content
    content_hash: String,
    /// Serialized namespaces using ast_cache format
    data: Vec<u8>,
}

/// Current disk cache version (increment when format changes)
const DISK_CACHE_VERSION: u32 = 1;

/// Load from disk cache if valid
fn load_from_disk_cache(
    cache_path: &std::path::Path,
    content_hash: &str,
) -> Option<IndexMap<crate::lang::ast::NsPath, crate::lang::ast::Namespace>> {
    let data = std::fs::read(cache_path).ok()?;
    let entry: DiskCacheEntry = serde_json::from_slice(&data).ok()?;

    // Validate version and content hash
    if entry.version != DISK_CACHE_VERSION || entry.content_hash != content_hash {
        return None;
    }

    // Deserialize namespaces using ast_cache
    crate::lang::cache::ast_cache::deserialize_namespaces(&entry.data).ok()
}

/// Save to disk cache
fn save_to_disk_cache(
    cache_path: &std::path::Path,
    content_hash: &str,
    namespaces: &IndexMap<crate::lang::ast::NsPath, crate::lang::ast::Namespace>,
) {
    // Serialize namespaces using ast_cache (handles Val::Map with non-string keys)
    let data = match crate::lang::cache::ast_cache::serialize_namespaces(namespaces) {
        Ok(d) => d,
        Err(e) => {
            tracing::debug!("Failed to serialize AST for disk cache: {}", e);
            return;
        }
    };

    let entry = DiskCacheEntry {
        version: DISK_CACHE_VERSION,
        content_hash: content_hash.to_string(),
        data,
    };

    // Ensure cache directory exists
    if let Some(parent) = cache_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // Write atomically (write to temp then rename)
    let temp_path = cache_path.with_extension("json.tmp");
    if let Ok(json) = serde_json::to_vec(&entry)
        && std::fs::write(&temp_path, json).is_ok()
    {
        let _ = std::fs::rename(temp_path, cache_path);
    }
}

/// Parse files in parallel using rayon with memory and disk caching
/// Returns parsed files and any errors that occurred
pub(super) fn parse_files_parallel(
    file_paths: &[String],
    color: bool,
) -> (Vec<ParsedFile>, Vec<String>) {
    parse_files_of(file_paths, &SourceTexts::default(), color)
}

/// A file's namespaces from the memory cache.
fn cached_parse(file_path: &str, text: &SourceText) -> Option<Arc<Namespaces>> {
    PARSE_CACHE.lock().get(file_path, &text.hash)
}

/// Parse a file and keep the result in the memory cache.
#[allow(clippy::result_large_err)]
fn parse_and_cache(
    file_path: &str,
    text: &SourceText,
) -> Result<Arc<Namespaces>, crate::lang::parser::ParseError> {
    let program = crate::lang::parser::parse_hot_file(&text.content, file_path)?;
    let namespaces = Arc::new(program.namespaces);
    PARSE_CACHE
        .lock()
        .insert(file_path.to_string(), text.hash.clone(), namespaces.clone());
    Ok(namespaces)
}

/// A file's namespaces: from the memory cache, or parsed now.
#[allow(clippy::result_large_err)]
pub(super) fn parse_text(
    file_path: &str,
    text: &SourceText,
) -> Result<Arc<Namespaces>, crate::lang::parser::ParseError> {
    match cached_parse(file_path, text) {
        Some(namespaces) => Ok(namespaces),
        None => parse_and_cache(file_path, text),
    }
}

/// [`parse_files_parallel`] with the text of the files `texts` has.
pub(super) fn parse_files_of(
    file_paths: &[String],
    texts: &SourceTexts,
    color: bool,
) -> (Vec<ParsedFile>, Vec<String>) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Cache stats
    let memory_hits = AtomicUsize::new(0);
    let disk_hits = AtomicUsize::new(0);
    let cache_misses = AtomicUsize::new(0);

    let results = file_paths
        .par_iter()
        .map(|file_path| -> Result<ParsedFile, String> {
            let text = match texts.get(file_path) {
                Some(text) => text.clone(),
                None => SourceText::read(file_path).map_err(|e| e.to_string()),
            }
            .map_err(|e| format!("Failed to read {}: {}", file_path, e))?;

            // Check memory cache first (fastest), then the disk cache
            let namespaces = if let Some(namespaces) = cached_parse(file_path, &text) {
                memory_hits.fetch_add(1, Ordering::Relaxed);
                namespaces
            } else if let Some(cache_path) = get_disk_cache_path(file_path)
                && let Some(namespaces) = load_from_disk_cache(&cache_path, &text.hash)
            {
                disk_hits.fetch_add(1, Ordering::Relaxed);
                // Populate memory cache for future accesses
                let namespaces = Arc::new(namespaces);
                PARSE_CACHE
                    .lock()
                    .insert(file_path.clone(), text.hash.clone(), namespaces.clone());
                namespaces
            } else {
                // Cache miss - need to parse
                cache_misses.fetch_add(1, Ordering::Relaxed);
                let namespaces = parse_and_cache(file_path, &text).map_err(|e| {
                    match e.format_error(&text.content, color) {
                        Some(formatted) => {
                            format!("Parse errors in {}:\n{}", file_path, formatted)
                        }
                        None => format!("Parse error in {}: {}", file_path, e),
                    }
                })?;
                // Save to disk cache (async-safe since we use atomic rename)
                if let Some(cache_path) = get_disk_cache_path(file_path) {
                    save_to_disk_cache(&cache_path, &text.hash, &namespaces);
                }
                namespaces
            };
            Ok(ParsedFile {
                path: file_path.clone(),
                content: text.content,
                content_hash: text.hash,
                namespaces,
            })
        })
        .collect::<Vec<_>>();

    // Report cache stats (only when DEBUG_TIMING is set)
    if std::env::var("DEBUG_TIMING").is_ok() {
        let mem_hits = memory_hits.load(Ordering::Relaxed);
        let disk = disk_hits.load(Ordering::Relaxed);
        let misses = cache_misses.load(Ordering::Relaxed);
        let total = mem_hits + disk + misses;
        if total > 0 {
            eprintln!(
                "Parse cache: {} memory hits, {} disk hits, {} misses ({:.1}% hit rate)",
                mem_hits,
                disk,
                misses,
                ((mem_hits + disk) as f64 / total as f64) * 100.0
            );
        }
    }

    let mut parsed_files = Vec::new();
    let mut errors = Vec::new();

    for result in results {
        match result {
            Ok(parsed) => parsed_files.push(parsed),
            Err(e) => errors.push(e),
        }
    }

    (parsed_files, errors)
}

// ============================================================================
// Engine impl: filesystem discovery
// ============================================================================

impl Engine {
    /// Discover `.hot` files under a path recursively.
    ///
    /// Routes through [`crate::discovery::discover`] so `.gitignore`,
    /// `.git/info/exclude`, global git ignores, `.ignore`, and `.hotignore`
    /// are all honored, and the [`crate::discovery::DEFAULT_HARD_EXCLUDES`]
    /// list (`target/`, `node_modules/`, `.hot/`, …) is always applied.
    pub fn discover_hot_files(path: &str) -> Result<Vec<String>, String> {
        let path_buf = std::path::PathBuf::from(path);
        if !path_buf.exists() {
            tracing::debug!("Path does not exist: {}", path);
            return Ok(Vec::new());
        }

        let opts = crate::discovery::DiscoveryOpts::for_extension("hot");
        Ok(crate::discovery::discover_paths(&[path_buf], &opts))
    }

    /// Discover .hot files from a dependency's src_paths only (not test_paths)
    ///
    /// This reads the package's pkg.hot file to get src_paths and only discovers
    /// files from those directories. This prevents test files from being included
    /// in production builds.
    ///
    /// A package may contribute no `.hot` files (one that only bundles
    /// dependencies or resources). A `src-paths` folder it declares that
    /// doesn't exist is an error naming the package and the folder:
    /// otherwise its namespaces would just be missing, and the first error
    /// would be an unresolved reference in the code that uses it.
    pub fn discover_dependency_source_files(
        pkg_root: &std::path::Path,
    ) -> Result<Vec<String>, String> {
        // If no pkg.hot exists, fall back to discovering all files (for simple packages)
        let Some((meta, src_paths)) = Self::read_dependency_src_paths(pkg_root)? else {
            tracing::debug!(
                "No pkg.hot found in {}, falling back to full discovery",
                pkg_root.display()
            );
            let files = Self::discover_hot_files(&pkg_root.to_string_lossy())?;
            if files.is_empty() {
                return Err(format!(
                    "Package at {} has no pkg.hot and no .hot files",
                    pkg_root.display()
                ));
            }
            return Ok(files);
        };

        tracing::debug!(
            "Dependency {}: src_paths = {:?}",
            pkg_root.display(),
            src_paths
        );

        // Discover files from each src_path. The default `src/` may be
        // absent; a folder the package names must exist.
        let declared = !meta.src_paths.is_empty();
        let mut all_files = Vec::new();
        let mut missing = Vec::new();
        for src_path in &src_paths {
            let full_path = pkg_root.join(src_path);
            if full_path.exists() {
                let files = Self::discover_hot_files(&full_path.to_string_lossy())?;
                all_files.extend(files);
            } else if declared {
                missing.push(src_path.clone());
            } else {
                tracing::debug!(
                    "src_path {} does not exist in {}",
                    src_path,
                    pkg_root.display()
                );
            }
        }

        if !missing.is_empty() {
            return Err(format!(
                "Package '{}' declares src-paths {:?} that don't exist under {}. \
                 Set src-paths in its pkg.hot to the folders that hold its .hot files.",
                package_label(&meta, pkg_root),
                missing,
                pkg_root.display()
            ));
        }

        // Overlapping src-paths (`src/` and `src/lib/`) load each file once
        let mut seen = AHashSet::new();
        all_files.retain(|file| seen.insert(file.clone()));
        Ok(all_files)
    }

    /// Return the resolved src-path directories for a package (from its pkg.hot).
    /// Unlike `discover_dependency_source_files`, this returns directory paths
    /// rather than individual files, for use by the bundler.
    pub fn discover_dependency_source_dirs(
        pkg_root: &std::path::Path,
    ) -> Result<Vec<String>, String> {
        let Some((_, src_paths)) = Self::read_dependency_src_paths(pkg_root)? else {
            return Ok(vec![pkg_root.to_string_lossy().to_string()]);
        };

        Ok(src_paths
            .into_iter()
            .map(|p| pkg_root.join(&p).to_string_lossy().to_string())
            .filter(|p| std::path::Path::new(p).exists())
            .collect())
    }

    /// Read a package's pkg.hot and the `src-paths` it declares, or `src/`
    /// when it declares none. `None` when the package has no pkg.hot.
    ///
    /// A src-path must be a relative folder inside the package. One that
    /// leaves it (`../shared`, `/abs`) is an error: caches, `hot dev`'s
    /// watcher and the bundle all treat the package folder as holding its
    /// sources, so edits there would go unseen and `hot build` would write
    /// paths the bundle extractor refuses.
    fn read_dependency_src_paths(
        pkg_root: &std::path::Path,
    ) -> Result<Option<(crate::lang::project::PackageMetadata, Vec<String>)>, String> {
        let pkg_hot_path = pkg_root.join("pkg.hot");
        if !pkg_hot_path.exists() {
            return Ok(None);
        }

        // pkg.hot holds literal data; read it without running it
        let meta = crate::lang::project::PackageMetadata::parse_from_file(&pkg_hot_path)
            .map_err(|e| format!("{}: {}", pkg_hot_path.display(), e))?;
        let src_paths = if meta.src_paths.is_empty() {
            vec!["src/".to_string()]
        } else {
            meta.src_paths.clone()
        };
        let outside: Vec<&String> = src_paths
            .iter()
            .filter(|path| !is_inside_package(path))
            .collect();
        if !outside.is_empty() {
            return Err(format!(
                "Package '{}' declares src-paths {:?} outside its folder {}. \
                 src-paths must be relative folders inside the package: move those \
                 sources into it, or make them a package of their own and depend on it.",
                package_label(&meta, pkg_root),
                outside,
                pkg_root.display()
            ));
        }
        Ok(Some((meta, src_paths)))
    }
}

/// The package's name from its pkg.hot, or its folder when it has none.
fn package_label(
    meta: &crate::lang::project::PackageMetadata,
    pkg_root: &std::path::Path,
) -> String {
    if meta.name.is_empty() {
        pkg_root.display().to_string()
    } else {
        meta.name.clone()
    }
}

/// Whether `path` is a relative path that stays inside the folder it is
/// relative to: no root or drive, and no `..` that climbs above it.
fn is_inside_package(path: &str) -> bool {
    use std::path::Component;
    let mut depth = 0usize;
    for component in std::path::Path::new(path).components() {
        match component {
            Component::Prefix(_) | Component::RootDir => return false,
            Component::CurDir => {}
            Component::ParentDir => match depth.checked_sub(1) {
                Some(up) => depth = up,
                None => return false,
            },
            Component::Normal(_) => depth += 1,
        }
    }
    true
}

#[cfg(test)]
mod ns_merge_tests {
    use super::*;
    use crate::lang::ast::{Namespace, NsPath};

    /// Parse `source` as if it came from `file` and return its namespaces.
    fn parse(source: &str, file: &str) -> IndexMap<NsPath, Namespace> {
        crate::lang::parser::parse_hot_file(source, file)
            .expect("test source should parse")
            .namespaces
    }

    fn parse_program(source: &str, file: &str) -> crate::lang::ast::Program {
        crate::lang::parser::parse_hot_file(source, file).expect("test source should parse")
    }

    fn merge_all(
        target: &mut IndexMap<NsPath, Namespace>,
        namespaces: IndexMap<NsPath, Namespace>,
        policy: NsMergePolicy,
    ) -> Result<(), String> {
        for (ns_path, namespace) in namespaces {
            merge_namespace(target, ns_path, namespace, policy)?;
        }
        Ok(())
    }

    fn ns<'a>(target: &'a IndexMap<NsPath, Namespace>, path: &str) -> &'a Namespace {
        target
            .iter()
            .find(|(p, _)| p.to_string() == path)
            .map(|(_, ns)| ns)
            .unwrap_or_else(|| panic!("namespace {} missing", path))
    }

    fn var_names(namespace: &Namespace) -> Vec<String> {
        namespace
            .scope
            .vars
            .keys()
            .map(|v| v.sym.name().to_string())
            .collect()
    }

    #[test]
    fn two_files_same_namespace_members_combine() {
        let mut target = IndexMap::new();
        merge_all(
            &mut target,
            parse("::myapp ns\n\nalpha fn (): Str { \"A\" }\n", "a.hot"),
            NsMergePolicy::Strict,
        )
        .unwrap();
        merge_all(
            &mut target,
            parse("::myapp ns\n\nbeta fn (): Str { \"B\" }\n", "b.hot"),
            NsMergePolicy::Strict,
        )
        .unwrap();

        let merged = ns(&target, "::myapp");
        let names = var_names(merged);
        assert!(
            names.contains(&"alpha".to_string()),
            "alpha kept: {names:?}"
        );
        assert!(names.contains(&"beta".to_string()), "beta added: {names:?}");
    }

    #[test]
    fn duplicate_definition_across_files_is_error_in_both_orders() {
        let a = parse("::myapp ns\n\nthing fn (): Str { \"A\" }\n", "a.hot");
        let b = parse("::myapp ns\n\nthing fn (): Str { \"B\" }\n", "b.hot");

        // Strict merging must fail regardless of merge order — this is what
        // makes the pipeline result independent of cache-hit/miss ordering.
        for (first, second) in [(a.clone(), b.clone()), (b, a)] {
            let mut target = IndexMap::new();
            merge_all(&mut target, first, NsMergePolicy::Strict).unwrap();
            let err = merge_all(&mut target, second, NsMergePolicy::Strict)
                .expect_err("duplicate definition must error");
            assert!(err.contains("Duplicate definition of 'thing'"), "{err}");
            assert!(err.contains("a.hot") && err.contains("b.hot"), "{err}");
        }
    }

    #[test]
    fn same_file_merged_twice_is_idempotent() {
        // `hot run x.hot` parses the target file both as part of its source
        // unit and as the target file — the second merge must be a no-op.
        let mut target = IndexMap::new();
        let first = parse("::myapp ns\n\nalpha fn (): Str { \"A\" }\n", "x.hot");
        merge_all(&mut target, first.clone(), NsMergePolicy::Strict).unwrap();
        merge_all(&mut target, first, NsMergePolicy::Strict).unwrap();

        let names = var_names(ns(&target, "::myapp"));
        let alpha_count = names.iter().filter(|n| n.as_str() == "alpha").count();
        assert_eq!(alpha_count, 1, "no duplicated binding: {names:?}");
    }

    #[test]
    fn same_file_under_different_paths_is_idempotent() {
        // Discovery yields canonical paths, while `hot run hot/src/x.hot`
        // parses the target under the path as typed. Both name one file.
        let dir = tempfile::TempDir::new().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let file = src.join("x.hot");
        let source = "::myapp ns\n\nalpha fn (): Str { \"A\" }\n";
        std::fs::write(&file, source).unwrap();

        let canonical = std::fs::canonicalize(&file).unwrap();
        let as_typed = dir.path().join("src").join("..").join("src").join("x.hot");
        let mut target = IndexMap::new();
        merge_all(
            &mut target,
            parse(source, &canonical.to_string_lossy()),
            NsMergePolicy::Strict,
        )
        .unwrap();
        merge_all(
            &mut target,
            parse(source, &as_typed.to_string_lossy()),
            NsMergePolicy::Strict,
        )
        .unwrap();

        let names = var_names(ns(&target, "::myapp"));
        let alpha_count = names.iter().filter(|n| n.as_str() == "alpha").count();
        assert_eq!(alpha_count, 1, "no duplicated binding: {names:?}");
    }

    #[test]
    fn shadow_policy_appends_newest_binding_and_keeps_others() {
        // Eval/REPL: declaring into an existing namespace must preserve its
        // other members (previously the whole namespace was replaced) and a
        // re-declared name must shadow the old binding (appended last).
        let mut target = IndexMap::new();
        merge_all(
            &mut target,
            parse(
                "::myapp ns\n\nalpha fn (): Str { \"A\" }\nbeta fn (): Str { \"B\" }\n",
                "src.hot",
            ),
            NsMergePolicy::Strict,
        )
        .unwrap();
        merge_all(
            &mut target,
            parse("::myapp ns\n\nbeta fn (): Str { \"B2\" }\n", "<eval>"),
            NsMergePolicy::Shadow,
        )
        .unwrap();

        let names = var_names(ns(&target, "::myapp"));
        assert!(
            names.contains(&"alpha".to_string()),
            "alpha kept: {names:?}"
        );
        assert_eq!(
            names.last().map(String::as_str),
            Some("beta"),
            "newest beta appended last so it wins resolution: {names:?}"
        );
        assert_eq!(
            names.iter().filter(|n| n.as_str() == "beta").count(),
            2,
            "shadowed binding coexists like REPL redefinition: {names:?}"
        );
    }

    #[test]
    fn shadow_validation_keeps_only_newest_ordinary_binding() {
        let mut base = parse_program(
            "::myapp ns\n\nvalue fn (): Int { 1 }\nother 2\n",
            "base.hot",
        );
        let extension = parse_program(
            "::myapp ns\n\nvalue fn (input: Int): Int { input }\n",
            "<repl:1>",
        );
        merge_all(
            &mut base.namespaces,
            extension.namespaces.clone(),
            NsMergePolicy::Shadow,
        )
        .unwrap();

        normalize_shadow_bindings(&mut base, &extension);

        let merged = ns(&base.namespaces, "::myapp");
        assert_eq!(
            merged
                .scope
                .vars
                .keys()
                .filter(|var| var.sym.name() == "value")
                .count(),
            1,
            "the old callable signature must not remain visible to validation"
        );
        assert!(
            merged
                .scope
                .vars
                .keys()
                .any(|var| var.sym.name() == "other"),
            "unrelated bindings must survive"
        );
    }

    #[test]
    fn shadow_validation_preserves_open_unions_and_disjoint_deep_sets() {
        let mut base = parse_program(
            r#"
                ::myapp ns
                Fruit type open "apple" | "banana"
                config.db.uri "postgres://localhost"
            "#,
            "base.hot",
        );
        let extension = parse_program(
            r#"
                ::myapp ns
                Fruit type open | "kiwi"
                config.db.schema "public"
            "#,
            "<repl:1>",
        );
        merge_all(
            &mut base.namespaces,
            extension.namespaces.clone(),
            NsMergePolicy::Shadow,
        )
        .unwrap();

        normalize_shadow_bindings(&mut base, &extension);

        let merged = ns(&base.namespaces, "::myapp");
        assert_eq!(
            merged
                .scope
                .vars
                .keys()
                .filter(|var| var.sym.name() == "Fruit")
                .count(),
            2,
            "open literal-union members must accumulate"
        );
        assert_eq!(
            merged
                .scope
                .vars
                .keys()
                .filter(|var| var.sym.name() == "config")
                .count(),
            2,
            "disjoint deep-set updates must accumulate"
        );
    }

    #[test]
    fn project_declaring_hot_std_namespace_collides_deterministically() {
        // Simulates a project src file declaring a hot-std namespace path.
        // Adding a NEW name merges member-wise; redefining an EXISTING name
        // errors — in both merge orders.
        let std_ns = parse(
            "::hot::str ns\n\ntrim fn (s: Str): Str { s }\n",
            "/usr/local/share/hot/pkg/hot-std/src/hot/str.hot",
        );
        let addition = parse(
            "::hot::str ns\n\nshout fn (s: Str): Str { s }\n",
            "src/ext.hot",
        );
        let redefinition = parse(
            "::hot::str ns\n\ntrim fn (s: Str): Str { s }\n",
            "src/ext.hot",
        );

        let mut target = IndexMap::new();
        merge_all(&mut target, std_ns.clone(), NsMergePolicy::Strict).unwrap();
        merge_all(&mut target, addition, NsMergePolicy::Strict).unwrap();
        let names = var_names(ns(&target, "::hot::str"));
        assert!(
            names.contains(&"trim".to_string()),
            "std member kept: {names:?}"
        );
        assert!(
            names.contains(&"shout".to_string()),
            "addition merged: {names:?}"
        );

        for (first, second) in [
            (std_ns.clone(), redefinition.clone()),
            (redefinition, std_ns),
        ] {
            let mut target = IndexMap::new();
            merge_all(&mut target, first, NsMergePolicy::Strict).unwrap();
            let err = merge_all(&mut target, second, NsMergePolicy::Strict)
                .expect_err("redefining a std binding must error");
            assert!(err.contains("Duplicate definition of 'trim'"), "{err}");
        }
    }

    #[test]
    fn open_literal_union_extensions_across_files_combine() {
        let mut target = IndexMap::new();
        merge_all(
            &mut target,
            parse(
                "::myapp ns\n\nFruit type open \"apple\" | \"banana\"\n",
                "a.hot",
            ),
            NsMergePolicy::Strict,
        )
        .unwrap();
        merge_all(
            &mut target,
            parse("::myapp ns\n\nFruit type open | \"kiwi\"\n", "b.hot"),
            NsMergePolicy::Strict,
        )
        .unwrap();

        let fruit_count = ns(&target, "::myapp")
            .scope
            .vars
            .keys()
            .filter(|var| var.sym.name() == "Fruit")
            .count();
        assert_eq!(fruit_count, 2, "both open-union declarations survive");
    }

    #[test]
    fn disjoint_deep_sets_combine_but_same_path_conflicts() {
        let uri = parse(
            "::myapp ns\n\nconfig.db.uri \"postgres://localhost\"\n",
            "a.hot",
        );
        let schema = parse("::myapp ns\n\nconfig.db.schema \"public\"\n", "b.hot");
        let duplicate_uri = parse(
            "::myapp ns\n\nconfig.db.uri \"postgres://other\"\n",
            "c.hot",
        );

        let mut target = IndexMap::new();
        merge_all(&mut target, uri, NsMergePolicy::Strict).unwrap();
        merge_all(&mut target, schema, NsMergePolicy::Strict).unwrap();
        let config_count = ns(&target, "::myapp")
            .scope
            .vars
            .keys()
            .filter(|var| var.sym.name() == "config")
            .count();
        assert_eq!(config_count, 2, "disjoint updates are both retained");

        let err = merge_all(&mut target, duplicate_uri, NsMergePolicy::Strict)
            .expect_err("the same deep-set path must conflict");
        assert!(err.contains("Duplicate definition of 'config'"), "{err}");
    }

    #[test]
    fn alias_conflicts_error_under_both_policies() {
        let a = parse("::myapp ns\n::h ::hot::http\n", "a.hot");
        let b = parse("::myapp ns\n::h ::hot::html\n", "b.hot");

        let mut target = IndexMap::new();
        merge_all(&mut target, a.clone(), NsMergePolicy::Strict).unwrap();
        let err = merge_all(&mut target, b.clone(), NsMergePolicy::Strict)
            .expect_err("conflicting alias must error");
        assert!(err.contains("alias"), "{err}");

        let mut target = IndexMap::new();
        merge_all(&mut target, a, NsMergePolicy::Strict).unwrap();
        let err = merge_all(&mut target, b, NsMergePolicy::Shadow)
            .expect_err("shadowing cannot retarget namespace-wide aliases");
        assert!(err.contains("alias"), "{err}");
    }
}

#[cfg(test)]
mod pkg_hot_tests {
    use super::*;

    /// `pkg.hot` files are read as literal data (`crate::lang::data`), not
    /// run on the VM. Every package in the repo must read the same both ways.
    #[test]
    fn pkg_hot_reads_the_same_as_on_the_vm() {
        let pkg_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../hot/pkg");
        let mut checked = 0;
        for entry in std::fs::read_dir(&pkg_root).unwrap() {
            let pkg_hot = entry.unwrap().path().join("pkg.hot");
            let Ok(content) = std::fs::read_to_string(&pkg_hot) else {
                continue;
            };
            assert_eq!(
                crate::lang::data::eval_data(&content).unwrap(),
                Engine::eval_simple(&content).unwrap(),
                "{}",
                pkg_hot.display()
            );
            checked += 1;
        }
        assert!(checked > 10, "only {checked} packages found");
    }

    /// A package's files and folders come from the `src-paths` its pkg.hot
    /// declares, for the compiler and the bundler alike, and never from its
    /// `test-paths`.
    #[test]
    fn dependency_sources_come_from_declared_src_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("pkg.hot"),
            "::hot::pkg ns\n\nhot.pkg.lib {\n  name: \"example.com/lib\",\n  version: \"1.0.0\",\n  deps: {},\n  src-paths: [\"hot/src/\"],\n  test-paths: [\"hot/test/\"],\n}\n",
        )
        .unwrap();
        for file in ["hot/src/lib.hot", "hot/test/lib.test.hot", "src/stray.hot"] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "::lib ns\n").unwrap();
        }

        let files = Engine::discover_dependency_source_files(root).unwrap();
        assert_eq!(files.len(), 1, "{files:?}");
        assert!(
            std::path::Path::new(&files[0]).ends_with("hot/src/lib.hot"),
            "{files:?}"
        );
        let dirs = Engine::discover_dependency_source_dirs(root).unwrap();
        assert_eq!(dirs, vec![root.join("hot/src/").display().to_string()]);
    }

    /// Write a package at `root` whose pkg.hot declares `src_paths`.
    fn write_package(root: &std::path::Path, src_paths: &str, files: &[&str]) {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(
            root.join("pkg.hot"),
            format!(
                "::hot::pkg ns\n\nhot.pkg.lib {{\n  name: \"example.com/lib\",\n  version: \"1.0.0\",\n  deps: {{}},\n  src-paths: {src_paths},\n}}\n"
            ),
        )
        .unwrap();
        for file in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "::lib ns\n").unwrap();
        }
    }

    /// src-paths that leave the package are refused by name: loading them
    /// would leave the unit cache, `hot dev`'s watcher and the bundle keyed
    /// to the package folder, which doesn't hold them. Reading pkg.hot
    /// refuses them first.
    #[test]
    fn dependency_src_paths_must_stay_inside_the_package() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lib");
        write_package(&root, "[\"src/\", \"../shared/\"]", &["src/lib.hot"]);
        std::fs::create_dir_all(dir.path().join("shared")).unwrap();
        std::fs::write(dir.path().join("shared/shared.hot"), "::shared ns\n").unwrap();

        for error in [
            Engine::discover_dependency_source_files(&root).unwrap_err(),
            Engine::discover_dependency_source_dirs(&root).unwrap_err(),
        ] {
            assert!(
                error.contains("src-paths entry '../shared/' leaves the package directory"),
                "{error}"
            );
        }

        for inside in ["src/", "./src", "src/../lib", "a/b/../../c"] {
            assert!(is_inside_package(inside), "{inside}");
        }
        for outside in ["../shared", "src/../../x", "/abs/src", "./.."] {
            assert!(!is_inside_package(outside), "{outside}");
        }
    }

    /// Overlapping src-paths load each file once.
    #[test]
    fn overlapping_dependency_src_paths_load_each_file_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lib");
        write_package(
            &root,
            "[\"src/\", \"src/lib/sub/\", \"./src/\"]",
            &["src/lib/top.hot", "src/lib/sub/inner.hot"],
        );

        let files = Engine::discover_dependency_source_files(&root).unwrap();
        assert_eq!(files.len(), 2, "{files:?}");
    }

    /// A unit's cache entry is saved under the key of the bytes that were
    /// parsed. A file edited after it was read keys differently on the next
    /// load, so its old AST is never served for the new content.
    #[test]
    fn unit_cache_saves_under_the_key_of_the_parsed_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let file = src.join("app.hot");
        std::fs::write(&file, "::app ns\n\nok fn (): Int { 1 }\n").unwrap();
        let discovered = DiscoveredUnit {
            unit: crate::lang::cache::unit_cache::CompilationUnit::SourcePath {
                name: "src".to_string(),
                path: src.clone(),
            },
            files: Engine::discover_hot_files(&src.to_string_lossy()).unwrap(),
        };
        let cache = crate::lang::cache::unit_cache::UnitCache::new(dir.path().join("cache"));

        let (parsed, errors) = parse_files_parallel(&discovered.files, false);
        assert!(errors.is_empty(), "{errors:?}");
        let parsed_key = parsed_unit_key(&cache, &discovered.unit, &parsed).unwrap();
        assert_eq!(
            parsed_key,
            unit_key(&cache, &discovered, &SourceTexts::default()).unwrap()
        );

        // The file changes after the parse read it, before the save.
        std::fs::write(&file, "::app ns\n\nok fn (): Int { 2 }\n").unwrap();
        assert_eq!(
            parsed_key,
            parsed_unit_key(&cache, &discovered.unit, &parsed).unwrap()
        );
        assert_ne!(
            parsed_key,
            unit_key(&cache, &discovered, &SourceTexts::default()).unwrap()
        );
    }

    #[test]
    fn bounded_parse_cache_evicts_lru_entries_and_checks_content_hash() {
        let mut cache = BoundedParseCache::with_capacity(8);
        for i in 0..8 {
            let path = format!("/builds/build-{i}/src/app.hot");
            let ns = crate::lang::parser::parse_hot_file("::app ns\n\nval 1\n", &path)
                .unwrap()
                .namespaces;
            cache.insert(path, format!("hash-{i}"), Arc::new(ns));
        }
        assert_eq!(cache.entries.len(), 8);

        // Touch entry 0 so it becomes the most recently used.
        assert!(cache.get("/builds/build-0/src/app.hot", "hash-0").is_some());
        // Mismatched content hash misses without evicting.
        assert!(cache.get("/builds/build-0/src/app.hot", "wrong").is_none());

        // Inserting a 9th entry evicts the least-recently-used entry (build-1),
        // keeping build-0 and staying within capacity.
        let path_8 = "/builds/build-8/src/app.hot".to_string();
        let ns_8 = crate::lang::parser::parse_hot_file("::app ns\n\nval 1\n", &path_8)
            .unwrap()
            .namespaces;
        cache.insert(path_8.clone(), "hash-8".to_string(), Arc::new(ns_8));

        assert!(cache.entries.len() <= 8, "len={}", cache.entries.len());
        assert!(
            cache.get("/builds/build-0/src/app.hot", "hash-0").is_some(),
            "recently touched entry should be retained"
        );
        assert!(
            cache.get("/builds/build-1/src/app.hot", "hash-1").is_none(),
            "oldest untouched entry should be evicted"
        );
        assert!(cache.get(&path_8, "hash-8").is_some());
    }
}
