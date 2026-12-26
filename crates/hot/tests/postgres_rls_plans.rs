//! Plans of Hot's hot-path statements under RLS, as the restricted runtime
//! login sees them. Run against a dedicated PostgreSQL database with
//! HOT_TEST_POSTGRES_URI set to a privileged fixture connection. This is its
//! own test binary because granting on the schema races the RLS isolation
//! test's grants ("tuple concurrently updated") when both run at once.

use hot::db::{self, DatabaseScope, ScopedPgPool};
use sqlx::{Executor, postgres::PgPoolOptions};
use std::time::Duration;
use uuid::Uuid;

struct TestRoleCleanup {
    options: sqlx::postgres::PgConnectOptions,
    role: String,
}
impl Drop for TestRoleCleanup {
    fn drop(&mut self) {
        let options = self.options.clone();
        let role = self.role.clone();
        let _ = std::thread::spawn(move || {
            if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                runtime.block_on(async {
                    let cleanup = async {
                        if let Ok(pool) = PgPoolOptions::new()
                            .max_connections(1)
                            .connect_with(options)
                            .await
                        {
                            let _ = pool
                                .execute(sqlx::AssertSqlSafe(format!("DROP OWNED BY {role}")))
                                .await;
                            let _ = pool
                                .execute(sqlx::AssertSqlSafe(format!("DROP ROLE IF EXISTS {role}")))
                                .await;
                            pool.close().await;
                        }
                    };
                    let _ = tokio::time::timeout(Duration::from_secs(10), cleanup).await;
                });
            }
        })
        .join();
    }
}

