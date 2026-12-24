//! Shared request building and secret hashing for MCP and webhook handlers.
//!
//! Both MCP tools and webhook endpoints construct an `::hot::http/HttpRequest` value
//! that is injected as the `hot.request` context variable. This module provides the
//! unified builder and secret-masking helpers.

use ahash::AHashSet;
use axum::http::HeaderMap;
use hot::val::Val;
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

use crate::auth::AuthContext;
use crate::client_ip::ClientIp;

/// Headers whose values are always treated as secrets and masked in logs.
/// Lowercased to match axum's HeaderMap key normalization.
pub const SENSITIVE_HEADERS: &[&str] = &[
    "authorization",
    "cookie",
    "proxy-authorization",
    "set-cookie",
];

/// Placeholder stored in persisted event rows in place of redacted credentials.
pub const REDACTED_VALUE: &str = "[redacted]";

fn is_sensitive_header(name: &str, extra_secret_headers: &[String]) -> bool {
    SENSITIVE_HEADERS
        .iter()
        .any(|h| h.eq_ignore_ascii_case(name))
        || extra_secret_headers
            .iter()
            .any(|h| h.eq_ignore_ascii_case(name))
}

/// Compute secret value hashes for only the sensitive parts of a request Val.
///
/// Instead of hashing every leaf (which masks innocuous values like "POST"),
/// this only hashes:
/// - The entire `auth` subtree (API key details, service key metadata, etc.)
/// - Values of headers in SENSITIVE_HEADERS or the user-declared `extra_secret_headers`
pub fn hash_sensitive_request_fields(
    request_val: &Val,
    extra_secret_headers: &[String],
) -> AHashSet<u64> {
    use hot::lang::hot::ctx::hash_secret_value_recursive;

    let mut hashes = AHashSet::new();

    let Val::Map(request_map) = request_val else {
        return hashes;
    };

    // Hash the entire auth subtree. An access token's identity is no secret, and
    // masking its many small claims would hide ordinary values.
    if let Some(auth_val) = request_map.get(&Val::from("auth"))
        && !matches!(auth_val, Val::Map(auth) if auth.contains_key(&Val::from("oauth")))
    {
        hash_secret_value_recursive(auth_val, &mut hashes);
    }

    // The original-url carries the webhook capability token verbatim
    // (URL-signing providers hash the exact configured URL); mask it in
    // run logs like any other secret.
    if let Some(original_url) = request_map.get(&Val::from(hot::webhook_url::ORIGINAL_URL_KEY)) {
        hash_secret_value_recursive(original_url, &mut hashes);
    }

    // Hash only sensitive header values
    if let Some(Val::Map(headers_map)) = request_map.get(&Val::from("headers")) {
        for (key, value) in headers_map.iter() {
            if let Val::Str(key_str) = key {
                let k = key_str.as_ref();
                if is_sensitive_header(k, extra_secret_headers) {
                    hash_secret_value_recursive(value, &mut hashes);
                }
            }
        }
    }

    hashes
}

/// Headers carrying Hot's own authentication credentials when Hot authenticated
/// the incoming request (`auth.is_some()`). Because Hot already validated these
/// credentials and populated `req.auth`, handlers do not need the raw token or
/// cookie and they must never be persisted to Postgres `event.event_data`.
const HOT_AUTH_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
];

