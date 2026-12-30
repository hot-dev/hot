//! Profile resolution for `hot.profile.<name>` configuration.
//!
//! A profile bundles a user/org/env identity (typically loaded from
//! `~/.hot/profile.hot`) and is used by commands that touch the local DB
//! directly (`--local` mode). These helpers extract the human-readable
//! identifiers and resolve them to UUIDs against the database.

pub(crate) use hot::profile::{resolve_cli_identity, resolve_profile_to_uuids};
use hot::val::Val;
use uuid::Uuid;

/// Pull the exact selected identity, honoring canonical `hot.set.profile`.
pub(crate) fn extract_profile_identifiers(
    conf: &Val,
) -> Result<Option<hot::profile::ProfileIdentifiers>, String> {
    hot::profile::selected_profile_identifiers(conf)
}

pub(crate) async fn create_cli_db_pool(conf: &Val) -> Result<hot::db::DatabasePool, String> {
    Ok(CliDatabase::open(conf).await?.pool)
}

/// The configured database and the identity a command has in it. A command
/// with several steps opens it once and hands it to each of them.
pub(crate) struct CliDatabase {
    /// Scoped to the identity's environment.
    pub pool: hot::db::DatabasePool,
    pub user_id: Uuid,
    pub env_id: Uuid,
    pub org_id: Uuid,
}

impl CliDatabase {
    pub(crate) async fn open(conf: &Val) -> Result<Self, String> {
        let pool = hot::db::create_db_pool(conf)
            .await
            .map_err(|e| e.to_string())?;
        Self::over(pool, conf).await
    }

    /// The same over a pool that is already open.
    pub(crate) async fn over(pool: hot::db::DatabasePool, conf: &Val) -> Result<Self, String> {
        let (user_id, env_id, org_id) = resolve_cli_identity(&pool, conf).await?;
        Ok(Self {
            pool: pool.with_scope(hot::db::DatabaseScope::Environment { org_id, env_id }),
            user_id,
            env_id,
            org_id,
        })
    }

    /// The exact selected environment, never the organization's default.
    pub(crate) async fn environment(&self) -> Result<(hot::db::Env, hot::db::Org), String> {
        let env = hot::db::Env::get_env_uncached(&self.pool, &self.env_id)
            .await
            .map_err(|e| e.to_string())?;
        let org = hot::db::Org::get_org_uncached(&self.pool, &self.org_id)
            .await
            .map_err(|e| e.to_string())?;
        if env.org_id != self.org_id || !env.active {
            return Err(
                "Selected environment is inactive or belongs to another organization".into(),
            );
        }
        Ok((env, org))
    }
}

/// Load the exact selected environment, never the organization's default.
pub(crate) async fn resolve_cli_environment(
    db: &hot::db::DatabasePool,
    conf: &Val,
) -> Result<(Uuid, hot::db::Env, hot::db::Org), String> {
    let db = CliDatabase::over(db.clone(), conf).await?;
    let (env, org) = db.environment().await?;
    Ok((db.user_id, env, org))
}

pub(crate) async fn ensure_build_environment(
    db: &hot::db::DatabasePool,
    build_id: &Uuid,
    env_id: &Uuid,
) -> Result<(), String> {
    let owner = hot::db::Build::get_env_id_for_build(db, build_id)
        .await
        .map_err(|_| "Build not found in the selected environment".to_string())?;
    if owner != *env_id {
        return Err("Build not found in the selected environment".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn profile_selects_second_environment_without_falling_back_to_default() {
        let db = hot::db::test_db().await;
        let fixture = hot::db::insert_test_data(&db).await.unwrap();
        let user = hot::db::User::get_user(&db, &fixture.user_id)
            .await
            .unwrap();
        let org = hot::db::Org::get_org_uncached(&db, &fixture.org_id)
            .await
            .unwrap();
        let selected = Uuid::new_v4();
        hot::db::Env::insert_env(&db, &selected, &org.org_id, "second", &user.user_id)
            .await
            .unwrap();
        let conf = hot::val!({"set":{"profile":"chosen"},"profile":{"chosen":{
            "user":{"email":user.email},"org":{"slug":org.slug},"env":{"name":"second"}
        }}});
        let (resolved_user, env, resolved_org) = resolve_cli_environment(&db, &conf).await.unwrap();
        assert_eq!(
            (resolved_user, env.env_id, resolved_org.org_id),
            (fixture.user_id, selected, fixture.org_id)
        );
        assert_ne!(env.env_id, fixture.env_id);
        assert!(resolve_cli_identity(&db, &hot::val!({})).await.is_err());
        assert!(
            ensure_build_environment(&db, &fixture.build_id, &selected)
                .await
                .is_err()
        );
        ensure_build_environment(&db, &fixture.build_id, &fixture.env_id)
            .await
            .unwrap();
        assert!(
            resolve_cli_identity(&db, &hot::val!({"set":{"profile":"missing"}}))
                .await
                .unwrap_err()
                .contains("Configured profile")
        );
    }
    #[tokio::test]
    async fn canonical_child_profile_and_conflicting_legacy_selector_fail_closed() {
        let db = hot::db::test_db().await;
        let fixture = hot::db::insert_test_data(&db).await.unwrap();
        let user = hot::db::User::get_user(&db, &fixture.user_id)
            .await
            .unwrap();
        let account_id = uuid::Uuid::new_v4();
        hot::db::Org::insert_org(
            &db,
            &account_id,
            "Test account",
            "profile-account",
            "organization",
            &fixture.user_id,
        )
        .await
        .unwrap();
        hot::db::OrgUser::insert_org_user(
            &db,
            &uuid::Uuid::new_v4(),
            &account_id,
            &fixture.user_id,
            Some(2),
            &fixture.user_id,
        )
        .await
        .unwrap();
        let child = hot::db::Org::create_child(
            &db,
            &account_id,
            &fixture.user_id,
            &hot::db::org::CreateChild {
                name: "Child".into(),
                slug: "profile-child".into(),
                external_id: None,
                idempotency_key: "profile-child".into(),
                hosted: false,
            },
        )
        .await
        .unwrap();
        let conf = hot::val!({"set":{"profile":"child"},"profile":{"child":{
            "user":{"email":user.email},"org":{"slug":child.org.slug},"env":{"name":"development"}
        }}});
        let (_, env, org) = resolve_cli_environment(&db, &conf).await.unwrap();
        assert_eq!((env.env_id, org.org_id), (child.env_id, child.org.org_id));
        let missing = conf.merge(&hot::val!({"set":{"profile":"missing"}}));
        assert!(resolve_cli_environment(&db, &missing).await.is_err());
        let malformed = conf.merge(&hot::val!({"set":{"profile":42}}));
        assert!(resolve_cli_environment(&db, &malformed).await.is_err());
    }
}
