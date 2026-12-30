//! Hot's compiled-artifact caching layer.
//!
//! * [`bytecode_cache`] — the on-disk bytecode/program cache (file format, IO).
//! * [`paths`]          — canonical filesystem layout used by the cache.
//! * [`unit_cache`]     — per-source-unit cache entries and invalidation.
//! * [`latest`]         — one file per question, with its latest answer.
//! * [`shared`]         — parts of a program that are read late or never.
//! * [`ast_cache`]      — pre-built `HotAst` caching for fast cached execution.

pub mod ast_cache;
pub mod bytecode_cache;
pub(crate) mod latest;
pub mod paths;
pub mod shared;
pub mod unit_cache;

/// How long an untouched cache file survives before opportunistic pruning.
/// Cache keys embed the Hot version, git SHA, and format version, so any
/// release or format bump strands the previous generation of files forever —
/// nothing else ever deletes them.
const CACHE_PRUNE_AFTER: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 60 * 60);

/// Leftover atomic-write temp files are garbage after a crashed writer;
/// prune them on a much shorter fuse.
const CACHE_TMP_PRUNE_AFTER: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// The most abandoned unit locks one process removes, so that a machine with
/// years of them doesn't pay for all of them in one run.
const MAX_LOCKS_PRUNED: usize = 1000;

/// Mark a cache entry as recently used (best-effort mtime bump). Reads
/// don't update mtime, so without this an entry hit daily would still look
/// "untouched" to the pruner after 30 days and get deleted, forcing a
/// periodic rebuild.
pub(crate) fn touch_cache_entry(path: &std::path::Path) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

/// Remove a cache entry known to be stale or corrupt. This is deliberately
/// separate from read-error handling: permission and other transient read
/// failures must leave the entry in place.
pub(crate) fn remove_invalid_cache_entry(path: &std::path::Path) {
    if let Err(error) = std::fs::remove_file(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(
            "Failed to remove invalid cache entry {}: {}",
            path.display(),
            error
        );
    }
}

/// A well-formed bytecode cache key: a 64-hex content hash (project builds)
/// or a build UUID (worker bundle caches). Used to validate anything read
/// back from disk before it is turned into a path.
pub(crate) fn is_cache_key(value: &str) -> bool {
    is_lower_hex(value, 64) || is_uuid(value)
}

/// A program-scope marker stem: `{name}-{32 hex}` as produced by
/// `BytecodeCache::scope_id`.
fn is_scope_marker_stem(stem: &str) -> bool {
    stem.rsplit_once('-').is_some_and(|(name, digest)| {
        !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && is_lower_hex(digest, 32)
    })
}

/// Hyphenated UUID (8-4-4-4-12 lowercase hex), as used for bundle cache keys.
pub(crate) fn is_uuid(value: &str) -> bool {
    let mut groups = value.split('-');
    let lengths = [8, 4, 4, 4, 12];
    for expected in lengths {
        match groups.next() {
            Some(group) if is_lower_hex(group, expected) => {}
            _ => return false,
        }
    }
    groups.next().is_none()
}

