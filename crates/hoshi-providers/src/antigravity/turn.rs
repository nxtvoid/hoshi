use super::catalog::{config_id, config_option, offered, offers};
use super::children::Children;
use super::daemons::Daemons;
use super::edits::Edits;
use super::outcome::{SessionLog, failure as ended_on};
use super::profile::Profile;
use super::protocol::{
    Unlisted, antigravity_instructions, changed_paths, instructions_meta, normalize,
    runs_hoshi_tool,
};
use super::questions::{self, Form};
use super::{HANDSHAKE_TIMEOUT, RESUME_TIMEOUT, SETTING_TIMEOUT, failure, initialize_params, lock};
use crate::acp::{Translator, normalize_tool};
use crate::jsonrpc::{Connection, Incoming, RpcError};
use crate::{McpServer, OutputSink, TurnAttachment, TurnRequest, truncate_json};
use base64::Engine as _;
use hoshi_core::{
    AccessMode, ApprovalDecision, ItemContent, MessageAttachment, ProcessMisfit, ProviderOutput,
    RequestResponse, RequestStatus, StartupPhase, TurnFailure, TurnOutcome,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

const APPROVAL_INPUT_MAX_CHARS: usize = 2_000;
/// The largest text file a prompt carries whole; a larger one goes as a link to it.
const EMBEDDED_TEXT_MAX_BYTES: u64 = 1024 * 1024;
/// The largest image a prompt carries whole; a larger one goes as a link to it.
const IMAGE_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// The images `agy` reads.
const IMAGE_TYPES: [&str; 4] = ["image/bmp", "image/jpeg", "image/png", "image/webp"];
const IMPLEMENT_PLAN: &str = "The plan is approved. Implement it now.";
/// A plan written this long before its prompt was sent is still that prompt's.
const PLAN_CLOCK_SLACK: Duration = Duration::from_secs(1);
/// How long a prompt may go without a word from `agy`, nothing at work and nobody asked,
/// before the turn stops waiting for its answer.
const PROMPT_SILENCE: Duration = Duration::from_secs(15 * 60);
const SILENCE_CHECK: Duration = Duration::from_secs(30);
const SECURITY_WARNING_MAX_CHARS: usize = 512;
/// How long a turn whose agent stopped answering waits for the process's end to tell why.
const EXIT_WAIT: Duration = Duration::from_secs(5);
const EXIT_POLL: Duration = Duration::from_millis(20);
/// How long `/compact` waits for a session's `available_commands_update`.
const LOADED_COMMANDS_WAIT: Duration = Duration::from_secs(2);

/// A request the agent waits on the user for.
enum Pending {
    Approval(Permission),
    /// A question asked as a permission, with the option id each label picks.
    Choice(Permission, Vec<(String, String)>),
    /// An `elicitation/create` form.
    Form {
        id: Value,
        form: Form,
    },
}

/// Messages the user sent the turn while its prompt ran, each a prompt of its own: `agy`
/// answers the one before with `end_turn` and goes on under it.
#[derive(Default)]
struct Steering {
    /// Whether a prompt runs that more can join.
    open: bool,
    prompts: VecDeque<Steered>,
    capabilities: Capabilities,
}

/// A message sent to the prompt at work: where its answer arrives, and the conversation's log
/// as it was sent.
struct Steered {
    answers: mpsc::Receiver<Result<Value, RpcError>>,
    log: Option<SessionLog>,
}

/// A permission the agent waits for.
struct Permission {
    id: Value,
    /// Option ids by kind, such as `allow_once`.
    options: HashMap<String, String>,
}

/// What `initialize` said the agent takes.
#[derive(Debug, Default, Clone, Copy)]
struct Capabilities {
    images: bool,
    embedded_text: bool,
    system_prompt: bool,
}

impl Capabilities {
    fn of(initialized: &Value) -> Self {
        let agent = &initialized["agentCapabilities"];
        Self {
            images: agent["promptCapabilities"]["image"] == true,
            embedded_text: agent["promptCapabilities"]["embeddedContext"] == true,
            system_prompt: agent["_meta"]["antigravity"]["systemPrompt"]["append"] == true,
        }
    }
}

/// What a process was started with, which a later turn shares to run in it.
struct Launch {
    cwd: String,
    environment: Vec<(String, String)>,
    mcp: Option<McpServer>,
}

/// Compaction lifecycle for the active or just-finished turn; leaf lock, never held
/// while calling `sink` (which may re-enter `next()`).
#[derive(Debug, Default)]
struct CompactionState {
    manual_turn: bool,
    manual_settled: bool,
    manual_id: Option<String>,
    open_compactions: Vec<Option<String>>,
    synthetically_settled_ids: HashSet<String>,
}

impl CompactionState {
    fn reset_turn(&mut self) {
        self.manual_turn = false;
        self.manual_settled = false;
        self.manual_id = None;
        self.open_compactions.clear();
    }
}

/// A turn's state, shared by the thread that runs it and the one that reads the agent. A
/// process kept for its daemons runs the thread's next turns with it too.
pub(super) struct Turn {
    sink: Mutex<OutputSink>,
    /// Orders a woken turn against the thread's next one; never held while the sink runs, which
    /// may start that next turn.
    lifecycle: Mutex<()>,
    translator: Mutex<Translator>,
    unlisted: Mutex<Unlisted>,
    session_id: Mutex<Option<String>>,
    /// While a session resumes, what the agent sends of its history is already shown.
    resuming: AtomicBool,
    finished: AtomicBool,
    cancelled: AtomicBool,
    requests: Mutex<HashMap<String, Pending>>,
    access: Mutex<AccessMode>,
    /// The MCP servers every session of the turn reaches.
    mcp_servers: Vec<Value>,
    profile: Profile,
    /// The subagents the session started, once it is open.
    children: Mutex<Option<Children>>,
    /// The plan proposal the turn waits on, and where its answer goes.
    plan_answer: Mutex<Option<(String, mpsc::Sender<RequestResponse>)>>,
    connection: Mutex<Option<Connection>>,
    /// Sets this turn's request ids apart from those of the thread's other turns.
    nonce: Mutex<String>,
    /// When `agy` last sent anything.
    heard: Mutex<Instant>,
    steering: Mutex<Steering>,
    edits: Mutex<Edits>,
    daemons: Mutex<Daemons>,
    /// Whether the process stays after a completed turn, for the daemons it runs.
    lingering: AtomicBool,
    /// Whether `agy` answers by itself, outside any prompt, as a daemon ended.
    woke: AtomicBool,
    /// Counts the turns the process ran, woken ones included.
    turns: AtomicU64,
    /// Whether the process is gone.
    exited: AtomicBool,
    /// Ends the process and the connection to it.
    shutdown: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The session's options, as it opened.
    session: Mutex<Value>,
    /// Slash command names each session advertised via `available_commands_update`.
    advertised_commands: Mutex<HashMap<String, HashSet<String>>>,
    commands_updated: Condvar,
    /// Whether the active turn is running `/compact`.
    compacting: AtomicBool,
    compaction_state: Mutex<CompactionState>,
    /// Whether the active turn completed via silence fallback rather than a prompt response.
    silent_completion: AtomicBool,
    /// Sessions that need inline instructions on their next non-compacting prompt, shared
    /// across processes by the adapter.
    sessions_needing_instructions: Arc<Mutex<HashSet<String>>>,
    launch: Launch,
}

impl Turn {
    pub(super) fn new(
        sink: OutputSink,
        request: &TurnRequest,
        mcp_servers: Vec<Value>,
        profile: Profile,
        sessions_needing_instructions: Arc<Mutex<HashSet<String>>>,
    ) -> Self {
        Self {
            sink: Mutex::new(sink),
            lifecycle: Mutex::default(),
            translator: Mutex::default(),
            unlisted: Mutex::default(),
            session_id: Mutex::default(),
            resuming: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            requests: Mutex::default(),
            access: Mutex::new(request.access_mode),
            mcp_servers,
            profile,
            children: Mutex::default(),
            plan_answer: Mutex::default(),
            connection: Mutex::default(),
            nonce: Mutex::new(nonce()),
            heard: Mutex::new(Instant::now()),
            steering: Mutex::default(),
            edits: Mutex::default(),
            daemons: Mutex::default(),
            lingering: AtomicBool::new(false),
            woke: AtomicBool::new(false),
            turns: AtomicU64::new(0),
            exited: AtomicBool::new(false),
            shutdown: Mutex::default(),
            session: Mutex::default(),
            advertised_commands: Mutex::default(),
            commands_updated: Condvar::new(),
            compacting: AtomicBool::new(false),
            compaction_state: Mutex::default(),
            silent_completion: AtomicBool::new(false),
            sessions_needing_instructions,
            launch: Launch {
                cwd: request.cwd.clone(),
                environment: request.environment.clone(),
                mcp: request.mcp.clone(),
            },
        }
    }

    /// What ends the process, once no turn needs it.
    pub(super) fn on_shutdown(&self, shutdown: Box<dyn FnOnce() + Send>) {
        *lock(&self.shutdown) = Some(shutdown);
    }

    pub(super) fn shut_down(&self) {
        let shutdown = lock(&self.shutdown).take();
        if let Some(shutdown) = shutdown {
            shutdown();
        }
    }

    pub(super) fn lingers(&self) -> bool {
        self.lingering.load(Ordering::SeqCst)
    }

    /// Whether the kept process has work of `agy`'s own ahead, such as a wake it scheduled.
    pub(super) fn awaits_work(&self) -> bool {
        self.is_finished() && self.lingers() && lock(&self.daemons).awaits()
    }

    /// Whether `task_id` is a daemon the kept process runs between turns.
    pub(super) fn runs_daemon(&self, task_id: &str) -> bool {
        self.is_finished() && self.lingers() && lock(&self.daemons).runs(task_id)
    }

    /// Ends the turn: a completed one keeps the process for the thread's next turn and the
    /// daemons it left running, whose calls end as their commands go on in the background.
    pub(super) fn end(&self, outcome: TurnOutcome) {
        let stays = outcome == TurnOutcome::Completed && !self.cancelled.load(Ordering::SeqCst);
        if !stays {
            self.lingering.store(false, Ordering::SeqCst);
            self.finish(outcome);
            self.shut_down();
            return;
        }
        self.publish_daemons(|daemons| {
            if self.is_finished() {
                return Vec::new();
            }
            let Some(report) = daemons.settle() else {
                return Vec::new();
            };
            let mut outputs = Vec::new();
            let mut translator = lock(&self.translator);
            for id in daemons.ids() {
                outputs.extend(translator.update(&json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": id, "status": "completed",
                })));
            }
            drop(translator);
            outputs.push(report);
            outputs
        });
        self.lingering.store(true, Ordering::SeqCst);
        self.finish(outcome);
    }

    /// Changes the daemons and reports what `change` returns, in the order of the changes.
    fn publish_daemons(&self, change: impl FnOnce(&mut Daemons) -> Vec<ProviderOutput>) {
        let mut sink = lock(&self.sink);
        let outputs = change(&mut lock(&self.daemons));
        for output in outputs {
            sink(output);
        }
    }

    /// Readies the kept process for the thread's next turn; the connection to run it on.
    /// Refused when the request needs a process of its own.
    pub(super) fn next(&self, request: &TurnRequest) -> Result<Connection, ProcessMisfit> {
        let _lifecycle = lock(&self.lifecycle);
        if !self.is_finished() || self.woke.load(Ordering::SeqCst) {
            return Err(ProcessMisfit::Busy);
        }
        if !self.lingers() {
            return Err(ProcessMisfit::Ended);
        }
        let session_id = lock(&self.session_id)
            .clone()
            .ok_or(ProcessMisfit::Session)?;
        if !crate::same_folder(&request.cwd, &self.launch.cwd) {
            return Err(ProcessMisfit::Folder);
        }
        if request.environment != self.launch.environment {
            return Err(ProcessMisfit::Environment);
        }
        if request.mcp != self.launch.mcp {
            return Err(ProcessMisfit::Mcp);
        }
        if request.fork_session || request.resume_session_at.is_some() {
            return Err(ProcessMisfit::ConversationPoint);
        }
        if request.resume_session_id.as_deref() != Some(session_id.as_str()) {
            return Err(ProcessMisfit::Session);
        }
        let connection = self.connection().ok_or(ProcessMisfit::Ended)?;
        self.turns.fetch_add(1, Ordering::SeqCst);
        self.cancelled.store(false, Ordering::SeqCst);
        lock(&self.requests).clear();
        lock(&self.plan_answer).take();
        *lock(&self.access) = request.access_mode;
        *lock(&self.nonce) = nonce();
        *lock(&self.heard) = Instant::now();
        *lock(&self.edits) = Edits::default();
        let mut steering = lock(&self.steering);
        steering.open = false;
        steering.prompts.clear();
        drop(steering);
        *lock(&self.children) = Some(Children::new(
            self.profile.brain_dir(),
            session_id,
            SystemTime::now(),
        ));
        self.lingering.store(false, Ordering::SeqCst);
        self.compacting.store(false, Ordering::SeqCst);
        self.silent_completion.store(false, Ordering::SeqCst);
        lock(&self.compaction_state).reset_turn();
        self.finished.store(false, Ordering::SeqCst);
        Ok(connection)
    }

    /// Runs the thread's next turn on the session the process keeps.
    pub(super) fn run_next(&self, connection: &Connection, request: &TurnRequest) -> TurnOutcome {
        let Some(session_id) = lock(&self.session_id).clone() else {
            return TurnOutcome::Failed {
                reason: TurnFailure::ProcessExited {
                    detail: String::new(),
                },
            };
        };
        let session = lock(&self.session).clone();
        self.emit(vec![ProviderOutput::SessionStarted {
            session_id: session_id.clone(),
        }]);
        self.converse(connection, request, &session_id, &session)
    }

    /// `agy` answers by itself after its turn completed: a turn of its own, reported as woken.
    fn wake(&self) {
        let lifecycle = lock(&self.lifecycle);
        if !self.is_finished() || !self.lingers() {
            return;
        }
        self.turns.fetch_add(1, Ordering::SeqCst);
        *lock(&self.nonce) = nonce();
        *lock(&self.heard) = Instant::now();
        if let Some(session_id) = lock(&self.session_id).clone() {
            *lock(&self.children) = Some(Children::new(
                self.profile.brain_dir(),
                session_id,
                SystemTime::now(),
            ));
        }
        self.cancelled.store(false, Ordering::SeqCst);
        self.compacting.store(false, Ordering::SeqCst);
        self.silent_completion.store(false, Ordering::SeqCst);
        lock(&self.compaction_state).reset_turn();
        self.woke.store(true, Ordering::SeqCst);
        self.finished.store(false, Ordering::SeqCst);
        drop(lifecycle);
        lock(&self.sink)(ProviderOutput::Woke);
    }

    /// Whether a woken turn has nothing left open: no call of its own but the daemons, and
    /// nobody asked.
    fn woken_idle(&self) -> bool {
        if !lock(&self.requests).is_empty() {
            return false;
        }
        let daemons = lock(&self.daemons).ids();
        !lock(&self.translator)
            .open_calls()
            .any(|call| !daemons.iter().any(|daemon| daemon == call))
    }

    /// Ends the turn `agy` gave by itself: stopped, it keeps the process for its daemons.
    fn end_woken(&self) {
        if self.cancelled.load(Ordering::SeqCst) {
            self.finish(TurnOutcome::Interrupted);
        } else {
            self.end(TurnOutcome::Completed);
        }
    }

    /// Stops the turn `agy` gives by itself, which no prompt ends: it ends at once, and the
    /// process stays for its daemons. Whether the turn was such a one.
    pub(super) fn stop_woken(self: &Arc<Self>) -> bool {
        let lifecycle = lock(&self.lifecycle);
        if self.is_finished() || !self.woke.swap(false, Ordering::SeqCst) {
            return false;
        }
        drop(lifecycle);
        self.cancel();
        let turn = self.clone();
        std::thread::spawn(move || turn.finish(TurnOutcome::Interrupted));
        true
    }

    /// Which of the process's turns runs, to tell it from a later one.
    pub(super) fn turn_number(&self) -> u64 {
        self.turns.load(Ordering::SeqCst)
    }

    pub(super) fn has_exited(&self) -> bool {
        self.exited.load(Ordering::SeqCst)
    }

    /// Reports what happens to the daemons between turns.
    fn emit_between(&self, outputs: Vec<ProviderOutput>) {
        if outputs.is_empty() {
            return;
        }
        let mut sink = lock(&self.sink);
        for output in outputs {
            sink(output);
        }
    }

    pub(super) fn attach(&self, connection: Connection) {
        *lock(&self.connection) = Some(connection);
    }

    pub(super) fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    fn emit(&self, outputs: Vec<ProviderOutput>) {
        if outputs.is_empty() {
            return;
        }
        let mut sink = lock(&self.sink);
        if self.is_finished() {
            return;
        }
        for output in outputs {
            sink(output);
        }
    }

    /// Ends the turn once, after what it and its subagents still streamed.
    pub(super) fn finish(&self, outcome: TurnOutcome) {
        if self.is_finished() {
            return;
        }
        lock(&self.plan_answer).take();
        let orphans: Vec<Pending> = lock(&self.requests).drain().map(|(_, open)| open).collect();
        if let Some(connection) = self.connection().filter(|_| !orphans.is_empty()) {
            for pending in orphans {
                turn_down(&connection, pending);
            }
        }
        let child_outputs = lock(&self.children).as_mut().map(Children::finish);
        let inline_instructions = !lock(&self.steering).capabilities.system_prompt;
        let session_id = lock(&self.session_id).clone();
        let mut sink = lock(&self.sink);
        if self.finished.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut outputs = Vec::new();
        {
            let mut translator = lock(&self.translator);
            translator.flush(&mut outputs);
            translator.settle();
        }
        outputs.extend(child_outputs.into_iter().flatten());
        self.compacting.store(false, Ordering::SeqCst);
        let silent = self.silent_completion.swap(false, Ordering::SeqCst);
        let mut completed_compaction = false;
        {
            let mut state = lock(&self.compaction_state);
            if outcome == TurnOutcome::Completed && !silent {
                let open = std::mem::take(&mut state.open_compactions);
                for id in open {
                    match id {
                        Some(cid) => {
                            state.synthetically_settled_ids.insert(cid.clone());
                            outputs.push(ProviderOutput::ContextUsageCleared);
                            outputs.push(ProviderOutput::CompactionFinished {
                                id: Some(cid),
                                before_tokens: None,
                                after_tokens: None,
                            });
                            completed_compaction = true;
                        }
                        None => {
                            if state.manual_turn {
                                state.manual_settled = true;
                                if let Some(cid) = state.manual_id.clone() {
                                    state.synthetically_settled_ids.insert(cid);
                                }
                            }
                            outputs.push(ProviderOutput::ContextUsageCleared);
                            outputs.push(ProviderOutput::CompactionFinished {
                                id: None,
                                before_tokens: None,
                                after_tokens: None,
                            });
                            completed_compaction = true;
                        }
                    }
                }
                if state.manual_turn && !state.manual_settled {
                    state.manual_settled = true;
                    if let Some(cid) = state.manual_id.clone() {
                        state.synthetically_settled_ids.insert(cid);
                    }
                    outputs.push(ProviderOutput::ContextUsageCleared);
                    outputs.push(ProviderOutput::CompactionFinished {
                        id: None,
                        before_tokens: None,
                        after_tokens: None,
                    });
                    completed_compaction = true;
                }
            } else {
                state.open_compactions.clear();
            }
        }
        if completed_compaction
            && inline_instructions
            && let Some(session_id) = session_id
        {
            lock(&self.sessions_needing_instructions).insert(session_id);
        }
        for output in outputs {
            sink(output);
        }
        sink(ProviderOutput::TurnCompleted { outcome });
    }

    pub(super) fn process_ended(&self, stderr: String) {
        if self.is_finished() {
            self.exited.store(true, Ordering::SeqCst);
            self.notify_commands();
            if self.lingering.swap(false, Ordering::SeqCst) {
                self.emit_between(vec![ProviderOutput::ProcessEnded]);
            }
            return;
        }
        let outcome = if self.cancelled.load(Ordering::SeqCst) {
            TurnOutcome::Interrupted
        } else {
            TurnOutcome::Failed {
                reason: TurnFailure::ProcessExited { detail: stderr },
            }
        };
        self.finish(outcome);
        self.exited.store(true, Ordering::SeqCst);
        self.notify_commands();
    }

    fn connection(&self) -> Option<Connection> {
        lock(&self.connection).clone()
    }

    pub(super) fn receive(&self, incoming: Incoming) {
        *lock(&self.heard) = Instant::now();
        match incoming {
            Incoming::Notification { method, params } if method == "session/update" => {
                let update = &params["update"];
                if update["sessionUpdate"] == "available_commands_update" {
                    self.record_commands(params["sessionId"].as_str(), update);
                }
                if self.resuming.load(Ordering::SeqCst) {
                    return;
                }
                if let Some(session) = params["sessionId"].as_str().filter(|id| !id.is_empty())
                    && lock(&self.session_id)
                        .as_deref()
                        .is_some_and(|current| current != session)
                {
                    return;
                }
                self.publish_daemons(|daemons| daemons.update(update));
                if update["sessionUpdate"] == "compaction_update" {
                    self.handle_compaction_update(update);
                    return;
                }
                if self.is_finished() {
                    if !self.lingers() || !answers_unasked(update) {
                        return;
                    }
                    self.wake();
                }
                self.show(update);
                if update["sessionUpdate"] == "usage_update"
                    && self.woke.load(Ordering::SeqCst)
                    && self.woken_idle()
                    && self.woke.swap(false, Ordering::SeqCst)
                {
                    self.end_woken();
                }
            }
            Incoming::Notification { .. } => {}
            Incoming::Request { id, method, params } if method == "session/request_permission" => {
                if self.heeds_request() {
                    self.permission(id, &params);
                } else if let Some(connection) = self.connection() {
                    connection.reply(&id, cancelled_permission());
                }
            }
            Incoming::Request { id, method, params } if method == "elicitation/create" => {
                if self.heeds_request() {
                    self.elicitation(id, &params);
                } else if let Some(connection) = self.connection() {
                    connection.reply(&id, json!({ "action": "cancel" }));
                }
            }
            Incoming::Request { id, .. } => {
                if let Some(connection) = self.connection() {
                    connection.reply_error(&id, -32601, "not supported by this client");
                }
            }
        }
    }

    /// Shows what `update` tells of the turn's work.
    fn show(&self, update: &Value) {
        if self.is_childs(update) || self.held_by_child(update) {
            return;
        }
        let Some(normalized) = lock(&self.unlisted).normalize(update) else {
            return;
        };
        let mut edits = lock(&self.edits);
        edits.before(update, &self.launch.cwd);
        let mut outputs = lock(&self.translator).update(&normalized);
        edits.after(update, &self.launch.cwd, &mut outputs);
        drop(edits);
        self.emit(outputs);
    }

    /// Translates and delivers a `compaction_update` under `sink`, serialized against
    /// `finish()` so neither in-turn nor between-turn terminal updates can race or drop.
    fn handle_compaction_update(&self, update: &Value) {
        let inline_instructions = !lock(&self.steering).capabilities.system_prompt;
        let session_id = lock(&self.session_id).clone();
        let raw_id = update["compactionId"]
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let mut sink = lock(&self.sink);
        let finished = self.is_finished();
        if finished && !self.lingers() {
            return;
        }
        if !finished {
            let mut state = lock(&self.compaction_state);
            if raw_id
                .as_deref()
                .is_some_and(|id| state.synthetically_settled_ids.contains(id))
            {
                return;
            }
            if state.manual_turn && state.manual_id.is_none() && raw_id.is_some() {
                state.manual_id.clone_from(&raw_id);
            }
        }
        let mut outputs = lock(&self.translator).update(update);
        if outputs.is_empty() {
            return;
        }
        let mut mark_instructions = false;
        {
            let mut state = lock(&self.compaction_state);
            if !finished {
                if state.manual_turn {
                    strip_compaction_ids(&mut outputs);
                }
                for output in &outputs {
                    match output {
                        ProviderOutput::CompactionStarted { id } => {
                            if !state.open_compactions.contains(id) {
                                state.open_compactions.push(id.clone());
                            }
                        }
                        ProviderOutput::CompactionFinished { id, .. } => {
                            state.open_compactions.retain(|open| open != id);
                            if state.manual_turn && id.is_none() {
                                state.manual_settled = true;
                            }
                            mark_instructions = true;
                        }
                        ProviderOutput::CompactionFailed { id, .. } => {
                            state.open_compactions.retain(|open| open != id);
                            if state.manual_turn && id.is_none() {
                                state.manual_settled = true;
                            }
                        }
                        _ => {}
                    }
                }
            } else {
                let matches_manual = state.manual_turn
                    && match (&state.manual_id, &raw_id) {
                        (Some(manual), Some(current)) => manual == current,
                        (_, None) => true,
                        (None, Some(_)) => false,
                    };
                let already_settled_manual = matches_manual && state.manual_settled;
                let already_settled_auto = raw_id
                    .as_deref()
                    .is_some_and(|id| state.synthetically_settled_ids.contains(id));
                let has_finished = outputs
                    .iter()
                    .any(|output| matches!(output, ProviderOutput::CompactionFinished { .. }));
                let emits_finished =
                    has_finished && !already_settled_manual && !already_settled_auto;
                if emits_finished {
                    mark_instructions = true;
                }
                if matches_manual {
                    strip_compaction_ids(&mut outputs);
                    if has_finished {
                        state.manual_settled = true;
                    }
                }
                outputs.retain(|output| match output {
                    ProviderOutput::ContextUsageCleared
                    | ProviderOutput::CompactionFinished { .. } => {
                        !already_settled_manual && !already_settled_auto
                    }
                    ProviderOutput::CompactionFailed { .. } => true,
                    _ => false,
                });
            }
        }
        if mark_instructions
            && inline_instructions
            && let Some(session_id) = session_id
        {
            lock(&self.sessions_needing_instructions).insert(session_id);
        }
        for output in outputs {
            sink(output);
        }
    }

    /// Whether a request `agy` sends has a turn to ask it in: the one at work, or one `agy`
    /// starts by itself in the kept process.
    fn heeds_request(&self) -> bool {
        if self.is_finished() && self.lingers() {
            self.wake();
        }
        !self.is_finished()
    }

    /// Whether `update` tells of a subagent's own call, which `agy` names `<child>:<call>`:
    /// the subagent's transcript shows it, under the call that started it.
    fn is_childs(&self, update: &Value) -> bool {
        let Some((owner, _)) = update["toolCallId"]
            .as_str()
            .and_then(|id| id.split_once(':'))
        else {
            return false;
        };
        lock(&self.session_id)
            .as_deref()
            .is_some_and(|session| owner != session)
    }

    /// Notes a subagent's launch; whether `update` is the end `agy` reports for it at once,
    /// which waits for the subagent's own.
    fn held_by_child(&self, update: &Value) -> bool {
        lock(&self.children)
            .as_mut()
            .is_some_and(|children| children.held(update))
    }

    /// Reports what the subagents at work did since the last look.
    pub(super) fn poll_children(&self) {
        if self.is_finished() {
            return;
        }
        let outputs = match lock(&self.children).as_mut() {
            Some(children) if !children.is_idle() => children.poll(),
            _ => return,
        };
        self.emit(outputs);
    }

    fn permission(&self, id: Value, params: &Value) {
        let mut options: HashMap<String, String> = HashMap::new();
        for option in params["options"].as_array().into_iter().flatten() {
            let (Some(kind), Some(option)) = (
                option["kind"].as_str(),
                option["optionId"]
                    .as_str()
                    .filter(|id| !id.trim().is_empty()),
            ) else {
                continue;
            };
            options
                .entry(kind.to_owned())
                .or_insert_with(|| option.to_owned());
        }
        let call = Some(params["toolCall"].clone())
            .filter(Value::is_object)
            .and_then(|mut call| {
                call["sessionUpdate"] = json!("tool_call");
                normalize(&call)
            })
            .filter(|call| call["sessionUpdate"] == "tool_call")
            .unwrap_or_else(|| params["toolCall"].clone());
        let permission = Permission { id, options };
        if self.cancelled.load(Ordering::SeqCst) {
            self.answer(&permission, "cancel");
            return;
        }
        if questions::is_choice(params) {
            let Some((question, picks)) = questions::choice(params) else {
                self.answer(&permission, "cancel");
                return;
            };
            let request_id = format!("question-{}-{}", lock(&self.nonce), permission.id);
            lock(&self.requests).insert(request_id.clone(), Pending::Choice(permission, picks));
            self.ask(request_id, vec![question]);
            return;
        }
        let kind = call["kind"].as_str().unwrap_or_default();
        let access = *lock(&self.access);
        let hoshis = !self.mcp_servers.is_empty() && runs_hoshi_tool(&params["toolCall"]);
        let in_folder = || {
            changed_paths(&params["toolCall"]).is_some_and(|paths| {
                paths
                    .iter()
                    .all(|path| stays_in(Path::new(&self.launch.cwd), path))
            })
        };
        if hoshis || allowed(access, kind) || (edits_in_folder(access, kind) && in_folder()) {
            self.answer(&permission, "allow_once");
            return;
        }
        let tool_call_id = call["toolCallId"]
            .as_str()
            .filter(|_| !self.is_childs(&call))
            .map(str::to_owned);
        let (tool_name, input) = tool_call_id
            .as_deref()
            .and_then(|tool| lock(&self.translator).tool(tool).cloned())
            .map_or_else(|| normalize_tool(&call), |tool| (tool.name, tool.input));
        let request_id = format!("permission-{}-{}", lock(&self.nonce), permission.id);
        let content = ItemContent::Approval {
            tool_call_id,
            tool_name,
            input: truncate_json(&input, APPROVAL_INPUT_MAX_CHARS),
            reason: security_warning(params),
            can_accept_for_session: permission.options.contains_key("allow_always"),
            status: RequestStatus::Pending,
            decision: None,
            feedback: None,
        };
        lock(&self.requests).insert(request_id.clone(), Pending::Approval(permission));
        self.emit(vec![ProviderOutput::RequestOpened {
            request_id,
            content,
        }]);
    }

    /// Asks the user the agent's form, or turns it down when hoshi can't ask it.
    fn elicitation(&self, id: Value, params: &Value) {
        let Some(connection) = self.connection() else {
            return;
        };
        if self.cancelled.load(Ordering::SeqCst) {
            connection.reply(&id, json!({ "action": "cancel" }));
            return;
        }
        let Some((asked, form)) = questions::form(params) else {
            connection.reply(&id, json!({ "action": "decline" }));
            return;
        };
        let request_id = format!("form-{}-{id}", lock(&self.nonce));
        lock(&self.requests).insert(request_id.clone(), Pending::Form { id, form });
        self.ask(request_id, asked);
    }

    fn ask(&self, request_id: String, asked: Vec<hoshi_core::Question>) {
        let mut outputs = Vec::new();
        lock(&self.translator).flush(&mut outputs);
        outputs.push(ProviderOutput::RequestOpened {
            request_id,
            content: ItemContent::Questions {
                questions: asked,
                status: RequestStatus::Pending,
                answers: None,
                answer_attachments: Vec::new(),
            },
        });
        self.emit(outputs);
    }

    /// Picks the option of `kind`; the agent's reject when it offered none of that kind, and
    /// a cancel when it offered no reject either.
    fn answer(&self, permission: &Permission, kind: &str) {
        let Some(connection) = self.connection() else {
            return;
        };
        let option = permission.options.get(kind).or_else(|| {
            (kind == "allow_always")
                .then(|| permission.options.get("allow_once"))
                .flatten()
        });
        let outcome = match option {
            Some(option) => json!({ "outcome": "selected", "optionId": option }),
            None => match permission.options.get("reject_once") {
                Some(reject) if kind.starts_with("reject") => {
                    json!({ "outcome": "selected", "optionId": reject })
                }
                _ => json!({ "outcome": "cancelled" }),
            },
        };
        connection.reply(&permission.id, json!({ "outcome": outcome }));
    }

    pub(super) fn prepare_answers(
        &self,
        request_id: &str,
        answers: &mut [String],
        groups: &[Vec<TurnAttachment>],
    ) -> bool {
        let requests = lock(&self.requests);
        let pending = requests.get(request_id);
        for (index, (answer, group)) in answers.iter_mut().zip(groups).enumerate() {
            let preserve = match pending {
                Some(Pending::Form { form, .. }) => form.preserve_answer(index, answer),
                Some(Pending::Choice(_, picks)) => questions::picked(picks, answer).is_some(),
                _ => false,
            };
            if preserve {
                continue;
            }
            let (mut images, mut files) = (0, 0);
            for file in group {
                let label = match file.attachment {
                    hoshi_core::MessageAttachment::Image { .. } => {
                        images += 1;
                        format!("[Image #{images}]")
                    }
                    hoshi_core::MessageAttachment::File { .. } => {
                        files += 1;
                        format!("[File #{files}]")
                    }
                    _ => continue,
                };
                *answer = answer.replace(&label, "").trim().to_owned();
            }
        }
        match pending {
            Some(Pending::Choice(_, picks)) => answers
                .first()
                .and_then(|answer| questions::picked(picks, answer))
                .is_some(),
            Some(Pending::Form { form, .. }) => form.content(answers).is_some(),
            _ => false,
        }
    }

    pub(super) fn respond(&self, request_id: &str, response: &RequestResponse) {
        let mut plan = lock(&self.plan_answer);
        if plan.as_ref().is_some_and(|(id, _)| id == request_id) {
            if let Some((_, answer)) = plan.take() {
                let _ = answer.send(response.clone());
            }
            return;
        }
        drop(plan);
        let Some(pending) = lock(&self.requests).remove(request_id) else {
            return;
        };
        let cancels = matches!(
            response,
            RequestResponse::Decision {
                decision: ApprovalDecision::Cancel,
                ..
            }
        );
        if cancels {
            self.cancelled.store(true, Ordering::SeqCst);
        }
        match pending {
            Pending::Approval(permission) => {
                let decision = match response {
                    RequestResponse::Decision { decision, .. } => *decision,
                    _ => ApprovalDecision::Decline,
                };
                let kind = match decision {
                    ApprovalDecision::Accept => "allow_once",
                    ApprovalDecision::AcceptForSession => "allow_always",
                    ApprovalDecision::Decline => "reject_once",
                    ApprovalDecision::Cancel => "cancel",
                };
                self.answer(&permission, kind);
            }
            Pending::Choice(permission, picks) => {
                let picked = match response {
                    RequestResponse::Answers { answers } => answers
                        .first()
                        .and_then(|answer| questions::picked(&picks, answer)),
                    _ => None,
                };
                if let Some(connection) = self.connection() {
                    let outcome = match picked {
                        Some(option) => json!({ "outcome": "selected", "optionId": option }),
                        None => json!({ "outcome": "cancelled" }),
                    };
                    connection.reply(&permission.id, json!({ "outcome": outcome }));
                }
            }
            Pending::Form { id, form } => {
                let reply = match response {
                    RequestResponse::Answers { answers } => match form.content(answers) {
                        Some(content) => json!({ "action": "accept", "content": content }),
                        None => json!({ "action": "cancel" }),
                    },
                    RequestResponse::Decision {
                        decision: ApprovalDecision::Decline,
                        ..
                    } => json!({ "action": "decline" }),
                    _ => json!({ "action": "cancel" }),
                };
                if let Some(connection) = self.connection() {
                    connection.reply(&id, reply);
                }
            }
        }
        if cancels {
            self.cancel();
        }
    }

    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify_commands();
        lock(&self.plan_answer).take();
        let Some(connection) = self.connection() else {
            return;
        };
        let pending: Vec<Pending> = lock(&self.requests).drain().map(|(_, open)| open).collect();
        for pending in pending {
            turn_down(&connection, pending);
        }
        if let Some(session_id) = lock(&self.session_id).clone() {
            connection.notify("session/cancel", json!({ "sessionId": session_id }));
        }
    }

    /// How a request `agy` turned down ends the turn. When `agy` ended first, its end tells
    /// why, with what it printed.
    fn failed_on(&self, error: &RpcError) -> TurnOutcome {
        if *error == RpcError::gone() {
            let deadline = Instant::now() + EXIT_WAIT;
            while !self.has_exited() && Instant::now() < deadline {
                std::thread::sleep(EXIT_POLL);
            }
        }
        TurnOutcome::Failed {
            reason: failure(error),
        }
    }

    /// Opens the session, sets what the turn asks of it and sends the prompt.
    pub(super) fn run(&self, connection: &Connection, request: &TurnRequest) -> TurnOutcome {
        let initialized =
            match connection.call("initialize", initialize_params(), HANDSHAKE_TIMEOUT) {
                Ok(initialized) => initialized,
                Err(error) => return self.failed_on(&error),
            };
        let capabilities = Capabilities::of(&initialized);
        lock(&self.steering).capabilities = capabilities;
        if let Err(error) = connection.call(
            "authenticate",
            json!({ "methodId": self.profile.access().id() }),
            HANDSHAKE_TIMEOUT,
        ) {
            return self.failed_on(&error);
        }
        let (session_id, session, fresh) = match self.open(connection, request, capabilities) {
            Ok(opened) => opened,
            Err(error) => return self.failed_on(&error),
        };
        if fresh && !capabilities.system_prompt {
            lock(&self.sessions_needing_instructions).insert(session_id.clone());
        }
        *lock(&self.session_id) = Some(session_id.clone());
        *lock(&self.children) = Some(Children::new(
            self.profile.brain_dir(),
            session_id.clone(),
            std::time::SystemTime::now(),
        ));
        *lock(&self.session) = session.clone();
        self.emit(vec![
            ProviderOutput::SessionStarted {
                session_id: session_id.clone(),
            },
            ProviderOutput::Startup { phase: None },
        ]);
        self.converse(connection, request, &session_id, &session)
    }

    /// Sets what the turn asks of the session and sends its prompt, and the plans it leads to.
    fn converse(
        &self,
        connection: &Connection,
        request: &TurnRequest,
        session_id: &str,
        session: &Value,
    ) -> TurnOutcome {
        let capabilities = lock(&self.steering).capabilities;
        let compacting =
            hoshi_core::is_compact_message(&request.prompt, !request.attachments.is_empty());
        if compacting && !self.advertises_compact(session_id) {
            if self.cancelled.load(Ordering::SeqCst) {
                return TurnOutcome::Interrupted;
            }
            if self.has_exited() {
                return self.failed_on(&RpcError::gone());
            }
            self.emit(vec![ProviderOutput::CompactionUnsupported]);
            return TurnOutcome::Completed;
        }
        let configured = configure_mode(
            request,
            session,
            request.plan_mode && !compacting,
            |option, value| {
                connection.call(
                    "session/set_config_option",
                    json!({ "sessionId": session_id, "configId": option, "value": value }),
                    SETTING_TIMEOUT,
                )
            },
        );
        if self.cancelled.load(Ordering::SeqCst) {
            return TurnOutcome::Interrupted;
        }
        let session = match configured {
            Ok(session) => session,
            Err(Some(error)) => return self.failed_on(&error),
            Err(None) => {
                return TurnOutcome::Failed {
                    reason: TurnFailure::ProviderError {
                        detail: "agy offers no plan mode".into(),
                    },
                };
            }
        };
        *lock(&self.session) = session.clone();
        self.compacting.store(compacting, Ordering::SeqCst);
        lock(&self.compaction_state).manual_turn = compacting;
        let slash_command = request.prompt.trim_start().starts_with('/');
        let mut pending_instructions = !compacting
            && !slash_command
            && !capabilities.system_prompt
            && lock(&self.sessions_needing_instructions).remove(session_id);
        let instructions = request
            .instructions
            .as_deref()
            .filter(|_| pending_instructions)
            .map(antigravity_instructions);
        let prompt_text = if compacting {
            normalize_compact_prompt(&request.prompt)
        } else {
            request.prompt.clone()
        };
        let mut prompt = prompt_blocks(
            &prompt_text,
            &request.attachments,
            instructions.as_deref(),
            capabilities,
        );
        let mut planning = request.plan_mode && !compacting;
        let mut proposals = 0;
        loop {
            let sent = SystemTime::now();
            let outcome = self.prompt(connection, session_id, prompt);
            if outcome != TurnOutcome::Completed {
                if pending_instructions {
                    lock(&self.sessions_needing_instructions).insert(session_id.to_owned());
                }
                return outcome;
            }
            pending_instructions = false;
            if !planning {
                return outcome;
            }
            let Some(plan) = self.profile.plan(session_id, sent - PLAN_CLOCK_SLACK) else {
                return outcome;
            };
            proposals += 1;
            let request_id = format!("plan-{}-{proposals}", lock(&self.nonce));
            let Some(response) = self.propose(request_id, plan) else {
                return if self.cancelled.load(Ordering::SeqCst) {
                    TurnOutcome::Interrupted
                } else {
                    outcome
                };
            };
            let RequestResponse::Decision { decision, feedback } = response else {
                return outcome;
            };
            let next = match (decision, feedback.filter(|text| !text.trim().is_empty())) {
                (decision, _) if decision.accepts() => {
                    planning = false;
                    if let Some(mode) = mode_offered(&session, working_mode(request.access_mode)) {
                        let _ = connection.call(
                            "session/set_config_option",
                            json!({
                                "sessionId": session_id,
                                "configId": config_id(&session, "mode"),
                                "value": mode,
                            }),
                            SETTING_TIMEOUT,
                        );
                    }
                    IMPLEMENT_PLAN.to_owned()
                }
                (ApprovalDecision::Decline, Some(feedback)) => feedback,
                _ => return outcome,
            };
            prompt = vec![json!({ "type": "text", "text": next })];
        }
    }

    fn notify_commands(&self) {
        let _commands = lock(&self.advertised_commands);
        self.commands_updated.notify_all();
    }

    fn record_commands(&self, session_id: Option<&str>, update: &Value) {
        let session_id = match session_id.filter(|id| !id.is_empty()) {
            Some(id) => id.to_owned(),
            None => match lock(&self.session_id).clone() {
                Some(id) => id,
                None => return,
            },
        };
        let names: HashSet<String> = update["availableCommands"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|command| command["name"].as_str())
            .map(|name| name.trim().to_ascii_lowercase())
            .filter(|name| !name.is_empty())
            .collect();
        lock(&self.advertised_commands).insert(session_id, names);
        self.commands_updated.notify_all();
    }

    /// Waits briefly for `session_id` to advertise its slash commands and reports whether
    /// `"compact"` is among them.
    fn advertises_compact(&self, session_id: &str) -> bool {
        let deadline = Instant::now() + LOADED_COMMANDS_WAIT;
        let mut commands = lock(&self.advertised_commands);
        loop {
            if let Some(names) = commands.get(session_id) {
                return names.contains("compact");
            }
            if self.cancelled.load(Ordering::SeqCst) || self.has_exited() {
                return false;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, timeout) = self
                .commands_updated
                .wait_timeout(commands, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            commands = guard;
            if timeout.timed_out() {
                return commands
                    .get(session_id)
                    .is_some_and(|names| names.contains("compact"));
            }
        }
    }

    /// Sends one prompt and tells how it ended.
    fn prompt(&self, connection: &Connection, session_id: &str, prompt: Vec<Value>) -> TurnOutcome {
        let failed = |reason: TurnFailure| TurnOutcome::Failed { reason };
        let mut log = self.session_log(session_id);
        *lock(&self.heard) = Instant::now();
        let mut answers = connection.request(
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": prompt }),
        );
        lock(&self.steering).open = true;
        let answer = loop {
            match answers.recv_timeout(SILENCE_CHECK) {
                Ok(answer) => {
                    let mut steering = lock(&self.steering);
                    let ended = answer
                        .as_ref()
                        .is_ok_and(|result| result["stopReason"] == "end_turn");
                    if ended && let Some(next) = steering.prompts.pop_front() {
                        answers = next.answers;
                        log = next.log;
                        continue;
                    }
                    steering.open = false;
                    break answer;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    lock(&self.steering).open = false;
                    break Err(RpcError::gone());
                }
                Err(mpsc::RecvTimeoutError::Timeout) if self.silent() => {
                    let mut steering = lock(&self.steering);
                    steering.open = false;
                    let unanswered = !steering.prompts.is_empty();
                    steering.prompts.clear();
                    drop(steering);
                    let outcome = fell_silent(log.as_ref(), unanswered);
                    if outcome == TurnOutcome::Completed {
                        self.silent_completion.store(true, Ordering::SeqCst);
                    }
                    return outcome;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        };
        if self.cancelled.load(Ordering::SeqCst) {
            return TurnOutcome::Interrupted;
        }
        match answer {
            Ok(result) => {
                let stop_reason = result["stopReason"].as_str().unwrap_or_default();
                if stop_reason == "cancelled" {
                    return TurnOutcome::Interrupted;
                }
                let error = log.and_then(|log| log.error());
                match ended_on(stop_reason, error.as_deref(), chrono::Utc::now()) {
                    Some(reason) => failed(reason),
                    None => TurnOutcome::Completed,
                }
            }
            Err(error) => self.failed_on(&error),
        }
    }

    /// Sends the user's message to the prompt at work; `false` when none runs.
    pub(super) fn steer(&self, prompt: &str, attachments: &[TurnAttachment]) -> bool {
        if self.is_finished()
            || self.cancelled.load(Ordering::SeqCst)
            || self.compacting.load(Ordering::SeqCst)
            || hoshi_core::is_compact_message(prompt, !attachments.is_empty())
        {
            return false;
        }
        let session_id = lock(&self.session_id).clone();
        let (Some(connection), Some(session_id)) = (self.connection(), session_id) else {
            return false;
        };
        let capabilities = {
            let steering = lock(&self.steering);
            if !steering.open {
                return false;
            }
            steering.capabilities
        };
        let blocks = prompt_blocks(prompt, attachments, None, capabilities);
        let log = self.session_log(&session_id);
        let mut steering = lock(&self.steering);
        if !steering.open {
            return false;
        }
        let Ok(answers) = connection.try_request(
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": blocks }),
        ) else {
            return false;
        };
        steering.prompts.push_back(Steered { answers, log });
        true
    }

    /// The conversation's log as it is now, to tell what a prompt sent next did.
    fn session_log(&self, session_id: &str) -> Option<SessionLog> {
        self.profile
            .conversation_database(session_id)
            .and_then(SessionLog::before_prompt)
    }

    /// Whether `agy` has said nothing for long while nothing is at work and nobody is asked.
    fn silent(&self) -> bool {
        let open: Vec<String> = lock(&self.translator)
            .open_calls()
            .map(str::to_owned)
            .collect();
        let (working, children_heard) = match lock(&self.children).as_ref() {
            Some(children) => (
                open.iter().any(|tool| !children.launches(tool)),
                Some(children.heard()),
            ),
            None => (!open.is_empty(), None),
        };
        let waiting =
            !lock(&self.requests).is_empty() || lock(&self.plan_answer).is_some() || working;
        if waiting || self.cancelled.load(Ordering::SeqCst) {
            *lock(&self.heard) = Instant::now();
            return false;
        }
        let heard = *lock(&self.heard);
        children_heard
            .map_or(heard, |children| children.max(heard))
            .elapsed()
            >= PROMPT_SILENCE
    }

    /// Shows the plan the agent wrote and waits for the user's answer; `None` when the turn
    /// was stopped meanwhile.
    fn propose(&self, request_id: String, plan: String) -> Option<RequestResponse> {
        let (sender, answers) = mpsc::channel();
        {
            let mut slot = lock(&self.plan_answer);
            if self.cancelled.load(Ordering::SeqCst) {
                return None;
            }
            *slot = Some((request_id.clone(), sender));
        }
        let mut outputs = Vec::new();
        lock(&self.translator).flush(&mut outputs);
        outputs.push(ProviderOutput::RequestOpened {
            request_id,
            content: ItemContent::ProposedPlan {
                plan,
                status: RequestStatus::Pending,
                decision: None,
                feedback: None,
            },
        });
        self.emit(outputs);
        answers.recv().ok()
    }

    /// The thread's earlier session resumed, else a new one: its id, what `agy` answered and
    /// whether it is new.
    fn open(
        &self,
        connection: &Connection,
        request: &TurnRequest,
        capabilities: Capabilities,
    ) -> Result<(String, Value, bool), RpcError> {
        if let Some(resumed) = &request.resume_session_id {
            self.emit(vec![ProviderOutput::Startup {
                phase: Some(StartupPhase::Resuming),
            }]);
            self.resuming.store(true, Ordering::SeqCst);
            let answer = connection.call(
                "session/resume",
                json!({ "sessionId": resumed, "cwd": request.cwd, "mcpServers": self.mcp_servers }),
                RESUME_TIMEOUT,
            );
            self.resuming.store(false, Ordering::SeqCst);
            if let Ok(session) = answer {
                return Ok((resumed.clone(), session, false));
            }
            self.emit(vec![ProviderOutput::Startup {
                phase: Some(StartupPhase::Starting),
            }]);
        }
        let mut params = json!({ "cwd": request.cwd, "mcpServers": self.mcp_servers });
        if let Some(instructions) = request
            .instructions
            .as_deref()
            .filter(|_| capabilities.system_prompt)
        {
            params["_meta"] = instructions_meta(&antigravity_instructions(instructions));
        }
        let session = connection.call("session/new", params, HANDSHAKE_TIMEOUT)?;
        match session["sessionId"].as_str() {
            Some(id) => Ok((id.to_owned(), session.clone(), true)),
            None => Err(RpcError {
                code: -32603,
                message: "the agent started no session".into(),
                data: Value::Null,
            }),
        }
    }
}

fn nonce() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn cancelled_permission() -> Value {
    json!({ "outcome": { "outcome": "cancelled" } })
}

/// Turns down a request nobody will answer.
fn turn_down(connection: &Connection, pending: Pending) {
    match pending {
        Pending::Approval(permission) | Pending::Choice(permission, _) => {
            connection.reply(&permission.id, cancelled_permission());
        }
        Pending::Form { id, .. } => connection.reply(&id, json!({ "action": "cancel" })),
    }
}

/// How a prompt `agy` stopped answering ended, by the conversation's log since it was sent:
/// on the error it logged, else completed when it logged a finished reply and no message
/// sent meanwhile waits for one.
fn fell_silent(log: Option<&SessionLog>, unanswered: bool) -> TurnOutcome {
    let error = log.and_then(SessionLog::error);
    if let Some(reason) = ended_on("end_turn", error.as_deref(), chrono::Utc::now()) {
        return TurnOutcome::Failed { reason };
    }
    if !unanswered && log.is_some_and(SessionLog::replied) {
        return TurnOutcome::Completed;
    }
    TurnOutcome::Failed {
        reason: TurnFailure::ProviderError {
            detail: "agy stopped answering".into(),
        },
    }
}

/// Whether `update` starts an answer of the agent's own, which it gives after its turn when a
/// daemon ended.
fn answers_unasked(update: &Value) -> bool {
    matches!(
        update["sessionUpdate"].as_str(),
        Some("agent_message_chunk" | "agent_thought_chunk" | "tool_call" | "plan")
    )
}

/// Whether hoshi answers a permission for a call of `kind` itself, as the access mode allows.
/// In auto mode `agy` decides by itself and asks only of what it finds risky, which the user
/// answers.
fn allowed(access: AccessMode, kind: &str) -> bool {
    match access {
        AccessMode::FullAccess => true,
        AccessMode::AcceptEdits | AccessMode::Ask => kind == "read",
        AccessMode::Auto => false,
    }
}

/// Whether hoshi allows a call of `kind` itself when every file it changes is in the thread's
/// folder.
fn edits_in_folder(access: AccessMode, kind: &str) -> bool {
    access == AccessMode::AcceptEdits && kind == "edit"
}

/// Whether `path`, relative to `folder` or not, is inside it once links are followed. A path
/// hoshi can't follow is not.
fn stays_in(folder: &Path, path: &str) -> bool {
    let path = Path::new(path);
    if path.is_relative() && (path.starts_with("~") || path.to_string_lossy().contains(':')) {
        return false;
    }
    let (Some(folder), Some(path)) = (real_path(folder), real_path(&folder.join(path))) else {
        return false;
    };
    path.starts_with(folder)
}

/// `path` with its links followed, for one that may not exist yet: the part that exists,
/// resolved, and the rest as written. `None` when that rest leaves through `..`.
fn real_path(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut candidate = path;
    loop {
        match std::fs::canonicalize(candidate) {
            Ok(real) => {
                return Some(
                    missing
                        .iter()
                        .rev()
                        .fold(real, |real, part| real.join(part)),
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        if std::fs::symlink_metadata(candidate).is_ok() {
            return None;
        }
        missing.push(candidate.file_name()?);
        candidate = candidate.parent()?;
    }
}

/// What `agy` warns of allowing a call for the rest of the session, such as a command that
/// reaches the network.
fn security_warning(params: &Value) -> Option<String> {
    let option = params["options"]
        .as_array()?
        .iter()
        .find(|option| option["kind"] == "allow_always")?;
    let warning = &option["_meta"]["agy.security.warning"];
    let text = [&warning["message"], &warning["title"]]
        .into_iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|text| !text.is_empty())?;
    Some(match text.char_indices().nth(SECURITY_WARNING_MAX_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    })
}

/// The mode `agy` works in for an access mode, out of plan mode.
fn working_mode(access: AccessMode) -> &'static str {
    match access {
        AccessMode::Auto => "auto",
        AccessMode::AcceptEdits => "accept-edits",
        AccessMode::Ask | AccessMode::FullAccess => "default",
    }
}

fn strip_compaction_ids(outputs: &mut [ProviderOutput]) {
    for output in outputs {
        match output {
            ProviderOutput::CompactionStarted { id }
            | ProviderOutput::CompactionFinished { id, .. }
            | ProviderOutput::CompactionFailed { id, .. } => *id = None,
            _ => {}
        }
    }
}

fn normalize_compact_prompt(prompt: &str) -> String {
    let trimmed = prompt.trim();
    let rest = &trimmed["/compact".len()..];
    if rest.is_empty() {
        "/compact".to_owned()
    } else {
        format!("/compact{rest}")
    }
}

/// Sets the session's model, thinking level and mode as the turn asks, where it offers them,
/// each checked against the options the one before left, as a model has thinking levels of its
/// own. The session's options as they end; an error when the turn asks for a plan and the
/// session is not in plan mode: what `agy` answered, or none when it offers no plan mode.
fn configure_mode(
    request: &TurnRequest,
    session: &Value,
    plan_mode: bool,
    mut set: impl FnMut(&str, &str) -> Result<Value, RpcError>,
) -> Result<Value, Option<RpcError>> {
    let mut session = session.clone();
    let mut apply = |session: &mut Value, option: &str, value: &str| {
        let answer = set(&config_id(session, option), value)?;
        if answer["configOptions"].is_array() {
            session["configOptions"] = answer["configOptions"].clone();
        }
        Ok::<(), RpcError>(())
    };
    if let Some(model) = request
        .model
        .as_deref()
        .and_then(|model| offered(&session, "model", model))
        .map(str::to_owned)
    {
        let _ = apply(&mut session, "model", &model);
    }
    if let Some(effort) = request
        .effort
        .map(|effort| effort.as_str())
        .filter(|effort| offers(&session, "thought_level", effort))
    {
        let _ = apply(&mut session, "thought_level", effort);
    }
    if plan_mode {
        if !offers(&session, "mode", "plan") {
            return Err(None);
        }
        apply(&mut session, "mode", "plan").map_err(Some)?;
    } else if let Some(mode) = mode_offered(&session, working_mode(request.access_mode)) {
        let _ = apply(&mut session, "mode", mode);
    }
    Ok(session)
}

/// The mode the session works in for `mode`: that one, or its default where it doesn't offer
/// it; `None` when it has no modes.
fn mode_offered<'a>(session: &Value, mode: &'a str) -> Option<&'a str> {
    config_option(session, "mode")?;
    Some(if offers(session, "mode", mode) {
        mode
    } else {
        "default"
    })
}

/// The prompt's content blocks: hoshi's instructions when the agent can't take them in its
/// system prompt, the text, then its images and files.
fn prompt_blocks(
    prompt: &str,
    attachments: &[TurnAttachment],
    instructions: Option<&str>,
    capabilities: Capabilities,
) -> Vec<Value> {
    let prompt = crate::attachments::with_context(prompt.to_owned(), attachments);
    let text = match instructions {
        Some(instructions) => {
            format!("<hoshi-instructions>\n{instructions}\n</hoshi-instructions>\n\n{prompt}")
        }
        None => prompt,
    };
    let mut blocks = vec![json!({ "type": "text", "text": text })];
    for attachment in attachments {
        let Some(path) = &attachment.path else {
            continue;
        };
        match &attachment.attachment {
            MessageAttachment::Image {
                mime_type, name, ..
            } => blocks.push(
                image(path, mime_type, capabilities)
                    .unwrap_or_else(|| resource_link(path, name, mime_type)),
            ),
            MessageAttachment::File {
                name, mime_type, ..
            } => {
                let (path, mime_type) = match &attachment.extracted_text {
                    Some(text) => (text.as_path(), "text/plain"),
                    None => (path.as_path(), mime_type.as_str()),
                };
                let text = capabilities
                    .embedded_text
                    .then(|| embeddable_text(path))
                    .flatten();
                blocks.push(match text {
                    Some(text) => json!({
                        "type": "resource",
                        "resource": { "uri": file_uri(path), "mimeType": mime_type, "text": text },
                    }),
                    None => resource_link(path, name, mime_type),
                });
            }
            _ => {}
        }
    }
    blocks
}

/// The file's text, when it is small enough to carry whole and reads as text.
fn embeddable_text(path: &Path) -> Option<String> {
    let size = std::fs::metadata(path).ok()?.len();
    if size > EMBEDDED_TEXT_MAX_BYTES {
        return None;
    }
    let text = decoded(&std::fs::read(path).ok()?)?;
    (!text.contains('\0')).then_some(text)
}

/// Text in UTF-8, or in UTF-16 when its byte order mark says so.
fn decoded(bytes: &[u8]) -> Option<String> {
    let utf16 = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let (pairs, odd) = rest.as_chunks::<2>();
        let units: Vec<u16> = pairs.iter().map(|pair| unit(*pair)).collect();
        odd.is_empty()
            .then(|| String::from_utf16(&units).ok())
            .flatten()
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8(rest.to_vec()).ok(),
        _ => String::from_utf8(bytes.to_vec()).ok(),
    }
}

