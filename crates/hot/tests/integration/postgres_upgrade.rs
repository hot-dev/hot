//! Rehearse upgrades against populated databases, never the caller's database.
//! HOT_TEST_POSTGRES_URI must name a disposable privileged fixture. Each case
//! creates its own database plus NOSUPERUSER/NOBYPASSRLS owner/runtime logins.
//! Requires psql to exercise the actual operator provisioning script.

use hot::db::{self, BootstrapOperation, DatabasePool, DatabaseScope, MaintenanceOperation};
use sqlx::{Executor, PgPool, migrate::Migrator, postgres::PgPoolOptions};
use std::{
    path::{Path, PathBuf},
    process::Output,
};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

async fn migrations_through(version: i64) -> TestResult<Migrator> {
    let mut migrator = Migrator::new(repository().join("resources/db/postgres/migrations")).await?;
    migrator
        .migrations
        .to_mut()
        .retain(|migration| migration.version <= version);
    Ok(migrator)
}

async fn connect(uri: &str) -> TestResult<PgPool> {
    Ok(PgPoolOptions::new()
        .max_connections(2)
        .after_connect(|connection, _| {
            Box::pin(async move {
                connection.execute("SET search_path = hot, public").await?;
                Ok(())
            })
        })
        .connect(uri)
        .await?)
}

async fn ledger(pool: &PgPool) -> TestResult<Vec<(i64, Vec<u8>)>> {
    Ok(
        sqlx::query_as("SELECT version,checksum FROM _sqlx_migrations ORDER BY version")
            .fetch_all(pool)
            .await?,
    )
}

async fn assert_latest_ledger(pool: &PgPool) -> TestResult {
    let expected = migrations_through(i64::MAX).await?;
    let applied = ledger(pool).await?;
    assert_eq!(
        applied.iter().map(|entry| entry.0).collect::<Vec<_>>(),
        expected
            .iter()
            .map(|entry| entry.version)
            .collect::<Vec<_>>(),
        "successful upgrade must apply every current migration"
    );
    Ok(())
}

struct UpgradeDatabase {
    cluster: PgPool,
    admin: PgPool,
    owner: PgPool,
    owner_uri: String,
    runtime_uri: String,
    database: String,
    owner_role: String,
    runtime_role: String,
    group_role: String,
    cleaned: bool,
}

// Cleanup must also run when a test assertion unwinds before explicit cleanup.
impl Drop for UpgradeDatabase {
    fn drop(&mut self) {
        if self.cleaned {
            return;
        }
        let options = self.cluster.connect_options().as_ref().clone();
        let database = self.database.clone();
        let roles = [
            self.runtime_role.clone(),
            self.group_role.clone(),
            self.owner_role.clone(),
        ];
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
                                .execute(sqlx::AssertSqlSafe(format!(
                                    "DROP DATABASE IF EXISTS {database} WITH (FORCE)"
                                )))
                                .await;
                            for role in roles {
                                let _ = pool
                                    .execute(sqlx::AssertSqlSafe(format!(
                                        "DROP ROLE IF EXISTS {role}"
                                    )))
                                    .await;
                            }
                            pool.close().await;
                        }
                    };
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), cleanup).await;
                });
            }
        })
        .join();
    }
}

impl UpgradeDatabase {
    async fn new(admin_uri: &str, version: i64) -> TestResult<Self> {
        let suffix = Uuid::new_v4().simple().to_string();
        let database = format!("hot_upgrade_{suffix}");
        let owner_role = format!("hot_owner_{suffix}");
        let runtime_role = format!("hot_runtime_{suffix}");
        let group_role = format!("hot_group_{suffix}");
        let password = Uuid::new_v4().simple().to_string();
        let cluster = connect(admin_uri).await?;
        for role in [&owner_role, &runtime_role] {
            cluster.execute(sqlx::AssertSqlSafe(format!("CREATE ROLE {role} LOGIN PASSWORD '{password}' NOSUPERUSER NOBYPASSRLS NOINHERIT NOCREATEDB NOCREATEROLE NOREPLICATION"))).await?;
        }
        cluster
            .execute(sqlx::AssertSqlSafe(format!(
                "CREATE ROLE {group_role} NOLOGIN NOSUPERUSER NOBYPASSRLS"
            )))
            .await?;
        cluster
            .execute(sqlx::AssertSqlSafe(format!(
                "CREATE DATABASE {database} OWNER {owner_role}"
            )))
            .await?;
        let mut uri = url::Url::parse(admin_uri)?;
        uri.set_path(&format!("/{database}"));
        let admin = connect(uri.as_str()).await?;
        admin
            .execute(sqlx::AssertSqlSafe(format!(
                "CREATE SCHEMA hot AUTHORIZATION {owner_role}"
            )))
            .await?;
        // Untrusted extensions are installed administratively once; the owner
        // running every application migration has neither SUPERUSER nor BYPASSRLS.
        admin
            .execute("CREATE EXTENSION vector WITH SCHEMA hot")
            .await?;
        admin
            .execute("CREATE EXTENSION pg_trgm WITH SCHEMA hot")
            .await?;
        uri.set_username(&owner_role)
            .map_err(|_| "invalid fixture username")?;
        uri.set_password(Some(&password))
            .map_err(|_| "invalid fixture password")?;
        let owner_uri = uri.to_string();
        // Apply the baseline on its own pool, as run_migrations does: migration
        // 001 turns row_security off for its session, which must not leak into
        // the scoped queries tests later run through `owner`.
        let migrator = connect(&owner_uri).await?;
        migrations_through(version).await?.run(&migrator).await?;
        migrator.close().await;
        let owner = connect(&owner_uri).await?;
        uri.set_username(&runtime_role)
            .map_err(|_| "invalid fixture username")?;
        let runtime_uri = uri.to_string();
        Ok(Self {
            cluster,
            admin,
            owner,
            owner_uri,
            runtime_uri,
            database,
            owner_role,
            runtime_role,
            group_role,
            cleaned: false,
        })
    }

    async fn upgrade(&self) -> Result<(), db::DatabaseError> {
        db::run_migrations(
            &hot::val!({"uri": self.runtime_uri.clone(), "migration-uri": self.owner_uri.clone()}),
        )
        .await
    }

    async fn provision(&self) -> TestResult<Output> {
        let mut uri = url::Url::parse(&self.owner_uri)?;
        let password = uri.password().unwrap().to_owned();
        uri.set_password(None)
            .map_err(|_| "invalid fixture password")?;
        Ok(tokio::process::Command::new("psql")
            .args([
                "-X",
                "-v",
                "ON_ERROR_STOP=1",
                "-v",
                &format!("runtime_role={}", self.runtime_role),
                "-v",
                "schema=hot",
                "-f",
            ])
            .arg(repository().join("resources/db/postgres/provision_runtime.sql"))
            .arg("--dbname")
            .arg(uri.as_str())
            .env("PGPASSWORD", password)
            .output()
            .await
            .map_err(|e| format!("upgrade role tests require psql: {e}"))?)
    }

    async fn provision_ok(&self) -> TestResult {
        let output = self.provision().await?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    async fn cleanup(mut self) -> TestResult {
        self.owner.close().await;
        self.admin.close().await;
        self.cluster
            .execute(sqlx::AssertSqlSafe(format!(
                "DROP DATABASE {} WITH (FORCE)",
                self.database
            )))
            .await?;
        for role in [&self.runtime_role, &self.group_role, &self.owner_role] {
            self.cluster
                .execute(sqlx::AssertSqlSafe(format!("DROP ROLE {role}")))
                .await?;
        }
        self.cluster.close().await;
        self.cleaned = true;
        Ok(())
    }
}

struct ExistingRows {
    user: Uuid,
    org: Uuid,
    other_org: Uuid,
    env: Uuid,
    sibling_env: Uuid,
    other_env: Uuid,
    project: Uuid,
    build: Uuid,
    webhook: Uuid,
    run: Uuid,
    call: Uuid,
    alert: Uuid,
    subscription: Uuid,
    destination: Uuid,
    other_destination: Uuid,
    delivery: Uuid,
    key: Uuid,
    issuer: Uuid,
}

impl ExistingRows {
    async fn seed(pool: &PgPool) -> TestResult<Self> {
        let rows = Self {
            user: Uuid::new_v4(),
            org: Uuid::new_v4(),
            other_org: Uuid::new_v4(),
            env: Uuid::new_v4(),
            sibling_env: Uuid::new_v4(),
            other_env: Uuid::new_v4(),
            project: Uuid::new_v4(),
            build: Uuid::new_v4(),
            webhook: Uuid::new_v4(),
            run: Uuid::new_v4(),
            call: Uuid::new_v4(),
            alert: Uuid::new_v4(),
            subscription: Uuid::new_v4(),
            destination: Uuid::new_v4(),
            other_destination: Uuid::new_v4(),
            delivery: Uuid::new_v4(),
            key: Uuid::new_v4(),
            issuer: Uuid::new_v4(),
        };
        sqlx::query("INSERT INTO \"user\"(user_id,email,created_by_user_id) VALUES($1,$2,$3)")
            .bind(rows.user)
            .bind("existing@example.test")
            .bind(rows.user)
            .execute(pool)
            .await?;
        for (org, slug) in [(rows.org, "existing"), (rows.other_org, "other")] {
            sqlx::query("INSERT INTO org(org_id,name,slug,created_by_user_id) VALUES($1,$2,$3,$4)")
                .bind(org)
                .bind(slug)
                .bind(slug)
                .bind(rows.user)
                .execute(pool)
                .await?;
        }
        for (env, org, name) in [
            (rows.env, rows.org, "production"),
            (rows.sibling_env, rows.org, "staging"),
            (rows.other_env, rows.other_org, "production"),
        ] {
            sqlx::query(
                "INSERT INTO env(env_id,org_id,name,created_by_user_id) VALUES($1,$2,$3,$4)",
            )
            .bind(env)
            .bind(org)
            .bind(name)
            .bind(rows.user)
            .execute(pool)
            .await?;
        }
        let project = rows.project;
        let build = rows.build;
        let stream = Uuid::new_v4();
        sqlx::query("INSERT INTO project(project_id,env_id,name,created_by_user_id) VALUES($1,$2,'retained',$3)")
            .bind(project).bind(rows.env).bind(rows.user).execute(pool).await?;
        sqlx::query("INSERT INTO build(build_id,project_id,hash,size,created_by_user_id) VALUES($1,$2,'retained-bundle',123,$3)")
            .bind(build).bind(project).bind(rows.user).execute(pool).await?;
        sqlx::query("INSERT INTO webhook(webhook_id,build_id,service,path,method,ns,var,name,meta) VALUES($1,$2,'retained-service','/retained','POST','retained','handler','retained handler',$3)")
            .bind(rows.webhook).bind(build).bind(serde_json::json!({"auth":"required","retained":true})).execute(pool).await?;
        sqlx::query("INSERT INTO stream(stream_id,env_id) VALUES($1,$2)")
            .bind(stream)
            .bind(rows.env)
            .execute(pool)
            .await?;
        sqlx::query("INSERT INTO run(run_id,env_id,stream_id,build_id,run_type_id,start_time,result) VALUES($1,$2,$3,$4,1,'2026-09-01 12:00:00','\"retained result\"')")
            .bind(rows.run).bind(rows.env).bind(stream).bind(build).execute(pool).await?;
        let has_env: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema='hot' AND table_name='call' AND column_name='env_id')").fetch_one(pool).await?;
        let mut insert = sqlx::query(if has_env { "INSERT INTO call(call_id,run_id,function_name,static_scope,runtime_path,call_depth,args,error,start_time,size,env_id) VALUES($1,$2,'::retained/work','root','root',0,'[\"é\"]','☃','2026-09-01 12:00:00',999,$3)" } else { "INSERT INTO call(call_id,run_id,function_name,static_scope,runtime_path,call_depth,args,error,start_time,size) VALUES($1,$2,'::retained/work','root','root',0,'[\"é\"]','☃','2026-09-01 12:00:00',999)" })
            .bind(rows.call).bind(rows.run);
        if has_env {
            insert = insert.bind(rows.env);
        }
        insert.execute(pool).await?;
        sqlx::query("INSERT INTO task(task_id,env_id,stream_id,build_id,task_type,function_name,task_status_id,timeout_ms) VALUES($1,$2,$3,$4,'container','::retained/task',2,1000)")
            .bind(rows.run).bind(rows.env).bind(stream).bind(build).execute(pool).await?;
        sqlx::query("INSERT INTO alert(alert_id,org_id,env_id,channel,data) VALUES($1,$2,$3,'run.failed','{\"retained\":true}')")
            .bind(rows.alert).bind(rows.org).bind(rows.env).execute(pool).await?;
        sqlx::query("INSERT INTO alert_subscription(alert_subscription_id,org_id,env_id,created_by_user_id) VALUES($1,$2,$3,$4)")
            .bind(rows.subscription).bind(rows.org).bind(rows.env).bind(rows.user).execute(pool).await?;
        for (destination, org) in [
            (rows.destination, rows.org),
            (rows.other_destination, rows.other_org),
        ] {
            sqlx::query("INSERT INTO alert_destination(alert_destination_id,org_id,name,destination_type_id,config,created_by_user_id) VALUES($1,$2,'existing-mail',1,'{}',$3)")
                .bind(destination).bind(org).bind(rows.user).execute(pool).await?;
        }
        sqlx::query("INSERT INTO alert_delivery(alert_delivery_id,alert_id,subscription_id,destination_id,attempts,last_error) VALUES($1,$2,$3,$4,2,'retained retry')")
            .bind(rows.delivery).bind(rows.alert).bind(rows.subscription).bind(rows.destination).execute(pool).await?;
        sqlx::query("INSERT INTO api_key(api_key_id,env_id,description,key_data,created_by_user_id,permissions) VALUES($1,$2,'retained credential','{}',$3,'{\"file:allowed/*\":[\"read\"]}')")
            .bind(rows.key).bind(rows.env).bind(rows.user).execute(pool).await?;
        // A deleted file, a live one, and an older deleted version that still
        // shares the live version's object.
        for (name, storage_path, active) in [
            ("gone.txt", "/files/gone", false),
            ("kept.txt", "/files/kept", true),
            ("kept.txt", "/files/kept", false),
        ] {
            sqlx::query("INSERT INTO file(file_id,path,size,storage_backend,storage_path,org_id,env_id,created_by_user_id,active) VALUES($1,$2,1,'local',$3,$4,$5,$6,$7)")
                .bind(Uuid::new_v4()).bind(name).bind(storage_path).bind(rows.org).bind(rows.env).bind(rows.user).bind(active)
                .execute(pool).await?;
        }
        Ok(rows)
    }

