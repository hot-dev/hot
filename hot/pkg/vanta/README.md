# vanta

[Vanta](https://www.vanta.com) Manage API v1 bindings for Hot: compliance controls, automated tests and failing entities, third-party vendors (security reviews, documents, findings), compliance documents and links, people, frameworks, vulnerabilities, OAuth 2.0 client credentials with per-run token caching, cursor pagination, PII-redacted errors, and Svix webhook verification. Anything not wrapped is one `::vanta::api/call` away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/vanta": "0.1.0"
}
```

## Auth & Context Variables

Configure **either** OAuth 2.0 client credentials (recommended — minted tokens are cached for the run) **or** a pre-minted Bearer access token:

| Context Variable | Required | Description |
|---|---|---|
| `vanta.client.id` | yes (OAuth flow) | Manage Vanta application Client ID from the Vanta Developer Console |
| `vanta.client.secret` | yes (OAuth flow) | Manage Vanta application Client Secret |
| `vanta.scope` | no | Space-separated OAuth scope string; defaults to `"vanta-api.all:read"` (Vanta requires a non-empty `scope`) |
| `vanta.access.token` | yes (direct token flow) | Pre-minted Bearer access token (`Authorization: Bearer <token>`). Takes precedence over client credentials when set |
| `vanta.base.url` | no | Override API v1 base URL (default `https://api.vanta.com/v1`; for Vanta Gov use `https://api.vanta-gov.com/v1`) |
| `vanta.token.url` | no | Override OAuth token URL (default `https://api.vanta.com/oauth/token`, or derived from `vanta.base.url` by replacing `/v1` with `/oauth/token`) |
| `vanta.webhook.secret` | for webhooks | Svix signing secret (`whsec_...`) from your Vanta webhook endpoint settings |

Vanta's `POST /oauth/token` endpoint requires `Content-Type: application/json` (not form-urlencoded) and returns tokens valid for 1 hour (`expires_in: 3600`). Because Vanta caps `/oauth/token` at 25 requests/minute, minted tokens are cached in the run's secret context keyed by a SHA-256 fingerprint of the credentials and refreshed 60 seconds before expiry. Call `::vanta::api/invalidate()` to drop a cached token explicitly.

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (`access-token` / `token`, `client-id`, `client-secret`, `scope`, `base-url`, `token-url`), so a single run can query multiple Vanta tenants:

```hot
tenant {
  client-id: ::hot::ctx/get("tenant_b.vanta.client.id"),
  client-secret: ::hot::ctx/get("tenant_b.vanta.client.secret")
}
page ::vanta::controls/list-controls({pageSize: 50}, tenant)
```

Security guarantees:
- Per-call credentials replace the context identity completely (no mixing `opts.client-id` with `vanta.client.secret`).
- Any explicit credential, `scope`, `base-url`, or `token-url` key that is blank or `null` in `opts` returns an `Err` and never falls back to context.
- Passing `base-url` or `token-url` in `opts` requires per-call credentials so context secrets never leak to a custom host.
- All credentials are masked with `::hot::ctx/mark-secret`.

## Quick start

```hot
::api ::vanta::api
::controls ::vanta::controls
::vendors ::vanta::vendors

// List automated tests that need attention and inspect failing entities
failing-tests ::controls/list-all-tests({statusFilter: "NEEDS_ATTENTION"}, 100)
first-test first(failing-tests)
failing-entities if(
  is-some(first-test),
  ::controls/list-all-test-entities(first-test.id, {entityStatus: "FAILING"}, 100),
  []
)

// Inspect third-party vendors and findings
vendors-page ::vendors/list-vendors({pageSize: 25})
vendor first(::api/page-data(vendors-page))
findings if(is-some(vendor), ::vendors/list-vendor-findings(vendor.id, {pageSize: 25}), null)
```

## Functions by area

**`::vanta`** (top-level constants & shortcuts): `BASE_URL`, `TOKEN_URL`, `DEFAULT_SCOPE`, `DEFAULT_PAGE_SIZE`, `call`, `list-controls`, `list-all-controls`, `get-control`, `list-tests`, `list-all-tests`, `get-test`, `list-vendors`, `list-all-vendors`, `get-vendor`, `list-documents`, `list-all-documents`, `get-document`, `list-people`, `list-all-people`, `get-person`, `list-frameworks`, `list-vulnerabilities`.

