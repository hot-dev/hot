# notabene

[Notabene](https://notabene.id) Travel Rule API bindings for Hot: transfer validation, creation, listing, lookup, and compliance lifecycle actions (`approve`, `decline`, `reject`, `confirm`, `cancel`), VASP Directory search and lookup, OAuth 2.0 client credentials with per-run JWT caching, page pagination, PII-redacted errors, and Svix webhook verification. Anything not wrapped is one `::notabene::api/call` (or `::notabene::api/send`) away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/notabene": "0.1.0"
}
```

## Auth & Context Variables

Configure **either** OAuth 2.0 client credentials (recommended — minted JWTs are cached for the run) **or** a pre-minted Bearer JWT:

| Context Variable | Required | Description |
|---|---|---|
| `notabene.client.id` | yes (OAuth flow) | OAuth 2.0 Client ID from the Notabene dashboard |
| `notabene.client.secret` | yes (OAuth flow) | OAuth 2.0 Client Secret from the Notabene dashboard |
| `notabene.access.token` | yes (direct token flow) | Pre-minted Bearer JWT (`Authorization: Bearer <token>`). Takes precedence over client credentials when set |
| `notabene.env` | no | Environment selector: `"production"` (default — `https://api.notabene.id` / `https://auth.notabene.id/oauth/token`) or `"dev"` / `"sandbox"` (`https://api.notabene.dev`, with the same token URL: Notabene uses one token endpoint and the audience `https://api.notabene.dev` selects the test environment) |
| `notabene.vasp.did` | no | Default VASP DID (`did:ethr:...` / `did:web:...`) auto-filled for `vaspDID` in `list-transfers` and `originatorVASPdid` in `validate-transfer` / `create-transfer` when omitted |
| `notabene.base.url` | no | Override API base URL (e.g. regional `https://api.eu1.notabene.id`) |
| `notabene.token.url` | no | Override OAuth token URL (defaults from `notabene.env` or derived from `notabene.base.url`) |
| `notabene.audience` | no | Override OAuth audience claim (defaults to the resolved API base URL) |
| `notabene.webhook.secret` | for webhooks | Svix signing secret (`whsec_...`) from Notabene Portal → Settings → Multi-Message Webhook → Endpoint → Advanced |

Notabene exchanges `client_id` + `client_secret` + `audience` via `POST /oauth/token` (`grant_type: "client_credentials"`) for a Bearer JWT valid for 24 hours (`expires_in: 86400`). Minted tokens are cached in the run's secret context keyed by a SHA-256 fingerprint of `(token-url, client-id, client-secret, audience)` and refreshed 60 seconds before expiry. Call `::notabene::api/invalidate()` to drop a cached token explicitly.

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (`access-token` / `token`, `client-id`, `client-secret`, `env`, `vasp-did`, `base-url`, `token-url`, `audience`), so one run can act across multiple VASPs or environments:

```hot
sandbox-opts {
  client-id: ::hot::ctx/get("tenant_b.notabene.client.id"),
  client-secret: ::hot::ctx/get("tenant_b.notabene.client.secret"),
  env: "dev",
  vasp-did: "did:ethr:0x1111111111111111111111111111111111111111"
}
page ::notabene::transfers/list-transfers({per_page: 25}, sandbox-opts)
```

