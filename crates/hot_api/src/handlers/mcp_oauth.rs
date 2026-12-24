//! MCP services as OAuth protected resources.
//!
//! A tool whose `auth` names an identity provider takes that provider's access
//! tokens. Clients find the provider through the service's Protected Resource
//! Metadata (RFC 9728), which every 401 and scope challenge points at.

use super::mcp::{McpContext, McpRouteSource};
use crate::ApiStateData;
use crate::auth::bearer_challenge;
use crate::domain_resolver::ResolvedDomain;
use crate::models::ApiErrorResponse;
use crate::oauth::issuer::{self, AccessToken, TokenError};
use crate::rate_limit::{self, PublicRateLimitMode};
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use hot::db::mcp_tool::McpTool;
use hot::mcp_auth::{McpAuth, McpOAuth};
use hot::outbound::DestinationPolicy;
use hot::val::Val;
use serde_json::json;

const METADATA_PATH: &str = "/.well-known/oauth-protected-resource";

/// The addresses of one MCP service.
pub(super) struct Resource {
    /// The MCP URL, which is also the audience of tokens for the service.
    pub url: String,
    pub metadata_url: String,
}

impl Resource {
    /// Built from configuration and the resolved route, never from the `Host`
    /// header: the URL decides which tokens are accepted.
    fn new(ctx: &McpContext, conf: &Val) -> Self {
        let base = match &ctx.custom_domain {
            Some(domain) => format!("https://{domain}"),
            None => hot::env::api_url(conf),
        };
        let base = base.trim_end_matches('/');
        let path = &ctx.path;
        Self {
            url: format!("{base}{path}"),
            metadata_url: format!("{base}{METADATA_PATH}{path}"),
        }
    }

    fn challenge(&self, error: Option<(&str, &str)>, scopes: &[String]) -> HeaderValue {
        let scope = scopes.join(" ");
        let mut params = Vec::new();
        if let Some((error, description)) = error {
            params.push(("error", error));
            params.push(("error_description", description));
        }
        if !scope.is_empty() {
            params.push(("scope", scope.as_str()));
        }
        params.push(("resource_metadata", self.metadata_url.as_str()));
        bearer_challenge(&params)
    }
}

fn challenged(status: StatusCode, message: &str, challenge: HeaderValue) -> Response {
    let code = match status {
        StatusCode::UNAUTHORIZED => "unauthorized",
        _ => "forbidden",
    };
    let mut response = (status, Json(ApiErrorResponse::new(code, message))).into_response();
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, challenge);
    response
}

/// The distinct identity provider settings of a service's tools.
fn settings(tools: &[McpTool]) -> Vec<McpOAuth> {
    let mut settings: Vec<McpOAuth> = Vec::new();
    for tool in tools {
        if let McpAuth::OAuth(oauth) = tool.auth()
            && !settings.contains(&oauth)
        {
            settings.push(oauth);
        }
    }
    settings
}

fn all_scopes(settings: &[McpOAuth]) -> Vec<String> {
    let mut scopes: Vec<String> = Vec::new();
    for scope in settings.iter().flat_map(|setting| &setting.scopes) {
        if !scopes.contains(scope) {
            scopes.push(scope.clone());
        }
    }
    scopes
}

/// A caller an identity provider vouched for.
pub(super) struct TokenCaller {
    pub token: AccessToken,
    /// The settings that accept the token.
    accepted: Vec<McpOAuth>,
}

impl TokenCaller {
    /// Whether the token is for this kind of tool. It may still lack a scope.
    pub(super) fn reaches(&self, auth: &McpAuth) -> bool {
        match auth {
            McpAuth::None => true,
            McpAuth::Required => false,
            McpAuth::OAuth(oauth) => self.accepted.iter().any(|accepted| {
                accepted.issuer == oauth.issuer && accepted.audience == oauth.audience
            }),
        }
    }
}

