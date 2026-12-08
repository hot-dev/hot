# elliptic

[Elliptic](https://www.elliptic.co) AML API v2 blockchain risk screening bindings for Hot. Covers Base64 HMAC-SHA256 request signing (`x-access-key`, `x-access-timestamp`, `x-access-sign`), synchronous and async/batch wallet exposure screening, holistic and single-asset transaction screening, customer lookup, `page`/`per_page` pagination, analysis risk normalization (`parse-analysis`, `is-high-risk`), per-call credential isolation, and PII/secret-redacted errors. Anything not wrapped is one `::elliptic::api/call` away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/elliptic": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `elliptic.api.key` | yes, unless passed in `opts` | Elliptic API key sent in `x-access-key` |
| `elliptic.api.secret` | yes, unless passed in `opts` | Elliptic Base64-encoded API secret, decoded to compute the Base64 HMAC-SHA256 `x-access-sign` header |
| `elliptic.base.url` | no | Custom base URL override (default `https://aml-api.elliptic.co`, trailing slash stripped) |

## Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (or `::elliptic::api/RequestOptions`) with `api-key`, `api-secret`, and optional `base-url`, so one run can serve multiple tenants without mutating context:

```hot
tenant {
  api-key: ::hot::ctx/get("tenant_b.elliptic.api.key"),
  api-secret: ::hot::ctx/get("tenant_b.elliptic.api.secret")
}
wallet ::elliptic::screening/screen-wallet(
  "0x9b322e68bee8f7d6c1c4d32083e9fe159a36aab1",
  "holistic",
  {customer_reference: "cust_42"},
  tenant
)
analyses ::elliptic::screening/list-analyses({page: 1, per_page: 20}, tenant)
```

- `api-key` and `api-secret` come as a pair; supplying only one in `opts` returns an `Err` rather than mixing with context credentials.
- Either key present in `opts` as blank or `null` returns an `Err` and never falls back to context.
- A per-call `base-url` requires both `api-key` and `api-secret` in the same `opts` so context secrets are never sent to a custom URL.
- Every resolved credential is masked in call records via `::hot::ctx/mark-secret`.

## Quick start

```hot
::el ::elliptic
::screening ::elliptic::screening

// 1. Run a synchronous holistic wallet exposure screening
wallet-res ::screening/screen-wallet(
  "0x9b322e68bee8f7d6c1c4d32083e9fe159a36aab1",
  ::el/ASSETS.HOLISTIC,
  {customer_reference: "cust_42"}
)
wallet ::screening/parse-analysis(wallet-res)
wallet.risk-score
wallet.is-high-risk

// 2. Run a synchronous Bitcoin deposit transaction screening
tx-res ::screening/screen-transaction(
  "9f13c7a05e8b426d1a7fd3902c645be81730af59dc26e04b8f7215ca3d9e6b08",
  ::el/ASSETS.BTC,
  ::el/ANALYSIS_TYPES.SOURCE_OF_FUNDS,
  {
    blockchain: ::el/BLOCKCHAINS.BITCOIN,
    output_address: "bc1q7k2m4xv9pd83raeyu5twgh06zqsncl1fj4dm82",
    customer_reference: "cust_42"
  }
)
::screening/is-high-risk(tx-res)

// 3. Submit an async batch of wallet screenings and poll by ID
batch ::screening/screen-wallet-async([
  {hash: "0x9b322e68bee8f7d6c1c4d32083e9fe159a36aab1", asset: "holistic", customer_reference: "cust_42"}
])
::screening/get-wallet-analysis(first(batch).id)

// 4. Paginate recent analyses or customers
recent ::screening/list-all-analyses({per_page: 50, sort: "-created_at"}, 200)
customers ::screening/list-customers({page: 1, per_page: 20})
```

## Functions by area

- **`::elliptic`**: `BASE_URL`, `SUBJECT_TYPES`, `ANALYSIS_TYPES`, `OUTPUT_TYPES`, `ASSETS`, `BLOCKCHAINS`, `PROCESS_STATUSES`, and top-level re-exports (`call`, `screen-wallet`, `screen-wallet-async`, `get-wallet-analysis`, `list-wallet-analyses`, `list-all-wallet-analyses`, `screen-transaction`, `screen-transaction-async`, `get-analysis`, `list-analyses`, `list-all-analyses`, `list-customers`, `list-all-customers`, `get-customer`, `parse-analysis`, `is-high-risk`).
- **`::elliptic::screening`**: `screen-wallet`, `screen-wallet-async`, `get-wallet-analysis`, `list-wallet-analyses`, `list-all-wallet-analyses`, `screen-transaction`, `screen-transaction-async`, `get-analysis`, `list-analyses`, `list-all-analyses`, `list-customers`, `list-all-customers`, `get-customer`, `parse-analysis`, `is-high-risk`, plus pure `*-request` builders.
- **`::elliptic::api`**: `string-to-sign`, `sign`, `auth-headers`, `build-request`, `send`, `request`, `call`, `unwrap`, `resolve`, `resolve-from`, `RequestOptions`, `compact`, `encode-body`, `query-string`, `seg`, `HttpError`, `error-status`, `retry-after`, `is-retryable`, `redact`, `redact-text`, `is-sensitive-key`, `page-items`, `page-meta`, `next-page`, `collect-pages`, `collect`.

## Notes & limits

- **Request signing**: Elliptic authenticates requests with `x-access-key`, `x-access-timestamp` (current Unix epoch in **milliseconds**), and `x-access-sign` (Base64-encoded HMAC-SHA256 keyed with the Base64-decoded API secret over `timestamp + UPPERCASE(method) + lowercase(path_with_query) + body`, where `body` is `"{}"` for bodiless requests like `GET` and the exact JSON body string for `POST`/`PUT`/`PATCH`).
- **Rate limits & retries**: Elliptic applies a global rate limit (500 req/min) plus stricter per-endpoint limits on screening endpoints (such as 4 req/s for batch async and 15 req/s for synchronous endpoints), returning `X-RateLimit-Limit`, `X-RateLimit-Remaining`, and `X-RateLimit-Reset` headers. Nothing in this package retries silently — non-2xx responses return `err(HttpError)` with `retry-after`, `rate-limit-remaining`, and `rate-limit-reset`. Use `::elliptic::api/is-retryable` (408, 429, 500, 502, 503, 504) with a Hot handler or schedule `retry` policy.
- **PII & wallet-data protection**: credentials (`x-access-key`, `x-access-sign`, `secret`, `token`, etc.), customer references (`customer_reference`, `reference`), PII (`email`, `ssn`, `iban`, etc.), embedded emails, EVM/BTC addresses, and digit runs are redacted from `HttpError` bodies and messages, and client-side validation errors never echo submitted wallet addresses or transaction hashes.
- **Customers**: in Elliptic AML API v2, customers are created automatically when you pass `customer_reference` on a wallet or transaction screening request; use `list-customers` (`GET /v2/customers`) and `get-customer` (`GET /v2/customers/{id}`) to retrieve them, or `::elliptic::api/call` for bulk updates (`/v2/customers/investigator`, `/v2/customers/workflow_status`).
- **Webhooks**: Elliptic delivers CloudEvents webhooks from static IP `63.34.157.203` signed asymmetrically (Ed25519) via `Webhook-Id`, `Webhook-Timestamp`, and `Webhook-Signature` headers using Elliptic's published public key; verify inbound webhooks with `::hot::hash/ed25519-verify` against `::hot::http/raw-body(request)` when receiving webhook deliveries.
- **Batch size**: `POST /v2/wallet` and `POST /v2/analyses` accept up to `100` entries per batch (`::elliptic::screening/MAX_BATCH_SIZE`).

## License

Apache-2.0 — see [LICENSE](LICENSE).
