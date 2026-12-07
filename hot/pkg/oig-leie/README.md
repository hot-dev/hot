# oig-leie

The HHS Office of Inspector General (OIG) List of Excluded Individuals and Entities (LEIE) for Hot. It downloads the free public LEIE CSV (`UPDATED.csv`) and monthly supplement files and parses them into `Entry` records, with HTTP HEAD change detection.

> **This package only fetches and parses.** It doesn't screen names, and it stores nothing: no cache, no `::hot::store`, no state between calls. Storing the data, matching names against it, and reviewing any match are your job. List data alone is not a clearance decision. Under the Privacy Act, HHS OIG omits Social Security Numbers (SSNs) and Employer Identification Numbers (EINs) from bulk CSV downloads; any potential name match must be verified through the [OIG Online Searchable Database](https://exclusions.oig.hhs.gov/).

## Install

Add it to your project's deps in `hot.hot`:

```hot
hot.project.my-app.deps {
  "hot.dev/oig-leie": "0.1.0"
}
```

## Auth & Context Variables

The LEIE files are public government publications and require **no account or API key**.

| Context variable | `opts` key | Required | Secret | Default |
|---|---|---|---|---|
| `oig-leie.base-url` | `base-url` | No | No | `https://oig.hhs.gov/exclusions/downloadables` |

Every network-calling function accepts an optional trailing `opts: Map` (`{base-url: "..."}`) so a single run can target an internal mirror or test server without mutating context.

## Quick start

```hot
out ::oig-leie/fetch()
out.version                   // ETag or Last-Modified (or SHA-256 fallback)
length(out.entries)           // ~83,000+ active exclusions
first(out.entries).name       // e.g. "DOE, JANE M"
first(out.entries).excl-type  // e.g. "1128a1"
::oig-leie/describe-exclusion-type(first(out.entries).excl-type)
```

### Skip a download when nothing changed

`current-version` sends a single HTTP HEAD request and returns `ETag` (or `Last-Modified`) without downloading the CSV. Pass your held version to `fetch(known-version)` to skip the download when nothing changed:

```hot
ver ::oig-leie/current-version()

out ::oig-leie/fetch(ver)
out.unchanged  // true: nothing downloaded, entries is null
```

### Fetch monthly supplement files

OIG also publishes incremental monthly addition (`YYMMEXCL.csv`) and reinstatement (`YYMMREIN.csv`) CSVs for the previous 12 months:

```hot
added ::oig-leie/fetch-supplement(2026, 3, "add")
reinstated ::oig-leie/fetch-supplement(2026, 3, "rein")
length(added.entries)
length(reinstated.entries)
```

> OIG recommends downloading the full `UPDATED.csv` each month (`fetch`) rather than layering monthly supplements on top of an older snapshot, because full downloads incorporate profile corrections and remove reinstated records automatically.

## Files and format

| File | URL | Description |
|---|---|---|
| Full active database | `https://oig.hhs.gov/exclusions/downloadables/UPDATED.csv` | All active OIG exclusions (reinstated records removed); updated monthly (~83,000+ rows, ~16 MB) |
| Monthly additions | `https://oig.hhs.gov/exclusions/downloadables/YYMMEXCL.csv` | New exclusions added in a given month (`kind: "add"` or `"excl"`) |
| Monthly reinstatements | `https://oig.hhs.gov/exclusions/downloadables/YYMMREIN.csv` | Parties reinstated in a given month (`kind: "rein"`) |

All files share the exact 18-column CSV schema (`::oig-leie/COLUMNS`):
`LASTNAME`, `FIRSTNAME`, `MIDNAME`, `BUSNAME`, `GENERAL`, `SPECIALTY`, `UPIN`, `NPI`, `DOB`, `ADDRESS`, `CITY`, `STATE`, `ZIP`, `EXCLTYPE`, `EXCLDATE`, `REINDATE`, `WAIVERDATE`, `WVRSTATE`.

## Entry

