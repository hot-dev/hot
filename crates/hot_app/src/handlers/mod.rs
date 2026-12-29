// Module declarations for refactored handlers
pub mod account;
pub mod agent_graph;
pub mod agents;
pub mod alerts;
pub mod auth;
pub mod billing;
pub mod billing_form;
pub mod contexts;
pub mod dashboard;
pub mod data;
pub mod docs;
pub mod domains;
pub mod envs;
pub mod events;
pub mod files;
pub mod hierarchy;
pub mod invites;
pub mod keys;
pub mod list_query;
pub mod mcp_tools;
pub mod oauth;
pub mod oauth_server;
pub mod orgs;
pub mod projects;
pub mod runs;
pub mod schedules;
pub mod service_keys;
pub mod source_browser;
pub mod stores;
pub mod stream_graph;
pub mod streams;
pub mod sub_orgs;
pub mod tasks;
pub mod teams;
pub mod webhooks;

/// Returns true when the request came from HTMX (header `HX-Request: true`).
///
/// Shared so all handlers detect HTMX consistently instead of ad-hoc
/// `headers.get("HX-Request").is_some()` checks that differ in semantics.
pub fn is_htmx_request(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get("HX-Request")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Log an unexpected failure and return only `what` failed, which is safe to show. The error's own
/// text can name tables, hosts or files, so it stays in the log.
pub(crate) fn logged_failure(what: &str, error: impl std::fmt::Display) -> String {
    tracing::error!("{what}: {error}");
    what.to_string()
}

/// [`logged_failure`] as an internal server error.
pub(crate) fn internal_error(
    what: &str,
    error: impl std::fmt::Display,
) -> (axum::http::StatusCode, String) {
    (
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        logged_failure(what, error),
    )
}

/// Keep request values and diagnostic messages out of an HTML parsing context.
pub(super) fn plain_text_error(
    status: axum::http::StatusCode,
    message: impl Into<String>,
) -> axum::response::Response {
    axum::response::IntoResponse::into_response((status, message.into()))
}

/// Render the shared error page in the app layout. `message` is shown as text.
pub(crate) fn error_page(
    session: &crate::auth::Session,
    status: axum::http::StatusCode,
    message: impl Into<String>,
) -> axum::response::Response {
    use axum::http::StatusCode;
    let heading = match status {
        StatusCode::NOT_FOUND => "Not found",
        StatusCode::FORBIDDEN => "Not available",
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => "Request rejected",
        _ => "Something went wrong",
    };
    error_page_with(session, status, heading, message, "/", "Back to dashboard")
}

/// [`error_page`] with an explicit heading and a link back to where the user came from.
pub(crate) fn error_page_with(
    session: &crate::auth::Session,
    status: axum::http::StatusCode,
    heading: &str,
    message: impl Into<String>,
    back_href: &str,
    back_label: &str,
) -> axum::response::Response {
    use askama::Template;
    let template = crate::templates::ErrorPage {
        title: heading.to_string(),
        page_context: crate::templates::PrivatePageContext::new("error", session),
        status: status.as_u16(),
        heading: heading.to_string(),
        message: message.into(),
        back_href: back_href.to_string(),
        back_label: back_label.to_string(),
    };
    match template.render() {
        Ok(html) => {
            axum::response::IntoResponse::into_response((status, axum::response::Html(html)))
        }
        Err(_) => plain_text_error(status, template.message),
    }
}

/// A browser opening a page, rather than a script, form post or HTMX swap.
fn is_page_navigation(request: &axum::extract::Request) -> bool {
    request.method() == axum::http::Method::GET
        && !is_htmx_request(request.headers())
        && request
            .headers()
            .get(axum::http::header::ACCEPT)
            .and_then(|accept| accept.to_str().ok())
            .is_some_and(|accept| accept.contains("text/html"))
}

/// Answer an address no route matches. A signed-in visitor continues to the
/// session layer and gets the error page in the app layout. Anyone else gets a
/// public page, not a sign-in form for a page that doesn't exist.
pub async fn unknown_address(
    axum::extract::Extension(conf): axum::extract::Extension<hot::val::Val>,
    cookies: axum_extra::extract::cookie::CookieJar,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use askama::Template;
    let status = axum::http::StatusCode::NOT_FOUND;
    if !is_page_navigation(&request) {
        return axum::response::IntoResponse::into_response(status);
    }
    if crate::auth::has_or_gets_session(&cookies, &conf) {
        return next.run(request).await;
    }
    let template = crate::templates::PublicErrorPage {
        title: "Not found".to_string(),
        page_context: crate::templates::PublicPageContext::new_with_conf("error", &conf),
        status: status.as_u16(),
        heading: "Not found".to_string(),
        message: "Nothing exists at this address.".to_string(),
    };
    match template.render() {
        Ok(html) => {
            axum::response::IntoResponse::into_response((status, axum::response::Html(html)))
        }
        Err(_) => plain_text_error(status, template.message),
    }
}

/// Render bare and plain-text error responses to page navigations as the shared error page,
/// so unknown ids and malformed paths get the app layout and a real status code. JSON, HTML,
/// HTMX and non-GET responses pass through unchanged.
pub async fn render_error_pages(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::{StatusCode, header};
    let navigation = is_page_navigation(&request);
    let session = request.extensions().get::<crate::auth::Session>().cloned();
    let response = next.run(request).await;
    let status = response.status();
    let Some(session) = session.filter(|_| navigation) else {
        return response;
    };
    if !(status.is_client_error() || status.is_server_error()) {
        return response;
    }
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !(content_type.is_empty() || content_type.starts_with("text/plain")) {
        return response;
    }
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&body).trim().to_string();
    // A path segment that doesn't parse (an id that isn't a UUID) names nothing that exists.
    if status == StatusCode::BAD_REQUEST && text.starts_with("Invalid URL") {
        return error_page(
            &session,
            StatusCode::NOT_FOUND,
            "Nothing exists at this address.",
        );
    }
    let message = if text.is_empty() || text.len() > 300 {
        match status {
            StatusCode::NOT_FOUND => "Nothing exists at this address.".to_string(),
            StatusCode::FORBIDDEN => "You don't have access to this page.".to_string(),
            _ => "The request could not be completed.".to_string(),
        }
    } else {
        text
    };
    error_page(&session, status, message)
}