/// Clone `event_data` (a `hot:call` payload) before persisting it to the `event`
/// table:
/// - Always redacts webhook capability tokens in `original-url` (restored
///   transiently by `hot_worker` from the queue envelope).
/// - When `hot_authenticated` is `true`, redacts Hot's own authentication
///   headers (`authorization`, `proxy-authorization`, `cookie`, `set-cookie`)
///   so `hot_*` API keys, service keys, and session tokens are never persisted
///   to Postgres.
/// - Preserves endpoint-declared `extra_secret_headers` and
///   `auth.service-key.meta` in Postgres so `hot_worker` (which hydrates from
///   DB on thin queue envelopes) can still deliver them to handlers, while
///   recording `extra_secret_headers` names under `_hot_secret_headers` so
///   `/v1/events` and dashboard reads redact them before returning responses.
pub fn redact_event_data_for_persistence(
    event_data: &Val,
    hot_authenticated: bool,
    extra_secret_headers: &[String],
) -> Val {
    let mut out = hot::webhook_url::redact_event_data_original_urls(event_data);
    let Val::Map(map) = &mut out else {
        return out;
    };
    let map = Arc::make_mut(map);
    if !extra_secret_headers.is_empty() {
        let names = extra_secret_headers
            .iter()
            .map(|h| Val::from(h.as_str()))
            .collect();
        map.insert(
            Val::from(hot::webhook_url::SECRET_HEADERS_META_KEY),
            Val::vec(names),
        );
    }
    if hot_authenticated {
        if let Some(Val::Vec(args)) = map.get_mut(&Val::from("args")) {
            for arg in Arc::make_mut(args).iter_mut() {
                if is_http_request_val(arg) {
                    redact_hot_auth_headers(arg);
                }
            }
        }
        if let Some(caller) = map.get_mut(&Val::from("caller")) {
            redact_hot_auth_headers(caller);
        }
    }
    out
}

fn is_http_request_val(value: &Val) -> bool {
    matches!(
        value,
        Val::Map(map)
            if map.get(&Val::from("$type")) == Some(&Val::from("::hot::http/HttpRequest"))
    )
}

fn redact_hot_auth_headers(request: &mut Val) {
    let Val::Map(request_map) = request else {
        return;
    };
    let request_map = Arc::make_mut(request_map);

    if let Some(Val::Map(headers_map)) = request_map.get_mut(&Val::from("headers")) {
        let headers_map = Arc::make_mut(headers_map);
        for (key, value) in headers_map.iter_mut() {
            if let Val::Str(key_str) = key
                && HOT_AUTH_HEADERS
                    .iter()
                    .any(|h| h.eq_ignore_ascii_case(key_str.as_ref()))
            {
                *value = Val::from(REDACTED_VALUE);
            }
        }
    }
}

/// Build the event data Val for a hot:call event.
///
/// The structure must match what `call-event-handler` in hot-std expects:
///   `event.data.fn` - the fully qualified function name
///   `event.data.args` - a Vec of positional arguments
///   `event.data.caller` - (optional) caller identity for `hot.request` ctx injection
pub fn build_call_event_data(function_name: &str, args: Val, caller: Option<Val>) -> Val {
    let mut event_data = hot::val!({
        "fn": function_name.to_string(),
        "args": args
    });
    if let Some(caller_val) = caller
        && let Val::Map(ref mut map) = event_data
    {
        Arc::make_mut(map).insert(Val::from("caller"), caller_val);
    }
    event_data
}

/// Persist the endpoint-selected build alongside call data so workers can
/// authenticate exact-build routing against the database copy of the event.
pub fn bind_call_event_to_build(event_data: &mut Val, build_id: Uuid) {
    if let Val::Map(map) = event_data {
        Arc::make_mut(map).insert(
            Val::from("_hot_target_build_id"),
            Val::from(build_id.to_string()),
        );
    }
}

/// Read a proxy/forwarding header and return the first comma-separated value,
/// trimmed, or None when the header is absent or empty. Multi-proxy chains
/// append values; the first is the client-facing one.
pub fn first_forwarded_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').next().unwrap_or("").trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Optional body content for the request builder.
/// Webhooks provide body/body-raw; MCP does not.
/// `body_bytes` carries the verbatim wire bytes only when they are not valid
/// UTF-8 — in that case `body_raw` is lossy and signature verification needs
/// the real bytes.
pub struct RequestBody {
    pub body: Val,
    pub body_raw: String,
    pub body_bytes: Option<Vec<u8>>,
}

