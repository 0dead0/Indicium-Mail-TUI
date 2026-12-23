---
id: "mcp-sync-folder"
status: "ops"
priority: "medium"
assignee: null
epic: null
dueDate: null
created: "2026-11-25T23:15:38.000Z"
modified: "2026-11-26T00:19:49.795Z"
completedAt: null
labels: ["mcp", "sync"]
order: "Zz"
---
# Agent can sync a folder via MCP

## Story

As an agent using Indicium Mail MCP  
I want to call `sync_folder` for an account Inbox (or other folder)  
so that triage/search runs against freshly synced cache, not a stale local DB.

## MVP scope

- Wire the already-advertised MCP tool `sync_folder` to `SyncEngine::sync_folder`.
- Params: `account_id`, `folder_id` (UUIDs); folder must belong to that account.
- Return a short success string; surface engine errors.

## Out of scope

- Sync-all / multi-folder sync in one call.
- Background (`sync_folder_background`) priority via MCP.

## Acceptance criteria

- Given valid `account_id` + `folder_id` for that account, When `tools/call` `sync_folder` runs, Then the engine syncs that folder and the tool returns success (not `unknown tool`).
- Given missing/invalid UUIDs, When the tool is called, Then it returns a clear parameter error.
- Given a `folder_id` that belongs to another account, When the tool is called, Then it errors without syncing on the wrong account worker.

## Suggested approach

- Add `tools/sync.rs` handler; dispatch arm in `server.rs` (schema already in `all_tools()`).
- Validate folder ownership via `FolderRepo` before `engine.sync_folder`.
- Given/When/Then unit tests for parse + ownership gate (injectable sync).
- Docs: `MCP_DOCUMENTATION.md`, `CHANGELOG.md`, indicium-mail skill tool table.

## Implementation notes

- `crates/imt-mcp/src/tools/sync.rs`: parse args, ownership check via `FolderRepo`, then `SyncEngine::sync_folder`.
- Dispatch arm added in `server.rs` (schema was already in `all_tools()`).
- Docs: `MCP_DOCUMENTATION.md`, `CHANGELOG.md`, `.claude/skills/indicium-mail/SKILL.md`.
- Tests: parse + ownership gate (Given/When/Then); `cargo test -p imt-mcp` green.
- Review fixes: MCP maps `StoreError::NotFound` → `folder_id not found` (lookup + engine TOCTOU); docs note ~45s job timeout; `ensure_folder_owned_by` in engine + `imap_ops::sync_folder`. `SyncFolderOutcome::SkippedNonSelectable` → MCP `"Folder skipped (not selectable)"`.

## Tests

Name: parse_sync_folder_args_accepts_valid_uuids  
Given: valid account_id and folder_id  
When: args are parsed  
Then: typed ids match

Name: parse_sync_folder_args_rejects_missing_folder_id  
Given: only account_id  
When: args are parsed  
Then: clear folder_id error

Name: parse_sync_folder_args_rejects_invalid_account_uuid  
Given: invalid account_id  
When: args are parsed  
Then: UUID error mentioning account_id

Name: sync_folder_with_runs_sync_when_folder_belongs_to_account  
Given: folder owned by the given account  
When: sync_folder_with runs  
Then: sync once + `"Folder synced"`

Name: sync_folder_with_rejects_folder_from_other_account  
Given: folder belongs to a different account  
When: sync_folder_with runs  
Then: no sync + ownership error

Name: account_id_from_folder_get_maps_not_found  
Given: StoreError::NotFound  
When: mapped for MCP  
Then: `folder_id not found`

Name: ensure_folder_owned_by_rejects_other_account  
Given: folder account ≠ requested account  
When: ensure_folder_owned_by  
Then: ownership error

Name: map_sync_folder_engine_error_maps_store_not_found  
Given: SyncError::Store(NotFound)  
When: mapped for MCP  
Then: `folder_id not found`

Name: sync_folder_with_reports_non_selectable_skip  
Given: SyncFolderOutcome::SkippedNonSelectable  
When: sync_folder_with runs  
Then: `"Folder skipped (not selectable)"`