/// A rendered 404 for an id or name that doesn't exist in the current scope.
pub(crate) fn not_found_page(
    session: &crate::auth::Session,
    what: &str,
    back_href: &str,
    back_label: &str,
) -> axum::response::Response {
    error_page_with(
        session,
        axum::http::StatusCode::NOT_FOUND,
        &format!("{what} not found"),
        format!(
            "This {} doesn't exist in the selected environment, or you can't see it.",
            what.to_lowercase()
        ),
        back_href,
        back_label,
    )
}

// Re-export handlers from modules for backward compatibility
pub use account::{
    account_handler, account_update_handler, notifications_handler, notifications_update_handler,
};
pub use agent_graph::{
    agent_graph_data_handler, agent_graph_detail_data_handler,
    unnamed_workflow_graph_detail_data_handler, workflow_graph_detail_data_handler,
};
pub use agents::{
    agents_detail_handler, agents_list_handler, unnamed_workflow_detail_handler,
    workflow_detail_handler,
};
pub use alerts::{
    channels_create_handler, channels_delete_handler, channels_edit_handler, channels_list_handler,
    channels_new_handler, channels_update_handler, destinations_create_handler,
    destinations_delete_handler, destinations_edit_handler, destinations_list_handler,
    destinations_new_handler, destinations_update_handler, history_detail_handler,
    history_list_handler, resend_destination_verification_handler, subscriptions_create_handler,
    subscriptions_delete_handler, subscriptions_edit_handler, subscriptions_list_handler,
    subscriptions_new_handler, subscriptions_update_handler, verify_alert_destination_handler,
};
pub use auth::{
    claim_handle_handler, claim_handle_post_handler, confirm_email_handler,
    resend_verification_handler, signin_handler, signin_post_handler, signout_handler,
    signout_page_handler, signup_handler, signup_plans_handler, signup_post_handler,
    verify_email_handler,
};
pub use billing::{
    account_billing_handler, billing_webhook_handler, cancel_subscription_handler,
    checkout_cancel_handler, checkout_success_handler, create_checkout_handler,
    reactivate_subscription_handler, usage_stats_handler, view_billing_handler, view_usage_handler,
};
pub use billing_form::{
    checkout_form_handler, org_checkout_form_handler, org_create_checkout_handler,
};
pub use contexts::{
    contexts_create_handler, contexts_delete_handler, contexts_edit_handler,
    contexts_index_handler, contexts_list_handler, contexts_new_handler, contexts_update_handler,
};
pub use dashboard::{
    agent_health_widget_handler, cancelled_runs_widget_handler, dashboard_handler,
    failed_runs_widget_handler, failed_tasks_widget_handler, getting_started_widget_handler,
    recent_events_widget_handler, recent_runs_widget_handler, recent_streams_widget_handler,
    recent_tasks_widget_handler, unhandled_events_widget_handler,
};
pub use data::{
    event_run_relationships_handler, event_timeline_handler, filtered_type_summary_handler,
    run_type_data_handler, status_chart_data_handler, stream_flow_handler, stream_metrics_handler,
    stream_timeline_handler,
};
pub use docs::{
    docs_index_handler, docs_search_handler, pkg_route_handler, project_docs_index_handler,
    project_namespace_handler,
};
pub use envs::{
    env_subscribe_handler, envs_create_handler, envs_edit_handler, envs_list_handler,
    envs_new_handler, envs_update_handler,
};
pub use events::{
    event_detail_table_handler, event_json_handler, events_detail_handler, events_list_handler,
};
pub use files::{
    file_detail_handler, file_download_handler, files_list_handler, run_files_handler,
};
pub use hierarchy::{get_call_detail_handler, get_hierarchy_handler, search_run_calls_handler};
pub use invites::{invite_accept_handler, invite_accept_post_handler};
pub use keys::{
    keys_create_handler, keys_edit_handler, keys_list_handler, keys_new_handler,
    keys_revoke_handler, keys_rotate_handler, keys_update_handler, org_key_detail_handler,
    org_key_revoke_handler, org_key_rotate_handler, org_keys_create_handler, org_keys_list_handler,
    org_keys_new_handler,
};
pub use mcp_tools::{mcp_service_detail_handler, mcp_services_list_handler};
pub use oauth::{
    github_auth_handler, github_callback_handler, github_select_email_handler,
    github_select_email_post_handler, google_auth_handler, google_callback_handler,
};
pub use orgs::{
    legacy_org_redirect, org_users_edit_handler, org_users_edit_post_handler,
    org_users_invite_handler, org_users_invite_post_handler, org_users_list_handler,
    orgs_create_handler, orgs_detail_handler, orgs_edit_handler, orgs_list_handler,
    orgs_new_handler, orgs_update_handler,
};
pub use runs::{
    run_detail_handler, run_json_handler, run_rerun_handler, run_retry_handler,
    run_stream_graph_handler, run_tasks_tab_handler, runs_list_handler,
};
pub use schedules::{event_handlers_list_handler, schedule_detail_handler, schedules_list_handler};
pub use source_browser::{source_file_handler, source_search_handler, source_tree_handler};
pub use stores::{
    entry_delete_handler, entry_detail_handler, entry_value_handler, store_detail_handler,
    stores_list_handler,
};
pub use streams::{stream_detail_handler, streams_list_handler};
pub use tasks::{task_detail_handler, tasks_list_handler};
pub use teams::{
    team_users_add_handler, team_users_add_post_handler, team_users_edit_handler,
    team_users_edit_post_handler, team_users_list_handler, team_users_remove_post_handler,
    teams_create_handler, teams_detail_handler, teams_edit_handler, teams_list_handler,
    teams_new_handler, teams_update_handler,
};
pub use webhooks::{webhook_service_detail_handler, webhook_services_list_handler};

