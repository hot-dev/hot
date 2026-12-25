//! SQLite connection tuning and periodic maintenance (WAL checkpoint, incremental vacuum).

use crate::val::Val;
use chrono::{DateTime, Utc};
use sqlx::Row;
use sqlx::sqlite::SqliteConnection;
use sqlx::{Executor, SqlitePool};

/// SQL for "`column` is at or after a cutoff". Bind [`since_binds`] for its two
/// placeholders.
///
/// SQLite timestamp columns hold text in two shapes: `YYYY-MM-DD HH:MM:SS` from
/// a `CURRENT_TIMESTAMP` default and RFC 3339 with a `T` from an explicit bind.
/// Compared as text, a `T` row sorts after every space-separated time on its
/// day, so the exact cutoff goes through `julianday`. The date-only bound comes
/// first because it is correct for both shapes as text and can use an index.
pub(crate) fn since_clause(column: &str) -> String {
    format!("{column} >= ? AND julianday({column}) >= julianday(?)")
}

/// The date-only and exact bounds of [`since_clause`], in placeholder order.
pub(crate) fn since_binds(cutoff: DateTime<Utc>) -> [String; 2] {
    [
        cutoff.format("%Y-%m-%d").to_string(),
        cutoff.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
    ]
}

/// Tunable SQLite PRAGMA settings applied on every pool connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlitePragmaConfig {
    /// Page cache size in KiB (`PRAGMA cache_size = -N`). 0 leaves SQLite default.
    pub cache_size_kb: i64,
    /// Memory-map up to this many bytes of the database file. 0 disables mmap.
    pub mmap_size_bytes: i64,
    /// Auto-checkpoint after this many WAL pages (`PRAGMA wal_autocheckpoint`).
    pub wal_autocheckpoint_pages: i64,
    /// Soft WAL size cap in KiB during checkpoint (`PRAGMA journal_size_limit`).
    pub journal_size_limit_kb: i64,
    /// `PRAGMA synchronous` level: `normal`, `full`, or `off`.
    pub synchronous: String,
    /// `PRAGMA temp_store`: `memory`, `file`, or `default`.
    pub temp_store: String,
    /// `PRAGMA auto_vacuum`: `incremental` or `none`.
    pub auto_vacuum: String,
    /// Pages to reclaim per maintenance run (`PRAGMA incremental_vacuum(N)`). 0 skips.
    pub maintenance_incremental_vacuum_pages: i64,
    /// Whether daily maintenance runs `PRAGMA wal_checkpoint(TRUNCATE)`.
    pub maintenance_wal_checkpoint: bool,
}

impl Default for SqlitePragmaConfig {
    fn default() -> Self {
        Self {
            cache_size_kb: 65_536,
            mmap_size_bytes: 268_435_456,
            wal_autocheckpoint_pages: 4_000,
            journal_size_limit_kb: 65_536,
            synchronous: "normal".to_string(),
            temp_store: "memory".to_string(),
            auto_vacuum: "incremental".to_string(),
            maintenance_incremental_vacuum_pages: 1_000,
            maintenance_wal_checkpoint: true,
        }
    }
}

impl SqlitePragmaConfig {
    pub fn from_conf(conf: &Val) -> Self {
        let defaults = Self::default();
        Self {
            cache_size_kb: conf
                .get_int_or_default("db.sqlite.cache-size-kb", defaults.cache_size_kb),
            mmap_size_bytes: conf
                .get_int_or_default("db.sqlite.mmap-size-bytes", defaults.mmap_size_bytes),
            wal_autocheckpoint_pages: conf.get_int_or_default(
                "db.sqlite.wal-autocheckpoint-pages",
                defaults.wal_autocheckpoint_pages,
            ),
            journal_size_limit_kb: conf.get_int_or_default(
                "db.sqlite.journal-size-limit-kb",
                defaults.journal_size_limit_kb,
            ),
            synchronous: conf
                .get_str_or_default("db.sqlite.synchronous", &defaults.synchronous)
                .to_ascii_lowercase(),
            temp_store: conf
                .get_str_or_default("db.sqlite.temp-store", &defaults.temp_store)
                .to_ascii_lowercase(),
            auto_vacuum: conf
                .get_str_or_default("db.sqlite.auto-vacuum", &defaults.auto_vacuum)
                .to_ascii_lowercase(),
            maintenance_incremental_vacuum_pages: conf.get_int_or_default(
                "db.sqlite.maintenance.incremental-vacuum-pages",
                defaults.maintenance_incremental_vacuum_pages,
            ),
            maintenance_wal_checkpoint: conf.get_bool_or_default(
                "db.sqlite.maintenance.wal-checkpoint",
                defaults.maintenance_wal_checkpoint,
            ),
        }
    }

