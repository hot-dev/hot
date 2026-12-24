//! The clients that may ask a user to sign in: those that registered
//! themselves, and those that publish a Client ID Metadata Document
//! (draft-ietf-oauth-client-id-metadata-document), whose ID is its URL.

use hot::db::DatabasePool;
use hot::db::oauth::OAuthClient;
use hot::outbound::DestinationPolicy;
use hot::val::Val;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use url::Url;
use uuid::Uuid;

const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_DOCUMENT_BYTES: usize = 32 * 1024;
const MAX_CACHED_DOCUMENTS: usize = 1000;
/// A document that sets no lifetime, and the bounds for one that does.
const DEFAULT_LIFETIME: Duration = Duration::from_secs(10 * 60);
const MAX_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_NAME_CHARS: usize = 100;
const MAX_REDIRECT_URIS: usize = 20;
const MAX_REDIRECT_URI_BYTES: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Client {
    pub id: String,
    pub name: String,
    pub redirect_uris: Vec<String>,
    /// Whether it uses refresh tokens.
    pub refreshable: bool,
    /// The site that publishes the client's metadata, and so vouches for it.
    pub published_by: Option<String>,
}

/// What a client says about itself, in a registration or its own document.
/// Unknown fields are ignored, as both specifications ask.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ClientMetadata {
    client_id: Option<String>,
    client_name: Option<String>,
    #[serde(default)]
    redirect_uris: Vec<String>,
    grant_types: Option<Vec<String>>,
    token_endpoint_auth_method: Option<String>,
    token_endpoint_auth_methods_supported: Option<Vec<String>>,
    client_secret: Option<serde_json::Value>,
}

impl ClientMetadata {
    pub(crate) fn refreshable(&self) -> bool {
        self.grant_types
            .as_ref()
            .is_some_and(|types| types.iter().any(|grant| grant == "refresh_token"))
    }

    pub(crate) fn name(&self) -> Result<String, String> {
        // Control and formatting characters could disguise the name.
        let name: String = self
            .client_name
            .as_deref()
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_control() && !is_invisible(*c))
            .take(MAX_NAME_CHARS)
            .collect();
        match name.trim() {
            "" => Err("client_name is missing".to_string()),
            name => Ok(name.to_string()),
        }
    }

    /// The redirect URIs Hot can use. A client may list others as well: MCP
    /// allows only HTTPS and the user's own machine.
    pub(crate) fn usable_redirect_uris(&self) -> Result<Vec<String>, String> {
        let usable: Vec<String> = self
            .redirect_uris
            .iter()
            .filter(|uri| is_usable_redirect_uri(uri))
            .take(MAX_REDIRECT_URIS)
            .cloned()
            .collect();
        if usable.is_empty() {
            return Err(
                "redirect_uris needs at least one https URL or http URL on localhost".to_string(),
            );
        }
        Ok(usable)
    }

    /// Hot knows clients by PKCE alone and takes no client secrets or keys.
    fn accepts_public_client(&self) -> bool {
        match (
            &self.token_endpoint_auth_methods_supported,
            &self.token_endpoint_auth_method,
        ) {
            (Some(methods), _) => methods.iter().any(|method| method == "none"),
            (None, Some(method)) => method == "none",
            (None, None) => true,
        }
    }
}