// Common imports that remain in this file
use crate::auth::Session;
use axum::extract::{Path, State};
use axum::response::{Html, Json, Redirect};
use axum_extra::extract::CookieJar;
use hot::db::{DatabasePool, User, UserAuth, UserError};
use serde_json::Value as JsonValue;
use std::sync::Arc;
use time;
use uuid::Uuid;

/// Rehydrate spilled BlobRefs in persisted JSON payloads before rendering them
/// in the web app, so users see the actual data rather than a blob reference.
/// A page passes everything it shows at once, so that it is looked up and read
/// together. Fail-open: on any error the BlobRef map is kept and the templates
/// render it as a compact `#blob[...]` summary, so one bad blob cannot break a
/// page.
pub(crate) async fn rehydrate_page_for_session(
    blob_store: Option<&Arc<hot::blob::BlobStore>>,
    session: &Session,
    values: Vec<&mut serde_json::Value>,
) {
    let Some(store) = blob_store else {
        return;
    };
    let Some(org_id) = session.current_org_id() else {
        return;
    };
    let scope = hot::blob::BlobScope {
        org_id,
        env_id: session.current_env_id(),
        run_id: None,
    };
    let budget = hot::blob::RehydrateBudget::from_config(store.config());
    for e in store.rehydrate_json_page(values, scope, budget).await {
        tracing::warn!(error = %e, "blob rehydration failed; rendering BlobRef summary");
    }
}

pub(crate) async fn rehydrate_json_for_session(
    blob_store: Option<&Arc<hot::blob::BlobStore>>,
    session: &Session,
    value: &mut serde_json::Value,
) {
    rehydrate_page_for_session(blob_store, session, vec![value]).await;
}

pub(crate) async fn rehydrate_opt_json_for_session(
    blob_store: Option<&Arc<hot::blob::BlobStore>>,
    session: &Session,
    value: &mut Option<serde_json::Value>,
) {
    rehydrate_page_for_session(blob_store, session, value.iter_mut().collect()).await;
}