    /// Apply baseline connection pragmas plus optional performance tuning.
    pub async fn apply(&self, conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
        conn.execute("PRAGMA journal_mode = WAL;").await?;
        conn.execute("PRAGMA busy_timeout = 30000;").await?;
        conn.execute("PRAGMA foreign_keys = ON;").await?;

        if self.cache_size_kb > 0 {
            conn.execute(sqlx::AssertSqlSafe(format!(
                "PRAGMA cache_size = -{};",
                self.cache_size_kb
            )))
            .await?;
        }
        if self.mmap_size_bytes > 0 {
            conn.execute(sqlx::AssertSqlSafe(format!(
                "PRAGMA mmap_size = {};",
                self.mmap_size_bytes
            )))
            .await?;
        }
        if self.wal_autocheckpoint_pages > 0 {
            conn.execute(sqlx::AssertSqlSafe(format!(
                "PRAGMA wal_autocheckpoint = {};",
                self.wal_autocheckpoint_pages
            )))
            .await?;
        }
        if self.journal_size_limit_kb > 0 {
            // PRAGMA journal_size_limit takes bytes; config is KiB.
            conn.execute(sqlx::AssertSqlSafe(format!(
                "PRAGMA journal_size_limit = {};",
                self.journal_size_limit_kb.saturating_mul(1024)
            )))
            .await?;
        }

        let synchronous = match self.synchronous.as_str() {
            "off" => "OFF",
            "full" => "FULL",
            "extra" => "EXTRA",
            _ => "NORMAL",
        };
        conn.execute(sqlx::AssertSqlSafe(format!(
            "PRAGMA synchronous = {};",
            synchronous
        )))
        .await?;

        let temp_store = match self.temp_store.as_str() {
            "file" => "FILE",
            "default" => "DEFAULT",
            _ => "MEMORY",
        };
        conn.execute(sqlx::AssertSqlSafe(format!(
            "PRAGMA temp_store = {};",
            temp_store
        )))
        .await?;

        let auto_vacuum = match self.auto_vacuum.as_str() {
            "incremental" => "INCREMENTAL",
            _ => "NONE",
        };
        conn.execute(sqlx::AssertSqlSafe(format!(
            "PRAGMA auto_vacuum = {};",
            auto_vacuum
        )))
        .await?;

        tracing::debug!(
            cache_size_kb = self.cache_size_kb,
            mmap_size_bytes = self.mmap_size_bytes,
            wal_autocheckpoint_pages = self.wal_autocheckpoint_pages,
            journal_size_limit_kb = self.journal_size_limit_kb,
            synchronous,
            temp_store,
            auto_vacuum,
            "SQLite connection pragmas applied"
        );
        Ok(())
    }
}

/// Result of a SQLite maintenance pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SqliteMaintenanceStats {
    pub wal_checkpoint_busy: i64,
    pub wal_checkpoint_log_pages: i64,
    pub wal_checkpointed_pages: i64,
    pub incremental_vacuum_pages_freed: i64,
}

