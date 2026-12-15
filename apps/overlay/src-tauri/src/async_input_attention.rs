use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

const MAX_CALL_ID_BYTES: usize = 256;
const MAX_QUESTIONS_PER_CALL: usize = 32;
const MAX_PENDING_QUESTIONS: usize = 64;
const MAX_SEEN_CALLS: usize = 128;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct PendingQuestion {
    pub(crate) call_id: String,
    pub(crate) index: usize,
    pub(crate) confirmed: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct AsyncInputAttention {
    pending: Vec<PendingQuestion>,
    seen_calls: VecDeque<String>,
}

impl AsyncInputAttention {
    pub(crate) fn is_valid_checkpoint(&self) -> bool {
        self.pending.len() <= MAX_PENDING_QUESTIONS
            && self.seen_calls.len() <= MAX_SEEN_CALLS
            && self.pending.iter().all(|item| {
                !item.call_id.is_empty()
                    && item.call_id.trim() == item.call_id
                    && item.call_id.len() <= MAX_CALL_ID_BYTES
                    && item.index < MAX_QUESTIONS_PER_CALL
                    && self.seen_calls.iter().any(|call| call == &item.call_id)
            })
            && self.seen_calls.iter().all(|call| {
                !call.is_empty() && call.trim() == call && call.len() <= MAX_CALL_ID_BYTES
            })
    }

    pub(crate) fn register_call(&mut self, call_id: &str, question_count: usize) -> bool {
        if call_id.is_empty()
            || call_id.trim() != call_id
            || call_id.len() > MAX_CALL_ID_BYTES
            || question_count == 0
            || question_count > MAX_QUESTIONS_PER_CALL
        {
            return false;
        }
        if self.seen_calls.iter().any(|seen| seen == call_id) {
            return true;
        }
        if self.pending.len() + question_count > MAX_PENDING_QUESTIONS {
            return false;
        }
        if self.seen_calls.len() >= MAX_SEEN_CALLS {
            let Some(resolved) = self.seen_calls.iter().position(|seen| !self.has_call(seen))
            else {
                return false;
            };
            self.seen_calls.remove(resolved);
        }
        self.seen_calls.push_back(call_id.to_owned());
        self.pending
            .extend((0..question_count).map(|index| PendingQuestion {
                call_id: call_id.to_owned(),
                index,
                confirmed: false,
            }));
        true
    }

    pub(crate) fn has_call(&self, call_id: &str) -> bool {
        self.pending.iter().any(|item| item.call_id == call_id)
    }

    pub(crate) fn confirm_call(&mut self, call_id: &str) -> bool {
        let mut found = false;
        for item in self
            .pending
            .iter_mut()
            .filter(|item| item.call_id == call_id)
        {
            item.confirmed = true;
            found = true;
        }
        found
    }

    pub(crate) fn reject_unconfirmed_call(&mut self, call_id: &str) -> bool {
        let before = self.pending.len();
        self.pending
            .retain(|item| item.call_id != call_id || item.confirmed);
        self.pending.len() != before
    }

    pub(crate) fn discard_unconfirmed(&mut self) {
        self.pending.retain(|item| item.confirmed);
    }

    pub(crate) fn resolve(&mut self, call_id: &str, index: usize) -> bool {
        let Some(position) = self
            .pending
            .iter()
            .position(|item| item.call_id == call_id && item.index == index && item.confirmed)
        else {
            return false;
        };
        self.pending.remove(position);
        true
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub(crate) fn has_confirmed(&self) -> bool {
        self.pending.iter().any(|item| item.confirmed)
    }

    pub(crate) fn confirmed_count(&self) -> usize {
        self.pending.iter().filter(|item| item.confirmed).count()
    }

    #[cfg(test)]
    pub(crate) fn pending(&self) -> &[PendingQuestion] {
        &self.pending
    }
}

#[cfg(test)]
mod tests {
    use super::AsyncInputAttention;

    #[test]
    fn resolved_history_is_bounded_without_exhausting_long_lived_chats() {
        let mut tracker = AsyncInputAttention::default();
        assert!(tracker.register_call("still-pending", 1));
        assert!(tracker.confirm_call("still-pending"));
        for index in 0..300 {
            let call = format!("call-{index}");
            assert!(tracker.register_call(&call, 1));
            assert!(tracker.confirm_call(&call));
            assert!(tracker.resolve(&call, 0));
            assert!(tracker.register_call(&call, 1));
            assert_eq!(tracker.pending().len(), 1);
            assert!(tracker.seen_calls.len() <= super::MAX_SEEN_CALLS);
        }
        assert!(tracker.resolve("still-pending", 0));
    }

    #[test]
    fn tracks_bounded_exact_items_across_calls_and_replies() {
        let mut tracker = AsyncInputAttention::default();
        assert!(tracker.register_call("call-a", 2));
        assert!(tracker.register_call("call-b", 1));
        assert!(tracker.has_call("call-a"));
        assert!(!tracker.is_empty());
        assert_eq!(tracker.pending().len(), 3);
        assert!(!tracker.has_confirmed());
        assert!(tracker.confirm_call("call-a"));
        assert!(tracker.resolve("call-a", 0));
        assert!(tracker.register_call("call-a", 2));
        assert_eq!(tracker.pending().len(), 2);
        assert_eq!(tracker.pending()[0].index, 1);
        assert!(!tracker.resolve("other-call", 0));
        assert!(!tracker.resolve("call-a", 2));
        assert_eq!(
            tracker
                .pending()
                .iter()
                .map(|q| (q.call_id.as_str(), q.index))
                .collect::<Vec<_>>(),
            vec![("call-a", 1), ("call-b", 0)]
        );
        assert!(tracker.resolve("call-a", 1));
        assert!(tracker.confirm_call("call-b"));
        assert!(tracker.resolve("call-b", 0));
        assert!(tracker.is_empty());
        assert!(tracker.register_call("call-a", 2));
        assert!(tracker.is_empty());
    }

    #[test]
    fn rejects_malformed_and_over_capacity_calls_without_losing_existing_items() {
        let mut tracker = AsyncInputAttention::default();
        assert!(tracker.register_call("call-a", 1));
        assert!(!tracker.has_confirmed());
        assert!(!tracker.register_call("  ", 1));
        assert!(!tracker.register_call("call-large", 33));
        assert!(!tracker.register_call("call-b", 64));
        assert_eq!(tracker.pending().len(), 1);
        assert_eq!(tracker.pending()[0].call_id, "call-a");
    }

    #[test]
    fn successful_ack_confirms_and_failed_ack_drops_only_provisional_items() {
        let mut tracker = AsyncInputAttention::default();
        assert!(tracker.register_call("confirmed", 2));
        assert!(tracker.register_call("rejected", 1));
        assert!(tracker.confirm_call("confirmed"));
        assert!(tracker.reject_unconfirmed_call("rejected"));
        assert!(!tracker.reject_unconfirmed_call("confirmed"));
        assert!(tracker.has_confirmed());
        assert_eq!(tracker.pending().len(), 2);
        assert!(tracker.resolve("confirmed", 0));
        assert_eq!(tracker.pending().len(), 1);
    }

    #[test]
    fn metadata_checkpoint_round_trips_exact_confirmed_ids_and_rejects_malformed_state() {
        let mut tracker = AsyncInputAttention::default();
        assert!(tracker.register_call("call-safe-id", 2));
        assert!(tracker.confirm_call("call-safe-id"));
        assert!(tracker.resolve("call-safe-id", 0));
        let bytes = serde_json::to_vec(&tracker).unwrap();
        let restored: AsyncInputAttention = serde_json::from_slice(&bytes).unwrap();
        assert!(restored.is_valid_checkpoint());
        assert_eq!(restored.confirmed_count(), 1);
        assert_eq!(restored.pending()[0].call_id, "call-safe-id");
        assert_eq!(restored.pending()[0].index, 1);

        let mut malformed = restored;
        malformed.pending[0].index = super::MAX_QUESTIONS_PER_CALL;
        assert!(!malformed.is_valid_checkpoint());
        assert!(!String::from_utf8(bytes).unwrap().contains("question"));
    }
}
