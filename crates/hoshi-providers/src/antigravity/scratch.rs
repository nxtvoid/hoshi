//! Sessions hoshi opens for itself, never shown as a thread: to read what the account offers,
//! and to write a title, commit message or pull request without tools.

use super::catalog::{Levels, config_id, config_option, models_of, offered};
use super::{
    Agent, AntigravityAdapter, HANDSHAKE_TIMEOUT, SETTING_TIMEOUT, initialize_params, lock,
};
use crate::jsonrpc::{Connection, Incoming, RpcError};
use hoshi_core::SlashCommand;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant, SystemTime};

const MAX_OUTPUT_CHARS: usize = 128_000;
/// How long an ended session's process may take to let go of its files.
const EXIT_WAIT: Duration = Duration::from_secs(5);
/// How long a session is given to list its commands once it is open.
const COMMANDS_SETTLE: Duration = Duration::from_millis(1_500);
/// How long a later list may take to replace the first.
const COMMANDS_FOLLOW: Duration = Duration::from_millis(300);
/// How often a writing session checks whether the agent reached for more than words.
const REFUSAL_CHECK: Duration = Duration::from_millis(100);
/// How far a file system's clock may lag behind when it stamps what a session made.
const CLOCK_SLACK: Duration = Duration::from_secs(2);
/// How old a folder of a session that never removed it must be to be removed.
const STALE_FOLDER_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const FOLDER_PREFIX: &str = "hoshi-agy-";
/// The largest hooks or MCP configuration a writing session reads to tell it holds none.
const CONFIG_MAX_BYTES: u64 = 64 * 1024;
/// The empty folders `agy` makes in a session's folder as it opens.
const MADE_BY_AGY: [&[&str]; 4] = [
    &[".agents"],
    &[".agents", "skills"],
    &[".gemini"],
    &[".gemini", "skills"],
];
const PREAMBLE: &str = "Use only the input below. Do not use tools, read or write files, run commands, or ask questions.\nReturn only the requested JSON object.";

/// What the agent did while it wrote: the text it streamed, and whether it reached for more.
#[derive(Default)]
struct Writing {
    text: Mutex<String>,
    refused: AtomicBool,
    connection: Mutex<Option<Connection>>,
    session_id: Mutex<Option<String>>,
}

