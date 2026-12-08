# moodle

[Moodle](https://moodledev.io/docs/apis/subsystems/external) Web Services REST API bindings for Hot. Covers site info, courses and categories, enrolments (read and manual enrol), course and activity completion tracking with normalized training-record parsing, users and cohorts, PHP bracket-encoded `POST` form transport (`wstoken` never enters URLs or access logs), HTTP 200 Moodle exception detection with PII and token redaction, offset pagination, and a raw `::moodle::api/call` escape hatch.

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/moodle": "0.1.0"
}
```

## Auth & Context Variables

| Context Variable | Required | Description |
|---|---|---|
| `moodle.token` | yes, unless passed in `opts` | Moodle Web Services token (`wstoken`, from **Site administration -> Server -> Web services -> Manage tokens**) |
| `moodle.base.url` | yes, unless passed in `opts` | Moodle site root URL, e.g. `"https://lms.example.edu"` or `"https://lms.example.edu/moodle"` |

Requests are sent via `POST {base-url}/webservice/rest/server.php` with `Content-Type: application/x-www-form-urlencoded`, carrying `wstoken`, `wsfunction`, `moodlewsrestformat=json`, and PHP bracket-encoded nested parameters in the request body so `wstoken` never appears in URLs or HTTP access logs.

### Per-call credentials

Every API-calling function accepts an optional trailing `opts` Map (`token`, `base-url`) or a `::moodle::api/RequestOptions`, so one run can target multiple Moodle sites:

```hot
site-b {token: ::hot::ctx/get("site-b.moodle.token"), base-url: "https://academy.example.org"}
info ::moodle::courses/site-info(site-b)
courses ::moodle::courses/list-courses([2, 5], site-b)
```

- `opts` values override context variables and are never written to ctx.
- Explicit blank or `null` credentials in `opts` return `Err` and never silently fall back to context.
- Passing `base-url` in `opts` requires passing `token` in `opts` too so context tokens can never be sent to a custom URL.
- All tokens are masked in call records via `::hot::ctx/mark-secret`.

## Quick start

```hot
::lms ::moodle
::courses ::moodle::courses
::users ::moodle::users

// 1. Inspect the Moodle site and list courses
info ::lms/site-info()
all-courses ::lms/list-courses()
course ::lms/get-courses-by-field("shortname", "SEC-101")

// 2. Look up a learner and inspect enrolments
matches ::lms/get-users-by-field("email", ["ada@example.edu"])
learner first(matches)
enrolled ::lms/list-user-courses(learner.id, {returnusercount: false})

// 3. Build a normalized training record from course + activity completion
course-comp ::lms/get-course-completion(2, learner.id)
act-comp ::lms/get-activities-completion(2, learner.id)
record ::lms/parse-completion(course-comp, act-comp)

// 4. Enrol a learner in a course
::lms/enrol-users([
  {roleid: ::lms/ROLE_STUDENT, userid: learner.id, courseid: 2}
])

// 5. Inspect cohorts and hydrate members
cohorts ::lms/list-cohorts()
memberships ::lms/get-cohort-members([first(cohorts).id])
member-ids ::users/flatten-cohort-user-ids(memberships)
profiles ::lms/get-users-by-field("id", member-ids)
```

## Functions by area

- **`::moodle`**: `REST_PATH`, completion state & aggregation constants (`COMPLETION_INCOMPLETE`, `COMPLETION_COMPLETE`, `COMPLETION_COMPLETE_PASS`, `COMPLETION_COMPLETE_FAIL`, `COMPLETION_AGGREGATION_ALL`, `COMPLETION_AGGREGATION_ANY`), default Moodle role constants (`ROLE_MANAGER`, `ROLE_COURSE_CREATOR`, `ROLE_EDITING_TEACHER`, `ROLE_TEACHER`, `ROLE_STUDENT`, `ROLE_GUEST`), and top-level re-exports.
- **`::moodle::courses`**: `site-info`, `list-courses`, `get-courses-by-field`, `list-categories`, `list-enrolled-users`, `list-user-courses`, `enrol-users`, `get-course-completion`, `get-activities-completion`, `parse-completion`, `activity-state-label`, `aggregation-label`, and pure `*-request` builders.
- **`::moodle::users`**: `get-users`, `get-users-by-field`, `list-cohorts`, `get-cohort-members`, `extract-users`, `flatten-cohort-user-ids`, and pure `*-request` builders.
- **`::moodle::api`**: `resolve`, `resolve-from`, `normalize-base-url`, `endpoint-url`, `compact`, `flatten-form-params`, `encode-form`, `build-request`, `parse-response`, `send-raw`, `call`, `HttpError`, `http-error`, `is-moodle-exception`, `error-status`, `error-code`, `retry-after`, `is-retryable`, `redact`, `redact-text`, `is-sensitive-key`, `header`, `parse-int`, and `collect-pages`.

## Notes & limits

- **Moodle HTTP 200 exceptions**: Moodle returns HTTP `200 OK` with `{exception, errorcode, message, debuginfo}` when a web service call fails (invalid token, missing capability, invalid parameter, unknown function, etc.). `::moodle::api/parse-response` detects `is-moodle-exception(body)` and converts it to `Err(HttpError)` with `errorcode`, `exception`, and redacted `debuginfo` populated. Non-JSON 2xx responses (such as HTML maintenance pages) also return `Err(HttpError)` with `errorcode: "invalid_response"`.
- **PII & token redaction**: `HttpError` scrubs `wstoken=...` parameters, active token strings, 32+ character hex Moodle tokens, auth headers, emails, phone numbers, SSNs, and sensitive user fields (`email`, `phone1`, `phone2`, `address`, `lastip`, `idnumber`, `password`, `sesskey`) so errors are safe to log. Never log raw user profiles directly.
- **Boolean encoding (`PARAM_BOOL`)**: Moodle's external API rejects `"true"` and `"false"` strings for `PARAM_BOOL` parameters. `encode-form` encodes Hot `Bool` values as `"1"` and `"0"` to match PHP's `http_build_query`.
- **No silent retries**: The package never retries or sleeps. Check `::moodle::api/is-retryable(e)` (HTTP 408, 429, 500, 502, 503, 504; HTTP 200 Moodle exceptions return `false`) and `::moodle::api/retry-after(e)`, and rely on handler or schedule retry policies.
- **External service setup**: Each `wsfunction` you call must be added to the External Service bound to your token under **Site administration -> Server -> Web services -> External services**, REST protocol must be enabled, and the token user must hold the required Moodle capabilities (e.g. `report/completion:view` for completion status, `moodle/cohort:view` for cohorts, `enrol/manual:enrol` for manual enrolments).
- **Pagination**: `list-enrolled-users` supports offset pagination via `{limitfrom, limitnumber}` in its `options` Map; combine it with `::moodle::api/collect-pages` to fetch large course rosters cleanly.
- **Webhooks**: Core Moodle does not ship a native signed webhook subsystem (webhooks require third-party plugins); poll Moodle via scheduled Hot handlers or call plugin endpoints via `::moodle::api/call`.

## License

Apache-2.0 — see [LICENSE](LICENSE).
