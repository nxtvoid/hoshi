//! Sessions hoshi opens for itself, never shown as a thread: to read what the account offers,
//! and to write a title, commit message or pull request without tools.

use super::catalog::{Levels, config_option, models_of, offers};
use super::{
    Agent, AntigravityAdapter, HANDSHAKE_TIMEOUT, SETTING_TIMEOUT, initialize_params, lock,
};
use crate::jsonrpc::{Connection, Incoming};
use hoshi_core::SlashCommand;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_OUTPUT_CHARS: usize = 128_000;
/// How long an ended session's process may take to let go of its files.
const EXIT_WAIT: Duration = Duration::from_secs(5);
/// How long a session is given to list its commands once it is open.
const COMMANDS_SETTLE: Duration = Duration::from_millis(1_500);
/// How long a later list may take to replace the first.
const COMMANDS_FOLLOW: Duration = Duration::from_millis(300);
const PREAMBLE: &str = "Use only the input below. Do not use tools, read or write files, run commands, or ask questions.\nReturn only the requested JSON object.";

/// What the agent did while it wrote: the text it streamed, and whether it reached for more.
#[derive(Default)]
struct Writing {
    text: Mutex<String>,
    refused: AtomicBool,
    connection: Mutex<Option<Connection>>,
}

impl Writing {
    fn receive(&self, incoming: Incoming) {
        match incoming {
            Incoming::Notification { method, params } if method == "session/update" => {
                let update = &params["update"];
                if update["sessionUpdate"] != "agent_message_chunk" {
                    return;
                }
                let Some(chunk) = update["content"]["text"].as_str() else {
                    return;
                };
                let mut text = lock(&self.text);
                if text.len() + chunk.len() > MAX_OUTPUT_CHARS {
                    self.refused.store(true, Ordering::SeqCst);
                } else {
                    text.push_str(chunk);
                }
            }
            Incoming::Notification { .. } => {}
            Incoming::Request { id, method, .. } => {
                self.refused.store(true, Ordering::SeqCst);
                let connection = lock(&self.connection).clone();
                if let Some(connection) = connection {
                    if method == "session/request_permission" {
                        connection.reply(&id, json!({ "outcome": { "outcome": "cancelled" } }));
                    } else {
                        connection.reply_error(&id, -32601, "not supported while writing");
                    }
                }
            }
        }
    }
}

/// Selects each model the session doesn't run in turn and keeps the `thought_level` option it
/// shows; stops at the first the session doesn't answer.
fn levels(connection: &Connection, session_id: &str, session: &Value) -> Levels {
    let mut levels = Levels::new();
    let Some(option) = config_option(session, "model") else {
        return levels;
    };
    let current = option["currentValue"].as_str();
    for (slug, _) in models_of(session) {
        if current == Some(slug.as_str()) {
            continue;
        }
        let Ok(answer) = connection.call(
            "session/set_config_option",
            json!({ "sessionId": session_id, "configId": "model", "value": slug }),
            SETTING_TIMEOUT,
        ) else {
            break;
        };
        if answer["configOptions"].is_array() {
            let level = config_option(&answer, "thought_level").cloned();
            levels.insert(slug, level.unwrap_or(Value::Null));
        }
    }
    levels
}

impl AntigravityAdapter {
    /// Opens a session in `cwd`, else in a folder of its own, and runs `work` on it, then ends
    /// the session and removes its conversation and the folder it made.
    fn scratch<T>(
        &self,
        cwd: Option<&Path>,
        incoming: impl FnMut(Incoming) + Send + 'static,
        work: impl FnOnce(&Connection, &str, &Value) -> Option<T>,
    ) -> Option<T> {
        let binary = self.runnable().ok()?;
        self.profile.prepare().ok()?;
        let own = cwd
            .is_none()
            .then(|| std::env::temp_dir().join(format!("hoshi-agy-{}", uuid::Uuid::new_v4())));
        if let Some(own) = &own {
            std::fs::create_dir_all(own).ok()?;
        }
        let cwd: PathBuf = cwd.map_or_else(|| own.clone().unwrap_or_default(), Path::to_path_buf);
        let mut command = self.command(&binary);
        command.current_dir(&cwd);
        let opened = Agent::spawn(command).ok().map(|mut agent| {
            let connection = agent.connect(incoming, || {});
            (agent, connection)
        });
        let mut session_id = None;
        let result = opened.as_ref().and_then(|(_, connection)| {
            connection
                .call("initialize", initialize_params(), HANDSHAKE_TIMEOUT)
                .ok()?;
            let session = connection
                .call(
                    "session/new",
                    json!({ "cwd": cwd, "mcpServers": [] }),
                    HANDSHAKE_TIMEOUT,
                )
                .ok()?;
            session_id = Some(session["sessionId"].as_str()?.to_owned());
            work(connection, session_id.as_deref()?, &session)
        });
        if let Some((agent, connection)) = opened {
            connection.close();
            agent.kill();
            agent.wait_exit(EXIT_WAIT);
        }
        if let Some(session_id) = session_id {
            for file in self.profile.conversation_files(&session_id) {
                let _ = std::fs::remove_file(&file).or_else(|_| std::fs::remove_dir_all(&file));
            }
        }
        if let Some(own) = own {
            let _ = std::fs::remove_dir_all(own);
        }
        result
    }

