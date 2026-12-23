---
id: "filter-local-mail-by-date"
status: "ops"
priority: "medium"
assignee: null
epic: null
dueDate: null
created: "2026-11-23T18:05:57.000Z"
modified: "2026-11-25T23:01:32.399Z"
completedAt: null
labels: ["search", "store", "mcp", "tui"]
order: "a2"
---
# User can filter local mail according to date (before and after)

## Story

As a mail user  
I want to narrow search with date bounds in the existing search box  
so that I can find messages in a time window without leaving `/` search.

## Scope (v1 — local cache)

- Filter **already synced / cached** messages only (SQLite), not IMAP server SEARCH yet.
- Date field: IMAP **INTERNALDATE** (`messages.internal_date`) — mailbox arrival time on the server, not local download time and not necessarily the `Date:` header.
- Query-style operators in the same search string as today:
  - `after:…` / `before:…`
  - Absolute: `YYYY-MM-DD`
  - Relative v1 grammar: `today`, `yesterday`, `Nd` (N whole days before start of local today, e.g. `7d`).
- **Bounds (Gmail-like):** `after` = `internal_date >=` start of that local calendar day; `before` = `internal_date <` start of that local calendar day (strictly lesser; that day itself excluded).
- **Timezone:** interpret calendar days in the **user’s local** timezone (not UTC-only).
- **Bad / unparseable tokens:** **ignore** the operator token (do not fail the whole search; do not treat as FTS if it was recognized as an operator form — drop it).
- **Duplicate operators:** **last wins** (later `after:` / `before:` overrides earlier of the same kind).
- Remaining tokens stay **FTS5 full-text** (subject/body/from as today).
- **Parse operators before FTS escaping** (current `escape_fts_query` quotes all tokens and would break `after:`).
- Date-only query (operators, no text) must work: skip FTS `MATCH`, filter by date alone.
- Surfaces that reuse search should accept the same string (TUI `/`, MCP `search` `query`) so TUI and agents stay aligned.
- Keep public contract string-based so a later IMAP SEARCH backend can sit behind the same query without forcing structured MCP date args.

## Out of scope (later)

- IMAP `SEARCH SINCE` / `BEFORE` for mail not yet in the local cache (hydrate/merge path).
- Structured UI date pickers / separate `after`/`before` form fields (query tokens preferred for TUI).
- Filtering on header `Date:` instead of INTERNALDATE.
- Cross-folder IMAP SEARCH policy (local search already spans cache as today).

## Design notes (from discussion)

- **Structured vs query:** structured = separate date controls + API args; query = one string with operators. Chose **query** because `/` search already exists; `after:` / `before:` extends it naturally.
- **Upgrade path:** stable query language + result shape; v1 documents “local cache”. Later adapter can map `after`/`before` to IMAP INTERNALDATE criteria, merge/hydrate UIDs into the store, and keep the same UX. Full-text will likely stay hybrid (local FTS ≠ IMAP TEXT) even when dates go server-side.
- Index: existing `(folder_id, internal_date DESC)`; consider `(account_id, internal_date DESC)` if account-scoped date-heavy queries need it.

## Locked decisions

| Topic | Decision |
|-------|----------|
| `after` | `>=` start of that local day |
| `before` | `<` start of that local day (Gmail-like) |
| Timezone | Local time |
| Bad token | Ignore |
| Absolute dates | `YYYY-MM-DD` |
| Relative dates | `today`, `yesterday`, `Nd` |
| Duplicate `after`/`before` | Last wins |

## Acceptance criteria

