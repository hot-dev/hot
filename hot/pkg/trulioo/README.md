# trulioo

[Trulioo](https://developer.trulioo.com) Normalized API v3 bindings for Hot: electronic identity verification (KYC), business registry search and verification (KYB), country/field/consent configuration, document downloads, multi-region data-residency routing, OAuth 2.0 client credentials with per-run token caching, PII-redacted errors, and `x-trulioo-signature` HMAC-SHA256 webhook verification. Anything not wrapped is one `::trulioo::api/call` away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/trulioo": "0.1.0"
}
```

## Auth & Context Variables

Configure **one** authentication flow in Context Variables:

| Context Variable | Required | Description |
|---|---|---|
| `trulioo.client.id` | yes (OAuth flow) | Trulioo OAuth 2.0 Client ID for `POST https://auth-api.trulioo.com/connect/token` |
| `trulioo.client.secret` | yes (OAuth flow) | Trulioo OAuth 2.0 Client Secret |
| `trulioo.scope` | no | Optional OAuth scope provisioned for your account (e.g. `workflow.studio.api`, `docv.api.us`); omitted from the token request when unset |
| `trulioo.access.token` | yes (direct token flow) | Pre-minted Bearer access token (`Authorization: Bearer <token>`). Takes precedence over client credentials when set |
| `trulioo.api.key` | yes (API key flow) | Trulioo API key sent via `x-trulioo-api-key` for GlobalGateway / key-authenticated endpoints |
| `trulioo.env` | no | Regional data-residency host: `"global"` (default), `"us"`, `"eu"`, `"ca"`, or `"apac"` |
| `trulioo.base.url` | no | Override API v3 base URL (default `https://api.trulioo.com/v3`) |
| `trulioo.token.url` | no | Override OAuth token URL (default `https://auth-api.trulioo.com/connect/token`) |
| `trulioo.webhook.secret` | for webhooks | Shared HMAC-SHA256 secret used to verify `x-trulioo-signature` |

OAuth 2.0 client-credentials requests use `Content-Type: application/x-www-form-urlencoded` against `https://auth-api.trulioo.com/connect/token` and support both standard (`access_token`, `expires_in`, `token_type`) and Trulioo PascalCase (`Token`, `ExpiresIn`, `TokenType`) token responses. Minted tokens are cached in the run's secret context keyed by a SHA-256 fingerprint of the credentials and refreshed 60 seconds before expiry. Call `::trulioo::api/invalidate()` to drop a cached token explicitly.

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (`client-id`, `client-secret`, `scope`, `access-token` / `token`, `api-key`, `env`, `base-url`, `token-url`), so one run can serve multiple Trulioo accounts or regions:

```hot
eu-tenant {
  client-id: ::hot::ctx/get("eu.trulioo.client.id"),
  client-secret: ::hot::ctx/get("eu.trulioo.client.secret"),
  env: "eu"
}
::trulioo::verifications/test-auth(eu-tenant)
```

Security guarantees:
- Per-call credentials replace the context identity completely (no mixing `opts.client-id` with `trulioo.client.secret`, and no inheriting a custom context `trulioo.base.url`).
- Any explicit credential, `scope`, `env`, `base-url`, or `token-url` key that is blank or `null` in `opts` returns an `Err` and never falls back to context.
- Passing `base-url` or `token-url` in `opts` requires per-call credentials so context secrets never leak to a custom host.
- All credentials and minted tokens are masked with `::hot::ctx/mark-secret`.

## Quick start

```hot
::verif ::trulioo::verifications
::biz ::trulioo::business

// Verify credentials and inspect enabled countries
::verif/test-auth()
countries ::verif/list-country-codes("your-package-id")

// Run a KYC identity verification (Demo or Live) and parse a PII-free decision
kyc-req ::verif/build-verify-payload("your-package-id", "US", {
  PersonInfo: {
    FirstGivenName: "John",
    FirstSurName: "Public",
    DayOfBirth: 1,
    MonthOfBirth: 1,
    YearOfBirth: 1980
  },
  Location: {
    BuildingNumber: "123",
    StreetName: "Main",
    City: "Anytown",
    StateProvinceCode: "NY",
    PostalCode: "10001"
  }
}, {VerificationType: "Demo"})
kyc-summary ::verif/parse-verification(::verif/verify-identity(kyc-req))
kyc-summary.decision  // "verified" | "unverified" | "pending" | "needs-review" | "error"

// Run a KYB business registry search and parse ranked matches
biz-req ::biz/build-search-payload("your-package-id", "CA", {
  BusinessName: "Acme Inc.",
  JurisdictionOfIncorporation: "BC"
}, {SearchType: "Demo"})
biz-summary ::biz/parse-business-result(::biz/search-business(biz-req))
biz-summary.matches
```

## Functions by area

