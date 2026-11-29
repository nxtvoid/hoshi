//! `send_to_user`: Markdown the agent shows the user in its thread mid-turn, as written.

use crate::{State, delegation, now};
use hoshi_core::{Event, ItemContent, ThreadItem};
use serde_json::{Value, json};

pub(crate) const TOOL: &str = "send_to_user";
pub(crate) const MAX_CHARS: usize = 4_000;
const SHOWN: &str = "Shown to the user. Don't repeat it.";

impl State {
    pub(crate) fn send_to_user(
        &mut self,
        caller: &str,
        arguments: &Value,
    ) -> Result<Value, String> {
        let text = arguments["message"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .ok_or("`message` is empty")?;
        if text.chars().nth(MAX_CHARS).is_some() {
            return Err(format!("`message` is over {MAX_CHARS} characters"));
        }
        let running = self
            .model
            .thread(caller)
            .ok_or("this thread no longer exists")?
            .active_turn_id
            .is_some();
        if !running {
            return Err("send_to_user works only while this thread's turn runs".into());
        }
        let now = now();
        let item = ThreadItem {
            id: delegation::new_id(),
            thread_id: caller.to_owned(),
            created_at: now.clone(),
            content: ItemContent::MessageToUser {
                text: text.to_owned(),
            },
        };
        self.commit(&[Event::ItemAdded { item }], &now)
            .map_err(|error| error.to_string())?;
        Ok(json!({ "next": SHOWN }))
    }
}