/// The image as a block of its own, when `agy` reads images, this type and this size.
fn image(path: &Path, mime_type: &str, capabilities: Capabilities) -> Option<Value> {
    let mime_type = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !capabilities.images || !IMAGE_TYPES.contains(&mime_type.as_str()) {
        return None;
    }
    if std::fs::metadata(path).ok()?.len() > IMAGE_MAX_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() as u64 > IMAGE_MAX_BYTES {
        return None;
    }
    Some(json!({
        "type": "image",
        "mimeType": mime_type,
        "data": base64::engine::general_purpose::STANDARD.encode(bytes),
    }))
}

fn file_uri(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let mut uri = String::from(if path.starts_with('/') {
        "file://"
    } else {
        "file:///"
    });
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/:-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

fn resource_link(path: &Path, name: &str, mime_type: &str) -> Value {
    let mut link = json!({
        "type": "resource_link", "uri": file_uri(path), "name": name, "mimeType": mime_type,
    });
    if let Ok(metadata) = std::fs::metadata(path) {
        link["size"] = json!(metadata.len());
    }
    link
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Value {
        json!({
            "configOptions": [
                { "id": "model", "options": [{ "value": "gemini-4-neon" }] },
                { "id": "thought_level", "options": [{ "value": "low" }, { "value": "high" }] },
                { "id": "mode", "options": [
                    { "value": "default" }, { "value": "accept-edits" }, { "value": "plan" },
                ] },
            ],
        })
    }

    fn request() -> TurnRequest {
        TurnRequest {
            cwd: "/home/dev/project".into(),
            prompt: "hi".into(),
            attachments: Vec::new(),
            earlier_media: Vec::new(),
            resume_session_id: None,
            resume_session_at: None,
            fork_session: false,
            handoff: None,
            model: Some("gemini-4-neon".into()),
            effort: Some(hoshi_core::Effort::High),
            fast_mode: false,
            ultracode: false,
            access_mode: AccessMode::AcceptEdits,
            plan_mode: false,
            mcp: None,
            instructions: None,
            subagent_effort: hoshi_core::SubagentEffort::default(),
            environment: Vec::new(),
            prompt_suggestions: Default::default(),
        }
    }

    fn pairs(sent: &[(&str, &str)]) -> Vec<(String, String)> {
        sent.iter()
            .map(|(option, value)| ((*option).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn rejected() -> RpcError {
        RpcError {
            code: -32602,
            message: "unknown option".into(),
            data: Value::Null,
        }
    }

    #[test]
    fn a_turn_sets_its_model_thinking_and_mode_where_the_session_offers_them() {
        let set = |request: TurnRequest| {
            let mut sent = Vec::new();
            let _ = configure_mode(&request, &session(), request.plan_mode, |option, value| {
                sent.push((option.to_owned(), value.to_owned()));
                Ok(json!({}))
            });
            sent
        };
        assert_eq!(
            set(request()),
            pairs(&[
                ("model", "gemini-4-neon"),
                ("thought_level", "high"),
                ("mode", "accept-edits"),
            ])
        );
        assert_eq!(
            set(TurnRequest {
                model: Some("gone-model".into()),
                effort: Some(hoshi_core::Effort::Max),
                access_mode: AccessMode::Auto,
                ..request()
            }),
            pairs(&[("mode", "default")])
        );
        assert_eq!(
            set(TurnRequest {
                plan_mode: true,
                ..request()
            })
            .last(),
            pairs(&[("mode", "plan")]).last()
        );
    }

    #[test]
    fn a_models_slug_is_set_as_the_value_the_session_offers() {
        let mut session = session();
        session["configOptions"][0]["options"] = json!([{ "value": " pro " }]);
        let mut sent = Vec::new();
        let _ = configure_mode(
            &TurnRequest {
                model: Some("pro".into()),
                ..request()
            },
            &session,
            false,
            |option, value| {
                sent.push((option.to_owned(), value.to_owned()));
                Ok(json!({}))
            },
        );
        assert_eq!(sent.first(), pairs(&[("model", " pro ")]).first());
    }

    #[test]
    fn options_are_set_by_the_id_the_session_gives_them() {
        let session = json!({
            "configOptions": [
                { "id": "agent_model", "category": "model",
                  "options": [{ "value": "gemini-4-neon" }] },
                { "id": "agent_mode", "category": "mode",
                  "options": [{ "value": "default" }, { "value": "accept-edits" }] },
            ],
        });
        let mut sent = Vec::new();
        let _ = configure_mode(&request(), &session, false, |option, value| {
            sent.push((option.to_owned(), value.to_owned()));
            Ok(json!({}))
        });
        assert_eq!(
            sent,
            pairs(&[
                ("agent_model", "gemini-4-neon"),
                ("agent_mode", "accept-edits")
            ])
        );
    }

    #[test]
    fn a_plan_is_asked_for_only_once_the_session_is_in_plan_mode() {
        let planning = TurnRequest {
            plan_mode: true,
            ..request()
        };
        let refused = configure_mode(&planning, &session(), true, |option, _| {
            if option == "mode" {
                Err(rejected())
            } else {
                Ok(json!({}))
            }
        });
        assert_eq!(refused, Err(Some(rejected())));
        let mut without_plan = session();
        without_plan["configOptions"][2]["options"] = json!([{ "value": "default" }]);
        let mut sent = Vec::new();
        let unoffered = configure_mode(&planning, &without_plan, true, |option, value| {
            sent.push((option.to_owned(), value.to_owned()));
            Ok(json!({}))
        });
        assert_eq!(unoffered, Err(None));
        assert!(sent.iter().all(|(option, _)| option != "mode"));
        assert!(
            configure_mode(&planning, &without_plan, false, |_, _| Ok(json!({}))).is_ok(),
            "bypassing plan mode succeeds even when the session offers no plan mode"
        );
        assert!(configure_mode(&planning, &session(), true, |_, _| Ok(json!({}))).is_ok());
    }

    #[test]
    fn a_models_own_thinking_levels_decide_the_one_set() {
        let mut sent = Vec::new();
        let request = TurnRequest {
            model: Some("claude-sonnet".into()),
            effort: Some(hoshi_core::Effort::Medium),
            ..request()
        };
        let mut session = session();
        session["configOptions"][0]["options"] = json!([{ "value": "claude-sonnet" }]);
        let ended = configure_mode(&request, &session, request.plan_mode, |option, value| {
            sent.push((option.to_owned(), value.to_owned()));
            Ok(if option == "model" {
                json!({ "configOptions": [
                    { "id": "model", "currentValue": "claude-sonnet",
                      "options": [{ "value": "claude-sonnet" }] },
                    { "id": "thought_level", "options": [{ "value": "medium" }] },
                    { "id": "mode", "options": [{ "value": "default" }, { "value": "plan" }] },
                ] })
            } else {
                json!({})
            })
        })
        .unwrap();
        assert_eq!(
            sent,
            pairs(&[
                ("model", "claude-sonnet"),
                ("thought_level", "medium"),
                ("mode", "default"),
            ])
        );
        assert_eq!(ended["configOptions"][0]["currentValue"], "claude-sonnet");
    }

    #[test]
    fn a_subagents_own_calls_stay_out_of_the_agents() {
        let turn = Turn::new(
            Box::new(|_| {}),
            &request(),
            Vec::new(),
            Profile::new("/home/dev/.hoshi/providers/antigravity".into()),
            Arc::default(),
        );
        *lock(&turn.session_id) = Some("parent".into());
        let call = |id: &str| json!({ "sessionUpdate": "tool_call", "toolCallId": id });
        assert!(turn.is_childs(&call("child-7:call_1")));
        assert!(!turn.is_childs(&call("call_1")));
        assert!(!turn.is_childs(&call("parent:call_1")));
    }

    #[test]
    fn hoshi_answers_only_what_the_access_mode_allows() {
        assert!(allowed(AccessMode::FullAccess, "execute"));
        assert!(!allowed(AccessMode::AcceptEdits, "edit"));
        assert!(edits_in_folder(AccessMode::AcceptEdits, "edit"));
        assert!(!allowed(AccessMode::AcceptEdits, "execute"));
        assert!(!allowed(AccessMode::Auto, "edit"));
        assert!(
            !allowed(AccessMode::Auto, "read"),
            "agy asks only of what it finds risky"
        );
        assert!(allowed(AccessMode::Ask, "read"));
        assert!(!allowed(AccessMode::Ask, "edit"));
    }

    #[test]
    fn edits_allowed_by_themselves_stay_in_the_threads_folder() {
        let root = std::env::temp_dir().join(format!("hoshi-agy-folder-{}", std::process::id()));
        let folder = root.join("shop");
        std::fs::create_dir_all(folder.join("src")).unwrap();
        let inside = folder.join("src").join("new.rs");
        let outside = root.join("elsewhere.rs");
        assert!(stays_in(&folder, &inside.to_string_lossy()));
        assert!(stays_in(&folder, "src/new/deeper.rs"));
        assert!(!stays_in(&folder, &outside.to_string_lossy()));
        assert!(!stays_in(&folder, "../elsewhere.rs"));
        assert!(!stays_in(&folder, "missing/../../elsewhere.rs"));
        assert!(!stays_in(&folder, "~/.bashrc"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn instructions_lead_the_prompt_only_when_the_system_prompt_cant_take_them() {
        let blocks = prompt_blocks("hi", &[], Some("Be brief."), Capabilities::default());
        assert_eq!(
            blocks[0]["text"],
            "<hoshi-instructions>\nBe brief.\n</hoshi-instructions>\n\nhi"
        );
        assert_eq!(
            instructions_meta("Be brief."),
            json!({ "antigravity": { "systemPrompt": { "append": "Be brief." } } })
        );
    }

    #[test]
    fn agys_warning_on_allowing_a_call_for_the_session_goes_with_the_approval() {
        let params = json!({ "options": [
            { "optionId": "allow", "kind": "allow_once" },
            { "optionId": "always", "kind": "allow_always", "_meta": {
                "agy.security.warning": { "title": "Network", "message": " Reaches the network. " },
            } },
        ] });
        assert_eq!(
            security_warning(&params).as_deref(),
            Some("Reaches the network.")
        );
        assert_eq!(security_warning(&json!({ "options": [] })), None);
    }

    #[test]
    fn answer_images_do_not_change_numeric_form_values() {
        let (turn, _) = recorded_turn();
        let (_,form)=questions::form(&json!({"requestedSchema":{"properties":{"count":{"type":"integer","title":"Count"}},"required":["count"]}})).unwrap();
        lock(&turn.requests).insert("q".into(), Pending::Form { id: json!(1), form });
        let groups = [vec![TurnAttachment {
            attachment: hoshi_core::MessageAttachment::Image {
                id: "img".into(),
                name: "sample.png".into(),
                mime_type: "image/png".into(),
                size: 3,
            },
            path: Some("sample.png".into()),
            extracted_text: None,
        }]];
        let mut answers = ["3 [Image #1]".to_owned()];
        assert!(turn.prepare_answers("q", &mut answers, &groups));
        assert_eq!(answers, ["3"]);
        let (_,choice)=questions::form(&json!({"requestedSchema":{"properties":{"pick":{"type":"string","enum":["Reference [Image #1]","Reference"]}}}})).unwrap();
        lock(&turn.requests).insert(
            "pick".into(),
            Pending::Form {
                id: json!(2),
                form: choice,
            },
        );
        let mut selected = ["Reference [Image #1]".to_owned()];
        assert!(turn.prepare_answers("pick", &mut selected, &groups));
        assert_eq!(selected, ["Reference [Image #1]"]);
        assert!(!turn.prepare_answers("q", &mut ["[Image #1]".into()], &groups));
    }

    fn recorded_turn() -> (Turn, std::sync::Arc<Mutex<Vec<ProviderOutput>>>) {
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let turn = Turn::new(
            Box::new(move |output| lock(&sink).push(output)),
            &TurnRequest {
                access_mode: AccessMode::Ask,
                ..request()
            },
            Vec::new(),
            Profile::new("/home/dev/.hoshi/providers/antigravity".into()),
            Arc::default(),
        );
        *lock(&turn.session_id) = Some("parent".into());
        (turn, seen)
    }

    fn update(update: Value) -> Incoming {
        Incoming::Notification {
            method: "session/update".into(),
            params: json!({ "sessionId": "parent", "update": update }),
        }
    }

    fn kept(turn: &Turn) {
        turn.finished.store(true, Ordering::SeqCst);
        turn.lingering.store(true, Ordering::SeqCst);
    }

    fn said(text: &str) -> Value {
        json!({
            "sessionUpdate": "agent_message_chunk", "messageId": "woke",
            "content": { "type": "text", "text": text },
        })
    }

    #[test]
    fn a_call_left_open_by_an_ended_turn_never_holds_off_the_silence_watchdog() {
        let (turn, _) = recorded_turn();
        turn.receive(update(json!({
            "sessionUpdate": "tool_call", "toolCallId": "call_1", "name": "client_view_file",
            "kind": "read", "status": "in_progress", "rawInput": { "absolute_path": "/a.rs" },
        })));
        assert!(lock(&turn.translator).open_calls().next().is_some());
        turn.finish(TurnOutcome::Completed);
        assert!(!lock(&turn.translator).open_calls().next().is_some());
    }

    #[test]
    fn a_woken_turn_ends_on_its_usage_once_nothing_is_open_and_keeps_it() {
        let (turn, seen) = recorded_turn();
        kept(&turn);
        turn.receive(update(json!({
            "sessionUpdate": "tool_call", "toolCallId": "call_2", "name": "run_command",
            "kind": "execute", "status": "in_progress", "rawInput": { "CommandLine": "ls" },
        })));
        turn.receive(update(
            json!({ "sessionUpdate": "usage_update", "used": 10, "size": 100 }),
        ));
        assert!(!turn.is_finished(), "its command still runs");
        turn.receive(update(json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "call_2", "status": "completed",
        })));
        turn.receive(update(
            json!({ "sessionUpdate": "usage_update", "used": 12, "size": 100 }),
        ));
        assert!(turn.is_finished());
        let seen = lock(&seen);
        assert_eq!(seen.first(), Some(&ProviderOutput::Woke));
        let usage = seen
            .iter()
            .rposition(|output| matches!(output, ProviderOutput::ContextUsage(usage) if usage.used_tokens == 12));
        assert_eq!(usage, Some(seen.len() - 2));
        assert_eq!(
            seen.last(),
            Some(&ProviderOutput::TurnCompleted {
                outcome: TurnOutcome::Completed
            })
        );
    }

    #[test]
    fn a_request_agy_sends_by_itself_wakes_the_kept_process_to_ask_it() {
        let (turn, seen) = recorded_turn();
        kept(&turn);
        turn.receive(Incoming::Request {
            id: json!(9),
            method: "session/request_permission".into(),
            params: json!({
                "toolCall": { "toolCallId": "call_3", "kind": "execute", "title": "rm -rf build" },
                "options": [
                    { "optionId": "allow", "kind": "allow_once" },
                    { "optionId": "", "kind": "reject_once" },
                    { "optionId": "deny", "kind": "reject_once" },
                    { "optionId": "never", "kind": "reject_once" },
                ],
            }),
        });
        assert!(!turn.is_finished());
        let seen = lock(&seen);
        assert_eq!(seen.first(), Some(&ProviderOutput::Woke));
        assert!(
            seen.iter()
                .any(|output| matches!(output, ProviderOutput::RequestOpened { .. })),
            "{seen:?}"
        );
        let requests = lock(&turn.requests);
        let Some(Pending::Approval(permission)) = requests.values().next() else {
            panic!("an approval waits");
        };
        assert_eq!(
            permission.options.get("reject_once").map(String::as_str),
            Some("deny")
        );
    }

    #[test]
    fn stopping_a_woken_turn_ends_it_at_once_and_keeps_the_process() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (done_tx, done_rx) = mpsc::channel();
        let sink_seen = seen.clone();
        let turn = Arc::new(Turn::new(
            Box::new(move |output| {
                let ended = matches!(output, ProviderOutput::TurnCompleted { .. });
                lock(&sink_seen).push(output);
                if ended {
                    let _ = done_tx.send(());
                }
            }),
            &TurnRequest {
                access_mode: AccessMode::Ask,
                ..request()
            },
            Vec::new(),
            Profile::new("/home/dev/.hoshi/providers/antigravity".into()),
            Arc::default(),
        ));
        *lock(&turn.session_id) = Some("parent".into());
        kept(&turn);
        turn.receive(update(said("The server stopped.")));
        let woken = turn.turn_number();
        assert!(turn.stop_woken());
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("TurnCompleted delivered");
        assert!(turn.is_finished() && turn.lingers());
        assert_eq!(
            lock(&seen).last(),
            Some(&ProviderOutput::TurnCompleted {
                outcome: TurnOutcome::Interrupted
            })
        );
        assert!(!turn.stop_woken());
        turn.receive(update(said("Again.")));
        assert_ne!(turn.turn_number(), woken, "a later turn tells apart");
    }

    #[test]
    fn stopping_a_woken_turn_never_calls_the_sink_synchronously() {
        let engine_lock = Arc::new(Mutex::new(()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (done_tx, done_rx) = mpsc::channel();
        let (sink_lock, sink_seen) = (engine_lock.clone(), seen.clone());
        let turn = Arc::new(Turn::new(
            Box::new(move |output| {
                let _guard = lock(&sink_lock);
                let ended = matches!(output, ProviderOutput::TurnCompleted { .. });
                lock(&sink_seen).push(output);
                if ended {
                    let _ = done_tx.send(());
                }
            }),
            &TurnRequest {
                access_mode: AccessMode::Ask,
                ..request()
            },
            Vec::new(),
            Profile::new("/home/dev/.hoshi/providers/antigravity".into()),
            Arc::default(),
        ));
        *lock(&turn.session_id) = Some("parent".into());
        kept(&turn);
        turn.receive(update(said("The server stopped.")));
        let held = lock(&engine_lock);
        assert!(turn.stop_woken());
        drop(held);
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("TurnCompleted delivered");
        assert!(turn.is_finished());
        assert_eq!(
            lock(&seen).last(),
            Some(&ProviderOutput::TurnCompleted {
                outcome: TurnOutcome::Interrupted
            })
        );
    }

    #[test]
    fn compaction_update_and_finish_never_drop_or_suppress_distinct_ids() {
        let (turn, seen) = recorded_turn();
        turn.compacting.store(true, Ordering::SeqCst);
        lock(&turn.compaction_state).manual_turn = true;
        turn.receive(update(json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "c-manual",
            "status": "failed",
            "error": "too short",
        })));
        turn.end(TurnOutcome::Completed);
        let outputs = lock(&seen).clone();
        assert!(
            outputs.contains(&ProviderOutput::CompactionFailed {
                id: None,
                error: "too short".into(),
            }),
            "{outputs:?}"
        );
        assert!(
            !outputs
                .iter()
                .any(|output| matches!(output, ProviderOutput::CompactionFinished { .. })),
            "finish must not synthesize Done after a protocol failure: {outputs:?}"
        );

        turn.receive(update(json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "c-later-idle",
            "status": "completed",
        })));
        let outputs = lock(&seen);
        assert!(
            outputs.contains(&ProviderOutput::CompactionFinished {
                id: Some("c-later-idle".into()),
                before_tokens: None,
                after_tokens: None,
            }),
            "a distinct between-turn compaction after a manual /compact is not suppressed: {outputs:?}"
        );
    }

    #[test]
    fn late_update_for_synthetically_settled_compaction_does_not_leak_into_next_turn() {
        let (turn, seen) = recorded_turn();
        turn.compacting.store(true, Ordering::SeqCst);
        lock(&turn.compaction_state).manual_turn = true;
        turn.receive(update(json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "c-stale",
            "status": "in_progress",
        })));
        turn.end(TurnOutcome::Completed);
        let after_turn_one = lock(&seen).len();
        assert!(
            lock(&turn.sessions_needing_instructions).remove("parent"),
            "synthetic finish marked session for instructions"
        );

        turn.wake();
        let before_late = lock(&seen).len();
        assert!(before_late > after_turn_one);
        turn.receive(update(json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "c-stale",
            "status": "completed",
        })));
        assert_eq!(
            lock(&seen).len(),
            before_late,
            "late completed from Turn 1 must not emit into Turn 2"
        );
        assert!(
            !lock(&turn.sessions_needing_instructions).contains("parent"),
            "late completed from Turn 1 must not re-mark Turn 2 for instructions"
        );
    }

    #[test]
    fn statusless_manual_patch_retains_id_and_discarded_idle_completion_skips_instructions() {
        let (turn, seen) = recorded_turn();
        turn.compacting.store(true, Ordering::SeqCst);
        lock(&turn.compaction_state).manual_turn = true;
        turn.receive(update(json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "c-statusless",
        })));
        turn.end(TurnOutcome::Completed);
        let after_finish = lock(&seen).len();
        assert!(lock(&turn.sessions_needing_instructions).remove("parent"));

        turn.receive(update(json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "c-statusless",
            "status": "completed",
        })));
        assert_eq!(
            lock(&seen).len(),
            after_finish,
            "late completed for statusless manual id must not emit a duplicate compaction"
        );
        assert!(
            !lock(&turn.sessions_needing_instructions).contains("parent"),
            "discarded idle completion must not reschedule instructions"
        );
    }

    #[test]
    fn the_last_daemon_report_tells_the_daemons_as_they_ended() {
        let (turn, seen) = recorded_turn();
        let turn = std::sync::Arc::new(turn);
        turn.receive(update(json!({
            "sessionUpdate": "tool_call", "toolCallId": "call_1", "kind": "execute",
            "status": "in_progress", "rawInput": { "CommandLine": "serve", "IsDaemon": true },
        })));
        let held = lock(&turn.sink);
        let ending = {
            let turn = turn.clone();
            std::thread::spawn(move || turn.end(TurnOutcome::Completed))
        };
        let stopping = {
            let turn = turn.clone();
            std::thread::spawn(move || {
                turn.receive(update(json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "call_1",
                    "status": "completed",
                })));
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        drop(held);
        ending.join().unwrap();
        stopping.join().unwrap();
        let last = lock(&seen).iter().rev().find_map(|output| match output {
            ProviderOutput::BackgroundTasks { tasks, .. } => Some(tasks.len()),
            _ => None,
        });
        assert!(last.is_none_or(|running| running == 0), "{last:?}");
    }

    #[test]
    fn agys_end_settles_the_turn_before_its_prompt_stops_waiting() {
        let (turn, seen) = recorded_turn();
        let turn = std::sync::Arc::new(turn);
        let exit = {
            let turn = turn.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                turn.process_ended("fatal: config unreadable".into());
            })
        };
        let outcome = turn.failed_on(&RpcError::gone());
        assert!(turn.is_finished());
        turn.end(outcome);
        exit.join().unwrap();
        assert_eq!(
            lock(&seen).last(),
            Some(&ProviderOutput::TurnCompleted {
                outcome: TurnOutcome::Failed {
                    reason: TurnFailure::ProcessExited {
                        detail: "fatal: config unreadable".into()
                    }
                }
            })
        );
    }

    #[test]
    fn a_silent_prompt_is_judged_by_its_own_log() {
        let dir = std::env::temp_dir().join(format!("hoshi-agy-silent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("session.db");
        let _ = std::fs::remove_file(&file);
        let database = rusqlite::Connection::open(&file).unwrap();
        database
            .execute_batch(
                "CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer, status integer,
                 step_payload blob);
                 INSERT INTO steps VALUES (0, 14, 3, NULL), (1, 15, 3, NULL);",
            )
            .unwrap();
        let first = SessionLog::before_prompt(file.clone()).unwrap();
        database
            .execute("INSERT INTO steps VALUES (2, 15, 3, NULL)", [])
            .unwrap();
        let steered = SessionLog::before_prompt(file.clone()).unwrap();
        assert_eq!(fell_silent(Some(&first), false), TurnOutcome::Completed);
        assert!(matches!(
            fell_silent(Some(&steered), false),
            TurnOutcome::Failed { .. }
        ));
        assert!(
            matches!(fell_silent(Some(&first), true), TurnOutcome::Failed { .. }),
            "a message sent meanwhile has no answer"
        );
        database
            .execute(
                "INSERT INTO steps VALUES (3, 17, 3, CAST('Error 429, Message: slow down, Status: RESOURCE_EXHAUSTED' AS BLOB))",
                [],
            )
            .unwrap();
        assert!(matches!(
            fell_silent(Some(&steered), false),
            TurnOutcome::Failed {
                reason: TurnFailure::UsageLimited { .. }
            }
        ));
        drop(database);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_files_link_escapes_what_a_uri_cant_hold() {
        assert_eq!(
            file_uri(Path::new("/home/dev/my notes#1?.md")),
            "file:///home/dev/my%20notes%231%3F.md"
        );
        assert_eq!(
            file_uri(Path::new("C:\\dev\\año 100%.txt")),
            "file:///C:/dev/a%C3%B1o%20100%25.txt"
        );
    }

    #[test]
    fn only_images_agy_reads_go_whole() {
        let dir = std::env::temp_dir().join(format!("hoshi-agy-images-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("shot.png");
        std::fs::write(&png, [0x89, b'P', b'N', b'G']).unwrap();
        let reads = Capabilities {
            images: true,
            ..Capabilities::default()
        };
        assert_eq!(
            image(&png, "image/PNG", reads).map(|block| block["mimeType"].clone()),
            Some(json!("image/png"))
        );
        assert_eq!(image(&png, "image/svg+xml", reads), None);
        assert_eq!(image(&png, "image/gif", reads), None);
        assert_eq!(image(&png, "image/png", Capabilities::default()), None);
        assert_eq!(image(&dir.join("gone.png"), "image/png", reads), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn text_saved_as_utf16_reads_as_text() {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend("héllo".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(decoded(&bytes).as_deref(), Some("héllo"));
        assert_eq!(decoded(b"\xEF\xBB\xBFplain").as_deref(), Some("plain"));
        assert_eq!(decoded(&[0xFF, 0xFE, 0x41]), None);
    }
}
