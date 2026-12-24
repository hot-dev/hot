//! Sign-in to MCP services with a Hot account: the clients that registered
//! themselves, and what users allowed clients to do.
//!
//! This is the storage half of the OAuth 2.1 authorization server in `hot_app`.
//! Every client is public, so a code needs its PKCE verifier and a refresh
//! token works once. Secrets are stored as hashes.
//!
//! Codes and tokens look like `<prefix><grant ID>_<secret>`, both in hex.

use crate::db::DatabasePool;
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};
use sqlx::{FromRow, types::Json};
use std::fmt;
use uuid::Uuid;

const CODE_PREFIX: &str = "oc_";
const ACCESS_PREFIX: &str = "oa_";
const REFRESH_PREFIX: &str = "or_";
const SECRET_BYTES: usize = 32;

/// A client exchanges its code as soon as the browser hands it over.
const CODE_TTL: Duration = Duration::minutes(2);
const ACCESS_TTL: Duration = Duration::hours(1);
/// How long a grant lasts without being refreshed.
const GRANT_TTL: Duration = Duration::days(30);
/// How long the last refresh token may be repeated, for a client that lost the
/// response or runs more than one process.
const REFRESH_GRACE: Duration = Duration::minutes(1);
const UNUSED_CLIENT_RETENTION: Duration = Duration::days(30);
const CLIENT_RETENTION: Duration = Duration::days(400);

#[derive(Debug)]
pub enum GrantError {
    Database(sqlx::Error),
    /// The code or token is not good, or not for this caller.
    Invalid(&'static str),
    /// The code or token is for another resource.
    WrongResource,
}

impl fmt::Display for GrantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(f, "Database error: {error}"),
            Self::Invalid(message) => f.write_str(message),
            Self::WrongResource => f.write_str("The grant is for another resource"),
        }
    }
}

impl std::error::Error for GrantError {}

impl From<sqlx::Error> for GrantError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

/// A client that registered itself.
#[derive(Debug, Clone, FromRow)]
pub struct OAuthClient {
    pub client_id: Uuid,
    pub name: String,
    pub redirect_uris: Json<Vec<String>>,
    /// Whether it asked for refresh tokens.
    pub refreshable: bool,
    pub created_at: DateTime<Utc>,
}

impl OAuthClient {
    pub async fn register(
        db: &DatabasePool,
        name: &str,
        redirect_uris: &[String],
        refreshable: bool,
    ) -> Result<Self, sqlx::Error> {
        let client = Self {
            client_id: Uuid::now_v7(),
            name: name.to_string(),
            redirect_uris: Json(redirect_uris.to_vec()),
            refreshable,
            created_at: Utc::now(),
        };
        on_pool!(db, |pool| sqlx::query(
            "INSERT INTO oauth_client (client_id, name, redirect_uris, refreshable, created_at)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(client.client_id)
        .bind(&client.name)
        .bind(&client.redirect_uris)
        .bind(client.refreshable)
        .bind(client.created_at)
        .execute(pool) => rows)?;
        Ok(client)
    }

    pub async fn get(db: &DatabasePool, client_id: &Uuid) -> Result<Option<Self>, sqlx::Error> {
        on_pool!(db, |pool| sqlx::query_as::<_, Self>(
            "SELECT client_id, name, redirect_uris, refreshable, created_at
             FROM oauth_client WHERE client_id = $1",
        )
        .bind(client_id)
        .fetch_optional(pool))
    }

    /// Record a use, at most once a day.
    pub async fn touch(db: &DatabasePool, client_id: &Uuid) -> Result<(), sqlx::Error> {
        let now = Utc::now();
        on_pool!(db, |pool| sqlx::query(
            "UPDATE oauth_client SET last_used_at = $2
             WHERE client_id = $1 AND (last_used_at IS NULL OR last_used_at < $3)",
        )
        .bind(client_id)
        .bind(now)
        .bind(now - Duration::days(1))
        .execute(pool) => rows)?;
        Ok(())
    }
}

/// What a user is about to allow.
#[derive(Debug, Clone)]
pub struct NewGrant<'a> {
    pub user_id: Uuid,
    pub org_id: Uuid,
    pub env_id: Uuid,
    pub service: &'a str,
    /// The MCP URL the client asked for.
    pub resource: &'a str,
    pub client_id: &'a str,
    pub client_name: &'a str,
    pub redirect_uri: &'a str,
    pub refreshable: bool,
    /// The PKCE challenge, method S256.
    pub code_challenge: &'a str,
}