| Field | Type | Meaning |
|---|---|---|
| `source` | `Str` | `"oig-leie"` |
| `kind` | `EntryKind` | `"individual"` or `"entity"` |
| `name` | `Str` | `"LASTNAME, FIRSTNAME MIDNAME"` for individuals, or `business-name` for entities |
| `last-name`, `first-name`, `middle-name` | `Str?` | Individual name columns (`null` for entities) |
| `business-name` | `Str?` | `BUSNAME` column |
| `general`, `specialty` | `Str?` | General provider category and specialty |
| `upin` | `Str?` | Legacy UPIN (`null` when blank or all zeros) |
| `npi` | `Str?` | 10-digit NPI (`"0000000000"` normalized to `null`) |
| `dob` | `Str?` | Date of birth normalized from `YYYYMMDD` to ISO `YYYY-MM-DD`, or `null` |
| `address`, `city`, `state`, `zip` | `Str?` | Street address, city, 2-letter state, and ZIP (`Str` preserves leading zeros) |
| `excl-type` | `Str?` | Statutory authority code (see `EXCLUSION_TYPES` and `describe-exclusion-type`) |
| `excl-date`, `rein-date`, `waiver-date` | `Str?` | Effective exclusion, reinstatement, and waiver dates normalized to ISO `YYYY-MM-DD` (`"00000000"` -> `null`) |
| `waiver-state` | `Str?` | 2-letter state associated with a waiver, or `null` |

## Functions

### `::oig-leie` — Fetching, parsing, and lookups

| Function / Item | Purpose |
|---|---|
| `fetch` | Download and parse `UPDATED.csv`, skipping download when `known-version` matches HEAD |
| `current-version` | Read `ETag` or `Last-Modified` via one HTTP HEAD request |
| `fetch-supplement` | Download and parse a monthly `add` (`YYMMEXCL.csv`) or `rein` (`YYMMREIN.csv`) supplement |
| `download-url`, `supplement-url` | Build resolved URLs for `UPDATED.csv` and monthly supplements |
| `parse`, `parse-csv`, `parse-row` | Pure RFC 4180 CSV parser and `Entry` normalizer |
| `parse-date`, `normalize-npi` | Pure `YYYYMMDD` -> `YYYY-MM-DD` and `"0000000000"` -> `null` normalizers |
| `describe-exclusion-type`, `EXCLUSION_TYPES` | Lookup statutory descriptions for `EXCLTYPE` codes (`1128a1`–`1128a4`, `1128b1`–`1128b16`, `1156`, `BRCH SA`, etc.) |
| `require-entries`, `version-of` | Guard against empty parses and extract version tokens from HEAD metadata |
| `fetch-with`, `fetch-supplement-with` | Injectable pure fetch orchestrators for testing |
| Types & constants | `Entry`, `EntryKind`, `SOURCE`, `LIST_NAME`, `BASE_URL`, `UPDATED_FILE`, `SEARCH_URL`, `COLUMNS`, `SUPPLEMENT_KINDS` |

### `::oig-leie::http` — Transport & errors

| Function / Item | Purpose |
|---|---|
| `request` | Low-level HTTP escape hatch with package `User-Agent` and typed `HttpError` |
| `head`, `get-text` | HEAD metadata lookup and UTF-8 download with Range-chunked fallback |
| `resolve`, `resolve-from` | Per-call `opts` / `oig-leie.base-url` / default settings resolution |
| `HttpError`, `http-error`, `redact-url` | Typed error with `HttpResponse -> HttpError` coercion and URL credential redaction |
| `header`, `retry-after`, `is-retryable`, `is-retryable-status` | Case-insensitive header lookup, `Retry-After` parsing, and retry classification |
| `body-text`, `is-size-limit-error`, `byte-ranges`, `too-large-message` | Body decoding and Range fallback helpers |

## Notes and limits

- **File size (~16 MB):** `UPDATED.csv` is close to Hot's default 16 MiB `http.max-response-bytes` limit. `get-text` automatically falls back to 8 MiB HTTP Range chunks if the response exceeds the limit and the server advertises `Accept-Ranges: bytes`; otherwise it returns an error advising to raise `http.max-response-bytes`.
- **Errors and retries:** Nothing is retried inside a run. Non-2xx responses return `Err(HttpError)` with `retry-after` parsed when present. Check `::oig-leie::http/is-retryable(result)` (true for 408, 429, 500, 502, 503, 504, and transient transport errors) and let a Hot schedule or handler `retry` policy reschedule.
- **Supplement retention:** HHS OIG retains only the previous 12 months of monthly supplement CSVs online; older months return HTTP 404.
- **Privacy Act:** SSNs and EINs are omitted from bulk CSV downloads; verify potential matches at `https://exclusions.oig.hhs.gov/`.

## License

Apache-2.0 - see [LICENSE](LICENSE)