/// Check a token against the settings that name its issuer.
async fn verify(
    ctx: &McpContext,
    conf: &Val,
    token: &str,
    settings: &[McpOAuth],
) -> Result<TokenCaller, Response> {
    let resource = Resource::new(ctx, conf);
    let policy = DestinationPolicy::for_identity_provider(conf);
    let issuer = issuer::unverified_issuer(token);
    let mut verified: Option<TokenCaller> = None;
    let mut failure = TokenError::Invalid("The access token is not from an accepted issuer");
    for setting in settings {
        if issuer.as_deref() != Some(setting.issuer.as_str()) {
            continue;
        }
        let audiences = match &setting.audience {
            Some(audience) => vec![audience.clone()],
            // Clients differ on whether the resource ends in a slash.
            None => vec![resource.url.clone(), format!("{}/", resource.url)],
        };
        match issuer::verify(token, &setting.issuer, &audiences, &policy).await {
            Ok(token) => verified
                .get_or_insert_with(|| TokenCaller {
                    token,
                    accepted: Vec::new(),
                })
                .accepted
                .push(setting.clone()),
            Err(error) => failure = error,
        }
    }
    if let Some(verified) = verified {
        return Ok(verified);
    }
    Err(match failure {
        TokenError::Invalid(message) => challenged(
            StatusCode::UNAUTHORIZED,
            message,
            resource.challenge(Some(("invalid_token", message)), &all_scopes(settings)),
        ),
        TokenError::Unavailable(message) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiErrorResponse::new(
                "identity_provider_unavailable",
                message,
            )),
        )
            .into_response(),
    })
}

/// Who calls a service, for a request that is not about one tool.
///
/// Without a credential, a service answers as long as someone could use it that
/// way. One with an identity provider and no public tool asks the client to
/// sign in, which is what makes clients offer it when they connect.
pub(super) async fn service_caller(
    ctx: &McpContext,
    conf: &Val,
    token: Option<&str>,
    tools: &[McpTool],
) -> Result<Option<TokenCaller>, Response> {
    if ctx.auth.is_some() {
        return Ok(None);
    }
    let settings = settings(tools);
    if let Some(token) = token {
        return verify(ctx, conf, token, &settings).await.map(Some);
    }
    if settings.is_empty() || tools.iter().any(McpTool::is_public) {
        return Ok(None);
    }
    Err(challenged(
        StatusCode::UNAUTHORIZED,
        "Sign in to use this MCP server",
        Resource::new(ctx, conf).challenge(None, &all_scopes(&settings)),
    ))
}

/// Check that an access token may call `tool`.
pub(super) async fn tool_caller(
    db: &hot::db::DatabasePool,
    ctx: &McpContext,
    conf: &Val,
    token: &str,
    tool: &McpTool,
) -> Result<TokenCaller, Response> {
    let auth = tool.auth();
    let settings = match &auth {
        McpAuth::OAuth(oauth) => vec![oauth.clone()],
        // The token was made for other tools of the service.
        _ => settings(&service_tools(db, ctx).await?),
    };
    let caller = verify(ctx, conf, token, &settings).await?;
    match &auth {
        McpAuth::None => Ok(caller),
        McpAuth::Required => Err((
            StatusCode::FORBIDDEN,
            Json(ApiErrorResponse::new(
                "forbidden",
                format!(
                    "Tool '{}' takes a Hot credential, not an access token",
                    tool.name
                ),
            )),
        )
            .into_response()),
        McpAuth::OAuth(oauth) => {
            let missing: Vec<&str> = oauth
                .scopes
                .iter()
                .filter(|scope| !caller.token.scopes.contains(scope))
                .map(String::as_str)
                .collect();
            if missing.is_empty() {
                return Ok(caller);
            }
            let message = format!(
                "The access token lacks a scope tool '{}' needs: {}",
                tool.name,
                missing.join(" ")
            );
            Err(challenged(
                StatusCode::FORBIDDEN,
                &message,
                Resource::new(ctx, conf)
                    .challenge(Some(("insufficient_scope", &message)), &oauth.scopes),
            ))
        }
    }
}

