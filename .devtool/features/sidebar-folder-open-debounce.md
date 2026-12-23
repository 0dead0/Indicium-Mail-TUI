---
id: "sidebar-folder-open-debounce"
status: "review"
priority: "medium"
assignee: null
epic: null
dueDate: null
created: "2026-09-29T23:10:20.000Z"
modified: "2026-11-26T13:52:52.209Z"
completedAt: null
labels: ["tui", "performance", "sidebar"]
order: "a0"
---
# User can skim folders without lag from eager open

## Story

As a user navigating the sidebar with ↑/↓  
I want the cursor to move immediately while folder open (message list / stale sync) waits until I pause  
so that skimming folders stays responsive and does not queue work for every folder I pass.

## Acceptance criteria

- Given sidebar focus, When ↑/↓, Then highlight moves immediately without waiting for open work.
- Given rapid ↑/↓ across folders, When keys stop and debounce elapses, Then only the final folder is opened (list + body/thread).
- Given rapid ↑/↓ across stale folders, When keys stop on one stale folder, Then only that folder gets a sync request (no sync for intermediates).
- Given click (or Enter into list) on a folder, When that happens, Then open runs immediately (no debounce wait).
- Given a fresh (already synced) folder after settle, When open runs, Then messages load and no sync is requested.

## Suggested approach

- Debounce `open_selected_folder` (~150–300 ms) after sidebar cursor moves; keep index updates synchronous.
- Immediate open on mouse click / Enter focusing the list.
- Optionally defer thread-size work until settle (same gate as open).

## Implementation notes

- `FOLDER_OPEN_DEBOUNCE_TICKS = 1` (~250 ms); `folder_open_after_tick` + `schedule_open_selected_folder` / `maybe_open_pending_folder` in `tick`.
- Sidebar ↑/↓ and account cycle schedule; click / Enter / → / Tab into list flush via `open_selected_folder`.
- Tests: `app::folder_open_debounce_tests` (6 cases). `./manage.sh test -p imt-tui --lib` green.
- Still needed for review: CHANGELOG / UX docs if desired.

## Context

Today every `sidebar_up` / `sidebar_down` calls `open_selected_folder` (clone/sort list, `refresh_body`/`thread`, and `SyncFolder` if stale). Related done: `sync-inbox-first-on-demand`.

## Tests

- Name: rapid_sidebar_moves_do_not_open_intermediate_folders  
  Given: sidebar focus with several folders under one account  
  When: ↑/↓ rapidly lands on a later folder before debounce elapses  
  Then: message list still shows the folder that was open before the burst

- Name: settle_after_sidebar_burst_opens_final_folder  
  Given: sidebar focus after a rapid ↑/↓ burst ending on Folder B  
  When: debounce elapses with no further move  
  Then: message list shows Folder B

- Name: rapid_moves_do_not_sync_intermediate_stale_folders  
  Given: several stale folders in the sidebar  
  When: ↑/↓ rapidly passes them and stops on one stale folder, then debounce elapses  
  Then: only that final folder gets a sync request

- Name: click_opens_folder_immediately  
  Given: sidebar with another folder not currently open  
  When: that folder is clicked  
  Then: its message list is loaded without waiting for debounce

- Name: enter_opens_pending_folder_immediately  
  Given: sidebar on a folder with a pending debounced open  
  When: Enter focuses the message list  
  Then: that folder opens immediately

- Name: settle_on_fresh_folder_loads_without_sync  
  Given: a non-stale folder and a pending debounced open for it  
  When: debounce elapses  
  Then: messages load and no sync is requested