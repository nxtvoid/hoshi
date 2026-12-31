//! Secrets an agent asks the user for, as t3code's `request_secret`: the user types it in a
//! card, and the agent gets a file to read inside its commands, never the value.

use crate::{Engine, State, delegation, lock};
use hoshi_core::{
    Command, CommandError, ItemContent, ProviderOutput, RequestResponse, RequestStatus,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

pub(crate) const DEFAULT_WAIT: Duration = Duration::from_secs(10 * 60);
const MAX_WAIT: Duration = Duration::from_secs(60 * 60);
const CHECK_EVERY: Duration = Duration::from_secs(1);
/// Secret files go once they are this old.
const KEEP: Duration = Duration::from_secs(24 * 60 * 60);

const SAVED_NOTE: &str = "Read the file only inside the command that needs it, such as \"$(cat <file>)\", and never print or copy its contents. It is deleted after 24 hours.";
const DECLINED_NOTE: &str = "The user declined. Don't ask for it in chat or another way; say what's blocked and go on without it.";
const CANCELLED_NOTE: &str =
    "The card closed with the turn. Ask again only if the secret is still needed.";
const TIMED_OUT_NOTE: &str =
    "No answer in time. Don't ask in chat; ask again only if it is still needed.";

/// Writes `value` to a new file of its own under `dir`, after clearing out old ones.
pub(crate) fn save(dir: &Path, value: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    forget_old(dir);
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    let name: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let path = dir.join(name);
    std::fs::write(&path, value).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| error.to_string())?;
    }
    Ok(path)
}

/// Deletes the secret files older than a day.
pub(crate) fn forget_old(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > KEEP);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn saved(path: &Path) -> Value {
    json!({ "status": "saved", "file": path.to_string_lossy(), "note": SAVED_NOTE })
}

fn unsaved(status: &str, note: &str) -> Value {
    json!({ "status": status, "note": note })
}

