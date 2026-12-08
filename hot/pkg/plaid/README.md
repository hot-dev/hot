# plaid

Plaid bindings for Hot: bank account data, KYC Identity Verification, and Monitor (Watchlist Screening) for fintech builders. The package covers the Link token flow, Items, accounts, real-time balance, Auth, Identity, Identity Verification (`/identity_verification/*`), Monitor individual and entity Watchlist Screening (`/watchlist_screening/*`), transactions (sync with the `has_more` loop, get, refresh, recurring), institutions, investments, liabilities and sandbox helpers. It also verifies webhooks against Plaid's ES256 signature. `::plaid::api/post` calls any other endpoint.

Webhook verification needs Hot 3.0.2 or later, for the ES256 builtin.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/plaid": "0.1.3"
}
```

It depends on `hot.dev/jwt`, which is fetched with it.

## Setup

| Context Variable | Required | Description |
|---|---|---|
| `plaid.client-id` | yes, unless passed per call | Your Plaid client id |
| `plaid.secret` | yes, unless passed per call | The secret for the environment you call (sandbox and production secrets differ) |
| `plaid.env` | no | `"sandbox"` (default) or `"production"`. Anything else errs, including the decommissioned `"development"` |
| `plaid.version` | no | Overrides the `Plaid-Version` header (default `2020-09-14`, the current API version) |

Plaid takes `client_id` and `secret` in the JSON body, and the package injects them. Every function returns the decoded response body.

## Quick start: the Link flow

Link runs in your client (web, iOS, Android). The server creates the token, the client runs Link with it, and the server exchanges the result:

```hot
::link ::plaid::link

// 1. Server: create a link token for one of your users. Use your own
//    stable user id, not an email or other PII.
link ::link/create-link-token("user-42", "My App", {
  products: ["transactions"],
  country_codes: ["US"],
  webhook: "https://example.com/plaid/webhook",
  redirect_uri: "https://example.com/plaid/oauth"
})

// 2. Client: open Plaid Link with link.link_token. On success Link hands
//    the client a public_token, which it posts back to your server.

// 3. Server: exchange it (single use, valid for 30 minutes)
tokens ::link/exchange-public-token(public-token)
// tokens.access_token and tokens.item_id: store them (the access token
// encrypted). The access token doesn't expire.
```

No frontend yet? In sandbox, skip Link:

```hot
pt ::plaid::sandbox/create-public-token("ins_109508", ["transactions"], {webhook: "https://example.com/plaid/webhook"})
tokens ::plaid::link/exchange-public-token(pt.public_token)
::plaid::sandbox/fire-webhook(tokens.access_token, "SYNC_UPDATES_AVAILABLE")
```

## Per-call credentials

Every function that calls Plaid takes an optional trailing `opts` Map, so one run can act for many Plaid clients and parallel flows don't share credentials. Per-call credentials are masked in call records, and nothing from `opts` is written to ctx.

| Key | Effect |
|---|---|
| `client-id`, `secret` | The credentials for this call, instead of `plaid.client-id` and `plaid.secret`. Always together |
| `environment` | `"sandbox"` or `"production"` for this call, instead of `plaid.env` |
| `plaid-version` | The `Plaid-Version` for this call, instead of `plaid.version` |

`opts` always comes last. Where a function also takes Plaid's own `options`, pass `null` or `{}` for those.

```hot
tenant {client-id: "tenant-client-id", secret: "tenant-secret", environment: "production"}

link ::plaid::link/create-link-token("user-42", "My App", {}, tenant)
tokens ::plaid::link/exchange-public-token(public-token, tenant)
accounts ::plaid::accounts/get-accounts(tokens.access_token, null, tenant)
changes ::plaid::transactions/sync-all-transactions(tokens.access_token, null, {}, tenant)
```

A key that is present but blank or null is an error naming the key, never a fallback to context, and half a credential is an error too. `::plaid::api/resolve(opts)` is the one place this is decided. Item access tokens, and the tokens Plaid mints, are masked in call records as well.

## Transactions sync

Keep one cursor per Item, and sync when the `SYNC_UPDATES_AVAILABLE` webhook arrives. `sync-all-transactions` loops while `has_more` is true and returns the combined `added`, `modified` and `removed`. If Plaid reports `TRANSACTIONS_SYNC_MUTATION_DURING_PAGINATION`, it restarts from the first cursor, as Plaid requires. You store the cursor:

```hot
::store ::hot::store

cursors ::store/Map({name: "plaid-cursors"})
cursor ::store/get(cursors, item-id)

