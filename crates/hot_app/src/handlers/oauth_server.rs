//! Hot as the sign-in provider of MCP services (OAuth 2.1).
//!
//! A tool with `auth: "hot"` takes the access tokens issued here. A client
//! sends the user to `/oauth/authorize`, the user allows it to use one MCP
//! service, and the client exchanges the code it gets for tokens that work for
//! that service and nothing else. `hot_api` checks them.

use crate::auth::Session;
use crate::handlers::error_page_with;
use crate::oauth_clients::{self, Client, ClientMetadata, is_local, redirect_uri_matches};
use crate::rate_limit;
use crate::templates::{AccountApps, OAuthConsent, PrivatePageContext, PublicPageContext};
use askama::Template;
use axum::{
    Extension, Form, Json,
    extract::{
        Path, Query, State,
        rejection::{FormRejection, JsonRejection, QueryRejection},
    },
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
};
use hot::db::env::EnvError;
use hot::db::mcp_tool::McpTool;
use hot::db::oauth::{GrantError, NewGrant, OAuthClient, OAuthGrant, Tokens};
use hot::db::org::OrgError;
use hot::db::{BootstrapOperation, DatabasePool, DatabaseScope, Env, Org};
use hot::mcp_auth::McpAuth;
use hot::val::Val;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use url::Url;
use uuid::Uuid;

/// The one scope: use the tools of the service the token is for.
const SCOPE: &str = "mcp";

fn authentication(db: &DatabasePool) -> DatabasePool {
    db.with_scope(DatabaseScope::Bootstrap(BootstrapOperation::Authentication))
}

/// `GET /.well-known/oauth-authorization-server` (RFC 8414)
pub async fn metadata_handler(Extension(conf): Extension<Val>) -> Json<serde_json::Value> {
    let issuer = hot::env::app_url(&conf);
    Json(json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/oauth/authorize"),
        "token_endpoint": format!("{issuer}/oauth/token"),
        "registration_endpoint": format!("{issuer}/oauth/register"),
        "revocation_endpoint": format!("{issuer}/oauth/revoke"),
        "scopes_supported": [SCOPE],
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "revocation_endpoint_auth_methods_supported": ["none"],
        "client_id_metadata_document_supported": true,
        "authorization_response_iss_parameter_supported": true,
    }))
}

// ============================================================================
// Authorization endpoint
// ============================================================================

/// An authorization request. The consent form sends it back with the answer,
/// and it is checked again from the start.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AuthorizeParams {
    response_type: Option<String>,
    client_id: Option<String>,
    redirect_uri: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    resource: Option<String>,
    state: Option<String>,
    /// `allow` or `deny`, in the consent form.
    decision: Option<String>,
}

struct Service {
    org: Org,
    env: Env,
    name: String,
}

struct AuthorizeRequest {
    client: Client,
    redirect_uri: String,
    state: Option<String>,
    code_challenge: String,
    resource: String,
    service: Service,
}

enum Refusal {
    /// The client or its address can't be trusted, or only the user can fix
    /// the problem. The browser stays here.
    Page(StatusCode, String),
    /// The client is told.
    Redirect(Box<Response>),
}

/// Send the browser back to the client. Every answer names this server
/// (RFC 9207), so a client can't mistake it for another one.
fn redirect_back(
    conf: &Val,
    redirect_uri: &str,
    state: Option<&str>,
    answer: &[(&str, &str)],
) -> Response {
    let Ok(mut url) = Url::parse(redirect_uri) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    {
        let mut query = url.query_pairs_mut();
        query.extend_pairs(answer);
        if let Some(state) = state {
            query.append_pair("state", state);
        }
        query.append_pair("iss", &hot::env::app_url(conf));
    }
    Redirect::to(url.as_str()).into_response()
}

