use super::*;

fn keeps_awake(harness: &Harness) -> bool {
    lock(&harness.engine.state).keep_awake.busy()
}

fn waiting_turn(name: &str) -> (Harness, Arc<FakeAdapter>) {
    let harness = Harness::in_memory(name, Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    (harness, adapter)
}

#[test]
fn the_computer_stays_awake_from_a_turn_s_start_to_its_end() {
    let (harness, adapter) = waiting_turn("awake-turn");
    assert!(!keeps_awake(&harness));

    harness.send("t", "m1", "long task");
    turn_started(&harness);
    assert!(keeps_awake(&harness));

    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    assert!(!keeps_awake(&harness));
}

#[test]
fn a_stopped_turn_lets_the_computer_sleep() {
    let (harness, _adapter) = waiting_turn("awake-stop");
    harness.send("t", "m1", "long task");
    turn_started(&harness);

    stop(&harness);
    assert!(!keeps_awake(&harness));
}

#[test]
fn a_queued_message_keeps_the_computer_awake_between_its_turns() {
    let (harness, adapter) = waiting_turn("awake-queue");
    harness.send("t", "m1", "long task");
    harness.send("t", "m2", "also this");
    assert_eq!(turn_started(&harness), "m1");
    let changes = lock(&harness.engine.state).keep_awake.changes();

    finish(&adapter, 0, TurnOutcome::Completed);
    assert_eq!(turn_started(&harness), "m2");
    assert!(keeps_awake(&harness));
    assert_eq!(lock(&harness.engine.state).keep_awake.changes(), changes);

    finish(&adapter, 1, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    assert!(!keeps_awake(&harness));
}

#[test]
fn a_turn_waiting_for_its_provider_s_update_keeps_the_computer_awake() {
    let harness = Harness::in_memory("awake-parked", completed_turn());
    assert!(lock(&harness.engine.state).begin_update(DEFAULT_PROVIDER));
    harness.send("t", "m1", "hello");
    assert!(lock(&harness.engine.state).turns.is_empty());
    assert!(keeps_awake(&harness));

    update_provider(
        &harness.engine.state,
        &harness.engine.maintenance,
        DEFAULT_PROVIDER,
    );
    harness.wait_for_turn_end();
    assert!(!keeps_awake(&harness));
}

#[test]
fn a_dev_server_left_running_lets_the_computer_sleep_until_its_agent_wakes() {
    let (harness, process) = leave_dev_server_running("awake-dev-server");
    assert!(!lock(&harness.engine.state).lingering.is_empty());
    assert!(!keeps_awake(&harness));

    process.report(ProviderOutput::BackgroundTasks {
        tasks: Vec::new(),
        waiting: false,
    });
    assert!(!keeps_awake(&harness));
    process.report(ProviderOutput::Woke);
    assert!(keeps_awake(&harness));

    *process.lingers.lock().unwrap() = false;
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Completed,
    });
    harness.wait_for_turn_end();
    assert!(!keeps_awake(&harness));
}

/// Thread `t`'s first turn starts a build, awaits it and completes.
fn await_a_build(name: &str) -> (Harness, Arc<KeptProcess>) {
    let harness = Harness::in_memory(name, Vec::new());
    let process = Arc::new(KeptProcess::default());
    harness
        .engine
        .set_adapter(Some(Arc::new(KeptAdapter(process.clone()))));
    harness.send("t", "m1", "build it");
    turn_started(&harness);
    let build = BackgroundTask {
        description: "Build the app".into(),
        ..dev_server()
    };
    process.report(ProviderOutput::BackgroundTasks {
        tasks: vec![build],
        waiting: true,
    });
    *process.lingers.lock().unwrap() = true;
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Completed,
    });
    harness.wait_for_turn_end();
    (harness, process)
}

#[test]
fn an_agent_awaiting_its_commands_keeps_the_computer_awake_until_they_end() {
    let (harness, process) = await_a_build("awake-awaited");
    assert!(lock(&harness.engine.state).turns.is_empty());
    assert!(keeps_awake(&harness));

    process.report(ProviderOutput::BackgroundTasks {
        tasks: Vec::new(),
        waiting: false,
    });
    assert!(!keeps_awake(&harness));
}

#[test]
fn an_awaited_command_whose_process_ends_lets_the_computer_sleep() {
    let (harness, process) = await_a_build("awake-awaited-ended");
    assert!(keeps_awake(&harness));

    process.report(ProviderOutput::ProcessEnded);
    assert!(lock(&harness.engine.state).lingering.is_empty());
    assert!(!keeps_awake(&harness));
}

#[test]
fn archiving_a_thread_awaiting_its_commands_lets_the_computer_sleep() {
    let (harness, _process) = await_a_build("awake-awaited-archived");
    harness
        .engine
        .dispatch(Command::ThreadArchive {
            thread_id: "t".into(),
            archived: true,
        })
        .unwrap();
    assert!(!keeps_awake(&harness));
}

#[test]
fn a_task_holding_back_its_answer_keeps_the_computer_awake() {
    let (harness, _adapter, child) = task_awaits_a_command("awake-held-answer");
    let state = &harness.engine.state;
    assert!(lock(state).turns.is_empty());
    assert!(keeps_awake(&harness));

    let server = BackgroundTask {
        task_id: "s1".into(),
        tool_call_id: None,
        description: "Start the dev server".into(),
        started_at: 0,
    };
    lock(state).receive_from(
        &child,
        99,
        ProviderOutput::BackgroundTasks {
            tasks: vec![server],
            waiting: false,
        },
    );
    assert!(keeps_awake(&harness));
}
