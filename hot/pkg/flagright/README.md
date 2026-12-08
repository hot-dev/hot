# flagright

[Flagright](https://www.flagright.com) AML, real-time transaction monitoring, fraud prevention, and case management bindings for Hot. Covers FRAML API real-time transaction verification and events, consumer (KYC) and business (KYB) users and events, paginated batch retrieval, Management API cases, alerts, hits and comments, rule-hit normalizers (`summarize-verification`, `parse-alert`, `parse-case`), `X-Flagright-Signature` HMAC-SHA256 webhook verification with secret rotation support, and PII-redacted errors. Anything not wrapped is one `::flagright::api/call` away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/flagright": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `flagright.api.key` | yes, unless passed in `opts` | API key from Flagright Console > Settings > Developers (sent in the `x-api-key` header) |
| `flagright.region` | no | Deployment region / environment (default `"sandbox"`): `"sandbox"`, `"sandbox-asia-1"`, `"us-1"`, `"eu-1"`, `"eu-2"`, `"asia-1"`, `"asia-2"`, `"asia-3"`, `"au-1"`, `"me-1"` |
| `flagright.env` | no | Alias for `flagright.region` (if both are set they must match) |
| `flagright.base.url` | no | Custom base URL override (no trailing slash) |
| `flagright.webhook.secret` | for webhooks | Endpoint signing secret from Flagright Console > Webhooks, used to verify `X-Flagright-Signature` |

Regional hosts (`::flagright/REGIONS` / `::flagright/ENVIRONMENTS`):

- `sandbox`: `https://sandbox.api.flagright.com` (eu-1 sandbox)
- `sandbox-asia-1`: `https://sandbox-asia-1.api.flagright.com` (asia-1 sandbox)
- `us-1`: `https://us-1.api.flagright.com`
- `eu-1`: `https://eu-1.api.flagright.com`
- `eu-2`: `https://eu-2.api.flagright.com`
- `asia-1`: `https://asia-1.api.flagright.com`
- `asia-2`: `https://asia-2.api.flagright.com`
- `asia-3`: `https://asia-3.api.flagright.com`
- `au-1`: `https://au-1.api.flagright.com`
- `me-1`: `https://me-1.api.flagright.com`

## Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (or `::flagright::api/RequestOptions`) with `api-key`, `region`, `env`, and `base-url`, so a single run can act across multiple Flagright tenants or regions without mutating context:

```hot
tenant {api-key: ::hot::ctx/get("eu.flagright.api.key"), region: "eu-1"}
txn ::flagright::transactions/get-transaction("tx_1001", tenant)
cases ::flagright::cases/list-cases({pageSize: 20}, tenant)
```

- An `api-key` present in `opts` that is blank or `null` returns an `Err` and never falls back to `flagright.api.key`.
- A per-call `base-url` requires `api-key` in the same `opts` so context credentials are never sent to a custom URL.
- Every resolved credential is masked in call records via `::hot::ctx/mark-secret`.

## Quick start

```hot
::txns ::flagright::transactions
::users ::flagright::users
::cases ::flagright::cases

// 1. Register a consumer user
::users/create-consumer-user({
  userId: "user_123",
  createdTimestamp: 1700000000000,
  userDetails: {
    name: {firstName: "Ada", lastName: "Lovelace"},
    countryOfResidence: "GB"
  }
})

// 2. Verify a transaction in real time
result ::txns/verify-transaction({
  type: "DEPOSIT",
  transactionId: "tx_1001",
  timestamp: 1700000005000,
  transactionState: "CREATED",
  destinationUserId: "user_123",
  destinationAmountDetails: {transactionAmount: 2500.0, transactionCurrency: "USD"}
})

summary ::txns/summarize-verification(result)
summary.needs-review

// 3. Record settlement later as a transaction event
::txns/create-transaction-event({
  transactionId: "tx_1001",
  transactionState: "SUCCESSFUL",
  timestamp: 1700000060000,
  eventId: "evt_tx_1001_settled"
})

// 4. Inspect open compliance cases
page ::cases/list-cases({pageSize: 20})
map(or(get(page, "items"), []), ::cases/parse-case)
```

## Functions by area

- **`::flagright`**: `REGIONS`, `ENVIRONMENTS`, `DEFAULT_REGION`, `DEFAULT_PAGE_SIZE`, and top-level re-exports (`call`, `verify-transaction`, `get-transaction`, `create-transaction-event`, `create-consumer-user`, `get-consumer-user`, `create-business-user`, `get-business-user`, `list-cases`, `get-case`, `get-alert`, `verify-webhook`, `parse-event`, `dedupe-key`).
- **`::flagright::transactions`**: `verify-transaction`, `get-transaction`, `create-transaction-event`, `get-transaction-event`, `list-batch-transactions`, `collect-batch-transactions`, `list-batch-transaction-events`, `collect-batch-transaction-events`, `summarize-verification`, `is-allowed`, `is-flagged`, `is-blocked`, plus pure validators and `*-request` builders.
- **`::flagright::users`**: `create-consumer-user`, `get-consumer-user`, `create-consumer-user-event`, `get-consumer-user-event`, `list-batch-consumer-users`, `collect-batch-consumer-users`, `create-business-user`, `get-business-user`, `create-business-user-event`, `get-business-user-event`, `list-batch-business-users`, `collect-batch-business-users`, plus pure validators and `*-request` builders.
- **`::flagright::cases`**: `list-cases`, `collect-cases`, `create-case`, `get-case`, `update-case`, `update-case-status`, `list-case-comments`, `create-case-comment`, `get-case-comment`, `delete-case-comment`, `create-alert`, `get-alert`, `update-alert`, `update-alert-status`, `get-alert-ids-by-transaction`, `get-alert-hits`, `update-alert-hits-status`, `list-alert-comments`, `create-alert-comment`, `get-alert-comment`, `delete-alert-comment`, `parse-alert`, `parse-case`, `is-alert-open`, `is-alert-closed`, `is-case-open`, `is-case-closed`, plus pure `*-request` builders.
- **`::flagright::webhooks`**: `verify-request`, `verify-signature`, `is-fresh-timestamp`, `construct-event`, `parse-event`, `dedupe-key`, `is-alert-event`, `is-case-event`, `is-user-event`, `is-opened-event`, `is-closed-event`, `is-escalated-event`.
- **`::flagright::api`**: `call`, `send`, `request`, `build-request`, `resolve`, `resolve-from`, `region-url`, `compact`, `query-string`, `seg`, `HttpError`, `error-status`, `retry-after`, `is-retryable`, `redact`, `redact-text`, `is-sensitive-key`, `list-page`, `collect`, `collect-pages`, `next-page`, `collect-cursor`, `collect-cursor-pages`, `next-cursor`, `page-items`, `page-total`.

## Webhooks

Flagright signs each webhook delivery with HMAC-SHA256 over the raw request body using your endpoint's signing secret, and sends the hex digest in `X-Flagright-Signature`. During secret rotation, the header can contain multiple comma-separated signatures; `verify-request` checks all candidates in constant time and fails closed on an empty secret or signature.

Flagright retries failed webhook deliveries for up to 3 days and does not include a separate timestamp header. Deduplicate deliveries with `::flagright::webhooks/dedupe-key(event)` (which uses Flagright's unique event `id`). To also enforce a freshness window against the signed payload's `createdTimestamp`, pass `{max-age-seconds: 300}` to `verify-request` or `construct-event`.

```hot
::store ::hot::store
::wh ::flagright::webhooks

seen ::store/Map({name: "flagright-webhook-events"})

flagright-webhook
meta {webhook: {service: "flagright", path: "/flagright/webhook"}, secret-headers: ["x-flagright-signature"]}
fn (request) {
  event ::wh/construct-event(request)
  cond {
    is-err(event) => { ::hot::http/HttpResponse({status: 401, body: "invalid signature"}) }
    => {
      key ::wh/dedupe-key(event)
      cond {
        is-some(::store/get(seen, key)) => { ::hot::http/HttpResponse({status: 200, body: {duplicate: true}}) }
        => {
          ::store/put(seen, key, {type: event.type, case-id: event.case-id, alert-id: event.alert-id})
          ::hot::http/HttpResponse({status: 200, body: {received: true}})
        }
      }
    }
  }
}
```

## Notes & limits

- **No silent retries**: non-2xx responses return `err(HttpError)` with `status`, `error-code`, `validation-error`, `request-id`, `retry-after`, and a PII-redacted `body` and `message`. Use `::flagright::api/is-retryable` (408, 429, 500, 502, 503, 504) with a Hot handler or schedule `retry` policy.
- **PII protection**: sensitive fields (`ssn`, `tin`, `dob`, `iban`, `accountNumber`, `cardNumber`, `email`, `phoneNumber`, `x-api-key`, etc.) and digit/email patterns are redacted from `HttpError` bodies and messages, and client-side validation errors never echo submitted values.
- **Management API permissions**: `/management/cases` and `/management/alerts` endpoints use the same regional base URL and `x-api-key` header, and require Management API permissions enabled on the key in the Flagright Console.
- **Pagination**: FRAML batch retrieval endpoints (`GET /batch/.../{batchId}`) accept `page >= 1` and `pageSize` from `1` to `100` (default `20`) and return `{..., totalCount}`. The Management API case list (`GET /management/cases`) is cursor based: it accepts `start` and `pageSize` and returns `{items, next, hasNext, prev, hasPrev, count, pageSize, last}`; pass `next` as `start` for the following page (`collect-cases` does this). Alert hits (`GET /management/alerts/{alertId}/hits`) take `page` and `pageSize`.
- **Normalizers**: `parse-alert` reads the Management API Alert (`alertStatus`, `ruleDetails.{id,instanceId,name,action,description}`, `entityDetails.transactionIds`, `updatedAt`) or an `ALERT_*` webhook `data` (`status`, top-level `ruleId`/`ruleName`/..., `transactionIds`, `reasons`). `parse-case` reads the Case (`caseStatus`, `alertIds`, `entityDetails.{type,userId,transactionIds}`, `updatedAt`) or a `CASE_*` webhook `data` (`status`, `caseType`, `userId`, `transactionIds`, `reasons`). Cases carry alert IDs only, so `parse-case` returns `alert-ids`/`alert-count`, not parsed alerts.
- **Status changes**: `update-case-status` posts to `/management/cases/{caseId}/statuses` and `update-alert-status` to `/management/alerts/{alertId}/statuses`, both with body field `status`; Flagright requires `reason` when closing.
- **Unwrapped endpoints**: use `::flagright::api/call` for additional Flagright FRAML or Management API endpoints (such as sanctions screening, lists, or SAR reporting).

## License

Apache-2.0 — see [LICENSE](LICENSE).