    /// A 3.0.0 management credential and the runtime key it issued, before 019.
    async fn add_management_issuer(&self, pool: &PgPool) -> TestResult {
        sqlx::query("INSERT INTO management_key(management_key_id,root_org_id,created_by_user_id,name,secret_hash,capabilities,expires_at) VALUES($1,$2,$3,'existing issuer',decode('010203','hex'),'[\"keys:issue\"]','2099-01-01T00:00:00Z')")
            .bind(self.issuer).bind(self.org).bind(self.user).execute(pool).await?;
        sqlx::query(
            "INSERT INTO api_key_management_issuer(api_key_id,management_key_id) VALUES($1,$2)",
        )
        .bind(self.key)
        .bind(self.issuer)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// An org key and the environment key it minted, after 019.
    async fn add_org_key_issuer(&self, pool: &PgPool) -> TestResult {
        sqlx::query("INSERT INTO org_api_key(org_api_key_id,org_id,description,key_data,permissions,created_by_user_id) VALUES($1,$2,'existing issuer','{}','{\"org:*\":[\"read\"]}',$3)")
            .bind(self.issuer).bind(self.org).bind(self.user).execute(pool).await?;
        sqlx::query("INSERT INTO api_key_issuer(api_key_id,issuer_org_api_key_id) VALUES($1,$2)")
            .bind(self.key)
            .bind(self.issuer)
            .execute(pool)
            .await?;
        Ok(())
    }
}

async fn assert_runtime_contract(fixture: &UpgradeDatabase, rows: &ExistingRows) -> TestResult {
    let runtime = db::create_db_pool(&hot::val!({"uri": fixture.runtime_uri.clone()})).await?;
    let DatabasePool::Postgres(pool) = runtime else {
        unreachable!()
    };
    let env = pool.with_scope(DatabaseScope::Environment {
        org_id: rows.org,
        env_id: rows.env,
    });
    let other = pool.with_scope(DatabaseScope::Environment {
        org_id: rows.other_org,
        env_id: rows.other_env,
    });
    let organization = pool.with_scope(DatabaseScope::Organization { org_id: rows.org });
    // A 3.0.0 API still serving during the upgrade authenticates every
    // request through these reads, so they must keep working, and finding no
    // issuer, while management credentials can no longer be created.
    let authentication =
        pool.with_scope(DatabaseScope::Bootstrap(BootstrapOperation::Authentication));
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>(
            "SELECT management_key_id FROM api_key_management_issuer WHERE api_key_id = $1"
        )
        .bind(rows.key)
        .fetch_optional(&authentication)
        .await?,
        None
    );
    assert!(
        sqlx::query_scalar::<_, Uuid>(
            "SELECT management_key_id FROM management_key WHERE revoked_at IS NULL"
        )
        .fetch_optional(&authentication)
        .await?
        .is_none()
    );
    assert!(
        sqlx::query("INSERT INTO management_key(management_key_id,root_org_id,created_by_user_id,name,secret_hash,capabilities,expires_at) VALUES($1,$2,$3,'new',decode('01','hex'),'[]','2099-01-01T00:00:00Z')")
            .bind(Uuid::new_v4()).bind(rows.org).bind(rows.user)
            .execute(&organization)
            .await
            .is_err()
    );
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>("SELECT env_id FROM call WHERE call_id=$1")
            .bind(rows.call)
            .fetch_one(&env)
            .await?,
        rows.env
    );
    let bytes: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(call_bytes),0)::bigint FROM usage_storage WHERE env_id=$1",
    )
    .bind(rows.env)
    .fetch_one(&env)
    .await?;
    assert_eq!(
        bytes,
        sqlx::query_scalar::<_, i64>(
            "SELECT COALESCE(SUM(GREATEST(size,0)),0)::bigint FROM call WHERE env_id=$1"
        )
        .bind(rows.env)
        .fetch_one(&env)
        .await?
    );
    let task_usage: (i64,i64,i64,Option<chrono::DateTime<chrono::Utc>>,i64,i64) = sqlx::query_as("SELECT active_containers,reserved_compute_units,reserved_duration_ms,period_start,compute_units,duration_ms FROM usage_task WHERE env_id=$1").bind(rows.env).fetch_one(&env).await?;
    assert_eq!(task_usage, (1, 32, 1000, None, 0, 0));
    let raw = connect(&fixture.runtime_uri).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM run")
            .fetch_one(&raw)
            .await?,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>("SELECT run_id FROM run")
            .fetch_one(&env)
            .await?,
        rows.run
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM run")
            .fetch_one(&other)
            .await?,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM org_api_key")
            .fetch_one(&env)
            .await?,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>("SELECT org_api_key_id FROM org_api_key")
            .fetch_one(&organization)
            .await?,
        rows.issuer
    );
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>("SELECT issuer_org_api_key_id FROM api_key_issuer")
            .fetch_one(&env)
            .await?,
        rows.issuer
    );
    let delivery: (Uuid, Uuid, Uuid, i32, String) = sqlx::query_as(
        "SELECT alert_id,subscription_id,destination_id,attempts,last_error FROM alert_delivery",
    )
    .fetch_one(&env)
    .await?;
    assert_eq!(
        delivery,
        (
            rows.alert,
            rows.subscription,
            rows.destination,
            2,
            "retained retry".into()
        )
    );
    let permissions: serde_json::Value = sqlx::query_scalar("SELECT permissions FROM api_key")
        .fetch_one(&env)
        .await?;
    assert_eq!(permissions, serde_json::json!({"file:allowed/*":["read"]}));
    assert_eq!(
        sqlx::query("UPDATE run SET result='\"changed\"' WHERE run_id=$1")
            .bind(rows.run)
            .execute(&other)
            .await?
            .rows_affected(),
        0
    );
    assert!(
        sqlx::query("DELETE FROM api_key WHERE api_key_id=$1")
            .bind(rows.key)
            .execute(&env)
            .await
            .is_err()
    );
    assert!(
        sqlx::query(
            "INSERT INTO alert_delivery(alert_id,subscription_id,destination_id) VALUES($1,$2,$3)"
        )
        .bind(rows.alert)
        .bind(rows.subscription)
        .bind(rows.other_destination)
        .execute(&env)
        .await
        .is_err()
    );
    assert!(
        sqlx::query("SELECT * FROM _sqlx_migrations")
            .fetch_all(&raw)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("CREATE TABLE hot.forbidden(value int)")
            .execute(&raw)
            .await
            .is_err()
    );
    assert!(sqlx::query("TRUNCATE hot.run").execute(&raw).await.is_err());
    sqlx::query("UPDATE alert_delivery SET attempts=3 WHERE alert_delivery_id=$1")
        .bind(rows.delivery)
        .execute(&env)
        .await?;
    sqlx::query("UPDATE api_key SET active=false WHERE api_key_id=$1")
        .bind(rows.key)
        .execute(&env)
        .await?;

    // A retained endpoint keeps its identity and metadata across deployment of
    // the next build of the same project. The old build_id immutability guard
    // must be replaced by the upgrade without allowing project/scope changes.
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>("SELECT build_id FROM webhook WHERE webhook_id=$1")
            .bind(rows.webhook)
            .fetch_one(&env)
            .await?,
        rows.build
    );
    let next_build = Uuid::new_v4();
    sqlx::query("INSERT INTO build(build_id,project_id,hash,size,created_by_user_id) VALUES($1,$2,'next-bundle',123,$3)")
        .bind(next_build).bind(rows.project).bind(rows.user).execute(&env).await?;
    assert_eq!(
        sqlx::query("UPDATE webhook SET build_id=$1 WHERE webhook_id=$2")
            .bind(next_build)
            .bind(rows.webhook)
            .execute(&env)
            .await?
            .rows_affected(),
        1
    );
    let retained: (Uuid, Uuid, String, String, serde_json::Value) = sqlx::query_as(
        "SELECT webhook_id,build_id,service,path,meta FROM webhook WHERE webhook_id=$1",
    )
    .bind(rows.webhook)
    .fetch_one(&env)
    .await?;
    assert_eq!(
        retained,
        (
            rows.webhook,
            next_build,
            "retained-service".into(),
            "/retained".into(),
            serde_json::json!({"auth":"required","retained":true}),
        )
    );
    for (target_scope, target_env) in [(&env, rows.env), (&other, rows.other_env)] {
        let target_project = Uuid::new_v4();
        let target_build = Uuid::new_v4();
        sqlx::query("INSERT INTO project(project_id,env_id,name,created_by_user_id) VALUES($1,$2,'forbidden-webhook-target',$3)")
            .bind(target_project).bind(target_env).bind(rows.user).execute(target_scope).await?;
        sqlx::query("INSERT INTO build(build_id,project_id,hash,size,created_by_user_id) VALUES($1,$2,'forbidden-bundle',123,$3)")
            .bind(target_build).bind(target_project).bind(rows.user).execute(target_scope).await?;
        assert!(
            sqlx::query("UPDATE webhook SET build_id=$1 WHERE webhook_id=$2")
                .bind(target_build)
                .bind(rows.webhook)
                .execute(&env)
                .await
                .is_err(),
            "a deployment cannot move a retained webhook to another project or environment"
        );
        assert_eq!(
            sqlx::query("UPDATE webhook SET build_id=$1 WHERE webhook_id=$2")
                .bind(target_build)
                .bind(rows.webhook)
                .execute(&other)
                .await?
                .rows_affected(),
            0,
            "another environment cannot mutate the retained endpoint"
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>("SELECT build_id FROM webhook WHERE webhook_id=$1")
            .bind(rows.webhook)
            .fetch_one(&env)
            .await?,
        next_build,
        "rejected reassignments preserve the deployed build"
    );

    // Provisioning a child after upgrade cannot change the parent deployment's
    // owner. A child environment gets positive writes but no parent run access.
    let child = Uuid::new_v4();
    let child_env = Uuid::new_v4();
    let provision = pool.with_scope(DatabaseScope::Maintenance {
        operation: MaintenanceOperation::OrganizationProvisioning,
        org_id: Some(rows.org),
    });
    sqlx::query("INSERT INTO org(org_id,parent_org_id,name,slug,created_by_user_id) VALUES($1,$2,'child',$3,$4)")
        .bind(child).bind(rows.org).bind(child.to_string()).bind(rows.user).execute(&provision).await?;
    sqlx::query(
        "INSERT INTO env(env_id,org_id,name,created_by_user_id) VALUES($1,$2,'production',$3)",
    )
    .bind(child_env)
    .bind(child)
    .bind(rows.user)
    .execute(&provision)
    .await?;
    let child_scope = pool.with_scope(DatabaseScope::Environment {
        org_id: child,
        env_id: child_env,
    });
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM run")
            .fetch_one(&child_scope)
            .await?,
        0
    );
    sqlx::query("INSERT INTO store_map_entry(org_id,env_id,store_name,key,value) VALUES($1,$2,'retained','\"key\"','\"child\"')")
        .bind(child).bind(child_env).execute(&child_scope).await?;
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT key_text FROM store_map_entry WHERE env_id=$1"
        )
        .bind(child_env)
        .fetch_one(&fixture.admin)
        .await?,
        Some("key".to_string()),
        "the runtime's writes keep the key text for prefix reads"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM store_map_entry")
            .fetch_one(&env)
            .await?,
        0
    );
    raw.close().await;
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn populated_upgrades_use_non_bypass_owner_and_reprovision_runtime_grants() -> TestResult {
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        return Ok(());
    };
    // 16 is the Hot 3.0.0 schema.
    for baseline in [9, 12, 13, 16] {
        let fixture = UpgradeDatabase::new(&admin_uri, baseline).await?;
        let result: TestResult = async {
            let rows = ExistingRows::seed(&fixture.admin).await?;
            if baseline >= 13 { rows.add_management_issuer(&fixture.admin).await?; }
            for (env, org, key) in [
                (rows.sibling_env, rows.org, "\"case:1\""),
                (rows.sibling_env, rows.org, "7"),
                (rows.other_env, rows.other_org, "\"other\""),
                (rows.other_env, rows.other_org, "{\"a\":1}"),
            ] {
                sqlx::query("INSERT INTO store_map_entry(org_id,env_id,store_name,key,value) VALUES($1,$2,'prefix-backfill',$3::jsonb,'1')")
                    .bind(org).bind(env).bind(key).execute(&fixture.admin).await?;
            }
            for (var, cron, active) in [
                ("pending", "@at:2030-01-01T09:00:00+09:00", true),
                ("spent", "@at:2020-01-01T00:00:00Z", false),
                ("unreadable", "@at:soon", true),
                ("recurring", "0 0 9 * * *", true),
            ] {
                sqlx::query("INSERT INTO schedule(schedule_id,build_id,cron,ns,var,active) VALUES($1,$2,$3,'::run-at',$4,$5)")
                    .bind(Uuid::now_v7()).bind(rows.build).bind(cron).bind(var).bind(active).execute(&fixture.admin).await?;
            }
            let old_ledger = ledger(&fixture.owner).await?;
            let owner_privileged: bool = sqlx::query_scalar("SELECT rolsuper OR rolbypassrls OR rolcreaterole OR rolcreatedb FROM pg_roles WHERE rolname=current_user")
                .fetch_one(&fixture.owner).await?;
            assert!(!owner_privileged);
            fixture.upgrade().await?;
            let final_ledger = ledger(&fixture.owner).await?;
            assert!(final_ledger.starts_with(&old_ledger), "applied checksums must remain unchanged");
            assert_latest_ledger(&fixture.owner).await?;
            fixture.upgrade().await?;
            assert_eq!(ledger(&fixture.owner).await?, final_ledger);
            // 022 adds the key text prefix reads compare, and 023 fills it in
            // for existing string keys, though the non-bypass owner updates
            // one environment at a time. 064 and 065 do the same for the hash
            // of every other key.
            let keys: Vec<(Uuid, String, Option<String>, Option<bool>)> = sqlx::query_as("SELECT env_id, key::text, key_text, key_hash = jsonb_hash_extended(key, 0) FROM store_map_entry WHERE store_name='prefix-backfill' ORDER BY seq")
                .fetch_all(&fixture.admin).await?;
            assert_eq!(keys, [
                (rows.sibling_env, "\"case:1\"".to_string(), Some("case:1".to_string()), None),
                (rows.sibling_env, "7".to_string(), None, Some(true)),
                (rows.other_env, "\"other\"".to_string(), Some("other".to_string()), None),
                (rows.other_env, "{\"a\": 1}".to_string(), None, Some(true)),
            ]);
            // 053 stores when a one-time schedule is due, and 054 fills it in
            // for the pending ones; a spent one gets it when it's armed again.
            let run_ats = "SELECT var, to_char(run_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI') FROM schedule WHERE ns='::run-at' ORDER BY var";
            let due: Vec<(String, Option<String>)> = sqlx::query_as(run_ats).fetch_all(&fixture.admin).await?;
            let expected = |spent: Option<&str>| [
                ("pending", Some("2030-01-01 00:00")),
                ("recurring", None),
                ("spent", spent),
                ("unreadable", None),
            ].map(|(var, at)| (var.to_string(), at.map(str::to_string)));
            assert_eq!(due, expected(None));
            sqlx::query("UPDATE schedule SET active=true WHERE ns='::run-at'").execute(&fixture.admin).await?;
            let due: Vec<(String, Option<String>)> = sqlx::query_as(run_ats).fetch_all(&fixture.admin).await?;
            assert_eq!(due, expected(Some("2020-01-01 00:00")));
            // 020 retires management credentials: the key one issued is kept
            // but deactivated, and the management tables stay for 3.0.0
            // readers with no issuer rows and every credential revoked.
            let retired: (bool, i64, i64) = sqlx::query_as("SELECT active, (SELECT count(*) FROM api_key_management_issuer), (SELECT count(*) FROM management_key WHERE revoked_at IS NULL) FROM api_key WHERE api_key_id=$1")
                .bind(rows.key).fetch_one(&fixture.admin).await?;
            assert_eq!(retired, (baseline < 13, 0, 0));
            rows.add_org_key_issuer(&fixture.admin).await?;
            // 014 backfills admissions from the runs before it; 013
            // reconciles the sizes of traces written before it.
            if baseline < 14 {
                let admission: (Uuid,Uuid,Uuid,bool) = sqlx::query_as("SELECT root_org_id,org_id,env_id,admitted_at='2026-09-01 12:00:00+00'::timestamptz FROM run_admission WHERE run_id=$1")
                    .bind(rows.run).fetch_one(&fixture.admin).await?;
                assert_eq!(admission,(rows.org,rows.org,rows.env,true));
            }
            if baseline < 13 {
                let trace_size: i64 = sqlx::query_scalar("SELECT size FROM call WHERE call_id=$1").bind(rows.call).fetch_one(&fixture.admin).await?;
                assert_eq!(trace_size, 59);
            }
            let retained: serde_json::Value = sqlx::query_scalar("SELECT result FROM run WHERE run_id=$1").bind(rows.run).fetch_one(&fixture.admin).await?;
            assert_eq!(retained,serde_json::json!("retained result"));
            // 019 retires a deleted file's object, though not one a live
            // version shares, even under the non-bypass owner.
            let retired: Vec<String> = sqlx::query_scalar("SELECT storage_path FROM retired_file_object")
                .fetch_all(&fixture.admin).await?;
            assert_eq!(retired, ["/files/gone"]);
            // Existing direct grants can come from several historical scripts.
            // Table-level REVOKE alone cannot remove the column ACLs below.
            for grant in [
                "GRANT ALL ON ALL TABLES IN SCHEMA hot TO",
                "GRANT CREATE ON SCHEMA hot TO",
                "GRANT UPDATE(plan_id) ON hot.plan TO",
                "GRANT SELECT(version) ON hot._sqlx_migrations TO",
                "GRANT REFERENCES(env_id) ON hot.env TO",
            ] {
                fixture.owner.execute(sqlx::AssertSqlSafe(format!("{grant} {}",fixture.runtime_role))).await?;
            }
            assert!(db::create_db_pool(&hot::val!({"uri": fixture.runtime_uri.clone()})).await.is_err());
            fixture.provision_ok().await?;
            fixture.provision_ok().await?;
            assert_runtime_contract(&fixture,&rows).await?;
            Ok(())
        }.await;
        fixture.cleanup().await?;
        result?;
    }
    Ok(())
}

