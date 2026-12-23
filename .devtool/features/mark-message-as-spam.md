---
id: "mark-message-as-spam"
status: "ops"
priority: "medium"
assignee: null
epic: null
dueDate: null
created: "2026-09-30T09:25:35.000Z"
modified: "2026-11-25T17:30:00.000Z"
completedAt: null
labels: ["tui", "mcp", "spam"]
order: "a0"
---
# Actor can mark a message as spam

## Story

As a mail user  
I want to mark a message as spam with a single action  
so that it leaves my inbox triage path and is labeled for later spam handling.

## MVP scope

- New **spam** flag on the message (distinct from star / `\Flagged`). Prefer IMAP custom keyword (e.g. `$Junk` / `SPAM`) via existing `Flag::Custom`, persisted and round-tripped like other flags.
- Action sets that flag **and** moves the message to **Junk/Spam** (`FolderRole::Junk`).
- Shortcut: **`S` (Shift+S)** in the main mail view. Plain `s` stays star.
- Expose via TUI (and MCP if write tools are updated in the same slice).

## Out of scope (later)

- Similarity / learning filter for future messages.
- Provider-specific “report spam” APIs beyond flag + move.
- Falling back to Trash when Junk is missing.

## Acceptance criteria

- Given a selected message that is not spam, When the user presses `S`, Then the message gets the spam flag and is moved to Junk.
- Given help / key hints for the main view, When they are shown, Then `S` is documented as mark as spam (and `s` remains star).
- Given a message marked as spam (even after the move), When flags are read from store/sync, Then the spam flag is present and distinguishable from `\Flagged`.
- Given no Junk folder, When mark-as-spam is invoked, Then an explicit error is returned and the message is not dropped silently.

## Suggested approach

- Resolve Junk via `folder_role_for(..., FolderRole::Junk)`; set spam flag then move.
- Wire `KeyAction` + keymap `Char('S')`; menu entry if other triage actions are menu-backed.
- Tests in Given/When/Then style for flag + Junk move and keymap binding.

## Implementation notes

- Spam keyword: `$Junk` via `Flag::spam()` / `Message::is_spam()`.
- TUI: `KeyAction::MarkAsSpam` on `S`; help overlay + README.
- `DataSource::mark_as_spam` on in-memory + `SyncDataSource` (SetFlag then move to Junk).
- MCP: `mark_as_spam` tool moves to Junk (aligned with TUI; was Trash — fixed 2026-11-23).
- Docs: CHANGELOG, DOCUMENTATION, MCP_DOCUMENTATION, indicium-mail skill.
- Departure from original MVP: destination is Junk, not Trash (product decision).
- Review follow-up (2026-11-25): MCP clears `$Junk` best-effort if move fails after set; `SyncDataSource` enqueues SetFlag before local mutation (closed channel does not leave a local spam flag); SyncDataSource + sequence unit tests added; MCP docs error text fixed (Junk, not Trash).

## Tests

Name: shift_s_maps_to_mark_as_spam  
Given: main mail view keymap  
When: `S` is pressed  
Then: MarkAsSpam action is produced

Name: lowercase_s_still_toggles_star  
Given: main mail view keymap  
When: `s` is pressed  
Then: ToggleFlag (star) is produced, not MarkAsSpam

Name: mark_as_spam_sets_spam_flag_and_moves_to_junk  
Given: a selected inbox message and a Junk folder  
When: mark as spam runs  
Then: the message has the spam flag and lives in Junk

Name: mark_as_spam_spam_flag_is_not_star  
Given: a message marked as spam  
When: its flags are read  
Then: spam is set and `\Flagged` is unchanged (not implied)

Name: mark_as_spam_without_junk_errors  
Given: an account with no Junk folder  
When: mark as spam runs  
Then: an explicit error is returned and the message is not dropped silently

Name: mark_as_spam_sequence_clears_flag_when_move_fails  
Given: set `$Junk` succeeded and move to Junk fails  
When: MCP mark-as-spam sequence runs  
Then: `$Junk` is cleared and an error is returned

Name: mark_as_spam_queues_set_flag_then_move  
Given: SyncDataSource with inbox + Junk  
When: mark as spam runs  
Then: SetFlag then Move are queued in that order

Name: mark_as_spam_closed_channel_does_not_leave_local_spam_flag  
Given: SyncDataSource with a closed engine channel  
When: mark as spam runs  
Then: error is returned and the local message is not left with `$Junk`