- Given cached messages spanning several days, When search is `after:YYYY-MM-DD`, Then only messages with `internal_date >=` start of that **local** calendar day are returned.
- Given cached messages spanning several days, When search is `before:YYYY-MM-DD`, Then only messages with `internal_date <` start of that **local** calendar day are returned.
- Given both operators, When search is `after:… before:…`, Then results fall in the intersection of both bounds.
- Given operators plus text, When search is `invoice after:YYYY-MM-DD`, Then FTS matches `invoice` and the date filter still applies.
- Given operators only, When search is `after:YYYY-MM-DD` with no other terms, Then results are date-filtered without requiring FTS text match.
- Given a normal text search with no date tokens, When the user searches, Then behavior matches today’s FTS search (no regression).
- Given an unparseable operator value (e.g. `after:nope`), When search runs, Then that token is ignored and the rest of the query still runs.
- Given duplicate operators (e.g. two `after:` values), When search runs, Then the last one of each kind wins.
- Given a relative form supported in v1 (e.g. `after:7d` / `yesterday` as implemented), When search runs, Then bounds match the same local-day `>=` / `<` rules.

## Implementation

- `imt_core::parse_search_query` / `matches_date_bounds` / `matches_search_text` / `is_empty_search` — shared parse + token-AND text match (local midnight, relative `today`/`yesterday`/`Nd`).
- `SearchRepo::query` — FTS + date bounds via QueryBuilder; date-only skips FTS; effective-empty (e.g. `after:nope`) returns no rows (TUI `/` still shows full scoped corpus).
- TUI `DataSource::search` (live snapshot + in-memory mock) applies the same parse/bounds/token-AND.
- MCP `search` unchanged API (same `query` string); docs updated.
- Docs: README, MCP_DOCUMENTATION, CHANGELOG.
- Follow-up: MCP `tools/list` discovery text for `search` / `query` now documents `after:` / `before:` (agents were missing them from truncated schema-only discovery).
- Review follow-up (2026-11-23): align in-memory/snapshot text match with FTS multi-token AND; ignored-only date tokens no longer yield empty results.
- Review follow-up (2026-11-25): harden `Nd` with `try_days`/`checked_sub_signed` (no panic); require `d` suffix; local midnight via `.earliest()`; MCP `search` `date` = INTERNALDATE like `list_messages`.
- Review follow-up (Bugbot): list column = INTERNALDATE; spaced `after: YYYY-MM-DD`; store/MCP effective-empty → `[]` (TUI still full corpus); docs: TUI text ≠ FTS body (3A).

## Tests

Name: after_includes_start_of_local_day  
Given: cached messages just before and on/after a local calendar day’s start  
When: search is after:YYYY-MM-DD for that day  
Then: only messages with internal_date >= that local midnight are returned

Name: before_excludes_that_local_day  
Given: cached messages on a local day and earlier  
When: search is before:YYYY-MM-DD for that day  
Then: only messages with internal_date < that local midnight are returned

Name: after_and_before_intersect  
Given: cached messages inside and outside a local date window  
When: search is after:START before:END  
Then: only messages in [START, END) local midnights are returned

Name: text_plus_after_applies_both  
Given: FTS hits and misses across dates  
When: search is invoice after:YYYY-MM-DD  
Then: only FTS hits that also satisfy after are returned

Name: plain_text_search_unchanged  
Given: searchable cached messages  
When: search has no date tokens  
Then: FTS behavior matches prior

Name: bad_after_token_ignored  
Given: query with after:nope plus text  
When: search runs  
Then: bad token ignored; remaining query runs

Name: duplicate_after_last_wins  
Given: two after: values  
When: search runs  
Then: last after: wins

Name: relative_after_uses_local_day_rules  
Given: messages around today  
When: after:7d  
Then: local-day >= rules apply

Name: search_after_filters_by_local_internal_date (TUI mock)  
Given: in-memory messages straddling a local day  
When: search after:YYYY-MM-DD  
Then: only on-or-after message returned

Name: huge_relative_days_are_ignored_without_panic  
Given: after:999999999d plus text  
When: parse runs  
Then: no panic; after unbound; text kept

Name: bare_digits_without_d_suffix_are_ignored  
Given: after:7  
When: parse runs  
Then: empty search (token ignored)

Name: before_yesterday_uses_local_day_start / after_today_uses_local_day_start / operator_prefix_is_case_insensitive  
Given: relative or AFTER: absolute forms  
When: parse runs  
Then: local-day bounds match
)