#[tokio::test]
async fn alert_delivery_mismatch_aborts_013_and_rolls_back_all_ddl_then_retries_after_repair()
-> TestResult {
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        return Ok(());
    };
    for mismatch in ["destination", "subscription_org", "subscription_env"] {
        let fixture = UpgradeDatabase::new(&admin_uri, 12).await?;
        let result: TestResult = async {
            let rows = ExistingRows::seed(&fixture.admin).await?;
            // Existing data can hold these references because FK checks only
            // check existence, not owner equality.
            if mismatch == "destination" {
                sqlx::query("UPDATE alert_delivery SET destination_id=$1 WHERE alert_delivery_id=$2")
                    .bind(rows.other_destination).bind(rows.delivery).execute(&fixture.admin).await?;
            } else {
                let subscription = Uuid::new_v4();
                let (org,env) = if mismatch == "subscription_org" { (rows.other_org,rows.other_env) } else { (rows.org,rows.sibling_env) };
                sqlx::query("INSERT INTO alert_subscription(alert_subscription_id,org_id,env_id,created_by_user_id) VALUES($1,$2,$3,$4)")
                    .bind(subscription).bind(org).bind(env).bind(rows.user).execute(&fixture.admin).await?;
                sqlx::query("UPDATE alert_delivery SET subscription_id=$1 WHERE alert_delivery_id=$2")
                    .bind(subscription).bind(rows.delivery).execute(&fixture.admin).await?;
            }
            let old_ledger = ledger(&fixture.owner).await?;
            let old_delivery: (Uuid,Uuid) = sqlx::query_as("SELECT subscription_id,destination_id FROM alert_delivery WHERE alert_delivery_id=$1")
                .bind(rows.delivery).fetch_one(&fixture.admin).await?;
            let error = fixture.upgrade().await.unwrap_err().to_string();
            assert!(error.contains("Existing alert delivery ownership mismatch"),"{error}");
            assert_eq!(ledger(&fixture.owner).await?,old_ledger);
            let delivery: (Uuid,Uuid) = sqlx::query_as("SELECT subscription_id,destination_id FROM alert_delivery WHERE alert_delivery_id=$1")
                .bind(rows.delivery).fetch_one(&fixture.admin).await?;
            assert_eq!(delivery,old_delivery,"failed migration must preserve evidence");
            let rolled_back: (bool,bool,bool) = sqlx::query_as("SELECT to_regclass('hot.management_key') IS NULL, NOT relrowsecurity, NOT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema='hot' AND table_name='call' AND column_name='env_id') FROM pg_class WHERE oid='hot.alert_delivery'::regclass")
                .fetch_one(&fixture.owner).await?;
            assert_eq!(rolled_back,(true,true,true),"013 must roll back as a whole");
            // Nothing enforces RLS before 013, so the fixture repairs directly.
            // Production operators must investigate their own data.
            sqlx::query("UPDATE alert_delivery SET subscription_id=$1,destination_id=$2 WHERE alert_delivery_id=$3")
                .bind(rows.subscription).bind(rows.destination).bind(rows.delivery).execute(&fixture.owner).await?;
            fixture.upgrade().await?;
            assert_latest_ledger(&fixture.owner).await?;
            rows.add_org_key_issuer(&fixture.admin).await?;
            fixture.provision_ok().await?;
            assert_runtime_contract(&fixture,&rows).await?;
            Ok(())
        }.await;
        fixture.cleanup().await?;
        result?;
    }
    Ok(())
}

