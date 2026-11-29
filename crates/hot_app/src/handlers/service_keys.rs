//! Service Keys dashboard handlers
//!
//! Manages service keys — long-lived, permission-scoped credentials
//! that Hot Dev customers issue to their own customers.

use crate::auth::Session;
use askama::Template;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect};
use hot::db::DatabasePool;
use hot::db::service_key::ServiceKey;
use std::sync::Arc;
use uuid::Uuid;

fn require_current_org_admin(session: &Session) -> Result<(), (StatusCode, String)> {
    if session.is_current_org_admin {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            "Only organization admins can manage service keys.".to_string(),
        ))
    }
}

fn service_keys_list_breadcrumbs(session: &Session) -> crate::templates::Breadcrumbs {
    let mut bc = crate::templates::build_base_breadcrumbs_with_env(session);
    bc.push(crate::templates::BreadcrumbItem::current(
        "Service Keys".to_string(),
    ));
    bc
}

fn service_keys_new_breadcrumbs(session: &Session) -> crate::templates::Breadcrumbs {
    let mut bc = crate::templates::build_base_breadcrumbs_with_env(session);
    bc.push(crate::templates::BreadcrumbItem::clickable(
        "Service Keys".to_string(),
        "/service-keys".to_string(),
    ));
    bc.push(crate::templates::BreadcrumbItem::current(
        "Create".to_string(),
    ));
    bc
}

fn service_keys_detail_breadcrumbs(
    session: &Session,
    label: &str,
) -> crate::templates::Breadcrumbs {
    let mut bc = crate::templates::build_base_breadcrumbs_with_env(session);
    bc.push(crate::templates::BreadcrumbItem::clickable(
        "Service Keys".to_string(),
        "/service-keys".to_string(),
    ));
    bc.push(crate::templates::BreadcrumbItem::current(label.to_string()));
    bc
}

/// GET /service-keys — list all service keys for the current environment
pub async fn service_keys_list_handler(
    State(db): State<Arc<DatabasePool>>,
    axum::extract::Extension(session): axum::extract::Extension<Session>,
) -> Result<Html<String>, (StatusCode, String)> {
    require_current_org_admin(&session)?;

    let env = session.current_env.as_ref().ok_or((
        StatusCode::BAD_REQUEST,
        "No environment selected".to_string(),
    ))?;

    let service_keys = ServiceKey::list_by_env(&db, &env.env_id)
        .await
        .unwrap_or_else(|_| vec![]);

    let template = crate::templates::ServiceKeysList {
        title: "Service Keys",
        page_context: crate::templates::PrivatePageContext::with_breadcrumbs(
            "service_keys",
            &session,
            service_keys_list_breadcrumbs(&session),
        ),
        service_keys,
    };

    Ok(Html(
        template
            .render()
            .unwrap_or_else(|_| "Template error".into()),
    ))
}

/// GET /service-keys/new — show create service key form
pub async fn service_keys_new_handler(
    State(db): State<Arc<DatabasePool>>,
    axum::extract::Extension(session): axum::extract::Extension<Session>,
) -> Result<Html<String>, (StatusCode, String)> {
    require_current_org_admin(&session)?;

    let env = session.current_env.as_ref().ok_or((
        StatusCode::BAD_REQUEST,
        "No environment selected".to_string(),
    ))?;

    let (mcp_tool_options, webhook_options) =
        super::build_permission_path_options(&db, &env.env_id).await;

    let template = crate::templates::ServiceKeysNew {
        title: "Create Service Key",
        page_context: crate::templates::PrivatePageContext::with_breadcrumbs(
            "service_keys",
            &session,
            service_keys_new_breadcrumbs(&session),
        ),
        error_message: "",
        generated_key: None,
        service_key_id: None,
        mcp_tool_options,
        webhook_options,
    };

    Ok(Html(
        template
            .render()
            .unwrap_or_else(|_| "Template error".into()),
    ))
}

