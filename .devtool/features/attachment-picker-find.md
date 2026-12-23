---
id: "attachment-picker-find"
status: "backlog"
priority: "medium"
assignee: null
epic: null
dueDate: null
created: "2026-11-26T00:34:29.000Z"
modified: "2026-11-26T00:34:29.000Z"
labels: ["tui", "compose", "attachments", "ux"]
order: "a9"
---
# User can quickly find a file when choosing an attachment

## Story

As a mail user attaching a file  
I want to jump by typed prefix or filter with `/` search in the file picker  
so that I can reach the right file without scrolling a long directory listing.

## Scope

- In the attachment / file-picker UI:
  - **Prefix jump:** typing letters moves the cursor to the next visible entry whose name starts with the typed sequence (files and directories).
  - **`/` search:** `/` opens search in the same spirit as the main message-list `/` — query filters by **file and directory names**; navigation among matches; Esc clears / exits search.
- Behavior should feel consistent with the main panel’s search UX where it makes sense (Enter / Esc / refine), without importing mail-specific operators (`after:` / FTS).

## Out of scope

- Full-text search inside file contents.
- Fuzzy ranking beyond simple name match (unless needed for usable filter).
- Changing how attachments are attached once a path is chosen.
- MCP / non-TUI file picking.

## Acceptance criteria

- Given the file picker open on a directory with mixed names, When the user types a letter sequence, Then the cursor moves to an entry whose name starts with that sequence (case rules documented / consistent with OS listing).
- Given no entry matches the typed prefix, When typing continues, Then selection stays put (or follows a documented fallback) and does not crash.
- Given the file picker open, When the user presses `/` and enters a query matching a subset of names, Then only matching files/directories are shown (or highlighted/navigable as in message `/` filter).
- Given an active picker search, When the user presses Esc, Then search clears and the full directory listing is restored.
- Given help / key hints for the picker, When shown, Then prefix jump and `/` search are documented.

## Suggested approach

- Reuse or mirror message-list search mode patterns (`Mode::Search`-style overlay, filter on visible rows) scoped to picker entries’ display names.
- Prefix jump: accumulate a short typeahead buffer with timeout reset (common file-manager pattern); match against current listing sort order.
- Tests in Given/When/Then for prefix jump, `/` filter, Esc clear, and empty-match behavior.