#[tokio::test]
async fn provisioning_rejects_shared_and_set_role_privileges_atomically() -> TestResult {
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        return Ok(());
    };
    let fixture = UpgradeDatabase::new(&admin_uri, 13).await?;
    let result: TestResult = async {
        fixture.upgrade().await?;
        assert_latest_ledger(&fixture.owner).await?;
        fixture.provision_ok().await?;
        let raw = connect(&fixture.runtime_uri).await?;
        fixture.cluster.execute(sqlx::AssertSqlSafe(format!("GRANT {} TO {}",fixture.group_role,fixture.runtime_role))).await?;
        let inherited: bool = sqlx::query_scalar("SELECT pg_has_role(current_user,$1,'USAGE')").bind(&fixture.group_role).fetch_one(&raw).await?;
        assert!(!inherited,"test must cover NOINHERIT membership, not ordinary inherited privileges");
        for privilege in [
            "TRUNCATE ON hot.env",
            "REFERENCES(env_id) ON hot.env",
            "UPDATE(plan_id) ON hot.plan",
            "SELECT(version) ON hot._sqlx_migrations",
            "CREATE ON SCHEMA hot",
        ] {
            fixture.owner.execute(sqlx::AssertSqlSafe(format!("GRANT {privilege} TO {}",fixture.group_role))).await?;
            assert!(db::rls::validate_runtime_role(&raw,"hot").await.is_err(),"SET ROLE must not restore {privilege}");
            // This direct grant is removed early in the script, but must remain
            // if a later shared-authority check aborts the transaction.
            fixture.owner.execute(sqlx::AssertSqlSafe(format!("GRANT UPDATE(plan_id) ON hot.plan TO {}",fixture.runtime_role))).await?;
            let output = fixture.provision().await?;
            assert!(!output.status.success(),"provisioning unexpectedly accepted {privilege}");
            assert!(String::from_utf8_lossy(&output.stderr).contains("Runtime role"));
            let direct: bool = sqlx::query_scalar("SELECT has_column_privilege(current_user,'hot.plan','plan_id','UPDATE')").fetch_one(&raw).await?;
            assert!(direct,"failed provisioning must roll back direct ACL changes");
            fixture.owner.execute(sqlx::AssertSqlSafe(format!("REVOKE {privilege} FROM {}",fixture.group_role))).await?;
            fixture.provision_ok().await?;
            db::rls::validate_runtime_role(&raw,"hot").await?;
        }
        fixture.owner.execute("GRANT REFERENCES(env_id) ON hot.env TO PUBLIC").await?;
        assert!(db::rls::validate_runtime_role(&raw,"hot").await.is_err());
        assert!(!fixture.provision().await?.status.success());
        let public_unchanged: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_attribute a,LATERAL aclexplode(a.attacl) acl WHERE a.attrelid='hot.env'::regclass AND a.attname='env_id' AND acl.grantee=0 AND acl.privilege_type='REFERENCES')")
            .fetch_one(&fixture.owner).await?;
        assert!(public_unchanged,"the script must not mutate shared PUBLIC grants");
        fixture.owner.execute("REVOKE REFERENCES(env_id) ON hot.env FROM PUBLIC").await?;
        fixture.provision_ok().await?;
        db::rls::validate_runtime_role(&raw,"hot").await?;
        raw.close().await;
        Ok(())
    }.await;
    fixture.cleanup().await?;
    result
}

#[tokio::test]
async fn retained_cross_environment_origins_abort_013_without_rewriting_history() -> TestResult {
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        return Ok(());
    };
    for mismatch in ["run_origin", "task_origin", "run_event"] {
        let fixture = UpgradeDatabase::new(&admin_uri, 9).await?;
        let result: TestResult = async {
            let rows = ExistingRows::seed(&fixture.admin).await?;
            let other_project = Uuid::new_v4();
            let other_build = Uuid::new_v4();
            let other_stream = Uuid::new_v4();
            let other_run = Uuid::new_v4();
            let event = Uuid::new_v4();
            let task = Uuid::new_v4();
            let local_run = Uuid::new_v4();
            let local_event = Uuid::new_v4();
            sqlx::query("INSERT INTO run(run_id,env_id,stream_id,build_id,run_type_id) SELECT $1,env_id,stream_id,build_id,1 FROM run WHERE run_id=$2")
                .bind(local_run).bind(rows.run).execute(&fixture.admin).await?;
            sqlx::query("INSERT INTO event(event_id,env_id,stream_id,event_type,event_data,event_time,created_by_user_id) SELECT $1,env_id,stream_id,'retained','{}',now(),$2 FROM run WHERE run_id=$3")
                .bind(local_event).bind(rows.user).bind(rows.run).execute(&fixture.admin).await?;
            sqlx::query("INSERT INTO project(project_id,env_id,name,created_by_user_id) VALUES($1,$2,'other',$3)")
                .bind(other_project).bind(rows.other_env).bind(rows.user).execute(&fixture.admin).await?;
            sqlx::query("INSERT INTO build(build_id,project_id,hash,size,created_by_user_id) VALUES($1,$2,'other',123,$3)")
                .bind(other_build).bind(other_project).bind(rows.user).execute(&fixture.admin).await?;
            sqlx::query("INSERT INTO stream(stream_id,env_id) VALUES($1,$2)").bind(other_stream).bind(rows.other_env).execute(&fixture.admin).await?;
            sqlx::query("INSERT INTO run(run_id,env_id,stream_id,build_id,run_type_id) VALUES($1,$2,$3,$4,1)")
                .bind(other_run).bind(rows.other_env).bind(other_stream).bind(other_build).execute(&fixture.admin).await?;
            sqlx::query("INSERT INTO event(event_id,env_id,stream_id,event_type,event_data,event_time,created_by_user_id) VALUES($1,$2,$3,'retained','{}',now(),$4)")
                .bind(event).bind(rows.other_env).bind(other_stream).bind(rows.user).execute(&fixture.admin).await?;
            let (read_sql, repair_sql, diagnostic) = match mismatch {
                "run_origin" => {
                    sqlx::query("UPDATE run SET origin_run_id=$1 WHERE run_id=$2").bind(other_run).bind(rows.run).execute(&fixture.admin).await?;
                    ("SELECT origin_run_id FROM run WHERE run_id=$1", "UPDATE run SET origin_run_id=$2 WHERE run_id=$1", "run has 1 origin-run/env ownership mismatches")
                }
                "task_origin" => {
                    sqlx::query("INSERT INTO task(task_id,env_id,stream_id,build_id,origin_run_id,function_name) SELECT $1,env_id,stream_id,build_id,$2,'::retained/work' FROM run WHERE run_id=$3")
                        .bind(task).bind(other_run).bind(rows.run).execute(&fixture.admin).await?;
                    ("SELECT origin_run_id FROM task WHERE task_id=$1", "UPDATE task SET origin_run_id=$2 WHERE task_id=$1", "task has 1 origin-run/env ownership mismatches")
                }
                _ => {
                    sqlx::query("UPDATE run SET event_id=$1 WHERE run_id=$2").bind(event).bind(rows.run).execute(&fixture.admin).await?;
                    ("SELECT event_id FROM run WHERE run_id=$1", "UPDATE run SET event_id=$2 WHERE run_id=$1", "run has 1 event/env ownership mismatches")
                }
            };
            let record = if mismatch == "task_origin" { task } else { rows.run };
            let original: Uuid = sqlx::query_scalar(read_sql).bind(record).fetch_one(&fixture.admin).await?;
            let error = fixture.upgrade().await.unwrap_err().to_string();
            assert!(error.contains(diagnostic),"{error}");
            let committed = ledger(&fixture.owner).await?;
            assert_eq!(committed.last().unwrap().0,12,"earlier transactional migrations remain committed");
            let retained: Uuid = sqlx::query_scalar(read_sql).bind(record).fetch_one(&fixture.admin).await?;
            assert_eq!(retained,original);
            let isolated: bool = sqlx::query_scalar("SELECT to_regclass('hot.management_key') IS NOT NULL")
                .fetch_one(&fixture.owner).await?;
            assert!(!isolated,"013 must roll back as a whole");
            let valid_target = if mismatch == "run_event" { local_event } else { local_run };
            sqlx::query(repair_sql).bind(record).bind(valid_target).execute(&fixture.owner).await?;
            fixture.upgrade().await?;
            assert!(ledger(&fixture.owner).await?.starts_with(&committed));
            assert_latest_ledger(&fixture.owner).await?;
            let retained: Uuid = sqlx::query_scalar(read_sql).bind(record).fetch_one(&fixture.admin).await?;
            assert_eq!(retained,valid_target,"valid non-NULL relationships must survive the preflight");
            fixture.provision_ok().await?;
            let raw = connect(&fixture.runtime_uri).await?;
            db::rls::validate_runtime_role(&raw,"hot").await?;
            raw.close().await;
            Ok(())
        }.await;
        fixture.cleanup().await?;
        result?;
    }
    Ok(())
}