Security guarantees:
- Per-call credentials replace the context identity, environment, and default `vasp-did` completely (no mixing `opts.client-id` with `notabene.client.secret` or leaking another tenant's VASP DID).
- Any explicit credential, `env`, `vasp-did`, `base-url`, `token-url`, or `audience` key that is blank or `null` in `opts` returns an `Err` and never falls back to context.
- Passing `base-url`, `token-url`, or `audience` in `opts` requires per-call credentials so context secrets never leak to a custom host.
- All credentials are masked with `::hot::ctx/mark-secret`.

## Quick start

```hot
::api ::notabene::api
::transfers ::notabene::transfers
::vasps ::notabene::vasps

// Look up a counterparty VASP in the directory
found ::vasps/search-vasps({q: "HelloCrypto", fields: ["did", "name", "verificationStatus", "country"], per_page: 10})
counterparty first(::api/page-items(found, "vasps"))

// Pre-flight validate and create a Travel Rule transfer
payload {
  transactionRef: "wd-2026-0001",
  transactionAsset: "ETH",
  transactionAmount: "1000000000000000000",
  originatorVASPdid: ::hot::ctx/get("notabene.vasp.did"),
  beneficiaryVASPdid: counterparty.did,
  transactionBlockchainInfo: {origin: "0x1111...", destination: "0x2222..."}
}
check ::transfers/validate-transfer(payload)
tx if(eq(get(check, "isValid"), true), ::transfers/create-transfer(payload), null)
if(is-some(tx), ::transfers/parse-transfer(tx), null)
```

## Functions by area

**`::notabene`** (top-level constants & shortcuts): `ENVIRONMENTS`, `DEFAULT_ENV`, `BASE_URL`, `TOKEN_URL`, `AUDIENCE`, `DEFAULT_PAGE_SIZE`, `TRANSFER_STATUSES`, `OPEN_STATUSES`, `TERMINAL_STATUSES`, `READY_TO_SETTLE_STATUSES`, `HALTED_STATUSES`, `REJECT_REASONS`, `call`, `list-transfers`, `list-all-transfers`, `get-transfer`, `validate-transfer`, `create-transfer`, `approve-transfer`, `decline-transfer`, `reject-transfer`, `confirm-transfer`, `cancel-transfer`, `parse-transfer`, `search-vasps`, `list-all-vasps`, `get-vasp`, `parse-vasp`.

**`::notabene::transfers`**: `list-transfers`, `list-all-transfers`, `get-transfer`, `validate-transfer`, `create-transfer`, `approve-transfer`, `decline-transfer`, `reject-transfer`, `confirm-transfer`, `cancel-transfer`, `parse-transfer`, `is-open`, `is-terminal`, `is-accepted`, `is-halted`, plus pure `*-request` builders for testing.

**`::notabene::vasps`**: `search-vasps`, `list-all-vasps`, `get-vasp`, `parse-vasp`, plus pure `search-vasps-request` and `get-vasp-request` builders.

**`::notabene::webhooks`**: `verify-request`, `verify-signature`, `verify-at`, `construct-event`, `parse-event`, `dedupe-key`, `decode-secret`, `signed-content`, `sign`, `is-notification-event`, `is-tap-event`, plus `NOTIFICATION_EVENTS`, `TAP_EVENTS`, `WEBHOOK_EVENTS`, and `DEFAULT_TOLERANCE_SECONDS`.

**`::notabene::api`**: `resolve`, `resolve-from`, `resolve-env`, `is-configured`, `access-token`, `exchange-token`, `invalidate`, `build-token-request`, `parse-token-response`, `build-request`, `send`, `call`, `page-items`, `page-meta`, `has-next-page`, `collect-pages`, `compact`, `query-string`, `seg`, `HttpError`, `error-status`, `error-code`, `error-message`, `retry-after`, `is-retryable`, `redact`, `redact-text`.

## Webhooks

Notabene delivers Multi-Message Webhooks via Svix with `svix-id`, `svix-timestamp`, and `svix-signature` headers (Standard Webhooks `webhook-*` headers are also accepted). Verify against the exact raw body (`::hot::http/raw-body(request)`), enforce the 300-second replay window, and deduplicate with `dedupe-key`:

```hot
::store ::hot::store
::transfers ::notabene::transfers
::wh ::notabene::webhooks

seen ::store/Map({name: "notabene-webhook-events"})

notabene-webhook
meta {webhook: {service: "notabene", path: "/notabene/webhook"}, secret-headers: ["svix-signature", "webhook-signature"]}
fn (request) {
  event ::wh/construct-event(request)
  cond {
    is-err(event) => { ::hot::http/HttpResponse({status: 401, body: "invalid signature"}) }
    => {
      key ::wh/dedupe-key(event)
      cond {
        is-some(::store/get(seen, key)) => { ::hot::http/HttpResponse({status: 200, body: {duplicate: true}}) }
        => {
          ::store/put(seen, key, {message: event.message, status: event.status})
          tx if(is-some(event.transaction), ::transfers/parse-transfer(event.transaction), null)
          ::hot::http/HttpResponse({status: 200, body: {received: true, status: if(is-some(tx), tx.status, null)}})
        }
      }
    }
  }
}
```

## Notes & limits

- **No silent retries**: Nothing in this package retries or sleeps internally. Inspect `::notabene::api/is-retryable(err)` (HTTP 408, 429, 500, 502, 503, 504) and `::notabene::api/retry-after(err)` and let your Hot handler or schedule `retry` policy back off. Always supply `transactionRef` on `create-transfer` for idempotency when retrying.
- **PII & secret redaction**: `HttpError` redacts sensitive keys (`originator`, `beneficiary`, `ivms101`, `originatorPersons`, `beneficiaryPersons`, `dateOfBirth`, `nationalIdentifier`, `accountNumber`, `client_secret`, `access_token`, `Authorization`, etc.) as well as emails, Bearer tokens, JWTs, SSNs, and long digit runs from `body` and `message`. Avoid logging raw Travel Rule payloads containing IVMS101 PII.
- **Unwrapped endpoints**: Endpoints such as `POST /tx/accept`, `POST /tx/update`, `POST /tx/bulk`, or entity-scoped v2 routes (`POST /entities/{entityDID}/tx/{tx}/authorize`) can be invoked directly with `::notabene::api/call` or `::notabene::api/send`.

## License

Apache-2.0 — see [LICENSE](LICENSE).
