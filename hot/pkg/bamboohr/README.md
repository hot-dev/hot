# bamboohr

[BambooHR](https://www.bamboohr.com) REST API v1 bindings for Hot. Covers the employee directory, employee lookups and updates, incremental change tracking (`GET /employees/changed`), historical tabular data (`jobInfo`, `employmentStatus`, `compensation`, and custom tables), saved and ad-hoc custom JSON reports, permissioned webhook management, `X-BambooHR-Signature` HMAC-SHA256 verification with replay-window protection, PII-redacted `HttpError` handling, and a raw `::bamboohr::api/call` escape hatch.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/bamboohr": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `bamboohr.api.key` | yes, unless passed in `opts` | A BambooHR API key (from your BambooHR user menu -> **API Keys**) |
| `bamboohr.subdomain` | yes, unless `bamboohr.base.url` or `opts` sets it | Your company subdomain, e.g. `"acme"` for `acme.bamboohr.com` |
| `bamboohr.base.url` | no | Custom gateway or proxy base URL override (default `https://api.bamboohr.com/api/gateway.php/{subdomain}/v1`) |
| `bamboohr.webhook.secret` | for webhooks | The webhook `privateKey` returned once when creating a webhook |

Requests authenticate via HTTP Basic auth (`base64("{api-key}:x")`) with `Accept: application/json` and exact `Content-Type: application/json` on JSON payloads.

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (`api-key`, `subdomain`, `base-url`) or a `::bamboohr::api/RequestOptions`, so one run can act across multiple BambooHR tenants:

```hot
tenant {api-key: ::hot::ctx/get("tenant-b.bamboohr.api.key"), subdomain: "beta"}
dir ::bamboohr::employees/directory(tenant)
emp ::bamboohr::employees/get-employee("123", ::bamboohr/FIELDS_BASIC, tenant)
```

- `opts` values override context variables and are never written to ctx.
- Explicit blank or `null` credentials in `opts` return `Err` and never silently fall back to context.
- Passing `base-url` in `opts` requires passing `api-key` in `opts` too so context secrets can never be sent to a custom URL.
- All credentials are masked in call records via `::hot::ctx/mark-secret`.

## Quick start

```hot
::bhr ::bamboohr
::employees ::bamboohr::employees
::reports ::bamboohr::reports

// 1. Read the company directory and fetch detailed employment fields
dir ::bhr/directory()
first-emp first(dir.employees)
profile ::bhr/get-employee(first-emp.id, ::bhr/FIELDS_EMPLOYMENT)

// 2. Pull historical job info rows
jobs ::employees/table-rows(::bhr/get-table(first-emp.id, ::bhr/TABLE_JOB_INFO), ::bhr/TABLE_JOB_INFO)

// 3. Poll incremental changes since a watermark
delta ::employees/parse-changed-employees(::bhr/changed-employees("2026-06-01T00:00:00Z"))

// 4. Run an ad-hoc custom JSON report
roster ::reports/report-records(::bhr/run-custom-report(
  ["firstName", "lastName", "workEmail", "department", "jobTitle"],
  {title: "Active Engineering", onlyCurrent: true}
))
```

## Webhooks

BambooHR signs each delivery with HMAC-SHA256 of `raw_body + X-BambooHR-Timestamp` keyed by the webhook's `privateKey`, sent as lowercase hex in `X-BambooHR-Signature`. `verify-request` and `construct-event` hash `::hot::http/raw-body(request)` in constant time, fail closed on an empty secret, and reject deliveries outside the replay window (default 300 seconds). Deduplicate retried deliveries with `dedupe-key`:

```hot
::store ::hot::store
::webhooks ::bamboohr::webhooks

seen ::store/Map({name: "bamboohr-webhook-events"})

bamboohr-webhook
meta {webhook: {service: "bamboohr", path: "/bamboohr/webhook"}, secret-headers: ["x-bamboohr-signature"]}
fn (request) {
  event ::webhooks/construct-event(request)
  cond {
    is-err(event) => { ::hot::http/HttpResponse({status: 401, body: "invalid signature"}) }
    => {
      key ::webhooks/dedupe-key(event)
      cond {
        is-some(::store/get(seen, key)) => { ::hot::http/HttpResponse({status: 200, body: {duplicate: true}}) }
        => {
          ::store/put(seen, key, {employee-ids: event.employee-ids, changed-fields: event.changed-fields})
          ::hot::http/HttpResponse({status: 200, body: {received: true}})
        }
      }
    }
  }
}
```

## Functions by area

- **`::bamboohr`**: Field presets (`FIELDS_BASIC`, `FIELDS_EMPLOYMENT`, `FIELDS_CONTACT`, `FIELDS_COMPENSATION`), standard table constants (`TABLE_JOB_INFO`, `TABLE_EMPLOYMENT_STATUS`, `TABLE_COMPENSATION`, `TABLE_DEPENDENTS`, `TABLE_EMERGENCY_CONTACTS`, `TABLE_EDUCATION`, `TABLES`), and top-level re-exports.
- **`::bamboohr::employees`**: `directory`, `get-employee`, `changed-employees`, `get-table`, `changed-table`, `create-employee`, `update-employee`, pure `*-request` builders, plus `extract-employee-id`, `parse-changed-employees`, and `table-rows`.
- **`::bamboohr::reports`**: `get-report`, `run-custom-report`, `get-report-request`, `custom-report-request`, and `report-records`.
- **`::bamboohr::webhooks`**: `verify-request`, `verify-signature`, `verification-failure`, `parse-timestamp`, `signed-payload`, `construct-event`, `parse-event`, `dedupe-key`, `list-webhooks`, `get-webhook`, `create-webhook`, `update-webhook`, `delete-webhook`, and pure `*-request` builders.
- **`::bamboohr::api`**: `resolve`, `resolve-from`, `auth-header`, `default-base-url`, `normalize-base-url`, `compact`, `query-string`, `seg`, `header`, `build-request`, `send-raw`, `send`, `call`, `HttpError`, `error-status`, `retry-after`, `is-retryable`, `redact`, `redact-text`, `is-sensitive-key`, `next-page`, and `collect-pages`.

## Notes & limits

- **Errors & PII redaction**: BambooHR often returns an empty response body on errors and places the explanation in `X-BambooHR-Error-Message`. `HttpError` extracts that header, parses `Retry-After`, and redacts HR PII (SSNs, DOBs, emails, phone numbers, salaries/pay rates, and auth secrets) from error messages, headers, and bodies so `HttpError` values are safe to log. Never log raw employee or compensation records directly.
- **No silent retries**: The package never retries or sleeps. Check `::bamboohr::api/is-retryable(e)` (HTTP 408, 429, 500, 502, 503, 504) and `::bamboohr::api/retry-after(e)`, and rely on handler or schedule retry policies.
- **Employee creation & updates**: `POST /employees` returns HTTP 201 with an empty body and the new employee URL in `Location`; `create-employee` parses and returns `{id, location, status}`. Employee updates use `POST /employees/{id}` (not `PATCH` or `PUT`).
- **Field limits & permissions**: BambooHR limits `GET /employees/{id}` and `POST /reports/custom` to 400 fields per call. Fields the API user lacks permission to view are silently omitted by BambooHR.
- **Pagination**: Legacy v1 `/employees/directory`, `/employees/changed`, `/employees/{id}/tables/{table}`, and `/reports/{id}` / `/reports/custom` return unpaginated payloads. For newer paginated BambooHR endpoints (such as `/datasets/{name}`), combine `::bamboohr::api/call` with `::bamboohr::api/collect-pages`.
- **Webhook private keys**: `create-webhook` returns BambooHR's one-time `privateKey` (masked via `::hot::ctx/mark-secret`). Store it immediately as `bamboohr.webhook.secret`; BambooHR never exposes it again.

## License

Apache-2.0 — see [LICENSE](LICENSE).
