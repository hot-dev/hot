# baselayer

[Baselayer](https://www.baselayer.com) Public KYB REST API bindings for Hot: business verification searches (`POST /searches`, `GET /searches`, `GET /searches/{id}`, PDF report export `POST /searches/{id}/export`), corporate entity profiles (`GET /businesses/{id}`), standalone IRS TIN verification (`POST /tin_verifications`), standalone OFAC and PEP watchlist screening (`POST /ofac/searches`, `POST /pep/searches`), continuous portfolio monitoring (`/portfolio/items`, `/portfolio/groups`), `X-Next-Cursor` pagination, PII-redacted `HttpError` responses, and Svix / Standard Webhooks signature verification. Anything not wrapped is one `::baselayer::api/call` away.

## Install

Add `hot.dev/baselayer` to your project's dependencies in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/baselayer": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `baselayer.api.key` | yes, unless passed in `opts` | Sandbox or Production API key from the Baselayer Console (`API Keys`), sent in the `X-API-Key` header. Baselayer uses `https://api.baselayer.com` for both Sandbox and Production — the API key selects the environment |
| `baselayer.base.url` | no | Optional API root override (defaults to `https://api.baselayer.com`) |
| `baselayer.webhook.secret` | for webhooks | Svix signing secret (`whsec_...`) from the Baselayer Console (`Webhooks & Logs`) |

### Per-call credentials and request options

Every API-calling function accepts an optional trailing `opts` Map (or `::baselayer::api/RequestOptions`):

| Option | Description |
|---|---|
| `api-key` | Overrides `baselayer.api.key` for this call only. Masked via `::hot::ctx/mark-secret` and never written to ctx. A present but blank/null `api-key` returns an `Err` and never falls back to context |
| `base-url` | Overrides the API root for this call. Requires `api-key` in the same `opts` so context secrets never leak to a per-call URL |
| `env` | Optional `"production"` or `"sandbox"` label (both point to `https://api.baselayer.com`; unknown names return an `Err`) |
| `prefer` | Optional RFC 7240 `Prefer` header (e.g. `"respond-async"`, `"wait=30"`) |
| `idempotency-key` | Optional `Idempotency-Key` header (up to 255 printable chars) for safe retries on `POST` searches/checks |
| `accept` | Optional `Accept` header override (defaults to `"application/json"`) |

```hot
tenant {api-key: ::hot::ctx/get("tenant-b.baselayer.api.key")}
report ::baselayer::searches/get-search("febe48f6-1f57-11ef-8bbf-1edb1b067314", tenant)
```

## Quick start

```hot
::searches ::baselayer::searches
::webhooks ::baselayer::webhooks

// 1. Start an asynchronous KYB search with an idempotency key
start-kyb fn (account-id: Str): Map {
  ::searches/create-search({
    name: "Howard Concrete Pumping Co Inc",
    address: "2327 Hill Church Houston Rd, Canonsburg PA 15317",
    officer_names: ["Frank Howard Jr"],
    website: "https://www.howardconcretepumping.com/"
  }, {prefer: "respond-async", idempotency-key: account-id})
}

// 2. Verify inbound Svix webhooks and normalize completed searches
on-baselayer-webhook
meta {webhook: {service: "baselayer", path: "/baselayer/webhook"}, secret-headers: ["svix-signature", "webhook-signature"]}
fn (request) {
  event ::webhooks/construct-event(request)
  cond {
    is-err(event) => { ::hot::http/HttpResponse({status: 401, body: "invalid signature"}) }
    eq(event.type, "BusinessSearch.completed") => {
      summary ::searches/parse-search(::searches/get-search(event.search-id))
      ::hot::http/HttpResponse({status: 200, body: {received: true, key: ::webhooks/dedupe-key(event), needs-review: summary.needs-review}})
    }
    => { ::hot::http/HttpResponse({status: 200, body: {received: true, key: ::webhooks/dedupe-key(event)}}) }
  }
}
```

## Functions by area

- **`::baselayer`**: Top-level constants (`BASE_URL`, `ENVIRONMENTS`, `DEFAULT_ENV`, `DEFAULT_LIMIT`, `SEARCH_STATES`, `OPEN_STATES`, `TERMINAL_STATES`, `WEBHOOK_EVENTS`) and convenience re-exports for core search, compliance, portfolio, and webhook functions.
- **`::baselayer::searches`**:
  - Business searches: `create-search`, `get-search`, `list-searches`, `list-all-searches`, `export-search-pdf`, `export-path`, `export-result`, `is-done`, `parse-search`, `validate-create`
  - Corporate profiles: `get-business`
  - Standalone IRS TIN verification: `verify-tin`, `get-tin-verification`, `validate-tin-params`
  - Standalone watchlists: `search-ofac`, `search-pep`
  - Portfolio monitoring: `add-portfolio-item`, `get-portfolio-item`, `list-portfolio-items`, `list-all-portfolio-items`, `delete-portfolio-item`, `list-portfolio-groups`, `create-portfolio-group`, `validate-portfolio-item`
- **`::baselayer::webhooks`**:
  - Signature verification & normalization: `verify-request`, `verify-signature`, `verify-at`, `construct-event`, `parse-event`, `dedupe-key`, `decode-secret`, `signed-content`, `sign`
  - Endpoint management: `list-webhooks`, `parse-webhook-list`, `create-webhook`, `webhook-body`, `get-webhook`, `delete-webhook`
- **`::baselayer::api`**:
  - Transport & escape hatch: `call`, `send`, `send-raw`, `build-request`, `auth-headers`, `resolve`, `resolve-from`, `normalize-base-url`
  - Serialization & URLs: `compact`, `query-string`, `seg`
  - Pagination: `list-page`, `collect`, `collect-pages`, `page-items`, `next-cursor`
  - Errors & redaction: `HttpError`, `error-status`, `retry-after`, `is-retryable`, `error-message`, `redact`, `redact-text`, `is-sensitive-key`, `parse-int`

## Notes & limits

- **Sandbox data**: Sandbox and Production share `https://api.baselayer.com`, selected by API key. Sandbox searches are free and match pre-configured test cases from the Baselayer documentation (whitespace-sensitive); arbitrary real businesses typically do not match in Sandbox.
- **No silent retries**: Transient failures (`408`, `429`, `500`, `502`, `503`, `504`) return `err(HttpError)` with any `Retry-After` seconds parsed into `retry-after`. Check `::baselayer::api/is-retryable(e)` and let a Hot handler or schedule `retry` policy back off. For `POST` searches, pass `idempotency-key` in `opts` so retries return the original resource instead of creating duplicates.
- **Pagination**: `list-searches`, `list-portfolio-items`, and `list-portfolio-groups` accept `limit` and either `cursor` (from `X-Next-Cursor` / `next_cursor`) or `offset`, which Baselayer does not allow simultaneously. `list-webhooks` takes no parameters: `GET /webhooks` returns `{data, done, iterator, prev_iterator}` and Baselayer documents no way to request a further page.
- **PDF export**: `export-search-pdf` calls `POST /searches/{id}/export` with no body and returns the PDF as `Bytes`. Only completed searches with a matched business can be exported; others return a 422 `Err`.
- **Watchlist batches**: OFAC batch screening (`/ofac/searches/batches`) is not wrapped; use `::baselayer::api/call`.
- **PII & secret redaction**: `HttpError` redacts sensitive keys (`tin`, `ein`, `ssn`, `dob`, `date_of_birth`, `email`, `x-api-key`, `secret`, `download_url`, etc.) and masks email addresses and 4+ digit runs in error messages. `parse-search` never copies raw TINs, SSNs, DOBs, or emails.
- **Webhooks**: Baselayer delivers webhooks through Svix (`svix-id`, `svix-timestamp`, `svix-signature`, or `webhook-*` aliases) with `whsec_...` signing secrets. `verify-request` verifies against `::hot::http/raw-body(request)` in constant time, rejects empty/malformed secrets, and enforces a 300-second replay window by default. Always deduplicate deliveries using `::baselayer::webhooks/dedupe-key`.
- **Unwrapped endpoints**: Use `::baselayer::api/call` for additional Baselayer routes such as `/person_searches`, `/lien_searches`, `/docket_searches`, `/autocomplete/sessions`, `/prefill/businesses`, and portfolio monitoring/notification policies.

## License

Apache-2.0 — see [LICENSE](LICENSE).
