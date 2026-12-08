# sam-gov

The [GSA SAM.gov Public APIs](https://open.gsa.gov/api/exclusions-api/) for Hot: **Exclusions API v4** (federal debarments, suspensions, FASCSA orders, and restricted parties) and **Entity Information API v4** (federal contractor, vendor, and grantee registrations by UEI, CAGE code, or legal business name).

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/sam-gov": "0.1.0"
}
```

## Auth and Context Variables

Each setting comes from per-call `opts` first, then the Context Variable, then the default (`::sam-gov::api/resolve`). Every API-calling function takes an optional trailing `opts` Map, so one run can serve many accounts or tenants. Per-call credentials are never written to context.

| Context Variable | `opts` key | Default | Description |
|---|---|---|---|
| `sam-gov.api-key` | `api-key` | none | **Required** (secret). Free public API key from your [SAM.gov Account Details](https://sam.gov/workspace/profile/account-details) page, sent as the `api_key` query parameter |
| `sam-gov.base-url` | `base-url` | `https://api.sam.gov` | API root. GSA also provides an alpha host at `https://api-alpha.sam.gov` |

`api-key` is marked secret via `::hot::ctx/mark-secret` so it is masked in call records, and it is always redacted from `HttpError.url`, `HttpError.message`, `HttpError.headers`, `HttpError.body`, and returned `links`. Passing a blank or null `api-key` in `opts` returns an `Err` and never falls back to context. A per-call `base-url` requires an `api-key` in the same `opts` so context secrets are never sent to a custom URL.

## Quick start

```hot
::sam ::sam-gov

// Search federal exclusions by firm name (SAM.gov returns only active records)
exclusions ::sam/search-exclusions({
  q: "Acme",
  classification: "Firm",
  size: 10
})
exclusions.total-records
first(exclusions.results).excluding-agency-name

// Look up a single registered entity by 12-character UEI
entity ::sam/get-entity-by-uei("ZQGGHJH74DW7")
entity.legal-business-name
entity.registration-status

// Search entities by state and NAICS code, then paginate up to 50 rows
entities ::sam/all-entities({
  registrationStatus: "A",
  physicalAddressProvinceOrStateCode: "VA",
  primaryNaics: "541512"
}, 50)
length(entities)

// Per-call credentials for multi-tenant runs
tenant-res ::sam/search-exclusions({ueiSAM: "ZQGGHJH74DW7"}, {
  api-key: ::hot::ctx/get("tenant.sam-gov.api-key")
})
```

## Functions by area

| Namespace | Types and Functions |
|---|---|
| `::sam-gov` | Types: `Exclusion`, `Entity`. Exclusions: `search-exclusions`, `all-exclusions`, `parse-exclusion`, `exclusions-params`. Entities: `search-entities`, `all-entities`, `get-entity-by-uei`, `parse-entity`, `entities-params`. Constants: `EXCLUSIONS_PATH`, `ENTITIES_PATH` |
| `::sam-gov::api` | Type: `HttpError` (with `HttpResponse -> HttpError` coercion). Config: `resolve`, `resolve-from`, `given`. Transport & escape hatch: `call`, `request`, `get-json`, `decode-body`, `build-url`, `query-string`, `path-segment`, `compact`. Pagination: `collect-pages`, `next-page`. Errors & redaction: `http-error`, `not-json-error`, `retry-after`, `error-status`, `is-retryable`, `is-not-found`, `redact-url`, `redact-text`, `redact`, `redact-headers`. Constants: `SOURCE`, `BASE_URL`, `ALPHA_BASE_URL`, `DEFAULT_PAGE_SIZE`, `MAX_PAGE_SIZE`, `MAX_SYNC_RECORDS`, `MAX_PAGES`, `RETRYABLE_STATUSES` |

### Escape hatch for other SAM.gov endpoints

Use `::sam-gov::api/call` to reach endpoints not wrapped by `::sam-gov` (for example legacy `/entity-information/v3/entities` or `/opportunities/v2/search`):

```hot
legacy ::sam-gov::api/call("GET", "/entity-information/v3/entities", {
  ueiSAM: "ZQGGHJH74DW7",
  size: 1
})
```

## Pagination

SAM.gov synchronous Exclusions and Entity Information endpoints use 0-indexed `page` (`0, 1, 2, ...`) and `size` (`1` to `10`, default `10`).

- `search-exclusions` and `search-entities` fetch one page and return `{total-records, results, links, raw}` / `{total-records, entities, links, raw}`. The records come from the API's `excludedEntity` and `entityData` lists.
- For Exclusions, GSA documents `page` as `0` to `999`.
- `all-exclusions(params, limit, opts)` and `all-entities(params, limit, opts)` follow pages via `::sam-gov::api/collect-pages` until `limit`, `totalRecords`, an empty page, or the 10,000-record synchronous cap is reached.

## Errors and redaction

Non-2xx responses (and 2xx responses with non-JSON bodies such as HTML maintenance pages) return an `Err` carrying `::sam-gov::api/HttpError`:

- `source`: `"sam-gov"`
- `status`, `url` (with `api_key` and tax-ID params redacted), `headers` (auth headers redacted), `body` (redacted)
- `code`: extracted SAM.gov / `api.data.gov` error code when present
- `retry-after`: parsed `Retry-After` seconds when present
- `message`: a one-line summary with API keys, SSNs/TINs/EINs, and emails redacted

Nothing retries silently inside the package. Check `::sam-gov::api/is-retryable(result)` (true for HTTP `408`, `429`, `500`, `502`, `503`, `504`) and configure retries on your Hot event handler or schedule.

## Notes and limits

- **Synchronous pagination cap**: GSA caps synchronous Exclusions and Entity Information queries at **10 records per page** and **10,000 total records** per query. For larger bulk datasets, use GSA's asynchronous extract endpoints via `::sam-gov::api/call`.
- **Rate limits & key lifecycle**: Standard public SAM.gov keys without an assigned role may be limited to **10 requests/day**, while a free self-service role scales limits (typically up to **1,000 requests/day**). Newly issued keys can take up to 24 hours to activate and expire periodically under GSA rotation policies.
- **Compliance & screening**: This package fetches and normalizes SAM.gov public records; it does not perform fuzzy entity resolution or issue a legal clearance decision.
- **Sensitive queries**: Avoid passing SSNs or TINs in URL query strings unless required by your compliance workflow. Even though this package redacts `api_key`, `ssnOrTinOrEin`, SSNs, TINs, EINs, and emails from `HttpError`, intermediary HTTP proxies may log query strings.

## License

Apache-2.0 - see [LICENSE](LICENSE)
