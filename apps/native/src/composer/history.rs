//! Past prompts, recalled with ↑ in an empty composer and stepped back with ↓: what the user
//! sent in the open thread, oldest first, read from its transcript.

use super::Composer;
use gpui_kit::*;
use hoshi_core::{ItemContent, MessageAuthor, ThreadItem};

/// A prompt the user sent, with the messages it was sent as: one, or a run of repeats.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub item_ids: Vec<String>,
    pub text: String,
}

/// What the user wrote among `items`, leaving out what agents and hoshi sent in their place and
/// folding repeats of the prompt just before into it.
pub fn entries(items: &[ThreadItem]) -> Vec<Entry> {
    let mut entries: Vec<Entry> = Vec::new();
    for item in items {
        let ItemContent::UserMessage {
            text,
            author: MessageAuthor::User,
            task_result: None,
            pull_request_update: None,
            issue_update: None,
            resumed: None,
            ..
        } = &item.content
        else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() || hoshi_core::is_compact_command(text) {
            continue;
        }
        match entries.last_mut() {
            Some(last) if last.text == text => last.item_ids.push(item.id.clone()),
            _ => entries.push(Entry {
                item_ids: vec![item.id.clone()],
                text: text.to_owned(),
            }),
        }
    }
    entries
}

/// Moves through past prompts: back from the newest, forward to an empty composer. `None`
/// when there is nowhere to go.
pub fn step(entries: &[Entry], position: Option<usize>, back: bool) -> Option<Option<&Entry>> {
    if back {
        let next = match position {
            None => entries.len().checked_sub(1)?,
            Some(position) => position.checked_sub(1)?,
        };
        return Some(Some(&entries[next]));
    }
    Some(entries.get(position? + 1))
}

impl Composer {
    /// ↑ on the first line of an empty composer, or of a recalled prompt, shows the one before;
    /// ↓ on the last line of a recalled prompt, the one after. `true` when the key was used.
    pub(super) fn history_key(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let modifiers = &keystroke.modifiers;
        if modifiers.shift || modifiers.control || modifiers.alt || modifiers.platform {
            return false;
        }
        let back = match keystroke.key.as_str() {
            "up" => true,
            "down" => false,
            _ => return false,
        };
        let showing = self
            .recalled
            .as_ref()
            .filter(|recalled| recalled.text == self.text(cx));
        let editor = self.editor.read(cx);
        let allowed = if back {
            (editor.is_empty(cx) || showing.is_some()) && editor.on_first_line(cx)
        } else {
            showing.is_some() && editor.on_last_line(cx)
        };
        if !allowed {
            return false;
        }
        let open = self.workspace.read(cx).open.clone();
        let entries = open
            .as_ref()
            .map(|open| entries(&open.read(cx).items))
            .unwrap_or_default();
        let position = showing.and_then(|recalled| {
            entries.iter().position(|entry| {
                entry
                    .item_ids
                    .iter()
                    .any(|id| recalled.item_ids.contains(id))
            })
        });
        let lost = showing.is_some() && position.is_none();
        let next = match step(&entries, position, back) {
            Some(next) => next.cloned(),
            None if lost => None,
            None => {
                let Some(open) = open.filter(|open| back && open.read(cx).has_more_above()) else {
                    return false;
                };
                open.update(cx, |thread, cx| thread.load_older(cx));
                return true;
            }
        };
        let text = next
            .as_ref()
            .map(|entry| entry.text.clone())
            .unwrap_or_default();
        self.recalled = next;
        self.set_text(&text, window, cx);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{Entry, entries, step};
    use hoshi_core::{ItemContent, MessageAuthor, ThreadItem};

    fn written_by(id: &str, text: &str, by: MessageAuthor) -> ThreadItem {
        ThreadItem {
            id: id.into(),
            thread_id: "t".into(),
            created_at: "2026-11-15T10:00:00Z".into(),
            content: ItemContent::UserMessage {
                text: text.into(),
                attachments: Vec::new(),
                steer: false,
                task_result: None,
                pull_request_update: None,
                issue_update: None,
                resumed: None,
                rewind: None,
                dropped: false,
                model_switch: None,
                author: by,
            },
        }
    }

    fn message(id: &str, text: &str) -> ThreadItem {
        written_by(id, text, MessageAuthor::User)
    }

    fn entry(ids: &[&str], text: &str) -> Entry {
        Entry {
            item_ids: ids.iter().map(|id| (*id).to_owned()).collect(),
            text: text.into(),
        }
    }

    #[test]
    fn only_what_the_user_sent_is_recalled_without_repeats() {
        let mut task = message("task", "the task's answer");
        if let ItemContent::UserMessage { task_result, .. } = &mut task.content {
            *task_result = Some("child".into());
        }
        let items = [
            message("m1", " a "),
            ThreadItem {
                content: ItemContent::AssistantMessage {
                    text: "reply".into(),
                },
                ..message("r1", "")
            },
            task,
            message("m2", "a"),
            written_by("agent", "a task from another thread", MessageAuthor::Agent),
            written_by("compact", "/compact", MessageAuthor::Hoshi),
            message("typed-compact", "/compact"),
            message("m3", "  "),
            message("m4", "b"),
        ];
        assert_eq!(
            entries(&items),
            [entry(&["m1", "m2"], "a"), entry(&["m4"], "b")]
        );
    }

    #[test]
    fn steps_back_from_the_newest_and_forward_to_empty() {
        let entries = [entry(&["1"], "a"), entry(&["2"], "b")];
        assert_eq!(step(&entries, None, true), Some(Some(&entries[1])));
        assert_eq!(step(&entries, Some(1), true), Some(Some(&entries[0])));
        assert_eq!(step(&entries, Some(0), true), None);
        assert_eq!(step(&entries, Some(0), false), Some(Some(&entries[1])));
        assert_eq!(step(&entries, Some(1), false), Some(None));
        assert_eq!(step(&entries, None, false), None);
        assert_eq!(step(&[], None, true), None);
    }
}
