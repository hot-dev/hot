# complyadvantage

[ComplyAdvantage](https://complyadvantage.com) AML screening, ongoing monitoring, case management, and transaction monitoring bindings for Hot. Covers both ComplyAdvantage REST surfaces:

- **Classic Screening API** (`https://api.complyadvantage.com`, `Authorization: Token {api-key}`): create, retrieve, list/paginate, and update watchlist searches, toggle ongoing monitoring (`PATCH /searches/{id}/monitors`), download immutable PDF audit certificates (`Bytes`), and normalize hits (`parse-hits`).
- **Mesh API** (`https://api.mesh.complyadvantage.com`, `Authorization: Bearer {jwt}`): v2 (`POST /v2/token`) and v3 (`POST /v3/token`) OAuth2 token exchange, synchronous and asynchronous customer create-and-screen workflows, cases, case alerts and risks, transaction monitoring and payment screening (`POST /v3/transactions/process`), and `parse-alert` / `parse-case` normalizers.
- **Webhooks**: Mesh Standard Webhooks (`webhook-id`, `webhook-timestamp`, `webhook-signature` `v1,<base64>` with ±5 minute replay protection) and Classic `X-ComplyAdvantage-Signature` HMAC-SHA256 verification over `::hot::http/raw-body` (see the Classic note under Webhooks), `parse-event`, and `dedupe-key`.
- **Escape hatches**: anything not wrapped is one `::complyadvantage::api/call` (Classic) or `::complyadvantage::api/call-mesh` (Mesh) away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/complyadvantage": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `complyadvantage.api.key` | for Classic API, unless passed in `opts` | Classic API key sent as `Authorization: Token {api-key}` |
| `complyadvantage.region` | no | Classic regional host (default `"eu"`): `"eu"` (`api.complyadvantage.com`), `"us"` (`api.us.complyadvantage.com`), or `"ap"` (`api.ap.complyadvantage.com`) |
| `complyadvantage.base.url` | no | Custom Classic API base URL override (no trailing slash) |
| `complyadvantage.mesh.token` | for Mesh API (option 1) | Pre-fetched Mesh Bearer JWT sent as `Authorization: Bearer {token}` |
| `complyadvantage.mesh.access-key` | for Mesh API (option 2, recommended) | Mesh v3 API Credential access key (`POST /v3/token`) |
| `complyadvantage.mesh.secret` | for Mesh API (option 2, recommended) | Mesh v3 API Credential secret (`POST /v3/token`) |
| `complyadvantage.mesh.username` | for Mesh API (option 3, legacy v2) | Mesh API user email (`POST /v2/token`) |
| `complyadvantage.mesh.password` | for Mesh API (option 3, legacy v2) | Mesh API user password (`POST /v2/token`) |
| `complyadvantage.mesh.realm` | for Mesh API (option 3, legacy v2) | Mesh organization realm identifier (`POST /v2/token`) |
| `complyadvantage.mesh.base.url` | no | Custom Mesh API base URL override (default `https://api.mesh.complyadvantage.com`) |
| `complyadvantage.webhook.secret` | for webhooks | Signing secret for `::complyadvantage::webhooks/verify-request` (base64 key for Mesh Standard Webhooks, or shared secret for Classic, which ComplyAdvantage does not document) |

## Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (`::complyadvantage::api/RequestOptions` for Classic, `::complyadvantage::api/MeshRequestOptions` for Mesh), so one run can serve multiple tenants or regions without mutating context:

```hot
// Classic API per-call override
us-tenant {api-key: ::hot::ctx/get("us.complyadvantage.api.key"), region: "us"}
search ::complyadvantage::searches/get-search(46, us-tenant)

// Mesh API: fetch one token and reuse it across calls
tok ::complyadvantage::mesh/mesh-token({
  access-key: ::hot::ctx/get("tenant.mesh.access-key"),
  secret: ::hot::ctx/get("tenant.mesh.secret")
})
mesh-opts {token: tok.access_token}
cases ::complyadvantage::mesh/list-cases({page_number: 1, page_size: 25}, mesh-opts)
```

- Any credential key present in `opts` that is blank or `null` returns an `Err` and never falls back to context.
- A per-call `base-url` requires complete per-call credentials in the same `opts` so context secrets are never sent to a custom URL.
- Every resolved secret (`api-key`, `token`, `access-key`, `secret`, `password`, and `access_token` responses) is masked in call records via `::hot::ctx/mark-secret`.

## Quick start

```hot
::searches ::complyadvantage::searches
::mesh ::complyadvantage::mesh

// 1. Classic API: run a watchlist search and normalize hits
res ::searches/create-search({
  search_term: "Ada Lovelace",
  fuzziness: 0.6,
  filters: {types: ["sanction", "pep", "adverse-media"], entity_type: "person"},
  client_ref: "cust_1001"
})
summary ::searches/parse-search(res)
hits ::searches/parse-hits(res)

// 2. Classic API: enable ongoing monitoring and download the PDF certificate
::searches/enable-monitoring(summary.id)
pdf-bytes ::searches/download-certificate(summary.id)

// 3. Mesh API: create & screen a customer synchronously
onboarding ::mesh/create-customer({
  customer: {
    external_identifier: "cust_1001",
    person: {first_name: "Ada", last_name: "Lovelace"}
  }
})

// 4. Mesh API: list cases, inspect alerts, and submit a transaction
cases-page ::mesh/list-cases({page_number: 1, page_size: 25})
cases map(or(get(cases-page, "cases"), []), ::mesh/parse-case)

::mesh/create-transaction({
  external_identifier: "tx_1001",
  type: "WIRE",
  monetary_value: {amount: "2500.00", currency: "USD"}
})
```

## Functions by area

- **`::complyadvantage`**: `CLASSIC_BASE_URL`, `CLASSIC_REGIONS`, `MESH_BASE_URL`, `MATCH_STATUSES`, `ALERT_STATES`, and top-level re-exports (`call`, `call-mesh`, `create-search`, `get-search`, `list-searches`, `update-search`, `download-certificate`, `enable-monitoring`, `disable-monitoring`, `parse-hits`, `mesh-token`, `create-customer`, `get-customer`, `list-cases`, `get-case`, `update-case`, `list-alerts`, `get-alert`, `create-transaction`, `parse-alert`, `verify-webhook`, `parse-event`, `dedupe-key`).
- **`::complyadvantage::searches`**: Classic Screening API — `create-search`, `get-search`, `list-searches`, `list-all-searches`, `update-search`, `download-certificate` (returns PDF `Bytes`), `update-monitoring`, `enable-monitoring`, `disable-monitoring`, `unwrap-search`, `parse-hits`, `parse-search`, `has-potential-match`, `is-true-positive`, `is-cleared`, plus pure `*-request` builders.
- **`::complyadvantage::mesh`**: Mesh v2/v3 API — `mesh-token`, `create-customer`, `create-customer-async`, `get-customer`, `list-customers`, `collect-customers`, `update-customer-monitoring`, `list-cases`, `collect-cases`, `get-case`, `update-case`, `assign-case`, `create-case-note`, `list-alerts`, `collect-alerts`, `get-alert`, `get-alert-risks`, `transition-alert`, `list-alert-transactions`, `create-transaction`, `get-transaction`, `list-transactions`, `collect-transactions`, `review-transaction`, `parse-alert`, `parse-case`, `is-alert-open`, `is-alert-closed`, `find-alert`, `call`, plus pure `*-request` builders.
- **`::complyadvantage::webhooks`**: `verify-request`, `verify-mesh-request`, `verify-mesh-at`, `verify-classic-request`, `verify-classic-signature`, `decode-mesh-secret`, `signed-content`, `sign-mesh`, `construct-event`, `parse-event`, `payload-of`, `dedupe-key`, `is-mesh-event`, `is-classic-event`, `is-case-event`, `is-monitoring-event`, `is-transaction-event`, `is-customer-event`.
- **`::complyadvantage::api`**: `resolve`, `resolve-from`, `resolve-mesh`, `resolve-mesh-from`, `classic-region-url`, `token-request-spec`, `exchange-mesh-token`, `build-request`, `build-mesh-request`, `send`, `request`, `get-bytes`, `call`, `send-mesh`, `request-mesh`, `call-mesh`, `unwrap`, `unwrap-bytes`, `compact`, `query-string`, `seg`, `HttpError`, `error-status`, `retry-after`, `is-retryable`, `redact`, `redact-text`, `is-sensitive-key`, `classic-page-items`, `classic-page-total`, `classic-next-page`, `collect-classic-pages`, `collect-classic`, `mesh-page-items`, `mesh-page-total`, `mesh-next-page`, `collect-mesh-pages`, `collect-mesh`.

## Webhooks

Mesh uses the Standard Webhooks specification (`webhook-id`, `webhook-timestamp`, `webhook-signature` `v1,<base64>` signed over `{webhook-id}.{webhook-timestamp}.{raw-body}` with the base64-decoded secret). For Classic, the verifier checks HMAC-SHA256 hex in `X-ComplyAdvantage-Signature`. `verify-request` and `construct-event` auto-dispatch by header presence, read raw bytes from `::hot::http/raw-body(request)`, verify every rotation signature in constant time, enforce a ±300s timestamp replay window on Mesh deliveries, and fail closed on empty secrets or missing headers.

**Classic signatures are not documented.** ComplyAdvantage's Classic API docs do not describe a webhook signature header. They recommend only HTTPS endpoints, firewalling to the published source IP addresses for your region, and a unique, hard-to-guess URL path. Classic deliveries can be verified with `verify-classic-request` / `verify-request` only if your account has an `X-ComplyAdvantage-Signature` configured; without that header every Classic delivery fails verification (fail closed), so protect Classic endpoints with the documented measures instead.

```hot
::store ::hot::store
::wh ::complyadvantage::webhooks

seen ::store/Map({name: "complyadvantage-webhook-events"})

complyadvantage-webhook
meta {
  webhook: {service: "complyadvantage", path: "/complyadvantage/webhook"},
  secret-headers: ["webhook-signature", "x-complyadvantage-signature"]
}
fn (request) {
  event ::wh/construct-event(request)
  cond {
    is-err(event) => { ::hot::http/HttpResponse({status: 401, body: "invalid signature"}) }
    => {
      key ::wh/dedupe-key(event)
      cond {
        is-some(::store/get(seen, key)) => { ::hot::http/HttpResponse({status: 200, body: {duplicate: true}}) }
        => {
          ::store/put(seen, key, {source: event.source, type: event.event-type, case-id: event.case-id, search-id: event.search-id})
          ::hot::http/HttpResponse({status: 200, body: {received: true}})
        }
      }
    }
  }
}
```

## Notes & limits

- **No silent retries**: non-2xx responses return `err(HttpError)` with `status`, `error-code`, `title`, `detail`, `request-id`, `retry-after`, and a PII-redacted `body` and `message`. Use `::complyadvantage::api/is-retryable` (408, 429, 500, 502, 503, 504) with a Hot handler or schedule `retry` policy.
- **PII & secret protection**: sensitive fields (`ssn`, `tin`, `dob`, `date_of_birth`, `passport_number`, `iban`, `account_number`, `card_number`, `email`, `phone_number`, `password`, `secret`, `access_token`, `api_key`, etc.) and digit/email patterns are redacted from `HttpError` bodies and messages, while support correlation identifiers (`x-request-id`, `x-correlation-id`, Mesh `identifier`) remain accessible in `HttpError.request-id`.
- **Mesh token reuse**: passing `access-key` + `secret` or `username` + `password` + `realm` without a pre-fetched `token` exchanges a fresh Bearer JWT per call. For high-throughput runs, call `::complyadvantage::mesh/mesh-token()` once (tokens are valid for 24 hours) and pass `{token: tok.access_token}` in `opts`.
- **Mesh endpoint conventions**: Mesh onboards customers through `POST /v2/workflows/sync/create-and-screen`, transitions cases via `POST /v2/cases/{case_identifier}/transition`, scopes alerts under `GET /v2/cases/{case_identifier}/alerts` (with risk hits at `GET /v2/alerts/{alert_identifier}/risks`), processes transactions via `POST /v3/transactions/process`, and reviews held transactions via `POST /v3/transactions/review?transaction_identifier={id}` with `{review_decision: "RELEASE" | "REJECT"}` (the per-id `POST /v3/transactions/{id}/review` is deprecated). `update-customer-monitoring` sends `{entity_screening: {enabled, configuration_identifier?}}` to `PATCH /v2/customers/{id}/monitor`. The v2 create-and-screen endpoints are used because the v3 ones additionally require the "Access to next-generation data pipeline" account feature; reach v3 through `::complyadvantage::api/call-mesh` if your account has it.

## License

Apache-2.0 — see [LICENSE](LICENSE).
