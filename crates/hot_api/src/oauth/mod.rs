//! OAuth access tokens, from other identity providers and from Hot itself.

pub(crate) mod issuer;

/// Whether a bearer token is an access token. Only the MCP service it is for
/// can check one.
pub(crate) fn is_access_token(token: &str) -> bool {
    issuer::is_jwt(token) || hot::db::oauth::OAuthGrant::is_access_token(token)
}
