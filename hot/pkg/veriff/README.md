# veriff

[Veriff](https://devdocs.veriff.com/) Station REST API v1 bindings for Hot. Covers verification session lifecycle (`POST`/`PATCH`/`DELETE /v1/sessions`), decision, extracted person, media metadata, attempts, and AML watchlist screening retrieval, binary media downloads as `Bytes` (`GET /v1/media/{mediaId}`), Veriff HMAC-SHA256 request signing (`X-AUTH-CLIENT` + `X-HMAC-SIGNATURE`), constant-time webhook verification and event normalization with deterministic deduplication, and PII-redacted `HttpError` handling. Unwrapped endpoints are one `::veriff::api/call` away.

## Install

Add `hot.dev/veriff` to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/veriff": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `veriff.api.key` | yes, unless passed in `opts` | Integration public API key from Veriff Customer Portal (*Workspace → All Integrations → API Keys*), sent in `X-AUTH-CLIENT` |
| `veriff.shared.secret` | yes, unless passed in `opts` | Integration shared secret key, used to compute lowercase hex HMAC-SHA256 in `X-HMAC-SIGNATURE` for API requests and to verify inbound webhooks |
| `veriff.base.url` | no | Optional custom or regional BaseURL from the Veriff Customer Portal (defaults to `https://stationapi.veriff.com`, without trailing slash) |

### Request signing

Veriff signs requests with `X-HMAC-SIGNATURE` = lowercase hex `HMAC-SHA256(shared_secret, payload)`:
- **`POST` / `PATCH`**: signs the exact raw JSON body string sent on the wire (note: Veriff accepts `X-HMAC-SIGNATURE` on `POST /v1/sessions` though it is not strictly required on initial session creation).
- **`GET` / `DELETE`**: signs the target resource ID (`sessionId` for `/v1/sessions/{sessionId}...`, `mediaId` for `/v1/media/{mediaId}`).

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (`{api-key, shared-secret, base-url}`, or a `::veriff::api/RequestOptions`), so a single workflow run can serve multiple Veriff integrations safely:

```hot
tenant {
  api-key: ::hot::ctx/get("tenant.veriff.api.key"),
  shared-secret: ::hot::ctx/get("tenant.veriff.shared.secret")
}
decision ::veriff::sessions/get-decision("90a52754-2009-4810-a0d1-86222c4f693e", tenant)
```

- `opts` always overrides context and never writes back to context.
- `api-key` and `shared-secret` must be passed together as a pair in `opts` so one integration's key is never signed with another integration's secret.
- Any credential or `base-url` present in `opts` but blank or `null` returns an `Err` rather than falling back to context.
- A per-call `base-url` requires both `api-key` and `shared-secret` in the same `opts` so context secrets never leak to a custom URL.
- Every resolved credential is masked via `::hot::ctx/mark-secret`.

## Quick start

```hot
::sessions ::veriff::sessions

// 1. Create a verification session and hand the user the hosted URL
start-kyc fn (user-id: Str, first-name: Str, last-name: Str): Str {
  res ::sessions/create-session({
    callback: "https://example.com/kyc/done",
    vendorData: user-id,
    person: {firstName: first-name, lastName: last-name}
  })
  res.verification.url
}

// 2. Fetch and normalize the final decision
check-kyc fn (session-id: Str): Map {
  raw ::sessions/get-decision(session-id)
  ::sessions/parse-decision(raw)
}

// 3. Download a captured document or selfie image as Bytes
fetch-image fn (media-id: Str): Bytes {
  ::sessions/download-media(media-id)
}
```

### Handling webhooks

Veriff signs every webhook delivery with lowercase hex HMAC-SHA256 of the raw body in `X-HMAC-SIGNATURE` and identifies the integration in `X-AUTH-CLIENT`. Veriff does not sign a delivery timestamp header and retries failed deliveries for up to a week if your endpoint does not return `200 OK` within 5 seconds, so deduplicate handlers using `::veriff::webhooks/dedupe-key`:

```hot
::store ::hot::store
::webhooks ::veriff::webhooks

seen ::store/Map({name: "veriff-events"})

veriff-webhook
meta {webhook: {service: "veriff", path: "/veriff/webhook"}, secret-headers: ["x-hmac-signature", "x-auth-client"]}
fn (request) {
  event ::webhooks/construct-event(request)
  cond {
    is-err(event) => { ::hot::http/HttpResponse({status: 401, body: "invalid signature"}) }
    => {
      key ::webhooks/dedupe-key(event)
      cond {
        is-some(::store/get(seen, key)) => { ::hot::http/HttpResponse({status: 200, body: {duplicate: true}}) }
        => {
          ::store/put(seen, key, {kind: event.kind, session_id: event.session-id, outcome: event.outcome})
          ::hot::http/HttpResponse({status: 200, body: {received: true}})
        }
      }
    }
  }
}
```

To also enforce the `X-AUTH-CLIENT` header against your API key in constant time, pass `{verify-client: true}` (checks `veriff.api.key` in context) or `{api-key: expected-key}` to `verify-request` / `construct-event`:

```hot
::veriff::webhooks/verify-request(request, secret, {api-key: expected-api-key})
```

## Functions by area

- **`::veriff`**: `BASE_URL`, `DECISION_CODES`, `DECISION_STATUSES`, `EVENT_CODES`, plus top-level aliases `call`, `create-session`, `update-session`, `delete-session`, `get-decision`, `get-person`, `list-media`, `list-attempts`, `get-watchlist-screening`, `download-media`, `parse-decision`, `verify-request`, `construct-event`, `parse-event`, `dedupe-key`.
- **`::veriff::sessions`**: `create-session`, `update-session`, `delete-session`, `get-decision`, `get-person`, `list-media`, `list-attempts`, `get-watchlist-screening`, `download-media` (`Bytes`), `parse-decision`, `is-approved`, `decision-status`, `session-body`, `update-session-body`, `DECISION_CODES`, `DECISION_STATUSES`.
- **`::veriff::webhooks`**: `verify-request`, `verify-signature`, `verify-client`, `construct-event`, `parse-event`, `dedupe-key`, `EVENT_CODES`.
- **`::veriff::api`**: `resolve`, `resolve-from`, `sign`, `auth-headers`, `call`, `send`, `send-raw`, `get-bytes`, `build-request`, `compact`, `encode-body`, `query-string`, `seg`, `path-resource-id`, `HttpError`, `error-status`, `retry-after`, `is-retryable`, `error-message`, `redact`, `redact-text`, `is-sensitive-key`, `header`, `parse-int`, `RequestOptions`, `BASE_URL`, `USER_AGENT`, `RETRYABLE_STATUSES`.

## Notes & limits

- **No silent retries**: Non-2xx responses return `err(HttpError)`. Use `::veriff::api/is-retryable(e)` (`408`, `429`, `500`, `502`, `503`, `504`) and `::veriff::api/retry-after(e)` with Hot's handler/schedule `retry` policy.
- **PII & secret redaction in errors**: `HttpError` redacts sensitive KYC and credential keys (`dateOfBirth`, `firstName`, `lastName`, `idNumber`, `idCode`, `email`, `phoneNumber`, `address`, `documentNumber`, `apiKey`, `sharedSecret`, `sessionToken`, etc.) and masks emails, dates/phone/document numbers, HMAC digests, and auth header values in error text while preserving Veriff's `code` and `requestUuid`.
- **Session-scoped API (no bulk list pagination)**: Veriff Station API v1 is designed around per-session lookups (`sessionId`) and real-time webhook notifications rather than paginated multi-session list endpoints. Track sessions in your own store via `vendorData` / `endUserId` and handle webhooks idempotently with `dedupe-key`.
- **Integration-specific BaseURL**: Check *Workspace → All Integrations → API Keys* in the Veriff Customer Portal for your assigned BaseURL and set `veriff.base.url` if it differs from `https://stationapi.veriff.com`.
- **Unwrapped endpoints**: Media upload (`POST /v1/sessions/{id}/media`), watchlist review updates (`PATCH /v1/sessions/{id}/watchlist-screening`), and attempt media (`GET /v1/attempts/{id}/media`) can be called directly via `::veriff::api/call`.

## License

Apache-2.0 — see [LICENSE](LICENSE).
