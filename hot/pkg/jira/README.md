# jira

Jira Cloud Platform REST API v3 and Jira Service Management (JSM) REST API bindings for Hot, built on [`hot.dev/atlassian-core`](../atlassian-core). Covers enhanced JQL search (`POST /rest/api/3/search/jql` with `nextPageToken` pagination), issue CRUD, workflow transitions, Atlassian Document Format (ADF) comments and description extraction, attachment metadata and binary downloads, projects/statuses/issue types, JSM service desks, customer requests, change-request approvals, and HMAC-SHA256 webhook verification (`X-Hub-Signature`).

## Install

Add `hot.dev/jira` to your project's dependencies in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/jira": "0.1.0"
}
```

Depends on `hot.dev/atlassian-core` (`0.1.0`).

## Authentication & Context Variables

Authentication is handled by `hot.dev/atlassian-core`. Configure **one** credential mode in Context Variables (checked in the order below), plus `jira.webhook.secret` if you verify inbound Jira Cloud webhooks:

| Context Variable(s) | Purpose |
|---|---|
| `atlassian.access.token`, `atlassian.cloud.id` | OAuth 2.0 (3LO) bearer token targeting `https://api.atlassian.com/ex/jira/{cloudId}` |
| `atlassian.oauth.refresh-token`, `atlassian.client.id`, `atlassian.client.secret`, `atlassian.cloud.id` | OAuth 2.0 (3LO) refresh token (cached per run with rotation tracking via `::atlassian::auth/latest-refresh-token`) |
| `atlassian.email`, `atlassian.api.token`, `atlassian.site` | Basic auth against `https://{site}` (e.g. `acme.atlassian.net` or `acme`) |
| `atlassian.base.url` | Optional gateway/proxy base URL override |
| `jira.webhook.secret` | Shared secret used by `::jira::webhooks/verify-request` and `construct-event` to validate `X-Hub-Signature` |

### Per-call credentials (`opts`)

Every API-calling function accepts an optional trailing `opts` Map (`token` + `cloud-id`, `refresh-token` + `client-id` + `client-secret` + `cloud-id`, or `email` + `api-token` + `site`, plus optional `base-url` and `headers`) so multi-tenant apps can serve many Jira Cloud sites from one deployment without touching context:

- Blank or `null` explicit credentials in `opts` return `Err(::atlassian::auth/TokenError)` and never fall back to context.
- Passing `base-url` or `site` in `opts` requires per-call credentials in the same `opts` so context secrets never leak to a custom host.
- All secrets are masked in call records via `::hot::ctx/mark-secret`.

## Quick start

### Search issues, inspect descriptions, and comment

```hot
::issues ::jira::issues
::adf ::atlassian::adf

// Enhanced JQL search (POST /rest/api/3/search/jql)
issues ::issues/search-all(
  "project = ENG AND statusCategory != Done ORDER BY updated DESC",
  {fields: ["summary", "status", "description", "assignee"], maxResults: 50},
  100
)

first-issue first(issues)
summary first-issue.fields.summary
plain-desc ::issues/extract-description(first-issue)

// Add a plain-text or rich ADF comment
::issues/add-comment(first-issue.key, [
  ::adf/heading(3, "Triage update"),
  ::adf/paragraph("Reproduced in staging; fix in review.")
])

// Transition an issue
transitions ::issues/list-transitions(first-issue.key)
done first(filter(transitions.transitions, (t) { eq(t.name, "Done") }))
::issues/transition-issue(first-issue.key, done.id)
```

### Jira Service Management change requests & approvals

```hot
::sd ::jira::service-desk

// List requests awaiting your approval
pending ::sd/list-requests({approvalStatus: "MY_PENDING_APPROVAL", limit: 25})
req first(pending.values)

// Inspect and normalize approvals on a change request
raw-approvals ::sd/list-all-approvals(req.issueKey)
approvals map(raw-approvals, ::sd/parse-approval)
open first(filter(approvals, (a) { and(a.is-pending, a.can-answer) }))

// Approve and leave an internal agent note
::sd/answer-approval(req.issueKey, open.id, "approve")
::sd/add-request-comment(req.issueKey, "Change window and rollback verified.", false)
```

### Verify inbound Jira Cloud webhooks

