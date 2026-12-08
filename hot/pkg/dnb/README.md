# dnb

[Dun & Bradstreet Direct+](https://directplus.documentation.dnb.com) REST API bindings for Hot: Identity Resolution (Cleanse & Match), Data Blocks company enrichment (firmographics, corporate hierarchy, principals, financials, ownership insights), Ultimate Beneficial Ownership (UBO), criteria search with pagination, monitoring registrations and notifications, OAuth 2.0 client credentials with Basic auth token exchange and per-run caching, and PII/secret-redacted errors. Anything not wrapped is one `::dnb::api/call` away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/dnb": "0.1.0"
}
```

## Auth & Context Variables

Configure **either** OAuth 2.0 client credentials (recommended — minted tokens are cached for the run) **or** a pre-minted Bearer access token:

| Context Variable | Required | Description |
|---|---|---|
| `dnb.client.id` | yes (OAuth flow) | Direct+ Consumer Key / Client ID |
| `dnb.client.secret` | yes (OAuth flow) | Direct+ Consumer Secret / Client Secret |
| `dnb.access.token` | yes (direct token flow) | Pre-minted Bearer access token (`Authorization: Bearer <token>`). Takes precedence over client credentials when set |
| `dnb.base.url` | no | Override Direct+ API base URL (default `https://plus.dnb.com`) |
| `dnb.token.url` | no | Override OAuth token URL (default `https://plus.dnb.com/v3/token`, or `${dnb.base.url}/v3/token`; set to `https://plus.dnb.com/v2/token` for legacy v2 token accounts) |

Direct+'s `POST /v3/token` endpoint authenticates via HTTP Basic (`base64("{client-id}:{client-secret}")`) with JSON body `{"grant_type":"client_credentials"}` and returns `{access_token, expiresIn}` (typically 86,400 seconds / 24 hours). Minted tokens are cached in the run's secret context keyed by a SHA-256 fingerprint of the credentials and refreshed 60 seconds before expiry. Call `::dnb::api/invalidate()` to drop a cached token explicitly.

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (`access-token` / `token`, `client-id`, `client-secret`, `base-url`, `token-url`), so a single run can query multiple Direct+ accounts or environments:

```hot
tenant {
  client-id: ::hot::ctx/get("tenant_b.dnb.client.id"),
  client-secret: ::hot::ctx/get("tenant_b.dnb.client.secret")
}
res ::dnb::entities/cleanse-match({name: "Acme Corp", countryISOAlpha2Code: "US"}, tenant)
```

Security guarantees:
- Per-call credentials replace the context identity completely (no mixing `opts.client-id` with `dnb.client.secret`, and per-call credentials never inherit a custom `dnb.base.url` from context).
- Any explicit credential, `base-url`, or `token-url` key that is blank or `null` in `opts` returns an `Err` and never falls back to context.
- Passing `base-url` or `token-url` in `opts` requires per-call credentials so context secrets never leak to a custom host.
- All credentials and minted tokens are masked with `::hot::ctx/mark-secret`.

## Quick start

```hot
::dnb ::dnb
::entities ::dnb::entities

// 1. Identity Resolution: match a business to its 9-digit D-U-N-S
matched ::entities/cleanse-match({
  name: "Dun & Bradstreet",
  streetAddressLine1: "5335 Gate Pkwy",
  addressLocality: "Jacksonville",
  addressRegion: "FL",
  countryISOAlpha2Code: "US",
  candidateMaximumQuantity: 5,
  confidenceLowerLevelThresholdValue: 7
})
candidates ::entities/parse-match-candidates(matched)
best first(candidates)

// 2. Enrich with KYB Data Blocks (firmographics, hierarchy, principals)
profile if(
  is-some(best),
  ::entities/get-data-blocks(best.duns, {
    blockIDs: [
      ::dnb/DATA_BLOCKS.company-info,
      ::dnb/DATA_BLOCKS.hierarchy,
      ::dnb/DATA_BLOCKS.principals
    ],
    orderReason: "6332",
    customerReference: "kyb-onboarding-42"
  }),
  null
)

// 3. Beneficial Ownership (UBO) at >= 25% threshold
ubo if(
  is-some(best),
  ::entities/get-beneficial-ownership(best.duns, {ownershipPercentage: 25}),
  null
)

// 4. Criteria search across pages
results ::entities/search-all-criteria({searchTerm: "Acme", countryISOAlpha2Code: "US"}, 100)
length(results)
```