#[tokio::test]
async fn bypass_rls_migrations_initialize_each_account_counter_once() -> TestResult {
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        return Ok(());
    };
    let fixture = UpgradeDatabase::new(&admin_uri, 12).await?;
    let result: TestResult = async {
        // Two accounts with stored bytes: the first holds a trace, the second a
        // store entry. A superuser sees both accounts in every 014 pass.
        let rows = ExistingRows::seed(&fixture.admin).await?;
        sqlx::query("INSERT INTO store_map_entry(org_id,env_id,store_name,key,value,size) VALUES($1,$2,'retained','\"k\"','\"v\"',40)")
            .bind(rows.other_org).bind(rows.other_env).execute(&fixture.admin).await?;
        let privileged: bool = sqlx::query_scalar("SELECT rolsuper OR rolbypassrls FROM pg_roles WHERE rolname=current_user")
            .fetch_one(&fixture.admin).await?;
        assert!(privileged, "the fixture admin must bypass RLS");
        migrations_through(i64::MAX).await?.run(&fixture.admin).await?;
        assert_latest_ledger(&fixture.admin).await?;
        let counters: Vec<(Uuid, i64, i64, i64)> = sqlx::query_as(
            "SELECT env_id, COUNT(*), SUM(store_bytes)::bigint, SUM(call_bytes)::bigint FROM usage_storage GROUP BY env_id ORDER BY env_id",
        )
        .fetch_all(&fixture.admin)
        .await?;
        let mut expected = vec![(rows.env, 1, 0, 59), (rows.other_env, 1, 40, 0)];
        expected.sort();
        assert_eq!(counters, expected);
        Ok(())
    }
    .await;
    fixture.cleanup().await?;
    result
}

/// Under the documented NOBYPASSRLS owner, FORCE RLS shows 019 no rows, so a
/// preflight query passes vacuously. Building the key is the check, and its
/// error names the duplicated key.
#[tokio::test]
async fn duplicate_project_names_stop_019_with_the_key_then_retry_after_repair() -> TestResult {
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        return Ok(());
    };
    let fixture = UpgradeDatabase::new(&admin_uri, 16).await?;
    let result: TestResult = async {
        let rows = ExistingRows::seed(&fixture.admin).await?;
        // 3.0.0 renames a project without checking for a conflict.
        let duplicate = Uuid::new_v4();
        sqlx::query("INSERT INTO project(project_id,env_id,name,created_by_user_id) VALUES($1,$2,'retained',$3)")
            .bind(duplicate).bind(rows.env).bind(rows.user).execute(&fixture.admin).await?;
        let error = fixture.upgrade().await.expect_err("019 must refuse").to_string();
        assert!(error.contains("two projects with the same name"), "{error}");
        assert!(error.contains("retained"), "the duplicated key is named: {error}");
        assert!(error.contains("migration-019-refuses-to-run"), "{error}");
        assert_eq!(ledger(&fixture.owner).await?.last().map(|entry| entry.0), Some(18));
        sqlx::query("UPDATE project SET name='renamed' WHERE project_id=$1")
            .bind(duplicate).execute(&fixture.admin).await?;
        // A store entry left behind by a deleted environment, as older
        // releases could leave one; its ownership triggers predate the data.
        let gone = Uuid::new_v4();
        let mut legacy = fixture.admin.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica").execute(&mut *legacy).await?;
        sqlx::query("INSERT INTO store_map_entry(org_id,env_id,store_name,key,value) VALUES($1,$2,'orphaned','\"key\"','\"value\"')")
            .bind(rows.org).bind(gone).execute(&mut *legacy).await?;
        legacy.commit().await?;
        let error = fixture.upgrade().await.expect_err("019 must refuse").to_string();
        assert!(error.contains("store references a missing"), "{error}");
        assert!(error.contains("orphaned") && error.contains(&gone.to_string()), "{error}");
        sqlx::query("DELETE FROM store_map_entry WHERE env_id=$1")
            .bind(gone).execute(&fixture.admin).await?;
        fixture.upgrade().await?;
        assert_latest_ledger(&fixture.owner).await?;
        Ok(())
    }
    .await;
    fixture.cleanup().await?;
    result
}

/// 028 keeps every account that differs from another only in capitals, each
/// under its own spelling, and sees them all though the owner can't bypass
/// row-level security. The oldest active one answers to any other spelling, and
/// the restricted runtime login finds them through the new index.
#[tokio::test]
async fn upgrade_028_keeps_accounts_that_differ_only_in_capitals() -> TestResult {
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        return Ok(());
    };
    let fixture = UpgradeDatabase::new(&admin_uri, 27).await?;
    let result: TestResult = async {
        let [retired, keeper, newest, accented, unaccented, alone] =
            std::array::from_fn(|_| Uuid::now_v7());
        let org = Uuid::now_v7();
        for (user, email, active, created_at) in [
            // The oldest of the set is deactivated, so the next one keeps the address.
            (retired, "DANA@corp.example", false, "2026-01-01T00:00:00Z"),
            (keeper, "dana@corp.example", true, "2026-02-01T00:00:00Z"),
            (newest, "Dana@corp.example", true, "2026-03-01T00:00:00Z"),
            // Only ASCII letters fold, so these are two addresses.
            (accented, "É@corp.example", true, "2026-04-01T00:00:00Z"),
            (unaccented, "é@corp.example", true, "2026-05-01T00:00:00Z"),
            (alone, "Sam@corp.example", true, "2026-06-01T00:00:00Z"),
        ] {
            sqlx::query("INSERT INTO \"user\"(user_id,email,active,created_at,created_by_user_id) VALUES($1,$2,$3,$4::timestamptz,$1)")
                .bind(user).bind(email).bind(active).bind(created_at)
                .execute(&fixture.admin).await?;
            sqlx::query("INSERT INTO user_auth(user_auth_id,user_id,auth_type,auth_identifier,created_by_user_id) VALUES($1,$2,'email_password',$3,$2)")
                .bind(Uuid::now_v7()).bind(user).bind(email)
                .execute(&fixture.admin).await?;
        }
        // Memberships stay where they were.
        sqlx::query("INSERT INTO org(org_id,name,slug,org_type,created_by_user_id) VALUES($1,'Duplicates','duplicates','organization',$2)")
            .bind(org).bind(keeper).execute(&fixture.admin).await?;
        for user in [keeper, newest] {
            sqlx::query("INSERT INTO org_user(org_user_id,org_id,user_id,org_user_role_id,created_by_user_id) VALUES($1,$2,$3,2,$3)")
                .bind(Uuid::now_v7()).bind(org).bind(user).execute(&fixture.admin).await?;
        }
        fixture.upgrade().await?;
        assert_latest_ledger(&fixture.owner).await?;

        let rows: Vec<(Uuid, String, bool, Option<String>)> = sqlx::query_as(
            "SELECT user_id, email, email_exact_only, email_lower FROM \"user\" ORDER BY created_at",
        )
        .fetch_all(&fixture.admin)
        .await?;
        let lowered = |text: &str| Some(text.to_string());
        assert_eq!(
            rows,
            vec![
                (retired, "DANA@corp.example".to_string(), true, None),
                (keeper, "dana@corp.example".to_string(), false, lowered("dana@corp.example")),
                (newest, "Dana@corp.example".to_string(), true, None),
                (accented, "É@corp.example".to_string(), false, lowered("É@corp.example")),
                (unaccented, "é@corp.example".to_string(), false, lowered("é@corp.example")),
                (alone, "Sam@corp.example".to_string(), false, lowered("sam@corp.example")),
            ]
        );
        let members: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM org_user WHERE org_id=$1")
            .bind(org).fetch_one(&fixture.admin).await?;
        assert_eq!(members, 2);
        let forced: bool = sqlx::query_scalar(
            "SELECT relforcerowsecurity FROM pg_class WHERE oid = 'hot.\"user\"'::regclass",
        )
        .fetch_one(&fixture.admin)
        .await?;
        assert!(forced, "028 puts FORCE ROW LEVEL SECURITY back");

        fixture.provision_ok().await?;
        let runtime = db::create_db_pool(&hot::val!({"uri": fixture.runtime_uri.clone()})).await?;
        let accounts =
            runtime.with_scope(DatabaseScope::Bootstrap(BootstrapOperation::Authentication));
        for (spelling, expected) in [
            ("DANA@corp.example", retired),
            ("dana@corp.example", keeper),
            ("Dana@corp.example", newest),
            ("dAnA@CORP.example", keeper),
            ("SAM@corp.example", alone),
            ("É@corp.example", accented),
            ("é@corp.example", unaccented),
        ] {
            let user = hot::db::User::get_user_by_email(&accounts, spelling).await?;
            assert_eq!(user.user_id, expected, "{spelling}");
            let auth =
                hot::db::UserAuth::get_user_auth(&accounts, &user.user_id, "email_password").await?;
            assert_eq!(auth.user_id, expected, "{spelling} keeps its own password");
        }
        let stranger = Uuid::now_v7();
        assert!(
            hot::db::User::insert_user(&accounts, &stranger, "daNA@corp.example", None, Some(&stranger))
                .await
                .is_err(),
            "the set can't grow"
        );
        if let DatabasePool::Postgres(pool) = &runtime {
            pool.close().await;
        }
        Ok(())
    }
    .await;
    fixture.cleanup().await?;
    result
}

