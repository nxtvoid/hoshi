use super::*;

/// Never reads its plan's limits; counts each try.
#[derive(Default)]
struct UnreadLimits {
    asks: AtomicUsize,
}

impl ProviderAdapter for UnreadLimits {
    fn provider(&self) -> &'static str {
        DEFAULT_PROVIDER
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        hoshi_core::ProviderModels::default()
    }

    fn usage_limits(&self) -> Option<UsageLimits> {
        self.asks.fetch_add(1, Ordering::SeqCst);
        None
    }

    fn start_turn(
        &self,
        _request: TurnRequest,
        _sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        Err(TurnFailure::ProviderDisabled)
    }
}

#[test]
fn limits_that_failed_to_read_are_tried_again_only_once_stale_or_asked_for() {
    let dir = scratch_dir("usage-unread");
    let engine =
        Engine::from_store(Store::open_in_memory().unwrap(), &dir, Arc::new(|_| {})).unwrap();
    let adapter = Arc::new(UnreadLimits::default());
    engine.set_adapter(Some(adapter.clone()));
    let asks = || adapter.asks.load(Ordering::SeqCst);

    assert_eq!(engine.usage_limits(false), None);
    assert_eq!(engine.usage_limits(false), None);
    assert_eq!(asks(), 1);

    assert_eq!(engine.usage_limits(true), None);
    assert_eq!(asks(), 2);

    engine.set_adapter(Some(adapter.clone()));
    assert_eq!(engine.usage_limits(false), None);
    assert_eq!(asks(), 3, "a new setup reads them again");
}

/// Fails to read its plan's limits once `gate` lets it.
struct GatedLimits {
    gate: Mutex<Receiver<()>>,
    asked: AtomicUsize,
}

impl ProviderAdapter for GatedLimits {
    fn provider(&self) -> &'static str {
        DEFAULT_PROVIDER
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        hoshi_core::ProviderModels::default()
    }

    fn usage_limits(&self) -> Option<UsageLimits> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let _ = self
            .gate
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10));
        None
    }

    fn start_turn(
        &self,
        _request: TurnRequest,
        _sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        Err(TurnFailure::ProviderDisabled)
    }
}

#[test]
fn a_replaced_adapters_failed_read_holds_back_no_read_of_its_replacement() {
    let dir = scratch_dir("usage-replaced");
    let engine =
        Engine::from_store(Store::open_in_memory().unwrap(), &dir, Arc::new(|_| {})).unwrap();
    let (release, gate) = mpsc::channel();
    let replaced = Arc::new(GatedLimits {
        gate: Mutex::new(gate),
        asked: AtomicUsize::new(0),
    });
    engine.set_adapter(Some(replaced.clone()));
    let replacement = Arc::new(UnreadLimits::default());

    thread::scope(|scope| {
        let reading = scope.spawn(|| engine.usage_limits(false));
        wait_until(|| replaced.asked.load(Ordering::SeqCst) == 1);
        engine.set_adapter(Some(replacement.clone()));
        release.send(()).unwrap();
        assert_eq!(reading.join().unwrap(), None);
    });

    assert_eq!(engine.usage_limits(false), None);
    assert_eq!(replacement.asks.load(Ordering::SeqCst), 1);
}

#[test]
fn another_providers_turn_holds_no_update_back() {
    let harness = Harness::in_memory("update-beside-a-turn", Vec::new());
    let dir = scratch_dir("update-beside-a-turn-copy");
    let copy = Arc::new(CopyAdapter::new(&dir, OTHER_PROVIDER));
    harness
        .engine
        .set_adapters(vec![harness.adapter.clone(), copy.clone()]);
    harness.send("t", "m1", "hi");
    wait_until(|| !lock(&harness.engine.state).turns.is_empty());
    let (state, maintenance) = (&harness.engine.state, &harness.engine.maintenance);

    keep_provider(state, maintenance, OTHER_PROVIDER, Upkeep::Reinstall);
    assert!(dir.join("reinstalled").is_file());

    let own = run_provider_update(state, maintenance, DEFAULT_PROVIDER, Upkeep::Update).unwrap();
    assert_eq!(
        own.update,
        ProviderUpdate::Failed {
            reason: ProviderUpdateFailure::TurnsRunning,
            output: None,
        }
    );
}

