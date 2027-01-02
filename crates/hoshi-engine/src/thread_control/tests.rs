use crate::{Engine, Notify, lock};
use hoshi_core::{
    AccessMode, Command, Effort, Event, ItemContent, ModelInfo, ProviderModels, ProviderOutput,
    Question, QuestionOption, RequestResponse, RequestStatus, ThreadItem, ThreadWorkspace,
    TurnFailure, TurnOutcome,
};
use hoshi_providers::{OutputSink, ProviderAdapter, RunningTurn, TurnAttachment, TurnRequest};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What the turns of the fake provider were told.
#[derive(Default)]
struct Turns {
    prompts: Mutex<Vec<String>>,
    steered: Mutex<Vec<String>>,
    /// Steers are refused, as by a turn that is ending.
    refuses: AtomicBool,
    responses: Mutex<Vec<(String, RequestResponse)>>,
    stops: Mutex<Vec<Sender<TurnOutcome>>>,
}

struct Turn {
    stop: Sender<TurnOutcome>,
    turns: Arc<Turns>,
}

impl RunningTurn for Turn {
    fn interrupt(&self) {
        let _ = self.stop.send(TurnOutcome::Interrupted);
    }

    fn respond(&self, request_id: &str, response: &RequestResponse) {
        self.turns
            .responses
            .lock()
            .unwrap()
            .push((request_id.to_owned(), response.clone()));
    }

    fn steer(&self, message_id: &str, _: &str, _: &[TurnAttachment], _: bool) -> bool {
        if self.turns.refuses.load(Ordering::Acquire) {
            return false;
        }
        self.turns
            .steered
            .lock()
            .unwrap()
            .push(message_id.to_owned());
        true
    }
}

/// Each turn runs until it is interrupted or [`finish`] ends it.
struct Adapter(Arc<Turns>);

fn model(slug: &str, efforts: Vec<Effort>) -> ModelInfo {
    ModelInfo {
        slug: slug.into(),
        name: slug.into(),
        short_name: slug.into(),
        legacy: false,
        secondary: false,
        is_new: false,
        update_required: false,
        default_effort: efforts.first().copied(),
        efforts,
        fast_mode: false,
        ultracode: false,
    }
}

impl ProviderAdapter for Adapter {
    fn provider(&self) -> &'static str {
        hoshi_core::DEFAULT_PROVIDER
    }

    fn models(&self) -> ProviderModels {
        ProviderModels {
            provider: hoshi_core::default_provider(),
            default_model: Some("sonnet".into()),
            models: vec![
                model("sonnet", vec![Effort::Low, Effort::High]),
                model("haiku", Vec::new()),
            ],
            compacts_idle_threads: false,
        }
    }

    fn start_turn(
        &self,
        request: TurnRequest,
        mut sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        self.0.prompts.lock().unwrap().push(request.prompt);
        let (stop, stopped) = mpsc::channel();
        self.0.stops.lock().unwrap().push(stop.clone());
        std::thread::spawn(move || {
            let outcome = stopped.recv().unwrap_or(TurnOutcome::Interrupted);
            sink(ProviderOutput::TurnCompleted { outcome });
        });
        Ok(Box::new(Turn {
            stop,
            turns: self.0.clone(),
        }))
    }
}

