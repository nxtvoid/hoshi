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
        let gate = self.gate.lock().unwrap().take().filter(|_| first);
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
fn cancelling_an_update_stops_the_install_it_runs() {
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
