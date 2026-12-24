---
description: "Expose Hot functions as MCP tools and connect AI clients to Hot-hosted MCP services over streamable HTTP or SSE."
---

# MCP Services

The [Model Context Protocol](https://modelcontextprotocol.io) (MCP) is an open standard that allows AI models and agents to discover and invoke tools. Hot functions can be exposed as MCP tools, making them callable by any MCP-compatible client—such as Claude, Grok Build, or custom AI agents.

MCP tools are defined using the `mcp` metadata on Hot functions. When you deploy your code, Hot automatically registers these functions as MCP tools, generates JSON schemas from their type signatures, and serves them via a standards-compliant MCP endpoint.

## Defining MCP Tools

Add `mcp` metadata to any function to expose it as an MCP tool. The only required field is `service`, which groups related tools together.

### Basic Example

```hot
::myapp::weather ns

::http ::hot::http

get-forecast
meta {mcp: {service: "weather"}}
fn (city: Str, days: Int): Map {
  ::http/get(`https://api.weather.com/forecast?city=${city}&days=${days}`).body
}

get-current
meta {
  mcp: {
    service: "weather",
    description: "Get current weather for a city"
  }
}
fn (city: Str): Map {
  ::http/get(`https://api.weather.com/current?city=${city}`).body
}
```

This registers two tools under the `weather` service. An MCP client connecting to the `weather` service endpoint will discover both `get-forecast` and `get-current` as available tools.

### Full Example with All Options

```hot
::myapp::geo ns
meta {ctx: {"geocode.api.key": {required: true}}}

::http ::hot::http
::ctx ::hot::ctx

lookup-address
meta {
  mcp: {
    service: "geo-tools",
    name: "lookup-address",
    title: "Address Lookup",
    description: "Geocode an address and return coordinates, timezone, and formatted address",
    annotations: {
      readOnlyHint: true,
      openWorldHint: true
    }
  }
}
fn (address: Str, country-code: Str): Map {
  api-key ::ctx/get("geocode.api.key")
  ::http/get(`https://api.geocode.com/v1/search?q=${address}&cc=${country-code}&key=${api-key}`).body
}
```

Note how `::hot::ctx/get` is used to retrieve an API key stored as a [context variable](/docs/app#context-variables). This keeps secrets out of your source code—configure them per environment in the Hot App.

## Metadata Fields

The `mcp` metadata is a map with the following fields:

| Field | Required | Description |
|-------|----------|-------------|
| `service` | Yes | Groups tools into a named service. Clients connect to a specific service endpoint. |
| `auth` | No | `"required"` (default), `"none"`, `"hot"`, or a map that names your identity provider. Controls who may call the tool. See [Authentication](#authentication). |
| `name` | No | Override the auto-generated tool name. Defaults to `namespace_function_name` with hyphens normalized to underscores (e.g., `::myapp::weather`'s `get-forecast` becomes `myapp_weather_get_forecast`). |
| `description` | No | Human-readable description of what the tool does. Helps AI models choose the right tool. |
| `title` | No | Display title for the tool. |
| `input-schema` | No | Override the auto-generated input JSON Schema. By default, Hot generates this from the function's parameter types. |
| `output-schema` | No | Override the auto-generated output JSON Schema. By default, Hot generates this from the function's return type. |
| `task` | No | When a call becomes a [task](#tasks): `true` (at once), a number of seconds, `false` (never), or `"required"` (at once, and only for clients that support tasks). Default: after 10 seconds. |
| `icons` | No | Tool icons for display in MCP clients. |
| `annotations` | No | MCP tool annotations providing behavioral hints to clients. |

### Annotations

The `annotations` field follows the MCP specification for tool annotations. These provide hints to clients about the tool's behavior:

| Annotation | Type | Description |
|------------|------|-------------|
| `readOnlyHint` | Bool | Tool does not modify any state |
| `destructiveHint` | Bool | Tool may perform destructive operations (delete, overwrite) |
| `idempotentHint` | Bool | Calling with same args multiple times has same effect as once |
| `openWorldHint` | Bool | Tool interacts with external systems beyond the server |

<!-- hot-check: assume ::db -->
```hot
safe-lookup
meta {
  mcp: {
    service: "my-service",
    annotations: {
      readOnlyHint: true,
      openWorldHint: false
    }
  }
}
fn (id: Str): Map {
  ::db/get("records", id)
}
```

## Auto-Generated Schemas

Hot automatically generates JSON Schema for your MCP tool's input and output based on the function's type signature. You rarely need to provide schemas manually.

<!-- hot-check: assume ::db -->
```hot
// Hot automatically generates the input schema from these typed parameters
search-users
meta {
  mcp: {
    service: "users",
    description: "Search users by name and role"
  }
}
fn (name: Str, role: Str, active: Bool): Vec {
  ::db/query("SELECT * FROM users WHERE name LIKE ? AND role = ? AND active = ?",
    [name, role, active])
}
```

The generated input schema would be:

```json
{
  "type": "object",
  "properties": {
    "name": {"type": "string"},
    "role": {"type": "string"},
    "active": {"type": "boolean"}
  },
  "required": ["name", "role", "active"]
}
```

Custom types are also resolved automatically:

```hot
SearchParams type { query: Str, page: Int, per-page: Int }