/// Build an `::hot::http/HttpRequest` typed Val from HTTP request components.
///
/// Used by both MCP and webhook handlers to construct a unified request value.
/// The result is injected as the `hot.request` context variable (via the `caller`
/// field in event data) and, for webhooks, also used as the function argument.
///
/// Structure:
/// ```text
/// {
///   $type: "::hot::http/HttpRequest",
///   method: "POST",
///   url: "/mcp/org/env/service",
///   original-url: "https://...", // webhooks only: the URL as the caller requested it,
///                                // pre-rewrite, token and query intact (signature verification)
///   headers: { "content-type": "application/json", ... },
///   query: { ... },
///   body: { ... },            // webhooks only
///   body-raw: "...",          // webhooks only
///   body-bytes: Bytes,        // webhooks only, and only when the body is not valid UTF-8
///   ip: "1.2.3.4",           // from proxy headers
///   auth: {                   // present only if authenticated
///     type: "service-key" | "api-key" | "session" | "oauth",
///     service-key: { id: "...", name: "...", meta: { ... } },
///     oauth: { ... }          // MCP only, see `insert_access_token_identity`
///   }
/// }
/// ```
#[allow(clippy::too_many_arguments)]
pub fn build_request_val(
    method: &str,
    url_path: &str,
    original_url: Option<&str>,
    headers: &HeaderMap,
    client_ip: Option<&ClientIp>,
    query_params: &HashMap<String, String>,
    body: Option<RequestBody>,
    auth: Option<&(AuthContext, hot::db::api_key::ApiKey)>,
    org_id: &Uuid,
) -> Val {
    let mut request_val = hot::val!({
        "$type": "::hot::http/HttpRequest",
        "method": method.to_string(),
        "url": url_path.to_string()
    });

    let Val::Map(ref mut request_map) = request_val else {
        return request_val;
    };
    let request_map = Arc::make_mut(request_map);

    // Providers like Twilio and HubSpot sign the exact URL they were configured
    // with; `url` is a rewritten internal path, so verifiers need this instead.
    if let Some(original_url) = original_url {
        request_map.insert(
            Val::from("original-url"),
            Val::from(original_url.to_string()),
        );
    }

    // Headers (keys are already lowercase in axum's HeaderMap)
    let mut headers_val = hot::val!({});
    if let Val::Map(ref mut headers_map) = headers_val {
        let headers_map = Arc::make_mut(headers_map);
        for (key, value) in headers.iter() {
            if let Ok(v) = value.to_str() {
                headers_map.insert(
                    Val::from(key.as_str().to_string()),
                    Val::from(v.to_string()),
                );
            }
        }
    }
    request_map.insert(Val::from("headers"), headers_val);

    // Query params
    let mut query_val = hot::val!({});
    if let Val::Map(ref mut query_map) = query_val {
        let query_map = Arc::make_mut(query_map);
        for (key, value) in query_params.iter() {
            query_map.insert(Val::from(key.clone()), Val::from(value.clone()));
        }
    }
    request_map.insert(Val::from("query"), query_val);

    // Body (webhooks only)
    if let Some(request_body) = body {
        request_map.insert(Val::from("body"), request_body.body);
        request_map.insert(Val::from("body-raw"), Val::from(request_body.body_raw));
        if let Some(bytes) = request_body.body_bytes {
            request_map.insert(Val::from("body-bytes"), Val::bytes(bytes));
        }
    }

    if let Some(client_ip) = client_ip {
        request_map.insert(Val::from("ip"), Val::from(client_ip.0.clone()));
    }

    // Auth context (only if authenticated)
    if let Some((auth_ctx, _)) = auth {
        let auth_type = match auth_ctx {
            AuthContext::ApiKey(_) => "api-key",
            AuthContext::Session { .. } => "session",
            AuthContext::ServiceKey { .. } => "service-key",
        };

        let mut auth_val = hot::val!({
            "type": auth_type.to_string()
        });

        if let AuthContext::ServiceKey { service_key, .. } = auth_ctx {
            let mut ck_val = hot::val!({
                "id": service_key.service_key_id.to_string()
            });
            if let Some(ref name) = service_key.name
                && let Val::Map(ref mut ck_map) = ck_val
            {
                Arc::make_mut(ck_map).insert(Val::from("name"), Val::from(name.clone()));
            }

            if let Ok(encryption) =
                hot::context_encryption::ContextEncryption::from_env_or_existing_dev_key()
                && let Ok(Some(meta)) = service_key.get_decrypted_metadata(&encryption, org_id)
            {
                let meta_val: Val = serde_json::from_value(meta).unwrap_or(Val::Null);
                if let Val::Map(ref mut ck_map) = ck_val {
                    Arc::make_mut(ck_map).insert(Val::from("meta"), meta_val);
                }
            }

            if let Val::Map(ref mut auth_map) = auth_val {
                Arc::make_mut(auth_map).insert(Val::from("service-key"), ck_val);
            }
        }

        request_map.insert(Val::from("auth"), auth_val);
    }

    request_val
}

