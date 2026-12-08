# confluence

Confluence Cloud REST API v2 and CQL search (v1) bindings for Hot, built on `hot.dev/atlassian-core`. Covers spaces, pages (CRUD, versions, labels, attachments, footer and inline comments), plain-text extraction from both `atlas_doc_format` (ADF) and `storage` XHTML bodies, CQL search and query building, cursor pagination, per-call and context authentication (Basic and OAuth 2.0 3LO), and a raw API escape hatch.

## Install

Add `hot.dev/confluence` to your project's dependencies in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/confluence": "0.1.0"
}
```

Depends on `hot.dev/atlassian-core` (`0.1.0`).

## Authentication & Context Variables

Authentication is handled by `hot.dev/atlassian-core`. Configure **one** authentication method in Context Variables (checked in order):

| Auth Mode | Context Variables | Description |
|---|---|---|
| OAuth 2.0 Access Token | `atlassian.access.token`, `atlassian.cloud.id` | Ready OAuth 2.0 (3LO) bearer token targeting `https://api.atlassian.com/ex/confluence/{cloudId}/wiki/...` |
| OAuth 2.0 Refresh Token | `atlassian.oauth.refresh-token`, `atlassian.client.id`, `atlassian.client.secret`, `atlassian.cloud.id` | User OAuth 2.0 (3LO) refresh token exchanged at `https://auth.atlassian.com/oauth/token` and cached per run |
| Basic Auth (API Token) | `atlassian.email`, `atlassian.api.token`, `atlassian.site` | Atlassian account email + API token against `https://{site}/wiki/...` (e.g. `acme.atlassian.net` or `acme`) |
| Optional Base URL | `atlassian.base.url` | Optional gateway/proxy override (e.g. `https://proxy.example.com`) |

Common Confluence Cloud OAuth 2.0 (3LO) granular scopes:
- Spaces & pages (v2): `read:space:confluence`, `read:page:confluence`, `write:page:confluence`, `delete:page:confluence`
- Versions, labels, attachments, comments (v2): `read:content.metadata:confluence`, `read:label:confluence`, `read:attachment:confluence`, `read:comment:confluence`, `write:comment:confluence`
- CQL search (v1 `/wiki/rest/api/search`): `search:confluence` (or `read:confluence-content.summary`)

### Per-call credentials (`opts`)

Every API-calling function accepts an optional trailing `opts` Map (`token`, `refresh-token`, `client-id`, `client-secret`, `cloud-id`, `email`, `api-token`, `site`, `base-url`, `headers`) overriding context for that call:

- Explicit blank or `null` credential keys in `opts` return `Err` naming the key and **never** fall back to context.
- Passing `base-url` or `site` in `opts` without per-call credentials returns `Err` so context secrets never leak to a custom host.
- All secrets are masked in call records via `::hot::ctx/mark-secret`.

## Quick start

### Browse spaces and read page text

```hot
::spaces ::confluence::spaces
::pages ::confluence::pages

// Find a space by key and list its pages
eng ::spaces/find-space-by-key("ENG")
pages ::spaces/list-all-space-pages(eng.id, {status: ["current"]}, 50)

// Fetch a page in ADF format and extract plain text (also works for storage XHTML)
page ::pages/get-page(first(pages).id, {"body-format": "atlas_doc_format"})
plain ::pages/page-text(page)
```

### Create, update, and comment on pages with ADF

```hot
::adf ::atlassian::adf
::pages ::confluence::pages

// ADF Maps are automatically JSON-stringified as required by Confluence REST API v2
created ::pages/create-page({
  spaceId: "9867790169",
  title: "Deployment Runbook",
  body: ::adf/doc([
    ::adf/heading(2, "Checklist"),
    ::adf/bullet-list(["Verify staging", "Promote release"])
  ])
})

// Updating requires the incremented version number
updated ::pages/update-page(created.id, {
  title: "Deployment Runbook",
  body: ::adf/doc([
    ::adf/heading(2, "Checklist"),
    ::adf/bullet-list(["Verify staging", "Promote release", "Check dashboards"])
  ]),
  version: {number: add(created.version.number, 1), message: "Added dashboard check"}
})

::pages/create-footer-comment(updated.id, ::adf/doc([
  ::adf/paragraph("Reviewed and approved.")
]))
```

### Search with CQL

