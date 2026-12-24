//! Access tokens from a customer's own identity provider.
//!
//! An MCP tool can name an OAuth issuer whose tokens may call it. Hot is then
//! only the resource server: it reads the issuer's published metadata and keys,
//! and accepts a signed JWT (RFC 9068, RFC 8725) that the issuer made for this
//! endpoint. Tenants choose the issuer, so every request to one goes through
//! the outbound destination policy and is bounded in time and size.

use hot::mcp_auth::check_issuer;
use hot::outbound::DestinationPolicy;
use jsonwebtoken::jwk::{AlgorithmParameters, Jwk, JwkSet, PublicKeyUse};
use jsonwebtoken::{Algorithm, AlgorithmFamily, DecodingKey, Validation, dangerous};
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use url::Url;

/// How long an issuer's keys are used before they are read again.
const KEYS_TTL: Duration = Duration::from_secs(10 * 60);
/// How old keys may get before a request waits for the read. Until then it
/// uses the held ones meanwhile. After a longer pause it waits, so a key the
/// issuer has withdrawn since is not accepted once more.
const KEYS_MAX_UNCHECKED: Duration = Duration::from_secs(20 * 60);
/// How long keys stay usable while the issuer cannot be reached.
const KEYS_MAX_STALE: Duration = Duration::from_secs(24 * 60 * 60);
/// The least time between two reads of one issuer. Tokens with made-up key IDs
/// must not turn into requests to it.
const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
/// The least time between two attempts when no keys are held.
const RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// The limit for reading an issuer's metadata and keys, all requests together.
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_DOCUMENT_BYTES: usize = 512 * 1024;
const MAX_CACHED_ISSUERS: usize = 1_000;
/// Clock difference allowed on `exp` and `nbf`.
const LEEWAY_SECONDS: u64 = 60;
const MAX_TOKEN_BYTES: usize = 16 * 1024;