/// Rehydrate the display payloads of fetched run rows (results).
pub(crate) async fn rehydrate_runs_for_display(
    blob_store: Option<&Arc<hot::blob::BlobStore>>,
    session: &Session,
    runs: &mut [hot::db::Run],
) {
    let values = runs.iter_mut().filter_map(|run| run.result.as_mut());
    rehydrate_page_for_session(blob_store, session, values.collect()).await;
}

/// Rehydrate the display payloads of fetched task rows (args and results).
pub(crate) async fn rehydrate_tasks_for_display(
    blob_store: Option<&Arc<hot::blob::BlobStore>>,
    session: &Session,
    tasks: &mut [hot::db::Task],
) {
    let values = tasks
        .iter_mut()
        .flat_map(|task| task.args.iter_mut().chain(task.result.iter_mut()));
    rehydrate_page_for_session(blob_store, session, values.collect()).await;
}

/// Rehydrate the display payloads of fetched event rows (event data).
pub(crate) async fn rehydrate_events_for_display(
    blob_store: Option<&Arc<hot::blob::BlobStore>>,
    session: &Session,
    events: &mut [hot::db::Event],
) {
    let values = events.iter_mut().map(|event| &mut event.event_data);
    rehydrate_page_for_session(blob_store, session, values.collect()).await;
}

// Helper function to format value for display
pub fn format_value_for_display(value: &Option<serde_json::Value>, raw_mode: bool) -> String {
    match value {
        Some(val) => {
            if raw_mode {
                // Raw mode: show original JSON
                val.to_string()
            } else {
                // Pretty mode: Try to format using metadata formatter first
                format_value_with_metadata(val)
            }
        }
        None => "null".to_string(),
    }
}

// Helper function to format value with metadata formatter
fn format_value_with_metadata(json_val: &JsonValue) -> String {
    // Try to convert JSON to Val and format as Hot code
    if let Ok(hot_val) = serde_json::from_value::<hot::val::Val>(json_val.clone()) {
        // Check if this is an enriched value (has runtime_value and metadata)
        if let hot::val::Val::Map(ref map) = hot_val {
            // Check if it has the enriched structure
            if map.contains_key(&hot::val::Val::from("metadata"))
                && map.contains_key(&hot::val::Val::from("runtime_value"))
            {
                // Use the Hot display formatter.
                if let Some(formatted) = hot::lang::display::format_as_hot_code(&hot_val) {
                    return formatted;
                }
            }
        }
    }

    // Fall back to the old pretty formatting logic
    format_value_pretty(json_val)
}

// Helper function to format value in pretty mode
fn format_value_pretty(val: &JsonValue) -> String {
    // Try to unwrap and format functions
    let unwrapped = unwrap_value(val);

    // Check if it's a function after unwrapping
    if let Some(formatted_fn) = format_function_from_json(&unwrapped) {
        return formatted_fn;
    }

    // For other types, return formatted JSON
    unwrapped.to_string()
}

// Helper function to unwrap nested values (hot results, boxes, etc.)
fn unwrap_value(val: &JsonValue) -> JsonValue {
    let mut current = val.clone();

    // Keep unwrapping until we can't unwrap anymore
    loop {
        let next = unwrap_single_layer(&current);
        if next == current {
            break; // No more unwrapping possible
        }
        current = next;
    }

    current
}

// Helper function to unwrap a single layer
fn unwrap_single_layer(val: &JsonValue) -> JsonValue {
    // Try unwrapping hot result variant: { $type: "::hot::type/Result.Ok", $val: value }
    if let Some(obj) = val.as_object() {
        if let Some(JsonValue::String(type_str)) = obj.get("$type")
            && type_str == "::hot::type/Result.Ok"
            && let Some(val_inner) = obj.get("$val")
        {
            return val_inner.clone();
        }
        // Note: We don't unwrap Result.Err here - errors should be preserved

        // Try unwrapping box
        if let Some(box_val) = obj.get("$box") {
            return box_val.clone();
        }
    }

    val.clone()
}

