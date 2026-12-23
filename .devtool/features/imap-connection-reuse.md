---
id: "imap-connection-reuse"
status: "ops"
priority: "high"
assignee: null
epic: null
dueDate: null
created: "2026-11-25T16:26:00.000Z"
modified: "2026-11-26T13:52:45.131Z"
completedAt: null
labels: ["imap", "sync", "reliability", "performance"]
order: "a4"
---
# User can open messages without hitting IMAP connection limits

## Story

As a mail user  
I want all IMAP work for an account to reuse one connection instead of opening a new one per operation  
so that providers with connection caps (e.g. Gmail) do not reject requests with `Too many simultaneous connections`, and the app stays responsive.

## Context

- Observed toast: `Fetch body failed: net: auth error: … Alert … "Too many simultaneous connections. (Failure)"`.
- Today: one long-lived IDLE connection per account (`account_task`), plus a **new connect** per op in `SyncEngine` (`fetch_body`, `sync_folder`, `set_flag`, `move`, …). Documented as a known limitation in `DOCUMENTATION.md`.
- Industry standard: reuse **one authenticated session per account** and **serialize** commands on it (queue / semaphore); callers wait instead of opening new sockets. Optional small pool only with a hard max.
- Already in place and reused, not rebuilt: `account_task` IDLE → `DONE` → work → IDLE; backfill after quiet IDLE (~45 s); inbox-first + on-demand folder sync (`sync-inbox-first-on-demand`); folder-open debounce (`sidebar-folder-open-debounce`).
- Priority goal: browsing folders > downloading email body > background work.

## MVP

**Single session per account, serialized.**

- The account worker owns the only IMAP session for its account. `SyncEngine` ops (`fetch_body`, `sync_folder`, `set_flag`, `move`, `delete`, mark as spam, …) are sent to it as jobs with a reply channel instead of calling `connect()`.
- Worker loop: if jobs are waiting → end IDLE (`DONE`), run jobs, re-enter IDLE when the queue is empty.
- **Soft priority:** user-triggered jobs (folder sync on open, body fetch, user writes) run before background jobs (IDLE-triggered resync, backfill, auto-refresh) when both are waiting. Background jobs that run in chunks check the queue between chunks. User writes keep submission order.
- **Clear error:** the provider connection-limit Alert is classified separately from auth failures in `imt-net` and shown as an actionable message (e.g. "Mail server connection limit reached (other apps?)").
- Docs: `DOCUMENTATION.md` known-limitation line replaced with the new model; CHANGELOG entry.

## Follow-up (body-fetch hygiene) — in this card

Observed after MVP: skimming folders queues `FetchBody` for each folder’s selected row (incl. Junk ghosts → toast blink); a hung oneshot leaves `in_flight` set → UI stuck on “loading”; sequential command worker blocks all mail ops behind that wait.

Rules to ship:

1. **Fetch only when the user is on the message** — request IMAP body only when focus is **MessageList** or **Reader**, or **Mode::Thread**, and a message is selected. Sidebar folder highlight / open must not call `message_body()` (cached body only). Thread render uses `cached_message_body` only.
2. **Debounce body fetch** — short pause after message selection change (same idea as folder-open debounce); only the final selection is fetched (list and thread).
3. **Latest-wins (queued bodies)** — a newer `FetchBody` supersedes older queued `FetchBody` jobs (fail their oneshots with cancelled so `in_flight` can clear).
4. **Submit timeout + clear in_flight** — `jobs::submit` times out if the account worker does not reply; command worker removes `message_id` from `in_flight` on timeout/error so the UI can retry instead of spinning “loading” forever.

### Review fixes (post-code-review + Bugbot)

- Thread conversation view: cache-only render; debounced `request_message_body` on open/↑↓.
- Account worker re-drains the job channel after each job (`drain_jobs` in `run_pending_jobs`) so a late user job cuts ahead of remaining background work.
- `SyncAll` / `SyncAccount` / user `SyncFolder`: enqueue without blocking the command worker.
- Body fetch retry after fail/timeout (capped) without selection change; pane/Tab focus changes re-arm fetch.
- Mid-backfill preemption parked on `imap-connection-nth`.
- Tests: SyncEngine job routing, mid-batch cut-in, thread debounce, retry, sidebar return, enqueue SyncFolder.

## Nice to have

Moved to follow-up card **`imap-connection-nth`** (`todo`).

## Acceptance criteria (MVP + body-fetch hygiene)