**`::trulioo`** (top-level constants & shortcuts): `ENVIRONMENTS`, `DEFAULT_ENV`, `BASE_URL`, `TOKEN_URL`, `call`, `test-auth`, `say-hello`, `list-country-codes`, `get-fields`, `get-recommended-fields`, `get-consents`, `get-detailed-consents`, `list-datasources`, `list-test-entities`, `verify-identity`, `get-transaction-record`, `get-transaction-status`, `download-document`, `parse-verification`, `search-business`, `verify-business`, `get-business-record`, `get-business-report`, `parse-business-result`, `verify-webhook`, `construct-webhook-event`.

**`::trulioo::verifications`**: `test-auth`, `say-hello`, `list-country-codes`, `get-fields`, `get-recommended-fields`, `get-consents`, `get-detailed-consents`, `list-datasources`, `list-test-entities`, `build-verify-payload`, `verify-identity`, `get-transaction-record`, `get-transaction-status`, `download-document`, `parse-verification`.

**`::trulioo::business`**: `build-search-payload`, `build-verify-payload`, `search-business`, `verify-business`, `get-business-record`, `get-business-report`, `parse-business-result`.

**`::trulioo::webhooks`**: `DEFAULT_TOLERANCE_SECONDS`, `SIGNATURE_HEADER`, `sign`, `verify-signature`, `verify-at`, `verify-request`, `parse-event`, `dedupe-key`, `construct-event`.

**`::trulioo::api`**: `ENVIRONMENTS`, `DEFAULT_ENV`, `BASE_URL`, `TOKEN_URL`, `DEFAULT_PAGE_LIMIT`, `MAX_PAGE_LIMIT`, `RequestOptions`, `resolve`, `resolve-from`, `resolve-env`, `base-url`, `normalize-url`, `is-configured`, `token-fingerprint`, `cache-key`, `token-expiry`, `cached-token`, `build-token-request`, `parse-token-response`, `exchange-token`, `access-token`, `invalidate`, `auth-headers`, `build-request`, `send`, `send-bytes`, `call`, `page-items`, `collect-pages`, `compact`, `query-string`, `seg`, `HttpError`, `error-status`, `error-code`, `error-entries`, `error-message`, `retry-after`, `is-retryable`, `redact`, `redact-text`, `is-sensitive-key`, `parse-int`.

## Webhooks

Trulioo signs webhook deliveries with HMAC-SHA256 over the exact raw request body (`::hot::http/raw-body(request)`) and sends the hex digest in `x-trulioo-signature`. Return `2xx` within 10 seconds and deduplicate deliveries using `dedupe-key`:

```hot
::store ::hot::store
::wh ::trulioo::webhooks

seen ::store/Map({name: "trulioo-webhook-events"})

trulioo-webhook
meta {webhook: {service: "trulioo", path: "/trulioo/webhook"}, secret-headers: ["x-trulioo-signature"]}
fn (request) {
  event ::wh/construct-event(request, ::hot::ctx/get("trulioo.webhook.secret"), 300)
  cond {
    is-err(event) => { ::hot::http/HttpResponse({status: 401, body: "invalid signature"}) }
    => {
      key ::wh/dedupe-key(event)
      cond {
        is-some(::store/get(seen, key)) => { ::hot::http/HttpResponse({status: 200, body: {duplicate: true}}) }
        => {
          ::store/put(seen, key, {type: event.event-type, tr: event.transaction-record-id})
          ::hot::http/HttpResponse({status: 200, body: {received: true}})
        }
      }
    }
  }
}
```

## Notes & limits

- **Demo vs. Live transactions**: Trulioo v3 routes Demo and Live verification calls to the same regional API host and distinguishes them via `VerificationType` (`"Demo"` or `"Live"`) on identity/business verifications and `SearchType` (`"Demo"` or `"Live"`) on business searches.
- **Regional data residency**: `ENVIRONMENTS` provides `global` (`api.trulioo.com/v3`), `us` (`api-us.trulioo.com/v3`), `eu` (`api-eu.trulioo.com/v3`), `ca` (`api-ca.trulioo.com/v3`), and `apac` (`api-apac.trulioo.com/v3`). `global` routes to the lowest-latency region excluding Canada; set `trulioo.env` to `"ca"` (or pass `{env: "ca"}`) when Canadian residency is required.
- **No internal retries**: This package never retries or sleeps internally. Inspect `::trulioo::api/is-retryable(err)` (HTTP 408, 429, 500, 502, 503, 504) and `::trulioo::api/retry-after(err)` and configure retries on your Hot handler or schedule.
- **PII & secret redaction**: `HttpError` redacts sensitive keys (`NationalIds`, `ssn`, `tin`, `DayOfBirth`/`MonthOfBirth`/`YearOfBirth`, `EmailAddress`, `MobileNumber`, `DocumentFrontImage`, `client_secret`, `access_token`, `x-trulioo-api-key`, etc.) and masks emails, Bearer tokens, DOBs, SSNs, EIN/TINs, and long digit runs in error messages while preserving short numeric Trulioo error codes such as `4006`. `parse-verification` returns field names and match statuses without copying raw PII values.
- **Unwrapped endpoints**: Use `::trulioo::api/call` for any additional Trulioo v3 endpoint (and `::trulioo::api/collect-pages` for 0-based `page`/`limit` endpoints).

## License

Apache-2.0 — see [LICENSE](LICENSE).
