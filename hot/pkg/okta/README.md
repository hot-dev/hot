# okta

[Okta](https://developer.okta.com/docs/api/) Management REST API v1 bindings for Hot: Users and lifecycle transitions (suspend, unsuspend, deactivate), user group/role/app inspections, Groups and membership management, System Log audit queries (`/api/v1/logs`), Event Hook verification and event normalization, SSWS API token and OAuth 2.0 `private_key_jwt` authentication, RFC 5988 `Link` pagination, and PII-redacted error handling. Anything not wrapped is one `::okta::api/call` away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/okta": "0.1.0"
}
```

## Auth & Context Variables

Set `okta.domain` plus **one** authentication flow in Context Variables (or pass per-call credentials in a trailing `opts` Map). When multiple flows are configured, the first present wins in this order: SSWS API token, pre-minted OAuth access token, OAuth 2.0 service app (`private_key_jwt`), or force one with `okta.auth.flow`.

| Context Variable | Required | Secret | Description |
|---|---|---|---|
| `okta.domain` | yes (unless `okta.base.url` or per-call `domain`/`base-url`) | no | Your Okta org domain, e.g. `acme.okta.com` or `https://acme.okta.com` |
| `okta.base.url` | no | no | Explicit org base URL override (defaults to `https://{okta.domain}`) |
| `okta.api.token` | for SSWS flow | yes | Okta SSWS API token (`Authorization: SSWS {token}`) |
| `okta.access.token` | for access-token flow | yes | Pre-minted OAuth 2.0 Bearer access token (`Authorization: Bearer {token}`) |
| `okta.client.id` | for OAuth2 `private_key_jwt` | no | Okta OAuth 2.0 service app client ID (`0oa...`) |
| `okta.private.key` | for OAuth2 `private_key_jwt` | yes | PEM-encoded RSA private key (`RS256`) whose public key is registered on the Okta app |
| `okta.scopes` | for OAuth2 `private_key_jwt` | no | Space-separated Okta Management API scopes, e.g. `okta.users.read okta.groups.read okta.logs.read` |
| `okta.key.id` | no | no | Optional JWK `kid` included in the signed `private_key_jwt` header (required by Okta when multiple public keys are registered) |
| `okta.auth.flow` | no | no | Force a specific flow: `"ssws"`, `"access-token"`, or `"oauth2"` |
| `okta.token.ttl` | no | no | Fallback cache TTL in seconds when the token response omits `expires_in` (default `3600`) |
| `okta.hook.secret` | for Event Hooks | yes | Shared secret sent in Okta's Event Hook `Authorization` header |

For the `oauth2` flow, the package signs an `RS256` client assertion JWT (`iss` = `sub` = `client_id`, `aud` = `https://{domain}/oauth2/v1/token`, unique `jti`, 5-minute `exp`) and exchanges it via `POST https://{domain}/oauth2/v1/token` (`grant_type=client_credentials`, `client_assertion_type=urn:ietf:params:oauth:client-assertion-type:jwt-bearer`). Minted Bearer tokens are cached in context for the run under a SHA-256 hash of the credentials.

## Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (or `::okta::api/RequestOptions`), so one run can target multiple Okta orgs or switch between read-only and privileged tokens:

```hot
tenant {
  domain: "tenant-b.okta.com",
  api-token: ::hot::ctx/get("tenant-b.okta.token")
}

user ::okta::users/get-user("00u1234567890abcdef", tenant)
events ::okta::logs/list-events({limit: 25}, tenant)
```

Supported `opts` keys: `domain`, `base-url`, `api-token`, `access-token`, `client-id`, `private-key`, `key-id`, `scopes` (`Str` or `Vec<Str>`), `flow`, and `token-ttl`.

- Any explicit credential, `domain`, or `base-url` key that is blank or `null` returns an `Err` naming the key and never falls back to context.
- Passing `domain` or `base-url` in `opts` requires per-call credentials so context secrets are never sent to a custom host.
- Every credential is masked with `::hot::ctx/mark-secret`.

## Quick start

```hot
::users ::okta::users
::groups ::okta::groups
::logs ::okta::logs

// List active users and inspect one user's access
page ::users/list-users({filter: "status eq \"ACTIVE\"", limit: 50})
user first(page.items)
groups ::users/list-user-groups(user.id)
roles ::users/list-user-roles(user.id)
apps ::users/list-user-apps(user.id)

// Audit staff lifecycle and group membership changes from the System Log
audit ::logs/list-all-events({
  since: "2026-06-01T00:00:00Z",
  until: "2026-06-02T00:00:00Z",
  filter: "eventType sw \"user.lifecycle\" or eventType sw \"group.user_membership\"",
  limit: 200
}, 1000)
map(audit, ::logs/normalize-event)
```

## Functions by area

**`::okta`** (top-level constants & convenience re-exports): `API_PREFIX`, `TOKEN_PATH`, `CLIENT_ASSERTION_TYPE`, `DEFAULT_LIMIT`, `DEFAULT_LOG_LIMIT`, `DEFAULT_MAX_ITEMS`, `call`, `list-users`, `get-user`, `list-groups`, `list-events`, `verification-response`, `verify-authorization`, `parse-events`.

