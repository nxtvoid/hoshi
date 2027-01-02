//! Agent processes kept between turns, for the thread's next turn and the commands they left
//! running in the background, such as a dev server, and `await_background_tasks`, by which
//! the agent says which of its commands its turn waits for instead.

use crate::thread_tools::Modes;
use crate::{Notification, State, Turn, delegation, now};
use hoshi_core::{
    BackgroundTask, Event, ProviderOutput, ThreadBackgroundTasks, TurnOutcome,
    record_between_turn_compaction, start_woken_turn,
};
use hoshi_providers::{ProviderAdapter, RunningTurn};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

pub(crate) const TOOL: &str = "await_background_tasks";
const WAITING_NEXT: &str = "End your turn; it stays open until they finish.";
/// How long a kept process waits for its thread's next turn,
const IDLE_LIMIT: Duration = Duration::from_secs(2 * 60);
/// how long while the user has its thread open,
const SHOWN_IDLE_LIMIT: Duration = Duration::from_secs(8 * 60);
/// and how long it may go without reporting anything while it has work ahead.
const BACKGROUND_IDLE_LIMIT: Duration = Duration::from_secs(4 * 60 * 60);
/// How long after its commands ended its agent may still wake for them.
const WAKE_GRACE: Duration = Duration::from_secs(5);
/// How long a process being ended gets to be gone before its folder is removed anyway.
const EXIT_WAIT: Duration = Duration::from_secs(7);
const EXIT_POLL: Duration = Duration::from_millis(20);

/// A process whose turn completed, kept for the thread's next turn and the commands it left
/// running.
pub(crate) struct Lingering {
    pub process: u64,
    /// The turn it was kept after.
    pub turn_id: String,
    pub running: Box<dyn RunningTurn>,
    /// The commands it runs, once it reported any.
    pub background: Option<ThreadBackgroundTasks>,
    /// Its turn owed a delegated task's answer, so the turn it wakes for answers again.
    pub owes_answer: bool,
    /// As a delegated task, it holds back its answer until it wakes for the commands it
    /// awaits.
    pub holds_answer: bool,
    /// Its commands all ended. While its agent is to answer that, it shows once it wakes or
    /// ends: a task waiting on them would otherwise read as done for a moment.
    pub ended: bool,
    /// When it last reported anything, by the wall clock: a monotonic one stops while the
    /// computer sleeps on Linux and macOS, and the process would outlive its sign-in.
    pub heard_at: SystemTime,
    /// The modes its last turn started in.
    pub modes: Modes,
    /// What the user may write after its last turn is worth suggesting.
    pub suggests: bool,
    /// Its thread may get a next turn from the user, which it waits for; not so a delegated
    /// task that answered.
    pub awaits_turn: bool,
}

/// What still works in folders about to be removed, which a process working in them
/// prevents on Windows: agent processes being ended, and those the adapters keep.
pub(crate) struct Leaving {
    ending: Vec<Box<dyn RunningTurn>>,
    adapters: Vec<Arc<dyn ProviderAdapter>>,
}

impl Leaving {
    /// Returns once nothing works in `folders` any more, or a moment passed.
    pub(crate) fn wait(&self, folders: &[&str]) {
        for adapter in &self.adapters {
            for folder in folders {
                adapter.leave_folder(Path::new(folder));
            }
        }
        let deadline = Instant::now() + EXIT_WAIT;
        while self.ending.iter().any(|process| !process.gone()) && Instant::now() < deadline {
            thread::sleep(EXIT_POLL);
        }
    }
}

impl Lingering {
    /// The agent awaits commands it runs: its turn ended, but its work did not.
    pub fn waits(&self) -> bool {
        self.background
            .as_ref()
            .is_some_and(|background| background.waiting)
    }