## Functions by area

**`::dnb`** (top-level constants & shortcuts): `BASE_URL`, `TOKEN_URL`, `DEFAULT_PAGE_SIZE`, `DATA_BLOCKS`, `call`, `normalize-duns`, `cleanse-match`, `parse-match-candidate`, `parse-match-candidates`, `get-data-blocks`, `get-beneficial-ownership`, `search-criteria`, `search-all-criteria`, `parse-search-candidate`, `list-monitoring-registrations`, `get-monitoring-notifications`.

**`::dnb::entities`**: `normalize-duns`, `build-cleanse-match-params`, `cleanse-match`, `parse-match-candidate`, `parse-match-candidates`, `build-data-blocks-params`, `get-data-blocks`, `build-beneficial-ownership-params`, `get-beneficial-ownership`, `build-search-criteria-body`, `search-criteria`, `search-all-criteria`, `parse-search-candidate`, `list-monitoring-registrations`, `get-monitoring-notifications`.

**`::dnb::api`**: `BASE_URL`, `TOKEN_URL`, `DEFAULT_PAGE_SIZE`, `RequestOptions`, `resolve`, `resolve-from`, `is-configured`, `basic-auth-header`, `access-token`, `exchange-token`, `invalidate`, `build-token-request`, `parse-token-response`, `token-fingerprint`, `cache-key`, `token-expiry`, `cached-token`, `build-request`, `send`, `call`, `search-candidates`, `next-search-page`, `collect-search-pages`, `compact`, `query-string`, `seg`, `HttpError`, `error-status`, `error-code`, `error-details`, `transaction-id`, `error-message`, `retry-after`, `is-retryable`, `redact`, `redact-text`, `is-sensitive-key`, `parse-int`, `normalize-url`, `derive-token-url`, `mark-credentials`.

## Notes & limits

- **Entitlements & billing**: D&B Direct+ Data Blocks (`blockIDs`) and Beneficial Ownership (`cmpbol` / `cmpbos`) are licensed per contract. Request only the Data Blocks you are entitled to; `00041` (`HTTP 403`) indicates an unlicensed block or product.
- **Beneficial Ownership options**: `get-beneficial-ownership` calls `GET /v1/beneficialownership` (defaulting `productId: "cmpbol"` and `versionId: "v1"`). Accounts licensed for Ownership Insight Data Blocks instead can call `get-data-blocks(duns, [::dnb/DATA_BLOCKS.ownership-insight])`.
- **No internal retries**: This package never retries or sleeps internally. Inspect `::dnb::api/is-retryable(err)` (HTTP 408, 429, 500, 502, 503, 504) and `::dnb::api/retry-after(err)`, and let your Hot event handler or schedule `retry` policy back off.
- **PII & secret redaction**: `HttpError` parses `{transactionDetail: {transactionID}, error: {errorCode, errorMessage, errorDetails}}` and redacts sensitive keys (`client_secret`, `access_token`, `ssn`, `tin`, `ein`, `registrationNumber`, `dob`, `email`, `telephoneNumber`, `Authorization`, etc.) as well as emails, `Bearer`/`Basic` credentials, SSNs, and long digit runs in error messages while preserving D&B's short `errorCode` and `transaction-id`. Avoid logging raw principals or UBO responses containing natural-person PII.
- **Monitoring**: Direct+ Monitoring is pull-based via `list-monitoring-registrations` (`GET /v1/monitoring/registrations`) and `get-monitoring-notifications` (`GET /v1/monitoring/registrations/{reference}/notifications`). To create registrations or add/remove D-U-N-S portfolios, use `::dnb::api/call`.

## License

Apache-2.0 — see [LICENSE](LICENSE).
