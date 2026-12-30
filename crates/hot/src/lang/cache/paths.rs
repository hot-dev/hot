//! Cache Path Resolution
//!
//! This module provides platform-aware cache directory resolution for Hot.
//! It determines the appropriate cache location based on:
//!
//! 1. `HOT_HOME` environment variable (highest priority)
//! 2. Project-local `.hot/` directory (when `hot.hot` config exists)
//! 3. System/user cache directory (for one-off script execution)
//!
//! ## System Cache Locations
//!
//! - **Linux**: `$XDG_CACHE_HOME/hot` or `~/.cache/hot`
//! - **macOS**: `~/Library/Caches/hot`
//! - **Windows**: `%LOCALAPPDATA%\hot`
//!
//! ## Cache Structure
//!
//! All caches are organized under `.hot/cache/`:
//! ```text
//! .hot/cache/
//!   bytecode/   - Compiled bytecode for projects
//!   unit/       - Per-unit parsed AST cache
//!   cdn/        - Packages downloaded from pkg.hot.dev
//!   git/        - Cloned git dependencies
//!   docs/       - Extracted documentation (hot_app only)
//! ```

use std::path::PathBuf;

/// Check if a project configuration file or directory exists in the current directory.
/// This returns true if either:
/// - `hot.hot` config file exists, OR
/// - `.hot/db/` exists (indicating a project that was initialized)
///
/// This ensures that after `hot init` creates `.hot/db/`, subsequent operations
/// use project-local paths rather than system cache. A `.hot/` holding only
/// caches doesn't make a directory a project.
pub fn has_project_config() -> bool {
    std::path::Path::new("hot.hot").exists() || std::path::Path::new(".hot/db").exists()
}

/// Get the base cache directory for Hot.
///
/// Resolution order:
/// 1. `HOT_HOME` environment variable → `$HOT_HOME`
/// 2. Project config exists (`hot.hot`) → `./.hot` (project-local)
/// 3. Otherwise → system cache directory (platform-specific)
///
/// This prevents creating `.hot/` directories in random locations when
/// users run one-off scripts without a project configuration.
pub fn get_cache_base_dir() -> PathBuf {
    // 1. HOT_HOME takes highest priority
    if let Ok(hot_home) = std::env::var("HOT_HOME") {
        return PathBuf::from(hot_home);
    }

    // 2. If project config exists, use project-local cache
    if has_project_config() {
        return PathBuf::from(".hot");
    }

    // 3. Use system cache directory
    get_system_cache_dir()
}

/// Get the system-level cache directory (user-specific, not project-specific).
///
/// Platform-specific locations:
/// - **Linux**: `$XDG_CACHE_HOME/hot` or `~/.cache/hot`
/// - **macOS**: `~/Library/Caches/hot`
/// - **Windows**: `%LOCALAPPDATA%\hot`
///
/// Falls back to `~/.hot` if platform detection fails.
pub fn get_system_cache_dir() -> PathBuf {
    // Try platform-specific cache directories
    if let Some(cache_dir) = get_platform_cache_dir() {
        return cache_dir;
    }

    // Fallback: ~/.hot
    if let Some(home) = get_home_dir() {
        return home.join(".hot");
    }

    // Last resort: use a per-user temp directory rather than the current
    // working directory. Environments without HOME (cron, launchd, CI
    // runners, profilers) would otherwise scatter `.hot/` directories into
    // whatever cwd the process happened to run from, where a stray `.hot/`
    // is easily mistaken for a project's.
    let fallback = fallback_temp_cache_dir();
    tracing::warn!(
        "Could not determine system cache directory, using {}",
        fallback.display()
    );
    fallback
}

#[cfg(unix)]
fn fallback_temp_cache_dir() -> PathBuf {
    // SAFETY: geteuid has no preconditions and does not mutate process state.
    let effective_uid = unsafe { libc::geteuid() };
    std::env::temp_dir().join(format!("hot-cache-uid-{}", effective_uid))
}

#[cfg(not(unix))]
fn fallback_temp_cache_dir() -> PathBuf {
    let user = std::env::var("USERNAME")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var("USER").ok().filter(|value| !value.is_empty()));
    match user {
        Some(user) => {
            let user_hash = blake3::hash(user.as_bytes()).to_hex().to_string();
            std::env::temp_dir().join(format!("hot-cache-user-{}", &user_hash[..16]))
        }
        None => std::env::temp_dir().join(format!("hot-cache-pid-{}", std::process::id())),
    }
}

/// Get the platform-specific cache directory
#[cfg(target_os = "linux")]
fn get_platform_cache_dir() -> Option<PathBuf> {
    // Follow XDG Base Directory Specification
    // https://specifications.freedesktop.org/basedir-spec/basedir-spec-latest.html
    if let Ok(xdg_cache) = std::env::var("XDG_CACHE_HOME") {
        return Some(PathBuf::from(xdg_cache).join("hot"));
    }

    // Default: ~/.cache/hot
    get_home_dir().map(|home| home.join(".cache").join("hot"))
}

