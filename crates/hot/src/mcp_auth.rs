//! Who may call an MCP tool: the `auth` setting of its `mcp` meta.
//!
//! ```hot
//! meta {mcp: {service: "billing", auth: "none"}}
//! meta {mcp: {service: "billing", auth: "hot"}}
//! meta {mcp: {service: "billing", auth: {
//!     issuer: "https://acme.us.auth0.com/",
//!     scopes: ["invoices:read"],
//! }}}
//! ```

use serde_json::{Value as JsonValue, json};

/// Access tokens from the customer's own identity provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpOAuth {
    /// The provider's issuer identifier, exactly as its tokens spell it.
    pub issuer: String,
    /// Scopes a token needs, all of them.
    pub scopes: Vec<String>,
    /// The audience tokens carry when the provider does not put the tool's MCP
    /// URL in them.
    pub audience: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpAuth {
    /// A Hot credential with permission for the tool.
    Required,
    /// Anyone.
    None,
    /// A member of the organization who signed in with their Hot account, or a
    /// Hot credential as for `Required`.
    Hot,
    /// A token from `McpOAuth::issuer`, or a Hot credential as for `Required`.
    OAuth(McpOAuth),
}

impl McpAuth {
    /// Read the setting of a compiled or stored tool. A missing one is
    /// `Required`. Callers that cannot report the error must use `Required`
    /// for it too, so a mistake never opens a tool.
    pub fn parse(setting: Option<&JsonValue>) -> Result<Self, String> {
        match setting {
            None | Some(JsonValue::Null) => Ok(Self::Required),
            Some(JsonValue::String(mode)) if mode == "required" => Ok(Self::Required),
            Some(JsonValue::String(mode)) if mode == "none" => Ok(Self::None),
            Some(JsonValue::String(mode)) if mode == "hot" => Ok(Self::Hot),
            Some(JsonValue::Object(fields)) => McpOAuth::parse(fields).map(Self::OAuth),
            Some(other) => Err(format!(
                "`auth` must be \"required\", \"none\", \"hot\" or a map with an `issuer`, not {other}"
            )),
        }
    }

    pub fn is_public(&self) -> bool {
        matches!(self, Self::None)
    }

    pub fn oauth(&self) -> Option<&McpOAuth> {
        match self {
            Self::OAuth(oauth) => Some(oauth),
            _ => None,
        }
    }

    /// Whether callers may sign in: the tool takes access tokens.
    pub fn signs_in(&self) -> bool {
        matches!(self, Self::Hot | Self::OAuth(_))
    }

    /// The setting's short name, for display.
    pub fn mode(&self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::None => "none",
            Self::Hot => "hot",
            Self::OAuth(_) => "oauth",
        }
    }

    /// The form `parse` reads.
    pub fn to_json(&self) -> JsonValue {
        match self {
            Self::Required | Self::None | Self::Hot => json!(self.mode()),
            Self::OAuth(oauth) => {
                let mut value = json!({"issuer": oauth.issuer, "scopes": oauth.scopes});
                if let Some(audience) = &oauth.audience {
                    value["audience"] = json!(audience);
                }
                value
            }
        }
    }
}

impl McpOAuth {
    fn parse(fields: &serde_json::Map<String, JsonValue>) -> Result<Self, String> {
        if let Some(unknown) = fields
            .keys()
            .find(|name| !matches!(name.as_str(), "issuer" | "scopes" | "audience"))
        {
            return Err(format!(
                "`auth` has no field `{unknown}`. Its fields are `issuer`, `scopes` and `audience`"
            ));
        }
        let issuer = fields
            .get("issuer")
            .and_then(JsonValue::as_str)
            .ok_or("`auth` needs an `issuer`: the URL of your identity provider")?;
        check_issuer(issuer)?;
        let scopes = match fields.get("scopes") {
            None | Some(JsonValue::Null) => Vec::new(),
            Some(JsonValue::Array(scopes)) => scopes
                .iter()
                .map(|scope| match scope.as_str() {
                    Some(scope) if is_scope(scope) => Ok(scope.to_string()),
                    _ => Err(format!(
                        "`auth.scopes` has {scope}, which is not a scope: use a string without spaces, quotes or backslashes"
                    )),
                })
                .collect::<Result<_, String>>()?,
            Some(_) => return Err("`auth.scopes` must be a list of strings".to_string()),
        };
        let audience = match fields.get("audience") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(audience)) if !audience.is_empty() => Some(audience.clone()),
            Some(_) => return Err("`auth.audience` must be a non-empty string".to_string()),
        };
        Ok(Self {
            issuer: issuer.to_string(),
            scopes,
            audience,
        })
    }
}

/// An issuer is an HTTPS URL without a query or fragment (RFC 8414 section 2).
/// Plain HTTP is for a provider on the developer's own machine.
pub fn check_issuer(issuer: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(issuer)
        .map_err(|error| format!("`auth.issuer` \"{issuer}\" is not a URL: {error}"))?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        return Err(format!("`auth.issuer` \"{issuer}\" must use https"));
    }
    if url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(format!(
            "`auth.issuer` \"{issuer}\" must not have a query, a fragment or a user name"
        ));
    }
    Ok(url)
}

/// `scope-token` of RFC 6749 section 3.3.
fn is_scope(scope: &str) -> bool {
    !scope.is_empty()
        && scope
            .bytes()
            .all(|byte| matches!(byte, 0x21 | 0x23..=0x5B | 0x5D..=0x7E))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(setting: JsonValue) -> Result<McpAuth, String> {
        McpAuth::parse(Some(&setting))
    }

    #[test]
    fn settings_round_trip() {
        assert_eq!(McpAuth::parse(None), Ok(McpAuth::Required));
        for (setting, mode) in [
            (json!("required"), "required"),
            (json!("none"), "none"),
            (json!("hot"), "hot"),
            (
                json!({"issuer": "https://auth.example.com/", "scopes": ["a:read", "b"]}),
                "oauth",
            ),
            (
                json!({"issuer": "http://localhost:9000", "scopes": [], "audience": "billing"}),
                "oauth",
            ),
        ] {
            let auth = parse(setting.clone()).unwrap();
            assert_eq!(auth.mode(), mode);
            assert_eq!(auth.to_json(), setting);
            assert_eq!(auth.is_public(), mode == "none");
        }
    }

    #[test]
    fn mistakes_are_errors_and_never_public() {
        for (setting, message) in [
            (json!("public"), "must be"),
            (json!("None"), "must be"),
            (json!(false), "must be"),
            (json!({}), "needs an `issuer`"),
            (json!({"issuer": 1}), "needs an `issuer`"),
            (json!({"issuer": "auth.example.com"}), "not a URL"),
            (
                json!({"issuer": "http://auth.example.com"}),
                "must use https",
            ),
            (
                json!({"issuer": "http://localhost.example.com"}),
                "must use https",
            ),
            (json!({"issuer": "https://auth.example.com/?t=1"}), "query"),
            (
                json!({"issuer": "https://me@auth.example.com/"}),
                "user name",
            ),
            (
                json!({"issuer": "https://auth.example.com", "scope": "a"}),
                "no field `scope`",
            ),
            (
                json!({"issuer": "https://auth.example.com", "scopes": "a b"}),
                "list of strings",
            ),
            (
                json!({"issuer": "https://auth.example.com", "scopes": ["a b"]}),
                "not a scope",
            ),
            (
                json!({"issuer": "https://auth.example.com", "audience": ""}),
                "non-empty",
            ),
        ] {
            let error = parse(setting.clone()).unwrap_err();
            assert!(error.contains(message), "{setting}: {error}");
        }
    }
}
