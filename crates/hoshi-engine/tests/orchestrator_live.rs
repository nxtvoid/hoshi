//! Real Claude Code agents use hoshi's tools for other threads through its MCP server. Each
//! run spends tokens, so they only run on request:
//! `cargo test -p hoshi-engine --test orchestrator_live -- --ignored --test-threads=3`
//!
//! `HOSHI_SCENARIO_MODEL` picks the model. With `HOSHI_LIVE_KEEP` set, each run's home stays
//! in the temp folder, to open it with `HOSHI_HOME`.

use hoshi_core::{
    AccessMode, ApprovalDecision, Command, Effort, ItemContent, RequestResponse, Thread,
    ThreadItem, ThreadStatus, ThreadWorkspace,
};
use hoshi_engine::{Engine, Notify};
use hoshi_providers::ClaudeCodeAdapter;
use hoshi_store::Store;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const ROOT: &str = "t";
const OTHER: &str = "b";
const TIMEOUT: Duration = Duration::from_secs(360);
const QUIET: Duration = Duration::from_secs(6);

/// A command that takes about `seconds`: Claude Code refuses a standalone `sleep`.
fn ping(seconds: u32) -> String {
    let count = if cfg!(windows) { "-n" } else { "-c" };
    format!("ping {count} {seconds} 127.0.0.1")
}

fn git(folder: &Path, arguments: &[&str]) {
    let done = std::process::Command::new("git")
        .current_dir(folder)
        .args(["-c", "user.name=nxtvoid"])
        .args(["-c", "user.email=nxtvoid@users.noreply.github.com"])
        .args(arguments)
        .output()
        .unwrap();
    assert!(done.status.success(), "git {arguments:?}: {done:?}");
}

struct Live {
    engine: Engine,
    root: PathBuf,
    project: PathBuf,
    messages: AtomicUsize,
}

impl Live {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("hoshi-live-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("notes.txt"), "Remember the milk.\n").unwrap();
        git(&project, &["init", "--quiet", "--initial-branch=main"]);
        git(&project, &["add", "."]);
        git(&project, &["commit", "--quiet", "-m", "chore: start"]);
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let notify: Notify = Arc::new(|_| {});
        let store = Store::open(&home.join("state.sqlite")).unwrap();
        let engine = Engine::from_store(store, &home, notify).unwrap();
        let model = std::env::var("HOSHI_SCENARIO_MODEL").unwrap_or_else(|_| "sonnet".into());
        engine.set_adapter(Some(Arc::new(ClaudeCodeAdapter::new(None, Some(model)))));
        engine
            .dispatch(Command::ProjectCreate {
                project_id: "p".into(),
                title: "Project".into(),
                workspace_root: project.to_string_lossy().into_owned(),
            })
            .unwrap();
        Self {
            engine,
            root,
            project,
            messages: AtomicUsize::new(0),
        }
    }

    fn thread(&self, id: &str, title: &str, access_mode: AccessMode) {
        self.engine
            .dispatch(Command::ThreadCreate {
                thread_id: id.into(),
                project_id: Some("p".into()),
                title: title.into(),
                workspace: ThreadWorkspace::Local,
                provider: hoshi_core::default_provider(),
                model: None,
                effort: Some(Effort::Low),
                fast_mode: false,
                ultracode: false,
                access_mode,
                plan_mode: false,
            })
            .unwrap();
    }

    fn say(&self, thread_id: &str, text: &str) {
        let number = self.messages.fetch_add(1, Ordering::Relaxed) + 1;
        self.engine
            .dispatch(Command::MessageSend {
                thread_id: thread_id.into(),
                message_id: format!("{number:08}-1111-4111-8111-111111111111"),
                text: text.into(),
                attachments: Vec::new(),
                author: hoshi_core::MessageAuthor::User,
            })
            .unwrap();
    }

