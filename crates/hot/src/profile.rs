use crate::db::{BootstrapOperation, Build, DatabasePool, DatabaseScope, Env, Org, Project, User};
use crate::val;
use crate::val::Val;
use uuid::Uuid;

/// Resolve the `set.profile` selector. An invalid selector must never
/// silently select another scope.
pub fn selected_profile_name(conf: &Val) -> Result<String, String> {
    fn selector(conf: &Val, section: &str, key: &str) -> Result<Option<String>, String> {
        let Some(container) = conf.get(section) else {
            return Ok(None);
        };
        if !matches!(container, Val::Map(_)) {
            return Err(format!("Profile configuration '{section}' must be a map"));
        }
        match container.get(key) {
            None => Ok(None),
            Some(Val::Str(value)) if !value.trim().is_empty() => Ok(Some(value.to_string())),
            Some(_) => Err(format!(
                "Profile selector '{section}.{key}' must be a nonempty string"
            )),
        }
    }
    Ok(selector(conf, "set", "profile")?.unwrap_or_else(|| "local-dev".into()))
}

pub type ProfileIdentifiers = (String, String, String);

/// Extract the exact selected profile, without coercing invalid identity values.
/// Only a configuration with no profiles and no selector can return `None`.
pub fn selected_profile_identifiers(conf: &Val) -> Result<Option<ProfileIdentifiers>, String> {
    let name = selected_profile_name(conf)?;
    let Some(profiles) = conf.get("profile") else {
        if conf.get("set").and_then(|set| set.get("profile")).is_some() {
            return Err(format!("Configured profile '{name}' does not exist"));
        }
        return Ok(None);
    };
    let profile = profiles
        .get(&name)
        .ok_or_else(|| format!("Configured profile '{name}' does not exist"))?;
    let read = |section: &str, key: &str| -> Result<String, String> {
        match profile.get(section).and_then(|section| section.get(key)) {
            Some(Val::Str(value)) if !value.trim().is_empty() => Ok(value.to_string()),
            _ => Err(format!(
                "Configured profile '{name}' must include a nonempty string {section}.{key}"
            )),
        }
    };
    Ok(Some((
        read("user", "email")?,
        read("org", "slug")?,
        read("env", "name")?,
    )))
}

/// Resolve `(user_email, org_slug, env_name)` to `(user_id, env_id, org_id)`
/// by checking the user exists, is a member of the org, and the env is active.
pub async fn resolve_profile_to_uuids(
    db: &DatabasePool,
    user_email: &str,
    org_slug: &str,
    env_name: &str,
) -> Result<(Uuid, Uuid, Uuid), String> {
    let scoped = db.with_scope(DatabaseScope::Bootstrap(BootstrapOperation::Membership));
    let db = &scoped;

    let user = match User::get_user_by_email(db, user_email).await {
        Ok(user) => user,
        Err(_) => {
            return Err(format!(
                "Profile error: User with email '{}' not found or not active. Run `hot init` \
                 to create the local identity; on PostgreSQL, pass the schema owner's \
                 --db.migration-uri",
                user_email
            ));
        }
    };

    let org = match Org::get_org_by_slug(db, org_slug).await {
        Ok(org) => org,
        Err(_) => {
            return Err(format!(
                "Profile error: Organization with slug '{}' not found",
                org_slug
            ));
        }
    };

    Org::resolve_user_access(db, &org.org_id, &user.user_id)
        .await
        .map_err(|e| format!("Profile access lookup failed: {e}"))?
        .filter(|access| access.runtime_allowed)
        .ok_or_else(|| {
            format!("Profile user '{user_email}' cannot access active organization '{org_slug}'")
        })?;

    let env = match Env::get_env_by_org_and_name(db, &org.org_id, env_name).await {
        Ok(env) => env,
        Err(_) => {
            return Err(format!(
                "Profile error: Environment '{}' not found in organization '{}'",
                env_name, org_slug
            ));
        }
    };

    if !env.active {
        return Err(format!(
            "Profile error: Environment '{}' in organization '{}' is not active",
            env_name, org_slug
        ));
    }

    Ok((user.user_id, env.env_id, org.org_id))
}

/// Direct-database commands are trusted host operations, but still bind every
/// query to the selected profile. A shared database must never pick its first
/// organization or environment when no profile was supplied.
pub async fn resolve_cli_identity(
    db: &DatabasePool,
    conf: &Val,
) -> Result<(Uuid, Uuid, Uuid), String> {
    if let Some((user, org, env)) = selected_profile_identifiers(conf)? {
        return resolve_profile_to_uuids(db, &user, &org, &env).await;
    }
    if conf.get("profile").is_some() {
        return Err("Configured profile must include user.email, org.slug, and env.name; refusing to select a default identity".into());
    }
    let metadata = db.with_scope(DatabaseScope::Bootstrap(BootstrapOperation::Membership));
    let orgs = Org::get_all_orgs(&metadata, Some(2), Some(0))
        .await
        .map_err(|e| e.to_string())?;
    if orgs.len() != 1 {
        return Err("Configure a profile with user.email, org.slug, and env.name for this database; the organization is ambiguous or missing".into());
    }
    let org = &orgs[0];
    let envs = Env::get_envs_by_org(&metadata, &org.org_id)
        .await
        .map_err(|e| e.to_string())?;
    if envs.len() != 1 {
        return Err("Configure profile env.name; the selected organization's environment is ambiguous or missing".into());
    }
    let user = User::get_default_user(&metadata)
        .await
        .map_err(|e| e.to_string())?;
    resolve_profile_to_uuids(&metadata, &user.email, &org.slug, &envs[0].name).await
}