/// POST /service-keys/new — create a new service key
pub async fn service_keys_create_handler(
    State(db): State<Arc<DatabasePool>>,
    axum::extract::Extension(session): axum::extract::Extension<Session>,
    axum::extract::Form(form): axum::extract::Form<CreateServiceKeyForm>,
) -> Result<axum::response::Response, (StatusCode, String)> {
    require_current_org_admin(&session)?;

    // Feature gate: service keys require Pro+ plan
    if !session.current_org_features.has_service_keys() {
        return Err((
            StatusCode::FORBIDDEN,
            "Service keys require a Pro or Scale plan.".to_string(),
        ));
    }

    let env = session.current_env.as_ref().ok_or((
        StatusCode::BAD_REQUEST,
        "No environment selected".to_string(),
    ))?;

    // For dashboard-created service keys, we need an API key to associate with.
    // Use the most recent active API key for this environment.
    let api_key = hot::db::api_key::ApiKey::get_active_api_key_by_env(&db, &env.env_id)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to get API keys: {}", e),
            )
        })?
        .ok_or((
            StatusCode::BAD_REQUEST,
            "No active API key found for this environment. Create or enable an API key first."
                .to_string(),
        ))?;

    // Parse and validate permissions from form (default to empty)
    let permissions = if form.permissions.is_empty() {
        hot::permission::Permissions::new()
    } else {
        let bounded = super::keys::bounded_permissions(&form.permissions).ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                super::keys::PERMISSIONS_TOO_LARGE.to_string(),
            )
        })?;
        let parsed: serde_json::Value = serde_json::from_str(bounded).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("Invalid permissions JSON: {}", e),
            )
        })?;
        // Validate the permissions structure
        hot::permission::Permissions::from_json_validated(&parsed).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("Invalid permissions: {}", e),
            )
        })?
    };
    permissions
        .validate_resource_types(hot::permission::resource_types::SERVICE_KEY_ALLOWED)
        .map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("Invalid permissions: {}", e),
            )
        })?;
    let parent_permissions = api_key.get_permissions().map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Invalid parent API key permissions: {}", e),
        )
    })?;
    permissions
        .validate_subset_of(&parent_permissions)
        .map_err(|e| (StatusCode::FORBIDDEN, e.to_string()))?;
    let permissions = permissions.to_json();

    // Parse expiration
    let expires_at = if form.expires_in_days > 0 {
        let delta = chrono::TimeDelta::try_days(form.expires_in_days).ok_or((
            StatusCode::BAD_REQUEST,
            "Expiration days is out of valid range.".to_string(),
        ))?;
        let expires_at = chrono::Utc::now().checked_add_signed(delta).ok_or((
            StatusCode::BAD_REQUEST,
            "Expiration days is out of valid range.".to_string(),
        ))?;
        Some(expires_at)
    } else {
        None // No expiration
    };

    // Encrypt metadata if provided
    let encrypted_metadata = if let Some(ref meta_str) = form.metadata
        && !meta_str.trim().is_empty()
    {
        let bounded = bounded_metadata(meta_str.trim())
            .ok_or_else(|| (StatusCode::BAD_REQUEST, METADATA_TOO_LARGE.to_string()))?;
        let meta_json: serde_json::Value = serde_json::from_str(bounded).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("Invalid metadata JSON: {}", e),
            )
        })?;
        if let Ok(enc) = hot::context_encryption::ContextEncryption::from_env_or_existing_dev_key()
        {
            Some(
                ServiceKey::encrypt_metadata(&meta_json, &enc, &env.org_id).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Failed to encrypt metadata: {}", e),
                    )
                })?,
            )
        } else {
            // No encryption configured — store raw JSON string (local dev)
            Some(bounded.to_string())
        }
    } else {
        None
    };

    match ServiceKey::create(
        &db,
        &api_key.api_key_id,
        &env.env_id,
        form.name.as_deref(),
        form.description.as_deref(),
        &permissions,
        encrypted_metadata.as_deref(),
        expires_at,
    )
    .await
    {
        Ok((service_key, token)) => {
            let template = crate::templates::ServiceKeysNew {
                title: "Service Key Created",
                page_context: crate::templates::PrivatePageContext::with_breadcrumbs(
                    "service_keys",
                    &session,
                    service_keys_new_breadcrumbs(&session),
                ),
                error_message: "",
                generated_key: Some(token),
                service_key_id: Some(service_key.service_key_id),
                mcp_tool_options: serde_json::Value::Array(Vec::new()),
                webhook_options: serde_json::Value::Array(Vec::new()),
            };

            // The page shows the key secret: keep it out of caches and Referer headers.
            Ok((
                [
                    ("Cache-Control", "no-store"),
                    ("Referrer-Policy", "no-referrer"),
                ],
                Html(
                    template
                        .render()
                        .unwrap_or_else(|_| "Template error".into()),
                ),
            )
                .into_response())
        }
        Err(e) => {
            let template = crate::templates::ServiceKeysNew {
                title: "Create Service Key",
                page_context: crate::templates::PrivatePageContext::with_breadcrumbs(
                    "service_keys",
                    &session,
                    service_keys_new_breadcrumbs(&session),
                ),
                error_message: &format!("Failed to create service key: {}", e),
                generated_key: None,
                service_key_id: None,
                mcp_tool_options: serde_json::Value::Array(Vec::new()),
                webhook_options: serde_json::Value::Array(Vec::new()),
            };

            Ok(Html(
                template
                    .render()
                    .unwrap_or_else(|_| "Template error".into()),
            )
            .into_response())
        }
    }
}