changes ::plaid::transactions/sync-all-transactions(access-token, cursor, {count: 500})
// Apply changes.added, changes.modified and changes.removed (removed
// entries carry transaction_id) to your own tables, then persist the
// cursor. Persisting it before applying would lose changes on a crash.
::store/put(cursors, item-id, changes.next_cursor)
```

The first sync on a new Item can come back empty with `transactions_update_status` `NOT_READY`. Wait for the webhook. `max-pages` (default 100) bounds one call; if it's hit, the result has `has_more: true` and a valid cursor to continue from.

## Functions

| Namespace | Functions |
|---|---|
| `::plaid::link` | `create-link-token`, `get-link-token`, `exchange-public-token`, `build-link-token-request` |
| `::plaid::items` | `get-item`, `remove-item`, `update-item-webhook` |
| `::plaid::accounts` | `get-accounts`, `get-balances`, `get-auth`, `get-identity` |
| `::plaid::identity-verification` | `create`, `get`, `list`, `list-all`, `retry`, `collect-cursor`, `create-body`, `get-body`, `list-body`, `retry-body` |
| `::plaid::monitor` | Individual: `create-individual`, `get-individual`, `list-individuals`, `list-all-individuals`, `update-individual`, `list-individual-hits`, `list-all-individual-hits`, `list-individual-reviews`, `list-all-individual-reviews`, `create-individual-review`, `list-individual-history`, `list-all-individual-history`. Entity: `create-entity`, `get-entity`, `list-entities`, `list-all-entities`, `update-entity`, `list-entity-hits`, `list-all-entity-hits`, `list-entity-reviews`, `list-all-entity-reviews`, `create-entity-review`, `list-entity-history`, `list-all-entity-history` (plus pure `*-body` builders) |
| `::plaid::transactions` | `sync-transactions`, `sync-all-transactions`, `get-transactions`, `refresh-transactions`, `get-recurring-transactions` |
| `::plaid::institutions` | `get-institutions`, `get-institution`, `search-institutions` |
| `::plaid::investments` | `get-holdings`, `get-investment-transactions`, `get-liabilities` |
| `::plaid::sandbox` | `create-public-token`, `fire-webhook`, `reset-login` (they err unless `plaid.env` is `"sandbox"`) |
| `::plaid::webhooks` | `verify-webhook`, `check-webhook`, `get-verification-key`, `cached-verification-key`, `event` |
| `::plaid::api` | `post`, `env-base-url`, `current-env`, `plaid-version`, `is-error-code`, `is-retryable`, `retry-after`, `compact` |

Most endpoint functions take an optional last `options` argument, which becomes Plaid's `options` object (for example `{account_ids: [...]}`). Unset fields are never sent as JSON `null`. `create-link-token` options are Plaid's top-level fields: `products`, `optional_products`, `required_if_supported_products`, `country_codes`, `language`, `webhook`, `redirect_uri`, `android_package_name`, `user` (merged with `client_user_id`), `user_id`, `access_token` (update mode), `account_filters`, `transactions: {days_requested}`, `hosted_link`, and so on.

```hot
::accounts ::plaid::accounts
::institutions ::plaid::institutions

balances ::accounts/get-balances(access-token, {account_ids: [account-id]})
item ::plaid::items/get-item(access-token)
hits ::institutions/search-institutions("chase", ["transactions"], ["US"])

// Re-authenticate an Item that needs it (Link update mode)
relink ::plaid::link/create-link-token("user-42", "My App", {access_token: access-token})
```

## Identity Verification and Monitor (Watchlist Screening)

Identity Verification runs KYC workflows configured by a Plaid template (`idvtmp_...`), and Monitor screens individuals (`prg_...` / `scr_...`) and business entities (`entprg_...` / `entscr_...`) against sanctions, PEP, and adverse-media lists. All list endpoints paginate via `next_cursor`, and every list function has a `list-all*` counterpart.

```hot
::idv ::plaid::identity-verification
::monitor ::plaid::monitor

// Create a shareable Identity Verification session
attempt ::idv/create("idvtmp_123", "user-42", {
  gave_consent: true,
  is_shareable: true,
  is_idempotent: true,
  user: {email_address: "ada@example.com"}
})
// Fetch authoritative status or retry specific steps
latest ::idv/get(attempt.id)
retried ::idv/retry("idvtmp_123", "user-42", "custom", {
  steps: {verify_sms: false, kyc_check: false, documentary_verification: true, selfie_check: true}
})