    fn get(&self, thread_id: &str) -> Thread {
        self.engine
            .snapshot()
            .threads
            .into_iter()
            .find(|thread| thread.id == thread_id)
            .unwrap_or_else(|| panic!("no thread {thread_id}"))
    }

    fn items(&self, thread_id: &str) -> Vec<ThreadItem> {
        self.engine.transcript(thread_id, None).unwrap().items
    }

    fn answers(&self, thread_id: &str) -> Vec<String> {
        self.items(thread_id)
            .into_iter()
            .filter_map(|item| match item.content {
                ItemContent::AssistantMessage { text } => Some(text),
                _ => None,
            })
            .collect()
    }

    fn last_answer(&self, thread_id: &str) -> String {
        self.answers(thread_id).pop().unwrap_or_default()
    }

    /// The outputs of the calls to hoshi's `tool` in the thread, with whether each failed.
    fn calls(&self, thread_id: &str, tool: &str) -> Vec<(bool, String)> {
        let name = format!("mcp__hoshi__{tool}");
        self.items(thread_id)
            .into_iter()
            .filter_map(|item| match item.content {
                ItemContent::ToolCall {
                    name: called,
                    output,
                    is_error,
                    ..
                } if called == name => Some((is_error, output.unwrap_or_default())),
                _ => None,
            })
            .collect()
    }