search
meta {mcp: {service: "search"}}
fn (params: SearchParams): Vec {
  search-index(params.query, params.page, params.per-page)
}
```

For MCP 2026-07-28, Hot validates each advertised input and output schema as
JSON Schema. Tool results with an `output-schema` are validated before they are
returned. Unlike older MCP clients, modern clients can receive any JSON value
in `structuredContent`; Hot automatically wraps non-object results as
`{"result": ...}` only when serving a legacy client.

### Routing Parameters with `x-mcp-header`

The 2026-07-28 Streamable HTTP transport can mirror selected tool arguments
into headers for routing by a load balancer, gateway, or WAF. Put
`x-mcp-header` on a statically reachable string, integer, or boolean property
in a custom input schema:

```hot
route-query
meta {
  mcp: {
    service: "analytics",
    input-schema: {
      type: "object",
      properties: {
        tenant: {
          type: "string",
          "x-mcp-header": "Tenant"
        },
        query: {type: "string"}
      },
      required: ["tenant", "query"]
    }
  }
}
fn (tenant: Str, query: Str): Map {
  // A modern client sends Mcp-Param-Tenant with the same value.
  run-query(tenant, query)
}
```

Hot checks the mirrored header against the JSON body before invoking the tool.
Header names must be unique HTTP tokens. Values unsafe for an HTTP header are
encoded using the MCP `=?base64?...?=` sentinel. Do not mark credentials,
tokens, or PII for header mirroring.

## Services

Services are the organizational unit for MCP tools. Each service gets its own MCP endpoint and groups related tools together.

### Naming Conventions

Choose meaningful service names that describe the domain:

```hot
// Good: descriptive service names
meta {mcp: {service: "weather"}}
meta {mcp: {service: "user-management"}}
meta {mcp: {service: "data-analytics"}}

// Avoid: generic or overly broad names
meta {mcp: {service: "tools"}}
meta {mcp: {service: "api"}}
```

### Multiple Services

A single project can expose tools across multiple services. Functions in different namespaces can belong to the same service, and functions in the same namespace can belong to different services:

<!-- hot-check: assume ::db -->
```hot
::myapp::users ns

// Both in the "admin" service
list-users
meta {
  mcp: {
    service: "admin",
    description: "List all users"
  }
}
fn (): Vec { ::db/query("SELECT * FROM users") }

create-user
meta {
  mcp: {
    service: "admin",
    description: "Create a new user"
  }
}
fn (name: Str, email: Str): Map { ::db/insert("users", {name: name, email: email}) }
```

```hot
::myapp::reports ns

// In a separate "reports" service
generate-report
meta {
  mcp: {
    service: "reports",
    description: "Generate a usage report"
  }
}
fn (start-date: Str, end-date: Str): Map { ... }
```

## MCP Endpoint

Once deployed, your MCP tools are available at:

```
https://api.hot.dev/mcp/{org-slug}/{env-name}/{service}
```

For local development with `hot dev`, the default org slug is `local` and the default environment is `development`:

```
http://localhost:4681/mcp/local/development/{service}
```

### Custom Domain URLs

If you have a [custom domain](/docs/domains) configured for your environment, you can use shorter URLs that omit the org and env:

```
https://your-domain.com/mcp/{service}
```

The organization and environment are resolved from the domain automatically. Both the standard URL and the custom domain URL work identically—the custom domain version is just shorter and branded.

The Hot App dashboard shows a domain selector when custom domains are available, letting you switch between the default URL and your custom domain URLs.

### Authentication

By default, MCP tools require authentication via the `Authorization` header:

```
Authorization: Bearer YOUR_TOKEN
```

Hot supports multiple auth modes per tool, controlled by the `auth` field in the `mcp` metadata. The default is `"required"`.

MCP service URLs are public identifiers, not secrets. Clients can call `tools/list` on a reachable service endpoint to discover tool names, descriptions, and input schemas, unless the service asks them to [sign in](#oauth) first. Tool execution still follows each tool's `auth` setting, so keep the default `"required"` unless you intentionally want a public tool.

#### API Keys

The standard authentication method. API keys are environment-scoped and can be restricted to specific MCP services via [permissions](#api-key-permissions).

```hot
// Default — auth: "required" (API key, service key, or session)
get-forecast
meta {mcp: {service: "weather"}}
fn (city: Str): Map {
  ::http/get(`https://api.weather.com/forecast?city=${city}`).body
}
```

#### Service Keys

[Service keys](/docs/authentication#service-keys) are long-lived, permission-scoped credentials for your customers. Attach metadata (e.g., customer ID, plan) to a service key, and it's available at runtime via `hot.request`:

```hot
get-usage
meta {mcp: {service: "billing", description: "Get usage for the calling customer"}}
fn (): Map {
  req ::hot::ctx/get("hot.request")
  customer-id req.auth.service-key.meta.customer_id
  fetch-usage-for(customer-id)
}
```

See [Caller Identity](#caller-identity) for the full `hot.request` structure.

#### Public Tools

Set `auth: "none"` to make a tool publicly accessible — no credentials required.

This applies to Streamable HTTP. The deprecated HTTP+SSE transport always needs a credential, so a client without one must use Streamable HTTP to call a public tool.

```hot
hash-text
meta {mcp: {service: "utils", auth: "none"}}
fn (text: Str): Str {
  ::hot::hash/sha256(text)
}
```

#### Pass-Through Auth

`auth: "none"` also enables pass-through auth patterns, where the MCP endpoint is open but your function extracts client-provided credentials from HTTP headers and relays them to downstream APIs. The caller's headers are available via `hot.request.headers`:

```hot
::http ::hot::http