/// A deploy migrates while the previous release serves. 020 gives up waiting
/// for a lock a long request holds instead of stalling every reader queued
/// behind it, and the migration is retried once the lock frees.
#[tokio::test]
async fn migrations_retry_after_waiting_out_a_lock_timeout() -> TestResult {
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        return Ok(());
    };
    let fixture = UpgradeDatabase::new(&admin_uri, 19).await?;
    let result: TestResult = async {
        let mut request = fixture.admin.begin().await?;
        sqlx::query("LOCK TABLE hot.api_key IN ACCESS SHARE MODE")
            .execute(&mut *request)
            .await?;
        let held = std::time::Duration::from_millis(1500);
        let finish = tokio::spawn(async move {
            tokio::time::sleep(held).await;
            request.rollback().await
        });
        let started = std::time::Instant::now();
        db::run_migrations(&hot::val!({
            "uri": fixture.runtime_uri.clone(),
            "migration-uri": fixture.owner_uri.clone(),
            "migration-lock-timeout-ms": 200,
        }))
        .await?;
        finish.await??;
        assert!(started.elapsed() >= held);
        assert_latest_ledger(&fixture.owner).await?;
        Ok(())
    }
    .await;
    fixture.cleanup().await?;
    result
}

/// 054 updates the pending one-time schedules, then builds an index on them,
/// while the previous release serves. A cancel that waits for one of those rows
/// must neither be killed by, nor kill, the index build that waits for it.
#[tokio::test]
async fn a_cancelled_schedule_and_the_run_at_index_wait_for_each_other_in_turn() -> TestResult {
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        return Ok(());
    };
    // 16 is the Hot 3.0.0 schema.
    let fixture = UpgradeDatabase::new(&admin_uri, 16).await?;
    let result: TestResult = async {
        let rows = ExistingRows::seed(&fixture.admin).await?;
        for var in ["cancelled", "written"] {
            sqlx::query("INSERT INTO schedule(schedule_id,build_id,cron,ns,var,active) VALUES($1,$2,'@at:2030-01-01T00:00:00Z','::run-at',$3,true)")
                .bind(Uuid::now_v7()).bind(rows.build).bind(var).execute(&fixture.admin).await?;
        }
        let migrator = connect(&fixture.owner_uri).await?;
        migrations_through(53).await?.run(&migrator).await?;

        // A write under way holds the second row, so the update stops there
        // with the first one locked, and the cancel of the first comes next.
        let waiting = async |sessions: i64| {
            for _ in 0..500 {
                let blocked: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE datname=current_database() AND wait_event_type='Lock'",
                )
                .fetch_one(&fixture.admin)
                .await?;
                if blocked >= sessions {
                    return Ok(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(sqlx::Error::Protocol(format!("{sessions} sessions never waited")))
        };
        let server = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(fixture.admin.connect_options().as_ref().clone())
            .await?;
        let mut write = server.begin().await?;
        sqlx::query("UPDATE hot.schedule SET active=active WHERE var='written'")
            .execute(&mut *write)
            .await?;
        let last = migrations_through(54).await?;
        // Without the retry of `run_migrations`, which would hide a deadlock.
        let (migrated, cancelled) = tokio::join!(last.run(&migrator), async {
            waiting(1).await?;
            let cancel = sqlx::query("UPDATE hot.schedule SET active=false WHERE var='cancelled'")
                .execute(&server);
            let (cancelled, released) = tokio::join!(cancel, async {
                waiting(2).await?;
                write.commit().await
            });
            released?;
            cancelled
        });
        assert_eq!(cancelled?.rows_affected(), 1, "the cancel goes through");
        migrated?;
        server.close().await;
        migrator.close().await;

        let schedules: Vec<(String, bool, bool)> = sqlx::query_as(
            "SELECT var, active, run_at IS NOT NULL FROM hot.schedule WHERE ns='::run-at' ORDER BY var",
        )
        .fetch_all(&fixture.admin)
        .await?;
        assert_eq!(
            schedules,
            [("cancelled".to_string(), false, true), ("written".to_string(), true, true)]
        );
        fixture.upgrade().await?;
        assert_latest_ledger(&fixture.owner).await?;
        Ok(())
    }
    .await;
    fixture.cleanup().await?;
    result
}

/// A server that doesn't check the schema version can start while migrations
/// run. Until 065 has hashed every store key that is not a string, a read at one
/// must fail, not report that there is no entry.
#[tokio::test]
async fn store_reads_by_key_hash_fail_until_every_key_has_one() -> TestResult {
    use hot::store::Store;
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        return Ok(());
    };
    let fixture = UpgradeDatabase::new(&admin_uri, 63).await?;
    let result: TestResult = async {
        let (user, org, env) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        sqlx::query("INSERT INTO \"user\"(user_id,email,created_by_user_id) VALUES($1,'store@example.test',$1)")
            .bind(user).execute(&fixture.admin).await?;
        sqlx::query("INSERT INTO org(org_id,name,slug,created_by_user_id) VALUES($1,'store','store',$2)")
            .bind(org).bind(user).execute(&fixture.admin).await?;
        sqlx::query("INSERT INTO env(env_id,org_id,name,created_by_user_id) VALUES($1,$2,'production',$3)")
            .bind(env).bind(org).bind(user).execute(&fixture.admin).await?;
        sqlx::query("INSERT INTO store_map_entry(org_id,env_id,store_name,key,value) VALUES($1,$2,'s','7','1'),($1,$2,'s','\"7\"','2')")
            .bind(org).bind(env).execute(&fixture.admin).await?;

        let pool = db::create_db_pool(&hot::val!({
            "uri": fixture.owner_uri.clone(),
            "rls": {"enforce": false},
        }))
        .await?;
        let store = hot::store::postgres::PgStore::new(std::sync::Arc::new(pool), org, env);
        let (number, text) = (serde_json::json!(7), serde_json::json!("7"));
        for through in [64, 65, 66] {
            migrations_through(through).await?.run(&fixture.owner).await?;
            for error in [
                store.get("s", &number).await.err(),
                store.increment("s", number.clone(), 1).await.err(),
                store.delete("s", &number).await.err(),
            ] {
                let error = error.ok_or("a read by key hash should fail")?;
                assert!(error.contains("store_key_hash"), "{through}: {error}");
            }
            assert!(store.get("s", &text).await?.is_some(), "{through}");
        }
        fixture.upgrade().await?;
        assert_eq!(store.increment("s", number.clone(), 1).await?, 2);
        assert!(store.delete("s", &number).await?);
        assert_eq!(store.length("s").await?, 1);
        Ok(())
    }
    .await;
    fixture.cleanup().await?;
    result
}

/// Both pollers run this at once, so it must not match its own text.
const BUILD_SESSION: &str = "SELECT pid FROM pg_stat_activity \
     WHERE datname=current_database() AND state='active' \
     AND query LIKE '%CREATE INDEX CONCURRENTLY%' AND query NOT LIKE '%pg_stat_activity%'";

/// 025 builds an index that every trace write maintains, on what can be a very
/// large table. It must neither block those writes nor give up on the build
/// because an old transaction is open, and a build that died must not count.
/// Migrators starting together queue for it, rather than deadlocking with it.
#[tokio::test]
async fn call_index_build_waits_for_old_transactions_and_replaces_a_dead_build() -> TestResult {
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        return Ok(());
    };
    let fixture = UpgradeDatabase::new(&admin_uri, 24).await?;
    let result: TestResult = async {
        let valid = |index: &'static str| {
            let owner = fixture.owner.clone();
            async move {
                sqlx::query_scalar::<_, bool>(
                    "SELECT i.indisvalid FROM pg_index i JOIN pg_class c ON c.oid=i.indexrelid \
                     JOIN pg_namespace n ON n.oid=c.relnamespace \
                     WHERE n.nspname='hot' AND c.relname=$1",
                )
                .bind(index)
                .fetch_optional(&owner)
                .await
            }
        };
        // An open snapshot holds a concurrent build back until it ends.
        let mut request = fixture.owner.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .execute(&mut *request)
            .await?;
        sqlx::query("SELECT 1 FROM hot.org LIMIT 1")
            .execute(&mut *request)
            .await?;
        // A build that gave up on it leaves an invalid index, which 025's
        // IF NOT EXISTS would otherwise accept.
        let dead = connect(&fixture.owner_uri).await?;
        let mut build = dead.acquire().await?;
        build.execute("SET lock_timeout='100ms'").await?;
        let error = build
            .execute("CREATE INDEX CONCURRENTLY call_env_start_time_size_idx ON hot.call(env_id,start_time) INCLUDE (size)")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("lock timeout"), "{error}");
        drop(build);
        dead.close().await;
        assert_eq!(valid("call_env_start_time_size_idx").await?, Some(false));
        // A statement timeout set on the role must not cancel a build or its
        // cleanup, and applies again to everything else.
        fixture
            .admin
            .execute(sqlx::AssertSqlSafe(format!(
                "ALTER ROLE {} IN DATABASE {} SET statement_timeout='1h'; \
                 CREATE FUNCTION public.check_timeout() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN \
                   IF current_query() NOT LIKE '%_sqlx_migrations%' AND current_setting('statement_timeout') <> \
                     (CASE WHEN current_query() ~ '(-- no-transaction|^DROP INDEX CONCURRENTLY)' THEN '0' ELSE '1h' END) \
                   THEN RAISE EXCEPTION 'statement_timeout is % in %', current_setting('statement_timeout'), current_query(); \
                   END IF; END $$; \
                 CREATE EVENT TRIGGER check_timeout ON ddl_command_start EXECUTE FUNCTION public.check_timeout()",
                fixture.owner_role, fixture.database
            )))
            .await?;
        let until_building = |admin: PgPool| async move {
            for _ in 0..500 {
                let session: Option<i32> = sqlx::query_scalar(BUILD_SESSION)
                    .fetch_optional(&admin)
                    .await?;
                if let Some(session) = session {
                    return Ok(session);
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(sqlx::Error::Protocol("the index build never started".into()))
        };
        let (run, env) = (Uuid::now_v7(), Uuid::now_v7());
        let during_build = tokio::spawn({
            let (admin, building) = (fixture.admin.clone(), until_building(fixture.admin.clone()));
            async move {
                let builder = building.await?;
                // Longer than the lock timeout and PostgreSQL's deadlock check.
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                let still_building = sqlx::query_scalar::<_, i32>(BUILD_SESSION)
                    .fetch_optional(&admin)
                    .await?
                    == Some(builder);
                // A migrator blocked here would hold a snapshot the build waits for.
                let migrator_blocked: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
                     WHERE datname=current_database() AND wait_event='advisory')",
                )
                .fetch_one(&admin)
                .await?;
                let mut write = admin.begin().await?;
                sqlx::raw_sql(
                    "SET LOCAL lock_timeout='1s'; SET LOCAL session_replication_role=replica",
                )
                .execute(&mut *write)
                .await?;
                sqlx::query("INSERT INTO hot.call(call_id,run_id,env_id,function_name,static_scope,runtime_path,call_depth,start_time,size) VALUES($1,$2,$3,'::build/test','root','root',0,now(),41)")
                    .bind(Uuid::now_v7()).bind(run).bind(env).execute(&mut *write).await?;
                write.commit().await?;
                request.rollback().await?;
                Ok::<_, sqlx::Error>((still_building, migrator_blocked))
            }
        });
        let builder = hot::val!({
            "uri": fixture.runtime_uri.clone(),
            "migration-uri": fixture.owner_uri.clone(),
            "migration-lock-timeout-ms": 100,
        });
        let queued = hot::val!({
            "uri": fixture.runtime_uri.clone(),
            "migration-uri": fixture.owner_uri.clone(),
        });
        let building = until_building(fixture.admin.clone());
        let (first, second) = tokio::join!(db::run_migrations(&builder), async {
            building.await.expect("the build should start");
            db::run_migrations(&queued).await
        });
        first?;
        second?;
        fixture
            .admin
            .execute("DROP EVENT TRIGGER check_timeout")
            .await?;
        let (still_building, migrator_blocked) = during_build.await??;
        assert!(still_building, "the build waits out the lock timeout");
        assert!(!migrator_blocked, "the second migrator queues by polling");
        assert_latest_ledger(&fixture.owner).await?;
        assert_eq!(valid("call_env_start_time_size_idx").await?, Some(true));
        assert_eq!(valid("call_env_start_time_idx").await?, None);
        // The write made during the build is in the index.
        let mut read = fixture.admin.begin().await?;
        sqlx::raw_sql("SET LOCAL enable_seqscan=off; SET LOCAL enable_bitmapscan=off")
            .execute(&mut *read)
            .await?;
        let size: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(size),0)::bigint FROM hot.call WHERE env_id=$1",
        )
        .bind(env)
        .fetch_one(&mut *read)
        .await?;
        assert_eq!(size, 41);
        read.rollback().await?;
        // Migrating again finds nothing to do, and keeps the settled index.
        fixture.upgrade().await?;
        assert_eq!(valid("call_env_start_time_size_idx").await?, Some(true));
        Ok(())
    }
    .await;
    fixture.cleanup().await?;
    result
}

