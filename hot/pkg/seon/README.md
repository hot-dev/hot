# seon

[SEON](https://seon.io) fraud prevention, digital footprint intelligence, and AML compliance bindings for Hot: real-time Fraud API v2 transaction scoring (`APPROVE` / `REVIEW` / `DECLINE`), Label API v2 transaction feedback, Lists API state-field updates, Standalone AML v1 individual and entity screening, Email/Phone/IP enrichment, PII-redacted `HttpError` handling (including SEON's HTTP 200 `{success: false}` responses), and `SEON-Signature` HMAC-SHA256 webhook verification with timestamp replay protection. Anything not wrapped is one `::seon::api/call` away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/seon": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `seon.api.key` | yes, unless passed in `opts` | Your SEON license key from the SEON Admin Panel, sent in the `X-API-KEY` header |
| `seon.region` | no | Processing region: `"eu"` (default, `https://api.seon.io`), `"us"` (`https://api.us-east-1-main.seon.io`), `"me"` (`https://api.me-central-1-main.seon.io`), or `"apac"` (`https://api.ap-southeast-1-main.seon.io`) |
| `seon.base.url` | no | Custom base URL override (trailing slash optional) |
| `seon.webhook.secret` | for webhooks | Webhook signing secret from SEON Admin Panel > Settings > System > Webhooks |

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map with `api-key`, `region`, and `base-url` (or a `::seon::api/RequestOptions`), so one run can serve multiple SEON environments or tenants safely in parallel:

```hot
us-tenant {api-key: ::hot::ctx/get("tenant.us.seon.key"), region: "us"}
result ::seon::fraud/score({action_type: "purchase", ip: "203.0.113.10", email: "buyer@example.com"}, us-tenant)
ip-info ::seon::intelligence/check-ip("1.1.1.1", {include: ["flags"]}, us-tenant)
```

Security rules enforced by `::seon::api/resolve`:
- An explicit `api-key` in `opts` that is blank or `null` returns an `Err` naming `api-key` and **never** falls back to `seon.api.key`.
- A per-call `base-url` in `opts` requires `api-key` in the same `opts`, so context secrets are never sent to a custom URL.
- Every API key and webhook secret is masked with `::hot::ctx/mark-secret`, and nothing from `opts` is written to context.

## Quick start

```hot
::fraud ::seon::fraud
::intel ::seon::intelligence

// 1. Score a checkout transaction with Fraud API v2
evaluate-order fn (order: Map): Map {
  raw ::fraud/score({
    action_type: "purchase",
    transaction_id: order.id,
    transaction_amount: order.amount,
    transaction_currency: order.currency,
    email: order.email,
    phone_number: order.phone,
    ip: order.ip,
    config: {
      ip_api: true,
      email_api: true,
      phone_api: true,
      device_fingerprinting: true
    }
  })

  decision ::fraud/parse-result(raw)
  cond {
    ::fraud/is-declined(decision) => { {action: "block", score: decision.fraud-score, rules: decision.applied-rules} }
    ::fraud/needs-review(decision) => { {action: "manual-review", score: decision.fraud-score, id: decision.id} }
    => { {action: "allow", score: decision.fraud-score, id: decision.id} }
  }
}

// 2. Standalone IP check
check-visitor fn (ip: Str): Map {
  ::intel/check-ip(ip, {include: ["history", "flags"], flags_timeframe_days: 30})
}

// 3. Send outcome feedback to train SEON's models
report-chargeback fn (txn-id: Str): Map {
  ::fraud/label-transactions([{transaction_id: txn-id, label: "fraud_detection_chargeback_fraud"}])
}
```

## Functions by area

**`::seon`**: `REGIONS`, `DEFAULT_REGION`, `DEFAULT_BASE_URL`, `STATE_APPROVE`, `STATE_REVIEW`, `STATE_DECLINE`, `STATES`, plus top-level re-exports of `score`, `parse-result`, `label-transactions`, `screen-aml`, `check-email`, `check-phone`, `check-ip`, `verify-request`, `parse-event`, `dedupe-key`, `call`.

**`::seon::fraud`**:
- Fraud API v2: `score`, `score-request`, `parse-result`, `is-approved`, `is-declined`, `needs-review`.
- Label API v2: `label-transactions`, `label-transactions-request`, `label-all-transactions`, `label-in-batches`, `chunk-labels`.
- Lists API v1: `set-state-field`, `set-state-field-request`.
- Standalone AML API v1: `screen-aml`, `screen-aml-request`, `screen-aml-entity`, `screen-aml-entity-request`.

**`::seon::intelligence`**:
- GET IP API v1: `check-ip`, `check-ip-request`.
- Deprecated GET Email API v2.2 / Phone API v1.4: `check-email`, `check-email-request`, `check-phone`, `check-phone-request`. SEON lists these versions as deprecated; use `check-email-v3` and `check-phone-v2` instead.
- POST Email API v3 / Phone API v2 (current versions; keep emails and phone numbers out of URLs): `check-email-v3`, `check-email-v3-request`, `check-phone-v2`, `check-phone-v2-request`.

**`::seon::webhooks`**: `verify-request`, `verify-signature`, `verify-signature-at`, `construct-event`, `parse-event`, `dedupe-key`, `parse-signature-header`, `sign-payload`.

**`::seon::api`**: `call`, `send`, `send-spec`, `build-request`, `unwrap`, `unwrap-data`, `resolve`, `resolve-from`, `base-url-for-region`, `compact`, `query-string`, `seg`, `header`, `HttpError`, `error-status`, `error-code`, `retry-after`, `parse-retry-after`, `is-retryable`, `redact`, `redact-text`, `is-sensitive-key`, `RequestOptions`.

## Webhooks

SEON signs deliveries with HMAC-SHA256 over `${t}.${raw_body}` and sends a `SEON-Signature` header holding the timestamp (`t=<unix>`), a key ID, and one or more `sig=<hex>` signatures (several during key rotation), alongside `Request-Id` for idempotency. `verify-request` checks `::hot::http/raw-body(request)` in constant time, fails closed on an empty or missing secret, and enforces a 300-second replay window by default.

Two deliberate differences from SEON's sample verifier:

- **Future timestamps are rejected too.** SEON's sample only rejects a `t` more than 300 seconds old; this package also rejects a `t` more than the tolerance ahead of the current time, as a replay guard. Pass `0` as the tolerance to turn off both checks.
- **Unsigned deliveries are rejected.** SEON sends deliveries (including the registration ping) unsigned when no signing key is set up for the webhook. This package never accepts them: a request without a valid `SEON-Signature` returns `false`, and `verify-request(request)` / `construct-event(request)` halt with `fail` when `seon.webhook.secret` is unset. Set up a signing key for the webhook in SEON (Settings > System > Webhooks) and store it in `seon.webhook.secret`, or this handler will accept nothing.

```hot
::store ::hot::store
::webhooks ::seon::webhooks

seen ::store/Map({name: "seon-webhook-events"})

seon-webhook
meta {webhook: {service: "seon", path: "/seon/webhook"}, secret-headers: ["seon-signature"]}
fn (request) {
  event ::webhooks/construct-event(request)
  cond {
    is-err(event) => { ::hot::http/HttpResponse({status: 403, body: {ok: false, error: "invalid signature"}}) }
    event.is-ping => { ::hot::http/HttpResponse({status: 200, body: {ok: true, event: "pong"}}) }
    => {
      key ::webhooks/dedupe-key(event)
      cond {
        is-some(::store/get(seen, key)) => { ::hot::http/HttpResponse({status: 200, body: {ok: true, duplicate: true}}) }
        => {
          ::store/put(seen, key, {event: event.event, state: event.state})
          ::hot::http/HttpResponse({status: 200, body: {ok: true}})
        }
      }
    }
  }
}
```

## Errors, retryability, and PII redaction

- **HTTP 200 `{success: false}` unwrapping:** SEON reports some application errors inside HTTP 200 JSON envelopes (`{"success": false, "error": {"code": "1009", "message": "..."}}`). `::seon::api/unwrap` converts both non-2xx responses and HTTP 200 `success: false` envelopes into `err(HttpError)` with `error-code` and `error-message` populated.
- **No silent retries:** Check `::seon::api/is-retryable(e)` (HTTP 408, 429, 500, 502, 503, 504, or SEON error code `"3001"`) and `::seon::api/retry-after(e)` to drive a Hot handler or schedule retry policy.
- **PII redaction:** Email addresses, phone numbers, IPv4/IPv6 addresses, 32-128 char hex card/credential hashes, SSNs, dates of birth, and sensitive keys (`email`, `phone_number`, `ip`, `card_hash`, `card_last`, `ssn`, `dob`, `X-API-KEY`, etc.) are automatically redacted from `HttpError.body`, `HttpError.error-message`, `HttpError.message`, and `HttpError.headers`.

## Notes & limits

- **Regional hosts:** Your SEON license key is provisioned for a specific processing region (`eu`, `us`, `me`, or `apac`). Set `seon.region` (or `opts.region`) to match your SEON Admin Panel environment.
- **Rate limits:** Trial accounts are typically limited to 2 requests/second; production plans default to higher limits (e.g. 20 requests/second). Exceeding the limit yields HTTP 429 / SEON error code `"3001"`.
- **Label API v2 batch limit:** `PUT /SeonRestService/fraud-api/transaction-label/v2` accepts at most 50 transactions per request. Use `::seon::fraud/label-all-transactions` to automatically send larger sets in chunks of 50.
- **Standalone Email/Phone/IP API versions:** `check-email` (`GET .../email-api/v2.2/{email}`) and `check-phone` (`GET .../phone-api/v1.4/{phone}`) call versions that SEON lists as [deprecated](https://docs.seon.io/api-reference/deprecated-versions). They are kept so existing response handling does not change, but use `check-email-v3` (`POST .../email-api/v3`) and `check-phone-v2` (`POST .../phone-api/v2`) instead; those take the email or phone number in the JSON body and return the current response shape. `check-ip` calls the current IP API v1 (`GET .../ip-api/v1/{ip}`), which replaced the deprecated v1.1 and returns the same fields plus `provider_name`, `data_center_proxy`, `residential_proxy`, `consumer_privacy_network`, `enterprise_private_network`, and `search_engine_spider`.
- **Transaction search/list:** SEON does not expose a public REST endpoint for listing or paginating historical transactions; transaction search is performed in the SEON Admin Panel. Use `::seon::api/call` for any additional SEON endpoints enabled on your contract.

## License

Apache-2.0 — see [LICENSE](LICENSE).