/// A client's permission to call the tools of one MCP service as a user.
#[derive(Debug, Clone, FromRow)]
pub struct OAuthGrant {
    pub grant_id: Uuid,
    pub user_id: Uuid,
    pub org_id: Uuid,
    pub env_id: Uuid,
    pub service: String,
    pub resource: String,
    pub client_id: String,
    pub client_name: String,
    redirect_uri: String,
    refreshable: bool,
    code_hash: Vec<u8>,
    code_challenge: String,
    code_expires_at: DateTime<Utc>,
    exchanged_at: Option<DateTime<Utc>>,
    access_hash: Option<Vec<u8>>,
    access_expires_at: Option<DateTime<Utc>>,
    previous_access_hash: Option<Vec<u8>>,
    previous_access_expires_at: Option<DateTime<Utc>>,
    refresh_hash: Option<Vec<u8>>,
    previous_refresh_hash: Option<Vec<u8>>,
    rotation_salt: Option<Vec<u8>>,
    refreshed_at: Option<DateTime<Utc>>,
    pub expires_at: DateTime<Utc>,
    revoked_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
}

/// The answer to a token request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tokens {
    pub access_token: String,
    /// Seconds.
    pub expires_in: i64,
    pub refresh_token: Option<String>,
}

fn random_secret() -> String {
    use rand::Rng;
    let mut bytes = [0u8; SECRET_BYTES];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn hash(secret: &str) -> Vec<u8> {
    Sha256::digest(secret.as_bytes()).to_vec()
}

fn matches(secret: &str, stored: Option<&Vec<u8>>) -> bool {
    stored.is_some_and(|stored| {
        // Compare every byte, so timing says nothing about the stored hash.
        let hash = hash(secret);
        hash.len() == stored.len()
            && hash
                .iter()
                .zip(stored)
                .fold(0, |diff, (a, b)| diff | (a ^ b))
                == 0
    })
}

fn encode(prefix: &str, grant_id: &Uuid, secret: &str) -> String {
    format!("{prefix}{}_{secret}", grant_id.simple())
}

fn decode<'a>(prefix: &str, token: &'a str) -> Option<(Uuid, &'a str)> {
    let (grant_id, secret) = token.strip_prefix(prefix)?.split_once('_')?;
    let well_formed = grant_id.len() == 32 && secret.len() == SECRET_BYTES * 2;
    Some((
        Uuid::try_parse(grant_id).ok().filter(|_| well_formed)?,
        secret,
    ))
}

/// The secrets that replace a refresh token. Only the token's holder and the
/// stored salt give them, so the same token gives the same answer again while
/// nothing in the database is worth stealing.
fn next_secrets(refresh_secret: &str, salt: &[u8]) -> (String, String) {
    let derive = |label: &str| {
        let mut hasher = Sha256::new();
        hasher.update(refresh_secret.as_bytes());
        hasher.update(label.as_bytes());
        hasher.update(salt);
        hex::encode(hasher.finalize())
    };
    (derive("access"), derive("refresh"))
}

/// Clients differ on whether a resource ends in a slash.
fn same_resource(granted: &str, asked: Option<&str>) -> bool {
    asked.is_none_or(|asked| asked.trim_end_matches('/') == granted.trim_end_matches('/'))
}

const UNKNOWN_TOKEN: GrantError = GrantError::Invalid("The token is unknown or has expired");

impl OAuthGrant {
    pub fn is_access_token(token: &str) -> bool {
        token.starts_with(ACCESS_PREFIX)
    }