/// Says the account is signed out once `gate` lets its first check go, and ready to every
/// later one.
struct GatedAccount {
    gate: Mutex<Option<Receiver<()>>>,
    checks: AtomicUsize,
    answered: AtomicUsize,
}

impl ProviderAdapter for GatedAccount {
    fn provider(&self) -> &'static str {
        DEFAULT_PROVIDER
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        hoshi_core::ProviderModels::default()
    }

    fn account_status(&self) -> ProviderAccountStatus {
        let first = self.checks.fetch_add(1, Ordering::SeqCst) == 0;
        let gate = if first {
            self.gate.lock().unwrap().take()
        } else {
            None
        };
        let status = match gate {
            Some(gate) => {
                let _ = gate.recv_timeout(Duration::from_secs(10));
                ProviderAccountStatus::SignedOut
            }
            None => ProviderAccountStatus::Ready,
        };
        self.answered.fetch_add(1, Ordering::SeqCst);
        status
    }

    fn start_turn(
        &self,
        _request: TurnRequest,
        _sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        Err(TurnFailure::ProviderDisabled)
    }
}

#[test]
fn only_the_latest_account_check_counts_and_none_runs_during_an_update() {
    let dir = scratch_dir("account-checks");
    let engine =
        Engine::from_store(Store::open_in_memory().unwrap(), &dir, Arc::new(|_| {})).unwrap();
    let (release, gate) = mpsc::channel();
    let adapter = Arc::new(GatedAccount {
        gate: Mutex::new(Some(gate)),
        checks: AtomicUsize::new(0),
        answered: AtomicUsize::new(0),
    });
    engine.set_adapter(Some(adapter.clone()));
    let account = || {
        engine
            .providers_status()
            .accounts
            .get(DEFAULT_PROVIDER)
            .copied()
    };

    engine.check_provider_account(DEFAULT_PROVIDER);
    wait_until(|| adapter.checks.load(Ordering::SeqCst) == 1);
    engine.check_provider_account(DEFAULT_PROVIDER);
    wait_until(|| account() == Some(ProviderAccountStatus::Ready));
    release.send(()).unwrap();
    wait_until(|| adapter.answered.load(Ordering::SeqCst) == 2);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(account(), Some(ProviderAccountStatus::Ready));

    assert!(lock(&engine.state).begin_update(DEFAULT_PROVIDER));
    engine.check_provider_account(DEFAULT_PROVIDER);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(adapter.checks.load(Ordering::SeqCst), 2);

    keep_provider(
        &engine.state,
        &engine.maintenance,
        DEFAULT_PROVIDER,
        Upkeep::Update,
    );
    wait_until(|| adapter.answered.load(Ordering::SeqCst) == 3);
}

/// Signed in to every account check; a check or a sign-out waits for its gate when one is set.
#[derive(Default)]
struct HeldAccount {
    check_gate: Mutex<Option<Receiver<()>>>,
    sign_out_gate: Mutex<Option<Receiver<()>>>,
    checks: AtomicUsize,
    answered: AtomicUsize,
    sign_outs: AtomicUsize,
}

impl ProviderAdapter for HeldAccount {
    fn provider(&self) -> &'static str {
        DEFAULT_PROVIDER
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        hoshi_core::ProviderModels::default()
    }

    fn account_status(&self) -> ProviderAccountStatus {
        self.checks.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = self.check_gate.lock().unwrap().take() {
            let _ = gate.recv_timeout(Duration::from_secs(10));
        }
        self.answered.fetch_add(1, Ordering::SeqCst);
        ProviderAccountStatus::Ready
    }

    fn sign_out(&self) -> Result<(), hoshi_core::ProviderSignInFailure> {
        self.sign_outs.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = self.sign_out_gate.lock().unwrap().take() {
            let _ = gate.recv_timeout(Duration::from_secs(10));
        }
        Ok(())
    }

    fn start_turn(
        &self,
        _request: TurnRequest,
        _sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        Err(TurnFailure::ProviderDisabled)
    }
}