/// `None` for an environment that isn't there. A failed lookup is an error.
fn found_env(env: Result<Env, EnvError>) -> Result<Option<Env>, sqlx::Error> {
    match env {
        Ok(env) => Ok(Some(env)),
        Err(EnvError::NotFound | EnvError::Database(sqlx::Error::RowNotFound)) => Ok(None),
        Err(EnvError::Database(error)) => Err(error),
    }
}

/// The same for an organization.
fn found_org(org: Result<Org, OrgError>) -> Result<Option<Org>, sqlx::Error> {
    match org {
        Ok(org) => Ok(Some(org)),
        Err(OrgError::Database(error)) if !matches!(error, sqlx::Error::RowNotFound) => Err(error),
        Err(_) => Ok(None),
    }
}

/// The MCP service at a URL: `/mcp/{org}/{env}/{service}` on the API, or also
/// `/mcp/{service}` on a custom domain.
async fn find_service(
    db: &DatabasePool,
    conf: &Val,
    resource: &str,
) -> Result<Option<Service>, sqlx::Error> {
    let db = db.with_scope(DatabaseScope::Bootstrap(BootstrapOperation::Routing));
    let Ok(url) = Url::parse(resource) else {
        return Ok(None);
    };
    if url.query().is_some() || url.fragment().is_some() || !url.username().is_empty() {
        return Ok(None);
    }
    let api = hot::env::api_url(conf);
    let on_api = Url::parse(&api).is_ok_and(|api| api.origin() == url.origin());
    let domain = if on_api {
        None
    } else {
        let Some(host) = url
            .host_str()
            .filter(|_| url.scheme() == "https" && url.port().is_none())
        else {
            return Ok(None);
        };
        match hot::db::domain::Domain::get_by_domain_name(&db, host).await {
            Ok(domain) => Some(domain),
            Err(hot::db::domain::DomainError::Database(error)) => return Err(error),
            Err(_) => return Ok(None),
        }
    };
    let path = url.path().trim_matches('/');
    let segments: Vec<&str> = path.split('/').collect();
    let (org, env, name) = match (segments.as_slice(), &domain) {
        (["mcp", name], Some(domain)) => {
            let Some(env) = found_env(Env::get_env(&db, &domain.env_id).await)? else {
                return Ok(None);
            };
            let Some(org) = found_org(Org::get_org(&db, &env.org_id).await)? else {
                return Ok(None);
            };
            (org, env, *name)
        }
        (["mcp", org, env, name], _) => {
            let Some(org) = found_org(Org::get_org_by_slug(&db, org).await)? else {
                return Ok(None);
            };
            let env = Env::get_env_by_org_and_name(&db, &org.org_id, env).await;
            let Some(env) = found_env(env)? else {
                return Ok(None);
            };
            if domain.is_some_and(|domain| domain.env_id != env.env_id) {
                return Ok(None);
            }
            (org, env, *name)
        }
        _ => return Ok(None),
    };
    Ok(Some(Service {
        org,
        env,
        name: name.to_string(),
    }))
}

/// Whether the user may use the service, and whether it takes Hot sign-in.
async fn admits(
    db: &DatabasePool,
    service: &Service,
    user_id: &Uuid,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let access = Org::resolve_user_access(db, &service.org.org_id, user_id).await?;
    if !access.is_some_and(|access| access.runtime_allowed) {
        return Ok(false);
    }
    let db = db.with_scope(DatabaseScope::Environment {
        org_id: service.org.org_id,
        env_id: service.env.env_id,
    });
    let tools =
        McpTool::get_mcp_tools_by_env_and_service(&db, &service.env.env_id, &service.name).await?;
    Ok(tools.iter().any(|tool| tool.auth() == McpAuth::Hot))
}