    /// Record what a user allowed. Returns the authorization code.
    pub async fn create(db: &DatabasePool, grant: NewGrant<'_>) -> Result<String, sqlx::Error> {
        let grant_id = Uuid::now_v7();
        let secret = random_secret();
        let now = Utc::now();
        on_pool!(db, |pool| sqlx::query(
            "INSERT INTO oauth_grant (grant_id, user_id, org_id, env_id, service, resource,
                 client_id, client_name, redirect_uri, refreshable, code_hash, code_challenge,
                 code_expires_at, expires_at, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
        )
        .bind(grant_id)
        .bind(grant.user_id)
        .bind(grant.org_id)
        .bind(grant.env_id)
        .bind(grant.service)
        .bind(grant.resource)
        .bind(grant.client_id)
        .bind(grant.client_name)
        .bind(grant.redirect_uri)
        .bind(grant.refreshable)
        .bind(hash(&secret))
        .bind(grant.code_challenge)
        .bind(now + CODE_TTL)
        .bind(now + CODE_TTL)
        .bind(now)
        .execute(pool) => rows)?;
        Ok(encode(CODE_PREFIX, &grant_id, &secret))
    }

    async fn get(db: &DatabasePool, grant_id: &Uuid) -> Result<Option<Self>, sqlx::Error> {
        on_pool!(db, |pool| sqlx::query_as::<_, Self>(
            "SELECT * FROM oauth_grant WHERE grant_id = $1"
        )
        .bind(grant_id)
        .fetch_optional(pool))
    }

    /// Exchange an authorization code for tokens. A code works once: using it
    /// again ends the grant, because one of the two callers stole it.
    pub async fn exchange_code(
        db: &DatabasePool,
        code: &str,
        client_id: &str,
        redirect_uri: Option<&str>,
        verifier: &str,
        resource: Option<&str>,
    ) -> Result<Tokens, GrantError> {
        const UNKNOWN: GrantError =
            GrantError::Invalid("The authorization code is unknown or has expired");
        const USED: GrantError = GrantError::Invalid("The authorization code was already used");
        let (grant_id, secret) = decode(CODE_PREFIX, code).ok_or(UNKNOWN)?;
        let grant = Self::get(db, &grant_id).await?.ok_or(UNKNOWN)?;
        let now = Utc::now();
        if !matches(secret, Some(&grant.code_hash)) || grant.client_id != client_id {
            return Err(UNKNOWN);
        }
        if grant.exchanged_at.is_some() {
            Self::revoke(db, &grant_id).await?;
            return Err(USED);
        }
        if grant.revoked_at.is_some() || grant.code_expires_at <= now {
            return Err(UNKNOWN);
        }
        if redirect_uri.is_some_and(|uri| uri != grant.redirect_uri) {
            return Err(GrantError::Invalid(
                "redirect_uri is not the one the code was sent to",
            ));
        }
        let challenge = BASE64_URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        if challenge != grant.code_challenge {
            return Err(GrantError::Invalid(
                "code_verifier does not match the code_challenge",
            ));
        }
        if !same_resource(&grant.resource, resource) {
            return Err(GrantError::WrongResource);
        }

        let access = random_secret();
        let refresh = grant.refreshable.then(random_secret);
        let expires_at = now
            + match refresh {
                Some(_) => GRANT_TTL,
                None => ACCESS_TTL,
            };
        let updated = on_pool!(db, |pool| sqlx::query(
            "UPDATE oauth_grant
             SET exchanged_at = $2, access_hash = $3, access_expires_at = $4,
                 refresh_hash = $5, expires_at = $6
             WHERE grant_id = $1 AND exchanged_at IS NULL AND revoked_at IS NULL",
        )
        .bind(grant_id)
        .bind(now)
        .bind(hash(&access))
        .bind(now + ACCESS_TTL)
        .bind(refresh.as_deref().map(hash))
        .bind(expires_at)
        .execute(pool) => rows)?;
        if updated == 0 {
            Self::revoke(db, &grant_id).await?;
            return Err(USED);
        }
        Ok(Tokens {
            access_token: encode(ACCESS_PREFIX, &grant_id, &access),
            expires_in: ACCESS_TTL.num_seconds(),
            refresh_token: refresh.map(|secret| encode(REFRESH_PREFIX, &grant_id, &secret)),
        })
    }

