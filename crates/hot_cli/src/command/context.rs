//! `hot context` — manage encrypted per-project context variables (local-only).

use hot::lang::compiler::ctx_checker::PackageKeys;
use hot::lang::errors::CompilerErrors;
use hot::val::Val;

use crate::cli::{ContextAction, GlobalOptions};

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

    let project_in_hint = name_project_in_hint.then_some(project_name);
    let requirements = extracted.ctx_requirements;
    let package_keys = extracted.package_keys;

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
        print_package_keys(&package_keys, &available_keys, project_in_hint);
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
            println!(
                "         {}",
                hot::build::ctx_set_command(key, project_in_hint)
            );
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
    print_package_keys(&package_keys, &available_keys, project_in_hint);

    Ok(())
}

/// The second part of `hot context required`: credentials that packages read
/// and don't require. They never hold up a deploy.
fn print_package_keys(
    package_keys: &[PackageKeys],
    available_keys: &ahash::AHashSet<String>,
    project_in_hint: Option<&str>,
) {
    if package_keys.is_empty() {
        return;
    }
    println!("\nKeys your packages use, unless a call brings its own:\n");
    let width = package_keys
        .iter()
        .flat_map(|package| &package.keys)
        .map(String::len)
        .max()
        .unwrap_or(0)
        .max(20);
    for package in package_keys {
        let any_set = package.keys.iter().any(|key| available_keys.contains(key));
        for key in &package.keys {
            let set = available_keys.contains(key);
            // With one kind of credential set, the others aren't missing.
            if any_set && !set {
                continue;
            }
            println!(
                "  {}  {key:<width$}  (used by {})",
                if set { "SET  " } else { "UNSET" },
                package.used_by,
            );
            if !set && package.keys.len() == 1 {
                println!(
                    "         {}",
                    hot::build::ctx_set_command(key, project_in_hint)
                );
            }
        }
        if !any_set && package.keys.len() > 1 {
            println!("         {SEVERAL_KEYS}.");
        }
    }
}

/// What to do about a package that takes several kinds of credential, such as
/// a token, or a client ID with its secret.
pub(crate) const SEVERAL_KEYS: &str =
    "Which ones you need depends on how you sign in: see the package's docs";

/// The project a printed `hot ctx set` has to name: without `-p` it sets the
/// default project's variable.
pub(crate) fn project_in_hint<'a>(conf: &Val, project_name: &'a str) -> Option<&'a str> {
    (project_name != hot::project::get_default_project_name(conf)).then_some(project_name)
}

/// Lists package credentials that aren't set, each with the command that sets
/// it. `None` when there are none.
pub(crate) fn package_keys_details(
    package_keys: &[PackageKeys],
    project_in_hint: Option<&str>,
) -> Option<String> {
    if package_keys.is_empty() {
        return None;
    }
    let mut out = String::new();
    for package in package_keys {
        out.push_str(&format!(
            "  - {}   (used by {})\n",
            package.keys.join(", "),
            package.used_by
        ));
        let next = match package.keys.as_slice() {
            [key] => hot::build::ctx_set_command(key, project_in_hint),
            _ => format!("{SEVERAL_KEYS}."),
        };
        out.push_str(&format!("    {next}\n"));
    }
    out.push_str(
        "A call that needs a key fails without it. Set the key, or pass it in the call.\n\
         If your code works without it, declare it as {required: false} on your own function.\n",
    );
    Some(out)
}

/// Drops the `missing-context` warnings for keys that are set in the
/// configured database, where `hot context set --local` and Hot App put them,
/// and the package keys one of which is. The database is opened only when
/// there is such a warning or key. When it can't be read (there is none, it
/// has no schema yet, its server doesn't answer) they stay.
pub(crate) async fn drop_warnings_for_keys_in_database(
    warnings: &mut CompilerErrors,
    conf: &Val,
    project_name: &str,
) {
    if !warnings.has_missing_context() && warnings.package_keys.is_empty() {
        return;
    }
    match hot::build::ctx_keys_in_database(conf, project_name).await {
        Ok(keys) => warnings.drop_missing_context(|key| keys.contains(key)),
        Err(e) => tracing::debug!("Context variables in the database were not checked: {}", e),
    }
}

fn context_not_read(error: impl std::fmt::Display) -> String {
    format!("Cannot read context variables from the database: {error}")
}

/// The database of a command that runs code here, for every step that reads
/// or writes it. `None` for a run that has none. `opened` is a pool the
/// command opened already ([`super::init::prepare_local_database`]).
pub(crate) async fn database_for_local_run(
    conf: &Val,
    opened: Option<hot::db::DatabasePool>,
) -> Result<Option<crate::profile::CliDatabase>, String> {
    use crate::profile::CliDatabase;

    if crate::command::deploy::runs_without_database(conf) {
        return Ok(None);
    }
    // Reading the saved context variables is the first thing a run does.
    match opened {
        Some(pool) => CliDatabase::over(pool, conf).await,
        None => CliDatabase::open(conf).await,
    }
    .map(Some)
    .map_err(context_not_read)
}

/// The context variables code run from the command line sees, with the
/// precedence `hot dev` gives them: those from context files, overridden by
/// those set in the configured database (`hot ctx set --local`, Hot App), where
/// a project's variable overrides the environment's.
///
/// A saved value that can't be decrypted is left out, with a warning on
/// standard error: most code doesn't need it, and what does need it says so.
///
/// `database` is what [`database_for_local_run`] opened.
pub(crate) async fn context_for_local_run(
    conf: &Val,
    project_name: &str,
    from_files: Option<ahash::AHashMap<String, Val>>,
    database: Option<&crate::profile::CliDatabase>,
) -> Result<Option<ahash::AHashMap<String, Val>>, String> {
    use hot::context_encryption::ContextEncryption;
    use hot::db::{Context, Project};

    let Some(database) = database else {
        return Ok(from_files);
    };
    let (db, env_id, org_id) = (&database.pool, database.env_id, database.org_id);
    // The project has no record before its first run, only variables shared
    // by its environment.
    let project = Project::get_project_by_env_and_name(db, &env_id, project_name)
        .await
        .map_err(context_not_read)?;
    let (env_vars, project_vars) = match project {
        Some(project) => Context::get_by_env_and_project(db, &env_id, &project.project_id).await,
        None => Context::get_by_env(db, &env_id)
            .await
            .map(|env_vars| (env_vars, Vec::new())),
    }
    .map_err(context_not_read)?;

    let mut saved = env_vars
        .into_iter()
        .chain(project_vars)
        .filter(|variable| variable.active)
        .peekable();
    if saved.peek().is_none() {
        return Ok(from_files);
    }
    let encryption = ContextEncryption::from_env_or_existing_dev_key();
    let mut storage = from_files.unwrap_or_default();
    for variable in saved {
        let value = match &encryption {
            Ok(encryption) => variable
                .get_decrypted_value(encryption, &org_id)
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        match value {
            Ok(value) => {
                storage.insert(variable.key, value);
            }
            Err(reason) => eprintln!(
                "Warning: the value saved for context variable '{}' is not used: {reason}. \
                 To save it again: {}",
                variable.key,
                hot::build::ctx_set_command(&variable.key, project_in_hint(conf, project_name)),
            ),
        }
    }
    Ok(Some(storage))
}
