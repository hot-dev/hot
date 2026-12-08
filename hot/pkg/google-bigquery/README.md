# google-bigquery

Google BigQuery REST API v2 bindings for Hot, built on [`google-core`](../google-core): parameterized GoogleSQL queries, dry-run cost estimation, job polling (`jobComplete: false`) and `pageToken` pagination with typed row decoding (`INT64`, `FLOAT64`, `NUMERIC`/`BIGNUMERIC` preserved as `Dec`, `BOOL`, `TIMESTAMP`, `JSON`, nested `RECORD`/`STRUCT`, and `REPEATED` arrays), datasets, tables, direct table reads, and job management.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/google-bigquery": "0.1.0"
}
```

## Auth and Context Variables

Credentials, token caching, scopes, and Google-shaped errors come from `hot.dev/google-core`. Configure credentials once in Context Variables or pass them per call in `opts`:

| Context Variable | Required | Description |
|---|---|---|
| `google.bigquery.project-id` | No | Default Google Cloud project ID when `project-id` is not passed directly or in `opts.project-id` |
| `google.access.token` | No | Ready OAuth 2.0 access token |
| `google.oauth.refresh-token` + `google.oauth.client-id` + `google.oauth.client-secret` | No | User OAuth offline refresh token trio |
| `google.service.account` (+ `google.impersonate`) | No | Service-account JSON key (or `authorized_user` ADC JSON), optionally with domain-wide delegation |
| `google.scopes` | No | Scope override for service-account token minting |
| `google.bigquery.api-root` | No | Optional API host override for a proxy or emulator (default `https://bigquery.googleapis.com`) |

### Scopes

| Constant | Scope URL | Default for |
|---|---|---|
| `SCOPE_READONLY` | `https://www.googleapis.com/auth/bigquery.readonly` | Datasets, tables, table data, `dry-run`, `get-query-results`, `list-jobs`, `get-job` |
| `SCOPE_FULL` | `https://www.googleapis.com/auth/bigquery` | `query`, `query-all`, `cancel-job` |
| `SCOPE_INSERTDATA` | `https://www.googleapis.com/auth/bigquery.insertdata` | Optional streaming inserts via `call` |

### Per-call credentials and custom base URLs

Every API function accepts an optional trailing `opts: Map` whose `google-core` credential keys (`token`, `refresh-token` + `client-id` + `client-secret`, `service-account` + `subject`, `api-key`, `scopes`, `retry`) override context for that single call. Credentials are masked in call records (`::hot::ctx/mark-secret`) and a blank or null credential key in `opts` returns an `Err` rather than falling back to context. Passing a per-call `base-url` (or `api-root`) requires explicit per-call credentials in `opts` so context secrets never leak to a custom endpoint.

```hot
::bq ::google::bigquery

result ::bq/query-all("tenant-project", "SELECT 1 AS ok", {
  token: "ya29.tenant-access-token"
})
```

## Quick start

```hot
::bq ::google::bigquery
::rows ::google::bigquery::rows

// 1. Estimate scanned bytes before running an expensive query
estimate ::bq/dry-run("my-gcp-project", """
    SELECT customer_id, SUM(amount) AS total
    FROM analytics.orders
    WHERE status = @status AND created_date >= @since
    GROUP BY customer_id
    """, {
  queryParameters: [
    ::rows/query-parameter("status", "STRING", "paid"),
    ::rows/query-parameter("since", "DATE", "2026-01-01")
  ],
  location: "US"
})
estimate.total-bytes-processed

// 2. Run the query, poll if needed, follow pageToken, and decode typed rows
result ::bq/query-all("my-gcp-project", """
    SELECT customer_id, SUM(amount) AS total
    FROM analytics.orders
    WHERE status = @status AND created_date >= @since
    GROUP BY customer_id
    ORDER BY total DESC
    """, {
  queryParameters: [
    ::rows/query-parameter("status", "STRING", "paid"),
    ::rows/query-parameter("since", "DATE", "2026-01-01")
  ],
  location: "US",
  maximumBytesBilled: 100000000,
  limit: 500
})
result.rows

// 3. Browse datasets, tables, and schema metadata
datasets ::bq/list-all-datasets("my-gcp-project")
table ::bq/get-table("my-gcp-project", "analytics", "orders")
table.schema.fields

// 4. Escape hatch for any other BigQuery REST API v2 endpoint
routines ::bq/call("GET", "/projects/my-gcp-project/datasets/analytics/routines", "", {params: {maxResults: 20}})
routines.routines
```