    /// How long it may stay quiet depends on what is due in it: commands or a scheduled
    /// run, the next turn of a thread `shown` or not, an answer its agent may still wake for,
    /// or nothing.
    fn quiet_too_long(&self, now: SystemTime, shown: bool) -> bool {
        let limit = if self.runs_background_work() || self.running.awaits_work() {
            BACKGROUND_IDLE_LIMIT
        } else if self.awaits_turn && shown {
            SHOWN_IDLE_LIMIT
        } else if self.awaits_turn || self.running.may_wake() {
            IDLE_LIMIT
        } else {
            WAKE_GRACE
        };
        now.duration_since(self.heard_at).unwrap_or_default() >= limit
    }
}

impl Lingering {
    /// Commands still run in it, which ending it would end too.
    pub fn runs_background_work(&self) -> bool {
        !self.ended
            && self
                .background
                .as_ref()
                .is_some_and(|background| !background.tasks.is_empty())
    }

    /// Its agent awaits commands it runs, or holds back a task's answer until they end. A
    /// command it left running unawaited, such as a dev server, is not work it waits on.
    pub fn keeps_agent_working(&self) -> bool {
        !self.ended && (self.holds_answer || (self.waits() && self.runs_background_work()))
    }

    /// The commands it ran just ended, so its agent may wake for them.
    fn may_wake(&self) -> bool {
        self.ended
            && self
                .heard_at
                .elapsed()
                .is_ok_and(|silent| silent < WAKE_GRACE)
    }

    /// Something in it is still due, besides the thread's next turn: commands that run,
    /// what its agent scheduled or has yet to answer, or the wake for commands just ended.
    pub fn has_work_ahead(&self) -> bool {
        self.runs_background_work()
            || self.running.awaits_work()
            || self.running.may_wake()
            || self.may_wake()
    }
}

fn processes(ending: Vec<(String, Box<dyn RunningTurn>)>) -> Vec<Box<dyn RunningTurn>> {
    ending.into_iter().map(|(_, process)| process).collect()
}

impl State {
    /// Whether moving the thread to another provider would end what its agent left running, or
    /// cut the turn it is about to wake for.
    pub(crate) fn holds_off_switch(&self, thread_id: &str) -> bool {
        self.lingering
            .get(thread_id)
            .is_some_and(|lingering| lingering.runs_background_work() || lingering.may_wake())
    }

    /// Whether agents work: a turn runs or waits to start, or an agent awaits its commands.
    /// The release grace covers the moment between its commands ending and its agent waking.
    pub(crate) fn agents_work(&self) -> bool {
        !self.turns.is_empty()
            || self.parked.values().any(|turns| !turns.is_empty())
            || self.lingering.values().any(Lingering::keeps_agent_working)
    }

    pub(crate) fn refresh_keep_awake(&self) {
        self.keep_awake.set_busy(self.agents_work());
    }

    fn lingering_of(&self, provider: &str) -> impl Iterator<Item = (&String, &Lingering)> {
        self.lingering.iter().filter(move |(thread_id, _)| {
            self.model
                .thread(thread_id)
                .is_some_and(|thread| thread.provider == provider)
        })
    }

    /// Whether agents of `provider` kept between turns still have work to end or answers to
    /// give.
    pub(crate) fn keeps_agents_busy(&self, provider: &str) -> bool {
        self.lingering_of(provider)
            .any(|(_, lingering)| lingering.has_work_ahead() || lingering.holds_answer)
    }

    pub(crate) fn close_lingering_of(&mut self, provider: &str) {
        let threads: Vec<String> = self
            .lingering_of(provider)
            .map(|(thread_id, _)| thread_id.clone())
            .collect();
        for thread_id in threads {
            self.close_lingering(&thread_id);
        }
    }

    /// The agent process of the thread: its turn's, or the one kept between turns.
    fn agent_process(&self, thread_id: &str) -> Option<&dyn RunningTurn> {
        match self.turns.get(thread_id) {
            Some(turn) => Some(turn.running.as_ref()),
            None => self
                .lingering
                .get(thread_id)
                .map(|lingering| lingering.running.as_ref()),
        }
    }

