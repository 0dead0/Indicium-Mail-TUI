//! Debounced and retry-capped scheduler for on-demand IMAP message body fetches.

use std::time::{Duration, Instant};

use imt_core::MessageId;

/// Delay before requesting IMAP body for the selected message.
pub(crate) const BODY_FETCH_DEBOUNCE: Duration = Duration::from_millis(350);
/// Backoff before retrying a body fetch that cleared without a cached body.
pub(crate) const BODY_FETCH_RETRY_DELAY: Duration = Duration::from_secs(2);
/// Cap automatic retries per selection so permanent failures do not toast forever.
pub(crate) const BODY_FETCH_MAX_RETRIES: u32 = 3;

/// Tracks debounced body-fetch scheduling and per-selection retry backoff.
#[derive(Debug, Default)]
pub(crate) struct BodyFetchScheduler {
    due_at: Option<Instant>,
    pending: Option<MessageId>,
    awaiting: Option<MessageId>,
    retries: u32,
}

impl BodyFetchScheduler {
    /// Reset all pending and retry state (e.g. body arrived or focus left message view).
    pub(crate) fn clear(&mut self) {
        self.pending = None;
        self.due_at = None;
        self.awaiting = None;
        self.retries = 0;
    }

    /// Cancel any pending debounced fetch without resetting retry history.
    pub(crate) fn clear_pending(&mut self) {
        self.pending = None;
        self.due_at = None;
    }

    /// Next scheduled deadline, if any.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.due_at
    }

    /// Schedule a debounced fetch for `target`, or clear state when `target` is `None`.
    pub(crate) fn schedule(&mut self, target: Option<MessageId>, now: Instant) {
        match target {
            Some(id) if self.pending != Some(id) => {
                if self.awaiting != Some(id) {
                    self.awaiting = None;
                    self.retries = 0;
                }
                self.pending = Some(id);
                self.due_at = Some(now + BODY_FETCH_DEBOUNCE);
            }
            Some(_) => {}
            None => self.clear(),
        }
    }

    /// Record an immediate (non-debounced) body fetch request for `id`.
    pub(crate) fn request_now(&mut self, id: MessageId) {
        self.clear_pending();
        self.record_attempt(id);
    }

    /// If a scheduled fetch is due and still matches `target`, claim it and record the attempt.
    pub(crate) fn take_due(&mut self, target: Option<MessageId>, now: Instant) -> Option<MessageId> {
        let deadline = self.due_at?;
        if now < deadline {
            return None;
        }
        self.due_at = None;
        let id = self.pending.take()?;
        if target != Some(id) {
            return None;
        }
        self.record_attempt(id);
        Some(id)
    }

    /// After an in-flight fetch clears without caching a body, schedule a capped retry.
    pub(crate) fn rearm_if_needed(&mut self, target: Option<MessageId>, in_flight: bool, now: Instant) {
        if self.due_at.is_some() {
            return;
        }
        let Some(id) = target else {
            self.awaiting = None;
            self.retries = 0;
            return;
        };
        if self.awaiting != Some(id) || in_flight || self.retries >= BODY_FETCH_MAX_RETRIES {
            return;
        }
        self.pending = Some(id);
        self.due_at = Some(now + BODY_FETCH_RETRY_DELAY);
    }

    fn record_attempt(&mut self, id: MessageId) {
        if self.awaiting == Some(id) {
            self.retries = self.retries.saturating_add(1);
        } else {
            self.awaiting = Some(id);
            self.retries = 1;
        }
    }

    #[cfg(test)]
    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debounce_fires_only_when_deadline_reached_and_target_still_matches() {
        // Given: a scheduled body fetch for msg_a at t0
        let mut sched = BodyFetchScheduler::default();
        let msg_a = MessageId::new();
        let t0 = Instant::now();
        sched.schedule(Some(msg_a), t0);

        // When: checked 1ms before the 350ms deadline, then at the deadline
        let early = sched.take_due(Some(msg_a), t0 + BODY_FETCH_DEBOUNCE - Duration::from_millis(1));
        let due = sched.take_due(Some(msg_a), t0 + BODY_FETCH_DEBOUNCE);

        // Then: fires only once the full debounce duration has elapsed
        assert_eq!(early, None);
        assert_eq!(due, Some(msg_a));
    }

    #[test]
    fn retries_stop_at_max_cap() {
        // Given: a message whose fetches keep clearing without a cached body
        let mut sched = BodyFetchScheduler::default();
        let msg = MessageId::new();
        let mut now = Instant::now();
        sched.request_now(msg);

        // When: rearming and firing retries beyond BODY_FETCH_MAX_RETRIES
        let mut fired = 1u32;
        for _ in 0..(BODY_FETCH_MAX_RETRIES + 2) {
            sched.rearm_if_needed(Some(msg), false, now);
            now += BODY_FETCH_RETRY_DELAY;
            if sched.take_due(Some(msg), now).is_some() {
                fired += 1;
            }
        }

        // Then: total attempts never exceed BODY_FETCH_MAX_RETRIES
        assert_eq!(fired, BODY_FETCH_MAX_RETRIES);
    }
}
