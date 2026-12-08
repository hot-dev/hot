# onfido

[Onfido (Entrust Identity Verification)](https://documentation.identity.entrust.com/) REST API v3.6 bindings for Hot. Covers applicants, client-side SDK tokens, checks and reports (including PDF report downloads), Onfido Studio workflow runs, tasks, and signed evidence PDFs, identity document and live photo downloads as `Bytes`, RFC 5988 `Link` header pagination, constant-time `X-SHA2-Signature` webhook verification with deterministic event deduplication, and PII-redacted `HttpError` handling. Unwrapped endpoints are one `::onfido::api/call` away.

## Install

Add `hot.dev/onfido` to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/onfido": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `onfido.api.token` | yes, unless passed in `opts` | Onfido API token (`api_sandbox.*` / `api_live.*` for EU, `api_sandbox_us.*` / `api_live_us.*` for US, `api_sandbox_ca.*` / `api_live_ca.*` for CA) |
| `onfido.region` | no | Regional host: `"eu"` (`https://api.eu.onfido.com/v3.6`), `"us"` (`https://api.us.onfido.com/v3.6`), or `"ca"` (`https://api.ca.onfido.com/v3.6`). Normally inferred from the token prefix; defaults to `"eu"`. A region that contradicts the token prefix is an `Err`. |
| `onfido.base.url` | no | Optional custom base URL override (e.g. reverse proxy or mock server), without trailing slash |
| `onfido.webhook.token` | for webhooks | Webhook secret token from the Onfido Dashboard, used to verify `X-SHA2-Signature` |

Requests authenticate with `Authorization: Token token={api-token}`.

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (`{api-token, region, base-url}`, or a `::onfido::api/RequestOptions`), so a single workflow run can act across multiple Onfido accounts or regions safely:

```hot
us-tenant {api-token: ::hot::ctx/get("tenant.onfido.api.token")}
applicant ::onfido::applicants/get-applicant("1030303-123123-123123", us-tenant)
page ::onfido::applicants/list-applicants({page: 1, per_page: 25}, us-tenant)
```

- `opts` always overrides context and never writes back to context.
- An `api-token`, `region`, or `base-url` present in `opts` but blank or `null` returns an `Err` rather than falling back to context.
- A per-call `base-url` requires a per-call `api-token` in the same `opts` so context secrets never leak to a custom URL.
- Every resolved credential is masked via `::hot::ctx/mark-secret`.

## Quick start

```hot
::applicants ::onfido::applicants
::workflows ::onfido::workflows
::checks ::onfido::checks

// 1. Create an applicant and start an Onfido Studio workflow run
start-kyc fn (first-name: Str, last-name: Str, email: Str, workflow-id: Str): Map {
  applicant ::applicants/create-applicant({
    first_name: first-name,
    last_name: last-name,
    email: email
  })
  ::workflows/create-workflow-run({
    workflow_id: workflow-id,
    applicant_id: applicant.id
  })
}

// 2. Classic check flow: mint an SDK token, then create and inspect a check
mint-sdk-token fn (applicant-id: Str): Str {
  res ::applicants/create-sdk-token(applicant-id, {referrer: "https://*.example.com/*"})
  res.token
}

run-document-check fn (applicant-id: Str): Map {
  ::checks/create-check({
    applicant_id: applicant-id,
    report_names: ["document", "facial_similarity_photo"]
  })
}
```

### Handling webhooks

Onfido signs each webhook delivery with lowercase hex HMAC-SHA256 of the raw request body in `X-SHA2-Signature`. Onfido does not send a separate delivery timestamp header and retries failed deliveries, so deduplicate handlers using `::onfido::webhooks/dedupe-key`:

```hot
::store ::hot::store
::webhooks ::onfido::webhooks

seen ::store/Map({name: "onfido-events"})

onfido-webhook
meta {webhook: {service: "onfido", path: "/onfido/webhook"}, secret-headers: ["x-sha2-signature"]}
fn (request) {
  event ::webhooks/construct-event(request)
  cond {
    is-err(event) => { ::hot::http/HttpResponse({status: 401, body: "invalid signature"}) }
    => {
      key ::webhooks/dedupe-key(event)
      cond {
        is-some(::store/get(seen, key)) => { ::hot::http/HttpResponse({status: 200, body: {duplicate: true}}) }
        => {
          ::store/put(seen, key, {action: event.action, object_id: event.object-id, status: event.status})
          ::hot::http/HttpResponse({status: 200, body: {received: true}})
        }
      }
    }
  }
}
```

## Functions by area

- **`::onfido`**: `REGIONS`, `DEFAULT_REGION`, `DEFAULT_PER_PAGE`, `CHECK_STATUSES`, `CHECK_RESULTS`, `REPORT_STATUSES`, `REPORT_RESULTS`, `REPORT_SUB_RESULTS`, `WORKFLOW_RUN_STATUSES`, plus top-level aliases `call`, `create-applicant`, `get-applicant`, `list-applicants`, `create-sdk-token`, `create-check`, `get-check`, `download-check`, `get-report`, `create-workflow-run`, `get-workflow-run`, `download-evidence`, `verify-request`, `parse-event`, `dedupe-key`.
- **`::onfido::applicants`**: `create-applicant`, `get-applicant`, `update-applicant`, `list-applicants`, `list-all-applicants`, `delete-applicant`, `create-sdk-token`, `validate-applicant`, `sdk-token-body`.
- **`::onfido::checks`**: `create-check`, `get-check`, `list-checks`, `resume-check`, `download-check` (`Bytes`), `get-report`, `list-reports`, `resume-report`, `cancel-report`, `list-documents`, `get-document`, `download-document` (`Bytes`), `list-live-photos`, `download-live-photo` (`Bytes`), `validate-check`, `is-done`.
- **`::onfido::workflows`**: `create-workflow-run`, `get-workflow-run`, `list-workflow-runs`, `download-evidence` (`Bytes`, via `GET /workflow_runs/{id}/signed_evidence_file`), `download-evidence-folder` (`Bytes`, via `GET /workflow_runs/{id}/evidence_folder`), `list-tasks`, `get-task`, `validate-workflow-run`, `is-done`.
- **`::onfido::webhooks`**: `verify-request`, `verify-signature`, `construct-event`, `parse-event`, `dedupe-key`.
- **`::onfido::api`**: `resolve`, `resolve-from`, `call`, `send`, `send-raw`, `get-bytes`, `list-page`, `collect`, `collect-pages`, `parse-next-link`, `page-from-response`, `extract-items`, `build-request`, `compact`, `query-string`, `seg`, `HttpError`, `error-status`, `retry-after`, `is-retryable`, `redact`, `redact-text`, `is-sensitive-key`, `token-region`, `token-env`, `resolve-region`, `base-url`, `auth-header`, `header`, `parse-int`, `RequestOptions`.

## Notes & limits

- **No silent retries**: Non-2xx responses return `err(HttpError)`. Use `::onfido::api/is-retryable(e)` (`408`, `429`, `500`, `502`, `503`, `504`) and `::onfido::api/retry-after(e)` together with Hot's handler/schedule `retry` policy.
- **PII & secret redaction in errors**: `HttpError` redacts sensitive keys (`dob`, `email`, `phone_number`, `address`, `id_numbers`, `document_number`, `token`, etc.) and masks emails, dates/phone/document numbers, and API tokens in error text while preserving `error.type` and schema field names in `error.fields`.
- **Pagination origin safety**: `parse-next-link` and `list-all-applicants` follow RFC 5988 `Link: rel="next"` headers and reject any link whose origin differs from the configured Onfido host.
- **Workflow Studio vs. classic Checks**: Accounts provisioned natively on Entrust Identity Workflow Studio may disable classic `POST /checks` with `403` (`disabled_endpoint`); use `::onfido::workflows` for Studio workflows.
- **Unwrapped endpoints**: Multipart uploads (`POST /documents`, `POST /live_photos`), motion captures, webhook management CRUD, and watchlist monitors can be accessed via `::onfido::api/call` or `::hot::http/request`.

## License

Apache-2.0 — see [LICENSE](LICENSE).