    /// Turn `turn_id` moved the thread to a worktree its agent made: the process that ran it
    /// may run the next turns there, unless another turn took the thread since.
    pub(crate) fn agent_moved(&self, thread_id: &str, turn_id: &str, cwd: &str) {
        let process = match self.turns.get(thread_id) {
            Some(turn) => (turn.id == turn_id).then_some(turn.running.as_ref()),
            None => self
                .lingering
                .get(thread_id)
                .filter(|lingering| lingering.turn_id == turn_id)
                .map(|lingering| lingering.running.as_ref()),
        };
        if let Some(process) = process {
            process.moved_to(cwd);
        }
    }

    /// The commands the thread's agent still runs in the background.
    pub(crate) fn background_commands(&self, thread_id: &str) -> &[BackgroundTask] {
        let background = match self.turns.get(thread_id) {
            Some(turn) => turn.background.as_ref(),
            None => self
                .lingering
                .get(thread_id)
                .filter(|lingering| !lingering.ended)
                .and_then(|lingering| lingering.background.as_ref()),
        };
        background.map_or(&[], |background| background.tasks.as_slice())
    }

    /// When `task_id` started, in Unix milliseconds, if it is the only command the thread's
    /// agent runs in the background: whatever servers the agent started since are its.
    pub(crate) fn sole_background_command(&self, thread_id: &str, task_id: &str) -> Option<u64> {
        match self.background_commands(thread_id) {
            [only] if only.task_id == task_id => Some(only.started_at),
            _ => None,
        }
    }

    pub(crate) fn runs_background_command(&self, thread_id: &str, task_id: &str) -> bool {
        self.background_commands(thread_id)
            .iter()
            .any(|task| task.task_id == task_id)
    }

    /// Has the thread's agent end a command it runs in the background, which it then takes
    /// as stopped by the user and not as failed.
    pub(crate) fn stop_background_command(&self, thread_id: &str, task_id: &str) {
        if let Some(process) = self.agent_process(thread_id) {
            process.stop_background_task(task_id);
        }
    }

    /// Has the thread's agent end every command it runs in the background, as stopped by the
    /// user. The only one, with when it started, when it ran alone.
    pub(crate) fn stop_background_commands(&self, thread_id: &str) -> Option<(String, u64)> {
        let commands: Vec<(String, u64)> = self
            .background_commands(thread_id)
            .iter()
            .map(|task| (task.task_id.clone(), task.started_at))
            .collect();
        for (task_id, _) in &commands {
            self.stop_background_command(thread_id, task_id);
        }
        match <[_; 1]>::try_from(commands) {
            Ok([only]) => Some(only),
            Err(_) => None,
        }
    }

    /// What agent process `process` reports: for the turn it runs, or for its thread between
    /// turns. A process the thread no longer has is not heard.
    pub(crate) fn receive_from(&mut self, thread_id: &str, process: u64, output: ProviderOutput) {
        let turn_id = self
            .turns
            .get(thread_id)
            .filter(|turn| turn.process == process)
            .map(|turn| turn.id.clone());
        if let Some(turn_id) = turn_id {
            if output == ProviderOutput::Woke
                && let Some(turn) = self.turns.get_mut(thread_id)
                && std::mem::take(&mut turn.owes_answer)
            {
                self.reopen_task(thread_id);
            }
            self.receive(thread_id, &turn_id, output);
        } else if self
            .lingering
            .get(thread_id)
            .is_some_and(|lingering| lingering.process == process)
        {
            self.receive_between_turns(thread_id, output);
        }
    }