**`::okta::users`**: `list-users`, `list-all-users`, `get-user`, `list-user-groups`, `list-user-roles`, `list-user-apps`, `create-user`, `update-user`, `suspend-user`, `unsuspend-user`, `deactivate-user`, plus pure request builders (`list-users-query`, `list-users-request`, `create-user-request`, `update-user-request`, `lifecycle-request`).

**`::okta::groups`**: `list-groups`, `list-all-groups`, `get-group`, `list-group-users`, `list-all-group-users`, `list-group-roles`, `add-user-to-group`, `remove-user-from-group`, plus pure request builders (`list-groups-query`, `list-groups-request`, `group-user-request`).

**`::okta::logs`**: `list-events`, `list-all-events`, `list-events-query`, `list-events-request`, `normalize-event`.

**`::okta::hooks`**: `verification-challenge`, `verification-response`, `verify-authorization`, `dedupe-key`, `parse-event`, `parse-events`, `construct-events`.

**`::okta::api`**: `resolve`, `resolve-from`, `call`, `send`, `send-raw`, `list-page`, `collect`, `collect-links`, `parse-next-link`, `extract-after`, `build-request`, `compact`, `query-string`, `seg`, `is-retryable`, `retry-after`, `error-status`, `rate-limit-remaining`, `rate-limit-reset`, `invalidate-token`, `build-client-assertion-claims`, `sign-client-assertion`, `build-token-request-body`, `redact`, `redact-text`.

## Event Hooks

Handle Okta's one-time `GET` verification challenge and ongoing `POST` event batches in a single webhook handler:

```hot
::hooks ::okta::hooks
::store ::hot::store

seen ::store/Map({name: "okta-hook-events"})

okta-event-hook
meta {webhook: {service: "okta", path: "/okta/events"}, secret-headers: ["authorization"]}
fn (request) {
  cond {
    eq(uppercase(request.method), "GET") => { ::hooks/verification-response(request) }
    => {
      events ::hooks/construct-events(request)
      cond {
        is-err(events) => { ::hot::http/HttpResponse({status: 401, body: "unauthorized"}) }
        => {
          fresh filter(events, (ev) {
            key ::hooks/dedupe-key(ev)
            and(is-some(key), is-null(::store/get(seen, key)))
          })
          // Process `fresh` and record each event's dedupe-key in `seen`
          ::hot::http/HttpResponse({status: 200, body: {received: length(fresh)}})
        }
      }
    }
  }
}
```

`verify-authorization` uses constant-time comparison (`secure-compare`) and fails closed on an empty secret or missing header. Because Okta Event Hooks authenticate via a static header without a signed timestamp and may retry failed deliveries, always deduplicate on each event's `dedupe-key` (`uuid`).

## Errors, pagination, and PII handling

- **Typed errors (`HttpError`)**: Non-2xx responses return `err(HttpError)` lifting Okta's `errorCode`, `errorSummary`, `errorLink`, `errorId`, `errorCauses`, and `Retry-After` (`retry-after`). OAuth 2.0 `{error, error_description}` failures map into the same `HttpError` shape.
- **No silent retries**: Check `::okta::api/is-retryable(e)` (`408`, `429`, `500`, `502`, `503`, `504`) and `::okta::api/retry-after(e)` (or `rate-limit-reset(headers)`), and let a Hot handler or schedule `retry` policy back off.
- **PII & secret redaction**: `HttpError` bodies, summaries, causes, and messages redact emails, phone numbers, SSNs, `SSWS`/`Bearer` tokens, JWTs, PEM keys, and sensitive keys (`email`, `login`, `password`, `mobilePhone`, `recoveryAnswer`, etc.) while keeping `errorCode`, `errorLink`, and `errorId` intact for debugging and Okta Support.
- **RFC 5988 `Link` pagination**: List functions return a `Page` (`{items, next-link, after}`). `list-all-*` follows `rel="next"` links (verifying every link stays on your configured Okta origin) and stops immediately on an empty page so open-ended System Log polling queries never loop infinitely.

## Notes and limits

- Okta Management APIs require the **Org Authorization Server** (`/oauth2/v1/token`), not a custom authorization server (`/oauth2/default/v1/token`).
- `update-user` uses `POST /api/v1/users/{id}` (partial update) so omitted profile attributes are preserved. For strict full replacement (`PUT /api/v1/users/{id}`), use `::okta::api/call("PUT", "/users/{id}", body)`.
- Okta System Log `/api/v1/logs` limits `limit` to `1..1000` (default `100`). For polling requests without `until`, use `sortOrder: "ASCENDING"` and persist `page.after` or `page.next-link` across runs.
- `add-user-to-group` (`PUT`) and `remove-user-from-group` (`DELETE`) return HTTP `204 No Content`, which resolves to `null`.
- Unwrapped endpoints (Apps, Factors/Authenticators, Policies, Authorization Servers, Inline Hooks, etc.) are accessible via `::okta::api/call`.

## License

Apache-2.0 — see [LICENSE](LICENSE).
