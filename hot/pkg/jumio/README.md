# jumio

[Jumio Identity Verification (KYX Platform & Retrieval API)](https://documentation.jumio.ai/) bindings for Hot. Covers regional OAuth 2.0 client credentials with HTTP Basic token exchange and per-run caching (`us` / `amer-1`, `eu` / `emea-1`, `sg` / `apac-1`), account creation and updates, GDPR/CCPA PII deletion, workflow execution status and result retrieval, binary credential part downloads as `Bytes`, decision normalization, callback verification and deduplication, and PII-redacted `HttpError` handling. Unwrapped endpoints are one `::jumio::api/call` away.

## Install

Add `hot.dev/jumio` to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/jumio": "0.1.0"
}
```

## Auth & Context Variables

Configure **either** OAuth 2.0 client credentials (recommended — minted 60-minute Bearer tokens are cached per run) **or** a pre-minted Bearer access token:

| Context Variable | Required | Description |
|---|---|---|
| `jumio.client.id` | yes (OAuth flow) | Jumio OAuth 2.0 Client ID (API Token) from the Jumio Portal |
| `jumio.client.secret` | yes (OAuth flow) | Jumio OAuth 2.0 Client Secret (API Secret) |
| `jumio.access.token` | yes (direct token flow) | Pre-minted Bearer access token (`Authorization: Bearer <token>`). Takes precedence over client credentials when set |
| `jumio.region` | no | Data center region: `"us"` (default, `amer-1`), `"eu"` (`emea-1`), or `"sg"` (`apac-1`). Also accepts `"amer-1"`, `"emea-1"`, and `"apac-1"` |
| `jumio.auth.url` | no | Override OAuth 2.0 token URL (default `https://auth.<dc>.jumio.ai/oauth2/token`) |
| `jumio.account.base.url` | no | Override Account API host (default `https://account.<dc>.jumio.ai`) |
| `jumio.retrieval.base.url` | no | Override Retrieval API host (default `https://retrieval.<dc>.jumio.ai`) |
| `jumio.user.agent` | no | Custom `User-Agent` header formatted as `Company App/Version` (default `"HotDev Jumio/0.1.0"`) |
| `jumio.callback.token` | for callbacks | Shared secret token checked in constant time on inbound callbacks (`X-Jumio-Callback-Token`, `Authorization: Bearer ...`, or `?token=...`) |
| `jumio.webhook.secret` | optional (relay HMAC) | HMAC-SHA256 signing secret for reverse proxies or gateways that sign forwarded callbacks in `X-Jumio-Signature` |

### Regional hosts

| Region | OAuth 2.0 Token URL | Account API Host | Retrieval API Host |
|---|---|---|---|
| `us` (default) | `https://auth.amer-1.jumio.ai/oauth2/token` | `https://account.amer-1.jumio.ai` | `https://retrieval.amer-1.jumio.ai` |
| `eu` | `https://auth.emea-1.jumio.ai/oauth2/token` | `https://account.emea-1.jumio.ai` | `https://retrieval.emea-1.jumio.ai` |
| `sg` | `https://auth.apac-1.jumio.ai/oauth2/token` | `https://account.apac-1.jumio.ai` | `https://retrieval.apac-1.jumio.ai` |

Jumio's OAuth 2.0 token endpoint uses HTTP Basic authentication (`client_id:client_secret`) with `Content-Type: application/x-www-form-urlencoded` and body `grant_type=client_credentials`. Tokens are valid for 60 minutes (`expires_in: 3600`), cached in the run's secret context keyed by a SHA-256 fingerprint of `(auth-url, client-id, client-secret)`, and refreshed 60 seconds before expiry. Call `::jumio::api/invalidate()` to drop a cached token explicitly.

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (`client-id`, `client-secret`, `access-token` / `token`, `region`, `base-url`, `auth-url`, `account-base-url`, `retrieval-base-url`, `user-agent`, `service`), so one workflow run can serve multiple Jumio tenants or regions safely:

```hot
eu-tenant {
  client-id: ::hot::ctx/get("tenant_eu.jumio.client.id"),
  client-secret: ::hot::ctx/get("tenant_eu.jumio.client.secret"),
  region: "eu"
}
status ::jumio::accounts/get-workflow-status("acc-123", "wf-456", eu-tenant)
```

Security guarantees:
- Per-call credentials replace the context identity and custom context URLs completely (never mixing `opts.client-id` with `jumio.client.secret`).
- Any explicit credential, region, URL, or user-agent key in `opts` that is blank or `null` returns an `Err` and never falls back to context.
- Passing any per-call URL override requires per-call credentials so context secrets never leak to a custom host.
- All credentials and tokens are masked via `::hot::ctx/mark-secret`.

## Quick start

```hot
::accounts ::jumio::accounts

// 1. Create an account and start an ID + Selfie verification workflow
start-verification fn (order-ref: Str, user-ref: Str, workflow-key: Int): Map {
  ::accounts/create-account({
    customerInternalReference: order-ref,
    userReference: user-ref,
    callbackUrl: "https://myapp.hot.dev/jumio/callback",
    workflowDefinition: {key: workflow-key},
    web: {
      successUrl: "https://myapp.hot.dev/kyc/done",
      errorUrl: "https://myapp.hot.dev/kyc/error"
    }
  })
}

// 2. Fetch the finished execution and normalize the decision
check-result fn (account-id: Str, workflow-execution-id: Str): Map {
  exec ::accounts/get-workflow-execution(account-id, workflow-execution-id)
  ::accounts/parse-decision(exec)
}

// 3. Download the captured front ID image as Bytes
fetch-front-id fn (account-id: Str, credential-id: Str): Bytes {
  ::accounts/download-credential-part(account-id, credential-id, "FRONT")
}
```

