# microsoft-outlook

Microsoft Outlook Mail bindings for Hot over the Microsoft Graph v1.0 Mail API: delegated (`/me`) and app-only (`/users/{id-or-upn}`) mailbox addressing, message listing, retrieval, KQL search, folder-scoped delta sync with `@removed` tombstones, draft management, send/reply/replyAll/forward, mail folders, binary-safe attachments, and change-notification subscriptions. Credentials, national clouds, retries, and Graph errors come from [`microsoft-graph`](../microsoft-graph).

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/microsoft-outlook": "0.1.0"
}
```

## Auth & Context Variables

Configure Microsoft Graph credentials once in Context Variables (any [`microsoft-graph`](../microsoft-graph/README.md#authentication) flow), or pass them per call in `opts`:

| Context Variable | Secret | Description |
|---|---|---|
| `microsoft.oauth.refresh-token` + `microsoft.client.id` | yes / no | A user's delegated refresh token (add `microsoft.client.secret` for confidential web apps) |
| `microsoft.client.id` + `microsoft.tenant.id` + `microsoft.client.secret` or `microsoft.client.private-key` | yes / no | App-only credentials (client secret or certificate) |
| `microsoft.access.token` | yes | A ready Microsoft Graph access token |
| `microsoft.outlook.user` | no | Default mailbox user id or UPN (needed for app-only tokens, which have no `/me`); `opts.user` overrides it |
| `microsoft.cloud` | no | Optional national cloud preset (`global`, `us-gov`, `us-dod`, `china`) |
| `microsoft.graph.client-state` | yes | Shared secret verified in constant time on incoming change-notification webhooks |

### Permissions

| Permission | Type | Required for |
|---|---|---|
| `Mail.ReadBasic` | Delegated or application | Listing folders and message metadata (no body or attachments) |
| `Mail.Read` | Delegated or application | Reading messages, bodies, attachments, delta sync, and mail subscriptions |
| `Mail.ReadWrite` | Delegated or application | Drafts, `update-message`, `move-message`, `delete-message`, `create-folder`, `send-draft` |
| `Mail.Send` | Delegated or application | `send-mail`, `reply`, `reply-all`, `forward` |

Application permissions require tenant admin consent and should target specific mailboxes via `opts.user` or `microsoft.outlook.user`.

### Per-call credentials

Pass credential keys (`token`, `refresh-token`, `client-id`, `client-secret`, `private-key`, `certificate`, `tenant-id`, `cloud`, `graph-url`, `login-url`, `scopes`, `retry`, `headers`) in the trailing `opts` Map of any API function to override context for that call. Per-call credentials are masked via `::hot::ctx/mark-secret`, blank/null explicit credentials fail closed rather than falling back to context, and custom `graph-url` / `login-url` require per-call credentials.

```hot
tenant {refresh-token: stored-refresh-token, client-id: "11111111-2222-3333-4444-555555555555"}
inbox ::microsoft::outlook::messages/list-messages({...tenant, folder: "inbox"}, 20)
```

### Mailbox addressing

Every API function reads `opts.user`:
- Omitted / `"me"`: `/me` (or `microsoft.outlook.user` when set in context)
- User id or UPN (`"alex@contoso.com"`): `/users/alex%40contoso.com`
- Explicit Graph base path (`"/users/..."`): passed through verbatim

## Quick start

```hot
::messages ::microsoft::outlook::messages
::folders ::microsoft::outlook::folders
::attachments ::microsoft::outlook::attachments

// List unread messages in Inbox and normalize them
unread ::messages/list-messages({
  folder: ::folders/INBOX,
  filter: "isRead eq false",
  orderby: "receivedDateTime desc"
}, 20)
parsed map(unread, ::messages/parse-message)
first(parsed).subject

// Search messages with Graph KQL ($search)
invoices ::messages/search-messages("subject:invoice hasAttachments:true", {}, 10)

// Send an email with a binary attachment
pdf-att ::attachments/file-attachment("report.pdf", Bytes("%PDF-1.4..."), "application/pdf")
::messages/send-mail({
  to: ["alex@contoso.com", {address: "sam@contoso.com", name: "Sam"}],
  subject: "Monthly report",
  html: "<p>Attached is the monthly report.</p>",
  attachments: [pdf-att]
})

// Reply, move, and mark read
::messages/reply(first(parsed).id, "Thanks — received!")
::messages/update-message(first(parsed).id, {is-read: true})
::messages/move-message(first(parsed).id, ::folders/ARCHIVE)
```

### Delta sync

```hot
::messages ::microsoft::outlook::messages
::folders ::microsoft::outlook::folders
::store ::hot::store

state ::store/Map({name: "outlook-sync"})

sync-inbox
meta {schedule: "every 15 minutes"}
fn (event) {
  cursor ::store/get(state, "inbox-delta-link")
  res ::messages/delta-messages(::folders/INBOX, cursor, {max-page-size: 50, immutable-id: true})
  parsed map(res.messages, ::messages/parse-message)
  // Process `parsed` upserts and `res.removed` tombstones, then save delta-link
  if(is-some(res.delta-link), ::store/put(state, "inbox-delta-link", res.delta-link))
}
```

### Change notifications (webhooks)

```hot
::subs ::microsoft::outlook::subscriptions

// Subscribe to new messages in Inbox
start-watch fn (): Map {
  ::subs/subscribe-messages("https://api.example.com/outlook/hook", ["created", "updated"], {
    folder: "inbox",
    client-state: ::hot::ctx/get("microsoft.graph.client-state"),
    lifecycle-url: "https://api.example.com/outlook/lifecycle"
  })
}

