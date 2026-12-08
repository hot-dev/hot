# snowflake

[Snowflake SQL REST API v2](https://docs.snowflake.com/en/developer-guide/sql-api/) bindings for Hot: key-pair RS256 JWT authentication (with automatic DER SPKI SHA-256 public key fingerprinting), OAuth 2.0 (Bearer and refresh token), Programmatic Access Token (PAT) authentication, safe parameterized statement execution (synchronous and asynchronous), gzip-aware multi-partition result collection, and typed row materialization. Any unwrapped Snowflake REST API v2 endpoint is one `::snowflake::api/call` away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/snowflake": "0.1.0"
}
```

## Auth & Context Variables

Configure `snowflake.account` plus **one** authentication flow in Context Variables, or pass credentials per call in a trailing `opts` Map. When several flows are configured, the first complete one in this order wins: `pat`, `oauth`, `oauth-refresh`, `keypair-jwt` (or force one with `snowflake.auth.flow`).

| Context Variable | Required | Description |
|---|---|---|
| `snowflake.account` | yes (unless `base-url` for PAT/OAuth) | Account identifier (`myorg-myacct`, `myorg-my_acct`, or legacy `xy12345.us-east-2.aws`). Normalized automatically for hostname (`_` -> `-`, lowercase) and JWT `iss`/`sub` (uppercase, no region/domain). |
| `snowflake.pat` | for PAT flow | Snowflake Programmatic Access Token (`X-Snowflake-Authorization-Token-Type: PROGRAMMATIC_ACCESS_TOKEN`). |
| `snowflake.oauth.token` | for OAuth Bearer flow | OAuth 2.0 access token (`X-Snowflake-Authorization-Token-Type: OAUTH`). |
| `snowflake.oauth.client.id` | for OAuth refresh flow | OAuth 2.0 client ID for `/oauth/token-request` (or custom External OAuth token endpoint). |
| `snowflake.oauth.client.secret` | for confidential OAuth refresh | OAuth 2.0 client secret (sent via RFC 6749 HTTP Basic auth by default). |
| `snowflake.oauth.refresh.token` | for OAuth refresh flow | OAuth 2.0 refresh token exchanged for an access token and cached per run. |
| `snowflake.oauth.token.url` | no | Override token endpoint URL (defaults to `https://{account}.snowflakecomputing.com/oauth/token-request`). Useful for External OAuth IdPs. |
| `snowflake.user` | for key-pair JWT flow | Snowflake user object `NAME` (uppercased in JWT `iss`/`sub`). |
| `snowflake.private.key` | for key-pair JWT flow | RSA private key in PEM format (`RS256`). |
| `snowflake.public.key` | for key-pair JWT (or use `public.key.fp`) | X.509 SPKI public key (`-----BEGIN PUBLIC KEY-----` or raw base64 DER) used to derive `SHA256:<base64>`. |
| `snowflake.public.key.fp` | for key-pair JWT (or use `public.key`) | Pre-computed `RSA_PUBLIC_KEY_FP` from `DESCRIBE USER` (with or without the `SHA256:` prefix). |
| `snowflake.auth.flow` | no | Force `"pat"`, `"oauth"`, `"oauth-refresh"`, or `"keypair-jwt"`. |
| `snowflake.base.url` | no | Custom base URL override (e.g. PrivateLink or proxy). |
| `snowflake.database` | no | Default database sent in `POST /api/v2/statements` bodies when not overridden per call. |
| `snowflake.schema` | no | Default schema sent in `POST /api/v2/statements` bodies when not overridden per call. |
| `snowflake.warehouse` | no | Default virtual warehouse sent in `POST /api/v2/statements` bodies when not overridden per call. |
| `snowflake.role` | no | Default role sent in `POST /api/v2/statements` bodies when not overridden per call. |

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map so a single Hot run can query multiple Snowflake accounts or tenants without mutating context:

```hot
tenant {
  account: "acme-analytics",
  pat: ::hot::ctx/get("tenant.snowflake.pat"),
  warehouse: "REPORTING_WH",
  database: "PROD",
  schema: "PUBLIC"
}

rows ::snowflake/query("SELECT ID, TOTAL FROM ORDERS WHERE STATUS = ?", {
  ...tenant,
  bindings: ["PAID"]
})
```

Security guarantees enforced in `::snowflake::auth/resolve-from`:
- Explicit blank or `null` credentials in `opts` return `Err` and never fall back to context.
- Per-call `base-url`, `token-url`, or `account` requires per-call credentials so context secrets never leak to a custom host or another Snowflake account.
- Per-call credentials replace context identity completely (never mixing context tokens, private keys, or user) and are masked via `::hot::ctx/mark-secret`.

## Quick start

```hot
::sf ::snowflake

// Parameterized query with typed row decoding and automatic partition collection
rows ::sf/query(
  "SELECT ID, AMOUNT, ACTIVE, META FROM ORDERS WHERE REGION = ? AND AMOUNT >= ?",
  {
    warehouse: "COMPUTE_WH",
    database: "ANALYTICS",
    schema: "PUBLIC",
    bindings: ["US", 100.0]
  }
)
first(rows).AMOUNT

// Async execution for long-running queries (> 45s)
job ::sf/execute-async("CALL REFRESH_WAREHOUSE_ROLLUPS()", {warehouse: "ETL_WH"})
status ::sf/get-statement(job.statementHandle)
cond {
  ::sf/is-running(status) => { "still running" }
  => { ::sf/decode-rows(status) }
}

// Cancel an in-progress statement
::sf/cancel-statement(job.statementHandle)

// Escape hatch for any unwrapped Snowflake REST API v2 endpoint
dbs ::sf/call("GET", "/api/v2/databases")
```