    /// The grant of a refresh token that may be used, before it is used.
    pub async fn of_refresh_token(
        db: &DatabasePool,
        token: &str,
        client_id: &str,
    ) -> Result<Self, GrantError> {
        let (grant_id, secret) = decode(REFRESH_PREFIX, token).ok_or(UNKNOWN_TOKEN)?;
        let grant = Self::get(db, &grant_id).await?.ok_or(UNKNOWN_TOKEN)?;
        let now = Utc::now();
        if grant.client_id != client_id || grant.revoked_at.is_some() || grant.expires_at <= now {
            return Err(UNKNOWN_TOKEN);
        }
        if matches(secret, grant.refresh_hash.as_ref()) {
            return Ok(grant);
        }
        if !matches(secret, grant.previous_refresh_hash.as_ref()) {
            return Err(UNKNOWN_TOKEN);
        }
        if grant
            .refreshed_at
            .is_some_and(|at| at + REFRESH_GRACE > now)
        {
            return Ok(grant);
        }
        Self::revoke(db, &grant_id).await?;
        Err(GrantError::Invalid("The refresh token was already used"))
    }

    /// Replace a refresh token with new tokens. Repeating one that was just
    /// replaced gives the same tokens again; repeating it later ends the
    /// grant, because one of the two callers stole it.
    pub async fn refresh(
        db: &DatabasePool,
        token: &str,
        client_id: &str,
        resource: Option<&str>,
    ) -> Result<Tokens, GrantError> {
        // A second try sees what a concurrent refresh did.
        for _ in 0..2 {
            let grant = Self::of_refresh_token(db, token, client_id).await?;
            if !same_resource(&grant.resource, resource) {
                return Err(GrantError::WrongResource);
            }
            let (_, secret) = decode(REFRESH_PREFIX, token).ok_or(UNKNOWN_TOKEN)?;
            let now = Utc::now();
            let answer = |salt: &[u8], expires_at: DateTime<Utc>| {
                let (access, refresh) = next_secrets(secret, salt);
                Tokens {
                    access_token: encode(ACCESS_PREFIX, &grant.grant_id, &access),
                    expires_in: (expires_at - now).num_seconds().max(1),
                    refresh_token: Some(encode(REFRESH_PREFIX, &grant.grant_id, &refresh)),
                }
            };
            if !matches(secret, grant.refresh_hash.as_ref()) {
                let salt = grant.rotation_salt.as_deref().ok_or(UNKNOWN_TOKEN)?;
                return Ok(answer(salt, grant.access_expires_at.unwrap_or(now)));
            }
            let salt = Sha256::digest(random_secret()).to_vec();
            let (access, refresh) = next_secrets(secret, &salt);
            let updated = on_pool!(db, |pool| sqlx::query(
                "UPDATE oauth_grant
                 SET previous_access_hash = access_hash,
                     previous_access_expires_at = access_expires_at,
                     previous_refresh_hash = refresh_hash,
                     access_hash = $3, access_expires_at = $4, refresh_hash = $5,
                     rotation_salt = $6, refreshed_at = $7, expires_at = $8
                 WHERE grant_id = $1 AND refresh_hash = $2 AND revoked_at IS NULL",
            )
            .bind(grant.grant_id)
            .bind(hash(secret))
            .bind(hash(&access))
            .bind(now + ACCESS_TTL)
            .bind(hash(&refresh))
            .bind(&salt)
            .bind(now)
            .bind(now + GRANT_TTL)
            .execute(pool) => rows)?;
            if updated == 1 {
                return Ok(answer(&salt, now + ACCESS_TTL));
            }
        }
        Err(UNKNOWN_TOKEN)
    }

    /// The grant of a live access token. The caller checks that the grant is
    /// for its resource and that the user still has access to it.
    pub async fn verify_access_token(db: &DatabasePool, token: &str) -> Result<Self, GrantError> {
        let (grant_id, secret) = decode(ACCESS_PREFIX, token).ok_or(UNKNOWN_TOKEN)?;
        let grant = Self::get(db, &grant_id).await?.ok_or(UNKNOWN_TOKEN)?;
        let now = Utc::now();
        let live = |hash: &Option<Vec<u8>>, expires_at: Option<DateTime<Utc>>| {
            matches(secret, hash.as_ref()) && expires_at.is_some_and(|at| at > now)
        };
        if grant.revoked_at.is_none()
            && (live(&grant.access_hash, grant.access_expires_at)
                || live(
                    &grant.previous_access_hash,
                    grant.previous_access_expires_at,
                ))
        {
            Ok(grant)
        } else {
            Err(UNKNOWN_TOKEN)
        }
    }