/// The answer to a call without a credential, for a tool that needs one.
pub(super) fn sign_in(ctx: &McpContext, conf: &Val, tool: &McpTool) -> Response {
    let message = format!(
        "Tool '{}' requires authentication. Provide Authorization: Bearer <token>",
        tool.name
    );
    let challenge = match tool.auth() {
        McpAuth::OAuth(oauth) => Resource::new(ctx, conf).challenge(None, &oauth.scopes),
        _ => bearer_challenge(&[]),
    };
    challenged(StatusCode::UNAUTHORIZED, &message, challenge)
}

pub(super) async fn service_tools(
    db: &hot::db::DatabasePool,
    ctx: &McpContext,
) -> Result<Vec<McpTool>, Response> {
    McpTool::get_mcp_tools_by_env_and_service(db, &ctx.env.env_id, &ctx.service)
        .await
        .map_err(|error| {
            tracing::error!("Failed to get MCP tools: {}", error);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiErrorResponse::internal_error(&error.to_string())),
            )
                .into_response()
        })
}

/// How a tool may be called, in the form ChatGPT reads from a tool's `_meta`.
pub(super) fn security_schemes(auth: &McpAuth) -> Option<serde_json::Value> {
    match auth {
        McpAuth::Required => None,
        McpAuth::None => Some(json!([{"type": "noauth"}])),
        McpAuth::OAuth(oauth) => Some(json!([{"type": "oauth2", "scopes": oauth.scopes}])),
    }
}

/// `GET /.well-known/oauth-protected-resource/mcp/{org}/{env}/{service}`
pub(crate) async fn metadata_handler(
    State(state): State<ApiStateData>,
    resolved: Option<Extension<ResolvedDomain>>,
    Path((org_slug, env_name, service)): Path<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let source = McpRouteSource::Path {
        resolved: resolved.map(|extension| extension.0),
        org_slug,
        env_name,
        service,
    };
    metadata(state, source, method, &headers).await
}

/// `GET /.well-known/oauth-protected-resource/mcp/{service}` on a custom domain
pub(crate) async fn metadata_handler_domain(
    State(state): State<ApiStateData>,
    resolved: Option<Extension<ResolvedDomain>>,
    Path(service): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Some(Extension(resolved)) = resolved else {
        return no_metadata();
    };
    let source = McpRouteSource::Domain { resolved, service };
    metadata(state, source, method, &headers).await
}

fn no_metadata() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ApiErrorResponse::not_found("Protected resource metadata")),
    )
        .into_response()
}

async fn metadata(
    (db, _storage, conf, _pubsub): ApiStateData,
    source: McpRouteSource,
    method: Method,
    headers: &HeaderMap,
) -> Response {
    const METHODS: HeaderValue = HeaderValue::from_static("GET, HEAD, OPTIONS");
    // Clients that run in a browser read this from their own origin.
    let any_origin = (
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    if method == Method::OPTIONS {
        let mut response = (
            StatusCode::NO_CONTENT,
            [any_origin, (header::ACCESS_CONTROL_ALLOW_METHODS, METHODS)],
        )
            .into_response();
        if let Some(requested) = headers.get(header::ACCESS_CONTROL_REQUEST_HEADERS) {
            let headers = response.headers_mut();
            headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, requested.clone());
            headers.insert(
                header::VARY,
                HeaderValue::from_static("access-control-request-headers"),
            );
        }
        return response;
    }
    if method != Method::GET && method != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [any_origin, (header::ALLOW, METHODS)],
        )
            .into_response();
    }

    let body = async {
        let ctx = source
            .resolve(&db, None)
            .await
            .map_err(IntoResponse::into_response)?;
        let db = db.with_scope(hot::db::DatabaseScope::Environment {
            org_id: ctx.org.org_id,
            env_id: ctx.env.env_id,
        });
        rate_limit::check_org_rate_limit(
            &db,
            &conf,
            &ctx.org.org_id,
            PublicRateLimitMode::from_conf(&conf),
            "mcp-metadata",
        )
        .await
        .map_err(rate_limit::rate_limit_response)?;
        let settings = settings(&service_tools(&db, &ctx).await?);
        if settings.is_empty() {
            return Err(no_metadata());
        }
        let mut issuers: Vec<&str> = Vec::new();
        for setting in &settings {
            if !issuers.contains(&setting.issuer.as_str()) {
                issuers.push(&setting.issuer);
            }
        }
        let mut body = json!({
            "resource": Resource::new(&ctx, &conf).url,
            "resource_name": ctx.service,
            "authorization_servers": issuers,
            "bearer_methods_supported": ["header"],
        });
        let scopes = all_scopes(&settings);
        if !scopes.is_empty() {
            body["scopes_supported"] = json!(scopes);
        }
        Ok(Json(body).into_response())
    };
    let mut response = body.await.unwrap_or_else(|response| response);
    response.headers_mut().insert(any_origin.0, any_origin.1);
    response
}