pub fn get_resolved_conf(conf: Val) -> Val {
    let resolved_conf = conf.clone();

    // Invalid selectors are preserved by the merge below and rejected by the
    // strict identity resolver before any database or host-source operation.
    let default_profile_name =
        selected_profile_name(&resolved_conf).unwrap_or_else(|_| "local-dev".to_string());

    // Create the default profile configurations
    let default_profiles_conf = create_default_profiles_conf();

    // Merge with any existing profile configurations
    let mut profiles_conf = default_profiles_conf;
    if let Some(existing_profiles) = resolved_conf.get("profile") {
        profiles_conf = profiles_conf.merge(&existing_profiles);
    }

    // Create the full configuration structure
    let mut full_conf = val!({
        "profile": profiles_conf,
        "set": {
            "profile": default_profile_name
        }
    });

    // Merge with existing configuration
    full_conf = full_conf.merge(&resolved_conf);

    full_conf
}

fn create_default_profiles_conf() -> Val {
    val!({
        "local-dev": {
            "user": {
                "email": "local@hot.dev"
            },
            "org": {
                "slug": "local",
            },
            "env": {
                "name": "development"
            }
        },
    })
}

/// Authorize this host's live source and development context before any cache or filesystem access.
pub async fn authorized_live_project(
    db: &DatabasePool,
    conf: &Val,
    build: &Build,
) -> Result<Project, String> {
    if !crate::env::is_local_dev() || !build.is_live() {
        return Err("Host source is available only for the selected local live build".into());
    }
    // Recheck visibility before any filesystem or cache access. On PostgreSQL
    // this executes under the caller's scope rather than trusting a Build value.
    let current = Build::get_build(db, &build.build_id)
        .await
        .map_err(|_| "Live build is not visible in the current scope".to_string())?;
    if !current.is_live() || current.project_id != build.project_id {
        return Err("Live build identity changed".into());
    }
    let project = Project::get_project(db, &current.project_id)
        .await
        .map_err(|e| format!("Failed to load live project: {e}"))?;
    if !project.active || crate::project::get_project_conf(conf, &project.name).is_none() {
        return Err("Live project is not configured on this host".into());
    }

    let (email, org_slug, env_name) = crate::profile::selected_profile_identifiers(conf)?
        .ok_or_else(|| {
            "An explicit local profile is required before reading host source".to_string()
        })?;
    let metadata = db.with_scope(DatabaseScope::Bootstrap(BootstrapOperation::Membership));
    let user = User::get_user_by_email(&metadata, &email)
        .await
        .map_err(|e| format!("Cannot resolve local profile user: {e}"))?;
    let org = Org::get_org_by_slug(&metadata, &org_slug)
        .await
        .map_err(|e| format!("Cannot resolve local profile organization: {e}"))?;
    let env = Env::get_env_by_org_and_name(&metadata, &org.org_id, &env_name)
        .await
        .map_err(|e| format!("Cannot resolve local profile environment: {e}"))?;
    if !env.active || env.env_id != project.env_id {
        return Err("Live build does not belong to this host's selected environment".into());
    }
    if !Org::resolve_user_access(&metadata, &org.org_id, &user.user_id)
        .await
        .map_err(|e| format!("Cannot authorize local profile: {e}"))?
        .is_some_and(|access| access.runtime_allowed)
    {
        return Err("Local profile cannot access this active organization".into());
    }
    let live = Build::get_live_build_by_project(db, &project.project_id)
        .await
        .map_err(|e| format!("Cannot resolve current live build: {e}"))?;
    if !live.is_some_and(|live| live.build_id == current.build_id) {
        return Err("Requested build is not the current local live build".into());
    }
    Ok(project)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_selector_is_set_profile_and_must_be_a_name() {
        assert_eq!(selected_profile_name(&val!({})).unwrap(), "local-dev");
        assert_eq!(
            selected_profile_name(&val!({"set":{"profile":"child"}})).unwrap(),
            "child"
        );
        // `profile.set` is a profile named `set`, not a selector.
        assert_eq!(
            selected_profile_name(&val!({"profile":{"set":"other"}})).unwrap(),
            "local-dev"
        );
        for conf in [
            val!({"set":{"profile":42}}),
            val!({"set":{"profile":""}}),
            val!({"set":"child"}),
        ] {
            assert!(selected_profile_name(&conf).is_err());
            assert!(selected_profile_name(&get_resolved_conf(conf)).is_err());
        }
    }

    #[test]
    fn selected_identity_never_falls_back_from_missing_or_malformed_profile() {
        let conf = val!({"set":{"profile":"child"},"profile":{
            "local-dev":{"user":{"email":"root@example.test"},"org":{"slug":"root"},"env":{"name":"development"}},
            "child":{"user":{"email":"child@example.test"},"org":{"slug":"child"},"env":{"name":"production"}}
        }});
        assert_eq!(
            selected_profile_identifiers(&conf).unwrap().unwrap(),
            (
                "child@example.test".into(),
                "child".into(),
                "production".into()
            )
        );
        for conf in [
            val!({"set":{"profile":"missing"}}),
            val!({"set":{"profile":"child"},"profile":{"child":{"user":{"email":42},"org":{"slug":"child"},"env":{"name":"production"}}}}),
        ] {
            assert!(selected_profile_identifiers(&conf).is_err());
        }
    }
}