fn is_invisible(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
        | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

/// Whether an answer sent to `uri` stays on the user's machine, where any
/// program can claim to be the client.
pub(crate) fn is_local(uri: &str) -> bool {
    Url::parse(uri).is_ok_and(|uri| is_loopback(&uri))
}

fn is_loopback(uri: &Url) -> bool {
    uri.scheme() == "http" && matches!(uri.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

pub(crate) fn is_usable_redirect_uri(uri: &str) -> bool {
    uri.len() <= MAX_REDIRECT_URI_BYTES
        && Url::parse(uri).is_ok_and(|uri| {
            (uri.scheme() == "https" && uri.host_str().is_some() || is_loopback(&uri))
                && uri.fragment().is_none()
                && uri.username().is_empty()
                && uri.password().is_none()
        })
}

/// Whether a client may be sent to `asked`. It must be one of its registered
/// URIs, except that a program on the user's machine picks its port when it
/// starts (RFC 8252, section 7.3).
pub(crate) fn redirect_uri_matches(registered: &[String], asked: &str) -> bool {
    if registered.iter().any(|uri| uri == asked) {
        return true;
    }
    let Some(asked) = Url::parse(asked).ok().filter(is_loopback) else {
        return false;
    };
    is_usable_redirect_uri(asked.as_str())
        && registered.iter().any(|uri| {
            Url::parse(uri).is_ok_and(|uri| {
                is_loopback(&uri)
                    && uri.host_str() == asked.host_str()
                    && uri.path() == asked.path()
                    && uri.query() == asked.query()
            })
        })
}

/// Check that a client ID can be the address of a metadata document.
fn check_document_url(client_id: &str) -> Result<Url, String> {
    let url = Url::parse(client_id).map_err(|_| "client_id is not a URL".to_string())?;
    let plain = url.scheme() == "https"
        && url.host_str().is_some()
        && url.path() != "/"
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none();
    // The parser removes dot segments, so a URL with them reads back changed.
    if !plain || url.as_str() != client_id {
        return Err("client_id must be an https URL with a path, in its normal form".to_string());
    }
    Ok(url)
}

/// Read a client from the document published at `url`.
fn read_document(url: &Url, body: &[u8]) -> Result<Client, String> {
    let metadata: ClientMetadata = serde_json::from_slice(body)
        .map_err(|_| "the client's metadata document is not valid".to_string())?;
    if metadata.client_id.as_deref() != Some(url.as_str()) {
        return Err("the client's metadata document is for another client_id".to_string());
    }
    if metadata.client_secret.is_some() {
        return Err("the client's metadata document contains a secret".to_string());
    }
    if !metadata.accepts_public_client() {
        return Err("the client can't use the token endpoint auth method \"none\"".to_string());
    }
    Ok(Client {
        id: url.to_string(),
        name: metadata.name()?,
        redirect_uris: metadata.usable_redirect_uris()?,
        refreshable: metadata.refreshable(),
        published_by: url.host_str().map(str::to_owned),
    })
}

/// How long a document may be reused.
fn lifetime(cache_control: Option<&str>) -> Duration {
    let mut lifetime = DEFAULT_LIFETIME;
    for directive in cache_control.unwrap_or_default().split(',') {
        let directive = directive.trim().to_ascii_lowercase();
        if directive == "no-store" || directive == "no-cache" {
            return Duration::ZERO;
        }
        if let Some(seconds) = directive.strip_prefix("max-age=") {
            lifetime = seconds
                .trim_matches('"')
                .parse()
                .map_or(DEFAULT_LIFETIME, Duration::from_secs);
        }
    }
    lifetime.min(MAX_LIFETIME)
}

async fn fetch_document(url: &Url, conf: &Val) -> Result<(Client, Duration), String> {
    use futures::StreamExt;
    // Anyone can name any address here, so the rules for alert deliveries
    // apply: public addresses only unless the operator says otherwise, and no
    // redirects.
    let client = DestinationPolicy::for_alert_delivery(conf)
        .pinned_http_client(url, FETCH_TIMEOUT, Duration::from_secs(3))
        .await?;
    let response = client
        .get(url.clone())
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|error| error.without_url().to_string())?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(format!("the server answered {}", response.status()));
    }
    let lifetime = lifetime(
        response
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
    );
    let mut body = Vec::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|error| error.without_url().to_string())?;
        if body.len() + chunk.len() > MAX_DOCUMENT_BYTES {
            return Err("the document is too large".to_string());
        }
        body.extend_from_slice(&chunk);
    }
    Ok((read_document(url, &body)?, lifetime))
}

type Documents = HashMap<String, (Client, Instant)>;

static DOCUMENTS: std::sync::LazyLock<Mutex<Documents>> = std::sync::LazyLock::new(Mutex::default);

fn documents() -> std::sync::MutexGuard<'static, Documents> {
    DOCUMENTS.lock().unwrap_or_else(|error| error.into_inner())
}