    fn receive_between_turns(&mut self, thread_id: &str, output: ProviderOutput) {
        if !matches!(output, ProviderOutput::PromptSuggestion { .. })
            && let Some(lingering) = self.lingering.get_mut(thread_id)
        {
            lingering.heard_at = SystemTime::now();
        }
        match output {
            ProviderOutput::BackgroundTasks { tasks, .. } if tasks.is_empty() => {
                let settled = self.lingering.get_mut(thread_id).and_then(|lingering| {
                    lingering.ended = true;
                    let answers = lingering.holds_answer || lingering.running.may_wake();
                    if answers {
                        None
                    } else {
                        lingering.background.take()
                    }
                });
                self.clear_background(thread_id, settled.as_ref());
            }
            ProviderOutput::BackgroundTasks { tasks, waiting } => {
                let background = ThreadBackgroundTasks {
                    thread_id: thread_id.to_owned(),
                    tasks,
                    waiting,
                };
                if let Some(lingering) = self.lingering.get_mut(thread_id) {
                    lingering.background = Some(background.clone());
                }
                (self.notify)(Notification::BackgroundTasks(background));
                self.save_recovery(thread_id);
            }
            ProviderOutput::ContextUsageCleared => {
                self.clear_context_usage_for(thread_id);
            }
            ProviderOutput::PromptSuggestion { text } => self.suggest_prompt(thread_id, text),
            output @ (ProviderOutput::CompactionFinished { .. }
            | ProviderOutput::CompactionFailed { .. }) => {
                if let Some(turn_id) = self
                    .lingering
                    .get(thread_id)
                    .map(|lingering| lingering.turn_id.clone())
                {
                    let now = now();
                    let events = record_between_turn_compaction(
                        &self.model,
                        thread_id,
                        &turn_id,
                        output,
                        &now,
                    );
                    if !events.is_empty()
                        && let Err(error) = self.commit(&events, &now)
                    {
                        eprintln!("hoshi: failed to record a between-turn compaction: {error}");
                    }
                }
            }
            ProviderOutput::Woke => self.wake(thread_id),
            ProviderOutput::ProcessEnded => {
                if let Some(lingering) = self.lingering.remove(thread_id) {
                    self.clear_background(thread_id, lingering.background.as_ref());
                    self.answer_held(thread_id, &lingering);
                }
            }
            _ => {}
        }
        self.refresh_keep_awake();
    }

    /// The agent went on by itself after its turn, as a command it left running ended: a
    /// turn of its own, in the process it kept.
    fn wake(&mut self, thread_id: &str) {
        let turn_id = delegation::new_id();
        let now = now();
        let events = start_woken_turn(&self.model, thread_id, &turn_id, &now);
        if events.is_empty() {
            return;
        }
        if let Err(error) = self.commit(&events, &now) {
            eprintln!("hoshi: failed to start the turn the agent woke for: {error}");
            return;
        }
        let Some(lingering) = self.lingering.remove(thread_id) else {
            return;
        };
        if lingering.owes_answer {
            self.reopen_task(thread_id);
        }
        let background = if lingering.ended {
            self.clear_background(thread_id, lingering.background.as_ref());
            None
        } else {
            self.resumed_background(lingering.background)
        };
        let (workspace, checkpointed) = self
            .cwd(thread_id)
            .map(|cwd| self.turn_workspace(thread_id, &turn_id, &cwd))
            .unwrap_or_default();
        self.turns.insert(
            thread_id.to_owned(),
            Turn {
                id: turn_id,
                process: lingering.process,
                running: lingering.running,
                workspace,
                checkpointed,
                arrivals: 0,
                questions: Default::default(),
                cursor: None,
                background,
                compacting: false,
                suggests: false,
                handoff: None,
                owes_answer: false,
                modes: lingering.modes,
                startup: None,
                answered: false,
            },
        );
        self.refresh_keep_awake();
    }