// Helper function to format function from JSON
fn format_function_from_json(val: &JsonValue) -> Option<String> {
    if let Some(obj) = val.as_object()
        && let Some(fn_array) = obj.get("Fn").and_then(|v| v.as_array())
    {
        if fn_array.len() == 1 {
            if let Some(def) = fn_array[0].as_object()
                && let Some(args_array) = def.get("args").and_then(|v| v.as_array())
            {
                if args_array.is_empty() {
                    return Some("fn ()".to_string());
                } else {
                    let arg_names: Vec<String> = args_array.iter().map(extract_arg_name).collect();
                    return Some(format!("fn ({})", arg_names.join(", ")));
                }
            }
        } else if fn_array.len() > 1 {
            let signatures: Vec<String> = fn_array
                .iter()
                .filter_map(|def| def.as_object())
                .map(|def| {
                    if let Some(args_array) = def.get("args").and_then(|v| v.as_array()) {
                        if args_array.is_empty() {
                            "()".to_string()
                        } else {
                            let arg_names: Vec<String> =
                                args_array.iter().map(extract_arg_name).collect();
                            format!("({})", arg_names.join(", "))
                        }
                    } else {
                        "()".to_string()
                    }
                })
                .collect();
            return Some(format!("fn {}", signatures.join(", ")));
        }
    }
    None
}

// Helper function to extract argument name from complex structure
fn extract_arg_name(arg: &JsonValue) -> String {
    // Handle Ref -> VarRef -> Var -> sym -> String structure
    if let Some(obj) = arg.as_object() {
        if let Some(ref_obj) = obj.get("Ref").and_then(|v| v.as_object())
            && let Some(var_ref_obj) = ref_obj.get("VarRef").and_then(|v| v.as_object())
            && let Some(var_obj) = var_ref_obj.get("Var").and_then(|v| v.as_object())
        {
            if let Some(sym_obj) = var_obj.get("sym").and_then(|v| v.as_object())
                && let Some(name) = sym_obj.get("String").and_then(|v| v.as_str())
            {
                return name.to_string();
            }
            if let Some(sym_str) = var_obj.get("sym").and_then(|v| v.as_str()) {
                return sym_str.to_string();
            }
        }

        // Handle direct sym structure
        if let Some(sym_obj) = obj.get("sym").and_then(|v| v.as_object())
            && let Some(name) = sym_obj.get("String").and_then(|v| v.as_str())
        {
            return name.to_string();
        }
        if let Some(sym_str) = obj.get("sym").and_then(|v| v.as_str()) {
            return sym_str.to_string();
        }
    }

    // Handle simple string case
    if let Some(name) = arg.as_str() {
        return name.to_string();
    }

    // Fallback
    "arg".to_string()
}

/// The password `hot init` gave the local identity before 3.0.1.
const PRE_3_0_1_LOCAL_PASSWORD: &str = "hotdev";

// Helper function to authenticate user with email and password
pub async fn authenticate_user(
    db: &DatabasePool,
    email: &str,
    password: &str,
) -> Result<User, String> {
    tracing::debug!("Starting authentication for email: {}", email);

    // Before 3.0.1, `hot init` gave the local identity this published
    // password, and a database it set up may still have it. Sign-up needs 8
    // characters, so nothing else has it.
    if password == PRE_3_0_1_LOCAL_PASSWORD {
        tracing::warn!("Refused the local identity's pre-3.0.1 password");
        return Err("Invalid email or password".to_string());
    }

    // The address finds the account, whatever its capitals, and the account
    // finds its password.
    let user = match User::get_user_by_email(db, email).await {
        Ok(user) => user,
        Err(e) => {
            tracing::warn!("No account found for {}: {:?}", email, e);
            return Err("Invalid email or password".to_string());
        }
    };
    let user_auth = match UserAuth::get_user_auth(db, &user.user_id, "email_password").await {
        Ok(auth) => {
            tracing::debug!("Found user_auth record for {}", email);
            tracing::debug!("user_auth.user_id: {}", auth.user_id);
            tracing::debug!("user_auth.auth_data is_some: {}", auth.auth_data.is_some());
            auth
        }
        Err(e) => {
            tracing::error!("Failed to get user_auth for {}: {:?}", email, e);
            // Log more specific error details
            match &e {
                UserError::Database(db_err) => {
                    tracing::error!("Database error details: {}", db_err);
                }
                UserError::NotFound => {
                    tracing::warn!("User auth record not found for email: {}", email);
                }
            }
            return Err("Invalid email or password".to_string());
        }
    };

    // Get auth_data and verify password
    let auth_data = user_auth.auth_data.ok_or_else(|| {
        tracing::error!("No auth_data found for user: {}", email);
        "Invalid email or password".to_string()
    })?;

    // Convert JsonValue to string for password verification
    let auth_data_str = serde_json::to_string(&auth_data).map_err(|e| {
        tracing::error!("Failed to serialize auth_data for {}: {}", email, e);
        "Authentication error".to_string()
    })?;

    // Verify password off the Tokio async worker thread (PBKDF2 is CPU-heavy).
    let password_owned = password.to_string();
    let password_valid = tokio::task::spawn_blocking(move || {
        hot::auth::verify_password(&password_owned, &auth_data_str)
    })
    .await
    .map_err(|e| {
        tracing::error!("Password verification task failed for {}: {}", email, e);
        "Authentication error".to_string()
    })?
    .map_err(|e| {
        tracing::error!("Password verification error for {}: {}", email, e);
        "Authentication error".to_string()
    })?;

    if !password_valid {
        tracing::warn!("Invalid password for email: {}", email);
        return Err("Invalid email or password".to_string());
    }

    tracing::debug!("Password verified for email: {}", email);

    tracing::debug!("Authentication successful for email: {}", email);
    Ok(user)
}