#[cfg(target_os = "macos")]
fn get_platform_cache_dir() -> Option<PathBuf> {
    // macOS standard cache location: ~/Library/Caches
    get_home_dir().map(|home| home.join("Library").join("Caches").join("hot"))
}

#[cfg(target_os = "windows")]
fn get_platform_cache_dir() -> Option<PathBuf> {
    // Windows: %LOCALAPPDATA%\hot
    //
    // This is the *base* directory, matching every other platform: the shared
    // layout appends `cache/` itself (see `get_cache_root_dir`). Returning
    // `…\hot\cache` here produced a doubled `…\hot\cache\cache\unit`.
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        return Some(PathBuf::from(local_app_data).join("hot"));
    }

    // Fallback for Windows: %USERPROFILE%\.hot
    get_home_dir().map(|home| home.join(".hot"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn get_platform_cache_dir() -> Option<PathBuf> {
    // Other Unix-like systems: use XDG or ~/.cache/hot
    if let Ok(xdg_cache) = std::env::var("XDG_CACHE_HOME") {
        return Some(PathBuf::from(xdg_cache).join("hot"));
    }

    get_home_dir().map(|home| home.join(".cache").join("hot"))
}

/// Get the user's home directory
fn get_home_dir() -> Option<PathBuf> {
    // Try HOME first (Unix/macOS, also works on Windows with some setups)
    if let Ok(home) = std::env::var("HOME") {
        return Some(PathBuf::from(home));
    }

    // Windows-specific: USERPROFILE
    #[cfg(target_os = "windows")]
    if let Ok(userprofile) = std::env::var("USERPROFILE") {
        return Some(PathBuf::from(userprofile));
    }

    None
}

// ============================================================================
// Specific cache directory getters
// All caches are now organized under .hot/cache/
// ============================================================================

/// Get the root cache directory (.hot/cache/).
/// All specific caches are subdirectories of this.
pub fn get_cache_root_dir() -> PathBuf {
    get_cache_base_dir().join("cache")
}

/// Get the bytecode cache directory (.hot/cache/bytecode/).
/// Used by `BytecodeCache` for compiled bytecode storage.
pub fn get_bytecode_cache_dir() -> PathBuf {
    get_cache_root_dir().join("bytecode")
}

/// Get the directory of the programs `hot run` saved (.hot/cache/run/), one
/// file per script.
pub fn get_run_cache_dir() -> PathBuf {
    get_cache_root_dir().join("run")
}

/// Get the directory of what live builds read from their sources
/// (.hot/cache/live/), one file per project.
pub fn get_live_build_cache_dir() -> PathBuf {
    get_cache_root_dir().join("live")
}

/// Get the unit cache directory (.hot/cache/unit/).
/// Used by `UnitCache` for per-unit (package/source) parsed AST storage.
pub fn get_unit_cache_dir() -> PathBuf {
    get_cache_root_dir().join("unit")
}

/// Get the unit cache directory for *package* units (dependencies).
///
/// Deliberately machine-scoped rather than project-scoped: a package's
/// parsed AST is a pure function of its own immutable sources plus the
/// runtime identity already baked into the cache key, so it is identical
/// for every project on the machine. Keeping it project-local made each
/// project re-parse and re-store its own copy of hot-std (~110 KB and a
/// full parse on that project's first run).
///
/// `HOT_HOME` still wins when set — it is an explicit whole-tree override.
/// Project sources keep using [`get_unit_cache_dir`], since their content
/// is project-specific and should not leak between checkouts.
pub fn get_package_unit_cache_dir() -> PathBuf {
    if let Ok(hot_home) = std::env::var("HOT_HOME") {
        return PathBuf::from(hot_home).join("cache").join("unit");
    }
    get_system_cache_dir().join("cache").join("unit")
}

/// Get the directory of the migrated databases `hot test` copies. Machine-scoped
/// like [`get_package_unit_cache_dir`]: they depend only on the runtime.
pub fn get_sqlite_template_cache_dir() -> PathBuf {
    if let Ok(hot_home) = std::env::var("HOT_HOME") {
        return PathBuf::from(hot_home).join("cache").join("sqlite");
    }
    get_system_cache_dir().join("cache").join("sqlite")
}

/// Get the git dependency cache directory (.hot/cache/git/).
/// Used by `DependencyResolver` for cloned git repositories.
pub fn get_git_cache_dir() -> PathBuf {
    get_cache_root_dir().join("git")
}

/// Get the CDN package cache directory (.hot/cache/cdn/).
/// Used by `DependencyResolver` for packages downloaded from pkg.hot.dev.
pub fn get_cdn_cache_dir() -> PathBuf {
    get_cache_root_dir().join("cdn")
}

/// Get the docs cache directory (.hot/cache/docs/).
/// Used by `hot_app` for extracted build documentation.
pub fn get_docs_cache_dir() -> PathBuf {
    get_cache_root_dir().join("docs")
}

/// Get the database directory.
/// Used by SQLite database when no explicit db.uri is configured.
///
/// Unlike cache directories, the database is ALWAYS project-local (`.hot/db/`).
/// Database contains project-specific state (orgs, users, builds, events) that
/// should never be shared across projects or stored at system level.
///
/// If `HOT_HOME` is set, uses `$HOT_HOME/db/` instead.
pub fn get_db_dir() -> PathBuf {
    // HOT_HOME takes priority for all hot data including db
    if let Ok(hot_home) = std::env::var("HOT_HOME") {
        return PathBuf::from(hot_home).join("db");
    }

    // Always use project-local .hot/db/ - never system cache
    PathBuf::from(".hot/db")
}

/// Get the local file storage directory when no path is configured.
///
/// It sits beside the database, so a `HOT_HOME` that holds the database
/// (`$HOT_HOME/db/`) holds the file bytes its records name too
/// (`$HOT_HOME/file/`). Otherwise it is project-local (`.hot/file/`).
pub fn get_file_storage_dir() -> PathBuf {
    if let Ok(hot_home) = std::env::var("HOT_HOME") {
        return PathBuf::from(hot_home).join("file");
    }
    PathBuf::from("./.hot/file")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hot_home_takes_priority() {
        // Save current env
        let original_hot_home = std::env::var("HOT_HOME").ok();

        // SAFETY: This test runs in isolation and we restore the value afterward.
        // Environment variable modification is unsafe due to potential data races,
        // but in a single-threaded test context this is acceptable.
        unsafe {
            std::env::set_var("HOT_HOME", "/custom/hot/home");
        }

        let base = get_cache_base_dir();
        assert_eq!(base, PathBuf::from("/custom/hot/home"));

        // Restore original env
        // SAFETY: Same as above - restoring env var in test context
        unsafe {
            if let Some(val) = original_hot_home {
                std::env::set_var("HOT_HOME", val);
            } else {
                std::env::remove_var("HOT_HOME");
            }
        }
    }

    #[test]
    fn test_system_cache_returns_valid_path() {
        let cache_dir = get_system_cache_dir();
        // Should return some path, not be empty
        assert!(!cache_dir.as_os_str().is_empty());

        // Should contain "hot" somewhere in the path
        assert!(
            cache_dir.to_string_lossy().contains("hot"),
            "Cache dir should contain 'hot': {:?}",
            cache_dir
        );
    }

    #[test]
    fn fallback_cache_dir_is_user_scoped() {
        let fallback = fallback_temp_cache_dir();
        assert_ne!(fallback, std::env::temp_dir().join("hot-cache"));

        #[cfg(unix)]
        {
            // SAFETY: geteuid has no preconditions and does not mutate state.
            let effective_uid = unsafe { libc::geteuid() };
            assert!(
                fallback.ends_with(format!("hot-cache-uid-{}", effective_uid)),
                "fallback must be scoped to the effective user: {}",
                fallback.display()
            );
        }
    }

    #[test]
    fn test_cache_subdirs() {
        // Note: These tests depend on current environment state
        // If HOT_HOME is set, they'll use that; otherwise project-local or system cache
        let bytecode_dir = get_bytecode_cache_dir();
        let unit_cache_dir = get_unit_cache_dir();
        let git_cache_dir = get_git_cache_dir();
        let cdn_cache_dir = get_cdn_cache_dir();
        let docs_cache_dir = get_docs_cache_dir();

        // All caches should be under cache/
        assert!(bytecode_dir.ends_with("cache/bytecode"));
        assert!(unit_cache_dir.ends_with("cache/unit"));
        assert!(git_cache_dir.ends_with("cache/git"));
        assert!(cdn_cache_dir.ends_with("cache/cdn"));
        assert!(docs_cache_dir.ends_with("cache/docs"));
    }

    /// The platform base directory must not already end in `cache`: the shared
    /// layout appends `cache/` itself, so a base of `…\hot\cache` yields a
    /// doubled `…\hot\cache\cache\unit`. This held on every platform except
    /// Windows, which returned the cache root as its base.
    #[test]
    fn system_cache_dir_is_a_base_not_a_cache_root() {
        let base = get_system_cache_dir();
        assert_ne!(
            base.file_name().and_then(|name| name.to_str()),
            Some("cache"),
            "platform base must not end in `cache`: {}",
            base.display()
        );

        let root = get_cache_root_dir();
        let doubled = std::path::Path::new("cache").join("cache");
        assert!(
            !root.to_string_lossy().contains(&*doubled.to_string_lossy()),
            "cache root must not contain a doubled cache segment: {}",
            root.display()
        );
    }
}