/// Record the caller an identity provider vouched for as the request's `auth`:
///
/// ```text
/// {
///   type: "oauth",
///   oauth: { issuer: "...", subject: "...", client-id: "...", scopes: [...], claims: {...} }
/// }
/// ```
///
/// The token itself is dropped: it was made for this MCP server, which must not
/// pass it on, and a function has no other use for it.
pub(crate) fn insert_access_token_identity(
    request: &mut Val,
    token: &crate::oauth::issuer::AccessToken,
) {
    let Val::Map(request) = request else {
        return;
    };
    let request = Arc::make_mut(request);
    if let Some(Val::Map(headers)) = request.get_mut(&Val::from("headers")) {
        Arc::make_mut(headers).shift_remove(&Val::from("authorization"));
    }
    let text = |value: &Option<String>| value.clone().map_or(Val::Null, Val::from);
    let scopes = token.scopes.iter().map(|scope| Val::from(scope.as_str()));
    request.insert(
        Val::from("auth"),
        hot::val!({
            "type": "oauth",
            "oauth": hot::val!({
                "issuer": token.issuer.clone(),
                "subject": text(&token.subject),
                "client-id": text(&token.client_id),
                "scopes": Val::vec(scopes.collect()),
                "claims": serde_json::from_value::<Val>(token.claims.clone()).unwrap_or(Val::Null)
            })
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;
    use hot::val::Val;
    use std::collections::HashMap;

    fn simple_request(headers: &HeaderMap, url: &str) -> Val {
        build_request_val(
            "POST",
            url,
            None,
            headers,
            None,
            &HashMap::new(),
            None,
            None,
            &Uuid::nil(),
        )
    }

    #[test]
    fn test_build_request_val_has_type_field() {
        let val = simple_request(&HeaderMap::new(), "/test");
        if let Val::Map(ref map) = val {
            assert_eq!(
                map.get(&Val::from("$type")),
                Some(&Val::from("::hot::http/HttpRequest")),
                "Must include fully qualified $type"
            );
        } else {
            panic!("Expected Map");
        }
    }

    #[test]
    fn an_access_token_becomes_an_identity_and_is_not_passed_on() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer a.b.c".parse().unwrap());
        headers.insert("x-tenant", "acme".parse().unwrap());
        let mut request = simple_request(&headers, "/mcp/acme/production/billing");
        insert_access_token_identity(
            &mut request,
            &crate::oauth::issuer::AccessToken {
                issuer: "https://auth.example.com/".into(),
                subject: Some("user-1".into()),
                client_id: None,
                scopes: vec!["invoices:read".into()],
                claims: serde_json::json!({"sub": "user-1", "org": {"id": 7}}),
                user_id: None,
            },
        );
        let json = serde_json::to_value(&request).unwrap();
        assert!(!json.to_string().contains("a.b.c"));
        assert_eq!(json["headers"], serde_json::json!({"x-tenant": "acme"}));
        assert_eq!(
            json["auth"],
            serde_json::json!({"type": "oauth", "oauth": {
                "issuer": "https://auth.example.com/",
                "subject": "user-1",
                "client-id": null,
                "scopes": ["invoices:read"],
                "claims": {"sub": "user-1", "org": {"id": 7}},
            }})
        );
        assert!(hash_sensitive_request_fields(&request, &[]).is_empty());
    }

    #[test]
    fn test_build_request_val_body_bytes() {
        let raw = vec![0xFF, 0x00, 0xFE];
        let body = RequestBody {
            body: Val::from(String::from_utf8_lossy(&raw).to_string()),
            body_raw: String::from_utf8_lossy(&raw).to_string(),
            body_bytes: Some(raw.clone()),
        };
        let val = build_request_val(
            "POST",
            "/test",
            None,
            &HeaderMap::new(),
            None,
            &HashMap::new(),
            Some(body),
            None,
            &Uuid::nil(),
        );
        if let Val::Map(ref map) = val {
            assert_eq!(map.get(&Val::from("body-bytes")), Some(&Val::bytes(raw)));
        } else {
            panic!("Expected Map");
        }

        // Absent for valid UTF-8 bodies
        let body = RequestBody {
            body: Val::from("hello"),
            body_raw: "hello".to_string(),
            body_bytes: None,
        };
        let val = build_request_val(
            "POST",
            "/test",
            None,
            &HeaderMap::new(),
            None,
            &HashMap::new(),
            Some(body),
            None,
            &Uuid::nil(),
        );
        if let Val::Map(ref map) = val {
            assert_eq!(map.get(&Val::from("body-bytes")), None);
        } else {
            panic!("Expected Map");
        }
    }

    #[test]
    fn test_build_request_val_original_url() {
        let full = "https://api.hot.dev/webhook/org/env/svc/path/abcdef123456?x=1";
        let val = build_request_val(
            "POST",
            "/webhook/org/env/svc/path",
            Some(full),
            &HeaderMap::new(),
            None,
            &HashMap::new(),
            None,
            None,
            &Uuid::nil(),
        );
        if let Val::Map(ref map) = val {
            assert_eq!(map.get(&Val::from("original-url")), Some(&Val::from(full)));
        } else {
            panic!("Expected Map");
        }

        // Absent when the ingress couldn't reconstruct it (never an empty string)
        let val = simple_request(&HeaderMap::new(), "/test");
        if let Val::Map(ref map) = val {
            assert_eq!(map.get(&Val::from("original-url")), None);
        } else {
            panic!("Expected Map");
        }
    }

    #[test]
    fn test_build_request_val_with_body() {
        let headers = HeaderMap::new();
        let body = RequestBody {
            body: Val::from("hello"),
            body_raw: "hello".to_string(),
            body_bytes: None,
        };
        let val = build_request_val(
            "POST",
            "/webhook/org/env/svc/path",
            None,
            &headers,
            None,
            &HashMap::new(),
            Some(body),
            None,
            &Uuid::nil(),
        );
        if let Val::Map(ref map) = val {
            assert_eq!(map.get(&Val::from("body")), Some(&Val::from("hello")));
            assert_eq!(map.get(&Val::from("body-raw")), Some(&Val::from("hello")));
        } else {
            panic!("Expected Map");
        }
    }

    #[test]
    fn test_build_request_val_without_body() {
        let val = simple_request(&HeaderMap::new(), "/mcp/org/env/svc");
        if let Val::Map(ref map) = val {
            assert!(
                map.get(&Val::from("body")).is_none(),
                "No body for MCP-style request"
            );
            assert!(
                map.get(&Val::from("body-raw")).is_none(),
                "No body-raw for MCP-style request"
            );
        } else {
            panic!("Expected Map");
        }
    }

    #[test]
    fn test_build_request_val_query_params() {
        let mut query = HashMap::new();
        query.insert("status".to_string(), "active".to_string());
        query.insert("page".to_string(), "2".to_string());

        let val = build_request_val(
            "GET",
            "/webhook/org/env/svc/path",
            None,
            &HeaderMap::new(),
            None,
            &query,
            None,
            None,
            &Uuid::nil(),
        );
        if let Val::Map(ref map) = val {
            assert_eq!(map.get(&Val::from("method")), Some(&Val::from("GET")));
            if let Some(Val::Map(q)) = map.get(&Val::from("query")) {
                assert_eq!(q.get(&Val::from("status")), Some(&Val::from("active")));
                assert_eq!(q.get(&Val::from("page")), Some(&Val::from("2")));
            } else {
                panic!("Expected query to be a Map");
            }
        }
    }

    #[test]
    fn test_build_request_val_uses_resolved_client_ip() {
        let client_ip = ClientIp("1.2.3.4".to_string());
        let val = build_request_val(
            "POST",
            "/test",
            None,
            &HeaderMap::new(),
            Some(&client_ip),
            &HashMap::new(),
            None,
            None,
            &Uuid::nil(),
        );
        if let Val::Map(ref map) = val {
            assert_eq!(
                map.get(&Val::from("ip")),
                Some(&Val::from("1.2.3.4")),
                "Should use the centrally resolved client IP"
            );
        }
    }

    #[test]
    fn test_build_call_event_data_with_caller() {
        let args = Val::vec(vec![Val::from("arg1")]);
        let caller = Val::from("caller-val");
        let event_data = build_call_event_data("::ns/fn", args, Some(caller));

        if let Val::Map(ref map) = event_data {
            assert!(map.get(&Val::from("fn")).is_some());
            assert!(map.get(&Val::from("args")).is_some());
            assert_eq!(
                map.get(&Val::from("caller")),
                Some(&Val::from("caller-val")),
                "Caller should be in event data"
            );
        } else {
            panic!("Expected Map");
        }
    }

    #[test]
    fn test_build_call_event_data_without_caller() {
        let args = Val::vec(vec![]);
        let event_data = build_call_event_data("::ns/fn", args, None);

        if let Val::Map(ref map) = event_data {
            assert!(
                map.get(&Val::from("caller")).is_none(),
                "No caller key when None"
            );
        }
    }

    #[test]
    fn test_bind_call_event_to_exact_build() {
        let build_id = Uuid::now_v7();
        let mut event_data = build_call_event_data("::ns/fn", Val::vec(vec![]), None);
        bind_call_event_to_build(&mut event_data, build_id);

        let Val::Map(map) = event_data else {
            panic!("Expected Map");
        };
        assert_eq!(
            map.get(&Val::from("_hot_target_build_id")),
            Some(&Val::from(build_id.to_string()))
        );
    }

    #[test]
    fn test_hash_sensitive_body_not_hashed() {
        let headers = HeaderMap::new();
        let body = RequestBody {
            body: Val::from("secret-body-content"),
            body_raw: "secret-body-content".to_string(),
            body_bytes: None,
        };
        let val = build_request_val(
            "POST",
            "/test",
            None,
            &headers,
            None,
            &HashMap::new(),
            Some(body),
            None,
            &Uuid::nil(),
        );
        let hashes = hash_sensitive_request_fields(&val, &[]);

        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        Val::from("secret-body-content").hash(&mut hasher);
        assert!(
            !hashes.contains(&hasher.finish()),
            "Body content should not be hashed as a secret"
        );
    }

    #[test]
    fn test_redact_event_data_for_persistence_strips_credentials_and_keeps_queue_copy() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer sk_live_secret".parse().unwrap());
        headers.insert("cookie", "session=super_secret_cookie".parse().unwrap());
        headers.insert("proxy-authorization", "Basic cHJveHk=".parse().unwrap());
        headers.insert("x-webhook-secret", "whsec_custom_123".parse().unwrap());
        headers.insert("content-type", "application/json".parse().unwrap());

        let mut request = build_request_val(
            "POST",
            "/webhook/org/env/svc/hook",
            Some("https://hooks.example.com/webhook/org/env/svc/hook/tok_cap123/"),
            &headers,
            None,
            &HashMap::new(),
            None,
            None,
            &Uuid::nil(),
        );
        if let Val::Map(ref mut map) = request {
            Arc::make_mut(map).insert(
                Val::from("auth"),
                hot::val!({
                    "type": "service-key",
                    "service-key": {
                        "id": "sk_1",
                        "name": "tenant-a",
                        "meta": {
                            "oauth_token": "tok_customer_secret",
                            "tenant_id": "t_1"
                        }
                    }
                }),
            );
        }

        // Webhook shape: HttpRequest in both args[0] and caller
        let queue_event_data = build_call_event_data(
            "::app/handle",
            Val::vec(vec![request.clone()]),
            Some(request),
        );
        let extra = vec!["X-Webhook-Secret".to_string()];
        let persisted = redact_event_data_for_persistence(&queue_event_data, true, &extra);

        let mut persisted_json = serde_json::to_value(persisted.to_hot_data_repr()).unwrap();
        let persisted_str = persisted_json.to_string();
        // Hot's own auth headers and webhook URL tokens are never persisted
        assert!(!persisted_str.contains("sk_live_secret"));
        assert!(!persisted_str.contains("super_secret_cookie"));
        assert!(!persisted_str.contains("cHJveHk="));
        assert!(!persisted_str.contains("tok_cap123"));
        // Handler-needed custom secret-headers & service-key.meta stay for worker hydration...
        assert_eq!(
            persisted_json["caller"]["headers"]["x-webhook-secret"],
            "whsec_custom_123"
        );
        assert_eq!(
            persisted_json["caller"]["auth"]["service-key"]["meta"]["oauth_token"],
            "tok_customer_secret"
        );

        // ...and are redacted when served via /v1/events or dashboard UI
        hot::webhook_url::redact_event_data_json_for_display(&mut persisted_json);
        let display_str = persisted_json.to_string();
        assert!(!display_str.contains("whsec_custom_123"));
        assert!(!display_str.contains("tok_customer_secret"));
        assert!(display_str.contains("application/json"));
        assert!(display_str.contains("tenant-a"));
        assert!(
            display_str.contains("https://hooks.example.com/webhook/org/env/svc/hook/[redacted]/")
        );

        for slot in [&persisted_json["args"][0], &persisted_json["caller"]] {
            assert_eq!(slot["headers"]["authorization"], "[redacted]");
            assert_eq!(slot["headers"]["cookie"], "[redacted]");
            assert_eq!(slot["headers"]["proxy-authorization"], "[redacted]");
            assert_eq!(slot["headers"]["x-webhook-secret"], "[redacted]");
            assert_eq!(slot["headers"]["content-type"], "application/json");
            assert!(slot["auth"]["service-key"].get("meta").is_none());
            assert_eq!(slot["auth"]["service-key"]["id"], "sk_1");
        }

        // Queue payload retains all raw credentials untouched
        let queue_json = serde_json::to_value(queue_event_data.to_hot_data_repr()).unwrap();
        assert_eq!(
            queue_json["caller"]["headers"]["authorization"],
            "Bearer sk_live_secret"
        );
        assert_eq!(
            queue_json["caller"]["headers"]["cookie"],
            "session=super_secret_cookie"
        );
        assert_eq!(
            queue_json["caller"]["headers"]["x-webhook-secret"],
            "whsec_custom_123"
        );
        assert_eq!(
            queue_json["caller"]["auth"]["service-key"]["meta"]["oauth_token"],
            "tok_customer_secret"
        );
    }

    #[test]
    fn test_redact_event_data_preserves_non_http_request_mcp_tool_args() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer mcp_secret".parse().unwrap());
        let caller = simple_request(&headers, "/mcp/org/env/svc");
        let tool_arg = hot::val!({
            "headers": {
                "authorization": "user-arg-value"
            }
        });
        let event_data =
            build_call_event_data("::app/tool", Val::vec(vec![tool_arg]), Some(caller));
        let persisted = redact_event_data_for_persistence(&event_data, true, &[]);
        let json = serde_json::to_value(persisted.to_hot_data_repr()).unwrap();
        assert_eq!(json["caller"]["headers"]["authorization"], "[redacted]");
        // Non-HttpRequest MCP tool argument is untouched
        assert_eq!(
            json["args"][0]["headers"]["authorization"],
            "user-arg-value"
        );
    }
}