/// A runtime that missed re-provisioning, or started before the migration,
/// used to pass every startup check and fail each request instead.
#[tokio::test]
async fn runtime_refuses_missing_grants_and_a_schema_behind_its_release() -> TestResult {
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        return Ok(());
    };
    let fixture = UpgradeDatabase::new(&admin_uri, 16).await?;
    let result: TestResult = async {
        fixture.upgrade().await?;
        fixture.provision_ok().await?;
        let conf = hot::val!({"uri": fixture.runtime_uri.clone()});
        let runtime = || db::create_db_pool(&conf);
        runtime().await?;
        fixture
            .owner
            .execute(sqlx::AssertSqlSafe(format!(
                "REVOKE ALL ON hot.api_key_issuer FROM {}",
                fixture.runtime_role
            )))
            .await?;
        let error = runtime()
            .await
            .err()
            .expect("missing grants refused")
            .to_string();
        assert!(error.contains("api_key_issuer"), "{error}");
        assert!(error.contains("provision_runtime.sql"), "{error}");
        fixture.provision_ok().await?;
        runtime().await?;
        fixture
            .owner
            .execute("COMMENT ON SCHEMA hot IS 'Hot schema migration 21'")
            .await?;
        let error = runtime()
            .await
            .err()
            .expect("old schema refused")
            .to_string();
        assert!(error.contains("migration 21"), "{error}");
        assert!(error.contains("hot db migrate"), "{error}");
        Ok(())
    }
    .await;
    fixture.cleanup().await?;
    result
}

/// The tables whose read policies `scope_lists_once_per_statement` and
/// `scope_env_once_per_statement` change, and one that reads through a changed
/// policy, with an id for each row.
const LISTED_TABLES: [(&str, &str); 10] = [
    ("env", "env_id"),
    ("run", "run_id"),
    ("event", "event_id"),
    ("task", "task_id"),
    ("call", "call_id"),
    ("file", "file_id"),
    ("blob_object", "blob_object_id"),
    ("store_map_entry", "(key#>>'{}')::uuid"),
    ("alert", "alert_id"),
    ("alert_delivery", "alert_delivery_id"),
];

/// What a scope grants, stated apart from the policies.
#[derive(Default)]
struct Grant {
    orgs: Vec<Uuid>,
    envs: Vec<Uuid>,
    /// Billing: everything these organizations and their environments own.
    account: Vec<Uuid>,
    /// Organizations whose environments it may list, and nothing in them.
    directory: Vec<Uuid>,
    /// Tables this scope reads whole.
    whole: &'static [&'static str],
}

impl Grant {
    /// The granted rows, read by a superuser, whom no policy restricts.
    async fn rows(&self, admin: &PgPool, table: &str) -> TestResult<Vec<Uuid>> {
        let id = LISTED_TABLES.iter().find(|t| t.0 == table).unwrap().1;
        let granted = match table {
            "env" => "r.env_id=ANY($2) OR r.org_id=ANY($3) OR r.org_id=ANY($4)",
            "run" | "event" | "task" | "call" => {
                "r.env_id=ANY($2) OR EXISTS(SELECT 1 FROM env e WHERE e.env_id=r.env_id AND e.org_id=ANY($3))"
            }
            "file" | "blob_object" => {
                "r.org_id=ANY($1) AND (r.env_id IS NULL OR r.env_id=ANY($2)) OR r.org_id=ANY($3)"
            }
            "store_map_entry" => "r.org_id=ANY($1) AND r.env_id=ANY($2) OR r.org_id=ANY($3)",
            "alert" => "r.org_id=ANY($1) AND r.env_id=ANY($2)",
            "alert_delivery" => {
                "EXISTS(SELECT 1 FROM alert a WHERE a.alert_id=r.alert_id AND a.org_id=ANY($1) AND a.env_id=ANY($2))"
            }
            _ => unreachable!("{table}"),
        };
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT {id} FROM {table} r WHERE ($5 OR {granted}) AND ($1::uuid[],$2::uuid[],$3::uuid[],$4::uuid[]) IS NOT NULL ORDER BY 1"
        )))
        .bind(&self.orgs)
        .bind(&self.envs)
        .bind(&self.account)
        .bind(&self.directory)
        .bind(self.whole.contains(&table))
        .fetch_all(admin)
        .await?)
    }
}

async fn visible_rows(runtime: &mut sqlx::PgConnection, table: &str) -> TestResult<Vec<Uuid>> {
    let id = LISTED_TABLES.iter().find(|t| t.0 == table).unwrap().1;
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {id} FROM {table} ORDER BY 1"
    )))
    .fetch_all(runtime)
    .await?)
}