## Functions by area

- **`::google::bigquery`** (top-level utilities, escape hatch, and shortcuts):
  - Constants: `API_ROOT`, `BASE_URL`, `SCOPE_READONLY`, `SCOPE_FULL`, `SCOPE_INSERTDATA`
  - Resolution & building: `api-root`, `resolve-base-url`, `resolve-base-url-from`, `resolve-project`, `resolve-project-from`, `encode-id`, `project-path`, `url`, `compact`, `query-params`, `creds`, `parse-int64`, `redact-error`
  - Low-level transport: `json`, `request`, `call`
  - Error & retry helpers (from `google-core`): `HttpError`, `is-retryable`, `has-reason`, `retry-after-seconds`
  - Re-exported shortcuts: `list-datasets`, `list-all-datasets`, `get-dataset`, `list-tables`, `list-all-tables`, `get-table`, `list-table-data`, `query`, `query-all`, `dry-run`, `get-query-results`, `list-jobs`, `list-all-jobs`, `get-job`, `cancel-job`, `decode-value`, `decode-row`, `decode-rows`, `query-parameter`, `positional-parameter`

- **`::google::bigquery::jobs`**:
  - Queries: `query`, `query-all`, `dry-run`, `get-query-results`
  - Jobs: `list-jobs`, `list-all-jobs`, `get-job`, `cancel-job`
  - Pure builders & collectors: `build-query-body`, `query-results-params`, `list-jobs-params`, `collect-query-pages`

- **`::google::bigquery::datasets`**:
  - Datasets: `list-datasets`, `list-all-datasets`, `get-dataset`
  - Tables & rows: `list-tables`, `list-all-tables`, `get-table`, `list-table-data`
  - Pure path & query builders: `dataset-path`, `table-path`, `list-datasets-params`, `table-data-params`

- **`::google::bigquery::rows`** (pure):
  - Row decoding: `decode-value`, `decode-row`, `decode-rows`
  - Parameterized SQL builders: `query-parameter`, `positional-parameter`, `encode-parameter-type`, `encode-parameter-value`

## Notes and limits

- **GoogleSQL by default**: `build-query-body` sets `useLegacySql: false` unless explicitly overridden, and automatically infers `parameterMode` (`"NAMED"` or `"POSITIONAL"`) when `queryParameters` are supplied.
- **Typed row decoding**: `INT64` decodes to full 64-bit `Int`; `NUMERIC`, `BIGNUMERIC`, and `FLOAT64` decode to arbitrary-precision `Dec` (IEEE `"NaN"` / `"Infinity"` / `"-Infinity"` stay as `Str`); `BOOL` decodes to `Bool`; `TIMESTAMP` converts BigQuery's default epoch-seconds notation into RFC 3339 UTC strings (ISO-8601 strings pass through); `JSON` parses with `from-json`; `RECORD`/`STRUCT` becomes nested Maps; `REPEATED` becomes `Vec`.
- **Cost controls**: Use `dry-run` to inspect `total-bytes-processed` before executing, and pass `maximumBytesBilled` on `query` / `query-all` to reject queries that would scan more than your budget.
- **Long-running queries**: `jobs.query` and `jobs.getQueryResults` use server-side long polling (`timeoutMs`). `query-all` polls up to `max-polls` (default `30`) without client-side sleep; if a query is still running, resume later with `get-query-results(project-id, job-id, {location: ...})`.
- **Retries and errors**: Non-2xx responses return `err(HttpError)` with `retry-after` parsed and credentials redacted from error text. This package never sleeps and retries on 429/5xx; check `::google::bigquery/is-retryable(result)` and let a Hot handler or schedule `retry` policy reschedule.
- **Response size**: BigQuery caps each `jobs.query` / `jobs.getQueryResults` page (~10 MB) and Hot caps each HTTP response (`http.max-response-bytes`, 16 MiB default). Use `maxResults` and `limit` for large result sets.

## License

Apache-2.0 - see [LICENSE](LICENSE)