### Handling callbacks

Jumio does not attach a native HMAC signature header to inbound callbacks; instead, Jumio documents regional **IP allowlisting** (`::jumio::webhooks/CALLBACK_IPS`) paired with asynchronous re-fetching from the authenticated Retrieval API. Combine IP allowlisting with a per-deployment callback token in your `callbackUrl` (or reverse-proxy HMAC verification), enforce the `callbackSentAt` replay window, and deduplicate retries with `dedupe-key`. The IP check reads the caller IP Hot resolved for the request (`request.ip`), never `X-Forwarded-For`, `X-Real-IP` or `CF-Connecting-IP` from the request itself, so behind a load balancer or CDN set `network.client-ip.trusted-proxy` and `trusted-proxies`:

```hot
::accounts ::jumio::accounts
::store ::hot::store
::wh ::jumio::webhooks

seen ::store/Map({name: "jumio-callbacks"})

jumio-callback
meta {
  webhook: {service: "jumio", path: "/jumio/callback"},
  secret-headers: ["authorization", "x-jumio-callback-token", "x-jumio-signature"]
}
fn (request) {
  ev ::wh/construct-event(request, {
    token: ::hot::ctx/get("jumio.callback.token"),
    check-ip: true,
    region: "us"
  })
  cond {
    is-err(ev) => { ::hot::http/HttpResponse({status: 401, body: "unauthorized"}) }
    => {
      key ::wh/dedupe-key(ev)
      cond {
        is-some(::store/get(seen, key)) => { ::hot::http/HttpResponse({status: 200, body: {duplicate: true}}) }
        => {
          ::store/put(seen, key, {account_id: ev.account-id, status: ev.status})
          ::hot::http/HttpResponse({status: 200, body: {received: true, key: key}})
        }
      }
    }
  }
}
```

## Functions by area

- **`::jumio`**: `REGIONS`, `DEFAULT_REGION`, `DECISION_TYPES`, `WORKFLOW_STATUSES`, `CREDENTIAL_CLASSIFIERS`, `CALLBACK_HOSTS`, `CALLBACK_IPS`, plus top-level aliases `call`, `create-account`, `update-account`, `delete-account`, `get-workflow-execution`, `get-workflow-status`, `download-credential-part`, `parse-decision`, `is-done`, `verify-request`, `construct-event`, `parse-event`, `dedupe-key`.
- **`::jumio::accounts`**: `create-account`, `update-account`, `delete-account`, `get-workflow-execution`, `get-workflow-status`, `download-credential-part` (`Bytes`), `parse-decision`, `is-done`, `validate-account-request`, `workflow-execution-path`, `credential-part-path`.
- **`::jumio::webhooks`**: `CALLBACK_HOSTS`, `CALLBACK_IPS`, `DEFAULT_TOLERANCE_SECONDS`, `verify-request`, `construct-event`, `parse-event`, `dedupe-key`, `is-allowed-ip`, `client-ip`, `verify-callback-token`, `verify-hmac`, `parse-callback-timestamp`, `is-fresh`, `is-jumio-retrieval-url`.
- **`::jumio::api`**: `REGIONS`, `DEFAULT_REGION`, `USER_AGENT`, `RETRYABLE_STATUSES`, `RequestOptions`, `resolve`, `resolve-from`, `is-configured`, `resolve-region`, `region-hosts`, `normalize-url`, `basic-auth-header`, `token-fingerprint`, `cache-key`, `token-expiry`, `cached-token`, `build-token-request`, `parse-token-response`, `exchange-token`, `access-token`, `invalidate`, `compact`, `query-string`, `seg`, `service-for-request`, `service-base-url`, `build-request`, `send`, `get-bytes`, `call`, `HttpError`, `error-status`, `error-code`, `error-title`, `error-message`, `retry-after`, `is-retryable`, `redact`, `redact-text`, `is-sensitive-key`, `header`, `parse-int`, `mark-credentials`.

## Notes & limits

- **No silent retries**: Non-2xx responses return `err(HttpError)`. Jumio enforces per-tenant rate limits (typically ~15 req/s on Retrieval endpoints) and returns RFC 7807 `429 Too Many Requests` JSON. Inspect `::jumio::api/is-retryable(err)` (`408`, `429`, `500`, `502`, `503`, `504`) and `::jumio::api/retry-after(err)` and let Hot's handler/schedule `retry` policy back off.
- **No list/pagination endpoints**: Jumio's v1 Account and Retrieval APIs address resources directly by `accountId`, `workflowExecutionId`, and `credentialId` rather than exposing paginated collection endpoints. Use callbacks (`::jumio::webhooks`) to trigger retrieval.
- **Required `User-Agent` header**: Jumio requires a `User-Agent` header in `Company App/Version` format (sent automatically as `HotDev Jumio/0.1.0`; override with `jumio.user.agent` or `opts.user-agent`).
- **PII & secret redaction in errors**: `HttpError` redacts sensitive KYC and auth keys (`firstName`, `lastName`, `dateOfBirth`, `documentNumber`, `mrz`, `extractedData`, `client_secret`, `access_token`, etc.) as well as Bearer/Basic auth headers, JWTs, emails, SSNs, DOBs, phone numbers, and document numbers in free text. Avoid logging raw `get-workflow-execution` responses directly; prefer `parse-decision`.
- **Unwrapped endpoints**: Direct credential uploads and workflow finalization on `api.<dc>.jumio.ai` or other specialized routes can be invoked via `::jumio::api/call` or `::hot::http/request`.

## License

Apache-2.0 — see [LICENSE](LICENSE).