/// `scope_lists_once_per_statement` reads a scope's tenant lists once per
/// statement instead of once per row, and `scope_env_once_per_statement` its one
/// environment. Under every kind of scope each table must show exactly the rows
/// that it showed before the migrations and that the scope names, and let no
/// other row be written.
#[tokio::test]
async fn scope_lists_read_once_grant_the_same_rows() -> TestResult {
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        return Ok(());
    };
    let shipped = migrations_through(i64::MAX).await?;
    let version_of = |description: &str| {
        shipped
            .iter()
            .find(|migration| migration.description == description)
            .expect("the migration ships")
            .version
    };
    let lists = version_of("scope lists once per statement");
    let one_env = version_of("scope env once per statement");
    let fixture = UpgradeDatabase::new(&admin_uri, lists - 1).await?;
    let result: TestResult = async {
        fixture.provision_ok().await?;
        let admin = &fixture.admin;
        let ids = || std::array::from_fn::<Uuid, 4, _>(|_| Uuid::new_v4());
        // Two accounts with a child each, and one whose environments are too
        // many for hot.apply_scope to list.
        let ([a, a_child, b, b_child], [a1, a2, a3, b1], [b2, large, user, _]) =
            (ids(), ids(), ids());
        let mut seed = admin.begin().await?;
        // Rows no trigger would accept, whose organization doesn't own their
        // environment, must be judged as before too.
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *seed)
            .await?;
        for (org, parent) in [
            (a, None),
            (a_child, Some(a)),
            (b, None),
            (b_child, Some(b)),
            (large, None),
        ] {
            sqlx::query("INSERT INTO org(org_id,parent_org_id,name,slug,created_by_user_id) VALUES($1,$2,'lists',$1::uuid::text,$3)")
                .bind(org).bind(parent).bind(user).execute(&mut *seed).await?;
        }
        for (env, org) in [(a1, a), (a2, a), (a3, a_child), (b1, b), (b2, b_child)] {
            sqlx::query("INSERT INTO env(env_id,org_id,name,created_by_user_id) VALUES($1,$2,$1::uuid::text,$3)")
                .bind(env).bind(org).bind(user).execute(&mut *seed).await?;
        }
        sqlx::query("INSERT INTO env(env_id,org_id,name,created_by_user_id) SELECT gen_random_uuid(),$1,n::text,$2 FROM generate_series(1,257) n")
            .bind(large).bind(user).execute(&mut *seed).await?;
        for insert in [
            "INSERT INTO run(run_id,env_id,stream_id,build_id,run_type_id) SELECT gen_random_uuid(),env_id,gen_random_uuid(),gen_random_uuid(),1 FROM env",
            "INSERT INTO event(event_id,env_id,stream_id,event_type,event_data,event_time,created_by_user_id) SELECT gen_random_uuid(),env_id,gen_random_uuid(),'e','{}',now(),created_by_user_id FROM env",
            "INSERT INTO task(task_id,env_id,stream_id,build_id,function_name) SELECT gen_random_uuid(),env_id,gen_random_uuid(),gen_random_uuid(),'f' FROM env",
            "INSERT INTO call(call_id,run_id,env_id,function_name,static_scope,runtime_path,call_depth,start_time) SELECT gen_random_uuid(),gen_random_uuid(),env_id,'f','root','root',0,now() FROM env",
            "INSERT INTO file(file_id,path,size,storage_backend,org_id,env_id,created_by_user_id) SELECT gen_random_uuid(),gen_random_uuid()::text,1,'local',o.org_id,e.env_id,o.created_by_user_id FROM org o CROSS JOIN (SELECT env_id FROM env UNION ALL SELECT NULL) e",
            "INSERT INTO blob_object(blob_object_id,org_id,env_id,hash,size,storage_backend,storage_path) SELECT gen_random_uuid(),o.org_id,e.env_id,gen_random_uuid()::text,1,'local','p' FROM org o CROSS JOIN (SELECT env_id FROM env UNION ALL SELECT NULL) e",
            "INSERT INTO store_map_entry(org_id,env_id,store_name,key,value) SELECT o.org_id,e.env_id,'s',to_jsonb(gen_random_uuid()::text),'1' FROM org o CROSS JOIN env e",
            "INSERT INTO alert(alert_id,org_id,env_id,channel,data) SELECT gen_random_uuid(),o.org_id,e.env_id,'c','{}' FROM org o CROSS JOIN env e",
            "INSERT INTO alert_delivery(alert_delivery_id,alert_id,subscription_id,destination_id) SELECT gen_random_uuid(),alert_id,gen_random_uuid(),gen_random_uuid() FROM alert",
        ] {
            sqlx::query(insert).execute(&mut *seed).await?;
        }
        seed.commit().await?;

        let environment = |org_id, env_id| DatabaseScope::Environment { org_id, env_id };
        let read_set = |orgs: &[Uuid], envs: &[Uuid]| DatabaseScope::ReadSet {
            org_ids: orgs.to_vec(),
            env_ids: envs.to_vec(),
        };
        let maintenance = |operation, org_id| DatabaseScope::Maintenance { operation, org_id };
        let billing = |org| maintenance(MaintenanceOperation::Billing, Some(org));
        let owns = |orgs: &[Uuid], envs: &[Uuid]| Grant {
            orgs: orgs.to_vec(),
            envs: envs.to_vec(),
            ..Default::default()
        };
        let account = |orgs: &[Uuid]| Grant {
            account: orgs.to_vec(),
            ..Default::default()
        };
        let directory = |listed: &[Uuid], orgs: &[Uuid]| Grant {
            orgs: orgs.to_vec(),
            directory: listed.to_vec(),
            ..Default::default()
        };
        let whole = |whole: &'static [&'static str]| Grant {
            whole,
            ..Default::default()
        };
        let nothing = Grant::default;
        let mut scopes = vec![
            (environment(a, a1), owns(&[a], &[a1])),
            (environment(b_child, b2), owns(&[b_child], &[b2])),
            // An environment of another organization grants none of its rows.
            (environment(b, a1), owns(&[b], &[])),
            (DatabaseScope::Organization { org_id: a }, directory(&[a], &[a])),
            (read_set(&[a], &[a1, a2]), owns(&[a], &[a1, a2])),
            (read_set(&[a, a_child, b], &[a1, a3, b1, a1]), owns(&[a, a_child, b], &[a1, a3, b1])),
            (read_set(&[a], &[a1, a3, b1]), owns(&[a], &[a1])),
            (read_set(&[a, b], &[]), owns(&[a, b], &[])),
            (read_set(&[Uuid::new_v4()], &[a1]), nothing()),
            (billing(a), account(&[a, a_child])),
            (billing(a_child), account(&[a_child])),
            (billing(b), account(&[b, b_child])),
            (billing(large), account(&[large])),
            (billing(Uuid::new_v4()), nothing()),
            (maintenance(MaintenanceOperation::Queue, None), whole(&["env", "run", "event", "task", "call"])),
            (maintenance(MaintenanceOperation::Scheduler, None), whole(&["env", "run", "event", "task", "call"])),
            (
                maintenance(MaintenanceOperation::Retention, None),
                whole(&["env", "run", "event", "task", "call", "file", "alert", "alert_delivery"]),
            ),
            (
                maintenance(MaintenanceOperation::Alerts, None),
                whole(&["env", "run", "event", "task", "call", "alert", "alert_delivery"]),
            ),
            (maintenance(MaintenanceOperation::BlobGc, None), whole(&["env", "blob_object"])),
            (maintenance(MaintenanceOperation::Email, None), nothing()),
            (maintenance(MaintenanceOperation::StoreProvisioning, None), nothing()),
            (
                maintenance(MaintenanceOperation::OrganizationProvisioning, Some(a)),
                directory(&[a, a_child], &[]),
            ),
            (DatabaseScope::User { user_id: user }, nothing()),
        ];
        for operation in [
            BootstrapOperation::Authentication,
            BootstrapOperation::Routing,
            BootstrapOperation::Membership,
            BootstrapOperation::Onboarding,
        ] {
            scopes.push((DatabaseScope::Bootstrap(operation), whole(&["env"])));
        }
        scopes.push((
            DatabaseScope::Bootstrap(BootstrapOperation::BillingWebhook),
            nothing(),
        ));

        let mut granted = Vec::new();
        for (scope, grant) in &scopes {
            for (table, ..) in LISTED_TABLES {
                granted.push((scope, table, grant.rows(admin, table).await?));
            }
        }

        // One connection throughout, so each statement stays prepared while
        // the policies and the scope change under it.
        let runtime = connect(&fixture.runtime_uri).await?;
        let mut session = runtime.acquire().await?;
        for version in [lists - 1, lists, one_env - 1, one_env] {
            let owner = connect(&fixture.owner_uri).await?;
            migrations_through(version).await?.run(&owner).await?;
            owner.close().await;
            for plan in ["auto", "force_generic_plan"] {
                session
                    .execute(sqlx::AssertSqlSafe(format!("SET plan_cache_mode={plan}")))
                    .await?;
                for scope_rows in granted.chunks(LISTED_TABLES.len()) {
                    let mut tx = sqlx::Connection::begin(&mut *session).await?;
                    scope_rows[0].0.apply_to_connection(&mut tx).await?;
                    for (scope, table, rows) in scope_rows {
                        assert_eq!(
                            &visible_rows(&mut tx, table).await?,
                            rows,
                            "{table} at {version} under {scope:?}"
                        );
                    }
                    tx.rollback().await?;
                }
                for (table, ..) in LISTED_TABLES {
                    assert!(visible_rows(&mut session, table).await?.is_empty());
                }
            }
        }

        // Applying another scope in the same transaction takes effect at the
        // next statement, whose plan is already prepared.
        let mut tx = sqlx::Connection::begin(&mut *session).await?;
        let switches = granted.chunks(LISTED_TABLES.len());
        for scope_rows in switches.clone().chain(switches.rev()) {
            // A read set also makes the transaction read-only for good.
            scope_rows[0].0.apply_to_connection(&mut tx).await?;
            for (scope, table, rows) in scope_rows {
                assert_eq!(
                    &visible_rows(&mut tx, table).await?,
                    rows,
                    "{table} after switching to {scope:?}"
                );
            }
        }
        tx.rollback().await?;

        // A list set without hot.apply_scope is unverified and grants nothing.
        let mut tx = sqlx::Connection::begin(&mut *session).await?;
        sqlx::query("SELECT set_config('hot.scope_mode','read_set',true),set_config('hot.scope_orgs',$1,true),set_config('hot.scope_envs',$2,true)")
            .bind(serde_json::json!([a]).to_string())
            .bind(serde_json::json!([a1]).to_string())
            .execute(&mut *tx)
            .await?;
        assert!(visible_rows(&mut tx, "run").await?.is_empty());
        assert!(visible_rows(&mut tx, "event").await?.is_empty());
        assert!(visible_rows(&mut tx, "store_map_entry").await?.is_empty());
        tx.rollback().await?;

        // Nor does one environment that hot.apply_scope didn't verify.
        let mut tx = sqlx::Connection::begin(&mut *session).await?;
        sqlx::query("SELECT set_config('hot.scope_mode','environment',true),set_config('hot.scope_org',$1,true),set_config('hot.scope_env',$2,true)")
            .bind(a.to_string())
            .bind(a1.to_string())
            .execute(&mut *tx)
            .await?;
        assert!(visible_rows(&mut tx, "run").await?.is_empty());
        assert!(visible_rows(&mut tx, "event").await?.is_empty());
        tx.rollback().await?;

        for (scope, _) in &scopes {
            let mut tx = sqlx::Connection::begin(&mut *session).await?;
            scope.apply_to_connection(&mut tx).await?;
            for (table, ..) in LISTED_TABLES {
                // Reading a list, or the one environment of a scope, per row is
                // what made these policies slow.
                let plan: Vec<String> =
                    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("EXPLAIN SELECT * FROM {table}")))
                        .fetch_all(&mut *tx)
                        .await?;
                // `env` still parses a read set's own lists: they are its size.
                let per_row: &[&str] = match table {
                    "env" => &["scope_billing_org("],
                    "run" | "event" => {
                        &["scope_billing_org(", "::uuid[]", "::jsonb", "scope_env_verified"]
                    }
                    _ => &["scope_billing_org(", "::uuid[]", "::jsonb"],
                };
                for filter in plan.iter().filter(|line| line.contains("Filter: ")) {
                    for call in per_row {
                        assert!(!filter.contains(call), "{table}: {filter}");
                    }
                }
            }
            tx.rollback().await?;
        }

        // Reading an account never allows changing it, and an environment
        // changes only its own rows.
        for (scope, changed) in [
            (billing(a), 0),
            (DatabaseScope::Organization { org_id: a }, 0),
            (environment(b, a1), 0),
            (environment(a, a1), 1),
        ] {
            for (table, column) in [
                ("task", "worker_id"),
                ("run", "agent_type"),
                ("event", "event_type"),
            ] {
                let mut tx = sqlx::Connection::begin(&mut *session).await?;
                scope.apply_to_connection(&mut tx).await?;
                let update = format!("UPDATE {table} SET {column}='changed'");
                assert_eq!(
                    sqlx::query(sqlx::AssertSqlSafe(update))
                        .execute(&mut *tx)
                        .await?
                        .rows_affected(),
                    changed,
                    "{table} under {scope:?}"
                );
                tx.rollback().await?;
            }
        }
        let mut tx = sqlx::Connection::begin(&mut *session).await?;
        read_set(&[a], &[a1]).apply_to_connection(&mut tx).await?;
        assert!(
            sqlx::query("UPDATE task SET worker_id='changed'")
                .execute(&mut *tx)
                .await
                .is_err()
        );
        tx.rollback().await?;
        let mut tx = sqlx::Connection::begin(&mut *session).await?;
        environment(a, a1).apply_to_connection(&mut tx).await?;
        assert!(
            sqlx::query("INSERT INTO store_map_entry(org_id,env_id,store_name,key,value) VALUES($1,$2,'s','\"forged\"','1')")
                .bind(b)
                .bind(b1)
                .execute(&mut *tx)
                .await
                .is_err()
        );
        tx.rollback().await?;
        Ok(())
    }
    .await;
    fixture.cleanup().await?;
    result
}