fn account_of(engine: &Engine) -> Option<ProviderAccountStatus> {
    engine
        .providers_status()
        .accounts
        .get(DEFAULT_PROVIDER)
        .copied()
}

#[test]
fn an_account_check_from_before_a_sign_out_doesnt_sign_back_in() {
    let dir = scratch_dir("account-check-sign-out");
    let engine =
        Engine::from_store(Store::open_in_memory().unwrap(), &dir, Arc::new(|_| {})).unwrap();
    let (release, gate) = mpsc::channel();
    let adapter = Arc::new(HeldAccount {
        check_gate: Mutex::new(Some(gate)),
        ..HeldAccount::default()
    });
    engine.set_adapter(Some(adapter.clone()));

    engine.check_provider_account(DEFAULT_PROVIDER);
    wait_until(|| adapter.checks.load(Ordering::SeqCst) == 1);
    engine.sign_out(DEFAULT_PROVIDER).unwrap();
    release.send(()).unwrap();
    wait_until(|| adapter.answered.load(Ordering::SeqCst) == 1);
    thread::sleep(Duration::from_millis(200));

    assert_eq!(account_of(&engine), Some(ProviderAccountStatus::SignedOut));
}

#[test]
fn a_replaced_adapters_sign_out_checks_its_replacement_instead() {
    let dir = scratch_dir("sign-out-replaced");
    let engine =
        Engine::from_store(Store::open_in_memory().unwrap(), &dir, Arc::new(|_| {})).unwrap();
    let (release, gate) = mpsc::channel();
    let replaced = Arc::new(HeldAccount {
        sign_out_gate: Mutex::new(Some(gate)),
        ..HeldAccount::default()
    });
    engine.set_adapter(Some(replaced.clone()));
    let replacement = Arc::new(HeldAccount::default());

    thread::scope(|scope| {
        let signing_out = scope.spawn(|| engine.sign_out(DEFAULT_PROVIDER));
        wait_until(|| replaced.sign_outs.load(Ordering::SeqCst) == 1);
        engine.set_adapter(Some(replacement.clone()));
        release.send(()).unwrap();
        signing_out.join().unwrap().unwrap();
    });

    wait_until(|| account_of(&engine) == Some(ProviderAccountStatus::Ready));
    assert_eq!(replacement.answered.load(Ordering::SeqCst), 1);
}

/// Reports 1.0.0 against a 1.1.0 release; its update takes a couple of seconds.
struct SlowUpdate;

impl ProviderAdapter for SlowUpdate {
    fn provider(&self) -> &'static str {
        DEFAULT_PROVIDER
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        hoshi_core::ProviderModels::default()
    }

    fn installation(&self) -> Option<Installation> {
        let (program, args) = if cfg!(windows) {
            (
                "ping",
                vec!["-n".to_owned(), "3".to_owned(), "127.0.0.1".to_owned()],
            )
        } else {
            ("sleep", vec!["2".to_owned()])
        };
        Some(Installation {
            installed: Some("1.0.0".into()),
            latest: Some("1.1.0".into()),
            updater: Some(Updater::Command {
                env: Vec::new(),
                program: program.into(),
                args,
            }),
            copy: None,
        })
    }

    fn start_turn(
        &self,
        _request: TurnRequest,
        _sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        Err(TurnFailure::ProviderDisabled)
    }
}