- Given IDLE is running for an account, When the user opens a message whose body is not cached, Then the body is fetched without opening a second IMAP session and without a connection-limit Alert (normal single-client use).
- Given any mix of IMAP work for one account, When it runs, Then `imt` holds at most one IMAP session for that account.
- Given background work (backfill / resync) and a user job are both waiting, When the worker picks the next job, Then the user job runs first.
- Given several user writes (flag, move, …), When they run, Then they are applied in submission order and none are dropped.
- Given a provider connection-limit Alert, When it occurs, Then the user sees a clear, actionable message (not a raw `net: auth error`).
- Given docs for IMAP/sync limitations, When this ships, Then `DOCUMENTATION.md` and CHANGELOG describe the single-session model and the "opened per-operation" limitation is removed.

## Implementation notes (MVP + body-fetch hygiene)

- `imt-sync::jobs`: `JobQueue` (user before background), `AccountJob`, `submit` / `enqueue` / `submit_with_timeout` (`JOB_SUBMIT_TIMEOUT` ~45s), `drain_jobs` + `push_coalesced` (FetchBody latest-wins → `SyncError::Cancelled`).
- `imt-sync::imap_ops`: ops run on an already-connected `MailBackend`; `execute_job` dispatches from the worker.
- `account_task`: owns the only IMAP session; IDLE yields for queued jobs; re-drain between jobs; backfill drains user jobs around chunks.
- `SyncEngine`: no per-op `connect()`; `enqueue_sync_folder` / `enqueue_sync_folder_background` for non-blocking command-worker sync.
- `imt-net`: `NetError::ConnectionLimit` + `classify_imap_auth_failure` on login/XOAUTH2 failures.
- TUI: body fetch on MessageList/Reader/Thread + debounce + retry-after-fail; focus changes re-arm; thread render cache-only; `is_body_fetch_in_flight` skips redundant retries.
- Docs: `DOCUMENTATION.md`, `CHANGELOG.md`.

## Out of scope

- Multi-account global connection budgeting.
- Limits caused solely by other apps on the same mailbox (phone / web / second `imt`).
- SMTP (`send`) — separate protocol, unchanged.
- Nice-to-haves — see `imap-connection-nth`.

## Tests (MVP)

```text
Name: body_fetch_while_idle_reuses_account_session
Given: an account idling on its only IMAP session
When: the user opens a message without a cached body
Then: the body is shown and no new IMAP session was opened

Name: account_never_exceeds_one_session
Given: an idling account
When: body fetch, folder sync and flag change are requested at once
Then: at most one IMAP session for that account was ever open

Name: idle_resumes_after_jobs
Given: an idling account
When: a body fetch completes
Then: the account is idling again

Name: user_job_runs_before_background_job
Given: a backfill and a body fetch both waiting
When: the worker picks the next job
Then: the body fetch runs first

Name: background_chunk_yields_to_user_job
Given: a multi-chunk backfill in progress
When: a body fetch is requested
Then: the body arrives before the next backfill chunk

Name: user_writes_run_in_order
Given: flag then move requested for the same message
When: the queue runs
Then: the flag is set before the move, and both apply

Name: failed_job_does_not_break_session
Given: a body fetch for a UID that no longer exists
When: a second body fetch for a valid message follows
Then: the first returns an error and the second returns the body

Name: connection_limit_alert_shows_clear_error
Given: the server answers with "Too many simultaneous connections"
When: an IMAP job fails
Then: the user sees a connection-limit message, not "auth error"

Name: submit_times_out_when_worker_never_replies
Given: a job is submitted to an account worker that never replies
When: the submit timeout elapses
Then: submit returns an error (caller can clear in_flight)

Name: newer_fetch_body_supersedes_queued_fetch_body
Given: FetchBody for message A is waiting in the job queue
When: FetchBody for message B is enqueued
Then: A is cancelled/failed and B is the next FetchBody to run

Name: sidebar_focus_does_not_request_body_fetch
Given: sidebar focus and a folder whose selected message has no cached body
When: the folder is opened / messages refreshed
Then: no IMAP body fetch is requested

Name: list_focus_requests_body_for_selected_message
Given: message list focus and a selected message with no cached body
When: body is refreshed
Then: an IMAP body fetch is requested for that message

Name: body_fetch_debounce_only_fetches_final_selection
Given: message list focus
When: the selection moves across several messages before debounce elapses, then settles
Then: only the final message gets a body fetch request
```