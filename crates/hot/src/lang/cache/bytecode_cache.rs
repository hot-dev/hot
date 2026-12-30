// Bytecode cache system for Hot.
//
// This module provides bytecode caching for production worker loads.
// Cache is generated on first worker run and reused for subsequent executions.

use crate::hasher::{CacheKeyBuilder, CacheType, HotHasher};
use crate::lang::ast::SharedProgram;
use crate::lang::bytecode::BytecodeProgram;
use crate::lang::compiler::artifact_extraction::declared_run_timeouts;
use crate::lang::compiler::core_registry::{
    CoreVariableRegistry, RuntimeCoreVariable, runtime_core_variables, runtime_registry,
};
use crate::lang::hot::internal_mcp::{SharedToolSpecs, encode_registry};
use crate::lang::runtime::native_core::NativeCoreShadows;
use crate::lang::runtime::static_init::StaticInitPlan;
use ahash::{AHashMap, AHashSet};
use parking_lot::Mutex;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Metadata stored with cached bytecode for validation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheMetadata {
    /// Project name
    pub project_name: String,
    /// Hot engine version
    pub hot_version: String,
    /// Git SHA of the Hot runtime build
    #[serde(default)]
    pub git_sha: String,
    /// Cache format version
    pub cache_format_version: u32,
    /// Unix timestamp when cache was created
    pub created_at: i64,
    /// File hashes for validation
    pub file_hashes: Vec<FileHash>,
    /// Cache key used to identify this cache
    pub cache_key: String,
}

/// Validate bytecode payload metadata against this runtime and the full key
/// requested by the caller. Shared by normal cache files and hot-std images.
pub(crate) fn validate_cache_metadata(
    metadata: &CacheMetadata,
    expected_cache_key: &str,
) -> Result<(), String> {
    if metadata.cache_key != expected_cache_key {
        return Err(format!(
            "Cache key mismatch: cache={}, requested={}",
            metadata.cache_key, expected_cache_key
        ));
    }

    if metadata.hot_version != crate::build_info::VERSION {
        return Err(format!(
            "Cache version mismatch: cache={}, current={}",
            metadata.hot_version,
            crate::build_info::VERSION
        ));
    }

    // Keep accepting legacy metadata without a SHA. The full key still
    // includes the build fingerprint and is mandatory above.
    if !metadata.git_sha.is_empty() && metadata.git_sha != crate::build_info::GIT_SHA {
        return Err(format!(
            "Cache git SHA mismatch: cache={}, current={}",
            &metadata.git_sha[..7.min(metadata.git_sha.len())],
            &crate::build_info::GIT_SHA[..7.min(crate::build_info::GIT_SHA.len())]
        ));
    }

    if metadata.cache_format_version != CacheType::Bytecode.format_version() {
        return Err(format!(
            "Cache format version mismatch: cache={}, current={}",
            metadata.cache_format_version,
            CacheType::Bytecode.format_version()
        ));
    }

    Ok(())
}

/// Hash information for a source file
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileHash {
    /// Relative path to file
    pub path: String,
    /// Blake3 hash of file contents
    pub hash: String,
}

/// Complete cached bytecode with metadata and compilation artifacts.
///
/// Every heavy artifact is stored once behind an `Arc` so VM creation and
/// request execution share them via `Arc::clone` instead of deep-cloning.
#[derive(Debug, Clone)]
pub struct CachedBytecode {
    /// Compiled bytecode program, shared across VMs without cloning.
    pub program: Arc<BytecodeProgram>,
    /// Metadata for validation
    pub metadata: CacheMetadata,
    /// Function name to ID mapping (for observability and VM creation)
    pub function_mapping: Arc<indexmap::IndexMap<String, u32>>,
    /// Core functions registry (for observability and VM creation)
    pub core_functions: Arc<indexmap::IndexMap<String, u32>>,
    /// Type implementations mapping (for type dispatch and VM creation)
    pub type_implementations: Arc<indexmap::IndexMap<(String, String), String>>,
    /// The syntax tree, shared with `hot_ast.program`. From disk it stays
    /// encoded until something reads it: running a function must not.
    pub ast_program: SharedProgram,
    /// The same tree as a VM takes it.
    pub hot_ast: Arc<crate::lang::ast::HotAst>,
    /// Tool/MCP schemas captured at compile time, keyed by FQ function
    /// name. Installed into the thread-local tool-schema registry whenever
    /// this cached bytecode is loaded for execution. Persisted with
    /// the cache so packaged builds and cross-process live-build cache hits
    /// both restore the registry without recompilation.
    pub tool_specs: SharedToolSpecs,
    /// Skill metadata captured at compile time from `meta {skill: ...}`
    /// annotations. Installed into the thread-local skill-spec registry
    /// whenever this cached bytecode is loaded for execution.
    pub skill_specs: Arc<crate::lang::hot::internal_skill::SkillSpecRegistry>,
    /// The core names a VM looks up, without their definitions: a compiler
    /// needs `extract_core_variables_from_ast`.
    pub runtime_core_variables: Arc<CoreVariableRegistry>,
    /// What `runtime_core_variables` is built from.
    core_variables: Arc<Vec<RuntimeCoreVariable>>,
    /// The functions with a `timeout` meta, by `::ns/name`.
    run_timeouts: Arc<RunTimeouts>,
    /// Context default values extracted once from the cached AST call graph.
    pub runtime_ctx_defaults: Arc<AHashMap<String, crate::val::Val>>,
    /// Secret context keys extracted once from the cached AST call graph.
    pub runtime_secret_keys: Arc<AHashSet<String>>,
    /// Lazily derived static initialization snapshot for fast cached VM startup.
    /// Shared across clones via `Arc<OnceLock<_>>`; not persisted on disk.
    static_init_plan: Arc<OnceLock<StaticInitPlan>>,
    /// Lazily derived sorted index order over `function_mapping` for O(log N)
    /// runtime overload lookup without re-sorting every key on each VM.
    sorted_function_key_indices: Arc<OnceLock<Arc<Vec<usize>>>>,
    /// Lazily derived native-core shadow table shared across all VMs running
    /// this build.
    native_core_shadows: Arc<OnceLock<Arc<NativeCoreShadows>>>,
}

pub struct CachedBytecodeArtifacts {
    pub program: BytecodeProgram,
    pub function_mapping: indexmap::IndexMap<String, u32>,
    pub core_functions: indexmap::IndexMap<String, u32>,
    pub type_implementations: indexmap::IndexMap<(String, String), String>,
    pub hot_ast: crate::lang::ast::HotAst,
    pub tool_specs: SharedToolSpecs,
    pub skill_specs: crate::lang::hot::internal_skill::SkillSpecRegistry,
}

/// A function's `timeout` in seconds, or why its meta is not one.
type RunTimeouts = AHashMap<String, Result<u64, String>>;

/// What a run needs to know from the syntax tree, read from it once so that
/// a loaded entry can leave the tree encoded.
struct FromAst {
    ctx_defaults: AHashMap<String, crate::val::Val>,
    secret_keys: AHashSet<String>,
    core_variables: Vec<RuntimeCoreVariable>,
    run_timeouts: RunTimeouts,
}

impl FromAst {
    fn read(program: &crate::lang::ast::Program) -> Self {
        let ctx_requirements =
            crate::lang::compiler::ctx_checker::extract_ctx_requirements_via_call_graph(program);
        Self {
            ctx_defaults: ctx_requirements.all_defaults(),
            secret_keys: ctx_requirements.all_secret_keys(),
            core_variables: runtime_core_variables(program),
            run_timeouts: declared_run_timeouts(program),
        }
    }
}

impl CachedBytecode {
    /// Build cached bytecode plus runtime-ready shared artifacts, deriving
    /// ctx defaults and secret keys from the AST call graph.
    pub fn new(metadata: CacheMetadata, artifacts: CachedBytecodeArtifacts) -> Self {
        let from_ast = FromAst::read(&artifacts.hot_ast.program);
        Self::with_derived(metadata, artifacts, from_ast)
    }

    /// Like [`Self::new`] but with what it reads from the AST supplied (from
    /// the cache payload), so that a load neither decodes nor walks it.
    fn with_derived(
        metadata: CacheMetadata,
        artifacts: CachedBytecodeArtifacts,
        from_ast: FromAst,
    ) -> Self {
        let FromAst {
            ctx_defaults,
            secret_keys,
            core_variables,
            run_timeouts,
        } = from_ast;
        let CachedBytecodeArtifacts {
            program,
            function_mapping,
            core_functions,
            type_implementations,
            hot_ast,
            tool_specs,
            skill_specs,
        } = artifacts;

        let ast_program = hot_ast.program.clone();
        let runtime_core_variables = Arc::new(runtime_registry(&core_variables));
        let runtime_ctx_defaults = Arc::new(ctx_defaults);
        let runtime_secret_keys = Arc::new(secret_keys);

        Self {
            program: Arc::new(program),
            metadata,
            function_mapping: Arc::new(function_mapping),
            core_functions: Arc::new(core_functions),
            type_implementations: Arc::new(type_implementations),
            ast_program,
            hot_ast: Arc::new(hot_ast),
            tool_specs,
            skill_specs: Arc::new(skill_specs),
            runtime_core_variables,
            core_variables: Arc::new(core_variables),
            run_timeouts: Arc::new(run_timeouts),
            runtime_ctx_defaults,
            runtime_secret_keys,
            static_init_plan: Arc::new(OnceLock::new()),
            sorted_function_key_indices: Arc::new(OnceLock::new()),
            native_core_shadows: Arc::new(OnceLock::new()),
        }
    }

    /// The `timeout` that `function` (`::ns/name`) asks for in its meta, in
    /// seconds, or why the value is not one.
    pub fn run_timeout(&self, function: &str) -> Option<&Result<u64, String>> {
        let (ns, name) = function.rsplit_once('/')?;
        let ns = crate::lang::ast::NsPath::from_string(ns);
        self.run_timeouts.get(&format!("{ns}/{name}"))
    }

    /// Precomputed static initialization plan for `self.program.entry_point`.
    /// Computed once on first cached run and shared across subsequent runs.
    pub fn static_init_plan(&self) -> &StaticInitPlan {
        self.static_init_plan
            .get_or_init(|| StaticInitPlan::build(&self.program))
    }

