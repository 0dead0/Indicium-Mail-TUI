---
id: "mark-message-as-spam"
status: "review"
priority: "medium"
assignee: null
epic: null
dueDate: null
created: "2026-09-30T09:25:35.000Z"
modified: "2026-09-30T11:10:00.000Z"
labels: ["tui", "mcp", "spam"]
order: "a3"
---
# Actor can mark a message as spam

## Story

As a mail user  
I want to mark a message as spam with a single action  
so that it leaves my inbox triage path and is labeled for later spam handling.

## MVP scope

- New **spam** flag on the message (distinct from star / `\Flagged`). Prefer IMAP custom keyword (e.g. `$Junk` / `SPAM`) via existing `Flag::Custom`, persisted and round-tripped like other flags.
- Action sets that flag **and** moves the message to **Trash** (same destination path as delete for now).
- Shortcut: **`S` (Shift+S)** in the main mail view. Plain `s` stays star.
- Expose via TUI (and MCP if write tools are updated in the same slice).

## Out of scope (later)

- Similarity / learning filter for future messages.
- Moving to Junk instead of Trash (folder destination may change once spam pipeline exists).
- Provider-specific “report spam” APIs beyond flag + move.

## Acceptance criteria

- Given a selected message that is not spam, When the user presses `S`, Then the message gets the spam flag and is moved to Trash.
- Given help / key hints for the main view, When they are shown, Then `S` is documented as mark as spam (and `s` remains star).
- Given a message marked as spam (even after the move), When flags are read from store/sync, Then the spam flag is present and distinguishable from `\Flagged`.
- Given no Trash folder, When mark-as-spam is invoked, Then behavior matches delete’s explicit error (no silent drop).

## Suggested approach

- Reuse delete/move-to-Trash path; add `set_flag` (or equivalent) for the spam custom flag before/with the move.
- Wire `KeyAction` + keymap `Char('S')`; menu entry if other triage actions are menu-backed.
- Tests in Given/When/Then style for flag + trash move and keymap binding.

## Implementation notes

- Spam keyword: `$Junk` via `Flag::spam()` / `Message::is_spam()`.
- TUI: `KeyAction::MarkAsSpam` on `S`; help overlay + README.
- `DataSource::mark_as_spam` on in-memory + `SyncDataSource` (SetFlag then move to Trash).
- MCP: `mark_as_spam` tool.
- Shared `trash_for` helper on both data sources.
- Docs: CHANGELOG, DOCUMENTATION, MCP_DOCUMENTATION, indicium-mail skill.

## Tests

Name: shift_s_maps_to_mark_as_spam  
Given: main mail view keymap  
When: `S` is pressed  
Then: MarkAsSpam action is produced

Name: lowercase_s_still_toggles_star  
Given: main mail view keymap  
When: `s` is pressed  
Then: ToggleFlag (star) is produced, not MarkAsSpam

Name: mark_as_spam_sets_spam_flag_and_moves_to_trash  
Given: a selected inbox message and a Trash folder  
When: mark as spam runs  
Then: the message has the spam flag and lives in Trash

Name: mark_as_spam_spam_flag_is_not_star  
Given: a message marked as spam  
When: its flags are read  
Then: spam is set and `\Flagged` is unchanged (not implied)

Name: mark_as_spam_without_trash_errors_like_delete  
Given: an account with no Trash folder  
When: mark as spam runs  
Then: an explicit error is returned and the message is not dropped silently