/// An engine with the fake provider, the caller thread `t` and thread `o`, both on haiku and
/// accepting edits.
fn engine(name: &str) -> (Engine, Arc<Turns>) {
    let dir = std::env::temp_dir().join(format!(
        "hoshi-thread-control-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let root = dir.join("project");
    std::fs::create_dir_all(&root).unwrap();
    let notify: Notify = Arc::new(|_| {});
    let engine = Engine::from_store(
        hoshi_store::Store::open_in_memory().unwrap(),
        &dir.join("data"),
        notify,
    )
    .unwrap();
    let turns = Arc::new(Turns::default());
    engine.set_adapter(Some(Arc::new(Adapter(turns.clone()))));
    engine
        .dispatch(Command::ProjectCreate {
            project_id: "p".into(),
            title: "Shop".into(),
            workspace_root: dunce::canonicalize(&root)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        })
        .unwrap();
    for thread_id in ["t", "o"] {
        create(&engine, thread_id, AccessMode::AcceptEdits);
    }
    (engine, turns)
}

fn create(engine: &Engine, thread_id: &str, access_mode: AccessMode) {
    engine
        .dispatch(Command::ThreadCreate {
            thread_id: thread_id.into(),
            project_id: Some("p".into()),
            title: String::new(),
            workspace: ThreadWorkspace::Local,
            provider: hoshi_core::default_provider(),
            model: Some("haiku".into()),
            effort: None,
            fast_mode: false,
            ultracode: false,
            access_mode,
            plan_mode: false,
        })
        .unwrap();
}

fn call(engine: &Engine, tool: &str, arguments: Value) -> Result<Value, String> {
    lock(&engine.state).call_tool("t", tool, &arguments)
}

fn send(engine: &Engine, text: &str, mode: &str) -> Value {
    let arguments = json!({ "threadId": "o", "message": text, "mode": mode });
    call(engine, "thread_send", arguments).unwrap()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "never {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn running(engine: &Engine, thread_id: &str) -> bool {
    lock(&engine.state)
        .model
        .thread(thread_id)
        .is_some_and(|thread| thread.active_turn_id.is_some())
}

/// Ends the latest turn the fake provider started.
fn finish(turns: &Turns) {
    let stop = turns.stops.lock().unwrap().last().cloned().unwrap();
    let _ = stop.send(TurnOutcome::Completed);
}

fn prompts(turns: &Turns) -> Vec<String> {
    turns.prompts.lock().unwrap().clone()
}

fn queued(engine: &Engine) -> Vec<String> {
    call(
        engine,
        "thread_queue",
        json!({ "threadId": "o", "action": "list" }),
    )
    .unwrap()["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["text"].as_str().unwrap().to_owned())
        .collect()
}

fn add(engine: &Engine, thread_id: &str, id: &str, content: ItemContent) {
    let item = ThreadItem {
        id: id.into(),
        thread_id: thread_id.into(),
        created_at: "2026-11-15T10:00:00Z".into(),
        content,
    };
    lock(&engine.state)
        .commit(&[Event::ItemAdded { item }], "2026-11-15T10:00:00Z")
        .unwrap();
}

#[test]
fn a_send_starts_steers_queues_or_restarts_as_its_mode_says() {
    let (engine, turns) = engine("send-modes");
    let refused = |mode: &str| {
        let arguments = json!({ "threadId": "o", "message": "hi", "mode": mode });
        call(&engine, "thread_send", arguments).unwrap_err()
    };
    assert!(refused("steer").contains("runs no turn to steer"));
    assert!(refused("now").contains("`mode` is one of"));

    assert_eq!(send(&engine, "one", "auto")["delivery"], "started");
    wait_until("started", || running(&engine, "o"));
    let steered = send(&engine, "two", "auto");
    assert_eq!(steered["delivery"], "steered");
    assert_eq!(
        *turns.steered.lock().unwrap(),
        [steered["messageId"].as_str().unwrap()]
    );
    assert_eq!(send(&engine, "three", "queue")["delivery"], "queued");
    assert_eq!(send(&engine, "also", "steer")["delivery"], "steered");
    assert_eq!(turns.steered.lock().unwrap().len(), 2);
    assert_eq!(queued(&engine), ["three"]);

    assert_eq!(send(&engine, "four", "restart")["delivery"], "restarted");
    wait_until("restarted", || prompts(&turns).len() == 2);
    assert_eq!(prompts(&turns), ["one", "four"]);
    assert_eq!(queued(&engine), ["three"]);
    finish(&turns);
    wait_until("the queue went on", || prompts(&turns).len() == 3);
    assert_eq!(prompts(&turns)[2], "three");

    turns.refuses.store(true, Ordering::Release);
    assert_eq!(send(&engine, "five", "auto")["delivery"], "queued");
    assert_eq!(queued(&engine), ["five"]);

    let authors: Vec<_> = lock(&engine.state)
        .store
        .thread_items("o")
        .unwrap()
        .into_iter()
        .filter_map(|item| match item.content {
            ItemContent::UserMessage { text, author, .. } => Some((text, author)),
            _ => None,
        })
        .collect();
    assert!(authors.len() >= 5, "{authors:?}");
    assert!(
        authors
            .iter()
            .all(|(_, author)| *author == hoshi_core::MessageAuthor::Agent),
        "{authors:?}"
    );
}

#[test]
fn queued_messages_are_listed_read_edited_moved_cancelled_and_steered() {
    let (engine, turns) = engine("queue");
    send(&engine, "start", "auto");
    wait_until("started", || running(&engine, "o"));
    let ids: Vec<String> = ["a", "b", "c"]
        .into_iter()
        .map(|text| {
            send(&engine, text, "queue")["messageId"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    let queue = |arguments: Value| {
        let mut arguments = arguments;
        arguments["threadId"] = json!("o");
        call(&engine, "thread_queue", arguments)
    };
    assert_eq!(queued(&engine), ["a", "b", "c"]);
    let read = queue(json!({ "action": "read", "messageId": ids[0] })).unwrap();
    assert_eq!(read["text"], "a");

    queue(json!({ "action": "edit", "messageId": ids[1], "text": "b, better" })).unwrap();
    assert_eq!(queued(&engine), ["a", "b, better", "c"]);
    let kept = lock(&engine.state)
        .store
        .thread_item("o", &ids[1])
        .unwrap()
        .unwrap();
    assert!(matches!(kept.content, ItemContent::UserMessage { text, .. } if text == "b, better"));

    let moved = queue(json!({ "action": "move", "messageId": ids[2], "beforeMessageId": ids[0] }));
    assert_eq!(
        moved.unwrap()["messageIds"],
        json!([ids[2], ids[0], ids[1]])
    );
    queue(json!({ "action": "move", "messageId": ids[0] })).unwrap();
    assert_eq!(queued(&engine), ["c", "b, better", "a"]);

    queue(json!({ "action": "cancel", "messageId": ids[1] })).unwrap();
    assert_eq!(queued(&engine), ["c", "a"]);
    let dropped = lock(&engine.state)
        .store
        .thread_item("o", &ids[1])
        .unwrap()
        .unwrap();
    assert!(matches!(
        dropped.content,
        ItemContent::UserMessage { dropped: true, .. }
    ));

    let steered = queue(json!({ "action": "steer", "messageId": ids[2] })).unwrap();
    assert_eq!(steered["delivery"], "steered");
    assert_eq!(*turns.steered.lock().unwrap(), [ids[2].clone()]);
    assert_eq!(queued(&engine), ["a"]);

    let refused = |arguments: Value| queue(arguments).unwrap_err();
    assert!(
        refused(json!({ "action": "read", "messageId": ids[1] })).contains("no queued message")
    );
    assert!(refused(json!({ "action": "edit", "messageId": ids[0] })).contains("`text`"));
    assert!(refused(json!({ "action": "sort" })).contains("`action` is one of"));
    let before_itself = json!({ "action": "move", "messageId": ids[0], "beforeMessageId": ids[0] });
    assert!(refused(before_itself).contains("no other queued message"));
    turns.refuses.store(true, Ordering::Release);
    assert!(refused(json!({ "action": "steer", "messageId": ids[0] })).contains("ending"));
    assert_eq!(queued(&engine), ["a"]);

    let own = call(&engine, "thread_queue", json!({ "action": "list" })).unwrap();
    assert_eq!(own, json!({ "threadId": "t", "messages": [] }));
}

#[test]
fn a_long_queued_message_is_read_a_page_at_a_time() {
    let (engine, _turns) = engine("queue-pages");
    send(&engine, "start", "auto");
    wait_until("started", || running(&engine, "o"));
    let long = format!("{}tail", "x".repeat(16_000));
    let id = send(&engine, &long, "queue")["messageId"].clone();
    let read = |offset: Value| {
        let arguments =
            json!({ "threadId": "o", "action": "read", "messageId": id, "textOffset": offset });
        call(&engine, "thread_queue", arguments).unwrap()
    };

    let first = read(json!(null));
    let rest = read(first["nextTextOffset"].clone());

    assert_eq!(first["text"].as_str().unwrap().len(), 16_000);
    assert_eq!(rest["text"], "tail");
    assert_eq!(rest["nextTextOffset"], json!(null));
}

#[test]
fn pending_questions_are_listed_read_and_answered_but_never_approvals() {
    let (engine, turns) = engine("questions");
    send(&engine, "start", "auto");
    wait_until("started", || running(&engine, "o"));
    let option = |label: &str| QuestionOption {
        label: label.into(),
        description: format!("{label} it is"),
        preview: None,
    };
    let question = |text: &str| Question {
        header: "Pick".into(),
        question: text.into(),
        options: vec![option("Red"), option("Blue")],
        multi_select: false,
    };
    {
        let mut state = lock(&engine.state);
        let turn_id = state.turns["o"].id.clone();
        state.receive(
            "o",
            &turn_id,
            ProviderOutput::RequestOpened {
                request_id: "q1".into(),
                content: ItemContent::Questions {
                    questions: vec![question("Which color?"), question("Which shade?")],
                    status: RequestStatus::Pending,
                    answers: None,
                    answer_attachments: Vec::new(),
                },
            },
        );
    }
    add(
        &engine,
        "o",
        "a1",
        ItemContent::Approval {
            tool_call_id: None,
            tool_name: "Bash".into(),
            input: "{}".into(),
            reason: None,
            can_accept_for_session: false,
            status: RequestStatus::Pending,
            decision: None,
            feedback: None,
        },
    );
    let questions = |arguments: Value| {
        let mut arguments = arguments;
        arguments["threadId"] = json!("o");
        call(&engine, "thread_questions", arguments)
    };

    let listed = questions(json!({ "action": "list" })).unwrap();
    assert_eq!(
        listed["requests"],
        json!([{ "requestId": "q1", "questions": ["Which color?", "Which shade?"] }])
    );
    let read = questions(json!({ "action": "read", "requestId": "q1" })).unwrap();
    assert_eq!(read["questions"][0]["options"][1]["label"], "Blue");

    let refused = |arguments: Value| questions(arguments).unwrap_err();
    assert!(
        refused(json!({ "action": "read", "requestId": "a1" })).contains("no pending question")
    );
    let approve = json!({ "action": "answer", "requestId": "a1", "answers": ["yes"] });
    assert!(refused(approve).contains("no pending question"));
    let one = json!({ "action": "answer", "requestId": "q1", "answers": ["Red"] });
    assert!(refused(one).contains("2 strings"));

    let answer = json!({ "action": "answer", "requestId": "q1", "answers": ["Red", "Dark"] });
    assert_eq!(questions(answer).unwrap()["answered"], true);
    assert_eq!(
        *turns.responses.lock().unwrap(),
        [(
            "q1".to_owned(),
            RequestResponse::Answers {
                answers: vec!["Red".into(), "Dark".into()]
            }
        )]
    );
    assert_eq!(
        questions(json!({ "action": "list" })).unwrap()["requests"],
        json!([])
    );
    assert!(lock(&engine.state).model.pending_request("a1").is_some());
}

#[test]
fn a_thread_s_model_is_read_and_set_but_never_its_permissions() {
    let (engine, _) = engine("configure");
    let configure = |arguments: Value| {
        let mut arguments = arguments;
        arguments["threadId"] = json!("o");
        call(&engine, "thread_configure", arguments)
    };
    let read = configure(json!({})).unwrap();
    assert_eq!(read["provider"], hoshi_core::DEFAULT_PROVIDER);
    assert_eq!(read["model"], "haiku");
    assert_eq!(read["accessMode"], "acceptEdits");
    assert_eq!(read.get("next"), None);

    let set = configure(json!({ "model": "Sonnet", "effort": "high", "accessMode": "fullAccess" }));
    let set = set.unwrap();
    assert_eq!(
        (&set["model"], &set["effort"]),
        (&json!("sonnet"), &json!("high"))
    );
    let thread = lock(&engine.state).model.thread("o").cloned().unwrap();
    assert_eq!(thread.model.as_deref(), Some("sonnet"));
    assert_eq!(thread.effort, Some(Effort::High));
    assert_eq!(thread.access_mode, AccessMode::AcceptEdits);
    assert_eq!(
        configure(json!({ "effort": "low" })).unwrap()["model"],
        "sonnet"
    );

    let refused = |arguments: Value| configure(arguments).unwrap_err();
    assert!(refused(json!({ "effort": "max" })).contains("takes effort"));
    assert!(refused(json!({ "provider": "codex" })).contains("not an enabled provider"));
}

#[test]
fn a_thread_moved_to_another_provider_while_its_models_were_read_stays_there() {
    let (engine, turns) = engine("configure-moved");
    send(&engine, "hi", "auto");
    wait_until("ran", || turns.stops.lock().unwrap().len() == 1);
    let arguments = json!({ "threadId": "o", "effort": "high" });
    let asked = lock(&engine.state)
        .configure_target("t", &arguments)
        .unwrap();
    let read = asked.map(super::AskedSetting::read);
    let mut state = lock(&engine.state);
    let moved = hoshi_core::ModelChoice {
        provider: "other".into(),
        model: None,
        effort: None,
        fast_mode: false,
        ultracode: false,
    };
    state.choose("o", moved.clone()).unwrap();
    assert!(state.model.thread("o").unwrap().pending_model.is_some());

    let refused = state.configure("t", &arguments, read).unwrap_err();

    assert!(refused.contains("changed meanwhile"), "{refused}");
    assert_eq!(state.shown_choice("o"), Some(moved));
}

#[test]
fn threads_are_renamed_pinned_archived_marked_unread_and_interrupted() {
    let (engine, turns) = engine("update");
    let update = |action: &str, extra: Value| {
        let mut arguments = extra;
        arguments["threadId"] = json!("o");
        arguments["action"] = json!(action);
        call(&engine, "thread_update", arguments)
    };
    let renamed = update("rename", json!({ "title": "  Checkout fixes " })).unwrap();
    assert_eq!(renamed["title"], "Checkout fixes");
    assert!(update("rename", json!({})).unwrap_err().contains("`title`"));
    assert_eq!(update("pin", json!({})).unwrap()["pinned"], true);
    assert_eq!(update("unpin", json!({})).unwrap()["pinned"], false);
    assert_eq!(update("archive", json!({})).unwrap()["archived"], true);
    assert_eq!(update("unarchive", json!({})).unwrap()["archived"], false);
    assert!(
        update("mark_unread", json!({}))
            .unwrap_err()
            .contains("no finished turn")
    );
    assert!(
        update("settle", json!({}))
            .unwrap_err()
            .contains("`action` is one of")
    );

    send(&engine, "start", "auto");
    wait_until("started", || running(&engine, "o"));
    assert_eq!(update("interrupt", json!({})).unwrap()["interrupted"], true);
    wait_until("interrupted", || !running(&engine, "o"));
    assert_eq!(
        update("interrupt", json!({})).unwrap()["interrupted"],
        false
    );
    assert_eq!(prompts(&turns), ["start"]);

    engine
        .dispatch(Command::ThreadVisit {
            thread_id: "o".into(),
        })
        .unwrap();
    assert!(
        !lock(&engine.state)
            .model
            .thread("o")
            .unwrap()
            .has_unseen_turn()
    );
    assert_eq!(update("mark_unread", json!({})).unwrap()["unread"], true);

    let own = json!({ "action": "interrupt" });
    assert!(
        call(&engine, "thread_update", own)
            .unwrap_err()
            .contains("your own thread")
    );
    let delegated = Event::ThreadDelegated {
        thread_id: "o".into(),
        parent_thread_id: "t".into(),
        shares_worktree: true,
    };
    lock(&engine.state)
        .commit(&[delegated], "2026-11-15T10:00:00Z")
        .unwrap();
    assert!(
        update("interrupt", json!({}))
            .unwrap_err()
            .contains("task_cancel")
    );
}

#[test]
fn a_thread_with_broader_permissions_is_read_but_not_changed() {
    let (engine, _) = engine("reach");
    create(&engine, "w", AccessMode::FullAccess);
    let to_w = |tool: &str, arguments: Value| {
        let mut arguments = arguments;
        arguments["threadId"] = json!("w");
        call(&engine, tool, arguments)
    };
    let broader = |result: Result<Value, String>| result.unwrap_err().contains("Ask the user");
    assert!(broader(to_w("thread_send", json!({ "message": "hi" }))));
    assert!(broader(to_w("thread_update", json!({ "action": "pin" }))));
    assert!(broader(to_w(
        "thread_configure",
        json!({ "model": "sonnet" })
    )));
    assert!(to_w("thread_configure", json!({})).is_ok());
    assert!(to_w("thread_queue", json!({ "action": "list" })).is_ok());
    assert!(to_w("thread_questions", json!({ "action": "list" })).is_ok());

    engine
        .dispatch(Command::ThreadAccessSet {
            thread_id: "t".into(),
            access_mode: AccessMode::FullAccess,
            plan_mode: true,
        })
        .unwrap();
    assert!(broader(to_w("thread_update", json!({ "action": "pin" }))));
    let own = call(&engine, "thread_update", json!({ "action": "pin" })).unwrap();
    assert_eq!(own["pinned"], true);
}