/// Root-organization joins must stay probes of the org key under RLS.
/// PostgreSQL won't push a COALESCE root key through the policies' security
/// barrier, so each admission check and scheduler poll that joins on one
/// reads the whole org table.
#[tokio::test]
async fn hot_path_statements_keep_their_plans_under_rls() -> Result<(), Box<dyn std::error::Error>>
{
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        eprintln!("skipping PostgreSQL RLS test: HOT_TEST_POSTGRES_URI not set");
        return Ok(());
    };
    db::run_migrations(&hot::val!({"uri": admin_uri.clone(), "rls": {"enforce": false}})).await?;
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&admin_uri)
        .await?;
    let role = format!("hot_rls_plan_{}", Uuid::new_v4().simple());
    let password = Uuid::new_v4().simple().to_string();
    admin.execute(sqlx::AssertSqlSafe(format!("CREATE ROLE {role} LOGIN PASSWORD '{password}' NOSUPERUSER NOBYPASSRLS NOINHERIT NOCREATEDB NOCREATEROLE"))).await?;
    let _role_cleanup = TestRoleCleanup {
        options: admin.connect_options().as_ref().clone(),
        role: role.clone(),
    };
    for grant in [
        format!("GRANT USAGE ON SCHEMA hot TO {role}"),
        format!("GRANT SELECT ON ALL TABLES IN SCHEMA hot TO {role}"),
        // EXPLAIN of an UPDATE needs the privilege to run it.
        format!("GRANT UPDATE ON hot.blob_ref TO {role}"),
    ] {
        admin.execute(sqlx::AssertSqlSafe(grant)).await?;
    }
    let mut runtime_url = url::Url::parse(&admin_uri)?;
    runtime_url
        .set_username(&role)
        .map_err(|_| "invalid fixture URL")?;
    runtime_url
        .set_password(Some(&password))
        .map_err(|_| "invalid fixture URL")?;
    // With sequential scans priced out, the planner reads the whole table
    // through an index instead when the join can't bound the scan.
    let raw = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|conn, _| {
            Box::pin(async move {
                conn.execute("SET search_path = hot, public; SET enable_seqscan = off")
                    .await?;
                Ok(())
            })
        })
        .connect(runtime_url.as_str())
        .await?;
    let scheduler = ScopedPgPool::new(raw.clone()).with_scope(DatabaseScope::Maintenance {
        operation: db::MaintenanceOperation::Scheduler,
        org_id: None,
    });
    let plan = |root: &'static str| {
        let scheduler = scheduler.clone();
        async move {
            let lines: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "EXPLAIN SELECT e.active AND o.active AND r.active FROM env e \
                 JOIN org o ON o.org_id = e.org_id JOIN org r ON r.org_id = {root} \
                 WHERE e.env_id = $1"
            )))
            .bind(Uuid::new_v4())
            .fetch_all(&scheduler)
            .await?;
            Ok::<_, sqlx::Error>(lines.join("\n"))
        }
    };
    // Scans of org that no index condition bounds read every organization.
    let unbounded_org_scans = |plan: &str| {
        let lines: Vec<&str> = plan.lines().collect();
        (0..lines.len())
            .filter(|&i| {
                lines[i].contains(" on org ")
                    && !lines[i + 1..]
                        .iter()
                        .take_while(|line| !line.contains("->"))
                        .any(|line| line.contains("Index Cond"))
            })
            .count()
    };
    let case =
        plan("CASE WHEN o.parent_org_id IS NULL THEN o.org_id ELSE o.parent_org_id END").await?;
    assert_eq!(unbounded_org_scans(&case), 0, "{case}");
    let coalesce = plan("COALESCE(o.parent_org_id, o.org_id)").await?;
    assert!(
        unbounded_org_scans(&coalesce) > 0,
        "COALESCE is bounded under RLS now; this test no longer guards anything:\n{coalesce}"
    );
    // Counting an account's traces reads the environment index alone, never
    // the trace heap, which is most of a large database.
    let lines: Vec<String> = sqlx::query_scalar(
        "EXPLAIN SELECT COUNT(*)::bigint, MIN(c.start_time) FROM call c \
         WHERE c.env_id = ANY($1) AND c.start_time > NOW() - ($2 || ' days')::interval",
    )
    .bind(vec![Uuid::new_v4()])
    .bind("30")
    .fetch_all(&scheduler)
    .await?;
    let call_plan = lines.join("\n");
    assert!(
        call_plan.contains("Index Only Scan using call_env_start_time_size_idx"),
        "{call_plan}"
    );
    // So does reconciliation, which also sums each call's size. The index holds
    // every column this and the row policy read.
    let lines: Vec<String> = sqlx::query_scalar(
        "EXPLAIN SELECT CAST(COALESCE(SUM(CASE WHEN size<0 THEN 0 ELSE size END),0) AS BIGINT) \
         FROM call WHERE env_id = $1",
    )
    .bind(Uuid::new_v4())
    .fetch_all(&scheduler)
    .await?;
    let size_plan = lines.join("\n");
    assert!(
        size_plan.contains("Index Only Scan using call_env_start_time_size_idx"),
        "{size_plan}"
    );
    // Its store sum reaches the row through the key, so its cost follows the
    // environment's entries, not the number of organizations or the whole table.
    let lines: Vec<String> = sqlx::query_scalar(
        "EXPLAIN SELECT CAST(COALESCE(SUM(CASE WHEN size<0 THEN 0 ELSE size END),0) AS BIGINT) \
         FROM store_map_entry WHERE org_id = $2 AND env_id = $1",
    )
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .fetch_all(&scheduler)
    .await?;
    let store_plan = lines.join("\n");
    assert!(
        store_plan.contains("Index Cond") && store_plan.contains("org_id ="),
        "{store_plan}"
    );
    // A page of tasks filtered by status takes the newest of each status from
    // that status's own range, sorted by the index but for tied ones. Any other
    // index reads every task of the environment to find a few, or none, of a
    // rare status.
    let environment = ScopedPgPool::new(raw.clone()).with_scope(DatabaseScope::Environment {
        org_id: Uuid::new_v4(),
        env_id: Uuid::new_v4(),
    });
    let lines: Vec<String> = sqlx::query_scalar(
        "EXPLAIN SELECT page.* FROM task_status ts CROSS JOIN LATERAL (\
         SELECT t.task_id, t.created_at FROM task t \
         WHERE t.env_id = $1 AND t.task_status_id = ts.task_status_id \
         ORDER BY t.created_at DESC, t.task_id DESC LIMIT $2) page \
         WHERE ts.task_status_id IN (4, 6) \
         ORDER BY page.created_at DESC, page.task_id DESC LIMIT $2",
    )
    .bind(Uuid::new_v4())
    .bind(10_i64)
    .fetch_all(&environment)
    .await?;
    let task_plan = lines.join("\n");
    assert!(
        task_plan.contains("Index Scan using idx_task_env_status_created_at on task t")
            && task_plan.contains("Presorted Key: t.created_at")
            && task_plan.matches("Sort Key").count() == 2,
        "{task_plan}"
    );
    // Sign-in finds an account through its lowered address, a plain text
    // comparison the policies leave open to an index. A condition on
    // lower(email) would run them over every account instead.
    let authentication = ScopedPgPool::new(raw.clone()).with_scope(DatabaseScope::Bootstrap(
        db::BootstrapOperation::Authentication,
    ));
    let lines: Vec<String> = sqlx::query_scalar(
        r#"EXPLAIN SELECT user_id FROM "user" WHERE email = $1 OR email_lower = lower($1 COLLATE "C") ORDER BY email = $1 DESC LIMIT 1"#,
    )
    .bind("Dana@corp.example")
    .fetch_all(&authentication)
    .await?;
    let user_plan = lines.join("\n");
    assert!(
        user_plan.contains("Index Cond: (email_lower =")
            && user_plan.contains("Index Cond: (email ="),
        "{user_plan}"
    );
    let lines: Vec<String> = sqlx::query_scalar(
        r#"EXPLAIN SELECT verification_id FROM email_verification WHERE email_lower = lower($1 COLLATE "C") AND status_id = 1 ORDER BY created_at DESC LIMIT 1"#,
    )
    .bind("Dana@corp.example")
    .fetch_all(&authentication)
    .await?;
    let verification_plan = lines.join("\n");
    assert!(
        verification_plan.contains("Index Cond: (email_lower ="),
        "{verification_plan}"
    );
    // A project's page of runs comes from the newest of each of its builds, in
    // index order, with a generic plan too: not from every run of the
    // environment.
    let mut tx = scheduler.begin().await?;
    (&mut *tx)
        .execute(sqlx::AssertSqlSafe(format!(
            "SET LOCAL plan_cache_mode = force_generic_plan; \
             PREPARE project_page(uuid, uuid, bigint, bigint, bigint) AS {}",
            db::run::project_page_postgres(false, 3)
        )))
        .await?;
    let lines: Vec<String> = sqlx::query_scalar(
        "EXPLAIN EXECUTE project_page(gen_random_uuid(), gen_random_uuid(), 20, 0, 20)",
    )
    .fetch_all(&mut *tx)
    .await?;
    (&mut *tx).execute("DEALLOCATE project_page").await?;
    tx.rollback().await?;
    let page_plan = lines.join("\n");
    assert!(
        page_plan.contains("Index Only Scan using run_build_start_time_idx")
            && page_plan.contains("Index Cond: (build_id = b.build_id)")
            && page_plan.matches("Sort Key").count() == 1,
        "{page_plan}"
    );
    // Call retention deactivates payload refs a batch at a time through the
    // partial index, even with a generic plan, which can't use an index whose
    // predicate it would have to prove from bound parameters. A table scan
    // here is what timed out on a backlog of millions of refs.
    let blob_gc = ScopedPgPool::new(raw.clone()).with_scope(DatabaseScope::Maintenance {
        operation: db::MaintenanceOperation::BlobGc,
        org_id: None,
    });
    // EXPLAIN plans bound parameters as constants; a prepared statement's
    // generic plan keeps them as parameters.
    let mut tx = blob_gc.begin().await?;
    (&mut *tx)
        .execute(sqlx::AssertSqlSafe(format!(
            "SET LOCAL plan_cache_mode = force_generic_plan; \
             PREPARE call_refs_batch(timestamptz, uuid, timestamptz, bigint) AS {}",
            db::blob::DEACTIVATE_CALL_REFS_BATCH_PG
        )))
        .await?;
    let lines: Vec<String> = sqlx::query_scalar(
        "EXPLAIN EXECUTE call_refs_batch(now(), gen_random_uuid(), now(), 10000)",
    )
    .fetch_all(&mut *tx)
    .await?;
    (&mut *tx).execute("DEALLOCATE call_refs_batch").await?;
    tx.rollback().await?;
    let call_refs_plan = lines.join("\n");
    assert!(
        call_refs_plan.contains("blob_ref_call_active_idx")
            && call_refs_plan.contains("Index Cond: ((org_id = $2) AND (created_at < $3))"),
        "{call_refs_plan}"
    );
    // The scheduler looks for due one-time schedules every second, so it reads
    // those alone, however many wait for their time.
    let mut tx = scheduler.begin().await?;
    (&mut *tx)
        .execute(sqlx::AssertSqlSafe(format!(
            "SET LOCAL plan_cache_mode = force_generic_plan; \
             PREPARE due_at_schedules(timestamptz, uuid) AS {}",
            db::schedule::DUE_AT_SCHEDULES_PG
        )))
        .await?;
    let lines: Vec<String> = sqlx::query_scalar("EXPLAIN EXECUTE due_at_schedules(now(), NULL)")
        .fetch_all(&mut *tx)
        .await?;
    (&mut *tx).execute("DEALLOCATE due_at_schedules").await?;
    tx.rollback().await?;
    let due_plan = lines.join("\n");
    assert!(
        due_plan.contains("idx_schedule_active_run_at")
            && due_plan.contains("Index Cond: (run_at <= $1)"),
        "{due_plan}"
    );
    // Every subscriber of a stream polls its newest runs. They come from the
    // index in order, so a long stream's history is neither read nor sorted.
    let mut tx = scheduler.begin().await?;
    (&mut *tx)
        .execute(sqlx::AssertSqlSafe(format!(
            "SET LOCAL plan_cache_mode = force_generic_plan; \
             PREPARE stream_run_heads(uuid, uuid, bigint) AS {}",
            db::run::HEADS_BY_STREAM_PG
        )))
        .await?;
    let lines: Vec<String> = sqlx::query_scalar(
        "EXPLAIN EXECUTE stream_run_heads(gen_random_uuid(), gen_random_uuid(), 100)",
    )
    .fetch_all(&mut *tx)
    .await?;
    (&mut *tx).execute("DEALLOCATE stream_run_heads").await?;
    tx.rollback().await?;
    let heads_plan = lines.join("\n");
    assert!(
        heads_plan.contains("Index Scan using run_stream_start_time_idx")
            && heads_plan.contains("Index Cond: (stream_id = $1)")
            && !heads_plan.contains("Sort"),
        "{heads_plan}"
    );
    raw.close().await;
    admin.close().await;
    Ok(())
}

/// Keep the leaky root-organization key out of Hot's SQL. See
/// `root_org_joins_probe_the_org_key_under_rls`.
#[test]
fn sql_never_joins_on_a_coalesce_root_org_key() {
    let pattern = regex::Regex::new(r"=\s*COALESCE\(\s*\w+\.parent_org_id\s*,").unwrap();
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = Vec::new();
    let mut pending = vec![crates];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name != "target") {
                    pending.push(path);
                }
            } else if path.extension().is_some_and(|ext| ext == "rs")
                && !path.ends_with("tests/postgres_rls_plans.rs")
            {
                let source = std::fs::read_to_string(&path).unwrap();
                for (number, line) in source.lines().enumerate() {
                    if pattern.is_match(line) {
                        found.push(format!("{}:{}", path.display(), number + 1));
                    }
                }
            }
        }
    }
    assert!(
        found.is_empty(),
        "join on CASE WHEN x.parent_org_id IS NULL THEN x.org_id ELSE x.parent_org_id END instead: {found:?}"
    );
}