    /// Pre-sorted indices into `self.function_mapping` for binary-searched
    /// overload discovery. Computed once per build and shared across VMs.
    pub fn sorted_function_key_indices(&self) -> Arc<Vec<usize>> {
        Arc::clone(self.sorted_function_key_indices.get_or_init(|| {
            let mapping = &self.function_mapping;
            let mut order: Vec<usize> = (0..mapping.len()).collect();
            order.sort_unstable_by(|&a, &b| {
                let key = |i| mapping.get_index(i).map(|(key, _)| key.as_str());
                key(a).cmp(&key(b))
            });
            Arc::new(order)
        }))
    }

    /// Precomputed [`NativeCoreShadows`] table for `self.program` and
    /// `self.core_functions`. Computed once per build and shared across VMs.
    pub fn native_core_shadows(&self) -> Arc<NativeCoreShadows> {
        Arc::clone(
            self.native_core_shadows.get_or_init(|| {
                Arc::new(NativeCoreShadows::new(&self.program, &self.core_functions))
            }),
        )
    }
}

/// On-disk cache payload (postcard inside zstd).
///
/// Sections that carry their own encoding stay as byte blobs
/// (`ast_cache`-encoded namespaces), everything else is typed and encoded
/// directly by the payload's own postcard pass. Same wire-format rules as
/// the AST cache apply (see the module docs in ast_cache.rs): no variant
/// reordering, no field changes without bumping
/// `CacheType::Bytecode.format_version()`.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Serialize, Deserialize)]
struct CacheFilePayload {
    metadata: CacheMetadata,
    /// BytecodeProgram via `BytecodeProgram::serialize` (postcard)
    program_data: Vec<u8>,
    /// The syntax tree via `ast_cache::encode_program`
    ast_program: Vec<u8>,
    function_mapping: Vec<(String, u32)>,
    core_functions: Vec<(String, u32)>,
    type_implementations: Vec<((String, String), String)>,
    /// The tool registry via `internal_mcp::encode_registry`
    tool_specs: Vec<u8>,
    skill_specs: crate::lang::hot::internal_skill::SkillSpecRegistry,
    /// Ctx default values resolved from the call graph at save time, so a
    /// load skips rebuilding the call graph (~5ms for hot-std).
    #[serde(with = "crate::lang::cache::ast_cache::tagged_val_map_serde")]
    ctx_defaults: AHashMap<String, crate::val::Val>,
    /// Secret ctx keys resolved at save time (sorted for deterministic bytes).
    secret_keys: Vec<String>,
    core_variables: Vec<RuntimeCoreVariable>,
    /// Sorted for deterministic bytes.
    run_timeouts: Vec<(String, Result<u64, String>)>,
}

/// Borrowed encoding view of [`CacheFilePayload`] so saving an already-built
/// [`CachedBytecode`] avoids cloning metadata, registries, and ctx defaults.
///
/// MUST stay field-for-field in sync with [`CacheFilePayload`] and
/// [`CacheFilePayloadRef`].
#[derive(Serialize)]
struct CacheFilePayloadEncode<'a> {
    metadata: &'a CacheMetadata,
    program_data: &'a [u8],
    ast_program: &'a [u8],
    function_mapping: Vec<(&'a str, u32)>,
    core_functions: Vec<(&'a str, u32)>,
    type_implementations: Vec<((&'a str, &'a str), &'a str)>,
    tool_specs: &'a [u8],
    skill_specs: &'a crate::lang::hot::internal_skill::SkillSpecRegistry,
    #[serde(serialize_with = "crate::lang::cache::ast_cache::tagged_val_map_serde::serialize_ref")]
    ctx_defaults: &'a AHashMap<String, crate::val::Val>,
    secret_keys: Vec<&'a str>,
    core_variables: &'a [RuntimeCoreVariable],
    run_timeouts: Vec<(&'a str, &'a Result<u64, String>)>,
}

/// Decode a decompressed cache payload into a runtime-ready
/// [`CachedBytecode`]. Performs no metadata validation — callers decide
/// what "valid" means for their context.
pub(crate) fn decode_cache_payload(decompressed: &[u8]) -> Result<Arc<CachedBytecode>, String> {
    // Borrowed view: the byte sections alias `decompressed` directly instead
    // of being copied out (postcard encodes Vec<u8> and &[u8] identically on
    // the wire). The syntax tree and the tool registry are kept encoded:
    // decoding them takes longer than everything else here, and running a
    // function seldom reads either.
    let payload: CacheFilePayloadRef = postcard::from_bytes(decompressed)
        .map_err(|e| format!("Failed to decode cache payload: {}", e))?;

    let CacheFilePayloadRef {
        metadata,
        program_data,
        ast_program,
        function_mapping,
        core_functions,
        type_implementations,
        tool_specs,
        skill_specs,
        ctx_defaults,
        secret_keys,
        core_variables,
        run_timeouts,
    } = payload;

    let program = BytecodeProgram::deserialize(program_data)?;
    let hot_ast =
        crate::lang::ast::HotAst::from_shared(SharedProgram::encoded(ast_program.to_vec()));

    let function_mapping: indexmap::IndexMap<String, u32> = function_mapping.into_iter().collect();
    let core_functions: indexmap::IndexMap<String, u32> = core_functions.into_iter().collect();
    let type_implementations: indexmap::IndexMap<(String, String), String> =
        type_implementations.into_iter().collect();

    tracing::debug!(
        "✓ Cache loaded from disk (project: {}, created: {}, {} functions, {} core)",
        metadata.project_name,
        metadata.created_at,
        function_mapping.len(),
        core_functions.len()
    );

    let cached_bytecode = Arc::new(CachedBytecode::with_derived(
        metadata,
        CachedBytecodeArtifacts {
            program,
            function_mapping,
            core_functions,
            type_implementations,
            hot_ast,
            tool_specs: SharedToolSpecs::encoded(tool_specs.to_vec()),
            skill_specs,
        },
        FromAst {
            ctx_defaults,
            secret_keys: secret_keys.into_iter().collect(),
            core_variables,
            run_timeouts: run_timeouts.into_iter().collect(),
        },
    ));

    Ok(cached_bytecode)
}

/// Decode what [`encode_cached_bytecode`] wrote for `key`.
pub(crate) fn decode_saved_program(
    compressed: &[u8],
    key: &str,
) -> Result<Arc<CachedBytecode>, String> {
    let payload =
        zstd::decode_all(compressed).map_err(|e| format!("Failed to decompress cache: {}", e))?;
    let cached = decode_cache_payload(&payload)?;
    validate_cache_metadata(&cached.metadata, key)?;
    Ok(cached)
}

/// Encode an already-built [`CachedBytecode`] into the compressed on-disk
/// payload without cloning its program, AST, or spec registries.
pub(crate) fn encode_cached_bytecode(cached_bytecode: &CachedBytecode) -> Result<Vec<u8>, String> {
    let mut secret_keys: Vec<&str> = cached_bytecode
        .runtime_secret_keys
        .iter()
        .map(String::as_str)
        .collect();
    secret_keys.sort_unstable();

    let mut run_timeouts: Vec<_> = cached_bytecode
        .run_timeouts
        .iter()
        .map(|(function, timeout)| (function.as_str(), timeout))
        .collect();
    run_timeouts.sort_unstable();

    let program_data = BytecodeProgram::serialize(&cached_bytecode.program)?;
    let ast_program = crate::lang::cache::ast_cache::encode_program(&cached_bytecode.ast_program)?;
    let tool_specs = encode_registry(&cached_bytecode.tool_specs)?;

    let payload = CacheFilePayloadEncode {
        metadata: &cached_bytecode.metadata,
        program_data: &program_data,
        ast_program: &ast_program,
        function_mapping: cached_bytecode
            .function_mapping
            .iter()
            .map(|(k, v)| (k.as_str(), *v))
            .collect(),
        core_functions: cached_bytecode
            .core_functions
            .iter()
            .map(|(k, v)| (k.as_str(), *v))
            .collect(),
        type_implementations: cached_bytecode
            .type_implementations
            .iter()
            .map(|((k1, k2), v)| ((k1.as_str(), k2.as_str()), v.as_str()))
            .collect(),
        tool_specs: &tool_specs,
        skill_specs: &cached_bytecode.skill_specs,
        ctx_defaults: &cached_bytecode.runtime_ctx_defaults,
        secret_keys,
        core_variables: &cached_bytecode.core_variables,
        run_timeouts,
    };

    let encoded = postcard::to_allocvec(&payload)
        .map_err(|e| format!("Failed to encode cache payload: {}", e))?;

    compress_payload(&encoded).map_err(|e| format!("Failed to compress cache: {}", e))
}

/// Compress with zstd (level 1: the payload is already compact binary, favor
/// speed). The checksum makes a load notice damage to the whole entry, the
/// parts that it leaves encoded included.
pub(crate) fn compress_payload(encoded: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), 1)?;
    encoder.include_checksum(true)?;
    std::io::Write::write_all(&mut encoder, encoded)?;
    encoder.finish()
}

/// Encode compilation artifacts into the compressed on-disk payload plus the
/// runtime-ready [`CachedBytecode`]. Used by cache round-trip tests.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_cache_payload(
    metadata: CacheMetadata,
    program: &BytecodeProgram,
    function_mapping: &indexmap::IndexMap<String, u32>,
    core_functions: &indexmap::IndexMap<String, u32>,
    type_implementations: &indexmap::IndexMap<(String, String), String>,
    ast_program: &crate::lang::ast::Program,
    tool_specs: &crate::lang::hot::internal_mcp::ToolSchemaRegistry,
    skill_specs: &crate::lang::hot::internal_skill::SkillSpecRegistry,
) -> Result<(Vec<u8>, Arc<CachedBytecode>), String> {
    let shared_hot_ast = crate::lang::ast::HotAst::from_program(ast_program.clone());
    let cached_bytecode = Arc::new(CachedBytecode::new(
        metadata,
        CachedBytecodeArtifacts {
            program: program.clone(),
            function_mapping: function_mapping.clone(),
            core_functions: core_functions.clone(),
            type_implementations: type_implementations.clone(),
            hot_ast: shared_hot_ast,
            tool_specs: tool_specs.clone().into(),
            skill_specs: skill_specs.clone(),
        },
    ));
    let compressed = encode_cached_bytecode(&cached_bytecode)?;
    Ok((compressed, cached_bytecode))
}

