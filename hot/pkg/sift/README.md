# sift

[Sift](https://sift.com) fraud detection and trust & safety bindings for Hot. Covers the Events API v205, Labels API v205, Score API v205 (real-time score, latest cached score, rescore, and normalized score parsing), Decisions API v3 (list/paginate configured decisions, inspect and apply decisions on users, orders, sessions, and content), Workflows API v3 run inspection, and `X-Sift-Science-Signature` webhook verification. Unwrapped endpoints are one `::sift::api/call` away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/sift": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `sift.api.key` | yes, unless passed in `opts` | Sift REST API key (Sandbox or Production, from Sift Console → Developer → API Keys) |
| `sift.account.id` | for v3 Decisions & Workflows | Sift Account ID (used in `/v3/accounts/{accountId}/...` paths; not required for v205 Events, Labels, or Score calls) |
| `sift.base.url` | no | Optional base URL override (default `https://api.sift.com`) |
| `sift.webhook.secret` | for webhooks | Active Webhook Signature Key (from Sift Console → Developer → API Keys → Signature Keys) |

Sift uses different authentication mechanisms depending on the API version:
- **Events v205 (`POST /v205/events`) & Labels v205 (`POST /v205/users/{userId}/labels`)**: injects `"$api_key"` into the compacted JSON request body.
- **Score v205 (`GET /v205/score/{userId}`, `GET /v205/users/{userId}/score`) & Labels DELETE (`DELETE /v205/users/{userId}/labels`)**: passes `api_key` as a query parameter (automatically redacted from errors).
- **Decisions v3, Workflows v3, and Rescore (`POST /v205/users/{userId}/score`)**: HTTP Basic auth (`Authorization: Basic base64("{api-key}:")`).

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map with `api-key`, `account-id`, and `base-url` (a `::sift::api/RequestOptions` works too), so one run can serve multiple Sift accounts without touching context:

```hot
tenant {api-key: ::hot::ctx/get("tenant.sift.api.key"), account-id: "acct_123"}
raw ::sift::scores/get-score("user_42", ["payment_abuse"], tenant)
decisions ::sift::decisions/list-decisions({entity_type: "user"}, tenant)
```

An explicit blank or null `api-key`, `account-id`, or `base-url` in `opts` returns `Err` naming the key and never falls back to context. A per-call `base-url` requires `api-key` in the same `opts` so context secrets are never sent to a custom URL. Resolved keys are marked secret via `::hot::ctx/mark-secret`.

## Quick start

```hot
::events ::sift::events
::scores ::sift::scores
::decisions ::sift::decisions

// 1. Track a checkout event and request a synchronous payment_abuse score
evaluate-order fn (user-id: Str, order-id: Str, amount-micros: Int): Map {
  res ::events/track(
    "$create_order",
    {
      "$user_id": user-id,
      "$order_id": order-id,
      "$amount": amount-micros,
      "$currency_code": "USD"
    },
    {return_score: true, abuse_types: ["payment_abuse"]}
  )

  parsed ::scores/parse-scores(res)
  payment-score get-in(parsed, ["scores", "payment_abuse", "score"], 0.0)

  cond {
    gte(payment-score, 0.85) => {
      ::decisions/apply-order-decision(user-id, order-id, {
        decision_id: "cancel_order_payment_abuse",
        source: "AUTOMATED_RULE",
        description: "High Sift payment_abuse score"
      })
    }
    => { parsed }
  }
}
```

## Functions by area

- **`::sift`**: `BASE_URL`, `ABUSE_TYPES`, plus top-level re-exports (`HttpError`, `RequestOptions`, `call`, `is-retryable`, `retry-after`, `track`, `label-user`, `unlabel-user`, `get-score`, `get-latest-score`, `rescore`, `parse-scores`, `list-decisions`, `get-user-decisions`, `apply-decision`, `get-order-decisions`, `get-workflow-run`, `verify-request`, `construct-event`, `parse-event`, `dedupe-key`).
- **`::sift::events`**: `track`, `track-request`, `label-user`, `label-user-request`, `unlabel-user`, `unlabel-user-request`.
- **`::sift::scores`**: `get-score`, `get-score-request`, `get-latest-score`, `get-latest-score-request`, `rescore`, `rescore-request`, `parse-scores`, `highest-score`, `format-abuse-types`.
- **`::sift::decisions`**: `DECISION_SOURCES`, `ENTITY_TYPES`, `list-decisions`, `list-decisions-request`, `collect-decisions`, `get-user-decisions`, `get-user-decisions-request`, `apply-decision`, `apply-decision-request`, `get-order-decisions`, `get-order-decisions-request`, `apply-order-decision`, `apply-order-decision-request`, `get-session-decisions`, `apply-session-decision`, `get-content-decisions`, `apply-content-decision`, `get-workflow-run`, `get-workflow-run-request`, `decision-body`.
- **`::sift::webhooks`**: `SIGNATURE_HEADER`, `SUPPORTED_ALGORITHMS`, `parse-signature`, `verify-signature`, `verify-request`, `construct-event`, `payload-of`, `parse-event`, `dedupe-key`.
- **`::sift::api`**: `BASE_URL`, `USER_AGENT`, `MAX_PAGES`, `RETRYABLE_STATUSES`, `RETRYABLE_SIFT_STATUSES`, `HttpError`, `RequestOptions`, `resolve`, `resolve-from`, `require-account-id`, `auth-header`, `infer-auth-mode`, `build-request`, `send`, `call`, `unwrap`, `compact`, `query-string`, `seg`, `header`, `parse-int`, `sift-status-code`, `is-sift-error-body`, `error-message`, `error-status`, `sift-status`, `retry-after`, `is-retryable`, `redact`, `redact-text`, `redact-url`, `is-sensitive-key`, `next-from`, `collect-pages`.

## Webhooks

Sift signs outbound Decision and Workflow webhooks with `X-Sift-Science-Signature: sha256=<hex>` (default) or `sha1=<hex>` (legacy) over the raw request body using your Webhook Signature Key.

```hot
::store ::hot::store

seen ::store/Map({name: "sift-webhooks"})

sift-webhook
meta {webhook: {service: "sift", path: "/sift/webhook"}, secret-headers: ["x-sift-science-signature"]}
fn (request) {
  event ::sift::webhooks/construct-event(request)
  cond {
    is-err(event) => { ::hot::http/HttpResponse({status: 401, body: "invalid signature"}) }
    => {
      key ::sift::webhooks/dedupe-key(event)
      cond {
        is-some(::store/get(seen, key)) => { ::hot::http/HttpResponse({status: 200, body: {duplicate: true}}) }
        => {
          ::store/put(seen, key, {entity: event.entity-id, decision: event.decision-id})
          ::hot::http/HttpResponse({status: 200, body: {received: true}})
        }
      }
    }
  }
}
```

Pass `{algorithms: ["sha256"]}` to `verify-request` / `construct-event` to reject legacy SHA-1 signatures, and optionally `{max-age-seconds: 300}` to enforce a replay window against the signed payload's `time` field (Unix ms).

## Errors, redaction, and pagination

- Both non-2xx HTTP responses and v205 HTTP 200 responses with a non-zero integer `status` (e.g. `51` Invalid API key, `60` Rate limited, `-3` Timeout) return `Err(HttpError)`.
- **PII & secret redaction**: `HttpError` strips `$api_key`, `api_key=...`, Basic/Bearer headers, Sift's echoed `request` field, emails, and PII digit runs from `body`, `headers`, `description`, `message`, and transport errors.
- **No silent retries**: check `::sift::api/is-retryable(e)` (HTTP 408, 429, 500, 502, 503, 504 or Sift v205 `-3`, `-4`, `60`) and `::sift::api/retry-after(e)` and let a Hot handler or schedule `retry` policy back off.
- **Pagination**: `list-decisions` returns one `{data, has_more, next_ref}` page; `collect-decisions` and `::sift::api/collect-pages` follow `from`/`has_more` pages up to a cap.

## Notes & limits

- Sift amounts in Events API (`$amount`) are expressed in **micros** (`$1.00` = `1000000`).
- Sift recommends the Decisions API v3 (`::sift::decisions`) over the legacy Labels API v205 (`label-user` / `unlabel-user`) for new integrations.
- When `source` is `"MANUAL_REVIEW"` on `apply-decision`, Sift requires `analyst` to be non-blank; this package validates that before sending a request.
- Unwrapped endpoints (e.g., Verification API v1, PSP Merchant API, Lists API) can be called directly via `::sift::api/call`.

## License

Apache-2.0. See [LICENSE](LICENSE).