/// GET /service-keys/{key_id} — view service key detail
pub async fn service_keys_detail_handler(
    Path(key_id): Path<Uuid>,
    State(db): State<Arc<DatabasePool>>,
    axum::extract::Extension(session): axum::extract::Extension<Session>,
) -> Result<Html<String>, (StatusCode, String)> {
    require_current_org_admin(&session)?;

    let env = session.current_env.as_ref().ok_or((
        StatusCode::BAD_REQUEST,
        "No environment selected".to_string(),
    ))?;

    let service_key = ServiceKey::get_service_key(&db, &key_id)
        .await
        .map_err(|_| (StatusCode::NOT_FOUND, "Service key not found".to_string()))?;

    // Verify it belongs to the current environment
    if service_key.env_id != env.env_id {
        return Err((StatusCode::NOT_FOUND, "Service key not found".to_string()));
    }

    let permission_rows = crate::templates::parse_permissions_for_display(&service_key.permissions);

    // Decrypt metadata for display
    let decrypted_metadata = if let Ok(enc) =
        hot::context_encryption::ContextEncryption::from_env_or_existing_dev_key()
    {
        service_key
            .get_decrypted_metadata(&enc, &env.org_id)
            .ok()
            .flatten()
    } else {
        // No encryption — try to parse raw metadata (local dev)
        service_key
            .metadata
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
    };

    let detail_label = service_key.name.as_deref().unwrap_or("Detail").to_string();

    let template = crate::templates::ServiceKeyDetail {
        title: "Service Key",
        page_context: crate::templates::PrivatePageContext::with_breadcrumbs(
            "service_keys",
            &session,
            service_keys_detail_breadcrumbs(&session, &detail_label),
        ),
        service_key,
        permission_rows,
        metadata_json: decrypted_metadata
            .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default()),
    };

    Ok(Html(
        template
            .render()
            .unwrap_or_else(|_| "Template error".into()),
    ))
}

/// POST /service-keys/{key_id}/revoke — revoke a service key
pub async fn service_keys_revoke_handler(
    Path(key_id): Path<Uuid>,
    State(db): State<Arc<DatabasePool>>,
    axum::extract::Extension(session): axum::extract::Extension<Session>,
) -> Result<Redirect, (StatusCode, String)> {
    require_current_org_admin(&session)?;

    let env = session.current_env.as_ref().ok_or((
        StatusCode::BAD_REQUEST,
        "No environment selected".to_string(),
    ))?;

    // Verify the key exists and belongs to the current environment
    let service_key = ServiceKey::get_service_key(&db, &key_id)
        .await
        .map_err(|_| (StatusCode::NOT_FOUND, "Service key not found".to_string()))?;

    if service_key.env_id != env.env_id {
        return Err((StatusCode::NOT_FOUND, "Service key not found".to_string()));
    }

    ServiceKey::revoke(&db, &key_id).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to revoke service key: {}", e),
        )
    })?;

    Ok(Redirect::to(&format!(
        "/service-keys?org_id={}&env_id={}",
        env.org_id, env.env_id
    )))
}

/// Maximum metadata JSON size accepted by the service key creation form.
const MAX_METADATA_JSON_BYTES: usize = 64 * 1024;

const METADATA_TOO_LARGE: &str = "Metadata JSON is too large (maximum 64 KiB).";

/// The metadata JSON a service key form submitted, when it is small enough to
/// parse.
///
/// CodeQL's `rust/unsafe-deserialization` rule is told that what this returns
/// has been validated: see `.github/codeql/extensions/hot-rust-models`. Keep
/// the two in step when renaming or moving this function.
fn bounded_metadata(raw: &str) -> Option<&str> {
    (raw.len() <= MAX_METADATA_JSON_BYTES).then_some(raw)
}

#[derive(serde::Deserialize)]
pub struct CreateServiceKeyForm {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub permissions: String,
    #[serde(default)]
    pub expires_in_days: i64,
    #[serde(default)]
    pub metadata: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_metadata_enforces_size_limit() {
        assert_eq!(bounded_metadata("{}"), Some("{}"));
        let at_limit = "a".repeat(MAX_METADATA_JSON_BYTES);
        assert_eq!(bounded_metadata(&at_limit), Some(at_limit.as_str()));
        let over_limit = "a".repeat(MAX_METADATA_JSON_BYTES + 1);
        assert_eq!(bounded_metadata(&over_limit), None);
    }
}