/// Borrowed view of [`CacheFilePayload`] for zero-copy decoding.
///
/// MUST stay field-for-field in sync with [`CacheFilePayload`]: postcard
/// encodes `Vec<u8>` and `&[u8]` identically, so this deserializes the same
/// wire format without copying the (multi-megabyte) byte sections.
#[derive(Deserialize)]
struct CacheFilePayloadRef<'a> {
    metadata: CacheMetadata,
    #[serde(borrow)]
    program_data: &'a [u8],
    #[serde(borrow)]
    ast_program: &'a [u8],
    function_mapping: Vec<(String, u32)>,
    core_functions: Vec<(String, u32)>,
    type_implementations: Vec<((String, String), String)>,
    #[serde(borrow)]
    tool_specs: &'a [u8],
    skill_specs: crate::lang::hot::internal_skill::SkillSpecRegistry,
    #[serde(with = "crate::lang::cache::ast_cache::tagged_val_map_serde")]
    ctx_defaults: AHashMap<String, crate::val::Val>,
    secret_keys: Vec<String>,
    core_variables: Vec<RuntimeCoreVariable>,
    run_timeouts: Vec<(String, Result<u64, String>)>,
}

/// In-memory cache entry with access tracking for LRU
/// Uses Arc to avoid cloning the entire bytecode structure on each access
struct MemoryCacheEntry {
    bytecode: Arc<CachedBytecode>,
    last_accessed: std::time::Instant,
}

/// Manifest content keys are supplied by deployed bundles. They are not an
/// authorization boundary: different builds can claim the same content key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ScopedCacheKey {
    directory: PathBuf,
    content_key: String,
}

/// Type alias for the global memory cache
type MemoryCache = Arc<Mutex<AHashMap<ScopedCacheKey, MemoryCacheEntry>>>;

/// Type alias for compilation locks
type CompilationLocks = Arc<Mutex<AHashMap<ScopedCacheKey, Arc<Mutex<()>>>>>;

/// Global in-memory bytecode cache shared across all BytecodeCache instances.
/// Entries are shared only by instances using the same cache directory. Each
/// extracted build has its own directory, so another tenant's manifest cannot
/// replace the bytecode executed with this build's runtime context.
static GLOBAL_MEMORY_CACHE: std::sync::LazyLock<MemoryCache> =
    std::sync::LazyLock::new(|| Arc::new(Mutex::new(AHashMap::new())));

/// Global compilation locks shared across all BytecodeCache instances.
static GLOBAL_COMPILATION_LOCKS: std::sync::LazyLock<CompilationLocks> =
    std::sync::LazyLock::new(|| Arc::new(Mutex::new(AHashMap::new())));

/// Maximum number of builds to keep in the global memory cache
const MAX_GLOBAL_MEMORY_ENTRIES: usize = 20;

/// Bytecode cache manager with in-memory LRU cache
/// Supports cross-process synchronization via file locking
pub struct BytecodeCache {
    /// Cache directory (project-local or system cache, see cache_paths module)
    cache_dir: PathBuf,
}

impl BytecodeCache {
    /// Create a new cache manager with the specified directory.
    /// Resolve directory identity once so relative paths do not change meaning
    /// if the process working directory changes. Resolve the nearest existing
    /// ancestor as well, so a not-yet-created cache under a symlink has the same
    /// identity as a later instance opened after directory creation.
    pub fn new(cache_dir: PathBuf) -> Self {
        let absolute = std::path::absolute(&cache_dir).unwrap_or(cache_dir);
        let cache_dir = absolute
            .ancestors()
            .find_map(|ancestor| {
                ancestor.canonicalize().ok().map(|resolved| {
                    resolved.join(absolute.strip_prefix(ancestor).expect("ancestor prefix"))
                })
            })
            .unwrap_or(absolute);
        Self { cache_dir }
    }

    fn memory_key(&self, cache_key: &str) -> ScopedCacheKey {
        ScopedCacheKey {
            directory: self.cache_dir.clone(),
            content_key: cache_key.to_string(),
        }
    }