## Functions by area

- **`::snowflake`**: `API_VERSION`, `TOKEN_TYPES`, `FLOWS`, `ASYNC_RUNNING_CODE`, and top-level re-exports of the core auth, API, row, and statement functions.
- **`::snowflake::auth`**: `TOKEN_TYPES`, `VALID_TOKEN_TYPES`, `FLOWS`, `DEFAULT_JWT_LIFETIME_SECONDS`, `MAX_JWT_LIFETIME_SECONDS`, `DEFAULT_OAUTH_TTL_SECONDS`, `normalize-url`, `normalize-account-for-host`, `normalize-account-for-jwt`, `account-base-url`, `normalize-public-key-fp`, `public-key-fingerprint`, `config`, `has-identity`, `auth-opts`, `mark-credentials`, `select-flow`, `missing-for-flow`, `resolve-from`, `resolve`, `is-configured`, `build-jwt-claims`, `sign-jwt`, `auth-headers`, `basic-auth-header`, `oauth-authorize-url`, `build-oauth-refresh-request`, `refresh-oauth-token`, `session-expiry`, `fingerprint`, `cache-key`, `cached-session`, `session`, `invalidate`.
- **`::snowflake::api`**: `API_VERSION`, `API_PREFIX`, `RETRYABLE_STATUSES`, `HttpError`, `parse-int`, `header`, `redact-text`, `is-sensitive-key`, `redact`, `decode-response-body`, `error-code`, `error-message`, `error-status`, `retry-after`, `is-retryable`, `compact`, `query-string`, `seg`, `build-url`, `build-request`, `send-raw`, `send`, `call`.
- **`::snowflake::rows`**: `BIND_TYPES`, `bind-value`, `bindings`, `decode-cell`, `row-type`, `partition-count`, `decode-row`, `decode-rows`.
- **`::snowflake::statements`**: `STATEMENTS_PATH`, `ASYNC_RUNNING_CODE`, `MAX_PARTITIONS`, `statement-path`, `cancel-path`, `build-statement-body`, `build-statement-query`, `build-get-query`, `is-running`, `extract-partition-rows`, `collect-partitions`, `execute`, `execute-async`, `get-statement`, `cancel-statement`, `query`.

## Notes & limits

- **Account identifier normalization**: Hostnames lowercase the identifier and replace underscores with hyphens (`MYORG-MY_ACCT` -> `myorg-my-acct.snowflakecomputing.com`) while preserving regional dots (`xy12345.us-east-2.aws`). Key-pair JWT `iss`/`sub` claims uppercase the identifier, strip `.snowflakecomputing.com`, `.privatelink`, and legacy region/cloud segments after `.`, and align `_` -> `-` (`XY12345`, `MYORG-MY-ACCT`). A replication identifier (`xy12345-ab67890.global`) keeps only the account locator (`XY12345`), as Snowflake's JWT sample does.
- **Key-pair JWT lifetime & caching**: Snowflake caps key-pair JWTs at 1 hour (`3600` seconds). `session` signs with a 59-minute default (`3540s`) and caches the signed JWT per run (evicting 60s before expiry) under a SHA-256 credential fingerprint in secret context.
- **Asynchronous queries (HTTP 202 / code `333334`)**: `POST /api/v2/statements` waits up to 45 seconds before returning HTTP `202` with `code: "333334"` and `statementStatusUrl`. Use `is-running(resp)` to detect in-progress execution and poll `get-statement(handle)` from a scheduled job or workflow step; `query` returns a structured `Err` carrying `statement-handle` and `statement-status-url` if the statement is still running.
- **Gzip-compressed result partitions**: Snowflake returns result partitions `>= 1` with `Content-Encoding: gzip` and omits `resultSetMetaData`. `decode-response-body` transparently decompresses gzip payloads, and `collect-partitions` applies partition 0's `resultSetMetaData.rowType` across all subsequent partitions.
- **No silent retries**: Non-2xx responses return `err(HttpError)` with Snowflake's `code`, `sql-state`, `statement-handle`, and `retry-after`. Check `::snowflake::api/is-retryable(e)` (429, 500, 502, 503, 504) and let a Hot handler or schedule retry policy back off. A 408 is not retryable: Snowflake returns it when the statement exceeded its timeout and was cancelled, so raise the statement `timeout` instead. For idempotent resubmission of `POST /api/v2/statements`, pass the same UUID in `request-id` with `retry: true`.
- **Error redaction**: `HttpError` redacts PEM keys, `Bearer`/`Basic` tokens, JWTs, Snowflake PAT strings, inline SQL credentials (`PASSWORD='...'`, `AWS_SECRET_KEY='...'`, etc.), emails, SSNs, and sensitive JSON fields before returning so errors are safe to log.

## License

Apache-2.0 — see [LICENSE](LICENSE).
