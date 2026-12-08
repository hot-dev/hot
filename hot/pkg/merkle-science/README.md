# merkle-science

[Merkle Science](https://www.merklescience.com) Compass blockchain risk screening, transaction monitoring, and compliance alert management bindings for Hot. Covers single and bulk address screening, transaction screening, supported currency lookup, DRF pagination (`count` / `next` / `previous` / `results`), alert listing and triage updates, risk and alert normalizers (`parse-risk`, `parse-alert`), constant-time HMAC-SHA256 and `X-WEBHOOK-KEY` webhook verification, and PII/secret-redacted errors. Anything not wrapped is one `::merkle-science::api/call` away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/merkle-science": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `merkle-science.api.key` | yes, unless passed in `opts` | Merkle Science Compass API key (sent in the `X-API-KEY` header) |
| `merkle-science.base.url` | no | Custom base URL override (default `https://api.merklescience.com/api/v4.2`, trailing slash stripped). Use for dedicated tenant instances, sandbox environments, or other API versions (such as `/api/v3` or `/api/v4.1`) |
| `merkle-science.webhook.secret` | for webhooks | Webhook signing/shared secret configured in Merkle Science Compass for `::merkle-science::webhooks/verify-request` |

## Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (or `::merkle-science::api/RequestOptions`) with `api-key` and `base-url`, so one run can serve multiple tenants without mutating context:

```hot
tenant {api-key: ::hot::ctx/get("tenant_b.merkle-science.api.key")}
screened ::merkle-science::screening/screen-address("0x0000000000000000000000000000000000000001", 1, {}, tenant)
alerts ::merkle-science::alerts/list-alerts({status: "open", limit: 20}, tenant)
```

- An `api-key` present in `opts` that is blank or `null` returns an `Err` and never falls back to `merkle-science.api.key`.
- A per-call `base-url` requires `api-key` in the same `opts` so context credentials are never sent to a custom URL.
- Every resolved credential is masked in call records via `::hot::ctx/mark-secret`.

## Quick start

```hot
::ms ::merkle-science
::screening ::merkle-science::screening
::alerts ::merkle-science::alerts

// 1. Fetch authoritative currency codes for your Compass tenant
currencies ::screening/list-currencies()

// 2. Screen a wallet address and normalize the risk assessment
res ::screening/screen-address(
  "0x0000000000000000000000000000000000000001",
  ::ms/COMMON_CURRENCIES.ETH,
  {caller_reference: "user_42"}
)
risk ::screening/parse-risk(res)
risk.is-high-risk

// 3. Screen a transaction hash
tx ::screening/screen-transaction("0xabc123", ::ms/COMMON_CURRENCIES.ETH, {direction: "incoming"})
::screening/needs-review(tx)

// 4. Review and update open compliance alerts
open-alerts ::alerts/list-all-alerts({status: "open", limit: 50}, 100)
map(open-alerts, ::alerts/parse-alert)
```

## Functions by area

- **`::merkle-science`**: `BASE_URL`, `RISK_LEVELS`, `RISK_LEVEL_NAMES`, `COMMON_CURRENCIES`, and top-level re-exports (`call`, `screen-address`, `list-addresses`, `get-address`, `screen-addresses-bulk`, `screen-transaction`, `list-transactions`, `get-transaction`, `list-currencies`, `parse-risk`, `list-alerts`, `list-all-alerts`, `get-alert`, `update-alert`, `parse-alert`, `verify-webhook`, `parse-event`, `dedupe-key`).
- **`::merkle-science::screening`**: `screen-address`, `list-addresses`, `list-all-addresses`, `get-address`, `screen-addresses-bulk`, `screen-transaction`, `list-transactions`, `list-all-transactions`, `get-transaction`, `list-currencies`, `normalize-risk-level`, `parse-risk`, `is-high-risk`, `needs-review`, `validate-currency`, plus pure `*-request` builders.
- **`::merkle-science::alerts`**: `list-alerts`, `list-all-alerts`, `get-alert`, `update-alert`, `parse-alert`, `is-alert-open`, `is-alert-closed`, plus pure `*-request` builders.
- **`::merkle-science::webhooks`**: `verify-request`, `verify-signature`, `verify-webhook-key`, `parse-timestamp-ms`, `is-fresh-timestamp`, `construct-event`, `parse-event`, `dedupe-key`, `is-alert-event`, `is-high-risk-event`.
- **`::merkle-science::api`**: `call`, `send`, `request`, `build-request`, `resolve`, `resolve-from`, `compact`, `query-string`, `seg`, `HttpError`, `error-status`, `retry-after`, `is-retryable`, `redact`, `redact-text`, `is-sensitive-key`, `page-results`, `page-count`, `next-page-url`, `next-query-string`, `collect-pages`, `collect`.

## Webhooks

`::merkle-science::webhooks/verify-request` defaults to constant-time HMAC-SHA256 verification over `::hot::http/raw-body(request)` against `X-Signature` (supporting `sha256=` prefixes and comma-separated rotation signatures). For Compass portals configured with the static `X-WEBHOOK-KEY` header, use `::merkle-science::webhooks/verify-webhook-key` or pass `{mode: "webhook-key"}` explicitly. Pass `{max-age-seconds: 300}` to enforce timestamp freshness against `X-Timestamp` / `X-Signature-Timestamp` or payload timestamps, and deduplicate with `dedupe-key`.

```hot
::store ::hot::store
::wh ::merkle-science::webhooks

seen ::store/Map({name: "merkle-science-webhook-events"})

merkle-webhook
meta {webhook: {service: "merkle-science", path: "/merkle-science/webhook"}, secret-headers: ["x-signature", "x-webhook-key"]}
fn (request) {
  event ::wh/construct-event(request)
  cond {
    is-err(event) => { ::hot::http/HttpResponse({status: 401, body: "invalid signature"}) }
    => {
      key ::wh/dedupe-key(event)
      cond {
        is-some(::store/get(seen, key)) => { ::hot::http/HttpResponse({status: 200, body: {duplicate: true}}) }
        => {
          ::store/put(seen, key, {alert-id: event.alert-id, risk-level: event.risk-level})
          ::hot::http/HttpResponse({status: 200, body: {received: true}})
        }
      }
    }
  }
}
```

## Notes & limits

- **No silent retries**: non-2xx responses return `err(HttpError)` with `status`, `error-code`, `detail`, `request-id`, `retry-after`, and a redacted `body` and `message`. Use `::merkle-science::api/is-retryable` (408, 429, 500, 502, 503, 504) with a Hot handler or schedule `retry` policy.
- **PII & wallet-data protection**: credentials (`X-API-KEY`, `X-WEBHOOK-KEY`, `secret`, `token`, etc.), PII (`email`, `ssn`, `iban`, `caller_reference`, etc.), embedded emails, EVM/Bech32 addresses, and digit runs are redacted from `HttpError` bodies and messages, and client-side validation errors never echo submitted addresses or hashes.
- **DRF pagination safety**: `collect` follows DRF `next` links by extracting only the query string and staying pinned to your configured `base-url` and endpoint path, so `X-API-KEY` is never sent to a different host.
- **Currencies**: `COMMON_CURRENCIES` provides verified numeric codes for `BTC` (`0`), `ETH` (`1`), `LTC` (`2`), and `USDT` (`10`); call `list-currencies()` for the complete list supported on your Compass tenant.
- **Unwrapped endpoints**: use `::merkle-science::api/call` for additional Compass or Tracker endpoints such as watchlists (`/watchlists/`) or custom rules.

## License

Apache-2.0 — see [LICENSE](LICENSE).