    /// Record a use, at most once a minute.
    pub async fn touch(&self, db: &DatabasePool) -> Result<(), sqlx::Error> {
        let now = Utc::now();
        if self
            .last_used_at
            .is_some_and(|at| at + Duration::minutes(1) > now)
        {
            return Ok(());
        }
        on_pool!(db, |pool| sqlx::query(
            "UPDATE oauth_grant SET last_used_at = $2 WHERE grant_id = $1",
        )
        .bind(self.grant_id)
        .bind(now)
        .execute(pool) => rows)?;
        Ok(())
    }

    async fn revoke(db: &DatabasePool, grant_id: &Uuid) -> Result<(), sqlx::Error> {
        on_pool!(db, |pool| sqlx::query(
            "UPDATE oauth_grant SET revoked_at = $2 WHERE grant_id = $1 AND revoked_at IS NULL",
        )
        .bind(grant_id)
        .bind(Utc::now())
        .execute(pool) => rows)?;
        Ok(())
    }

    /// End the grant of an access or refresh token a client gives up. An
    /// unknown token is already as good as revoked (RFC 7009).
    pub async fn revoke_token(
        db: &DatabasePool,
        token: &str,
        client_id: &str,
    ) -> Result<(), sqlx::Error> {
        let decoded = decode(REFRESH_PREFIX, token).or_else(|| decode(ACCESS_PREFIX, token));
        let Some((grant_id, secret)) = decoded else {
            return Ok(());
        };
        let Some(grant) = Self::get(db, &grant_id).await? else {
            return Ok(());
        };
        let known = [
            &grant.refresh_hash,
            // The client may not have seen the answer to its last refresh.
            &grant.previous_refresh_hash,
            &grant.access_hash,
            &grant.previous_access_hash,
        ]
        .into_iter()
        .any(|hash| matches(secret, hash.as_ref()));
        if known && grant.client_id == client_id {
            Self::revoke(db, &grant_id).await?;
        }
        Ok(())
    }

    /// The grants a user can still revoke, newest first.
    pub async fn list_active_by_user(
        db: &DatabasePool,
        user_id: &Uuid,
    ) -> Result<Vec<Self>, sqlx::Error> {
        on_pool!(db, |pool| sqlx::query_as::<_, Self>(
            "SELECT * FROM oauth_grant
             WHERE user_id = $1 AND revoked_at IS NULL AND exchanged_at IS NOT NULL
               AND expires_at > $2
             ORDER BY created_at DESC",
        )
        .bind(user_id)
        .bind(Utc::now())
        .fetch_all(pool))
    }

    /// Whether the user had such a grant to revoke.
    pub async fn revoke_by_user(
        db: &DatabasePool,
        user_id: &Uuid,
        grant_id: &Uuid,
    ) -> Result<bool, sqlx::Error> {
        let updated = on_pool!(db, |pool| sqlx::query(
            "UPDATE oauth_grant SET revoked_at = $3
             WHERE grant_id = $1 AND user_id = $2 AND revoked_at IS NULL",
        )
        .bind(grant_id)
        .bind(user_id)
        .bind(Utc::now())
        .execute(pool) => rows)?;
        Ok(updated > 0)
    }