// Handle Graph validation handshake and incoming notifications
outlook-hook
meta {webhook: {service: "outlook", path: "/outlook/hook"}}
fn (request) {
  handshake ::subs/validation-response(request)
  cond {
    is-some(handshake) => { handshake }
    => {
      notes ::subs/verify-notifications(request)
      cond {
        is-err(notes) => { ::hot::http/HttpResponse({status: 401, body: "invalid clientState"}) }
        => {
          events map(notes, ::subs/parse-event)
          send("outlook:notifications", {events: events})
          ::subs/accepted()
        }
      }
    }
  }
}
```

## Functions by area

- **`::microsoft::outlook`**:
  - Mailbox addressing: `me-mailbox`, `user-mailbox`, `mailbox-base-from`, `mailbox-base`
  - Projections & helpers: `PROVIDER`, `MESSAGE_SELECT`, `MESSAGE_SUMMARY_SELECT`, `compact`, `query-opts`, `prefer-headers`, `creds`, `done`, `response-bytes`
  - Credentials & escape hatches: `resolve-from`, `resolve`, `request`, `call`, `HttpError`, `is-retryable`, `has-code`
  - Top-level aliases: `list-messages`, `get-message`, `search-messages`, `delta-messages`, `create-draft`, `update-message`, `delete-message`, `move-message`, `send-mail`, `send-draft`, `reply`, `reply-all`, `forward`, `parse-message`, `list-folders`, `get-folder`, `create-folder`, `list-attachments`, `download-attachment`, `subscribe-messages`
- **`::microsoft::outlook::messages`**:
  - API: `list-messages`, `get-message`, `search-messages`, `delta-messages`, `create-draft`, `update-message`, `delete-message`, `move-message`, `send-mail`, `send-draft`, `reply`, `reply-all`, `forward`
  - Pure builders & parsers: `messages-path`, `message-path`, `delta-messages-path`, `recipient`, `build-message-body`, `build-send-mail-body`, `build-reply-body`, `build-forward-body`, `ParsedMessage`, `parse-message`, `parse-messages`, `is-removed`, `parse-delta-page`, `collect-delta-messages`
- **`::microsoft::outlook::folders`**:
  - Constants: `INBOX`, `SENT_ITEMS`, `DRAFTS`, `DELETED_ITEMS`, `ARCHIVE`, `JUNK_EMAIL`, `OUTBOX`, `WELL_KNOWN_FOLDERS`
  - API & helpers: `list-folders`, `get-folder`, `list-child-folders`, `create-folder`, `folders-path`, `folder-path`, `child-folders-path`, `build-folder-body`
- **`::microsoft::outlook::attachments`**:
  - Constants: `FILE_ATTACHMENT_ODATA_TYPE`, `MAX_SIMPLE_ATTACHMENT_BYTES`
  - API & helpers: `list-attachments`, `get-attachment`, `download-attachment`, `file-attachment`, `decode-content-bytes`, `extract-attachment-bytes`, `attachments-path`, `attachment-path`, `attachment-value-path`
- **`::microsoft::outlook::subscriptions`**:
  - Constants: `DEFAULT_CHANGE_TYPE`, `MAX_EXPIRATION_MINUTES`, `MAX_RICH_EXPIRATION_MINUTES`
  - Resource helpers & API: `messages-resource`, `folder-messages-resource`, `subscription-resource`, `subscribe-messages`, `renew-messages-subscription`
  - Webhook verification & normalization: `parse-event`, `dedupe-key`, plus re-exports (`validation-response`, `accepted`, `parse-notifications`, `verify-notifications`, `lifecycle-notifications`, `change-notifications`, `needs-reauthorization`, `needs-resync`, `get-subscription`, `list-subscriptions`, `delete-subscription`)

## Notes & limits

- **Message IDs across moves:** Moving a message (`move-message`) assigns a new `id` in Exchange Online unless you pass `{immutable-id: true}` (`Prefer: IdType="ImmutableId"`).
- **`$search` restrictions:** Microsoft Graph does not allow combining `$search` with `$filter` or `$orderby` on messages; `search-messages` rejects those combinations up front.
- **`$filter` + `$orderby`:** When combining `$filter` and `$orderby` on `list-messages`, Graph requires every `$orderby` property to appear first in `$filter` in the same order.
- **Reply / forward payloads:** Graph rejects requests that specify both `comment` and `message.body` (HTTP 400); `build-reply-body` and `build-forward-body` catch that before calling Graph.
- **Attachments:** Inline `file-attachment` payloads are limited by Graph to 3 MiB (`MAX_SIMPLE_ATTACHMENT_BYTES`). Use `download-attachment` (`/$value`) to retrieve raw `Bytes` without base64 JSON overhead.
- **Hidden folders:** `isHidden` can only be set when creating a mail folder (`create-folder("Name", {is-hidden: true})`); Graph does not allow patching `isHidden` afterward. Pass `{include-hidden: true}` to `list-folders` / `list-child-folders` to list hidden folders.
- **Subscription lifetimes:** Outlook mail subscriptions expire after at most 7 days (`10080` minutes; `1440` minutes with `includeResourceData: true`). Renew them on a schedule with `renew-messages-subscription`.
- **Retries & errors:** Non-2xx responses return `Err(::microsoft::graph::api/HttpError)` with Graph's `code`, `request-id`, and `retry-after`. Check `::microsoft::outlook/is-retryable(result)` (true for 408, 429, 500, 502, 503, 504 and transport failures) and use Hot's `retry` policy on handlers/schedules; no backoff sleeps happen inside this package.

## License

Apache-2.0 - see [LICENSE](LICENSE)
