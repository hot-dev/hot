# freshservice

[Freshservice](https://www.freshservice.com) REST API v2 bindings for Hot. Covers ITIL Change Management (changes CRUD, CAB approvals with normalized `parse-approval` parsing, tasks, and notes), tickets & service requests (list with RFC 5988 `Link` pagination, CRUD, conversations, ticket approvals), CMDB assets, ITIL problems & releases, agents, and requesters. Authenticates via HTTP Basic using your Freshservice API key (`base64("{api-key}:X")`), supports per-call credentials for multi-tenant runs, and returns PII-redacted `HttpError` values with parsed `Retry-After` and rate-limit headers. Anything not wrapped is one `::freshservice::api/call` away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/freshservice": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `freshservice.api.key` | yes, unless passed in `opts` | Your Freshservice API key (Profile Settings -> API Key). Sent as `Authorization: Basic base64("{api-key}:X")` |
| `freshservice.domain` | yes, unless `freshservice.base.url` or `opts` sets it | Freshservice subdomain handle (`acme`, `acme.freshservice.com`, or `https://acme.freshservice.com`), normalized to `https://{handle}.freshservice.com/api/v2`. Non-Freshservice hosts are rejected |
| `freshservice.base.url` | no | Explicit `http(s)` base URL override (e.g. for custom domains, regional hosts, or local test servers). Wins over `freshservice.domain` when set; `/api/v2` is appended automatically if omitted |

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (`::freshservice::api/RequestOptions` works too) so one run can serve multiple Freshservice accounts and parallel flows never share credentials. Nothing from `opts` is written to context, and every credential is masked in call records with `::hot::ctx/mark-secret`.

| Key | Effect |
|---|---|
| `api-key` | Freshservice API key for this call |
| `domain` | Another account's Freshservice subdomain. Requires `api-key` in the same `opts`; context credentials are never sent to a per-call host |
| `base-url` | Explicit base URL for this call. Wins over `domain` and requires `api-key` in the same `opts` |

An `api-key`, `domain`, or `base-url` key that is present in `opts` with a blank or `null` value returns an `Err` naming the key — it never falls back to context.

```hot
::changes ::freshservice::changes

tenant {domain: "tenant-b", api-key: "tenant-b-api-key"}
change ::changes/get-change(42, tenant)
page ::changes/list-changes({per_page: 50}, tenant)
```

## Quick start

```hot
::fs ::freshservice
::changes ::freshservice::changes
::tickets ::freshservice::tickets

// Create a Standard change request and request CAB approval
change ::changes/create-change({
  subject: "Upgrade production PostgreSQL to 16.5",
  description: "<p>Apply minor security release during maintenance window.</p>",
  status: ::fs/CHANGE_STATUS_AWAITING_APPROVAL,
  priority: ::fs/PRIORITY_MEDIUM,
  impact: ::fs/IMPACT_MEDIUM,
  risk: ::fs/RISK_LOW,
  change_type: ::fs/CHANGE_TYPE_STANDARD,
  planned_start_date: "2026-06-10T18:00:00Z",
  planned_end_date: "2026-06-10T20:00:00Z",
  planning_fields: {
    change_reason: "Quarterly PostgreSQL security patch.",
    backout_plan: "Restore pre-upgrade snapshot."
  }
})

approval ::changes/request-approval(change.id, {
  approver_id: 45000123456,
  approval_type: ::fs/APPROVAL_TYPE_EVERYONE,
  email_content: "<p>Please review and approve CHG-42.</p>"
})

// Normalize approval status for change_request_record audit trails
parsed ::changes/parse-approval(approval)
parsed.is-approved

// Open an incident ticket and list CMDB assets
ticket ::tickets/create-ticket({
  email: "ada@acme.com",
  subject: "VPN gateway timeout",
  description: "<p>Remote users report timeouts on eu-west VPN.</p>",
  status: ::fs/TICKET_STATUS_OPEN,
  priority: ::fs/PRIORITY_HIGH,
  impact: ::fs/IMPACT_MEDIUM,
  urgency: ::fs/URGENCY_HIGH
})
assets ::tickets/list-assets({include: "type_fields", per_page: 50})
```

## Functions by area

**Top-level (`::freshservice`)**
- Change status constants: `CHANGE_STATUS_OPEN` (`1`), `CHANGE_STATUS_PLANNING` (`2`), `CHANGE_STATUS_AWAITING_APPROVAL` (`3`), `CHANGE_STATUS_PENDING_RELEASE` (`4`), `CHANGE_STATUS_PENDING_REVIEW` (`5`), `CHANGE_STATUS_CLOSED` (`6`), `CHANGE_STATUSES`
- Priority, impact, risk & change type constants: `PRIORITY_LOW`..`PRIORITY_URGENT` (`PRIORITIES`), `IMPACT_LOW`..`IMPACT_HIGH` (`IMPACTS`), `RISK_LOW`..`RISK_VERY_HIGH` (`RISKS`), `CHANGE_TYPE_MINOR`..`CHANGE_TYPE_EMERGENCY` (`CHANGE_TYPES`)
- Approval constants: `APPROVAL_REQUESTED` (`0`), `APPROVAL_APPROVED` (`1`), `APPROVAL_REJECTED` (`2`), `APPROVAL_CANCELLED` (`3`), `APPROVAL_NOT_REQUESTED` (`4`), `APPROVAL_STATUSES`; `APPROVAL_TYPE_EVERYONE` (`1`), `APPROVAL_TYPE_ANYONE` (`2`), `APPROVAL_TYPE_MAJORITY` (`3`), `APPROVAL_TYPE_FIRST_RESPONDER` (`4`), `APPROVAL_TYPES`
- Ticket status & urgency constants: `TICKET_STATUS_OPEN` (`2`), `TICKET_STATUS_PENDING` (`3`), `TICKET_STATUS_RESOLVED` (`4`), `TICKET_STATUS_CLOSED` (`5`), `TICKET_STATUSES`; `URGENCY_LOW`..`URGENCY_HIGH` (`URGENCIES`)
- Re-exports: `call`, `list-changes`, `list-all-changes`, `get-change`, `create-change`, `update-change`, `delete-change`, `list-approvals`, `list-all-approvals`, `request-approval`, `get-approval`, `list-tasks`, `list-notes`, `parse-approval`, `list-tickets`, `list-all-tickets`, `get-ticket`, `create-ticket`, `update-ticket`, `list-conversations`, `list-all-conversations`, `list-ticket-approvals`, `list-assets`, `list-all-assets`, `list-problems`, `list-releases`, `list-agents`, `list-requesters`

**Changes, CAB approvals, tasks & notes (`::freshservice::changes`)**
- Change CRUD & listing: `list-changes`, `list-all-changes`, `get-change`, `create-change`, `update-change`, `delete-change`
- Approvals & normalization: `list-approvals`, `list-all-approvals`, `request-approval`, `get-approval`, `parse-approval`, `Approval`, `approval-status-name`, `approval-type-name`
- Tasks & notes: `list-tasks`, `list-notes`
- Pure request builders: `list-changes-request`, `get-change-request`, `create-change-request`, `update-change-request`, `delete-change-request`, `list-approvals-request`, `request-approval-request`, `get-approval-request`, `list-tasks-request`, `list-notes-request`

**Tickets, service requests, assets & directory (`::freshservice::tickets`)**
- Tickets & service requests: `list-tickets`, `list-all-tickets`, `get-ticket`, `create-ticket`, `update-ticket`, `list-conversations`, `list-all-conversations`, `list-ticket-approvals`
- ITIL & directory resources: `list-assets`, `list-all-assets`, `list-problems`, `list-releases`, `list-agents`, `list-requesters`
- Pure request builders: `list-tickets-request`, `get-ticket-request`, `create-ticket-request`, `update-ticket-request`, `list-conversations-request`, `list-ticket-approvals-request`, `list-assets-request`, `list-problems-request`, `list-releases-request`, `list-agents-request`, `list-requesters-request`

**Transport & escape hatch (`::freshservice::api`)**
- Auth & config: `resolve`, `resolve-from`, `normalize-domain`, `domain-base-url`, `normalize-base-url`, `auth-header`, `split-opts`, `RequestOptions`
- Requests & envelopes: `call`, `send`, `build-request`, `build-url`, `compact`, `query-string`, `seg`, `require-id`, `validate-list-params`, `unwrap-resource`, `extract-items`, `response-body`
- Pagination: `Page`, `list-page`, `collect`, `collect-links`, `parse-next-link`, `extract-page`, `page-from-response`
- Errors & rate limits: `HttpError`, `error-status`, `retry-after`, `is-retryable`, `rate-limit-total`, `rate-limit-remaining`, `rate-limit-used`, `rate-limit-info`, `error-entries`, `error-message`, `redact`, `redact-text`, `is-sensitive-key`

## Pagination

List endpoints (`list-changes`, `list-approvals`, `list-tasks`, `list-notes`, `list-tickets`, `list-conversations`, `list-ticket-approvals`, `list-assets`, `list-problems`, `list-releases`, `list-agents`, `list-requesters`) accept `page` and `per_page` (default `30`, max `100`), unwrap Freshservice's plural JSON envelope (`{"changes": [...]}`, `{"tickets": [...]}`, ...), and return a `Page`:

```hot
page {
  items: [{id: 101, subject: "Rotate DB cert"}],
  next-link: "https://acme.freshservice.com/api/v2/changes?page=2&per_page=100",
  next-page: 2,
  rate-limit: {total: 400, remaining: 399, used: 1, retry-after: null}
}
```

`list-all-*` helpers follow Freshservice's RFC 5988 `Link: <...>; rel="next"` header via `collect-links`, verifying every pagination link stays on your configured Freshservice origin.

## Errors, rate limits, and PII redaction

- **No silent retries**: nothing in this package sleeps or retries. Non-2xx responses return `err(HttpError)` carrying `status`, `description`, `code`, `errors` (`[{field, message, code}]`), `retry-after`, `rate-limit-total`, `rate-limit-remaining`, and `rate-limit-used`.
- Both Freshservice rate-limit header formats (`X-Ratelimit-Total` / `X-Ratelimit-Remaining` / `X-Ratelimit-Used-Currentrequest` and `X-RateLimit-Account-Total` / `X-RateLimit-Account-Used`) are parsed automatically.
- Check `::freshservice::api/is-retryable(e)` (true for HTTP `408`, `429`, `500`, `502`, `503`, `504`) and `::freshservice::api/retry-after(e)` so a handler or schedule `retry` policy can back off.
- **PII & secret redaction**: `HttpError` redacts sensitive keys (`email`, `primary_email`, `phone`, `work_phone_number`, `mobile_phone_number`, `api_key`, `authorization`, `cc_emails`, ...) and masks emails, `Basic`/`Bearer` tokens, phone numbers, SSNs, and long numeric runs in error bodies and messages so errors are safe to log.

## Notes & limits

- **Resource envelopes**: single-resource helpers (`get-change`, `create-change`, `update-change`, `request-approval`, `get-approval`, `get-ticket`, `create-ticket`, `update-ticket`) automatically unwrap Freshservice's singular `{"change": ...}` / `{"approval": ...}` / `{"ticket": ...}` envelope. Low-level `::freshservice::api/call` and `send` return the raw decoded response body.
- **Multi-workspace accounts**: Freshservice defaults list queries (`GET /changes`, `GET /tickets`, `GET /assets`, `GET /problems`, `GET /releases`) to the primary workspace unless you pass `workspace_id`.
- **30-day default ticket window**: `GET /api/v2/tickets` without `updated_since` only returns tickets updated in the last 30 days. Pass `updated_since` (ISO 8601) for full historical sweeps.
- **Change planning fields**: ITIL planning fields (`change_reason`, `change_impact`, `change_plan`, `backout_plan`) must be nested under `planning_fields` on `create-change` / `update-change`.
- **Null compaction**: request bodies recursively drop `null` fields (`compact`) so optional fields are omitted rather than sent as JSON `null`.
- **204 No Content**: `delete-change` and other empty 2xx responses return `null`.
- **Webhooks**: Freshservice Workflow Automator webhooks (`Admin -> Workflow Automator -> Trigger Webhook`) do not natively generate an HMAC signature or timestamp header. Configure a custom shared-secret header or HTTP Basic authentication in your Workflow Automator webhook action and verify it in constant time.

## License

Apache-2.0 - see [LICENSE](LICENSE)