#[cfg(test)]
mod tests {
    use super::super::mcp::tests::{
        AuthTestContext, bearer_header, call_mcp, make_auth_test_context, make_jsonrpc,
        response_json,
    };
    use super::*;
    use crate::oauth::issuer::tests::{TestIssuer, TestKey};
    use serde_json::Value as JsonValue;

    const RESOURCE: &str = "http://localhost:4681/mcp/local/development/billing";
    const METADATA: &str =
        "http://localhost:4681/.well-known/oauth-protected-resource/mcp/local/development/billing";

    /// A `billing` service with one tool for each `(name, auth)`.
    async fn billing(tools: &[(&str, JsonValue)]) -> AuthTestContext {
        let mut ctx = make_auth_test_context().await;
        ctx.service = "billing".to_string();
        let db = &ctx.state.0;
        let org = hot::db::org::Org::get_org_by_slug(db, &ctx.org_slug)
            .await
            .unwrap();
        let env = hot::db::Env::get_env_by_org_and_name(db, &org.org_id, &ctx.env_name)
            .await
            .unwrap();
        let build_id = McpTool::get_mcp_tools_by_env_and_service(db, &env.env_id, "weather")
            .await
            .unwrap()[0]
            .build_id;
        for (name, auth) in tools {
            let mode = match auth {
                JsonValue::String(mode) => mode.as_str(),
                _ => "oauth",
            };
            let tool: Val = serde_json::from_value(json!({
                "ns": "::billing", "var": name, "name": name, "auth_mode": mode,
                "meta": {"mcp": {"service": "billing", "auth": auth}},
            }))
            .unwrap();
            McpTool::insert_mcp_tool_from_val(db, &build_id, "billing", &tool)
                .await
                .unwrap();
        }
        ctx
    }

    struct Reply {
        status: StatusCode,
        challenge: String,
        body: JsonValue,
    }

    async fn reply(response: Response) -> Reply {
        let challenge = response
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .map_or(String::new(), |value| value.to_str().unwrap().to_string());
        Reply {
            status: response.status(),
            challenge,
            body: response_json(response).await,
        }
    }

    async fn list(ctx: &AuthTestContext, headers: HeaderMap) -> Reply {
        reply(call_mcp(ctx, headers, make_jsonrpc("tools/list", None)).await).await
    }

    async fn call(ctx: &AuthTestContext, headers: HeaderMap, tool: &str) -> Reply {
        let params = json!({"name": tool, "arguments": {}});
        reply(call_mcp(ctx, headers, make_jsonrpc("tools/call", Some(params))).await).await
    }