/// Keep a client until `expires_at`. A full cache lets go of the one that
/// expires next, so nobody can fill it and keep others out.
fn keep(documents: &mut Documents, client: &Client, expires_at: Instant) {
    if documents.len() >= MAX_CACHED_DOCUMENTS && !documents.contains_key(&client.id) {
        let next = documents
            .iter()
            .min_by_key(|(_, (_, expires_at))| *expires_at)
            .map(|(id, _)| id.clone());
        if let Some(next) = next {
            documents.remove(&next);
        }
    }
    documents.insert(client.id.clone(), (client.clone(), expires_at));
}

async fn published_client(client_id: &str, conf: &Val) -> Result<Client, String> {
    let url = check_document_url(client_id)?;
    let now = Instant::now();
    if let Some((client, expires_at)) = documents().get(client_id)
        && *expires_at > now
    {
        return Ok(client.clone());
    }
    let (client, lifetime) = fetch_document(&url, conf).await.map_err(|error| {
        tracing::info!(
            client_id,
            "Could not read a client metadata document: {error}"
        );
        "The app's client metadata could not be read".to_string()
    })?;
    if !lifetime.is_zero() {
        keep(&mut documents(), &client, now + lifetime);
    }
    Ok(client)
}

/// Find the client that asks. The error is for the user to read.
pub(crate) async fn find_client(
    db: &DatabasePool,
    conf: &Val,
    client_id: &str,
) -> Result<Client, String> {
    if client_id.starts_with("https://") {
        return published_client(client_id, conf).await;
    }
    let unknown = || {
        "This app isn't registered here. Remove the connection in the app and add it again."
            .to_string()
    };
    let id = Uuid::try_parse(client_id).map_err(|_| unknown())?;
    let client = OAuthClient::get(db, &id)
        .await
        .map_err(|error| {
            tracing::error!("Failed to read an OAuth client: {error}");
            "Something went wrong on our side. Try again in a moment.".to_string()
        })?
        .ok_or_else(unknown)?;
    Ok(Client {
        id: client.client_id.to_string(),
        name: client.name,
        redirect_uris: client.redirect_uris.0,
        refreshable: client.refreshable,
        published_by: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DOCUMENT: &str = "https://app.example.com/oauth/client.json";

    fn read(document: serde_json::Value) -> Result<Client, String> {
        read_document(
            &Url::parse(DOCUMENT).unwrap(),
            document.to_string().as_bytes(),
        )
    }

    fn document() -> serde_json::Value {
        json!({
            "client_id": DOCUMENT,
            "client_name": "Example",
            "redirect_uris": ["https://app.example.com/callback"],
            "grant_types": ["authorization_code", "refresh_token"],
            "token_endpoint_auth_method": "none",
        })
    }

    #[test]
    fn a_full_cache_lets_go_of_what_expires_next() {
        let mut documents = Documents::new();
        let now = Instant::now();
        let mut client = read(document()).unwrap();
        for n in 0..=MAX_CACHED_DOCUMENTS {
            client.id = n.to_string();
            keep(&mut documents, &client, now + Duration::from_secs(n as u64));
        }
        assert_eq!(documents.len(), MAX_CACHED_DOCUMENTS);
        assert!(!documents.contains_key("0"));
        assert!(documents.contains_key(&client.id));
    }

    #[test]
    fn a_published_client_is_read_from_its_document() {
        let client = read(document()).unwrap();
        assert_eq!(client.id, DOCUMENT);
        assert_eq!(client.name, "Example");
        assert_eq!(client.published_by.as_deref(), Some("app.example.com"));
        assert!(client.refreshable);

        // ChatGPT prefers a key, and lists what else it can do.
        let mut both = document();
        both["token_endpoint_auth_method"] = json!("private_key_jwt");
        assert!(read(both.clone()).is_err());
        both["token_endpoint_auth_methods_supported"] = json!(["none", "private_key_jwt"]);
        assert!(read(both).is_ok());
    }

    #[test]
    fn a_document_that_does_not_fit_is_refused() {
        for (field, value) in [
            ("client_id", json!("https://app.example.com/other.json")),
            ("client_id", json!(null)),
            ("client_name", json!("")),
            ("client_name", json!("\u{202e}\u{200b}")),
            ("redirect_uris", json!([])),
            (
                "redirect_uris",
                json!(["javascript:alert(1)", "app://callback"]),
            ),
            ("client_secret", json!("s3cret")),
        ] {
            let mut document = document();
            document[field] = value.clone();
            assert!(read(document).is_err(), "{field}: {value}");
        }
    }

    #[test]
    fn a_document_url_is_https_with_a_path_in_its_normal_form() {
        assert!(check_document_url(DOCUMENT).is_ok());
        for url in [
            "http://app.example.com/client.json",
            "https://app.example.com",
            "https://app.example.com/",
            "https://app.example.com/a/../client.json",
            "https://app.example.com/client.json#a",
            "https://user@app.example.com/client.json",
            "https://APP.example.com/client.json",
        ] {
            assert!(check_document_url(url).is_err(), "{url}");
        }
    }

    #[tokio::test]
    async fn a_document_on_a_private_address_is_not_fetched() {
        let conf = hot::val!({"network": {"isolation": true}});
        for url in [
            "https://127.0.0.1/client.json",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/client.json",
            "https://10.0.0.1/client.json",
        ] {
            let error = fetch_document(&Url::parse(url).unwrap(), &conf)
                .await
                .unwrap_err();
            assert!(!error.contains("answered"), "{url}: {error}");
            assert!(
                find_client_error(url, &conf)
                    .await
                    .contains("could not be read")
            );
        }
    }

    async fn find_client_error(url: &str, conf: &Val) -> String {
        published_client(url, conf).await.unwrap_err()
    }

    #[test]
    fn redirects_go_to_https_or_this_machine() {
        for uri in [
            "https://claude.ai/api/mcp/auth_callback",
            "http://localhost:8787/callback",
            "http://127.0.0.1/callback",
            "http://[::1]:9/callback",
        ] {
            assert!(is_usable_redirect_uri(uri), "{uri}");
        }
        for uri in [
            "http://example.com/callback",
            "http://localhost.example.com/callback",
            "cursor://anysphere.cursor-mcp/oauth/callback",
            "javascript:alert(1)",
            "data:text/html,hi",
            "https://example.com/callback#fragment",
            "https://user:pass@example.com/callback",
            "/callback",
        ] {
            assert!(!is_usable_redirect_uri(uri), "{uri}");
        }
    }

    #[test]
    fn only_the_port_of_a_local_redirect_may_differ() {
        let registered = [
            "https://app.example.com/callback".to_string(),
            "http://127.0.0.1/callback".to_string(),
        ];
        for asked in [
            "https://app.example.com/callback",
            "http://127.0.0.1/callback",
            "http://127.0.0.1:52001/callback",
        ] {
            assert!(redirect_uri_matches(&registered, asked), "{asked}");
        }
        for asked in [
            "https://app.example.com:8443/callback",
            "https://app.example.com/callback/",
            "https://app.example.com/callback?next=https://evil.example",
            "https://app.example.com.evil.example/callback",
            "http://localhost:52001/callback",
            "http://127.0.0.1:52001/other",
            "http://127.0.0.1:52001/callback?a=b",
            "http://user@127.0.0.1:52001/callback",
            "http://127.0.0.1:52001/callback#a",
            "https://127.0.0.1:52001/callback",
        ] {
            assert!(!redirect_uri_matches(&registered, asked), "{asked}");
        }
    }

    #[test]
    fn a_document_is_reused_as_long_as_it_says_within_a_day() {
        assert_eq!(lifetime(None), DEFAULT_LIFETIME);
        assert_eq!(
            lifetime(Some("public, max-age=60")),
            Duration::from_secs(60)
        );
        assert_eq!(lifetime(Some("max-age=99999999")), MAX_LIFETIME);
        assert_eq!(lifetime(Some("no-store")), Duration::ZERO);
        assert_eq!(lifetime(Some("max-age=60, no-cache")), Duration::ZERO);
    }
}
