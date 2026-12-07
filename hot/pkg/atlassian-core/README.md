# atlassian-core

Shared Atlassian Cloud REST API foundation for Hot, powering `hot.dev/jira` and `hot.dev/confluence`. Provides Basic (email + API token) and OAuth 2.0 (3LO) credential resolution (from context or per call), a per-run token cache with refresh-token rotation tracking, OAuth consent and `accessible-resources` helpers, authenticated HTTP helpers, Jira and Confluence error parsing with retry classification, offset and cursor pagination, and Atlassian Document Format (ADF) text extraction and document builders.

## Install

Add `hot.dev/atlassian-core` to your project's dependencies in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/atlassian-core": "0.1.0"
}
```

Depends on `hot.dev/oauth2` (`0.2.2`).

## Authentication & Context Variables

Configure **one** authentication method in Context Variables. When multiple are present, they are checked in the order shown below:

| Auth Mode | Context Variables | Description |
|---|---|---|
| OAuth 2.0 Access Token | `atlassian.access.token`, `atlassian.cloud.id` | Ready OAuth 2.0 (3LO) bearer token targeting `https://api.atlassian.com/ex/{product}/{cloudId}` |
| OAuth 2.0 Refresh Token | `atlassian.oauth.refresh-token`, `atlassian.client.id`, `atlassian.client.secret`, `atlassian.cloud.id` | User OAuth 2.0 (3LO) refresh token exchanged at `https://auth.atlassian.com/oauth/token` and cached for the run |
| Basic Auth (API Token) | `atlassian.email`, `atlassian.api.token`, `atlassian.site` | Atlassian account email + API token against `https://{site}` (e.g. `acme.atlassian.net` or `acme`) |
| Optional Base URL | `atlassian.base.url` | Optional gateway/proxy override (e.g. `https://proxy.example.com`) |

### Per-call credentials (`opts`)

Every API-calling function accepts an optional trailing `opts` Map so multi-tenant apps can act across many Atlassian sites in parallel without touching context:

| `opts` key | Purpose |
|---|---|
| `token`, `cloud-id` | Per-call OAuth 2.0 access token |
| `refresh-token`, `client-id`, `client-secret`, `cloud-id` | Per-call OAuth 2.0 refresh credentials |
| `email`, `api-token`, `site` | Per-call Basic auth credentials |
| `base-url` | Custom base URL override (requires per-call credentials in the same `opts`) |
| `headers` | Additional HTTP headers merged onto the request |

Safety guarantees:
- Any credential/host key present in `opts` with a blank string or `null` returns `Err(TokenError)` naming the key and **never** falls back to context.
- Passing `base-url` or `site` in `opts` without per-call credentials returns `Err(TokenError)` so context secrets never leak to a custom host.
- All secrets (`token`, `refresh-token`, `client-secret`, `api-token`, Basic header values, and returned OAuth tokens) are masked in call records via `::hot::ctx/mark-secret`.

## Quick start

### Calling Jira or Confluence endpoints

```hot
::api ::atlassian::api
::adf ::atlassian::adf

// Uses configured context credentials (Basic or OAuth 2.0)
me ::api/get-json("jira", "/rest/api/3/myself")

// Per-call credentials for a specific tenant site
spaces ::api/get-json("confluence", "/wiki/api/v2/spaces", {limit: 25}, {
  email: "bot@acme.com",
  api-token: ::hot::ctx/get("tenant.atlassian.api-token"),
  site: "acme.atlassian.net"
})

// Create a Jira comment using ADF builders
comment ::api/post-json("jira", `/rest/api/3/issue/${::api/seg("ENG-42")}/comment`, {
  body: ::adf/doc([
    ::adf/heading(3, "Deployment complete"),
    ::adf/paragraph("Verified in production.")
  ])
})

// Extract plain text from a Jira issue's ADF description
issue ::api/get-json("jira", `/rest/api/3/issue/${::api/seg("ENG-42")}`)
description-text ::adf/to-text(issue.fields.description)
```

### OAuth 2.0 (3LO) consent flow

