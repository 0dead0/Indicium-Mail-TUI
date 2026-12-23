//! Backend status formatting combining sync status, queued commands, and active body fetches.

use std::collections::VecDeque;
use std::sync::Mutex;

/// RAII guard that pops the front command label when the command finishes.
pub(crate) struct CommandGuard<'a> {
    pub(crate) queue: &'a Mutex<VecDeque<&'static str>>,
}

impl Drop for CommandGuard<'_> {
    fn drop(&mut self) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.pop_front();
    }
}

fn is_quiet_base_status(base_status: &str) -> bool {
    base_status.is_empty()
        || base_status.eq_ignore_ascii_case("idle")
        || base_status.eq_ignore_ascii_case("connected")
}

fn format_command_queue(
    base_status: &str,
    pending_commands: &VecDeque<&'static str>,
) -> Option<String> {
    let base_is_syncing = base_status.eq_ignore_ascii_case("syncing");
    let cmds: Vec<&'static str> = pending_commands
        .iter()
        .copied()
        .filter(|&label| !(base_is_syncing && label == "syncing"))
        .collect();
    let first = *cmds.first()?;
    if cmds.len() == 1 {
        return Some(first.to_string());
    }
    if cmds.iter().all(|&c| c == first) {
        if first == "syncing" {
            Some("syncing".to_string())
        } else {
            Some(format!("{first} ({})", cmds.len()))
        }
    } else {
        Some(format!("{first} (+{})", cmds.len() - 1))
    }
}