    /// Keeps the process of a turn that just completed, when it stays, for the thread's next
    /// turn and the commands it runs in the background; otherwise clears what the turn showed
    /// running. A delegated task's only stays for what is still due in it, or for the plan
    /// it has yet to get approved.
    pub(crate) fn keep_between_turns(&mut self, thread_id: &str, turn: Turn) {
        let Turn {
            id: turn_id,
            process,
            running,
            background,
            modes,
            suggests,
            ..
        } = turn;
        if !running.lingers() {
            self.clear_background(thread_id, background.as_ref());
            return;
        }
        let thread = self.model.thread(thread_id);
        let shown = thread.is_some_and(|thread| !thread.archived);
        let plans = thread.is_some_and(|thread| thread.plan_mode);
        let owes_answer = self.delegations.contains_key(thread_id);
        let lingering = Lingering {
            process,
            turn_id,
            running,
            background,
            owes_answer,
            holds_answer: false,
            ended: false,
            heard_at: SystemTime::now(),
            modes,
            suggests,
            awaits_turn: !owes_answer || plans,
        };
        if !shown || (!lingering.awaits_turn && !lingering.has_work_ahead()) {
            self.end_lingering(thread_id, lingering);
            return;
        }
        self.lingering.insert(thread_id.to_owned(), lingering);
    }

    /// Ends the process a thread's completed turn kept, and the commands running in it.
    pub(crate) fn close_lingering(&mut self, thread_id: &str) {
        if !self.turns.contains_key(thread_id) {
            self.outdated_processes.remove(thread_id);
        }
        if let Some(lingering) = self.lingering.remove(thread_id) {
            self.answer_held(thread_id, &lingering);
            self.end_lingering(thread_id, lingering);
            self.refresh_keep_awake();
        }
    }

    /// A delegated task whose agent awaited commands answers once it woke for them; when its
    /// process ends before that, it answers as stopped with what it said last. Quitting
    /// leaves the answer to the turn that goes on after the restart.
    fn answer_held(&mut self, thread_id: &str, lingering: &Lingering) {
        if lingering.holds_answer && !self.turns.contains_key(thread_id) && !self.recovery.quitting
        {
            self.hand_back(thread_id, &TurnOutcome::Interrupted);
        }
    }

    /// The commands a kept process runs, as the turn that now runs in it shows them: no
    /// longer only waited for.
    pub(crate) fn resumed_background(
        &self,
        background: Option<ThreadBackgroundTasks>,
    ) -> Option<ThreadBackgroundTasks> {
        background.map(|mut background| {
            if background.waiting {
                background.waiting = false;
                (self.notify)(Notification::BackgroundTasks(background.clone()));
            }
            background
        })
    }

    /// A process still exiting is kept track of until it is gone, for what must wait for
    /// that.
    pub(crate) fn end_lingering(&mut self, thread_id: &str, lingering: Lingering) {
        lingering.running.close();
        self.clear_background(thread_id, lingering.background.as_ref());
        self.ending.retain(|(_, process)| !process.gone());
        if !lingering.running.gone() {
            self.ending.push((thread_id.to_owned(), lingering.running));
        }
    }

    /// What must be gone before the folders of `thread_ids` are removed.
    pub(crate) fn leaving(&mut self, thread_ids: &[String]) -> Leaving {
        let (ending, others) = std::mem::take(&mut self.ending)
            .into_iter()
            .partition(|(thread_id, _)| thread_ids.contains(thread_id));
        self.ending = others;
        Leaving {
            ending: processes(ending),
            adapters: self.adapters.clone(),
        }
    }

    /// Every agent process still exiting, as before a provider's CLI is replaced.
    pub(crate) fn leaving_all(&mut self) -> Leaving {
        Leaving {
            ending: processes(std::mem::take(&mut self.ending)),
            adapters: Vec::new(),
        }
    }

    /// Ends the processes kept only for a next turn, `provider`'s or all: what they were
    /// started with, such as their adapter or account, changed.
    pub(crate) fn close_waiting_lingering(&mut self, provider: Option<&str>) {
        let waiting: Vec<String> = self
            .lingering
            .iter()
            .filter(|(thread_id, lingering)| {
                !lingering.has_work_ahead()
                    && !lingering.holds_answer
                    && provider.is_none_or(|provider| {
                        self.model
                            .thread(thread_id)
                            .is_some_and(|thread| thread.provider == provider)
                    })
            })
            .map(|(thread_id, _)| thread_id.clone())
            .collect();
        for thread_id in waiting {
            self.close_lingering(&thread_id);
        }
    }

