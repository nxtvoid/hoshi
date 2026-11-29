//! `thread_list` with a `query`: the user's active threads whose title, branch, pull request
//! or project holds it, then those whose messages do.

use crate::State;
use crate::thread_tools::summary;
use hoshi_core::Thread;
use serde_json::{Value, json};

/// How many of the newest messages of all threads a search reads.
const MESSAGES_SCANNED: usize = 20_000;
/// Characters of a message shown around what matched.
const SNIPPET_CHARS: usize = 160;
const SNIPPET_LEAD: usize = 40;

/// What of a thread matched, in the order they are tried.
fn matched_in(state: &State, thread: &Thread, query: &str) -> Option<&'static str> {
    let holds = |text: &str| text.to_lowercase().contains(query);
    if holds(&thread.title) {
        return Some("title");
    }
    if thread.branch.as_deref().is_some_and(holds) {
        return Some("branch");
    }
    let pull_request = state
        .pull_requests
        .get(&thread.id)
        .is_some_and(|pull_request| {
            let number = query.trim_start_matches('#');
            number == pull_request.number.to_string() || holds(&pull_request.title)
        });
    if pull_request {
        return Some("pullRequest");
    }
    let project = thread
        .project_id
        .as_deref()
        .and_then(|project_id| state.model.project(project_id))
        .is_some_and(|project| holds(&project.title));
    project.then_some("project")
}

/// The part of `text` around the first place it holds `query`, which is lowercase.
fn snippet(text: &str, query: &str) -> String {
    let lower = text.to_lowercase();
    let one_to_one = text.chars().all(|c| c.to_lowercase().count() == 1);
    let at = match lower.find(query) {
        Some(byte) if one_to_one => lower[..byte].chars().count(),
        _ => 0,
    };
    let chars: Vec<char> = text.chars().collect();
    let mut start = at.saturating_sub(SNIPPET_LEAD);
    if start > 0
        && let Some(space) = chars[start..at].iter().position(|c| c.is_whitespace())
    {
        start += space + 1;
    }
    let end = (start + SNIPPET_CHARS).min(chars.len());
    let shown: String = chars[start..end].iter().collect();
    let shown = shown.split_whitespace().collect::<Vec<_>>().join(" ");
    let before = if start > 0 { "…" } else { "" };
    let after = if end < chars.len() { "…" } else { "" };
    format!("{before}{shown}{after}")
}

impl State {
    /// Active threads that `in_scope` keeps, not delegated tasks, matching `query`
    /// (lowercase): by title, branch, pull request or project newest first, then by message
    /// text, newest message first; at most `limit`.
    pub(crate) fn search_threads(
        &self,
        in_scope: &dyn Fn(&Thread) -> bool,
        query: &str,
        limit: usize,
    ) -> Result<Value, String> {
        let mut candidates: Vec<&Thread> = self
            .model
            .threads()
            .filter(|thread| !thread.archived && thread.parent_thread_id.is_none())
            .filter(|thread| in_scope(thread))
            .collect();
        candidates.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        let mut by_name = Vec::new();
        let mut rest = Vec::new();
        for thread in candidates {
            match matched_in(self, thread, query) {
                Some(field) => by_name.push((thread, field)),
                None => rest.push(thread.id.clone()),
            }
        }
        let by_message = self
            .store
            .search_messages(&rest, query, MESSAGES_SCANNED, limit + 1)
            .map_err(|error| error.to_string())?;
        let message_slots = by_message.len().min(limit / 5);
        let names = by_name.len().min(limit - message_slots);
        let mut found: Vec<Value> = by_name[..names]
            .iter()
            .map(|(thread, field)| {
                let mut found = summary(self, thread);
                found["matched"] = json!(field);
                found
            })
            .collect();
        for message in by_message.iter().take(limit - found.len()) {
            let Some(thread) = self.model.thread(&message.thread_id) else {
                continue;
            };
            let mut found_in = summary(self, thread);
            found_in["matched"] = json!(if message.from_user {
                "user"
            } else {
                "assistant"
            });
            found_in["itemId"] = json!(message.item_id);
            found_in["snippet"] = json!(snippet(&message.text, query));
            found.push(found_in);
        }
        let more = by_name.len() + by_message.len() > found.len();
        Ok(json!({ "threads": found, "more": more }))
    }
}

#[cfg(test)]
mod tests {
    use super::snippet;

    #[test]
    fn a_snippet_shows_the_words_around_the_match() {
        let text = format!(
            "{} the invoice total is wrong {}",
            "word ".repeat(30),
            "x ".repeat(100)
        );

        let shown = snippet(&text, "invoice");

        assert!(shown.starts_with('…'), "{shown}");
        assert!(shown.ends_with('…'), "{shown}");
        assert!(shown.contains("the invoice total is wrong"), "{shown}");
        assert_eq!(snippet("Invoice ok", "invoice"), "Invoice ok");
        assert_eq!(
            snippet("Ünïcode then invoice", "invoice"),
            "Ünïcode then invoice"
        );
        assert_eq!(
            snippet("\u{23a}\u{3c9}\u{2126}", "\u{3c9}"),
            "\u{23a}\u{3c9}\u{2126}"
        );
    }
}
