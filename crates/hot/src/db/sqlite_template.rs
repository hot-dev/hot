//! A cached copy of a freshly migrated SQLite database. `hot test` creates a
//! private database on every run, and applying every migration to it was most
//! of a small project's run.

use super::{DatabaseError, DatabaseType};
use crate::hasher::{CacheKeyBuilder, CacheType, HotHasher};
use crate::lang::cache;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Create the SQLite database `path`, which must not exist, with every
/// migration applied. The first call for a set of migrations applies them and
/// saves the result under `cache_dir`; later ones copy that. The cache is
/// never required: a missing, damaged or unwritable one costs the migrations.
pub async fn create_migrated(path: &Path, cache_dir: &Path) -> Result<(), DatabaseError> {
    let template = DatabaseType::Sqlite
        .migration_dir()
        .ok()
        .and_then(|migrations| template_name(&migrations))
        .map(|name| cache_dir.join(name));
    if let Some(template) = &template
        && copy_template(template, path)
    {
        return Ok(());
    }
    let conf = crate::val!({
        "db": {
            "uri": format!("sqlite:{}", path.display()),
            "schema": super::DEFAULT_DB_SCHEMA,
        }
    });
    super::run_migrations(&conf).await?;
    if let Some(template) = &template
        && let Err(error) = save_template(path, template)
    {
        tracing::debug!("Not caching the migrated database: {error}");
    }
    Ok(())
}

/// Derived from the migrations' contents and the build that applies them.
fn template_name(migrations: &Path) -> Option<String> {
    let mut hashes = Vec::new();
    for entry in std::fs::read_dir(migrations).ok()? {
        let entry = entry.ok()?;
        hashes.push((
            entry.file_name().to_string_lossy().into_owned(),
            HotHasher::hash_content(&std::fs::read(entry.path()).ok()?),
        ));
    }
    let key = CacheKeyBuilder::new(CacheType::SqliteTemplate)
        .with_file_hashes(&hashes)
        .finalize();
    Some(format!("{key}.{}", CacheType::SqliteTemplate.extension()))
}

/// Whether `path` now is a copy of the template.
fn copy_template(template: &Path, path: &Path) -> bool {
    let Ok(compressed) = std::fs::read(template) else {
        return false;
    };
    // Decoding also verifies the checksum that `save_template` adds.
    let database = match zstd::decode_all(compressed.as_slice()) {
        Ok(database) if database.starts_with(b"SQLite format 3\0") => database,
        _ => {
            cache::remove_invalid_cache_entry(template);
            return false;
        }
    };
    if let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    if let Err(error) = std::fs::write(path, database) {
        tracing::debug!("Could not copy the migrated database: {error}");
        let _ = std::fs::remove_file(path);
        return false;
    }
    cache::touch_cache_entry(template);
    true
}