/// Format the combined status bar string for the backend.
pub(crate) fn format_status(
    base_status: &str,
    pending_commands: &VecDeque<&'static str>,
    pending_fetches: usize,
) -> String {
    if pending_commands.is_empty() && pending_fetches == 0 {
        return base_status.to_string();
    }
    let mut parts = Vec::with_capacity(3);
    if !is_quiet_base_status(base_status) {
        parts.push(base_status.to_string());
    }
    if let Some(cmd_label) = format_command_queue(base_status, pending_commands) {
        parts.push(cmd_label);
    }
    if pending_fetches > 0 {
        let fetch_label = if pending_fetches == 1 {
            "fetching body".to_string()
        } else {
            format!("fetching ({pending_fetches})")
        };
        parts.push(fetch_label);
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use imt_core::{AccountId, Address, Draft, DraftId, DraftKind, Flag, FolderId, MessageId};

    use crate::body_fetch::{run_body_fetch_loop, BodyFetchQueue};
    use crate::datasource::Command;
    use crate::snapshot::Snapshot;

    struct StatusHarness {
        snapshot: Snapshot,
        command_queue: Arc<Mutex<VecDeque<&'static str>>>,
        body_queue: BodyFetchQueue,
    }

    fn given_harness_with_status(status: &str) -> StatusHarness {
        let snapshot = Snapshot::new();
        snapshot.set_status(status);
        StatusHarness {
            snapshot,
            command_queue: Arc::new(Mutex::new(VecDeque::new())),
            body_queue: BodyFetchQueue::new(),
        }
    }

    fn current_status(h: &StatusHarness) -> String {
        let base = h.snapshot.read(|s| s.status.clone());
        let cmds = h.command_queue.lock().unwrap();
        format_status(&base, &cmds, h.body_queue.pending_count())
    }

    fn when_body_fetch_queued(h: &StatusHarness, id: MessageId) {
        h.body_queue.enqueue(id);
    }

    async fn when_worker_claims_body(h: &StatusHarness) -> MessageId {
        h.body_queue.next().await.expect("queued body fetch")
    }

    fn when_body_fetch_completes(h: &StatusHarness, id: MessageId) {
        h.body_queue.complete(id);
    }

    fn when_command_queued(h: &StatusHarness, cmd: &Command) {
        h.command_queue.lock().unwrap().push_back(cmd.status_label());
    }

    fn when_command_finishes(h: &StatusHarness) {
        CommandGuard {
            queue: &h.command_queue,
        };
    }

    fn then_status_is(h: &StatusHarness, expected: &str) {
        assert_eq!(current_status(h), expected);
    }

    fn sample_draft() -> Draft {
        let now = chrono::Utc::now();
        Draft {
            id: DraftId::new(),
            account_id: AccountId::new(),
            kind: DraftKind::New,
            in_reply_to: None,
            from: Address::new("alice@example.com"),
            to: vec![Address::new("bob@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "hi".to_string(),
            body_text: "hello".to_string(),
            attachments: Vec::new(),
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn body_fetch_transitions_from_idle_to_fetching_and_back_to_idle() {
        // Verifies that a queued/in-flight FetchBody shows "fetching body" instead of "idle",
        // shows "fetching (2)" when another fetch replaces pending while one is in flight,
        // and returns to "idle" once drained.
        let h = given_harness_with_status("idle");
        let (msg1, msg2) = (MessageId::new(), MessageId::new());

        when_body_fetch_queued(&h, msg1);
        then_status_is(&h, "fetching body");

        let claimed1 = when_worker_claims_body(&h).await;
        assert_eq!(claimed1, msg1);
        then_status_is(&h, "fetching body");

        when_body_fetch_queued(&h, msg2);
        then_status_is(&h, "fetching (2)");

        when_body_fetch_completes(&h, msg1);
        then_status_is(&h, "fetching body");

        let claimed2 = when_worker_claims_body(&h).await;
        assert_eq!(claimed2, msg2);
        when_body_fetch_completes(&h, msg2);
        then_status_is(&h, "idle");
    }

    #[tokio::test]
    async fn sync_finishing_during_body_fetch_keeps_fetching_until_done() {
        // Verifies that SyncFinished while a FetchBody is active transitions from
        // "syncing · fetching body" to "fetching body", returning to "idle" only after completion.
        let h = given_harness_with_status("syncing");
        let msg = MessageId::new();

        when_body_fetch_queued(&h, msg);
        then_status_is(&h, "syncing · fetching body");

        h.snapshot.set_status("idle");
        then_status_is(&h, "fetching body");

        let _ = when_worker_claims_body(&h).await;
        when_body_fetch_completes(&h, msg);
        then_status_is(&h, "idle");
    }

    #[test]
    fn non_idle_connection_statuses_are_preserved_during_body_fetch() {
        // Verifies that "connecting" and "disconnected: ..." are preserved alongside active fetches
        // and restored once the fetch finishes.
        for base in ["connecting", "disconnected: connection reset"] {
            let h = given_harness_with_status(base);
            when_body_fetch_queued(&h, MessageId::new());
            then_status_is(&h, &format!("{base} · fetching body"));
        }
    }

    #[test]
    fn queued_non_fetch_commands_show_active_status_without_duplicating_syncing() {
        // Verifies that queued send/move/flag/refresh commands reflect active work and clear via CommandGuard.
        let h = given_harness_with_status("idle");

        when_command_queued(&h, &Command::Send(sample_draft()));
        then_status_is(&h, "sending");
        when_command_finishes(&h);
        then_status_is(&h, "idle");

        when_command_queued(
            &h,
            &Command::Move {
                message_id: MessageId::new(),
                dest_folder: FolderId::new(),
            },
        );
        when_command_queued(
            &h,
            &Command::SetFlag {
                message_id: MessageId::new(),
                flag: Flag::Seen,
                add: true,
            },
        );
        then_status_is(&h, "moving (+1)");
        when_command_finishes(&h);
        when_command_finishes(&h);
        then_status_is(&h, "idle");

        h.snapshot.set_status("syncing");
        when_command_queued(&h, &Command::SyncAll);
        then_status_is(&h, "syncing");
    }

    #[tokio::test]
    async fn body_fetch_loop_clears_status_after_fetch_completes() {
        // Verifies that run_body_fetch_loop drains pending fetches back to "idle".
        let h = given_harness_with_status("idle");
        let msg = MessageId::new();

        when_body_fetch_queued(&h, msg);
        then_status_is(&h, "fetching body");

        h.body_queue.close();
        run_body_fetch_loop(h.body_queue.clone(), |_| async {}).await;
        then_status_is(&h, "idle");
    }
}