#[test]
fn a_cancel_reaches_only_the_running_updates_options() {
    let dir = scratch_dir("update-cancel");
    let engine =
        Engine::from_store(Store::open_in_memory().unwrap(), &dir, Arc::new(|_| {})).unwrap();
    engine.set_adapter(Some(Arc::new(SlowUpdate)));
    engine.cancel_provider_update_of(DEFAULT_PROVIDER);

    engine.update_provider();
    let mut running = None;
    wait_until(|| {
        running = lock(&engine.state)
            .update_options
            .get(DEFAULT_PROVIDER)
            .cloned();
        running.is_some()
    });
    let options = running.unwrap();
    assert!(
        !options.cancel.load(Ordering::SeqCst),
        "a cancel before it started doesn't carry over"
    );
    engine.cancel_provider_update_of(DEFAULT_PROVIDER);
    assert!(options.cancel.load(Ordering::SeqCst));

    wait_until_updated(&engine);
    assert!(lock(&engine.state).update_options.is_empty());
}

/// Hoshi's copy of version 1.0.0 until it is removed. Its first account check, answering as
/// the CLI stood when it started, and its removal each wait for their gate when one is set.
#[derive(Default)]
struct Removable {
    check_gate: Mutex<Option<Receiver<()>>>,
    removal_gate: Mutex<Option<Receiver<()>>>,
    removed: AtomicBool,
    removals: AtomicUsize,
    checks: AtomicUsize,
    answered: AtomicUsize,
}

impl ProviderAdapter for Removable {
    fn provider(&self) -> &'static str {
        DEFAULT_PROVIDER
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        hoshi_core::ProviderModels::default()
    }

    fn installation(&self) -> Option<Installation> {
        let removed = self.removed.load(Ordering::SeqCst);
        Some(Installation {
            installed: (!removed).then(|| "1.0.0".into()),
            latest: Some("1.0.0".into()),
            updater: None,
            copy: (!removed).then_some(ProviderCopy::Hoshi),
        })
    }

    fn remove_installation(&self) -> Result<(), hoshi_providers::UpdateFailure> {
        let gate = self.removal_gate.lock().unwrap().take();
        self.removals.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = gate {
            let _ = gate.recv_timeout(Duration::from_secs(10));
        }
        self.removed.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn account_status(&self) -> ProviderAccountStatus {
        let status = if self.removed.load(Ordering::SeqCst) {
            ProviderAccountStatus::NotInstalled
        } else {
            ProviderAccountStatus::Ready
        };
        let gate = self.check_gate.lock().unwrap().take();
        self.checks.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = gate {
            let _ = gate.recv_timeout(Duration::from_secs(10));
        }
        self.answered.fetch_add(1, Ordering::SeqCst);
        status
    }

    fn start_turn(
        &self,
        _request: TurnRequest,
        _sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        Err(TurnFailure::ProviderDisabled)
    }
}

#[test]
fn an_upkeep_keeps_nothing_of_an_adapter_replaced_while_it_ran_and_checks_its_replacement() {
    let dir = scratch_dir("upkeep-replaced");
    let engine =
        Engine::from_store(Store::open_in_memory().unwrap(), &dir, Arc::new(|_| {})).unwrap();
    let (release, gate) = mpsc::channel();
    let replaced = Arc::new(Removable {
        removal_gate: Mutex::new(Some(gate)),
        ..Removable::default()
    });
    engine.set_adapter(Some(replaced.clone()));
    let replacement = Arc::new(CopyAdapter::new(&dir.join("replacement"), DEFAULT_PROVIDER));

    engine.remove_provider_copy_of(DEFAULT_PROVIDER);
    wait_until(|| replaced.removals.load(Ordering::SeqCst) == 1);
    engine.set_adapter(Some(replacement.clone()));
    release.send(()).unwrap();
    wait_until_updated(&engine);

    wait_until(|| account_of(&engine) == Some(ProviderAccountStatus::Ready));
    wait_until(|| {
        engine
            .provider_version()
            .and_then(|version| version.installed)
            .as_deref()
            == Some("1.1.0")
    });
    thread::sleep(Duration::from_millis(200));
    assert_eq!(account_of(&engine), Some(ProviderAccountStatus::Ready));
}

