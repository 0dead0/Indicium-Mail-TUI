---
id: "imap-connection-nth"
status: "todo"
priority: "medium"
assignee: null
epic: null
dueDate: null
created: "2026-11-25T22:00:00.000Z"
modified: "2026-11-25T22:00:00.000Z"
labels: ["imap", "sync", "performance"]
order: "a7"
---
# IMAP connection / sync nice-to-haves (after single-session MVP)

## Context

Split from `imap-connection-reuse` after MVP + body-fetch hygiene shipped and smoke-tested. Do **not** start until a real symptom shows up (slow stale folder open, long `wait_ms` under backfill, ConnectionLimit under single-client, etc.). Prove improvement with timing / log metrics, not only mechanism tests.

Parent: `imap-connection-reuse` (review).

## Scope (nice-to-haves)

1. **Latest-wins for folder sync** — newer `SyncFolder` supersedes older queued ones (same pattern as `FetchBody` coalesce).
2. **Head / tail folder sync** — opening a stale folder syncs only the newest chunk up front; remaining chunks run as background.
3. **Second on-demand connection (N ≤ 2)** — for user jobs while a long background chunk holds the main session; closed after ~60 s unused. Hard max per account.
4. **Adaptive limit** — on the connection-limit Alert, lower N for the session and back off.
5. **Explicit lanes** (browse > body > background) with cooperative preemption, if soft priority proves insufficient.
6. **Cancel in-flight body fetch** mid-IMAP when selection changes (queued latest-wins + timeout already cover the common skim case).
7. **Preempt / yield mid backfill chunk** — today user jobs wait for the current `run_one_backfill_chunk` to finish; only the job queue is interruptible between chunks. Parked from `imap-connection-reuse` Bugbot review (body fetch can lag on long quiet-IDLE backfill).

## Suggested order when pulled

1 → 2 first (cheap / high list UX). 3–4 only with evidence of session contention or ConnectionLimit. 5–7 last.

## Out of scope

- Re-doing single-session MVP or body-fetch hygiene (owned by `imap-connection-reuse`).
- Multi-account global connection budgeting.
- SMTP.

## Acceptance (per item when implemented)

- Mechanism covered by Given/When/Then tests.
- Improvement shown via controllable timing / before–after log metrics (`wait_ms`, sync count on skim, time-to-first envelopes) — otherwise park the item.