/// Run WAL checkpoint and optional incremental vacuum. Safe to call from the
/// daily maintenance worker; no-ops individual steps when disabled in config.
pub async fn run_maintenance(
    pool: &SqlitePool,
    conf: &Val,
) -> Result<SqliteMaintenanceStats, String> {
    let config = SqlitePragmaConfig::from_conf(conf);
    let mut stats = SqliteMaintenanceStats::default();

    if config.maintenance_wal_checkpoint {
        let row = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE);")
            .fetch_one(pool)
            .await
            .map_err(|e| format!("wal_checkpoint failed: {e}"))?;
        stats.wal_checkpoint_busy = row.try_get(0).unwrap_or(0);
        stats.wal_checkpoint_log_pages = row.try_get(1).unwrap_or(0);
        stats.wal_checkpointed_pages = row.try_get(2).unwrap_or(0);
    }

    if config.maintenance_incremental_vacuum_pages > 0 {
        let pages = config.maintenance_incremental_vacuum_pages;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "PRAGMA incremental_vacuum({pages});"
        )))
        .execute(pool)
        .await
        .map_err(|e| format!("incremental_vacuum failed: {e}"))?;
        stats.incremental_vacuum_pages_freed = pages;
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    /// Runs, tasks and streams of two ages on each side of a one-hour cutoff,
    /// in both shapes their timestamps are stored in.
    #[tokio::test]
    async fn a_time_range_reads_both_stored_timestamp_shapes() {
        use crate::db::{
            agent::AgentStats,
            run::{Run, RunScope},
            stream::StreamSummary,
            task::Task,
        };
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        // Noon, so that every row and the cutoff fall on one day.
        let noon = Utc::now()
            .date_naive()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc();
        let cutoff = noon - chrono::Duration::minutes(60);
        for table in ["run", "stream"] {
            sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
                .execute(pool)
                .await
                .unwrap();
        }
        for (minutes, rfc3339) in [(30, true), (30, false), (90, true), (90, false)] {
            let at = noon - chrono::Duration::minutes(minutes);
            let at = if rfc3339 {
                at.to_rfc3339()
            } else {
                at.format("%Y-%m-%d %H:%M:%S").to_string()
            };
            let id = uuid::Uuid::now_v7();
            sqlx::query(
                "INSERT INTO stream (stream_id, env_id, started_at, last_activity_at, created_at) \
                 VALUES (?1, ?2, ?3, ?3, ?3)",
            )
            .bind(id)
            .bind(data.env_id)
            .bind(&at)
            .execute(pool)
            .await
            .unwrap();
            Run::insert_run(
                &db,
                &id,
                &data.env_id,
                &id,
                Some(&data.build_id),
                crate::db::run::RunType::Call.as_id(),
                None,
                &data.user_id,
                None,
                None,
            )
            .await
            .unwrap();
            sqlx::query(
                "UPDATE run SET start_time = ?, agent_type = '::demo/Agent' WHERE run_id = ?",
            )
            .bind(&at)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
            Task::insert(
                &db,
                &id,
                &data.env_id,
                &id,
                &data.build_id,
                None,
                "::demo/work",
                None,
                None,
                "code",
                60_000,
                None,
            )
            .await
            .unwrap();
            sqlx::query("UPDATE task SET created_at = ? WHERE task_id = ?")
                .bind(&at)
                .bind(id)
                .execute(pool)
                .await
                .unwrap();
        }
        let (env, since) = (&data.env_id, Some(cutoff));
        let scope = RunScope::default;
        let runs =
            Run::get_filtered_runs_by_env(&db, env, None, None, since, scope(), None, None, None);
        assert_eq!(runs.await.unwrap().len(), 2);
        let count = Run::get_filtered_count_by_env(&db, env, None, None, since, scope(), None);
        assert_eq!(count.await.unwrap(), 2);
        let charts = [
            Run::get_run_type_chart_data_with_interval_filters(&db, env, since, "day", &["call"])
                .await
                .unwrap(),
            Run::get_run_status_chart_data_with_interval_filters(
                &db,
                env,
                since,
                "day",
                &["running"],
            )
            .await
            .unwrap(),
            Run::get_run_type_chart_data_with_cross_filters(
                &db,
                env,
                None,
                since,
                "day",
                &["call"],
                &["running"],
            )
            .await
            .unwrap(),
            Run::get_run_status_chart_data_with_cross_filters(
                &db,
                env,
                None,
                since,
                "day",
                &["running"],
                &["call"],
            )
            .await
            .unwrap(),
        ];
        for chart in charts {
            let total: i64 = chart.values().flat_map(|counts| counts.values()).sum();
            assert_eq!(total, 2, "{chart:?}");
        }
        let streams =
            StreamSummary::get_streams_by_env_filtered(&db, env, None, since, None, None, None);
        assert_eq!(streams.await.unwrap().len(), 2);
        let count = StreamSummary::get_count_by_env_filtered(&db, env, None, since, None);
        assert_eq!(count.await.unwrap(), 2);
        let tasks = Task::get_filtered_by_env(&db, env, None, None, since, None, 10, 0);
        assert_eq!(tasks.await.unwrap().len(), 2);
        let count = Task::get_filtered_count_by_env(&db, env, None, None, since, None);
        assert_eq!(count.await.unwrap(), 2);

        sqlx::query(
            "INSERT INTO agent (agent_id, build_id, env_id, type_name, namespace) \
             VALUES (?, ?, ?, 'Agent', '::demo')",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(data.build_id)
        .bind(data.env_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("UPDATE build SET deployed = 1, runtime_status = 'ready' WHERE build_id = ?")
            .bind(data.build_id)
            .execute(pool)
            .await
            .unwrap();
        let health = AgentStats::get_per_agent_health(&db, env, since, None).await;
        assert_eq!(health.unwrap()[0].total_runs, 2);
    }

    /// The windows and counts that keep a run by its age, type and status.
    #[tokio::test]
    async fn run_counts_leave_out_task_runs_and_older_ones() {
        use crate::db::{
            agent::AgentStats,
            run::{Run, RunScope, RunType},
        };
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("DELETE FROM run").execute(pool).await.unwrap();
        // (minutes ago, status, type): inside and outside a 24-hour window.
        let runs = [
            (1, 2, RunType::Call),
            (23 * 60 + 58, 3, RunType::Event),
            (24 * 60 + 2, 2, RunType::Event),
            (30 * 60, 4, RunType::Call),
            (5, 2, RunType::Task),
            (6, 1, RunType::Task),
        ];
        for rfc3339 in [true, false] {
            for (minutes, status, run_type) in &runs {
                let at = Utc::now() - chrono::Duration::minutes(*minutes);
                let at = if rfc3339 {
                    at.to_rfc3339()
                } else {
                    at.format("%Y-%m-%d %H:%M:%S").to_string()
                };
                sqlx::query(
                    "INSERT INTO run (run_id, env_id, stream_id, build_id, run_type_id, start_time, stop_time, status_id, agent_type) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, '::demo/Agent')",
                )
                .bind(uuid::Uuid::now_v7())
                .bind(data.env_id)
                .bind(data.stream_id)
                .bind(data.build_id)
                .bind(run_type.as_id())
                .bind(at)
                .bind(*status as i16)
                .execute(pool)
                .await
                .unwrap();
            }
        }

        let env = &data.env_id;
        let stats = AgentStats::get_agent_run_stats(&db, env, "::demo/Agent", 24)
            .await
            .unwrap();
        assert_eq!((stats.total_runs, stats.ok_runs, stats.err_runs), (8, 4, 2));
        let stats = AgentStats::get_agent_run_stats(&db, env, "::demo/Other", 24)
            .await
            .unwrap();
        assert_eq!((stats.total_runs, stats.avg_duration_ms), (0, None));

        let counts = Run::get_all_status_counts_by_env(&db, env).await.unwrap();
        assert_eq!(
            [
                counts.total,
                counts.running,
                counts.succeeded,
                counts.failed,
                counts.cancelled
            ],
            [8, 0, 4, 2, 2]
        );
        let count = async |project: Option<&uuid::Uuid>,
                           statuses: Option<&[&str]>,
                           search: Option<&str>| {
            let scope = RunScope {
                project_id: project,
                ..RunScope::default()
            };
            Run::get_filtered_count_by_env(&db, env, statuses, None, None, scope, search)
                .await
                .unwrap()
        };
        let (project, other) = (Some(&data.project_id), uuid::Uuid::now_v7());
        assert_eq!(count(None, None, None).await, 8);
        assert_eq!(count(None, Some(&["failed"][..]), None).await, 2);
        assert_eq!(count(project, None, None).await, 8);
        assert_eq!(count(Some(&other), None, None).await, 0);
        // The search reads the project's name.
        assert_eq!(count(None, None, Some("test-proj")).await, 8);
        assert_eq!(count(project, None, Some("test-proj")).await, 8);
        assert_eq!(count(None, None, Some("nothing-like-it")).await, 0);
    }

    #[test]
    fn test_from_conf_defaults() {
        let conf = Val::map_empty();
        let cfg = SqlitePragmaConfig::from_conf(&conf);
        assert_eq!(cfg.cache_size_kb, 65_536);
        assert_eq!(cfg.mmap_size_bytes, 268_435_456);
        assert_eq!(cfg.wal_autocheckpoint_pages, 4_000);
        assert!(cfg.maintenance_wal_checkpoint);
    }

    #[tokio::test]
    async fn test_apply_pragmas_on_memory_db() {
        let cfg = SqlitePragmaConfig::default();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .after_connect({
                let cfg = cfg.clone();
                move |conn, _meta| {
                    let cfg = cfg.clone();
                    Box::pin(async move {
                        cfg.apply(conn).await?;
                        Ok(())
                    })
                }
            })
            .connect("sqlite::memory:")
            .await
            .unwrap();

        let cache_size: i64 = sqlx::query_scalar("PRAGMA cache_size;")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(cache_size, -65_536);

        let temp_store: i64 = sqlx::query_scalar("PRAGMA temp_store;")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(temp_store, 2); // MEMORY
    }

    #[tokio::test]
    async fn test_run_maintenance_on_memory_db() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO t (v) VALUES ('x');")
            .execute(&pool)
            .await
            .unwrap();

        run_maintenance(&pool, &Val::map_empty())
            .await
            .expect("maintenance should succeed");
    }
}
