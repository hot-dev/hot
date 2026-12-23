//! `hot context` — manage encrypted per-project context variables (local-only).

use std::time::Duration;

use ahash::AHashSet;
use hot::lang::errors::{CompilerError, CompilerErrors};
use hot::val::Val;
use tracing::instrument::WithSubscriber;

use crate::cli::{ContextAction, GlobalOptions};

/// How long a check waits for a database server before it goes on without it.
const KEY_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) async fn run_context(
    action: &ContextAction,
    conf: &Val,
    global: &GlobalOptions,
    local: bool,
) -> Result<(), String> {
    if !local {
        return Err(
            "Remote context management via API is not yet implemented.\n\
             Use --local to manage context variables through direct database access."
                .to_string(),
        );
    }

    // Local context management implementation
    use hot::context_encryption::ContextEncryption;
    use hot::db::{Context, Env, Project};

    // Load encryption key (auto-generate for local dev if not configured)
    // For CLI, we default to "local-dev" profile to make development easier
    let encryption = ContextEncryption::from_env_or_generate_for_dev("local-dev").map_err(|e| {
        format!(
            "Failed to load encryption key: {}. Set HOT_ENCRYPTION_KEY environment variable for production.",
            e
        )
    })?;

    // Get database connection
    let db = crate::profile::create_cli_db_pool(conf)
        .await
        .map_err(|e| format!("Database connection failed: {}", e))?;

    let (user_id, env_id, org_id) = crate::profile::resolve_cli_identity(&db, conf).await?;
    let env = Env::get_env_uncached(&db, &env_id)
        .await
        .map_err(|e| e.to_string())?;

    // Get project name from global options or default from config
    let default_project_name = hot::project::get_default_project_name(conf);
    let project_name = global.project.as_deref().unwrap_or(&default_project_name);

    match action {
        ContextAction::List => {
            let proj = Project::get_project_by_env_and_name(&db, &env.env_id, project_name)
                .await
                .map_err(|e| format!("Failed to get project '{}': {}", project_name, e))?
                .ok_or_else(|| {
                    format!(
                        "Project '{}' not found in environment '{}'",
                        project_name, env.name
                    )
                })?;

            let contexts = Context::get_by_project(&db, &proj.project_id)
                .await
                .map_err(|e| format!("Failed to list context variables: {}", e))?;

            if contexts.is_empty() {
                println!("No context variables found for project '{}'", project_name);
            } else {
                println!("Context variables for project '{}':", project_name);
                println!();
                for ctx in contexts {
                    if let Some(desc) = &ctx.description {
                        println!("  {} - {}", ctx.key, desc);
                    } else {
                        println!("  {}", ctx.key);
                    }
                }
            }
        }
        ContextAction::Get { key } => {
            let proj = Project::get_project_by_env_and_name(&db, &env.env_id, project_name)
                .await
                .map_err(|e| format!("Failed to get project '{}': {}", project_name, e))?
                .ok_or_else(|| {
                    format!(
                        "Project '{}' not found in environment '{}'",
                        project_name, env.name
                    )
                })?;

            let ctx = Context::get_by_project_and_key(&db, &proj.project_id, key)
                .await
                .map_err(|e| format!("Failed to get context variable: {}", e))?
                .ok_or_else(|| format!("Context variable '{}' not found", key))?;

            let decrypted_val = ctx
                .get_decrypted_value(&encryption, &org_id)
                .map_err(|e| format!("Failed to decrypt value: {}", e))?;

            println!("{}", decrypted_val.pretty_print());
        }
        ContextAction::Set {
            key,
            value,
            description,
        } => {
            // Validate that the value is valid Hot code
            let validated_val = Context::validate_hot_value(value)
                .map_err(|e| format!("Invalid Hot code: {}", e))?;

            let existing_project =
                Project::get_project_by_env_and_name(&db, &env.env_id, project_name)
                    .await
                    .map_err(|e| format!("Failed to get project '{}': {}", project_name, e))?;
            let proj = match existing_project {
                Some(proj) => proj,
                // A new project has no record until `hot dev` or a deploy
                // makes one, and its variables may be set before either.
                None if hot::project::get_project_names(conf)
                    .iter()
                    .any(|name| name == project_name) =>
                {
                    Project::insert_or_get_project(
                        &db,
                        &uuid::Uuid::now_v7(),
                        &env.env_id,
                        project_name,
                        &user_id,
                    )
                    .await
                    .map_err(|e| format!("Failed to create project '{}': {}", project_name, e))?
                }
                None => {
                    return Err(format!(
                        "Project '{}' not found in environment '{}'",
                        project_name, env.name
                    ));
                }
            };

            // Encrypt the value
            let encrypted_value = Context::set_value_from_val(&validated_val, &encryption, &org_id)
                .map_err(|e| format!("Failed to encrypt value: {}", e))?;

            // Check if context variable already exists
            let existing = Context::get_by_project_and_key(&db, &proj.project_id, key)
                .await
                .map_err(|e| format!("Failed to check existing context variable: {}", e))?;

            if let Some(existing_ctx) = existing {
                // Update existing
                Context::update(
                    &db,
                    &existing_ctx.context_id,
                    &encrypted_value,
                    description.as_deref(),
                    &user_id,
                )
                .await
                .map_err(|e| format!("Failed to update context variable: {}", e))?;

                println!(
                    "Updated context variable '{}' for project '{}'",
                    key, project_name
                );
            } else {
                // Create new
                #[allow(deprecated)]
                Context::insert(
                    &db,
                    &uuid::Uuid::now_v7(),
                    &proj.project_id,
                    key,
                    &encrypted_value,
                    description.as_deref(),
                    &user_id,
                )
                .await
                .map_err(|e| format!("Failed to create context variable: {}", e))?;

                println!(
                    "Created context variable '{}' for project '{}'",
                    key, project_name
                );
            }
        }
        ContextAction::Required {
            project_name: project_arg,
        } => {
            let target_project = project_arg.as_deref().unwrap_or(project_name);
            // A project named here has to be named in the hint too, or the
            // pasted command sets the default project's variable.
            let named = project_arg.is_some() || global.project.is_some();
            run_context_required(conf, &db, &org_id, &env, target_project, named).await?;
        }
        ContextAction::Delete { key } => {
            let proj = Project::get_project_by_env_and_name(&db, &env.env_id, project_name)
                .await
                .map_err(|e| format!("Failed to get project '{}': {}", project_name, e))?
                .ok_or_else(|| {
                    format!(
                        "Project '{}' not found in environment '{}'",
                        project_name, env.name
                    )
                })?;

            let ctx = Context::get_by_project_and_key(&db, &proj.project_id, key)
                .await
                .map_err(|e| format!("Failed to get context variable: {}", e))?
                .ok_or_else(|| format!("Context variable '{}' not found", key))?;

            Context::delete(&db, &ctx.context_id)
                .await
                .map_err(|e| format!("Failed to delete context variable: {}", e))?;

            println!(
                "Deleted context variable '{}' from project '{}'",
                key, project_name
            );
        }
    }

    Ok(())
}