**`::vanta::controls`**: `list-controls`, `list-all-controls`, `get-control`, `list-control-tests`, `list-control-documents`, `list-tests`, `list-all-tests`, `get-test`, `list-test-entities`, `list-all-test-entities`.

**`::vanta::vendors`**: `list-vendors`, `list-all-vendors`, `get-vendor`, `list-security-reviews`, `list-vendor-documents`, `list-vendor-findings`.

**`::vanta::documents`**: `list-documents`, `list-all-documents`, `get-document`, `list-document-links`.

**`::vanta::people`**: `list-people`, `list-all-people`, `get-person`.

**`::vanta::frameworks`**: `list-frameworks`, `list-all-frameworks`.

**`::vanta::vulnerabilities`**: `list-vulnerabilities`, `list-all-vulnerabilities`.

**`::vanta::webhooks`**: `verify-request`, `verify-signature`, `verify-at`, `construct-event`, `parse-event`, `dedupe-key`, `decode-secret`, `signed-content`, `sign`.

**`::vanta::api`**: `resolve`, `resolve-from`, `is-configured`, `access-token`, `exchange-token`, `invalidate`, `build-token-request`, `parse-token-response`, `build-request`, `send`, `call`, `list-page`, `page-data`, `page-info`, `next-cursor`, `collect-cursor`, `collect`, `compact`, `query-string`, `seg`, `HttpError`, `error-status`, `error-code`, `error-message`, `retry-after`, `is-retryable`, `redact`, `redact-text`.

## Webhooks

Vanta delivers webhooks via Svix with `svix-id`, `svix-timestamp`, and `svix-signature` headers (standard `webhook-*` headers are also accepted). Verify against the exact raw body (`::hot::http/raw-body(request)`), enforce the 300-second replay window, and deduplicate with `dedupe-key`:

```hot
::store ::hot::store
::wh ::vanta::webhooks

seen ::store/Map({name: "vanta-webhook-events"})

vanta-webhook
meta {webhook: {service: "vanta", path: "/vanta/webhook"}, secret-headers: ["svix-signature", "webhook-signature"]}
fn (request) {
  event ::wh/construct-event(request)
  cond {
    is-err(event) => { ::hot::http/HttpResponse({status: 401, body: "invalid signature"}) }
    => {
      key ::wh/dedupe-key(event)
      cond {
        is-some(::store/get(seen, key)) => { ::hot::http/HttpResponse({status: 200, body: {duplicate: true}}) }
        => {
          ::store/put(seen, key, {type: event.type, received: true})
          ::hot::http/HttpResponse({status: 200, body: {received: true}})
        }
      }
    }
  }
}
```

## Notes & limits

- **Rate limits & retries**: Vanta allows 25 requests/minute on `POST /oauth/token` and 50 requests/minute on Manage Vanta endpoints, and generally omits `Retry-After` on 429 responses. This package never retries or sleeps internally; inspect `::vanta::api/is-retryable(err)` (HTTP 408, 429, 500, 502, 503, 504) and `::vanta::api/retry-after(err)` and let your Hot handler or schedule `retry` policy back off.
- **Cursor pagination**: List endpoints return `{results: {data: [...], pageInfo: {startCursor, endCursor, hasNextPage, hasPreviousPage}}}`. `collect-cursor` and `list-all-*` follow `hasNextPage` and `endCursor` even across empty intermediate pages (as required by Vanta's API), with a stuck-cursor guard and a 1,000-page ceiling.
- **Multi-value filters**: Parameters like `frameworkMatchesAny` and `statusMatchesAny` accept either a comma-separated `Str` or a `Vec<Str>` (comma-joined automatically).
- **PII & secret handling**: `HttpError` redacts sensitive keys (`emailAddress`, `client_secret`, `access_token`, `ssn`, `dob`, `download_url`, `Authorization`, etc.) as well as emails, Bearer tokens, SSNs, and long digit runs in error messages. Avoid logging raw `::vanta::people` responses.
- **Unwrapped endpoints**: Write endpoints and other Manage API routes (e.g. `POST /v1/controls/{controlId}/set-owner`, `POST /v1/vendors`, `GET /v1/integrations`) can be called directly with `::vanta::api/call`.

## License

Apache-2.0 — see [LICENSE](LICENSE).