fn save_template(path: &Path, template: &Path) -> std::io::Result<()> {
    // Closing the last connection moves the WAL into the database and removes
    // it. While one is there, the database file alone is not all of it.
    if Path::new(&format!("{}-wal", path.display())).exists() {
        return Err(std::io::Error::other("its WAL is not checkpointed"));
    }
    let mut encoder = zstd::Encoder::new(Vec::new(), 3)?;
    encoder.include_checksum(true)?;
    encoder.write_all(&std::fs::read(path)?)?;
    let compressed = encoder.finish()?;

    let dir = template.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    // A name of its own, so that runs saving at once don't write into one file.
    let temporary = PathBuf::from(format!(
        "{}.tmp.{}",
        template.display(),
        uuid::Uuid::now_v7().simple()
    ));
    if let Err(error) =
        std::fs::write(&temporary, compressed).and_then(|()| std::fs::rename(&temporary, template))
    {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    cache::prune_stale_cache_files(dir, template);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Row;

    /// Everything in a database but when its migrations ran.
    async fn contents(path: &Path) -> Vec<String> {
        let pool = sqlx::SqlitePool::connect(&format!("sqlite:{}", path.display()))
            .await
            .unwrap();
        let mut all = Vec::new();
        for pragma in ["journal_mode", "auto_vacuum", "page_size", "user_version"] {
            let row = sqlx::query(sqlx::AssertSqlSafe(format!("PRAGMA {pragma}")))
                .fetch_one(&pool)
                .await
                .unwrap();
            let value: String = row.try_get(0).unwrap_or_else(|_| {
                let number: i64 = row.get(0);
                number.to_string()
            });
            all.push(format!("{pragma}={value}"));
        }
        let objects: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT type, name, coalesce(sql, '') FROM sqlite_master ORDER BY type, name",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        for (kind, name, sql) in &objects {
            all.push(format!("{kind} {name}: {sql}"));
            if kind != "table" {
                continue;
            }
            let columns: Vec<String> =
                sqlx::query_scalar("SELECT name FROM pragma_table_xinfo(?) ORDER BY cid")
                    .bind(name)
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            let values = columns
                .iter()
                .filter(|column| !["installed_on", "execution_time"].contains(&column.as_str()))
                .map(|column| format!("quote(\"{column}\")"))
                .collect::<Vec<_>>()
                .join(" || ',' || ");
            let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT {values} FROM \"{name}\" ORDER BY 1"
            )))
            .fetch_all(&pool)
            .await
            .unwrap();
            all.extend(rows.into_iter().map(|row| format!("{name} row: {row}")));
        }
        pool.close().await;
        all
    }

    /// Only a migrated database has had its migrator's lock file.
    fn was_migrated(path: &Path) -> bool {
        Path::new(&format!("{}.migrate.lock", path.display())).exists()
    }

    fn cached(cache: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(cache)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    #[tokio::test]
    async fn a_copy_equals_a_migrated_database() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let [first, second, third] =
            ["1.db", "2.db", "3.db"].map(|name| dir.path().join("dbs").join(name));

        create_migrated(&first, &cache).await.unwrap();
        create_migrated(&second, &cache).await.unwrap();
        assert!(was_migrated(&first));
        assert!(!was_migrated(&second), "the second run should copy");
        let migrated = contents(&first).await;
        assert!(migrated.iter().any(|line| line.starts_with("table run:")));
        assert_eq!(contents(&second).await, migrated);
        let state = super::super::sqlite_migration_state(&format!("sqlite:{}", second.display()))
            .await
            .unwrap();
        assert!(state.pending.is_empty() && state.conflict().is_none());

        // What a run writes stays in its own copy.
        let pool = sqlx::SqlitePool::connect(&format!("sqlite:{}", second.display()))
            .await
            .unwrap();
        sqlx::query("DELETE FROM run_status")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        create_migrated(&third, &cache).await.unwrap();
        assert!(!was_migrated(&third));
        assert_eq!(contents(&third).await, migrated);
    }

    #[tokio::test]
    async fn a_damaged_template_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        create_migrated(&dir.path().join("first.db"), &cache)
            .await
            .unwrap();
        let expected = contents(&dir.path().join("first.db")).await;
        let [template]: [PathBuf; 1] = cached(&cache).try_into().unwrap();
        let good = std::fs::read(&template).unwrap();

        let mut flipped = good.clone();
        flipped[good.len() / 2] ^= 0x40;
        let damaged = [
            Vec::new(),
            good[..good.len() / 2].to_vec(),
            flipped,
            b"not a template".to_vec(),
            zstd::encode_all(&b"not a database"[..], 3).unwrap(),
        ];
        for (i, damaged) in damaged.into_iter().enumerate() {
            std::fs::write(&template, damaged).unwrap();
            let path = dir.path().join(format!("damaged-{i}.db"));
            create_migrated(&path, &cache).await.unwrap();
            assert!(was_migrated(&path), "damaged template {i} was used");
            assert_eq!(contents(&path).await, expected);

            let path = dir.path().join(format!("replaced-{i}.db"));
            create_migrated(&path, &cache).await.unwrap();
            assert!(!was_migrated(&path), "template {i} was not replaced");
        }
    }

    #[tokio::test]
    async fn an_unusable_cache_costs_only_the_migrations() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        std::fs::write(&cache, "not a directory").unwrap();
        for name in ["1.db", "2.db"] {
            let path = dir.path().join(name);
            create_migrated(&path, &cache).await.unwrap();
            assert!(was_migrated(&path));
        }
        assert_eq!(std::fs::read(&cache).unwrap(), b"not a directory");
    }

    #[tokio::test]
    async fn runs_that_start_at_once_share_one_template() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let paths: Vec<PathBuf> = (0..6).map(|i| dir.path().join(format!("{i}.db"))).collect();
        for result in
            futures::future::join_all(paths.iter().map(|path| create_migrated(path, &cache))).await
        {
            result.unwrap();
        }
        let expected = contents(&paths[0]).await;
        for path in &paths[1..] {
            assert_eq!(contents(path).await, expected);
        }
        assert_eq!(cached(&cache).len(), 1, "{:?}", cached(&cache));
    }

    #[test]
    fn any_change_to_the_migrations_names_another_template() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, sql: &str| std::fs::write(dir.path().join(name), sql).unwrap();
        let name = || template_name(dir.path()).unwrap();
        write("001_a.sql", "create table a (id);");
        let original = name();
        assert_eq!(name(), original);
        assert!(cache::is_managed_cache_file_name(&original));

        write("001_a.sql", "create table a (id, name);");
        let edited = name();
        write("001_a.sql", "create table a (id);");
        write("002_b.sql", "create table b (id);");
        let added = name();
        std::fs::rename(dir.path().join("002_b.sql"), dir.path().join("003_b.sql")).unwrap();
        let renamed = name();
        let names = std::collections::HashSet::from([original, edited, added, renamed]);
        assert_eq!(names.len(), 4);
        assert!(template_name(&dir.path().join("missing")).is_none());
    }
}