    /// Delete grants that can no longer be used, and clients nobody uses.
    pub async fn cleanup(db: &DatabasePool) -> Result<u64, sqlx::Error> {
        let now = Utc::now();
        let grants = on_pool!(db, |pool| sqlx::query(
            "DELETE FROM oauth_grant WHERE expires_at < $1 OR revoked_at < $1",
        )
        .bind(now - Duration::days(1))
        .execute(pool) => rows)?;
        let clients = on_pool!(db, |pool| sqlx::query(
            "DELETE FROM oauth_client
             WHERE last_used_at < $1 OR (last_used_at IS NULL AND created_at < $2)",
        )
        .bind(now - CLIENT_RETENTION)
        .bind(now - UNUSED_CLIENT_RETENTION)
        .execute(pool) => rows)?;
        Ok(grants + clients)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{insert_test_data, test_db};

    const CLIENT: &str = "https://app.example.com/client.json";
    const CALLBACK: &str = "https://app.example.com/callback";
    const RESOURCE: &str = "https://api.example.com/mcp/acme/production/billing";
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

    async fn code(db: &DatabasePool, refreshable: bool) -> String {
        let data = insert_test_data(db).await.unwrap();
        let grant = NewGrant {
            user_id: data.user_id,
            org_id: data.org_id,
            env_id: data.env_id,
            service: "billing",
            resource: RESOURCE,
            client_id: CLIENT,
            client_name: "Example",
            redirect_uri: CALLBACK,
            refreshable,
            code_challenge: CHALLENGE,
        };
        OAuthGrant::create(db, grant).await.unwrap()
    }

    async fn exchange(db: &DatabasePool, code: &str) -> Result<Tokens, GrantError> {
        let resource = Some(RESOURCE);
        OAuthGrant::exchange_code(db, code, CLIENT, Some(CALLBACK), VERIFIER, resource).await
    }

    async fn refresh(db: &DatabasePool, token: &str) -> Result<Tokens, GrantError> {
        OAuthGrant::refresh(db, token, CLIENT, None).await
    }

    async fn is_live(db: &DatabasePool, token: &str) -> bool {
        OAuthGrant::verify_access_token(db, token).await.is_ok()
    }

    /// Move a time of the only grant into the past.
    async fn set_past(db: &DatabasePool, column: &str, by: Duration) {
        let statement = format!("UPDATE oauth_grant SET {column} = $1");
        on_pool!(db, |pool| sqlx::query(sqlx::AssertSqlSafe(statement))
            .bind(Utc::now() - by)
            .execute(pool) => rows)
        .unwrap();
    }

    async fn count(db: &DatabasePool, table: &str) -> i64 {
        let statement = format!("SELECT COUNT(*) FROM {table}");
        on_pool!(db, |pool| sqlx::query_scalar(sqlx::AssertSqlSafe(
            statement
        ))
        .fetch_one(pool))
        .unwrap()
    }

    #[tokio::test]
    async fn a_code_expires_and_ends_its_grant_when_reused() {
        let db = test_db().await;
        let first = code(&db, true).await;
        let tokens = exchange(&db, &first).await.unwrap();
        assert!(is_live(&db, &tokens.access_token).await);
        assert!(exchange(&db, &first).await.is_err());
        assert!(!is_live(&db, &tokens.access_token).await);
        assert!(refresh(&db, &tokens.refresh_token.unwrap()).await.is_err());

        let db = test_db().await;
        let late = code(&db, true).await;
        set_past(&db, "code_expires_at", Duration::seconds(1)).await;
        assert!(exchange(&db, &late).await.is_err());
    }

    #[tokio::test]
    async fn only_one_of_two_exchanges_at_once_succeeds() {
        let db = test_db().await;
        let code = code(&db, true).await;
        let (a, b) = tokio::join!(exchange(&db, &code), exchange(&db, &code));
        let tokens: Vec<Tokens> = [a, b].into_iter().filter_map(Result::ok).collect();
        assert_eq!(tokens.len(), 1);
        assert!(!is_live(&db, &tokens[0].access_token).await);
    }

    #[tokio::test]
    async fn a_refresh_can_be_repeated_only_right_away() {
        let db = test_db().await;
        let first = exchange(&db, &code(&db, true).await).await.unwrap();
        let old = first.refresh_token.unwrap();
        // As two processes of one client do.
        let (a, b) = tokio::join!(refresh(&db, &old), refresh(&db, &old));
        let (second, repeated) = (a.unwrap(), b.unwrap());
        assert_eq!(second.access_token, repeated.access_token);
        assert_eq!(second.refresh_token, repeated.refresh_token);
        let current = second.refresh_token.unwrap();
        assert_ne!(current, old);
        assert!(is_live(&db, &first.access_token).await);

        set_past(&db, "refreshed_at", REFRESH_GRACE).await;
        assert!(refresh(&db, &old).await.is_err());
        assert!(refresh(&db, &current).await.is_err());
        assert!(!is_live(&db, &second.access_token).await);
    }

    /// Someone who guesses at a grant's tokens must not be able to end it.
    #[tokio::test]
    async fn an_unknown_token_does_nothing() {
        let db = test_db().await;
        let tokens = exchange(&db, &code(&db, true).await).await.unwrap();
        let refresh_token = tokens.refresh_token.unwrap();
        let (grant_id, _) = decode(REFRESH_PREFIX, &refresh_token).unwrap();
        let guess = encode(REFRESH_PREFIX, &grant_id, &random_secret());
        for token in [
            guess.as_str(),
            "",
            "or_",
            "or__",
            "or_é_é",
            &tokens.access_token,
        ] {
            assert!(refresh(&db, token).await.is_err(), "{token}");
        }
        assert!(!is_live(&db, &refresh_token).await);
        OAuthGrant::revoke_token(&db, &guess, CLIENT).await.unwrap();
        OAuthGrant::revoke_token(&db, &refresh_token, "someone-else")
            .await
            .unwrap();
        assert!(is_live(&db, &tokens.access_token).await);
        OAuthGrant::revoke_token(&db, &refresh_token, CLIENT)
            .await
            .unwrap();
        assert!(!is_live(&db, &tokens.access_token).await);
    }

    #[tokio::test]
    async fn the_refresh_token_before_the_newest_can_end_the_grant() {
        let db = test_db().await;
        let first = exchange(&db, &code(&db, true).await).await.unwrap();
        let old = first.refresh_token.unwrap();
        let second = refresh(&db, &old).await.unwrap();
        OAuthGrant::revoke_token(&db, &old, CLIENT).await.unwrap();
        assert!(!is_live(&db, &second.access_token).await);
    }

    #[tokio::test]
    async fn tokens_and_grants_run_out() {
        let db = test_db().await;
        let tokens = exchange(&db, &code(&db, false).await).await.unwrap();
        assert_eq!(tokens.refresh_token, None);
        assert_eq!(tokens.expires_in, 3600);
        set_past(&db, "access_expires_at", Duration::seconds(1)).await;
        assert!(!is_live(&db, &tokens.access_token).await);

        let db = test_db().await;
        let tokens = exchange(&db, &code(&db, true).await).await.unwrap();
        set_past(&db, "expires_at", Duration::seconds(1)).await;
        assert!(refresh(&db, &tokens.refresh_token.unwrap()).await.is_err());
        assert_eq!(count(&db, "oauth_grant").await, 1);
        OAuthGrant::cleanup(&db).await.unwrap();
        assert_eq!(count(&db, "oauth_grant").await, 1);
        set_past(&db, "expires_at", Duration::days(2)).await;
        OAuthGrant::cleanup(&db).await.unwrap();
        assert_eq!(count(&db, "oauth_grant").await, 0);
    }

    #[tokio::test]
    async fn a_client_nobody_uses_is_forgotten() {
        let db = test_db().await;
        let uris = [CALLBACK.to_string()];
        let unused = OAuthClient::register(&db, "Unused", &uris, false)
            .await
            .unwrap();
        let used = OAuthClient::register(&db, "Used", &uris, true)
            .await
            .unwrap();
        OAuthClient::touch(&db, &used.client_id).await.unwrap();
        let used_at = async || -> Option<DateTime<Utc>> {
            on_pool!(&db, |pool| sqlx::query_scalar(
                "SELECT last_used_at FROM oauth_client WHERE client_id = $1",
            )
            .bind(used.client_id)
            .fetch_one(pool))
            .unwrap()
        };
        // Once a day is enough.
        let first = used_at().await;
        assert!(first.is_some());
        OAuthClient::touch(&db, &used.client_id).await.unwrap();
        assert_eq!(used_at().await, first);
        on_pool!(&db, |pool| sqlx::query("UPDATE oauth_client SET created_at = $1")
            .bind(Utc::now() - Duration::days(31))
            .execute(pool) => rows)
        .unwrap();
        OAuthGrant::cleanup(&db).await.unwrap();
        assert!(
            OAuthClient::get(&db, &unused.client_id)
                .await
                .unwrap()
                .is_none()
        );
        let kept = OAuthClient::get(&db, &used.client_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.redirect_uris.0, uris);
        assert!(kept.refreshable);
    }
}