    /// Get or create an in-process compilation lock for a cache key.
    /// This prevents multiple threads from compiling the same project simultaneously.
    pub fn get_compilation_lock(&self, cache_key: &str) -> Arc<Mutex<()>> {
        let mut locks = GLOBAL_COMPILATION_LOCKS.lock();
        locks
            .entry(self.memory_key(cache_key))
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Acquire a cross-process file lock for cache operations.
    /// Returns the lock file handle (releases lock when dropped).
    pub fn acquire_file_lock(
        &self,
        cache_key: &str,
    ) -> Result<fd_lock::RwLock<std::fs::File>, std::io::Error> {
        if cache_key.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cache_key must not be empty",
            ));
        }
        // Ensure cache directory exists
        std::fs::create_dir_all(&self.cache_dir)?;

        let prefix = &cache_key[..cache_key.len().min(12)];
        let lock_path = self.cache_dir.join(format!("{}.lock", prefix));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;

        Ok(fd_lock::RwLock::new(file))
    }

    /// Create cache manager with default directory.
    ///
    /// Uses smart resolution via `cache_paths::get_bytecode_cache_dir()`:
    /// - `$HOT_HOME/cache` if HOT_HOME is set
    /// - `./.hot/cache` if `hot.hot` config exists (project-local)
    /// - Platform-specific system cache otherwise (e.g., `~/.cache/hot/cache`)
    pub fn default_location() -> Self {
        Self::new(super::paths::get_bytecode_cache_dir())
    }

    /// Create cache manager with custom memory limit.
    /// Note: Memory limit is now global (MAX_GLOBAL_MEMORY_ENTRIES) and this
    /// parameter is ignored. Use this constructor for API compatibility.
    #[allow(unused_variables)]
    pub fn with_memory_limit(cache_dir: PathBuf, max_entries: usize) -> Self {
        Self::new(cache_dir)
    }

    /// Get the cache directory path
    pub fn cache_dir(&self) -> &std::path::Path {
        &self.cache_dir
    }

    /// Ensure cache directory exists
    fn ensure_cache_dir(&self) -> Result<(), String> {
        if !self.cache_dir.exists() {
            std::fs::create_dir_all(&self.cache_dir)
                .map_err(|e| format!("Failed to create cache directory: {}", e))?;
        }
        Ok(())
    }

    /// Calculate cache key from project information
    /// Uses unified CacheKeyBuilder which includes Hot version and format version
    pub fn calculate_cache_key(
        project_name: &str,
        file_hashes: &[FileHash],
    ) -> Result<String, String> {
        // Convert FileHash to (String, String) for the builder
        let hashes: Vec<(String, String)> = file_hashes
            .iter()
            .map(|fh| (fh.path.clone(), fh.hash.clone()))
            .collect();

        Ok(CacheKeyBuilder::new(CacheType::Bytecode)
            .with_prefix(project_name)
            .with_file_hashes(&hashes)
            .finalize())
    }

    /// Identity of the *program* an entry belongs to, independent of its
    /// content key.
    ///
    /// Without this, entries are bare content hashes and there is no way to
    /// tell which of them supersede one another — so every recompile strands a
    /// multi-megabyte file until the age sweep runs. Scoping on the project
    /// plus its set of source paths keeps distinct programs apart (notably
    /// `check` and `test`, which compile different path sets of the same
    /// project) while letting successive edits of one program collapse.
    ///
    /// Changing the file *set* (adding, removing, or renaming a source)
    /// changes the scope and leaves the previous entry for the age sweep;
    /// editing file *contents* does not.
    fn scope_id(project_name: &str, file_hashes: &[FileHash]) -> String {
        let mut paths: Vec<&str> = file_hashes.iter().map(|fh| fh.path.as_str()).collect();
        paths.sort_unstable();
        let mut hasher = HotHasher::new();
        // The full project name is part of the identity, not just the
        // truncated display prefix below — two projects whose names share a
        // 40-char prefix must not collapse into one scope.
        hasher.update(project_name.as_bytes());
        hasher.update(&[0]);
        for path in paths {
            hasher.update(path.as_bytes());
            hasher.update(&[0]);
        }
        let digest = hasher.finalize();
        // The name is only a human-readable hint; the digest carries identity.
        // Bound it so a long project name cannot push a filename past a
        // filesystem limit.
        let safe_project: String = project_name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .take(40)
            .collect();
        format!("{}-{}", safe_project, &digest[..32])
    }

    /// Cross-process lock guarding generation replacement for one scope.
    fn acquire_scope_lock(
        &self,
        scope: &str,
    ) -> Result<fd_lock::RwLock<std::fs::File>, std::io::Error> {
        std::fs::create_dir_all(&self.cache_dir)?;
        let path = self.cache_dir.join(format!("{}.lock", scope));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        Ok(fd_lock::RwLock::new(file))
    }

    /// Marker naming the live generation for a program scope.
    ///
    /// Generation pruning must know which entry a save supersedes, but readers
    /// only carry a content key. Putting the scope in the entry filename would
    /// force a directory scan on every lookup — and `exists` runs on the
    /// worker's per-request routing path. A sidecar keeps both O(1): lookups
    /// address the key directly, saves read one small file.
    fn scope_marker_path(&self, scope: &str) -> PathBuf {
        self.cache_dir.join(format!("{}.current", scope))
    }

    /// Get cache file path for a given cache key.
    fn cache_file_path(&self, cache_key: &str) -> PathBuf {
        self.cache_dir
            .join(format!("{}.{}", cache_key, CacheType::Bytecode.extension()))
    }

    /// Check if cache exists and is valid
    pub fn exists(&self, cache_key: &str) -> bool {
        let cache_path = self.cache_file_path(cache_key);
        cache_path.exists()
    }

    /// Load cached bytecode from the in-memory LRU cache only (never touches disk).
    /// Safe to call on async runtime threads without risking blocking I/O.
    pub fn load_from_memory(&self, cache_key: &str) -> Option<Arc<CachedBytecode>> {
        let memory_key = self.memory_key(cache_key);
        let mut cache = GLOBAL_MEMORY_CACHE.lock();
        if let Some(entry) = cache.get_mut(&memory_key) {
            if validate_cache_metadata(&entry.bytecode.metadata, cache_key).is_ok() {
                entry.last_accessed = std::time::Instant::now();
                tracing::debug!(
                    "✓ Cache loaded from MEMORY (project: {}, {} functions, {} core)",
                    entry.bytecode.metadata.project_name,
                    entry.bytecode.function_mapping.len(),
                    entry.bytecode.core_functions.len()
                );
                return Some(Arc::clone(&entry.bytecode));
            }
            cache.remove(&memory_key);
        }
        None
    }

    /// Load cached bytecode without blocking a Tokio async worker on disk I/O
    /// or zstd decompression. Fast-paths in-memory hits synchronously and
    /// offloads disk reads/decompression to `spawn_blocking`.
    pub async fn try_load_async(
        self: &Arc<Self>,
        cache_key: &str,
    ) -> Result<Option<Arc<CachedBytecode>>, String> {
        if let Some(cached) = self.load_from_memory(cache_key) {
            return Ok(Some(cached));
        }
        let cache = Arc::clone(self);
        let key = cache_key.to_string();
        tokio::task::spawn_blocking(move || cache.try_load(&key))
            .await
            .map_err(|e| format!("Bytecode cache load task failed: {e}"))?
    }

    pub fn try_load(&self, cache_key: &str) -> Result<Option<Arc<CachedBytecode>>, String> {
        // Check global in-memory cache first
        if let Some(cached) = self.load_from_memory(cache_key) {
            return Ok(Some(cached));
        }

        // Not in memory, load from disk
        tracing::debug!(
            "Cache miss in MEMORY, loading from disk for key: {}",
            &cache_key[..12.min(cache_key.len())]
        );
        let cache_path = self.cache_file_path(cache_key);

        // Read directly instead of probing `exists()` first: a missing entry
        // surfaces as `ErrorKind::NotFound` in one syscall, while transient
        // read failures (permissions, descriptor pressure, network filesystem)
        // propagate without deleting or touching the entry.
        let compressed_data = match std::fs::read(&cache_path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("Failed to read cache file: {}", e)),
        };

        tracing::debug!("Loading bytecode cache from: {}", cache_path.display());

        let cached_bytecode = match decode_saved_program(&compressed_data, cache_key) {
            Ok(cached) => cached,
            Err(error) => {
                crate::lang::cache::remove_invalid_cache_entry(&cache_path);
                return Err(error);
            }
        };

        crate::lang::cache::touch_cache_entry(&cache_path);
        // Store in memory cache for next time
        self.store_in_memory(cache_key, Arc::clone(&cached_bytecode));

        Ok(Some(cached_bytecode))
    }

    /// Load cached bytecode (checks global memory first, then disk)
    /// Returns Arc<CachedBytecode> to avoid expensive clones on each access
    pub fn load(&self, cache_key: &str) -> Result<Arc<CachedBytecode>, String> {
        match self.try_load(cache_key)? {
            Some(cached) => Ok(cached),
            None => Err(format!(
                "Cache file not found: {}",
                self.cache_file_path(cache_key).display()
            )),
        }
    }

    /// Persist an already-constructed [`CachedBytecode`] to disk and store it
    /// in the global in-memory cache, returning the shared `Arc`.
    pub fn save_cached(
        &self,
        cache_key: &str,
        cached_bytecode: Arc<CachedBytecode>,
    ) -> Result<Arc<CachedBytecode>, String> {
        self.ensure_cache_dir()?;
        validate_cache_metadata(&cached_bytecode.metadata, cache_key)?;

        // Deployed bundle builds are keyed by immutable build UUIDs and may
        // share a project name across orgs, environments, or rolling deploys
        // without per-file hashes. Skipping program-scope generation collapse
        // for UUID keys prevents same-named projects on a shared worker from
        // evicting each other's warm bytecode; bundle entries are reclaimed by
        // `forget_evicted_bundle` and the age-based sweep instead.
        let scope = (!super::is_uuid(cache_key)).then(|| {
            Self::scope_id(
                &cached_bytecode.metadata.project_name,
                &cached_bytecode.metadata.file_hashes,
            )
        });
        let cache_path = self.cache_file_path(cache_key);

        // Serialize generation replacement for this scope. Unsynchronized, two
        // processes saving different generations would each delete the other's
        // freshly written entry. Best effort: if the lock is unavailable, skip
        // pruning rather than prune unsynchronized.
        let mut scope_lock = scope
            .as_deref()
            .and_then(|s| self.acquire_scope_lock(s).ok());
        let scope_guard = scope_lock.as_mut().and_then(|lock| lock.write().ok());

        tracing::debug!("Saving bytecode cache to: {}", cache_path.display());

        let compressed = encode_cached_bytecode(&cached_bytecode)?;
        let compressed_size = compressed.len();

        // Write to disk using atomic write pattern (write to .tmp, then rename).
        // Use a per-writer-unique temp path (PID + thread id + nanos) to
        // avoid concurrent writers racing on the same `.bytecode.tmp`
        // path — that race manifests as
        // `Failed to rename cache file: No such file or directory` when
        // one writer's rename consumes the temp file before the other
        // writer's rename runs.
        let unique_suffix = format!(
            "{}.{}.{}",
            std::process::id(),
            // Thread id is opaque so use a hash; format!("{:?}", ...) is
            // stable enough for uniqueness within a single process.
            {
                use std::collections::hash_map::DefaultHasher;
                use std::hash::{Hash, Hasher};
                let mut h = DefaultHasher::new();
                format!("{:?}", std::thread::current().id()).hash(&mut h);
                h.finish()
            },
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let temp_path = cache_path.with_extension(format!("bytecode.tmp.{}", unique_suffix));
        std::fs::write(&temp_path, &compressed)
            .map_err(|e| format!("Failed to write temp cache file: {}", e))?;

        // Atomic rename (on Unix, rename is atomic; on Windows, it's best-effort).
        // Rename overwrites the destination; concurrent writers will each
        // overwrite the final cache file, which is fine since they're
        // writing the same content (deterministic compilation).
        if let Err(e) = std::fs::rename(&temp_path, &cache_path) {
            // Best-effort cleanup of our temp file on failure
            let _ = std::fs::remove_file(&temp_path);
            return Err(format!("Failed to rename cache file: {}", e));
        }

        // Collapse this program to a single live generation. Bytecode entries
        // are multi-megabyte, so relying on the age sweep alone let one
        // project accumulate tens of entries between prunes.
        // Replace only the entry this scope itself published — never a
        // neighbouring program's warm cache.
        if let (Some(scope), Some(_)) = (scope.as_deref(), scope_guard.as_ref()) {
            let marker = self.scope_marker_path(scope);
            if let Ok(previous) = std::fs::read_to_string(&marker) {
                let previous = previous.trim();
                // Never build a deletion path from unvalidated file contents:
                // a corrupt marker holding `../../x` would otherwise name an
                // arbitrary victim. Only a well-formed cache key qualifies.
                if previous != cache_key && super::is_cache_key(previous) {
                    super::remove_invalid_cache_entry(&self.cache_file_path(previous));
                    GLOBAL_MEMORY_CACHE
                        .lock()
                        .remove(&self.memory_key(previous));
                }
            }
            // Atomic replacement: a torn marker would either strand the
            // previous generation or, once validated, name nothing at all.
            let tmp = marker.with_extension(format!("current.tmp.{}", std::process::id()));
            // `std::fs::rename` replaces an existing destination on every
            // supported platform: on Windows std calls `MoveFileExW` with
            // `MOVEFILE_REPLACE_EXISTING` (library/std/src/sys/fs/windows.rs).
            // Hand-rolling that call would add a dependency and unsafe FFI
            // without changing behavior.
            if std::fs::write(&tmp, cache_key).is_ok() && std::fs::rename(&tmp, &marker).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
        drop(scope_guard);

        // Opportunistic housekeeping: entries from other programs that have
        // gone untouched long enough to be considered abandoned.
        super::prune_stale_cache_files(&self.cache_dir, &cache_path);

        tracing::debug!(
            "Cache saved successfully ({} bytes compressed)",
            compressed_size
        );

        // Also store in memory cache
        self.store_in_memory(cache_key, Arc::clone(&cached_bytecode));

        Ok(cached_bytecode)
    }

    /// Save compiled bytecode to cache with compilation artifacts, AST, and HotAst.
    /// Production callers use [`Self::save_cached`] to avoid cloning; kept for tests.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn save(
        &self,
        cache_key: &str,
        program: &BytecodeProgram,
        metadata: CacheMetadata,
        function_mapping: &indexmap::IndexMap<String, u32>,
        core_functions: &indexmap::IndexMap<String, u32>,
        type_implementations: &indexmap::IndexMap<(String, String), String>,
        ast_program: &crate::lang::ast::Program,
        tool_specs: &crate::lang::hot::internal_mcp::ToolSchemaRegistry,
        skill_specs: &crate::lang::hot::internal_skill::SkillSpecRegistry,
    ) -> Result<(), String> {
        let shared_hot_ast = crate::lang::ast::HotAst::from_program(ast_program.clone());
        let cached_bytecode = Arc::new(CachedBytecode::new(
            metadata,
            CachedBytecodeArtifacts {
                program: program.clone(),
                function_mapping: function_mapping.clone(),
                core_functions: core_functions.clone(),
                type_implementations: type_implementations.clone(),
                hot_ast: shared_hot_ast,
                tool_specs: tool_specs.clone().into(),
                skill_specs: skill_specs.clone(),
            },
        ));
        self.save_cached(cache_key, cached_bytecode)?;
        Ok(())
    }

    /// Store bytecode in memory cache with LRU eviction
    fn store_in_memory(&self, cache_key: &str, bytecode: Arc<CachedBytecode>) {
        let memory_key = self.memory_key(cache_key);
        let mut cache = GLOBAL_MEMORY_CACHE.lock();
        // If at capacity, evict the least recently used entry
        if cache.len() >= MAX_GLOBAL_MEMORY_ENTRIES
            && !cache.contains_key(&memory_key)
            && let Some((lru_key, _)) = cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_accessed)
                .map(|(k, v)| (k.clone(), v.last_accessed))
        {
            cache.remove(&lru_key);
            tracing::debug!(
                "Evicted LRU entry from global memory cache: {}",
                &lru_key.content_key[..12.min(lru_key.content_key.len())]
            );
        }

        cache.insert(
            memory_key,
            MemoryCacheEntry {
                bytecode,
                last_accessed: std::time::Instant::now(),
            },
        );
        tracing::debug!(
            "✓ Stored in GLOBAL memory cache ({}/{} entries): {}",
            cache.len(),
            MAX_GLOBAL_MEMORY_ENTRIES,
            &cache_key[..12.min(cache_key.len())]
        );
    }

    /// Clear this directory's in-memory entries without evicting other builds.
    pub fn clear_memory(&self) {
        let mut cache = GLOBAL_MEMORY_CACHE.lock();
        let before = cache.len();
        cache.retain(|key, _| key.directory != self.cache_dir);
        tracing::debug!(
            "Cleared {} entries from bytecode memory cache",
            before - cache.len()
        );
    }

    /// Get this directory's entry count and the shared process capacity.
    pub fn memory_stats(&self) -> (usize, usize) {
        let cache = GLOBAL_MEMORY_CACHE.lock();
        (
            cache
                .keys()
                .filter(|key| key.directory == self.cache_dir)
                .count(),
            MAX_GLOBAL_MEMORY_ENTRIES,
        )
    }

    /// Create file hashes for a list of file paths
    pub fn hash_files(file_paths: &[String]) -> Result<Vec<FileHash>, String> {
        let mut file_hashes = Vec::new();

        for file_path in file_paths {
            let content = std::fs::read(file_path)
                .map_err(|e| format!("Failed to read file {}: {}", file_path, e))?;

            let mut hasher = HotHasher::new();
            hasher.update(&content);
            let hash = hasher.finalize();

            file_hashes.push(FileHash {
                path: file_path.clone(),
                hash,
            });
        }

        Ok(file_hashes)
    }

    /// Validate that current files match cached file hashes
    /// Uses parallel hashing for better performance with many files
    pub fn validate_file_hashes(
        current_files: &[String],
        cached_hashes: &[FileHash],
    ) -> Result<bool, String> {
        // Early exit: Check file count first (very cheap)
        if cached_hashes.len() != current_files.len() {
            tracing::debug!(
                "Cache invalid: file count mismatch (cached: {}, current: {})",
                cached_hashes.len(),
                current_files.len()
            );
            return Ok(false);
        }

        // Create a map of cached hashes for quick lookup
        let cached_map: AHashMap<&str, &str> = cached_hashes
            .iter()
            .map(|fh| (fh.path.as_str(), fh.hash.as_str()))
            .collect();

        // Check for new files not in cache (cheap string comparison before hashing)
        for file_path in current_files {
            if !cached_map.contains_key(file_path.as_str()) {
                tracing::debug!("Cache invalid: new file not in cache: {}", file_path);
                return Ok(false);
            }
        }

        // Parallel hash validation - hash all files concurrently
        // Use par_iter for parallel processing with early termination on first mismatch
        use std::sync::atomic::{AtomicBool, Ordering};
        let cache_valid = AtomicBool::new(true);

        current_files.par_iter().for_each(|file_path| {
            // Skip if we already found a mismatch
            if !cache_valid.load(Ordering::Relaxed) {
                return;
            }

            if let Ok(content) = std::fs::read(file_path) {
                let mut hasher = HotHasher::new();
                hasher.update(&content);
                let current_hash = hasher.finalize();

                if let Some(&cached_hash) = cached_map.get(file_path.as_str())
                    && cached_hash != current_hash
                {
                    tracing::debug!("Cache invalid: file changed: {}", file_path);
                    cache_valid.store(false, Ordering::Relaxed);
                }
            } else {
                tracing::debug!("Cache invalid: failed to read file: {}", file_path);
                cache_valid.store(false, Ordering::Relaxed);
            }
        });

        Ok(cache_valid.load(Ordering::Relaxed))
    }

    /// Delete a specific cache file
    pub fn delete(&self, cache_key: &str) -> Result<(), String> {
        let cache_path = self.cache_file_path(cache_key);

        if cache_path.exists() {
            std::fs::remove_file(&cache_path)
                .map_err(|e| format!("Failed to delete cache file: {}", e))?;
            tracing::debug!("Deleted cache file: {}", cache_path.display());
        }

        GLOBAL_MEMORY_CACHE
            .lock()
            .remove(&self.memory_key(cache_key));

        Ok(())
    }

    /// Clean all cache files in the cache directory
    pub fn clean_all(&self) -> Result<usize, String> {
        // Also clear in-memory cache
        self.clear_memory_cache();

        if !self.cache_dir.exists() {
            return Ok(0);
        }

        let mut count = 0;
        let entries = std::fs::read_dir(&self.cache_dir)
            .map_err(|e| format!("Failed to read cache directory: {}", e))?;

        for entry in entries {
            let entry = entry.map_err(|e| format!("Failed to read directory entry: {}", e))?;
            let path = entry.path();

            if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("cache") {
                std::fs::remove_file(&path)
                    .map_err(|e| format!("Failed to delete {}: {}", path.display(), e))?;
                count += 1;
            }
        }

        tracing::debug!("Cleaned {} cache file(s)", count);
        Ok(count)
    }

    /// Clear this directory's in-memory cache only (useful when builds change).
    pub fn clear_memory_cache(&self) {
        self.clear_memory();
    }

    /// Invalidate cache entries for a specific project (both memory and disk)
    /// This should be called when a project's source files change
    pub fn invalidate_project(&self, project_name: &str) {
        // Clear matching entries from global memory cache
        {
            let mut cache = GLOBAL_MEMORY_CACHE.lock();
            let keys_to_remove: Vec<ScopedCacheKey> = cache
                .iter()
                .filter(|(key, entry)| {
                    key.directory == self.cache_dir
                        && entry.bytecode.metadata.project_name == project_name
                })
                .map(|(key, _)| key.clone())
                .collect();

            for key in &keys_to_remove {
                cache.remove(key);
            }

            if !keys_to_remove.is_empty() {
                tracing::debug!(
                    "Invalidated {} memory cache entries for project '{}'",
                    keys_to_remove.len(),
                    project_name
                );
            }
        }

        // Note: Disk cache entries will naturally be invalidated when file hashes change
        // because the cache key includes file hashes
    }
}

