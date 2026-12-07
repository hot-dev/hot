# docusign

[DocuSign](https://developers.docusign.com/docs/esign-rest-api/) eSignature REST API v2.1 bindings for Hot: OAuth 2.0 Authorization Code / Refresh Token and RS256 JWT Grant authentication with `/oauth/userinfo` account discovery, envelopes, document metadata and raw PDF downloads (individual documents, combined PDFs, and Certificates of Completion as `Bytes`), recipients, audit events, templates, and DocuSign Connect HMAC-SHA256 webhook verification. Any unwrapped eSignature v2.1 endpoint is one `::docusign::api/call` away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/docusign": "0.1.0"
}
```

## Auth & Context Variables

Configure **one** authentication flow in Context Variables, or pass credentials per call in a trailing `opts` Map. When several flows are configured, the first complete one in this order wins: `access-token`, `refresh-token`, `jwt-bearer` (or force one with `docusign.auth-flow`).

| Context Variable | Required | Description |
|---|---|---|
| `docusign.access-token` | for access-token flow | Pre-minted OAuth 2.0 Bearer access token |
| `docusign.integration-key` | for OAuth / JWT flows | DocuSign Integration Key (OAuth `client_id` GUID) |
| `docusign.client-secret` | for confidential OAuth | Secret Key for confidential Authorization Code / Refresh Token apps (sent via HTTP Basic auth) |
| `docusign.refresh-token` | for refresh-token flow | OAuth 2.0 refresh token |
| `docusign.user-id` | for JWT Grant | Impersonated User ID (GUID) used as the JWT `sub` claim |
| `docusign.private-key` | for JWT Grant | RSA private key in PEM format (`RS256`) |
| `docusign.account-id` | optional | DocuSign API Account ID (GUID). When omitted, discovered automatically from `GET /oauth/userinfo` (`is_default`) |
| `docusign.base-uri` | optional | Account REST shard base URI (e.g. `https://demo.docusign.net`, `https://na2.docusign.net`). Defaults to `https://demo.docusign.net` in `demo`; discovered via `/oauth/userinfo` in `production` when omitted |
| `docusign.env` | no | `"demo"` (default, `account-d.docusign.com`) or `"production"` (`account.docusign.com`). Also accepts `"sandbox"` as `"demo"` |
| `docusign.auth-flow` | no | Force `"access-token"`, `"refresh-token"`, or `"jwt-bearer"` |
| `docusign.scope` | no | Space-delimited JWT Grant scopes (default `"signature impersonation"`) |
| `docusign.session-ttl` | no | Fallback session cache TTL in seconds when `/oauth/token` omits `expires_in` (default `3300`) |
| `docusign.webhook.secret` | for Connect webhooks | DocuSign Connect HMAC signing key |
| `docusign.webhook.secrets` | optional (key rotation) | Multiple Connect HMAC keys (`Vec<Str>` or comma-separated `Str`) for zero-downtime key rotation |

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map so one run can act across multiple DocuSign accounts or tenants without mutating context:

```hot
tenant {
  access-token: ::hot::ctx/get("tenant.docusign.token"),
  account-id: "12345678-abcd-1234-abcd-1234567890ab",
  base-uri: "https://na2.docusign.net"
}

page ::docusign::envelopes/list-envelopes({from_date: "2026-01-01T00:00:00Z"}, tenant)
pdf ::docusign::envelopes/download-combined-pdf("env-123", {certificate: true}, tenant)
```

Security guarantees enforced in `::docusign::auth/resolve-from`:
- Explicit blank or `null` credentials in `opts` return `Err` and never fall back to context.
- Per-call `base-url`, `base-uri`, or `auth-url` requires per-call credentials so context secrets are never sent to a custom host.
- Per-call credentials replace context identity completely (never mixing context tokens, keys, or `account-id`) and are masked via `::hot::ctx/mark-secret`.

## Quick start

```hot
::envelopes ::docusign::envelopes

// Send an envelope from a template
created ::envelopes/create-envelope({
  templateId: "11112222-3333-4444-5555-666677778888",
  emailSubject: "Please sign the Mutual NDA",
  status: "sent",
  templateRoles: [
    {roleName: "Signer", name: "Ada Lovelace", email: "ada@example.com"}
  ]
})

// Inspect recipients and audit events
recipients ::envelopes/list-recipients(created.envelopeId)
audit ::envelopes/list-audit-events(created.envelopeId)

// Download the signed combined PDF with Certificate of Completion as Bytes
pdf ::envelopes/download-combined-pdf(created.envelopeId, {certificate: true})
```

