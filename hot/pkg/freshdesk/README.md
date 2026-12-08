# freshdesk

[Freshdesk](https://www.freshdesk.com) REST API v2 bindings for Hot. Covers tickets (list with RFC 5988 `Link` pagination, Freshdesk query search, CRUD), conversations (list, public replies, internal/public notes), ticket fields, contacts, companies, and agents. Authenticates via HTTP Basic using your Freshdesk API key (`base64("{api-key}:X")`), supports per-call credentials for multi-tenant runs, and returns PII-redacted `HttpError` values with parsed `Retry-After` and `X-Ratelimit-*` headers. Anything not wrapped is one `::freshdesk::api/call` away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/freshdesk": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `freshdesk.api.key` | yes, unless passed in `opts` | Your Freshdesk API key (Profile Settings → API Key). Sent as `Authorization: Basic base64("{api-key}:X")` |
| `freshdesk.domain` | yes, unless `freshdesk.base.url` or `opts` sets it | Freshdesk subdomain handle (`acme`, `acme.freshdesk.com`, or `https://acme.freshdesk.com`), normalized to `https://{handle}.freshdesk.com/api/v2`. Non-Freshdesk hosts are rejected |
| `freshdesk.base.url` | no | Explicit `http(s)` base URL override (e.g. for custom support domains or local test servers). Wins over `freshdesk.domain` when set; `/api/v2` is appended automatically if omitted |

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (`::freshdesk::api/RequestOptions` works too) so one run can serve multiple Freshdesk accounts and parallel flows never share credentials. Nothing from `opts` is written to context, and every credential is masked in call records with `::hot::ctx/mark-secret`.

| Key | Effect |
|---|---|
| `api-key` | Freshdesk API key for this call |
| `domain` | Another account's Freshdesk subdomain. Requires `api-key` in the same `opts`; context credentials are never sent to a per-call host |
| `base-url` | Explicit base URL for this call. Wins over `domain` and requires `api-key` in the same `opts` |

An `api-key`, `domain`, or `base-url` key that is present in `opts` with a blank or `null` value returns an `Err` naming the key — it never falls back to context.

```hot
::tickets ::freshdesk::tickets

tenant {domain: "tenant-b", api-key: "tenant-b-api-key"}
ticket ::tickets/get-ticket(42, {include: ["requester", "stats"]}, tenant)
page ::tickets/list-tickets({per_page: 50}, tenant)
```

## Quick start

```hot
::fd ::freshdesk
::tickets ::freshdesk::tickets
::contacts ::freshdesk::contacts

// Create or look up a contact
contact ::contacts/create-contact({
  name: "Ada Lovelace",
  email: "ada@example.com",
  job_title: "CTO"
})

// Open an urgent ticket
ticket ::tickets/create-ticket({
  requester_id: contact.id,
  subject: "Login page down",
  description: "<p>Customers report 500s on /login.</p>",
  status: ::fd/STATUS_OPEN,
  priority: ::fd/PRIORITY_URGENT,
  tags: ["login", "outage"]
})

// Add an internal agent note (private: true by default) and send a public reply
::tickets/add-note(ticket.id, "Rolled back release 2026.12; monitoring error rates.")
::tickets/reply-ticket(ticket.id, "<p>We have resolved the login outage.</p>")

// Update ticket status and search open urgent tickets
::tickets/update-ticket(ticket.id, {status: ::fd/STATUS_RESOLVED})
urgent ::tickets/search-tickets("status:2 AND priority:4")
```

## Functions by area

**Top-level (`::freshdesk`)**
- Ticket status constants: `STATUS_OPEN` (`2`), `STATUS_PENDING` (`3`), `STATUS_RESOLVED` (`4`), `STATUS_CLOSED` (`5`), `STATUSES`
- Ticket priority constants: `PRIORITY_LOW` (`1`), `PRIORITY_MEDIUM` (`2`), `PRIORITY_HIGH` (`3`), `PRIORITY_URGENT` (`4`), `PRIORITIES`
- Ticket source constants: `SOURCE_EMAIL` (`1`), `SOURCE_PORTAL` (`2`), `SOURCE_PHONE` (`3`), `SOURCE_CHAT` (`7`), `SOURCE_FEEDBACK_WIDGET` (`9`), `SOURCE_OUTBOUND_EMAIL` (`10`), `SOURCES`
- Re-exports: `call`, `list-tickets`, `list-all-tickets`, `search-tickets`, `get-ticket`, `create-ticket`, `update-ticket`, `delete-ticket`, `list-conversations`, `reply-ticket`, `add-note`, `list-ticket-fields`, `list-contacts`, `get-contact`, `create-contact`, `update-contact`, `list-companies`, `get-company`, `list-agents`

**Tickets, conversations & fields (`::freshdesk::tickets`)**
- List & search: `list-tickets`, `list-all-tickets`, `search-tickets`, `format-search-query`
- Ticket CRUD: `get-ticket`, `create-ticket`, `update-ticket`, `delete-ticket`
- Conversations: `list-conversations`, `list-all-conversations`, `reply-ticket`, `add-note`
- Schema: `list-ticket-fields`
- Pure request builders: `list-tickets-request`, `search-tickets-request`, `get-ticket-request`, `create-ticket-request`, `update-ticket-request`, `delete-ticket-request`, `list-conversations-request`, `reply-ticket-request`, `add-note-request`, `list-ticket-fields-request`

**Contacts, companies & agents (`::freshdesk::contacts`)**
- Contacts: `list-contacts`, `list-all-contacts`, `get-contact`, `create-contact`, `update-contact`
- Companies: `list-companies`, `list-all-companies`, `get-company`
- Agents: `list-agents`, `list-all-agents`
- Pure request builders: `list-contacts-request`, `get-contact-request`, `create-contact-request`, `update-contact-request`, `list-companies-request`, `get-company-request`, `list-agents-request`

**Transport & escape hatch (`::freshdesk::api`)**
- Auth & config: `resolve`, `resolve-from`, `normalize-domain`, `domain-base-url`, `normalize-base-url`, `auth-header`, `split-opts`, `RequestOptions`
- Requests: `call`, `send`, `build-request`, `build-url`, `compact`, `query-string`, `seg`, `require-id`, `validate-list-params`
- Pagination: `Page`, `list-page`, `collect`, `collect-links`, `parse-next-link`, `extract-page`, `page-from-response`
- Errors & rate limits: `HttpError`, `error-status`, `retry-after`, `is-retryable`, `rate-limit-total`, `rate-limit-remaining`, `rate-limit-used`, `rate-limit-info`, `error-entries`, `error-message`, `redact`, `redact-text`, `is-sensitive-key`

## Pagination & search

List endpoints (`list-tickets`, `list-conversations`, `list-contacts`, `list-companies`, `list-agents`) accept `page` and `per_page` (default `30`, max `100`) and return a `Page`:

```hot
page {
  items: [{id: 42, subject: "Billing question"}],
  next-link: "https://acme.freshdesk.com/api/v2/tickets?page=2&per_page=100",
  next-page: 2,
  rate-limit: {total: 400, remaining: 399, used: 1, retry-after: null}
}
```

`list-all-*` helpers follow Freshdesk's RFC 5988 `Link: <...>; rel="next"` header via `collect-links`, verifying every pagination link stays on your configured Freshdesk origin.

`search-tickets` wraps queries in Freshdesk's required double quotes automatically (`"status:2 AND priority:4"`), enforces the 512-character query cap, and returns `{results, total}` (30 tickets per page). Freshdesk caps search at **10 pages / 300 tickets total** (`page: 1`..`10`). For larger exports, use `list-tickets` or `list-all-tickets` with `updated_since`.

## Errors, rate limits, and PII redaction

- **No silent retries**: nothing in this package sleeps or retries. Non-2xx responses return `err(HttpError)` carrying `status`, `description`, `code`, `errors` (`[{field, message, code}]`), `retry-after`, `rate-limit-total`, `rate-limit-remaining`, and `rate-limit-used`.
- Check `::freshdesk::api/is-retryable(e)` (true for HTTP `408`, `429`, `500`, `502`, `503`, `504`) and `::freshdesk::api/retry-after(e)` so a handler or schedule `retry` policy can back off.
- **PII & secret redaction**: `HttpError` redacts sensitive keys (`email`, `phone`, `mobile`, `api_key`, `authorization`, `cc_emails`, ...) and masks emails, `Basic`/`Bearer` tokens, phone numbers, SSNs, and long numeric runs in error bodies and messages so errors are safe to log.

## Notes & limits

- **30-day default window**: `GET /api/v2/tickets` without `updated_since` only returns tickets created/updated in the last 30 days. Pass `updated_since` (ISO 8601, e.g. `"2025-01-01T00:00:00Z"`) for full history sweeps.
- **Descriptions on list endpoints**: for newer Freshdesk accounts, `GET /api/v2/tickets` omits ticket descriptions unless you pass `{include: ["description"]}` (or `"description,requester,stats"`).
- **Rate limits**: Freshdesk enforces per-minute, per-account rate limits shared across integrations (typically 50/min on Trials, 100/min Growth, 400/min Pro, 700/min Enterprise). Inspect `page.rate-limit` or `HttpError.rate-limit-remaining` / `retry-after`.
- **Null compaction**: request bodies recursively drop `null` fields (`compact`) so optional fields are omitted rather than sent as JSON `null`.
- **204 No Content**: `delete-ticket` and other empty 2xx responses return `null`.
- **Webhooks**: Freshdesk automation webhooks (`Admin → Workflows → Automations → Trigger Webhook`) do not natively generate an HMAC signature or timestamp header. If you receive Freshdesk automation webhooks, configure a custom shared-secret header or HTTP Basic authentication in your Freshdesk automation rule and verify it in constant time.

## License

Apache-2.0 - see [LICENSE](LICENSE)