/// Helper function to create metadata for a new cache entry
pub fn create_cache_metadata(
    project_name: &str,
    file_hashes: Vec<FileHash>,
    cache_key: String,
) -> CacheMetadata {
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    CacheMetadata {
        project_name: project_name.to_string(),
        hot_version: crate::build_info::VERSION.to_string(),
        git_sha: crate::build_info::GIT_SHA.to_string(),
        cache_format_version: CacheType::Bytecode.format_version(),
        created_at,
        file_hashes,
        cache_key,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::ast::HotAst;
    use crate::lang::bytecode::{
        BytecodeProgram, Constant, FlowResultModifier, FlowType, FunctionInfo, Instruction,
        LambdaInfo, SourceLocation,
    };
    use crate::val::Val;
    use crate::val::ValIndexMap;

    #[test]
    fn test_cache_key_calculation() {
        let file_hashes = vec![
            FileHash {
                path: "test.hot".to_string(),
                hash: "abc123".to_string(),
            },
            FileHash {
                path: "test2.hot".to_string(),
                hash: "def456".to_string(),
            },
        ];

        let key1 = BytecodeCache::calculate_cache_key("test_project", &file_hashes).unwrap();
        let key2 = BytecodeCache::calculate_cache_key("test_project", &file_hashes).unwrap();

        // Same inputs should produce same key
        assert_eq!(key1, key2);

        // Different project should produce different key
        let key3 = BytecodeCache::calculate_cache_key("other_project", &file_hashes).unwrap();
        assert_ne!(key1, key3);
    }

    #[test]
    fn test_cache_metadata_creation() {
        let file_hashes = vec![FileHash {
            path: "test.hot".to_string(),
            hash: "abc123".to_string(),
        }];

        let metadata = create_cache_metadata(
            "test_project",
            file_hashes.clone(),
            "test_cache_key".to_string(),
        );

        assert_eq!(metadata.project_name, "test_project");
        assert_eq!(metadata.hot_version, crate::build_info::VERSION);
        assert_eq!(
            metadata.cache_format_version,
            CacheType::Bytecode.format_version()
        );
        assert_eq!(metadata.cache_key, "test_cache_key");
        assert!(metadata.created_at > 0);
    }

    /// Create a test bytecode program with various instruction types
    fn create_test_bytecode_program() -> BytecodeProgram {
        let mut program = BytecodeProgram::new();

        // Add constants including the new StringRef type
        program.add_constant(Constant::Val(Val::Int(42)));
        program.add_constant(Constant::Val(Val::from("hello")));
        program.add_constant(Constant::FunctionRef("::test::module/my-func".into()));
        program.add_constant(Constant::TypeRef("::test::types/MyType".into()));
        program.add_constant(Constant::StringRef("branch_name_1".into()));
        program.add_constant(Constant::StringRef("::hot::core/do".into()));

        // Add a function with instructions covering all refactored variants
        let function = FunctionInfo {
            moves: Vec::new(),
            name: "test-function".to_string(),
            namespace: "::test::module".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![0, 1],
            return_type: 2,
            lazy_params: vec![false, true],
            flow_type: None,
            instructions: vec![
                // Test LoadConst
                Instruction::LoadConst {
                    dest: 0,
                    constant: 0,
                },
                // Test LoadFunctionRef with ConstantId (refactored)
                Instruction::LoadFunctionRef {
                    dest: 1,
                    function_name: 2, // ConstantId pointing to FunctionRef
                },
                // Test CondBranchStart with ConstantId (refactored)
                Instruction::CondBranchStart {
                    branch_name: 4, // ConstantId pointing to StringRef
                    condition: 0,
                    skip_target: 5,
                },
                // Test CondBranchEnd with ConstantId (refactored)
                Instruction::CondBranchEnd {
                    branch_name: 4,
                    result: 1,
                },
                // Test RegisterLocalType with ConstantId (refactored)
                Instruction::RegisterLocalType {
                    type_name: 3,
                    constructor_function_name: 5,
                },
                // Test RegisterLocalImplementation with ConstantId (refactored)
                Instruction::RegisterLocalImplementation {
                    source_type: 3,
                    target_type: 3,
                    implementation_function_name: 5,
                },
                // Test StoreVar
                Instruction::StoreVar {
                    var_name: 1,
                    value: 0,
                },
                // Test BeginFlow with SourceLocation
                Instruction::BeginFlow {
                    flow_type: FlowType::Serial,
                    result_modifier: FlowResultModifier::One,
                    source: Some(Box::new(SourceLocation {
                        file: Some("test.hot".to_string()),
                        line: 1,
                        column: 1,
                        position: 0,
                        length: 50,
                    })),
                    origin_name: None,
                },
                Instruction::EndFlow { dest: 2 },
                Instruction::Return { value: 2 },
            ],
            register_count: 10,
            source: Some(SourceLocation {
                file: Some("test.hot".to_string()),
                line: 5,
                column: 1,
                position: 50,
                length: 100,
            }),
        };

        program.add_function(function);
        program.entry_register_count = 10;

        program
    }

    fn write_test_payload(
        cache: &BytecodeCache,
        requested_key: &str,
        embedded_key: &str,
    ) -> PathBuf {
        std::fs::create_dir_all(cache.cache_dir()).expect("create cache dir");
        let ast_program = crate::lang::ast::Program {
            namespaces: indexmap::IndexMap::new(),
            current_namespace: crate::lang::ast::NsPath::new(),
        };
        let metadata = create_cache_metadata("test", Vec::new(), embedded_key.to_string());
        let (compressed, _) = encode_cache_payload(
            metadata,
            &BytecodeProgram::new(),
            &indexmap::IndexMap::new(),
            &indexmap::IndexMap::new(),
            &indexmap::IndexMap::new(),
            &ast_program,
            &Default::default(),
            &Default::default(),
        )
        .expect("encode payload");
        let path = cache.cache_file_path(requested_key);
        std::fs::write(&path, compressed).expect("write payload");
        path
    }

    #[test]
    fn identical_manifest_keys_cannot_share_bytecode_between_build_directories() {
        let root = tempfile::tempdir().expect("tempdir");
        // Construct before the directories exist to cover first compilation.
        let a = BytecodeCache::new(root.path().join("build-a/cache"));
        let b = BytecodeCache::new(root.path().join("build-b/cache"));
        let key = "shared-manifest-key-12345";
        let lock_a = a.get_compilation_lock(key);
        let lock_b = b.get_compilation_lock(key);
        assert!(!Arc::ptr_eq(&lock_a, &lock_b));

        for (cache, marker) in [(&a, "tenant-a"), (&b, "tenant-b")] {
            std::fs::create_dir_all(cache.cache_dir()).unwrap();
            let mut program = BytecodeProgram::new();
            program.add_constant(Constant::Val(Val::from(marker)));
            let payload = CacheFilePayload {
                metadata: create_cache_metadata("same-project", Vec::new(), key.to_string()),
                program_data: program.serialize().unwrap(),
                ast_program: crate::lang::cache::ast_cache::encode_program(&HotAst::new().program)
                    .unwrap(),
                function_mapping: Vec::new(),
                core_functions: Vec::new(),
                type_implementations: Vec::new(),
                tool_specs: Default::default(),
                skill_specs: Default::default(),
                ctx_defaults: [("account.default".to_string(), Val::from(marker))]
                    .into_iter()
                    .collect(),
                secret_keys: Vec::new(),
                core_variables: Vec::new(),
                run_timeouts: Vec::new(),
            };
            let bytes = postcard::to_allocvec(&payload).unwrap();
            let compressed = zstd::encode_all(bytes.as_slice(), 1).unwrap();
            std::fs::write(cache.cache_file_path(key), compressed).unwrap();
        }

        // Alternate disk and memory hits. The second build must not receive
        // either the first build's executable constants or its context defaults.
        for (cache, expected) in [
            (&a, "tenant-a"),
            (&b, "tenant-b"),
            (&a, "tenant-a"),
            (&b, "tenant-b"),
        ] {
            let loaded = cache.load(key).unwrap();
            assert_eq!(
                loaded.program.constants[0],
                Constant::Val(Val::from(expected))
            );
            assert_eq!(
                loaded.runtime_ctx_defaults.get("account.default"),
                Some(&Val::from(expected))
            );
        }
        let reopened = BytecodeCache::new(root.path().join("build-a/./cache"));
        assert!(Arc::ptr_eq(&lock_a, &reopened.get_compilation_lock(key)));
        assert_eq!(a.memory_key(key), reopened.memory_key(key));

        a.invalidate_project("same-project");
        assert_eq!(a.memory_stats().0, 0);
        assert_eq!(
            b.load(key)
                .unwrap()
                .runtime_ctx_defaults
                .get("account.default"),
            Some(&Val::from("tenant-b"))
        );
        a.load(key).unwrap();
        a.clear_memory_cache();
        assert_eq!(a.memory_stats().0, 0);
        a.load(key).unwrap();
        a.delete(key).unwrap();
        assert!(
            a.load(key).is_err(),
            "deleted entries must not survive in memory"
        );
        assert_eq!(
            b.load(key).unwrap().program.constants[0],
            Constant::Val(Val::from("tenant-b"))
        );
        b.clear_memory();
    }

    #[cfg(unix)]
    #[test]
    fn cache_directory_aliases_share_identity_before_and_after_creation() {
        let root = tempfile::tempdir().expect("tempdir");
        let real = root.path().join("real");
        let alias = root.path().join("alias");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let through_alias = BytecodeCache::new(alias.join("new/cache"));
        std::fs::create_dir_all(real.join("new/cache")).unwrap();
        let through_real = BytecodeCache::new(real.join("new/cache"));
        assert_eq!(
            through_alias.memory_key("same-key"),
            through_real.memory_key("same-key")
        );
        assert!(Arc::ptr_eq(
            &through_alias.get_compilation_lock("same-key"),
            &through_real.get_compilation_lock("same-key")
        ));
    }

    #[test]
    fn test_bytecode_program_serialization_roundtrip() {
        let program = create_test_bytecode_program();

        // Serialize to JSON
        let json = program
            .serialize()
            .expect("Failed to serialize BytecodeProgram");

        // Deserialize from JSON
        let restored =
            BytecodeProgram::deserialize(&json).expect("Failed to deserialize BytecodeProgram");

        // Verify constants
        assert_eq!(program.constants.len(), restored.constants.len());
        for (i, (original, restored)) in program
            .constants
            .iter()
            .zip(restored.constants.iter())
            .enumerate()
        {
            assert_eq!(
                original, restored,
                "Constant mismatch at index {}: {:?} != {:?}",
                i, original, restored
            );
        }

        // Verify functions
        assert_eq!(program.functions.len(), restored.functions.len());
        for (i, (orig_fn, restored_fn)) in program
            .functions
            .iter()
            .zip(restored.functions.iter())
            .enumerate()
        {
            assert_eq!(
                orig_fn.name, restored_fn.name,
                "Function name mismatch at {}",
                i
            );
            assert_eq!(
                orig_fn.instructions.len(),
                restored_fn.instructions.len(),
                "Instruction count mismatch for function {}",
                orig_fn.name
            );
        }

        // Verify entry_register_count
        assert_eq!(program.entry_register_count, restored.entry_register_count);
    }

    #[test]
    fn full_payload_roundtrips_boxed_ctx_default_thunk() {
        let lambda = LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            parameters: Vec::new(),
            instructions: vec![Instruction::Return { value: 0 }],
            register_count: 1,
            moves: Vec::new(),
            capture_vars: vec!["captured".to_string()],
            closure_env: [("captured".to_string(), Val::Int(42))]
                .into_iter()
                .collect(),
            defining_namespace: "::test".to_string(),
            is_lazy_param: true,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });
        let ctx_defaults = [(
            "test.default".to_string(),
            Val::Box(Box::new(lambda.clone())),
        )]
        .into_iter()
        .collect();
        let key = "ctx-default-payload";
        let payload = CacheFilePayload {
            metadata: create_cache_metadata("test", Vec::new(), key.to_string()),
            program_data: BytecodeProgram::new().serialize().unwrap(),
            ast_program: crate::lang::cache::ast_cache::encode_program(&HotAst::new().program)
                .unwrap(),
            function_mapping: Vec::new(),
            core_functions: Vec::new(),
            type_implementations: Vec::new(),
            tool_specs: Default::default(),
            skill_specs: Default::default(),
            ctx_defaults,
            secret_keys: Vec::new(),
            core_variables: Vec::new(),
            run_timeouts: Vec::new(),
        };
        let encoded = postcard::to_allocvec(&payload).expect("encode full payload");
        let compressed = zstd::encode_all(encoded.as_slice(), 1).expect("compress payload");
        let decompressed = zstd::decode_all(compressed.as_slice()).expect("decompress payload");
        let restored = decode_cache_payload(&decompressed).expect("decode full payload");
        validate_cache_metadata(&restored.metadata, key).expect("metadata must validate");

        let restored = restored
            .runtime_ctx_defaults
            .get("test.default")
            .expect("ctx default");
        let Val::Box(restored) = restored else {
            panic!("ctx default must remain boxed");
        };
        assert_eq!(
            restored.as_any().downcast_ref::<LambdaInfo>(),
            Some(&lambda)
        );
    }

    /// Running a function from a loaded entry must not decode the tree, and
    /// what a run reads instead must match what the tree says.
    #[test]
    fn a_loaded_entry_leaves_the_syntax_tree_encoded_until_it_is_read() {
        let source = r#"
::test::saved ns

LIMIT meta ["core"] 7
double meta ["core"] fn (n: Int): Int { mul(n, 2) }
slow meta {timeout: 30} fn (event: Map): Map { event }
wrong meta {timeout: "soon"} fn (event: Map): Map { event }
alias slow
"#;
        let program = crate::lang::parser::parse_hot(source).expect("parse");
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = BytecodeCache::new(dir.path().to_path_buf());
        let key = "lazy-syntax-tree-key";
        let hot_ast = HotAst::from_program(program);
        let built = Arc::new(CachedBytecode::new(
            create_cache_metadata("saved", Vec::new(), key.to_string()),
            CachedBytecodeArtifacts {
                program: BytecodeProgram::new(),
                function_mapping: Default::default(),
                core_functions: Default::default(),
                type_implementations: Default::default(),
                hot_ast: hot_ast.clone(),
                tool_specs: Default::default(),
                skill_specs: Default::default(),
            },
        ));
        cache.save_cached(key, Arc::clone(&built)).expect("save");
        cache.clear_memory();
        let loaded = cache.try_load(key).expect("load").expect("on disk");

        let core = |cached: &CachedBytecode, name: &str| {
            let info = cached.runtime_core_variables.get(name)?;
            Some((
                info.namespace_path.clone(),
                info.variable_type.clone(),
                match &info.value {
                    crate::lang::ast::Value::Val(val, _) => Some(val.clone()),
                    _ => None,
                },
            ))
        };
        for name in ["LIMIT", "double", "slow"] {
            assert_eq!(core(&loaded, name), core(&built, name), "{name}");
        }
        assert_eq!(core(&loaded, "LIMIT").unwrap().2, Some(Val::Int(7)));
        assert!(core(&loaded, "double").is_some());
        assert!(core(&loaded, "slow").is_none());

        for function in [
            "::test::saved/slow",
            "test::saved/slow",
            "::test::saved/alias",
        ] {
            assert_eq!(loaded.run_timeout(function), Some(&Ok(30)), "{function}");
        }
        assert!(matches!(
            loaded.run_timeout("::test::saved/wrong"),
            Some(Err(_))
        ));
        assert_eq!(loaded.run_timeout("::test::saved/double"), None);
        assert_eq!(loaded.run_timeout("slow"), None);

        assert!(!loaded.ast_program.is_ready() && !loaded.tool_specs.is_ready());
        // Saving it again must not need the tree or the schemas either.
        let encoded = encode_cached_bytecode(&loaded).expect("encode");
        assert!(!loaded.ast_program.is_ready() && !loaded.tool_specs.is_ready());
        assert_eq!(encoded, encode_cached_bytecode(&built).expect("encode"));

        assert_eq!(loaded.ast_program.namespaces, hot_ast.program.namespaces);
        assert!(loaded.hot_ast.program.is_ready());
        cache.clear_memory();
    }

    #[test]
    fn a_damaged_syntax_tree_is_found_when_the_entry_loads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = BytecodeCache::new(dir.path().to_path_buf());
        let path = write_test_payload(&cache, "damaged", "damaged");
        assert!(cache.try_load("damaged").expect("intact").is_some());
        cache.clear_memory();

        // The last bytes are the checksum of everything before them.
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(&path, bytes).unwrap();
        assert!(cache.try_load("damaged").is_err());
        assert!(!path.exists(), "a damaged entry must be removed");
    }

    #[test]
    fn load_rejects_key_mismatch_and_deletes_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = BytecodeCache::new(dir.path().to_path_buf());
        let path = write_test_payload(&cache, "requested-key", "different-embedded-key");

        let error = cache
            .load("requested-key")
            .expect_err("key mismatch must fail");
        assert!(error.contains("Cache key mismatch"));
        assert!(!path.exists(), "stale payload must be removed");
    }

    #[test]
    fn load_deletes_corrupt_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = BytecodeCache::new(dir.path().to_path_buf());
        std::fs::create_dir_all(cache.cache_dir()).unwrap();
        let path = cache.cache_file_path("corrupt-key");
        std::fs::write(&path, b"not-zstd").unwrap();

        assert!(cache.load("corrupt-key").is_err());
        assert!(!path.exists(), "corrupt payload must be removed");
    }

    #[test]
    fn load_does_not_delete_on_read_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = BytecodeCache::new(dir.path().to_path_buf());
        std::fs::create_dir_all(cache.cache_dir()).unwrap();
        let path = cache.cache_file_path("unreadable-key");
        std::fs::create_dir(&path).unwrap();

        assert!(cache.load("unreadable-key").is_err());
        assert!(path.is_dir(), "read failures must not remove the entry");
    }

    #[test]
    fn test_instruction_serialization_all_variants() {
        // Test that all instruction variants with ConstantId serialize correctly
        let instructions = vec![
            Instruction::LoadFunctionRef {
                dest: 0,
                function_name: 42,
            },
            Instruction::CondBranchStart {
                branch_name: 100,
                condition: 1,
                skip_target: 10,
            },
            Instruction::CondBranchEnd {
                branch_name: 100,
                result: 2,
            },
            Instruction::RegisterLocalType {
                type_name: 50,
                constructor_function_name: 51,
            },
            Instruction::RegisterLocalImplementation {
                source_type: 60,
                target_type: 61,
                implementation_function_name: 62,
            },
            Instruction::StoreVar {
                var_name: 10,
                value: 5,
            },
        ];

        for instruction in &instructions {
            let json = serde_json::to_string(instruction)
                .unwrap_or_else(|e| panic!("Failed to serialize {:?}: {}", instruction, e));

            let restored: Instruction = serde_json::from_str(&json)
                .unwrap_or_else(|e| panic!("Failed to deserialize {:?}: {}", json, e));

            // Re-serialize to compare (handles enum variant differences)
            let json2 = serde_json::to_string(&restored).unwrap();
            assert_eq!(json, json2, "Round-trip mismatch for instruction");
        }
    }

    #[test]
    fn test_constant_serialization_all_variants() {
        let constants = vec![
            Constant::Val(Val::Int(42)),
            Constant::Val(Val::from("hello")),
            Constant::Val(Val::Bool(true)),
            Constant::Val(Val::Null),
            // Note: Dec values may serialize/deserialize differently, skip in this test
            Constant::FunctionRef("::test/func".into()),
            Constant::TypeRef("::test/Type".into()),
            Constant::StringRef("branch_name".into()),
        ];

        for constant in &constants {
            let json = serde_json::to_string(constant)
                .unwrap_or_else(|e| panic!("Failed to serialize {:?}: {}", constant, e));

            let restored: Constant = serde_json::from_str(&json)
                .unwrap_or_else(|e| panic!("Failed to deserialize {:?}: {}", json, e));

            assert_eq!(
                constant, &restored,
                "Round-trip mismatch for constant: {:?}",
                constant
            );
        }
    }

    /// Schema-drift canary for the postcard bytecode encoding (see the
    /// equivalent test in ast_cache.rs for rationale). If this fails, the
    /// wire layout of BytecodeProgram/Constant/Instruction changed: bump
    /// `CacheType::Bytecode.format_version()` in hasher.rs and update the
    /// expected hash.
    #[test]
    fn postcard_bytecode_schema_drift_canary() {
        let mut program = create_test_bytecode_program();
        let mut map = ValIndexMap::default();
        map.insert(crate::val::Val::Int(1), crate::val::Val::from("one"));
        program.add_constant(Constant::Val(crate::val::Val::map(map)));
        program.add_constant(Constant::Val(crate::val::Val::bytes(vec![1, 2, 3])));
        program.add_constant(Constant::FunctionRef("::canary/f".into()));
        program.add_constant(Constant::StringRef("branch".into()));

        let bytes = program.serialize().expect("program must serialize");
        let hash = crate::hasher::HotHasher::hash_content(&bytes);

        let expected = "2112f2340bdb7beee94f23a6a893c2d8251050d92c094fc5a6f5e7fbee3852d2";
        assert_eq!(
            hash, expected,
            "postcard bytecode wire layout changed (got hash {hash}). If \
             intentional, bump CacheType::Bytecode format_version in \
             hasher.rs and update this test's expected hash."
        );
    }

    /// Bench (run explicitly): compile the installed hot-std sources to a
    /// bytecode cache and time cold disk loads of the resulting entry.
    ///
    ///   cargo test --release -p hot --lib bench_bytecode_cache_load -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_bytecode_cache_load() {
        let std_src = "/usr/local/share/hot/pkg/hot-std/src";
        if !std::path::Path::new(std_src).exists() {
            eprintln!("hot-std not installed, skipping bench");
            return;
        }

        let temp_dir = std::env::temp_dir().join(format!("hot_cache_bench_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).expect("create temp cache dir");
        let cache = BytecodeCache::new(temp_dir.clone());

        let (_, artifacts) = crate::lang::engine::Engine::compile_project_for_cache(
            &[std_src.to_string()],
            None,
            Some("bench"),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("hot-std must compile");

        let cache_key = "bench_key_0000000000000000";
        let metadata = create_cache_metadata("bench", vec![], cache_key.to_string());

        let t0 = std::time::Instant::now();
        cache
            .save(
                cache_key,
                &artifacts.program,
                metadata,
                &artifacts.function_mapping,
                &artifacts.core_functions,
                &artifacts.type_implementations,
                &artifacts.hot_ast.program,
                &Default::default(),
                &Default::default(),
            )
            .expect("save must succeed");
        let save_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let disk_size = std::fs::metadata(temp_dir.join(format!("{}.bc.zst", cache_key)))
            .map(|m| m.len())
            .unwrap_or(0);

        let mut load_times = Vec::new();
        for _ in 0..5 {
            cache.clear_memory();
            let t = std::time::Instant::now();
            let loaded = cache.load(cache_key).expect("load must succeed");
            load_times.push(t.elapsed().as_secs_f64() * 1000.0);
            assert!(!loaded.function_mapping.is_empty());
        }
        load_times.sort_by(|a, b| a.partial_cmp(b).unwrap());

        eprintln!(
            "bench_bytecode_cache_load: save {:.1}ms, disk {}KB, cold load median {:.1}ms (min {:.1} max {:.1}, n=5)",
            save_ms,
            disk_size / 1024,
            load_times[2],
            load_times[0],
            load_times[4]
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_cache_save_load_roundtrip() {
        // Create a temporary cache directory
        let temp_dir = std::env::temp_dir().join(format!("hot_cache_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir); // Clean up if exists
        std::fs::create_dir_all(&temp_dir).expect("Failed to create temp cache dir");

        let cache = BytecodeCache::new(temp_dir.clone());
        let cache_key = "test_roundtrip_key_12345";

        // Create test data
        let program = create_test_bytecode_program();
        let metadata = create_cache_metadata(
            "test_project",
            vec![FileHash {
                path: "test.hot".to_string(),
                hash: "abc123".to_string(),
            }],
            cache_key.to_string(),
        );

        let mut function_mapping = indexmap::IndexMap::new();
        function_mapping.insert("::test/func".to_string(), 0u32);
        function_mapping.insert("::test/func2".to_string(), 1u32);

        let mut core_functions = indexmap::IndexMap::new();
        core_functions.insert("add".to_string(), 100u32);

        let mut type_implementations = indexmap::IndexMap::new();
        type_implementations.insert(
            ("String".to_string(), "Int".to_string()),
            "::conv/string-to-int".to_string(),
        );

        let ast_program = crate::lang::ast::Program {
            namespaces: indexmap::IndexMap::new(),
            current_namespace: crate::lang::ast::NsPath::from_vec(vec![
                crate::lang::ast::NsPathPart::Sym(crate::lang::ast::Sym::String(
                    "test".to_string(),
                )),
            ]),
        };

        // Save to cache
        let tool_specs = crate::lang::hot::internal_mcp::ToolSchemaRegistry::default();
        let skill_specs = crate::lang::hot::internal_skill::SkillSpecRegistry::default();
        cache
            .save(
                cache_key,
                &program,
                metadata.clone(),
                &function_mapping,
                &core_functions,
                &type_implementations,
                &ast_program,
                &tool_specs,
                &skill_specs,
            )
            .expect("Failed to save to cache");

        // Clear global memory cache to force disk load
        cache.clear_memory();

        // Load from cache
        let loaded = cache.load(cache_key).expect("Failed to load from cache");

        // Verify metadata
        assert_eq!(loaded.metadata.project_name, metadata.project_name);
        assert_eq!(loaded.metadata.cache_key, metadata.cache_key);

        // Verify program
        assert_eq!(loaded.program.constants.len(), program.constants.len());
        assert_eq!(loaded.program.functions.len(), program.functions.len());

        // Verify registries
        assert_eq!(loaded.function_mapping.len(), function_mapping.len());
        assert_eq!(loaded.core_functions.len(), core_functions.len());
        assert_eq!(
            loaded.type_implementations.len(),
            type_implementations.len()
        );

        // Cleanup
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn try_load_returns_none_when_absent_and_save_cached_shares_arcs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = BytecodeCache::new(dir.path().to_path_buf());
        let key = "save_cached_key_0123456789";

        assert!(
            cache
                .try_load(key)
                .expect("absent entry is Ok(None)")
                .is_none()
        );

        let metadata = create_cache_metadata("demo", Vec::new(), key.to_string());
        let program = create_test_bytecode_program();
        let hot_ast = crate::lang::ast::HotAst::new();
        let cached = Arc::new(CachedBytecode::new(
            metadata,
            CachedBytecodeArtifacts {
                program,
                function_mapping: indexmap::IndexMap::new(),
                core_functions: indexmap::IndexMap::new(),
                type_implementations: indexmap::IndexMap::new(),
                hot_ast,
                tool_specs: Default::default(),
                skill_specs: Default::default(),
            },
        ));
        assert!(
            cached.ast_program.ptr_eq(&cached.hot_ast.program),
            "ast_program and hot_ast.program must share one Arc"
        );

        let returned = cache
            .save_cached(key, Arc::clone(&cached))
            .expect("save_cached must succeed");
        assert!(Arc::ptr_eq(&cached, &returned));

        // Memory hit returns the same Arc without touching disk.
        let mem_hit = cache
            .try_load(key)
            .expect("memory hit")
            .expect("entry present");
        assert!(Arc::ptr_eq(&cached, &mem_hit));

        // Disk round-trip also shares ast_program and hot_ast.program.
        cache.clear_memory();
        let disk_hit = cache
            .try_load(key)
            .expect("disk hit")
            .expect("entry present on disk");
        assert!(disk_hit.ast_program.ptr_eq(&disk_hit.hot_ast.program));
        cache.clear_memory();
    }

    /// Bytecode entries are multi-megabyte, so a recompile must not strand the
    /// previous one — while `check` and `test` (different path sets of the
    /// same project) must keep their own live entries.
    #[test]
    fn saving_collapses_generations_per_program_scope() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = BytecodeCache::new(dir.path().to_path_buf());
        let program = create_test_bytecode_program();

        let save = |paths: &[&str], content: &str| {
            let hashes: Vec<FileHash> = paths
                .iter()
                .map(|path| FileHash {
                    path: path.to_string(),
                    hash: HotHasher::hash_content(content.as_bytes()),
                })
                .collect();
            let key = BytecodeCache::calculate_cache_key("demo", &hashes).unwrap();
            let metadata = create_cache_metadata("demo", hashes, key.clone());
            cache
                .save(
                    &key,
                    &program,
                    metadata,
                    &indexmap::IndexMap::new(),
                    &indexmap::IndexMap::new(),
                    &indexmap::IndexMap::new(),
                    &crate::lang::ast::Program {
                        namespaces: indexmap::IndexMap::new(),
                        current_namespace: crate::lang::ast::NsPath::new(),
                    },
                    &Default::default(),
                    &Default::default(),
                )
                .expect("save");
            key
        };
        let files = || -> usize {
            std::fs::read_dir(dir.path())
                .map(|read| {
                    read.flatten()
                        .filter(|e| e.file_name().to_string_lossy().ends_with(".bc.zst"))
                        .count()
                })
                .unwrap_or(0)
        };

        // Three edits of the same program (same source paths).
        let src_paths = ["src/a.hot", "src/b.hot"];
        let last = save(&src_paths, "v1");
        save(&src_paths, "v2");
        let newest = save(&src_paths, "v3");
        assert_eq!(files(), 1, "an edited program keeps one live entry");
        assert!(cache.exists(&newest), "newest entry is findable by key");
        assert!(!cache.exists(&last), "superseded entry is gone");

        // A different path set (e.g. `test` vs `check`) is its own program.
        let test_paths = ["src/a.hot", "src/b.hot", "test/t.hot"];
        let test_key = save(&test_paths, "v3");
        assert_eq!(files(), 2, "a different path set keeps its own entry");
        assert!(cache.exists(&newest) && cache.exists(&test_key));
    }

    /// Saving one program must never evict another program's warm cache, and
    /// worker bundle entries (keyed by build UUID) must survive too.
    #[test]
    fn saving_one_program_never_evicts_another_programs_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = BytecodeCache::new(dir.path().to_path_buf());
        std::fs::create_dir_all(cache.cache_dir()).unwrap();

        let stranger = dir.path().join(format!("{}.bc.zst", "b".repeat(64)));
        let bundle = dir
            .path()
            .join("550e8400-e29b-41d4-a716-446655440000.bc.zst");
        std::fs::write(&stranger, b"another program").unwrap();
        std::fs::write(&bundle, b"worker bundle").unwrap();

        let first = save_generation(&cache, "v1");
        let second = save_generation(&cache, "v2");

        assert!(
            !cache.exists(&first),
            "own superseded generation is removed"
        );
        assert!(cache.exists(&second), "newest generation is addressable");
        assert!(stranger.exists(), "another program's entry must survive");
        assert!(bundle.exists(), "a worker bundle entry must survive");
    }

    /// Scope identity must come from the full project name, not the truncated
    /// display prefix, or two long similarly-named projects share a scope and
    /// evict each other.
    #[test]
    fn scope_id_uses_the_full_project_name() {
        let hashes = vec![FileHash {
            path: "src/a.hot".to_string(),
            hash: "abc".to_string(),
        }];
        let prefix = "p".repeat(40);
        let a = BytecodeCache::scope_id(&format!("{prefix}-alpha"), &hashes);
        let b = BytecodeCache::scope_id(&format!("{prefix}-beta"), &hashes);
        assert_ne!(a, b, "names sharing a long prefix must not share a scope");
        assert_eq!(
            a,
            BytecodeCache::scope_id(&format!("{prefix}-alpha"), &hashes),
            "scope must be stable for identical inputs"
        );
    }

    /// The generation marker is read off disk and used to build a deletion
    /// path. Contents that are not a well-formed cache key must be ignored.
    #[test]
    fn corrupt_generation_marker_cannot_delete_arbitrary_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Cache lives in a subdirectory so `..` in a marker would escape it.
        let cache_dir = dir.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let cache = BytecodeCache::new(cache_dir);

        let outside = dir.path().join("precious.bc.zst");
        std::fs::write(&outside, b"must survive").unwrap();

        let hashes = vec![FileHash {
            path: "src/a.hot".to_string(),
            hash: HotHasher::hash_content(b"v1"),
        }];
        let scope = BytecodeCache::scope_id("demo", &hashes);
        std::fs::write(
            cache.cache_dir().join(format!("{}.current", scope)),
            "../precious",
        )
        .unwrap();

        let key = save_generation(&cache, "v1");

        assert!(
            outside.exists(),
            "a marker that is not a valid cache key must never name a deletion target"
        );
        assert!(cache.exists(&key), "the new generation is still published");
    }

    #[test]
    fn saving_uuid_keyed_builds_with_same_project_name_never_evicts_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let cache = BytecodeCache::new(dir.path().join("cache"));
        let save_bundle = |build_id: &str| {
            let metadata = create_cache_metadata("app", Vec::new(), build_id.to_string());
            let empty_program = || crate::lang::ast::Program {
                namespaces: indexmap::IndexMap::new(),
                current_namespace: crate::lang::ast::NsPath::new(),
            };
            cache
                .save(
                    build_id,
                    &create_test_bytecode_program(),
                    metadata,
                    &indexmap::IndexMap::new(),
                    &indexmap::IndexMap::new(),
                    &indexmap::IndexMap::new(),
                    &empty_program(),
                    &Default::default(),
                    &Default::default(),
                )
                .expect("save bundle");
        };

        let first = uuid::Uuid::now_v7().to_string();
        let second = uuid::Uuid::now_v7().to_string();
        save_bundle(&first);
        save_bundle(&second);

        assert!(
            cache.exists(&first),
            "first bundle build must remain on disk when another build of the same project name is saved"
        );
        assert!(
            cache.load_from_memory(&first).is_some(),
            "first bundle build must remain warm in RAM when another build of the same project name is saved"
        );
        assert!(cache.exists(&second));
        assert!(cache.load_from_memory(&second).is_some());
    }

    /// Save one generation of the `demo` program with the given content.
    fn save_generation(cache: &BytecodeCache, content: &str) -> String {
        let hashes = vec![FileHash {
            path: "src/a.hot".to_string(),
            hash: HotHasher::hash_content(content.as_bytes()),
        }];
        let key = BytecodeCache::calculate_cache_key("demo", &hashes).unwrap();
        let metadata = create_cache_metadata("demo", hashes, key.clone());
        let empty_program = || crate::lang::ast::Program {
            namespaces: indexmap::IndexMap::new(),
            current_namespace: crate::lang::ast::NsPath::new(),
        };
        cache
            .save(
                &key,
                &create_test_bytecode_program(),
                metadata,
                &indexmap::IndexMap::new(),
                &indexmap::IndexMap::new(),
                &indexmap::IndexMap::new(),
                &empty_program(),
                &Default::default(),
                &Default::default(),
            )
            .expect("save");
        key
    }
}