/// Create an organization with the given type ("individual" or "organization").
///
/// This is **idempotent for owned slugs** and **self-healing across the three
/// sequential inserts** (org → org_user → env), both of which matter a lot in
/// practice because we don't have transactions plumbed through the DB layer:
///
///   1. If an org with `slug` already exists AND is owned by `user_id`, we
///      adopt it — ensure the org_user membership row exists and the default
///      env exists, then return its id as if we'd just created it. This turns
///      a retry of `verify_email_handler` or `claim_handle_post_handler` (e.g.
///      after a transient network failure mid-flow, or a mail-scanner
///      pre-fetch) into a no-op instead of a `duplicate key` error.
///
///   2. If `insert_org` succeeds but a subsequent step fails, we delete the
///      org we just created before returning the error. Without this,
///      transient failures leave behind orphan `org` rows that block the user
///      from ever claiming their own slug again.
///
/// If the slug is owned by a *different* user we surface `"slug already taken"`
/// so callers can render a "try an alternative" banner.
pub async fn create_org(
    db: &DatabasePool,
    user_id: &Uuid,
    name: &str,
    slug: &str,
    org_type: &str,
) -> Result<Uuid, String> {
    // Owned-slug recovery. Runs on every call so partial-failure retries
    // are idempotent.
    if let Ok(existing) = hot::db::org::Org::get_org_by_slug(db, slug).await {
        if existing.created_by_user_id == *user_id {
            ensure_org_membership_and_env(db, &existing.org_id, user_id).await;
            return Ok(existing.org_id);
        }
        // Owned by someone else — surface as a distinct error so callers can
        // render "try `slug-2`" instead of the generic failure message.
        return Err(format!(
            "Failed to create organization: slug {} already taken",
            slug
        ));
    }

    let org_id = uuid::Uuid::now_v7();

    hot::db::org::Org::insert_org(db, &org_id, name, slug, org_type, user_id)
        .await
        .map_err(|e| format!("Failed to create organization: {}", e))?;

    // Compensating-action rollback: if any post-insert step fails, delete
    // the `org` row we just created so we don't leave a user-invisible
    // orphan. This is the stand-in for a real transaction.
    let org_user_id = uuid::Uuid::now_v7();
    if let Err(e) =
        hot::db::org::OrgUser::insert_org_user(db, &org_user_id, &org_id, user_id, Some(2), user_id)
            .await
    {
        tracing::error!(
            "insert_org_user failed for org {} / user {}: {:?} — rolling back the org row",
            org_id,
            user_id,
            e
        );
        if let Err(del_err) = hot::db::org::Org::delete_by_id(db, &org_id).await {
            tracing::error!("Failed to roll back orphan org {}: {:?}", org_id, del_err);
        }
        return Err(format!("Failed to add user to organization: {}", e));
    }

    // Default env is best-effort. If it ever proves a must-have we should
    // include it in the rollback too.
    let env_id = uuid::Uuid::now_v7();
    let _ = hot::db::Env::insert_env(db, &env_id, &org_id, "development", user_id).await;

    Ok(org_id)
}

/// Ensure the given `user_id` is an admin member of `org_id`, and that the
/// org has at least one env. Both inserts are silently best-effort — a
/// unique-constraint failure here means the rows already exist, which is
/// exactly the state we want.
pub async fn ensure_org_membership_and_env(db: &DatabasePool, org_id: &Uuid, user_id: &Uuid) {
    if hot::db::org::OrgUser::get_org_user(db, org_id, user_id)
        .await
        .is_err()
    {
        let org_user_id = uuid::Uuid::now_v7();
        if let Err(e) = hot::db::org::OrgUser::insert_org_user(
            db,
            &org_user_id,
            org_id,
            user_id,
            Some(2),
            user_id,
        )
        .await
        {
            tracing::warn!(
                "ensure_org_membership_and_env: failed to add user {} to org {}: {:?}",
                user_id,
                org_id,
                e
            );
        }
    }

    if let Ok(envs) = hot::db::Env::get_envs_by_org(db, org_id).await
        && envs.is_empty()
    {
        let env_id = uuid::Uuid::now_v7();
        let _ = hot::db::Env::insert_env(db, &env_id, org_id, "development", user_id).await;
    }
}