chat
meta {
  mcp: {
    service: "ai-proxy",
    auth: "none",
    description: "Chat with an LLM. Requires x-api-key header with your OpenAI key."
  }
}
fn (model: Str, message: Str): Map {
  req ::hot::ctx/get("hot.request")
  api-key get(req.headers, "x-api-key")
  if(is-null(api-key), fail("x-api-key header required"))

  ::http/request(::http/HttpRequest({
    method: "POST",
    url: "https://api.openai.com/v1/chat/completions",
    headers: {"Authorization": `Bearer ${api-key}`},
    body: {model: model, messages: [{role: "user", content: message}]}
  })).body
}
```

This is useful for BYOK (bring your own key) patterns where your customers provide their own API keys for third-party services.

#### OAuth with Your Identity Provider {#oauth}

If your customers already sign in through an identity provider such as Auth0, Okta, Microsoft Entra ID, WorkOS or Keycloak, its access tokens can call your MCP tools. Name the provider in `auth`:

```hot
list-invoices
meta {
  mcp: {
    service: "billing",
    auth: {
      issuer: "https://acme.us.auth0.com/",
      scopes: ["invoices:read"],
    },
  }
}
fn (status: Str?): Vec {
  req ::hot::ctx/get("hot.request")
  invoices-for(req.auth.oauth.subject, status)
}
```

| Field | Required | Description |
|---|---|---|
| `issuer` | Yes | The provider's issuer URL, exactly as it appears in the `iss` claim of its tokens, including any final slash. |
| `scopes` | No | Scopes a token needs to call the tool, all of them. |
| `audience` | No | The `aud` claim your provider puts in its tokens. The default is the service's MCP URL, which clients ask for with OAuth's `resource` parameter. |

An MCP client that connects without a token gets a `401` that points at the service's metadata, reads there which provider to use, and signs the user in with it. You write no sign-in code, and Hot never sees a password.

**What Hot checks.** The token must be a JWT signed with one of the keys your provider publishes (RSA, ECDSA or Ed25519), come from `issuer`, be made for this service, and not be expired. Hot finds the keys through the provider's metadata document and reads them again every 10 minutes, or when a token names a key it doesn't know. Opaque tokens don't work: turn on JWT access tokens in your provider if it has the choice.

**What your function gets.** `hot.request.auth.oauth` has the token's `subject`, `client-id`, `scopes` and all its `claims`. The token itself is removed from the request: it was made for your MCP server, and MCP forbids passing it on.

**Setting up your provider.** Two things usually need attention:

- The token's audience. Register the MCP URL (`https://api.hot.dev/mcp/{org}/{env}/{service}`, or your [custom domain](#custom-domain-urls)'s) as an API or resource with the provider. If it can't use a URL there, or ignores the `resource` parameter, set `audience` to the value it does use. Use a value that belongs to this service alone, or tokens made for another API will work here.
- How MCP clients register. Turn on Client ID Metadata Documents or dynamic client registration, or create a client by hand and enter its ID in the MCP client.