/// Implementation of `hot context required [<project>]`.
///
/// Builds the project's call graph from source (no DB writes), resolves
/// the set of required ctx keys reachable from user code, and cross-checks
/// against the env-level + project-level ctx vars currently set in the
/// local DB. Prints a single table with status per key plus the exact
/// `hot ctx set --local` invocation for any unset keys.
async fn run_context_required(
    conf: &Val,
    db: &hot::db::DatabasePool,
    org_id: &uuid::Uuid,
    env: &hot::db::Env,
    project_name: &str,
    name_project_in_hint: bool,
) -> Result<(), String> {
    use hot::context_encryption::ContextEncryption;
    use hot::db::Project;

    // Resolve src paths from project conf, falling back to "hot/src".
    let src_paths = {
        let paths = hot::project::get_project_src_paths(conf, project_name);
        if paths.is_empty() {
            vec!["hot/src".to_string()]
        } else {
            paths
        }
    };

    // Build call graph and resolve user ctx requirements. This is the same
    // path the bundler uses, so the answer matches what `hot deploy` would
    // gate on.
    let extracted = hot::lang::engine::Engine::extract_handlers_and_scheduled_functions(
        &src_paths,
        Some(project_name),
        Some(conf),
        false,
    )
    .map_err(|e| format!("Compilation failed: {}", e))?;

    let requirements = extracted.ctx_requirements;

    // Flatten to a single ordered list of (key, declared_by, source_file).
    let mut entries: Vec<(String, String, Option<String>)> = Vec::new();
    let mut seen: ahash::AHashSet<String> = ahash::AHashSet::new();
    for ns in &requirements.namespaces {
        for k in ns.required_keys() {
            if seen.insert(k.key.clone()) {
                entries.push((k.key.clone(), ns.namespace.clone(), ns.source_file.clone()));
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    // Look up the project (if it exists in the DB) so we can read its
    // project-level ctx vars. If there's no project record yet (fresh
    // checkout, never deployed) we still print the requirements with all
    // env-level keys cross-referenced.
    let project = Project::get_project_by_env_and_name(db, &env.env_id, project_name)
        .await
        .map_err(|e| format!("Failed to look up project '{}': {}", project_name, e))?;

    let encryption = ContextEncryption::from_env_or_existing_dev_key().ok();

    let available_keys = hot::build::load_available_ctx_keys(
        db,
        &env.env_id,
        project.as_ref().map(|project| &project.project_id),
        org_id,
        encryption.as_ref(),
    )
    .await?;

    if entries.is_empty() {
        println!(
            "No required context variables reachable from project '{}'.",
            project_name
        );
        return Ok(());
    }

    println!(
        "Required ctx vars reachable from your code (project '{}'):\n",
        project_name
    );

    let key_col_width = entries.iter().map(|(k, _, _)| k.len()).max().unwrap_or(0);
    let key_col_width = key_col_width.max(20);

    let mut unset_count = 0usize;
    for (key, declared_by, _src) in &entries {
        let (status, is_set) = if available_keys.contains(key) {
            ("SET  ", true)
        } else {
            unset_count += 1;
            ("UNSET", false)
        };
        println!(
            "  {}  {:<width$}  (required by {})",
            status,
            key,
            declared_by,
            width = key_col_width
        );
        if !is_set {
            let project = name_project_in_hint.then_some(project_name);
            println!("         {}", hot::build::ctx_set_command(key, project));
        }
    }

    println!();
    let strict_default = conf.get_bool("deploy.ctx.strict");
    if unset_count == 0 {
        println!("Deploy will: succeed");
    } else if strict_default {
        println!(
            "Deploy will: BLOCK on {} unset key(s) (hot.deploy.ctx.strict is true)",
            unset_count
        );
    } else {
        println!(
            "Deploy will: succeed with warning ({} unset key(s); --strict would block)",
            unset_count
        );
    }

    Ok(())
}

/// Drops the `missing-context` warnings for keys that are set in the
/// configured database, where `hot context set --local` and Hot App put them.
/// The database is opened only when there is such a warning, and is never
/// created or changed. When it can't be read (there is none, it has no schema
/// yet, its server doesn't answer) the warnings stay.
pub(crate) async fn drop_warnings_for_keys_in_database(
    warnings: &mut CompilerErrors,
    conf: &Val,
    project_name: &str,
) {
    if !warnings
        .warnings
        .iter()
        .any(|w| matches!(w, CompilerError::MissingContext { .. }))
    {
        return;
    }
    // Not finding a database is fine here, so the errors that opening one logs
    // stay out of the check's output.
    let lookup = tokio::time::timeout(KEY_LOOKUP_TIMEOUT, keys_in_database(conf, project_name))
        .with_subscriber(tracing::subscriber::NoSubscriber::default())
        .await
        .unwrap_or_else(|_| Err("the database did not answer in time".to_string()));
    match lookup {
        Ok(keys) => warnings.warnings.retain(
            |w| !matches!(w, CompilerError::MissingContext { key, .. } if keys.contains(key)),
        ),
        Err(e) => tracing::debug!("Context variables in the database were not checked: {}", e),
    }
}

/// The context keys the configured database holds for `project_name`.
async fn keys_in_database(conf: &Val, project_name: &str) -> Result<AHashSet<String>, String> {
    let db = hot::db::open_db_for_reading(conf)
        .await
        .map_err(|e| e.to_string())?;
    let (_, env_id, org_id) = crate::profile::resolve_cli_identity(&db, conf).await?;
    let db = db.with_scope(hot::db::DatabaseScope::Environment { org_id, env_id });
    let project = hot::db::Project::get_project_by_env_and_name(&db, &env_id, project_name)
        .await
        .map_err(|e| e.to_string())?;
    let encryption = hot::context_encryption::ContextEncryption::from_env_or_existing_dev_key();
    hot::build::load_available_ctx_keys(
        &db,
        &env_id,
        project.as_ref().map(|project| &project.project_id),
        &org_id,
        encryption.ok().as_ref(),
    )
    .await
}