```hot
::oauth ::atlassian::oauth

client-id ::hot::ctx/get("atlassian.client.id")
client-secret ::hot::ctx/get("atlassian.client.secret")
redirect "https://app.example.com/oauth/atlassian"

// 1. Redirect user to Atlassian consent screen (audience=api.atlassian.com + offline_access included)
consent-url ::oauth/authorize-url(
  client-id,
  redirect,
  ["read:jira-work", "write:jira-work", "read:confluence-content.all"],
  "csrf-state-123"
)

// 2. Exchange authorization code in callback and discover cloudId
tokens ::oauth/exchange-code(client-id, client-secret, "code-from-callback", redirect)
sites ::oauth/accessible-resources(tokens.access_token)
cloud-id first(sites).id
```

### Pagination

```hot
::api ::atlassian::api

// Jira startAt / maxResults / total / isLast pagination
projects ::api/collect-start-at((start) {
  ::api/get-json("jira", "/rest/api/3/project/search", {startAt: start, maxResults: 50})
}, "values", 200)

// Confluence v2 cursor pagination (_links.next / Link header)
pages ::api/collect-cursor((cursor) {
  ::api/get-json("confluence", "/wiki/api/v2/pages", {limit: 50, cursor: cursor})
}, "results", 200)

// Jira /rest/api/3/search/jql nextPageToken pagination
issues ::api/collect-cursor((token) {
  ::api/post-json("jira", "/rest/api/3/search/jql", {
    jql: "project = ENG ORDER BY updated DESC",
    maxResults: 50,
    nextPageToken: token
  })
}, "issues", 200)
```

## Functions by area

- **`::atlassian`**
  - Constants: `AUTH_URL`, `TOKEN_URL`, `ACCESSIBLE_RESOURCES_URL`, `API_BASE`, `AUDIENCE`
- **`::atlassian::auth`**
  - Resolution: `resolve`, `resolve-from`, `credentials-from`, `merge-sources`, `ctx-source`, `has-primary-credential`, `blank-credential`
  - URLs & headers: `product-base-url`, `auth-headers`, `basic-auth-header`, `normalize-site`, `normalize-base-url`, `normalize-scopes`
  - Token cache & rotation: `bearer`, `refresh-token-grant`, `latest-refresh-token`, `token-cache-key`, `rotation-key`, `cache-entry`, `is-fresh`, `evict-token`
  - Secret masking & errors: `TokenError`, `token-error`, `mark-credentials`, `mark-fields`, `mark-token-response`, `is-blank-value`, `parse-int`
- **`::atlassian::oauth`**
  - `authorize-url`, `build-authorize-params`, `authorize-scopes`, `exchange-code`, `refresh-token`, `accessible-resources`, `granted-scopes`, `missing-scopes`, `pkce-verifier`, `pkce-challenge`
- **`::atlassian::api`**
  - Requests: `build-request`, `send`, `request`, `get-json`, `post-json`, `put-json`, `patch-json`, `delete-json`, `get-bytes`, `unwrap`
  - Bodies & URLs: `compact`, `query-string`, `with-query`, `seg`, `api-params`, `credential-opts`, `may-receive-credentials`
  - Errors & retries: `HttpError`, `error-details`, `retry-after`, `is-retryable`, `is-retryable-status`, `header-value`, `body-excerpt`
  - Pagination: `collect-start-at`, `collect-cursor`, `next-cursor`, `parse-link-next`, `extract-cursor`
- **`::atlassian::adf`**
  - Extraction: `to-text`
  - Builders: `doc`, `from-text`, `paragraph`, `heading`, `bullet-list`, `ordered-list`, `code-block`, `text`, `hard-break`

## Notes & limits

- **Rotating refresh tokens**: Atlassian invalidates the previous refresh token every time a refresh grant succeeds. After a run that used refresh credentials, persist `::atlassian::auth/latest-refresh-token(opts)` (or `tokens.refresh_token` from `::atlassian::oauth/refresh-token`).
- **No silent retries**: `atlassian-core` never sleeps or silently retries failed HTTP requests. Check `::atlassian::api/is-retryable(result)` (true for HTTP 408, 429, 500, 502, 503, 504 and connection errors), inspect `HttpError.retry-after`, and configure Hot run-level `retry` policies for backoff.
- **Per-run token cache**: Minted OAuth access tokens are cached only for the duration of a single run (until `expires_in` minus 60 seconds). On HTTP 401 with a cached token, the cache entry is evicted so subsequent calls mint a fresh token.
- **Null stripping**: `build-request` recursively strips `null` values via `compact` before JSON encoding so unset optional fields are never serialized as `null`.

## License

Apache-2.0 - see [LICENSE](LICENSE).