    /// Ends the processes of threads that are gone, archived or moved to another session.
    pub(crate) fn close_lingering_after(&mut self, events: &[Event]) {
        for event in events {
            match event {
                Event::ThreadDeleted { thread_id }
                | Event::ThreadArchivedSet {
                    thread_id,
                    archived: true,
                }
                | Event::ThreadRewound { thread_id, .. }
                | Event::ThreadWorktreeReleased { thread_id }
                | Event::ThreadCleanedUp { thread_id } => self.close_lingering(thread_id),
                _ => {}
            }
        }
    }

    fn shows(&self, thread_id: &str) -> bool {
        self.shown_thread.as_deref() == Some(thread_id)
    }

    /// Ends the process kept for `thread_id` when it went quiet for longer than it may.
    pub(crate) fn close_lingering_if_idle(&mut self, thread_id: &str, now: SystemTime) {
        if self
            .lingering
            .get(thread_id)
            .is_some_and(|lingering| lingering.quiet_too_long(now, self.shows(thread_id)))
        {
            self.close_lingering(thread_id);
        }
    }

    /// Ends the processes kept between turns that went quiet for longer than they may.
    pub(crate) fn close_idle_lingering(&mut self, now: SystemTime) {
        let quiet: Vec<String> = self
            .lingering
            .iter()
            .filter(|(thread_id, lingering)| lingering.quiet_too_long(now, self.shows(thread_id)))
            .map(|(thread_id, _)| thread_id.clone())
            .collect();
        for thread_id in quiet {
            self.close_lingering(&thread_id);
        }
        self.ending.retain(|(_, process)| !process.gone());
    }

    pub(crate) fn close_all_lingering(&mut self) {
        let threads: Vec<String> = self.lingering.keys().cloned().collect();
        for thread_id in threads {
            self.close_lingering(&thread_id);
        }
    }

    pub(crate) fn clear_background(
        &self,
        thread_id: &str,
        background: Option<&ThreadBackgroundTasks>,
    ) {
        self.save_recovery(thread_id);
        if background.is_some_and(|background| !background.tasks.is_empty()) {
            (self.notify)(Notification::BackgroundTasks(ThreadBackgroundTasks {
                thread_id: thread_id.to_owned(),
                tasks: Vec::new(),
                waiting: false,
            }));
        }
    }

    /// `await_background_tasks`: the turn waits for these commands, or no longer does.
    pub(crate) fn await_background_tasks(
        &self,
        caller: &str,
        arguments: &Value,
    ) -> Result<Value, String> {
        let task_ids: Vec<String> = arguments["backgroundTaskIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|task_id| !task_id.is_empty())
            .map(str::to_owned)
            .collect();
        if task_ids.is_empty() {
            return Err(
                "`backgroundTaskIds` is empty: pass the id each background Bash or Monitor command reported"
                    .into(),
            );
        }
        let waiting = arguments["waiting"].as_bool().unwrap_or(true);
        let turn = self
            .turns
            .get(caller)
            .ok_or("this thread's turn isn't running")?;
        let running = turn
            .running
            .await_background_tasks(&task_ids, waiting)
            .ok_or("this thread's agent can't wait for background commands")?;
        let not_running: Vec<&String> = task_ids
            .iter()
            .filter(|task_id| !running.contains(task_id))
            .collect();
        let mut result = json!({ "waiting": waiting, "backgroundTaskIds": running });
        if !not_running.is_empty() {
            result["notRunning"] = json!(not_running);
        }
        if waiting && !running.is_empty() {
            result["next"] = json!(WAITING_NEXT);
        }
        Ok(result)
    }
}