### Verifying DocuSign Connect webhooks

```hot
::webhooks ::docusign::webhooks

docusign-webhook
meta {
  webhook: {service: "docusign", path: "/docusign/webhook"},
  secret-headers: ["x-docusign-signature-1"]
}
fn (request) {
  ev ::webhooks/construct-event(request)
  cond {
    is-err(ev) => { ::hot::http/HttpResponse({status: 401, body: "invalid signature"}) }
    => {
      key ::webhooks/dedupe-key(ev)
      // Store `key` to dedupe Connect retries (retryCount increments on retry)
      ::hot::http/HttpResponse({status: 200, body: {event: ev.event, dedupe-key: key}})
    }
  }
}
```

## Functions by area

- **`::docusign`**: `ENVIRONMENTS`, `DEFAULT_ENV`, `API_VERSION`, and top-level re-exports of the core auth, API, envelope, and webhook functions.
- **`::docusign::auth`**: `resolve`, `resolve-from`, `config`, `is-configured`, `build-jwt-claims`, `build-jwt-assertion`, `jwt-token`, `oauth-authorize-url`, `build-exchange-request`, `exchange-code`, `build-refresh-request`, `refresh-token`, `build-userinfo-request`, `userinfo`, `default-account`, `session`, `invalidate`.
- **`::docusign::api`**: `HttpError`, `error-code`, `error-message`, `error-status`, `is-retryable`, `retry-after`, `rate-limit`, `redact`, `redact-text`, `compact`, `query-string`, `seg`, `account-root`, `build-url`, `build-request`, `send-raw`, `send`, `get-bytes`, `call`, `next-page-target`, `has-more-pages`, `page-request`, `collect-pages`, `collect-envelopes`.
- **`::docusign::envelopes`**: `list-envelopes`, `list-all-envelopes`, `get-envelope`, `create-envelope`, `update-envelope`, `void-envelope`, `list-documents`, `download-document`, `download-combined-pdf`, `download-certificate`, `list-recipients`, `list-audit-events`, `list-templates`, `get-template`.
- **`::docusign::webhooks`**: `CONNECT_EVENTS`, `extract-signatures`, `parse-timestamp`, `verify-signature`, `verify-request`, `payload-of`, `parse-event`, `construct-event`, `dedupe-key`.

## Notes & limits

- **JWT Grant consent**: Before `jwt-token` succeeds for a user, that user (or an organization administrator) must grant consent for `signature impersonation` to your Integration Key. The JWT `aud` claim is strictly the bare auth hostname (`account-d.docusign.com` or `account.docusign.com`), never a full `https://` URL.
- **No silent retries**: Non-2xx responses return `err(HttpError)` with `error-code`, `retry-after`, and parsed `rate-limit` (`X-RateLimit-*` / `X-BurstLimit-*`) fields. Default account limits are 3,000 requests/hour (200 per 30-second burst in demo, 500 in production). Check `::docusign::api/is-retryable(e)` (408, 429, 500, 502, 503, 504) and let a Hot handler or schedule retry policy back off.
- **Error redaction**: `HttpError` redacts secrets (`access_token`, `accessCode`, `documentBase64`, Bearer/Basic tokens, JWTs, PEM keys) and PII (emails, SSN patterns) before returning so errors are safe to log.
- **`GET /envelopes` filter requirement**: DocuSign's `listStatusChanges` requires at least one filter such as `from_date`, `envelope_ids`, `folder_ids`, or `transaction_ids`.
- **Connect webhooks**: DocuSign signs the exact raw request body with HMAC-SHA256 (base64) across `X-DocuSign-Signature-1`..`N` (up to 100 keys for key rotation). `verify-request` checks all numbered headers against one or more secrets in constant time and fails closed on empty secrets. Pass `{max-age-seconds: 300}` to also enforce a replay window on the signed `generatedDateTime` field, and dedupe on `dedupe-key(event)`.

## License

Apache-2.0 — see [LICENSE](LICENSE).