```hot
::webhooks ::jira::webhooks

jira-webhook
meta {
  webhook: {service: "jira", path: "/jira/webhook"},
  secret-headers: ["x-hub-signature"]
}
fn (request) {
  event ::webhooks/construct-event(request)
  cond {
    is-err(event) => { ::hot::http/HttpResponse({status: 401, body: "invalid signature"}) }
    => {
      key ::webhooks/dedupe-key(event)
      ::hot::http/HttpResponse({status: 200, body: {received: true, event: event.event, key: key}})
    }
  }
}
```

### Escape hatch for unwrapped endpoints

```hot
// Call any Jira Platform, Agile, or JSM endpoint directly
boards ::jira/call("GET", "/rest/agile/1.0/board", {maxResults: 25}, null, {})
```

## Functions by area

- **`::jira`**
  - Constants: `PRODUCT`, `API_PREFIX`, `SERVICEDESK_PREFIX`
  - Escape hatch & profile: `call`, `myself`
  - Re-exports: `HttpError`, `is-retryable`, `compact`, `search-jql`, `search-all`, `get-issue`, `create-issue`, `update-issue`, `delete-issue`, `transition-issue`, `add-comment`, `extract-description`, `list-projects`, `get-project`, `list-requests`, `get-request`, `create-request`, `list-approvals`, `answer-approval`, `verify-request`
- **`::jira::issues`**
  - Enhanced JQL search: `search-jql`, `search-jql-request`, `search-all`, `collect-search-pages`
  - Issue CRUD: `get-issue`, `get-issue-request`, `create-issue`, `create-issue-request`, `update-issue`, `update-issue-request`, `delete-issue`, `delete-issue-request`
  - Transitions: `list-transitions`, `list-transitions-request`, `transition-issue`, `transition-issue-request`
  - Comments: `list-comments`, `list-comments-request`, `list-all-comments`, `add-comment`, `add-comment-request`
  - Attachments: `get-attachment`, `get-attachment-request`, `download-attachment`, `download-attachment-request`
  - Pure ADF extraction: `extract-description`, `extract-comment-text`
- **`::jira::projects`**
  - Projects: `list-projects`, `list-projects-request`, `list-all-projects`, `collect-project-pages`, `get-project`, `get-project-request`
  - Metadata: `list-statuses`, `list-statuses-request`, `list-issue-types`, `list-issue-types-request`
- **`::jira::service-desk`**
  - Desks & types: `list-service-desks`, `list-service-desks-request`, `list-request-types`, `list-request-types-request`
  - Requests: `list-requests`, `list-requests-request`, `list-all-requests`, `get-request`, `get-request-request`, `create-request`, `create-request-request`
  - Approvals: `list-approvals`, `list-approvals-request`, `list-all-approvals`, `get-approval`, `get-approval-request`, `answer-approval`, `answer-approval-request`, `parse-approval`, `APPROVAL_DECISIONS`
  - Comments: `list-request-comments`, `list-request-comments-request`, `add-request-comment`, `add-request-comment-request`
  - Pagination: `collect-pages`
- **`::jira::webhooks`**
  - Verification: `verify-request`, `verify-signature`, `verification-failure`, `is-within-window`, `SIGNATURE_HEADER`, `DEFAULT_TOLERANCE_SECONDS`
  - Events: `parse-event`, `dedupe-key`, `construct-event`

## Notes & limits

- **Enhanced JQL search field selection**: Jira Cloud's `POST /rest/api/3/search/jql` returns only issue `id` values unless `fields` is explicitly requested (e.g. `fields: ["summary", "status", "assignee"]` or `["*navigable"]`) and rejects empty/unbounded JQL queries.
- **Atlassian Document Format (ADF)**: Jira Platform v3 requires ADF JSON for issue descriptions and comments. Plain strings passed to `create-issue`, `update-issue`, `transition-issue`, or `add-comment` are converted automatically via `::atlassian::adf/from-text`; JSM request comments (`::jira::service-desk/add-request-comment`) use plain strings and require a `public` boolean.
- **No silent retries**: Non-2xx responses return `Err(::atlassian::api/HttpError)` with parsed `error-messages`, `field-errors`, and `retry-after`. Check `::jira/is-retryable(result)` (true for HTTP 408, 429, 500, 502, 503, 504 and transport failures) and use Hot run-level `retry` policies for backoff.
- **Webhook replay protection**: Jira Cloud's `X-Hub-Signature` covers the raw JSON body (no separate timestamp header). Pass `tolerance-seconds` to `::jira::webhooks/construct-event` to check the signed body's `timestamp` against a replay window, and persist `::jira::webhooks/dedupe-key(event)` to ignore redeliveries.

## License

Apache-2.0 - see [LICENSE](LICENSE).
