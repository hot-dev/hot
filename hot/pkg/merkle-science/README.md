# merkle-science

[Merkle Science](https://www.merklescience.com) Compass blockchain risk screening, transaction monitoring, and compliance alert management bindings for Hot. Covers address screening, transaction screening, supported blockchain lookup, DRF pagination (`count` / `next` / `previous` / `results`), address alert listing and resolution, alert status lookup, risk and alert normalizers (`parse-risk`, `parse-alert`), constant-time `X-WEBHOOK-KEY` webhook verification, and PII/secret-redacted errors. Anything not wrapped is one `::merkle-science::api/call` away.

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
| `merkle-science.webhook.secret` | for webhooks | Webhook key configured in Merkle Science Compass (sent in the `X-WEBHOOK-KEY` header), for `::merkle-science::webhooks/verify-request` |

## Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (or `::merkle-science::api/RequestOptions`) with `api-key` and `base-url`, so one run can serve multiple tenants without mutating context:

```hot
tenant {api-key: ::hot::ctx/get("tenant_b.merkle-science.api.key")}
screened ::merkle-science::screening/screen-address("0x0000000000000000000000000000000000000001", 1, {}, tenant)
alerts ::merkle-science::alerts/list-alerts({level: [4, 5]}, tenant)
```

- An `api-key` present in `opts` that is blank or `null` returns an `Err` and never falls back to `merkle-science.api.key`.
- A per-call `base-url` requires `api-key` in the same `opts` so context credentials are never sent to a custom URL.
- Every resolved credential is masked in call records via `::hot::ctx/mark-secret`.

## Quick start

```hot
::ms ::merkle-science
::screening ::merkle-science::screening
::alerts ::merkle-science::alerts

// 1. Fetch the blockchain codes your Compass account covers
chains ::screening/list-blockchains()

// 2. Screen a wallet address and normalize the risk assessment
res ::screening/screen-address(
  "0x0000000000000000000000000000000000000001",
  ::ms/COMMON_BLOCKCHAINS.ETH,
  {customer_id: "user_42", type: 1}
)
risk ::screening/parse-risk(res)
risk.is-high-risk

// 3. Screen a deposit transaction (customer_id, address and type go together)
tx ::screening/screen-transaction("0xabc123", ::ms/COMMON_BLOCKCHAINS.ETH, {
  customer_id: "user_42",
  address: "0x0000000000000000000000000000000000000001",
  type: 1
})
::screening/needs-review(tx)

// 4. Review open alerts (status filter takes alert status ids)
statuses ::merkle-science::api/page-results(::alerts/list-alert-statuses())
open-id first(filter(statuses, eq(%.name, "Open"))).id
open-alerts ::alerts/list-all-alerts({status: [open-id]}, 100)
map(open-alerts, ::alerts/parse-alert)

// 5. Resolve the alerts of one address
::alerts/resolve-alerts({identifier: "0x0000000000000000000000000000000000000001", blockchain: 1})
```

## Functions by area

- **`::merkle-science`**: `BASE_URL`, `RISK_LEVELS`, `RISK_LEVEL_NAMES`, `COMMON_BLOCKCHAINS`, and top-level re-exports (`call`, `screen-address`, `list-addresses`, `screen-transaction`, `list-transactions`, `list-blockchains`, `parse-risk`, `list-alerts`, `list-all-alerts`, `resolve-alerts`, `parse-alert`, `verify-webhook`, `parse-event`, `dedupe-key`).
- **`::merkle-science::screening`**: `screen-address` (`POST /addresses/`), `list-addresses`, `list-all-addresses` (`GET /addresses/`), `screen-transaction` (`POST /transactions/`), `list-transactions`, `list-all-transactions` (`GET /transactions/`), `list-blockchains` (`GET /blockchains/`), `normalize-risk-level`, `parse-risk`, `is-high-risk`, `needs-review`, `validate-blockchain`, plus pure `*-request` builders.
- **`::merkle-science::alerts`**: `list-alerts`, `list-all-alerts` (`GET /addresses/alerts/`), `resolve-alerts` (`POST /addresses/alerts/resolve/`), `list-alert-statuses` (`GET /alert-statuses/`), `parse-alert`, `is-alert-open`, `is-alert-closed`, plus pure `*-request` builders.
- **`::merkle-science::webhooks`**: `verify-request`, `verify-signature`, `verify-webhook-key`, `parse-timestamp-ms`, `is-fresh-timestamp`, `construct-event`, `parse-event`, `dedupe-key`, `is-alert-event`, `is-high-risk-event`.
- **`::merkle-science::api`**: `call`, `send`, `request`, `build-request`, `resolve`, `resolve-from`, `compact`, `query-string`, `seg`, `HttpError`, `error-status`, `retry-after`, `is-retryable`, `redact`, `redact-text`, `is-sensitive-key`, `page-results`, `page-count`, `next-page-url`, `next-query-string`, `collect-pages`, `collect`.

## Webhooks

Compass sends the webhook key you configured in the `X-WEBHOOK-KEY` header (with `X-WEBHOOK-VERSION`); that is the only verification Merkle Science documents. `::merkle-science::webhooks/verify-request` checks it in constant time by default. An HMAC-SHA256 mode over `::hot::http/raw-body(request)` against `X-Signature` exists as an explicit opt-in (`{mode: "hmac"}`), but the Merkle Science docs do not describe webhook signatures, so use it only if your deployment is known to send one. No timestamp is checked unless you pass `{max-age-seconds: 300}`; in the default mode the window then applies only to the documented payload `timestamp` (Compass replays it verbatim across retries, so keep the window wider than your retry policy). The `X-Timestamp` / `X-Signature-Timestamp` headers are read only in the opt-in HMAC mode; the vendor docs do not describe them. Deduplicate with `dedupe-key`.

`parse-event` returns the documented report-download fields (`event-type`, `version`, `timestamp`, `request-id`, `status`, `download-url`, `message`); `download-url` is a signed URL and is masked with `::hot::ctx/mark-secret`. Merkle Science does not document alert event payloads, so the alert fields (`alert-id`, `identifier`, `blockchain`, `risk-level`, ...) are best-effort.

```hot
::store ::hot::store
::wh ::merkle-science::webhooks

seen ::store/Map({name: "merkle-science-webhook-events"})

merkle-webhook
meta {webhook: {service: "merkle-science", path: "/merkle-science/webhook"}, secret-headers: ["x-webhook-key"]}
fn (request) {
  event ::wh/construct-event(request)
  cond {
    is-err(event) => { ::hot::http/HttpResponse({status: 401, body: "invalid webhook key"}) }
    => {
      key ::wh/dedupe-key(event)
      cond {
        is-some(::store/get(seen, key)) => { ::hot::http/HttpResponse({status: 200, body: {duplicate: true}}) }
        => {
          ::store/put(seen, key, {event-type: event.event-type, status: event.status})
          ::hot::http/HttpResponse({status: 200, body: {received: true}})
        }
      }
    }
  }
}
```

## Notes & limits

- **No silent retries**: non-2xx responses return `err(HttpError)` with `status`, `error-code`, `detail`, `request-id`, `retry-after`, and a redacted `body` and `message`. Use `::merkle-science::api/is-retryable` (408, 429, 500, 502, 503, 504) with a Hot handler or schedule `retry` policy.
- **PII & wallet-data protection**: credentials (`X-API-KEY`, `X-WEBHOOK-KEY`, `secret`, `token`, etc.), PII (`email`, `ssn`, `iban`, etc.), embedded emails, EVM/Bech32 addresses, and digit runs are redacted from `HttpError` bodies and messages, and client-side validation errors never echo submitted addresses or hashes.
- **DRF pagination safety**: `collect` follows DRF `next` links by extracting only the query string and staying pinned to your configured `base-url` and endpoint path, so `X-API-KEY` is never sent to a different host.
- **Blockchains**: requests take a numeric `blockchain` code. `COMMON_BLOCKCHAINS` holds documented codes (`BTC` `0`, `ETH` `1`, `LTC` `2`, `BCH` `3`, `XRP` `4`, `DOGE` `6`, `BNB` `8`, `MATIC` `9`, `TRX` `10`); call `list-blockchains()` for the chains your Compass account covers. Tokens such as USDT are digital assets on a chain: screen them with that chain's code.
- **Risk levels**: Compass uses `0` No Risk, `1` Info, `2` Caution, `3` Medium, `4` High, `5` Critical; `parse-risk` and `parse-alert` normalize these to `no_risk` … `critical`. `is-high-risk` means High or Critical; `needs-review` means Caution or above.
- **Resolving alerts**: `resolve-alerts` refuses an empty body, which Compass would treat as "resolve every alert".
- **Unwrapped endpoints**: use `::merkle-science::api/call` for other Compass endpoints such as customers, cases, archive (`/addresses/archive/`, `/transactions/archive/`), digital assets (`/blockchains/{blockchain}/digital-assets/`) or report downloads.

## License

Apache-2.0 — see [LICENSE](LICENSE).