// Screen an individual and dismiss a false-positive hit
screening ::monitor/create-individual("prg_123", "Jane Doe", {
  client_user_id: "user-42",
  date_of_birth: "1990-01-01",
  country: "US"
})
hits ::monitor/list-all-individual-hits(screening.id)
::monitor/create-individual-review(screening.id, [], ["scrhit_1"], "DOB mismatch")
::monitor/update-individual(screening.id, {status: "cleared", reset_fields: ["assignee"]})

// Screen a business entity
entity ::monitor/create-entity("entprg_123", "Acme Corp LLC", {
  client_user_id: "org-42",
  country: "US",
  url: "https://acme.example.com"
})
```

Identity Verification webhooks (`IDENTITY_VERIFICATION`: `STEP_UPDATED`, `STATUS_UPDATED`, `RETRIED`) and Monitor webhooks (`SCREENING: STATUS_UPDATED`, `ENTITY_SCREENING: STATUS_UPDATED`) are configured in the Plaid Dashboard, verified with `::plaid::webhooks/verify-webhook`, and expose `identity_verification_id`, `screening_id`, and `entity_screening_id` through `::plaid::webhooks/event`. Plaid does not guarantee webhook ordering; fetch the latest record with `get` on receipt.

## Webhooks

The 1-arity `verify-webhook` fetches the key with the context credentials. Pass a null `jwk` and per-call credentials to fetch it with a tenant's: `verify-webhook(request, null, {}, tenant)`.

Plaid signs each webhook with an ES256 JWT in the `Plaid-Verification` header. `verify-webhook` checks the following:

- the header is present, and the JWT header says `alg: ES256`;
- the signature verifies against Plaid's key for the JWT's `kid`;
- `iat` is no more than 5 minutes old;
- the `request_body_sha256` claim matches the SHA-256 of the raw body, compared in constant time.

The 1-arity form fetches the key from `/webhook_verification_key/get`. It caches the key by `kid` in a persistent store for a day, so a key Plaid later expires is noticed, and it refuses keys whose `expired_at` has passed. It fails closed: without the header the result is false, and without credentials the call fails.

```hot
plaid-webhook
meta {webhook: {service: "plaid", path: "/plaid/webhook"}}
fn (request) {
  cond {
    not(::plaid::webhooks/verify-webhook(request)) => {
      ::hot::http/HttpResponse({status: 401, body: "invalid signature"})
    }
    => {
      e ::plaid::webhooks/event(request)
      // e.webhook_type "TRANSACTIONS", e.webhook_code "SYNC_UPDATES_AVAILABLE", e.item_id
      ::hot::http/HttpResponse({status: 200, body: {received: true}})
    }
  }
}
```

`check-webhook(request, jwk, options)` returns the claims, or an Err saying what failed. Use it when you fetch keys yourself or need the reason. It takes the options `max-age` (seconds, default 300), `leeway` (default 0) and `now`. Plaid hashes the body exactly as sent, with 2-space indented JSON. Verify `request.body-raw` (the package uses `::hot::http/raw-body`), never a re-serialised `request.body`.

## Errors and PII

A non-2xx response is an Err carrying `HttpError {status, headers, body, error_type, error_code, error_message, display_message, request_id, documentation_url, suggested_action}`. `display_message` is the only field meant for end users. Quote `request_id` to Plaid support. `::plaid::api/is-error-code(e, "ITEM_LOGIN_REQUIRED")` tests for a specific code, `::plaid::api/is-retryable(e)` checks for transient HTTP statuses (408, 429, 500, 502, 503, 504), and `::plaid::api/retry-after(e)` parses numeric `Retry-After` seconds. The package never retries silently.

Treat what flows through this package as sensitive:

- Never log access tokens, public tokens or the client secret. Store access tokens encrypted.
- `/auth/get` returns account and routing numbers; `/identity/get`, `/identity_verification/*`, and `/watchlist_screening/*` return PII (names, emails, phones, addresses, dates of birth, government IDs, and screening results). Don't log those responses, and keep only what you need.
- `client_user_id` should be an opaque id, not an email or phone number.

## Notes and limits

- **Sandbox** is free and needs no frontend: use `create-public-token`, `fire-webhook` and `reset-login`. Test credentials are `user_good` / `pass_good`, and `ins_109508` is First Platypus Bank. Production needs Plaid's approval for each product.
- `get-balances` hits the institution and is billed per call. `get-accounts` returns cached balances for free.
- `/transactions/get` and `/investments/transactions/get` page by `count` (max 500) and `offset`. Prefer sync for keeping a copy up to date.
- `remove-item` is irreversible: it invalidates the access token and stops billing.

## License

Apache-2.0 - see [LICENSE](LICENSE)
