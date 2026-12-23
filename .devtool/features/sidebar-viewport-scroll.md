---
id: "sidebar-viewport-scroll"
status: "ops"
priority: "high"
assignee: null
epic: null
dueDate: null
created: "2026-09-30T10:22:00.000Z"
modified: "2026-11-23T22:50:55.550Z"
completedAt: null
labels: ["tui", "sidebar", "bug"]
order: "a1"
---
# Fix sidebar viewport scroll

## Symptom

`j`/`k` (and wheel) change the account/folder selection but the sidebar stays on the first screenful; rows below the viewport stay off-screen.

## Cause

`crates/imt-tui/src/ui/sidebar.rs` builds a Ratatui `List` of all rows and styles the selection in place, but does not use `ListState` / scroll offset. Paint always starts at row 0.

Same class of bug as done `message-list-scroll`.

## Suggested approach

- Mirror message list / other modals: `ListState` + `render_stateful_widget` + `highlight_style`.
- Persist `sidebar_offset` so `sidebar_target_at` hit-testing stays correct after scroll.
- Map account/folder cursor to a flat visible-row index for `select`.

## Acceptance criteria

- Given more accounts/folders than fit in the sidebar height, When selection moves past the bottom of the pane, Then the viewport scrolls so the selection stays visible.
- Given a non-zero sidebar scroll offset, When a sidebar row is clicked, Then the hit maps to the visible (offset) row, not the absolute row 0 mapping.
- Given selection near the top after scrolling down, When moving up, Then the viewport follows upward.

## Implementation notes

- `App.sidebar_offset` + stateful `List` in `ui/sidebar.rs` (`selected_row` flat index, `highlight_style`).
- `sidebar_target_at` skips rows before `sidebar_offset`; ignores bottom border / below-pane rows (same for `message_at_row`).
- `clamp_sidebar_offset` on tick refresh, collapse (`toggle_account_expanded` / ←), empty list.
- CHANGELOG Unreleased + DOCUMENTATION mouse note.
- Review follow-ups (2026-11-23): stale Acc1 row assertion (sample folder count), offset clamp, pane-bottom hit-test, `TestBackend` viewport-follow + `selected_row` unit tests.

## Out of scope

- Changing sidebar navigation / debounce behavior.
- Virtualizing beyond what Ratatui ListState already does.

## Tests

- Name: scrolled_sidebar_first_visible_row_maps_to_offset_target  
  Given: sidebar with sidebar_offset past 0  
  When: sidebar_target_at is asked for the first inner row  
  Then: it returns the target at that offset (not always Account(0))

- Name: scrolled_sidebar_border_row_still_maps_to_nothing  
  Given: sidebar with a non-zero scroll offset  
  When: sidebar_target_at is asked for the top border row  
  Then: it returns None

- Name: sidebar_bottom_border_does_not_map_to_a_row / list_bottom_border_does_not_map_to_a_message  
  Given: short pane height  
  When: hit-testing the bottom border  
  Then: None

- Name: collapsing_account_clamps_sidebar_offset  
  Given: large sidebar_offset on expanded account 0  
  When: account collapses  
  Then: offset fits remaining flat rows

- Name: selected_row_maps_account_header_and_folder / render_scrolls_viewport_to_keep_selection_visible  
  Given: short TestBackend sidebar  
  When: selection is past the first screen then moved to the header  
  Then: offset advances then returns to 0