impl Writing {
    fn receive(&self, incoming: Incoming) {
        match incoming {
            Incoming::Notification { method, params } if method == "session/update" => {
                let update = &params["update"];
                match update["sessionUpdate"].as_str() {
                    Some("tool_call" | "tool_call_update") => {
                        self.refused.store(true, Ordering::SeqCst);
                        return;
                    }
                    Some("agent_message_chunk") => {}
                    _ => return,
                }
                let ours = lock(&self.session_id)
                    .as_deref()
                    .is_some_and(|session_id| params["sessionId"] == session_id);
                if !ours {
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

    /// Whether `answers` tells the prompt ended within `timeout`; `false` as soon as the
    /// agent reached for more than words.
    fn ended(&self, answers: &Receiver<Result<Value, RpcError>>, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.refused.load(Ordering::SeqCst) {
                return false;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            match answers.recv_timeout(left.min(REFUSAL_CHECK)) {
                Ok(answer) => {
                    return matches!(answer, Ok(result) if result["stopReason"] == "end_turn");
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return false,
            }
        }
    }
}

/// A folder of its own for a session.
fn own_folder() -> PathBuf {
    std::env::temp_dir().join(format!("{FOLDER_PREFIX}{}", uuid::Uuid::new_v4()))
}

/// Removes the folders of sessions that ended without removing theirs, once a run.
fn sweep_stale_folders() {
    static SWEPT: Once = Once::new();
    SWEPT.call_once(|| sweep(&std::env::temp_dir(), SystemTime::now()));
}

fn sweep(temp: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(temp) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let ours = name
            .strip_prefix(FOLDER_PREFIX)
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok());
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|made| now.duration_since(made).ok())
            .is_some_and(|age| age >= STALE_FOLDER_AGE);
        if ours && stale && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Whether `root` holds nothing but the empty folders `agy` makes as a session opens.
fn untouched(root: &Path) -> bool {
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = fs::read_dir(&folder) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let path = entry.path();
            let expected = MADE_BY_AGY.iter().any(|segments| {
                segments
                    .iter()
                    .fold(root.to_path_buf(), |path, segment| path.join(segment))
                    == path
            });
            if !expected || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                return false;
            }
            folders.push(path);
        }
    }
    true
}

/// Whether the profile's configuration in `config` runs no hooks and no MCP servers, which
/// would act before a writing session can turn a tool down.
fn runs_nothing(config: &Path) -> bool {
    [("hooks.json", "hooks"), ("mcp_config.json", "mcpServers")]
        .iter()
        .all(|(name, key)| {
            let file = config.join(name);
            let Ok(metadata) = fs::symlink_metadata(&file) else {
                return true;
            };
            if !metadata.is_file() || metadata.len() > CONFIG_MAX_BYTES {
                return false;
            }
            let Ok(text) = fs::read_to_string(&file) else {
                return false;
            };
            if text.trim().is_empty() {
                return true;
            }
            let Ok(configuration) = serde_json::from_str::<Value>(&text) else {
                return false;
            };
            let entries = match &configuration[*key] {
                Value::Null => &configuration,
                entries => entries,
            };
            entries.as_object().is_some_and(serde_json::Map::is_empty)
        })
}

/// Whether every file among `files` there is was made since `since`: the conversation is the
/// one the session opened, not an older one of the same id.
fn made_since(files: &[PathBuf], since: SystemTime) -> bool {
    files
        .iter()
        .filter_map(|file| fs::symlink_metadata(file).ok())
        .all(|metadata| {
            metadata
                .created()
                .or_else(|_| metadata.modified())
                .is_ok_and(|made| made >= since)
        })
}

/// Selects each model the session doesn't run in turn and keeps the `thought_level` option it
/// shows; stops at the first the session doesn't answer.
fn levels(connection: &Connection, session_id: &str, session: &Value) -> Levels {
    let mut levels = Levels::new();
    let Some(option) = config_option(session, "model") else {
        return levels;
    };
    let current = option["currentValue"].as_str().map(str::trim);
    let model = config_id(session, "model");
    for (slug, _) in models_of(session) {
        if current == Some(slug.as_str()) {
            continue;
        }
        let Some(value) = offered(session, "model", &slug) else {
            continue;
        };
        let Ok(answer) = connection.call(
            "session/set_config_option",
            json!({ "sessionId": session_id, "configId": model, "value": value }),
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
        connected: impl FnOnce(&Connection),
        incoming: impl FnMut(Incoming) + Send + 'static,
        work: impl FnOnce(&Connection, &str, &Value) -> Option<T>,
    ) -> Option<T> {
        let binary = self.runnable().ok()?;
        self.profile.prepare().ok()?;
        sweep_stale_folders();
        let started = SystemTime::now()
            .checked_sub(CLOCK_SLACK)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let own = cwd.is_none().then(own_folder);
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
            connected(connection);
            connection
                .call("initialize", initialize_params(), HANDSHAKE_TIMEOUT)
                .ok()?;
            connection
                .call(
                    "authenticate",
                    json!({ "methodId": self.profile.access().id() }),
                    HANDSHAKE_TIMEOUT,
                )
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
            let files = self.profile.conversation_files(&session_id);
            if made_since(&files, started) {
                for file in files {
                    let _ = std::fs::remove_file(&file).or_else(|_| std::fs::remove_dir_all(&file));
                }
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
            |_| {},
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
        if !runs_nothing(&self.profile.config_dir()) {
            return None;
        }
        let own = own_folder();
        fs::create_dir_all(&own).ok()?;
        let writing = Arc::new(Writing::default());
        let reader = writing.clone();
        let text = self.scratch(
            Some(&own),
            |connection| *lock(&writing.connection) = Some(connection.clone()),
            move |incoming| reader.receive(incoming),
            |connection, session_id, session| {
                *lock(&writing.session_id) = Some(session_id.to_owned());
                let mut options = vec![("mode", "default")];
                if let Some(model) = model.and_then(|model| offered(session, "model", model)) {
                    options.push(("model", model));
                }
                for (option, value) in options {
                    let _ = connection.call(
                        "session/set_config_option",
                        json!({
                            "sessionId": session_id,
                            "configId": config_id(session, option),
                            "value": value,
                        }),
                        SETTING_TIMEOUT,
                    );
                }
                let prompt = format!("{PREAMBLE}\n\n{prompt}");
                let answers = connection.request(
                    "session/prompt",
                    json!({
                        "sessionId": session_id,
                        "prompt": [{ "type": "text", "text": prompt }],
                    }),
                );
                let ended = writing.ended(&answers, timeout);
                if !ended {
                    connection.notify("session/cancel", json!({ "sessionId": session_id }));
                }
                let text = lock(&writing.text).trim().to_owned();
                (ended && !writing.refused.load(Ordering::SeqCst) && !text.is_empty())
                    .then_some(text)
            },
        );
        *lock(&writing.connection) = None;
        let text = text.filter(|_| untouched(&own));
        let _ = fs::remove_dir_all(&own);
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("hoshi-scratch-test-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn writing() -> Writing {
        let writing = Writing::default();
        *lock(&writing.session_id) = Some("session-1".into());
        writing
    }

    fn update(session_id: &str, update: Value) -> Incoming {
        Incoming::Notification {
            method: "session/update".into(),
            params: json!({ "sessionId": session_id, "update": update }),
        }
    }

    fn chunk(session_id: &str, text: &str) -> Incoming {
        update(
            session_id,
            json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } }),
        )
    }

    #[test]
    fn a_question_or_a_tool_ends_the_writing() {
        let writing = writing();
        writing.receive(chunk("session-1", "{\"title\":"));
        assert!(!writing.refused.load(Ordering::SeqCst));
        assert_eq!(*lock(&writing.text), "{\"title\":");
        writing.receive(Incoming::Request {
            id: json!(1),
            method: "session/request_permission".into(),
            params: json!({}),
        });
        assert!(writing.refused.load(Ordering::SeqCst));
    }

    #[test]
    fn a_tool_that_needs_no_permission_ends_the_writing_too() {
        for kind in ["tool_call", "tool_call_update"] {
            let writing = writing();
            writing.receive(update(
                "session-1",
                json!({ "sessionUpdate": kind, "toolCallId": "t1", "status": "completed" }),
            ));
            assert!(writing.refused.load(Ordering::SeqCst), "{kind}");
        }
    }

    #[test]
    fn another_sessions_words_are_not_the_answer() {
        let writing = writing();
        writing.receive(chunk("session-2", "elsewhere"));
        writing.receive(chunk("session-1", "here"));
        assert_eq!(*lock(&writing.text), "here");
    }

    #[test]
    fn a_refused_writing_stops_waiting_at_once() {
        let writing = writing();
        let (_sender, answers) = std::sync::mpsc::channel();
        writing.refused.store(true, Ordering::SeqCst);
        let started = Instant::now();
        assert!(!writing.ended(&answers, Duration::from_secs(60)));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_writing_ends_when_its_prompt_does() {
        let writing = writing();
        let (sender, answers) = std::sync::mpsc::channel();
        sender
            .send(Ok(json!({ "stopReason": "end_turn" })))
            .unwrap();
        assert!(writing.ended(&answers, Duration::from_secs(60)));
    }

    #[test]
    fn a_session_folder_with_more_than_agys_empty_folders_was_written_to() {
        let folder = Folder::new("untouched");
        assert!(untouched(&folder.0));
        fs::create_dir_all(folder.0.join(".gemini").join("skills")).unwrap();
        fs::create_dir_all(folder.0.join(".agents").join("skills")).unwrap();
        assert!(untouched(&folder.0));
        fs::write(
            folder.0.join(".gemini").join("skills").join("notes.md"),
            "x",
        )
        .unwrap();
        assert!(!untouched(&folder.0));
        fs::remove_file(folder.0.join(".gemini").join("skills").join("notes.md")).unwrap();
        fs::write(folder.0.join("answer.json"), "{}").unwrap();
        assert!(!untouched(&folder.0));
    }

    #[test]
    fn hooks_or_mcp_servers_in_the_profile_keep_it_from_writing() {
        let folder = Folder::new("config");
        assert!(runs_nothing(&folder.0));
        fs::write(folder.0.join("mcp_config.json"), "").unwrap();
        assert!(runs_nothing(&folder.0));
        fs::write(folder.0.join("mcp_config.json"), r#"{"mcpServers":{}}"#).unwrap();
        assert!(runs_nothing(&folder.0));
        fs::write(
            folder.0.join("hooks.json"),
            r#"{"hooks":{"PreToolUse":[]}}"#,
        )
        .unwrap();
        assert!(!runs_nothing(&folder.0));
        fs::write(folder.0.join("hooks.json"), "{}").unwrap();
        fs::write(
            folder.0.join("mcp_config.json"),
            r#"{"mcpServers":{"files":{"command":"files-server"}}}"#,
        )
        .unwrap();
        assert!(!runs_nothing(&folder.0));
        fs::write(folder.0.join("mcp_config.json"), "{ not json").unwrap();
        assert!(!runs_nothing(&folder.0));
    }

    #[test]
    fn only_a_conversation_made_since_the_session_opened_is_its_own() {
        let folder = Folder::new("made-since");
        let file = folder.0.join("session.db");
        fs::write(&file, "").unwrap();
        let before = SystemTime::now() - Duration::from_secs(60);
        let after = SystemTime::now() + Duration::from_secs(60);
        assert!(made_since(
            &[file.clone(), folder.0.join("missing.db")],
            before
        ));
        assert!(!made_since(&[file], after));
    }

    #[test]
    fn only_stale_session_folders_are_swept() {
        let temp = Folder::new("sweep");
        let stale = temp
            .0
            .join(format!("{FOLDER_PREFIX}{}", uuid::Uuid::new_v4()));
        let other = temp.0.join(format!("{FOLDER_PREFIX}children-test"));
        fs::create_dir_all(&stale).unwrap();
        fs::create_dir_all(&other).unwrap();
        sweep(&temp.0, SystemTime::now());
        assert!(stale.exists());
        sweep(&temp.0, SystemTime::now() + 2 * STALE_FOLDER_AGE);
        assert!(!stale.exists());
        assert!(other.exists());
    }
}
