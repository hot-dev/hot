# alloy

[Alloy](https://developer.alloy.com/public) Public REST API v1 bindings for Hot. Covers KYC and KYB workflow evaluations (`POST /evaluations`, `GET /evaluations/{evaluationToken}`, `PATCH /evaluations/{evaluationToken}`), dynamic workflow parameter discovery (`GET /parameters`), person and business entities, entity documents and reviews, multi-entity Journeys orchestration (`POST /journeys/{journeyToken}/applications`, `GET /journeys/{journeyToken}/applications/{applicationToken}`, `PUT`, manual review, and embedded evaluation extraction), constant-time HMAC-SHA256 webhook verification with replay-window enforcement and deterministic deduplication, and PII-redacted `HttpError` handling. Unwrapped endpoints are one `::alloy::api/call` away.

## Install

Add `hot.dev/alloy` to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/alloy": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `alloy.workflow.token` | yes, unless passed in `opts` | Alloy workflow or journey token (HTTP Basic auth username) |
| `alloy.workflow.secret` | yes, unless passed in `opts` | Alloy workflow or journey secret (HTTP Basic auth password) |
| `alloy.env` | no | `"sandbox"` (default, `https://sandbox.alloy.co/v1`) or `"production"` (`https://api.alloy.co/v1`) |
| `alloy.base.url` | no | Optional custom base URL override (e.g. reverse proxy or mock server), without trailing slash |
| `alloy.webhook.secret` | for webhooks | Shared client secret configured on your Alloy HMAC webhook |

Requests authenticate with HTTP Basic auth: `Authorization: Basic base64("{workflow-token}:{workflow-secret}")`.

### Per-call credentials & multi-workflow runs

Alloy issues distinct token/secret pairs per workflow or Journey. Every API-calling function accepts an optional trailing `opts` Map (`{workflow-token, workflow-secret, env, base-url, headers}`, or a `::alloy::api/RequestOptions`), so a single workflow run can call multiple Alloy workflows or Journeys safely:

```hot
kyb-journey {
  workflow-token: ::hot::ctx/get("alloy.kyb.journey.token"),
  workflow-secret: ::hot::ctx/get("alloy.kyb.journey.secret"),
  env: "production"
}

app ::alloy::journeys/get-journey-application("J-kyb123", "JA-app456", {fullData: true}, kyb-journey)
```

- `opts` always overrides context and never writes back to context.
- Options always come last; where a function also takes `params`, pass `{}` for those.
- A `workflow-token`, `workflow-secret`, `env`, or `base-url` present in `opts` but blank or `null` returns an `Err` rather than falling back to context.
- Overriding credentials per call requires both `workflow-token` and `workflow-secret` together so credentials from different workflows never mix.
- A per-call `base-url` requires both `workflow-token` and `workflow-secret` in the same `opts` so context secrets never leak to a custom URL.
- Pass optional Alloy request headers (such as `alloy-entity-token`, `alloy-external-entity-id`, `alloy-workflow-token`, `alloy-sandbox`, or `alloy-journey-version`) in `opts.headers`; `Authorization` in `opts.headers` is ignored.
- Every resolved token and secret is masked via `::hot::ctx/mark-secret`.

## Quick start

```hot
::evaluations ::alloy::evaluations
::journeys ::alloy::journeys
::entities ::alloy::entities

// 1. Discover required/optional inputs for the configured workflow
workflow-schema fn (): Map {
  ::evaluations/get-parameters()
}

// 2. Run a KYC evaluation and inspect a deterministic, PII-free summary
screen-person fn (first-name: Str, last-name: Str, email: Str): Map {
  ev ::evaluations/create-evaluation({
    name_first: first-name,
    name_last: last-name,
    email_address: email
  })
  ::evaluations/parse-evaluation(ev)
}

// 3. Submit a multi-entity KYB Journey application (business + beneficial owner)
start-kyb-journey fn (journey-token: Str, biz-name: Str, owner-first: Str, owner-last: Str): Map {
  ::journeys/create-journey-application(journey-token, {
    entities: [
      {entity_type: "business", branch_name: "businesses", data: {name_business: biz-name}},
      {entity_type: "person", branch_name: "persons", data: {name_first: owner-first, name_last: owner-last}}
    ]
  })
}

// 4. Describe an identity document before uploading the binary file
register-id-doc fn (entity-token: Str): Map {
  ::entities/create-entity-document(entity-token, {
    name: "drivers_license_front",
    extension: "jpg",
    type: "license"
  })
}
```

### Handling webhooks

Alloy signs HMAC webhooks with Base64-encoded HMAC-SHA256 of the raw request body in the `Authorization` header (and `::alloy::webhooks` also accepts `Alloy-Signature` / `X-Alloy-Signature` and 64-char hex SHA-256 digests). Because Alloy's signed JSON payload includes `"timestamp"` (Unix epoch milliseconds), `construct-event` verifies both the HMAC-SHA256 signature and a `300`-second replay window before parsing. Return HTTP `200` within Alloy's 10-second webhook timeout and deduplicate retries with `dedupe-key`:

```hot
::store ::hot::store
::webhooks ::alloy::webhooks

seen ::store/Map({name: "alloy-events"})

alloy-webhook
meta {webhook: {service: "alloy", path: "/alloy/webhook"}, secret-headers: ["authorization", "alloy-signature", "x-alloy-signature"]}
fn (request) {
  event ::webhooks/construct-event(request)
  cond {
    is-err(event) => { ::hot::http/HttpResponse({status: 401, body: "invalid webhook"}) }
    => {
      key ::webhooks/dedupe-key(event)
      cond {
        is-some(::store/get(seen, key)) => { ::hot::http/HttpResponse({status: 200, body: {duplicate: true}}) }
        => {
          ::store/put(seen, key, {type: event.type, evaluation: event.evaluation-token, outcome: event.outcome})
          ::hot::http/HttpResponse({status: 200, body: {received: true}})
        }
      }
    }
  }
}
```

## Functions by area

- **`::alloy`**: `ENVIRONMENTS`, `DEFAULT_ENV`, `EVALUATION_OUTCOMES`, `JOURNEY_APPLICATION_STATUSES`, `WEBHOOK_EVENT_TYPES`, plus top-level aliases `call`, `create-evaluation`, `get-evaluation`, `list-evaluations`, `get-parameters`, `parse-evaluation`, `get-entity`, `list-entity-evaluations`, `list-entity-documents`, `create-entity-document`, `list-entity-reviews`, `create-journey-application`, `get-journey-application`, `list-journey-evaluations`, `verify-request`, `construct-event`, `parse-event`, `dedupe-key`.
- **`::alloy::evaluations`**: `create-evaluation`, `get-evaluation`, `update-evaluation`, `list-evaluations`, `list-batch-evaluations`, `get-parameters`, `parse-evaluation`, `normalize-outcome`, `validate-evaluation`.
- **`::alloy::entities`**: `get-entity`, `get-person-entity`, `get-business-entity`, `list-entity-evaluations`, `get-entity-evaluation`, `list-entity-documents`, `create-entity-document`, `validate-document`, `list-entity-reviews`.
- **`::alloy::journeys`**: `create-journey-application`, `get-journey-application`, `update-journey-application`, `review-journey-application`, `list-journey-evaluations`, `extract-journey-evaluations`, `validate-journey-application`, `is-done`.
- **`::alloy::webhooks`**: `verify-request`, `verify-signature`, `verification-failure`, `construct-event`, `parse-event`, `dedupe-key`, `extract-signature`, `parse-timestamp-ms`, `DEFAULT_TOLERANCE_SECONDS`.
- **`::alloy::api`**: `resolve`, `resolve-from`, `call`, `send`, `send-raw`, `list-page`, `collect`, `collect-pages`, `next-page`, `extract-items`, `build-request`, `compact`, `query-string`, `seg`, `HttpError`, `error-status`, `retry-after`, `is-retryable`, `redact`, `redact-text`, `is-sensitive-key`, `resolve-env`, `base-url`, `auth-header`, `header`, `parse-int`, `RequestOptions`.

## Notes & limits

- **No silent retries**: Non-2xx responses return `err(HttpError)` with Alloy's `error.type` and `error.minor_code` (for example `429` with `minor_code: 4033`) lifted alongside `retry-after`. Use `::alloy::api/is-retryable(e)` (`408`, `429`, `500`, `502`, `503`, `504`) and `::alloy::api/retry-after(e)` with Hot's handler/schedule `retry` policy.
- **PII & secret redaction in errors**: `HttpError` redacts sensitive keys (`document_ssn`, `document_ein`, `birth_date`, `email_address`, `phone_number`, `address_*`, `workflow_secret`, etc.) and masks emails, SSNs/EINs/DOBs/phones/document IDs, and `Basic`/`Bearer` credentials in error text while keeping non-secret Alloy resource tokens (`evaluation_token`, `entity_token`, `journey_token`, `minor_code`) readable.
- **Journey evaluations**: Alloy embeds completed evaluation payloads inside `GET /journeys/{journeyToken}/applications/{applicationToken}?fullData=true` rather than a separate `/evaluations` sub-route. `list-journey-evaluations` requests `fullData: true` (honoring `hideFields` in `params`) and extracts the evaluations cleanly.
- **Evaluation listing**: Standard Alloy v1 workflow accounts primarily look up evaluations by token (`get-evaluation`), by entity (`::alloy::entities`), by batch (`list-batch-evaluations`), or via Journeys (`list-journey-evaluations`); bare `GET /evaluations` (`list-evaluations`) is provided for gateways/accounts that support it.
- **Legacy entity reviews**: Alloy has deprecated some legacy entity-level review sub-endpoints in favor of Journeys (`review-journey-application`).
- **Two-step document uploads**: `create-entity-document` performs step 1 (`POST /entities/{entityToken}/documents`) to obtain a `document_token`; upload the raw file bytes to `PUT /entities/{entityToken}/documents/{documentToken}` via `::hot::http/request`.
- **Unwrapped endpoints**: OAuth 2.0 bearer token exchange, journey action node updates (`PUT /journeys/{jt}/applications/{at}/nodes/{nodeId}`), reruns, entity groups, batches, and compliance deletes can be accessed via `::alloy::api/call`.

## License

Apache-2.0 — see [LICENSE](LICENSE).