/// The `request_secret` tool: shows the card in the caller's thread and waits for the user.
/// A `value` the user already pasted is saved at once, with no card.
pub(crate) fn request_secret(
    state: &Weak<Mutex<State>>,
    caller: &str,
    arguments: &Value,
) -> Result<Value, String> {
    let text = |key: &str| {
        arguments[key]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    if let Some(value) = text("value") {
        let shared = state.upgrade().ok_or("hoshi is closing")?;
        let dir = lock(&shared).secrets_dir.clone();
        return save(&dir, &value).map(|path| saved(&path));
    }
    let label = text("label").ok_or("label is required")?;
    let reason = text("reason").ok_or("reason is required")?;
    let wait = arguments["timeoutMs"]
        .as_u64()
        .map_or(DEFAULT_WAIT, Duration::from_millis)
        .clamp(CHECK_EVERY, MAX_WAIT);
    let content = ItemContent::SecretRequest {
        label,
        reason,
        placeholder: text("placeholder"),
        status: RequestStatus::Pending,
        saved: None,
    };
    Ok(
        match ask(state, caller, content, wait, |state| {
            &mut state.secret_waits
        })? {
            Asked::Answered(Some(path)) => saved(&path),
            Asked::Answered(None) => unsaved("declined", DECLINED_NOTE),
            Asked::Cancelled => unsaved("cancelled", CANCELLED_NOTE),
            Asked::TimedOut => unsaved("timed_out", TIMED_OUT_NOTE),
        },
    )
}

/// How a card in a thread ended.
#[derive(Clone)]
pub(crate) enum Asked<T> {
    Answered(T),
    /// It closed with the turn.
    Cancelled,
    TimedOut,
}

/// The calls waiting for a card.
pub(crate) struct Waiting<T> {
    turn_id: String,
    calls: Vec<mpsc::Sender<Asked<T>>>,
    until: Instant,
}

impl<T> Waiting<T> {
    #[cfg(test)]
    pub(crate) fn calls(&self) -> usize {
        self.calls.len()
    }
}

/// The calls waiting for the user, by request id.
pub(crate) type Waits<T> = HashMap<String, Waiting<T>>;

/// Tells every call waiting for the card how it ended.
pub(crate) fn settle<T: Clone>(waits: &mut Waits<T>, request_id: &str, how: &Asked<T>) {
    for call in waits
        .remove(request_id)
        .into_iter()
        .flat_map(|card| card.calls)
    {
        let _ = call.send(how.clone());
    }
}

/// A call's place among those waiting for a card.
pub(crate) struct Card<T> {
    request_id: String,
    ending: mpsc::Receiver<Asked<T>>,
}

/// Shows `content` as a card in the caller's thread, open for `wait`.
pub(crate) fn open<T>(
    state: &mut State,
    caller: &str,
    content: ItemContent,
    wait: Duration,
    waits: fn(&mut State) -> &mut Waits<T>,
) -> Result<Card<T>, String> {
    let turn_id = state
        .model
        .thread(caller)
        .and_then(|thread| thread.active_turn_id.clone())
        .ok_or("this thread has no running turn to ask in")?;
    let request_id = delegation::new_id();
    let (call, ending) = mpsc::channel();
    let opened = ProviderOutput::RequestOpened {
        request_id: request_id.clone(),
        content,
    };
    state.record(caller, &turn_id, opened);
    let waiting = Waiting {
        turn_id,
        calls: vec![call],
        until: Instant::now() + wait,
    };
    waits(state).insert(request_id.clone(), waiting);
    Ok(Card { request_id, ending })
}

/// Waits for a card another call opened, which stays open for `wait` from now at least.
pub(crate) fn join<T>(waits: &mut Waits<T>, request_id: &str, wait: Duration) -> Option<Card<T>> {
    let waiting = waits.get_mut(request_id)?;
    let (call, ending) = mpsc::channel();
    waiting.calls.push(call);
    waiting.until = waiting.until.max(Instant::now() + wait);
    Some(Card {
        request_id: request_id.to_owned(),
        ending,
    })
}

impl<T: Clone> Card<T> {
    /// Tells the calls waiting for the card that it closed with the turn, or closes it once
    /// its time is over.
    pub(crate) fn check(
        &self,
        state: &mut State,
        caller: &str,
        waits: fn(&mut State) -> &mut Waits<T>,
        now: Instant,
    ) {
        if state.model.pending_request(&self.request_id).is_none() {
            settle(waits(state), &self.request_id, &Asked::Cancelled);
            return;
        }
        let expired = waits(state)
            .get(&self.request_id)
            .filter(|card| now >= card.until)
            .map(|card| card.turn_id.clone());
        if let Some(turn_id) = expired {
            let withdrawn = ProviderOutput::RequestWithdrawn {
                request_id: self.request_id.clone(),
            };
            state.record(caller, &turn_id, withdrawn);
            settle(waits(state), &self.request_id, &Asked::TimedOut);
        }
    }
}

/// Waits for every card to end, each in its own time, and returns how they did. It holds on
/// to nothing meanwhile, so hoshi can close.
pub(crate) fn wait_all<T: Clone>(
    cards: &[Card<T>],
    weak: &Weak<Mutex<State>>,
    caller: &str,
    waits: fn(&mut State) -> &mut Waits<T>,
) -> Result<Vec<Asked<T>>, String> {
    let mut endings = Vec::with_capacity(cards.len());
    while let Some(card) = cards.get(endings.len()) {
        match card.ending.recv_timeout(CHECK_EVERY) {
            Ok(how) => endings.push(how),
            Err(RecvTimeoutError::Disconnected) => endings.push(Asked::Cancelled),
            Err(RecvTimeoutError::Timeout) => {
                let shared = weak.upgrade().ok_or("hoshi is closing")?;
                let mut state = lock(&shared);
                for card in &cards[endings.len()..] {
                    card.check(&mut state, caller, waits, Instant::now());
                }
            }
        }
    }
    Ok(endings)
}

/// Shows `content` as a card in the caller's thread and waits for the user.
pub(crate) fn ask<T: Clone>(
    weak: &Weak<Mutex<State>>,
    caller: &str,
    content: ItemContent,
    wait: Duration,
    waits: fn(&mut State) -> &mut Waits<T>,
) -> Result<Asked<T>, String> {
    let card = {
        let shared = weak.upgrade().ok_or("hoshi is closing")?;
        let mut state = lock(&shared);
        open(&mut state, caller, content, wait, waits)?
    };
    let ended = wait_all(&[card], weak, caller, waits)?;
    Ok(ended.into_iter().next().unwrap_or(Asked::Cancelled))
}

impl Engine {
    /// The user's answer to a secret request: the value to keep, or `None` to decline. The
    /// value only reaches a file; the transcript records whether one was saved.
    pub fn answer_secret_request(
        &self,
        thread_id: &str,
        request_id: &str,
        secret: Option<&str>,
    ) -> Result<(), CommandError> {
        let mut state = lock(&self.state);
        let asked = state.model.pending_request(request_id).is_some_and(|item| {
            item.thread_id == thread_id && matches!(item.content, ItemContent::SecretRequest { .. })
        });
        if !asked {
            return Err(CommandError::RequestNotPending {
                request_id: request_id.to_owned(),
            });
        }
        let path = match secret.map(str::trim).filter(|value| !value.is_empty()) {
            Some(value) => Some(
                save(&state.secrets_dir, value)
                    .map_err(|detail| CommandError::Internal { detail })?,
            ),
            None => None,
        };
        let saved = path.is_some();
        settle(&mut state.secret_waits, request_id, &Asked::Answered(path));
        state.run_command(Command::RequestRespond {
            answer_attachments: Vec::new(),
            thread_id: thread_id.to_owned(),
            request_id: request_id.to_owned(),
            response: RequestResponse::Secret { saved },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_gets_a_file_of_its_own_and_old_ones_go() {
        let dir = std::env::temp_dir().join(format!("hoshi-secrets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = save(&dir, "token-1").unwrap();
        let second = save(&dir, "token-2").unwrap();
        let old = std::fs::File::options().write(true).open(&first).unwrap();
        old.set_modified(SystemTime::now() - KEEP - Duration::from_secs(60))
            .unwrap();
        drop(old);

        let third = save(&dir, "token-3").unwrap();

        assert_ne!(second, third);
        assert!(!first.exists());
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "token-2");
        assert_eq!(std::fs::read_to_string(&third).unwrap(), "token-3");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