// Helper function to process invite code after successful authentication
pub async fn process_invite_code(
    db: &DatabasePool,
    user_id: &Uuid,
    invite_code: &str,
) -> Result<(), String> {
    hot::db::invite::Invite::accept_for_user(db, invite_code, *user_id)
        .await
        .map_err(|error| match error {
            hot::db::invite::InviteError::Database(error) => {
                logged_failure("Unable to accept invite", error)
            }
            reason => format!("Unable to accept invite: {reason}"),
        })
}

// Helper function to check if user is admin of an organization
pub async fn is_user_org_admin(
    db: &DatabasePool,
    user_id: &uuid::Uuid,
    org_id: &uuid::Uuid,
) -> bool {
    match hot::db::org::OrgUser::get_org_user(db, org_id, user_id).await {
        Ok(org_user) => org_user.org_user_role_id == 2, // 2 = admin role
        Err(e) => {
            tracing::error!(
                "Failed to check org admin status for user {} in org {}: {}",
                user_id,
                org_id,
                e
            );
            false
        }
    }
}

/// Helper function to set default organization and environment cookies
/// Sets cookies for the earliest-created organization and environment that the user has access to
pub async fn set_default_org_env_cookies(
    db: &DatabasePool,
    user_id: &Uuid,
    cookies: CookieJar,
) -> Result<CookieJar, String> {
    // Get user's organizations (already ordered by created_at ascending - earliest first)
    let user_orgs = hot::db::org::Org::get_orgs_by_user(db, user_id)
        .await
        .map_err(|e| format!("Failed to get user organizations: {}", e))?;

    if user_orgs.is_empty() {
        return Ok(cookies); // No organizations available
    }

    // Get the earliest-created organization
    let earliest_org = &user_orgs[0];

    // Get environments for this organization (already ordered by created_at ascending - earliest first)
    let org_envs = hot::db::env::Env::get_envs_by_org(db, &earliest_org.org_id)
        .await
        .map_err(|e| format!("Failed to get organization environments: {}", e))?;

    // Set organization cookie (365d, matching the claim-handle/verify paths)
    let mut updated_cookies = cookies.add(crate::auth::build_cookie(
        crate::auth::current_org_cookie_name(),
        earliest_org.org_id.to_string(),
        time::Duration::days(365),
    ));

    // Set environment cookie if available
    if let Some(earliest_env) = org_envs.first() {
        updated_cookies = updated_cookies.add(crate::auth::build_cookie(
            crate::auth::current_env_cookie_name(),
            earliest_env.env_id.to_string(),
            time::Duration::days(365),
        ));
    }

    Ok(updated_cookies)
}

/// Cookie name for cross-subdomain presence indicator
/// This cookie is set on the shared product domain to indicate the user is signed in
pub const PRESENCE_COOKIE_NAME: &str = "hot_signed_in";

/// Add the cross-subdomain presence cookie to indicate the user is signed in
/// This cookie is readable by both app.hot.dev and hot.dev
pub fn add_presence_cookie(cookies: CookieJar) -> CookieJar {
    let mut cookie = crate::auth::build_cookie(
        PRESENCE_COOKIE_NAME,
        "1".to_string(),
        time::Duration::days(30),
    );
    // Not HttpOnly - needs to be readable by JavaScript on hot.dev
    cookie.set_http_only(false);

    // Set domain for cross-subdomain sharing (e.g., .hot.dev)
    if let Some(domain) = hot::env::get_cookie_domain() {
        cookie.set_domain(domain);
    }

    cookies.add(cookie)
}

/// Remove the cross-subdomain presence cookie on sign out
pub fn remove_presence_cookie(cookies: CookieJar) -> CookieJar {
    let mut cookie = crate::auth::build_removal_cookie(PRESENCE_COOKIE_NAME);
    cookie.set_http_only(false);

    // Must use same domain to clear the cookie
    if let Some(domain) = hot::env::get_cookie_domain() {
        cookie.set_domain(domain);
    }

    cookies.add(cookie)
}

