//! Threads an agent starts, finds, moves and writes to the user in.

use super::*;
use serde_json::json;

fn said(harness: &Harness, thread_id: &str, id: &str, content: ItemContent) {
    let item = ThreadItem {
        id: id.into(),
        thread_id: thread_id.into(),
        created_at: now(),
        content,
    };
    lock(&harness.engine.state)
        .commit(&[Event::ItemAdded { item }], &now())
        .unwrap();
}

fn titled(harness: &Harness, thread_id: &str, title: &str) {
    harness
        .engine
        .dispatch(Command::ThreadCreate {
            thread_id: thread_id.into(),
            project_id: Some("p".into()),
            title: title.into(),
            workspace: ThreadWorkspace::Local,
            provider: hoshi_core::default_provider(),
            model: None,
            effort: None,
            fast_mode: false,
            ultracode: false,
            access_mode: AccessMode::AcceptEdits,
            plan_mode: false,
        })
        .unwrap();
}

#[test]
fn an_agent_launches_threads_of_the_user_s_own_that_never_answer_back() {
    let repo = git::tests::temp_repository("engine-launch");
    let harness = Harness::new("launch", repo, Store::open_in_memory().unwrap(), Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness
        .engine
        .dispatch(Command::ThreadAccessSet {
            thread_id: "t".into(),
            access_mode: AccessMode::AcceptEdits,
            plan_mode: true,
        })
        .unwrap();
    harness.send("t", "m1", "split the work");
    let state = Arc::downgrade(&harness.engine.state);
    let launch =
        |arguments: serde_json::Value| thread_launch::launch_threads(&state, "t", &arguments);

    let refused =
        launch(json!({ "threads": [{ "prompt": "ship it", "plan": false }] })).unwrap_err();
    assert!(refused.contains("plan mode"), "{refused}");
    let launched = launch(json!({ "threads": [
        { "prompt": "write the docs", "title": "Docs" },
        { "prompt": "fix the parser", "worktree": true, "base": "main", "plan": true },
        { "prompt": "  " },
    ] }))
    .unwrap();

    let threads = launched["threads"].as_array().unwrap();
    assert!(threads[2]["error"].as_str().unwrap().contains("`prompt`"));
    let docs = harness.thread(threads[0]["threadId"].as_str().unwrap());
    let parser = harness.thread(threads[1]["threadId"].as_str().unwrap());
    for thread in [&docs, &parser] {
        assert_eq!(thread.project_id.as_deref(), Some("p"));
        assert_eq!(thread.parent_thread_id, None);
        assert_eq!(thread.access_mode, AccessMode::AcceptEdits);
        assert!(
            thread.plan_mode,
            "a launched thread never plans less than its caller"
        );
        assert!(
            !lock(&harness.engine.state)
                .delegations
                .contains_key(&thread.id)
        );
    }
    assert_eq!(docs.title, "Docs");
    assert_eq!(docs.worktree_path, None);
    let worktree = parser.worktree_path.clone().unwrap();
    assert!(Path::new(&worktree).is_dir());
    assert_eq!(threads[1]["branch"].as_str(), parser.branch.as_deref());
    assert_eq!(
        git::branch_config(
            &harness.root,
            parser.branch.as_deref().unwrap(),
            git::BASE_CONFIG
        )
        .as_deref(),
        Some("main")
    );
    wait_until(|| adapter.requests.lock().unwrap().len() == 3);
    let requests = adapter.requests.lock().unwrap().clone();
    let sent = |prompt: &str| {
        requests
            .iter()
            .find(|request| request.prompt == prompt)
            .unwrap()
    };
    assert_eq!(sent("write the docs").cwd, harness.root);
    assert_eq!(sent("fix the parser").cwd, worktree);

    assert!(launch(json!({ "threads": [] })).is_err());
    let refused = launch(json!({ "threads": [{ "prompt": "x", "base": "main" }] })).unwrap_err();
    assert!(refused.contains("`worktree`"), "{refused}");
}

#[test]
fn an_agent_moves_its_thread_to_a_new_worktree_and_goes_on_there() {
    let repo = git::tests::temp_repository("engine-move-to-worktree");
    let harness = Harness::new(
        "move-to-worktree",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    let state = Arc::downgrade(&harness.engine.state);
    let move_to =
        |arguments: serde_json::Value| worktree_handoff::move_to_worktree(&state, "t", &arguments);
    assert!(move_to(json!({})).unwrap_err().contains("turn runs"));
    harness.send("t", "m1", "start here, then move to a worktree");

    let taken = move_to(json!({ "branch": "main" })).unwrap_err();
    assert!(taken.contains("already exists"), "{taken}");
    let moved =
        move_to(json!({ "branch": "feat/moved", "prompt": "go on with the tests" })).unwrap();

    let thread = harness.thread("t");
    let worktree = thread.worktree_path.clone().unwrap();
    assert_eq!(moved["worktreePath"].as_str(), Some(worktree.as_str()));
    assert_eq!(thread.branch.as_deref(), Some("feat/moved"));
    assert!(!thread.worktree_adopted);
    assert!(Path::new(&worktree).join(".git").exists());
    assert_eq!(moved["setup"], "none");
    let again = move_to(json!({})).unwrap_err();
    assert!(again.contains("already works in worktree"), "{again}");

    finish(&adapter, 0, TurnOutcome::Completed);
    wait_until(|| adapter.requests.lock().unwrap().len() == 2);
    let next = adapter.requests.lock().unwrap()[1].clone();
    assert_eq!(next.cwd, worktree);
    assert_eq!(next.prompt, "go on with the tests");
    let items = harness.engine.transcript("t", None).unwrap().items;
    assert!(items.iter().any(|item| matches!(
        &item.content,
        ItemContent::UserMessage {
            text,
            resumed: Some(hoshi_core::Resumption::Worktree),
            ..
        } if text == "go on with the tests"
    )));
}

#[test]
fn a_moved_thread_goes_on_after_its_setup_and_before_what_the_user_queued() {
    let repo = git::tests::temp_repository("engine-move-setup");
    let harness = Harness::new(
        "move-setup",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    let marker = if cfg!(windows) {
        "Start-Sleep -Milliseconds 500; Set-Content -Path ready.txt -Value ok"
    } else {
        "sleep 0.5; echo ok > ready.txt"
    };
    harness
        .engine
        .dispatch(Command::ProjectWorktreeSetupSet {
            project_id: "p".into(),
            setup: Some(hoshi_core::WorktreeSetup {
                files: Vec::new(),
                command: marker.into(),
                wait: true,
            }),
        })
        .unwrap();
    harness.send("t", "m1", "move to a worktree");
    harness.send("t", "m2", "queued before the move");
    let state = Arc::downgrade(&harness.engine.state);
    let moved =
        worktree_handoff::move_to_worktree(&state, "t", &json!({ "prompt": "go on" })).unwrap();
    assert_eq!(moved["setup"], "started");
    harness.send("t", "m3", "sent during the setup");

    finish(&adapter, 0, TurnOutcome::Completed);
    wait_until(|| adapter.requests.lock().unwrap().len() == 2);
    let worktree = harness.thread("t").worktree_path.unwrap();
    assert!(Path::new(&worktree).join("ready.txt").is_file());
    assert_eq!(adapter.requests.lock().unwrap()[1].prompt, "go on");

    finish(&adapter, 1, TurnOutcome::Completed);
    wait_until(|| adapter.requests.lock().unwrap().len() == 3);
    assert_eq!(
        adapter.requests.lock().unwrap()[2].prompt,
        "queued before the move"
    );
    finish(&adapter, 2, TurnOutcome::Completed);
    wait_until(|| adapter.requests.lock().unwrap().len() == 4);
    assert_eq!(
        adapter.requests.lock().unwrap()[3].prompt,
        "sent during the setup"
    );
}

#[test]
fn a_stopped_turn_that_moved_its_thread_leaves_what_comes_next_to_the_user() {
    let repo = git::tests::temp_repository("engine-move-stopped");
    let harness = Harness::new(
        "move-stopped",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "move to a worktree");
    let state = Arc::downgrade(&harness.engine.state);
    worktree_handoff::move_to_worktree(&state, "t", &json!({ "prompt": "go on" })).unwrap();

    finish(&adapter, 0, TurnOutcome::Interrupted);
    harness.wait_for_turn_end();

    assert!(harness.thread("t").worktree_path.is_some());
    assert!(!lock(&harness.engine.state).continuations.contains_key("t"));
    thread::sleep(Duration::from_millis(200));
    assert_eq!(adapter.requests.lock().unwrap().len(), 1);
}

#[test]
fn an_agent_shows_the_user_a_message_mid_turn() {
    let harness = Harness::in_memory("send-to-user", Vec::new());
    let call = |arguments: serde_json::Value| {
        lock(&harness.engine.state).call_tool("t", "send_to_user", &arguments)
    };
    assert!(call(json!({ "message": "too early" })).is_err());
    harness.send("t", "m1", "draft the release notes");

    let shown = call(json!({ "message": "## Draft\n\n- one" })).unwrap();

    assert!(shown["next"].as_str().unwrap().contains("Don't repeat it"));
    let items = harness.engine.transcript("t", None).unwrap().items;
    assert!(items.iter().any(|item| item.content
        == ItemContent::MessageToUser {
            text: "## Draft\n\n- one".into()
        }));
    let read = lock(&harness.engine.state)
        .call_tool("o", "thread_read", &json!({ "threadId": "t" }))
        .unwrap();
    let messages = read["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["role"], "assistant");
    assert!(call(json!({ "message": " " })).is_err());
    let long = "x".repeat(send_to_user::MAX_CHARS + 1);
    assert!(call(json!({ "message": long })).is_err());
}

#[test]
fn a_thread_search_finds_names_first_then_messages_and_skips_tasks_and_archived_threads() {
    let harness = Harness::in_memory("thread-search", Vec::new());
    titled(&harness, "named", "Invoice export");
    titled(&harness, "talked", "Billing");
    titled(&harness, "task", "Totals");
    titled(&harness, "archived", "Old");
    titled(&harness, "quiet", "Unrelated");
    let invoice = |text: &str| ItemContent::AssistantMessage { text: text.into() };
    said(
        &harness,
        "talked",
        "a1",
        invoice("the invoice total is off by one"),
    );
    said(&harness, "task", "a2", invoice("invoice checked"));
    said(&harness, "archived", "a3", invoice("invoice archived"));
    {
        let mut state = lock(&harness.engine.state);
        let linked = hoshi_core::record_delegation(&state.model, "task", "t");
        state.commit(&linked, &now()).unwrap();
    }
    harness
        .engine
        .dispatch(Command::ThreadArchive {
            thread_id: "archived".into(),
            archived: true,
        })
        .unwrap();

    let found = lock(&harness.engine.state)
        .call_tool("t", "thread_list", &json!({ "query": "INVOICE" }))
        .unwrap();

    let threads = found["threads"].as_array().unwrap();
    let ids: Vec<_> = threads.iter().map(|thread| &thread["threadId"]).collect();
    assert_eq!(ids, ["named", "talked"]);
    assert_eq!(threads[0]["matched"], "title");
    assert_eq!(threads[1]["matched"], "assistant");
    assert_eq!(threads[1]["itemId"], "a1");
    assert_eq!(threads[1]["snippet"], "the invoice total is off by one");
    assert_eq!(found["more"], false);
    let by_project = lock(&harness.engine.state)
        .call_tool("t", "thread_list", &json!({ "query": "repo", "limit": 2 }))
        .unwrap();
    assert_eq!(by_project["threads"][0]["matched"], "project");
    assert_eq!(by_project["more"], true);
    said(&harness, "quiet", "a4", invoice("the invoice is late"));
    let by_message = lock(&harness.engine.state)
        .call_tool(
            "t",
            "thread_list",
            &json!({ "query": "the invoice", "limit": 1 }),
        )
        .unwrap();
    assert_eq!(by_message["threads"].as_array().unwrap().len(), 1);
    assert_eq!(by_message["more"], true);
}
