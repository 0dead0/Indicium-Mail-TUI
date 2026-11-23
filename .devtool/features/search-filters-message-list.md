---
id: "search-filters-message-list"
status: "review"
priority: "medium"
assignee: null
epic: null
dueDate: null
created: "2026-11-23T18:25:00.000Z"
modified: "2026-11-23T18:47:00.000Z"
labels: ["tui", "search", "ux"]
order: "a5"
---
# User can browse only messages matching the active search

## Story

As a mail user  
I want `/` search to filter the message list to matching messages  
so that `j`/`k` (and arrows) move only through hits, not the full folder.

## Problem (today)

- Search builds a match set and shows a count; **Enter** jumps to the first hit in the current folder list, then exits search mode.
- The list still shows the whole folder; there is no next/prev-match navigation — `j`/`k` walk every message.

## Scope

- While a search is active (query non-empty / search mode or “filtered list” state as implemented), the **message list shows only matching messages**.
- Navigation (`j`/`k`, arrows, page, top/bottom) operates on that **filtered** list only.
- Clearing search / Esc restores the full folder list (and selection behavior as defined at implement time).
- Reuse existing search matching (including `after:` / `before:` from `filter-local-mail-by-date`).
- Status/help should make filtered vs full list obvious enough to use.

## Out of scope (unless pulled in)

- Separate search-results pane or global cross-folder result browser.
- Changing MCP `search` API (TUI list filtering only).
- IMAP server-side search.

## Acceptance criteria

- Given a folder with mixed matching and non-matching messages, When the user runs `/` with a query that matches a subset, Then the list shows only those matches.
- Given an active filtered search, When the user presses `j`/`k` (or up/down), Then selection moves only among visible (matching) rows.
- Given an active filtered search, When the user clears search / cancels (Esc or equivalent), Then the full folder list is shown again.
- Given date (or text) operators from the shared search parser, When used in `/` search, Then list filtering uses the same match rules.

## Related

- `filter-local-mail-by-date` — query operators; this card is list UX.

## Implementation

- `App.all_messages` = full folder; `App.messages` = visible (filtered) list.
- `apply_message_filter`: empty query → full list; else `data.search` ∩ current folder.
- Live update while typing in `Mode::Search`; Enter → Normal (keep filter); Esc → clear query + full list.
- Sync/tick updates `all_messages` then re-applies filter (preserves selection id when possible).

## Tests

`search_list_filter_tests` in `app.rs`: filters list; j/k among filtered; Esc restores; empty query full list; no matches empty; Enter keeps filter.