// Switch handlers for organization and environment navigation
pub async fn switch_org_handler(
    Path(org_id): Path<Uuid>,
    State(db): State<Arc<DatabasePool>>,
    cookies: CookieJar,
    axum::extract::Extension(session): axum::extract::Extension<Session>,
) -> Result<(CookieJar, Redirect), Html<String>> {
    let org = session
        .user_orgs
        .iter()
        .find(|org| org.org_id == org_id)
        .ok_or_else(|| Html("Organization not found".to_string()))?;
    let scoped = db.with_scope(hot::db::DatabaseScope::Organization { org_id });
    let envs = hot::db::Env::get_envs_by_org(&scoped, &org_id)
        .await
        .map_err(|_| Html("Unable to select environment".to_string()))?;
    let mut cookies = cookies.add(crate::auth::build_cookie(
        crate::auth::current_org_cookie_name(),
        org_id.to_string(),
        time::Duration::days(30),
    ));
    let redirect = if let Some(env) = envs.first().filter(|_| org.is_admitting()) {
        cookies = cookies.add(crate::auth::build_cookie(
            crate::auth::current_env_cookie_name(),
            env.env_id.to_string(),
            time::Duration::days(30),
        ));
        format!("/dashboard?org_id={}&env_id={}", org_id, env.env_id)
    } else {
        // A `__Host-` cookie is only cleared by a removal that is `Secure`,
        // as `build_removal_cookie` makes it outside local development.
        cookies = cookies.add(crate::auth::build_removal_cookie(
            crate::auth::current_env_cookie_name(),
        ));
        format!("/@{}", org.slug)
    };
    Ok((cookies, Redirect::to(&redirect)))
}

pub async fn switch_env_handler(
    Path(env_id): Path<Uuid>,
    State(_db): State<Arc<DatabasePool>>,
    axum::extract::Extension(session): axum::extract::Extension<Session>,
    cookies: CookieJar,
) -> Result<(CookieJar, Redirect), Html<String>> {
    // Check if user has access to this environment
    if !session
        .current_org_envs
        .iter()
        .any(|env| env.env_id == env_id)
    {
        return Err(Html(
            "You don't have access to this environment".to_string(),
        ));
    }

    // Set the environment cookie
    let new_cookies = cookies.add(crate::auth::build_cookie(
        crate::auth::current_env_cookie_name(),
        env_id.to_string(),
        time::Duration::days(30),
    ));

    let org_id = session
        .current_org_id()
        .ok_or_else(|| Html("No organization selected".to_string()))?;
    Ok((
        new_cookies,
        Redirect::to(&format!("/dashboard?org_id={org_id}&env_id={env_id}")),
    ))
}

// Status handler for health checks
pub async fn status_handler() -> Json<JsonValue> {
    Json(serde_json::json!({
        "status": "ok",
        "service": "hot.dev app server",
        "version": crate::build_info::VERSION,
        "git_sha": crate::build_info::git_sha_short(),
        "start_time": crate::build_info::start_time_iso()
    }))
}

/// Build grouped JSON for MCP tools and webhooks in an environment.
/// Returns `(mcp_tools, webhooks)` — each a JSON array of
/// `{"service":"...","items":["..."]}` objects, grouped by service. Templates embed them with
/// the `js` filter: tool names and webhook paths come from deployed code.
pub async fn build_permission_path_options(
    db: &hot::db::DatabasePool,
    env_id: &uuid::Uuid,
) -> (JsonValue, JsonValue) {
    use std::collections::BTreeMap;

    // MCP tools grouped by service
    let mcp_json = match hot::db::mcp_tool::McpTool::get_mcp_tools_by_env_deployed(
        db,
        env_id,
        Some(500),
        Some(0),
    )
    .await
    {
        Ok(tools) => {
            let mut by_service: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for t in &tools {
                by_service
                    .entry(t.service.clone())
                    .or_default()
                    .push(t.name.clone());
            }
            let groups: Vec<JsonValue> = by_service
                .into_iter()
                .map(|(service, mut items)| {
                    items.sort();
                    items.dedup();
                    serde_json::json!({"service": service, "items": items})
                })
                .collect();
            JsonValue::Array(groups)
        }
        Err(_) => JsonValue::Array(Vec::new()),
    };

    // Webhooks grouped by service
    let webhooks_json = match hot::db::webhook::Webhook::get_by_env(db, env_id).await {
        Ok(webhooks) => {
            let mut by_service: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for w in &webhooks {
                let path = w.path.strip_prefix('/').unwrap_or(&w.path);
                by_service
                    .entry(w.service.clone())
                    .or_default()
                    .push(path.to_string());
            }
            let groups: Vec<JsonValue> = by_service
                .into_iter()
                .map(|(service, mut items)| {
                    items.sort();
                    items.dedup();
                    serde_json::json!({"service": service, "items": items})
                })
                .collect();
            JsonValue::Array(groups)
        }
        Err(_) => JsonValue::Array(Vec::new()),
    };

    (mcp_json, webhooks_json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn error_responses_render_untrusted_markup_as_plain_text() {
        let message = "Project '<img src=x onerror=alert(1)>' not found";
        let response = plain_text_error(axum::http::StatusCode::NOT_FOUND, message);
        assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers()[axum::http::header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), message.as_bytes());
    }
}
