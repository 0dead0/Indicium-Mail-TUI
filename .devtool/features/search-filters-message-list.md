---
id: "search-filters-message-list"
status: "ops"
priority: "medium"
assignee: null
epic: null
dueDate: null
created: "2026-11-23T18:25:00.000Z"
modified: "2026-11-25T23:28:07.042Z"
completedAt: null
labels: ["tui", "search", "ux"]
order: "a3"
---
# User can browse only messages matching the active search

## Story

As a mail user  
I want `/` search to filter the message list to matching messages  
so that I can move among hits while searching, not only after Enter.

## Problem (today — resolved)

- Search used to jump on Enter then browse the full folder; list now filters to hits.
- While still typing in search mode, only Enter/Esc were special — arrows now move the selection without leaving search (`j`/`k` still type into the query).
- Overlay used to show a global hit count against a folder-only list — count is now the visible list; scope follows the sidebar.

## Scope

- While a search is active, the **message list shows only matching messages**.
- Scope follows the sidebar: **folder selected** → that folder only; **account header selected** → all folders of that account (combined list, folder label on rows, title names the account).
- Opening a hit from an account-wide list switches the sidebar to that message’s folder and opens the reader.
- In `Mode::Search`, **↑/↓** (and PgUp/PgDn) move selection among filtered rows; query unchanged; stay in search mode.
- After Enter (filter kept, Normal mode), `j`/`k` and arrows navigate the filtered list as usual.
- Esc clears search and restores the full corpus for the current sidebar scope (folder or account).
- Reuse shared search matching (including `after:` / `before:`).

## Out of scope (unless pulled in)

- Separate search-results pane or global cross-account browser.
- Changing MCP `search` API (optional `account_id` stays; no TUI `folder_id` on MCP yet).
- IMAP server-side search.
- Making `j`/`k` navigate during search (would conflict with typing).

## Acceptance criteria

- Given a folder with mixed matching and non-matching messages, When the user runs `/` with a query that matches a subset, Then the list shows only those matches.
- Given the sidebar on a folder and a hit only in another folder, When searching, Then the list and match count stay empty for that folder.
- Given the sidebar on an account header, When searching, Then hits from all that account’s folders appear, with a folder label and an account-wide list title.
- Given an account-wide hit selected, When the user opens it, Then the sidebar switches to that message’s folder and the reader opens.
- Given search mode still open with matches, When the user presses ↑/↓, Then selection moves among visible hits and search mode stays active.
- Given an active filter after Enter, When the user presses `j`/`k` (or up/down), Then selection moves only among visible (matching) rows.
- Given an active filtered search, When the user clears search / cancels (Esc), Then the full corpus for the current sidebar scope is shown again.
- Given date (or text) operators from the shared search parser, When used in `/` search, Then list filtering uses the same match rules.

## Related

- `filter-local-mail-by-date` — query operators; this card is list UX.

## Implementation

- `App.all_messages` = scoped corpus (folder or account); `App.messages` = visible (filtered) list.
- `scoped_messages` / `reload_message_corpus`: folder → that folder; `sidebar_on_account` → concat + sort by `internal_date`.
- `apply_message_filter`: empty query or effective-empty parse → full corpus; else local text/date match on corpus (not global `data.search`); keeps selection by message id when still visible.
- Account-wide rows: `list_folder_label` → `[Folder]` subject prefix; `list_pane_title` → `{account} — all folders`.
- Landing on account header (keyboard / `←` / mouse) calls `refresh_messages()` immediately.
- `open_message` / list mouse click: if account-scoped (or folder mismatch), `select_sidebar_folder` then refresh, keep selection, open reader.
- Empty filtered list UI: `(no matches)` when `message_filter_active()`.
- Live update while typing in `Mode::Search`; Enter → Normal (keep filter); Esc in Search or on list with kept filter → clear; Esc from Reader → list first (filter kept until next Esc).
- `/` reopens Search with the current query (refine); does not wipe a kept filter.
- Normal-mode status shows `[filter: …] Esc clear / refine` while a filter is active.
- `map_search`: Up/Down/PageUp/PageDown → list nav; `move_up`/`move_down`/`page` handle `Mode::Search` regardless of pane focus.
- Tick compares `scoped_messages()` then re-applies filter (preserves selection id when possible).
- Search overlay: `messages.len()` + `Enter: keep filter  Esc: clear`.

## Tests

`search_list_filter_tests` in `app.rs`: filters list; j/k among filtered after Enter; Esc restores folder/account corpora; Esc after Enter clears kept filter; `/` prefills kept query; selection kept when still matching; account-header land loads corpus; `after:` filters list; empty query full list; no matches empty + filter active; Enter keeps filter; arrows while search mode active; overlay scoped (not global); `after:nope` alone keeps full list; multi-token AND; folder ignores other-folder hits; account includes all folders; folder label; list title; keyboard + mouse open switches folder; tick keeps account corpus; filter re-apply keeps nearby selection.
`keymap`: search mode arrows map to Up/Down.