A Hot API key, service key or session with [permission](#api-key-permissions) for the tool still works. The scopes don't apply to it.

**Services with several kinds of tools.** A service that has a tool with `auth: "none"` lets clients connect without signing in, and asks them to when they call a tool that needs it. A service without one asks at once. A token that lacks a tool's scope gets a `403` naming the scopes, so the client can ask the user for them. Tools with `auth: "required"` don't take these tokens.

`hot check` reports a map without a usable `issuer` as `invalid-mcp-meta`. The issuer must use `https`, except on `localhost` during development. The deprecated HTTP+SSE transport doesn't take access tokens.

If you host Hot yourself, set `HOT_API_URL` to the address clients use, because tokens are made for that URL. Hot reads the provider's keys under the same [network rules](/docs/configuration/network) as alert deliveries, so a provider on a private network must be on your allowlist.

#### Sign In with a Hot Account {#hot-sign-in}

For tools your own team uses, set `auth: "hot"`. Someone who adds the MCP server to Claude, ChatGPT or another client signs in with their Hot account, and nobody has to create or paste an API key:

```hot
restart-service
meta {
  mcp: {service: "ops", auth: "hot"}
}
fn (name: Str): Str {
  req ::hot::ctx/get("hot.request")
  restart(name, req.auth.oauth.claims.email)
}
```

Any active member of the organization can sign in, and can then call every `"hot"` tool of that service. Hot asks them first, on a page that shows the app's name and where it will be sent. Tools with `auth: "required"` don't take these sign-ins, so a service you already have opens to members only when you change its tools.

**What your function gets.** `hot.request.auth.oauth` has the user's ID as `subject`, and `claims` with their `email`, `name` and `role` (`"admin"` or `"member"`). Check the role yourself for a tool that only admins should use. Runs are recorded under the user who signed in.

**How long it lasts.** An access token works for one hour and for that service only. Clients renew it by themselves; a connection nobody uses for 30 days ends. Users see their apps under **Account > Connected apps** and can disconnect them there. Hot looks up the membership on every call, so someone who leaves the organization loses access at once.

**Clients.** Hot supports Client ID Metadata Documents and dynamic client registration, always with PKCE. A client can only be sent back to an `https` address or to the user's own computer.

If you host Hot yourself, set `HOT_APP_URL` and `HOT_API_URL` to the addresses people and clients use. The App must reach a client's metadata document over the internet, under the same [network rules](/docs/configuration/network) as alert deliveries.

#### Auth Modes Summary

| `auth` value | Default | Behavior |
|---|---|---|
| `"required"` | Yes | Hot validates credentials (API key, service key, or session). `hot.request.auth` contains caller identity. |
| `{issuer: "…"}` | No | Access tokens from your [identity provider](#oauth), or the credentials above. `hot.request.auth` contains caller identity. |
| `"hot"` | No | A member of your organization who [signs in with their Hot account](#hot-sign-in), or the credentials above. `hot.request.auth` contains caller identity. |
| `"none"` | No | No Hot credential check. Use for public tools or pass-through auth via `hot.request.headers`. |

#### Secret Headers

Certain HTTP headers are automatically masked in run logs to prevent credential leakage: `authorization`, `cookie`, `proxy-authorization`, and `set-cookie`. Values from the `hot.request.auth` subtree are masked as well, except the identity in an OAuth access token.

If your tool receives custom credentials via headers (e.g., `x-api-key`), declare them in the top-level `secret-headers` metadata so they are also masked:

```hot
list-invoices
meta {
  mcp: {service: "billing", auth: "none"},
  secret-headers: ["x-api-key", "x-customer-secret"]
}
fn (status: Str?): Vec {
  req ::hot::ctx/get("hot.request")
  api-key req.headers.x-api-key
  // api-key value is masked in run logs
  fetch-invoices(api-key, status)
}
```

Non-sensitive headers (like `content-type`, `user-agent`) and other `hot.request` fields (`method`, `url`, `query`, `ip`) are **not** masked, so they remain visible in run logs for debugging.

### Protocol

The same Hot endpoint supports the new stateless protocol and existing MCP
clients. A 2026-07-28 request is selected by its required request metadata and
routing headers; legacy requests continue through their initialize-based
codec.

| Protocol era | Endpoint(s) | Notes |
|--------------|-------------|-------|
| Stateless Streamable HTTP (2026-07-28) | `POST /mcp/{org}/{env}/{service}` | Begins with `server/discover`; every request carries version, client metadata, capabilities, and routing headers. No MCP session is created. |
| Legacy Streamable HTTP (2025-03-26 through 2025-11-25) | `POST /mcp/{org}/{env}/{service}` | Uses `initialize` and `notifications/initialized`. Existing clients continue to work on the same URL. |
| HTTP+SSE (2024-11-05, deprecated) | `GET /mcp/{org}/{env}/{service}` + `POST /mcp/{org}/{env}/{service}/messages?sessionId=...` | `GET` opens SSE and returns an `endpoint` event; `POST` sends JSON-RPC messages; responses arrive on the SSE stream. Both requests need a credential, even for `auth: "none"` tools, and return `401` without one. |

Supported methods:

| Method | Description |
|--------|-------------|
| `server/discover` | Discover 2026-07-28 versions and server capabilities |
| `initialize` | Initialize a legacy MCP session |
| `ping` | Legacy health/liveness check |
| `notifications/initialized` | Legacy initialization acknowledgement |
| `tools/list` | List all available tools for this service |
| `tools/call` | Execute a tool with arguments. Response may be JSON or SSE (`event: message` containing JSON-RPC payloads). |
| `tasks/get`, `tasks/update`, `tasks/cancel` | Follow a call that became a [task](#tasks) (2026-07-28) |

Modern requests must include `MCP-Protocol-Version` and `Mcp-Method`.
`tools/call` also includes `Mcp-Name`, plus any tool parameter headers declared
with `x-mcp-header`. For `tasks/*`, `Mcp-Name` is the task's ID. Every successful modern result has a `resultType`;
discovery and tool lists also carry cache metadata.

Hot-hosted MCP services currently advertise `tools.listChanged: false`, so
they do not open a `subscriptions/listen` stream. The `hot.dev/mcp` client
package supports the method for external servers that advertise tool, prompt,
or resource notification capabilities.

Browser-origin requests are accepted only when the `Origin` is the endpoint's
own origin or appears in `hot.mcp.allowed-origins`:

```hot
hot.mcp.allowed-origins [
  "https://agent.example.com",
  "http://localhost:3000"
]
```

### Errors

Hot follows the HTTP statuses that MCP and OAuth define, so clients can react
before they read the body:

| Status | When |
|--------|------|
| `400` | A malformed request. In 2026-07-28, also missing request metadata (`-32602`), a header that differs from the body (`-32020`), or something the client can't do, such as input a tool asks for or tasks (`-32021`, with the missing capabilities in `error.data.requiredCapabilities`). |
| `401` | The tool needs a credential and the request had none, or it was invalid. The response has a `WWW-Authenticate: Bearer` header, with `resource_metadata` and `scope` for [OAuth tools](#oauth). |
| `403` | The credential doesn't have permission for this service or tool. The `WWW-Authenticate` header has `error="insufficient_scope"`. |
| `503` | Hot can't reach the [identity provider](#oauth) of the token and has no recent copy of its keys. |
| `404` | Unknown endpoint. In 2026-07-28, also an unknown method (`-32601`). |
| `405` | A Streamable HTTP client sent `GET` to open an event stream of its own. Hot sends every message in the response to a request. |

Hot learns that a client can't answer a tool's input request only after the tool has run. If the tool takes longer than 10 seconds or sends something first, the `-32021` error arrives on the event stream instead, with status `200`.

### Timeouts

- `mcp.timeout` controls Streamable HTTP `tools/call` execution timeout (default: `60` seconds).
- `mcp.http-sse.session-timeout` controls HTTP+SSE transport session lifetime for `GET /mcp/{org}/{env}/{service}` (default: `300` seconds).

A 2026-07-28 client that closes the connection before the result arrives has
cancelled its call, as the protocol defines: Hot stops the run within about a
second and records it as cancelled. Calls of older clients run on.

### Limits

- A request body can be at most 10 MB. A larger one returns `413`.
- An organization can have 50 `tools/call` requests and webhook requests in flight at once on each API server. One more returns `429` with the error code `rate_limit_exceeded` and `Retry-After: 1`. An organization with an unlimited rate limit has no such cap.
- If MCP is turned off on an installation (`mcp.enabled` set to `false`), Streamable HTTP requests get a JSON-RPC error and the HTTP+SSE `GET` returns `503` with the error code `mcp_disabled`.

See [Request and Connection Limits](/docs/api#request-and-connection-limits).

### Example: Modern Discovery with curl

For local development, replace the base URL with `http://localhost:4681/mcp/local/development/{service}`.

```bash
# Stateless 2026-07-28 discovery
curl -X POST https://api.hot.dev/mcp/my-org/production/weather \
  -H "Authorization: Bearer $HOT_API_KEY" \
  -H "Content-Type: application/json" \
  -H "MCP-Protocol-Version: 2026-07-28" \
  -H "Mcp-Method: server/discover" \
  -d '{
    "jsonrpc": "2.0",
    "id": 1,
    "method": "server/discover",
    "params": {
      "_meta": {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {
          "name": "my-client",
          "version": "1.0"
        },
        "io.modelcontextprotocol/clientCapabilities": {}
      }
    }
  }'
```

The Hot `hot.dev/mcp` package builds these headers and metadata automatically.
For example:

```hot
::mcp ::mcp::client
::types ::mcp::types

session ::mcp/connect(
  "https://api.hot.dev/mcp/my-org/production/weather",
  ::types/ClientInfo({name: "my-client", version: "1.0"}),
  null,
  ::types/ConnectionOptions({
    headers: {"Authorization": `Bearer ${api-key}`}
  })
)
```

To verify legacy compatibility manually, use the same endpoint with the
initialize handshake:

```bash
curl -X POST https://api.hot.dev/mcp/my-org/production/weather \
  -H "Authorization: Bearer $HOT_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
      "protocolVersion": "2025-11-25",
      "capabilities": {},
      "clientInfo": {"name": "my-client", "version": "1.0"}
    }
  }'
```

### Example: Streaming `tools/call` Response (Streamable HTTP)

For long-running tool calls, use `-N` so curl prints SSE chunks as they arrive:

```bash
curl -N -X POST https://api.hot.dev/mcp/my-org/production/weather \
  -H "Authorization: Bearer $HOT_API_KEY" \
  -H "Content-Type: application/json" \
  -H "Accept: application/json, text/event-stream" \
  -H "MCP-Protocol-Version: 2026-07-28" \
  -H "Mcp-Method: tools/call" \
  -H "Mcp-Name: myapp_weather_get_forecast" \
  -d '{
    "jsonrpc": "2.0",
    "id": 4,
    "method": "tools/call",
    "params": {
      "name": "myapp_weather_get_forecast",
      "arguments": {"city": "San Francisco", "days": 5},
      "_meta": {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {
          "name": "my-client",
          "version": "1.0"
        },
        "io.modelcontextprotocol/clientCapabilities": {}
      }
    }
  }'

# Example output
# event: message
# data: {"jsonrpc":"2.0","method":"notifications/message", ...}
#
# event: message
# data: {"jsonrpc":"2.0","id":4,"result":{...}}
```

### Example: Deprecated HTTP+SSE Transport

```bash
# 1) Open SSE stream and capture the endpoint event
curl -N https://api.hot.dev/mcp/my-org/production/weather \
  -H "Authorization: Bearer $HOT_API_KEY"

# First SSE event:
# event: endpoint
# data: /mcp/my-org/production/weather/messages?sessionId=<uuid>

# 2) POST JSON-RPC to the messages endpoint from the endpoint event
curl -X POST "https://api.hot.dev/mcp/my-org/production/weather/messages?sessionId=<uuid>" \
  -H "Authorization: Bearer $HOT_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}'

# 3) Read JSON-RPC responses from the existing SSE stream
```

### Connecting AI Clients

Most MCP-compatible AI clients can connect directly to your Hot MCP endpoint. Configure them with:

- **URL**: `https://api.hot.dev/mcp/{org}/{env}/{service}` (or `https://your-domain.com/mcp/{service}` with a [custom domain](#custom-domain-urls))
- **Transport**: Streamable HTTP (preferred) or HTTP+SSE (deprecated compatibility)
- **Authentication**: Bearer token (API key, service key, or session). Clients that support OAuth need no token for tools with an [identity provider](#oauth) or [Hot sign-in](#hot-sign-in): they sign the user in. Over Streamable HTTP it is not required for tools with `auth: "none"`. The deprecated HTTP+SSE transport needs one on every request, whatever the tool's `auth` setting.

## Caller Identity (`hot.request`) {#caller-identity}

When an MCP tool is invoked, Hot automatically populates the `hot.request` context variable with an `::hot::http/HttpRequest` containing HTTP request details and caller identity. Access it via `::hot::ctx/get("hot.request")`.

This is the same `HttpRequest` type used by [webhooks](/docs/webhooks#httprequest-and-httpresponse). For MCP, the body fields (`body`, `body-raw`, `body-bytes`) and `original-url` are `null` — the tool arguments come from the MCP protocol, not the HTTP body, and URL reconstruction is a webhook-delivery concern.

### Structure

```hot
::ctx ::hot::ctx

req ::ctx/get("hot.request")

// HTTP context — always present
req.method             // "POST"
req.url                // "/mcp/my-org/production/weather"
req.headers            // Map<Str, Str> — all HTTP headers (lowercased keys)
req.query              // Map<Str, Str> — query string parameters
req.ip                 // client IP address

// 2026-07-28 MCP context — present for modern tool calls
req.mcp.protocol-version     // "2026-07-28"
req.mcp.client-capabilities  // capabilities from request _meta
req.mcp.input-responses      // responses supplied on an MRTR retry, or null
req.mcp.request-state        // opaque state echoed on an MRTR retry, or null

// Auth context — present when auth: "required" (default)
req.auth.type                  // "api-key" | "service-key" | "session" | "oauth"
req.auth.service-key.id        // service key UUID (when type = "service-key")
req.auth.service-key.name      // service key name (when type = "service-key")
req.auth.service-key.meta      // service key metadata (when type = "service-key")
req.auth.oauth.issuer          // who signed the user in (when type = "oauth")
req.auth.oauth.subject         // the user, unique within the issuer
req.auth.oauth.client-id       // the client application, or null
req.auth.oauth.scopes          // Vec<Str>
req.auth.oauth.claims          // every claim of the token

// When auth: "none"
req.auth                       // null
```

## Progress

A long tool can report progress while it runs. Emit stream data of type
`"progress"` with a numeric `progress`, and optionally a `total` and a
`message`:

```hot
import-rows
meta {mcp: {service: "imports", description: "Import a list of rows"}}
fn (rows: Vec): Map {
  total length(rows)
  map-indexed(rows, (index, row) {
    import-row(row)
    data("progress", {progress: add(index, 1), total: total, message: `Imported ${add(index, 1)} rows`})
  })
  {imported: total}
}
```

A client that sent a `progressToken` with its call gets each one as an MCP
`notifications/progress` message. The protocol wants `progress` to increase, so
Hot drops an event whose value isn't higher than the last one sent. A client
that didn't ask for progress gets none.

## Long Calls as Tasks {#tasks}

A client that supports the MCP Tasks extension (`io.modelcontextprotocol/tasks`)
doesn't have to keep a connection open for a slow tool. When a call takes longer
than 10 seconds, Hot answers it with a task, and the client asks for the result
later with `tasks/get`. `mcp.timeout` doesn't apply to a task; the tool's own
[`timeout`](/docs/language/meta#run-timeout) does.

You don't have to change a tool for this. Set `task` to choose when it happens:

```hot
build-report
meta {
  mcp: {service: "reports", task: true},
  timeout: 1800,
}
fn (month: Str): Map {
  render-report(month) // takes a few minutes
}
```

| `task` | A call becomes a task |
|--------|-----------------------|
| not set | after 10 seconds |
| `true` | at once |
| a number | after that many seconds |
| `false` | never |
| `"required"` | at once. A client without support for tasks gets the error `-32021` instead of a call that would time out. |

`hot check` reports any other value as `invalid-mcp-meta`.

Clients without the extension, and all clients of older protocol versions, get
the result in the response as before.

- **Input.** A tool can [ask for input](#multi-round-trip-tool-input) in a task
  too. The task is then `input_required`, and Hot calls the tool again once the
  client has answered everything with `tasks/update`.
- **Failure.** A tool that fails completes its task, with `isError` in the
  result. The task itself is `failed` only when the result can't be sent, such
  as one that doesn't match the tool's output schema.
- **Cancelling.** `tasks/cancel` stops the run within about a second. If the run
  finishes first, the task completes.
- **Access.** Only the caller who started a task can see it: the same API key,
  session or service key, or for OAuth the same user and app. For a public tool
  called without a credential, the task's random ID is what gives access.
- **Lifetime.** Clients can ask about a task for 24 hours after the call.

A task sends no progress. Clients ask again after the `pollIntervalMs` that Hot
gives them.

## Multi Round-Trip Tool Input

A modern tool can return `resultType: "input_required"` when it needs
elicitation, sampling, or roots data from a capability the client advertised.
The client retries the original call with a new JSON-RPC ID. Hot exposes that
retry data through `hot.request.mcp`.

```hot
publish-report
meta {mcp: {service: "reports"}}
fn (report-id: Str): Map {
  req ::hot::ctx/get("hot.request")
  response get(req.mcp.input-responses, "confirm", null)

  if(is-null(response), {
    "resultType": "input_required",
    "inputRequests": {
      confirm: {
        method: "elicitation/create",
        params: {
          mode: "form",
          message: "Publish this report?",
          requestedSchema: {
            type: "object",
            properties: {confirmed: {type: "boolean"}},
            required: ["confirmed"]
          }
        }
      }
    },
    // Treat requestState as attacker-controlled input. Integrity-protect it
    // whenever it affects authorization or resource access.
    "requestState": report-id
  }, {
    publish(report-id, response.content.confirmed)
  })
}
```

Hot rejects input requests for capabilities the caller did not advertise.
Applications remain responsible for integrity protection, expiry, principal
binding, and replay rules for security-sensitive `requestState` values.

### Using Headers

HTTP headers are available on all requests regardless of auth mode. Header keys are lowercased:

```hot
get-forecast
meta {mcp: {service: "weather"}}
fn (city: Str): Map {
  req ::hot::ctx/get("hot.request")
  region or(get(req.headers, "x-region"), "us-east-1")
  fetch-forecast(city, region)
}
```

For `auth: "none"` tools, headers are the mechanism for pass-through auth. Carry the downstream credential in a header of your own, not in `Authorization`. Hot reads an `Authorization: Bearer` token on every MCP request as a Hot credential, and answers `401` when it is not one, before your function runs.

```hot
proxy-api
meta {
  mcp: {service: "proxy", auth: "none"},
  secret-headers: ["x-upstream-token"]
}
fn (endpoint: Str): Map {
  req ::hot::ctx/get("hot.request")
  token get(req.headers, "x-upstream-token")
  if(is-null(token), fail("x-upstream-token header required"))
  ::http/request(::http/HttpRequest({
    method: "GET",
    url: endpoint,
    headers: {Authorization: `Bearer ${token}`},
  })).body
}
```

### Using Metadata for Customer Context

Service key metadata is the recommended way to pass customer context into your Hot functions. When you create a service key for a customer and attach metadata (e.g., `{"customer_id": "acme-123", "plan": "enterprise"}`), that metadata is automatically decrypted and available at runtime:

```hot
::myapp::billing ns

::ctx ::hot::ctx

get-usage
meta {mcp: {service: "billing", description: "Get usage for the calling customer"}}
fn (): Map {
  req ::ctx/get("hot.request")
  customer-id req.auth.service-key.meta.customer_id
  fetch-usage-for(customer-id)
}
```

This lets you build multi-tenant MCP services where each customer's service key carries their identity, and your functions can use it to scope data access, enforce limits, or customize behavior — without requiring the customer to pass their own ID as a parameter.

### Security

Sensitive values in `hot.request` are automatically masked in run logs. Specifically:

- The entire `auth` subtree (credential type, service key metadata, etc.), except the identity in an OAuth access token, which holds no secret
- Values of sensitive HTTP headers: `authorization`, `cookie`, `proxy-authorization`, `set-cookie`
- Values of any headers declared in `secret-headers` metadata

Non-sensitive fields like `method`, `url`, `query`, `ip`, and non-sensitive headers remain visible in run logs for debugging.

## API Key Permissions

API keys can be restricted to only allow MCP access, and further restricted to specific services:

| Permission | Format | Access |
|------------|--------|--------|
| Full Access | `{"*:*": ["*"]}` | Unrestricted access to all API endpoints including MCP |
| MCP (all services) | `{"mcp:*": ["execute"]}` | MCP tool invocation for all services |
| MCP (specific service) | `{"mcp:weather/*": ["execute"]}` | MCP tool invocation for a specific service only |
| MCP (one tool) | `{"mcp:weather/get-forecast": ["execute"]}` | One tool only |

For example, an API key with permission `{"mcp:weather/*": ["execute"]}` can only invoke tools in the `weather` service. It cannot access other services or any non-MCP API endpoints. Name the service's tools with `/*`: a bare `{"mcp:weather": ["execute"]}` matches no tool and grants nothing.

A one-tool grant names the tool as MCP clients see it: the `name` in its `mcp` meta, or the generated name when you set none (`myapp_weather_get_forecast` for `get-forecast` in `::myapp::weather`). A key with a one-tool grant can connect to the service and list its tools. Calling any other tool that requires auth fails.

MCP needs an environment credential. An [org API key](/docs/api/management) gets `403` with the error code `key_scope_mismatch`.

Permissions are configured when creating or editing API keys in the Hot App. See [Hot App > API Keys](/docs/app#api-keys) for details.

## Lifecycle

MCP tools are driven by metadata in your source code:

1. **Define**: Add `mcp` metadata to functions in your Hot code
2. **Deploy**: Run `hot deploy` (or `hot dev` for local development)
3. **Discover**: MCP clients connect and call `tools/list` to discover available tools
4. **Invoke**: Clients call `tools/call` to execute tools; Hot runs the function and returns the result

When you redeploy, the tool registry updates automatically. If a function's `mcp` metadata is removed, the tool is unregistered. If it's added back, the tool reappears—API key permissions that reference the service are preserved across these changes.

## Retries

The `retry` metadata does **not** apply to MCP tool invocations. MCP uses a synchronous request/response model—the client sends a `tools/call` request and waits for the result. If the function fails, the error is returned immediately to the MCP client. The client can then decide whether to retry.

This differs from event handlers and scheduled functions, which run asynchronously and benefit from server-side retries. If you have a function that serves as both an MCP tool and an event handler, the `retry` configuration will apply to event-triggered runs but not to MCP-triggered runs.

```hot
// retry applies to event handler runs, not MCP tool calls
process-data
meta {
  on-event: "data:received",
  mcp: {service: "data"},
  retry: 3
}
fn (data: Map): Map {
  transform-and-store(data)
}
```

## Calling MCP Servers from Hot {#client}

The [`hot.dev/mcp`](/pkg/hot.dev/mcp) package connects your Hot code to any MCP server, and its `::mcp::ai` namespace gives a server's tools to an agent. The [discovery example](#example-modern-discovery-with-curl) above shows a connection with an API key.

For a server that asks for OAuth access tokens, pass `auth` instead. The client reads from the server which authorization server to use, adds the token to every request, refreshes it, and asks for more scopes when a call needs them.

### Signing a User In

With a `redirect-uri`, a person signs in. A call that needs them returns an Err with the URL to send them to. The sign-in page sends them back to a webhook of yours, which stores the tokens:

```hot
::auth ::mcp::auth
::mcp ::mcp::client
::tools ::mcp::tools
::types ::mcp::types
HttpRequest ::hot::http/HttpRequest
HttpResponse ::hot::http/HttpResponse

auth-for fn (user-id: Str): ::types/AuthOptions {
  ::types/AuthOptions({
    redirect-uri: ::hot::ctx/get("mcp.redirect-uri"),
    token-store: "mcp-sign-ins",
    token-store-key: user-id
  })
}

// {tools: [...]}, or {sign-in: "https://..."} for your page to send the user to
list-tools fn (user-id: Str): Map {
  options ::types/ConnectionOptions({auth: auth-for(user-id)})
  info ::types/ClientInfo({name: "my-app", version: "1.0.0"})
  session ::mcp/connect("https://mcp.example.com/mcp", info, null, options)
  tools if(is-err(session), session, ::tools/list(session))
  cond {
    ::auth/is-sign-in-required(tools) => { {sign-in: err-value(tools).url} }
    is-err(tools) => { tools }
    => { {tools: map(tools, %.name)} }
  }
}

signed-in
meta {webhook: {service: "mcp", path: "/signed-in", method: "GET"}}
fn (request: HttpRequest): HttpResponse {
  done ::auth/finish-sign-in(auth-for("any"), request.query)
  page if(is-err(done), "sign-in-failed", "connected")
  HttpResponse({status: 302, headers: {Location: `https://app.example.com/${page}`}})
}
```

The `redirect-uri` is the complete URL of that webhook, with the token at its end. Copy it from the **Webhooks** view, or from `hot webhooks --local` during development, into a [context variable](/docs/app#context-variables).

A few things to know:

- **Whoever opens the URL connects their account** to the `token-store-key` it was made for, so give it only to that user. If your callback can recognize their browser, keep the `state` from the Err in their session and pass it to `finish-sign-in` as a third argument.
- **Your app needs no registration** with servers that support dynamic client registration or Client ID Metadata Documents (set `client-metadata-url`). For others, register it by hand and set `client-id`, `client-secret`, and the `issuer` they belong to.
- **Tokens are masked in call records**, but the store holds them as they are. `forget-tokens` removes them.
- **Two runs that need a new token at once** don't both ask for one. If the old token no longer works, the second gets an Err with the code `refresh_in_progress`; try again shortly.
- **An agent's model reads the errors of its tools**, and with them the sign-in URL. When it talks to anybody but that user, call `start-sign-in` or list the tools first, so that the user is signed in before the agent starts.
- **A token endpoint that redirects gives an Err.** The client sends a refresh token or a client secret only to the address in the authorization server's metadata.
- **Scopes that were refused** are not asked for again by a call: it gets the server's `403`. `start-sign-in` asks for them once more.

### Signing In as a Program

Without a `redirect-uri`, the client signs in as itself with the client credentials grant:

```hot
::types ::mcp::types

options ::types/ConnectionOptions({
  auth: ::types/AuthOptions({
    issuer: "https://auth.example.com",
    client-id: "my-agent",
    client-secret: ::hot::ctx/get("mcp.client.secret")
  })
})
```

See [`::mcp::auth`](/pkg/hot.dev/mcp/mcp/auth) for all options and errors.

## Best Practices

**Write clear descriptions.** AI models rely on tool descriptions to decide which tool to use. Be specific about what the tool does, what it returns, and any side effects.

```hot
// Good: specific and informative
meta {
  mcp: {
    service: "crm",
    description: "Search contacts by name, email, or company. Returns up to 50 matching contacts sorted by relevance."
  }
}

// Avoid: vague
meta {
  mcp: {
    service: "crm",
    description: "Search contacts"
  }
}
```

**Use typed parameters.** Hot auto-generates JSON Schema from your function signatures. Well-typed parameters produce better schemas, which help AI models provide correct arguments.

```hot
// Good: typed parameters with clear names
fn (customer-id: Str, start-date: Str, end-date: Str, include-refunds: Bool): Vec { ... }

// Less helpful: untyped
fn (params: Map): Map { ... }
```

**Group related tools into a service.** Keep services focused on a single domain. This makes it easy to grant targeted API key permissions and helps clients discover related tools.

**Use annotations for safety hints.** Mark read-only tools as `readOnlyHint: true` and destructive tools as `destructiveHint: true` so AI clients can make informed decisions about tool usage.