#[test]
fn an_account_check_from_before_a_removal_doesnt_bring_the_cli_back() {
    let dir = scratch_dir("account-check-removal");
    let engine =
        Engine::from_store(Store::open_in_memory().unwrap(), &dir, Arc::new(|_| {})).unwrap();
    let (release, gate) = mpsc::channel();
    let adapter = Arc::new(Removable {
        check_gate: Mutex::new(Some(gate)),
        ..Removable::default()
    });
    engine.set_adapter(Some(adapter.clone()));

    engine.check_provider_account(DEFAULT_PROVIDER);
    wait_until(|| adapter.checks.load(Ordering::SeqCst) == 1);
    assert!(lock(&engine.state).begin_update(DEFAULT_PROVIDER));
    keep_provider(
        &engine.state,
        &engine.maintenance,
        DEFAULT_PROVIDER,
        Upkeep::Remove,
    );
    assert_eq!(
        account_of(&engine),
        Some(ProviderAccountStatus::NotInstalled)
    );
    release.send(()).unwrap();
    wait_until(|| adapter.answered.load(Ordering::SeqCst) == 2);
    thread::sleep(Duration::from_millis(200));

    assert_eq!(
        account_of(&engine),
        Some(ProviderAccountStatus::NotInstalled)
    );
}

#[test]
fn an_account_check_held_during_a_removal_still_runs_once_it_ends() {
    let dir = scratch_dir("account-check-held-removal");
    let engine =
        Engine::from_store(Store::open_in_memory().unwrap(), &dir, Arc::new(|_| {})).unwrap();
    let adapter = Arc::new(Removable::default());
    engine.set_adapter(Some(adapter.clone()));

    assert!(lock(&engine.state).begin_update(DEFAULT_PROVIDER));
    engine.check_provider_account(DEFAULT_PROVIDER);
    keep_provider(
        &engine.state,
        &engine.maintenance,
        DEFAULT_PROVIDER,
        Upkeep::Remove,
    );

    wait_until(|| adapter.answered.load(Ordering::SeqCst) == 2);
    assert_eq!(
        account_of(&engine),
        Some(ProviderAccountStatus::NotInstalled)
    );
}

#[test]
fn a_held_account_check_gives_way_to_one_asked_for_as_the_update_ends() {
    let dir = scratch_dir("account-check-held-gap");
    let engine =
        Engine::from_store(Store::open_in_memory().unwrap(), &dir, Arc::new(|_| {})).unwrap();
    let adapter = Arc::new(HeldAccount::default());
    engine.set_adapter(Some(adapter.clone()));

    assert!(lock(&engine.state).begin_update(DEFAULT_PROVIDER));
    engine.check_provider_account(DEFAULT_PROVIDER);
    let after = end_upkeep(&engine.state, DEFAULT_PROVIDER, None);
    assert!(matches!(after, AfterUpkeep::HeldCheck(_)));
    engine.check_provider_account(DEFAULT_PROVIDER);
    after.run(&engine.state, &engine.maintenance, DEFAULT_PROVIDER);

    wait_until(|| adapter.answered.load(Ordering::SeqCst) == 1);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(adapter.checks.load(Ordering::SeqCst), 1);
}

#[test]
fn a_sign_out_during_an_update_lets_the_account_check_it_held_go() {
    let dir = scratch_dir("account-check-held-sign-out");
    let engine =
        Engine::from_store(Store::open_in_memory().unwrap(), &dir, Arc::new(|_| {})).unwrap();
    let adapter = Arc::new(HeldAccount::default());
    engine.set_adapter(Some(adapter.clone()));

    assert!(lock(&engine.state).begin_update(DEFAULT_PROVIDER));
    engine.check_provider_account(DEFAULT_PROVIDER);
    engine.sign_out(DEFAULT_PROVIDER).unwrap();
    keep_provider(
        &engine.state,
        &engine.maintenance,
        DEFAULT_PROVIDER,
        Upkeep::Update,
    );
    thread::sleep(Duration::from_millis(200));

    assert_eq!(adapter.checks.load(Ordering::SeqCst), 0);
    assert_eq!(account_of(&engine), Some(ProviderAccountStatus::SignedOut));
}
