//! What a thread's composer offers as the user's next message, as its provider predicts it
//! after a turn. Kept in memory only: a restart offers none.

use crate::{Notification, State, ThreadPromptSuggestion};
use hoshi_core::Event;

impl State {
    /// Offers `text` after the thread's last turn, one the user started.
    pub(crate) fn suggest_prompt(&mut self, thread_id: &str, text: String) {
        let wanted = self.suggests_prompts
            && self
                .lingering
                .get(thread_id)
                .is_some_and(|lingering| lingering.suggests);
        if !wanted {
            return;
        }
        self.suggested.insert(thread_id.to_owned());
        (self.notify)(Notification::PromptSuggestion(ThreadPromptSuggestion {
            thread_id: thread_id.to_owned(),
            text: Some(text),
        }));
    }

    pub(crate) fn withdraw_suggestions_after(&mut self, events: &[Event]) {
        for event in events {
            if let Event::TurnStarted { thread_id, .. } | Event::ThreadRewound { thread_id, .. } =
                event
            {
                if let Some(lingering) = self.lingering.get_mut(thread_id) {
                    lingering.suggests = false;
                }
                self.withdraw_suggestion(thread_id);
            }
        }
    }

    pub(crate) fn withdraw_all_suggestions(&mut self) {
        for thread_id in self.suggested.clone() {
            self.withdraw_suggestion(&thread_id);
        }
    }

    pub(crate) fn withdraw_suggestion(&mut self, thread_id: &str) {
        if self.suggested.remove(thread_id) {
            (self.notify)(Notification::PromptSuggestion(ThreadPromptSuggestion {
                thread_id: thread_id.to_owned(),
                text: None,
            }));
        }
    }
}
