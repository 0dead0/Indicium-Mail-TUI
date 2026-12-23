---
id: "unmark-message-as-spam"
status: "backlog"
priority: "medium"
assignee: null
epic: null
dueDate: null
created: "2026-11-25T22:26:00.000Z"
modified: "2026-11-25T22:26:00.000Z"
labels: ["tui", "mcp", "spam"]
order: "a8"
---
# Actor can mark a message as not spam

## Story

As a mail user  
I want to clear the spam label and return a message to Inbox  
so that a false-positive Junk triage can be undone without leaving `$Junk` set.

## Scope

- Clear IMAP `$Junk` and move the message to **Inbox** (`FolderRole::Inbox`).
- Expose in **TUI** (key / action; document in help) and **MCP** (`mark_as_not_spam` or equivalent).
- Errors explicitly when Inbox is missing (mirror mark-as-spam / Junk).

## Out of scope

- Provider “report not spam” APIs beyond flag + move.
- Auto-learning / similarity filters.
- Restoring the *previous* folder if it was not Inbox (v1 = Inbox only).

## Context (already in code)

- `DataSource::mark_as_not_spam` exists on in-memory + `SyncDataSource` (clear `$Junk`, move to Inbox; unit tests present).
- **Not** wired to keymap / menus / MCP `tools/list` yet — that is this card.

## Acceptance criteria

- Given a message in Junk with `$Junk`, When the user runs not-spam (TUI), Then `$Junk` is cleared and the message is in Inbox.
- Given the same message, When an MCP agent calls the not-spam tool, Then the same outcome occurs.
- Given help / MCP discovery, When listed, Then not-spam is documented alongside mark-as-spam.
- Given no Inbox folder, When not-spam is invoked, Then an explicit error is returned and the message is not silently dropped.

## Suggested approach

- Wire existing `mark_as_not_spam` to TUI `KeyAction` + keymap (pick a key that does not collide with `S` / `s`).
- Add MCP tool next to `mark_as_spam`; update `MCP_DOCUMENTATION.md`, skill, CHANGELOG.
- Align SyncDataSource enqueue order with mark-as-spam (SetFlag before local mutation / closed-channel safety) if not already.
