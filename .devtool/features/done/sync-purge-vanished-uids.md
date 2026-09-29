---
id: "sync-purge-vanished-uids"
status: "done"
priority: "high"
assignee: null
epic: null
dueDate: null
created: "2026-09-29T22:41:03.000Z"
modified: "2026-09-29T23:05:52.914Z"
completedAt: "2026-09-29T23:05:52.914Z"
labels: ["sync", "imap", "correctness"]
order: "Zx"
---
# User sees only messages that still exist on the server

## Story

As a user who also uses webmail or another IMAP client  
I want messages I delete or move elsewhere to disappear from IMT after sync  
so that the message list is not full of stale envelopes that fail to open (`Fetch body failed: uid … not found`).

## Context

- Today envelope sync / IDLE never remove local rows when a UID vanishes on the server (`DOCUMENTATION.md`: sync paths do not purge vanished messages).
- Opening such a ghost triggers `ImapBackend::fetch_body` → empty `UID FETCH` → toast `Fetch body failed: net: protocol error: uid N not found`.
- Related done work: `sync-recent-uid-window`, `sync-uid-backfill`, `sync-refresh-current-folder` (incremental / windowed fetch only adds or updates; no reconcile-delete).
- `keep_on_server=false` intentionally deletes the server copy after a successful body download and **keeps** the local row — purge must not wipe those local-only archives.

## Product choices (v1)

- **When to reconcile:** on folder envelope sync (connect inbox, on-demand open, current-folder refresh / IDLE re-sync). Optional: also drop the local row when `fetch_body` gets empty FETCH (immediate UX fix for the open path).
- **What to remove:** local messages whose UID is absent from the server mailbox for that folder, **except** rows that are local-only archives: account `keep_on_server == false` **and** `has_body` (body already downloaded).
- **Scope of UID set:** reconcile within the UIDs IMT already stores for that folder (or the synced window / known range) — do not require a full-history `UID SEARCH 1:*` dump on huge Gmail folders if a cheaper check exists; document the chosen IMAP strategy on the card when implementing.
- **UI:** emit list/count updates so sidebar totals and the message list drop ghosts without restart.

## Acceptance criteria

- Given a message envelope exists locally and the same UID was deleted/moved on the server (other client), When that folder syncs, Then the local row is removed and no longer appears in the list or counts.
- Given the user opens a vanished UID before the next sync, When `fetch_body` returns empty, Then the client either removes/hides that local row or shows a clear “no longer on server” outcome (not only a protocol-error toast).
- Given `keep_on_server=false` and a message whose body was downloaded then removed from the server by IMT, When sync reconciles vanished UIDs, Then that local message (with body) remains.
- Given `keep_on_server=true` and a downloaded body, When the UID vanishes on the server, When sync runs, Then the local row is removed (normal IMAP cache behavior).
- Given tests, When run, Then Given/When/Then coverage exists for purge vs keep-local-archive without live provider.

## Out of scope (v1)

- Changing first-pass UID window size or backfill scheduling.
- Cross-folder “find the message under a new UID” after Gmail archive/move (optional follow-up).
- Multi-device conflict UI / trash recovery from IMT for other-client deletes.

## Suggested approach

- After envelope sync (or via `UID SEARCH` / known-UID existence check), diff local UIDs vs server; delete non-matching local rows under the keep-on-server / has_body exception.
- On empty `fetch_body`, treat as vanished and apply the same purge rule for that one message.
- Update docs that currently promise sync never purges vanished messages; changelog entry for user-visible behavior.

## Implementation notes

- `imt-store`: `UidBodyState` + `MessageRepo::list_uid_states`.
- `imt-net`: `MailBackend::existing_uids` (chunked `UID FETCH (UID)`); `NetError::UidNotFound`.
- `imt-sync`: `purge::{uids_to_purge, apply_uid_purge}`; `reconcile::reconcile_vanished_uids` wired into `SyncEngine::sync_folder` and `account_task::sync_one_folder` (including caught-up / no-envelope path).
- `fetch_body` on miss: purge + `MessageRemoved` + counts; error `"Message no longer on server"`.
- Docs: `DOCUMENTATION.md`, `CHANGELOG.md` Unreleased Fixed.
- IMAP strategy: probe only UIDs already stored locally (not full-folder SEARCH).

## Tests

Name: sync_removes_local_row_when_uid_gone_on_server  
Given: local envelope for UID 18197 and server folder no longer has that UID  
When: vanished-UID reconcile runs  
Then: that message UID is selected for local removal

Name: fetch_body_empty_drops_vanished_message  
Given: local envelope without body for a UID absent on the server  
When: fetch_body returns empty FETCH  
Then: local row is removed (or hidden) instead of only a protocol-error toast

Name: keep_on_server_false_preserves_downloaded_local_archive  
Given: keep_on_server=false, message has local body, UID already deleted on server by IMT  
When: vanished-UID reconcile runs  
Then: local message with body remains

Name: keep_on_server_true_purges_even_if_body_cached  
Given: keep_on_server=true, message has local body, UID gone on server  
When: folder sync reconciles vanished UIDs  
Then: local row (including body) is removed

Name: sync_keeps_uids_still_present_on_server  
Given: local envelopes for UIDs that still exist on the server  
When: folder sync reconciles vanished UIDs  
Then: those messages stay and counts are unchanged for them

Name: list_uid_states_reports_uid_and_has_body  
Given: two local envelopes, one with body  
When: list_uid_states  
Then: uid/has_body pairs match store