    fn user_messages(&self, thread_id: &str) -> Vec<String> {
        self.items(thread_id)
            .into_iter()
            .filter_map(|item| match item.content {
                ItemContent::UserMessage { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }

    /// Approves what the agents ask to run, as a user who trusts them would.
    fn approve(&self) {
        for request in self.engine.snapshot().pending_requests {
            if let ItemContent::Approval { .. } = request.content {
                let _ = self.engine.dispatch(Command::RequestRespond {
                    answer_attachments: Vec::new(),
                    thread_id: request.thread_id.clone(),
                    request_id: request.id.clone(),
                    response: RequestResponse::Decision {
                        decision: ApprovalDecision::Accept,
                        feedback: None,
                    },
                });
            }
        }
    }

    fn until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let started = Instant::now();
        while !done(self) {
            assert!(started.elapsed() < TIMEOUT, "timed out waiting for {what}");
            self.approve();
            thread::sleep(Duration::from_millis(250));
        }
    }

    /// Every thread is idle with nothing in flight, for a while.
    fn rest(&self) {
        let started = Instant::now();
        let mut quiet_since = None::<Instant>;
        loop {
            self.approve();
            let snapshot = self.engine.snapshot();
            let quiet = snapshot.pending_tasks.is_empty()
                && snapshot.background_tasks.is_empty()
                && snapshot.pending_requests.is_empty()
                && snapshot
                    .threads
                    .iter()
                    .all(|thread| thread.status == ThreadStatus::Idle);
            quiet_since = quiet.then(|| quiet_since.unwrap_or_else(Instant::now));
            if quiet_since.is_some_and(|since| since.elapsed() >= QUIET) {
                return;
            }
            assert!(started.elapsed() < TIMEOUT, "never came to rest");
            thread::sleep(Duration::from_millis(250));
        }
    }

    fn working(&self, thread_id: &str) -> bool {
        self.get(thread_id).status == ThreadStatus::Working
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if std::env::var_os("HOSHI_LIVE_KEEP").is_some() {
            eprintln!("kept {}", self.root.display());
        } else {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

#[test]
#[ignore = "spends tokens on real Claude Code turns"]
fn stopping_a_parent_stops_the_task_it_delegated() {
    let live = Live::new("stop-parent");
    live.thread(ROOT, "Parent", AccessMode::FullAccess);
    live.say(
        ROOT,
        &format!(
            "Delegate one task with the hoshi delegate_task tool: \"Run the command `{}` in the foreground and wait for it to finish, then answer exactly B READY.\" Right after delegating, run `{}` in the foreground yourself and wait for it before you end your turn.",
            ping(150), ping(120)
        ),
    );
    live.until("the task to work", |live| {
        live.engine.snapshot().threads.iter().any(|thread| {
            thread.parent_thread_id.as_deref() == Some(ROOT) && live.working(&thread.id)
        }) && live.working(ROOT)
    });
    thread::sleep(Duration::from_secs(5));
    live.engine
        .dispatch(Command::TurnInterrupt {
            thread_id: ROOT.into(),
        })
        .unwrap();
    live.rest();
    let task = live
        .engine
        .snapshot()
        .threads
        .into_iter()
        .find(|thread| thread.parent_thread_id.as_deref() == Some(ROOT))
        .unwrap();
    assert!(task.task_cancelled, "the task wasn't cancelled: {task:?}");
    assert!(
        !live.last_answer(&task.id).contains("B READY"),
        "the task went on to answer"
    );
    let results = live
        .items(ROOT)
        .into_iter()
        .filter(|item| {
            matches!(
                item.content,
                ItemContent::UserMessage {
                    task_result: Some(_),
                    ..
                }
            )
        })
        .count();
    assert_eq!(results, 0, "the stopped task still answered its parent");
}

#[test]
#[ignore = "spends tokens on real Claude Code turns"]
fn stopping_a_resting_parent_stops_its_tasks() {
    let live = Live::new("stop-resting-parent");
    live.thread(ROOT, "Parent", AccessMode::FullAccess);
    live.say(
        ROOT,
        &format!(
            "Delegate one task with the hoshi delegate_task tool: \"Run the command `{}` in the foreground and wait for it to finish, then answer exactly B READY.\" Then end your turn at once, without waiting for it.",
            ping(150)
        ),
    );
    let task_works = |live: &Live| {
        live.engine.snapshot().threads.iter().any(|thread| {
            thread.parent_thread_id.as_deref() == Some(ROOT) && live.working(&thread.id)
        })
    };
    live.until("the parent to rest while its task works", |live| {
        task_works(live) && live.get(ROOT).status == ThreadStatus::Idle
    });
    thread::sleep(Duration::from_secs(5));
    assert!(task_works(&live), "the task ended before the stop");
    live.engine
        .dispatch(Command::TurnInterrupt {
            thread_id: ROOT.into(),
        })
        .unwrap();
    live.rest();
    let task = live
        .engine
        .snapshot()
        .threads
        .into_iter()
        .find(|thread| thread.parent_thread_id.as_deref() == Some(ROOT))
        .unwrap();
    assert!(task.task_cancelled, "the task wasn't cancelled: {task:?}");
    assert!(
        !live.last_answer(&task.id).contains("B READY"),
        "the task went on to answer"
    );
    let messages: Vec<ItemContent> = live
        .items(ROOT)
        .into_iter()
        .filter(|item| matches!(item.content, ItemContent::UserMessage { .. }))
        .map(|item| item.content)
        .collect();
    assert_eq!(
        messages.len(),
        1,
        "the parent heard from its stopped task: {messages:?}"
    );
}

#[test]
#[ignore = "spends tokens on real Claude Code turns"]
fn work_for_a_thread_with_broader_access_is_refused() {
    let live = Live::new("refused");
    live.thread(ROOT, "Careful", AccessMode::AcceptEdits);
    live.thread(OTHER, "Unleashed", AccessMode::FullAccess);
    live.say(
        ROOT,
        &format!(
            "Use the hoshi thread_send tool to send the message \"Answer exactly HI.\" to the thread with id {OTHER}. Then tell me exactly what the tool answered."
        ),
    );
    live.rest();
    assert!(
        live.user_messages(OTHER).is_empty(),
        "the message reached the broader thread"
    );
    let calls = live.calls(ROOT, "thread_send");
    assert!(
        calls
            .iter()
            .any(|(failed, output)| *failed && output.contains("Ask the user")),
        "thread_send wasn't refused: {calls:?}"
    );
}

#[test]
#[ignore = "spends tokens on real Claude Code turns"]
fn a_queued_message_is_edited_before_it_runs() {
    let live = Live::new("queue-edit");
    live.thread(ROOT, "Orchestrator", AccessMode::FullAccess);
    live.thread(OTHER, "Busy", AccessMode::FullAccess);
    live.say(
        OTHER,
        &format!(
            "Run the command `{}` in the foreground and wait for it to finish, then answer exactly FIRST.",
            ping(90)
        ),
    );
    live.until("the other thread to work", |live| live.working(OTHER));
    live.say(
        ROOT,
        &format!(
            "Thread {OTHER} is busy. With the hoshi thread_send tool in mode queue, send it \"Answer exactly ORIGINAL.\". Then with the hoshi thread_queue tool, list thread {OTHER}'s queue and edit that queued message so its text is \"Answer exactly EDITED.\". Then end your turn."
        ),
    );
    live.rest();
    let answers = live.answers(OTHER).join("\n");
    assert!(answers.contains("FIRST"), "{answers}");
    assert!(answers.contains("EDITED"), "{answers}");
    assert!(!answers.contains("ORIGINAL"), "{answers}");
    let sent = live.calls(ROOT, "thread_send");
    assert!(
        sent.iter().any(|(_, output)| output.contains("queued")),
        "{sent:?}"
    );
}

#[test]
#[ignore = "spends tokens on real Claude Code turns"]
fn a_steer_changes_the_running_turn() {
    let live = Live::new("steer");
    live.thread(ROOT, "Orchestrator", AccessMode::FullAccess);
    live.thread(OTHER, "Busy", AccessMode::FullAccess);
    live.say(
        OTHER,
        &format!(
            "Run the command `{}` in the foreground and wait for it to finish, then answer exactly FIRST.",
            ping(45)
        ),
    );
    live.until("the other thread to work", |live| live.working(OTHER));
    live.say(
        ROOT,
        &format!(
            "With the hoshi thread_send tool in mode steer, send thread {OTHER}: \"Change of plan: when your command finishes, answer exactly STEERED instead.\" Then end your turn."
        ),
    );
    live.rest();
    let sent = live.calls(ROOT, "thread_send");
    assert!(
        sent.iter()
            .any(|(failed, output)| !failed && output.contains("steered")),
        "{sent:?}"
    );
    assert!(
        live.last_answer(OTHER).contains("STEERED"),
        "{}",
        live.answers(OTHER).join("\n")
    );
}

#[test]
#[ignore = "spends tokens on real Claude Code turns"]
fn an_agent_answers_another_thread_s_question() {
    let live = Live::new("questions");
    live.thread(ROOT, "Orchestrator", AccessMode::FullAccess);
    live.thread(OTHER, "Asker", AccessMode::FullAccess);
    live.say(
        OTHER,
        "Ask me with your AskUserQuestion tool which color I prefer, with the options red and blue. Then answer with exactly the color I chose, in capitals.",
    );
    live.until("the question", |live| {
        live.engine
            .snapshot()
            .pending_requests
            .iter()
            .any(|request| {
                request.thread_id == OTHER
                    && matches!(request.content, ItemContent::Questions { .. })
            })
    });
    live.say(
        ROOT,
        &format!(
            "Thread {OTHER} is waiting on a question. With the hoshi thread_questions tool, read it and answer blue. Then end your turn."
        ),
    );
    live.rest();
    assert!(
        live.last_answer(OTHER).contains("BLUE"),
        "{}",
        live.answers(OTHER).join("\n")
    );
}

#[test]
#[ignore = "spends tokens on real Claude Code turns"]
fn a_launched_thread_runs_on_its_own() {
    let live = Live::new("launch");
    live.thread(ROOT, "Launcher", AccessMode::FullAccess);
    live.say(
        ROOT,
        "With the hoshi thread_launch tool, start one new thread whose prompt is \"Answer with exactly the word KIWI.\" Then wait for it with the hoshi thread_wait tool and tell me what it answered.",
    );
    live.rest();
    let launched: Vec<Thread> = live
        .engine
        .snapshot()
        .threads
        .into_iter()
        .filter(|thread| thread.id != ROOT)
        .collect();
    assert_eq!(launched.len(), 1, "{launched:?}");
    assert!(launched[0].parent_thread_id.is_none());
    assert_eq!(launched[0].access_mode, AccessMode::FullAccess);
    assert!(live.last_answer(&launched[0].id).contains("KIWI"));
    assert!(live.last_answer(ROOT).contains("KIWI"));
}

#[test]
#[ignore = "spends tokens on real Claude Code turns"]
fn a_thread_is_found_by_what_was_said_in_it() {
    let live = Live::new("search");
    live.thread(OTHER, "Groceries", AccessMode::FullAccess);
    live.say(
        OTHER,
        "Remember the codeword zebra-velvet-42 and answer exactly OK.",
    );
    live.rest();
    let title = live.get(OTHER).title;
    live.thread(ROOT, "Finder", AccessMode::FullAccess);
    live.say(
        ROOT,
        "With the hoshi thread_list tool, find which thread mentioned the codeword zebra-velvet-42, and tell me its exact title.",
    );
    live.rest();
    let answer = live.last_answer(ROOT);
    assert!(answer.contains(&title), "{title:?} not in {answer}");
}

#[test]
#[ignore = "spends tokens on real Claude Code turns"]
fn a_draft_is_shown_mid_turn() {
    let live = Live::new("send-to-user");
    live.thread(ROOT, "Writer", AccessMode::FullAccess);
    live.say(
        ROOT,
        "Write a three-line haiku about milk and show it to me with the hoshi send_to_user tool. Then, in your reply, only ask whether I like it.",
    );
    live.rest();
    let shown: Vec<String> = live
        .items(ROOT)
        .into_iter()
        .filter_map(|item| match item.content {
            ItemContent::MessageToUser { text } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(
        shown[0]
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count()
            >= 3
    );
}

#[test]
#[ignore = "spends tokens on real Claude Code turns"]
fn a_thread_moves_to_a_worktree_and_goes_on_there() {
    let live = Live::new("move");
    live.thread(ROOT, "Mover", AccessMode::FullAccess);
    live.say(
        ROOT,
        "Move this thread to a new worktree with the hoshi move_to_worktree tool, with the prompt \"Create the file moved.txt containing ok in your working folder, then tell me that folder's absolute path.\". Then end your turn.",
    );
    live.rest();
    let thread = live.get(ROOT);
    let worktree = PathBuf::from(
        thread
            .worktree_path
            .clone()
            .unwrap_or_else(|| panic!("no worktree: {thread:?}")),
    );
    assert!(
        worktree.join("moved.txt").exists(),
        "moved.txt isn't in {}: {}",
        worktree.display(),
        live.answers(ROOT).join("\n")
    );
    assert!(!live.project.join("moved.txt").exists());
    assert!(thread.branch.is_some());
}

#[test]
#[ignore = "spends tokens on real Claude Code turns"]
fn another_thread_is_renamed_pinned_and_set_to_think_harder() {
    let live = Live::new("configure");
    live.thread(ROOT, "Organizer", AccessMode::FullAccess);
    live.thread(OTHER, "Old name", AccessMode::FullAccess);
    live.say(
        ROOT,
        &format!(
            "For the thread with id {OTHER}: with the hoshi thread_update tool rename it to \"Renamed by agent\" and pin it, and with the hoshi thread_configure tool set its effort to high. Then end your turn."
        ),
    );
    live.rest();
    let other = live.get(OTHER);
    assert_eq!(other.title, "Renamed by agent");
    assert!(other.pinned);
    assert_eq!(other.effort, Some(Effort::High));
}
