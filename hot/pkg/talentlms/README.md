# talentlms

[TalentLMS](https://www.talentlms.com) REST API v1 bindings for Hot. Covers portal site info and rate-limit inspection, users (list, lookup by ID / email / username, signup, edit), courses (list, detail, user completion status, enroll, unenroll, `parse-completion` normalizer), groups and group membership, branches, categories, audit timeline events, and test/survey answers. Authenticates via HTTP Basic using your TalentLMS API key with an empty password (`base64("{api-key}:")`), supports per-call credentials for multi-tenant runs, encodes TalentLMS's comma-separated `key:value` path segments safely, and returns PII-redacted `HttpError` values with parsed `Retry-After` and `X-RateLimit-*` headers. Anything not wrapped is one `::talentlms::api/call` away.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/talentlms": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `talentlms.api.key` | yes, unless passed in `opts` | Your TalentLMS API key (Account & Settings → Security → Enable API). Sent as `Authorization: Basic base64("{api-key}:")` |
| `talentlms.domain` | yes, unless `talentlms.base.url` or `opts` sets it | TalentLMS subdomain handle (`acme`, `acme.talentlms.com`, or `https://acme.talentlms.com`), normalized to `https://{handle}.talentlms.com/api/v1`. Non-TalentLMS hosts are rejected |
| `talentlms.base.url` | no | Explicit `http(s)` base URL override (e.g. for custom portal domains like `https://learn.acme.com` or local test servers). Wins over `talentlms.domain` when set; `/api/v1` is appended automatically if omitted |

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (`::talentlms::api/RequestOptions` works too) so one run can serve multiple TalentLMS portals and parallel flows never share credentials. Nothing from `opts` is written to context, and every credential is masked in call records with `::hot::ctx/mark-secret`.

| Key | Effect |
|---|---|
| `api-key` | TalentLMS API key for this call |
| `domain` | Another portal's TalentLMS subdomain. Requires `api-key` in the same `opts`; context credentials are never sent to a per-call host |
| `base-url` | Explicit base URL for this call. Wins over `domain` and requires `api-key` in the same `opts` |

An `api-key`, `domain`, or `base-url` key that is present in `opts` with a blank or `null` value returns an `Err` naming the key — it never falls back to context.

```hot
::users ::talentlms::users
::courses ::talentlms::courses

tenant {domain: "tenant-b", api-key: "tenant-b-api-key"}
info ::users/site-info(tenant)
status ::courses/get-user-course-status(43, 7, tenant)
```

## Quick start

```hot
::tl ::talentlms
::users ::talentlms::users
::courses ::talentlms::courses

// Inspect portal info and current hourly rate limit
info ::users/site-info()
quota ::users/rate-limit()

// Provision a learner and add them to a group and course
learner ::users/create-user({
  first_name: "Ada",
  last_name: "Lovelace",
  email: "ada@example.com",
  login: "adalovelace",
  password: "ChangeMe123!"
})
::courses/add-user-to-group(learner.id, "onboarding-2026")
::courses/enroll-user(learner.id, 7, {role: ::tl/ROLE_LEARNER})

// Check and normalize course completion progress
raw ::courses/get-user-course-status(learner.id, 7)
completion ::courses/parse-completion(raw)
if(completion.completed, "Done", `Progress: ${completion.percentage}%`)
```

## Functions by area

**Top-level (`::talentlms`)**
- Completion status constants: `STATUS_COMPLETED` (`"completed"`), `STATUS_INCOMPLETE` (`"incomplete"`), `STATUS_NOT_ATTEMPTED` (`"not_attempted"`), `STATUS_PASSED` (`"passed"`), `STATUS_FAILED` (`"failed"`), `COMPLETION_STATUSES`
- Enrollment role constants: `ROLE_LEARNER` (`"learner"`), `ROLE_INSTRUCTOR` (`"instructor"`), `API_PREFIX` (`"/api/v1"`)
- Types & re-exports: `HttpError`, `RequestOptions`, `call`, `is-retryable`, `retry-after`, `site-info`, `rate-limit`, `list-users`, `get-user`, `get-user-by-email`, `get-user-by-username`, `create-user`, `update-user`, `list-courses`, `get-course`, `get-user-course-status`, `enroll-user`, `unenroll-user`, `list-groups`, `get-group`, `add-user-to-group`, `list-branches`, `get-branch`, `list-categories`, `get-category`, `get-timeline`, `get-test-answers`, `get-survey-answers`, `parse-completion`

**Site & users (`::talentlms::users`)**
- Portal info: `site-info`, `rate-limit`
- Users: `list-users`, `get-user`, `get-user-by-email`, `get-user-by-username`, `create-user`, `update-user`
- Pure request builders: `site-info-request`, `rate-limit-request`, `list-users-request`, `get-user-request`, `get-user-by-email-request`, `get-user-by-username-request`, `create-user-request`, `update-user-request`

**Courses, groups, branches & timeline (`::talentlms::courses`)**
- Courses & enrollments: `list-courses`, `get-course`, `get-user-course-status`, `enroll-user`, `unenroll-user`, `parse-completion`, `normalize-completion-status`
- Groups: `list-groups`, `get-group`, `add-user-to-group`
- Branches & categories: `list-branches`, `get-branch`, `list-categories`, `get-category`
- Timeline & assessments: `get-timeline`, `get-test-answers`, `get-survey-answers`
- Pure request builders: `list-courses-request`, `get-course-request`, `get-user-course-status-request`, `enroll-user-request`, `unenroll-user-request`, `list-groups-request`, `get-group-request`, `add-user-to-group-request`, `list-branches-request`, `get-branch-request`, `list-categories-request`, `get-category-request`, `get-timeline-request`, `get-test-answers-request`, `get-survey-answers-request`

**Transport & escape hatch (`::talentlms::api`)**
- Auth & config: `resolve`, `resolve-from`, `normalize-domain`, `domain-base-url`, `normalize-base-url`, `origin-of`, `auth-header`, `split-opts`, `RequestOptions`
- Requests & encoding: `call`, `send`, `send-raw`, `build-request`, `build-url`, `path-params`, `form-encode`, `compact`, `query-string`, `seg`, `require-id`, `require-non-blank`, `response-body`
- Errors & rate limits: `HttpError`, `error-status`, `retry-after`, `is-retryable`, `rate-limit-limit`, `rate-limit-remaining`, `rate-limit-reset`, `rate-limit-info`, `error-message`, `parse-int`, `parse-retry-after`, `redact`, `redact-text`, `is-sensitive-key`
- Pagination helper: `next-page`, `collect-pages`

## Notes & limits

- **TalentLMS path parameters (`key:value,key2:value2`)**: TalentLMS REST API v1 encodes lookup parameters directly in path segments (for example `/users/email:ada%40example.com` and `/getuserstatusincourse/course_id:7,user_id:43`). `::talentlms::api/path-params` validates key names and percent-encodes all values so slashes, commas, colons, and query characters cannot inject parameters or traverse paths.
- **Form-encoded POST bodies**: TalentLMS REST API v1 POST endpoints (`/usersignup`, `/edituser`, `/addusertocourse`, `/removeuserfromcourse`, `/addusertogroup`) require `application/x-www-form-urlencoded` bodies rather than JSON. `build-request` recursively compacts `null` fields and URL-form-encodes Map bodies automatically.
- **Rate limits & retries**: TalentLMS enforces subscription-based hourly quotas (commonly 2,000 requests/hour on Core plans up to 10,000/hour on higher plans) plus burst caps (200 calls per 5 seconds). Nothing in this package retries or sleeps silently; check `is-retryable` (HTTP 408, 429, 500, 502, 503, 504), `retry-after`, or call `rate-limit()` (`GET /ratelimit`, zero quota cost), and let a handler or schedule `retry` policy back off.
- **PII & secret redaction**: `HttpError` redacts sensitive user and credential keys (`email`, `first_name`, `last_name`, `username`, `login`, `password`, `api_key`, `authorization`, ...) and masks emails, tokens, inline credential fields, phone numbers, and long digit runs in error bodies and messages so errors are safe to log.
- **Completion status normalization**: TalentLMS can return mixed-casing completion strings (`"Completed"`, `"Not attempted"`, `"Incomplete"`) or empty strings for enrolled learners who have never launched a course, and string-encoded percentages/timestamps. `parse-completion` normalizes these into canonical `status`, boolean `completed`, integer `percentage`, and integer Unix timestamps.
- **Webhooks**: TalentLMS REST API v1 does not provide native outbound webhooks with HMAC signature verification headers. For event-driven syncs, poll `get-timeline` on a schedule (or verify any custom middleware shared secret in constant time).

## License

Apache-2.0 - see [LICENSE](LICENSE)