/// Signatures an issuer may use. Only asymmetric ones: with HMAC, the public
/// keys Hot reads would be enough to sign a token.
const ALGORITHMS: &[Algorithm] = &[
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

/// A verified access token.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AccessToken {
    pub issuer: String,
    pub subject: Option<String>,
    pub client_id: Option<String>,
    pub scopes: Vec<String>,
    /// Every claim of the token.
    pub claims: JsonValue,
    /// The Hot user who signed in, when Hot issued the token.
    pub user_id: Option<uuid::Uuid>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum TokenError {
    /// The token does not give access here. The text is safe to return.
    Invalid(&'static str),
    /// The issuer's keys could not be read, so nothing is known of the token.
    Unavailable(String),
}

/// Whether a bearer token has the shape of a signed JWT. No Hot credential
/// contains a dot.
pub(crate) fn is_jwt(token: &str) -> bool {
    let mut parts = token.split('.');
    let shaped = parts
        .by_ref()
        .take(3)
        .filter(|part| !part.is_empty())
        .count()
        == 3;
    shaped && parts.next().is_none()
}

/// The issuer a token names, before anything about it is verified. Only for
/// choosing which configured issuer to verify it with.
pub(crate) fn unverified_issuer(token: &str) -> Option<String> {
    let claims = dangerous::insecure_decode_claims::<JsonValue>(token).ok()?;
    claims.get("iss")?.as_str().map(str::to_owned)
}

/// Where an issuer may publish its metadata, in the order the MCP specification
/// gives: RFC 8414, then OpenID Connect Discovery in both of its forms.
fn metadata_urls(issuer: &Url) -> Vec<Url> {
    let path = issuer.path().trim_end_matches('/');
    let mut paths = vec![
        format!("/.well-known/oauth-authorization-server{path}"),
        format!("/.well-known/openid-configuration{path}"),
    ];
    if !path.is_empty() {
        paths.push(format!("{path}/.well-known/openid-configuration"));
    }
    paths
        .into_iter()
        .map(|path| {
            let mut url = issuer.clone();
            url.set_path(&path);
            url
        })
        .collect()
}

async fn fetch_json(url: &Url, policy: &DestinationPolicy) -> Result<JsonValue, String> {
    use futures::StreamExt;
    let client = policy
        .pinned_http_client(url, FETCH_TIMEOUT, Duration::from_secs(3))
        .await?;
    let response = client
        .get(url.clone())
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|error| format!("request to {url} failed: {}", error.without_url()))?;
    if !response.status().is_success() {
        return Err(format!("{url} answered {}", response.status()));
    }
    let mut body = Vec::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|error| format!("reading {url}: {}", error.without_url()))?;
        if body.len() + chunk.len() > MAX_DOCUMENT_BYTES {
            return Err(format!("{url} is larger than {MAX_DOCUMENT_BYTES} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|error| format!("{url} is not JSON: {error}"))
}

/// Read an issuer's current signing keys.
async fn fetch_keys(issuer: &str, policy: &DestinationPolicy) -> Result<Vec<Jwk>, String> {
    let url = check_issuer(issuer)?;
    let mut last_error = String::new();
    for metadata_url in metadata_urls(&url) {
        let metadata = match fetch_json(&metadata_url, policy).await {
            Ok(metadata) => metadata,
            Err(error) => {
                last_error = error;
                continue;
            }
        };
        // Anyone can publish a document that names someone else's keys. It
        // counts only when it says it belongs to this issuer (RFC 8414 3.3).
        if metadata.get("issuer").and_then(JsonValue::as_str) != Some(issuer) {
            last_error = format!("{metadata_url} names a different issuer");
            continue;
        }
        let Some(jwks_uri) = metadata.get("jwks_uri").and_then(JsonValue::as_str) else {
            last_error = format!("{metadata_url} has no jwks_uri");
            continue;
        };
        let jwks_url = Url::parse(jwks_uri).map_err(|error| format!("bad jwks_uri: {error}"))?;
        if jwks_url.scheme() != "https" && jwks_url.origin() != url.origin() {
            return Err("jwks_uri must use https".to_string());
        }
        let keys: JwkSet = serde_json::from_value(fetch_json(&jwks_url, policy).await?)
            .map_err(|error| format!("{jwks_url} is not a key set: {error}"))?;
        return Ok(keys.keys);
    }
    Err(last_error)
}

#[derive(Default)]
struct IssuerKeys {
    keys: Arc<Vec<Jwk>>,
    fetched_at: Option<Instant>,
    attempted_at: Option<Instant>,
    /// Whether the newest attempt failed.
    failed: bool,
}

impl IssuerKeys {
    fn usable(&self) -> Option<&Arc<Vec<Jwk>>> {
        elapsed_less(self.fetched_at, KEYS_MAX_STALE).then_some(&self.keys)
    }

    /// Whether the issuer may be asked again already.
    fn may_read(&self) -> bool {
        let wait = match self.usable() {
            Some(_) => REFRESH_INTERVAL,
            None => RETRY_INTERVAL,
        };
        !elapsed_less(self.attempted_at, wait)
    }
}

struct CachedIssuer {
    state: Mutex<IssuerKeys>,
    /// Held during a read, so concurrent calls for one issuer make one request.
    reading: Arc<tokio::sync::Mutex<()>>,
    used_at: Mutex<Instant>,
}

impl CachedIssuer {
    fn state(&self) -> std::sync::MutexGuard<'_, IssuerKeys> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Read the keys. The caller holds `reading`.
    async fn read(&self, issuer: &str, policy: &DestinationPolicy) {
        self.state().attempted_at = Some(Instant::now());
        let fetched = tokio::time::timeout(FETCH_TIMEOUT, fetch_keys(issuer, policy))
            .await
            .unwrap_or_else(|_| Err("the issuer took too long to answer".to_string()));
        let now = Some(Instant::now());
        let mut state = self.state();
        // Counted from the end, so calls that waited for this read don't
        // repeat one that took long.
        state.attempted_at = now;
        state.failed = fetched.is_err();
        match fetched {
            Ok(keys) => {
                state.keys = Arc::new(keys);
                state.fetched_at = now;
            }
            Err(error) => {
                tracing::warn!(issuer, %error, "Could not read OAuth issuer keys");
            }
        }
    }
}

static ISSUERS: LazyLock<Mutex<HashMap<String, Arc<CachedIssuer>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn cached_issuer(issuer: &str) -> Arc<CachedIssuer> {
    let mut issuers = ISSUERS.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(cached) = issuers.get(issuer) {
        if let Ok(mut used_at) = cached.used_at.lock() {
            *used_at = Instant::now();
        }
        return cached.clone();
    }
    if issuers.len() >= MAX_CACHED_ISSUERS {
        let used_at = |cached: &CachedIssuer| {
            cached
                .used_at
                .lock()
                .map_or_else(|error| *error.into_inner(), |used_at| *used_at)
        };
        if let Some(oldest) = issuers
            .iter()
            .min_by_key(|(_, cached)| used_at(cached))
            .map(|(issuer, _)| issuer.clone())
        {
            issuers.remove(&oldest);
        }
    }
    let cached = Arc::new(CachedIssuer {
        state: Mutex::default(),
        reading: Arc::default(),
        used_at: Mutex::new(Instant::now()),
    });
    issuers.insert(issuer.to_string(), cached.clone());
    cached
}

fn elapsed_less(since: Option<Instant>, limit: Duration) -> bool {
    since.is_some_and(|since| since.elapsed() < limit)
}

/// The issuer's keys: held ones while they are fresh, otherwise read again.
/// `tried` are keys that did not verify a token. The issuer may have replaced
/// them, so this asks for newer ones, but gives the same if there are none yet.
async fn issuer_keys(
    issuer: &str,
    policy: &DestinationPolicy,
    tried: Option<&Arc<Vec<Jwk>>>,
) -> Result<Arc<Vec<Jwk>>, TokenError> {
    let cached = cached_issuer(issuer);
    let untried = |keys: &Arc<Vec<Jwk>>| tried.is_none_or(|tried| !Arc::ptr_eq(tried, keys));
    {
        let state = cached.state();
        if let Some(keys) = state.usable().filter(|keys| untried(keys)) {
            let fresh = elapsed_less(state.fetched_at, KEYS_TTL);
            // While the issuer is down, requests go on with what there is.
            if fresh || state.failed || elapsed_less(state.fetched_at, KEYS_MAX_UNCHECKED) {
                if !fresh
                    && state.may_read()
                    && let Ok(reading) = cached.reading.clone().try_lock_owned()
                {
                    let (cached, issuer, policy) =
                        (cached.clone(), issuer.to_string(), policy.clone());
                    tokio::spawn(async move {
                        cached.read(&issuer, &policy).await;
                        drop(reading);
                    });
                }
                return Ok(keys.clone());
            }
        }
    }
    let _reading = cached.reading.lock().await;
    let read = {
        let state = cached.state();
        // Another request may have read them since.
        let current = elapsed_less(state.fetched_at, KEYS_TTL) && untried(&state.keys);
        !current && state.may_read()
    };
    if read {
        cached.read(issuer, policy).await;
    }
    cached.state().usable().cloned().ok_or_else(|| {
        TokenError::Unavailable(format!(
            "The identity provider {issuer} could not be reached to check the access token"
        ))
    })
}

/// Whether a published key may verify a token with this header.
fn key_fits(key: &Jwk, algorithm: Algorithm) -> bool {
    let family = match &key.algorithm {
        AlgorithmParameters::RSA(_) => AlgorithmFamily::Rsa,
        AlgorithmParameters::EllipticCurve(_) => AlgorithmFamily::Ec,
        AlgorithmParameters::OctetKeyPair(_) => AlgorithmFamily::Ed,
        _ => return false,
    };
    let for_signing = matches!(
        key.common.public_key_use,
        None | Some(PublicKeyUse::Signature)
    );
    let declared = key
        .common
        .key_algorithm
        .is_none_or(|declared| declared.to_string() == format!("{algorithm:?}"));
    family == algorithm.family() && for_signing && declared
}

/// Whether a token's `typ` can be that of an access token. Many providers send
/// none or `JWT`, but one that names another kind of JWT is not for this
/// (RFC 8725, section 3.11).
fn may_be_access_token(typ: Option<&str>) -> bool {
    let typ = typ.unwrap_or_default().to_ascii_lowercase();
    let typ = typ.strip_prefix("application/").unwrap_or(&typ);
    typ == "at+jwt" || !typ.ends_with("+jwt")
}

/// Why a set of keys does not make a token valid.
enum Rejection {
    /// One of the keys signed it, and what it says does not fit.
    Token(&'static str),
    /// None of the keys signed it.
    Keys(&'static str),
}

fn check_token(
    token: &str,
    header: &jsonwebtoken::Header,
    keys: &[Jwk],
    validation: &Validation,
) -> Result<JsonValue, Rejection> {
    let mut rejection = Rejection::Keys("The access token's signing key is not known");
    for key in keys {
        if !key_fits(key, header.alg) || header.kid.is_some() && key.common.key_id != header.kid {
            continue;
        }
        let Ok(key) = DecodingKey::from_jwk(key) else {
            continue;
        };
        match jsonwebtoken::decode::<JsonValue>(token, &key, validation) {
            Ok(data) => return Ok(data.claims),
            // The signature is checked first, so this is the right key.
            Err(error) => match claim_error(error.kind()) {
                Some(message) => return Err(Rejection::Token(message)),
                None => {
                    rejection = Rejection::Keys("The access token's signature is not valid");
                }
            },
        }
    }
    Err(rejection)
}

/// Verify a JWT access token: its signature by one of the issuer's keys, and
/// that the issuer made it, for one of `audiences`, and that it is current.
pub(crate) async fn verify(
    token: &str,
    issuer: &str,
    audiences: &[String],
    policy: &DestinationPolicy,
) -> Result<AccessToken, TokenError> {
    if token.len() > MAX_TOKEN_BYTES {
        return Err(TokenError::Invalid("The access token is too long"));
    }
    let header = jsonwebtoken::decode_header(token)
        .map_err(|_| TokenError::Invalid("The access token is not a valid JWT"))?;
    if !ALGORITHMS.contains(&header.alg) {
        return Err(TokenError::Invalid(
            "The access token's signature algorithm is not accepted",
        ));
    }
    if !may_be_access_token(header.typ.as_deref()) {
        return Err(TokenError::Invalid("The token is not an access token"));
    }
    // Checked again below. Doing it first keeps a token from anywhere else from
    // causing a request to this issuer.
    if unverified_issuer(token).as_deref() != Some(issuer) {
        return Err(TokenError::Invalid(
            "The access token is from a different issuer",
        ));
    }

    let mut validation = Validation::new(header.alg);
    validation.leeway = LEEWAY_SECONDS;
    validation.validate_nbf = true;
    validation.set_issuer(&[issuer]);
    validation.set_audience(audiences);
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);

    let keys = issuer_keys(issuer, policy, None).await?;
    let mut checked = check_token(token, &header, &keys, &validation);
    if matches!(checked, Err(Rejection::Keys(_))) {
        // The issuer may have changed its keys, not always with a new key ID.
        let newer = issuer_keys(issuer, policy, Some(&keys)).await?;
        if !Arc::ptr_eq(&newer, &keys) {
            checked = check_token(token, &header, &newer, &validation);
        }
    }
    match checked {
        Ok(claims) => Ok(access_token(issuer, claims)),
        Err(Rejection::Token(message) | Rejection::Keys(message)) => {
            Err(TokenError::Invalid(message))
        }
    }
}

/// What is wrong with the claims of a token whose signature is good. `None` for
/// an error about the signature or its key.
fn claim_error(kind: &jsonwebtoken::errors::ErrorKind) -> Option<&'static str> {
    use jsonwebtoken::errors::ErrorKind;
    Some(match kind {
        ErrorKind::ExpiredSignature => "The access token has expired",
        ErrorKind::ImmatureSignature => "The access token is not valid yet",
        ErrorKind::InvalidAudience => "The access token was not issued for this MCP server",
        ErrorKind::InvalidIssuer => "The access token is from a different issuer",
        ErrorKind::MissingRequiredClaim(_) | ErrorKind::InvalidClaimFormat(_) => {
            "The access token needs exp, iss and aud claims"
        }
        _ => return None,
    })
}

fn access_token(issuer: &str, claims: JsonValue) -> AccessToken {
    let text = |name: &str| claims.get(name).and_then(JsonValue::as_str);
    let words = |value: &JsonValue| -> Vec<String> {
        match value {
            JsonValue::String(scopes) => scopes.split_whitespace().map(str::to_owned).collect(),
            JsonValue::Array(scopes) => scopes
                .iter()
                .filter_map(|scope| scope.as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        }
    };
    AccessToken {
        issuer: issuer.to_string(),
        subject: text("sub").map(str::to_owned),
        // RFC 9068 names it `client_id`; OpenID providers use `azp`, Okta
        // `cid`, and Entra's version 1 tokens `appid`.
        client_id: ["client_id", "azp", "cid", "appid"]
            .into_iter()
            .find_map(text)
            .map(str::to_owned),
        // RFC 9068 names it `scope`; Okta and Entra send `scp`.
        scopes: ["scope", "scp"]
            .into_iter()
            .filter_map(|name| claims.get(name))
            .flat_map(words)
            .collect(),
        claims,
        user_id: None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::{Json, Router, routing::get};
    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const AUDIENCE: &str = "https://api.example.com/mcp/acme/production/billing";

    /// A signing key made for one test.
    pub(crate) struct TestKey {
        encoding: EncodingKey,
        jwk: JsonValue,
        kid: String,
    }

    impl TestKey {
        pub(crate) fn new(kid: &str) -> Self {
            use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
            let document = EcdsaKeyPair::generate_pkcs8(
                &ECDSA_P256_SHA256_FIXED_SIGNING,
                &aws_lc_rs::rand::SystemRandom::new(),
            )
            .unwrap();
            let encoding = EncodingKey::from_ec_der(document.as_ref());
            let mut jwk =
                serde_json::to_value(Jwk::from_encoding_key(&encoding, Algorithm::ES256).unwrap())
                    .unwrap();
            jwk["kid"] = json!(kid);
            jwk["use"] = json!("sig");
            Self {
                encoding,
                jwk,
                kid: kid.to_string(),
            }
        }

        pub(crate) fn sign(&self, claims: &JsonValue) -> String {
            self.sign_as(claims, Some(&self.kid), Some("JWT"))
        }

        fn sign_as(&self, claims: &JsonValue, kid: Option<&str>, typ: Option<&str>) -> String {
            let mut header = Header::new(Algorithm::ES256);
            header.kid = kid.map(str::to_owned);
            header.typ = typ.map(str::to_owned);
            jsonwebtoken::encode(&header, claims, &self.encoding).unwrap()
        }
    }

    /// An identity provider on this machine that publishes `keys`.
    pub(crate) struct TestIssuer {
        pub(crate) url: String,
        keys: Arc<Mutex<Vec<JsonValue>>>,
        key_reads: Arc<AtomicUsize>,
        /// Held while the issuer doesn't answer.
        paused: Arc<tokio::sync::Mutex<()>>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Drop for TestIssuer {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl TestIssuer {
        pub(crate) async fn start(keys: &[&TestKey]) -> Self {
            Self::start_as(keys, None).await
        }

        async fn start_as(keys: &[&TestKey], claimed_issuer: Option<&str>) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            let keys = Arc::new(Mutex::new(
                keys.iter().map(|key| key.jwk.clone()).collect::<Vec<_>>(),
            ));
            let key_reads = Arc::new(AtomicUsize::new(0));
            let metadata = json!({
                "issuer": claimed_issuer.unwrap_or(&url),
                "jwks_uri": format!("{url}/keys"),
            });
            let paused = Arc::new(tokio::sync::Mutex::new(()));
            let (served, reads, pause) = (keys.clone(), key_reads.clone(), paused.clone());
            let app = Router::new()
                .route(
                    "/.well-known/openid-configuration",
                    get(move || async move { Json(metadata) }),
                )
                .route(
                    "/keys",
                    get(move || async move {
                        reads.fetch_add(1, Ordering::SeqCst);
                        drop(pause.lock().await);
                        Json(json!({"keys": served.lock().unwrap().clone()}))
                    }),
                );
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            Self {
                url,
                keys,
                key_reads,
                paused,
                server,
            }
        }

        /// Answer nobody until the guard is dropped.
        async fn pause(&self) -> tokio::sync::OwnedMutexGuard<()> {
            self.paused.clone().lock_owned().await
        }

        pub(crate) fn claims(&self, audience: &str) -> JsonValue {
            json!({
                "iss": self.url,
                "aud": audience,
                "sub": "user-1",
                "client_id": "client-1",
                "scope": "invoices:read invoices:write",
                "exp": jsonwebtoken::get_current_timestamp() + 600,
            })
        }

        async fn check(&self, token: &str) -> Result<AccessToken, TokenError> {
            verify(
                token,
                &self.url,
                &[AUDIENCE.to_string()],
                &DestinationPolicy::AllowPrivate,
            )
            .await
        }
    }

    fn invalid(result: Result<AccessToken, TokenError>) -> &'static str {
        match result {
            Err(TokenError::Invalid(message)) => message,
            other => panic!("expected an invalid token, got {other:?}"),
        }
    }

    #[test]
    fn only_three_part_tokens_are_jwts() {
        assert!(is_jwt("a.b.c"));
        for token in [
            "", "a", "a.b", "a..c", "a.b.c.d", "a.b.", "hot_a_b", "s_a_b",
        ] {
            assert!(!is_jwt(token), "{token}");
        }
    }

    #[test]
    fn metadata_is_looked_up_in_specification_order() {
        let urls = |issuer: &str| -> Vec<String> {
            metadata_urls(&Url::parse(issuer).unwrap())
                .iter()
                .map(Url::to_string)
                .collect()
        };
        assert_eq!(
            urls("https://auth.example.com/tenant1"),
            [
                "https://auth.example.com/.well-known/oauth-authorization-server/tenant1",
                "https://auth.example.com/.well-known/openid-configuration/tenant1",
                "https://auth.example.com/tenant1/.well-known/openid-configuration",
            ]
        );
        assert_eq!(
            urls("https://auth.example.com/"),
            [
                "https://auth.example.com/.well-known/oauth-authorization-server",
                "https://auth.example.com/.well-known/openid-configuration",
            ]
        );
    }

    #[tokio::test]
    async fn a_token_for_this_endpoint_is_accepted() {
        let key = TestKey::new("k1");
        let issuer = TestIssuer::start(&[&key]).await;
        let mut claims = issuer.claims(AUDIENCE);
        let token = issuer.check(&key.sign(&claims)).await.unwrap();
        assert_eq!(token.subject.as_deref(), Some("user-1"));
        assert_eq!(token.client_id.as_deref(), Some("client-1"));
        assert_eq!(token.scopes, ["invoices:read", "invoices:write"]);

        // One of several audiences is enough, and `scp` is another name.
        claims["aud"] = json!(["https://other.example.com", AUDIENCE]);
        claims["scp"] = json!(["admin"]);
        let object = claims.as_object_mut().unwrap();
        object.remove("scope");
        object.remove("client_id");
        object.insert("azp".into(), json!("client-2"));
        let token = issuer.check(&key.sign(&claims)).await.unwrap();
        assert_eq!(token.scopes, ["admin"]);
        assert_eq!(token.client_id.as_deref(), Some("client-2"));
        assert_eq!(issuer.key_reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn tokens_that_do_not_fit_are_rejected() {
        let key = TestKey::new("k1");
        let issuer = TestIssuer::start(&[&key]).await;
        let now = jsonwebtoken::get_current_timestamp();
        let with = |name: &str, value: JsonValue| {
            let mut claims = issuer.claims(AUDIENCE);
            if value.is_null() {
                claims.as_object_mut().unwrap().remove(name);
            } else {
                claims[name] = value;
            }
            key.sign(&claims)
        };
        for (token, message) in [
            (with("exp", json!(now - 120)), "has expired"),
            (with("nbf", json!(now + 600)), "not valid yet"),
            (
                with("aud", json!("https://other.example.com")),
                "not issued for",
            ),
            (
                with("iss", json!("https://evil.example.com")),
                "different issuer",
            ),
            (with("exp", JsonValue::Null), "needs exp, iss and aud"),
            (with("aud", JsonValue::Null), "needs exp, iss and aud"),
        ] {
            let rejection = invalid(issuer.check(&token).await);
            assert!(rejection.contains(message), "{rejection} / {message}");
        }

        // Another key with the same ID, and a payload changed after signing.
        let forged = TestKey::new("k1").sign(&issuer.claims(AUDIENCE));
        assert!(invalid(issuer.check(&forged).await).contains("signature"));
        let token = key.sign(&issuer.claims(AUDIENCE));
        let other = with("sub", json!("admin"));
        let mut parts: Vec<&str> = token.split('.').collect();
        parts[1] = other.split('.').nth(1).unwrap();
        assert!(invalid(issuer.check(&parts.join(".")).await).contains("signature"));
    }

    #[tokio::test]
    async fn unsigned_and_symmetric_tokens_are_rejected() {
        use base64::Engine;
        let key = TestKey::new("k1");
        let issuer = TestIssuer::start(&[&key]).await;
        let claims = issuer.claims(AUDIENCE);
        // Signed with the public key as an HMAC secret.
        let hmac = jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(key.jwk.to_string().as_bytes()).unwrap(),
        )
        .unwrap();
        assert!(invalid(issuer.check(&hmac).await).contains("algorithm"));
        let encode = |value: &JsonValue| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string())
        };
        let none = format!("{}.{}.x", encode(&json!({"alg": "none"})), encode(&claims));
        assert!(invalid(issuer.check(&none).await).contains("not a valid JWT"));
        assert_eq!(issuer.key_reads.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn unknown_keys_do_not_flood_the_issuer() {
        let key = TestKey::new("k1");
        let issuer = TestIssuer::start(&[&key]).await;
        let claims = issuer.claims(AUDIENCE);
        assert!(issuer.check(&key.sign(&claims)).await.is_ok());
        for kid in ["x1", "x2", "x3"] {
            let unknown = TestKey::new(kid).sign(&claims);
            assert!(invalid(issuer.check(&unknown).await).contains("not known"));
        }
        assert_eq!(issuer.key_reads.load(Ordering::SeqCst), 1);

        // A key that is rotated in is read once the interval has passed.
        let rotated = TestKey::new("k2");
        issuer.keys.lock().unwrap().push(rotated.jwk.clone());
        cached_issuer(&issuer.url).state().attempted_at = None;
        assert!(issuer.check(&rotated.sign(&claims)).await.is_ok());
        assert_eq!(issuer.key_reads.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn an_issuer_that_cannot_be_read_is_unavailable_not_invalid() {
        let key = TestKey::new("k1");
        let issuer = TestIssuer::start_as(&[&key], Some("https://someone-else.example")).await;
        let token = key.sign(&issuer.claims(AUDIENCE));
        assert!(matches!(
            issuer.check(&token).await,
            Err(TokenError::Unavailable(_))
        ));

        // Hosted servers never connect to a private address.
        let issuer = TestIssuer::start(&[&key]).await;
        let result = verify(
            &key.sign(&issuer.claims(AUDIENCE)),
            &issuer.url,
            &[AUDIENCE.to_string()],
            &DestinationPolicy::PublicOnly,
        )
        .await;
        assert!(matches!(result, Err(TokenError::Unavailable(_))));
        assert_eq!(issuer.key_reads.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn held_keys_outlast_an_outage() {
        let key = TestKey::new("k1");
        let issuer = TestIssuer::start(&[&key]).await;
        let token = key.sign(&issuer.claims(AUDIENCE));
        assert!(issuer.check(&token).await.is_ok());
        issuer.server.abort();
        {
            let cached = cached_issuer(&issuer.url);
            let mut state = cached.state();
            state.fetched_at = Instant::now().checked_sub(KEYS_MAX_UNCHECKED * 2);
            state.attempted_at = None;
        }
        assert!(issuer.check(&token).await.is_ok());
        assert!(cached_issuer(&issuer.url).state().failed);
    }

    /// Make the held keys `age` old, and due for a read.
    fn age_keys(issuer: &TestIssuer, age: Duration) {
        let cached = cached_issuer(&issuer.url);
        let mut state = cached.state();
        state.fetched_at = Instant::now().checked_sub(age);
        state.attempted_at = state.fetched_at;
    }

    #[tokio::test]
    async fn old_keys_are_used_while_newer_ones_are_read() {
        let key = TestKey::new("k1");
        let issuer = TestIssuer::start(&[&key]).await;
        let token = key.sign(&issuer.claims(AUDIENCE));
        assert!(issuer.check(&token).await.is_ok());

        // The issuer takes its time, and nobody waits for it.
        let slow = issuer.pause().await;
        age_keys(&issuer, KEYS_TTL * 3 / 2);
        for _ in 0..3 {
            assert!(issuer.check(&token).await.is_ok());
        }
        // Someone with a key nobody knows does, and gets the keys of that read.
        let rotated = TestKey::new("k2");
        *issuer.keys.lock().unwrap() = vec![rotated.jwk.clone()];
        let claims = issuer.claims(AUDIENCE);
        let rotated = rotated.sign(&claims);
        let (checked, ()) = tokio::join!(issuer.check(&rotated), async { drop(slow) });
        assert!(checked.is_ok());
        assert_eq!(issuer.key_reads.load(Ordering::SeqCst), 2);
        assert!(invalid(issuer.check(&token).await).contains("not known"));

        // After a long pause a request waits, so a withdrawn key is refused.
        *issuer.keys.lock().unwrap() = vec![key.jwk.clone()];
        age_keys(&issuer, KEYS_MAX_UNCHECKED * 2);
        assert!(invalid(issuer.check(&rotated).await).contains("not known"));
        assert!(issuer.check(&token).await.is_ok());
        assert_eq!(issuer.key_reads.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn the_right_key_decides_what_is_wrong_with_a_token() {
        // Two keys with the same ID, and tokens that name no key at all.
        let (key, other) = (TestKey::new("k1"), TestKey::new("k1"));
        let issuer = TestIssuer::start(&[&key, &other]).await;
        let mut claims = issuer.claims(AUDIENCE);
        assert!(issuer.check(&other.sign(&claims)).await.is_ok());
        claims["exp"] = json!(jsonwebtoken::get_current_timestamp() - 120);
        for token in [key.sign(&claims), key.sign_as(&claims, None, None)] {
            assert!(invalid(issuer.check(&token).await).contains("has expired"));
        }

        // A key that is replaced under the same ID is read again.
        let replaced = TestKey::new("k1");
        *issuer.keys.lock().unwrap() = vec![replaced.jwk.clone()];
        let token = replaced.sign(&issuer.claims(AUDIENCE));
        assert!(invalid(issuer.check(&token).await).contains("signature"));
        age_keys(&issuer, REFRESH_INTERVAL * 2);
        assert!(issuer.check(&token).await.is_ok());
        assert_eq!(issuer.key_reads.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn other_kinds_of_jwt_are_not_access_tokens() {
        let key = TestKey::new("k1");
        let issuer = TestIssuer::start(&[&key]).await;
        let claims = issuer.claims(AUDIENCE);
        for typ in [
            None,
            Some("JWT"),
            Some("at+jwt"),
            Some("application/AT+JWT"),
        ] {
            let token = key.sign_as(&claims, Some("k1"), typ);
            assert!(issuer.check(&token).await.is_ok(), "{typ:?}");
        }
        for typ in ["logout+jwt", "application/secevent+jwt", "DPoP+JWT"] {
            let token = key.sign_as(&claims, Some("k1"), Some(typ));
            assert!(
                invalid(issuer.check(&token).await).contains("not an access token"),
                "{typ}"
            );
        }
    }
}