```hot
::search ::confluence::search

cql ::search/build-cql({
  space: "ENG",
  type: "page",
  labels: ["runbook", "prod"],
  text: "rollback",
  order-by: "lastModified desc"
})

hits ::search/search-all-cql(cql, {limit: 25}, 100)
map(hits, %.title)
```

### Escape hatch and per-call multi-tenant credentials

```hot
// Call any unwrapped Confluence v2 or v1 endpoint (/wiki prefix added automatically)
blogposts ::confluence/call("GET", "/api/v2/blogposts", {limit: 25}, null, {
  token: ::hot::ctx/get("tenant.atlassian.token"),
  cloud-id: "1324a887-45db-1bf4-1e99-ef0ff456d421"
})
```

## Functions by area

- **`::confluence`**
  - Constants: `PRODUCT`, `V2_PREFIX`, `V1_PREFIX`
  - Escape hatch & transport: `call`, `send`, `get-json`, `post-json`, `put-json`, `delete-json`, `get-bytes`
  - Path & param helpers: `wiki-path`, `v2-path`, `v1-path`, `resolve-path`, `request-url`, `query-params`, `cred-opts`, `next-page-request`
  - Errors, retries & body compacting (from `atlassian-core`): `HttpError`, `is-retryable`, `retry-after`, `compact`
  - Top-level shortcuts: `list-spaces`, `get-space`, `list-pages`, `get-page`, `create-page`, `update-page`, `delete-page`, `page-text`, `search-cql`, `build-cql`
- **`::confluence::spaces`**
  - `list-spaces`, `list-all-spaces`, `get-space`, `find-space-by-key`, `list-space-pages`, `list-all-space-pages`
  - Path builders: `space-path`, `space-pages-path`
- **`::confluence::pages`**
  - Pages CRUD: `list-pages`, `list-all-pages`, `get-page`, `create-page`, `update-page`, `delete-page`
  - Versions: `list-versions`, `list-all-versions`, `get-version`
  - Labels: `list-labels`, `list-all-labels`
  - Attachments: `list-attachments`, `list-all-attachments`, `get-attachment`, `download-attachment`, `attachment-download-path`
  - Comments: `list-footer-comments`, `list-all-footer-comments`, `create-footer-comment`, `list-inline-comments`, `list-all-inline-comments`, `create-inline-comment`
  - Text extraction & builders: `page-text`, `strip-storage-html`, `format-body`, `build-create-page-body`, `build-update-page-body`, `build-footer-comment-body`, `build-inline-comment-body`
  - Path builders: `page-path`, `page-versions-path`, `page-version-path`, `page-labels-path`, `page-attachments-path`, `attachment-path`, `page-footer-comments-path`, `page-inline-comments-path`
- **`::confluence::search`**
  - Search: `search-cql`, `search-all-cql`
  - Builders: `SEARCH_PATH`, `build-cql`, `escape-cql`, `quote-cql`, `search-params`

## Notes & limits

- **`/wiki` path prefix**: Confluence Cloud serves both REST API v2 (`/wiki/api/v2/...`) and v1 CQL search (`/wiki/rest/api/search`) under `/wiki` on both direct Basic-auth site URLs (`https://{site}`) and Atlassian's OAuth 2.0 3LO gateway (`https://api.atlassian.com/ex/confluence/{cloudId}`). Passing a custom `base-url` that already ends in `/wiki` is normalized so `/wiki/wiki/...` is never emitted.
- **ADF `value` serialization**: Confluence Cloud REST API v2 expects `body.value` for `representation: "atlas_doc_format"` to be a JSON-encoded string (and returns it as a JSON-encoded string). `format-body` stringifies ADF Maps automatically on write, and `page-text` parses JSON-stringified ADF automatically on read.
- **No silent retries**: Transient HTTP failures (`408`, `429`, `500`, `502`, `503`, `504`) return `Err(HttpError)` with `retry-after` parsed from the `Retry-After` header. Check `::confluence/is-retryable(result)` and configure Hot run-level `retry` policies for backoff.
- **CQL user fields**: Atlassian deprecated user-identity fields in CQL on `/wiki/rest/api/search` for privacy; filter on content fields (`space`, `type`, `title`, `text`, `label`, `ancestor`, `lastModified`, etc.).
- **Webhooks**: Confluence Cloud does not expose a native HMAC-signed REST webhook API (Cloud event delivery uses Atlassian Forge/Connect JWT apps or Confluence Automation custom web requests).

## License

Apache-2.0 - see [LICENSE](LICENSE).