fn is_lower_hex(value: &str, expected_len: usize) -> bool {
    value.len() == expected_len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_unit_cache_stem(stem: &str) -> bool {
    unit_id_of_stem(stem).is_some()
}

/// The unit id in `{unit id}-{16 hex key}`.
fn unit_id_of_stem(stem: &str) -> Option<&str> {
    if !stem.starts_with("pkg-") && !stem.starts_with("src-") {
        return None;
    }
    let (id, key) = stem.rsplit_once('-')?;
    is_lower_hex(key, 16).then_some(id)
}

/// Whether a filename is owned by Hot's cache layer and is therefore safe
/// for opportunistic deletion.
pub(crate) fn is_managed_cache_file_name(name: &str) -> bool {
    // Bytecode entries are named by their cache key. Project builds use a
    // 64-hex content hash; the worker keys bundle caches by build UUID
    // (`hot_task_worker` passes `build_id.to_string()`), which is equally
    // Hot-managed and must not be exempt from pruning.
    if let Some(key) = name.strip_suffix(".bc.zst")
        && is_cache_key(key)
    {
        return true;
    }
    if name
        .strip_suffix(".sqlite.zst")
        .is_some_and(|key| is_lower_hex(key, 64))
    {
        return true;
    }
    // Sidecar naming the live generation for a program scope. Match the
    // scope shape rather than the extension alone, so an unrelated
    // `*.current` file is never treated as Hot-managed.
    if let Some(stem) = name.strip_suffix(".current")
        && is_scope_marker_stem(stem)
    {
        return true;
    }
    if let Some(stem) = name.strip_suffix(".ast.zst")
        && is_unit_cache_stem(stem)
    {
        return true;
    }
    if let Some(hash) = name
        .strip_prefix("std-")
        .and_then(|name| name.strip_suffix(".hsc"))
        && (is_lower_hex(hash, 64) || is_lower_hex(hash, 16))
    {
        return true;
    }

    // Atomic-write leftovers normally append `.tmp.<writer>`.
    if let Some((base, _)) = name.split_once(".tmp")
        && is_managed_cache_file_name(base)
    {
        return true;
    }
    // Historical writers replaced the final extension rather than appending.
    if let Some(hash) = name.split_once(".bc.bytecode.tmp.").map(|(hash, _)| hash)
        && is_lower_hex(hash, 64)
    {
        return true;
    }
    if let Some(stem) = name.split_once(".ast.ast.zst.tmp").map(|(stem, _)| stem)
        && is_unit_cache_stem(stem)
    {
        return true;
    }

    false
}

/// The unit entries of one cache directory, from one listing of it.
///
/// A machine's shared package directory can hold tens of thousands of files,
/// so listing it again for each unit a run saves was most of a first run.
///
/// Another process can save a unit after the listing. That entry then stays
/// until the unit's next save under a newer listing, or until it ages out.
pub(crate) struct UnitEntries {
    /// Keyed by the file name up to its key: the unit's `scoped_fs_id`, or its
    /// `fs_safe_id` for an entry from before names were scoped to a location.
    by_id: parking_lot::Mutex<ahash::AHashMap<String, Vec<std::path::PathBuf>>>,
}

impl UnitEntries {
    /// List `dir`. A process's first listing of a directory also does its
    /// housekeeping: it removes stale files, as [`prune_stale_cache_files`]
    /// does (never `keep`, the file just written), and abandoned locks.
    pub(crate) fn list(dir: &std::path::Path, keep: &std::path::Path) -> Self {
        static SWEPT: std::sync::LazyLock<parking_lot::Mutex<ahash::AHashSet<std::path::PathBuf>>> =
            std::sync::LazyLock::new(|| parking_lot::Mutex::new(ahash::AHashSet::new()));
        let sweep = SWEPT.lock().insert(dir.to_path_buf());

        let mut by_id = ahash::AHashMap::<String, Vec<std::path::PathBuf>>::new();
        let mut locked_ids = Vec::new();
        let now = std::time::SystemTime::now();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            if sweep && Some(name.as_os_str()) != keep.file_name() && prune_if_stale(&entry, now) {
                continue;
            }
            let name = name.to_string_lossy();
            if let Some(id) = name.strip_suffix(".ast.zst").and_then(unit_id_of_stem) {
                by_id.entry(id.to_string()).or_default().push(entry.path());
            } else if sweep && let Some(id) = name.strip_suffix(".lock") {
                locked_ids.push(id.to_string());
            }
        }

        // A lock whose unit still has an entry is in use, however old it is.
        locked_ids
            .iter()
            .filter(|id| is_scoped_unit_id(id) && !by_id.contains_key(*id))
            .map(|id| dir.join(format!("{id}.lock")))
            .filter(|path| {
                let metadata = std::fs::symlink_metadata(path);
                metadata.as_ref().is_ok_and(|metadata| metadata.len() == 0)
                    && is_stale(metadata, CACHE_PRUNE_AFTER, now)
            })
            .take(MAX_LOCKS_PRUNED)
            .for_each(|path| remove_unheld_lock(&path));

        Self {
            by_id: parking_lot::Mutex::new(by_id),
        }
    }

    /// Drop the generations of one unit that `keep`, just written, supersedes.
    /// Call it holding the unit's lock.
    ///
    /// Time-based pruning only reclaims *abandoned* entries; it does nothing
    /// about churn, where each edit to a unit's sources writes a new key and
    /// strands the previous one. A mutable unit (project sources, or a
    /// `local:` path dependency under active development) can therefore
    /// accumulate hundreds of dead entries long before any of them ages out.
    ///
    /// `scoped_id` names one unit *at one location* (see
    /// `CompilationUnit::scoped_fs_id`), so this never evicts a same-named
    /// unit belonging to another project sharing the directory. Entries under
    /// `legacy_id`, the bare unit name, are unreachable for every project: the
    /// loader derives only scoped names.
    pub(crate) fn supersede(&self, scoped_id: &str, legacy_id: &str, keep: &std::path::Path) {
        let (generations, legacy) = {
            let mut by_id = self.by_id.lock();
            (
                by_id.insert(scoped_id.to_string(), vec![keep.to_path_buf()]),
                by_id.remove(legacy_id),
            )
        };
        for path in generations.into_iter().chain(legacy).flatten() {
            if path != keep && path.is_file() {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// `{unit}-{8 hex location}`, as produced by `CompilationUnit::scoped_fs_id`.
fn is_scoped_unit_id(id: &str) -> bool {
    (id.starts_with("pkg-") || id.starts_with("src-"))
        && id
            .rsplit_once('-')
            .is_some_and(|(_, location)| is_lower_hex(location, 8))
}

/// Remove a lock file unless a process holds it. It is unlinked while locked,
/// and `UnitCache::acquire_file_lock` checks that the file it locked is still
/// the one at the path, so two savers never hold different files.
///
/// Hot writes nothing to its locks: a file with content is somebody else's.
fn remove_unheld_lock(path: &std::path::Path) {
    let Ok(file) = std::fs::File::options().write(true).open(path) else {
        return;
    };
    if file.try_lock().is_ok() {
        let empty = file.metadata().is_ok_and(|metadata| metadata.len() == 0);
        if empty && crate::bundle_extractions::is_file_at_path(&file, path) {
            let _ = std::fs::remove_file(path);
        }
        let _ = file.unlock();
    }
}

fn is_stale(
    metadata: std::io::Result<std::fs::Metadata>,
    max_age: std::time::Duration,
    now: std::time::SystemTime,
) -> bool {
    metadata
        .ok()
        .filter(|metadata| metadata.is_file())
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|mtime| now.duration_since(mtime).ok())
        .is_some_and(|age| age > max_age)
}

/// Best-effort sweep of stale files in a cache directory, called
/// opportunistically after a successful cache save (off any hot path).
///
/// Deletes regular files whose modification time is older than
/// [`CACHE_PRUNE_AFTER`] (or [`CACHE_TMP_PRUNE_AFTER`] for `.tmp*` leftovers),
/// skipping `keep` (the file just written). Errors are ignored — pruning is
/// housekeeping, never correctness.
pub(crate) fn prune_stale_cache_files(dir: &std::path::Path, keep: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        if entry.path() != keep {
            prune_if_stale(&entry, now);
        }
    }
}

/// Remove `entry` if it is a stale file of Hot's cache. Whether it is gone.
fn prune_if_stale(entry: &std::fs::DirEntry, now: std::time::SystemTime) -> bool {
    let name = entry.file_name();
    let name = name.to_string_lossy();
    // Never prune lock files here: they are opened once and their mtime is
    // never refreshed, so an actively used lock would look stale — and
    // deleting one while a process holds its fd splits later lockers
    // onto a fresh inode, silently breaking mutual exclusion.
    //
    // Scope markers are excluded for the same reason: a cache hit touches
    // only the bytecode entry, so an actively used program's marker ages
    // out while its entry stays live. Losing it strands the next
    // superseded generation, which is exactly what the marker prevents.
    // Both are tiny and bounded by distinct units, not by generations.
    if name.ends_with(".lock") || name.ends_with(".current") || !is_managed_cache_file_name(&name) {
        return false;
    }
    let max_age = if name.contains(".tmp") {
        CACHE_TMP_PRUNE_AFTER
    } else {
        CACHE_PRUNE_AFTER
    };
    // One `stat`, of a managed file only, gives both its kind and age.
    is_stale(entry.metadata(), max_age, now) && std::fs::remove_file(entry.path()).is_ok()
}

/// Sets a file's modification time, for tests that age cache files.
#[cfg(test)]
pub(crate) fn set_mtime(
    path: impl AsRef<std::path::Path>,
    time: std::time::SystemTime,
) -> std::io::Result<()> {
    std::fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(time)
}

#[cfg(test)]
mod prune_tests {
    use super::{
        MAX_LOCKS_PRUNED, UnitEntries, is_lower_hex, is_managed_cache_file_name,
        prune_stale_cache_files, set_mtime,
    };
    use std::path::Path;

    const BYTECODE_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn prunes_old_files_keeps_fresh_and_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let old = dir.path().join("pkg-old-0123456789abcdef.ast.zst");
        let fresh = dir.path().join("pkg-fresh-fedcba9876543210.ast.zst");
        let kept = dir.path().join("pkg-kept-1111111111111111.ast.zst");
        let old_tmp = dir.path().join("pkg-x-2222222222222222.ast.zst.tmp.999");
        for f in [&old, &fresh, &kept, &old_tmp] {
            std::fs::write(f, b"x").unwrap();
        }

        // Age `old` past the 30-day fuse and `old_tmp` past the 1-day fuse.
        let days =
            |n: u64| std::time::SystemTime::now() - std::time::Duration::from_secs(n * 24 * 3600);
        set_mtime(&old, days(31)).unwrap();
        set_mtime(&old_tmp, days(2)).unwrap();

        prune_stale_cache_files(dir.path(), &kept);

        assert!(!old.exists(), "31-day-old entry pruned");
        assert!(!old_tmp.exists(), "2-day-old tmp leftover pruned");
        assert!(fresh.exists(), "fresh entry kept");
        assert!(kept.exists(), "just-written entry kept");
    }

    #[test]
    fn keep_file_survives_even_when_old() {
        let dir = tempfile::tempdir().expect("tempdir");
        let kept = dir.path().join(format!("{}.bc.zst", BYTECODE_KEY));
        std::fs::write(&kept, b"x").unwrap();
        set_mtime(
            &kept,
            std::time::SystemTime::now() - std::time::Duration::from_secs(90 * 24 * 3600),
        )
        .unwrap();

        prune_stale_cache_files(dir.path(), &kept);
        assert!(kept.exists(), "the file just written is never pruned");
    }

    #[test]
    fn pruning_never_deletes_unrelated_or_lock_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let keep = dir
            .path()
            .join("std-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef.hsc");
        let managed = dir.path().join(format!("{}.bc.zst", BYTECODE_KEY));
        let unrelated = dir.path().join("customer-data.cache");
        let unrelated_tmp = dir.path().join("notes.tmp");
        let lock = dir.path().join("pkg-old-0123456789abcdef.lock");
        for path in [&keep, &managed, &unrelated, &unrelated_tmp, &lock] {
            std::fs::write(path, b"x").unwrap();
            set_mtime(
                path,
                std::time::SystemTime::now() - std::time::Duration::from_secs(90 * 24 * 3600),
            )
            .unwrap();
        }

        prune_stale_cache_files(dir.path(), &keep);

        assert!(!managed.exists(), "recognized Hot cache entry is pruned");
        assert!(unrelated.exists(), "unrelated file is preserved");
        assert!(unrelated_tmp.exists(), "unrelated temp file is preserved");
        assert!(lock.exists(), "lock file is always preserved");
    }

    #[test]
    fn recognizes_only_hot_managed_cache_patterns() {
        assert!(is_managed_cache_file_name(&format!(
            "{}.bc.zst",
            BYTECODE_KEY
        )));
        assert!(is_managed_cache_file_name(
            "pkg-hot-std-0123456789abcdef.ast.zst"
        ));
        assert!(is_managed_cache_file_name(
            "std-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef.hsc"
        ));
        assert!(!is_managed_cache_file_name("foreign.cache"));
        assert!(!is_managed_cache_file_name("notes.tmp"));
        assert!(!is_managed_cache_file_name("short.bc.zst"));
    }

    /// A live program's scope marker must not age out from under its entry:
    /// cache hits touch only the bytecode file, so an expiring marker would
    /// strand the next superseded generation.
    #[test]
    fn pruning_never_collects_scope_markers_or_locks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let old = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, b"x").unwrap();
            set_mtime(
                &path,
                std::time::SystemTime::now() - std::time::Duration::from_secs(90 * 24 * 3600),
            )
            .unwrap();
            path
        };

        let marker = old(&format!("demo-{}.current", "a".repeat(32)));
        let lock = old(&format!("demo-{}.lock", "a".repeat(32)));
        let entry = old(&format!("{}.bc.zst", "c".repeat(64)));
        let keep = dir.path().join(format!("{}.bc.zst", "d".repeat(64)));
        std::fs::write(&keep, b"x").unwrap();

        prune_stale_cache_files(dir.path(), &keep);

        assert!(marker.exists(), "scope markers must survive the age sweep");
        assert!(lock.exists(), "lock files must survive the age sweep");
        assert!(!entry.exists(), "a stale entry is still collected");
    }

    /// The marker predicate must match the shape `scope_id` produces, not any
    /// file that happens to end in `.current`.
    #[test]
    fn only_scope_shaped_markers_are_managed() {
        let digest = "a".repeat(32);
        assert!(is_managed_cache_file_name(&format!(
            "demo-{digest}.current"
        )));
        assert!(is_managed_cache_file_name(&format!(
            "my_project_2-{digest}.current"
        )));

        assert!(!is_managed_cache_file_name("notes.current"));
        assert!(!is_managed_cache_file_name(&format!(
            "demo-{}.current",
            "a".repeat(31)
        )));
        assert!(!is_managed_cache_file_name(&format!(
            "bad name-{digest}.current"
        )));
        assert!(!is_managed_cache_file_name(&format!("-{digest}.current")));
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// `UnitEntries` against the two directory scans it replaced, which ran
    /// for each unit saved.
    #[test]
    fn one_listing_removes_what_a_scan_per_unit_did() {
        fn scan_per_unit(dir: &Path, scoped_id: &str, legacy_id: &str, keep: &Path) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let name = entry.file_name().into_string().unwrap();
                let superseded = name.starts_with(scoped_id)
                    && name[scoped_id.len()..].starts_with('-')
                    && name.ends_with(".ast.zst")
                    && is_managed_cache_file_name(&name);
                let legacy = name
                    .strip_prefix(legacy_id)
                    .and_then(|rest| rest.strip_prefix('-'))
                    .and_then(|rest| rest.strip_suffix(".ast.zst"))
                    .is_some_and(|key| is_lower_hex(key, 16));
                if (superseded || legacy) && entry.path() != keep && entry.path().is_file() {
                    std::fs::remove_file(entry.path()).unwrap();
                }
            }
        }

        let units = [
            "pkg-lib",
            "pkg-lib-extra",
            "src-src",
            "src-src-1",
            "src-größe",
        ];
        let locations = ["0a0a0a0a", "0b0b0b0b"];
        let keys = ["1111111111111111", "2222222222222222", "3333333333333333"];
        let fill = |dir: &Path| {
            for unit in units {
                for key in keys {
                    std::fs::write(dir.join(format!("{unit}-{key}.ast.zst")), b"x").unwrap();
                    for location in locations {
                        let id = format!("{unit}-{location}");
                        std::fs::write(dir.join(format!("{id}-{key}.ast.zst")), b"x").unwrap();
                        std::fs::write(dir.join(format!("{id}.lock")), b"").unwrap();
                    }
                }
            }
            for other in [
                "notes.ast.zst",
                "pkg-lib-0a0a0a0a-1111111111111111.ast.zst.tmp",
                "pkg-lib-0a0a0a0a-short.ast.zst",
                "pkg-lib-0a0a0a0a.ast.zst",
                "lib-0a0a0a0a-1111111111111111.ast.zst",
            ] {
                std::fs::write(dir.join(other), b"x").unwrap();
            }
            std::fs::create_dir(dir.join("src-src-0a0a0a0a-4444444444444444.ast.zst")).unwrap();
        };

        // Save every unit but the last at the first location: one whose entry
        // is among the files listed, one whose entry is written after that.
        let (expected, actual) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fill(expected.path());
        fill(actual.path());
        let mut entries = None;
        for unit in &units[..units.len() - 1] {
            let scoped_id = format!("{unit}-0a0a0a0a");
            for key in ["2222222222222222", "5555555555555555"] {
                let saved = format!("{scoped_id}-{key}.ast.zst");
                let keep = expected.path().join(&saved);
                std::fs::write(&keep, b"new").unwrap();
                scan_per_unit(expected.path(), &scoped_id, unit, &keep);

                let keep = actual.path().join(&saved);
                std::fs::write(&keep, b"new").unwrap();
                entries
                    .get_or_insert_with(|| UnitEntries::list(actual.path(), &keep))
                    .supersede(&scoped_id, unit, &keep);
                assert_eq!(names(actual.path()), names(expected.path()), "{saved}");
            }
        }
    }

    /// A unit's lock goes once the unit has no entry and has gone unused for
    /// as long as an entry may. Never while a process holds it, and never a
    /// file with content, which Hot didn't write.
    #[test]
    fn first_listing_removes_only_abandoned_unit_locks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let write_content = |name: &str, content: &str, days: u64| {
            let path = dir.path().join(name);
            std::fs::write(&path, content).unwrap();
            let age = std::time::Duration::from_secs(days * 24 * 3600);
            set_mtime(&path, std::time::SystemTime::now() - age).unwrap();
            path
        };
        let write = |name: &str, days: u64| write_content(name, "", days);
        let abandoned = write("src-gone-0a0a0a0a.lock", 31);
        let expired = write("src-old-0a0a0a0a-1111111111111111.ast.zst", 31);
        let expired_lock = write("src-old-0a0a0a0a.lock", 31);
        write("src-live-0a0a0a0a-1111111111111111.ast.zst", 1);
        let live = write("src-live-0a0a0a0a.lock", 90);
        let young = write("src-young-0a0a0a0a.lock", 29);
        let held = write("src-held-0a0a0a0a.lock", 90);
        let foreign = write("mine-0a0a0a0a.lock", 90);
        let unscoped = write("pkg-lib.lock", 90);
        let content = write_content("src-notes-deadbeef.lock", "not a lock", 90);

        let holder = std::fs::File::open(&held).unwrap();
        holder.lock().unwrap();
        let saved = write("pkg-lib-0a0a0a0a-1111111111111111.ast.zst", 0);
        UnitEntries::list(dir.path(), &saved);

        for path in [&abandoned, &expired, &expired_lock] {
            assert!(!path.exists(), "{} is abandoned", path.display());
        }
        for path in [&live, &young, &held, &foreign, &unscoped, &content] {
            assert!(path.exists(), "{} must stay", path.display());
        }

        // Housekeeping is once per directory per process.
        let abandoned = write("src-gone-0a0a0a0a.lock", 31);
        UnitEntries::list(dir.path(), &saved);
        assert!(abandoned.exists());
    }

    #[test]
    fn one_listing_removes_a_bounded_number_of_locks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(31 * 24 * 3600);
        for i in 0..MAX_LOCKS_PRUNED + 5 {
            let path = dir.path().join(format!("src-src-{i:08x}.lock"));
            std::fs::write(&path, b"").unwrap();
            set_mtime(&path, old).unwrap();
        }
        UnitEntries::list(dir.path(), &dir.path().join("saved"));
        assert_eq!(names(dir.path()).len(), 5);
    }
}
