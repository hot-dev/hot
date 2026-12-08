# drata

[Drata](https://drata.com) Public API v2 bindings for Hot: continuous compliance controls, mapped framework requirements, evidence library, automated monitoring tests and remediation tickets, third-party vendor risk management (TPRM), personnel compliance, and workspaces. Supports US, EU, and APAC regional hosts, per-call credentials, PII-redacted `HttpError` coercion, cursor and page-number pagination, and a `call` escape hatch for any unwrapped endpoint.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/drata": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `drata.api.key` | yes, unless passed in `opts` | Drata API key generated under **Settings > API Keys** (with scopes for the endpoints you call), or an OAuth 2.0 Bearer token |
| `drata.region` | no | Regional tenant host: `"us"` (default, `https://public-api.drata.com/public/v2`), `"eu"` (`https://public-api.eu.drata.com/public/v2`), or `"apac"` (`https://public-api.apac.drata.com/public/v2`) |
| `drata.base.url` | no | Custom base URL override (e.g. for a proxy or gateway; trailing slashes are stripped) |
| `drata.workspace.id` | no | Default workspace ID for workspace-scoped endpoints (`controls`, `evidence`, `monitoring-tests`, workspace personnel search). Defaults to `1` (the standard ID when Multiple Product Support is not enabled) |

Requests send `Authorization: Bearer {api-key}` and `Accept: application/json`.

## Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (or `::drata::api/RequestOptions`) with `api-key`, `region`, `base-url`, and `workspace-id`. Nothing in `opts` is written to ctx, so one run can serve multiple Drata tenants safely, and per-call API keys are masked via `::hot::ctx/mark-secret`.

```hot
eu-tenant {api-key: ::hot::ctx/get("eu.drata.api.key"), region: "eu", workspace-id: 2}
controls ::drata::controls/list-controls({size: 50}, eu-tenant)
vendors ::drata::vendors/list-vendors({size: 50}, eu-tenant)
```

Safety rules enforced by `::drata::api/resolve`:

- An `api-key` key present in `opts` with a blank or null value is always an `Err` naming `api-key` — it never falls back to `drata.api.key`.
- A per-call `base-url` in `opts` requires a per-call `api-key` in the same `opts` — `drata.api.key` from context is never sent to a custom URL.

## Quick start

```hot
::controls ::drata::controls
::vendors ::drata::vendors
::personnel ::drata::personnel

audit-snapshot fn (): Map {
  // Discover workspaces (default workspace ID is 1 for single-workspace tenants)
  workspaces ::personnel/list-workspaces()

  // Pull controls with mapped test and evidence IDs expanded
  controls ::controls/list-all-controls({"expand[]": ["testIds", "evidenceIds"]}, 200)

  // Inspect automated monitoring tests
  monitors ::controls/list-all-monitors({}, 200)

  // Inspect active third-party vendors and personnel compliance
  vendors ::vendors/list-all-vendors({status: "ACTIVE"}, 200)
  people ::personnel/list-personnel({size: 50, "expand[]": ["complianceChecks"]})

  {
    workspaces: workspaces,
    control-count: length(controls),
    monitor-count: length(monitors),
    vendor-count: length(vendors),
    personnel-page: people
  }
}
```

## Functions by area

**`::drata::controls`**: `list-controls`, `list-all-controls`, `get-control`, `list-control-requirements`, `list-control-evidence`, `list-control-monitors`, `list-evidence`, `list-all-evidence`, `get-evidence`, `list-monitors`, `list-all-monitors`, `get-monitor`, `list-monitor-tickets`, `extract-control-evidence`, `extract-control-monitors`.

**`::drata::vendors`**: `list-vendors`, `list-all-vendors`, `get-vendor`, `list-vendor-documents`, `list-vendor-reviews`, `list-vendor-questionnaires`.

**`::drata::personnel`**: `list-personnel`, `list-all-personnel`, `get-personnel`, `search-personnel`, `search-workspace-personnel`, `list-workspaces`, `list-all-workspaces`.

**`::drata::api`**: `REGIONS`, `DEFAULT_REGION`, `DEFAULT_WORKSPACE_ID`, `DEFAULT_PAGE_SIZE`, `RequestOptions`, `HttpError`, `resolve`, `resolve-from`, `resolve-region`, `base-url`, `auth-header`, `compact`, `query-string`, `seg`, `build-request`, `send`, `workspace-send`, `call`, `list-page`, `next-page`, `next-cursor`, `collect-pages`, `collect-cursor`, `collect`, `collect-all`, `workspace-collect`, `error-status`, `retry-after`, `is-retryable`, `redact`, `redact-text`, `is-sensitive-key`.

**`::drata`**: top-level re-exports of the constants, types, and functions above.

## Errors, retries, and PII redaction

Non-2xx responses return `err(HttpError)` with:

- `status`: HTTP status code
- `code`: Drata's internal error code (string when present)
- `error`: Drata's `error` or `name` field (e.g. `"Bad Request"`, `"NotFoundException"`)
- `messages`: list of detail strings from Drata's `message` field (handles both string and validation-array forms)
- `retry-after`: parsed `Retry-After` header in seconds when present
- `message`: one concise, redacted summary line

Nothing retries or sleeps inside this package. Drata enforces a rate limit of **500 requests per minute per unique source IP**. Check `::drata::api/is-retryable(e)` (HTTP 408, 429, 500, 502, 503, 504) and `::drata::api/retry-after(e)` and let a Hot handler or schedule `retry` policy back off.

All `HttpError` bodies, messages, and summary lines are scrubbed by `::drata::api/redact`: email addresses become `[redacted-email]`, Bearer tokens become `Bearer [redacted]`, digit runs of 4+ digits (SSNs, DOBs, phone numbers) become `[redacted]`, and sensitive keys (`email`, `workEmail`, `ssn`, `dob`, `downloadUrl`, `signedUrl`, `apiKey`, `authorization`, `token`, `secret`, etc.) are replaced with `"[redacted]"`.

## Pagination

Drata Public API v2 uses two pagination styles across its endpoints, and this package supports both:

- **Cursor pagination** (`cursor`, `size`, response `{data, pagination: {cursor, totalCount}}`): used by v2 workspace-scoped endpoints (`controls`, `evidence`, `monitoring-tests`), `personnel`, `workspaces`, `vendors` (`size` 1..500), and `vendor security-reviews`. Followed by `::drata::api/next-cursor`, `collect-cursor`, and `collect-all`.
- **Page-number pagination** (`page` 1-indexed, `limit` 1..50, response `{data, page, limit, total}`): kept for endpoints that answer with that envelope; `GET /vendors` is not one of them. Followed by `::drata::api/next-page`, `collect-pages`, and `collect`.

Both `collect` and `collect-all` inspect the first page response and transparently continue with whichever pagination envelope the server returns.

## Notes & limits

- **API v2 workspace scoping**: Drata Public API v1 (`/public/...`) is deprecated and sunsetted. In Public API v2 (`/public/v2/...`), controls, evidence library items, monitoring tests, and workspace personnel searches live under `/workspaces/{workspaceId}/...`. Single-workspace tenants use workspace `1` by default; multi-workspace tenants can list IDs with `::drata::personnel/list-workspaces()` and set `drata.workspace.id` or pass `{workspace-id: ...}` per call.
- **Control evidence & monitor links**: In v2, `list-control-evidence` and `list-control-monitors` query `GET /workspaces/{workspaceId}/controls/{controlId}` with `expand[]=evidenceIds` and `expand[]=testIds` respectively, returning the mapped IDs alongside the control payload. Use `list-evidence`/`get-evidence` and `list-monitors`/`get-monitor` to fetch full records.
- **Permissions & tiers**: Drata API keys are permission-scoped (for example `read:workspace`, `read:monitor-test`, `read:vendor`, `read:vendor-document`, `read:vendor-security-review`). Vendor TPRM endpoints additionally require an eligible Drata TPRM tier.
- **Webhooks**: Drata triggers outbound webhooks as workflow actions (*Settings > Workflows*) and does not provide native HMAC signature headers. If you receive Drata workflow webhooks in Hot, configure a custom shared-secret header (such as `X-Webhook-Secret`) in your Drata workflow action and verify it with `::hot::random/secure-compare`.
- **Unwrapped endpoints**: Use `::drata::api/call(method, path, params, opts)` for any additional Drata v2 endpoint (such as frameworks, tasks, policies, devices, assets, custom connections, or write operations).

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE).