    fn names(reply: &Reply) -> Vec<&str> {
        reply.body["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect()
    }

    async fn get_metadata(ctx: &AuthTestContext, service: &str, method: Method) -> Response {
        metadata_handler(
            State(ctx.state.clone()),
            None,
            Path((
                ctx.org_slug.clone(),
                ctx.env_name.clone(),
                service.to_string(),
            )),
            method,
            HeaderMap::new(),
        )
        .await
    }

    #[tokio::test]
    async fn a_service_with_only_oauth_tools_asks_clients_to_sign_in() {
        let key = TestKey::new("k1");
        let issuer = TestIssuer::start(&[&key]).await;
        let ctx = billing(&[
            (
                "read",
                json!({"issuer": issuer.url, "scopes": ["invoices:read"]}),
            ),
            (
                "write",
                json!({"issuer": issuer.url, "scopes": ["invoices:write", "invoices:read"]}),
            ),
        ])
        .await;

        // Every request a client may open with.
        for method in ["initialize", "tools/list"] {
            let reply =
                reply(call_mcp(&ctx, HeaderMap::new(), make_jsonrpc(method, None)).await).await;
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{method}");
            assert_eq!(
                reply.challenge,
                format!(
                    "Bearer realm=\"hot\", scope=\"invoices:read invoices:write\", resource_metadata=\"{METADATA}\""
                )
            );
        }

        let reply = call(&ctx, HeaderMap::new(), "no-such-tool").await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);

        let token = key.sign(&issuer.claims(RESOURCE));
        let reply = call(&ctx, bearer_header(&token), "no-such-tool").await;
        assert_eq!(
            reply.body["error"]["message"],
            "Tool not found: no-such-tool"
        );
        let reply = list(&ctx, bearer_header(&token)).await;
        assert_eq!(names(&reply), ["read", "write"]);
        assert_eq!(
            reply.body["result"]["tools"][0]["_meta"]["securitySchemes"],
            json!([{"type": "oauth2", "scopes": ["invoices:read"]}])
        );
        // A Hot credential still works.
        assert_eq!(
            names(&list(&ctx, bearer_header(&ctx.api_key_token)).await),
            ["read", "write"]
        );

        // A token this service cannot accept is refused from the first request on.
        let mut claims = issuer.claims("http://localhost:4681/mcp/local/development/other");
        let elsewhere = key.sign(&claims);
        claims["aud"] = json!(RESOURCE);
        claims["exp"] = json!(1);
        let expired = key.sign(&claims);
        for token in [elsewhere, expired] {
            for method in ["initialize", "tools/list"] {
                let response =
                    call_mcp(&ctx, bearer_header(&token), make_jsonrpc(method, None)).await;
                let reply = super::tests::reply(response).await;
                assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
                assert!(reply.challenge.contains("error=\"invalid_token\""));
                assert!(reply.challenge.contains(METADATA));
            }
        }
    }

    #[tokio::test]
    async fn a_mixed_service_challenges_the_tool_that_needs_it() {
        let key = TestKey::new("k1");
        let issuer = TestIssuer::start(&[&key]).await;
        let ctx = billing(&[
            ("open", json!("none")),
            ("hot-only", json!("required")),
            (
                "read",
                json!({"issuer": issuer.url, "scopes": ["invoices:read"]}),
            ),
            ("admin", json!({"issuer": issuer.url, "scopes": ["admin"]})),
        ])
        .await;

        let mut listed = list(&ctx, HeaderMap::new()).await;
        listed.body["result"]["tools"]
            .as_array_mut()
            .unwrap()
            .sort_by_key(|tool| tool["name"].to_string());
        assert_eq!(names(&listed), ["admin", "hot-only", "open", "read"]);

        let reply = call(&ctx, HeaderMap::new(), "read").await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert!(reply.challenge.contains("scope=\"invoices:read\""));
        assert!(!reply.challenge.contains("error="));
        let reply = call(&ctx, HeaderMap::new(), "hot-only").await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert!(!reply.challenge.contains("resource_metadata"));

        let token = key.sign(&issuer.claims(RESOURCE));
        let mut listed = list(&ctx, bearer_header(&token)).await;
        listed.body["result"]["tools"]
            .as_array_mut()
            .unwrap()
            .sort_by_key(|tool| tool["name"].to_string());
        assert_eq!(names(&listed), ["admin", "open", "read"]);

        let reply = call(&ctx, bearer_header(&token), "admin").await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN);
        assert!(reply.challenge.contains("error=\"insufficient_scope\""));
        assert!(reply.challenge.contains("scope=\"admin\""));
        assert!(reply.challenge.contains(METADATA));