/// Check an authorization request. Until the client and its redirect URI are
/// known to belong together, nothing is sent to that URI.
async fn check_request(
    db: &DatabasePool,
    conf: &Val,
    session: &Session,
    params: &AuthorizeParams,
) -> Result<AuthorizeRequest, Refusal> {
    let page = |message: &str| Refusal::Page(StatusCode::BAD_REQUEST, message.to_string());
    let failed = |error: &dyn std::fmt::Display| {
        tracing::error!("Failed to check an authorization request: {error}");
        Refusal::Page(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Something went wrong on our side. Try again in a moment.".to_string(),
        )
    };
    let client_id = params
        .client_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| page("The app didn't say who it is (client_id is missing)."))?;
    let client = oauth_clients::find_client(&authentication(db), conf, client_id)
        .await
        .map_err(|message| page(&message))?;
    let redirect_uri = match (&params.redirect_uri, client.redirect_uris.as_slice()) {
        (Some(uri), registered) if redirect_uri_matches(registered, uri) => uri.clone(),
        (None, [only]) => only.clone(),
        _ => {
            return Err(page(
                "The app asked to be sent an answer at an address it hasn't registered (redirect_uri).",
            ));
        }
    };

    let state = params.state.as_deref();
    let refuse = |error: &str, description: &str| {
        Refusal::Redirect(Box::new(redirect_back(
            conf,
            &redirect_uri,
            state,
            &[("error", error), ("error_description", description)],
        )))
    };
    if params.response_type.as_deref() != Some("code") {
        return Err(refuse(
            "unsupported_response_type",
            "response_type must be code",
        ));
    }
    // 32 bytes in base64url.
    let code_challenge = params
        .code_challenge
        .as_deref()
        .filter(|challenge| {
            challenge.len() == 43
                && challenge
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .filter(|_| params.code_challenge_method.as_deref() == Some("S256"))
        .ok_or_else(|| {
            refuse(
                "invalid_request",
                "PKCE is required: send code_challenge with code_challenge_method=S256",
            )
        })?;
    let resource = params.resource.as_deref().ok_or_else(|| {
        refuse(
            "invalid_target",
            "resource is required: the URL of the MCP server",
        )
    })?;

    // The user hears the same about a service that doesn't exist and one that
    // is not for them, and can switch accounts.
    let unavailable = || {
        Refusal::Page(
            StatusCode::NOT_FOUND,
            format!(
                "There is no MCP server at {resource} that {} can sign in to. If you use another Hot account for it, sign out and connect again.",
                session.user.email
            ),
        )
    };
    let service = find_service(db, conf, resource)
        .await
        .map_err(|error| failed(&error))?
        .ok_or_else(unavailable)?;
    if !admits(db, &service, &session.user.user_id)
        .await
        .map_err(|error| failed(&error))?
    {
        return Err(unavailable());
    }
    Ok(AuthorizeRequest {
        redirect_uri: redirect_uri.clone(),
        state: params.state.clone(),
        code_challenge: code_challenge.to_string(),
        resource: resource.to_string(),
        client,
        service,
    })
}

fn refused(session: &Session, refusal: Refusal) -> Response {
    match refusal {
        Refusal::Page(status, message) => error_page_with(
            session,
            status,
            "Can't connect this app",
            message,
            "/signout",
            "Sign out",
        ),
        Refusal::Redirect(response) => *response,
    }
}

/// Also for a parameter sent twice, which OAuth forbids.
fn unreadable(session: &Session) -> Response {
    refused(
        session,
        Refusal::Page(
            StatusCode::BAD_REQUEST,
            "The app sent a request that can't be read.".to_string(),
        ),
    )
}

fn too_many_requests(session: &Session) -> Response {
    refused(
        session,
        Refusal::Page(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many attempts. Try again in a few minutes.".to_string(),
        ),
    )
}

/// `GET /oauth/authorize`: ask the user.
pub async fn authorize_handler(
    State(db): State<Arc<DatabasePool>>,
    Extension(conf): Extension<Val>,
    Extension(session): Extension<Session>,
    params: Result<Query<AuthorizeParams>, QueryRejection>,
) -> Response {
    let Ok(Query(params)) = params else {
        return unreadable(&session);
    };
    if rate_limit::check_oauth_authorize(&conf, &session.user.user_id).is_err() {
        return too_many_requests(&session);
    }
    let request = match check_request(&db, &conf, &session, &params).await {
        Ok(request) => request,
        Err(refusal) => return refused(&session, refusal),
    };
    let redirect_host = Url::parse(&request.redirect_uri)
        .ok()
        .and_then(|uri| uri.host_str().map(str::to_owned))
        .unwrap_or_default();
    let template = OAuthConsent {
        title: "Allow access",
        page_context: PublicPageContext::new_with_conf("oauth", &conf),
        client_name: &request.client.name,
        published_by: request.client.published_by.as_deref(),
        stays_local: is_local(&request.redirect_uri),
        redirect_host: &redirect_host,
        org_name: &request.service.org.name,
        env_name: &request.service.env.name,
        service: &request.service.name,
        email: &session.user.email,
        client_id: &request.client.id,
        redirect_uri: &request.redirect_uri,
        code_challenge: &request.code_challenge,
        resource: &request.resource,
        state: request.state.as_deref(),
    };
    match template.render() {
        Ok(html) => ([(header::CACHE_CONTROL, "no-store")], Html(html)).into_response(),
        Err(error) => {
            tracing::error!("Failed to render the consent page: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `POST /oauth/authorize`: the user's answer. `reject_cross_origin_writes`
/// keeps other sites from giving it.
pub async fn authorize_post_handler(
    State(db): State<Arc<DatabasePool>>,
    Extension(conf): Extension<Val>,
    Extension(session): Extension<Session>,
    params: Result<Form<AuthorizeParams>, FormRejection>,
) -> Response {
    let Ok(Form(params)) = params else {
        return unreadable(&session);
    };
    if rate_limit::check_oauth_authorize(&conf, &session.user.user_id).is_err() {
        return too_many_requests(&session);
    }
    let request = match check_request(&db, &conf, &session, &params).await {
        Ok(request) => request,
        Err(refusal) => return refused(&session, refusal),
    };
    let state = request.state.as_deref();
    if params.decision.as_deref() != Some("allow") {
        return redirect_back(
            &conf,
            &request.redirect_uri,
            state,
            &[
                ("error", "access_denied"),
                ("error_description", "The user did not allow access"),
            ],
        );
    }
    let auth_db = authentication(&db);
    let created = OAuthGrant::create(
        &auth_db,
        NewGrant {
            user_id: session.user.user_id,
            org_id: request.service.org.org_id,
            env_id: request.service.env.env_id,
            service: &request.service.name,
            resource: &request.resource,
            client_id: &request.client.id,
            client_name: &request.client.name,
            redirect_uri: &request.redirect_uri,
            refreshable: request.client.refreshable,
            code_challenge: &request.code_challenge,
        },
    )
    .await;
    let code = match created {
        Ok(code) => code,
        Err(error) => {
            tracing::error!("Failed to create an OAuth grant: {error}");
            return redirect_back(
                &conf,
                &request.redirect_uri,
                state,
                &[("error", "server_error")],
            );
        }
    };
    touch_client(&auth_db, &request.client.id).await;
    redirect_back(&conf, &request.redirect_uri, state, &[("code", &code)])
}

/// Keep the registration of a client that is in use. One with a published
/// document has none.
async fn touch_client(auth_db: &DatabasePool, client_id: &str) {
    if let Ok(client_id) = Uuid::try_parse(client_id)
        && let Err(error) = OAuthClient::touch(auth_db, &client_id).await
    {
        tracing::warn!("Failed to record the use of an OAuth client: {error}");
    }
}

// ============================================================================
// Token, revocation and registration endpoints
// ============================================================================

/// An error in the form of RFC 6749, section 5.2.
fn oauth_error(status: StatusCode, error: &str, description: impl AsRef<str>) -> Response {
    (
        status,
        Json(json!({"error": error, "error_description": description.as_ref()})),
    )
        .into_response()
}

fn bad_request(error: &str, description: impl AsRef<str>) -> Response {
    oauth_error(StatusCode::BAD_REQUEST, error, description)
}

fn server_error(what: &str, error: impl std::fmt::Display) -> Response {
    tracing::error!("{what}: {error}");
    oauth_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server_error",
        "Something went wrong, try again",
    )
}

#[derive(Debug, Default, Deserialize)]
pub struct TokenRequest {
    grant_type: Option<String>,
    client_id: Option<String>,
    code: Option<String>,
    redirect_uri: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
    resource: Option<String>,
}

/// `POST /oauth/token`
pub async fn token_handler(
    State(db): State<Arc<DatabasePool>>,
    form: Result<Form<TokenRequest>, FormRejection>,
) -> Response {
    let Ok(Form(request)) = form else {
        return bad_request(
            "invalid_request",
            "The body must be a form without repeated fields",
        );
    };
    let missing = |field: &str| bad_request("invalid_request", format!("{field} is required"));
    let Some(client_id) = request.client_id.as_deref() else {
        return missing("client_id");
    };
    let auth_db = authentication(&db);
    let resource = request.resource.as_deref();
    let result = match request.grant_type.as_deref() {
        Some("authorization_code") => {
            let Some(code) = request.code.as_deref() else {
                return missing("code");
            };
            let Some(verifier) = request.code_verifier.as_deref() else {
                return missing("code_verifier");
            };
            let redirect_uri = request.redirect_uri.as_deref();
            OAuthGrant::exchange_code(&auth_db, code, client_id, redirect_uri, verifier, resource)
                .await
        }
        Some("refresh_token") => {
            let Some(token) = request.refresh_token.as_deref() else {
                return missing("refresh_token");
            };
            refresh(&db, &auth_db, token, client_id, resource).await
        }
        Some(_) => {
            return bad_request(
                "unsupported_grant_type",
                "grant_type must be authorization_code or refresh_token",
            );
        }
        None => return missing("grant_type"),
    };
    match result {
        Ok(tokens) => token_response(tokens),
        Err(GrantError::Invalid(message)) => bad_request("invalid_grant", message),
        Err(GrantError::WrongResource) => bad_request(
            "invalid_target",
            "resource is not the MCP server the user allowed",
        ),
        Err(GrantError::Database(error)) => server_error("Failed to issue tokens", error),
    }
}

/// Refresh, if the user still has access to the service's organization.
async fn refresh(
    db: &DatabasePool,
    auth_db: &DatabasePool,
    token: &str,
    client_id: &str,
    resource: Option<&str>,
) -> Result<Tokens, GrantError> {
    let grant = OAuthGrant::of_refresh_token(auth_db, token, client_id).await?;
    let access = Org::resolve_user_access(db, &grant.org_id, &grant.user_id)
        .await
        .map_err(|error| match error {
            hot::db::org::OrgError::Database(error) => GrantError::Database(error),
            _ => GrantError::Invalid("The user no longer has access"),
        })?;
    if !access.is_some_and(|access| access.runtime_allowed) {
        return Err(GrantError::Invalid("The user no longer has access"));
    }
    let tokens = OAuthGrant::refresh(auth_db, token, client_id, resource).await?;
    touch_client(auth_db, client_id).await;
    Ok(tokens)
}

fn token_response(tokens: Tokens) -> Response {
    let mut body = json!({
        "access_token": tokens.access_token,
        "token_type": "Bearer",
        "expires_in": tokens.expires_in,
        "scope": SCOPE,
    });
    if let Some(refresh_token) = tokens.refresh_token {
        body["refresh_token"] = refresh_token.into();
    }
    Json(body).into_response()
}

#[derive(Debug, Default, Deserialize)]
pub struct RevokeRequest {
    token: Option<String>,
    client_id: Option<String>,
}

/// `POST /oauth/revoke` (RFC 7009)
pub async fn revoke_handler(
    State(db): State<Arc<DatabasePool>>,
    form: Result<Form<RevokeRequest>, FormRejection>,
) -> Response {
    let Ok(Form(RevokeRequest {
        token: Some(token),
        client_id: Some(client_id),
    })) = form
    else {
        return bad_request("invalid_request", "token and client_id are required");
    };
    match OAuthGrant::revoke_token(&authentication(&db), &token, &client_id).await {
        Ok(()) => Json(json!({})).into_response(),
        Err(error) => server_error("Failed to revoke an OAuth token", error),
    }
}

/// `POST /oauth/register` (RFC 7591), for clients without a published document.
pub(crate) async fn register_handler(
    State(db): State<Arc<DatabasePool>>,
    Extension(conf): Extension<Val>,
    body: Result<Json<ClientMetadata>, JsonRejection>,
) -> Response {
    let Ok(Json(metadata)) = body else {
        return bad_request("invalid_client_metadata", "The body must be a JSON object");
    };
    // The name is only shown to the user, so its absence is no reason to fail.
    let name = metadata
        .name()
        .unwrap_or_else(|_| "Unnamed app".to_string());
    let redirect_uris = match metadata.usable_redirect_uris() {
        Ok(redirect_uris) => redirect_uris,
        Err(message) => return bad_request("invalid_redirect_uri", message),
    };
    if let Err(retry_after) = rate_limit::check_oauth_register(&conf) {
        let mut response = oauth_error(
            StatusCode::TOO_MANY_REQUESTS,
            "temporarily_unavailable",
            "Too many registrations, try again later",
        );
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(retry_after));
        return response;
    }
    let refreshable = metadata.refreshable();
    match OAuthClient::register(&authentication(&db), &name, &redirect_uris, refreshable).await {
        Ok(client) => {
            let mut grant_types = vec!["authorization_code"];
            if refreshable {
                grant_types.push("refresh_token");
            }
            // What Hot registered, which can be less than what was asked.
            let body = json!({
                "client_id": client.client_id,
                "client_id_issued_at": client.created_at.timestamp(),
                "client_name": client.name,
                "redirect_uris": client.redirect_uris.0,
                "grant_types": grant_types,
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
                "scope": SCOPE,
            });
            (StatusCode::CREATED, Json(body)).into_response()
        }
        Err(error) => server_error("Failed to register an OAuth client", error),
    }
}

// ============================================================================
// Connected apps
// ============================================================================

fn as_user(db: &DatabasePool, session: &Session) -> DatabasePool {
    db.with_scope(DatabaseScope::User {
        user_id: session.user.user_id,
    })
}

/// `GET /account/apps`: the apps the user allowed.
pub async fn connected_apps_handler(
    State(db): State<Arc<DatabasePool>>,
    Extension(conf): Extension<Val>,
    Extension(session): Extension<Session>,
) -> Result<Html<String>, (StatusCode, String)> {
    let grants = OAuthGrant::list_active_by_user(&as_user(&db, &session), &session.user.user_id)
        .await
        .map_err(|error| {
            tracing::error!("Failed to list connected apps: {error}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to list connected apps".to_string(),
            )
        })?;
    AccountApps {
        title: "Connected apps",
        billing_enabled: hot::product::billing_enabled(&conf),
        page_context: PrivatePageContext::new("account", &session),
        grants: &grants,
    }
    .render()
    .map(Html)
    .map_err(|error| super::internal_error("Failed to display this page", error))
}

/// `POST /account/apps/{grant_id}/disconnect`
pub async fn disconnect_app_handler(
    State(db): State<Arc<DatabasePool>>,
    Extension(session): Extension<Session>,
    Path(grant_id): Path<Uuid>,
) -> Result<Redirect, (StatusCode, String)> {
    let db = as_user(&db, &session);
    match OAuthGrant::revoke_by_user(&db, &session.user.user_id, &grant_id).await {
        // Already gone is what the user wanted.
        Ok(_) => Ok(Redirect::to("/account/apps")),
        Err(error) => {
            tracing::error!("Failed to disconnect an app: {error}");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to disconnect the app".to_string(),
            ))
        }
    }
}