    /// What a new session offers: its models, thinking levels and modes, and the thinking
    /// levels each of its other models shows once selected.
    pub(super) fn probe(&self) -> Option<(Value, Levels)> {
        self.scratch(
            None,
            |_| {},
            |connection, session_id, session| {
                Some((session.clone(), levels(connection, session_id, session)))
            },
        )
    }

    /// The commands a session in `cwd` lists, its workspace's own among them.
    pub(super) fn commands(&self, cwd: &Path) -> Option<Vec<SlashCommand>> {
        let (sender, listed) = std::sync::mpsc::channel();
        self.scratch(
            Some(cwd),
            move |incoming| {
                if let Incoming::Notification { method, params } = incoming
                    && method == "session/update"
                    && params["update"]["sessionUpdate"] == "available_commands_update"
                {
                    let _ = sender.send(super::catalog::commands(&params["update"]));
                }
            },
            |_, _, _| {
                let mut commands = listed.recv_timeout(COMMANDS_SETTLE).ok()?;
                while let Ok(later) = listed.recv_timeout(COMMANDS_FOLLOW) {
                    commands = later;
                }
                Some(commands)
            },
        )
    }

    /// The agent's answer to `prompt`, written with no tool and no question; `None` when it
    /// reached for one, ran out of time or wrote nothing.
    pub(super) fn write(
        &self,
        prompt: &str,
        model: Option<&str>,
        timeout: Duration,
    ) -> Option<String> {
        let writing = Arc::new(Writing::default());
        let reader = writing.clone();
        let text = self.scratch(
            None,
            move |incoming| reader.receive(incoming),
            |connection, session_id, session| {
                *lock(&writing.connection) = Some(connection.clone());
                let mut options = vec![("mode", "default")];
                if let Some(model) = model.filter(|model| offers(session, "model", model)) {
                    options.push(("model", model));
                }
                for (option, value) in options {
                    let _ = connection.call(
                        "session/set_config_option",
                        json!({ "sessionId": session_id, "configId": option, "value": value }),
                        SETTING_TIMEOUT,
                    );
                }
                let prompt = format!("{PREAMBLE}\n\n{prompt}");
                let answer = connection
                    .request(
                        "session/prompt",
                        json!({
                            "sessionId": session_id,
                            "prompt": [{ "type": "text", "text": prompt }],
                        }),
                    )
                    .recv_timeout(timeout);
                let ended = matches!(&answer, Ok(Ok(result)) if result["stopReason"] == "end_turn");
                if !ended {
                    connection.notify("session/cancel", json!({ "sessionId": session_id }));
                }
                let text = lock(&writing.text).trim().to_owned();
                (ended && !writing.refused.load(Ordering::SeqCst) && !text.is_empty())
                    .then_some(text)
            },
        );
        *lock(&writing.connection) = None;
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_or_a_tool_ends_the_writing() {
        let writing = Writing::default();
        writing.receive(Incoming::Notification {
            method: "session/update".into(),
            params: json!({ "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "{\"title\":" },
            } }),
        });
        assert!(!writing.refused.load(Ordering::SeqCst));
        assert_eq!(*lock(&writing.text), "{\"title\":");
        writing.receive(Incoming::Request {
            id: json!(1),
            method: "session/request_permission".into(),
            params: json!({}),
        });
        assert!(writing.refused.load(Ordering::SeqCst));
    }
}