        // Signing in again would not help, so nothing asks for it.
        let reply = call(&ctx, bearer_header(&token), "hot-only").await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN);
        assert!(!reply.challenge.contains("insufficient_scope"));

        // A public tool does not make a bad token good.
        let forged = TestKey::new("k1").sign(&issuer.claims(RESOURCE));
        for tool in ["open", "read"] {
            let reply = call(&ctx, bearer_header(&forged), tool).await;
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{tool}");
            assert!(reply.challenge.contains("error=\"invalid_token\""));
        }
    }

    /// A client opens this stream when it has connected. A 401 would make it
    /// sign in again, every time.
    #[tokio::test]
    async fn a_signed_in_client_is_told_there_is_no_event_stream() {
        let ctx = billing(&[]).await;
        let get = |headers: HeaderMap| {
            super::super::mcp::mcp_sse_handler_route(
                State(ctx.state.clone()),
                None,
                None,
                Path((
                    ctx.org_slug.clone(),
                    ctx.env_name.clone(),
                    ctx.service.clone(),
                )),
                headers,
            )
        };
        let mut versioned = HeaderMap::new();
        versioned.insert(
            "mcp-protocol-version",
            HeaderValue::from_static("2025-11-25"),
        );
        for headers in [bearer_header("a.b.c"), versioned] {
            let response = get(headers).await;
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(response.headers()["allow"], "POST");
        }
        // An HTTP+SSE client that connects.
        assert_eq!(
            get(HeaderMap::new()).await.status(),
            StatusCode::UNAUTHORIZED
        );
        let response = get(bearer_header(&ctx.api_key_token)).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_configured_audience_replaces_the_url() {
        let key = TestKey::new("k1");
        let issuer = TestIssuer::start(&[&key]).await;
        let ctx = billing(&[(
            "read",
            json!({"issuer": issuer.url, "scopes": [], "audience": "billing-api"}),
        )])
        .await;
        let token = key.sign(&issuer.claims("billing-api"));
        assert_eq!(names(&list(&ctx, bearer_header(&token)).await), ["read"]);
        let token = key.sign(&issuer.claims(RESOURCE));
        assert_eq!(
            list(&ctx, bearer_header(&token)).await.status,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn an_access_token_is_nothing_to_a_service_without_a_provider() {
        let key = TestKey::new("k1");
        let issuer = TestIssuer::start(&[&key]).await;
        let mut ctx = billing(&[]).await;
        ctx.service = "weather".to_string();
        let token = key.sign(&issuer.claims(RESOURCE));
        for reply in [
            list(&ctx, bearer_header(&token)).await,
            call(&ctx, bearer_header(&token), "get-forecast").await,
            call(&ctx, bearer_header(&token), "get-alerts").await,
        ] {
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test]
    async fn metadata_names_the_providers_of_a_service() {
        let ctx = billing(&[
            ("open", json!("none")),
            (
                "read",
                json!({"issuer": "https://auth.example.com/", "scopes": ["invoices:read"]}),
            ),
        ])
        .await;
        let response = get_metadata(&ctx, "billing", Method::GET).await;
        assert_eq!(response.headers()["access-control-allow-origin"], "*");
        assert_eq!(
            response_json(response).await,
            json!({
                "resource": RESOURCE,
                "resource_name": "billing",
                "authorization_servers": ["https://auth.example.com/"],
                "bearer_methods_supported": ["header"],
                "scopes_supported": ["invoices:read"],
            })
        );
        for (service, method, status) in [
            ("weather", Method::GET, StatusCode::NOT_FOUND),
            ("billing", Method::OPTIONS, StatusCode::NO_CONTENT),
            ("billing", Method::POST, StatusCode::METHOD_NOT_ALLOWED),
        ] {
            let response = get_metadata(&ctx, service, method).await;
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()["access-control-allow-origin"], "*");
        }
    }
}
